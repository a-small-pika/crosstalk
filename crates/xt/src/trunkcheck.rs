//! Trunk checks: slower checks that run against trunk itself rather than a
//! merge, such as a release build of what ships. A plug proves only what its
//! checks test, and checks heavy enough to build what ships would hold up
//! every plug; these run instead after every few landings, on a schedule, or
//! when asked, in a build slot like any other heavy build.
//!
//! They run in a worktree of their own at a fixed place in Crosstalk's
//! folder, which is kept between runs and brought up to trunk each time, so
//! its build output stays warm. It holds real (block-shared) copies of every
//! file and links to nothing, so no base has to be kept for it.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::checks::{self, Check, CheckRun};
use crate::git::{git, git_ok};
use crate::repo::{now_unix, Repo};
use crate::slots;

/// One run of the trunk checks.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Run {
    pub when_unix: u64,
    /// The trunk commit that was checked.
    pub commit: String,
    pub checks: Vec<CheckRun>,
    /// Checks left out because trunk changed nothing they cover since the
    /// last run.
    #[serde(default)]
    pub skipped: Vec<String>,
    pub passed: bool,
    pub ms: u64,
}

const KEPT: usize = 100;

fn file(repo: &Repo) -> PathBuf {
    repo.state.join("trunk-checks.jsonl")
}

