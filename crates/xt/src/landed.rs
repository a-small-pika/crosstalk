//! Wires whose work has landed. A wire is meant to be short-lived: once its
//! work is on trunk it is removed, at once when nothing uses it, or as soon
//! as the last process using it ends. Until then its build output is trimmed
//! to what is costly to make again, so that a wire kept open by a session for
//! hours does not hold gigabytes of incremental state.

use anyhow::Result;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::git::{git, git_ok};
use crate::repo::{dir_name, human, RemoveOptions, Repo};
use crate::wire;

/// What a plug did with its wire once it had landed.
#[derive(serde::Serialize, Clone, Debug)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum After {
    /// Removed at once.
    Removed { note: String },
    /// In use: removed as soon as nothing uses it.
    Queued { why: String, trimmed: u64 },
    /// Left as it is.
    Kept { why: String },
}

impl After {
    pub fn describe(&self) -> String {
        match self {
            After::Removed { note } => {
                format!(
                    "This wire was removed{note} (`--keep-wire` keeps one). Start the next piece of work in a new wire: \
                     `xt wire new <name>`."
                )
            }
            After::Queued { why, trimmed } => format!(
                "It is in use ({why}), so it will be removed as soon as nothing uses it, unless it gets new work first{}: \
                 run nothing more from it. Start the next piece of work in a new wire: `xt wire new <name>`. To run what \
                 has landed, `--keep-wire` keeps a wire after its plug.",
                match trimmed {
                    0 => String::new(),
                    n => format!("; its build output was trimmed by {}", human(*n)),
                }
            ),
            After::Kept { why } => format!("It was kept: {why}."),
        }
    }
}

/// After a landing: remove the wire, or mark it to be removed once nothing
/// uses it. `commit` is what landed; `keep` is `--keep-wire`.
pub fn after_landing(repo: &Repo, root: &Path, name: &str, commit: &str, keep: bool) -> After {
    if keep {
        return After::Kept { why: "--keep-wire was given".into() };
    }
    if !repo.cfg.drop_after_plug {
        return After::Kept { why: "this repository keeps landed wires (`xt init --drop-after-plug on` removes them)".into() };
    }
    // This process must not be what keeps the wire.
    let _ = std::env::set_current_dir(&repo.main);
    let head = git(root, ["rev-parse", "HEAD"]).unwrap_or_default();
    let trunk = repo.trunk_commit().unwrap_or_default();
    if head != commit && !git_ok(&repo.main, ["merge-base", "--is-ancestor", &head, &trunk]) {
        return After::Kept { why: "it has new commits since the plug began".into() };
    }
    // Assets it made or changed where the seed list puts files: Git did not
    // carry them, so removing the wire would lose them.
    let seeded = repo.record(name).map(|rec| crate::seed::changed(repo, &rec)).unwrap_or_default();
    if !seeded.is_empty() {
        return After::Kept {
            why: format!(
                "{} file(s) under the seed list's paths are new or changed in it, and Git did not carry them ({}). The \
                 owner copies the ones to keep into the main folder; `xt wire drop {name} --force` then removes it",
                seeded.len(),
                crate::checks::name_some(&seeded, 4)
            ),
        };
    }
    let users = wire::Users::look(repo);
    if let Some(used) = users.of_quickly(root) {
        let why = short_why(&used);
        if queue(repo, name, &head, None).is_err() {
            return After::Kept { why: format!("it is in use ({why}) and could not be marked for removal") };
        }
        let trimmed = trim(root).bytes;
        watch(repo, name);
        return After::Queued { why, trimmed };
    }
    match wire::drop_wire(repo, name, false) {
        Ok(d) => {
            let kept = match &d.kept_to {
                Some(to) => format!(" (kept files moved to {})", to.display()),
                None => String::new(),
            };
            After::Removed { note: kept }
        }
        Err(e) => {
            let text = format!("{e:#}");
            // Something took hold of it after the look: wait for it.
            if text.contains("in use") && queue(repo, name, &head, None).is_ok() {
                let trimmed = trim(root).bytes;
                watch(repo, name);
                return After::Queued { why: "something took hold of it".into(), trimmed };
            }
            After::Kept { why: text.lines().next().unwrap_or("").to_string() }
        }
    }
}

