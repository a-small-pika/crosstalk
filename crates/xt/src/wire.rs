//! Wires: real Git worktrees of the repository, created by cloning a base
//! instead of checking files out one by one. Folders named in the config are
//! not cloned at all: the wire links to the base's copy until someone needs
//! to change them.

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::base::{self, Base};
use crate::cargo;
use crate::fsclone::{self, Cloner};
use crate::git::{git, git_ok, worktrees, Worktree};
use crate::links;
use crate::repo::{dir_name, is_inside, now_unix, same_path, valid_name, Repo, WireRecord};

pub struct Created {
    pub record: WireRecord,
    pub base_built: bool,
    pub cargo: Option<cargo::Restored>,
    /// Files the seed list brought in.
    pub seeded: crate::seed::Seeded,
    /// Files Git LFS tracks that are still pointers in the wire.
    pub lfs_pointers: Vec<String>,
}

fn slashes(p: &str) -> String {
    p.replace('\\', "/").trim_matches('/').to_string()
}

/// Folders of `tree` that a new wire links instead of cloning.
fn resolve_links(repo: &Repo, tree: &Path, full: bool) -> Vec<String> {
    if full {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for item in &repo.cfg.linked {
        if item == "*" {
            if let Ok(dir) = fs::read_dir(tree) {
                for entry in dir.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    // Dot-folders hold tool settings that tools write to.
                    if !name.starts_with('.') && entry.path().is_dir() {
                        out.push(name);
                    }
                }
            }
        } else {
            let rel = slashes(item);
            if !rel.is_empty() && tree.join(&rel).is_dir() {
                out.push(rel);
            }
        }
    }
    out.sort();
    out.dedup();
    // A folder inside an already linked folder needs no link of its own.
    let all = out.clone();
    out.retain(|p| !all.iter().any(|q| q != p && p.starts_with(&format!("{q}/"))));
    out
}

pub struct Materialized {
    pub stats: fsclone::TreeStats,
    pub linked: Vec<String>,
    pub cargo: Option<cargo::Restored>,
    pub base_built: bool,
    /// The commit of the base the worktree links into. Not always the commit
    /// the worktree is at: see [`base::choose`].
    pub base_commit: String,
}

/// Marks an error from [`apply_delta`], so that the caller can fall back to
/// an exact base.
const DELTA_FAILED: &str = "bringing the worktree from its base to the commit";

/// Turn a worktree that holds its base's files into one that holds
/// `commit`: write the files that differ and drop the ones that are gone.
/// The worktree is new, so there is no work of anyone's to protect.
fn apply_delta(repo: &Repo, path: &Path, commit: &str, delta: &base::Delta) -> Result<()> {
    let _t = crate::trace::span("changes since the base");
    // A folder that is still a link has to become real before anything in it
    // can differ from the base.
    let mut parents: Vec<&Path> = delta
        .write
        .iter()
        .chain(&delta.remove)
        .filter_map(|rel| Path::new(rel).parent())
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    parents.sort();
    parents.dedup();
    for parent in parents {
        own(path, parent, false)?;
    }
    if !delta.remove.is_empty() {
        for rel in &delta.remove {
            let _ = fs::remove_file(path.join(rel));
        }
        let input = delta.remove.join("\0") + "\0";
        crate::git::git_stdin(path, ["update-index", "--force-remove", "-z", "--stdin"], input.as_bytes(), &[])?;
    }
    if !delta.write.is_empty() {
        // No hooks: a file checkout runs `post-checkout`, which Git LFS sets
        // and which takes seconds in a large repository.
        let none = repo.state.join("no-hooks");
        fs::create_dir_all(&none)?;
        let quiet = format!("core.hooksPath={}", none.to_string_lossy().replace('\\', "/"));
        let input = delta.write.join("\0") + "\0";
        let literal: [(&str, &std::ffi::OsStr); 1] = [("GIT_LITERAL_PATHSPECS", std::ffi::OsStr::new("1"))];
        crate::git::git_stdin(
            path,
            ["-c", quiet.as_str(), "checkout", "--quiet", commit, "--pathspec-from-file=-", "--pathspec-file-nul"],
            input.as_bytes(),
            &literal,
        )?;
    }
    Ok(())
}

