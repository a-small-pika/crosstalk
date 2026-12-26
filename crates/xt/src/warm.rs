//! Warm builds: `xt build -- cargo ...` from a wire runs in a build folder
//! that belongs to its build slot, not in the wire.
//!
//! rustc keeps its incremental state, and Cargo its records, only for the
//! folder they were made in: moved anywhere else, they are thrown away. So
//! a new wire, or a wire whose crates came from the compile cache, compiles
//! a crate it edits in full the first time. A build slot's folder stays at
//! one path and keeps its `target` from build to build, whichever wire asked:
//! each build brings it to the wire's files, and Git rewrites only the files
//! that differ from what it last built, so Cargo and rustc see a small change
//! and compile only that.
//!
//! The wire's files are taken as they are, uncommitted and new ones included,
//! as a commit object that touches nothing in the wire. Files the command
//! changes or makes outside `target` (a formatter's edits, test output,
//! snapshots) are copied back into the wire afterwards, unless the wire's
//! copy was changed while the command ran.

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::git::{git, git_stdin};
use crate::repo::{dir_name, Repo};

/// The build folder of build slot `index`.
pub fn folder(repo: &Repo, index: usize) -> PathBuf {
    repo.cfg.xt_dir.join("slots").join(slot_name(repo, index))
}

fn slot_name(repo: &Repo, index: usize) -> String {
    if repo.single_target() {
        format!("cow-{index}")
    } else {
        index.to_string()
    }
}

pub fn slot_index(repo: &Repo, name: &str) -> Option<usize> {
    if repo.single_target() {
        name.strip_prefix("cow-")?.parse().ok()
    } else {
        name.parse().ok()
    }
}

/// Whether a command is one that warm builds are for: Cargo's.
pub fn wanted(repo: &Repo, command: &[String]) -> bool {
    let program = command.first().map(|p| Path::new(p).file_stem().map(|s| s.to_string_lossy().to_lowercase()));
    repo.warm_builds_on() && program.flatten().as_deref() == Some("cargo")
}

fn last_file(repo: &Repo, wire: &str) -> PathBuf {
    repo.state.join("slots").join("last").join(dir_name(wire))
}

/// The slot whose folder last held this wire's files, if any.
pub fn last_slot(repo: &Repo, wire: &str) -> Option<usize> {
    fs::read_to_string(last_file(repo, wire)).ok()?.trim().parse().ok()
}

/// The entries of `git status --porcelain -z`, as (state, path). The old
/// path of a rename is an entry of its own, as a deletion; that of a copy is
/// left out, since it is still there.
pub(crate) fn entries(listing: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut fields = listing.split('\0');
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (state, path) = entry.split_at(3);
        out.push((state.to_string(), path.to_string()));
        if state.contains('R') || state.contains('C') {
            if let Some(old) = fields.next() {
                if state.contains('R') {
                    out.push(("D  ".to_string(), old.to_string()));
                }
            }
        }
    }
    out
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// What a slot's folder holds once a command has run in it: the commit it
/// was brought to, and the paths that differ from that commit. The next build
/// then rewrites only those and the paths in which the two commits differ,
/// instead of having Git look at every file of the repository twice.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Held {
    head: String,
    /// Tracked paths the command changed, deleted or staged.
    tracked: Vec<String>,
    /// Files the command made that Git neither tracks nor ignores.
    untracked: Vec<String>,
}

/// Files Git ignores that commands made in a build folder, and for which
/// wire. They stay for that wire's next command, as a generator's output
/// should, and are removed before another wire's command runs there: an
/// older wire's generated folder must never stand in for one that the next
/// wire's build would make from its own files.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Made {
    wire: String,
    files: Vec<String>,
}

fn made_file(record: &Path) -> PathBuf {
    record.with_extension("made.json")
}