/// The processes using a wire, in a few words.
fn short_why(used: &wire::InUse) -> String {
    if used.holders.is_empty() {
        return "something holds it open".into();
    }
    let mut names: Vec<String> = used.holders.iter().take(3).map(|h| format!("pid {} {}", h.pid, h.program)).collect();
    if used.holders.len() > 3 {
        names.push(format!("{} more", used.holders.len() - 3));
    }
    format!("by {}", names.join(", "))
}

/// Mark a wire for removal. A landing gives no `options`, and leaves those a
/// caller of `--when-free` gave before it.
fn queue(repo: &Repo, name: &str, head: &str, options: Option<RemoveOptions>) -> Result<()> {
    let mut rec = repo.record(name).ok_or_else(|| anyhow::anyhow!("not registered"))?;
    if options.is_some() || rec.remove_when_free.is_none() {
        rec.remove_options = options;
    }
    rec.remove_when_free = Some(head.to_string());
    repo.save_record(&rec)
}

fn unqueue(repo: &Repo, name: &str) {
    if let Some(mut rec) = repo.record(name) {
        rec.remove_when_free = None;
        rec.remove_options = None;
        let _ = repo.save_record(&rec);
    }
}

/// Start a process that removes the wire as soon as nothing uses it. It
/// outlives this one; if it does not (a reboot, an agent's job that ends its
/// processes), `xt gc`, `xt wire new` and the next plug do the same.
fn watch(repo: &Repo, name: &str) {
    let Ok(me) = std::env::current_exe() else { return };
    let mut cmd = crate::procs::command(me);
    cmd.args(["wire", "drop", name, "--waiting"]).current_dir(&repo.main);
    let _ = crate::procs::spawn_detached(&mut cmd);
}

/// What one attempt to remove a marked wire found.
pub enum Freed {
    Removed(String),
    InUse,
    /// No longer marked, or moved on, or gone.
    Done(String),
}

/// Remove a wire marked for removal if nothing uses it now. Leaves the mark
/// when it is in use; clears it when the wire has new work.
pub fn remove_if_free(repo: &Repo, users: &wire::Users, name: &str) -> Freed {
    // Two removers of one wire take turns.
    let Ok(Some(_turn)) = crate::slots::try_named(repo, &format!("remove-{}", dir_name(name))) else { return Freed::InUse };
    let Some(rec) = repo.record(name) else { return Freed::Done("it is gone".into()) };
    let Some(landed) = rec.remove_when_free.clone() else { return Freed::Done("it is no longer marked".into()) };
    if !rec.path.is_dir() {
        repo.remove_record(name);
        return Freed::Done("its folder is gone".into());
    }
    let asked = rec.remove_options.clone().unwrap_or_default();
    // Scratch folders are never deleted without being asked.
    let options = wire::DropOptions {
        force: asked.force,
        keep: asked.keep,
        stop_orphans: asked.stop_orphans,
        allow_large_keep: asked.allow_large_keep,
        scratch: Some(asked.delete_scratch),
        ..wire::DropOptions::default()
    };
    // Never ask Git for HEAD after it has unregistered the wire. Git
    // could walk up to the main checkout and silently report its HEAD.
    if rec.removing.as_ref() == Some(&landed) && !rec.path.join(".git").exists() {
        if users.of_quickly(&rec.path).is_some() {
            return Freed::InUse;
        }
        return match wire::drop_wire_in_turn(repo, name, &options) {
            Ok(d) => Freed::Removed(wire::describe_drop(&d)),
            Err(e)
                if e.chain().any(|c| {
                    c.downcast_ref::<std::io::Error>().is_some_and(|e| {
                        matches!(e.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::WouldBlock)
                    })
                }) =>
            {
                Freed::InUse
            }
            Err(e) => {
                unqueue(repo, name);
                Freed::Done(format!("interrupted removal needs inspection: {e:#}"))
            }
        };
    }
    let Ok(head) = git(&rec.path, ["rev-parse", "HEAD"]) else { return Freed::InUse };
    let trunk = repo.trunk_commit().unwrap_or_default();
    if head != landed && !git_ok(&repo.main, ["merge-base", "--is-ancestor", &head, &trunk]) {
        unqueue(repo, name);
        return Freed::Done("it has new commits, so it stays".into());
    }
    // Processes a finished agent left are stopped by the removal itself.
    if !options.stop_orphans && users.of_quickly(&rec.path).is_some() {
        return Freed::InUse;
    }
    if !options.force && !wire::status(&rec.path, &[]).map(|s| s.is_empty()).unwrap_or(false) {
        unqueue(repo, name);
        return Freed::Done("it has uncommitted work, so it stays".into());
    }
    match wire::drop_wire_in_turn(repo, name, &options) {
        Ok(d) => Freed::Removed(wire::describe_drop(&d)),
        Err(e) => {
            let text = format!("{e:#}");
            if text.contains("keep list") || text.contains("scratch folders") || text.contains("seed list") {
                unqueue(repo, name);
                return Freed::Done(format!("could not remove automatically: {}", text.lines().next().unwrap_or("")));
            }
            // Usually something took hold of it between the look and the removal.
            Freed::InUse
        }
    }
}