/// Make a worktree at `path` holding `commit`, by cloning and linking the
/// base. With a `branch` it is created there; without one HEAD is detached.
pub fn materialize(
    repo: &Repo,
    path: &Path,
    commit: &str,
    branch: Option<&str>,
    full: bool,
    verify: bool,
    build_output: bool,
) -> Result<Materialized> {
    let stage = |text: &str| {
        if let Some(name) = branch.and_then(|s| s.strip_prefix("wire/")) {
            step(repo, name, text);
        }
    };
    stage("preparing base");
    let (base, delta) = {
        let _t = crate::trace::span("base ready");
        base::choose(repo, commit)?
    };
    stage("materializing files");
    match materialize_from(repo, path, commit, branch, full, verify, build_output, &base, delta.as_ref()) {
        // The quick way did not work for this commit: take the sure one.
        Err(e) if delta.is_some() && format!("{e:#}").contains(DELTA_FAILED) => {
            let exact = base::ensure(repo, commit)?;
            materialize_from(repo, path, commit, branch, full, verify, build_output, &exact, None)
        }
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
fn materialize_from(
    repo: &Repo,
    path: &Path,
    commit: &str,
    branch: Option<&str>,
    full: bool,
    verify: bool,
    build_output: bool,
    base: &Base,
    delta: Option<&base::Delta>,
) -> Result<Materialized> {
    let linked = resolve_links(repo, &base.tree, full);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let path_s = path.to_string_lossy().into_owned();
    // Outside the checkout the volume may be unmounted, so the worktree is
    // locked against `git worktree prune`. Asked for in the same call.
    let outside = !is_inside(path.parent().unwrap_or(path), &repo.main);
    let add = |lock: bool| -> Result<String> {
        let mut args: Vec<&str> = vec!["worktree", "add", "--no-checkout"];
        if lock {
            args.extend(["--lock", "--reason", "crosstalk"]);
        }
        match branch {
            Some(b) => args.extend(["-b", b]),
            None => args.push("--detach"),
        }
        args.extend([path_s.as_str(), commit]);
        git(&repo.main, args)
    };
    let mut locked = outside;
    let mut tried = add(outside);
    // Git still holds a registration for a folder that has gone, as after the
    // wires' volume was made again: locked registrations survive `worktree
    // prune`. Nothing can be in a folder that is not there: clear it, once.
    if let Err(e) = &tried {
        if stale_registration(&format!("{e:#}")) && !path.join(".git").exists() {
            let _ = git(&repo.main, ["worktree", "remove", "--force", "--force", &path_s]);
            if let Some(b) = branch {
                // A branch the failed add left behind would stop it again.
                let _ = git(&repo.main, ["branch", "-D", b]);
            }
            tried = add(outside);
        }
    }
    if let Err(e) = tried {
        // A Git too old to lock while adding: add, then lock below.
        if !outside || !format!("{e:#}").contains("unknown option") {
            return Err(e);
        }
        add(false)?;
        locked = false;
    }
    let filled = (|| -> Result<(fsclone::TreeStats, Option<cargo::Restored>)> {
        let soft = Cloner::for_paths(&base.tree, path);
        let skip: Vec<PathBuf> = linked.iter().map(PathBuf::from).collect();
        let mut stats = if repo.cfg.hard && !full {
            // Hard links for everything except: linked folders, folders kept
            // real, and the files at the top (lockfiles are rewritten in place).
            let real: Vec<PathBuf> = repo.cfg.real.iter().map(|r| PathBuf::from(slashes(r))).collect();
            let hard = soft.clone().hard(true);
            let keep = |rel: &Path, is_dir: bool| {
                let top = rel.components().count() == 1;
                if is_dir {
                    !skip.iter().any(|s| s == rel) && !real.iter().any(|r| r == rel)
                } else {
                    !top
                }
            };
            // The hard-linked part and each real folder are separate trees:
            // they are filled at the same time.
            let _t = crate::trace::span("files: hard links and real folders");
            let (linked_part, real_parts) = rayon::join(
                || fsclone::clone_tree(&base.tree, path, &hard, &keep).context("linking the base"),
                || -> Result<Vec<fsclone::TreeStats>> {
                    real.par_iter()
                        .filter(|folder| base.tree.join(folder).is_dir())
                        .map(|folder| {
                            // Its parent folders may not exist yet in the new tree.
                            fs::create_dir_all(path.join(folder))?;
                            fsclone::clone_tree(&base.tree.join(folder), &path.join(folder), &soft, &|_, _| true)
                                .with_context(|| format!("cloning {}", folder.display()))
                        })
                        .collect()
                },
            );
            let mut stats = linked_part?;
            for got in real_parts? {
                stats.add(&got);
                stats.dirs += 1;
            }
            for entry in fs::read_dir(&base.tree)?.flatten() {
                if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    soft.clone_file(&entry.path(), &path.join(entry.file_name()))?;
                    stats.files += 1;
                    stats.bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
            stats
        } else {
            let keep = |rel: &Path, is_dir: bool| !(is_dir && skip.iter().any(|s| s == rel));
            fsclone::clone_tree(&base.tree, path, &soft, &keep).context("cloning the base")?
        };
        for rel in &linked {
            base::protect_folder(&base.tree, rel);
            links::make(&path.join(rel), &base.tree.join(rel)).with_context(|| format!("linking {rel}"))?;
            stats.dirs += 1;
        }
        let git_dir = git_dir(path)?;
        {
            let _t = crate::trace::span("index copy");
            fs::copy(&base.index, git_dir.join("index")).context("installing the index")?;
        }
        if let Some(delta) = delta {
            apply_delta(repo, path, commit, delta).context(DELTA_FAILED)?;
        }
        {
            let _t = crate::trace::span("carried files");
            copy_worktreeinclude(repo, path)?;
        }
        if verify {
            // The whole tree on purpose: this is the check that nothing differs.
            let dirty = git(path, ["status", "--porcelain"])?;
            if !dirty.is_empty() {
                bail!("the new worktree does not match its commit:\n{dirty}");
            }
        }
        // Build output is a bonus: a failure here never fails the wire.
        let _t = crate::trace::span("build output");
        if build_output {
            if let Some(name) = branch.and_then(|s| s.strip_prefix("wire/")) {
                step(repo, name, "restoring build output");
            }
        }
        let warmed = if build_output { cargo::restore(repo, path).unwrap_or(None) } else { None };
        Ok((stats, warmed))
    })();
    match filled {
        Ok((stats, cargo)) => {
            if outside && !locked {
                let _ = git(&repo.main, ["worktree", "lock", "--reason", "crosstalk", &path_s]);
            }
            Ok(Materialized { stats, linked, cargo, base_built: base.built, base_commit: base.commit.clone() })
        }
        Err(e) => {
            // Leave nothing half-made behind.
            let _ = remove_worktree(repo, path);
            if let Some(b) = branch {
                let _ = git(&repo.main, ["branch", "-D", b]);
            }
            Err(e)
        }
    }
}

/// Whether `worktree add` refused a path because Git still holds a
/// registration for it whose folder is missing (locked or not).
fn stale_registration(error: &str) -> bool {
    let e = error.to_lowercase();
    e.contains("missing but locked worktree") || e.contains("missing but already registered worktree")
}

/// Delete what is inside `dir` on every core at once, and then `dir` itself
/// unless `keep` is set. A link is removed as a link and never followed, so
/// nothing of the base can be reached.
fn delete_tree(dir: &Path, keep: bool) {
    let entries: Vec<fs::DirEntry> = match fs::read_dir(dir) {
        Ok(e) => e.flatten().collect(),
        Err(_) => return,
    };
    entries.par_iter().for_each(|entry| {
        let path = entry.path();
        let ty = match entry.file_type() {
            Ok(t) => t,
            Err(_) => return,
        };
        if ty.is_symlink() || links::is_link(&path) {
            let _ = links::remove(&path);
        } else if ty.is_dir() {
            delete_tree(&path, false);
        } else if fs::remove_file(&path).is_err() {
            // A read-only file has to lose that mark first on Windows.
            if let Ok(meta) = fs::metadata(&path) {
                let mut perms = meta.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = fs::set_permissions(&path, perms);
            }
            let _ = fs::remove_file(&path);
        }
    });
    if !keep {
        let _ = fs::remove_dir(dir);
    }
}

/// Remove a worktree's files and its registration with Git. The files go
/// first and in parallel; Git then has an almost empty folder to finish,
/// where on its own it would delete the files one at a time.
pub fn remove_worktree(repo: &Repo, path: &Path) -> Result<()> {
    {
        let _t = crate::trace::span("delete files");
        if let Ok(entries) = fs::read_dir(path) {
            let top: Vec<fs::DirEntry> = entries.flatten().filter(|e| e.file_name() != ".git").collect();
            top.par_iter().for_each(|entry| {
                let p = entry.path();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if links::is_link(&p) {
                    let _ = links::remove(&p);
                } else if is_dir {
                    delete_tree(&p, false);
                } else {
                    if fs::remove_file(&p).is_err() {
                        if let Ok(mut perm) = fs::metadata(&p).map(|m| m.permissions()) {
                            #[allow(clippy::permissions_set_readonly_false)]
                            perm.set_readonly(false);
                            let _ = fs::set_permissions(&p, perm);
                        }
                        let _ = fs::remove_file(&p);
                    }
                }
            });
        }
    }
    // Anything still there could not be deleted, usually because a program
    // is running from it. Stop here, with the wire still registered, so that
    // the removal can simply be run again; unregistering now would leave a
    // folder behind that nothing knows about.
    let mut left: Vec<String> = Vec::new();
    for entry in walkdir::WalkDir::new(path).follow_links(false).min_depth(1).into_iter().flatten() {
        if entry.file_type().is_file() && entry.depth() == 1 && entry.file_name() == ".git" {
            continue;
        }
        if !entry.file_type().is_dir() {
            left.push(entry.path().strip_prefix(path).unwrap_or(entry.path()).display().to_string());
            if left.len() >= 5 {
                break;
            }
        }
    }
    if !left.is_empty() {
        bail!(
            "some files in {} could not be deleted, most likely because a program is running from them or has them open: {}. \
             The wire is still registered. Close that program and remove the wire again: that finishes the \
             removal, and the files already deleted do not count as changes.",
            path.display(),
            left.join(", ")
        );
    }
    let path_s = path.to_string_lossy().into_owned();
    // Twice forced: also when the worktree is locked, as wires on a volume are.
    git(&repo.main, ["worktree", "remove", "--force", "--force", &path_s]).map(|_| ())
}

/// Remove a worktree made by [`materialize`].
pub fn dematerialize(repo: &Repo, path: &Path) {
    let _ = remove_worktree(repo, path);
}

/// What merging two commits without a working tree found.
pub enum Merged {
    /// They merge cleanly into this tree.
    Clean(String),
    Conflict(Vec<String>),
    /// This Git cannot say (older than 2.38): merge in a working tree.
    CannotTell,
}

/// Merge `theirs` into `ours` inside Git's object store, touching no file.
/// This takes a fraction of a second where merging in a working tree makes
/// Git look at every file of it first, which takes seconds in a large one.
pub fn merge_in_store(main: &Path, ours: &str, theirs: &str) -> Merged {
    let started = Instant::now();
    let args = ["merge-tree", "--write-tree", "--name-only", ours, theirs];
    let Ok(out) = crate::git::raw(main).args(args).stderr(std::process::Stdio::null()).output() else {
        return Merged::CannotTell;
    };
    crate::trace::git_call(&args.map(std::ffi::OsString::from), started);
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let tree = lines.next().unwrap_or("").trim().to_string();
    let is_id = tree.len() >= 40 && tree.chars().all(|c| c.is_ascii_hexdigit());
    match out.status.code() {
        Some(0) if is_id => Merged::Clean(tree),
        // After the tree come the conflicted files, then a blank line.
        Some(1) if is_id => {
            let files: Vec<String> = lines.take_while(|l| !l.is_empty()).map(String::from).collect();
            if files.is_empty() {
                Merged::CannotTell
            } else {
                Merged::Conflict(files)
            }
        }
        _ => Merged::CannotTell,
    }
}

/// Fast-forward the worktree at `at` to `to`, a commit that descends from
/// its current one. Git does the work, with its usual care: a local change
/// to a file that has to change stops it with nothing written.
///
/// Hooks are switched off for this one call. A repository that uses Git LFS
/// has a `post-merge` hook that takes seconds in a large repository, and
/// waiting for it would hold up every plug behind this one; [`after_merge`]
/// runs it afterwards, in the background.
pub fn move_to(repo: &Repo, at: &Path, to: &str) -> Result<()> {
    let none = repo.state.join("no-hooks");
    fs::create_dir_all(&none)?;
    let quiet = format!("core.hooksPath={}", none.to_string_lossy().replace('\\', "/"));
    git(at, ["-c", quiet.as_str(), "merge", "--ff-only", "--quiet", to]).map(|_| ())
}

/// Where this repository's hooks are: its own `hooks` folder, unless its
/// configuration names another.
fn hooks_dir(repo: &Repo, at: &Path) -> PathBuf {
    let configured = fs::read_to_string(repo.common.join("config")).ok().and_then(|text| {
        text.lines().find_map(|line| {
            let (key, value) = line.split_once('=')?;
            key.trim().eq_ignore_ascii_case("hookspath").then(|| value.trim().trim_matches('"').to_string())
        })
    });
    match configured {
        Some(path) if Path::new(&path).is_absolute() => PathBuf::from(path),
        Some(path) => at.join(path),
        None => repo.common.join("hooks"),
    }
}

/// Run the repository's `post-merge` hook for the worktree at `at`, if there
/// is one, without waiting for it.
pub fn after_merge(repo: &Repo, at: &Path) {
    if !hooks_dir(repo, at).join("post-merge").is_file() {
        return;
    }
    let _ = crate::git::raw(at)
        .args(["hook", "run", "--ignore-missing", "post-merge", "--", "0"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// What a new wire is for, and who asked for it.
#[derive(Default)]
pub struct Purpose {
    /// 8 to 32 words; checked. `None` records a stand-in that asks for one.
    pub description: Option<String>,
    pub author: Option<crate::ident::Author>,
    /// Leave out the saved build output (`target`): for work that builds
    /// nothing, such as documentation. Cargo makes it again if needed.
    pub no_build_output: bool,
    /// Leave out the seed list's files (`--light`); `xt wire seed` adds them.
    pub no_seed: bool,
    pub selection: Vec<String>,
}

/// Create a wire named `name` from `from` (trunk when `None`).
/// A wire being made: written when making starts and removed when it ends,
/// so that `xt whoami` in the new folder and `xt status` know what it is,
/// and a wire left half made by a process that stopped is found.
#[derive(Serialize, serde::Deserialize, Clone, Debug)]
pub struct Making {
    pub name: String,
    pub path: PathBuf,
    pub pid: u32,
    pub started_unix: u64,
    #[serde(default)]
    pub stage: String,
}

fn making_dir(repo: &Repo) -> PathBuf {
    repo.state.join("making")
}

/// Wires being made, or left half made.
pub fn making(repo: &Repo) -> Vec<Making> {
    let Ok(dir) = fs::read_dir(making_dir(repo)) else { return Vec::new() };
    dir.flatten()
        .filter_map(|e| fs::read(e.path()).ok())
        .filter_map(|b| serde_json::from_slice::<Making>(&b).ok())
        .collect()
}

/// The wire being made that `path` is in, if any.
pub fn being_made_at(repo: &Repo, path: &Path) -> Option<Making> {
    let long = crate::procs::long_name(path);
    making(repo).into_iter().find(|m| long.starts_with(&m.path) || same_path(&m.path, &long))
}

/// One line per wire being made, or left half made, for `xt status`.
pub fn making_lines(repo: &Repo) -> Vec<String> {
    let list = making(repo);
    if list.is_empty() {
        return Vec::new();
    }
    let running: std::collections::HashSet<u32> = crate::procs::list().into_iter().map(|p| p.pid).collect();
    let mut out = Vec::new();
    for m in list {
        let ago = now_unix().saturating_sub(m.started_unix);
        if running.contains(&m.pid) {
            out.push(format!(
                "Wire {} is being made at {} (pid {}, for {ago} s, {}).",
                m.name,
                m.path.display(),
                m.pid,
                m.stage
            ));
        } else if m.path.exists() {
            out.push(format!(
                "Wire {} was left half made at {}: the process making it (pid {}) has ended. `xt wire drop {}` removes                  it; then make it again.",
                m.name,
                m.path.display(),
                m.pid,
                m.name
            ));
        } else {
            let _ = fs::remove_file(making_dir(repo).join(format!("{}.json", dir_name(&m.name))));
        }
    }
    out
}

/// What a new wire gets after its files and build output are in place: the
/// owned paths, the seed list's files, and large-file pointers.
fn fill_rest(repo: &Repo, path: &Path, no_seed: bool, selection: &[String]) -> (crate::seed::Seeded, Vec<String>) {
    {
        let _t = crate::trace::span("owned paths");
        own_listed(repo, path);
    }
    let seeded = match no_seed || repo.cfg.seed.is_empty() {
        true => crate::seed::Seeded::default(),
        false => {
            let about = crate::seed::state(repo).map(|s| format!(", about {} file(s)", s.files())).unwrap_or_default();
            crate::trace::progress(&format!("  cloning the seed list's files{about}..."));
            if selection.is_empty() {
                crate::seed::fill(repo, path)
            } else {
                crate::seed::selected(repo, path, selection, false)
                    .unwrap_or_else(|e| crate::seed::Seeded { failed: vec![e.to_string()], ..Default::default() })
            }
        }
    };
    let lfs = {
        let _t = crate::trace::span("lfs pointers");
        fill_lfs(path)
    };
    (seeded, lfs)
}

struct MakingNote(PathBuf);

impl Drop for MakingNote {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn create(repo: &Repo, name: &str, from: Option<&str>, verify: bool, full: bool, purpose: Purpose) -> Result<Created> {
    if !valid_name(name) {
        bail!("`{name}` is not a usable wire name: use letters, digits, `.`, `_`, `-` and `/`");
    }
    crate::metrics::begin_wire();
    let _quiet = crate::slots::background(repo)?;
    crate::temporary::sweep(repo, None, None);
    if repo.cfg.storage_limit_gb > 0 {
        let volume = crate::volume::space(repo).context("cannot measure storage limit")?;
        crate::storage::enforce(repo, &volume, 256 << 20)?;
    }
    if let Some(why) = crate::volume::space(repo).and_then(|s| s.host_refusal(1 << 30)) {
        bail!("{why} No wire was made.");
    }
    crate::rustcache::ensure(repo);
    // A description that is given must be one; none at all is recorded as such.
    let description = purpose.description.as_deref().map(crate::repo::check_description).transpose()?;
    let started = Instant::now();
    let path = repo.cfg.wires_root.join(dir_name(name));
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    let branch = format!("wire/{name}");
    let commit = match from {
        Some(r) => commit_of(repo, r)?,
        None => repo.trunk_commit()?,
    };
    crate::trace::progress(&format!("making wire {name} at {} from {}", path.display(), &commit[..commit.len().min(10)]));
    let _making = {
        let note = making_dir(repo).join(format!("{}.json", dir_name(name)));
        let m = Making {
            stage: "preparing base".into(),
            name: name.to_string(),
            path: path.clone(),
            pid: std::process::id(),
            started_unix: now_unix(),
        };
        fs::create_dir_all(making_dir(repo)).ok();
        let _ = fs::write(&note, serde_json::to_vec(&m).unwrap_or_default());
        let watch = note.clone();
        let _ = std::thread::Builder::new().name("wire progress".into()).spawn(move || {
            let started = Instant::now();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(20));
                let Some(current) = fs::read(&watch).ok().and_then(|b| serde_json::from_slice::<Making>(&b).ok())
                else {
                    break;
                };
                if current.pid != std::process::id() || current.started_unix != m.started_unix {
                    break;
                }
                crate::trace::progress(&format!(
                    "  {}: {} ({} s elapsed)",
                    current.name,
                    current.stage,
                    started.elapsed().as_secs()
                ));
            }
        });
        MakingNote(note)
    };
    let made =
        materialize(repo, &path, &commit, Some(&branch), full, verify, !purpose.no_build_output).map_err(|e| {
            if format!("{e:#}").contains("already exists") {
                anyhow::anyhow!("branch {branch} already exists; pick another name or delete the branch")
            } else {
                e
            }
        })?;
    step(repo, name, "preparing owned paths, seeds and LFS");
    let (seeded, lfs_pointers) = fill_rest(repo, &path, purpose.no_seed, &purpose.selection);
    step(repo, name, "registering wire");
    let mut record = WireRecord {
        name: name.to_string(),
        path,
        branch,
        // The base the wire links into, which is what keeps that base alive.
        base: made.base_commit,
        created_unix: now_unix(),
        adopted: false,
        stats: Some(made.stats),
        create_ms: Some(started.elapsed().as_millis() as u64),
        linked: made.linked,
        // A wire named by its branch (`wire/<name>`) is recorded by its
        // name, which is what `xt status` groups the two by.
        from: from.map(|f| {
            let f = f.trim();
            let short = f.strip_prefix("refs/heads/").unwrap_or(f);
            match short.strip_prefix("wire/").filter(|n| repo.record(n).is_some()) {
                Some(name) => name.to_string(),
                None => f.to_string(),
            }
        }),
        remove_when_free: None,
        remove_options: None,
        removing: None,
        described: description.is_some(),
        description: description.unwrap_or_else(|| {
            format!(
                "Not described yet: wire {name}, started from {}. Its maker should run xt wire describe.",
                from.unwrap_or("trunk")
            )
        }),
        author: purpose.author,
        checks: Vec::new(),
        scratch: Vec::new(),
        ready: None,
        seeded: None,
        no_seed: purpose.no_seed,
    };
    crate::seed::mark(&mut record, &seeded);
    if let Some(author) = &record.author {
        author.seed_wire(repo, name);
    }
    repo.save_record(&record)?;
    let _ = crate::web::write(repo);
    if let Some(gold) = &made.cargo {
        if let Err(e) = crate::provenance::restored(repo, name, &record.path, gold) {
            eprintln!("crosstalk: could not record restored executables: {e:#}")
        }
    }
    step(repo, name, "ready");
    Ok(Created { record, base_built: made.base_built, cargo: made.cargo, seeded, lfs_pointers })
}

/// Bring the seed list's files into an existing wire that lacks some: one
/// made before they were on the list, say. Files it has are left alone.
pub fn seed(repo: &Repo, name: &str, selection: &[String]) -> Result<(WireRecord, crate::seed::Seeded)> {
    let mut rec = record_named(repo, name)?;
    require_seed_list(repo)?;
    let _quiet = crate::slots::background(repo)?;
    // Asked for: look at the main folder now, whatever was found lately.
    let seeded = crate::seed::selected(repo, &rec.path, selection, true)?;
    crate::seed::mark(&mut rec, &seeded);
    repo.save_record(&rec)?;
    Ok((rec, seeded))
}

fn require_seed_list(repo: &Repo) -> Result<()> {
    if !repo.cfg.seed.is_empty() {
        return Ok(());
    }
    let deps = crate::seed::unseeded_deps(repo);
    let hint = match deps.is_empty() {
        true => String::new(),
        false => {
            let flags: Vec<String> = deps.iter().take(5).map(|d| format!("--add-seed \"{d}\"")).collect();
            format!(
                " Dependency folders in the main folder that could be seeded: {} (e.g. `xt init {}`).",
                crate::checks::name_some(&deps, 5),
                flags.join(" ")
            )
        }
    };
    bail!(
        "this repository has no seed list, so there is nothing to bring. The owner sets one: \
         `xt init --add-seed \"<path>\"`, for files Git ignores that every wire needs.{hint}"
    );
}

/// Summary of `xt wire seed --all`.
#[derive(Serialize, Default)]
pub struct SeedAll {
    pub wires_seeded: usize,
    pub slots_seeded: usize,
    pub lane_seeded: bool,
    pub files: u64,
    pub bytes: u64,
    pub shared_files: u64,
    pub refreshed_files: u64,
    pub refreshed_bytes: u64,
    pub busy: Vec<String>,
    pub failed: Vec<String>,
}

/// Refresh the seed copy once and clone seeded files into every existing wire,
/// idle warm build slot, and idle gate lane.
pub fn seed_all(repo: &Repo) -> Result<SeedAll> {
    require_seed_list(repo)?;
    let mut out = SeedAll::default();
    let mut tally = |s: crate::seed::Seeded| {
        out.files += s.files;
        out.bytes += s.bytes;
        out.shared_files += s.shared_files;
        out.refreshed_files += s.refreshed_files;
        out.refreshed_bytes += s.refreshed_bytes;
        out.failed.extend(s.failed);
    };
    // Look once, then clone into every folder from what was found.
    let looked = crate::seed::look(repo)?;
    let mut first = crate::seed::Seeded::default();
    looked.tally_into(&mut first);
    tally(first);
    for mut rec in repo.records() {
        if !rec.path.is_dir() {
            continue;
        }
        let s = crate::seed::fill_after(repo, &rec.path, &looked);
        crate::seed::mark(&mut rec, &s);
        let _ = repo.save_record(&rec);
        out.wires_seeded += 1;
        tally(s);
    }
    for i in 0..repo.build_slots() {
        let at = crate::warm::folder(repo, i);
        if !at.join(".git").is_file() {
            continue;
        }
        match crate::slots::try_index(repo, i, "seed", "xt wire seed --all") {
            Ok(Some(_guard)) => {
                let s = crate::seed::fill_after(repo, &at, &looked);
                out.slots_seeded += 1;
                tally(s);
            }
            _ => out.busy.push(format!("slot {i}")),
        }
    }
    let lane = repo.cfg.xt_dir.join("gate").join("lane");
    if lane.join(".git").is_file() {
        match crate::slots::try_named(repo, "plug-queue") {
            Ok(Some(_guard)) => {
                let s = crate::seed::fill_after(repo, &lane, &looked);
                out.lane_seeded = true;
                tally(s);
            }
            _ => out.busy.push("gate lane".to_string()),
        }
    }
    Ok(out)
}

/// One ignored path carried from a `--from` source wire into a new wire.
#[derive(Serialize, Clone, Debug)]
pub struct Carried {
    pub path: String,
    pub files: u64,
    pub bytes: u64,
    pub shared: bool,
}

/// Validate all inputs before reserving a wire name. The destination may
/// include seeded files, so only the source can be inspected in advance.
pub struct Inputs {
    carry: Vec<(String, PathBuf)>,
    own: Vec<String>,
}

fn input_path(raw: &str, option: &str) -> Result<String> {
    use std::path::Component;
    let path = raw.replace('\\', "/");
    if path.is_empty() || path.split('/').any(|p| p.eq_ignore_ascii_case(".git"))
        || Path::new(&path).components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        || !Path::new(&path).components().any(|c| matches!(c, Component::Normal(_)))
    {
        bail!("--{option} path {raw} must be a relative path inside the wire");
    }
    Ok(path.trim_end_matches('/').to_string())
}

type OwnedPaths = Vec<(String, Owned)>;

impl Inputs {
    pub fn validate(repo: &Repo, from: Option<&str>, carry: &[String], own: &[String]) -> Result<Self> {
        let own = own.iter().map(|p| input_path(p, "own")).collect::<Result<_>>()?;
        let mut inputs = Self { carry: Vec::new(), own };
        if !carry.is_empty() {
            let from = from.context("--carry requires --from naming an existing wire")?.trim();
            let branch = from.strip_prefix("refs/heads/").unwrap_or(from);
            let name = branch.strip_prefix("wire/").unwrap_or(branch);
            let source = record_named(repo, name).context("--carry requires --from naming an existing wire")?;
            for raw in carry {
                let rel = input_path(raw, "carry")?;
                let src = source.path.join(&rel);
                fs::symlink_metadata(&src).with_context(|| format!("--carry {rel} does not exist in wire {name}"))?;
                inputs.carry.push((rel, src));
            }
        }
        Ok(inputs)
    }

    pub fn apply(self, wire: &WireRecord) -> Result<(Vec<Carried>, OwnedPaths)> {
        let prepare = || -> Result<_> {
            let carried = carry_from(&wire.path, self.carry)?;
            let owned = own_paths(&wire.path, &self.own)?;
            Ok((carried, owned))
        };
        prepare().with_context(|| format!(
            "wire {} was created at {} but setup was incomplete. Inspect it before retrying, or use xt wire drop {} to start over",
            wire.name, wire.path.display(), wire.name
        ))
    }
}

fn carry_from(to_wire: &Path, paths: Vec<(String, PathBuf)>) -> Result<Vec<Carried>> {
    let mut out = Vec::new();
    for (rel, src) in paths {
        let rel_path = Path::new(&rel);
        let dst = to_wire.join(&rel);
        if let Some(parent) = rel_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            own(to_wire, parent, false)?;
            fs::create_dir_all(to_wire.join(parent))?;
        }
        let cloner = Cloner::for_paths(&src, &dst);
        if src.is_dir() {
            let stats = fsclone::clone_tree(&src, &dst, &cloner, &|_, _| true)
                .with_context(|| format!("carrying {}", src.display()))?;
            out.push(Carried { path: rel, files: stats.files, bytes: stats.bytes, shared: stats.shared_files > 0 });
        } else {
            if dst.exists() {
                fs::remove_file(&dst)?;
            }
            let how = cloner
                .clone_file(&src, &dst)
                .with_context(|| format!("carrying {}", src.display()))?;
            let bytes = fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
            out.push(Carried { path: rel, files: 1, bytes, shared: matches!(how, fsclone::Method::Shared) });
        }
    }
    Ok(out)
}

/// The files Git LFS tracks that are still pointer files under `root`: Git
/// LFS was not installed when the base was checked out, or its smudge filter
/// did not run.
pub fn lfs_pointers(root: &Path) -> Vec<String> {
    let Ok(listed) = git(root, ["ls-files", "-z", ":(attr:filter=lfs)"]) else { return Vec::new() };
    filter_lfs_pointers(root, &listed)
}

/// As [`lfs_pointers`], for a standalone checkout tree (such as a staging base)
/// whose `.git` and index live outside `tree`.
pub fn lfs_pointers_in(repo: &Repo, tree: &Path, index: &Path) -> Vec<String> {
    let git_dir = format!("--git-dir={}", repo.common.display());
    let work_tree = format!("--work-tree={}", tree.display());
    let Ok(listed) = crate::git::git_env(
        tree,
        [git_dir.as_str(), work_tree.as_str(), "ls-files", "-z", ":(attr:filter=lfs)"],
        &[("GIT_INDEX_FILE", index.as_os_str())],
    ) else {
        return Vec::new();
    };
    filter_lfs_pointers(tree, &listed)
}

fn filter_lfs_pointers(root: &Path, listed: &str) -> Vec<String> {
    const POINTER: &[u8] = b"version https://git-lfs.github.com/spec/v1";
    listed
        .split('\0')
        .filter(|l| !l.is_empty())
        .filter(|rel| {
            let path = root.join(rel);
            // A pointer is a small text file; a real asset is checked by size first.
            match fs::metadata(&path) {
                Ok(m) if m.is_file() && m.len() < 1024 => {
                    let mut head = [0u8; 64];
                    let n = fs::File::open(&path).and_then(|mut f| std::io::Read::read(&mut f, &mut head)).unwrap_or(0);
                    head[..n].starts_with(POINTER)
                }
                _ => false,
            }
        })
        .map(String::from)
        .collect()
}

/// Whether Git LFS can be run.
pub fn lfs_installed() -> bool {
    use std::sync::OnceLock;
    static FOUND: OnceLock<bool> = OnceLock::new();
    *FOUND.get_or_init(|| git_ok(Path::new("."), ["lfs", "version"]))
}

/// Write the contents of the LFS pointer files in a new wire where Git LFS
/// can: each is made the wire's own first, so the base is never written.
/// Returns the pointers that are left.
fn fill_lfs(wire: &Path) -> Vec<String> {
    let pointers = lfs_pointers(wire);
    if pointers.is_empty() || !lfs_installed() {
        return pointers;
    }
    let owned: Vec<&String> = pointers.iter().filter(|rel| own(wire, Path::new(rel.as_str()), false).is_ok()).collect();
    for chunk in owned.chunks(200) {
        let mut args = vec!["lfs", "checkout", "--"];
        args.extend(chunk.iter().map(|s| s.as_str()));
        let _ = git(wire, args);
    }
    lfs_pointers(wire)
}

/// What to say about LFS pointer files found in a wire.
pub fn describe_lfs(pointers: &[String]) -> Option<String> {
    if pointers.is_empty() {
        return None;
    }
    let fix = match lfs_installed() {
        true => "their contents are not on this machine: run `git lfs pull` in the main folder; the next wire gets them, and in this one `xt own <path>` and `git lfs checkout <path>` bring one",
        false => "Git LFS is not installed: install it (ask the owner) and run `git lfs pull` in the main folder; the next wire gets them",
    };
    Some(format!(
        "{} file(s) Git LFS tracks are pointers here, not their contents ({}). {fix}.",
        pointers.len(),
        crate::checks::name_some(pointers, 4)
    ))
}

/// Add or remove the checks a wire's plug runs beside the repository's.
/// `remove` of `all` clears them.
pub fn set_checks(repo: &Repo, name: &str, add: &[String], remove: &[String]) -> Result<WireRecord> {
    let mut rec = record_named(repo, name)?;
    if remove.iter().any(|r| r == "all") {
        rec.checks.clear();
    }
    rec.checks.retain(|c| !remove.contains(c));
    for c in add {
        let c = c.trim();
        if c.is_empty() {
            bail!("a check is a command, such as `cargo test -p game --test soak`");
        }
        if !rec.checks.iter().any(|have| have == c) {
            rec.checks.push(c.to_string());
        }
    }
    repo.save_record(&rec)?;
    Ok(rec)
}

/// Mark a wire as finished and waiting for somebody's review or go-ahead,
/// or take the mark off. The mark holds the commit it was made at, so that
/// work added later shows.
pub fn set_ready(repo: &Repo, name: &str, note: &str, clear: bool) -> Result<WireRecord> {
    let mut rec = record_named(repo, name)?;
    rec.ready = match clear {
        true => None,
        false => Some(crate::repo::Ready {
            at_unix: crate::repo::now_unix(),
            head: crate::git::git(&rec.path, ["rev-parse", "HEAD"]).with_context(|| format!("reading wire {name}'s commit"))?,
            note: note.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect(),
        }),
    };
    repo.save_record(&rec)?;
    let _ = crate::web::write(repo);
    Ok(rec)
}

/// What `xt wire ready` says once the mark is set or taken off.
pub fn describe_ready(rec: &WireRecord) -> String {
    let Some(ready) = &rec.ready else {
        return format!("Wire {} is no longer marked ready.\n", rec.name);
    };
    let mut out = format!(
        "Wire {} is marked ready at {}{}. `xt status` shows it, and says when the wire has changed since.\n",
        rec.name,
        &ready.head[..ready.head.len().min(10)],
        if ready.note.is_empty() { String::new() } else { format!(": {}", ready.note) }
    );
    let uncommitted = status(&rec.path, &[]).map(|s| s.lines().count()).unwrap_or(0);
    if uncommitted > 0 {
        out.push_str(&format!("{uncommitted} uncommitted change(s) are not part of what was marked: commit them and mark it again.\n"));
    }
    out.push_str(&format!(
        "Put the next piece of work in a new wire: `xt wire new <name> --from {}` builds on this one, `xt wire new <name>` \
         starts from trunk.\n",
        rec.name
    ));
    out
}

/// Add or remove a folder outside the wire that holds the wire's output.
pub fn set_scratch(repo: &Repo, name: &str, add: Option<&Path>, remove: Option<&Path>) -> Result<WireRecord> {
    let mut rec = record_named(repo, name)?;
    if let Some(path) = add {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        if path.ancestors().any(|p| p.join(".xt-owner").is_file()) {
            bail!(
                "{} is in disposable TEMP. Use xt build --scratch NAME for retained output.",
                path.display()
            );
        }
        if let Some(why) = scratch_refusal(repo, &path) {
            bail!("{} cannot be a scratch folder: {why}", path.display());
        }
        if is_inside(&path, &rec.path) {
            bail!("{} is inside the wire, which is removed with it anyway", path.display());
        }
        if !rec.scratch.iter().any(|p| same_path(p, &path)) {
            rec.scratch.push(path);
        }
    }
    if let Some(path) = remove {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let before = rec.scratch.len();
        rec.scratch.retain(|p| !same_path(p, &path));
        if rec.scratch.len() == before {
            bail!("{} is not one of wire {}'s scratch folders", path.display(), rec.name);
        }
    }
    repo.save_record(&rec)?;
    Ok(rec)
}

fn record_named(repo: &Repo, name: &str) -> Result<WireRecord> {
    repo.records()
        .into_iter()
        .find(|r| r.name == name)
        .with_context(|| format!("there is no wire called `{name}`"))
}

pub struct Synced {
    pub up_to_date: bool,
    pub conflicts: Vec<String>,
    /// Linked folders made real because the merge changes files in them.
    pub owned: usize,
    /// What was merged in: `trunk`, or the wire or branch that was named.
    pub source: String,
    /// What else whoever works here should know now.
    pub notes: Vec<String>,
}

impl Synced {
    /// In words, for people and for agents.
    pub fn describe(&self) -> String {
        let mut out = match (self.up_to_date, self.conflicts.is_empty()) {
            (true, _) => format!("Already up to date with {}.", self.source),
            (_, true) => format!("Merged {} into this wire.{}", self.source, owned_note(self.owned)),
            _ => format!(
                "Merge started, with conflicts.{} Resolve these files, then commit:\n  {}",
                owned_note(self.owned),
                self.conflicts.join("\n  ")
            ),
        };
        for note in &self.notes {
            out.push('\n');
            out.push_str(note);
        }
        out
    }
}

/// What a sync says about the linked folders it made real, if any.
pub fn owned_note(owned: usize) -> String {
    match owned {
        0 => String::new(),
        1 => " One linked folder it changes was made real first.".to_string(),
        n => format!(" {n} linked folders it changes were made real first."),
    }
}

/// The commit that `text` names: another wire by its name, or anything Git
/// understands (a branch, a tag, a commit). A wire's name comes first, so
/// that work can be stacked on a wire without knowing its branch.
pub fn commit_of(repo: &Repo, text: &str) -> Result<String> {
    let text = text.trim();
    if let Some(rec) = repo.records().into_iter().find(|r| r.name == text) {
        if let Some(commit) = crate::git::ref_commit(&repo.main, &format!("refs/heads/{}", rec.branch)) {
            return Ok(commit);
        }
    }
    crate::git::resolve(&repo.main, &format!("{text}^{{commit}}"))
        .with_context(|| format!("`{text}` is neither a wire nor a branch or commit"))
}

/// Bring trunk into the wire at `root`. Folders the merge will write to are
/// made real first. A merge without conflicts is worked out in Git's object
/// store and only the files it changes are written; one with conflicts is an
/// ordinary `git merge`, left in the wire to be resolved.
pub fn sync(repo: &Repo, root: &Path, from: Option<&str>) -> Result<Synced> {
    // Trunk, unless another wire or branch is named: that is how a wire
    // stacked on unlanded work picks up what its parent has done since.
    let (trunk, source) = match from {
        Some(text) => (commit_of(repo, text)?, text.trim().to_string()),
        None => (repo.trunk_commit()?, "trunk".to_string()),
    };
    let head = git(root, ["rev-parse", "HEAD"])?;
    if head == trunk || git_ok(root, ["merge-base", "--is-ancestor", &trunk, &head]) {
        return Ok(Synced { up_to_date: true, conflicts: Vec::new(), owned: 0, source, notes: Vec::new() });
    }
    // Before the merge, which makes them look like nobody's work.
    let already = if from.is_none() { crate::already::on_trunk(repo, root).map(|a| a.describe()) } else { None };
    let began = std::time::SystemTime::now();
    let owned = own_for(root, &trunk)?.folders.len();
    let done = || {
        let mut notes: Vec<String> = already.iter().cloned().collect();
        notes.extend(crate::already::describe_stale(&crate::already::stale_output(root, &head, "HEAD", began)));
        Ok(Synced { up_to_date: false, conflicts: Vec::new(), owned, source: source.clone(), notes })
    };
    // Nothing of its own: the wire simply moves up to trunk.
    if git_ok(root, ["merge-base", "--is-ancestor", &head, &trunk]) {
        if move_to(repo, root, &trunk).is_ok() {
            after_merge(repo, root);
            return done();
        }
    } else if let Merged::Clean(tree) = merge_in_store(root, &head, &trunk) {
        let message = format!("Merge {source} into this wire");
        if let Ok(commit) = git(root, ["commit-tree", &tree, "-p", &head, "-p", &trunk, "-m", message.as_str()]) {
            if move_to(repo, root, &commit).is_ok() {
                after_merge(repo, root);
                return done();
            }
        }
    }
    // Conflicts, uncommitted changes in the way, or an older Git: let
    // `git merge` do it and say what is wrong in its own terms.
    if git(root, ["merge", "--no-edit", &trunk]).is_ok() {
        return done();
    }
    let conflicts: Vec<String> = git(root, ["diff", "--name-only", "--diff-filter=U"])
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect();
    if conflicts.is_empty() {
        bail!(
            "the merge was refused: commit or discard your changes first, then run `xt sync` again{}",
            already.map(|a| format!("\n{a}")).unwrap_or_default()
        );
    }
    Ok(Synced { up_to_date: false, conflicts, owned, source, notes: already.into_iter().collect() })
}

/// Files that tell agents how to work here. When the main folder has them but
/// Git does not track them, a wire made from trunk would lack them, so they
/// are copied in.
pub const AGENT_FILES: [&str; 4] = [
    "AGENTS.md",
    ".mcp.json",
    // Antigravity's plugin, which starts the MCP server there.
    crate::setup::ANTIGRAVITY_MANIFEST,
    crate::setup::ANTIGRAVITY_MCP,
];

/// Make Git ignore `rel` everywhere in this repository, through its own
/// `info/exclude`, unless it already does. A copied file must never show up
/// as uncommitted work in a wire, or it would block removal and end up
/// committed by an agent's `git add -A`.
pub fn ignore_locally(repo: &Repo, rel: &str) -> Result<()> {
    let exclude = repo.common.join("info").join("exclude");
    let mut text = fs::read_to_string(&exclude).unwrap_or_default();
    // Written here before: no need to ask Git again.
    if text.lines().any(|l| l.trim() == format!("/{rel}")) {
        return Ok(());
    }
    if git_ok(&repo.main, ["check-ignore", "-q", "--", rel]) {
        return Ok(());
    }
    fs::create_dir_all(exclude.parent().unwrap())?;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!("# Crosstalk copies this untracked file into wires. To commit it, use `git add -f`.\n/{rel}\n"));
    crate::repo::atomic_write(&exclude, text).context("updating .git/info/exclude")
}

/// Which of `names` Git tracks in the worktree at `at`: one call for all.
fn tracked_among(at: &Path, names: &[&str]) -> Result<Vec<String>> {
    let mut args = vec!["ls-files", "--"];
    args.extend(names);
    Ok(git(at, args)?.lines().map(String::from).collect())
}

/// Store hashes in the worktree's private Git directory. A refresh can
/// replace an installed copy only while the wire has left it alone.
pub fn carry_agent_files(repo: &Repo, wire: &Path, refresh: bool, previous_instructions: Option<&[u8]>) -> Result<Vec<String>> {
    use sha2::{Digest, Sha256};
    let present: Vec<&str> = AGENT_FILES.into_iter().filter(|rel| repo.main.join(rel).is_file()).collect();
    if present.is_empty() {
        return Ok(Vec::new());
    }
    let in_main = tracked_among(&repo.main, &present)?;
    let in_wire = if refresh { tracked_among(wire, &present)? } else { Vec::new() };
    let manifest = git_dir(wire)?.join("xt-agent-files.json");
    let mut installed: std::collections::BTreeMap<String, String> =
        fs::read(&manifest).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    let hash = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    let mut written = Vec::new();
    for rel in present {
        let (from, to) = (repo.main.join(rel), wire.join(rel));
        if in_main.iter().any(|t| t == rel) || in_wire.iter().any(|t| t == rel) || (!refresh && to.exists()) {
            continue;
        }
        let bytes = fs::read(&from)?;
        if to.try_exists()? {
            if !to.is_file() || links::is_link(&to) {
                continue;
            }
            let current = fs::read(&to)?;
            if current == bytes {
                installed.insert(rel.to_string(), hash(&bytes));
                continue;
            }
            // Wires made before hashes were recorded can still be recognized
            // by an exact match with the managed file just replaced in main.
            let legacy_copy = rel == "AGENTS.md" && !installed.contains_key(rel)
                && previous_instructions == Some(current.as_slice());
            if !legacy_copy && installed.get(rel) != Some(&hash(&current)) {
                eprintln!("crosstalk: preserved {} because it differs from the last installed copy or is unmanaged", to.display());
                continue;
            }
        }
        ignore_locally(repo, rel)?;
        crate::repo::atomic_write(&to, &bytes).with_context(|| format!("copying {rel} into the wire"))?;
        installed.insert(rel.to_string(), hash(&bytes));
        written.push(rel.to_string());
    }
    if !installed.is_empty() {
        crate::repo::atomic_write(manifest, serde_json::to_vec(&installed)?)?;
    }
    Ok(written)
}

/// A worktree's private Git folder, read from its `.git` file.
pub fn git_dir(root: &Path) -> Result<PathBuf> {
    if let Ok(text) = fs::read_to_string(root.join(".git")) {
        if let Some(pointer) = text.strip_prefix("gitdir:") {
            let pointer = pointer.trim();
            let dir = if Path::new(pointer).is_absolute() { PathBuf::from(pointer) } else { root.join(pointer) };
            if dir.is_dir() {
                return Ok(dir);
            }
        }
    }
    Ok(PathBuf::from(git(root, ["rev-parse", "--absolute-git-dir"])?))
}

/// `git status --porcelain` for a wire, with `extra` options, as fast as it
/// can be had. A folder that is still a link shows the protected base, where
/// nothing can have changed, so Git is told to look only at the top-level
/// entries that are real. In a repository whose bulk sits in linked folders
/// that is several times quicker than looking at everything.
pub fn status(root: &Path, extra: &[&str]) -> Result<String> {
    let mut real: Vec<String> = Vec::new();
    let mut links_found = false;
    for entry in fs::read_dir(root).with_context(|| format!("reading {}", root.display()))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" {
            continue;
        }
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        if !is_file && links::is_link(&entry.path()) {
            links_found = true;
        } else {
            real.push(name);
        }
    }
    let plain = || {
        let mut args = vec!["status", "--porcelain", "--untracked-files=normal"];
        args.extend(extra);
        git(root, args)
    };
    if !links_found || real.len() > 400 {
        return plain();
    }
    // Names are names here, not patterns.
    let literal: [(&str, &std::ffi::OsStr); 1] = [("GIT_LITERAL_PATHSPECS", std::ffi::OsStr::new("1"))];
    let ask = |names: &[String]| -> Result<String> {
        if names.is_empty() {
            return Ok(String::new());
        }
        let mut args: Vec<&str> = vec!["status", "--porcelain", "--untracked-files=normal"];
        args.extend(extra);
        args.push("--");
        args.extend(names.iter().map(String::as_str));
        crate::git::git_env(root, args, &literal)
    };
    // A tracked top-level entry that was deleted is not in the folder any
    // more, so it would not be named. The commit's own list catches it.
    let (listed, tracked) = std::thread::scope(|s| {
        let tracked = s.spawn(|| git(root, ["ls-tree", "-z", "--name-only", "HEAD"]));
        (ask(&real), tracked.join().expect("listing tracked paths"))
    });
    let mut out = listed?;
    let gone: Vec<String> = tracked?
        .split('\0')
        .filter(|n| !n.is_empty() && !real.iter().any(|r| r == n) && fs::symlink_metadata(root.join(n)).is_err())
        .map(String::from)
        .collect();
    if !gone.is_empty() {
        let more = ask(&gone)?;
        if !more.is_empty() {
            if !out.is_empty() && !out.ends_with('\n') && !out.ends_with('\0') {
                out.push('\n');
            }
            out.push_str(&more);
        }
    }
    Ok(out)
}

/// Copy the gitignored files that `.worktreeinclude` lists, as Claude Code does.
fn copy_worktreeinclude(repo: &Repo, wire: &Path) -> Result<()> {
    carry_agent_files(repo, wire, false, None)?;
    // Claude Code keeps local settings per worktree on Windows, so the hooks
    // installed in the main folder have to travel with the wire.
    // Unmanaged, unignored settings would dirty a newly verified worktree.
    let local = ".claude/settings.local.json";
    if repo.main.join(local).is_file() && !wire.join(local).exists()
        && git_ok(wire, ["check-ignore", "-q", "--", local])
    {
        fs::create_dir_all(wire.join(".claude"))?;
        fs::copy(repo.main.join(local), wire.join(local))?;
    }
    let list = repo.main.join(".worktreeinclude");
    if !list.is_file() {
        return Ok(());
    }
    let candidates = git(
        &repo.main,
        ["ls-files", "-z", "--others", "--ignored", "--exclude-from=.worktreeinclude"],
    )?;
    let list: Vec<&str> = candidates.split('\0').filter(|l| !l.is_empty()).collect();
    if list.is_empty() {
        return Ok(());
    }
    // Only files Git itself ignores are copied; tracked files never are.
    let mut stdin = Vec::new();
    for rel in &list {
        stdin.extend_from_slice(rel.as_bytes());
        stdin.push(0);
    }
    let ignored = crate::git::git_stdin(&repo.main, ["check-ignore", "--stdin", "-z"], &stdin, &[]).unwrap_or_default();
    let cloner = Cloner::for_paths(&repo.main, wire);
    for rel in ignored.split('\0').filter(|l| !l.is_empty()) {
        let (from, to) = (repo.main.join(rel), wire.join(rel));
        if to.exists() || !from.is_file() {
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        cloner.clone_file(&from, &to)?;
    }
    Ok(())
}

#[derive(Default, Serialize)]
pub struct Owned {
    /// Linked folders that became real folders.
    pub folders: Vec<PathBuf>,
    /// Files cloned into them.
    pub files: u64,
}

/// Turn one linked folder into a real one: its files are cloned and its
/// sub-folders become links of their own.
fn split(link: &Path, out: &mut Owned) -> Result<()> {
    let target = links::target(link).with_context(|| format!("reading link {}", link.display()))?;
    links::remove(link)?;
    fs::create_dir(link)?;
    let cloner = Cloner::for_paths(&target, link);
    for entry in fs::read_dir(&target)? {
        let entry = entry?;
        let to = link.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            links::make(&to, &entry.path())?;
        } else if ty.is_file() {
            cloner.clone_file(&entry.path(), &to)?;
            out.files += 1;
        }
    }
    out.folders.push(link.to_path_buf());
    Ok(())
}

/// Make `rel` inside the wire at `root` writable: every link on the way to
/// it becomes a real folder. With `deep`, everything below it does too.
pub fn own(root: &Path, rel: &Path, deep: bool) -> Result<Owned> {
    let mut out = Owned::default();
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        let std::path::Component::Normal(part) = comp else { continue };
        let next = cur.join(part);
        if links::is_link(&next) {
            split(&next, &mut out)?;
        }
        if !next.exists() {
            break; // a new path: its parents are real now
        }
        cur = next;
    }
    // A hard link to the base is read-only: swap it for a private clone.
    if cur.is_file() && fsclone::is_protected(&cur) {
        Cloner::for_paths(&cur, &cur).privatise(&cur)?;
        out.files += 1;
    }
    if deep && cur.is_dir() {
        loop {
            let pending: Vec<PathBuf> = walkdir::WalkDir::new(&cur)
                .follow_links(false)
                .into_iter()
                .flatten()
                .filter(|e| e.path_is_symlink())
                .map(|e| e.into_path())
                .collect();
            if pending.is_empty() {
                break;
            }
            for link in pending {
                split(&link, &mut out)?;
            }
        }
        let cloner = Cloner::for_paths(&cur, &cur);
        // Many files: each becomes a private clone of its own, side by side.
        let files: Vec<PathBuf> = walkdir::WalkDir::new(&cur)
            .follow_links(false)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect();
        let done: Vec<bool> = files
            .par_iter()
            .map(|f| -> Result<bool> {
                match fsclone::is_protected(f) {
                    true => cloner.privatise(f).map(|_| true).map_err(Into::into),
                    false => Ok(false),
                }
            })
            .collect::<Result<_>>()?;
        out.files += done.iter().filter(|d| **d).count() as u64;
    }
    Ok(out)
}

