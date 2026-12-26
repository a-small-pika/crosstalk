//! Clean-up: things a crashed or finished process left behind.

use anyhow::Result;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::fsclone;
use crate::git::git;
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
    crate::temporary::sweep(repo, None, None);
    crate::playtests::sweep(repo, None, false);
    if repo.single_target() {
        for i in 0..repo.build_slots() {
            if let Ok(Some(_slot)) = crate::slots::try_index(repo, i, "xt", "cleaning abandoned target") {
                let _ = crate::warm::BuildTarget::recover(repo, &crate::warm::folder(repo, i));
            }
        }
        if let Ok(Some(_lock)) = crate::slots::try_quiet(repo, "trunk-check") {
            let _ = crate::warm::BuildTarget::recover(repo, &crate::trunkcheck::folder(repo));
        }
    }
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
        let bytes = fsclone::measure(&path).1;
        if crate::cargo::remove_saved(repo, &path) {
            report.bytes += bytes;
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
        let records = crate::checks::records(repo);
        let tasks = crate::tasks::list(repo)?;
        for rec in repo.records() {
            let Some(_turn) = crate::slots::try_quiet(repo, &format!("remove-{}", crate::repo::dir_name(&rec.name)))?
            else {
                continue;
            };
            if crate::purge::eligible(repo, &rec, &trunk, &records, &tasks).is_ok()
                && wire::drop_wire_in_turn(repo, &rec.name, &wire::DropOptions::automatic(false)).is_ok()
            {
                report.wires.push(rec.name);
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

/// Report candidates without running a sweep, pruning Git or changing a wire.
pub fn preview(repo: &Repo, landed: bool, plan: &mut crate::storage::Plan) -> Result<()> {
    crate::temporary::sweep(repo, None, Some(plan));
    crate::playtests::sweep(repo, Some(plan), false);
    let hour = Duration::from_secs(3600);
    let dirs = |p: &Path| fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let days = repo.cfg.kept_days();
    for p in dirs(&repo.cfg.xt_dir.join("kept")) {
        if days > 0
            && fs::metadata(&p)
                .and_then(|m| m.created().or_else(|_| m.modified()))
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|a| a.as_secs() > days.saturating_mul(86400))
        {
            plan.candidate("expired keep", &p);
        }
    }
    let lane = crate::cargo::lane_path(repo);
    for p in dirs(&repo.cfg.xt_dir.join("gate")) {
        if p != lane && !crate::links::is_link(&p) {
            plan.candidate("stale gate lane (if idle)", &p)
        }
    }
    for p in dirs(&repo.cfg.xt_dir.join("staging")) {
        if older_than(&p, hour) {
            plan.candidate("stale staging", &p)
        }
    }
    for p in dirs(&repo.state.join("logs")) {
        if older_than(&p, Duration::from_secs(7 * 86400)) {
            plan.candidate("old log", &p)
        }
    }
    for p in old_goldens(repo) {
        plan.candidate("superseded snapshot", &p)
    }
    let copy = repo.cfg.xt_dir.join("seed");
    if copy.is_dir() && (repo.cfg.seed.is_empty() || crate::seed::copy_dir(repo).is_none()) {
        plan.candidate("unused seed copy", &copy)
    }
    let trunk = repo.trunk_commit()?;
    for p in crate::base::prunable(repo, &trunk, hour) {
        plan.candidate("unused base", &p)
    }
    let users = wire::Users::look(repo);
    for p in dirs(&repo.cfg.xt_dir.join("slots")) {
        let retired = crate::warm::retired_index(repo, &p, repo.build_slots());
        let Some(i) = p
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| crate::warm::slot_index(repo, s)).or(retired)
        else {
            continue;
        };
        if !crate::warm::registered_at(repo, &p) {
            plan.skipped.push(format!("unverified slot {}", p.display()));
            continue;
        }
        if !crate::storage::idle(repo, i) || users.of(&p).is_some() {
            plan.skipped.push(format!("busy slot {i}"));
            continue;
        }
        if retired.is_some() {
            if crate::warm::pristine(&p) {
                plan.candidate("surplus warm slot", &p)
            } else {
                crate::storage::retire_cache(&p, plan);
                plan.skipped.push(format!("{} retained with other contents", p.display()));
            }
        } else {
            crate::storage::profile_preview(plan, &p.join("target"));
        }
    }
    let records = crate::checks::records(repo);
    let tasks = crate::tasks::list(repo)?;
    for r in repo.records() {
        if !r.path.exists() {
            plan.notes.push(format!("Missing wire record {}", r.name));
            continue;
        }
        if r.removing.is_some() {
            plan.notes.push(format!("Interrupted removal {}. Inspect before retrying wire drop.", r.name));
            continue;
        }
        if landed || r.remove_when_free.is_some() {
            match crate::purge::eligible(repo, &r, &trunk, &records, &tasks) {
                Ok(_) => plan.candidate("landed wire subject to drop checks", &r.path),
                Err(e) => plan.skipped.push(format!("wire {}: {e}", r.name)),
            }
        }
    }
    if let Ok(trees) = crate::git::worktrees(&repo.main) {
        if let Ok(names) =
            git(&repo.main, ["for-each-ref", "--format=%(refname:short)", "--merged", &trunk, "refs/heads/wire/"])
        {
            for name in names.lines().filter(|b| {
                !b.is_empty()
                    && !trees
                        .iter()
                        .any(|w| w.branch.as_deref().is_some_and(|s| s.trim_start_matches("refs/heads/") == *b))
            }) {
                plan.notes.push(format!("Merged branch without a checkout: {name}"));
            }
        }
    }
    let days = match repo.cfg.rust_cache_days {
        0 => 14,
        n => n,
    };
    for k in crate::rustcache::kept(repo) {
        if k.last.elapsed().is_ok_and(|age| age.as_secs() > days.saturating_mul(86400)) {
            plan.candidate("expired Rust compile", &k.path)
        }
    }
    plan.notes.push("Estimate excludes conditional disk-pressure eviction, shared blocks, Git metadata and changes to active wires. Use xt gc --dry-run --reclaim to inspect idle Cargo intermediates separately.".into());
    Ok(())
}
