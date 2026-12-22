//! The seed list: files Git ignores that every new wire gets, such as
//! licensed assets that may not be committed or a bundle a build needs and
//! that takes long to make. The keep list in reverse (`xt init --seed`).
//!
//! Where the main folder can share blocks with the wires, the files are
//! cloned straight from it. Where it cannot, because it is on another
//! volume (on Windows: the main folder on NTFS, the wires on a Dev Drive),
//! one copy of them is kept on the wires' volume beside the bases. Each use
//! first brings that copy level with the main folder (a file whose size or
//! write time differs is copied again, one the main folder no longer has is
//! removed), and every wire then gets clones of it: the bytes cross volumes
//! once, not once per wire.
//!
//! A wire's seeded files are its own clones, so editing one changes nothing
//! anywhere else. What a wire adds or changes under them is its own work
//! that Git does not carry: a plug names it and keeps the wire, and a
//! removal asks before deleting it.

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::fsclone::{self, Cloner, TreeStats};
use crate::repo::{human, now_unix, Repo, WireRecord};

/// What the seed list brought into a wire, kept with its record.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Mark {
    /// When it was first seeded, in milliseconds since 1970. A file under
    /// its paths written later is the wire's own work; what it was given
    /// keeps the write time it had, which is earlier.
    pub at_ms: u64,
    /// The paths it was given: files, and folders ending in `/`.
    pub roots: Vec<String>,
}

/// One path the seed list found in the main folder.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Root {
    /// A file, or a folder Git ignores as a whole (ending in `/`).
    pub path: String,
    pub files: u64,
    pub bytes: u64,
}

/// What the seed list found when it was last used, for `xt status` and
/// `xt doctor`.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct State {
    pub looked_unix: u64,
    pub roots: Vec<Root>,
    /// The copy on the wires' volume that wires are cloned from, when one
    /// is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<PathBuf>,
    /// When the copy last had to take files from the main folder.
    #[serde(default)]
    pub copied_unix: u64,
    /// The seed list as it was then: paths found under another list are not
    /// used again.
    #[serde(default)]
    pub list: Vec<String>,
    /// When Git was last asked which paths the seed list finds.
    #[serde(default)]
    pub paths_unix: u64,
}

impl State {
    pub fn files(&self) -> u64 {
        self.roots.iter().map(|r| r.files).sum()
    }

    pub fn bytes(&self) -> u64 {
        self.roots.iter().map(|r| r.bytes).sum()
    }
}

/// What seeding one folder did.
#[derive(Default, Serialize)]
pub struct Seeded {
    /// When it began, in milliseconds since 1970.
    pub started_ms: u64,
    /// Files brought in, and their size.
    pub files: u64,
    pub bytes: u64,
    /// Of those, the ones that share blocks with where they came from.
    pub shared_files: u64,
    /// The seed list's paths the folder now has.
    pub roots: Vec<String>,
    /// They came from the copy on the wires' volume, not the main folder.
    pub from_copy: bool,
    /// Files the copy took from the main folder first, and their size.
    pub refreshed_files: u64,
    pub refreshed_bytes: u64,
    /// Files the copy dropped because the main folder no longer has them.
    pub removed: u64,
    /// Seed paths that could not be brought, with why.
    pub failed: Vec<String>,
    /// How many seconds old the list of paths was, when the one found
    /// lately was used instead of asking Git again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths_secs_ago: Option<u64>,
}

/// Which paths the seed list finds is asked of Git (4 s and more in a large
/// repository) at most this often; in between, the paths found last are
/// used. What is in them is compared every time, so files are never stale;
/// only a new folder the seed list names can take this long to be found.
/// `xt wire seed` always asks again.
const PATHS_FRESH_SECS: u64 = 1800;

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn state_file(repo: &Repo) -> PathBuf {
    repo.state.join("seed.json")
}