/// Make each relative path in `paths` editable inside `root` (deeply when the
/// path exists, or shallowly for a not-yet-created file inside an existing
/// parent folder). Used by `xt wire new --own <path>` and MCP `wire_new`.
fn own_paths(root: &Path, paths: &[String]) -> Result<OwnedPaths> {
    let mut out = Vec::new();
    for rel in paths {
        let rel_path = Path::new(rel);
        let target = root.join(rel);
        let exists = fs::metadata(&target).is_ok();
        let deep = if exists {
            true
        } else {
            let parent_ok = rel_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .is_some_and(|p| fs::metadata(root.join(p)).is_ok());
            if !parent_ok {
                bail!("--own `{rel}` does not exist in the wire");
            }
            false
        };
        let done = own(root, rel_path, deep).with_context(|| format!("making `{rel}` editable"))?;
        out.push((rel.clone(), done));
    }
    Ok(out)
}

/// Top-level folders in `root` whose files are hard-linked (read-only in place)
/// to the shared base, excluding linked folders, `real` folders, and any
/// top-level folder already made editable via `--own`.
pub fn hard_linked_dirs(repo: &Repo, root: &Path, linked: &[String], full: bool, owned_paths: &[String]) -> Vec<String> {
    if !repo.cfg.hard || full {
        return Vec::new();
    }
    let mut dirs: Vec<String> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && !links::is_link(&e.path()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            !n.starts_with('.')
                && n != "target"
                && !linked.contains(n)
                && !repo.cfg.real.iter().any(|r| r.trim_matches('/') == n)
                && !owned_paths.iter().any(|p| p == n)
        })
        .collect();
    dirs.sort();
    dirs
}