/// Remove every marked wire that nothing uses now. Returns their names.
pub fn sweep(repo: &Repo) -> Vec<String> {
    let marked: Vec<String> =
        repo.records().into_iter().filter(|r| r.remove_when_free.is_some()).map(|r| r.name).collect();
    if marked.is_empty() {
        return Vec::new();
    }
    let users = wire::Users::look(repo);
    marked.into_iter().filter(|name| matches!(remove_if_free(repo, &users, name), Freed::Removed(_))).collect()
}

/// What `xt wire drop <name> --when-free` did.
pub struct Asked {
    /// `removed`, `queued` (it is in use, and goes when it is free) or `kept`.
    pub state: &'static str,
    pub text: String,
}

/// `xt wire drop <name> --when-free`: remove the wire now if nothing uses
/// it; else mark it, and leave a process waiting until nothing does. What
/// the removal needs to be told is asked for now: later nobody is there.
pub fn remove_when_free(repo: &Repo, name: &str, options: &wire::DropOptions) -> Result<Asked> {
    let rec = repo.record(name).ok_or_else(|| anyhow::anyhow!("there is no wire named {name}"))?;
    // Checks the recorded path, and refuses files that survived an earlier
    // removal, even when the wire is busy.
    if let Some(why) = wire::drop_plan(repo, name, options)?.undecided() {
        anyhow::bail!("{why} Nothing was removed or queued.");
    }
    let head = match &rec.removing {
        Some(head) if !rec.path.join(".git").try_exists()? => head.clone(),
        _ => git(&rec.path, ["rev-parse", "HEAD"])?,
    };
    let asked = RemoveOptions {
        force: options.force,
        keep: options.keep.clone(),
        stop_orphans: options.stop_orphans,
        allow_large_keep: options.allow_large_keep,
        delete_scratch: options.scratch == Some(true),
    };
    queue(repo, name, &head, Some(asked))?;
    Ok(match remove_if_free(repo, &wire::Users::look(repo), name) {
        Freed::Removed(text) => Asked { state: "removed", text },
        Freed::Done(why) => Asked { state: "kept", text: format!("Wire {name} was not removed: {why}.\n") },
        Freed::InUse => {
            watch(repo, name);
            let scratch = match (options.scratch, rec.scratch.iter().any(|p| p.exists())) {
                (Some(true), true) => " Its scratch folders are deleted with it.",
                (Some(false), true) => " Its scratch folders stay where they are.",
                _ => "",
            };
            let work = match options.force {
                true => "New commits in it keep it; uncommitted work is saved as a checkpoint first.",
                false => "New commits or uncommitted work in it keep it.",
            };
            Asked {
                state: "queued",
                text: format!(
                    "Wire {name} is in use, so it goes as soon as nothing uses it: a process in the background waits for \
                     that, for up to a day, and `xt status` shows it as queued. {work}{scratch}\n"
                ),
            }
        }
    })
}

