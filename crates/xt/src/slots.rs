//! Build slots and named locks. Both are operating-system file locks, so a
//! crashed process can never leave one held.
//!
//! Tickets order builds. A short dispatch lock protects each admission decision.
//! An exclusive waits without reserving partial slots. It takes the exclusive
//! barrier and every slot together, so even a change to the configured count
//! cannot let an ordinary build run beside it.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::repo::{now_unix, Repo};

fn open(path: PathBuf) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))
}

/// Who holds a slot or waits for one, and for what.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    #[default]
    Ordinary,
    Heavy,
    LowContention,
    Short,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    #[serde(default)]
    pub class: Class,
    #[serde(default)]
    pub hint: Option<u64>,
    #[serde(default)]
    pub peak_bytes: u64,
    #[serde(default)]
    pub cpu_ms: u64,
    #[serde(default)]
    pub io_bytes: u64,
    pub pid: u32,
    /// The wire it runs in, or `main`.
    pub who: String,
    /// The command, shortened.
    pub what: String,
    /// When it started running or waiting, in seconds since 1970.
    pub since: u64,
    /// It wants every slot, so that nothing else builds beside it.
    #[serde(default)]
    pub exclusive: bool,
    /// The agent session that asked for it, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Maximum hold time (`--max-hold`), in seconds, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_hold: Option<u64>,
    /// `max_hold` is a lease Crosstalk gave, not one the build asked for.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lease: bool,
    /// The whole command, as a fingerprint: what its history is kept by.
    /// `what` is cut for reading, and two commands that start alike must
    /// not share a history.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity: Option<String>,
    #[serde(default)]
    pub reused: bool,
}

/// A fingerprint of a whole command, spaces collapsed.
pub(crate) fn key_of(command: &str) -> String {
    use sha2::{Digest, Sha256};
    let whole = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let digest = Sha256::digest(whole.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

impl Job {
    pub(crate) fn activity(&self, slots: usize) -> String {
        if slots > 1 && !self.exclusive {
            format!("{} ({slots} slots)", self.what)
        } else {
            self.what.clone()
        }
    }

    pub fn new(who: &str, what: &str) -> Job {
        let key = key_of(what);
        let what: String = what.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(70).collect();
        let session = Some(crate::ident::Author::here(None, who).session).filter(|s| s != crate::ident::NOT_GIVEN);
        Job {
            affinity: None,
            reused: false,
            class: Class::Ordinary,
            hint: None,
            peak_bytes: 0,
            cpu_ms: 0,
            io_bytes: 0,
            pid: std::process::id(),
            who: who.to_string(),
            what,
            since: now_unix(),
            exclusive: false,
            session,
            max_hold: None,
            lease: false,
            key,
        }
    }

    /// What its limit on holding a slot is called: the one it asked for, or
    /// the lease it was given.
    fn hold_word(&self) -> &'static str {
        match self.lease {
            true => "lease",
            false => "max-hold",
        }
    }
}

/// Set once a build of this process is given a lease, not a limit it asked
/// for: one `xt build` runs one command.
static LEASED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn leased() -> bool {
    LEASED.load(std::sync::atomic::Ordering::Relaxed)
}

/// A lease when the repository sets none: for a command with no history.
const LEASE_DEFAULT_SECS: u64 = 2 * 3600;
/// The shortest lease a command with history gets.
const LEASE_MIN_SECS: u64 = 30 * 60;

/// How long a build of `what` may hold its slot when it does not say: three
/// times its command's usual time and 10 minutes more, at least 30 minutes;
/// for a command with no history of its own, the repository's lease (2 hours
/// unless `xt init --build-lease` says otherwise). `None` when the repository
/// turned leases off. A guess from similar commands is not history enough
/// to stop a build by.
pub fn lease_for(repo: &Repo, what: &str) -> Option<Duration> {
    let secs = lease_secs(repo.cfg.build_lease_secs, usual(&history(repo), &Job::new("", what), 1))?;
    LEASED.store(true, std::sync::atomic::Ordering::Relaxed);
    Some(Duration::from_secs(secs))
}

fn lease_secs(configured: Option<u64>, usual: Option<Usual>) -> Option<u64> {
    let ceiling = match configured {
        Some(0) => return None,
        Some(secs) => secs,
        None => LEASE_DEFAULT_SECS,
    };
    Some(match usual {
        Some(u) if !u.guess => (u.secs * 3 + 600).max(LEASE_MIN_SECS),
        _ => ceiling,
    })
}

/// The repository's lease, in words.
pub fn describe_lease(repo: &Repo) -> String {
    match repo.cfg.build_lease_secs {
        Some(0) => "off: a build without `--max-hold` holds its slot for as long as it runs".to_string(),
        secs => format!(
            "a build without `--max-hold` is stopped after three times its usual time and 10 minutes more (at \
             least 30 minutes), or after {} for a command with no history",
            span(secs.unwrap_or(LEASE_DEFAULT_SECS))
        ),
    }
}

/// One finished build, kept so that the queue can say how long the next one
/// of the same kind will take.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Past {
    #[serde(default)]
    pub class: Class,
    #[serde(default)]
    pub peak_bytes: u64,
    #[serde(default)]
    pub cpu_ms: u64,
    #[serde(default)]
    pub io_bytes: u64,
    pub who: String,
    pub what: String,
    pub seconds: u64,
    pub code: i32,
    pub exclusive: bool,
    pub ended: u64,
    /// The whole command's fingerprint ([`Job::key`]); lines written before
    /// there was one are matched by `what`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity: Option<String>,
    #[serde(default)]
    pub reused: bool,
    /// How many builds were running when it started, itself included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<u32>,
    /// What the queue would have said it takes, when it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<u64>,
    /// Seconds it waited for a slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waited: Option<u64>,
    /// The build slot it ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<usize>,
}

/// What a finished build is kept with, besides how long it took.
#[derive(Default, Clone, Copy)]
pub struct Outcome {
    pub seconds: u64,
    pub code: i32,
    pub load: Option<u32>,
    pub said: Option<u64>,
    pub waited: Option<u64>,
    pub slot: Option<usize>,
}

/// The newest runs kept: enough for every estimate, and the file stays small.
const HISTORY_KEPT: usize = 3000;

fn history_file(repo: &Repo) -> PathBuf {
    repo.state.join("builds.jsonl")
}

/// Keep how long a build took. Never fails a build.
pub fn remember(repo: &Repo, job: &Job, seconds: u64, code: i32) {
    remember_with(repo, job, Outcome { seconds, code, ..Outcome::default() })
}

/// As [`remember`], with what else is known about the run.
pub fn remember_with(repo: &Repo, job: &Job, o: Outcome) {
    use std::io::Write;
    let past = Past {
        class: job.class,
        cpu_ms: job.cpu_ms,
        peak_bytes: job.peak_bytes,
        io_bytes: job.io_bytes,
        who: job.who.clone(),
        what: job.what.clone(),
        seconds: o.seconds,
        code: o.code,
        exclusive: job.exclusive,
        ended: now_unix(),
        key: job.key.clone(),
        load: o.load,
        said: o.said,
        waited: o.waited,
        slot: o.slot,
        affinity: job.affinity.clone(),
        reused: job.reused,
    };
    // Serialize rotation with appends, otherwise a concurrent append can
    // disappear when the shorter file is installed.
    let Ok(_turn) = acquire_quiet(repo, ".build-history") else { return };
    let file = history_file(repo);
    // Kept to the newest runs, by count: they are the ones that say anything.
    if fs::metadata(&file).is_ok_and(|m| m.len() > 400 << 10) {
        if let Ok(text) = fs::read_to_string(&file) {
            let lines: Vec<&str> = text.lines().collect();
            if lines.len() > HISTORY_KEPT + HISTORY_KEPT / 10 {
                let kept = lines[lines.len() - HISTORY_KEPT..].join("\n") + "\n";
                let _ = crate::repo::atomic_write(&file, kept.as_bytes());
            }
        }
    }
    let Ok(line) = serde_json::to_string(&past) else { return };
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&file) {
        let _ = writeln!(f, "{line}");
    }
}

pub(crate) fn history(repo: &Repo) -> Vec<Past> {
    fs::read_to_string(history_file(repo))
        .map(|t| t.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
        .unwrap_or_default()
}

/// The newest finished build of a wire (or of `main`).
pub fn last_of(repo: &Repo, who: &str) -> Option<Past> {
    history(repo).into_iter().rev().find(|p| p.who == who)
}

/// The last line of `xt build`: how the command ended, and after how long.
pub fn verdict(code: i32, seconds: u64, limited: bool) -> String {
    match code {
        0 => format!("crosstalk: xt build: passed (exit 0) after {}", span(seconds)),
        124 if limited && leased() => format!(
            "crosstalk: xt build: STOPPED at its lease (exit 124) after {}: far longer than this command takes, so it \
             was taken to hang, and its slot is free for others. If it needs longer, give it `--max-hold <time>` \
             (or `--max-hold none`)",
            span(seconds)
        ),
        124 if limited => format!("crosstalk: xt build: STOPPED at its --max-hold (exit 124) after {}", span(seconds)),
        code => format!("crosstalk: xt build: FAILED (exit {code}) after {}", span(seconds)),
    }
}

/// How long a build usually takes, and whether that is only a guess from
/// similar commands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Usual {
    pub secs: u64,
    pub guess: bool,
    /// What most runs took, when there are enough to say and they differ:
    /// one number would promise more than anybody can know.
    pub range: Option<(u64, u64)>,
}

impl Usual {
    /// Its time, as `3 min` or `2 to 7 min`.
    pub fn span(&self) -> String {
        match self.range {
            Some((low, high)) => span_between(low, high),
            None => span(self.secs),
        }
    }
}

/// `2 to 7 min`, `20 to 60 s`, `40 s to 3 min`.
fn span_between(low: u64, high: u64) -> String {
    let (a, b) = (span(low), span(high));
    if a == b {
        return a;
    }
    match (a.split_once(' '), b.split_once(' ')) {
        (Some((n, unit)), Some((_, other))) if unit == other => format!("{n} to {b}"),
        _ => format!("{a} to {b}"),
    }
}

/// Runs of one command that a range needs, and at most looks back at.
const RANGE_RUNS: std::ops::RangeInclusive<usize> = 6..=25;

/// The times between which about seven of ten runs lay. The time of a build
/// depends most on how much of it had changed, which nobody knows before it
/// runs. `None` for too few runs, or when they were all much the same.
fn range(newest_first: impl Iterator<Item = u64>) -> Option<(u64, u64)> {
    let mut times: Vec<u64> = newest_first.take(*RANGE_RUNS.end()).collect();
    if times.len() < *RANGE_RUNS.start() {
        return None;
    }
    times.sort_unstable();
    let at = |percent: usize| times[(times.len() - 1) * percent / 100];
    let (low, high) = (at(15), at(85).max(at(15) + 1));
    (high >= low + low / 2 && high >= low + 5).then_some((low, high))
}