/// The paths in the worktree at `root` that `pattern` names: a `*` or `?` in
/// a part stands for every folder there whose name fits. A folder that is
/// still a link is listed through the link.
fn expand(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::new()];
    for part in pattern.replace('\\', "/").split('/').filter(|p| !p.is_empty() && *p != ".") {
        if !part.contains(['*', '?']) {
            found.iter_mut().for_each(|dir| dir.push(part));
            continue;
        }
        let mut next = Vec::new();
        for dir in &found {
            let Ok(entries) = fs::read_dir(root.join(dir)) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_dir = fs::metadata(entry.path()).map(|m| m.is_dir()).unwrap_or(false);
                if is_dir && name != ".git" && crate::checks::name_matches(part.as_bytes(), name.as_bytes()) {
                    next.push(dir.join(name));
                }
            }
        }
        next.sort();
        found = next;
    }
    found
}

/// Make real the paths the repository lists as written to by programs
/// (`owned` in its configuration), in the worktree at `root`. A test that
/// writes beside its input in a linked folder would otherwise be refused,
/// with nothing to tell it why. A path that cannot be made real is reported
/// and never fails the wire.
pub fn own_listed(repo: &Repo, root: &Path) -> Owned {
    let mut total = Owned::default();
    for pattern in &repo.cfg.owned {
        let (pattern, deep) = match pattern.strip_suffix("/**") {
            Some(folder) => (folder, true),
            None => (pattern.as_str(), false),
        };
        for rel in expand(root, pattern) {
            // `own` goes as far as the path exists, so `deep` on a path that
            // is not there would take in the folder above it.
            let deep = deep && root.join(&rel).is_dir();
            match own(root, &rel, deep) {
                Ok(got) => {
                    total.files += got.files;
                    total.folders.extend(got.folders);
                }
                Err(e) => eprintln!("crosstalk: could not make {} writable: {e:#}", rel.display()),
            }
        }
    }
    total
}

/// Own every folder that merging or checking out `reference` would write to.
/// Make the files `git diff <spec>` names (old and new names of a rename
/// both) the wire's own, as [`own`] does for each.
pub fn own_diff(root: &Path, spec: &[String]) -> Result<Owned> {
    let mut args: Vec<&str> = vec!["diff", "--name-only", "--no-renames", "-z"];
    args.extend(spec.iter().map(String::as_str));
    let changed = git(root, args)?;
    let mut total = Owned::default();
    for file in changed.split('\0').filter(|l| !l.is_empty()) {
        let got = own(root, Path::new(file), false)?;
        total.files += got.files;
        total.folders.extend(got.folders);
    }
    Ok(total)
}

pub fn own_for(root: &Path, reference: &str) -> Result<Owned> {
    let changed = git(root, ["diff", "--name-only", "-z", &format!("HEAD...{reference}")])?;
    let mut total = Owned::default();
    for file in changed.split('\0').filter(|l| !l.is_empty()) {
        let got = own(root, Path::new(file), false)?;
        total.files += got.files;
        total.folders.extend(got.folders);
    }
    Ok(total)
}

/// Own what an earlier piece of work changed: a wire's, one that landed and
/// is gone, or a commit's. A generator writes the same files each time, and
/// this makes all of their folders real before it runs, in one step.
pub fn own_like(repo: &Repo, root: &Path, what: &str) -> Result<Owned> {
    let what = what.trim();
    let trunk = repo.trunk_commit()?;
    let live = repo.record(what).and_then(|rec| {
        let tip = crate::git::ref_commit(&repo.main, &format!("refs/heads/{}", rec.branch))?;
        let base = git(&repo.main, ["merge-base", &trunk, &tip]).ok()?;
        (base != tip).then_some((base, tip))
    });
    let landed = || {
        let records = crate::checks::records(repo);
        records.into_iter().rev().find(|r| r.wire == what && r.state == "landed").map(|r| (r.onto, r.commit))
    };
    let (from, to) = match live.or_else(landed) {
        Some(range) => range,
        None => {
            let commit = crate::git::resolve(&repo.main, &format!("{what}^{{commit}}"))
                .with_context(|| format!("`{what}` is no wire, no landing on record and no commit"))?;
            (format!("{commit}^1"), commit)
        }
    };
    own_diff(root, &[from, to])
}

fn norm(p: &Path) -> String {
    let p = crate::procs::long_name(p);
    let abs = std::path::absolute(&p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy().replace('/', "\\");
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s).trim_end_matches('\\').to_string();
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s.replace('\\', "/")
    }
}

/// The wire that contains `path`, and the path relative to it. Compared by
/// name only, because a path under a link resolves into the base.
pub fn locate(repo: &Repo, path: &Path) -> Option<(PathBuf, PathBuf)> {
    let long = crate::procs::long_name(path);
    let abs = std::path::absolute(&long).unwrap_or_else(|_| long.to_path_buf());
    let raw = abs.to_string_lossy().replace('/', "\\");
    let raw = raw.strip_prefix(r"\\?\").unwrap_or(&raw).trim_end_matches('\\');
    let wanted = if cfg!(windows) { raw.to_lowercase() } else { raw.replace('\\', "/") };
    for rec in repo.records() {
        let root = norm(&rec.path);
        if wanted == root {
            return Some((rec.path, PathBuf::new()));
        }
        let sep = if cfg!(windows) { '\\' } else { '/' };
        if let Some(rest) = wanted.strip_prefix(&format!("{root}{sep}")) {
            // Preserve letter case from `raw` when its byte layout matches.
            let tail = raw
                .len()
                .checked_sub(rest.len())
                .filter(|&at| raw.is_char_boundary(at))
                .map(|at| &raw[at..])
                .filter(|t| t.eq_ignore_ascii_case(rest))
                .unwrap_or(rest);
            return Some((rec.path, PathBuf::from(tail)));
        }
    }
    None
}

/// Say what a wire is for, in 8 to 32 words.
pub fn describe(repo: &Repo, name: &str, text: &str) -> Result<WireRecord> {
    let text = crate::repo::check_description(text)?;
    let mut rec = repo
        .records()
        .into_iter()
        .find(|r| r.name == name)
        .with_context(|| format!("there is no wire called `{name}`"))?;
    rec.description = text;
    rec.described = true;
    repo.save_record(&rec)?;
    let _ = crate::web::write(repo);
    Ok(rec)
}

/// Register a worktree that something else created.
pub fn adopt(repo: &Repo, path: &Path) -> Result<WireRecord> {
    let all = worktrees(&repo.main)?;
    let found = all
        .iter()
        .find(|w| same_path(&w.path, path))
        .with_context(|| format!("{} is not a worktree of this repository", path.display()))?;
    if same_path(&found.path, &repo.main) {
        bail!("the main folder is not a wire");
    }
    if let Some(rec) = repo.records().into_iter().find(|r| same_path(&r.path, &found.path)) {
        return Ok(rec);
    }
    let name = found
        .path
        .file_name()
        .map(|n| n.to_string_lossy().replace('+', "/"))
        .context("worktree has no folder name")?;
    let record = WireRecord {
        name,
        path: found.path.clone(),
        branch: found.branch.clone().unwrap_or_else(|| "(detached)".into()),
        base: found.head.clone(),
        created_unix: now_unix(),
        adopted: true,
        stats: None,
        create_ms: None,
        linked: Vec::new(),
        from: None,
        remove_when_free: None,
        remove_options: None,
        removing: None,
        description: String::new(),
        described: false,
        author: None,
        checks: Vec::new(),
        scratch: Vec::new(),
        ready: None,
        seeded: None,
        no_seed: false,
    };
    repo.save_record(&record)?;
    Ok(record)
}

/// Where tools other than Crosstalk keep worktrees they made and may delete
/// on their own, as Claude Code does when a session is archived.
const TOOL_ROOTS: [(&str, &str); 3] =
    [(".claude\\worktrees", "Claude Code"), (".codex\\worktrees", "Codex"), (".cursor\\worktrees", "Cursor")];

/// The tool whose own worktree folder `path` is in, if any. Wires that
/// Crosstalk makes in Claude Code's folder are Crosstalk's own.
pub fn tool_owning(repo: &Repo, path: &Path) -> Option<&'static str> {
    let folded = crate::procs::fold(path);
    if crate::procs::within(&folded, &crate::procs::fold(&repo.cfg.wires_root)) {
        return None;
    }
    TOOL_ROOTS.iter().find(|(root, _)| folded.contains(&format!("\\{root}\\"))).map(|(_, tool)| *tool)
}

/// What moving an adopted worktree onto the wires' volume did, or would do.
#[derive(Serialize)]
pub struct Migrated {
    pub from: PathBuf,
    pub to: PathBuf,
    pub branch: Option<String>,
    /// Uncommitted files carried over.
    pub carried: usize,
    /// Ignored files copied over, by the keep list.
    pub kept: Vec<String>,
    /// Ignored files left behind, deleted with the old folder.
    pub left: Vec<String>,
    /// Why the old folder is still there, when it is.
    pub old_left: Option<String>,
    pub dry_run: bool,
}

pub fn describe_migrated(m: &Migrated) -> String {
    let verb = if m.dry_run { "Would move" } else { "Moved" };
    let mut out = format!("{verb} {} to {}", m.from.display(), m.to.display());
    match &m.branch {
        Some(b) => out.push_str(&format!(", on branch {}\n", b.trim_start_matches("refs/heads/"))),
        None => out.push_str(", at its commit (no branch)\n"),
    }
    if m.carried > 0 {
        out.push_str(&format!(
            "  {} uncommitted file(s) {}carried over: saved first as a checkpoint, then put back unstaged.\n",
            m.carried,
            if m.dry_run { "would be " } else { "" }
        ));
    }
    if !m.kept.is_empty() {
        out.push_str(&format!("  Copied over by the keep list: {}.\n", name_some(&m.kept)));
    }
    if !m.left.is_empty() {
        out.push_str(&format!(
            "  Ignored by Git and not on the keep list, so {}: {}. Add `--keep <pattern>` to carry some over.\n",
            if m.dry_run { "they would be deleted with the old folder" } else { "deleted with the old folder" },
            name_some(&m.left)
        ));
    }
    match (&m.old_left, m.dry_run) {
        (_, true) => out.push_str("  The new wire shares blocks with the base; the old folder is removed.\n"),
        (Some(why), false) => out.push_str(&format!("  The old folder could not be removed: {why}\n")),
        (None, false) => out.push_str("  The old folder was removed. The new wire shares blocks with the base.\n"),
    }
    out
}

/// Move an adopted worktree onto the wires' volume as a wire of its own, so
/// that it shares disk blocks like the others: same branch, its uncommitted
/// work carried over, and the ignored files the keep list names copied. The
/// old folder is removed at the end. Refuses while anything uses it.
pub fn migrate(repo: &Repo, name: &str, keep: &[String], dry_run: bool) -> Result<Migrated> {
    let (w, rec) = find_worktree(repo, name)?;
    let rec = rec.with_context(|| format!("`{name}` is not registered: `xt adopt {}` first", w.path.display()))?;
    if !rec.adopted {
        bail!("`{}` is a wire Crosstalk made already; only an adopted worktree is moved", rec.name);
    }
    let to = repo.cfg.wires_root.join(dir_name(&rec.name));
    if to.exists() {
        bail!("{} already exists", to.display());
    }
    let options = DropOptions { keep: keep.to_vec(), scratch: Some(false), allow_large_keep: true, ..DropOptions::default() };
    let plan = plan_for(repo, &w, &Some(rec.clone()), &options)?;
    let mut out = Migrated {
        from: w.path.clone(),
        to: to.clone(),
        branch: w.branch.clone(),
        carried: plan.uncommitted,
        kept: plan.kept.clone(),
        left: plan.ignored.clone(),
        old_left: None,
        dry_run,
    };
    if dry_run {
        return Ok(out);
    }
    if let Some(who) = &plan.in_use_by {
        bail!("{} is in use: {who}. Close it first; nothing was moved.", w.path.display());
    }
    // The uncommitted work, saved where it survives whatever happens next.
    let saved = match plan.uncommitted {
        0 => None,
        _ => Some(crate::checkpoint::save(repo, &w.path, &rec.name)?.context("nothing to save")?),
    };
    // A branch may be checked out in one worktree only: let go of it here.
    let branch = w.branch.as_deref().map(|b| b.trim_start_matches("refs/heads/").to_string());
    if branch.is_some() {
        git(&w.path, ["checkout", "--quiet", "--detach"]).context("detaching the old worktree from its branch")?;
    }
    let give_back = || {
        if let Some(b) = &branch {
            let _ = git(&w.path, ["symbolic-ref", "HEAD", &format!("refs/heads/{b}")]);
        }
    };
    let made = match materialize(repo, &to, &w.head, None, false, false, true) {
        Ok(m) => m,
        Err(e) => {
            give_back();
            return Err(e.context("nothing was moved"));
        }
    };
    let filled = (|| -> Result<()> {
        if let Some(b) = &branch {
            // Same commit as the branch's tip: nothing in the tree changes.
            git(&to, ["symbolic-ref", "HEAD", &format!("refs/heads/{b}")])?;
        }
        own_listed(repo, &to);
        if saved.is_some() {
            crate::checkpoint::restore(repo, &to, &rec.name)?;
        }
        for rel in &plan.kept {
            let rel = rel.trim_end_matches('/');
            let (from, dest) = (w.path.join(rel), to.join(rel));
            if let Some(parent) = dest.parent() {
                own(&to, Path::new(rel).parent().unwrap_or(Path::new("")), false)?;
                fs::create_dir_all(parent)?;
            }
            match from.is_dir() {
                true => fsclone::clone_tree(&from, &dest, &Cloner::for_paths(&from, &dest), &|_, _| true).map(|_| ())?,
                false => fs::copy(&from, &dest).map(|_| ())?,
            }
        }
        Ok(())
    })();
    if let Err(e) = filled {
        dematerialize(repo, &to);
        give_back();
        return Err(e.context("nothing was moved; the old worktree is as it was"));
    }
    // What the keep list did not carry over, the seed list may have.
    let seeded = crate::seed::fill(repo, &to);
    let mut record = WireRecord {
        name: rec.name.clone(),
        path: to.clone(),
        branch: branch.clone().unwrap_or_else(|| "(detached)".into()),
        base: made.base_commit,
        created_unix: rec.created_unix,
        adopted: false,
        stats: Some(made.stats),
        create_ms: None,
        linked: made.linked,
        from: None,
        remove_when_free: None,
        remove_options: None,
        removing: None,
        description: rec.description.clone(),
        described: rec.described,
        author: rec.author.clone(),
        checks: rec.checks.clone(),
        scratch: rec.scratch.clone(),
        ready: None,
        seeded: rec.seeded.clone(),
        no_seed: false,
    };
    crate::seed::mark(&mut record, &seeded);
    if let Some(author) = &record.author {
        author.seed_wire(repo, name);
    }
    repo.save_record(&record)?;
    out.old_left = remove_worktree(repo, &w.path).err().map(|e| format!("{e:#}"));
    Ok(out)
}

#[derive(Serialize)]
pub struct Listed {
    pub name: String,
    pub path: PathBuf,
    pub branch: String,
    /// "wire", "adopted" or "unregistered".
    pub kind: &'static str,
    pub locked: bool,
}

/// Every worktree of the repository except the main folder.
pub fn list(repo: &Repo) -> Result<Vec<Listed>> {
    let records = repo.records();
    let mut out = Vec::new();
    // Crosstalk's own worktrees: the gate lane and the trunk-check folder.
    let own = crate::procs::fold(&repo.cfg.xt_dir);
    for w in worktrees(&repo.main)? {
        if same_path(&w.path, &repo.main) || crate::procs::within(&crate::procs::fold(&w.path), &own) {
            continue;
        }
        let rec = records.iter().find(|r| same_path(&r.path, &w.path));
        out.push(Listed {
            name: rec.map(|r| r.name.clone()).unwrap_or_else(|| {
                w.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
            }),
            branch: w.branch.clone().unwrap_or_else(|| "(detached)".into()),
            kind: match rec {
                Some(r) if r.adopted => "adopted",
                Some(_) => "wire",
                None => "unregistered",
            },
            locked: w.locked,
            path: w.path,
        });
    }
    Ok(out)
}