fn read_made(record: &Path) -> Option<Made> {
    fs::read(made_file(record)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// Whether `rel` is a path inside a build folder that may be removed: not
/// Git's own, not build output, nothing outside the folder.
fn removable(rel: &str) -> bool {
    let top = rel.split('/').next().unwrap_or("");
    !rel.is_empty() && top != ".git" && top != "target" && !rel.split('/').any(|part| part == ".." || part.is_empty())
}

/// Before a command for `wire` in the folder `at`: remove what commands for
/// other wires made there. Returns how many files went.
fn clear_others(at: &Path, record: &Path, wire: &str) -> Result<usize> {
    let Some(made) = read_made(record) else { return Ok(0) };
    if made.wire == wire {
        return Ok(0);
    }
    let mut removed = 0;
    let mut parents = std::collections::BTreeSet::new();
    for rel in made.files.iter().filter(|r| removable(r)) {
        let path = at.join(rel);
        if path.ancestors().take_while(|p| *p != at).any(crate::links::is_link) {
            anyhow::bail!("ignored output from {} is now linked at {}", made.wire, path.display());
        }
        if path.try_exists()? {
            fs::remove_file(&path)
                .with_context(|| format!("clearing ignored output from {} at {}", made.wire, path.display()))?;
            removed += 1;
        }
        let mut dir = Path::new(rel).parent();
        while let Some(d) = dir.filter(|d| !d.as_os_str().is_empty()) {
            parents.insert(d.to_path_buf());
            dir = d.parent();
        }
    }
    // Deepest first, so that a folder emptied of folders goes too.
    for dir in parents.iter().rev() {
        let _ = fs::remove_dir(at.join(dir));
    }
    let _ = fs::remove_file(made_file(record));
    if removed > 0 && crate::trace::on() {
        eprintln!("[trace] removed {removed} ignored file(s) that commands for wire `{}` made", made.wire);
    }
    Ok(removed)
}

/// After a command for `wire`: add the ignored files it made to the record.
fn note_made(record: &Path, at: &Path, wire: &str, files: Vec<String>) {
    let mut all: Vec<String> = match read_made(record) {
        Some(m) if m.wire == wire => m.files.into_iter().filter(|r| at.join(r).is_file()).collect(),
        _ => Vec::new(),
    };
    let known: std::collections::HashSet<String> = all.iter().cloned().collect();
    all.extend(files.into_iter().filter(|f| removable(f) && !known.contains(f)));
    if all.is_empty() {
        let _ = fs::remove_file(made_file(record));
        return;
    }
    if let Some(dir) = record.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_vec(&Made { wire: wire.to_string(), files: all }) {
        let _ = crate::repo::atomic_write(made_file(record), text);
    }
}

pub fn registered(repo: &Repo, index: usize) -> bool {
    registered_at(repo, &folder(repo, index))
}

/// Legacy numbered slots still contain reclaimable intermediates after an
/// upgrade. Use their own record, never the new clone slot's HEAD.
pub fn registered_at(repo: &Repo, path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let record = repo.state.join("slots/held").join(format!("{name}.json"));
    let Some(held) = fs::read(record)
        .ok()
        .and_then(|b| serde_json::from_slice::<Held>(&b).ok())
    else {
        return false;
    };
    crate::storage::verified(repo, path) && head_of(path).as_ref() == Some(&held.head)
}

fn held_file(repo: &Repo, index: usize) -> PathBuf {
    repo.state
        .join("slots")
        .join("held")
        .join(format!("{}.json", slot_name(repo, index)))
}

/// The commit a detached build folder is at, read from its files.
fn head_of(at: &Path) -> Option<String> {
    if !at.join(".git").is_file() {
        return None;
    }
    let text = fs::read_to_string(crate::wire::git_dir(at).ok()?.join("HEAD")).ok()?;
    let id = text.trim();
    (id.len() >= 40 && id.chars().all(|c| c.is_ascii_hexdigit())).then(|| id.to_string())
}

/// More paths than this to rewrite, and the whole folder is brought instead.
const QUICK_LIMIT: usize = 2000;

/// Bring slot `index`'s folder to `commit`: only the paths that can differ
/// when what it holds is on record, else the whole folder.
fn bring(repo: &Repo, index: usize, at: &Path, commit: &str, wire: &str) -> Result<()> {
    bring_at(repo, &held_file(repo, index), at, commit, wire).map(|_| ())
}

/// As [`bring`], for the folder whose record is `record`. Returns what was
/// made when the folder had to be made whole.
fn bring_at(
    repo: &Repo,
    record: &Path,
    at: &Path,
    commit: &str,
    wire: &str,
) -> Result<Option<crate::wire::Materialized>> {
    let removed = clear_others(at, record, wire)?;
    if removed > 0 {
        eprintln!("crosstalk: cleared {removed} ignored file(s) generated by another wire. Only tracked and seeded inputs are shared.");
    }
    let held: Option<Held> = fs::read(record).ok().and_then(|b| serde_json::from_slice(&b).ok());
    // From here the record no longer says what the folder holds, until the
    // command has run and it is written again.
    let _ = fs::remove_file(record);
    if let Some(held) = held {
        if head_of(at).as_deref() == Some(held.head.as_str()) {
            let _t = crate::trace::span("kept build folder, changed paths only");
            match quick(repo, at, &held, commit) {
                Ok(()) => return Ok(None),
                Err(e) if crate::trace::on() => eprintln!("[trace] the whole folder instead: {e:#}"),
                Err(_) => {}
            }
        }
    }
    let _t = crate::trace::span("kept build folder, every file");
    crate::trunkcheck::prepare_made(repo, at, commit)
}

/// Before a compile in the folder `at`: see [`crate::cargo::settle_cmake`].
/// Asked every time, and not only when build output is copied, because
/// folders filled by an earlier xt still hold such caches.
pub fn settle_cmake(target: &Path) {
    let _t = crate::trace::span("CMake caches");
    match crate::cargo::settle_cmake(target) {
        0 => {}
        n => eprintln!(
            "crosstalk: {n} CMake cache(s) here named the folder this build output was copied from, which CMake refuses: \
             removed, and CMake configures again if it needs to"
        ),
    }
}

/// The record of what the gate lane holds; see [`Held`].
fn lane_record(repo: &Repo) -> PathBuf {
    repo.state.join("slots").join("held").join("lane.json")
}

/// Bring the gate lane to `commit`. It is kept from plug to plug like a
/// build slot's folder, of real copies laid out as builds see them, so only
/// what differs from the last plug is written and its build output stays
/// valid. Returns what was made when it had to be made whole.
pub fn bring_lane(repo: &Repo, at: &Path, commit: &str, wire: &str) -> Result<Option<crate::wire::Materialized>> {
    bring_at(repo, &lane_record(repo), at, commit, wire)
}

/// After a plug's checks for `wire`, which began at `since`: put on record
/// what the gate lane holds, so that the next plug rewrites only what
/// differs, and the ignored files the checks made.
pub fn lane_checked(at: &Path, repo: &Repo, wire: &str, since: SystemTime) {
    note_made(&lane_record(repo), at, wire, ignored_made(at, since));
    let Some(commit) = head_of(at) else { return };
    let Ok(listing) = git(at, ["status", "--porcelain", "-z", "--untracked-files=all"]) else { return };
    let mut held = Held { head: commit.clone(), ..Held::default() };
    for (state, rel) in entries(&listing) {
        match state.starts_with("??") {
            true => held.untracked.push(rel),
            false => held.tracked.push(rel),
        }
    }
    if head_of(at).as_deref() == Some(commit.as_str()) {
        keep_record_at(&lane_record(repo), held);
    }
}

/// Forget what the gate lane holds, as when it is removed.
pub fn forget_lane(repo: &Repo) {
    let _ = fs::remove_file(lane_record(repo));
}

/// Bring the folder from what `held` says it holds to `commit`, touching
/// only the paths that can differ. Git's porcelain (`checkout`, `restore`)
/// looks at every entry of the index even for one path, seconds in a large
/// repository, so the index entries are set from the commit directly and
/// only those files are written, through Git's own filters (Git LFS, line
/// endings). Fails, before changing anything, on what it does not handle;
/// the caller then brings the whole folder.
fn quick(repo: &Repo, at: &Path, held: &Held, commit: &str) -> Result<()> {
    const NULL: &str = "0000000000000000000000000000000000000000";
    // (mode, object, path) to set, and paths that `commit` does not have.
    let mut set: Vec<(String, String, String)> = Vec::new();
    let mut gone: Vec<String> = Vec::new();
    if held.head != commit {
        // Raw entries: `:<old mode> <new mode> <old id> <new id> <status>`, then the path.
        let diff = git(at, ["diff-tree", "-r", "-z", "--no-renames", &held.head, commit])?;
        let mut fields = diff.split('\0');
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [_, mode, _, id, status] = parts[..] else { anyhow::bail!("unexpected diff entry `{meta}`") };
            if status.starts_with('D') {
                gone.push(path.to_string());
            } else {
                set.push((mode.to_string(), id.to_string(), path.to_string()));
            }
        }
    }
    // What the command changed in tracked files, as `commit` has them.
    let known: std::collections::HashSet<&str> = set.iter().map(|(_, _, p)| p.as_str()).chain(gone.iter().map(String::as_str)).collect();
    let rest: Vec<&str> = held.tracked.iter().map(String::as_str).filter(|p| !known.contains(p)).collect();
    if set.len() + gone.len() + rest.len() + held.untracked.len() > QUICK_LIMIT {
        anyhow::bail!("{} paths to rewrite", set.len() + gone.len() + rest.len() + held.untracked.len());
    }
    if !rest.is_empty() {
        if rest.iter().map(|p| p.len() + 3).sum::<usize>() > 20_000 {
            anyhow::bail!("too many changed paths to name on a command line");
        }
        let mut args = vec!["--literal-pathspecs", "ls-tree", "-r", "-z", "--full-tree", commit, "--"];
        args.extend(rest.iter().copied());
        let listed = git(at, args)?;
        let mut found = std::collections::HashSet::new();
        for entry in listed.split('\0').filter(|e| !e.is_empty()) {
            // `<mode> <type> <id>\t<path>`
            let (meta, path) = entry.split_once('\t').context("unexpected ls-tree entry")?;
            let parts: Vec<&str> = meta.split(' ').collect();
            let [mode, _, id] = parts[..] else { anyhow::bail!("unexpected ls-tree entry `{entry}`") };
            found.insert(path.to_string());
            set.push((mode.to_string(), id.to_string(), path.to_string()));
        }
        gone.extend(rest.iter().filter(|p| !found.contains(**p)).map(|p| p.to_string()));
    }
    if let Some((_, _, p)) = set.iter().find(|(mode, _, _)| mode == "160000") {
        anyhow::bail!("{p} is a submodule");
    }
    // New attributes change how every file is written.
    let attributes = |p: &str| p == ".gitattributes" || p.ends_with("/.gitattributes");
    if set.iter().any(|(_, _, p)| attributes(p)) || gone.iter().any(|p| attributes(p)) {
        anyhow::bail!("the attributes changed");
    }

    // From here the folder changes. What the last command made and Git does
    // not know goes, as `git clean` would take it, and so do the files that
    // `commit` does not have.
    for rel in held.untracked.iter().chain(gone.iter()) {
        let path = at.join(rel);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(&path)?,
            Ok(_) => fs::remove_file(&path)?,
            Err(_) => {}
        }
    }
    let none = repo.state.join("no-hooks");
    fs::create_dir_all(&none)?;
    let quiet = format!("core.hooksPath={}", none.to_string_lossy().replace('\\', "/"));
    if !set.is_empty() || !gone.is_empty() {
        // The index first, so that checking out reads the new attributes.
        let mut info = String::new();
        for (mode, id, path) in &set {
            info.push_str(&format!("{mode} {id}\t{path}\0"));
        }
        for path in &gone {
            info.push_str(&format!("0 {NULL}\t{path}\0"));
        }
        git_stdin(at, ["update-index", "-z", "--index-info"], info.as_bytes(), &[])?;
    }
    if !set.is_empty() {
        let paths: String = set.iter().map(|(_, _, p)| format!("{p}\0")).collect();
        git_stdin(at, ["checkout-index", "-f", "-u", "-z", "--stdin"], paths.as_bytes(), &[])?;
    }
    if held.head != commit {
        git(at, ["-c", quiet.as_str(), "update-ref", "--no-deref", "HEAD", commit])?;
    }
    Ok(())
}

