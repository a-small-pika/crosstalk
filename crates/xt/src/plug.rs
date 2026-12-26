//! The plug queue: merge a wire onto trunk in a scratch worktree, run the
//! configured checks on that exact result, and move trunk only if they pass.
//! One plug runs at a time; others wait on an operating-system lock.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use crate::cargo;
use crate::checks::{self, Check, CheckRun, Record};
use crate::git::{git, git_ok};
use crate::repo::{now_unix, Repo, TRUNK_REF};
use crate::slots;
use crate::wire;

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum Outcome {
    /// Trunk now contains the wire's work.
    Landed {
        commit: String,
        main_followed: bool,
        main_note: String,
        checks_run: usize,
        checks: Vec<CheckRun>,
        /// Checks left out because the merge changes nothing they cover.
        skipped: Vec<String>,
        /// Changed files that no check limited to paths covers: only checks
        /// that run on every change were run on them. Empty when the
        /// repository has no limited checks.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        uncovered: Vec<String>,
        /// Files kept with the landing as evidence (`--evidence`).
        #[serde(skip_serializing_if = "Vec::is_empty")]
        evidence: Vec<PathBuf>,
        /// What was done about saved build output, in words.
        build_output: String,
        /// Whether the plugged wire was brought up to the commit that landed.
        wire_followed: bool,
        wire_note: String,
        /// What became of the wire: removed, to be removed once nothing uses
        /// it, or kept.
        #[serde(skip_serializing_if = "Option::is_none")]
        wire_after: Option<crate::landed::After>,
        /// A trunk check (`xt check`) was started in the background.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        trunk_check_started: bool,
        phases: checks::Phases,
        ms: u64,
    },
    /// Trunk already had everything.
    UpToDate,
    /// The merge needs a human or agent decision. Run `xt sync` in the wire.
    Conflict { files: Vec<String> },
    /// A check failed; trunk was not touched.
    Failed {
        check: String,
        log: PathBuf,
        tail: String,
        /// The check stopped because the wires' volume was full, and making
        /// room did not get it through: the work itself may well be fine.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        volume_full: bool,
        phases: checks::Phases,
    },
}

/// The branch the main folder has checked out, or `None` when it is on a
/// bare commit. Read from its `HEAD` file; Git is asked only if that fails.
fn main_branch(repo: &Repo) -> Option<String> {
    match fs::read_to_string(repo.common.join("HEAD")) {
        Ok(text) => text.trim().strip_prefix("ref:").map(|r| r.trim().trim_start_matches("refs/heads/").to_string()),
        Err(_) => git(&repo.main, ["symbolic-ref", "--short", "-q", "HEAD"]).ok().filter(|b| !b.is_empty()),
    }
}

/// The branch trunk stands for. A configuration from before this was
/// recorded gets it now, from the branch the main folder is on.
pub fn trunk_branch(repo: &Repo) -> Result<String> {
    if !repo.cfg.trunk_branch.is_empty() {
        return Ok(repo.cfg.trunk_branch.clone());
    }
    let branch = main_branch(repo).context(
        "no trunk branch is recorded and the main folder is not on a branch. \
         Run `xt init --trunk-branch <name>` with the branch plugs should land on.",
    )?;
    let mut cfg = repo.cfg.clone();
    cfg.trunk_branch = branch.clone();
    crate::repo::atomic_write(repo.state.join("config.json"), serde_json::to_vec_pretty(&cfg)?).context("recording the trunk branch")?;
    eprintln!("crosstalk: recorded `{branch}` as the trunk branch (`xt init --trunk-branch <name>` changes it)");
    Ok(branch)
}

/// Where a plug starts from.
struct Start {
    branch: String,
    /// What the trunk ref holds now; empty before the first plug.
    trunk: String,
    /// The commit the wire is merged onto: trunk, or the tip of the trunk
    /// branch when commits were made on it directly.
    onto: String,
    /// How many such direct commits `onto` adds to trunk.
    direct: u64,
}

/// Work out what the wire is merged onto. Nothing is moved here: commits
/// made directly on the trunk branch are merged and checked with the wire,
/// and reach trunk only if that passes. The main folder's own checkout plays
/// no part, so a feature branch checked out there is never mistaken for
/// trunk.
fn start(repo: &Repo) -> Result<Start> {
    let branch = trunk_branch(repo)?;
    let tip = crate::git::ref_commit(&repo.main, &format!("refs/heads/{branch}"))
        .with_context(|| format!("the trunk branch `{branch}` does not exist. `xt init --trunk-branch <name>` sets another."))?;
    let Some(trunk) = crate::git::ref_commit(&repo.main, TRUNK_REF) else {
        return Ok(Start { branch, trunk: String::new(), onto: tip, direct: 0 });
    };
    if trunk == tip || git_ok(&repo.main, ["merge-base", "--is-ancestor", &tip, &trunk]) {
        // The branch is level with trunk, or behind it.
        return Ok(Start { branch, onto: trunk.clone(), trunk, direct: 0 });
    }
    if git_ok(&repo.main, ["merge-base", "--is-ancestor", &trunk, &tip]) {
        let direct = git(&repo.main, ["rev-list", "--count", &format!("{trunk}..{tip}")])
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(1);
        return Ok(Start { branch, trunk, onto: tip, direct });
    }
    bail!(
        "branch `{branch}` and trunk have diverged. With `{branch}` checked out, run `git merge {TRUNK_REF}`, \
         then plug again."
    )
}

/// Bring the trunk branch up to trunk, when that cannot overwrite anything.
/// Returns whether the main folder's files now match trunk, and a note.
fn follow_main(repo: &Repo, branch: &str, trunk: &str, behind: &str) -> (bool, String) {
    let on = main_branch(repo);
    if on.as_deref() != Some(branch) {
        // The main folder has something else checked out: its files are not
        // trunk's to change. The branch itself can still be moved.
        let where_it_is = match &on {
            Some(b) => format!("the main folder is on branch `{b}`, so its files were left alone"),
            None => "the main folder is not on a branch, so its files were left alone".to_string(),
        };
        let full = format!("refs/heads/{branch}");
        let Some(tip) = crate::git::ref_commit(&repo.main, &full) else {
            return (false, format!("{where_it_is}; branch `{branch}` is missing"));
        };
        if tip == trunk {
            return (false, format!("{where_it_is}; branch `{branch}` is level with trunk"));
        }
        let checked_out = crate::git::worktrees(&repo.main)
            .unwrap_or_default()
            .iter()
            .any(|w| w.branch.as_deref().is_some_and(|b| b == branch || b == full));
        if checked_out {
            return (false, format!("{where_it_is}; branch `{branch}` is checked out in another worktree and was not moved"));
        }
        if !git_ok(&repo.main, ["merge-base", "--is-ancestor", &tip, trunk]) {
            return (false, format!("{where_it_is}; branch `{branch}` has commits trunk lacks and was not moved"));
        }
        return match git(&repo.main, ["update-ref", "-m", "xt plug", &full, trunk, &tip]) {
            Ok(_) => (false, format!("{where_it_is}; branch `{branch}` was moved to trunk")),
            Err(_) => (false, format!("{where_it_is}; branch `{branch}` could not be moved")),
        };
    }
    // On the trunk branch, the folder's commit is that branch's tip.
    let Some(head) = crate::git::ref_commit(&repo.main, &format!("refs/heads/{branch}")) else {
        return (false, "could not read the main folder".into());
    };
    if head == trunk {
        return (true, "already level".into());
    }
    if head != behind && !git_ok(&repo.main, ["merge-base", "--is-ancestor", &head, trunk]) {
        return (false, "the main folder has commits trunk lacks".into());
    }
    crate::mainfollow::fast_forward(repo, &head, trunk)
}

/// The branch the main folder has checked out, if any.
pub fn main_branch_of(repo: &Repo) -> Option<String> {
    main_branch(repo)
}

/// The trunk branch, when one is recorded: unlike [`trunk_branch`], this
/// never writes the configuration.
pub fn trunk_branch_recorded(repo: &Repo) -> Option<String> {
    Some(repo.cfg.trunk_branch.clone()).filter(|b| !b.is_empty()).or_else(|| main_branch(repo))
}

/// Bring the main folder up to trunk now, between landings: `xt sync` in the
/// main folder. Waits for any landing in progress, which moves it too.
pub fn follow_now(repo: &Repo) -> Result<(bool, String)> {
    let _queue = slots::acquire_named(repo, "plug-queue", "main folder", "bringing the main folder up to trunk")?;
    let branch = trunk_branch(repo)?;
    let trunk = repo.trunk_commit()?;
    if trunk.is_empty() {
        return Ok((true, "nothing has landed yet".into()));
    }
    Ok(follow_main(repo, &branch, &trunk, &trunk))
}

/// Below this much room the gate is not started.
const FLOOR: u64 = 2 << 30;