fn find_worktree(repo: &Repo, name_or_path: &str) -> Result<(Worktree, Option<WireRecord>)> {
    let records = repo.records();
    let all = worktrees(&repo.main)?;
    let wanted_dir = dir_name(name_or_path);
    for w in all {
        if same_path(&w.path, &repo.main) {
            continue;
        }
        let rec = records.iter().find(|r| same_path(&r.path, &w.path)).cloned();
        let by_name = rec.as_ref().map(|r| r.name == name_or_path).unwrap_or(false);
        let by_dir = w.path.file_name().map(|n| n.to_string_lossy() == wanted_dir).unwrap_or(false);
        if by_name || by_dir || same_path(&w.path, Path::new(name_or_path)) {
            return Ok((w, rec));
        }
    }
    bail!("no wire called `{name_or_path}`")
}

/// True when any process has the folder or anything inside it open: a working
/// folder at any depth, or an open file. Nothing is changed. Windows is asked
/// to move the folder onto its own parent, which can never happen, and the
/// reason it gives tells the two cases apart: a folder in use is refused for
/// being in use before the clash of names is looked at. This is the same test
/// a real removal meets, so a preview and the removal agree.
pub fn is_in_use(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        const ACCESS_DENIED: i32 = 5;
        const SHARING_VIOLATION: i32 = 32;
        const ALREADY_EXISTS: i32 = 183;
        let Some(parent) = path.parent().filter(|p| p.is_dir()) else { return is_working_folder(path) };
        let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain(std::iter::once(0)).collect() };
        let (from, onto) = (wide(path), wide(parent));
        // No flags: an existing target is never replaced.
        if unsafe { MoveFileExW(from.as_ptr(), onto.as_ptr(), 0) } != 0 {
            return false;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(ACCESS_DENIED) | Some(SHARING_VIOLATION) => true,
            Some(ALREADY_EXISTS) => false,
            // An answer this test does not know: fall back to the narrower one.
            _ => is_working_folder(path),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// A process that is using a wire, named the way people need to judge it: a
/// watcher left behind by an agent that has finished and another agent's
/// live work look the same without who started it and whether that has ended.
#[derive(Serialize, Clone, Debug)]
pub struct Holder {
    pub pid: u32,
    /// The program's file name, such as `tail.exe`.
    pub program: String,
    /// The command it was started with, shortened.
    pub command: Option<String>,
    /// When it started, in seconds since 1970.
    pub started_unix: Option<u64>,
    /// The process that started it.
    pub parent: u32,
    /// Whatever started it has ended, so nothing is waiting for what it does.
    pub orphan: bool,
    /// How it uses the wire: works in it, runs a program from it, holds a
    /// file in it open, or names it in its command line.
    pub how: Vec<String>,
    /// `--stop-orphans` stops it: its starter has ended, and it works in the
    /// wire or only reads (`tail -f`, `grep`, a `sleep` loop).
    pub stoppable: bool,
    /// The agent session it belongs to (its `XT_SESSION`, or the
    /// `CLAUDE_CODE_SESSION_ID` Claude Code gave it), when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Whether that session's agent program is known to have ended.
    #[serde(skip)]
    pub session_ended: bool,
    /// Whether the process that started it still runs (it can be an orphan
    /// all the same, when that is a shell whose own starter has ended).
    #[serde(skip)]
    pub parent_running: bool,
    /// A desktop program a person keeps open, such as "a file browser" or
    /// "an editor" (see `procs::desktop_kind`). Never stopped by xt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desktop: Option<String>,
    /// A desktop program that only holds folders open, to show or watch
    /// them: not anyone's work. The wire still cannot be removed while it
    /// does, but closing that window (or pointing it elsewhere) is safe.
    pub harmless: bool,
    /// Part of the command that is asking: this xt, the shell and agent that
    /// ran it, and what shares its pipeline (`xt status | head`). Not
    /// somebody else's use of the wire, and never stopped.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
    /// A live process it was started with, in the same folder: the command
    /// it is part of, such as the other side of a pipe. Git Bash starts the
    /// programs of a pipeline (`xt build ... | grep ... | head`) through a
    /// shell that ends at once, so without this they look left over while
    /// the command still waits for them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_with: Option<Companion>,
}

/// The live process a holder was started with: see [`Holder::started_with`].
#[derive(Serialize, Clone, Debug)]
pub struct Companion {
    pub pid: u32,
    pub program: String,
}

impl Holder {
    /// One line for people.
    pub fn describe(&self) -> String {
        let program = match &self.desktop {
            Some(kind) => format!("{} ({kind})", self.program),
            None => self.program.clone(),
        };
        let mut out = format!("pid {} {program}", self.pid);
        if !self.how.is_empty() {
            out.push_str(&format!(": {}", self.how.join(", ")));
        }
        if self.harmless {
            // Who started a desktop program, and whether that has ended (a
            // file browser's starter always has), says nothing here.
            out.push_str("; a window showing or watching the folder, not an agent's work: closing it is safe");
            return out;
        }
        if let Some(command) = &self.command {
            out.push_str(&format!("; `{command}`"));
        }
        if self.own {
            out.push_str("; part of the command that is asking");
            return out;
        }
        if let Some(session) = &self.session {
            let mine = crate::procs::my_session().is_some_and(|s| s == *session);
            out.push_str(&format!(
                "; agent session {}{}",
                crate::slots::short_session(session),
                match (mine, self.session_ended) {
                    (true, _) => " (this session)",
                    (false, true) => " (another session, which has ended)",
                    (false, false) => " (another session: do not stop it)",
                }
            ));
        }
        let started = self
            .started_unix
            .map(|s| format!("started {} ago", crate::checks::ago(now_unix().saturating_sub(s))))
            .unwrap_or_else(|| "started".to_string());
        if let Some(with) = &self.started_with {
            out.push_str(&format!(
                "; {started} with pid {} ({}), which is still running: part of the same command (the other side of a pipe, say)",
                with.pid, with.program
            ));
            return out;
        }
        match (self.parent, self.orphan, self.desktop.is_some()) {
            (0, _, _) => {}
            (_, _, true) => out.push_str(&format!("; {started}; a desktop program a person keeps open, not an agent")),
            (parent, true, false) if self.parent_running => {
                out.push_str(&format!("; {started} by pid {parent}, a shell whose own starter has ended"))
            }
            (parent, true, false) => out.push_str(&format!("; {started} by pid {parent}, which has ended")),
            (parent, false, false) => out.push_str(&format!("; {started} by pid {parent}, which is still running")),
        }
        out
    }
}

/// How hard to look for who is using a wire.
#[derive(Clone, Copy)]
enum Look {
    /// Working folders and programs only.
    Quick,
    /// Open files and command lines too, when nobody was named otherwise.
    IfUnknown,
    /// Everything.
    Full,
}

/// Why a wire counts as in use, and who uses it.
#[derive(Serialize, Clone, Debug, Default)]
pub struct InUse {
    /// In a few words, without the processes.
    pub why: String,
    pub holders: Vec<Holder>,
}

impl InUse {
    /// Only desktop windows hold it, and only by its folders: nobody's work.
    pub fn harmless(&self) -> bool {
        !self.holders.is_empty() && self.holders.iter().all(|h| h.harmless)
    }

    /// Without the processes of the command that is asking, or `None` when
    /// nothing else uses the wire: what `xt status` shows, since its own
    /// shell and pipeline are not news to whoever ran it.
    pub fn without_this_command(mut self) -> Option<InUse> {
        if self.holders.is_empty() {
            return Some(self);
        }
        self.holders.retain(|h| !h.own);
        (!self.holders.is_empty()).then_some(self)
    }

    /// The reason with every process that could be named, on one line.
    pub fn describe(&self) -> String {
        match self.holders.is_empty() {
            true => self.why.clone(),
            false => format!("{}: {}", self.why, self.holders.iter().map(Holder::describe).collect::<Vec<_>>().join("; ")),
        }
    }
}

/// Who is using the wires: one look at the machine's processes, good for
/// every wire asked about.
///
/// The folder test below ([`is_in_use`]) says whether anything has the wire
/// open; the rest says who. A process is found by where it is working, the
/// program it runs, the files it holds open (from the machine's handle table,
/// looked at only when a wire is in use and once for all of them), and the
/// paths its command line names, in Windows, Git Bash, Cygwin and WSL
/// spellings.
///
/// The folder test cannot see a process that went into a wire through a
/// linked folder, because Windows hands it a folder of the shared base and
/// nothing of the wire stays open. Such a process is found by where it says
/// it is working. A program started from PowerShell or cmd names the wire's
/// own path. One started from Git Bash names the base folder instead, so it
/// is matched to a wire through the process that started it; when that fails
/// too, every wire linking that folder counts as in use, since the process
/// may be in any of them.
pub struct Users {
    procs: Vec<crate::procs::Proc>,
    /// Every worktree but the main folder, folded.
    wires: Vec<String>,
    /// Where the bases are, folded.
    bases: String,
    /// This process and the ones that started it, which name a wire in their
    /// command line without using it: `bash -c "xt wire drop <path>"`.
    mine: Vec<u32>,
    /// Files open under any worktree, looked up the first time it is needed.
    open: std::sync::OnceLock<Vec<(u32, String)>>,
    /// Crosstalk's state folder, where sessions' agent programs are recorded.
    state: PathBuf,
    /// Crosstalk's own waits to remove a wire, and what they run: see
    /// [`removals`]. Removing the wire is all they are there for, so they do
    /// not use it.
    ours: std::collections::HashSet<u32>,
}

/// The processes of Crosstalk's own waits to remove a wire (`xt wire drop
/// <name> --waiting`, which a plug or `--when-free` leaves running; before
/// 0.11.1 started as `--when-free`), and every process they started, such as
/// the `git status` each runs in the wire before removing it.
fn removals(procs: &[crate::procs::Proc]) -> std::collections::HashSet<u32> {
    let waits = |p: &crate::procs::Proc| {
        let name = p.name.to_lowercase();
        name.strip_suffix(".exe").unwrap_or(&name) == "xt"
            && p.command.as_deref().is_some_and(|c| {
                let c = c.to_lowercase();
                c.contains(" wire drop ") && (c.contains(" --waiting") || c.contains(" --when-free"))
            })
    };
    let mut ours: std::collections::HashSet<u32> = procs.iter().filter(|p| waits(p)).map(|p| p.pid).collect();
    // Their children, and theirs. A child is younger than its parent; an
    // older process is one that was given a number used before.
    loop {
        let children: Vec<u32> = procs
            .iter()
            .filter(|p| !ours.contains(&p.pid) && ours.contains(&p.parent))
            .filter(|p| {
                let parent = procs.iter().find(|q| q.pid == p.parent).and_then(|q| q.started);
                !matches!((parent, p.started), (Some(a), Some(b)) if a > b + 1)
            })
            .map(|p| p.pid)
            .collect();
        if children.is_empty() {
            return ours;
        }
        ours.extend(children);
    }
}

// The Windows snapshot gives a numeric parent ID even after that
// process has exited. Never exempt a wire user on the strength of a
// missing, unverified or chronologically impossible parent link.
fn command_chain(procs: &[crate::procs::Proc], caller: u32) -> Vec<u32> {
    let mut chain = vec![caller];
    let mut at = caller;
    for _ in 0..32 {
        let Some(child) = procs.iter().find(|p| p.pid == at) else { break };
        if child.parent == 0 || chain.contains(&child.parent) {
            break;
        }
        let Some(parent) = procs.iter().find(|p| p.pid == child.parent) else { break };
        if !matches!((parent.started, child.started), (Some(p), Some(c)) if p <= c) {
            break;
        }
        at = parent.pid;
        chain.push(at);
    }
    chain
}

impl Users {
    pub fn look(repo: &Repo) -> Users {
        let main = crate::procs::fold(&repo.main);
        let procs = crate::procs::list();
        let mine = command_chain(&procs, std::process::id());
        Users {
            ours: removals(&procs),
            procs,
            wires: crate::git::worktrees(&repo.main)
                .unwrap_or_default()
                .iter()
                .map(|w| crate::procs::fold(&w.path))
                .filter(|w| *w != main)
                .collect(),
            bases: crate::procs::fold(&repo.cfg.xt_dir.join("base")),
            mine,
            open: std::sync::OnceLock::new(),
            state: repo.state.clone(),
        }
    }

    fn open_files(&self) -> &[(u32, String)] {
        self.open.get_or_init(|| {
            let _t = crate::trace::span("open files");
            crate::procs::open_under(&self.wires)
        })
    }

    /// The wire, other than `not`, that a process or one of the processes
    /// that led to it is working in.
    fn came_from_another_wire(&self, proc: &crate::procs::Proc, not: &str) -> bool {
        let mut at = Some(proc);
        for _ in 0..32 {
            let Some(p) = at else { break };
            if let Some(cwd) = &p.cwd {
                if self.wires.iter().any(|w| w != not && crate::procs::within(cwd, w)) {
                    return true;
                }
            }
            at = self.procs.iter().find(|q| q.pid == p.parent && q.pid != p.pid);
        }
        false
    }

    /// A holder for `proc`, with nothing said yet about how it holds.
    fn holder(&self, pid: u32) -> Holder {
        match self.procs.iter().find(|p| p.pid == pid) {
            Some(p) => {
                let orphan = crate::procs::is_orphan(p, &self.procs);
                let session = crate::procs::session_of(pid);
                let session_ended = session
                    .as_deref()
                    .is_some_and(|s| crate::ident::session_running(&self.state, s, &self.procs) == Some(false));
                Holder {
                    pid,
                    program: p.name.clone(),
                    command: p.command.as_ref().map(|c| {
                        let one: String = c.split_whitespace().collect::<Vec<_>>().join(" ");
                        match one.chars().count() > 100 {
                            true => one.chars().take(100).collect::<String>() + "...",
                            false => one,
                        }
                    }),
                    started_unix: p.started,
                    parent: p.parent,
                    orphan,
                    how: Vec::new(),
                    stoppable: false,
                    session,
                    session_ended,
                    parent_running: crate::procs::parent_running(p, &self.procs),
                    desktop: crate::procs::desktop_kind(p).map(String::from),
                    harmless: false,
                    own: false,
                    started_with: None,
                }
            }
            // Ended between the two looks.
            None => Holder {
                pid,
                program: "(ended)".into(),
                command: None,
                started_unix: None,
                parent: 0,
                orphan: false,
                how: Vec::new(),
                stoppable: false,
                session: None,
                session_ended: false,
                parent_running: false,
                desktop: None,
                harmless: false,
                own: false,
                started_with: None,
            },
        }
    }

    /// A process that is not left over, started within two seconds of `p`
    /// in the same folder, of `p`'s session when `p` has one, and not a
    /// window a person keeps open: what `p` was started with as one command.
    /// The programs of a pipeline start together in the folder the command
    /// runs in, while a watcher left behind started earlier or later than
    /// anything still running there.
    fn live_companion(&self, p: &crate::procs::Proc, session: Option<&str>) -> Option<&crate::procs::Proc> {
        let (cwd, started) = (p.cwd.as_ref()?, p.started?);
        self.procs.iter().find(|q| {
            q.pid != p.pid
                && q.cwd.as_ref() == Some(cwd)
                && q.started.is_some_and(|s| s.abs_diff(started) <= 2)
                && crate::procs::desktop_kind(q).is_none()
                && !crate::procs::is_orphan(q, &self.procs)
                && session.is_none_or(|s| crate::procs::session_of(q.pid).as_deref() == Some(s))
        })
    }

    /// Whether `p` belongs to the command that is asking: one of the
    /// processes that led to this one, or one started with it (within two
    /// seconds), in the same folder, and of no other session: the other
    /// side of a pipe. Who started it does not say, and neither does its
    /// session: Git Bash starts its own programs (`head`, `tail`, `grep`)
    /// through a shell that ends at once, which makes them look like
    /// orphans, and their variables cannot be read from outside.
    fn of_this_command(&self, p: &crate::procs::Proc, session: Option<&str>, my_session: Option<&str>) -> bool {
        if self.mine.contains(&p.pid) {
            return true;
        }
        let Some(me) = self.procs.iter().find(|q| q.pid == std::process::id()) else { return false };
        let together = matches!((me.started, p.started), (Some(a), Some(b)) if a.abs_diff(b) <= 2);
        together && p.cwd.is_some() && p.cwd == me.cwd && (session.is_none() || session == my_session)
    }

    /// Everyone who uses the wire at `root` (folded) in a way that can be
    /// seen: working folder, program, and, with `deep`, open files and the
    /// command line.
    fn holders(&self, wire: &Path, root: &str, deep: bool) -> Vec<Holder> {
        use crate::procs::within;
        let me = std::process::id();
        let inside = |path: &str| -> String {
            match path[root.len()..].trim_start_matches('\\') {
                "" => "the wire itself".to_string(),
                rest => rest.replace('\\', "/"),
            }
        };
        let mut out: Vec<Holder> = Vec::new();
        // Processes that hold a file open, not only folders.
        let mut hold_files: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        let note = |out: &mut Vec<Holder>, pid: u32, how: String| {
            if let Some(h) = out.iter_mut().find(|h| h.pid == pid) {
                if !h.how.contains(&how) {
                    h.how.push(how);
                }
            } else {
                let mut h = self.holder(pid);
                h.how.push(how);
                out.push(h);
            }
        };
        for p in self.procs.iter().filter(|p| p.pid != me && !self.ours.contains(&p.pid)) {
            if let Some(exe) = p.exe.as_deref().filter(|e| within(e, root)) {
                note(&mut out, p.pid, format!("runs {}", inside(exe)));
            }
            if let Some(cwd) = p.cwd.as_deref().filter(|c| within(c, root)) {
                note(&mut out, p.pid, format!("works in {}", inside(cwd)));
            }
        }
        if deep {
            // Compared folded, shown as Windows spells them.
            let mut files: Vec<(u32, String, &str)> = self
                .open_files()
                .iter()
                .map(|(pid, path)| (*pid, crate::procs::fold(Path::new(path)), path.as_str()))
                .filter(|(pid, folded, _)| *pid != me && !self.ours.contains(pid) && within(folded, root))
                .filter(|(pid, folded, _)| {
                    // A working folder is an open handle too; it is named already.
                    !self.procs.iter().any(|p| p.pid == *pid && p.cwd.as_deref() == Some(folded.as_str()))
                })
                .collect();
            files.sort();
            for pid in files.iter().map(|(pid, _, _)| *pid).collect::<std::collections::BTreeSet<u32>>() {
                let mine: Vec<String> = files
                    .iter()
                    .filter(|(p, _, _)| *p == pid)
                    .map(|(_, _, path)| {
                        let shown = match path.get(..root.len()).filter(|p| p.eq_ignore_ascii_case(root)).and_then(|_| path.get(root.len()..)) {
                            Some(rest) if !rest.trim_start_matches('\\').is_empty() => {
                                rest.trim_start_matches('\\').replace('\\', "/")
                            }
                            _ => {
                                let folded = crate::procs::fold(Path::new(path));
                                let rest = folded.strip_prefix(root).unwrap_or("").trim_start_matches('\\');
                                if rest.is_empty() { "the wire itself".to_string() } else { rest.replace('\\', "/") }
                            }
                        };
                        // A folder ends with `/`, as Git shows one.
                        let folder = Path::new(path).is_dir();
                        if !folder {
                            hold_files.insert(pid);
                        }
                        match folder && shown != "the wire itself" {
                            true => format!("{shown}/"),
                            false => shown,
                        }
                    })
                    .collect();
                let how = match mine.len() {
                    1 => format!("holds {} open", mine[0]),
                    n if n <= 3 => format!("holds open: {}", mine.join(", ")),
                    n => format!("holds open: {} and {} more", mine[..3].join(", "), n - 3),
                };
                note(&mut out, pid, how);
            }
            for p in self.procs.iter().filter(|p| !self.mine.contains(&p.pid) && !self.ours.contains(&p.pid)) {
                let Some(command) = &p.command else { continue };
                let folded = command.to_lowercase().replace('/', "\\");
                if crate::procs::names_path(&folded, root) {
                    note(&mut out, p.pid, "names the wire in its command line".to_string());
                }
            }
        }
        let my_session = crate::procs::my_session();
        for h in &mut out {
            let works_here = h.how.iter().any(|w| w.starts_with("works in") || w.starts_with("runs "));
            let proc = self.procs.iter().find(|p| p.pid == h.pid);
            let reads = proc.is_some_and(crate::procs::only_reads);
            let stem = h.program.to_lowercase();
            let stem = stem.strip_suffix(".exe").unwrap_or(&stem);
            let interactive_terminal = matches!(
                stem,
                "windowsterminal" | "conhost" | "openconsole" | "mintty" | "wezterm-gui" | "alacritty" | "kitty"
            );
            // Another session's process is left alone unless that session's
            // agent program is known to have ended.
            let another_session = h.session.as_deref().is_some_and(|s| my_session.as_deref() != Some(s)) && !h.session_ended;
            // Standing in the wire, or naming it, is all the asking command
            // does there. One of its processes that holds a file open or runs
            // a program from the wire uses it like anybody else.
            let stands = h.how.iter().all(|w| w.starts_with("works in") || w.starts_with("names the wire"));
            h.own = stands && proc.is_some_and(|p| self.of_this_command(p, h.session.as_deref(), my_session.as_deref()));
            // Something still waits for one that was started with a live
            // process: it is part of that one's command, not left over.
            if h.orphan && !h.own {
                if let Some(q) = proc.and_then(|p| self.live_companion(p, h.session.as_deref())) {
                    h.started_with = Some(Companion { pid: q.pid, program: q.name.clone() });
                    h.orphan = false;
                }
            }
            // Never stop a person's window, an interactive terminal, a process
            // of another agent session that is still running, or a part of
            // the command that is asking.
            h.stoppable = h.orphan
                && (works_here || reads)
                && h.desktop.is_none()
                && !interactive_terminal
                && !another_session
                && !h.own;
            h.harmless = h.desktop.is_some()
                && !hold_files.contains(&h.pid)
                && !h.how.is_empty()
                && h.how.iter().all(|w| w.starts_with("holds "));
        }
        let _ = wire;
        out
    }

    /// Why the wire counts as in use, and who uses it, or `None` when nothing
    /// is using it.
    pub fn of(&self, wire: &Path) -> Option<InUse> {
        self.check(wire, Look::Full)
    }

    /// As [`Users::of`], looking for open files and command lines only when
    /// nobody can be named otherwise: what `xt status` needs, cheaply.
    pub fn of_named(&self, wire: &Path) -> Option<InUse> {
        self.check(wire, Look::IfUnknown)
    }

    /// As [`Users::of`], without looking for open files and command lines:
    /// whether the wire is in use is the same, the names may be fewer.
    pub fn of_quickly(&self, wire: &Path) -> Option<InUse> {
        self.check(wire, Look::Quick)
    }

    fn check(&self, wire: &Path, look: Look) -> Option<InUse> {
        use crate::procs::within;
        let root = crate::procs::fold(wire);
        // A program started from a file in the wire, such as a build server
        // out of its `target` folder, keeps that file from being deleted
        // while leaving the folder free to be renamed, so the folder test
        // does not see it.
        let quick = self.holders(wire, &root, false);
        if quick.iter().any(|h| h.how.iter().any(|w| w.starts_with("runs "))) {
            return Some(InUse { why: "a process is running from a program inside it".into(), holders: quick });
        }
        if is_in_use(wire) {
            let holders = match look {
                Look::Quick => quick,
                Look::Full => self.holders(wire, &root, true),
                Look::IfUnknown if !quick.is_empty() => quick,
                Look::IfUnknown => self.holders(wire, &root, true),
            };
            // Held only by Crosstalk's own removal of it, which waits its
            // turn with any other removal: nobody uses it.
            let removing = self.procs.iter().any(|p| {
                self.ours.contains(&p.pid) && p.cwd.as_deref().is_some_and(|c| within(c, &root))
            });
            if holders.is_empty() && removing {
                return None;
            }
            let only_windows = !holders.is_empty() && holders.iter().all(|h| h.harmless);
            let why = match (holders.is_empty(), only_windows) {
                (true, _) => "something holds it open, but no process of this user could be named: it may be another \
                              user's, or Windows' own (an indexer or a virus scan lets go by itself)"
                    .to_string(),
                (false, true) => "held open only by a file browser or editor window showing or watching a folder in it: \
                                  nobody's work, and safe to close, but it cannot be removed until that window lets go"
                    .to_string(),
                (false, false) => "a process is working in it or holds a file in it open".to_string(),
            };
            return Some(InUse { why, holders });
        }
        if !quick.is_empty() {
            return Some(InUse { why: "a process is working in one of its linked folders".into(), holders: quick });
        }
        // Processes that say they are working in a base folder.
        for p in self.procs.iter().filter(|p| !self.ours.contains(&p.pid)) {
            let Some(cwd) = p.cwd.as_deref().filter(|c| within(c, &self.bases) && c.len() > self.bases.len()) else {
                continue;
            };
            // <bases>\<id>\tree\<path inside the tree>
            let mut parts = cwd[self.bases.len() + 1..].splitn(3, '\\');
            let (Some(id), Some("tree"), Some(rel)) = (parts.next(), parts.next(), parts.next()) else { continue };
            let tree = format!("{}\\{id}\\tree", self.bases);
            // Does this wire reach that folder through one of its links?
            let (mut here, mut there) = (wire.to_path_buf(), tree);
            let mut through = None;
            for part in rel.split('\\') {
                here.push(part);
                there = format!("{there}\\{part}");
                if links::is_link(&here) {
                    let target = links::target(&here).map(|t| crate::procs::fold(&t)).unwrap_or_default();
                    through = (target == there).then(|| here.strip_prefix(wire).unwrap_or(&here).display().to_string());
                    break;
                }
                if !here.is_dir() {
                    break;
                }
            }
            let Some(link) = through else { continue };
            if self.came_from_another_wire(p, &root) {
                continue;
            }
            let mut h = self.holder(p.pid);
            h.how.push(format!(
                "works in the shared folder `{link}`, which this wire links to (it cannot be told which wire it came through)"
            ));
            h.stoppable = false;
            return Some(InUse { why: "a process is working in a shared folder it links to".into(), holders: vec![h] });
        }
        None
    }
}

/// True when some process has `path` itself as its working folder. Narrower
/// than [`is_in_use`]; kept as its fallback.
fn is_working_folder(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const SHARING_VIOLATION: i32 = 32;
        let opened = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path);
        matches!(opened, Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION))
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// True when any process holds the folder or something inside it. Windows
/// refuses to rename a folder in that state, so the folder is renamed and
/// renamed straight back.
fn is_held_open(path: &Path) -> Result<bool> {
    if !cfg!(windows) {
        return Ok(false);
    }
    let Some(name) = path.file_name() else { return Ok(false) };
    let probe = path.with_file_name(format!("{}.xt-probe", name.to_string_lossy()));
    if fs::rename(path, &probe).is_err() {
        return Ok(true);
    }
    fs::rename(&probe, path)
        .with_context(|| format!("could not move {} back to {}", probe.display(), path.display()))?;
    Ok(false)
}

