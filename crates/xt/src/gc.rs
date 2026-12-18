//! Clean-up: things a crashed or finished process left behind.

use anyhow::Result;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::fsclone;
use crate::git::{git, git_ok};
use crate::repo::Repo;
use crate::wire;

#[derive(Default)]
pub struct Report {
    pub lanes: usize,
    pub surplus_slots: usize,
    pub staging: usize,
    /// Bases no wire links into, other than trunk's.
    pub bases: usize,
    pub logs: usize,
    pub goldens: usize,
    pub records: usize,
    /// Branches of removed wires, deleted now that trunk has their commits.
    pub branches: Vec<String>,
    pub wires: Vec<String>,
    /// Landed wires in use, marked to go as soon as nothing uses them.
    pub marked: Vec<String>,
    /// Folders of kept files past their age.
    pub kept: usize,
    /// Wires whose build output was trimmed because nothing has built in
    /// them for a while, and how much that freed.
    pub trimmed: Vec<String>,
    pub trimmed_bytes: u64,
    /// Kept compiles nobody used for `cache_days`.
    pub cache_evicted: usize,
    pub cache_days: u64,
    /// Build data no build will read again: older incremental sessions,
    /// crate folders nothing compiles, compiles kept for wires that are gone.
    pub build_data: crate::housekeep::Freed,
    /// What making room did, when the volume was short.
    pub room: Option<crate::housekeep::Room>,
    pub bytes: u64,
}

/// A wire nobody has built in for this long has its build output trimmed.
const IDLE: Duration = Duration::from_secs(12 * 3600);

/// Whether a wire has landed since it was made, by the record of plugs.
pub fn has_landed(repo: &Repo, name: &str, created_unix: u64) -> bool {
    crate::checks::records(repo).iter().any(|r| r.wire == name && r.state == "landed" && r.when_unix >= created_unix)
}

fn older_than(path: &Path, age: Duration) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|d| d > age)
        .unwrap_or(false)
}

/// Remove gate lanes left by plugs that died. Call only while holding the
/// plug queue, when no lane can be in use.
pub fn stale_lanes(repo: &Repo) -> usize {
    let mut removed = 0;
    let kept = crate::procs::fold(&crate::cargo::lane_path(repo));
    if let Ok(dir) = fs::read_dir(repo.cfg.xt_dir.join("gate")) {
        for entry in dir.flatten() {
            // The gate lane is kept from plug to plug, like a build slot's
            // folder; one made with links to a base, before lanes were kept,
            // is debris like any other.
            if crate::procs::fold(&entry.path()) == kept && !crate::trunkcheck::links_at_top(repo, &entry.path()) {
                continue;
            }
            crate::warm::forget_lane(repo);
            wire::dematerialize(repo, &entry.path());
            if entry.path().exists() {
                let _ = fs::remove_dir_all(entry.path());
            }
            removed += 1;
        }
    }
    removed
}

/// Saved build output that nothing will use: beyond the newest `keep_goldens`
/// (default one) saved by plugs, and beyond the newest saved by hand, which
/// is kept only while it is newer than what the plugs saved, since a new wire
/// takes whichever is newer. Half-written saves are left to their writer.
pub fn old_goldens(repo: &Repo) -> Vec<std::path::PathBuf> {
    let gold = repo.cfg.xt_dir.join("gold").join("cargo");
    let Ok(dir) = fs::read_dir(&gold) else { return Vec::new() };
    let saved = |p: &Path| {
        // When it was saved, from its note; the folder's own time moves.
        fs::metadata(p.join("xt-built-at.txt"))
            .or_else(|_| fs::metadata(p))
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    };
    let mut all: Vec<_> = dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| !p.to_string_lossy().contains(".tmp"))
        .map(|p| (saved(&p), p))
        .collect();
    all.sort_by_key(|e| std::cmp::Reverse(e.0));
    let by_hand = |path: &Path| path.extension().is_some_and(|e| e == "wire");
    let (hand, lane): (Vec<_>, Vec<_>) = all.into_iter().partition(|(_, path)| by_hand(path));
    let keep = repo.cfg.keep_goldens();
    let newest_lane = lane.first().map(|(when, _)| *when).unwrap_or(SystemTime::UNIX_EPOCH);
    let mut out: Vec<std::path::PathBuf> = lane.iter().skip(keep).map(|(_, p)| p.clone()).collect();
    for (i, (when, path)) in hand.iter().enumerate() {
        if i >= keep || *when < newest_lane {
            out.push(path.clone());
        }
    }
    out
}