fn tail_of(path: &Path, lines: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// Which checks a merge calls for, and what they leave uncovered.
struct Coverage {
    run: Vec<Check>,
    skipped: Vec<String>,
    uncovered: Vec<String>,
}

/// Every check a plug of a wire answers to: the repository's, then the
/// wire's own that are not among them.
fn all_checks(repo: &Repo, own: &[Check]) -> Vec<Check> {
    let mut all: Vec<Check> = repo.cfg.checks.clone();
    for c in own {
        if !all.iter().any(|existing| existing.run == c.run && existing.paths == c.paths) {
            all.push(c.clone());
        }
    }
    all
}

/// The files that `merged` (a commit or a tree) changes on trunk as it
/// stands, so that commits made directly on the trunk branch count as part
/// of what is being checked. `None` when Git could not say.
fn changed_by(repo: &Repo, from: &Start, merged: &str) -> Option<Vec<String>> {
    // A legacy repository may lack both baselines. In that case run all checks.
    let since = if from.trunk.is_empty() { repo.cfg.initial_trunk.as_deref()? } else { &from.trunk };
    let out = git(&repo.main, ["diff", "--name-only", "--no-renames", "-z", since, merged]).ok()?;
    Some(out.split('\0').filter(|f| !f.is_empty()).map(String::from).collect())
}

/// Which of `all` a change to `changed` calls for, and what they leave out.
fn cover(all: Vec<Check>, changed: &[String]) -> Coverage {
    let (run, skip): (Vec<Check>, Vec<Check>) = all.into_iter().partition(|c| c.applies(changed));
    let uncovered = match run.iter().chain(skip.iter()).any(|c| !c.paths.is_empty()) {
        true => checks::uncovered(&run, changed),
        false => Vec::new(),
    };
    Coverage { run, skipped: skip.iter().map(Check::describe).collect(), uncovered }
}

/// The checks a wire's plug runs beside the repository's: the wire's own
/// (`xt wire checks`), then the ones given for this plug (`--check`).
const CHECK_ORDER: &str = "Keep each check self-contained. Checks may run shortest first or be skipped. Build and test in one command to avoid stale gate executables.";

fn own_checks(repo: &Repo, name: &str, extra: &[String]) -> Vec<Check> {
    repo.record(name).map(|r| r.checks).unwrap_or_default().iter().chain(extra.iter()).map(|c| Check::always(c)).collect()
}

/// A check that an earlier plug added for itself, offered to a wire that
/// changes files in the same folders.
#[derive(Serialize, Debug, Clone)]
pub struct Suggestion {
    pub command: String,
    /// The wire whose plug ran it, and when.
    pub wire: String,
    pub when_unix: u64,
    /// The folders that plug changed and this one changes too.
    pub near: Vec<String>,
}

/// The folder a file counts as being in, for telling that two changes are
/// to the same part of the repository: its first two folders. Nothing for a
/// file at the top, which says too little.
fn part_of(file: &str) -> Option<String> {
    let folders: Vec<&str> = file.split('/').collect();
    let folders = &folders[..folders.len() - 1];
    (!folders.is_empty()).then(|| folders[..folders.len().min(2)].join("/"))
}

/// Checks that earlier plugs added for themselves (`--check`, `xt wire
/// checks`) and passed, when they changed files in the same folders as
/// `files`: what somebody who changed this code before thought worth
/// running. Newest first, three at most, none that `have` already holds.
fn suggestions(repo: &Repo, files: &[String], have: &[Check]) -> Vec<Suggestion> {
    let wanted: std::collections::BTreeSet<String> = files.iter().filter_map(|f| part_of(f)).collect();
    let mut out: Vec<Suggestion> = Vec::new();
    if wanted.is_empty() {
        return out;
    }
    let records = checks::records(repo);
    let with_own = records.iter().rev().filter(|r| r.state == "landed" && r.checks.iter().any(|c| c.own && c.passed));
    for record in with_own.take(40) {
        let Ok(diff) = git(&repo.main, ["diff", "--name-only", "--no-renames", "-z", &record.onto, &record.commit]) else {
            continue;
        };
        let near: std::collections::BTreeSet<String> =
            diff.split('\0').filter(|f| !f.is_empty()).filter_map(part_of).filter(|p| wanted.contains(p)).collect();
        if near.is_empty() {
            continue;
        }
        for c in record.checks.iter().filter(|c| c.own && c.passed) {
            if have.iter().any(|h| h.run == c.command) || out.iter().any(|s| s.command == c.command) {
                continue;
            }
            out.push(Suggestion {
                command: c.command.clone(),
                wire: record.wire.clone(),
                when_unix: record.when_unix,
                near: near.iter().cloned().collect(),
            });
        }
        if out.len() >= 3 {
            break;
        }
    }
    out.truncate(3);
    out
}

/// What a plug of a wire would do, as far as can be told without running
/// anything: `xt plug --dry-run`.
#[derive(Serialize, Debug)]
pub struct Preview {
    pub wire: String,
    /// The committed wire tip, available for clean previews.
    pub head: Option<String>,
    /// The commit the wire would be merged onto.
    pub onto: String,
    /// Commits the wire has that trunk lacks.
    pub commits: u64,
    /// Changes that are not committed: a plug refuses to start with any.
    /// The rest of the preview then includes them, as if committed.
    pub uncommitted: Vec<String>,
    /// Files that conflict with trunk.
    pub conflicts: Vec<String>,
    /// Files the merge would change on trunk.
    pub changed: Vec<String>,
    /// What uncommitted files in the main folder mean for this landing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main_folder: Option<crate::mainfollow::Foreseen>,
    /// The checks that would run on the merged result.
    pub would_run: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip)]
    selected: Vec<Check>,
    /// Checks left out because the merge changes nothing they cover.
    pub skipped: Vec<String>,
    /// Changed files that no check limited to paths covers.
    pub uncovered: Vec<String>,
    /// Checks earlier plugs added for themselves for files in the same
    /// folders as the uncovered ones.
    pub suggested: Vec<Suggestion>,
    /// Files under the seed list's paths that the wire wrote itself: Git
    /// ignores them, so they do not land, and the wire is kept after landing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub seed_changes: Vec<String>,
    /// Seeded paths the existing gate lane does not have yet (cloned into it
    /// automatically before checks run).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lane_seed_missing: Vec<String>,
    /// Git-ignored input paths present in this wire that are not on the seed
    /// list and absent from the gate lane: checks running in the gate lane
    /// will not see them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unseeded_in_wire: Vec<String>,
    /// Other wires merged onto trunk first (`--with`), as if they had
    /// landed before this one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub together: Option<Together>,
    /// Other wires marked ready that change some of the same files: each
    /// with those files.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overlaps: Vec<(String, Vec<String>)>,
    /// The merged result as a commit nothing refers to, made when checks are
    /// to run on it (`--run-checks`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merged: Option<String>,
    /// The checks run on the merged result (`--run-checks`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ran: Vec<Tried>,
}

impl Preview {
    pub fn verdict(&self) -> (&'static str, i32) {
        if !self.conflicts.is_empty() || self.together.as_ref().is_some_and(|t| t.conflict.is_some()) {
            ("conflict", 2)
        } else if !self.uncommitted.is_empty() {
            ("uncommitted", 1)
        } else if self.ran.iter().any(|t| !t.passed) {
            ("failed", 3)
        } else if self.commits == 0 {
            ("up_to_date", 0)
        } else if self.merged.is_none() {
            ("unknown", 1)
        } else if self.ran.is_empty() {
            ("ready", 0)
        } else {
            ("passed", 0)
        }
    }
}

/// Other wires a dry run merges first: `xt plug --dry-run --with <wire>`.
#[derive(Serialize, Debug, Default)]
pub struct Together {
    /// Merged, in order, each with the commit taken.
    pub wires: Vec<(String, String)>,
    /// The first of them that does not merge onto trunk and those before it,
    /// with its conflicting files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<(String, Vec<String>)>,
    /// This wire conflicts only with them, not with trunk alone.
    pub only_with_them: bool,
    /// Those with uncommitted changes, which are left out, as a plug would.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub uncommitted: Vec<String>,
}