/// What the seed list found when it was last used, if it has been.
pub fn state(repo: &Repo) -> Option<State> {
    fs::read(state_file(repo)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// The copy on the wires' volume that wires are seeded from, when the main
/// folder cannot share blocks with them but the wires' volume can; `None`
/// seeds straight from the main folder. `XT_SEED_COPY=1` or `0` decides it,
/// for tests and experiments.
pub fn copy_dir(repo: &Repo) -> Option<PathBuf> {
    let dir = repo.cfg.xt_dir.join("seed");
    match std::env::var("XT_SEED_COPY").as_deref() {
        Ok("1") => return Some(dir),
        Ok("0") => return None,
        _ => {}
    }
    if Cloner::for_paths(&repo.main, &repo.cfg.wires_root).share {
        return None;
    }
    let clones = fsclone::volume_info(&repo.cfg.xt_dir).map(|v| v.supports_clone).unwrap_or(false);
    clones.then_some(dir)
}

/// The paths in the main folder that the seed list names, as Git ignores
/// them: a folder ignored as a whole ends in `/`. Files Git tracks never
/// are, and neither are untracked files it does not ignore.
pub fn found(repo: &Repo) -> Result<Vec<String>> {
    let listed = crate::git::git(&repo.main, ["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"])
        .context("listing the main folder's ignored files")?;
    let ignored: Vec<String> = listed.split('\0').filter(|l| !l.is_empty()).map(String::from).collect();
    Ok(crate::wire::kept_among(&repo.main, &ignored, &repo.cfg.seed))
}

/// One file under the seed list's paths: where, its size and write time.
type Entry = (String, u64, SystemTime);

/// Every file under `roots` in `tree`. A root that is a file is listed itself.
fn files_under(tree: &Path, roots: &[String]) -> Vec<Entry> {
    roots
        .par_iter()
        .flat_map_iter(|root| {
            walkdir::WalkDir::new(tree.join(root.trim_end_matches('/')))
                .follow_links(false)
                .into_iter()
                .flatten()
                .filter(|e| e.file_type().is_file())
                .filter_map(|e| {
                    let meta = e.metadata().ok()?;
                    let rel = e.path().strip_prefix(tree).ok()?.to_string_lossy().replace('\\', "/");
                    Some((rel, meta.len(), meta.modified().ok()?))
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Whether the file at `path` has this size and write time.
fn same(path: &Path, len: u64, time: SystemTime) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == len && m.modified().ok() == Some(time))
}

/// Delete a file, read-only or not.
fn remove_file(path: &Path) -> std::io::Result<()> {
    if fs::remove_file(path).is_ok() {
        return Ok(());
    }
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
    fs::remove_file(path)
}

/// Bring the copy at `copy` level with the main folder's files `want`:
/// copy each file whose size or write time differs, and remove each one the
/// main folder no longer has. Returns the files and bytes copied, and the
/// files removed.
fn refresh(repo: &Repo, copy: &Path, want: &[Entry]) -> Result<(u64, u64, u64)> {
    let _t = crate::trace::span("seed copy brought up to date");
    fs::create_dir_all(copy).with_context(|| format!("making {}", copy.display()))?;
    let cloner = Cloner::for_paths(&repo.main, copy);
    let (files, bytes) = (AtomicU64::new(0), AtomicU64::new(0));
    want.par_iter().try_for_each(|(rel, len, time)| -> Result<()> {
        let to = copy.join(rel);
        if same(&to, *len, *time) {
            return Ok(());
        }
        match fs::symlink_metadata(&to) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(&to)?,
            Ok(_) => remove_file(&to)?,
            Err(_) => {}
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        cloner.clone_file(&repo.main.join(rel), &to).with_context(|| format!("copying {rel} to {}", copy.display()))?;
        files.fetch_add(1, Ordering::Relaxed);
        bytes.fetch_add(*len, Ordering::Relaxed);
        Ok(())
    })?;
    // What the main folder no longer has, or the seed list no longer names.
    let wanted: HashSet<&str> = want.iter().map(|(rel, _, _)| rel.as_str()).collect();
    let mut removed = 0;
    for entry in walkdir::WalkDir::new(copy).follow_links(false).contents_first(true).min_depth(1).into_iter().flatten() {
        if entry.file_type().is_dir() {
            // Only an empty folder goes.
            let _ = fs::remove_dir(entry.path());
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(copy) else { continue };
        if !wanted.contains(rel.to_string_lossy().replace('\\', "/").as_str()) && remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    Ok((files.into_inner(), bytes.into_inner(), removed))
}

/// Keep what the seed list found, for `xt status` and `xt doctor`.
fn save_state(repo: &Repo, roots: &[String], want: &[Entry], copy: Option<&Path>, copied: bool, asked_git: bool) {
    let before = state(repo).unwrap_or_default();
    let tally = |root: &str| {
        let folder = root.ends_with('/');
        want.iter()
            .filter(|(rel, _, _)| match folder {
                true => rel.starts_with(root),
                false => rel == root,
            })
            .fold((0, 0), |(files, bytes), (_, len, _)| (files + 1, bytes + len))
    };
    let now = now_unix();
    let state = State {
        list: repo.cfg.seed.clone(),
        paths_unix: match asked_git {
            true => now,
            false => before.paths_unix,
        },
        looked_unix: now,
        roots: roots
            .iter()
            .map(|root| {
                let (files, bytes) = tally(root);
                Root { path: root.clone(), files, bytes }
            })
            .collect(),
        copy: copy.map(Path::to_path_buf),
        copied_unix: match (copy, copied) {
            (Some(_), true) => now,
            (Some(_), false) => before.copied_unix,
            (None, _) => 0,
        },
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&state) {
        let _ = crate::repo::atomic_write(state_file(repo), &bytes);
    }
}

/// What a look at the main folder found: the seed list's paths, and the
/// folder to clone them from.
pub struct Looked {
    roots: Vec<String>,
    source: PathBuf,
    from_copy: bool,
    refreshed_files: u64,
    refreshed_bytes: u64,
    removed: u64,
    failed: Vec<String>,
    secs_ago: Option<u64>,
}

impl Looked {
    /// Add what the look itself did (the copy's changes, failures) to a
    /// folder's result.
    pub fn tally_into(&self, s: &mut Seeded) {
        s.refreshed_files += self.refreshed_files;
        s.refreshed_bytes += self.refreshed_bytes;
        s.removed += self.removed;
        s.failed.extend(self.failed.iter().cloned());
    }
}

/// Look at the main folder now: which paths the seed list finds there, and
/// bring the copy on the wires' volume level with them. Only this changes
/// the copy, and it does so holding the seed lock alone.
pub fn look(repo: &Repo) -> Result<Looked> {
    look_with(repo, true)
}

/// As [`look`]; unless `ask_git`, the paths found in the last half hour
/// are used again, those the main folder still has.
fn look_with(repo: &Repo, ask_git: bool) -> Result<Looked> {
    let known = (!ask_git).then(|| state(repo)).flatten().filter(|st| {
        st.list == repo.cfg.seed && now_unix().saturating_sub(st.paths_unix) < PATHS_FRESH_SECS && !st.roots.is_empty()
    });
    let (roots, paths_ago) = match known {
        Some(st) => {
            let ago = now_unix().saturating_sub(st.paths_unix);
            let still: Vec<String> =
                st.roots.into_iter().map(|r| r.path).filter(|p| fs::symlink_metadata(repo.main.join(p.trim_end_matches('/'))).is_ok()).collect();
            (still, Some(ago))
        }
        None => (found(repo)?, None),
    };
    let want = {
        let _t = crate::trace::span("seed: sizes and times in the main folder");
        files_under(&repo.main, &roots)
    };
    let copy = copy_dir(repo);
    let mut out = Looked {
        roots: roots.clone(),
        source: repo.main.clone(),
        from_copy: false,
        refreshed_files: 0,
        refreshed_bytes: 0,
        removed: 0,
        failed: Vec::new(),
        secs_ago: paths_ago,
    };
    if let Some(dir) = &copy {
        let lock = seed_lock(repo)?;
        lock.lock().context("waiting for the seed copy")?;
        match refresh(repo, dir, &want) {
            Ok((files, bytes, removed)) => {
                (out.refreshed_files, out.refreshed_bytes, out.removed) = (files, bytes, removed);
                out.from_copy = true;
                out.source = dir.clone();
            }
            Err(e) => out.failed.push(format!(
                "the copy on the wires' volume could not be brought up to date, so the files came from the main folder: {e:#}"
            )),
        }
    }
    save_state(repo, &roots, &want, copy.as_deref().filter(|_| out.from_copy), out.refreshed_files + out.removed > 0, paths_ago.is_none());
    Ok(out)
}

/// The lock on the seed copy: held alone while the copy changes, and
/// shared while folders are cloned from it, so that several can be.
fn seed_lock(repo: &Repo) -> Result<fs::File> {
    let dir = repo.state.join("locks");
    fs::create_dir_all(&dir)?;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("seed.lock"))
        .context("opening the seed lock")
}

/// Bring the seed list's files into the folder `target` (a new wire, the
/// gate lane, or a wire that lacks some), as clones where the volume
/// allows. A file the folder has already is left as it is: its own work, or
/// a file its commit tracks. A linked folder on the way is made the
/// folder's own first, so the base is never written. A look at the main
/// folder from the last few minutes is used again; otherwise it looks now.
pub fn fill(repo: &Repo, target: &Path) -> Seeded {
    let mut out = Seeded { started_ms: now_ms(), ..Seeded::default() };
    if repo.cfg.seed.is_empty() {
        return out;
    }
    let _t = crate::trace::span("seed");
    let looked = match look_with(repo, false) {
        Ok(l) => l,
        Err(e) => {
            out.failed.push(format!("{e:#}"));
            return out;
        }
    };
    fill_from(repo, target, looked, out)
}

/// As [`fill`], after a look the caller has just made ([`look`]): for
/// `xt wire seed`, which always looks again, and for seeding many folders
/// at once.
pub fn fill_after(repo: &Repo, target: &Path, looked: &Looked) -> Seeded {
    let out = Seeded { started_ms: now_ms(), ..Seeded::default() };
    if repo.cfg.seed.is_empty() {
        return out;
    }
    let _t = crate::trace::span("seed");
    let again = Looked {
        roots: looked.roots.clone(),
        source: looked.source.clone(),
        from_copy: looked.from_copy,
        refreshed_files: 0,
        refreshed_bytes: 0,
        removed: 0,
        failed: Vec::new(),
        secs_ago: None,
    };
    fill_from(repo, target, again, out)
}

fn fill_from(repo: &Repo, target: &Path, looked: Looked, mut out: Seeded) -> Seeded {
    out.from_copy = looked.from_copy;
    (out.refreshed_files, out.refreshed_bytes, out.removed) = (looked.refreshed_files, looked.refreshed_bytes, looked.removed);
    out.failed.extend(looked.failed);
    out.paths_secs_ago = looked.secs_ago;
    let source = looked.source;
    // Shared: the copy must not change while a folder is cloned from it,
    // but any number of folders can be cloned from it at once.
    let lock = match looked.from_copy {
        true => seed_lock(repo).ok().filter(|l| l.lock_shared().is_ok()),
        false => None,
    };
    let _t = crate::trace::span("seed: clone into the folder");
    let cloner = Cloner::for_paths(&source, target);
    let roots: Vec<&String> = looked.roots.iter().filter(|root| fs::symlink_metadata(source.join(root.trim_end_matches('/'))).is_ok()).collect();
    // The folders they go in, made the folder's own once each, first.
    let mut parents: Vec<&Path> = roots
        .iter()
        .filter_map(|root| Path::new(root.trim_end_matches('/')).parent().filter(|p| !p.as_os_str().is_empty()))
        .collect();
    parents.sort();
    parents.dedup();
    let mut unusable: Vec<(&Path, String)> = Vec::new();
    for parent in parents {
        if let Err(e) = crate::wire::own(target, parent, false).and_then(|_| Ok(fs::create_dir_all(target.join(parent))?)) {
            unusable.push((parent, format!("{e:#}")));
        }
    }
    let results: Vec<(&String, Result<TreeStats>)> = roots
        .par_iter()
        .map(|root| {
            let rel = root.trim_end_matches('/');
            let (from, to) = (source.join(rel), target.join(rel));
            if let Some((_, e)) = unusable.iter().find(|(p, _)| Path::new(rel).starts_with(p)) {
                return (*root, Err(anyhow::anyhow!("{e}")));
            }
            let brought = (|| -> Result<TreeStats> {
                if from.is_dir() {
                    let keep = |r: &Path, is_dir: bool| is_dir || fs::symlink_metadata(to.join(r)).is_err();
                    return Ok(fsclone::clone_tree(&from, &to, &cloner, &keep)?);
                }
                if fs::symlink_metadata(&to).is_ok() {
                    return Ok(TreeStats::default());
                }
                let how = cloner.clone_file(&from, &to)?;
                let bytes = fs::metadata(&to).map(|m| m.len()).unwrap_or(0);
                let shared = matches!(how, fsclone::Method::Shared) as u64;
                Ok(TreeStats { files: 1, bytes, shared_files: shared, shared_bytes: bytes * shared, ..TreeStats::default() })
            })();
            (*root, brought)
        })
        .collect();
    drop(lock);
    for (root, brought) in results {
        match brought {
            Ok(s) => {
                out.files += s.files;
                out.bytes += s.bytes;
                out.shared_files += s.shared_files;
                out.roots.push(root.clone());
            }
            Err(e) => out.failed.push(format!("{}: {e:#}", root.trim_end_matches('/'))),
        }
    }
    out
}

/// Note on a wire's record what the seed list gave it. The first time
/// stays, so that what the wire wrote before a later `xt wire seed` still
/// counts as its own.
pub fn mark(rec: &mut WireRecord, seeded: &Seeded) {
    if seeded.roots.is_empty() {
        return;
    }
    rec.no_seed = false;
    let mark = rec.seeded.get_or_insert_with(|| Mark { at_ms: seeded.started_ms, roots: Vec::new() });
    for root in &seeded.roots {
        if !mark.roots.contains(root) {
            mark.roots.push(root.clone());
        }
    }
}

/// The files under the wire's seeded paths that it wrote itself, since it
/// was seeded, and that neither the main folder nor the copy holds as they
/// are: new or changed assets. Git ignores them, so a plug does not land
/// them and removing the wire deletes them.
pub fn changed(repo: &Repo, rec: &WireRecord) -> Vec<String> {
    let Some(mark) = &rec.seeded else { return Vec::new() };
    if !rec.path.is_dir() {
        return Vec::new();
    }
    let since = UNIX_EPOCH + Duration::from_millis(mark.at_ms);
    let copy = copy_dir(repo).filter(|d| d.is_dir());
    let mut out: Vec<String> = files_under(&rec.path, &mark.roots)
        .into_par_iter()
        .filter(|(_, _, time)| *time >= since)
        .filter(|(rel, len, time)| {
            !same(&repo.main.join(rel), *len, *time) && !copy.as_ref().is_some_and(|c| same(&c.join(rel), *len, *time))
        })
        .map(|(rel, _, _)| rel)
        .collect();
    out.sort();
    out
}

/// What the wire's seeded files that it wrote itself mean, for a plug or a
/// removal: Git does not carry them.
pub fn describe_changed(files: &[String]) -> String {
    format!(
        "{} file(s) under the seed list's paths are new or changed in this wire ({}). Git ignores them, so a plug does \
         not land them and removing the wire deletes them. To keep them, the owner copies them into the main folder, \
         where new wires get them from",
        files.len(),
        crate::checks::name_some(files, 4)
    )
}

/// What seeding said, in one line, or nothing when there was nothing to seed.
pub fn describe(s: &Seeded) -> Option<String> {
    if s.roots.is_empty() {
        return None;
    }
    let what = format!("{} file(s), {}", s.files, human(s.bytes));
    // Files smaller than a cluster are copied even where blocks are shared.
    let how = match (s.from_copy, s.shared_files > 0) {
        (true, true) => "cloned from the copy on the wires' volume",
        (true, false) => "copied from the copy on the wires' volume",
        (false, true) => "cloned from the main folder",
        (false, false) => "copied from the main folder",
    };
    let mut line = match s.files {
        0 => format!("seed list: all {} path(s) already here", s.roots.len()),
        _ => format!("seeded: {what}, {how}"),
    };
    if let Some(ago) = s.paths_secs_ago {
        line.push_str(&format!(" (the paths as found {} ago; `xt wire seed` looks again)", crate::slots::span(ago)));
    }
    if s.refreshed_files > 0 || s.removed > 0 {
        line.push_str(&format!(
            "; the copy first took {} changed file(s), {}, from the main folder",
            s.refreshed_files,
            human(s.refreshed_bytes)
        ));
        if s.removed > 0 {
            line.push_str(&format!(" and dropped {} it no longer has", s.removed));
        }
    }
    Some(line)
}

/// Whether `rel` (a repository-relative path) is covered by the repository's
/// seed list.
pub fn covers(repo: &Repo, rel: &str) -> bool {
    let clean = rel.trim_end_matches('/');
    repo.cfg.seed.iter().any(|p| {
        let pat = p.trim_end_matches('/');
        crate::checks::matches(p, clean)
            || crate::wire::could_hold(p, clean)
            || clean == pat
            || clean.starts_with(&format!("{pat}/"))
    })
}

/// The seed list's paths a wire does not have, by what was last found.
pub fn missing(state: &State, wire: &Path) -> Vec<String> {
    state
        .roots
        .iter()
        .map(|r| r.path.trim_end_matches('/').to_string())
        .filter(|rel| fs::symlink_metadata(wire.join(rel)).is_err())
        .collect()
}

/// The seed list in a line, for `xt status` and `xt doctor`.
pub fn describe_state(repo: &Repo, state: Option<&State>) -> String {
    describe_with(&repo.cfg.seed.join(", "), state)
}

pub fn summary(repo: &Repo, state: Option<&State>) -> String {
    if repo.cfg.seed.len() <= 8 {
        return describe_state(repo, state);
    }
    describe_with(&format!("{} patterns (expand with `xt status --verbose`)", repo.cfg.seed.len()), state)
}

fn describe_with(list: &str, state: Option<&State>) -> String {
    let Some(s) = state else {
        return format!("{list}: not used yet; the next new wire brings it");
    };
    let ago = |t: u64| crate::checks::ago(now_unix().saturating_sub(t));
    let found = match s.roots.len() {
        0 => "nothing in the main folder matches it".to_string(),
        n => format!("{} file(s), {} in {n} path(s) of the main folder", s.files(), human(s.bytes())),
    };
    let how = match &s.copy {
        Some(copy) => format!(
            "new wires get clones of a copy on the wires' volume ({}), {}",
            copy.display(),
            match s.copied_unix {
                0 => "unchanged since it was made".to_string(),
                t => format!("last brought up to date {} ago", ago(t)),
            }
        ),
        None => "new wires get them straight from the main folder".to_string(),
    };
    format!("{list}: {found}, as found {} ago; {how}", ago(s.looked_unix))
}

/// Per-folder file count cap when scanning unseeded directories in `xt doctor`,
/// keeping `xt doctor` fast on repositories with huge ignored asset trees.
pub const UNSEEDED_CAP: u64 = 5_000;

/// Folders Git ignores in the main folder that new wires do not get and
/// that look like inputs rather than build output or caches: not on the
/// seed list, no part of the path starting with `.`, not `node_modules`,
/// no `CACHEDIR.TAG` in them (Cargo's `target` has one), and at least 1,000
/// files or 100 MB. Largest first; a folder is counted up to [`UNSEEDED_CAP`]
/// files.
pub fn unseeded(repo: &Repo) -> Vec<Root> {
    let Ok(listed) =
        crate::git::git(&repo.main, ["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"])
    else {
        return Vec::new();
    };
    let listed: Vec<&str> = listed.split('\0').collect();
    let candidates: Vec<String> = crate::wire::outermost(&listed)
        .into_iter()
        .filter(|l| l.ends_with('/'))
        .filter(|dir| {
            let d = dir.trim_end_matches('/');
            let path = repo.main.join(d);
            let crosstalks = [&repo.cfg.wires_root, &repo.cfg.xt_dir]
                .iter()
                .any(|own| crate::repo::is_inside(own, &path) || crate::repo::is_inside(&path, own));
            !d.split('/').any(|part| part.starts_with('.') || part == "node_modules")
                && !repo.cfg.seed.iter().any(|p| crate::checks::matches(p, d) || crate::wire::could_hold(p, d))
                && !path.join("CACHEDIR.TAG").is_file()
                && !crosstalks
        })
        .collect();
    let mut out: Vec<Root> = candidates
        .par_iter()
        .map(|dir| {
            let (mut files, mut bytes) = (0u64, 0u64);
            for entry in walkdir::WalkDir::new(repo.main.join(dir)).follow_links(false).into_iter().flatten() {
                if entry.file_type().is_file() {
                    files += 1;
                    bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                    if files >= UNSEEDED_CAP {
                        break;
                    }
                }
            }
            Root { path: dir.clone(), files, bytes }
        })
        .filter(|r| r.files >= 1_000 || r.bytes >= 100 << 20)
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.bytes));
    out
}

/// Git-ignored `node_modules` folders present in the main folder that are not
/// covered by the seed list. Found with one `git ls-files` call, without
/// walking into them.
pub fn unseeded_deps(repo: &Repo) -> Vec<String> {
    let Ok(listed) =
        crate::git::git(&repo.main, ["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"])
    else {
        return Vec::new();
    };
    // Filter for `node_modules/` before calling `outermost`: when a parent
    // directory has no tracked files, Git lists `parent/` alongside
    // `parent/node_modules/`, and `outermost` on the raw list would drop the
    // child.
    let candidates: Vec<&str> = listed
        .split('\0')
        .filter(|l| l.ends_with('/'))
        .filter(|dir| {
            let d = dir.trim_end_matches('/');
            d.rsplit('/').next() == Some("node_modules") && !d.split('/').any(|part| part.starts_with('.'))
        })
        .collect();
    let mut out: Vec<String> = crate::wire::outermost(&candidates)
        .into_iter()
        .filter(|dir| {
            let d = dir.trim_end_matches('/');
            let path = repo.main.join(d);
            let crosstalks = [&repo.cfg.wires_root, &repo.cfg.xt_dir]
                .iter()
                .any(|own| crate::repo::is_inside(own, &path) || crate::repo::is_inside(&path, own));
            !crosstalks
                && !repo.cfg.seed.iter().any(|p| crate::checks::matches(p, d) || crate::wire::could_hold(p, d))
        })
        .map(|d| d.trim_end_matches('/').to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Git-ignored folders and files in a wire `root` that look like dependencies
/// or generated build inputs (not `target/`, `.git/`, dot-folders, or folders
/// with `CACHEDIR.TAG`). Fast: one `git ls-files` call, no recursive walk.
pub fn ignored_inputs_in(root: &Path) -> Vec<String> {
    let Ok(listed) =
        crate::git::git(root, ["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"])
    else {
        return Vec::new();
    };
    let raw: Vec<&str> = listed.split('\0').filter(|l| !l.is_empty()).collect();
    // Drop non-ignored parent directory wrappers that Git lists alongside an
    // ignored child inside them (e.g. `web/` when `web/dist/` is also listed).
    let specific: Vec<&str> = raw
        .iter()
        .copied()
        .filter(|entry| {
            if !entry.ends_with('/') {
                return true;
            }
            !raw.iter().any(|other| *other != *entry && other.starts_with(entry))
        })
        .collect();
    let mut out: Vec<String> = crate::wire::outermost(&specific)
        .into_iter()
        .filter_map(|entry| {
            let clean = entry.trim_end_matches('/');
            if clean.is_empty() {
                return None;
            }
            let top = clean.split('/').next().unwrap_or("");
            if top == "target" || top == ".git" {
                return None;
            }
            if clean.split('/').any(|part| part.starts_with('.')) {
                return None;
            }
            let path = root.join(clean);
            if path.is_dir() && path.join("CACHEDIR.TAG").is_file() {
                return None;
            }
            Some(clean.to_string())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Select only entries from the owner's list. The shared copy and its
/// refresh state must always describe the complete list.
pub fn selection(repo: &Repo, groups: &[String], paths: &[String]) -> Result<Vec<String>> {
    let mut chosen = paths.to_vec();
    for name in groups {
        let entries =
            repo.cfg.seed_groups.get(name).with_context(|| format!("unknown seed group {name}. See xt init --show"))?;
        if entries.is_empty() {
            anyhow::bail!("empty seed group {name}")
        }
        chosen.extend(entries.iter().cloned());
    }
    for path in &mut chosen {
        *path = path.replace('\\', "/").trim_end_matches('/').to_string();
        if path.is_empty() || !repo.cfg.seed.contains(path) {
            anyhow::bail!("{path} is not on the repository seed list")
        }
    }
    chosen.sort();
    chosen.dedup();
    Ok(chosen)
}

pub fn selected(repo: &Repo, path: &Path, patterns: &[String], refresh: bool) -> Result<Seeded> {
    let mut looked = look_with(repo, refresh)?;
    if !patterns.is_empty() {
        looked.roots = crate::wire::kept_among(&repo.main, &looked.roots, patterns);
    }
    let mut seeded = fill_after(repo, path, &looked);
    looked.tally_into(&mut seeded);
    Ok(seeded)
}

fn includes(pat: &str, rel: &str) -> bool {
    let path = rel.trim_end_matches('/');
    crate::checks::matches(pat, path) || path.starts_with(&format!("{pat}/"))
}

pub fn groups(repo: &Repo, state: &State, missing: &[String]) -> Vec<String> {
    let absent: std::collections::HashSet<_> = missing.iter().map(String::as_str).collect();
    repo.cfg
        .seed_groups
        .iter()
        .map(|(group, patterns)| {
            let mut total = 0;
            let mut need = 0;
            for root in &state.roots {
                if patterns.iter().any(|p| includes(p, &root.path)) {
                    total += 1;
                    if absent.contains(root.path.trim_end_matches('/')) {
                        need += 1
                    }
                }
            }
            if total == 0 {
                format!("{group} (no matching inputs in main)")
            } else if need == 0 {
                format!("{group} ready")
            } else {
                format!("{group} ({need}/{total} missing, xt wire seed --group {group})")
            }
        })
        .collect()
}

pub fn required(repo: &Repo, root: &Path, cwd: &Path, paths: &[PathBuf]) -> Result<()> {
    for path in paths {
        if path.as_os_str().is_empty()
            || path
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_) | std::path::Component::CurDir))
        {
            anyhow::bail!("--require-input needs a relative path inside the working directory")
        }
        let abs = cwd.join(path);
        if abs.try_exists()? {
            continue;
        }
        let rel = abs.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");
        let fix =
            if let Some((group, _)) = repo.cfg.seed_groups.iter().find(|(_, p)| p.iter().any(|s| includes(s, &rel))) {
                format!("xt wire seed --group {group}")
            } else if covers(repo, &rel) {
                "xt wire seed".into()
            } else {
                "generate it or ask the owner to add it to the seed list".into()
            };
        anyhow::bail!("required input {rel} is missing at {}. Try {fix}", abs.display())
    }
    Ok(())
}