pub fn run(repo: &Repo, landed: bool) -> Result<Report> {
    let mut report = Report::default();

    // Lanes: only when no plug is running.
    if let Some(_queue) = crate::slots::try_named(repo, "plug-queue")? {
        report.lanes = stale_lanes(repo);
    }
    // Half-built bases older than an hour.
    if let Ok(dir) = fs::read_dir(repo.cfg.xt_dir.join("staging")) {
        for entry in dir.flatten() {
            if older_than(&entry.path(), Duration::from_secs(3600)) {
                report.bytes += fsclone::measure(&entry.path()).1;
                if fs::remove_dir_all(entry.path()).is_ok() {
                    report.staging += 1;
                }
            }
        }
    }
    // Bases nothing uses any more: not trunk's, and linked by no wire.
    if let Ok(trunk) = repo.trunk_commit() {
        report.bases = crate::base::prune(repo, &trunk, Duration::from_secs(3600))?;
    }
    // Check logs older than a week.
    if let Ok(dir) = fs::read_dir(repo.state.join("logs")) {
        for entry in dir.flatten() {
            if older_than(&entry.path(), Duration::from_secs(7 * 86_400)) && fs::remove_file(entry.path()).is_ok() {
                report.logs += 1;
            }
        }
    }
    // Saved build output: keep the two newest from the gate lane, and the
    // two newest saved by hand.
    for path in old_goldens(repo) {
        report.bytes += fsclone::measure(&path).1;
        if fs::remove_dir_all(&path).is_ok() {
            report.goldens += 1;
        }
    }
    // Records of wires whose folder is gone.
    let _ = git(&repo.main, ["worktree", "prune"]);
    for rec in repo.records() {
        if !rec.path.exists() {
            repo.remove_record(&rec.name);
            report.records += 1;
        }
    }
    // A wire's branch is kept when the wire is removed with commits trunk
    // lacks. Once trunk has them, by way of another wire, nothing needs it.
    if let Ok(trunk) = repo.trunk_commit() {
        let checked_out: Vec<String> = crate::git::worktrees(&repo.main)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|w| w.branch)
            .map(|b| b.trim_start_matches("refs/heads/").to_string())
            .collect();
        let merged = git(&repo.main, ["for-each-ref", "--format=%(refname:short)", "--merged", &trunk, "refs/heads/wire/"])
            .unwrap_or_default();
        for branch in merged.lines().filter(|b| !b.is_empty() && !checked_out.iter().any(|c| c == b)) {
            if git(&repo.main, ["branch", "-D", branch]).is_ok() {
                report.branches.push(branch.to_string());
            }
        }
    }
    // Wires marked to go once nothing uses them, that nothing uses now.
    report.wires.extend(crate::landed::sweep(repo));
    // Wires whose work is on trunk and that hold nothing uncommitted.
    if landed {
        let trunk = repo.trunk_commit()?;
        let users = wire::Users::look(repo);
        for rec in repo.records() {
            if rec.adopted || !rec.path.is_dir() || rec.remove_when_free.is_some() {
                continue;
            }
            let clean = wire::status(&rec.path, &[]).map(|s| s.is_empty()).unwrap_or(false);
            let done = git_ok(&rec.path, ["merge-base", "--is-ancestor", "HEAD", &trunk]);
            if !clean || !done {
                continue;
            }
            if users.of_quickly(&rec.path).is_none() {
                if wire::drop_wire(repo, &rec.name, false).is_ok() {
                    report.wires.push(rec.name);
                }
            } else if has_landed(repo, &rec.name, rec.created_unix) {
                // A session is still open in it: it goes when that ends.
                let marked = git(&rec.path, ["rev-parse", "HEAD"])
                    .and_then(|head| crate::landed::mark_for_removal(repo, &rec.name, &head));
                if marked.is_ok() {
                    report.marked.push(rec.name);
                }
            }
        }
    }
    // Kept files past their age.
    let days = repo.cfg.kept_days();
    if days > 0 {
        if let Ok(dir) = fs::read_dir(repo.cfg.xt_dir.join("kept")) {
            for entry in dir.flatten() {
                let made = entry.metadata().and_then(|m| m.created().or_else(|_| m.modified())).ok();
                let old = made.and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age.as_secs() > days * 86_400);
                if old {
                    report.bytes += fsclone::measure(&entry.path()).1;
                    if fs::remove_dir_all(entry.path()).is_ok() {
                        report.kept += 1;
                    }
                }
            }
        }
    }
    // The seed list's copy on the wires' volume, once nothing is seeded from it.
    let copy = repo.cfg.xt_dir.join("seed");
    if copy.is_dir() && (repo.cfg.seed.is_empty() || crate::seed::copy_dir(repo).is_none()) {
        if let Ok(_turn) = crate::slots::acquire_quiet(repo, "seed") {
            report.bytes += fsclone::measure(&copy).1;
            let _ = fs::remove_dir_all(&copy);
        }
    }
    // Kept compiles nobody has used for a while.
    report.cache_days = match repo.cfg.rust_cache_days {
        0 => 14,
        n => n,
    };
    let (evicted, bytes) = crate::rustcache::evict(repo, report.cache_days);
    report.cache_evicted = evicted;
    report.bytes += bytes;
    // Build output of wires nobody has built in for a while.
    for rec in repo.records() {
        if !rec.path.is_dir() {
            continue;
        }
        let idle = crate::landed::last_build(&rec.path)
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age > IDLE);
        if idle {
            let t = crate::landed::trim(&rec.path);
            if t.bytes > 0 {
                report.trimmed.push(rec.name);
                report.trimmed_bytes += t.bytes;
            }
        } else {
            // Busy wires keep their state, less what rustc never reads again.
            let mut t = crate::housekeep::trim_target(&rec.path.join("target"), None);
            t.busy.clear();
            report.build_data.add(t);
        }
    }
    // Build slots' warm folders and the compile cache.
    report.surplus_slots = crate::warm::remove_idle(repo, repo.build_slots());
    report.build_data.add(crate::housekeep::trim_cache(repo));
    report.build_data.add(crate::housekeep::trim_slots(repo, false));
    report.bytes += report.build_data.bytes;
    report.room = crate::housekeep::make_room(repo, None, crate::housekeep::Need::Now);
    Ok(report)
}