/// The runs on record, oldest first.
pub fn records(repo: &Repo) -> Vec<Run> {
    fs::read_to_string(file(repo))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn remember(repo: &Repo, run: &Run) {
    let mut lines: Vec<String> = fs::read_to_string(file(repo)).unwrap_or_default().lines().map(String::from).collect();
    let Ok(line) = serde_json::to_string(run) else { return };
    lines.push(line);
    let from = lines.len().saturating_sub(KEPT);
    let _ = crate::repo::atomic_write(file(repo), (lines[from..].join("\n") + "\n").as_bytes());
}

/// Where the trunk checks run.
pub fn folder(repo: &Repo) -> PathBuf {
    repo.cfg
        .xt_dir
        .join("check")
        .join(if repo.single_target() { "cow-trunk" } else { "trunk" })
}

/// Bring the trunk-check worktree to `commit`, making it the first time.
pub fn prepare(repo: &Repo, at: &Path, commit: &str) -> Result<()> {
    prepare_made(repo, at, commit).map(|_| ())
}

/// Whether a folder links to a base anywhere at its top, as a wire or a gate
/// lane made before lanes were kept: such a folder is made again whole.
pub fn links_at_top(repo: &Repo, at: &Path) -> bool {
    let bases = crate::procs::fold(&repo.cfg.xt_dir.join("base"));
    fs::read_dir(at).into_iter().flatten().flatten().any(|e| {
        let path = e.path();
        crate::links::is_link(&path)
            && crate::links::target(&path).is_ok_and(|t| crate::procs::fold(&t).starts_with(&bases))
    })
}

/// As [`prepare`], for a kept folder of real copies (the trunk-check folder,
/// a build slot's, the gate lane). Returns what was made when the folder had
/// to be made whole, with the build output it was given; `None` when an
/// existing one was brought to `commit`.
pub fn prepare_made(repo: &Repo, at: &Path, commit: &str) -> Result<Option<crate::wire::Materialized>> {
    let registered = crate::git::worktrees(&repo.main)
        .unwrap_or_default()
        .iter()
        .any(|w| crate::procs::fold(&w.path) == crate::procs::fold(at));
    if registered && at.join(".git").is_file() && !links_at_top(repo, at) {
        let none = repo.state.join("no-hooks");
        fs::create_dir_all(&none)?;
        let quiet = format!("core.hooksPath={}", none.to_string_lossy().replace('\\', "/"));
        // Nobody works here: whatever a check left is put back to trunk.
        // Files Git ignores, the build output among them, stay.
        let brought = git(at, ["-c", quiet.as_str(), "checkout", "--quiet", "--force", "--detach", commit])
            .and_then(|_| git(at, ["clean", "-fdq"]));
        match brought {
            Ok(_) => {
                seed(repo, at);
                return Ok(None);
            }
            // Made again below, which costs its build output but not the build.
            Err(e) => eprintln!(
                "crosstalk: {} could not be brought to {} ({e:#}); making it again from scratch",
                at.display(),
                &commit[..commit.len().min(10)]
            ),
        }
    }
    // Also when the listing missed it: a registration whose folder has gone
    // (a rebuilt volume) is locked, and stops `worktree add` below. Removing
    // a path Git does not know is a harmless error.
    let _ = git(&repo.main, ["worktree", "remove", "--force", "--force", &at.to_string_lossy()]);
    if at.exists() {
        crate::wire::remove_worktree(repo, at).ok();
        let _ = fs::remove_dir_all(at);
    }
    // Every folder a real copy: nothing links into a base that may go.
    let made = crate::wire::materialize(
        repo,
        at,
        commit,
        None,
        true,
        false,
        !repo.single_target() || at == crate::cargo::lane_path(repo),
    )
    .with_context(|| format!("making the folder {}", at.display()))?;
    seed(repo, at);
    Ok(Some(made))
}

/// The files Git ignores that every wire gets, the trunk checks get too.
/// One the folder has already stays as it is.
fn seed(repo: &Repo, at: &Path) {
    for failed in crate::seed::fill(repo, at).failed {
        eprintln!("crosstalk: not seeded into the trunk-check folder: {failed}");
    }
}

/// Run the trunk checks against trunk as it is now. With `if_due`, nothing
/// is done when the last run already checked this trunk commit. Returns the
/// run, or why there was none.
pub fn run(repo: &Repo, if_due: bool) -> Result<std::result::Result<Run, String>> {
    if repo.cfg.trunk_checks.is_empty() {
        bail!("no trunk checks are configured: `xt init --trunk-check \"<command>\"` adds one");
    }
    crate::admin::admit(repo)?;
    let Some(turn) = slots::try_named_as(repo, "trunk-check", "trunk", "preparing")? else {
        return Ok(Err("trunk checks are already running".into()));
    };
    turn.say("preparing");
    let started = Instant::now();
    let trunk = repo.trunk_commit()?;
    let last = records(repo).pop();
    if if_due && last.as_ref().is_some_and(|l| l.commit == trunk) {
        return Ok(Err(format!("trunk is still at {}, which was checked last time", &trunk[..10.min(trunk.len())])));
    }
    // Limited checks run when trunk changed what they cover since last time.
    let changed: Option<Vec<String>> = last.as_ref().filter(|l| git_ok(&repo.main, ["cat-file", "-e", &l.commit])).and_then(|l| {
        git(&repo.main, ["diff", "--name-only", "--no-renames", "-z", &l.commit, &trunk])
            .ok()
            .map(|out| out.split('\0').filter(|f| !f.is_empty()).map(String::from).collect())
    });
    let prev_failed: Vec<String> = last
        .as_ref()
        .map(|l| l.checks.iter().filter(|c| !c.passed).map(|c| c.command.clone()).collect())
        .unwrap_or_default();
    let (wanted, skipped): (Vec<Check>, Vec<Check>) = repo
        .cfg
        .trunk_checks
        .iter()
        .cloned()
        .partition(|c| prev_failed.contains(&c.run) || changed.as_ref().map(|files| c.applies(files)).unwrap_or(true));
    let at = folder(repo);
    prepare(repo, &at, &trunk)?;
    let _target = crate::warm::BuildTarget::begin(repo, &at)?;
    let logs = repo.state.join("logs");
    fs::create_dir_all(&logs)?;
    let (env, _temp) = crate::cache::prepare(repo)?;
    let id = format!("{}-{}", now_unix(), std::process::id());
    let limit = Duration::from_secs(match repo.cfg.trunk_check_timeout_secs {
        0 => 7200,
        n => n,
    });
    let mut ran = Vec::new();
    let _slot = if !wanted.is_empty() {
        Some(slots::acquire_slot(repo, "trunk", &format!("trunk checks ({})", wanted.len()))?)
    } else {
        None
    };
    let mut budget = if let Some(slot) = &_slot {
        let commands: Vec<_> = wanted.iter().map(|c| c.run.as_str()).collect();
        crate::budget::Budget::checks(repo, slot.index, &at, &commands, crate::budget::Suite::Trunk)?
    } else {
        None
    };
    for (i, check) in wanted.iter().enumerate() {
        let log = logs.join(format!("trunk-check-{id}-{i}.log"));
        let out = fs::File::create(&log)?;
        turn.say(&format!("check {} of {}: {}", i + 1, wanted.len(), check.run));
        let mut cmd = slots::shell(&check.run);
        crate::cache::apply(&mut cmd, &env);
        crate::cache::disposable(repo, &mut cmd, &at);
        if !repo.single_target() {
            cmd.env("XT_KEEP_INCREMENTAL", "1");
        }
        let mut child = cmd
            .current_dir(&at)
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out)
            .spawn()
            .with_context(|| format!("could not run `{}`", check.run))?;
        let began = Instant::now();
        let passed = loop {
            if let Some(status) = child.try_wait()? {
                break status.success();
            }
            if began.elapsed() > limit {
                slots::kill_tree(child.id());
                let _ = child.wait();
                use std::io::Write;
                if let Ok(mut f) = fs::OpenOptions::new().append(true).open(&log) {
                    let _ = writeln!(f, "\nStopped: the check ran longer than {} seconds.", limit.as_secs());
                }
                break false;
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        let seconds = began.elapsed().as_secs();
        if let Some(b) = &mut budget {
            b.finished(&check.run, passed);
        }
        let slot_job = slots::Job::new("trunk", &format!("trunk check: {}", check.run));
        slots::remember(repo, &slot_job, seconds, if passed { 0 } else { 1 });
        ran.push(CheckRun {
            tree_key: None,
            reused_from: None,
            command: check.run.clone(),
            seconds,
            passed,
            log,
            runs: 1,
            failures: u32::from(!passed),
            own: false,
        });
    }
    crate::housekeep::trim_target(&at.join("target"), Some(crate::housekeep::DORMANT));
    let result = Run {
        when_unix: now_unix(),
        passed: ran.iter().all(|c| c.passed),
        commit: trunk,
        checks: ran,
        skipped: skipped.iter().map(Check::describe).collect(),
        ms: started.elapsed().as_millis() as u64,
    };
    remember(repo, &result);
    // Everyone reads the notes: a failure on trunk is news for every agent.
    let _ = crate::notes::add(repo, "trunk-checks", describe(&result, now_unix()).trim_end(), &crate::ident::Author::tool("xt check"));
    Ok(Ok(result))
}

/// One run in a line or two.
pub fn describe(run: &Run, now: u64) -> String {
    let short = &run.commit[..run.commit.len().min(10)];
    let when = checks::ago(now.saturating_sub(run.when_unix));
    let mut out = match run.passed {
        true => format!("Trunk checks passed on {short}, {when} ago:"),
        false => format!("Trunk checks FAILED on {short}, {when} ago:"),
    };
    for c in &run.checks {
        match c.passed {
            true => out.push_str(&format!(" `{}` ({} s);", c.command, c.seconds)),
            false => out.push_str(&format!(" `{}` failed after {} s, log {};", c.command, c.seconds, c.log.display())),
        }
    }
    if run.checks.is_empty() {
        out.push_str(" nothing they cover changed since the last run;");
    }
    out.pop();
    out.push_str(".\n");
    out
}

/// After a landing: start the trunk checks in the background when the
/// repository asks for them every so many landings and that many have
/// landed since the last run. Returns whether they were started.
pub fn start_if_due(repo: &Repo) -> bool {
    let every = repo.cfg.trunk_check_every as usize;
    if every == 0 || repo.cfg.trunk_checks.is_empty() {
        return false;
    }
    let last = records(repo).pop();
    let landings: Vec<checks::Record> =
        checks::records(repo).into_iter().filter(|r| r.state == "landed").collect();
    let landed = match &last {
        None => landings.len(),
        Some(l) => match landings.iter().rposition(|r| r.commit == l.commit) {
            Some(pos) => landings.len() - pos - 1,
            None => landings.iter().filter(|r| r.when_unix > l.when_unix).count(),
        },
    };
    if landed < every {
        return false;
    }
    // Already running: it will see this landing next time.
    match slots::try_named(repo, "trunk-check") {
        Ok(Some(free)) => drop(free),
        _ => return false,
    }
    let Ok(me) = std::env::current_exe() else { return false };
    let mut cmd = crate::procs::command(me);
    cmd.args(["check", "--if-due"]).current_dir(&repo.main);
    crate::procs::spawn_detached(&mut cmd).is_ok()
}