/// What a command changed in a build folder, outside `target`.
#[derive(Default)]
struct Changed {
    /// Files Git tracks (in the snapshot of the wire), changed.
    tracked: Vec<String>,
    /// New files Git neither tracks nor ignores.
    untracked: Vec<String>,
    /// Files written in folders, or under names, that Git ignores.
    ignored: Vec<String>,
}

/// Files under the ignored entries of `listing` written since `since`.
fn ignored_written(at: &Path, listing: &str, since: SystemTime) -> Vec<String> {
    let mut out = Vec::new();
    for (state, rel) in entries(listing) {
        let top = rel.split('/').next().unwrap_or("");
        if !state.starts_with("!!") || top == "target" || top == ".git" {
            continue;
        }
        let path = at.join(&rel);
        if path.is_dir() {
            for f in walkdir::WalkDir::new(&path).into_iter().flatten().filter(|f| f.file_type().is_file()) {
                if f.metadata().ok().and_then(|m| m.modified().ok()).is_some_and(|t| t >= since) {
                    if let Ok(r) = f.path().strip_prefix(at) {
                        out.push(r.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        } else if fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|t| t >= since) {
            out.push(rel);
        }
    }
    out
}

/// The ignored files written in `at` since `since`.
fn ignored_made(at: &Path, since: SystemTime) -> Vec<String> {
    match git(at, ["status", "--porcelain", "-z", "--untracked-files=no", "--ignored=matching"]) {
        Ok(listing) => ignored_written(at, &listing, since),
        Err(_) => Vec::new(),
    }
}

/// After a command in a build folder brought to `commit`: what it changed
/// outside `target`, and the record of what the folder now holds, from one
/// look by Git. No record when the command moved the folder's HEAD.
fn after_command(at: &Path, commit: &str, since: SystemTime) -> (Changed, Option<Held>) {
    let Ok(listing) = git(at, ["status", "--porcelain", "-z", "--untracked-files=all", "--ignored=matching"]) else {
        return (Changed::default(), None);
    };
    let mut held = Held { head: commit.to_string(), ..Held::default() };
    let mut out = Changed { ignored: ignored_written(at, &listing, since), ..Changed::default() };
    for (state, rel) in entries(&listing) {
        if state.starts_with("??") {
            held.untracked.push(rel.clone());
        } else if !state.starts_with("!!") {
            held.tracked.push(rel.clone());
        }
        let top = rel.split('/').next().unwrap_or("");
        if top == "target" || top == ".git" || state.starts_with("!!") {
            continue;
        }
        if state.starts_with("??") {
            out.untracked.push(rel);
        } else if !state.contains('D') {
            out.tracked.push(rel);
        }
    }
    let moved = head_of(at).as_deref() != Some(commit);
    (out, (!moved).then_some(held))
}

/// Put on record what slot `index`'s folder holds; see [`Held`].
fn keep_record(repo: &Repo, index: usize, held: Option<Held>) {
    let Some(held) = held else { return };
    keep_record_at(&held_file(repo, index), held);
}

fn keep_record_at(record: &Path, held: Held) {
    if let Some(dir) = record.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_vec(&held) {
        let _ = crate::repo::atomic_write(record, text);
    }
}

/// Which of `paths` the commit has, by one question to Git.
fn in_commit(root: &Path, commit: &str, paths: &[String]) -> Vec<bool> {
    if paths.is_empty() {
        return Vec::new();
    }
    let input: String = paths.iter().map(|p| format!("{commit}:{p}\n")).collect();
    match git_stdin(root, ["cat-file", "--batch-check"], input.as_bytes(), &[]) {
        Ok(out) => {
            let lines: Vec<&str> = out.lines().collect();
            (0..paths.len()).map(|i| lines.get(i).is_some_and(|l| !l.ends_with(" missing"))).collect()
        }
        // Unsure: as if the commit had them, so that nothing is brought back.
        Err(_) => vec![true; paths.len()],
    }
}

/// What a warm build did beside running the command.
pub struct Warm {
    pub snapshot: String,
    pub folder: PathBuf,
    /// Where in that folder the command ran: the same place inside it as
    /// the command was started from in the wire.
    pub ran_in: PathBuf,
    pub outputs: Outputs,
    /// Files of the wire's own that the command changed, copied back into it.
    pub copied: Vec<String>,
    /// New files the command made, ignored or not, left in the build folder:
    /// `--take` brings one into the wire.
    pub left: Vec<String>,
    /// Files the command changed that the wire had changed meanwhile, left alone.
    pub skipped: Vec<String>,
    /// Git-ignored paths present in the wire that the slot's folder lacked when
    /// a build failed (such as generated bundles or `node_modules`).
    pub missing_ignored: Vec<String>,
}

/// Run `command` in slot `index`'s build folder with the files of the wire
/// at `root`, then copy back what it changed. Returns its exit code.
/// Bring slot `index`'s folder (the caller holds the slot) to `commit`, with
/// the seed list's files, and run `f` there. What the folder then holds is
/// put on record, as after a build, so the next build there rewrites only
/// what differs.
pub fn in_slot<T>(repo: &Repo, index: usize, commit: &str, wire: &str, f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let at = folder(repo, index);
    if let Err(e) = bring(repo, index, &at, commit, wire) {
        return Err(SlotFault { index, folder: at, why: format!("{e:#}") }.into());
    }
    for failed in crate::seed::fill(repo, &at).failed {
        eprintln!("crosstalk: not seeded into slot {index}'s folder: {failed}");
    }
    let _target = BuildTarget::begin(repo, &at)?;
    settle_cmake(&at.join("target"));
    let since = SystemTime::now();
    if !repo.single_target() {
        std::env::set_var("XT_KEEP_INCREMENTAL", "1");
    }
    let out = f(&at);
    let (changed, held) = after_command(&at, commit, since);
    keep_record(repo, index, held);
    note_made(&held_file(repo, index), &at, wire, changed.ignored);
    out
}

/// A build slot's folder that could not be made ready for a build: a fault
/// of the slot, before the command ran, not of the build.
#[derive(Debug)]
pub struct SlotFault {
    pub index: usize,
    pub folder: PathBuf,
    pub why: String,
}

impl std::fmt::Display for SlotFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "slot {}'s folder ({}) could not be brought to this wire's files: {}. That is a fault of the slot, not of \
             this build, which runs in the wire instead, as `--here` would. The next build there makes the folder again.",
            self.index,
            self.folder.display(),
            self.why
        )
    }
}

