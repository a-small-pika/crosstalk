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
    repo.cfg.xt_dir.join("slots").join(index.to_string())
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
fn entries(listing: &str) -> Vec<(String, String)> {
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

fn held_file(repo: &Repo, index: usize) -> PathBuf {
    repo.state.join("slots").join("held").join(format!("{index}.json"))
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
fn bring(repo: &Repo, index: usize, at: &Path, commit: &str) -> Result<()> {
    bring_at(repo, &held_file(repo, index), at, commit).map(|_| ())
}

/// As [`bring`], for the folder whose record is `record`. Returns what was
/// made when the folder had to be made whole.
fn bring_at(repo: &Repo, record: &Path, at: &Path, commit: &str) -> Result<Option<crate::wire::Materialized>> {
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

/// The record of what the gate lane holds; see [`Held`].
fn lane_record(repo: &Repo) -> PathBuf {
    repo.state.join("slots").join("held").join("lane.json")
}

/// Bring the gate lane to `commit`. It is kept from plug to plug like a
/// build slot's folder, of real copies laid out as builds see them, so only
/// what differs from the last plug is written and its build output stays
/// valid. Returns what was made when it had to be made whole.
pub fn bring_lane(repo: &Repo, at: &Path, commit: &str) -> Result<Option<crate::wire::Materialized>> {
    bring_at(repo, &lane_record(repo), at, commit)
}

/// After a plug's checks: put on record what the gate lane holds, so that the
/// next plug rewrites only what differs.
pub fn lane_checked(at: &Path, repo: &Repo) {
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

/// After a command in a build folder brought to `commit`: what it changed
/// outside `target` (changed and new files, and files written since `since`
/// in folders Git ignores), and the record of what the folder now holds,
/// from one look by Git. No record when the command moved the folder's HEAD.
fn after_command(at: &Path, commit: &str, since: SystemTime) -> (Vec<String>, Option<Held>) {
    let Ok(listing) = git(at, ["status", "--porcelain", "-z", "--untracked-files=all", "--ignored=matching"]) else {
        return (Vec::new(), None);
    };
    let mut held = Held { head: commit.to_string(), ..Held::default() };
    let mut out = Vec::new();
    for (state, rel) in entries(&listing) {
        if state.starts_with("??") {
            held.untracked.push(rel.clone());
        } else if !state.starts_with("!!") {
            held.tracked.push(rel.clone());
        }
        let top = rel.split('/').next().unwrap_or("");
        if top == "target" || top == ".git" {
            continue;
        }
        if state.starts_with("!!") {
            // Ignored: only what the command itself wrote is of interest.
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
        } else if !state.contains('D') {
            out.push(rel);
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
    pub folder: PathBuf,
    /// Where in that folder the command ran: the same place inside it as
    /// the command was started from in the wire.
    pub ran_in: PathBuf,
    pub outputs: Outputs,
    /// Files copied back into the wire.
    pub copied: Vec<String>,
    /// Those of them the wire did not have before: test output or leftovers
    /// as often as wanted files, and untracked until someone decides.
    pub new: Vec<String>,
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
pub fn in_slot<T>(repo: &Repo, index: usize, commit: &str, f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let at = folder(repo, index);
    if let Err(e) = bring(repo, index, &at, commit) {
        return Err(SlotFault { index, folder: at, why: format!("{e:#}") }.into());
    }
    for failed in crate::seed::fill(repo, &at).failed {
        eprintln!("crosstalk: not seeded into slot {index}'s folder: {failed}");
    }
    let since = SystemTime::now();
    std::env::set_var("XT_KEEP_INCREMENTAL", "1");
    let out = f(&at);
    let (_, held) = after_command(&at, commit, since);
    keep_record(repo, index, held);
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
}

impl Outputs {
    fn build(&mut self, repo: &Repo, command: &[String], opts: crate::slots::RunOptions<'_>) -> Result<i32> {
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
                                        self.artifacts.insert(crate::procs::fold(Path::new(path)));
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

    fn verify(&self, from: &Path) -> Result<()> {
        for entry in walkdir::WalkDir::new(from).follow_root_links(false) {
            let entry = entry?;
            if entry.file_type().is_dir() {
                continue;
            }
            let path = entry.path();
            let fresh = modified(path).is_some_and(|t| t >= self.since && t <= SystemTime::now());
            if !entry.file_type().is_file() || !(fresh || self.artifacts.contains(&crate::procs::fold(path))) {
                anyhow::bail!("{} was not built by this command. It may belong to an earlier build in this slot", path.display());
            }
        }
        Ok(())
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
    if let Err(e) = bring(repo, index, &at, &commit) {
        return Err(SlotFault { index, folder: at, why: format!("{e:#}") }.into());
    }
    for failed in crate::seed::fill(repo, &at).failed {
        eprintln!("crosstalk: not seeded into slot {index}'s folder: {failed}");
    }
    if let Some(parent) = last_file(repo, wire).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = crate::repo::atomic_write(last_file(repo, wire), index.to_string());
    // The same place inside the folder as the command was started from in the wire.
    let cwd = std::env::current_dir()?;
    let inside = crate::wire::locate(repo, &cwd).map(|(_, rel)| rel).unwrap_or_default();
    let run_at = at.join(&inside);
    let since = SystemTime::now();
    // Compiles here keep their incremental state (see `rustcache`).
    std::env::set_var("XT_KEEP_INCREMENTAL", "1");
    let run_at = if run_at.is_dir() { run_at } else { at.clone() };
    let opts = crate::slots::RunOptions { limit, cwd: Some(&run_at), keep_target_dir: false, extra_env };
    let mut outputs = Outputs { since, artifacts: Default::default() };
    let code = if taking {
        outputs.build(repo, command, opts)?
    } else {
        crate::slots::run_with(repo, command, opts)?
    };
    let (changed, held) = after_command(&at, &commit, since);
    keep_record(repo, index, held);
    // Back into the wire, unless the wire changed the file meanwhile: an
    // uncommitted file whose time moved, a committed one written since the
    // look, or one the commit has that is gone from the wire.
    let missing_ignored = if code != 0 {
        crate::seed::ignored_inputs_in(root)
            .into_iter()
            .filter(|rel| fs::symlink_metadata(at.join(rel)).is_err())
            .collect()
    } else {
        Vec::new()
    };
    let mut warm = Warm {
        folder: at.clone(),
        ran_in: run_at,
        outputs,
        copied: Vec::new(),
        new: Vec::new(),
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
        // Not in the wire, and not in what the command was given: it made it.
        let is_new = now.is_none() && gone.iter().position(|g| *g == rel).is_some_and(|i| !gone_had[i]);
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
            Ok(()) => {
                if is_new {
                    warm.new.push(rel.clone());
                }
                warm.copied.push(rel)
            }
            Err(_) => warm.skipped.push(rel),
        }
    }
    Ok((code, warm))
}

/// For the last line of `xt build`, which is the one read: what came back
/// into the wire, or nothing.
pub fn summary(w: &Warm) -> String {
    if w.copied.is_empty() && w.skipped.is_empty() {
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
        let new = match w.new.len() {
            0 => String::new(),
            n => format!(", {n} of them new and untracked ({})", names(&w.new)),
        };
        parts.push(format!("copied back {} file(s) ({}){new}", w.copied.len(), names(&w.copied)));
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
pub fn warm_up(repo: &Repo, command: &[String], limit: Option<std::time::Duration>) -> Result<Vec<(usize, i32, u64)>> {
    let commit = repo.trunk_commit()?;
    std::env::set_var("XT_KEEP_INCREMENTAL", "1");
    let mut out = Vec::new();
    for index in 0..repo.build_slots() {
        let _slot = crate::slots::acquire_index(repo, index, "warm-up", &command.join(" "))?;
        let began = std::time::Instant::now();
        let at = folder(repo, index);
        bring(repo, index, &at, &commit).with_context(|| format!("preparing slot {index}'s folder"))?;
        for failed in crate::seed::fill(repo, &at).failed {
            eprintln!("crosstalk: not seeded into slot {index}'s folder: {failed}");
        }
        eprintln!("crosstalk: warming slot {index}'s folder ({})", at.display());
        let since = SystemTime::now();
        let code = crate::slots::run_in(repo, command, limit, Some(&at))?;
        keep_record(repo, index, after_command(&at, &commit, since).1);
        crate::housekeep::trim_slot(repo, index);
        out.push((index, code, began.elapsed().as_secs()));
    }
    Ok(out)
}

/// Remove every warm build folder, as when warm builds are turned off.
/// Returns how many there were.
pub fn remove_all(repo: &Repo) -> usize {
    let Ok(dir) = fs::read_dir(repo.cfg.xt_dir.join("slots")) else { return 0 };
    let mut removed = 0;
    for entry in dir.flatten() {
        let path = entry.path();
        let _ = crate::wire::remove_worktree(repo, &path);
        let _ = fs::remove_dir_all(&path);
        if !path.exists() {
            removed += 1;
        }
    }
    let _ = fs::remove_dir_all(repo.state.join("slots").join("last"));
    let _ = fs::remove_dir_all(repo.state.join("slots").join("held"));
    removed
}

/// Copy a file or folder the command built out of the folder it ran in:
/// `spec` is `<path>` (to the same place under `to_dir`, the folder xt was
/// run from) or `<path>=<destination>`. Returns what was copied where, for
/// people. Build output stays in the slot's folder, which the next build of
/// any wire may overwrite, so this is how a built program is kept.
pub fn take(from_dir: &Path, to_dir: &Path, spec: &str, outputs: Option<&Outputs>) -> Result<String> {
    let (what, dest) = match spec.split_once('=') {
        Some((what, dest)) if !what.is_empty() && !dest.is_empty() => (what, Some(dest)),
        _ => (spec, None),
    };
    let from = from_dir.join(what);
    if !from.exists() {
        anyhow::bail!("`{what}` was not built: {} does not exist", from.display());
    }
    if let Some(outputs) = outputs {
        outputs.verify(&from)?;
    }
    let mut to = to_dir.join(dest.unwrap_or(what));
    // Into a folder, one that exists or one named with a closing slash,
    // under the file's own name, as `cp` does.
    let into_folder = dest.is_some_and(|d| d.ends_with('/') || d.ends_with('\\') || to.is_dir());
    if into_folder && from.is_file() {
        to.push(from.file_name().unwrap_or_default());
    }
    if crate::procs::fold(&from) == crate::procs::fold(&to) {
        return Ok(format!("{what} is already at {}", to.display()));
    }
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir)?;
    }
    let cloner = crate::fsclone::Cloner::for_paths(&from, &to);
    if from.is_dir() {
        let stats = crate::fsclone::clone_tree(&from, &to, &cloner, &|_, _| true)
            .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
        return Ok(format!("{what} ({} files) to {}", stats.files, to.display()));
    }
    if to.exists() {
        fs::remove_file(&to).with_context(|| format!("{} is in the way and could not be replaced (is it running?)", to.display()))?;
    }
    cloner.clone_file(&from, &to).with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    Ok(format!("{what} to {}", to.display()))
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
    if !w.new.is_empty() {
        out.push_str(&format!(
            "crosstalk: new in this wire, made by the command: {}. If that is test output, delete it or have Git ignore it: \
             an untracked file keeps the wire from being dropped.\n",
            some(&w.new)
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