/// Whether a past run is of the same command as `job`.
fn same_command(p: &Past, job: &Job) -> bool {
    match p.key.is_empty() || job.key.is_empty() {
        true => p.what == job.what,
        false => p.key == job.key,
    }
}

/// The program and its first two arguments that are not options: what a
/// guess goes by. Options are left out, so `pwsh -NoProfile -File a.ps1`
/// and `pwsh -NoProfile -File b.ps1` are told apart by their scripts.
fn head(what: &str) -> String {
    let mut words = what.split_whitespace();
    let program = words.next().unwrap_or("");
    std::iter::once(program).chain(words.filter(|w| !w.starts_with('-')).take(2)).collect::<Vec<_>>().join(" ")
}

fn median(mut v: Vec<u64>) -> Option<u64> {
    v.sort_unstable();
    v.get(v.len() / 2).copied()
}

/// How much slower a build runs for each other build beside it, learned
/// from this repository's history: each run that had company, against the
/// same command's runs alone. `None` until 50 such runs say so; held
/// between 0 and 50%.
fn slowdown(past: &[Past]) -> Option<f64> {
    let id = |p: &Past| if p.key.is_empty() { p.what.clone() } else { p.key.clone() };
    let mut alone: std::collections::HashMap<String, Vec<u64>> = std::collections::HashMap::new();
    for p in past.iter().filter(|p| p.code == 0 && p.load == Some(1)) {
        alone.entry(id(p)).or_default().push(p.seconds);
    }
    let alone: std::collections::HashMap<String, u64> =
        alone.into_iter().filter_map(|(k, v)| median(v).filter(|m| *m >= 5).map(|m| (k, m))).collect();
    let mut per_build: Vec<f64> = past
        .iter()
        .filter(|p| p.code == 0)
        .filter_map(|p| {
            let load = p.load.filter(|l| *l > 1)?;
            let m = *alone.get(&id(p))?;
            Some((p.seconds as f64 / m as f64 - 1.0) / (load - 1) as f64)
        })
        .collect();
    if per_build.len() < 50 {
        return None;
    }
    per_build.sort_by(|a, b| a.total_cmp(b));
    Some(per_build[per_build.len() / 2].clamp(0.0, 0.5))
}

/// How many builds run now: one per process, at least one.
fn load_of(busy: &[Job]) -> u32 {
    let mut pids: Vec<u32> = busy.iter().map(|j| j.pid).collect();
    pids.sort_unstable();
    pids.dedup();
    pids.len().max(1) as u32
}

/// How long a build of `job`'s command usually takes, with `load` builds
/// running: the middle of its last five runs that ended normally, in any
/// wire, adjusted for how busy the slots are then and now. With no run of
/// the same command, a guess from runs of the same program and first two
/// arguments.
fn usual(past: &[Past], job: &Job, load: u32) -> Option<Usual> {
    if let Some(secs) = job.hint {
        return Some(Usual { secs, guess: true, range: None });
    }
    let ok: Vec<&Past> = past.iter().filter(|p| p.code == 0).collect();
    let same: Vec<&Past> = ok.iter().copied().filter(|p| same_command(p, job)).collect();
    let matches: Vec<_> = same
        .iter()
        .copied()
        .filter(|p| job.affinity.is_some() && job.affinity == p.affinity && job.reused == p.reused)
        .collect();
    let same = if matches.is_empty() { same } else { matches };
    let (runs, guess) = match same.is_empty() {
        false => (same, false),
        true => {
            let h = head(&job.what);
            let like: Vec<&Past> = ok.into_iter().filter(|p| head(&p.what) == h).collect();
            if like.is_empty() {
                return None;
            }
            (like, true)
        }
    };
    let range = if guess { None } else { range(runs.iter().rev().map(|p| p.seconds)) };
    let last: Vec<&Past> = runs.into_iter().rev().take(5).collect();
    let mut secs = median(last.iter().map(|p| p.seconds).collect())?;
    if let Some(k) = slowdown(past) {
        let then = median(last.iter().filter_map(|p| p.load.map(u64::from)).collect()).unwrap_or(1).max(1);
        let factor = |l: u64| 1.0 + k * (l.max(1) - 1) as f64;
        secs = (secs as f64 * factor(u64::from(load)) / factor(then)).round() as u64;
    }
    let range = range.map(|(low, high)| (low.min(secs), high.max(secs)));
    Some(Usual { secs, guess, range })
}

/// What the queue would say a build of `job`'s command takes now: kept
/// with the run, to see afterwards how good that was.
pub fn estimate_for(repo: &Repo, job: &Job) -> Option<u64> {
    let busy = running(repo);
    usual(&history(repo), job, load_of(&busy)).map(|u| u.secs)
}

/// How many builds run now, this one included.
pub fn load_now(repo: &Repo) -> u32 {
    load_of(&running(repo))
}

/// One line on how close the estimates of the last day came, when there
/// are enough to say.
fn accuracy(past: &[Past], now: u64) -> Option<String> {
    let mut good = Vec::new();
    for (i, p) in past.iter().enumerate().filter(|(_, p)| p.code == 0 && p.ended + 86_400 >= now) {
        let Some(said) = p.said else { continue };
        // The range as it was given then: from the runs before this one.
        let mut job = Job::new(&p.who, &p.what);
        (job.key, job.affinity, job.reused) = (p.key.clone(), p.affinity.clone(), p.reused);
        good.push(match usual(&past[..i], &job, 1).and_then(|u| u.range) {
            Some((low, high)) => (low..=high).contains(&p.seconds),
            None => said.abs_diff(p.seconds) <= (p.seconds / 4).max(10),
        });
    }
    if good.len() < 5 {
        return None;
    }
    Some(format!(
        "Estimates in the last day: {}% of {} finished build(s) took a time in the range given, or within 25% (or 10 s) of \
         a single one.",
        good.iter().filter(|g| **g).count() * 100 / good.len(),
        good.len()
    ))
}

pub fn span(seconds: u64) -> String {
    match seconds {
        s if s < 90 => format!("{s} s"),
        s => format!("{} min", (s + 30) / 60),
    }
}

/// One of the repository's build slots. Released when dropped.
pub struct Slot {
    _lock: File,
    _barrier: std::sync::Arc<File>,
    note: PathBuf,
    /// Which one: each has a warm build folder of its own.
    pub index: usize,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.note);
    }
}

/// A place in the line: a locked file, and beside it a note of who waits.
pub(crate) struct Ticket {
    pub name: String,
    _lock: File,
    pub lock_path: PathBuf,
    pub note: PathBuf,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.note);
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn slots_dir(repo: &Repo) -> PathBuf {
    repo.state.join("slots")
}

fn line_dir(repo: &Repo) -> PathBuf {
    slots_dir(repo).join("line")
}

fn read_job(path: &Path) -> Option<Job> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn take_ticket(repo: &Repo, job: &Job) -> Result<Ticket> {
    enqueue(&line_dir(repo), job)
}

pub(crate) fn enqueue(dir: &Path, job: &impl Serialize) -> Result<Ticket> {
    fs::create_dir_all(dir)?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let name = format!("{nanos:024}-{}", std::process::id());
    let note = dir.join(format!("{name}.json"));
    crate::repo::atomic_write(&note, serde_json::to_vec(job)?)?;
    // Locked before it appears in the line, so nobody takes it for a dead one.
    let hidden = dir.join(format!(".{name}.tmp"));
    let lock = open(hidden.clone())?;
    lock.lock().context("locking a place in the build line")?;
    let lock_path = dir.join(format!("{name}.lock"));
    fs::rename(&hidden, &lock_path).context("joining the build line")?;
    Ok(Ticket { name, _lock: lock, lock_path, note })
}

/// Enumerate only live tickets. The kernel releases the lock on a crash.
pub(crate) fn line_in<T: serde::de::DeserializeOwned>(dir: &Path) -> Vec<(String, T)> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|dir| {
            dir.flatten()
                .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".lock").map(String::from))
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let lock_path = dir.join(format!("{name}.lock"));
        let note = dir.join(format!("{name}.json"));
        // A lock that can be taken belongs to nobody any more.
        let dead = match fs::OpenOptions::new().write(true).open(&lock_path) {
            Ok(file) => file.try_lock().is_ok(),
            Err(_) => continue,
        };
        if dead {
            let _ = fs::remove_file(&lock_path);
            let _ = fs::remove_file(&note);
        } else if let Some(job) = fs::read(&note).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
            out.push((name, job));
        }
    }
    out
}

pub fn waiting(repo: &Repo) -> Vec<(String, Job)> {
    let mut out = line_in::<Job>(&line_dir(repo));
    // Keep FIFO within each class. After an exclusive, promote the oldest
    // ordinary waiter ahead of the next exclusive. Project the same order
    // for queue displays and ETA calculation as for actual dispatch.
    let mut after_exclusive = slots_dir(repo).join("last-exclusive").exists();
    // One priority turn per ordinary admission, within the leading
    // non-exclusive run only. Never displace the post-timing fair turn.
    if !after_exclusive && !slots_dir(repo).join("last-gate").exists() {
        if let Some(i) =
            out.iter().take_while(|(_, j)| !j.exclusive).position(|(_, j)| j.what.starts_with("plug checks ("))
        {
            out[..=i].rotate_right(1);
        }
    }
    for i in 0..out.len() {
        if after_exclusive && out[i].1.exclusive {
            let Some(next) = out[i..].iter().position(|(_, j)| !j.exclusive) else { break };
            out[i..=i + next].rotate_right(1);
        }
        after_exclusive = out[i].1.exclusive;
    }
    out
}

/// What is running in each busy slot.
pub fn running(repo: &Repo) -> Vec<Job> {
    let mut out = Vec::new();
    for i in 0..repo.build_slots() {
        let Ok(file) = open(slots_dir(repo).join(format!("{i}.lock"))) else { continue };
        if file.try_lock().is_err() {
            if let Some(job) = read_job(&slots_dir(repo).join(format!("{i}.json"))) {
                out.push(job);
            }
        }
    }
    // A benchmark still owns the barrier if the owner added slots since
    // it started. Those new slots must not look free in the queue or ETAs.
    if let Some(bench) = out.iter().find(|j| j.exclusive).cloned() {
        if out.len() < repo.build_slots() && matches!(barrier(repo, false), Ok(None)) {
            out.resize(repo.build_slots(), bench);
        }
    }
    out
}

/// A session id short enough to read, long enough to tell apart.
pub fn short_session(id: &str) -> String {
    id.chars().take(8).collect()
}

fn minutes(since: u64) -> String {
    match now_unix().saturating_sub(since) {
        s if s < 90 => format!("{s} s"),
        s => format!("{} min", s / 60),
    }
}