impl std::error::Error for SlotFault {}

/// A warm folder retains artifacts of other builds. Cargo can confirm its
/// outputs even when they were fresh and no file time changed.
pub struct Outputs {
    since: SystemTime,
    artifacts: std::collections::HashSet<String>,
    fresh: std::collections::HashSet<String>,
    pub programs: Vec<PathBuf>,
}

impl Outputs {
    pub fn new() -> Self {
        Self {
            since: SystemTime::now(),
            artifacts: Default::default(),
            fresh: Default::default(),
            programs: Vec::new(),
        }
    }
    pub fn cargo_origin(&self, path: &Path) -> Option<&'static str> {
        let k = crate::procs::fold(path);
        self.artifacts.contains(&k).then(|| if self.fresh.contains(&k) { "cargo-fresh" } else { "cargo-built" })
    }
    pub fn build(&mut self, repo: &Repo, command: &[String], opts: crate::slots::RunOptions<'_>) -> Result<i32> {
        use std::io::{BufRead, BufReader, Write};
        let end = command.iter().position(|a| a == "--").unwrap_or(command.len());
        let args = &command[..end];
        let cargo = Path::new(&command[0]).file_stem().is_some_and(|s| s.eq_ignore_ascii_case("cargo"));
        let supported = args.iter().any(|a| matches!(a.as_str(),
            "build" | "b" | "check" | "c" | "test" | "t" | "run" | "r" | "bench" | "rustc"));
        if !cargo || !supported {
            return crate::slots::run_with(repo, command, opts);
        }
        let mut cmd = command.to_vec();
        let forward = args.iter().any(|a| a == "--message-format" || a.starts_with("--message-format="));
        if !forward {
            cmd.insert(end, "--message-format=json-render-diagnostics".into());
        }
        crate::slots::run_piped(repo, &cmd, opts, |stdout| {
            let mut lines = BufReader::new(stdout);
            let mut line = Vec::new();
            let mut messages = true;
            while lines.read_until(b'\n', &mut line)? > 0 {
                let mut show = true;
                if messages {
                    if let Ok(msg) = serde_json::from_slice::<serde_json::Value>(&line) {
                        match msg["reason"].as_str() {
                            Some("compiler-artifact") => {
                                for file in msg["filenames"].as_array().into_iter().flatten().chain([&msg["executable"]]) {
                                    if let Some(path) = file.as_str() {
                                        // Cargo inherits the shell's spelling of the working directory.
                                        // Keep the same long path as the wire record, including when
                                        // Windows TEMP or the user profile is an 8.3 alias.
                                        let long = crate::procs::long_name(Path::new(path));
                                        let file = long.as_ref();
                                        let internal = file.parent().and_then(Path::file_name)
                                            .is_some_and(|n| n == "deps" || n == "build");
                                        if (msg["executable"].as_str() == Some(path)
                                            || file.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll")))
                                            && !internal && !self.programs.iter().any(|p| p == file)
                                        {
                                            self.programs.push(file.to_owned());
                                        }
                                        let key = crate::procs::fold(file);
                                        if msg["fresh"] == true {
                                            self.fresh.insert(key.clone());
                                        }
                                        self.artifacts.insert(key);
                                    }
                                }
                                show = forward;
                            }
                            Some("build-finished") => {
                                messages = false;
                                show = forward;
                            }
                            Some("compiler-message" | "build-script-executed") => show = forward,
                            _ => {}
                        }
                    }
                }
                if show {
                    std::io::stdout().write_all(&line)?;
                }
                line.clear();
            }
            Ok(())
        })
    }

    pub(crate) fn verify(&self, from: &Path) -> Result<()> {
        for entry in walkdir::WalkDir::new(from).follow_root_links(false) {
            let entry = entry?;
            if entry.file_type().is_dir() {
                continue;
            }
            let path = entry.path();
            let fresh = modified(path).is_some_and(|t| t >= self.since && t <= SystemTime::now());
            if self.artifacts.contains(&crate::procs::fold(path)) {
                eprintln!("crosstalk: Cargo confirmed {}", path.display());
            }
            if !entry.file_type().is_file() || !(fresh || self.artifacts.contains(&crate::procs::fold(path))) {
                anyhow::bail!("{} was not built by this command. It may belong to an earlier build in this slot. Cargo reported {} artifact paths. Use the exact package, profile and target, and allow Cargo JSON messages for fresh builds", path.display(),self.artifacts.len());
            }
        }
        Ok(())
    }
}