/// The background wait of `xt wire drop <name> --when-free`: wait until
/// nothing uses the wire, then remove it. Gives up after a day; the mark
/// stays, so a later sweep can.
pub fn wait_and_remove(repo: &Repo, name: &str) -> i32 {
    // Never keep the directory being removed open as our working directory.
    if std::env::set_current_dir(&repo.main).is_err() {
        return 1;
    }
    let started = Instant::now();
    loop {
        let users = wire::Users::look(repo);
        match remove_if_free(repo, &users, name) {
            Freed::Removed(text) => {
                print!("{text}");
                return 0;
            }
            Freed::Done(why) => {
                println!("Wire {name} was not removed: {why}.");
                return 0;
            }
            Freed::InUse => {}
        }
        if repo.record(name).is_some_and(|r| {
            r.removing.is_some()
                && !r.path.join(".git").exists()
                && std::fs::read_dir(&r.path).is_ok_and(|mut d| d.next().is_none())
        }) {
            // Release any process-local handles. The next sweep can finish
            // the registration even if a third party still holds the folder.
            return 0;
        }
        if started.elapsed() > Duration::from_secs(86_400) {
            return 0;
        }
        // Quickly at first, when a session that just plugged is ending.
        let pause = if started.elapsed() < Duration::from_secs(120) { 3 } else { 30 };
        std::thread::sleep(Duration::from_secs(pause));
    }
}

/// What trimming a wire's build output removed.
#[derive(Default, serde::Serialize, Clone, Debug)]
pub struct Trimmed {
    pub files: u64,
    pub bytes: u64,
    /// Build folders left alone because a build is running in them.
    pub busy: Vec<String>,
}

/// The build folders of a Cargo `target`: `target/<profile>` and
/// `target/<triple>/<profile>`, each told by its `deps` folder or Cargo's
/// lock file. Cargo 1.100's layout has no `deps` folder: each unit's output
/// is in `build/<package>/<hash>/out` instead.
pub(crate) fn profiles(target: &Path) -> Vec<PathBuf> {
    // A junction may point at a different wire's active output. Never
    // descend through one while finding or trimming a Cargo profile.
    if crate::links::is_link(target) || target.parent().is_some_and(crate::links::is_link) {
        return Vec::new();
    }
    let is_profile = |p: &Path| {
        (p.join("deps").is_dir() || p.join(".cargo-lock").is_file())
            && !crate::links::is_link(p)
            && !["deps", "incremental"].iter().any(|name| crate::links::is_link(&p.join(name)))
    };
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir(target) else { return out };
    for entry in dir.flatten().filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false)) {
        let path = entry.path();
        if is_profile(&path) {
            out.push(path);
        } else if !path.join("deps").exists() && !path.join(".cargo-lock").exists() && !crate::links::is_link(&path) {
            if let Ok(inner) = fs::read_dir(&path) {
                out.extend(inner.flatten().map(|e| e.path()).filter(|p| is_profile(p)));
            }
        }
    }
    out
}

fn size_of_tree(path: &Path) -> (u64, u64) {
    crate::fsclone::measure(path)
}