/// Group running slot records by pid so an exclusive hold across many slots
/// appears as one job with its slot count and earliest start time.
pub(crate) fn collapse_running(busy: &[Job]) -> Vec<(Job, usize)> {
    let mut out: Vec<(Job, usize)> = Vec::new();
    for job in busy {
        if let Some((existing, slots)) = out.iter_mut().find(|(j, _)| {
            j.pid == job.pid && j.who == job.who && j.what == job.what && j.exclusive == job.exclusive
        }) {
            *slots += 1;
            existing.since = existing.since.min(job.since);
            existing.exclusive |= job.exclusive;
            if existing.max_hold.is_none() {
                existing.max_hold = job.max_hold;
                existing.lease = job.lease;
            }
        } else {
            out.push((job.clone(), 1));
        }
    }
    out
}

/// Shorten a command for wait lines so they stay readable.
fn short_cmd(what: &str, max: usize) -> String {
    let count = what.chars().count();
    if count <= max {
        what.to_string()
    } else {
        let cut: String = what.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

/// Remaining seconds for a running job: from history (`usual`), else bounded by
/// `max_hold` (`bounded == true`).
fn remaining_of(job: &Job, past: &[Past], now: u64, load: u32) -> (Option<u64>, bool) {
    let ran = now.saturating_sub(job.since);
    if let Some(u) = usual(past, job, load).map(|u| u.secs) {
        if u > ran {
            let rem = match job.max_hold {
                Some(h) => (u - ran).min(h.saturating_sub(ran)),
                None => u - ran,
            };
            return ((rem > 0).then_some(rem), false);
        }
    }
    if let Some(h) = job.max_hold {
        return (h.checked_sub(ran).filter(|&s| s > 0), true);
    }
    (None, false)
}

/// One concise summary of what is running in the slots, one entry per job.
fn summarize_running(busy: &[Job], count: usize, skip_pid: Option<u32>) -> String {
    let grouped = collapse_running(busy);
    let items: Vec<String> = grouped
        .into_iter()
        .filter(|(j, _)| skip_pid != Some(j.pid))
        .map(|(j, slots)| {
            let cmd = short_cmd(&j.what, 50);
            let hold = j.max_hold.map(|h| format!(", {} {}", j.hold_word(), span(h))).unwrap_or_default();
            if j.exclusive || slots > 1 {
                let held = if slots >= count { format!("{slots} slots") } else { format!("{slots}/{count} slots") };
                let kind = if j.exclusive { "exclusive, " } else { "" };
                format!("{} ({kind}{held}, {cmd}, {}{hold})", j.who, minutes(j.since))
            } else {
                format!("{} ({cmd}, {}{hold})", j.who, minutes(j.since))
            }
        })
        .collect();
    if items.is_empty() {
        "nothing".to_string()
    } else {
        items.join("; ")
    }
}

/// When each slot comes free, as far as can be told: seconds from now, or
/// `None` where nothing says, as for a build that has run past its usual
/// time or has neither history nor `--max-hold`. Such a slot is never taken
/// for a free one: that is how a queue said "starts in about 0 s" for a
/// minute on end.
///
/// Beside each, whether it is only an upper bound: a `--max-hold` or a
/// lease, which a build with no history of its own may end long before.
#[derive(Clone)]
struct Freeing(Vec<Option<u64>>, Vec<bool>);

impl Freeing {
    fn of(busy: &[Job], count: usize, past: &[Past], now: u64) -> Freeing {
        let load = load_of(busy);
        let (mut slots, mut bounds): (Vec<Option<u64>>, Vec<bool>) =
            busy.iter().map(|job| remaining_of(job, past, now, load)).unzip();
        slots.resize(count.max(slots.len()), Some(0));
        bounds.resize(slots.len(), false);
        Freeing(slots, bounds)
    }

    /// The slot that comes free first among those that can be told.
    fn first_known(&self) -> Option<usize> {
        (0..self.0.len()).filter(|&i| self.0[i].is_some()).min_by_key(|&i| self.0[i])
    }

    /// When a waiter starts: seconds, and whether that is only an upper
    /// bound (a slot with no estimate may come free sooner). `None` when
    /// nothing can be said.
    fn start(&self, exclusive: bool) -> Option<(u64, bool)> {
        let unknown = self.0.iter().any(Option::is_none);
        match exclusive {
            // Waits for every slot.
            true if unknown => None,
            true => {
                let last = (0..self.0.len()).max_by_key(|&i| self.0[i])?;
                self.0[last].map(|s| (s, s > 0 && self.1[last]))
            }
            false => {
                let i = self.first_known()?;
                self.0[i].map(|s| (s, s > 0 && (unknown || self.1[i])))
            }
        }
    }

    /// A waiter starting at `starts` and taking `takes` holds its slots;
    /// `bound` when either is only an upper bound.
    fn take(&mut self, exclusive: bool, starts: Option<u64>, takes: Option<u64>, bound: bool) {
        let until = match (starts, takes) {
            (Some(s), Some(t)) => Some(s.saturating_add(t)),
            _ => None,
        };
        match exclusive {
            true => {
                self.0.iter_mut().for_each(|f| *f = until);
                self.1.iter_mut().for_each(|b| *b = bound);
            }
            false => {
                if let Some(i) = self.first_known() {
                    self.0[i] = until;
                    self.1[i] = bound;
                }
            }
        }
    }
}

/// If the median has already passed, look only at successful runs that
/// lasted longer. Prefer this command, then the same class of work.
/// These weak estimates never authorize backfill or set a lease.
fn typical_left(past: &[Past], job: &Job, elapsed: u64) -> Option<u64> {
    for exact in [true, false] {
        let times: Vec<_> = past
            .iter()
            .rev()
            .filter(|p| p.code == 0 && p.seconds > elapsed && p.exclusive == job.exclusive)
            .filter(|p| !exact || same_command(p, job))
            .take(25)
            .map(|p| p.seconds - elapsed)
            .collect();
        if times.len() >= 3 {
            return median(times);
        }
    }
    None
}

/// Advance two timelines in the same dispatch order. One retains lease
/// limits, the other substitutes typical durations where available.
struct Forecast {
    limits: Freeing,
    typical: Freeing,
}

impl Forecast {
    fn new(busy: &[Job], count: usize, past: &[Past], now: u64) -> Self {
        let limits = Freeing::of(busy, count, past, now);
        let mut typical = limits.clone();
        for (i, job) in busy.iter().enumerate() {
            if limits.1[i] || limits.0[i].is_none() {
                let elapsed = now.saturating_sub(job.since);
                typical.0[i] = typical_left(past, job, elapsed).map(|t| t.min(limits.0[i].unwrap_or(u64::MAX)));
            }
        }
        Self { limits, typical }
    }

    fn next(&mut self, job: &Job, est: Option<Usual>, past: &[Past]) -> String {
        let start = self.limits.start(job.exclusive);
        let typical = self.typical.start(job.exclusive);
        let takes = est.map(|u| u.secs.min(job.max_hold.unwrap_or(u64::MAX)));
        let bound = start.is_some_and(|(_, b)| b) || takes.is_none();
        self.limits.take(job.exclusive, start.map(|s| s.0), takes.or(job.max_hold), bound);
        let rough = takes.or_else(|| typical_left(past, job, 0));
        self.typical.take(job.exclusive, typical.map(|s| s.0), rough, false);
        let guess = typical.map(|s| s.0).filter(|&s| s > 0);
        match start {
            Some((0, _)) => "waiting for admission".into(),
            Some((s, true)) if guess.is_some_and(|t| t < s) => format!(
                "starts in roughly {} (recent runs), {} by max-hold or lease, may change",
                span(guess.unwrap()),
                span(s)
            ),
            Some((s, true)) => format!("estimate {} by max-hold or lease, may change", span(s)),
            Some((s, false)) => format!("starts in about {}", span(s)),
            None => guess.map_or_else(|| "start unknown".into(), |s| format!("starts in roughly {} (recent runs)", span(s))),
        }
    }
}

/// Project the schedule once for both the terminal view and the CLI.
pub(crate) fn predictions(
    repo: &Repo, busy: &[Job], line: &[(String, Job)], past: &[Past], now: u64,
) -> Vec<(Option<Usual>, String)> {
    let count = repo.build_slots();
    let load = load_of(busy);
    let mut forecast = Forecast::new(busy, count, past, now);
    let eligible = backfill(repo, line, busy, count, past);
    let limited = !line.is_empty() && admission(line, busy, count, crate::procs::pressure(&mut None)) != Some(0);
    if let Some(i) = eligible {
        forecast.next(&line[i].1, usual(past, &line[i].1, load + 1), past);
    }
    line.iter()
        .enumerate()
        .map(|(place, (_, job))| {
            let est = usual(past, job, if job.exclusive { 1 } else { load });
            let when = if eligible == Some(place) {
                "eligible for backfill now".into()
            } else {
                let projected = forecast.next(job, est, past);
                if limited && place == 0 {
                    "waiting for heavy jobs to finish".into()
                } else {
                    projected
                }
            };
            (est, when)
        })
        .collect()
}

/// The last line of the queue view: when to come back, so that nobody looks
/// again before then. About `me`'s own build when it has one here, else
/// about a build started now.
pub fn outlook(repo: &Repo, me: Option<&str>) -> String {
    if let Some(note) = crate::admin::notice(repo) {
        return format!("{note}\n");
    }
    let (busy, line) = snapshot(repo);
    outlook_of(&busy, &line, &history(repo), repo.build_slots(), me, now_unix())
}

fn outlook_of(
    busy: &[Job], line: &[(String, Job)], past: &[Past], count: usize, me: Option<&str>, now: u64,
) -> String {
    if busy.is_empty() && line.is_empty() {
        return "Nothing to wait for: `xt build` starts at once and returns when its command is done.\n".into();
    }
    // Upkeep and warm-ups of the wire's slot are not what it waits for.
    let mine = |job: &Job| me.is_some_and(|me| job.who == me);
    let load = load_of(busy);
    let done = |n: u64, most: Option<u64>| match most.filter(|most| *most >= n + n / 2) {
        Some(most) => format!(
            "Yours should be done in about {}, most likely within {}: come back then.\n",
            span(n.max(1)),
            span(most)
        ),
        None => format!("Yours should be done in about {}: come back then.\n", span(n.max(1))),
    };
    if let Some(job) = busy.iter().find(|j| mine(j)) {
        let ran = now.saturating_sub(job.since);
        let est = usual(past, job, load);
        let left = est.map(|u| u.secs.saturating_sub(ran)).filter(|n| *n > 0);
        let most = est.and_then(|u| u.range).map(|(_, high)| high.saturating_sub(ran)).filter(|n| *n > 0);
        return match left.or_else(|| typical_left(past, job, ran)) {
            Some(n) => done(n, most),
            None => "No telling when yours will be done: its command returns by itself, so there is no need to look.\n".into(),
        };
    }
    let mut forecast = Forecast::new(busy, count, past, now);
    for (_, job) in line {
        let est = usual(past, job, if job.exclusive { 1 } else { load });
        let start = forecast.typical.start(job.exclusive).map(|s| s.0);
        let takes = est.map(|u| u.secs).or_else(|| typical_left(past, job, 0));
        if let (true, Some(start), Some(takes)) = (mine(job), start, takes) {
            let most = est.and_then(|u| u.range).map(|(_, high)| start.saturating_add(high));
            return done(start.saturating_add(takes), most);
        }
        forecast.next(job, est, past);
    }
    match forecast.typical.start(false).map(|s| s.0) {
        Some(0) if line.is_empty() => "A slot is free: a build started now runs at once.\n".into(),
        Some(n) => format!(
            "A build started now would run in about {}. Start it and it waits by itself, or come back then.\n",
            span(n.max(1))
        ),
        None => "A build started now waits its turn by itself: there is no need to look again.\n".into(),
    }
}

fn estimate_wait(busy: &[Job], line: &[(String, Job)], ticket_name: &str, count: usize, past: &[Past]) -> Option<String> {
    let mut forecast = Forecast::new(busy, count, past, now_unix());
    for (name, job) in line {
        let est = usual(past, job, if job.exclusive { 1 } else { load_of(busy) });
        let when = forecast.next(job, est, past);
        if name == ticket_name {
            return Some(format!("; {when}"));
        }
    }
    None
}

const DISPATCH_LOCK: &str = ".build-dispatch";

/// A handoff publishes slot notes before retiring its ticket. Read both
/// under the dispatch lock so the same build cannot appear twice. Release
/// the lock before reading history or looking up processes.
pub(crate) fn snapshot(repo: &Repo) -> (Vec<Job>, Vec<(String, Job)>) {
    let _turn = acquire_quiet(repo, DISPATCH_LOCK).ok();
    let busy = running(repo);
    let mut line = waiting(repo);
    // Older processes can still be running without the dispatch lock.
    // A partial reservation from an old exclusive is still a waiter.
    line.retain(|(_, j)| {
        let held = busy.iter().filter(|b| b.pid == j.pid).count();
        held < if j.exclusive { repo.build_slots() } else { 1 }
    });
    (busy, line)
}

/// Whether a timing (`--exclusive`) runs now: work that can wait should, or
/// it ends up in the measurement. One that only waits does not count: where
/// many agents time things, there is nearly always one in the line.
pub fn timing_under_way(repo: &Repo) -> bool {
    snapshot(repo).0.iter().any(|j| j.exclusive)
}

/// The build slots as people read them: what runs, and who waits in which
/// order. Empty when nothing runs and nobody waits.
///
/// Each line names the process, and says so when whatever started it has
/// ended: a slot is never left behind by a process that died, but a command
/// can outlive the shell or agent that asked for it and go on holding its
/// slot, and this is how that is told apart from a build somebody wants.
pub fn describe(repo: &Repo) -> String {
    let (busy, line) = snapshot(repo);
    if busy.is_empty() && line.is_empty() {
        return String::new();
    }
    let count = repo.build_slots();
    let procs = crate::procs::list();
    let details = |job: &Job| {
        let orphan = procs.iter().find(|p| p.pid == job.pid).is_some_and(|me| crate::procs::is_orphan(me, &procs));
        let session = job.session.as_ref().map(|s| format!(", session {}", short_session(s))).unwrap_or_default();
        let class = match job.class {
            Class::Short => ", short",
            Class::Heavy => ", heavy",
            Class::LowContention => ", low contention",
            _ => "",
        };
        let hold = job.max_hold.map(|h| format!(", {} {}", job.hold_word(), span(h))).unwrap_or_default();
        format!(
            "(pid {}, {}{class}{hold}{session}{})",
            job.pid,
            minutes(job.since),
            if orphan { ", started by a process that has ended" } else { "" }
        )
    };
    let past = history(repo);
    let now = now_unix();
    let load = load_of(&busy);
    // Time left for a running build, from how long the same build took before
    // or from its `--max-hold`. A guess from similar commands says so.
    let left = |job: &Job| -> String {
        let ran = now.saturating_sub(job.since);
        let est = usual(&past, job, load);
        let about = if est.is_some_and(|u| u.guess) { "roughly" } else { "about" };
        if let Some((usual, (_, high))) = est.and_then(|u| Some((u.span(), u.range?))) {
            return match (high > ran, job.max_hold) {
                (true, _) => format!("  [usually {usual}; most likely done within {}]", span(high - ran)),
                (false, Some(h)) => {
                    format!("  [over its usual {usual}; up to {} left on {}]", span(h.saturating_sub(ran)), job.hold_word())
                }
                (false, None) => format!("  [over its usual {usual}]"),
            };
        }
        match (est.map(|u| u.secs), job.max_hold) {
            (Some(u), _) if u > ran => format!("  [{about} {} left; usually {}]", span(u - ran), span(u)),
            (Some(u), Some(h)) => {
                format!("  [over its usual {}; up to {} left on {}]", span(u), span(h.saturating_sub(ran)), job.hold_word())
            }
            (Some(u), None) => format!("  [over its usual {}]", span(u)),
            (None, Some(h)) => format!("  [up to {} left on {}]", span(h.saturating_sub(ran)), job.hold_word()),
            (None, None) => String::new(),
        }
    };
    let mut out = format!("Build slots: {} of {count} in use, {} waiting.\n", busy.len(), line.len());
    for (job, slots) in collapse_running(&busy) {
        // A partially acquired exclusive belongs in the waiting line.
        if job.exclusive && slots < count {
            continue;
        }
        let label = if job.exclusive { "exclusive" } else { "running" };
        out.push_str(&format!("  {label:<9} {:<18} {}  {}{}\n", job.who, job.activity(slots), details(&job), left(&job)));
    }
    let estimates = predictions(repo, &busy, &line, &past, now);
    for (place, ((_, job), (est, when))) in line.iter().zip(estimates).enumerate() {
        let wants = if job.exclusive { format!("  [exclusive: waits for all {count} slots]") } else { String::new() };
        let guess = match est {
            Some(u) if u.guess => format!("  [{when}, takes roughly {}, going by similar commands]", u.span()),
            Some(u) if u.range.is_some() => format!("  [{when}, usually takes {}]", u.span()),
            Some(u) => format!("  [{when}, takes about {}]", u.span()),
            None => format!("  [{when}]"),
        };
        out.push_str(&format!("  waiting {} {:<18} {}  {}{wants}{guess}\n", place + 1, job.who, job.what, details(job)));
    }
    if let Some(line) = accuracy(&past, now) {
        out.push_str(&format!("{line}\n"));
    }
    out
}

/// Every slot holder participates, including warm-up and maintenance.
fn barrier(repo: &Repo, exclusive: bool) -> Result<Option<std::sync::Arc<File>>> {
    let dir = slots_dir(repo);
    fs::create_dir_all(&dir)?;
    let file = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(dir.join("barrier.lock"))?;
    match if exclusive { file.try_lock() } else { file.try_lock_shared() } {
        Ok(()) => Ok(Some(std::sync::Arc::new(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Require a completely idle build queue. Even a slot-count change
/// cannot admit new workers while a cold reset is running.
pub fn cold_reset(repo: &Repo) -> Result<std::sync::Arc<File>> {
    let guard = barrier(repo, true)?.context("builds or maintenance active. Retry when idle")?;
    if !waiting(repo).is_empty() || !running(repo).is_empty() {
        anyhow::bail!("build queue is not empty")
    }
    Ok(guard)
}

fn lock_slot(repo: &Repo, i: usize, job: &Job, guard: &std::sync::Arc<File>) -> Result<Option<Slot>> {
    let file = open(slots_dir(repo).join(format!("{i}.lock")))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    let note = slots_dir(repo).join(format!("{i}.json"));
    crate::repo::atomic_write(&note, serde_json::to_vec(job)?)?;
    Ok(Some(Slot { _lock: file, _barrier: guard.clone(), note, index: i }))
}

fn try_slot(repo: &Repo, i: usize, job: &Job) -> Result<Option<Slot>> {
    let Some(guard) = barrier(repo, false)? else { return Ok(None) };
    lock_slot(repo, i, job, &guard)
}

const WAIT_LINE_EVERY: Duration = Duration::from_secs(60);

/// Only the current head ticket needs a counter. A ticket's name
/// includes the creation time and PID, so stale counts need no cleanup.
fn filled(repo: &Repo, head: &str) -> usize {
    let file = slots_dir(repo).join("backfill");
    fs::read_to_string(file)
        .ok()
        .and_then(|text| {
            let (ticket, n) = text.split_once(' ')?;
            if ticket == head {
                n.parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

/// A single wave per head ticket. Even a stream of instant jobs cannot
/// postpone the benchmark indefinitely. Never infer a window from a lease.
fn backfill(repo: &Repo, line: &[(String, Job)], busy: &[Job], count: usize, past: &[Past]) -> Option<usize> {
    let (head, first) = line.first()?;
    if !first.exclusive || busy.is_empty() || busy.len() >= count || busy.iter().any(|j| j.exclusive) {
        return None;
    }
    let used = filled(repo, head);
    if used >= count.saturating_sub(1) {
        return None;
    }
    let now = now_unix();
    let window = busy
        .iter()
        .filter_map(|j| {
            let (secs, bound) = remaining_of(j, past, now, load_of(busy));
            if bound {
                None
            } else {
                secs
            }
        })
        .max();
    // Leave headroom for variance. For unknown/overdue blockers allow
    // only proven short commands or a short explicit runtime cap.
    let limit = window.map_or(10, |s| (s.saturating_mul(2) / 3).min(60));
    line.iter().position(|(_, j)| {
        !j.exclusive && j.class == Class::Short && j.max_hold.is_some_and(|h| h <= limit)
            || !j.exclusive
                && j.class == Class::Ordinary
                && j.max_hold.is_some()
                && !j.key.is_empty()
                && past
                    .iter()
                    .rev()
                    .filter(|p| p.key == j.key)
                    .take(5)
                    .map(|p| if p.code == 0 { p.seconds.max(1) } else { u64::MAX })
                    .max()
                    .is_some_and(|s| s <= limit)
    })
}

// Always allow the first compile. Leave room for a small job on larger
// machines and halve concurrency under CPU or memory pressure.
fn heavy_limit(count: usize, pressure: bool) -> usize {
    if pressure {
        (count / 2).max(1)
    } else if count >= 3 {
        count - 1
    } else {
        count
    }
}

fn constrained(class: Class) -> bool {
    matches!(class, Class::Heavy | Class::LowContention)
}

fn admission(line: &[(String, Job)], busy: &[Job], count: usize, pressure: bool) -> Option<usize> {
    let head = line.first()?.1.class;
    let running = busy.iter().filter(|j| constrained(j.class)).count();
    let limit = if head == Class::LowContention || busy.iter().any(|j| j.class == Class::LowContention) {
        1
    } else {
        heavy_limit(count, pressure)
    };
    if !constrained(head) || running < limit {
        return Some(0);
    }
    // Do not bypass a timing or start another compiler before the head.
    line.iter().take_while(|(_, j)| !j.exclusive).position(|(_, j)| !constrained(j.class))
}

fn dispatch(repo: &Repo, job: &Job, prefer: Option<usize>) -> Result<Vec<Slot>> {
    let count = repo.build_slots();
    let mut counters = None;
    crate::procs::pressure(&mut counters);
    let mut ticket = {
        let _turn = acquire_quiet(repo, DISPATCH_LOCK)?;
        if job.exclusive {
            let same = |j: &Job| j.exclusive && j.who == job.who && j.pid != job.pid;
            if running(repo).iter().any(same) || waiting(repo).iter().any(|(_, j)| same(j)) {
                bail!("`{}` already has an exclusive run in the build line (`xt build --queue` shows it). Start the next one when it has ended, or batch both commands in a script.", job.who);
            }
        }
        take_ticket(repo, job)?
    };
    let need = if job.exclusive { count } else { 1 };
    let mut last_told: Option<std::time::Instant> = None;
    // A long queue must not reparse thousands of history lines at every poll.
    let mut recent = None;
    let mut initial_eta = None;
    let mut idle_ms = 0u64;
    let mut last = std::time::Instant::now();
    loop {
        let pressure = crate::procs::pressure(&mut counters);
        let available = crate::procs::available_ram();
        let turn = acquire_quiet(repo, DISPATCH_LOCK)?;
        let line = waiting(repo);
        let Some(place) = line.iter().position(|(name, _)| *name == ticket.name) else {
            if !ticket.lock_path.exists() {
                ticket = take_ticket(repo, job)?;
            }
            drop(turn);
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        let busy = running(repo);
        let forecast = &line[0].1;
        let predicted_cpu = busy.iter().fold(forecast.cpu_ms, |sum, j| sum.saturating_add(j.cpu_ms));
        let capacity = std::thread::available_parallelism().map_or(u64::MAX, |n| n.get() as u64 * 900);
        let pressure = pressure
            || predicted_cpu > capacity
            || forecast.peak_bytes.saturating_add(2 << 30) > available
            || busy.iter().any(|j| j.io_bytes > 2 << 30) && forecast.io_bytes > 2 << 30;
        let due = last_told.is_none_or(|t| t.elapsed() >= WAIT_LINE_EVERY);
        let could_fill = !job.exclusive && place > 0 && line[0].1.exclusive && !busy.is_empty() && busy.len() < count;
        if could_fill && (recent.is_none() || due) {
            recent = Some(history(repo));
        }
        if place == 0 && !busy.is_empty() && !line.is_empty() && line.len() > 1 {
            idle_ms += last.elapsed().as_millis() as u64 * count.saturating_sub(busy.len()) as u64;
        }
        last = std::time::Instant::now();
        let ready = admission(&line, &busy, count, pressure) == Some(place)
            || (could_fill && backfill(repo, &line, &busy, count, recent.as_deref().unwrap_or_default()) == Some(place));
        let blocked = ready && constrained(job.class)
            && crate::budget::crowded(repo, &job.what, busy.iter().filter(|b| constrained(b.class)).count());
        if blocked && due {
            eprintln!("crosstalk: waiting for disk reservations to clear before another heavy build");
        }
        if ready && !blocked
        {
            if let Some(guard) = barrier(repo, job.exclusive)? {
                let mut started = job.clone();
                started.since = now_unix();
                let mut slots = Vec::new();
                let order = prefer.filter(|p| *p < count).into_iter().chain((0..count).filter(|i| Some(*i) != prefer));
                for i in order {
                    if let Some(slot) = lock_slot(repo, i, &started, &guard)? {
                        slots.push(slot);
                        if !job.exclusive {
                            break;
                        }
                    }
                }
                if slots.len() == need {
                    if could_fill {
                        let file = slots_dir(repo).join("backfill");
                        let head = &line[0].0;
                        let n = filled(repo, head) + 1;
                        crate::repo::atomic_write(file, format!("{head} {n}"))?;
                        eprintln!("crosstalk: backfill while {} waits for all slots", line[0].1.who);
                    }
                    let last = slots_dir(repo).join("last-exclusive");
                    if job.exclusive {
                        crate::repo::atomic_write(last, &ticket.name)?;
                    } else {
                        let _ = fs::remove_file(last);
                    }
                    let gate = slots_dir(repo).join("last-gate");
                    if job.what.starts_with("plug checks (") {
                        let _ = crate::repo::atomic_write(gate, "1");
                    } else if !job.exclusive {
                        let _ = fs::remove_file(gate);
                    }
                    drop(ticket);
                    drop(turn);
                    crate::metrics::emit(
                        repo,
                        "decision",
                        serde_json::json!({"key":job.key,"class":job.class,"backfill":could_fill,"pressure":pressure,"idle_slot_ms":idle_ms,"eta":initial_eta,"ahead":place,"wait":now_unix().saturating_sub(job.since)}),
                    );
                    return Ok(slots);
                }
            }
        }
        drop(turn);
        if due {
            if last_told.is_none() {
                let past = history(repo);
                let mut forecast = Forecast::new(&busy, count, &past, now_unix());
                for (_, prior) in &line[..place] {
                    forecast.next(prior, usual(&past, prior, load_of(&busy)), &past);
                }
                initial_eta = forecast.typical.start(job.exclusive).map(|p| p.0).filter(|s| *s > 0);
            }
            last_told = Some(std::time::Instant::now());
            let eta = if constrained(line[0].1.class) && admission(&line, &busy, count, pressure) != Some(0) {
                if line[0].1.class == Class::LowContention || busy.iter().any(|j| j.class == Class::LowContention) {
                    ", waiting for low contention".to_string()
                } else {
                    format!(
                        ", compile limit {}{}",
                        heavy_limit(count, pressure),
                        if pressure { " under CPU or RAM pressure" } else { " (space reserved for lighter work)" }
                    )
                }
            } else {
                estimate_wait(&busy, &line, &ticket.name, count, &history(repo)).unwrap_or_default()
            };
            let wants = if job.exclusive { "all build slots" } else { "a build slot" };
            eprintln!(
                "crosstalk: waiting for {wants}, {place} ahead of you in line{eta}. Running: {}. `xt build --queue` shows the line.",
                summarize_running(&busy, count, None)
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn worthwhile(cold: Option<u64>, warm: Option<u64>, wait: u64) -> bool {
    wait <= 15 && cold.zip(warm).is_some_and(|(c, w)| w.saturating_add(wait) < c)
}

/// Compare estimated finish times before joining the line. Never hold a
/// ticket, slot or dispatch lock while waiting for a locality preference.
pub fn compatible(repo: &Repo, job: &Job) -> Vec<usize> {
    let Some(key) = &job.affinity else { return vec![] };
    let past = history(repo);
    let mut matches = vec![];
    let mut new = vec![];
    let mut reused = vec![];
    for p in past.iter().rev().filter(|p| p.code == 0 && p.affinity.as_ref() == Some(key)) {
        if let Some(i) = p.slot.filter(|i| *i < repo.build_slots()) {
            if !matches.contains(&i) && crate::warm::folder(repo, i).join("target").is_dir() {
                matches.push(i);
            }
        }
        let sample = if p.reused { &mut reused } else { &mut new };
        if sample.len() < 5 {
            sample.push(p.seconds);
        }
    }
    let cold = median(new);
    let warm = median(reused);
    let busy = |i| {
        let f = open(slots_dir(repo).join(format!("{i}.lock"))).ok()?;
        if f.try_lock().is_ok() {
            return None;
        }
        read_job(&slots_dir(repo).join(format!("{i}.json")))
    };
    matches.sort_by_cached_key(|&i| busy(i).is_some());
    if job.exclusive || job.class == Class::Short || matches.is_empty() || matches.len() == repo.build_slots() {
        return matches;
    }
    let load = load_now(repo);
    let mut best = None;
    for &i in &matches {
        let Some(blocker) = busy(i) else { return matches };
        if blocker.exclusive {
            return matches;
        }
        if let (Some(left), false) = remaining_of(&blocker, &past, now_unix(), load) {
            if worthwhile(cold, warm, left) && best.is_none_or(|(t, _)| t > left) {
                best = Some((left, i));
            }
        }
    }
    if let Some((t, i)) = best.filter(|_| waiting(repo).is_empty()) {
        eprintln!(
            "crosstalk: waiting up to {t}s for slot {i}. Estimated completion in {} warm or {} cold",
            span(t + warm.unwrap()),
            span(cold.unwrap())
        );
        let start = std::time::Instant::now();
        while start.elapsed().as_secs() < t && busy(i).is_some() && waiting(repo).is_empty() {
            std::thread::sleep(Duration::from_millis(200));
        }
        matches.sort_by_cached_key(|&s| busy(s).is_some());
    }
    matches
}

pub fn acquire_build(
    repo: &Repo,
    job: &mut Job,
    prefer: Option<usize>,
    max_hold: Option<Duration>,
) -> Result<Vec<Slot>> {
    job.max_hold = max_hold.map(|d| d.as_secs());
    job.lease = job.max_hold.is_some() && leased();
    if job.class == Class::Heavy {
        let past = history(repo);
        let samples: Vec<_> = past.iter().rev().filter(|p| p.key == job.key && p.code == 0).take(5).collect();
        job.peak_bytes = samples.iter().map(|p| p.peak_bytes).max().unwrap_or(0);
        job.io_bytes = median(samples.iter().map(|p| p.io_bytes).collect()).unwrap_or(0);
        job.cpu_ms = median(samples.iter().map(|p| p.cpu_ms / p.seconds.max(1)).collect()).unwrap_or(0);
    }
    dispatch(repo, job, prefer)
}

pub fn acquire_slot(repo: &Repo, who: &str, what: &str) -> Result<Slot> {
    acquire_slot_with(repo, who, what, None, None)
}

pub fn acquire_slot_preferring(repo: &Repo, who: &str, what: &str, prefer: Option<usize>) -> Result<Slot> {
    acquire_slot_with(repo, who, what, prefer, None)
}

pub fn acquire_slot_with(repo: &Repo, who: &str, what: &str, prefer: Option<usize>, max_hold: Option<Duration>) -> Result<Slot> {
    let mut job = Job::new(who, what);
    job.max_hold = max_hold.map(|d| d.as_secs());
    job.lease = job.max_hold.is_some() && leased();
    dispatch(repo, &job, prefer)?.pop().context("missing build slot")
}

/// Wait for slot `index` in particular, as the warm-up does for each
/// slot's folder in turn. Not in the line: housekeeping that can wait.
pub fn acquire_index(repo: &Repo, index: usize, who: &str, what: &str) -> Result<Slot> {
    let job = Job::new(who, what);
    loop {
        // A sequence of warm-ups must not keep a waiting timing from
        // obtaining the last slot.
        if waiting(repo).is_empty() {
            if let Some(slot) = try_slot(repo, index, &job)? {
                return Ok(slot);
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Slot `index` if nobody holds it, without waiting or taking a place in
/// the line: for trimming a slot's folder in passing.
pub fn try_index(repo: &Repo, index: usize, who: &str, what: &str) -> Result<Option<Slot>> {
    try_slot(repo, index, &Job::new(who, what))
}

/// A named lock, for things only one agent may use at a time. Beside the
/// lock its holder leaves a note of who it is and what it is doing, for
/// whoever has to wait.
pub struct Named {
    _lock: File,
    note: Option<(PathBuf, Job)>,
}

impl Named {
    /// Say what the holder is doing now, as a plug does for each check.
    pub fn say(&self, what: &str) {
        if let Some((path, job)) = &self.note {
            let mut job = job.clone();
            job.what = what.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(90).collect();
            if let Ok(text) = serde_json::to_vec(&job) {
                let _ = crate::repo::atomic_write(path, &text);
            }
        }
    }
}

impl Drop for Named {
    fn drop(&mut self) {
        if let Some((path, _)) = &self.note {
            let _ = fs::remove_file(path);
        }
    }
}

fn safe_name(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

fn holder(job: &Job) -> String {
    format!("{} ({}, pid {}, {})", job.who, job.what, job.pid, minutes(job.since))
}

/// Take the lock `name`, waiting for it if somebody holds it. `who` and
/// `what` say whose it is while it is held.
pub fn acquire_named(repo: &Repo, name: &str, who: &str, what: &str) -> Result<Named> {
    let safe = safe_name(name);
    let file = open(repo.state.join("locks").join(format!("{safe}.lock")))?;
    let note = repo.state.join("locks").join(format!("{safe}.json"));
    if file.try_lock().is_err() {
        match read_job(&note) {
            Some(job) => eprintln!("crosstalk: lock `{name}` is held by {}; waiting", holder(&job)),
            None => eprintln!("crosstalk: lock `{name}` is held by another agent; waiting"),
        }
        file.lock().with_context(|| format!("waiting for lock `{name}`"))?;
    }
    let held = Named { _lock: file, note: Some((note, Job::new(who, what))) };
    held.say(what);
    Ok(held)
}

/// As [`acquire_named`], but silent: for short waits nobody needs telling about.
pub fn acquire_quiet(repo: &Repo, name: &str) -> Result<Named> {
    let file = open(repo.state.join("locks").join(format!("{name}.lock")))?;
    file.lock().with_context(|| format!("waiting for lock `{name}`"))?;
    Ok(Named { _lock: file, note: None })
}

/// A share of a quiet lock, for whoever only reads what its holder changes.
pub fn share_quiet(repo: &Repo, name: &str) -> Result<Named> {
    let file = open(repo.state.join("locks").join(format!("{name}.lock")))?;
    file.lock_shared().with_context(|| format!("waiting for lock `{name}`"))?;
    Ok(Named { _lock: file, note: None })
}

/// As [`acquire_quiet`], giving up after `limit`.
pub fn wait_quiet(repo: &Repo, name: &str, limit: Duration) -> Result<Option<Named>> {
    let began = std::time::Instant::now();
    loop {
        if let Some(held) = try_quiet(repo, name)? {
            return Ok(Some(held));
        }
        if began.elapsed() >= limit {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Non-blocking counterpart to acquire_quiet. Internal names retain dots and plus signs.
pub(crate) fn try_quiet(repo: &Repo, name: &str) -> Result<Option<Named>> {
    let file = open(repo.state.join("locks").join(format!("{name}.lock")))?;
    Ok(if file.try_lock().is_ok() { Some(Named { _lock: file, note: None }) } else { None })
}

/// The named lock if nobody holds it, without waiting.
pub fn try_named(repo: &Repo, name: &str) -> Result<Option<Named>> {
    let file = open(repo.state.join("locks").join(format!("{}.lock", safe_name(name))))?;
    Ok(if file.try_lock().is_ok() { Some(Named { _lock: file, note: None }) } else { None })
}

/// As [`try_named`], leaving a note of who holds it, as [`acquire_named`] does.
pub fn try_named_as(repo: &Repo, name: &str, who: &str, what: &str) -> Result<Option<Named>> {
    let safe = safe_name(name);
    let file = open(repo.state.join("locks").join(format!("{safe}.lock")))?;
    if file.try_lock().is_err() {
        return Ok(None);
    }
    let held = Named { _lock: file, note: Some((repo.state.join("locks").join(format!("{safe}.json")), Job::new(who, what))) };
    held.say(what);
    Ok(Some(held))
}

/// The named locks that are held and by whom, one line each. Locks whose
/// holder left no note are Crosstalk's own short ones and are not listed.
pub fn describe_locks(repo: &Repo) -> String {
    let mut names: Vec<String> = fs::read_dir(repo.state.join("locks"))
        .map(|dir| {
            dir.flatten()
                .filter_map(|e| e.file_name().to_string_lossy().strip_suffix(".json").map(String::from))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    let mut out = String::new();
    for name in names {
        let dir = repo.state.join("locks");
        let Ok(file) = fs::OpenOptions::new().write(true).open(dir.join(format!("{name}.lock"))) else { continue };
        // A lock that can be taken is held by nobody: its note is left over.
        if file.try_lock().is_ok() {
            continue;
        }
        if let Some(job) = read_job(&dir.join(format!("{name}.json"))) {
            let label = if name == "plug-queue" { "Plug running:".to_string() } else { format!("Lock `{name}`:") };
            out.push_str(&format!("{label} {}\n", holder(&job)));
        }
    }
    out
}

/// Stop a process and everything it started.
pub fn kill_tree(pid: u32) {
    if cfg!(windows) {
        let _ = crate::procs::command("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    } else {
        let _ = crate::procs::command("kill").args(["-9", &pid.to_string()]).status();
    }
}

/// Where `name` is on `PATH`, looked up the way a shell does. Windows looks
/// in its own system folder before `PATH` when a program is started, so that
/// `bash` there means the WSL launcher in `System32` even with Git's bash
/// first on `PATH`. Looking it up here first gives the program the user
/// would get by typing the name.
pub fn on_path(name: &str) -> Option<PathBuf> {
    if !cfg!(windows) || name.contains(['/', '\\']) {
        return None;
    }
    let has_ext = Path::new(name).extension().is_some();
    let exts: Vec<String> = match has_ext {
        true => vec![String::new()],
        false => std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(|e| e.to_string())
            .collect(),
    };
    for dir in std::env::split_paths(&std::env::var_os("PATH")?) {
        for ext in &exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// True for `bash.exe` in a Windows system folder or among the Windows app
/// links: both start WSL.
fn is_wsl_launcher(program: &Path) -> bool {
    let text = program.to_string_lossy().to_lowercase().replace('/', "\\");
    text.ends_with("\\bash.exe") && (text.contains("\\windows\\system32\\") || text.contains("\\microsoft\\windowsapps\\"))
}

/// The exit code of a command that was stopped for running past its limit,
/// as `timeout` gives it.
pub const STOPPED: i32 = 124;

/// A length of time as typed: `90`, `90s`, `10m` or `2h`.
pub fn parse_duration(text: &str) -> Result<Duration> {
    let text = text.trim();
    let (number, unit) = match text.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((at, _)) => text.split_at(at),
        None => (text, "s"),
    };
    let scale = match unit.trim() {
        "s" | "sec" => 1,
        "m" | "min" => 60,
        "h" => 3600,
        _ => bail!("`{text}` is not a length of time: write it as 90s, 10m or 2h"),
    };
    let number: u64 =
        number.parse().ok().filter(|n| *n > 0).with_context(|| format!("`{text}` is not a length of time"))?;
    Ok(Duration::from_secs(number.checked_mul(scale).context("duration too large")?))
}

/// Options for running a command through a build slot or named lock.
#[derive(Default, Clone, Copy)]
pub struct RunOptions<'a> {
    pub limit: Option<Duration>,
    pub cwd: Option<&'a Path>,
    /// Keep the caller's `CARGO_TARGET_DIR` (when it points inside this wire
    /// and the build runs in the wire itself).
    pub keep_target_dir: bool,
    /// Extra environment variables to pass to the command.
    pub extra_env: &'a [(&'a str, &'a str)],
}

/// Run a command line with the repository's cache folders, returning its exit
/// code. Falls back to the shell for scripts that are not programs. With a
/// `limit`, a command still running after that long is stopped with
/// everything it started, and [`STOPPED`] is returned.
pub fn run(repo: &Repo, command: &[String], limit: Option<Duration>) -> Result<i32> {
    run_with(repo, command, RunOptions { limit, ..RunOptions::default() })
}

/// As [`run`], in the folder `cwd` when one is given.
pub fn run_in(repo: &Repo, command: &[String], limit: Option<Duration>, cwd: Option<&Path>) -> Result<i32> {
    run_with(repo, command, RunOptions { limit, cwd, ..RunOptions::default() })
}

/// As [`run_in`], with control over `CARGO_TARGET_DIR` and extra environment
/// variables.
pub fn run_with(repo: &Repo, command: &[String], opts: RunOptions<'_>) -> Result<i32> {
    let (child, _temp) = start_command(repo, command, opts, false)?;
    wait_command(child, &command[0], opts.limit)
}

/// Read a command's stdout while enforcing the same timeout as a normal build.
pub fn run_piped(
    repo: &Repo, command: &[String], opts: RunOptions<'_>,
    read: impl FnOnce(std::process::ChildStdout) -> Result<()> + Send,
) -> Result<i32> {
    let (mut child, _temp) = start_command(repo, command, opts, true)?;
    let stdout = child.stdout.take().context("missing command output pipe")?;
    std::thread::scope(|scope| {
        let reader = scope.spawn(move || read(stdout));
        let code = wait_command(child, &command[0], opts.limit)?;
        reader.join().expect("reading build output")?;
        Ok(code)
    })
}

fn start_command(
    repo: &Repo,
    command: &[String],
    opts: RunOptions<'_>,
    pipe: bool,
) -> Result<(std::process::Child, crate::temporary::CommandTemp)> {
    let (program, args) = command.split_first().context("no command given")?;
    let (env, _temp) = crate::cache::prepare(repo)?;
    let found = on_path(program);
    // From PowerShell or cmd, `bash` is the WSL launcher, which sees another
    // file system. That is rarely what was meant, so it is said.
    if let Some(bash) = found.as_deref().filter(|p| is_wsl_launcher(p)) {
        eprintln!(
            "crosstalk: `{program}` here is the WSL launcher ({}): it runs in Linux, not in this folder's shell. \
             For Git's bash, give its full path or put Git's `bin` folder first on PATH.",
            bash.display()
        );
    }
    use std::io::IsTerminal;
    let apply_env = |c: &mut Command| {
        if WATCH_ERRORS.load(std::sync::atomic::Ordering::Relaxed) && !std::io::stderr().is_terminal() {
            c.stderr(std::process::Stdio::piped());
        }
        if pipe {
            c.stdout(std::process::Stdio::piped());
        }
        crate::cache::apply_with(c, &env, opts.keep_target_dir);
        if let Some(cwd) = opts.cwd { crate::cache::disposable(repo, c, cwd); }
        for (k, v) in opts.extra_env {
            c.env(k, v);
        }
    };
    let mut cmd = crate::procs::command(found.as_deref().unwrap_or(Path::new(program)));
    cmd.args(args);
    apply_env(&mut cmd);
    if let Some(dir) = opts.cwd {
        cmd.current_dir(dir);
    }
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => {
            let mut sh = shell(&command.join(" "));
            apply_env(&mut sh);
            if let Some(dir) = opts.cwd {
                sh.current_dir(dir);
            }
            sh.spawn().with_context(|| format!("could not run {program}"))?
        }
    };
    if WATCH_ERRORS.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("crosstalk: started {program} (pid {})", child.id());
    }
    Ok((child, _temp))
}

// A CLI build runs a single command. Preserve stderr byte for byte and
// leave terminals attached so interactive programs retain console behavior.
static WATCH_ERRORS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static DISK_FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn watch_errors() {
    WATCH_ERRORS.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn disk_full() -> bool {
    DISK_FULL.load(std::sync::atomic::Ordering::Relaxed)
}

fn wait_command(mut child: std::process::Child, program: &str, limit: Option<Duration>) -> Result<i32> {
    use std::io::{Read, Write};
    let Some(mut stream) = child.stderr.take() else { return wait_exit(child, program, limit) };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0; 8192];
        let mut tail = Vec::new();
        loop {
            let n = match stream.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) | Ok(0) => break,
                Ok(n) => n,
            };
            let _ = std::io::stderr().write_all(&buf[..n]);
            tail.extend_from_slice(&buf[..n]);
            if crate::housekeep::says_disk_full(&String::from_utf8_lossy(&tail)) {
                DISK_FULL.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            tail.drain(..tail.len().saturating_sub(64));
        }
        let _ = tx.send(());
    });
    let result = wait_exit(child, program, limit);
    // An escaped grandchild may have inherited the pipe.
    let _ = rx.recv_timeout(Duration::from_secs(2));
    result
}

fn wait_exit(mut child: std::process::Child, program: &str, limit: Option<Duration>) -> Result<i32> {
    let Some(limit) = limit else {
        return Ok(child.wait()?.code().unwrap_or(1));
    };
    let began = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(1));
        }
        if began.elapsed() > limit {
            kill_tree(child.id());
            let _ = child.wait();
            let why = if leased() { "its lease on the build slot" } else { "--max-hold" };
            eprintln!("crosstalk: stopped `{program}`: it ran longer than {} seconds ({why}).", limit.as_secs());
            return Ok(STOPPED);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A command that runs `line` through the platform shell, exactly as typed.
///
/// On Windows the line reaches `cmd` as written. Passed as an ordinary
/// argument, Rust would escape its quotes as `\"`, which `cmd` does not read,
/// so `python -c "..."` arrived broken. With `/S`, `cmd` removes only the
/// outer quotes added here, whatever the line itself starts with.
pub fn shell(line: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = crate::procs::command("cmd");
        c.raw_arg(format!("/S /C \"{line}\""));
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = crate::procs::command("sh");
        c.args(["-c", line]);
        c
    }
}

/// Skip optional global maintenance while an exclusive is waiting. Sharing
/// the same barrier as builds closes the race with a timing starting.
pub fn maintenance(repo: &Repo) -> Result<Option<std::sync::Arc<File>>> {
    if waiting(repo).iter().any(|(_, j)| j.exclusive) {
        return Ok(None);
    }
    barrier(repo, false)
}
pub fn background(repo: &Repo) -> Result<std::sync::Arc<File>> {
    let mut told = false;
    loop {
        if let Some(lock) = maintenance(repo)? {
            return Ok(lock);
        }
        if !told {
            eprintln!("crosstalk: deferring background work for an exclusive timing");
            told = true
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

pub fn explain(repo: &Repo) -> String {
    let (busy, line) = snapshot(repo);
    let count = repo.build_slots();
    let past = history(repo);
    let fill = backfill(repo, &line, &busy, count, &past);
    let mut out=format!("Admission: {} slots. Heavy limit {} ({} under pressure). A timing needs every slot. Short backfill uses one wave of at most {} jobs per timing.\n",count,heavy_limit(count,false),heavy_limit(count,true),count.saturating_sub(1));
    for (i, (_, job)) in line.iter().enumerate() {
        let why = if busy.iter().any(|j| j.exclusive) {
            "exclusive running, all slots isolated"
        } else if busy.len() >= count {
            "all slots occupied"
        } else if fill == Some(i) {
            "eligible for backfill"
        } else if job.exclusive {
            "draining ordinary work for all slots"
        } else if i > 0 && line[0].1.exclusive {
            if filled(repo, &line[0].0) >= count.saturating_sub(1) {
                "backfill budget spent"
            } else if job.class == Class::Ordinary && !past.iter().any(|p| p.key == job.key) {
                "no exact history, use --short TIME for an enforced limit"
            } else {
                "waiting for a suitable backfill window or earlier ticket"
            }
        } else if admission(&line, &busy, count, false) != Some(i) {
            "earlier ticket or heavy limit"
        } else {
            "ready subject to pressure and locks"
        };
        let mut times: Vec<u64> =
            past.iter().rev().filter(|p| p.key == job.key && p.code == 0).take(20).map(|p| p.seconds).collect();
        times.sort_unstable();
        let range = if times.len() >= 3 {
            format!(", recent p10-p90 {}-{}s (n={})", times[times.len() / 10], times[times.len() * 9 / 10], times.len())
        } else {
            ", limited history".into()
        };
        out.push_str(&format!("  {}: {why}{range}\n", job.who));
    }
    out
}

/// Replay a FIFO baseline against recorded durations without executing
/// commands. Model exclusive jobs as barriers across the whole machine.
pub fn replay(past: &[Past]) -> serde_json::Value {
    let mut jobs: Vec<_> = past.iter().filter(|p| p.slot.is_some() && p.waited.is_some()).collect();
    let arrival = |p: &Past| p.ended.saturating_sub(p.seconds).saturating_sub(p.waited.unwrap_or_default());
    jobs.sort_by_key(|p| arrival(p));
    let count = jobs.iter().filter_map(|p| p.slot).max().unwrap_or(0).saturating_add(1).clamp(1, 256);
    let mut slots = vec![0u64; count];
    let mut wait = 0;
    for j in &jobs {
        slots.sort_unstable();
        let start = arrival(j).max(slots[if j.exclusive { count - 1 } else { 0 }]);
        wait += start - arrival(j);
        slots[0] = start.saturating_add(j.seconds);
        if j.exclusive {
            let end = slots[0];
            slots.fill(end);
        }
    }
    serde_json::json!({"model":"FIFO, recorded durations, observed slot count, excludes unrecorded work","slots":count,"jobs":jobs.len(),"fifo_wait_seconds":wait,"actual_wait_seconds":jobs.iter().filter_map(|j|j.waited).sum::<u64>()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wsl_launcher_is_told_from_gits_bash() {
        assert!(is_wsl_launcher(Path::new("C:\\Windows\\System32\\bash.exe")));
        assert!(is_wsl_launcher(Path::new("C:/Users/me/AppData/Local/Microsoft/WindowsApps/bash.exe")));
        assert!(!is_wsl_launcher(Path::new("C:\\Program Files\\Git\\usr\\bin\\bash.exe")));
        assert!(!is_wsl_launcher(Path::new("C:\\Windows\\System32\\cmd.exe")));
    }

    #[test]
    fn wait_for_locality_only_when_it_saves_time() {
        assert!(worthwhile(Some(120), Some(25), 10));
        assert!(!worthwhile(Some(30), Some(25), 10));
        assert!(!worthwhile(Some(120), Some(25), 30));
        assert!(!worthwhile(Some(120), None, 1));
    }

    #[test]
    fn reserved_capacity_obeys_the_exclusive_barrier() {
        let mut build = Job::new("a", "cargo build");
        build.class = Class::Heavy;
        let light = Job::new("b", "echo");
        let mut timing = Job::new("c", "bench");
        timing.exclusive = true;
        let mut line = vec![("1".into(), build.clone()), ("2".into(), light)];
        let busy = vec![build.clone(), build];
        assert_eq!(admission(&line, &busy, 4, false), Some(0));
        assert_eq!(admission(&line, &busy, 4, true), Some(1));
        assert_eq!(admission(&line, &busy, 3, false), Some(1));
        line.insert(1, ("t".into(), timing));
        assert_eq!(admission(&line, &busy, 3, false), None);
        assert_eq!(admission(&line, &[], 1, true), Some(0));
        line[0].1.class = Class::LowContention;
        assert_eq!(admission(&line, &busy, 6, false), None);
        let low = line[0].1.clone();
        line[0].1.class = Class::Heavy;
        assert_eq!(admission(&line, &[low], 6, false), None);
    }

    #[test]
    fn lengths_of_time_are_read_as_typed() {
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_duration(" 2h ").unwrap(), Duration::from_secs(7200));
        assert!(parse_duration("soon").is_err());
        assert!(parse_duration("0").is_err());
        assert!(parse_duration("5 days").is_err());
    }

    #[test]
    fn a_build_that_says_nothing_is_given_a_lease_by_its_history() {
        let known = |secs| Some(Usual { secs, guess: false, range: None });
        // Three times its usual time and 10 minutes more, at least 30 minutes.
        assert_eq!(lease_secs(None, known(40 * 60)), Some(130 * 60));
        assert_eq!(lease_secs(None, known(15)), Some(30 * 60));
        // No history of its own, or only a guess from similar commands: the
        // repository's lease, 2 hours unless it says otherwise.
        assert_eq!(lease_secs(None, None), Some(2 * 3600));
        assert_eq!(lease_secs(None, Some(Usual { secs: 10, guess: true, range: None })), Some(2 * 3600));
        assert_eq!(lease_secs(Some(5400), None), Some(5400));
        // History outweighs the repository's lease: a build known to take
        // 2 hours is not stopped at 90 minutes.
        assert_eq!(lease_secs(Some(5400), known(7200)), Some(22_200));
        // Off.
        assert_eq!(lease_secs(Some(0), known(60)), None);
    }

    #[test]
    fn wait_lines_collapse_exclusive_holds_and_estimate_from_max_hold() {
        let now = now_unix();
        let make = |pid, who: &str, what: &str, exclusive, max_hold| Job {
            pid,
            who: who.into(),
            what: what.into(),
            since: now.saturating_sub(120),
            exclusive,
            session: None,
            max_hold,
            lease: false,
            affinity: None,
            reused: false,
            class: Class::Ordinary,
            hint: None,
            peak_bytes: 0,
            cpu_ms: 0,
            io_bytes: 0,
            key: String::new(),
        };
        let busy = vec![
            make(42, "bench-lane", "python bench.py --warm", true, Some(600)),
            make(42, "bench-lane", "python bench.py --warm", true, Some(600)),
            make(42, "bench-lane", "python bench.py --warm", true, Some(600)),
            make(42, "bench-lane", "python bench.py --warm", true, Some(600)),
        ];
        let trim = make(77, "xt", "trimming build data", false, None);
        let mut cleaning = vec![trim; 6];
        cleaning.push(make(77, "alpha", "plug checks", false, None));
        let grouped = collapse_running(&cleaning);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].0.activity(grouped[0].1), "trimming build data (6 slots)");
        let waiting = summarize_running(&cleaning, 7, None);
        assert!(waiting.contains("6/7 slots") && waiting.contains("plug checks") && !waiting.contains("exclusive"), "{waiting}");
        assert_eq!(waiting.matches("trimming build data").count(), 1);
        let summary = summarize_running(&busy, 4, None);
        assert_eq!(summary.matches("bench-lane").count(), 1, "exclusive hold collapses to one entry: {summary}");
        assert!(summary.contains("exclusive, 4 slots") && summary.contains("max-hold 10 min"), "{summary}");
        let waiter = make(99, "other", "cargo test", false, None);
        let line = vec![("001-99".to_string(), waiter)];
        let eta = estimate_wait(&busy, &line, "001-99", 4, &[]).expect("max-hold gives an upper-bound estimate");
        assert!(!eta.contains("starts within") && eta.contains("max-hold"), "{eta}");
    }

    #[test]
    fn an_overdue_benchmark_uses_longer_runs_before_falling_back_to_its_lease() {
        let mut bench = Job::new("a", "bench");
        bench.exclusive = true;
        bench.max_hold = Some(7200);
        bench.lease = true;
        bench.since -= 60;
        let past: Vec<_> = [90, 100, 110, 30, 30, 30].into_iter().map(|n| {
            Past { exclusive: true, ..ran("bench", n, Some(1)) }
        }).collect();
        let line = vec![("wait".into(), Job::new("b", "build"))];
        let eta = estimate_wait(&[bench.clone(), bench], &line, "wait", 2, &past).unwrap();
        assert!(eta.contains("roughly 40 s") || eta.contains("roughly 39 s"), "{eta}");
        assert!(eta.contains("lease"), "{eta}");
    }

    #[test]
    fn a_build_past_its_usual_time_is_never_taken_for_a_free_slot() {
        let now = now_unix();
        let job = |pid, since: u64| Job {
            pid,
            who: "w".into(),
            what: "cargo test".into(),
            since: now.saturating_sub(since),
            exclusive: false,
            session: None,
            max_hold: None,
            lease: false,
            affinity: None,
            reused: false,
            class: Class::Ordinary,
            hint: None,
            peak_bytes: 0,
            cpu_ms: 0,
            io_bytes: 0,
            key: String::new(),
        };
        // It usually takes 30 s and has run for 60: nothing says when it ends.
        let past = vec![Past { who: "w".into(), what: "cargo test".into(), seconds: 30, ended: now, ..Past::default() }];
        let busy = vec![job(1, 60)];
        let f = Freeing::of(&busy, 1, &past, now);
        assert_eq!(f.start(false), None, "unknown, not 0 s");
        assert_eq!(f.start(true), None);
        // With a second slot that frees in 10 s, a waiter starts within 10 s.
        let busy = vec![job(1, 60), job(2, 20)];
        let f = Freeing::of(&busy, 2, &past, now);
        assert_eq!(f.start(false), Some((10, true)));
        assert_eq!(f.start(true), None, "an exclusive waiter needs the unknown one too");
        // A build with no history under a 2-hour lease may end at any time
        // before it: a waiter starts within that, not in about that.
        let mut leased = job(3, 120);
        leased.what = "pwsh -NoProfile -File checks.ps1".into();
        leased.max_hold = Some(7200);
        leased.lease = true;
        let f = Freeing::of(&[leased], 1, &past, now);
        assert_eq!(f.start(true), Some((7080, true)));
        assert_eq!(f.start(false), Some((7080, true)));
        let mut after = Freeing::of(&[job(4, 0)], 1, &past, now);
        assert_eq!(after.start(false), Some((30, false)), "history is an estimate");
        after.take(false, Some(30), None, true);
        after.0[0] = Some(30 + 7200);
        assert_eq!(after.start(true), Some((7230, true)), "behind a waiter with no history, a bound too");
    }

    fn ran(command: &str, seconds: u64, load: Option<u32>) -> Past {
        let job = Job::new("w", command);
        Past { who: "w".into(), what: job.what, key: job.key, seconds, load, ended: now_unix(), ..Past::default() }
    }

    #[test]
    fn commands_that_start_alike_keep_histories_of_their_own() {
        let stem = "cargo test --profile fast --offline -p some-crate --lib --features one,two,three";
        let (quick, slow) = (format!("{stem} -- parse"), format!("{stem} -- --include-ignored"));
        assert_eq!(Job::new("w", &quick).what, Job::new("w", &slow).what, "the same once cut for reading");
        let past = vec![ran(&quick, 2, None), ran(&slow, 400, None), ran(&quick, 3, None), ran(&slow, 420, None)];
        assert_eq!(usual(&past, &Job::new("w", &quick), 1), Some(Usual { secs: 3, guess: false, range: None }));
        assert_eq!(usual(&past, &Job::new("x", &slow), 1), Some(Usual { secs: 420, guess: false, range: None }), "from any wire");
        // A line written before there were keys is matched by what was kept.
        let old = Past { who: "w".into(), what: "make all".into(), seconds: 50, ended: now_unix(), ..Past::default() };
        assert_eq!(usual(&[old], &Job::new("w", "make all"), 1).map(|u| u.secs), Some(50));
        // Nothing of the same command: a guess from the same program and
        // first two arguments, said to be one.
        let other = format!("{stem} -- unseen");
        let mut guessed = Job::new("w", &other);
        guessed.what = "cargo test --profile fast --release".into();
        assert_eq!(usual(&past, &guessed, 1).map(|u| u.guess), Some(true));
        assert_eq!(usual(&past, &Job::new("w", "python other.py"), 1), None);
        // Times that differ widely are given as a range, once there are
        // enough of them; ones that hardly differ stay one number.
        let runs = |times: &[u64]| -> Vec<Past> {
            times.iter().map(|s| Past { what: "cargo test".into(), seconds: *s, ..Past::default() }).collect()
        };
        let job = Job::new("w", "cargo test");
        let wide = usual(&runs(&[130, 420, 150, 300, 140, 390, 200]), &job, 1).unwrap();
        assert_eq!((wide.range, wide.span().as_str()), (Some((130, 390)), "2 to 7 min"));
        assert_eq!(usual(&runs(&[100, 101, 99, 100, 102, 100, 98]), &job, 1).unwrap().range, None);
        assert_eq!(usual(&runs(&[130, 420, 150]), &job, 1).unwrap().range, None, "too few to say");
        assert_eq!((span_between(20, 60), span_between(40, 180)), ("20 to 60 s".into(), "40 s to 3 min".into()));
        // Options do not make commands alike: two scripts run the same way
        // are two commands, and one never run has no guess.
        let script = vec![ran("pwsh -NoProfile -File quick.ps1", 6, None)];
        assert_eq!(usual(&script, &Job::new("w", "pwsh -NoProfile -File checks.ps1"), 1), None);
        assert_eq!(usual(&script, &Job::new("w", "pwsh -NoProfile -File quick.ps1 -Fast"), 1).map(|u| u.guess), Some(true));
    }

    #[test]
    fn the_slowdown_beside_other_builds_is_learned_once_there_is_enough() {
        // 40 runs alone at 100 s; with another build beside them, 120 s.
        let mut past: Vec<Past> = (0..40).map(|_| ran("cargo build", 100, Some(1))).collect();
        past.extend((0..49).map(|_| ran("cargo build", 120, Some(2))));
        assert_eq!(slowdown(&past), None, "49 runs with company are not enough");
        past.push(ran("cargo build", 120, Some(2)));
        let k = slowdown(&past).expect("50 are");
        assert!((k - 0.2).abs() < 1e-9, "{k}");
        // The last five ran with company: alone it would take 100 s.
        assert_eq!(usual(&past, &Job::new("w", "cargo build"), 1).map(|u| u.secs), Some(100));
        assert_eq!(usual(&past, &Job::new("w", "cargo build"), 3).map(|u| u.secs), Some(140));
        // Never more than half again per build.
        let wild: Vec<Past> = (0..10).map(|_| ran("x y", 10, Some(1))).chain((0..60).map(|_| ran("x y", 100, Some(2)))).collect();
        assert_eq!(slowdown(&wild), Some(0.5));
    }

    #[test]
    fn the_queue_says_how_close_its_estimates_came() {
        let now = now_unix();
        let with = |said, took| Past { said: Some(said), seconds: took, ended: now, ..Past::default() };
        assert_eq!(accuracy(&std::iter::repeat_n(with(10, 10), 4).collect::<Vec<_>>(), now), None, "too few to say");
        let mut past = vec![with(100, 110); 3];
        past.extend([with(100, 200), with(10, 15)]);
        let line = accuracy(&past, now).unwrap();
        assert!(line.contains("80% of 5"), "{line}");
    }

    #[cfg(windows)]
    #[test]
    fn a_program_is_found_on_path_before_the_system_folder() {
        // `cmd` is on PATH through System32 on every Windows machine.
        let found = on_path("cmd").expect("cmd is on PATH");
        assert!(found.to_string_lossy().to_lowercase().ends_with("cmd.exe"), "{}", found.display());
        assert!(on_path("no-such-program-anywhere").is_none());
        assert!(on_path("some\\path\\tool").is_none(), "a path is used as given");
    }
}