/// A check a dry run ran on the merged result.
#[derive(Serialize, Debug)]
pub struct Tried {
    pub command: String,
    pub passed: bool,
    pub seconds: u64,
    pub log: PathBuf,
    /// Why it was stopped, if it was.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// Make a commit of `tree` with `parents` that nothing refers to, for a dry
/// run: Git removes it in time.
fn commit_of(repo: &Repo, tree: &str, parents: &[&str]) -> Result<String> {
    let mut args = vec!["commit-tree", tree];
    for p in parents {
        args.extend(["-p", p]);
    }
    args.extend(["-m", "xt plug --dry-run"]);
    let who = std::ffi::OsStr::new("Crosstalk");
    let mail = std::ffi::OsStr::new("crosstalk@localhost");
    let env = [("GIT_AUTHOR_NAME", who), ("GIT_AUTHOR_EMAIL", mail), ("GIT_COMMITTER_NAME", who), ("GIT_COMMITTER_EMAIL", mail)];
    crate::git::git_env(&repo.main, args, &env)
}

/// The files a commit changes since it left `trunk`.
pub fn changes_since(repo: &Repo, trunk: &str, head: &str) -> Vec<String> {
    git(&repo.main, ["diff", "--name-only", "--no-renames", "-z", &format!("{trunk}...{head}")])
        .map(|out| out.split('\0').filter(|f| !f.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

/// Other wires marked ready, and not changed since, that change some of the
/// files `mine` changes, with those files.
pub fn ready_overlaps(repo: &Repo, name: &str, trunk: &str, mine: &[String], leave_out: &[String]) -> Vec<(String, Vec<String>)> {
    if mine.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for rec in repo.records() {
        if rec.name == name || leave_out.contains(&rec.name) || !rec.path.is_dir() {
            continue;
        }
        let Some(ready) = &rec.ready else { continue };
        let shared: Vec<String> =
            changes_since(repo, trunk, &ready.head).into_iter().filter(|f| mine.contains(f)).collect();
        if !shared.is_empty() {
            out.push((rec.name.clone(), shared));
        }
    }
    out
}

/// Look at what a plug would do. Nothing is merged, run or moved, and the
/// plug queue is not taken.
pub fn preview(repo: &Repo, root: &Path, name: &str, extra: &[String], with: &[String]) -> Result<Preview> {
    let uncommitted: Vec<String> = wire::status(root, &[])?.lines().map(|l| l.trim().to_string()).collect();
    // With work not yet committed, the preview is of the wire's files as they
    // stand, through a commit nothing refers to: which checks would run and
    // which files none covers are worth knowing before the commit too.
    let head = match uncommitted.is_empty() {
        true => git(root, ["rev-parse", "HEAD"])?,
        false => {
            let listing = wire::status(root, &["-z", "--untracked-files=all"])?;
            match crate::checkpoint::snapshot_from(root, &listing, &format!("files of wire {name} for a dry run"))? {
                Some(snapshot) => snapshot,
                None => git(root, ["rev-parse", "HEAD"])?,
            }
        }
    };
    let from = start(repo)?;
    let commits =
        git(&repo.main, ["rev-list", "--count", &format!("{}..{head}", from.onto)]).ok().and_then(|n| n.parse().ok()).unwrap_or(0);
    let mut preview = Preview {
        wire: name.to_string(),
        onto: from.onto.clone(),
        head: uncommitted.is_empty().then(|| head.clone()),
        commits,
        uncommitted,
        conflicts: Vec::new(),
        changed: Vec::new(),
        main_folder: None,
        would_run: Vec::new(),
        warning: None,
        selected: Vec::new(),
        skipped: Vec::new(),
        uncovered: Vec::new(),
        suggested: Vec::new(),
        seed_changes: repo.record(name).map(|r| crate::seed::changed(repo, &r)).unwrap_or_default(),
        lane_seed_missing: Vec::new(),
        unseeded_in_wire: Vec::new(),
        together: None,
        overlaps: Vec::new(),
        merged: None,
        ran: Vec::new(),
    };
    if commits == 0 && !with.is_empty() {
        preview.commits = with
            .iter()
            .filter_map(|n| repo.record(n))
            .filter_map(|r| {
                git(&r.path, ["rev-list", "--count", &format!("{}..HEAD", from.onto)]).ok()?.parse::<u64>().ok()
            })
            .sum();
    }
    if commits == 0 && with.is_empty() {
        return Ok(preview);
    }
    preview.overlaps = ready_overlaps(repo, name, &from.onto, &changes_since(repo, &from.onto, &head), with);
    // The other wires first, each merged onto the result of those before it,
    // as if they had landed in that order.
    let mut onto = from.onto.clone();
    if !with.is_empty() {
        let mut together = Together::default();
        for other in with {
            if other == name {
                bail!("--with names wire {name} itself");
            }
            let rec = repo.record(other).with_context(|| format!("there is no wire named {other}"))?;
            let theirs = git(&rec.path, ["rev-parse", "HEAD"])?;
            if !wire::status(&rec.path, &[])?.is_empty() {
                together.uncommitted.push(other.clone());
            }
            match wire::merge_in_store(&repo.main, &onto, &theirs) {
                wire::Merged::Clean(tree) => {
                    onto = commit_of(repo, &tree, &[&onto, &theirs])?;
                    together.wires.push((other.clone(), theirs));
                }
                wire::Merged::Conflict(files) => {
                    together.conflict = Some((other.clone(), files));
                    preview.together = Some(together);
                    return Ok(preview);
                }
                wire::Merged::CannotTell => bail!("--with needs Git 2.38 or newer, which can merge without a working tree"),
            }
        }
        preview.together = Some(together);
    }
    // The merged files, when Git can make them without a working tree;
    // otherwise what the wire changed since it left trunk.
    let changed = match wire::merge_in_store(&repo.main, &onto, &head) {
        wire::Merged::Conflict(files) => {
            // With others merged first: is it them, or trunk?
            if let Some(t) = preview.together.as_mut() {
                t.only_with_them = matches!(wire::merge_in_store(&repo.main, &from.onto, &head), wire::Merged::Clean(_));
            }
            preview.conflicts = files;
            return Ok(preview);
        }
        wire::Merged::Clean(tree) => {
            preview.main_folder = crate::mainfollow::foresee(repo, &tree);
            preview.merged = Some(commit_of(repo, &tree, &[&onto, &head])?);
            changed_by(repo, &from, &tree)
        }
        wire::Merged::CannotTell => git(&repo.main, ["diff", "--name-only", "--no-renames", "-z", &format!("{}...{head}", from.onto)])
            .ok()
            .map(|out| out.split('\0').filter(|f| !f.is_empty()).map(String::from).collect()),
    };
    let mut mine = own_checks(repo, name, extra);
    for other in with {
        mine.extend(own_checks(repo, other, &[]));
    }
    let all = all_checks(repo, &mine);
    let limited = all.iter().any(|c| !c.paths.is_empty());
    let cov = match &changed {
        Some(changed) => cover(all.clone(), changed),
        None => Coverage { run: all.clone(), skipped: Vec::new(), uncovered: Vec::new() },
    };
    preview.changed = changed.unwrap_or_default();
    let mut run = cov.run.clone();
    checks::order(repo, &mut run);
    preview.would_run = run.iter().map(Check::describe).collect();
    if !mine.is_empty() {
        preview.warning = Some(CHECK_ORDER.into());
    }
    preview.selected = run;
    preview.skipped = cov.skipped;
    preview.uncovered = cov.uncovered;
    // Where checks are limited to paths, the files they miss; where none
    // is, every changed file, since nothing says what tests what.
    let basis = if limited { &preview.uncovered } else { &preview.changed };
    preview.suggested = suggestions(repo, basis, &all);
    if !preview.would_run.is_empty() {
        let lane = cargo::lane_path(repo);
        let lane_exists = lane.is_dir();
        if lane_exists && !repo.cfg.seed.is_empty() {
            preview.lane_seed_missing = match crate::seed::state(repo) {
                Some(state) => crate::seed::missing(&state, &lane),
                None => repo
                    .cfg
                    .seed
                    .iter()
                    .map(|p| p.trim_end_matches('/').to_string())
                    .filter(|p| !p.contains(['*', '?', '[']) && fs::symlink_metadata(repo.main.join(p)).is_ok())
                    .filter(|p| fs::symlink_metadata(lane.join(p)).is_err())
                    .collect(),
            };
        }
        preview.unseeded_in_wire = crate::seed::ignored_inputs_in(root)
            .into_iter()
            .filter(|rel| !crate::seed::covers(repo, rel))
            .filter(|rel| !lane_exists || fs::symlink_metadata(lane.join(rel)).is_err())
            .collect();
    }
    Ok(preview)
}

/// Run the checks a plug would run on a dry run's merged result, in a build
/// slot's folder, so that nothing is landed or changed: `xt plug --dry-run
/// --run-checks`. Every check runs, whether or not one before it failed.
pub fn try_checks(repo: &Repo, p: &mut Preview, who: &str) -> Result<()> {
    let Some(commit) = p.merged.clone() else { return Ok(()) };
    let run = &p.selected;
    if run.is_empty() {
        return Ok(());
    }
    let slot = slots::acquire_slot_preferring(repo, who, &format!("plug --dry-run checks of {}", p.wire), None)?;
    let folder = crate::warm::folder(repo, slot.index);
    let commands: Vec<_> = run.iter().map(|c| c.run.as_str()).collect();
    let mut budget = crate::budget::Budget::checks(repo, slot.index, &folder, &commands, crate::budget::Suite::Preview)?;
    let logs = repo.state.join("logs");
    fs::create_dir_all(&logs)?;
    let (env, _temp) = crate::cache::prepare(repo)?;
    let id = format!("{}-{}", crate::repo::dir_name(&p.wire), now_unix());
    let ran = crate::warm::in_slot(repo, slot.index, &commit, &p.wire, |at| {
        let mut ran = Vec::new();
        for (i, check) in run.iter().enumerate() {
            eprintln!("crosstalk: dry run, check {} of {}: {}", i + 1, run.len(), check.run);
            let log = logs.join(format!("dry-run-{id}-{i}.log"));
            let (passed, note, seconds) = run_check_as(repo, who, check, at, &env, &log, None)?;
            if let Some(b) = &mut budget {
                b.finished(&check.run, passed);
            }
            ran.push(Tried { command: check.run.clone(), passed, seconds, log, note });
        }
        Ok(ran)
    })?;
    p.ran = ran;
    Ok(())
}

/// A preview in words.
pub fn describe_preview(p: &Preview) -> String {
    let short = &p.onto[..p.onto.len().min(10)];
    let after = match &p.together {
        Some(t) if !t.wires.is_empty() || t.conflict.is_some() => {
            let mut names: Vec<String> = t.wires.iter().map(|(n, _)| format!("`{n}`")).collect();
            if let Some((n, _)) = &t.conflict {
                names.push(format!("`{n}`"));
            }
            format!(" after {}", names.join(", then "))
        }
        _ => String::new(),
    };
    let landed = match p.ran.is_empty() {
        true => "nothing was merged, run or changed",
        false => "nothing was landed or changed; the checks ran in a build slot's folder",
    };
    let mut out = format!("Dry run of plugging wire `{}` onto {short}{after}: {landed}.\n", p.wire);
    if let Some(t) = &p.together {
        if !t.uncommitted.is_empty() {
            out.push_str(&format!(
                "  Left out: the uncommitted changes of {}, as a plug of them would.\n",
                t.uncommitted.join(", ")
            ));
        }
        if let Some((other, files)) = &t.conflict {
            out.push_str(&format!(
                "  CONFLICT: wire `{other}` does not merge onto trunk{} in: {}. Try it alone first.\n",
                if t.wires.is_empty() { String::new() } else { " and the wires before it".to_string() },
                files.join(", ")
            ));
            return out;
        }
    }
    if !p.uncommitted.is_empty() {
        out.push_str(&format!(
            "  NOT READY: {} uncommitted change(s) ({}). A plug refuses to start with them: commit them first. \
             What follows includes them, as if they were committed.\n",
            p.uncommitted.len(),
            checks::name_some(&p.uncommitted, 4)
        ));
    }
    if !p.seed_changes.is_empty() {
        out.push_str(&format!(
            "  NOT LANDED BY A PLUG: {}. After landing the wire is kept, so that they are not lost.\n",
            crate::seed::describe_changed(&p.seed_changes)
        ));
    }
    if p.commits == 0 {
        out.push_str("  Nothing to plug: trunk already contains this wire's commits.\n");
        return out;
    }
    if !p.conflicts.is_empty() {
        match &p.together {
            Some(t) if t.only_with_them => out.push_str(&format!(
                "  CONFLICT with the wires merged before it, not with trunk alone, in: {}. Whichever lands second \
                 has to take in the other: `xt sync` in it once the first has landed, resolve, commit, then plug.\n",
                p.conflicts.join(", ")
            )),
            Some(_) => out.push_str(&format!(
                "  CONFLICT with trunk (and the wires merged before it) in: {}. Run `xt sync` in the wire, resolve, \
                 commit, then plug.\n",
                p.conflicts.join(", ")
            )),
            None => out.push_str(&format!(
                "  CONFLICT with trunk in: {}. Run `xt sync` in the wire, resolve, commit, then plug.\n",
                p.conflicts.join(", ")
            )),
        }
        return out;
    }
    match &p.together {
        Some(t) if !t.wires.is_empty() => out.push_str(&format!(
            "  Brings {} commit(s); together with the wires before it, {} file(s) change, and all merge cleanly.\n",
            p.commits,
            p.changed.len()
        )),
        _ => out.push_str(&format!(
            "  Brings {} commit(s) that change {} file(s); it merges cleanly.\n",
            p.commits,
            p.changed.len()
        )),
    }
    if p.changed.is_empty() && p.merged.is_some() {
        out.push_str("  ALREADY ON TRUNK: everything this wire changes is there just as it is here.\n");
    }
    if let Some(main) = &p.main_folder {
        out.push_str(&format!("  {}\n", main.describe()));
    }
    for (other, files) in &p.overlaps {
        out.push_str(&format!(
            "  Wire `{other}`, marked ready, changes some of the same files: {}. `xt plug --dry-run --with {other}` \
             merges it first, and `--run-checks` runs the checks on the two together.\n",
            checks::name_some(files, 4)
        ));
    }
    if let Some(warning) = &p.warning {
        out.push_str(&format!("  {warning}\n"));
    }
    match p.would_run.is_empty() {
        true => out.push_str(
            "  No check would run, so landing would say only that the merge was clean. Give it one: \
             `xt plug --check \"<command>\"`.\n",
        ),
        false if p.ran.is_empty() => out.push_str(&format!("  Would run: {}.\n", p.would_run.join("; "))),
        false => {
            let failed = p.ran.iter().filter(|t| !t.passed).count();
            match failed {
                0 => out.push_str(&format!("  Ran {} check(s) on the merged result: all PASSED.\n", p.ran.len())),
                n => out.push_str(&format!("  Ran {} check(s) on the merged result: {n} FAILED.\n", p.ran.len())),
            }
            for t in &p.ran {
                out.push_str(&format!(
                    "    {} in {} s: `{}`{}{}\n",
                    if t.passed { "passed" } else { "FAILED" },
                    t.seconds,
                    t.command,
                    if t.passed { String::new() } else { format!(" (log: {})", t.log.display()) },
                    t.note.replace('\n', " ")
                ));
            }
        }
    }
    if !p.skipped.is_empty() {
        out.push_str(&format!("  Would not run, because the merge changes nothing they cover: {}.\n", p.skipped.join("; ")));
    }
    if !p.uncovered.is_empty() {
        out.push_str(&format!(
            "  No check limited to paths covers {} of the changed file(s): {}. Only checks that run on every change would \
             look at them. To test them in this plug: `xt plug --check \"<command>\"` (or `xt wire checks --add`).\n",
            p.uncovered.len(),
            checks::name_some(&p.uncovered, 8)
        ));
    }
    if !p.suggested.is_empty() {
        out.push_str("  Earlier plugs that changed files in the same folders added these checks themselves:\n");
        let now = now_unix();
        for s in &p.suggested {
            out.push_str(&format!(
                "    `{}` (wire {}, {} ago; {})\n",
                s.command,
                s.wire,
                checks::ago(now.saturating_sub(s.when_unix)),
                s.near.join(", ")
            ));
        }
    }
    if !p.lane_seed_missing.is_empty() {
        out.push_str(&format!(
            "  Gate lane does not yet have seeded path(s): {} (`xt plug` clones the seed list into it before running checks).\n",
            checks::name_some(&p.lane_seed_missing, 4)
        ));
    }
    if !p.unseeded_in_wire.is_empty() {
        out.push_str(&format!(
            "  Wire has Git-ignored path(s) not on the seed list: {}. The gate lane gets tracked files and the seed list only \
             (ask the owner for `xt init --add-seed` if checks need them).\n",
            checks::name_some(&p.unseeded_in_wire, 4)
        ));
    }
    out
}

/// How a plug is asked to run, beyond the repository's settings.
#[derive(Default, Clone)]
pub struct PlugOptions {
    pub group: Vec<String>,
    pub author: crate::ident::Author,
    pub keep_wire: bool,
    /// Checks for this plug only, beside the repository's and the wire's.
    pub checks: Vec<String>,
    /// How many times to run a failed check again, to tell a flaky one.
    pub retries: u32,
    /// Files to keep with the landing.
    pub evidence: Vec<PathBuf>,
    /// Notes to keep with the landing, as files of evidence.
    pub evidence_notes: Vec<String>,
}

/// What one plug is doing, for the steps that share it.
#[derive(PartialEq, Eq)]
struct Member {
    name: String,
    head: String,
    checks: Vec<String>,
}

fn members(repo: &Repo, primary: &str, group: &[String]) -> Result<Vec<Member>> {
    let mut set = std::collections::HashSet::from([primary.to_lowercase()]);
    let mut out = Vec::new();
    for name in group {
        let rec = repo.record(name).with_context(|| format!("unknown group wire {name}"))?;
        if !set.insert(name.to_lowercase())
            || rec.name != *name
            || rec.removing.is_some()
            || !rec.path.join(".git").is_file()
        {
            bail!("duplicate or unavailable group member {name}")
        }
        if !wire::status(&rec.path, &[])?.trim().is_empty() {
            bail!("group wire {name} has uncommitted changes")
        }
        let head = git(&rec.path, ["rev-parse", "HEAD"])?;
        out.push(Member { name: name.clone(), head, checks: rec.checks });
    }
    Ok(out)
}

struct Job<'a> {
    group: &'a [Member],
    repo: &'a Repo,
    /// The wire's folder.
    root: &'a Path,
    author: &'a crate::ident::Author,
    tasks: Vec<crate::tasks::Task>,
    /// The plug queue, which this plug holds.
    queue: &'a Turn,
    phases: std::cell::Cell<checks::Phases>,
    /// The wire's name.
    name: &'a str,
    /// The wire's commit.
    head: &'a str,
    from: &'a Start,
    message: String,
    /// Names this plug's logs.
    id: String,
    started: Instant,
    /// Checks the wire asked for itself, run with the repository's.
    own_checks: Vec<Check>,
    /// How many times to run a failed check again, to tell a flaky one.
    retries: u32,
    /// Files to keep with the landing as evidence of what was verified.
    evidence: Vec<PathBuf>,
    /// Notes to keep with it, as files of evidence.
    evidence_notes: Vec<String>,
    /// Whether `--keep-wire` was passed.
    keep_wire: bool,
}

impl Job<'_> {
    /// The checks the merge `merged` calls for, the ones it does not, and
    /// the changed files no limited check covers. The wire's own checks
    /// (`xt plug --check`, `xt wire check add`) run with the repository's.
    fn checks_for(&self, merged: &str) -> Coverage {
        let all = all_checks(self.repo, &self.own_checks);
        let mut cov = match all.iter().all(|c| c.paths.is_empty()) {
            true => Coverage { run: all, skipped: Vec::new(), uncovered: Vec::new() },
            false => match changed_by(self.repo, self.from, merged) {
                Some(changed) => cover(all, &changed),
                // Not knowing what changed, every check runs.
                None => Coverage { run: all, skipped: Vec::new(), uncovered: Vec::new() },
            },
        };
        checks::order(self.repo, &mut cov.run);
        cov
    }

    fn record(&self, state: &str, commit: &str, checks: &[CheckRun], cov: &Coverage, build_output: &str) {
        let skipped = &cov.skipped;
        checks::remember(
            self.repo,
            &Record {
                when_unix: now_unix(),
                wire: self.name.to_string(),
                state: state.to_string(),
                commit: commit.to_string(),
                onto: self.from.onto.clone(),
                checks: checks.to_vec(),
                skipped: skipped.to_vec(),
                uncovered: cov.uncovered.clone(),
                build_output: build_output.to_string(),
                ms: self.started.elapsed().as_millis() as u64,
                phases: Some(self.phases.get()),
                description: self
                    .repo
                    .record(self.name)
                    .map(|r| r.about())
                    .unwrap_or_default(),
                author: Some(self.author.clone()),
            },
        );
    }

    /// Move trunk to `commit`, then bring the trunk branch and the main
    /// folder along. Trunk moves here and nowhere else: only after every
    /// check has passed, and only if nobody moved it since the merge was made.
    fn land(&self, commit: &str, checks: Vec<CheckRun>, cov: Coverage, build_output: String) -> Result<Outcome> {
        let (repo, from) = (self.repo, self.from);
        let _quiet = if checks.is_empty() { Some(slots::background(repo)?) } else { None };
        let zero = "0".repeat(40);
        let expected = if from.trunk.is_empty() { &zero } else { &from.trunk };
        let landing = Instant::now();
        let mut phases = self.phases.get();
        if checks.is_empty() {
            phases.preparation_ms = millis(self.started).saturating_sub(phases.queue_ms);
        }
        if !self.group.is_empty() {
            let names: Vec<_> = self.group.iter().map(|m| m.name.clone()).collect();
            if members(repo, self.name, &names)? != self.group
                || git(self.root, ["rev-parse", "HEAD"])? != self.head
                || !wire::status(self.root, &[])?.trim().is_empty()
            {
                bail!("group changed during checks. Trunk was left unchanged")
            }
        }
        self.queue.say("advancing trunk");
        git(&repo.main, ["update-ref", "-m", &self.message, TRUNK_REF, commit, expected])
            .context("trunk moved while this plug was being checked")?;
        phases.advance_ms = millis(landing);
        phases.landing_ms += phases.advance_ms;
        self.phases.set(phases);
        self.record("landed", commit, &checks, &cov, &build_output);
        // Evidence is kept with the landing; a file that cannot be kept never
        // fails a plug that passed.
        // What was given in the wire before it plugged goes with it too.
        let mut evidence = crate::evidence::land_waiting(repo, self.name, commit);
        for m in self.group {
            evidence.extend(crate::evidence::land_waiting(repo, &m.name, commit));
        }
        if !self.evidence.is_empty() {
            evidence.extend(crate::evidence::add_quiet(repo, commit, &self.evidence).unwrap_or_else(|e| {
                eprintln!("crosstalk: the evidence could not be kept: {e:#}");
                Vec::new()
            }));
        }
        for note in &self.evidence_notes {
            match crate::evidence::add_note(repo, crate::evidence::Target::Landing(commit), note) {
                Ok(kept) => evidence.push(kept),
                Err(e) => eprintln!("crosstalk: the evidence note could not be kept: {e:#}"),
            }
        }
        // `commit` was made on top of `onto`, so a folder at `onto` is behind it.
        let (main_followed, main_note) = follow_main(repo, &from.branch, commit, &from.onto);
        let will_drop = repo.cfg.drop_after_plug && !self.keep_wire;
        let (wire_followed, wire_note) = match will_drop {
            true => (false, String::new()),
            false => follow_wire(repo, self.root, self.head, commit),
        };
        // Tasks this wire is working on get a line saying so, which is what
        // tells a later reader that "doing" may mean "landed".
        if !self.tasks.is_empty() {
            let advanced = !wire_followed && !git(self.root, ["rev-parse", "HEAD"]).is_ok_and(|h| h == self.head);
            crate::tasks::note_landing(repo, self.author, commit, &from.onto, &self.tasks, advanced);
        }
        Ok(Outcome::Landed {
            commit: commit.to_string(),
            main_followed,
            main_note,
            checks_run: checks.len(),
            checks,
            skipped: cov.skipped,
            uncovered: cov.uncovered,
            evidence,
            build_output,
            wire_followed,
            wire_note,
            wire_after: None,
            trunk_check_started: false,
            phases,
            ms: self.started.elapsed().as_millis() as u64,
        })
    }
}

/// Bring the plugged wire up to the commit that landed. That commit is the
/// wire's own merged with trunk, so the wire only moves forward, and without
/// this it would stand one merge behind trunk after every plug. Left alone
/// when the wire has moved on while its checks ran.
fn follow_wire(repo: &Repo, root: &Path, head: &str, commit: &str) -> (bool, String) {
    match git(root, ["rev-parse", "HEAD"]) {
        Ok(now) if now == head => {}
        _ => return (false, "it has new commits since the plug began".into()),
    }
    // Folders that trunk's side of the merge writes to become real first.
    if let Err(e) = wire::own_for(root, commit) {
        return (false, format!("{e:#}").lines().last().unwrap_or("").to_string());
    }
    match wire::move_to(repo, root, commit) {
        Ok(()) => {
            wire::after_merge(repo, root);
            (true, "level with trunk".into())
        }
        Err(e) => (false, e.to_string().lines().last().unwrap_or("").to_string()),
    }
}

/// Plug the wire at `root` into trunk. Once it has landed, and the queue is
/// free for the next plug, the wire is removed unless `keep_wire` is set or
/// the repository keeps landed wires; a wire that is in use is removed as
/// soon as nothing uses it.
pub fn plug(repo: &Repo, root: &Path, name: &str, options: &PlugOptions) -> Result<Outcome> {
    crate::admin::admit(repo)?;
    let keep_wire = options.keep_wire;
    crate::evidence::validate(&options.evidence).context("Nothing was plugged.")?;
    if let Some(rec) = repo.record(name) {
        let seeded = crate::seed::changed(repo, &rec);
        if !seeded.is_empty() {
            eprintln!(
                "crosstalk: {}. This plug lands the commits only, and keeps the wire afterwards.",
                crate::seed::describe_changed(&seeded)
            );
        }
    }
    let head = git(root, ["rev-parse", "HEAD"]).ok();
    let mut outcome = plug_in_queue(repo, root, name, options)?;
    if let Outcome::Landed { commit, wire_followed, wire_note, wire_after, trunk_check_started, .. } = &mut outcome {
        let _maintenance = slots::background(repo)?;
        // Other wires that were waiting to be removed may be free now.
        crate::landed::sweep(repo);
        let after = crate::landed::after_landing(repo, root, name, commit, keep_wire);
        if repo.cfg.drop_after_plug && !keep_wire && !matches!(after, crate::landed::After::Removed { .. }) {
            if let Some(head) = &head {
                let (followed, note) = follow_wire(repo, root, head, commit);
                *wire_followed = followed;
                *wire_note = note;
            }
        }
        *wire_after = Some(after);
        // What it was ready for has happened.
        if let Some(mut rec) = repo.record(name).filter(|r| r.ready.is_some()) {
            rec.ready = None;
            let _ = repo.save_record(&rec);
        }
        *trunk_check_started = crate::trunkcheck::start_if_due(repo);
        let _ = crate::web::write(repo);
    }
    Ok(outcome)
}

/// Files a refusal names at most; `git status` has the rest.
const NAMED_AT_MOST: usize = 12;

/// The refusal for a wire whose work is not all committed, naming the files
/// from `git status --porcelain`, new ones apart: a file a build or a test
/// left there is easy to miss.
fn uncommitted_refusal(porcelain: &str) -> String {
    let lines: Vec<&str> = porcelain.lines().filter(|l| l.len() > 3).collect();
    let mut named: Vec<String> = lines
        .iter()
        .take(NAMED_AT_MOST)
        .map(|line| {
            let (code, path) = line.split_at(3);
            let what = match code.trim() {
                "??" => "new, not tracked by Git",
                c if c.contains('D') => "deleted",
                c if c.contains('U') => "in conflict",
                _ => "changed",
            };
            format!("  {} ({what})", path.trim())
        })
        .collect();
    if lines.len() > NAMED_AT_MOST {
        named.push(format!("  and {} more (`git status`)", lines.len() - NAMED_AT_MOST));
    }
    let new = lines.iter().any(|l| l.starts_with("??"));
    format!(
        "this wire has {} file(s) not committed:\n{}\nCommit them, then plug again.{}",
        lines.len(),
        named.join("\n"),
        match new {
            true => " A new file that a build or a test wrote is not part of the work: delete it, or have Git ignore it.",
            false => "",
        }
    )
}

fn millis(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}

#[derive(Clone, Serialize, serde::Deserialize)]
pub struct Entry {
    #[serde(default)]
    owner: String,
    #[serde(default)]
    pub expected_end: Option<u64>,
    pub wire: String,
    head: String,
    pub since: u64,
    started: Option<u64>,
    pub stage: String,
    pub eta_secs: Option<u64>,
    /// When it should be done, in seconds from now, as far as can be told.
    #[serde(default)]
    pub done_secs: Option<u64>,
}

fn line(repo: &Repo) -> Vec<(String, Entry)> {
    slots::line_in(&repo.state.join("plug-line"))
}

/// Forecast from time spent holding the gate, excluding earlier queue waits.
pub fn queue(repo: &Repo) -> Vec<Entry> {
    let mut rows = line(repo);
    if rows.is_empty() {
        return Vec::new();
    }
    let mut times: Vec<_> = checks::records(repo)
        .iter()
        .rev()
        .filter_map(|r| {
            if r.state != "landed" {
                return None;
            }
            match r.phases {
                Some(p) => Some(r.ms.saturating_sub(p.queue_ms) / 1000),
                None => r.checks.iter().map(|c| c.seconds).reduce(u64::saturating_add),
            }
        })
        .take(15)
        .collect();
    times.sort_unstable();
    let typical = times.get(times.len() / 2).copied().map(|t| t.max(1));
    let mut eta = Some(0u64);
    for (_, row) in &mut rows {
        row.eta_secs = if row.started.is_some() { None } else { eta };
        let ran = row.started.map_or(0, |s| now_unix().saturating_sub(s));
        if let Some(end) = row.expected_end {
            eta = end.checked_sub(now_unix()).filter(|s| *s > 0);
            row.done_secs = eta;
            continue;
        }
        eta = eta.zip(typical).and_then(|(e, t)| (t > ran).then(|| e.saturating_add(t - ran)));
        row.done_secs = eta;
    }
    rows.into_iter().map(|(_, e)| e).collect()
}

impl Entry {
    pub fn describe(&self, index: usize) -> String {
        let eta = match (self.started, self.eta_secs) {
            (Some(_), _) => String::new(),
            (_, Some(0)) => ", next".into(),
            (_, Some(n)) => format!(", estimated start in {}", slots::span(n)),
            _ => ", start unknown".into(),
        };
        format!(
            "{}  {}  {} ({} elapsed{eta})",
            index + 1,
            self.wire,
            self.stage,
            slots::span(now_unix().saturating_sub(self.since))
        )
    }
}

pub fn describe_queue(repo: &Repo, include_empty: bool) -> String {
    let rows = queue(repo);
    if rows.is_empty() {
        return match include_empty {
            true if crate::admin::notice(repo).is_some() => "Plug queue empty.\n".into(),
            true => "Plug queue empty: nothing to wait for. `xt plug` starts at once and returns when it is done.\n".into(),
            false => String::new(),
        };
    }
    let mut out = String::from("Plug queue (in order)\n");
    for (i, row) in rows.iter().enumerate() {
        out.push_str(&format!("  {}\n", row.describe(i)));
    }
    out
}

/// The last line of the queue view: when to come back. About `me`'s own plug
/// when it is in the line, else about a plug started now.
pub fn outlook(rows: &[Entry], me: Option<&str>) -> String {
    let Some(last) = rows.last() else { return String::new() };
    let mine = rows.iter().find(|r| me == Some(r.wire.as_str()));
    match (mine, mine.unwrap_or(last).done_secs) {
        (Some(_), Some(n)) => format!("Yours should be done in about {}: come back then.\n", slots::span(n.max(1))),
        (None, Some(n)) => format!(
            "A plug started now would have its turn in about {}. Start it and it waits by itself, or come back then.\n",
            slots::span(n.max(1))
        ),
        (Some(_), None) => {
            "No telling when yours will be done: `xt plug` returns by itself, so there is no need to look.\n".into()
        }
        (None, None) => "A plug started now waits its turn by itself: there is no need to look again.\n".into(),
    }
}

// Keep the ticket until the real plug lock is released. The merge below
// always starts again against the actual trunk, regardless of this forecast.
struct Turn {
    guard: slots::Named,
    ticket: slots::Ticket,
    entry: Entry,
    expected: std::cell::Cell<Option<u64>>,
}

impl Turn {
    fn say(&self, stage: &str) {
        self.guard.say(stage);
        eprintln!("crosstalk: plug {}: {stage}", self.entry.wire);
        let mut entry = self.entry.clone();
        entry.expected_end = self.expected.get();
        entry.stage = stage.chars().take(160).collect();
        if let Ok(bytes) = serde_json::to_vec(&entry) {
            let _ = crate::repo::atomic_write(&self.ticket.note, bytes);
        }
    }

    /// Whether the agent that started this plug has asked for it to stop.
    fn cancelled(&self) -> bool {
        self.ticket.note.with_extension("cancel").exists()
    }

    fn checks_start(&self, repo: &Repo, run: &[Check]) {
        let past = checks::records(repo);
        let mut total = 0;
        for c in run {
            let mut times: Vec<_> = past
                .iter()
                .rev()
                .flat_map(|r| &r.checks)
                .filter(|p| p.passed && p.reused_from.is_none() && p.command == c.run)
                .take(7)
                .map(|p| p.seconds)
                .collect();
            times.sort_unstable();
            let Some(t) = times.get(times.len() / 2) else { return };
            total += (*t).max(1);
        }
        let mut landing: Vec<_> =
            past.iter().rev().filter_map(|r| r.phases.map(|p| p.landing_ms / 1000)).take(10).collect();
        landing.sort_unstable();
        total += landing.get(landing.len() / 2).copied().unwrap_or_default();
        self.expected.set(Some(now_unix() + total));
    }

    fn join(repo: &Repo, name: &str, head: &str, session: &str) -> Result<Self> {
        let mut entry = Entry {
            owner: session_key(session),
            expected_end: None,
            wire: name.into(),
            head: head.into(),
            since: now_unix(),
            started: None,
            stage: "waiting".into(),
            eta_secs: None,
            done_secs: None,
        };
        let ticket = {
            let _join = slots::acquire_quiet(repo, ".plug-join")?;
            slots::enqueue(&repo.state.join("plug-line"), &entry)?
        };
        let mut previous = None;
        let mut forecast = Vec::new();
        let mut told = Instant::now();
        loop {
            let rows = line(repo);
            let Some(i) = rows.iter().position(|(key, _)| *key == ticket.name) else {
                if !ticket.lock_path.exists() {
                    bail!("plug ticket disappeared. Retry the plug")
                }
                std::thread::sleep(Duration::from_millis(250));
                continue;
            };
            {
                let _turn = slots::acquire_quiet(repo, ".plug-join")?;
                let cancel = ticket.note.with_extension("cancel");
                if cancel.exists() {
                    let _ = fs::remove_file(cancel);
                    bail!("plug withdrawn by its agent session")
                }
                if i == 0 {
                    if let Some(guard) = slots::try_named_as(repo, "plug-queue", name, "merging")? {
                        entry.started = Some(now_unix());
                        let turn = Self { guard, ticket, entry, expected: Default::default() };
                        turn.say("merging");
                        return Ok(turn);
                    }
                }
            }
            let state = (i, rows[0].0.clone(), rows[0].1.stage.clone());
            if previous.as_ref() != Some(&state) || told.elapsed() >= Duration::from_secs(30) {
                eprintln!(
                    "crosstalk: plug position {} of {}. {}",
                    i + 1,
                    rows.len(),
                    if i == 0 { "Waiting for the plug lock".into() } else { rows[0].1.describe(0) }
                );
                if i > 0 {
                    if let Some(seconds) =
                        queue(repo).iter().find(|r| r.wire == name && r.head == head).and_then(|r| r.eta_secs)
                    {
                        eprintln!("crosstalk: estimated plug start in {}", slots::span(seconds));
                    }
                }
                previous = Some(state);
                told = Instant::now();
                let ahead: Vec<_> = rows[..i].iter().map(|(_, r)| r.head.clone()).collect();
                if ahead != forecast {
                    if let Ok(Some(files)) = forecast_conflict(repo, &ahead, head) {
                        eprintln!("crosstalk: forecast conflict after earlier plugs in {}. The real merge will be checked again.", checks::name_some(&files, 6));
                    }
                    forecast = ahead;
                }
            }
            std::thread::sleep(Duration::from_millis(400));
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        // One that came too late to stop anything.
        let _ = fs::remove_file(self.ticket.note.with_extension("cancel"));
    }
}

/// What a plug says when `xt plug --cancel` stopped it.
const CANCELLED: &str = "plug cancelled with `xt plug --cancel`. Trunk was not changed";

fn forecast_conflict(repo: &Repo, ahead: &[String], head: &str) -> Result<Option<Vec<String>>> {
    let mut onto = repo.trunk_commit()?;
    for other in ahead {
        let wire::Merged::Clean(tree) = wire::merge_in_store(&repo.main, &onto, other) else { return Ok(None) };
        onto = commit_of(repo, &tree, &[&onto, other])?;
    }
    Ok(match wire::merge_in_store(&repo.main, &onto, head) {
        wire::Merged::Conflict(files) => Some(files),
        _ => None,
    })
}

fn plug_in_queue(repo: &Repo, root: &Path, name: &str, options: &PlugOptions) -> Result<Outcome> {
    let started = Instant::now();
    let uncommitted = wire::status(root, &[])?;
    if !uncommitted.trim().is_empty() {
        bail!("{}", uncommitted_refusal(&uncommitted));
    }
    // A later claim or progress update belongs to the next plug.
    let tasks = crate::tasks::list(repo).unwrap_or_default();
    let head = git(root, ["rev-parse", "HEAD"])?;

    let group = members(repo, name, &options.group)?;
    // One plug at a time, across every agent.
    let queued = Instant::now();
    let queue = Turn::join(repo, name, &head, &options.author.session)?;
    let queue_ms = millis(queued);
    if git(root, ["rev-parse", "HEAD"])? != head || !wire::status(root, &[])?.trim().is_empty() {
        bail!("wire changed while waiting to plug. Review the new work and plug again");
    }
    // Holding the queue means no lane is in use: any that exist are debris.
    crate::gc::stale_lanes(repo);
    let from = start(repo)?;
    let mut onto = from.onto.clone();
    let mut mine = own_checks(repo, name, &options.checks);
    if !mine.is_empty() || !group.is_empty() {
        eprintln!("crosstalk: {CHECK_ORDER}");
    }
    if !group.is_empty() {
        if members(repo, name, &options.group)? != group {
            bail!("group changed while waiting to plug")
        }
        for member in &group {
            queue.say(&format!("merging group member {}", member.name));
            let tree = match wire::merge_in_store(&repo.main, &onto, &member.head) {
                wire::Merged::Conflict(files) => return Ok(Outcome::Conflict { files }),
                wire::Merged::CannotTell => bail!("grouped plugs require Git 2.38 or newer"),
                wire::Merged::Clean(t) => t,
            };
            onto = commit_of(repo, &tree, &[&onto, &member.head])?;
            mine.extend(member.checks.iter().map(|c| Check::always(c)));
        }
    }
    let job = Job {
        group: &group,
        repo,
        root,
        queue: &queue,
        phases: std::cell::Cell::new(checks::Phases { queue_ms, ..Default::default() }),
        author: &options.author,
        tasks,
        name,
        head: &head,
        from: &from,
        message: if group.is_empty() {
            format!("Plug wire {name}")
        } else {
            format!("Plug wire {name} with {}", options.group.join(", "))
        },
        id: format!("{}-{}", now_unix(), std::process::id()),
        started,
        own_checks: mine,
        retries: options.retries,
        evidence: options.evidence.clone(),
        evidence_notes: options.evidence_notes.clone(),
        keep_wire: options.keep_wire,
    };
    // Two questions for Git, asked at the same time: is there anything to
    // plug, and does it merge.
    let (nothing_new, merged) = std::thread::scope(|s| {
        let ancestor =
            s.spawn(|| head == from.onto || git_ok(&repo.main, ["merge-base", "--is-ancestor", &head, &from.onto]));
        let merged = wire::merge_in_store(&repo.main, &onto, &head);
        (ancestor.join().unwrap_or(false), merged)
    });
    if nothing_new && group.iter().all(|m| git_ok(&repo.main, ["merge-base", "--is-ancestor", &m.head, &from.onto])) {
        return Ok(Outcome::UpToDate);
    }
    if let wire::Merged::Conflict(files) = merged {
        return Ok(Outcome::Conflict { files });
    }
    if !group.is_empty() && matches!(merged, wire::Merged::CannotTell) {
        bail!("Git could not prepare the grouped merge")
    }
    // The merge is in the object store already; it only has to become a commit.
    let commit = match &merged {
        wire::Merged::Clean(tree) => Some(
            git(&repo.main, ["commit-tree", tree, "-p", &onto, "-p", &head, "-m", &job.message])
                .context("recording the merge")?,
        ),
        _ => None,
    };
    if let Some(commit) = &commit {
        let cov = job.checks_for(commit);
        if cov.run.is_empty() {
            // Nothing to run, so nothing needs a working tree.
            return job.land(commit, Vec::new(), cov, String::new());
        }
    }

    // Checks build, and a build that fills the volume fails half-way: give
    // back room that builds took for speed first, and say so plainly when
    // even that is not enough.
    let room = crate::housekeep::make_room(repo, None, crate::housekeep::Need::Passing);
    if let Some(room) = &room {
        eprintln!("crosstalk: {}", room.describe());
    }
    // Also while room-making backs off after a pass that gave back little.
    let free = match &room {
        Some(room) => Some(room.free_after),
        None => crate::volume::space(repo).map(|s| s.free),
    };
    if let Some(free) = free {
        if free < FLOOR {
            bail!(
                "the wires' volume has only {} free, too little to build the checks in, and nothing more could be removed \
                 by itself. Nothing was run and trunk was not changed: the work in this wire is not at fault. \
                 Free room (`xt status` and `xt du` show what holds it), then plug again.",
                crate::repo::human(free)
            );
        }
    }

    // The lane is kept from plug to plug at one path, a folder of real copies
    // like a build slot's: checks see the files as builds in a slot do (no
    // links a program could refuse), its build output stays valid, and only
    // what differs from the last plug is written. Made whole the first time,
    // or when what it holds is unknown; files written from here on are then
    // the lane's own, which is how their times are told from the base's.
    let before = SystemTime::now();
    let lane = cargo::lane_path(repo);
    let preparing = slots::background(repo)?;
    let made = crate::warm::bring_lane(repo, &lane, commit.as_deref().unwrap_or(&from.onto), name)
        .context("preparing the gate lane")?;
    if let Some(made) = &made {
        let _ = crate::repo::atomic_write(lane_base_file(repo), made.base_commit.as_bytes());
    }
    drop(preparing);
    let outcome = in_lane(&job, &lane, commit.as_deref(), made.as_ref(), before);
    let _quiet = slots::background(repo)?;
    match &outcome {
        // What the checks left is put on record, so that the next plug
        // rewrites it; after an error what the lane holds is unknown.
        Ok(_) => crate::warm::lane_checked(&lane, repo, name, before),
        Err(_) => crate::warm::forget_lane(repo),
    }
    // A failure may not be the wire's: say what else was in the merge.
    match outcome {
        Ok(Outcome::Failed { check, log, tail, volume_full, phases }) if from.direct > 0 && !volume_full => Ok(Outcome::Failed {
            check,
            log,
            volume_full,
            phases,
            tail: format!(
                "{tail}\nNote: the merge that was checked also holds {} commit(s) made directly on branch `{}`, \
                 which trunk does not have yet. If they are what fails, fix them on that branch.",
                from.direct, from.branch
            ),
        }),
        other => other,
    }
}

/// What was done about saved build output, in words for the record.
fn build_output_note(restored: &cargo::Restored, settled: &cargo::Settled) -> String {
    let age = checks::ago(now_unix().saturating_sub(restored.saved_unix));
    let from = match &restored.built_from {
        Some(commit) => format!(", built from {}", &commit[..commit.len().min(10)]),
        None => String::new(),
    };
    if !restored.built_here {
        return format!(
            "saved {age} ago{from} in another folder, so {} workspace crate(s) were marked for rebuild",
            restored.reset
        );
    }
    if settled.reset > 0 {
        return format!(
            "saved {age} ago{from}; it could not be compared with this merge, so {} workspace crate(s) were marked for rebuild",
            settled.reset
        );
    }
    format!(
        "saved {age} ago{from}; {} unchanged file(s) kept their build time, {} changed file(s) were marked new; \
         {} folder(s) the lane made were given an old time, {} that gained or lost a file a new one",
        settled.kept, settled.touched, settled.folders, settled.folders_changed
    )
}

/// Where the commit of the base the gate lane was last made whole from is
/// kept: the saved build output records file times against it.
fn lane_base_file(repo: &Repo) -> PathBuf {
    repo.state.join("slots").join("held").join("lane-base")
}

fn in_lane(job: &Job, lane: &Path, commit: Option<&str>, made: Option<&wire::Materialized>, before: SystemTime) -> Result<Outcome> {
    let (repo, head) = (job.repo, job.head);
    let merged = match commit {
        // The merge commit exists, and the lane was brought to it: the
        // checks run on the very commit that will land.
        Some(commit) => commit.to_string(),
        // An older Git: merge in the lane itself.
        None => {
            if git(lane, ["merge", "--no-ff", "--no-edit", "-m", &job.message, head]).is_err() {
                let files: Vec<String> = git(lane, ["diff", "--name-only", "--diff-filter=U"])
                    .unwrap_or_default()
                    .lines()
                    .map(String::from)
                    .collect();
                let _ = git(lane, ["merge", "--abort"]);
                if files.is_empty() {
                    bail!("the merge onto trunk failed for a reason other than a conflict");
                }
                return Ok(Outcome::Conflict { files });
            }
            git(lane, ["rev-parse", "HEAD"])?
        }
    };
    let cov = job.checks_for(&merged);
    if cov.run.is_empty() {
        return job.land(&merged, Vec::new(), cov, String::new());
    }
    let run = cov.run.clone();
    // The files Git ignores that every wire gets, the checks get too.
    for failed in crate::seed::fill(repo, lane).failed {
        eprintln!("crosstalk: not seeded into the gate lane: {failed}");
    }
    // The lane's files are all in place: now their times can be put right.
    let build_output = match made.and_then(|m| m.cargo.as_ref()) {
        Some(restored) => {
            let settled = cargo::settle_times(repo, lane, restored, &merged, before);
            build_output_note(restored, &settled)
        }
        None if made.is_none() && lane.join("target").is_dir() => {
            "kept in the gate lane from the last plug; only files that differ from it were written".to_string()
        }
        None => String::new(),
    };
    let base_commit = made
        .map(|m| m.base_commit.clone())
        .or_else(|| fs::read_to_string(lane_base_file(repo)).ok().map(|s| s.trim().to_string()))
        .unwrap_or_else(|| job.from.onto.clone());

    let logs = repo.state.join("logs");
    fs::create_dir_all(&logs)?;
    let mut ran: Vec<CheckRun> = Vec::new();
    let (env, _temp) = crate::cache::prepare(repo)?;
    // Acquire one build slot for the whole check run instead of re-queuing
    // between checks while holding the plug queue.
    let mut phases = job.phases.get();
    phases.preparation_ms = millis(job.started).saturating_sub(phases.queue_ms);
    job.queue.say("waiting for a build slot");
    let wait = Instant::now();
    let _slot = slots::acquire_slot(repo, job.name, &format!("plug checks ({})", run.len()))?;
    let commands: Vec<_> = run.iter().map(|c| c.run.as_str()).collect();
    phases.slot_wait_ms = millis(wait);
    let prep = Instant::now();
    let mut budget = crate::budget::Budget::checks(repo, _slot.index, lane, &commands, crate::budget::Suite::Gate)?;
    phases.preparation_ms += millis(prep);
    job.queue.checks_start(repo, &run);
    let checking = Instant::now();
    let eligible = job.retries == 0 && !repo.cfg.reuse_tree_checks.is_empty();
    let prior = if eligible { checks::records(repo) } else { Vec::new() };
    let tree = if eligible { git(lane, ["rev-parse", "HEAD^{tree}"]).ok() } else { None };
    for (i, check) in run.iter().enumerate() {
        if job.queue.cancelled() {
            bail!(CANCELLED);
        }
        // For whoever waits behind this plug.
        job.queue.say(&format!("check {} of {}: {}", i + 1, run.len(), check.run));
        // Only owner-declared, tree-pure checks qualify. Invalidate on
        // policy/version changes, retries and wire-specific overrides.
        let tree_key = tree
            .as_ref()
            .filter(|_| {
                repo.cfg.reuse_tree_checks.contains(&check.run)
                    && repo.cfg.checks.contains(check)
                    && !job.own_checks.iter().any(|c| c.run == check.run)
            })
            .map(|tree| {
                use sha2::{Digest, Sha256};
                format!(
                    "{:x}",
                    Sha256::digest(serde_json::to_vec(&(env!("CARGO_PKG_VERSION"), tree, check, &repo.cfg)).unwrap())
                )
            });
        if let Some(key) = &tree_key {
            let last = prior.iter().rev().find_map(|r| {
                r.checks.iter().find(|c| c.tree_key.as_ref() == Some(key) && c.reused_from.is_none()).map(|c| (r, c))
            });
            if let Some((r, c)) = last
                .filter(|(r, c)| r.state == "landed" && c.passed && c.runs == 1 && c.failures == 0 && c.log.is_file())
            {
                job.queue.say(&format!("reusing gate result from {} for {}", r.commit, check.run));
                ran.push(CheckRun {
                    tree_key,
                    reused_from: Some(r.commit.clone()),
                    command: check.run.clone(),
                    seconds: 0,
                    passed: true,
                    log: c.log.clone(),
                    runs: 0,
                    failures: 0,
                    own: false,
                });
                continue;
            }
        }
        let mut log = logs.join(format!("plug-{}-{i}.log", job.id));
        let (mut passed, mut note, mut seconds) = run_check(job, check, lane, &env, &log)?;
        if let Some(b) = &mut budget { b.finished(&check.run, passed); }
        let own = !repo.cfg.checks.iter().any(|c| c.run == check.run && c.paths == check.paths)
            && job.own_checks.contains(check);
        let mut volume_full = !passed && crate::housekeep::log_says_disk_full(&log);
        if volume_full {
            // Not the work's fault: give back room builds took for speed,
            // and run the check once more if that made a difference.
            let before = crate::fsclone::volume_info(lane).map(|v| v.free).unwrap_or(0);
            let mut freed = crate::housekeep::trim_target(&lane.join("target"), Some(crate::housekeep::DORMANT));
            if let Some(room) = crate::housekeep::make_room(repo, None, crate::housekeep::Need::Now) {
                freed.add(room.freed);
            }
            let after = crate::fsclone::volume_info(lane).map(|v| v.free).unwrap_or(0);
            if after > before.saturating_add(1 << 30) {
                eprintln!(
                    "crosstalk: `{}` stopped because the wires' volume was full ({} free); {}; running it again with {} free",
                    check.run,
                    crate::repo::human(before),
                    freed.describe(),
                    crate::repo::human(after)
                );
                log = logs.join(format!("plug-{}-{i}-again.log", job.id));
                (passed, note, seconds) = run_check(job, check, lane, &env, &log)?;
                volume_full = !passed && crate::housekeep::log_says_disk_full(&log);
            }
        }
        // A failure that is not the disk's: run it again if asked, to tell a
        // flaky check from a failing one. It lands only if every run passed.
        let (mut runs, mut failures) = (1u32, u32::from(!passed && !volume_full));
        if !passed && !volume_full && note.is_empty() {
            for again in 1..=job.retries {
                job.queue.say(&format!("check {} of {}, run {} of {}: {}", i + 1, run.len(), again + 1, job.retries + 1, check.run));
                let again_log = logs.join(format!("plug-{}-{i}-retry{again}.log", job.id));
                let (ok, _, _) = run_check(job, check, lane, &env, &again_log)?;
                runs += 1;
                if !ok {
                    failures += 1;
                }
            }
        }
        phases.checks_ms = millis(checking);
        job.phases.set(phases);
        ran.push(CheckRun {
            tree_key,
            reused_from: None,
            command: check.run.clone(),
            seconds,
            passed,
            log: log.clone(),
            runs,
            failures,
            own,
        });
        if !passed {
            let history = checks::history_line(repo, &check.run, job.name);
            job.record(if volume_full { "volume_full" } else { "failed" }, &merged, &ran, &cov, &build_output);
            let flaky = match (runs > 1, failures < runs) {
                (true, true) => format!(
                    "\nFlaky: it failed {failures} of {runs} runs on the same merged result, so it does not land: a failure \
                     that comes and goes is still a failure (a race, an order dependence, a timing).{history}"
                ),
                (true, false) => format!("\nIt failed all {runs} runs on the same merged result.{history}"),
                _ => history,
            };
            let missing_note = match volume_full {
                true => String::new(),
                false => {
                    let missing: Vec<String> = crate::seed::ignored_inputs_in(job.root)
                        .into_iter()
                        .filter(|rel| fs::symlink_metadata(lane.join(rel)).is_err())
                        .collect();
                    match missing.is_empty() {
                        true => String::new(),
                        false => format!(
                            "\nNote: this wire has Git-ignored path(s) the gate lane lacks ({}). The gate lane gets tracked \
                             files and the repository's seed list only; if this check needs them, ask the owner to run \
                             `xt init --add-seed \"<path>\"`.",
                            checks::name_some(&missing, 4)
                        ),
                    }
                }
            };
            return Ok(Outcome::Failed {
                check: check.run.clone(),
                tail: tail_of(&log, 25) + &note + &flaky + &missing_note,
                log,
                volume_full,
                phases,
            });
        }
    }
    job.queue.say("saving checked build output");
    let saving = Instant::now();
    // What this plug's builds left that no build will read again goes before
    // the output is saved, and so does not reach the saved copy.
    crate::housekeep::trim_target(&lane.join("target"), Some(crate::housekeep::DORMANT));

    // A lane that passed its checks is the only source of fully valid build
    // output. Saved before trunk moves, so the next wire made from the new
    // trunk finds it.
    if lane.join("target").is_dir() {
        // Parallel file copies share a single rate-limited ticket writer.
        let mut entry = job.queue.entry.clone();
        entry.expected_end = job.queue.expected.get();
        let note = &job.queue.ticket.note;
        let last = std::sync::Mutex::new((saving, entry));
        let progress = |files, bytes| {
            let Ok(mut state) = last.try_lock() else { return };
            if state.0.elapsed().as_secs() >= 2 {
                state.0 = Instant::now();
                state.1.stage = format!("saving checked build output ({files} files, {bytes} bytes)");
                if let Ok(data) = serde_json::to_vec(&state.1) {
                    let _ = crate::repo::atomic_write(note, data);
                }
            }
        };
        let source = cargo::LaneSource { commit: &merged, base: &base_commit };
        if let Ok(saved) = cargo::save(repo, lane, Some(source), Some(&progress)) {
            phases.saved_files = saved.stats.files;
            phases.saved_bytes = saved.stats.bytes;
            phases.saved_unchanged = saved.unchanged;
            for old in crate::gc::old_goldens(repo) {
                cargo::remove_saved(repo, &old);
            }
        }
    }
    phases.save_ms = millis(saving);
    phases.landing_ms = phases.save_ms;
    job.phases.set(phases);
    job.land(&merged, ran, cov, build_output)
}

/// Run one check in the lane (caller holds a build slot), with its output in `log`.
/// Returns whether it passed, a note when it was stopped, and its seconds.
fn run_check(
    job: &Job,
    check: &Check,
    lane: &Path,
    env: &[(&'static str, PathBuf)],
    log: &Path,
) -> Result<(bool, String, u64)> {
    run_check_as(job.repo, job.name, check, lane, env, log, Some(job.queue))
}

/// Seconds without a line of output before a check can be taken to hang.
const SILENT: u64 = 300;

/// When a check that usually takes `usual` seconds has run far too long.
fn stalled_after(usual: u64) -> u64 {
    (usual * 5).max(usual + 600)
}

/// Run one check in `lane` for wire `who`, with its output in `log`.
fn run_check_as(
    repo: &Repo,
    who: &str,
    check: &Check,
    lane: &Path,
    env: &[(&'static str, PathBuf)],
    log: &Path,
    queue: Option<&Turn>,
) -> Result<(bool, String, u64)> {
    let file = fs::File::create(log)?;
    let slot_job = slots::Job::new(who, &format!("plug check: {}", check.run));
    let (said, load) = (slots::estimate_for(repo, &slot_job), slots::load_now(repo));
    let mut cmd = slots::shell(&check.run);
    crate::cache::apply(&mut cmd, env);
    crate::cache::disposable(repo, &mut cmd, lane);
    // The lane keeps its incremental state from plug to plug (see `rustcache`).
    if !repo.single_target() || lane == cargo::lane_path(repo) {
        cmd.env("XT_KEEP_INCREMENTAL", "1");
    }
    let mut child = cmd
        .current_dir(lane)
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file)
        .spawn()
        .with_context(|| format!("could not run check `{}`", check.run))?;
    let limit = Duration::from_secs(match repo.cfg.check_timeout_secs {
        0 => 1800,
        n => n,
    });
    let began = Instant::now();
    let mut note = String::new();
    let mut heartbeat = Instant::now();
    let mut last_bytes = 0;
    let mut activity = Instant::now();
    let give_up = said.map(stalled_after);
    let passed = loop {
        if heartbeat.elapsed().as_secs() >= 30 {
            heartbeat = Instant::now();
            let bytes = fs::metadata(log).map_or(0, |m| m.len());
            if last_bytes != bytes {
                last_bytes = bytes;
                activity = Instant::now();
            }
            let idle = activity.elapsed().as_secs();
            let status = if idle >= 90 { "possible stall, inspect log" } else { "running" };
            let msg = format!(
                "check {status}, pid {}, {}s of {}s, no new output for {idle}s. {}",
                child.id(),
                began.elapsed().as_secs(),
                limit.as_secs(),
                log.display()
            );
            if let Some(q) = queue {
                q.say(&msg)
            } else {
                eprintln!("crosstalk: {msg}")
            }
        }
        if let Some(status) = child.try_wait()? {
            break status.success();
        }
        if queue.is_some_and(Turn::cancelled) {
            slots::kill_tree(child.id());
            let _ = child.wait();
            bail!(CANCELLED);
        }
        let (ran, silent) = (began.elapsed().as_secs(), activity.elapsed().as_secs());
        if give_up.is_some_and(|after| ran >= after) && silent >= SILENT {
            slots::kill_tree(child.id());
            let _ = child.wait();
            note = format!(
                "\nStopped: no output for {} after {} of a check that usually takes {}, so it was taken to hang. That may \
                 not be the work's fault: read the log's end, and plug again if nothing there is.",
                slots::span(silent),
                slots::span(ran),
                slots::span(said.unwrap_or_default())
            );
            break false;
        }
        if began.elapsed() > limit {
            slots::kill_tree(child.id());
            let _ = child.wait();
            note = format!("\nStopped: the check ran longer than {} seconds.", limit.as_secs());
            break false;
        }
        std::thread::sleep(Duration::from_millis(150));
    };
    let seconds = began.elapsed().as_secs();
    let outcome = slots::Outcome { seconds, code: if passed { 0 } else { 1 }, load: Some(load), said, ..slots::Outcome::default() };
    slots::remember_with(repo, &slot_job, outcome);
    Ok((passed, note, seconds))
}

/// Plain-language summary of an outcome, for people and for agents.
pub fn describe(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Landed {
            commit,
            main_followed,
            main_note,
            checks,
            skipped,
            uncovered,
            evidence,
            wire_followed,
            wire_note,
            wire_after,
            trunk_check_started,
            ms,
            ..
        } => {
            // Say exactly what was run: a landing proves that much and no more.
            let left_out = match skipped.is_empty() {
                true => String::new(),
                false => format!(" Not run, because the merge changes nothing they cover: {}.", skipped.join("; ")),
            };
            let checked = match (checks.is_empty(), skipped.is_empty()) {
                (true, true) => "No checks are configured, so nothing was run on the merged result: this only says the merge was clean.".to_string(),
                (true, false) => format!(
                    "No check covers what this merge changes, so nothing was run on the merged result: this only says the merge was clean.{left_out}"
                ),
                (false, _) => format!(
                    "Passed on the merged result: {}.{left_out} Nothing else was tested.",
                    checks
                        .iter()
                        .map(|c| format!("`{}` ({} s{})", c.command, c.seconds, if c.own { ", this wire's own check" } else { "" }))
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            };
            // What the checks that ran did not reach: files only checks that
            // run on every change (often a format or type check) looked at.
            let checked = match (uncovered.is_empty(), checks.iter().any(|c| !c.own)) {
                (true, _) | (false, false) => checked,
                (false, true) => format!(
                    "{checked} No check limited to paths covers {}: only the checks that run on every change looked at {}.",
                    checks::name_some(uncovered, 6),
                    if uncovered.len() == 1 { "it" } else { "them" }
                ),
            };
            let checked = match evidence.is_empty() {
                true => checked,
                false => format!(
                    "{checked} Kept with the landing as evidence: {}.",
                    evidence.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
                ),
            };
            let mut wire = match (wire_after, wire_followed) {
                (Some(after @ crate::landed::After::Removed { .. }), _) => after.describe(),
                (after, true) => {
                    let mut text = "This wire is level with trunk.".to_string();
                    if let Some(after) = after {
                        text.push(' ');
                        text.push_str(&after.describe());
                    }
                    text
                }
                (after, false) => {
                    let mut text = format!("This wire was not moved up to trunk ({wire_note}); `xt sync` does that.");
                    if let Some(after) = after {
                        text.push(' ');
                        text.push_str(&after.describe());
                    }
                    text
                }
            };
            if *trunk_check_started {
                wire.push_str(" The trunk checks are due and were started in the background; `xt status` shows how they end.");
            }
            format!(
                "Landed on trunk as {} in {ms} ms. {checked} Main folder: {}. {wire}",
                &commit[..commit.len().min(10)],
                if *main_followed { main_note.clone() } else { format!("not updated ({main_note})") }
            )
        }
        Outcome::UpToDate => "Nothing to plug: trunk already contains this wire's commits.".into(),
        Outcome::Conflict { files } => format!(
            "Conflict with trunk in: {}. Run `xt sync` in the wire, resolve, commit, and plug again.",
            files.join(", ")
        ),
        Outcome::Failed { check, log, tail, volume_full: true, .. } => format!(
            "Not landed: the wires' volume filled up while `{check}` ran, and removing build data that builds can make \
             again did not free enough. No check failed, so the work in this wire is not at fault: do not debug the check. \
             Trunk was not changed. Plug again once there is room (the repository's owner frees it). Full log: {}\n\
             --- last lines ---\n{tail}",
            log.display()
        ),
        Outcome::Failed { check, log, tail, .. } => format!(
            "Check failed: `{check}`. Trunk was not changed. Full log: {}\n--- last lines ---\n{tail}",
            log.display()
        ),
    }
}

fn session_key(session: &str) -> String {
    if session.is_empty() || session == crate::ident::NOT_GIVEN {
        String::new()
    } else {
        slots::key_of(session)
    }
}

/// Take back the plug that this session started for wire `name`: a waiting
/// one leaves the line, and a running one stops with its check. Returns
/// whether it was running.
pub fn withdraw(repo: &Repo, name: &str, session: &str) -> Result<bool> {
    let owner = session_key(session);
    if owner.is_empty() {
        bail!("identify the session that started the plug with --session")
    }
    let _guard = slots::acquire_quiet(repo, ".plug-join")?;
    let mut matches =
        line(repo).into_iter().filter(|(_, row)| row.wire == name && row.owner == owner);
    let Some((key, row)) = matches.next() else {
        bail!("no plug of wire {name} by this session is waiting or running (`xt plug --queue` shows them)")
    };
    if matches.next().is_some() {
        bail!("multiple plugs of this wire by the same session")
    }
    crate::repo::atomic_write(repo.state.join("plug-line").join(format!("{key}.cancel")), "withdraw")?;
    Ok(row.started.is_some())
}

/// What `xt plug --cancel` says it did.
pub fn describe_withdrawn(name: &str, running: bool) -> String {
    match running {
        false => format!("Withdrew waiting plug for {name}."),
        true => format!(
            "Asked the running plug of {name} to stop: it ends its check and says so. If its checks have passed already, it \
             still lands; `xt status` shows which."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_is_given_up_only_long_after_its_usual_time() {
        assert_eq!(stalled_after(20), 620);
        assert_eq!(stalled_after(300), 1500);
    }

    #[test]
    fn a_refused_plug_names_the_files_not_committed() {
        let text = uncommitted_refusal(" M src/lib.rs\n?? crates/runner/raw_audit\nD  old.txt\n");
        assert!(text.starts_with("this wire has 3 file(s) not committed:"), "{text}");
        assert!(text.contains("  src/lib.rs (changed)") && text.contains("  old.txt (deleted)"), "{text}");
        assert!(text.contains("  crates/runner/raw_audit (new, not tracked by Git)") && text.contains("delete it"), "{text}");
        let many: String = (0..20).map(|i| format!(" M f{i}.rs\n")).collect();
        let text = uncommitted_refusal(&many);
        assert!(text.contains("and 8 more (`git status`)") && !text.contains("delete it"), "{text}");
    }
}