/// What removing a wire would do, worked out without changing anything.
#[derive(Serialize)]
pub struct DropPlan {
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    /// Files changed or untracked, not yet committed.
    pub uncommitted: usize,
    /// Commits on the branch that trunk does not have.
    pub unlanded: u64,
    /// Some process has the wire, or something inside it, open.
    pub in_use: bool,
    /// What is using it, in words, with every process that could be named.
    pub in_use_by: Option<String>,
    /// The reason alone.
    pub in_use_why: Option<String>,
    /// Every process that could be named as using it.
    pub holders: Vec<Holder>,
    /// Files and folders Git ignores, which are deleted with the wire and are
    /// not saved by a checkpoint. Copies of the main folder's own files are
    /// left out, and so is what is kept.
    pub ignored: Vec<String>,
    /// Files under the seed list's paths that the wire wrote itself and the
    /// keep list does not keep: Git does not carry them, so removing the
    /// wire deletes them. That needs force.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub seed_changes: Vec<String>,
    /// Ignored files and folders on the keep list, which are moved out
    /// before the wire is removed.
    pub kept: Vec<String>,
    /// Where they are moved to.
    pub kept_to: Option<PathBuf>,
    /// How many files that is, and their size.
    pub kept_files: u64,
    pub kept_bytes: u64,
    /// Processes inside the wire whose starter has ended.
    pub orphans: Vec<String>,
    /// Another branch that holds every commit of this one, when trunk does not.
    pub branch_also_on: Option<String>,
    /// The keep list would move more than the repository allows
    /// (`keep_limit_gb`), and the removal was not told to move it anyway.
    pub keep_too_large: bool,
    /// The most the keep list may move, in bytes.
    pub keep_limit: u64,
    /// Every link inside the wire (junctions and symbolic links): each is
    /// removed as a link and never followed. Listed by a dry run only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<LinkFound>,
    /// Folders outside the wire registered as its scratch (`xt scratch add`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub scratch: Vec<ScratchFound>,
    /// The wire has scratch folders and the removal was not told what to do
    /// with them (`--scratch keep|delete`).
    pub scratch_undecided: bool,
}

/// A link found inside a wire.
#[derive(Serialize, Clone, Debug)]
pub struct LinkFound {
    /// Its path inside the wire.
    pub path: String,
    /// Where it points.
    pub target: String,
    /// One of the folder links to the shared base made with the wire.
    pub to_base: bool,
}

/// A scratch folder of a wire, as a removal sees it.
#[derive(Serialize, Clone, Debug)]
pub struct ScratchFound {
    pub path: PathBuf,
    pub exists: bool,
    pub files: u64,
    pub bytes: u64,
}

/// How a wire is to be removed.
#[derive(Default)]
pub struct DropOptions {
    /// Remove a wire with uncommitted work, after saving it as a checkpoint.
    pub force: bool,
    /// Ignored paths to keep, beside the repository's own keep list.
    pub keep: Vec<String>,
    /// Stop the processes inside the wire whose starter has ended.
    pub stop_orphans: bool,
    /// Move the keep list's files out even when they are more than the
    /// repository's limit (`keep_limit_gb`).
    pub allow_large_keep: bool,
    /// What to do with the wire's scratch folders: `None` refuses while it
    /// has any (the caller must decide), `Some(false)` leaves them, and
    /// `Some(true)` deletes them, never following a link.
    pub scratch: Option<bool>,
    /// Look for every link inside the wire, for a dry run to list.
    pub list_links: bool,
    pub verbose: bool,
}

impl DropOptions {
    /// For a removal by Crosstalk itself (after a landing, by `gc`): scratch
    /// folders outside the wire are never deleted without being asked.
    pub fn automatic(force: bool) -> Self {
        DropOptions { force, scratch: Some(false), ..DropOptions::default() }
    }
}

impl DropPlan {
    /// What the caller must still decide before the wire can be removed, now
    /// or later: a removal that waits has nobody to ask.
    pub fn undecided(&self) -> Option<String> {
        if self.keep_too_large {
            return Some(format!(
                "{}'s keep list would move {} file(s), {}, more than the limit of {} (`xt init --keep-limit-gb`). Narrow the \
                 keep list (`xt init --keep`), or add `--allow-large-keep` to move them anyway.",
                self.path.display(),
                self.kept_files,
                crate::repo::human(self.kept_bytes),
                crate::repo::human(self.keep_limit)
            ));
        }
        if !self.scratch_undecided {
            return None;
        }
        let named: Vec<String> = self
            .scratch
            .iter()
            .filter(|s| s.exists)
            .map(|s| format!("{} ({})", s.path.display(), crate::repo::human(s.bytes)))
            .collect();
        Some(format!(
            "{} has scratch folders outside it: {}. Say what to do with them: `--scratch keep` leaves them, \
             `--scratch delete` deletes them.",
            self.path.display(),
            named.join(", ")
        ))
    }

    /// Whether a removal would be refused.
    pub fn blocked(&self, force: bool) -> bool {
        self.in_use
            || (self.uncommitted > 0 && !force)
            || (!self.seed_changes.is_empty() && !force)
            || self.keep_too_large
            || self.scratch_undecided
    }
}

/// Every link under `root`, without following any: a junction or symbolic
/// link is a leaf here, as it is to the removal.
fn links_in(root: &Path, tree: Option<&Path>) -> Vec<LinkFound> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root).follow_links(false).min_depth(1).into_iter().filter_entry(|e| {
        !(e.depth() == 1 && e.file_name() == ".git")
    }) {
        let Ok(entry) = entry else { continue };
        if !(entry.path_is_symlink() || links::is_link(entry.path())) {
            continue;
        }
        let rel = entry.path().strip_prefix(root).unwrap_or(entry.path()).to_string_lossy().replace('\\', "/");
        let target = links::target(entry.path()).map(|t| t.display().to_string()).unwrap_or_else(|_| "?".into());
        let to_base = tree.is_some_and(|t| crate::procs::fold(&t.join(&rel)) == crate::procs::fold(Path::new(&target)));
        out.push(LinkFound { to_base, path: rel, target });
    }
    out
}

/// Whether a folder may be deleted as a wire's scratch: not a drive's root,
/// not the repository or anything holding it, not inside the main folder,
/// the wires or Crosstalk's own folder, and not a Git worktree.
pub fn scratch_refusal(repo: &Repo, path: &Path) -> Option<String> {
    let folded = crate::procs::fold(path);
    if path.parent().is_none() || folded.len() <= 3 {
        return Some("it is the root of a drive".into());
    }
    for (place, what) in [(&repo.main, "the main folder"), (&repo.cfg.wires_root, "the wires' folder"), (&repo.cfg.xt_dir, "Crosstalk's own folder")] {
        let p = crate::procs::fold(place);
        if crate::procs::within(&folded, &p) {
            return Some(format!("it is inside {what}"));
        }
        if crate::procs::within(&p, &folded) {
            return Some(format!("it holds {what}"));
        }
    }
    if path.join(".git").exists() {
        return Some("it is a Git repository or worktree".into());
    }
    None
}

/// Delete a scratch folder, never following a link.
pub fn delete_scratch(repo: &Repo, path: &Path) -> Result<()> {
    if let Some(why) = scratch_refusal(repo, path) {
        bail!("left the scratch folder {} alone: {why}", path.display());
    }
    if links::is_link(path) {
        let _ = links::remove(path);
    } else {
        delete_tree(path, false);
    }
    if fs::symlink_metadata(path).is_ok() {
        let (files, bytes) = fsclone::measure(path);
        bail!(
            "could not delete all of the scratch folder {}: {files} file(s), {} are left, and something may have them open",
            path.display(),
            crate::repo::human(bytes)
        );
    }
    Ok(())
}

/// True when the wire's ignored file is the same as the main folder's, as
/// the settings a wire is given at creation are.
fn same_as_main(repo: &Repo, wire: &Path, rel: &str) -> bool {
    if rel.ends_with('/') {
        return false;
    }
    let (here, there) = (wire.join(rel), repo.main.join(rel));
    match (fs::metadata(&here), fs::metadata(&there)) {
        (Ok(a), Ok(b)) if a.is_file() && b.is_file() && a.len() == b.len() && a.len() <= 1 << 20 => {
            fs::read(&here).ok() == fs::read(&there).ok()
        }
        _ => false,
    }
}

/// A short list for people: the first few names, then how many more.
fn name_some(names: &[String]) -> String {
    let mut out = names.iter().take(6).map(String::as_str).collect::<Vec<_>>().join(", ");
    if names.len() > 6 {
        out.push_str(&format!(" and {} more", names.len() - 6));
    }
    out
}

/// Whether some path below the folder `dir` could match `pattern`, judged by
/// the pattern's parts up to its first `**`. Saves walking a build folder of
/// many thousands of files for a keep list that names another place.
pub(crate) fn could_hold(pattern: &str, dir: &str) -> bool {
    let pattern = pattern.replace('\\', "/");
    for (part, name) in pattern.split('/').filter(|p| !p.is_empty()).zip(dir.split('/').filter(|p| !p.is_empty())) {
        if part == "**" {
            return true;
        }
        if !crate::checks::name_matches(part.as_bytes(), name.as_bytes()) {
            return false;
        }
    }
    true
}

/// The paths of a Git listing that lie in no folder the listing also names
/// (a folder ends in `/`), sorted. Git names a folder inside an ignored
/// folder again when a `.gitignore` further down ignores it too, and what
/// is in it must not be counted, copied or moved twice.
pub(crate) fn outermost<S: AsRef<str>>(listed: &[S]) -> Vec<String> {
    let mut sorted: Vec<&str> = listed.iter().map(|p| p.as_ref()).filter(|p| !p.is_empty()).collect();
    // Sorted, everything under `a/` comes right after it.
    sorted.sort_unstable();
    sorted.dedup();
    let mut out: Vec<String> = Vec::with_capacity(sorted.len());
    let mut folder: Option<&str> = None;
    for path in sorted {
        if folder.is_some_and(|f| path.starts_with(f)) {
            continue;
        }
        if path.ends_with('/') {
            folder = Some(path);
        }
        out.push(path.to_string());
    }
    out
}