/// The paths of `--with`, relative to the wire at `root`: files Git ignores
/// that one build needs, in the wire or else in the main folder. Checked
/// before the build waits for a slot.
pub fn extras(repo: &Repo, root: &Path, cwd: &Path, asked: &[PathBuf]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for path in asked {
        let abs = if path.is_absolute() { path.clone() } else { cwd.join(path) };
        let (_, rel) = crate::wire::locate(repo, &abs)
            .filter(|(r, _)| crate::repo::same_path(r, root))
            .with_context(|| format!("--with {}: not a path inside this wire", path.display()))?;
        let rel = rel.to_string_lossy().replace('\\', "/");
        if !removable(&rel) {
            anyhow::bail!("--with {}: name a file or folder of the wire that is not build output", path.display());
        }
        if !git(root, ["ls-files", "--", &rel])?.is_empty() {
            anyhow::bail!("--with {rel}: Git tracks files there, and a build has those already");
        }
        if !root.join(&rel).exists() && !repo.main.join(&rel).exists() {
            anyhow::bail!("--with {rel}: it is neither in this wire nor in the main folder");
        }
        out.push(rel);
    }
    Ok(out)
}

/// Copy the paths `with` into the build folder `at` as plain files, which a
/// wire's own may not be (they can be links into its base). On record as
/// made for this wire before the command runs, so that they are cleared even
/// if it is killed. Returns the files copied; one that is there already stays.
fn lend(repo: &Repo, root: &Path, at: &Path, record: &Path, wire: &str, with: &[String]) -> Result<Vec<String>> {
    let mut lent = Vec::new();
    for rel in with {
        let from = Some(root.join(rel)).filter(|p| p.exists()).unwrap_or_else(|| repo.main.join(rel));
        let cloner = crate::fsclone::Cloner::for_paths(&from, at);
        for entry in walkdir::WalkDir::new(&from).follow_links(true) {
            let entry = entry.with_context(|| format!("reading {}", from.display()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let inner = entry.path().strip_prefix(&from).unwrap_or(Path::new(""));
            let to = if inner.as_os_str().is_empty() { at.join(rel) } else { at.join(rel).join(inner) };
            if fs::symlink_metadata(&to).is_ok() {
                continue;
            }
            if let Some(dir) = to.parent() {
                fs::create_dir_all(dir)?;
            }
            cloner.clone_file(entry.path(), &to).with_context(|| format!("copying {} into the build folder", to.display()))?;
            lent.push(to.strip_prefix(at).unwrap_or(&to).to_string_lossy().replace('\\', "/"));
        }
        eprintln!("crosstalk: --with {rel}: copied into the build folder for this build only");
    }
    if !lent.is_empty() {
        note_made(record, at, wire, lent.clone());
    }
    Ok(lent)
}

/// Remove what [`lend`] copied, and the folders that leaves empty.
fn take_back(at: &Path, lent: &[String]) {
    let mut dirs = std::collections::BTreeSet::new();
    for rel in lent {
        let _ = fs::remove_file(at.join(rel));
        dirs.extend(Path::new(rel).ancestors().skip(1).filter(|d| !d.as_os_str().is_empty()).map(Path::to_path_buf));
    }
    for dir in dirs.iter().rev() {
        let _ = fs::remove_dir(at.join(dir));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    repo: &Repo,
    root: &Path,
    wire: &str,
    index: usize,
    command: &[String],
    limit: Option<std::time::Duration>,
    extra_env: &[(&str, &str)],
    taking: bool,
    required: &[PathBuf],
    with: &[String],
    target: &mut Option<BuildTarget>,
) -> Result<(i32, Warm)> {
    // One look at the wire serves the snapshot and, through the times of its
    // uncommitted files, the copy back: a file the wire changed while the
    // command ran is left alone.
    let looked = SystemTime::now();
    let listing = crate::wire::status(root, &["-z", "--untracked-files=all"])?;
    let before: Vec<(String, Option<SystemTime>)> =
        entries(&listing).into_iter().map(|(_, rel)| { let when = modified(&root.join(&rel)); (rel, when) }).collect();
    let commit = match crate::checkpoint::snapshot_from(root, &listing, &format!("files of wire {wire} for a build"))? {
        Some(c) => c,
        None => git(root, ["rev-parse", "HEAD"])?,
    };
    let at = folder(repo, index);
    if let Err(e) = bring(repo, index, &at, &commit, wire) {
        return Err(SlotFault { index, folder: at, why: format!("{e:#}") }.into());
    }
    for failed in crate::seed::fill(repo, &at).failed {
        eprintln!("crosstalk: not seeded into slot {index}'s folder: {failed}");
    }
    *target = BuildTarget::begin(repo, &at)?;
    let lent = lend(repo, root, &at, &held_file(repo, index), wire, with)?;
    if let Some(parent) = last_file(repo, wire).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = crate::repo::atomic_write(last_file(repo, wire), index.to_string());
    // The same place inside the folder as the command was started from in the wire.
    let cwd = std::env::current_dir()?;
    let inside = crate::wire::locate(repo, &cwd).map(|(_, rel)| rel).unwrap_or_default();
    let run_at = at.join(&inside);
    settle_cmake(&at.join("target"));
    let since = SystemTime::now();
    // Compiles here keep their incremental state (see `rustcache`).
    if !repo.single_target() {
        std::env::set_var("XT_KEEP_INCREMENTAL", "1");
    }
    let run_at = if run_at.is_dir() { run_at } else { at.clone() };
    crate::seed::required(repo, &at, &run_at, required)?;
    let opts = crate::slots::RunOptions { limit, cwd: Some(&run_at), keep_target_dir: false, extra_env };
    let mut outputs = Outputs { since, artifacts: Default::default(), fresh: Default::default(), programs: Vec::new() };
    let code = if taking { outputs.build(repo, command, opts)? } else { crate::slots::run_with(repo, command, opts)? };
    // For this command only: the next must not find by luck what it lacks.
    take_back(&at, &lent);
    let (made, held) = after_command(&at, &commit, since);
    keep_record(repo, index, held);
    // New files, ignored or not, stay in the folder: test output and
    // generated folders as often as wanted files, and copying them into the
    // wire cost room and blocked its plug. `--take` brings in what is wanted.
    let mut left = made.untracked.clone();
    left.extend(made.ignored.iter().cloned());
    note_made(&held_file(repo, index), &at, wire, made.ignored);
    let changed = made.tracked;
    // Changes to the wire's own files come back into it, unless the wire
    // changed the file meanwhile: an uncommitted file whose time moved, a
    // committed one written since the look, or one the commit has that is
    // gone from the wire.
    let missing_ignored = if code != 0 {
        crate::seed::ignored_inputs_in(root)
            .into_iter()
            .filter(|rel| fs::symlink_metadata(at.join(rel)).is_err())
            .collect()
    } else {
        Vec::new()
    };
    let mut warm = Warm {
        snapshot: commit.clone(),
        folder: at.clone(),
        ran_in: run_at,
        outputs,
        copied: Vec::new(),
        left,
        skipped: Vec::new(),
        missing_ignored,
    };
    let gone: Vec<String> = changed
        .iter()
        .filter(|rel| !before.iter().any(|(r, _)| r == *rel) && modified(&root.join(rel)).is_none())
        .cloned()
        .collect();
    let gone_had = in_commit(root, &commit, &gone);
    for rel in changed {
        let now = modified(&root.join(&rel));
        let edited_meanwhile = match before.iter().find(|(r, _)| *r == rel) {
            Some((_, then)) => now != *then,
            None => match now {
                Some(t) => t >= looked,
                None => gone.iter().position(|g| *g == rel).is_some_and(|i| gone_had[i]),
            },
        };
        if edited_meanwhile {
            warm.skipped.push(rel);
            continue;
        }
        let (from, to) = (at.join(&rel), root.join(&rel));
        let copied = (|| -> Result<()> {
            let parent = Path::new(&rel).parent().unwrap_or(Path::new(""));
            // A linked folder or a protected file becomes the wire's own first.
            crate::wire::own(root, Path::new(&rel), false).or_else(|_| crate::wire::own(root, parent, false))?;
            if let Some(dir) = to.parent() {
                fs::create_dir_all(dir)?;
            }
            if to.exists() {
                fs::remove_file(&to)?;
            }
            crate::fsclone::Cloner::for_paths(&from, &to).clone_file(&from, &to)?;
            fs::OpenOptions::new().write(true).open(&to)?.set_modified(SystemTime::now())?;
            Ok(())
        })();
        match copied {
            Ok(()) => warm.copied.push(rel),
            Err(_) => warm.skipped.push(rel),
        }
    }
    Ok((code, warm))
}

/// For the last line of `xt build`, which is the one read: what came back
/// into the wire, or nothing.
/// `paths` for people: a folder with several of them named once, with how
/// many, so that thirteen thousand generated files take one line.
fn grouped(paths: &[String]) -> Vec<String> {
    let mut groups: Vec<(String, usize)> = Vec::new();
    for p in paths {
        let parts: Vec<&str> = p.split('/').collect();
        let key = match parts.len() > 2 {
            true => format!("{}/{}/", parts[0], parts[1]),
            false => p.clone(),
        };
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => *n += 1,
            None => groups.push((key, 1)),
        }
    }
    groups
        .into_iter()
        .map(|(k, n)| match n {
            1 => paths.iter().find(|p| p.starts_with(&k)).cloned().unwrap_or(k),
            n => format!("{k} ({n} files)"),
        })
        .collect()
}

pub fn summary(w: &Warm) -> String {
    if w.copied.is_empty() && w.skipped.is_empty() && w.left.is_empty() {
        return String::new();
    }
    let names = |v: &[String]| {
        let mut s = v.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        if v.len() > 3 {
            s.push_str(&format!(" and {} more", v.len() - 3));
        }
        s
    };
    let mut parts = Vec::new();
    if !w.copied.is_empty() {
        parts.push(format!("copied back {} changed file(s) ({})", w.copied.len(), names(&w.copied)));
    }
    if !w.left.is_empty() {
        parts.push(format!("{} new file(s) left in the build folder ({})", w.left.len(), names(&grouped(&w.left))));
    }
    if !w.skipped.is_empty() {
        parts.push(format!("left {} the wire changed meanwhile in the build folder", w.skipped.len()));
    }
    format!("; {}", parts.join("; "))
}

/// Warm every slot's folder at once, ahead of time: run `command` in each,
/// one slot after another as each comes free, with trunk's files, so that
/// each compiles every crate once for real and keeps the incremental state.
/// Returns each slot's exit code and seconds.
/// Who the ignored files a warm-up makes are for: trunk, which no wire is.
const WARM_UP: &str = " warm-up";

pub fn warm_up(repo: &Repo, command: &[String], limit: Option<std::time::Duration>) -> Result<Vec<(usize, i32, u64)>> {
    let commit = repo.trunk_commit()?;
    if !repo.single_target() {
        std::env::set_var("XT_KEEP_INCREMENTAL", "1");
    }
    let mut out = Vec::new();
    let count = if repo.single_target() { 1 } else { repo.build_slots() };
    for index in 0..count {
        let _slot = crate::slots::acquire_index(repo, index, "warm-up", &command.join(" "))?;
        let began = std::time::Instant::now();
        let at = folder(repo, index);
        let whole = command.join(" ");
        let mut budget = crate::budget::Budget::start(repo, index, &at, &[&whole], !at.join("target").is_dir())?;
        bring(repo, index, &at, &commit, WARM_UP).with_context(|| format!("preparing slot {index}'s folder"))?;
        for failed in crate::seed::fill(repo, &at).failed {
            eprintln!("crosstalk: not seeded into slot {index}'s folder: {failed}");
        }
        let _target = BuildTarget::begin(repo, &at)?;
        eprintln!("crosstalk: warming slot {index}'s folder ({})", at.display());
        let since = SystemTime::now();
        let code = crate::slots::run_in(repo, command, limit, Some(&at))?;
        if let Some(b) = &mut budget {
            b.finished(&whole, code == 0);
        }
        let (made, held) = after_command(&at, &commit, since);
        keep_record(repo, index, held);
        note_made(&held_file(repo, index), &at, WARM_UP, made.ignored);
        if code == 0 && repo.single_target() && at.join("Cargo.lock").is_file() && at.join("target").is_dir() {
            crate::cargo::save(repo, &at, None, None)?;
        }
        drop(_target);
        crate::housekeep::trim_slot(repo, index);
        crate::storage::bound_slot(repo, index);
        out.push((index, code, began.elapsed().as_secs()));
    }
    Ok(out)
}

/// Reclaim only detached worktrees we created, registered in this repo
/// and still at the recorded commit. An arbitrary numeric folder or a
/// junction under slots is never permission to remove its contents.
pub fn retired_index(repo: &Repo, path: &Path, keep: usize) -> Option<usize> {
    let name = path.file_name()?.to_str()?;
    let i: usize = name.strip_prefix("cow-").unwrap_or(name).parse().ok()?;
    if name != i.to_string() && name != format!("cow-{i}") { return None; }
    (i >= keep || path != folder(repo, i)).then_some(i)
}

pub fn pristine(path: &Path) -> bool {
    git(path, ["status", "--porcelain", "--ignored", "--untracked-files=normal"])
        .is_ok_and(|out| out.is_empty())
}

pub fn remove_idle(repo: &Repo, keep: usize) -> usize {
    let root = repo.cfg.xt_dir.join("slots");
    if crate::links::is_link(&root) || crate::links::is_link(&repo.cfg.xt_dir) {
        return 0;
    }
    let Ok(dir) = fs::read_dir(&root) else { return 0 };
    let mut removed = 0;
    let mut users = None;
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(i) = retired_index(repo, &path, keep) else { continue; };
        if !crate::temporary::plain(&path.join(".git")) {
            continue;
        }
        let Ok(Some(_slot)) = crate::slots::try_index(repo, i, "xt", "reclaiming a warm folder") else { continue };
        let record = repo.state.join("slots/held").join(format!("{}.json", entry.file_name().to_string_lossy()));
        if !crate::temporary::plain(&record) { continue; }
        let Some(held) = fs::read(&record).ok().and_then(|b| serde_json::from_slice::<Held>(&b).ok()) else { continue };
        if head_of(&path).as_ref() != Some(&held.head)
            || !crate::git::worktrees(&repo.main).is_ok_and(|trees| {
                trees.iter().any(|w| w.branch.is_none() && w.head == held.head && crate::procs::fold(&w.path) == crate::procs::fold(&path))
            })
        {
            continue;
        }
        if users.get_or_insert_with(|| crate::wire::Users::look(repo)).of(&path).is_some() {
            continue;
        }
        // Only the owner's explicit --warm-builds off request passes zero.
        // It discards the current mode's generated output as before. A GC
        // pass or mode migration never inherits that permission.
        let discard = keep == 0 && path == folder(repo, i)
            && git(&path, ["status", "--porcelain", "--untracked-files=no"]).is_ok_and(|s| s.is_empty());
        if !discard && !pristine(&path) {
            let mut plan = crate::storage::Plan::default();
            crate::storage::retire_cache(&path, &mut plan);
            if plan.removed_files > 0 {
                eprintln!("crosstalk: retired {} idle Cargo files in {}. Kept other contents.", plan.removed_files, path.display());
            }
            continue;
        }
        // Outside main we lock against pruning while a drive is detached.
        // Release only our own lock. Let Git recheck cleanliness without force.
        let name = path.to_string_lossy();
        let Ok(admin) = git(&path, ["rev-parse", "--absolute-git-dir"]) else { continue };
        let locked = fs::read_to_string(Path::new(admin.trim()).join("locked"))
            .is_ok_and(|reason| reason.trim() == "crosstalk");
        if locked && git(&repo.main, ["worktree", "unlock", &name]).is_err() {
            continue;
        }
        let mut args = vec!["worktree", "remove"];
        if discard { args.push("--force"); }
        args.push(&name);
        if git(&repo.main, args).is_ok() {
            let _ = fs::remove_file(made_file(&record));
            let _ = fs::remove_file(record);
            removed += 1;
        } else if locked {
            let _ = git(&repo.main, ["worktree", "lock", "--reason", "crosstalk", &name]);
        }
    }
    removed
}

/// The lines a warm build says on stderr after its command.
pub fn describe(w: &Warm) -> String {
    let some = |v: &[String]| {
        let mut s = v.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        if v.len() > 5 {
            s.push_str(&format!(" and {} more", v.len() - 5));
        }
        s
    };
    let mut out = String::new();
    if !w.copied.is_empty() {
        out.push_str(&format!("crosstalk: copied back into this wire what the command changed: {}\n", some(&w.copied)));
    }
    if !w.left.is_empty() {
        let folder = w.ran_in.strip_prefix(&w.folder).map(|p| p.to_path_buf()).unwrap_or_default();
        let note = match folder.as_os_str().is_empty() {
            true => String::new(),
            false => format!(", relative to {}", folder.display()),
        };
        out.push_str(&format!(
            "crosstalk: new file(s) the command made were left in the build folder ({}), not copied into this wire: {}. \
             To bring one in, run the build again with `--take <path>`{note}; the next build of another wire removes \
             the ignored ones.\n",
            w.folder.display(),
            some(&grouped(&w.left))
        ));
    }
    if !w.skipped.is_empty() {
        out.push_str(&format!(
            "crosstalk: not copied back, because this wire changed them while the command ran (the build folder has the command's copy, {}): {}\n",
            w.folder.display(),
            some(&w.skipped)
        ));
    }
    if !w.missing_ignored.is_empty() {
        out.push_str(&format!(
            "crosstalk: note: this wire has Git-ignored path(s) that this slot's folder lacks: {}. If the build failed \
             for a missing generated file or dependency, run with `--here` or ask the owner to add it to `xt init --seed`.\n",
            some(&w.missing_ignored)
        ));
    }
    out
}

/// Exists only while the slot (or trunk check) lock is held, including
/// publication of --take. Never adopt a target that we did not create.
pub struct BuildTarget {
    path: PathBuf,
    receipt: PathBuf,
    token: String,
}

impl BuildTarget {
    pub fn begin(repo: &Repo, at: &Path) -> Result<Option<Self>> {
        if !repo.single_target() {
            return Ok(None);
        }
        let path = at.join("target");
        let receipt = repo.state.join("target-owners").join(at.file_name().unwrap());
        anyhow::ensure!(
            crate::temporary::plain(&path)
                && crate::temporary::plain(&receipt)
                && crate::storage::verified(repo, at)
                && git(at, ["ls-files", "--", "target"])?.is_empty(),
            "refusing unverified, linked or tracked target at {}",
            path.display()
        );
        if path.try_exists()? {
            Self::recover(repo, at)?;
        }
        let token = format!("{}-{:?}", std::process::id(), SystemTime::now());
        fs::create_dir_all(receipt.parent().unwrap())?;
        let target = Self { path, receipt, token };
        // Restore holds the snapshot lock and resets workspace crates that
        // may embed paths from a different working directory.
        fs::create_dir(&target.path)?;
        crate::repo::atomic_write(&target.receipt, target.token.as_bytes())?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target.path.join(".xt-clone"))
            .and_then(|mut f| std::io::Write::write_all(&mut f, target.token.as_bytes()))?;
        crate::cargo::restore_into(repo, at, true)?;
        Ok(Some(target))
    }

    fn matches(&self) -> bool {
        let mark = self.path.join(".xt-clone");
        crate::temporary::plain(&mark)
            && crate::temporary::plain(&self.receipt)
            && !self.token.is_empty()
            && fs::read_to_string(mark).ok().as_ref() == Some(&self.token)
            && fs::read_to_string(&self.receipt).ok().as_ref() == Some(&self.token)
    }

    pub fn recover(repo: &Repo, at: &Path) -> Result<()> {
        let path = at.join("target");
        if !path.try_exists()? {
            return Ok(());
        }
        let receipt = repo.state.join("target-owners").join(at.file_name().unwrap());
        anyhow::ensure!(
            crate::temporary::plain(&receipt)
                && crate::storage::verified(repo, at)
                && git(at, ["ls-files", "--", "target"])?.is_empty(),
            "unverified build folder"
        );
        let token = fs::read_to_string(&receipt).unwrap_or_default();
        let old = Self { path, receipt, token };
        anyhow::ensure!(
            old.matches(),
            "unrecognized target at {} left intact",
            old.path.display()
        );
        drop(old);
        anyhow::ensure!(
            !at.join("target").try_exists()?,
            "previous target in use at {}",
            at.display()
        );
        Ok(())
    }
}

impl Drop for BuildTarget {
    fn drop(&mut self) {
        if !self.matches() {
            return;
        }
        if !crate::wire::is_in_use(&self.path) && crate::temporary::release(&self.path, ".xt-clone").is_ok() {
            let _ = fs::remove_file(&self.receipt);
        } else {
            eprintln!("crosstalk: target cleanup deferred for {}", self.path.display());
        }
    }
}