/// Remove from a wire's `target` what a later build makes again cheaply:
/// the incremental state, which is the largest part of a busy wire and of no
/// use to any other, and test programs and their debug files that a newer
/// build of the same name has replaced. A build folder with a build running
/// in it is left alone: Cargo's own lock says so.
pub fn trim(wire: &Path) -> Trimmed {
    let mut out = Trimmed::default();
    for profile in profiles(&wire.join("target")) {
        // Hold Cargo's locks while trimming, so that no build starts meanwhile.
        let Some(held) = hold_cargo(&profile) else {
            out.busy.push(profile.strip_prefix(wire).unwrap_or(&profile).display().to_string());
            continue;
        };
        let incremental = profile.join("incremental");
        if incremental.is_dir() {
            let (files, bytes) = size_of_tree(&incremental);
            if fs::remove_dir_all(&incremental).is_ok() {
                out.files += files;
                out.bytes += bytes;
            }
        }
        for (path, bytes) in superseded(&profile.join("deps")) {
            if fs::remove_file(&path).is_ok() {
                out.files += 1;
                out.bytes += bytes;
            }
        }
        drop(held);
    }
    out
}

/// Cargo's locks on a build folder, held so that no build starts while it is
/// trimmed, or `None` when a build is running in it.
pub(crate) fn hold_cargo(profile: &Path) -> Option<Vec<fs::File>> {
    let mut held = Vec::new();
    for lock in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        let path = profile.join(lock);
        if crate::links::is_link(&path) { return None; }
        let file = match fs::OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if file.try_lock().is_err() {
            return None;
        }
        held.push(file);
    }
    Some(held)
}

/// Programs in a `deps` folder that a newer build of the same name has
/// replaced, with their debug files: `flow-1cc4....exe` when
/// `flow-f773....exe` is newer.
pub(crate) fn superseded(deps: &Path) -> Vec<(PathBuf, u64)> {
    let Ok(dir) = fs::read_dir(deps) else { return Vec::new() };
    let mut programs: Vec<(String, SystemTime, PathBuf)> = Vec::new();
    for entry in dir.flatten() {
        let path = entry.path();
        let is_program = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) || {
            // Elsewhere a program has no extension and is executable.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                path.extension().is_none() && entry.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
            }
            #[cfg(not(unix))]
            false
        };
        if !is_program {
            continue;
        }
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let Some((name, hash)) = stem.rsplit_once('-') else { continue };
        if hash.len() != 16 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let when = entry.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
        programs.push((name.to_string(), when, path));
    }
    programs.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out = Vec::new();
    let mut last = String::new();
    for (name, _, path) in programs {
        if name == last {
            for companion in [path.clone(), path.with_extension("pdb")] {
                if let Ok(meta) = fs::metadata(&companion) {
                    out.push((companion, meta.len()));
                }
            }
        }
        last = name;
    }
    out
}

/// When a wire's build output was last written: the newest of its build
/// folders' `deps` and `incremental`, which every build changes.
pub fn last_build(wire: &Path) -> Option<SystemTime> {
    profiles(&wire.join("target"))
        .iter()
        .flat_map(|p| [p.join("deps"), p.join("incremental")])
        .filter_map(|d| fs::metadata(d).and_then(|m| m.modified()).ok())
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_older_builds_of_the_same_program_are_superseded() {
        let dir = std::env::temp_dir().join(format!("xt-superseded-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let old = SystemTime::now() - Duration::from_secs(3600);
        for (name, when) in [
            ("flow-1cc49f716b509d94", old),
            ("flow-f773edb879ccd715", SystemTime::now()),
            ("xt-02caa35f52e398fa", old),
            ("notahash-123", old),
        ] {
            for ext in ["exe", "pdb"] {
                let f = fs::File::create(dir.join(format!("{name}.{ext}"))).unwrap();
                f.set_modified(when).unwrap();
            }
        }
        let gone: Vec<String> =
            superseded(&dir).iter().map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        if cfg!(windows) {
            assert_eq!(gone, ["flow-1cc49f716b509d94.exe", "flow-1cc49f716b509d94.pdb"]);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
