//! Bases: a read-only copy of one commit's files, written by Git itself so
//! that line endings, LFS and filters are right, together with the Git index
//! that describes it. Every new wire is cloned from a base.

use anyhow::{bail, Context, Result};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::fsclone::{self, Cloner};
use crate::git::git_env;
use crate::repo::Repo;

pub struct Base {
    pub commit: String,
    pub tree: PathBuf,
    pub index: PathBuf,
    /// True when this call had to build the base.
    pub built: bool,
}

struct Lock(PathBuf);

impl Lock {
    fn take(path: PathBuf) -> Result<Lock> {
        let start = SystemTime::now();
        loop {
            match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Lock(path)),
                Err(_) => {
                    // A lock older than 30 minutes belongs to a process that died.
                    let stale = fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .map(|age| age > Duration::from_secs(1800))
                        .unwrap_or(false);
                    if stale {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if start.elapsed().unwrap_or_default() > Duration::from_secs(900) {
                        bail!("another xt process has held {} for 15 minutes", path.display());
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn base_root(repo: &Repo) -> PathBuf {
    repo.cfg.xt_dir.join("base")
}

fn is_complete(dir: &Path) -> bool {
    dir.join("ok").is_file()
}

/// Complete bases, newest first.
fn existing(repo: &Repo) -> Vec<(String, PathBuf, SystemTime)> {
    let mut out = Vec::new();
    if let Ok(dir) = fs::read_dir(base_root(repo)) {
        for entry in dir.flatten() {
            let path = entry.path();
            if is_complete(&path) {
                let when = fs::metadata(path.join("ok"))
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                // The marker holds the full commit; the folder name is shortened.
                let commit = fs::read_to_string(path.join("ok")).unwrap_or_default().trim().to_string();
                if !commit.is_empty() {
                    out.push((commit, path, when));
                }
            }
        }
    }
    out.sort_by(|a, b| b.2.cmp(&a.2));
    out
}

fn tree_git(repo: &Repo, tree: &Path, index: &Path, args: &[&str]) -> Result<String> {
    let git_dir = format!("--git-dir={}", repo.common.display());
    let work_tree = format!("--work-tree={}", tree.display());
    let mut all: Vec<&str> = vec![&git_dir, &work_tree];
    all.extend_from_slice(args);
    git_env(tree, all, &[("GIT_INDEX_FILE", index.as_os_str() as &OsStr)])
}

/// Return the base for `commit`, building it if needed. A new base is derived
/// from the newest existing one by cloning it and applying only the difference.
pub fn ensure(repo: &Repo, commit: &str) -> Result<Base> {
    let short = &commit[..commit.len().min(16)];
    let dir = base_root(repo).join(short);
    let found = |built| Base {
        commit: commit.to_string(),
        tree: dir.join("tree"),
        index: dir.join("index"),
        built,
    };
    if is_complete(&dir) {
        relock(&dir);
        return Ok(found(false));
    }
    fs::create_dir_all(base_root(repo))?;
    let staging_root = repo.cfg.xt_dir.join("staging");
    fs::create_dir_all(&staging_root)?;
    let _lock = Lock::take(repo.cfg.xt_dir.join("base.lock"))?;
    if is_complete(&dir) {
        relock(&dir);
        return Ok(found(false));
    }

    let staging = staging_root.join(format!("b-{short}-{}", std::process::id()));
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    if let Err(e) = build(repo, commit, &staging, &dir) {
        // Leave no half-written base behind.
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }
    protect(&dir.join("tree"));
    prune_locked(repo, commit, std::time::Duration::ZERO);
    Ok(found(true))
}

/// What differs between a base and the commit a worktree is wanted at.
pub struct Delta {
    /// Files to write as the commit has them: added or changed.
    pub write: Vec<String>,
    /// Files the commit does not have.
    pub remove: Vec<String>,
}

/// How many files may differ before a base of its own is worth building.
/// `XT_BASE_DELTA` overrides it; 0 means always build an exact base.
fn delta_limit() -> usize {
    std::env::var("XT_BASE_DELTA").ok().and_then(|v| v.parse().ok()).unwrap_or(800)
}

fn delta_between(repo: &Repo, from: &str, to: &str) -> Result<Delta> {
    let out = crate::git::git(&repo.main, ["diff", "--name-status", "--no-renames", "-z", from, to])?;
    let mut delta = Delta { write: Vec::new(), remove: Vec::new() };
    let mut fields = out.split('\0');
    while let (Some(state), Some(path)) = (fields.next(), fields.next()) {
        match state.trim() {
            "" => {}
            "D" => delta.remove.push(path.to_string()),
            _ => delta.write.push(path.to_string()),
        }
    }
    Ok(delta)
}

/// The base to make a worktree of `commit` from, and what has to change in
/// the worktree afterwards.
///
/// Building a base means writing out every file of the repository, which is
/// the slowest thing Crosstalk does. Trunk moves with every plug, so a base
/// per trunk commit meant paying that after every plug, by whoever made the
/// next wire. Instead the newest base is used as it is, and only the files
/// that differ are written into the new worktree. A new base is built when
/// there is none, or when the difference has grown past [`delta_limit`].
pub fn choose(repo: &Repo, commit: &str) -> Result<(Base, Option<Delta>)> {
    let short = &commit[..commit.len().min(16)];
    let exact = base_root(repo).join(short);
    if !is_complete(&exact) && delta_limit() > 0 {
        if let Some((near, dir, _)) = existing(repo).into_iter().next() {
            if let Ok(delta) = delta_between(repo, &near, commit) {
                if delta.write.len() + delta.remove.len() <= delta_limit() {
                    relock(&dir);
                    let base = Base { commit: near, tree: dir.join("tree"), index: dir.join("index"), built: false };
                    return Ok((base, Some(delta)));
                }
            }
        }
    }
    Ok((ensure(repo, commit)?, None))
}

/// Remove every complete base but the one for `keep` and those a wire still
/// links into, if it is at least `min_age` old. The base lock must be held.
fn prune_locked(repo: &Repo, keep: &str, min_age: std::time::Duration) -> usize {
    let in_use: Vec<String> = repo.records().into_iter().map(|r| r.base).collect();
    let all = existing(repo);
    // With no base for `keep`, the newest stays: the next base is derived
    // from it, which is far quicker than building one from nothing.
    let keep = match all.iter().any(|(commit, _, _)| commit == keep) {
        true => keep.to_string(),
        false => all.first().map(|(commit, _, _)| commit.clone()).unwrap_or_default(),
    };
    let mut removed = 0;
    for (old_commit, old_dir, when) in all {
        let old_enough = SystemTime::now().duration_since(when).map(|age| age >= min_age).unwrap_or(false);
        if old_commit != keep && old_enough && old_dir.starts_with(base_root(repo)) && !in_use.contains(&old_commit) {
            unprotect(&old_dir.join("tree"));
            if fs::remove_dir_all(&old_dir).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// As the clean-up after building a base, but on request: a wire started
/// from an older commit leaves a base behind that nothing else removes until
/// trunk moves. Bases newer than `min_age` are left, in case a wire is being
/// made from one right now.
pub fn prune(repo: &Repo, keep: &str, min_age: std::time::Duration) -> Result<usize> {
    if !base_root(repo).is_dir() {
        return Ok(0);
    }
    let _lock = Lock::take(repo.cfg.xt_dir.join("base.lock"))?;
    Ok(prune_locked(repo, keep, min_age))
}

fn build(repo: &Repo, commit: &str, staging: &Path, dir: &Path) -> Result<()> {
    let tree = staging.join("tree");
    let index = staging.join("index");
    fs::create_dir_all(&tree)?;

    let previous = existing(repo).into_iter().next();
    let derived = match &previous {
        Some((old_commit, old_dir, _)) => {
            let cloner = Cloner::for_paths(&old_dir.join("tree"), &tree);
            fsclone::clone_tree(&old_dir.join("tree"), &tree, &cloner, &|_, _| true)
                .context("cloning the previous base")?;
            fs::copy(old_dir.join("index"), &index)?;
            tree_git(repo, &tree, &index, &["read-tree", "-m", "-u", old_commit, commit]).is_ok()
        }
        None => false,
    };
    if !derived {
        // From scratch: let Git write every file.
        if previous.is_some() {
            fs::remove_dir_all(&tree)?;
            fs::create_dir_all(&tree)?;
            let _ = fs::remove_file(&index);
        }
        tree_git(repo, &tree, &index, &["read-tree", commit])
            .with_context(|| format!("reading commit {commit}"))?;
        tree_git(repo, &tree, &index, &["checkout-index", "--all", "-u"])
            .context("writing the base's files")?;
    }
    // A base derived from one written without Git LFS keeps its pointer
    // files for good, so each new base fills in what it can.
    let pointers = crate::wire::lfs_pointers(&tree);
    if !pointers.is_empty() && crate::wire::lfs_installed() {
        for chunk in pointers.chunks(200) {
            let mut args = vec!["lfs", "checkout", "--"];
            args.extend(chunk.iter().map(String::as_str));
            let _ = tree_git(repo, &tree, &index, &args);
        }
    }
    fs::write(staging.join("ok"), commit)?;
    fs::rename(staging, dir).context("moving the finished base into place")?;
    Ok(())
}

/// Protect a base against writes by everyone, this user included: both
/// folder links and hard links lead into it, so a write must fail instead of
/// changing files every wire shares.
///
/// The rule leaves two rights open on purpose. Without "write attributes" a
/// hard link to the file cannot be created, and without "delete" a wire could
/// not remove its own link to it.
fn protect(tree: &Path) {
    #[cfg(windows)]
    icacls(tree, &["/deny", "*S-1-1-0:(OI)(CI)(WD,AD,WEA,DC)", "/Q"]);
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("chmod").args(["-R", "a-w"]).arg(tree).status();
    }
}

/// A folder that wires reach through a folder link gets the full rule: there
/// a delete or a rename would act on the base itself.
pub fn protect_folder(tree: &Path, rel: &str) {
    #[cfg(windows)]
    {
        let marker = tree.with_file_name(format!("strict-{}", rel.replace(['/', '\\'], "+")));
        if !marker.exists() {
            icacls(&tree.join(rel), &["/deny", "*S-1-1-0:(OI)(CI)(WA,DE)", "/Q"]);
            let _ = fs::write(&marker, b"");
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (tree, rel);
    }
}

/// Every base at or under `root`, or the one `root` lies inside. A base is a
/// folder holding an `ok` marker and a `tree`. Links are not followed, and
/// repositories and worktrees are not searched.
pub fn find(root: &Path) -> Vec<PathBuf> {
    fn is_base(dir: &Path) -> bool {
        dir.join("ok").is_file() && dir.join("tree").is_dir()
    }
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if is_base(dir) {
            out.push(dir.to_path_buf());
            return;
        }
        if depth == 0 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir && !crate::links::is_link(&path) && !path.join(".git").exists() {
                walk(&path, depth - 1, out);
            }
        }
    }
    if let Some(inside) = root.ancestors().find(|a| is_base(a)) {
        return vec![inside.to_path_buf()];
    }
    let mut out = Vec::new();
    walk(root, 8, &mut out);
    out.sort();
    out
}

/// The commit a base holds.
pub fn commit_of(dir: &Path) -> String {
    fs::read_to_string(dir.join("ok")).unwrap_or_default().trim().to_string()
}

/// Lift the write protection of one base, so that ordinary tools can delete
/// it. A marker is left, and the base is protected again if it is ever used.
pub fn unlock(dir: &Path) -> Result<()> {
    unprotect(&dir.join("tree"));
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            // Linked folders must get their stricter rule again on next use.
            if entry.file_name().to_string_lossy().starts_with("strict-") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    fs::write(dir.join("unlocked"), b"").with_context(|| format!("marking {} as unlocked", dir.display()))
}

/// Protect again a base that `unlock` opened, now that it is in use.
fn relock(dir: &Path) {
    let marker = dir.join("unlocked");
    if marker.is_file() {
        protect(&dir.join("tree"));
        let _ = fs::remove_file(marker);
    }
}

fn unprotect(tree: &Path) {
    #[cfg(windows)]
    icacls(tree, &["/remove:d", "*S-1-1-0", "/T", "/C", "/Q"]);
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("chmod").args(["-R", "u+w"]).arg(tree).status();
    }
}

#[cfg(windows)]
fn icacls(path: &Path, args: &[&str]) {
    let _ = std::process::Command::new("icacls")
        .arg(path)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}