/// Whether `path` is `entry`, or lies in it when `entry` is a folder (ends in `/`).
pub(crate) fn within(path: &str, entry: &str) -> bool {
    path == entry || (entry.ends_with('/') && path.starts_with(entry))
}

/// The ignored paths in a wire that the keep list names: a whole ignored
/// folder, an ignored file, or files inside an ignored folder.
pub(crate) fn kept_among(wire: &Path, ignored: &[String], patterns: &[String]) -> Vec<String> {
    let wanted = |path: &str| patterns.iter().any(|p| crate::checks::matches(p, path));
    let mut kept = Vec::new();
    for entry in &outermost(ignored) {
        let Some(dir) = entry.strip_suffix('/') else {
            if wanted(entry) {
                kept.push(entry.clone());
            }
            continue;
        };
        if wanted(dir) {
            kept.push(entry.clone());
        } else if patterns.iter().any(|p| could_hold(p, dir)) {
            for file in walkdir::WalkDir::new(wire.join(dir)).follow_links(false).into_iter().flatten() {
                if !file.file_type().is_file() {
                    continue;
                }
                let Ok(rel) = file.path().strip_prefix(wire) else { continue };
                let rel = rel.to_string_lossy().replace('\\', "/");
                if wanted(&rel) {
                    kept.push(rel);
                }
            }
        }
    }
    kept
}

/// Move the kept paths out of the wire into `to`, each at the path it had.
/// On the same volume that is a rename and takes no time.
fn move_kept(wire: &Path, kept: &[String], to: &Path) -> Result<()> {
    for rel in kept {
        let rel = rel.trim_end_matches('/');
        let (from, dest) = (wire.join(rel), to.join(rel));
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::rename(&from, &dest).is_ok() {
            continue;
        }
        // Another volume: copy, then let the removal of the wire delete the original.
        let copied = match from.is_dir() {
            true => fsclone::clone_tree(&from, &dest, &Cloner::for_paths(&from, to), &|_, _| true).map(|_| ()),
            false => fs::copy(&from, &dest).map(|_| ()),
        };
        copied.with_context(|| format!("keeping {rel}: could not move it to {}", dest.display()))?;
    }
    Ok(())
}

/// Another branch that holds every commit of the branch at `head`, a wire's
/// branch before any other.
fn also_on(repo: &Repo, branch: &str, head: &str) -> Option<String> {
    let out = git(&repo.main, ["for-each-ref", "--format=%(refname:short)", "--contains", head, "refs/heads/"]).ok()?;
    let mut others: Vec<&str> = out.lines().filter(|b| !b.is_empty() && *b != branch).collect();
    others.sort_by_key(|b| !b.starts_with("wire/"));
    others.first().map(|b| b.to_string())
}

// Git may already have removed .git and the registration before Windows
// refused to remove the directory. Only resume a recorded, managed removal.
// Never infer that any surviving file or link is disposable.
fn drop_target(repo: &Repo, name: &str) -> Result<(Worktree, Option<WireRecord>)> {
    if let Some(r) = repo.record(name) {
        if let Some(head) = r.removing.as_ref() {
            if !r.path.join(".git").try_exists()? {
                if r.adopted
                    || r.name != name
                    || r.path != repo.cfg.wires_root.join(dir_name(name))
                    || links::is_link(&r.path)
                    || links::is_link(&repo.cfg.wires_root)
                    || fs::symlink_metadata(r.path.join(".git")).is_ok()
                {
                    bail!("cannot verify the interrupted removal of {name}");
                }
                check_empty_tree(&r.path, false)?;
                let w = Worktree { path: r.path.clone(), head: head.clone(), branch: None, locked: false };
                return Ok((w, Some(r)));
            }
        }
    }
    find_worktree(repo, name)
}

fn check_empty_tree(path: &Path, remove: bool) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    for entry in walkdir::WalkDir::new(path).follow_root_links(false).follow_links(false).contents_first(true) {
        let entry = entry?;
        if !entry.file_type().is_dir() || links::is_link(entry.path()) {
            bail!("interrupted removal left {} behind. Inspect or save it before retrying", entry.path().display());
        }
        if remove {
            fs::remove_dir(entry.path())?;
        }
    }
    Ok(())
}

/// A `git status --porcelain` line for a file that is gone.
fn deleted_entry(line: &str) -> bool {
    let code = line.get(..2).unwrap_or("");
    code.contains('D') && !code.contains('?')
}

fn plan_for(repo: &Repo, w: &Worktree, rec: &Option<WireRecord>, options: &DropOptions) -> Result<DropPlan> {
    let keep = &options.keep;
    let trunk = repo.trunk_commit()?;
    let status = if rec.as_ref().is_some_and(|r| r.removing.is_some()) && !w.path.join(".git").try_exists()? {
        let r = rec.as_ref().unwrap();
        if r.adopted
            || r.path != w.path
            || r.path != repo.cfg.wires_root.join(dir_name(&r.name))
            || links::is_link(&repo.cfg.wires_root)
            || links::is_link(&w.path)
            || r.removing.as_ref() != Some(&w.head)
        {
            bail!("cannot verify interrupted removal at {}", w.path.display());
        }
        check_empty_tree(&w.path, false)?;
        String::new()
    } else {
        status(&w.path, &["--ignored=matching"]).context("could not verify uncommitted work, so nothing was removed")?
    };
    // A removal that stopped part way deleted these files itself: finishing
    // it is no reason to keep, or save, them.
    let resuming = rec.as_ref().and_then(|r| r.removing.as_deref()).is_some_and(|at| at == w.head);
    let uncommitted =
        status.lines().filter(|l| !l.starts_with("!! ")).filter(|l| !(resuming && deleted_entry(l))).count();
    let listed: Vec<&str> = status.lines().filter_map(|l| l.strip_prefix("!! ")).map(|p| p.trim_matches('"')).collect();
    let mut ignored: Vec<String> = outermost(&listed).into_iter().filter(|p| !same_as_main(repo, &w.path, p)).collect();
    // The seed list's files: what the wire got as it was comes again with
    // the next wire, so only what the wire wrote itself counts, by file.
    let mut seed_changes = rec.as_ref().map(|r| crate::seed::changed(repo, r)).unwrap_or_default();
    if let Some(mark) = rec.as_ref().and_then(|r| r.seeded.as_ref()) {
        let covered = |p: &str| {
            let p = p.trim_end_matches('/');
            mark.roots.iter().map(|r| r.trim_end_matches('/')).any(|r| p == r || p.starts_with(&format!("{r}/")))
        };
        ignored.retain(|p| !covered(p));
    }
    let patterns: Vec<String> = repo.cfg.keep.iter().chain(keep).cloned().collect();
    let kept = match patterns.is_empty() {
        true => Vec::new(),
        false => {
            let candidates: Vec<String> = ignored.iter().chain(&seed_changes).cloned().collect();
            kept_among(&w.path, &candidates, &patterns)
        }
    };
    ignored.retain(|p| !kept.iter().any(|k| within(p, k)));
    seed_changes.retain(|p| !kept.iter().any(|k| within(p, k)));
    let (kept_files, kept_bytes) = kept.iter().fold((0, 0), |(files, bytes), rel| {
        let path = w.path.join(rel.trim_end_matches('/'));
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => (files + 1, bytes + m.len()),
            Ok(m) if m.is_dir() => {
                let (f, b) = fsclone::measure(&path);
                (files + f, bytes + b)
            }
            _ => (files, bytes),
        }
    });
    let name = rec.as_ref().map(|r| r.name.clone()).unwrap_or_else(|| {
        w.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    });
    let kept_to = (!kept.is_empty()).then(|| {
        let now = now_unix();
        let day = now % 86_400;
        let stamp = format!("{}-{:02}{:02}{:02}", crate::repo::ymd(now), day / 3600, day % 3600 / 60, day % 60);
        repo.cfg.xt_dir.join("kept").join(format!("{}-{stamp}", dir_name(&name)))
    });
    let in_use = Users::look(repo).of(&w.path).unwrap_or_default();
    let orphans = in_use.holders.iter().filter(|h| h.stoppable).map(Holder::describe).collect();
    let in_use_by = (!in_use.why.is_empty()).then(|| in_use.describe());
    let in_use_why = (!in_use.why.is_empty()).then(|| in_use.why.clone());
    let unlanded = git(&repo.main, ["rev-list", "--count", &format!("{trunk}..{}", w.head)])?
        .parse::<u64>().context("could not count commits outside trunk")?;
    let branch_also_on = match (&w.branch, unlanded) {
        (Some(branch), n) if n > 0 => also_on(repo, branch.trim_start_matches("refs/heads/"), &w.head),
        _ => None,
    };
    let keep_limit = repo.cfg.keep_limit();
    let links = match options.list_links {
        true => {
            let tree = rec
                .as_ref()
                .and_then(|r| r.base.get(..16))
                .map(|id| repo.cfg.xt_dir.join("base").join(id).join("tree"));
            links_in(&w.path, tree.as_deref())
        }
        false => Vec::new(),
    };
    let scratch: Vec<ScratchFound> = rec
        .as_ref()
        .map(|r| r.scratch.clone())
        .unwrap_or_default()
        .into_iter()
        .map(|path| {
            let exists = fs::symlink_metadata(&path).is_ok();
            let (files, bytes) = if exists { fsclone::measure(&path) } else { (0, 0) };
            ScratchFound { path, exists, files, bytes }
        })
        .collect();
    let scratch_undecided = options.scratch.is_none() && scratch.iter().any(|s| s.exists);
    Ok(DropPlan {
        keep_too_large: kept_bytes > keep_limit && !options.allow_large_keep,
        keep_limit,
        links,
        scratch,
        scratch_undecided,
        name,
        path: w.path.clone(),
        branch: w.branch.clone(),
        uncommitted,
        unlanded,
        in_use: in_use_by.is_some(),
        in_use_by,
        in_use_why,
        holders: in_use.holders,
        ignored,
        seed_changes,
        kept,
        kept_to,
        kept_files,
        kept_bytes,
        orphans,
        branch_also_on,
    })
}

/// What `drop_wire` would do. Changes nothing.
pub fn drop_plan(repo: &Repo, name_or_path: &str, options: &DropOptions) -> Result<DropPlan> {
    let (w, rec) = drop_target(repo, name_or_path)?;
    plan_for(repo, &w, &rec, options)
}

pub fn describe_plan(p: &DropPlan, options: &DropOptions) -> String {
    let force = options.force;
    let mut out = format!("Would remove the folder {}\n", p.path.display());
    if let Some(why) = p.in_use_why.as_ref().or(p.in_use_by.as_ref()) {
        let only_windows = !p.holders.is_empty() && p.holders.iter().all(|h| h.harmless);
        match p.holders.is_empty() {
            true => out.push_str(&format!("  BLOCKED: a process is using the wire: {why}.\n")),
            false if only_windows => {
                out.push_str(&format!("  BLOCKED: the wire is {why}. Close it first:\n"));
                for h in &p.holders {
                    out.push_str(&format!("    - {}\n", h.describe()));
                }
            }
            false => {
                out.push_str(&format!("  BLOCKED: a process is using the wire: {why}. Close it first:\n"));
                for h in &p.holders {
                    out.push_str(&format!("    - {}\n", h.describe()));
                }
                if p.holders.iter().all(|h| h.own) {
                    out.push_str(
                        "  Only this command's own shell stands in the wire: run the command from another folder (the main \
                         folder, say).\n",
                    );
                }
            }
        }
    }
    if !p.orphans.is_empty() {
        out.push_str(&format!(
            "  {} process(es) inside it were started by something that has ended, so nothing waits for them: {}. {}\n",
            p.orphans.len(),
            p.orphans.join("; "),
            match options.stop_orphans {
                true => "They are stopped first.",
                false => "`--stop-orphans` stops them first.",
            }
        ));
    }
    match p.uncommitted {
        0 => out.push_str("  Uncommitted work: none.\n"),
        n if force => out.push_str(&format!(
            "  Uncommitted work: {n} file(s). With force they are saved as a checkpoint first, then removed.\n"
        )),
        n => out.push_str(&format!(
            "  BLOCKED: {n} uncommitted file(s). Commit them, or use force (a checkpoint is saved first).\n"
        )),
    }
    if !p.seed_changes.is_empty() {
        out.push_str(&match force {
            true => format!("  {}. With force they are deleted with the wire.\n", crate::seed::describe_changed(&p.seed_changes)),
            false => format!("  BLOCKED: {}. Force deletes them with the wire.\n", crate::seed::describe_changed(&p.seed_changes)),
        });
    }
    if let Some(to) = &p.kept_to {
        match p.keep_too_large {
            true => out.push_str(&format!(
                "  BLOCKED: the keep list would move {} file(s), {}, to {}: more than the limit of {} (`xt init \
                 --keep-limit-gb`). If they are copies a build makes, narrow the keep list (`xt init --keep`); to move \
                 them anyway, add `--allow-large-keep`. What it names: {}.\n",
                p.kept_files,
                crate::repo::human(p.kept_bytes),
                to.display(),
                crate::repo::human(p.keep_limit),
                name_some(&p.kept)
            )),
            false => out.push_str(&format!(
                "  Kept, moved to {}: {} file(s), {}: {}.{}\n",
                to.display(),
                p.kept_files,
                crate::repo::human(p.kept_bytes),
                name_some(&p.kept),
                if p.kept_files > 200 {
                    " That is a lot: if they are copies a build makes, narrow the keep list (`xt init --keep`)."
                } else {
                    ""
                }
            )),
        }
    }
    for s in &p.scratch {
        let what = match (s.exists, options.scratch) {
            (false, _) => "already gone".to_string(),
            (true, None) => format!(
                "{} file(s), {}. BLOCKED until you say what to do with it: `--scratch keep` leaves it, `--scratch delete` \
                 deletes it (links in it are removed as links, never followed)",
                s.files,
                crate::repo::human(s.bytes)
            ),
            (true, Some(false)) => format!("{} file(s), {}: left where it is", s.files, crate::repo::human(s.bytes)),
            (true, Some(true)) => format!("{} file(s), {}: deleted", s.files, crate::repo::human(s.bytes)),
        };
        out.push_str(&format!("  Scratch folder {}: {what}.\n", s.path.display()));
    }
    if options.list_links {
        let (to_base, other): (Vec<&LinkFound>, Vec<&LinkFound>) = p.links.iter().partition(|l| l.to_base);
        if !to_base.is_empty() {
            out.push_str(&format!(
                "  {} folder link(s) to the shared base ({}): unlinked, not followed.\n",
                to_base.len(),
                to_base.iter().take(8).map(|l| l.path.as_str()).collect::<Vec<_>>().join(", ")
            ));
        }
        if !to_base.is_empty() && !options.verbose {
            out.push_str("  Use --verbose for every routine link.\n");
        }
        for l in other.into_iter().chain(to_base.into_iter().filter(|_| options.verbose)) {
            out.push_str(&format!("  Link {} -> {}: unlinked, not followed.\n", l.path, l.target));
        }
        if p.links.is_empty() {
            out.push_str("  No links inside it.\n");
        }
    }
    if !p.ignored.is_empty() {
        out.push_str(&format!(
            "  Ignored by Git, so deleted with the wire and NOT saved, even with force: {}.\n",
            name_some(&p.ignored)
        ));
    }
    match (&p.branch, p.unlanded, &p.branch_also_on) {
        (Some(b), 0, _) => out.push_str(&format!("  Branch {b}: all of it is on trunk, so it is deleted.\n")),
        (Some(b), n, Some(other)) => out.push_str(&format!(
            "  Branch {b}: deleted. Its {n} commit(s) that are not on trunk are all on branch {other}.\n"
        )),
        (Some(b), n, None) => out.push_str(&format!("  Branch {b}: kept, because {n} commit(s) are not on trunk.\n")),
        (None, _, _) => {}
    }
    out.push_str("  The shared base and every other wire are not touched.\n");
    out
}

pub struct Dropped {
    pub path: PathBuf,
    pub branch_deleted: bool,
    pub branch: Option<String>,
    /// Commits on the branch that trunk does not have.
    pub unlanded: u64,
    /// The commit that holds the uncommitted work a forced removal saved.
    pub checkpoint: Option<String>,
    /// Ignored files and folders that went with the wire and were not saved.
    pub ignored: Vec<String>,
    /// Ignored files and folders that were moved out first, and where to.
    pub kept: Vec<String>,
    pub kept_to: Option<PathBuf>,
    pub kept_files: u64,
    pub kept_bytes: u64,
    /// Processes that were stopped first, because their starter had ended.
    pub stopped: Vec<String>,
    /// The branch that holds this one's commits, when that is why it was deleted.
    pub branch_also_on: Option<String>,
    /// Room the removal freed on the wires' volume.
    pub freed: u64,
    /// When the volume lives in a file that grows as used: how much of the
    /// room the host disk got back, which is usually nothing.
    pub host_regained: Option<u64>,
    /// Scratch folders deleted with it, and ones left where they are.
    pub scratch_deleted: Vec<PathBuf>,
    pub scratch_kept: Vec<PathBuf>,
}

pub fn describe_drop(d: &Dropped) -> String {
    let mut out = format!("Removed {}\n", d.path.display());
    if d.freed >= 1 << 20 {
        out.push_str(&format!("  Freed {} on the wires' volume.", crate::repo::human(d.freed)));
        match d.host_regained {
            Some(back) if back < d.freed / 2 && d.freed >= 1 << 30 => out.push_str(&format!(
                " The disk holding the volume's file got {} of it back: a volume that grows as used keeps the room it \
                 freed for its own later use, until `xt volume compact` gives it back (administrator rights, every wire idle).\n",
                crate::repo::human(back)
            )),
            _ => out.push('\n'),
        }
    }
    if let Some(c) = &d.checkpoint {
        out.push_str(&format!(
            "  Uncommitted work was saved first as commit {}. Get a file back with `git show {}:<path>`.\n",
            &c[..c.len().min(10)],
            &c[..c.len().min(10)]
        ));
    }
    if !d.stopped.is_empty() {
        out.push_str(&format!(
            "  Stopped first, because what started them had ended: {}.\n",
            d.stopped.join("; ")
        ));
    }
    if let Some(to) = &d.kept_to {
        out.push_str(&format!(
            "  Kept, moved to {}: {} file(s), {}: {}.\n",
            to.display(),
            d.kept_files,
            crate::repo::human(d.kept_bytes),
            name_some(&d.kept)
        ));
    }
    if !d.ignored.is_empty() {
        out.push_str(&format!(
            "  Deleted with it and not saved, because Git ignores them: {}.\n",
            name_some(&d.ignored)
        ));
    }
    for p in &d.scratch_deleted {
        out.push_str(&format!("  Its scratch folder {} was deleted.\n", p.display()));
    }
    for p in &d.scratch_kept {
        out.push_str(&format!("  Its scratch folder {} was left where it is.\n", p.display()));
    }
    match (&d.branch, d.branch_deleted, &d.branch_also_on) {
        (Some(b), true, Some(other)) => out.push_str(&format!(
            "  Branch {b} was deleted: its {} commit(s) that are not on trunk are all on branch {other}.\n",
            d.unlanded
        )),
        (Some(b), true, None) => out.push_str(&format!("  Branch {b} was deleted: all of it is on trunk.\n")),
        (Some(b), false, _) => out.push_str(&format!(
            "  Branch {b} is kept: {} commit(s) are not on trunk.\n",
            d.unlanded
        )),
        _ => {}
    }
    out.push_str("  The shared base and every other wire were not touched.\n");
    out
}

/// Remove a wire. It refuses while a process is using the wire. Uncommitted
/// work blocks removal unless `force` is set, and is then saved as a
/// checkpoint first. Committed work that has not landed keeps its branch.
pub fn drop_wire(repo: &Repo, name_or_path: &str, force: bool) -> Result<Dropped> {
    drop_wire_with(repo, name_or_path, &DropOptions::automatic(force))
}

/// As [`drop_wire`], for a caller that already holds the wire's removal turn
/// (`landed::remove_if_free`).
pub fn drop_wire_in_turn(repo: &Repo, name_or_path: &str, options: &DropOptions) -> Result<Dropped> {
    drop_wire_unturned(repo, name_or_path, options)
}

/// A wire and every wire started from it, and from those, for removing a
/// lane group at once: the lanes first, the wire they came from last.
pub fn group_of(repo: &Repo, name: &str) -> Vec<String> {
    let records = repo.records();
    let mut out = vec![name.to_string()];
    let mut i = 0;
    while i < out.len() {
        let parent = out[i].clone();
        for r in &records {
            if r.from.as_deref() == Some(parent.as_str()) && !out.contains(&r.name) {
                out.push(r.name.clone());
            }
        }
        i += 1;
    }
    out.reverse();
    out
}

/// As [`drop_wire`], with a keep list for this removal and, if asked for, the
/// stopping of processes inside the wire that nothing is waiting for.
pub fn drop_wire_with(repo: &Repo, name_or_path: &str, options: &DropOptions) -> Result<Dropped> {
    // Two removers of one wire take turns: a person's `xt wire drop` and the
    // removal that waits for a landed wire to be free.
    let (w, rec) = drop_target(repo, name_or_path)?;
    let name = rec.as_ref().map(|r| r.name.clone()).unwrap_or_else(|| {
        w.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    });
    let _turn = crate::slots::acquire_quiet(repo, &format!("remove-{}", crate::repo::dir_name(&name)))?;
    drop_wire_unturned(repo, name_or_path, options)
}

fn drop_wire_unturned(repo: &Repo, name_or_path: &str, options: &DropOptions) -> Result<Dropped> {
    let force = options.force;
    let (w, rec) = drop_target(repo, name_or_path)?;
    let mut plan = plan_for(repo, &w, &rec, options)?;
    if let Some(why) = plan.undecided() {
        bail!("{why} Nothing was removed.");
    }
    if plan.uncommitted > 0 && !force {
        bail!(
            "{} has {} uncommitted or untracked file(s). Commit them, or use force: they are then saved as a checkpoint before the wire is removed.",
            w.path.display(),
            plan.uncommitted
        );
    }
    if !plan.seed_changes.is_empty() && !force {
        bail!(
            "{}. Nothing was removed; force deletes them with the wire.",
            crate::seed::describe_changed(&plan.seed_changes)
        );
    }
    let mut stopped = Vec::new();
    if options.stop_orphans && !plan.orphans.is_empty() {
        for h in plan.holders.iter().filter(|h| h.stoppable) {
            stopped.push(h.describe());
            crate::slots::kill_tree(h.pid);
        }
        // Windows lets go of a stopped process's folder a moment later. Poll
        // cheaply without scanning the system handle table on every tick.
        for _ in 0..20 {
            if Users::look(repo).of_quickly(&w.path).is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        let now = Users::look(repo).of(&w.path);
        plan.in_use_by = now.as_ref().map(|u| u.describe());
        plan.in_use_why = now.as_ref().map(|u| u.why.clone());
        plan.holders = now.map(|u| u.holders).unwrap_or_default();
    }
    if plan.in_use_by.is_some() && !plan.holders.is_empty() && plan.holders.iter().all(|h| h.harmless) {
        let windows: Vec<String> = plan.holders.iter().map(|h| format!("pid {} {}", h.pid, h.program)).collect();
        bail!(
            "{} is held open by a file browser or editor window ({}) that shows or watches a folder in it: nobody's work, \
             and safe to close. Close that window, or point it at another folder, and try again, or use \
             `xt wire drop {} --when-free`, which removes it once nothing holds it. Nothing was removed.",
            w.path.display(),
            windows.join(", "),
            plan.name
        );
    }
    if let Some(who) = &plan.in_use_by {
        let hint = match plan.orphans.is_empty() || options.stop_orphans {
            true => String::new(),
            false => format!(
                " {} of the processes inside it were started by something that has ended; `--stop-orphans` stops those.",
                plan.orphans.len()
            ),
        };
        bail!(
            "{} is in use: {who}. This command counts too, if it was run from inside the wire. Close it and try again, \
             or use `xt wire drop {} --when-free`, which removes it once nothing uses it.{hint} Nothing was removed.",
            w.path.display(),
            plan.name
        );
    }
    if is_held_open(&w.path)? {
        bail!(
            "{} is in use: an agent session, a terminal or an editor has it open. Close it and try again, or use \
             `xt wire drop {} --when-free`, which removes it once nothing uses it. Nothing was removed.",
            w.path.display(),
            plan.name
        );
    }
    let checkpoint = if plan.uncommitted > 0 {
        Some(
            crate::checkpoint::save(repo, &w.path, &plan.name)
                .context("could not save the uncommitted work, so nothing was removed")?
                .context("nothing to save")?,
        )
    } else {
        None
    };
    if let Some(to) = &plan.kept_to {
        move_kept(&w.path, &plan.kept, to).context("nothing was removed")?;
    }
    let room = || fsclone::volume_info(&repo.cfg.wires_root).map(|v| v.free).unwrap_or(0);
    let file_size = || repo.cfg.volume_file.as_ref().and_then(|f| fs::metadata(f).ok()).map(|m| m.len());
    let (room_before, file_before) = (room(), file_size());
    // From here files go. Should that stop part way, the next removal
    // finishes it, rather than taking the deletions for work to keep.
    if rec.as_ref().is_some_and(|r| r.removing.is_some()) && !w.path.join(".git").try_exists()? {
        check_empty_tree(&w.path, true)?;
        if worktrees(&repo.main)?.iter().any(|t| same_path(&t.path, &w.path)) {
            git(&repo.main, ["worktree", "remove", "--force", "--force", &w.path.to_string_lossy()])?;
        }
    } else {
        if let Some(rec) = &rec {
            let mut marked = rec.clone();
            marked.removing = Some(git(&w.path, ["rev-parse", "HEAD"]).unwrap_or_else(|_| w.head.clone()));
            repo.save_record(&marked)?;
        }
        // Links are removed as links, so that nothing can follow one into the base.
        remove_worktree(repo, &w.path)?;
    }
    // Delete scratch folders only after the wire itself has been removed, so a
    // failed drop never leaves the wire registered with its scratch gone.
    let mut scratch_deleted = Vec::new();
    if options.scratch == Some(true) {
        for s in plan.scratch.iter().filter(|s| s.exists) {
            match delete_scratch(repo, &s.path) {
                Ok(()) => scratch_deleted.push(s.path.clone()),
                Err(e) => eprintln!("crosstalk: {e:#}. `xt scratch remove <path> --delete` tries again"),
            }
        }
    }
    // Compiles the cache kept for this wire alone: nothing else can use them.
    crate::rustcache::forget_owner(repo, &w.path);
    // Who last said who they are there: a new wire of the same name is another's.
    if let Some(rec) = &rec {
        crate::ident::forget_wire(repo, &rec.name);
        // Evidence waiting for a landing that will not come.
        crate::evidence::forget_waiting(repo, &rec.name);
    }
    let freed = room().saturating_sub(room_before);
    let host_regained = match (file_before, file_size()) {
        (Some(before), Some(after)) => Some(before.saturating_sub(after)),
        _ => None,
    };
    let mut branch_deleted = false;
    if let Some(branch) = &w.branch {
        // Deleting the branch loses nothing when trunk has its commits, or
        // another branch does: a lane merged into an integration wire.
        if plan.unlanded == 0 || plan.branch_also_on.is_some() {
            branch_deleted = git(&repo.main, ["branch", "-D", branch.trim_start_matches("refs/heads/")]).is_ok();
        }
    }
    // Work trunk does not have yet: where it ended, so that the landing that
    // later brings it (a lane merged into an integration wire) can tell this
    // wire's tasks.
    if plan.unlanded > 0 {
        repo.save_dropped(&crate::repo::DroppedWire {
            name: plan.name.clone(),
            tip: w.head.clone(),
            also_on: plan.branch_also_on.clone(),
            dropped_unix: now_unix(),
        });
    }
    if let Some(rec) = rec {
        repo.remove_record(&rec.name);
    }
    let _ = crate::web::write(repo);
    Ok(Dropped {
        path: w.path,
        branch_deleted,
        branch: w.branch,
        unlanded: plan.unlanded,
        checkpoint,
        ignored: plan.ignored.into_iter().chain(plan.seed_changes).collect(),
        kept: plan.kept,
        kept_to: plan.kept_to,
        kept_files: plan.kept_files,
        kept_bytes: plan.kept_bytes,
        stopped,
        branch_also_on: plan.branch_also_on.filter(|_| branch_deleted && plan.unlanded > 0),
        freed,
        host_regained,
        scratch_kept: plan.scratch.iter().filter(|s| s.exists && !scratch_deleted.contains(&s.path)).map(|s| s.path.clone()).collect(),
        scratch_deleted,
    })
}

#[derive(Serialize)]
pub struct Usage {
    pub name: String,
    pub path: PathBuf,
    pub kind: &'static str,
    pub files: u64,
    /// The sizes of its files, as a listing shows them.
    pub bytes: u64,
    /// Bytes no other wire, base or saved build shares: what removing it frees.
    pub owned: u64,
    /// Whether the volume could say which blocks are shared. When it could
    /// not, `owned` counts every file the wire holds itself.
    pub measured: bool,
    /// Files that are hard links to the base.
    pub hard_linked: u64,
    /// What it shares with other files, for `xt du` to count once.
    #[serde(skip)]
    pub shared: fsclone::Shared,
}

/// What each wire (or one) holds, measured in parallel: the sizes of its
/// files, and the bytes it alone owns. Linked folders are not counted: the
/// wire does not hold them.
pub fn usage(repo: &Repo, only: Option<&str>) -> Result<Vec<Usage>> {
    let wires: Vec<Listed> = list(repo)?
        .into_iter()
        .filter(|w| match only {
            Some(n) => {
                w.name == n
                    || w.path.file_name().map(|f| f.to_string_lossy() == dir_name(n)).unwrap_or(false)
            }
            None => true,
        })
        .collect();
    Ok(wires
        .into_par_iter()
        .map(|w| {
            let f = fsclone::footprint(&w.path);
            Usage {
                name: w.name,
                path: w.path,
                kind: w.kind,
                files: f.files,
                bytes: f.logical,
                owned: f.owned,
                measured: f.measured,
                hard_linked: f.hard_linked,
                shared: f.shared,
            }
        })
        .collect())
}

fn step(repo: &Repo, name: &str, stage: &str) {
    let note = making_dir(repo).join(format!("{}.json", dir_name(name)));
    let Some(mut m) = fs::read(&note).ok().and_then(|b| serde_json::from_slice::<Making>(&b).ok()) else { return };
    if m.pid != std::process::id() {
        return;
    }
    m.stage = stage.into();
    let _ = crate::repo::atomic_write(&note, serde_json::to_vec(&m).unwrap_or_default());
    crate::trace::progress(&format!("  {stage}..."));
    crate::metrics::emit(
        repo,
        "wire",
        serde_json::json!({"wire":name,"stage":stage,"elapsed_ms":crate::metrics::elapsed()}),
    );
}

fn creation_file(repo: &Repo, name: &str) -> PathBuf {
    repo.state.join("creation").join(format!("{}.json", dir_name(name)))
}

/// A detached worker owns the lock through carry/own and publishes the
/// result before release. Never infer completion from a directory appearing.
pub fn launch(repo: &Repo, name: &str, background: bool, run: impl FnOnce() -> Result<i32>) -> Result<i32> {
    if !valid_name(name) {
        bail!("invalid wire name")
    }
    let file = creation_file(repo, name);
    let flag = "XT_BACKGROUND_CREATION";
    let worker = background && std::env::var_os(flag).is_some();
    if !worker { crate::admin::admit(repo)?; }
    if worker {
        std::env::remove_var(flag);
    }
    let lock = format!("new-{}", dir_name(name));
    let _guard = if worker {
        crate::slots::acquire_quiet(repo, &lock)?
    } else {
        crate::slots::try_named(repo, &lock)?.context("wire creation already in progress")?
    };
    if repo.record(name).is_some_and(|r| r.path.is_dir()) {
        bail!("wire {name} already exists")
    }
    fs::create_dir_all(file.parent().unwrap())?;
    if background && !worker {
        crate::repo::atomic_write(&file, "starting")?;
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        cmd.args(std::env::args_os().skip(1)).env(flag, "1");
        crate::procs::spawn_detached(&mut cmd)?;
        println!("Creating {name} in the background. Run xt wire wait {name} before editing.");
        return Ok(0);
    }
    crate::repo::atomic_write(&file, "running")?;
    let result = run();
    let state = match &result {
        Ok(0) => "ready".to_string(),
        Ok(c) => format!("exit {c}"),
        Err(e) => format!("{e:#}"),
    };
    crate::repo::atomic_write(&file, state)?;
    result
}

pub fn wait(repo: &Repo, name: &str) -> Result<PathBuf> {
    if !valid_name(name) {
        bail!("invalid wire name")
    }
    let start = Instant::now();
    let mut stage = String::new();
    let mut last = Instant::now();
    loop {
        let running = making(repo).into_iter().find(|m| m.name == name);
        let state = fs::read_to_string(creation_file(repo, name)).unwrap_or_default();
        if state != "starting" {
            if let Some(_guard) = crate::slots::try_named(repo, &format!("new-{}", dir_name(name)))? {
                if let Some(m) = &running {
                    if !crate::procs::list().iter().any(|p| p.pid == m.pid) {
                        bail!("creation interrupted. Inspect {} before retrying", m.path.display())
                    }
                } else {
                    let state = fs::read_to_string(creation_file(repo, name)).unwrap_or_default();
                    if !state.is_empty() && state != "ready" {
                        bail!("wire creation failed or interrupted: {state}")
                    }
                    return repo
                        .record(name)
                        .filter(|r| r.removing.is_none() && r.path.join(".git").exists())
                        .map(|r| r.path)
                        .context("wire is not ready");
                }
            }
        } else if start.elapsed().as_secs() > 60 {
            bail!("background worker did not start")
        }
        let current = running.map(|m| m.stage).unwrap_or_else(|| state.clone());
        if stage != current || last.elapsed().as_secs() >= 15 {
            eprintln!("crosstalk: {name}: {current} ({} s)", start.elapsed().as_secs());
            stage = current;
            last = Instant::now();
        }
        std::thread::sleep(std::time::Duration::from_millis(250))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_ancestor_id_cannot_exempt_an_unrelated_wire_user() {
        let process = |pid, parent, started| crate::procs::Proc {
            pid, parent, started, name: "helper.exe".into(), command: None, cwd: None, exe: None,
        };
        let mut snapshot = [
            process(10, 20, Some(500)),
            process(20, 30, Some(100)),
            process(30, 40, Some(450)), // older than xt, newer than xt's parent
            process(40, 0, Some(80)),
        ];
        assert_eq!(command_chain(&snapshot, 10), [10, 20]);
        snapshot[2].started = None;
        assert_eq!(command_chain(&snapshot, 10), [10, 20]);
        snapshot[2].started = Some(100);
        assert_eq!(command_chain(&snapshot, 10), [10, 20, 30, 40]);
    }

    #[test]
    fn crosstalks_own_removal_and_what_it_runs_are_not_users() {
        let proc = |pid: u32, parent: u32, name: &str, command: &str, started: u64| crate::procs::Proc {
            pid,
            parent,
            name: name.into(),
            cwd: None,
            exe: None,
            command: Some(command.into()),
            started: Some(started),
        };
        let procs = vec![
            proc(10, 1, "xt.exe", r#""C:\tools\xt.exe" wire drop alpha --waiting"#, 100),
            proc(11, 10, "git.exe", r#""git" -c core.longpaths=true status --porcelain"#, 105),
            proc(12, 11, "git.exe", r#"git status helper"#, 105),
            // The same number used again for a process older than xt's.
            proc(13, 10, "bash.exe", "bash", 50),
            proc(20, 1, "xt.exe", "xt wire drop beta --when-free", 100),
            proc(21, 20, "git.exe", "git rev-parse HEAD", 101),
            // An agent's own commands are its use of the wire.
            proc(30, 1, "xt.exe", "xt wire drop gamma --dry-run", 100),
            proc(31, 30, "git.exe", "git status --porcelain", 101),
            proc(40, 1, "bash.exe", "bash -c 'git status'", 100),
        ];
        let ours = removals(&procs);
        let mut got: Vec<u32> = ours.into_iter().collect();
        got.sort();
        assert_eq!(got, vec![10, 11, 12, 20, 21]);
    }

    #[test]
    fn a_listing_keeps_only_what_no_listed_folder_holds() {
        let listed = ["art/raw/3d/", "art/raw/", "", "art/raw-2/x.bin", "art/raw/3d/", "dist/", "dist/a.js", "local.cfg"];
        assert_eq!(outermost(&listed), ["art/raw-2/x.bin", "art/raw/", "dist/", "local.cfg"]);
        assert!(within("art/raw/3d/", "art/raw/") && within("local.cfg", "local.cfg"));
        assert!(!within("art/raw-2/x.bin", "art/raw/") && !within("art/raw/x", "art/raw"));
    }
}
