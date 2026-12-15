//! Build slots and named locks. Both are operating-system file locks, so a
//! crashed process can never leave one held.
//!
//! Build slots are handed out in the order they were asked for. Each waiter
//! leaves a ticket, numbered by the time it arrived, and only the oldest
//! ticket may take a slot that comes free. A ticket is a locked file too, so
//! a waiter that dies drops out of the line by itself.
//!
//! An exclusive run waits in the same line. Once it is first, it takes each
//! slot as it comes free and keeps it, and starts when it holds them all.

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
#[derive(Serialize, Deserialize, Clone)]
pub struct Job {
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
}

impl Job {
    pub fn new(who: &str, what: &str) -> Job {
        let what: String = what.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(70).collect();
        let session = Some(crate::ident::Author::here(None, who).session).filter(|s| s != crate::ident::NOT_GIVEN);
        Job { pid: std::process::id(), who: who.to_string(), what, since: now_unix(), exclusive: false, session, max_hold: None }
    }
}

/// One finished build, kept so that the queue can say how long the next one
/// of the same kind will take.
#[derive(Serialize, Deserialize, Clone)]
pub struct Past {
    pub who: String,
    pub what: String,
    pub seconds: u64,
    pub code: i32,
    pub exclusive: bool,
    pub ended: u64,
}

fn history_file(repo: &Repo) -> PathBuf {
    repo.state.join("builds.jsonl")
}

/// Keep how long a build took. Never fails a build.
pub fn remember(repo: &Repo, job: &Job, seconds: u64, code: i32) {
    use std::io::Write;
    let past = Past {
        who: job.who.clone(),
        what: job.what.clone(),
        seconds,
        code,
        exclusive: job.exclusive,
        ended: now_unix(),
    };
    let file = history_file(repo);
    // Kept short: the newest runs are the ones that say anything.
    if fs::metadata(&file).is_ok_and(|m| m.len() > 512 << 10) {
        if let Ok(Some(_guard)) = try_named(repo, "builds-history") {
            if fs::metadata(&file).is_ok_and(|m| m.len() > 512 << 10) {
                if let Ok(text) = fs::read_to_string(&file) {
                    let lines: Vec<&str> = text.lines().collect();
                    let kept = lines[lines.len() / 2..].join("\n") + "\n";
                    let _ = crate::repo::atomic_write(&file, kept.as_bytes());
                }
            }
        }
    }
    let Ok(line) = serde_json::to_string(&past) else { return };
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&file) {
        let _ = writeln!(f, "{line}");
    }
}

fn history(repo: &Repo) -> Vec<Past> {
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
        124 if limited => format!("crosstalk: xt build: STOPPED at its --max-hold (exit 124) after {}", span(seconds)),
        code => format!("crosstalk: xt build: FAILED (exit {code}) after {}", span(seconds)),
    }
}

/// How long a build of `what` usually takes: the middle of its last five
/// runs that ended normally in the same wire, else anywhere.
fn usual(past: &[Past], who: &str, what: &str) -> Option<u64> {
    let middle = |runs: Vec<u64>| -> Option<u64> {
        let mut runs: Vec<u64> = runs.into_iter().rev().take(5).collect();
        runs.sort_unstable();
        runs.get(runs.len() / 2).copied()
    };
    let same = |p: &&Past| p.what == what && p.code == 0;
    middle(past.iter().filter(same).filter(|p| p.who == who).map(|p| p.seconds).collect())
        .or_else(|| middle(past.iter().filter(same).map(|p| p.seconds).collect()))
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
struct Ticket {
    name: String,
    _lock: File,
    lock_path: PathBuf,
    note: PathBuf,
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
    let dir = line_dir(repo);
    fs::create_dir_all(&dir)?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let name = format!("{nanos:024}-{}", job.pid);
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

/// Everyone waiting for a build slot, first in line first. Tickets whose
/// owner has died are cleared away on the way.
pub fn waiting(repo: &Repo) -> Vec<(String, Job)> {
    let mut names: Vec<String> = fs::read_dir(line_dir(repo))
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
        let lock_path = line_dir(repo).join(format!("{name}.lock"));
        let note = line_dir(repo).join(format!("{name}.json"));
        // A lock that can be taken belongs to nobody any more.
        let dead = match fs::OpenOptions::new().write(true).open(&lock_path) {
            Ok(file) => file.try_lock().is_ok(),
            Err(_) => continue,
        };
        if dead {
            let _ = fs::remove_file(&lock_path);
            let _ = fs::remove_file(&note);
        } else if let Some(job) = read_job(&note) {
            out.push((name, job));
        }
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
fn collapse_running(busy: &[Job]) -> Vec<(Job, usize)> {
    let mut out: Vec<(Job, usize)> = Vec::new();
    for job in busy {
        if let Some((existing, slots)) = out.iter_mut().find(|(j, _)| j.pid == job.pid) {
            *slots += 1;
            existing.since = existing.since.min(job.since);
            existing.exclusive |= job.exclusive;
            if existing.max_hold.is_none() {
                existing.max_hold = job.max_hold;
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
fn remaining_of(job: &Job, past: &[Past], now: u64) -> (Option<u64>, bool) {
    let ran = now.saturating_sub(job.since);
    if let Some(u) = usual(past, &job.who, &job.what) {
        if u > ran {
            let rem = match job.max_hold {
                Some(h) => (u - ran).min(h.saturating_sub(ran)),
                None => u - ran,
            };
            return (Some(rem), false);
        }
    }
    if let Some(h) = job.max_hold {
        return (Some(h.saturating_sub(ran)), true);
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
            let hold = j.max_hold.map(|h| format!(", max-hold {}", span(h))).unwrap_or_default();
            if j.exclusive || slots > 1 {
                let held = if slots >= count { format!("{slots} slots") } else { format!("{slots}/{count} slots") };
                format!("{} (exclusive, {held}, {cmd}, {}{hold})", j.who, minutes(j.since))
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
struct Freeing(Vec<Option<u64>>);

impl Freeing {
    fn of(busy: &[Job], count: usize, past: &[Past], now: u64) -> Freeing {
        let mut slots: Vec<Option<u64>> = busy.iter().map(|job| remaining_of(job, past, now).0).collect();
        slots.resize(count.max(slots.len()), Some(0));
        Freeing(slots)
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
            true => self.0.iter().flatten().max().map(|&s| (s, false)),
            false => self.first_known().and_then(|i| self.0[i]).map(|s| (s, unknown && s > 0)),
        }
    }

    /// A waiter starting at `starts` and taking `takes` holds its slots.
    fn take(&mut self, exclusive: bool, starts: Option<u64>, takes: Option<u64>) {
        let until = match (starts, takes) {
            (Some(s), Some(t)) => Some(s + t),
            _ => None,
        };
        match exclusive {
            true => self.0.iter_mut().for_each(|f| *f = until),
            false => {
                if let Some(i) = self.first_known() {
                    self.0[i] = until;
                }
            }
        }
    }
}

/// Estimated wait before `ticket_name` starts, as a short phrase, when history
/// or `--max-hold` lets us estimate it.
fn estimate_wait(busy: &[Job], line: &[(String, Job)], ticket_name: &str, count: usize, past: &[Past]) -> Option<String> {
    let now = now_unix();
    let mut bounded_only = busy.iter().any(|job| remaining_of(job, past, now).1);
    let mut freeing = Freeing::of(busy, count, past, now);
    for (name, job) in line {
        let starts = freeing.start(job.exclusive);
        if name == ticket_name {
            let (secs, at_most) = starts?;
            if secs == 0 {
                return None;
            }
            return Some(match bounded_only || at_most {
                true => format!("; starts within {}{}", span(secs), if bounded_only { " (max-hold)" } else { "" }),
                false => format!("; starts in about {}", span(secs)),
            });
        }
        let usual_time = usual(past, &job.who, &job.what);
        if usual_time.is_none() && job.max_hold.is_some() {
            bounded_only = true;
        }
        freeing.take(job.exclusive, starts.map(|(s, _)| s), usual_time.or(job.max_hold));
    }
    None
}

/// The build slots as people read them: what runs, and who waits in which
/// order. Empty when nothing runs and nobody waits.
///
/// Each line names the process, and says so when whatever started it has
/// ended: a slot is never left behind by a process that died, but a command
/// can outlive the shell or agent that asked for it and go on holding its
/// slot, and this is how that is told apart from a build somebody wants.
pub fn describe(repo: &Repo) -> String {
    let (busy, line) = (running(repo), waiting(repo));
    if busy.is_empty() && line.is_empty() {
        return String::new();
    }
    let count = repo.build_slots();
    let procs = crate::procs::list();
    let details = |job: &Job| {
        let orphan = procs.iter().find(|p| p.pid == job.pid).is_some_and(|me| crate::procs::is_orphan(me, &procs));
        let session = job.session.as_ref().map(|s| format!(", session {}", short_session(s))).unwrap_or_default();
        let hold = job.max_hold.map(|h| format!(", max-hold {}", span(h))).unwrap_or_default();
        format!(
            "(pid {}, {}{hold}{session}{})",
            job.pid,
            minutes(job.since),
            if orphan { ", started by a process that has ended" } else { "" }
        )
    };
    let held_by = |pid: u32| busy.iter().filter(|j| j.pid == pid).count();
    let past = history(repo);
    let now = now_unix();
    // Time left for a running build, from how long the same build took before
    // or from its `--max-hold`.
    let left = |job: &Job| -> String {
        let ran = now.saturating_sub(job.since);
        match (usual(&past, &job.who, &job.what), job.max_hold) {
            (Some(u), _) if u > ran => format!("  [about {} left; usually {}]", span(u - ran), span(u)),
            (Some(u), Some(h)) => format!("  [over its usual {}; up to {} left on max-hold]", span(u), span(h.saturating_sub(ran))),
            (Some(u), None) => format!("  [over its usual {}]", span(u)),
            (None, Some(h)) => format!("  [up to {} left on max-hold]", span(h.saturating_sub(ran))),
            (None, None) => String::new(),
        }
    };
    let mut out = format!("Build slots: {} of {count} in use, {} waiting.\n", busy.len(), line.len());
    let mut shown: Vec<u32> = Vec::new();
    // When each slot comes free, as far as can be told, for the waits below.
    let mut freeing = Freeing::of(&busy, count, &past, now);
    for job in &busy {
        if !job.exclusive {
            out.push_str(&format!("  running   {:<18} {}  {}{}\n", job.who, job.what, details(job), left(job)));
        } else if held_by(job.pid) == count && !shown.contains(&job.pid) {
            // One exclusive run, not one line for each slot it holds.
            shown.push(job.pid);
            out.push_str(&format!("  exclusive {:<18} {}  {}{}\n", job.who, job.what, details(job), left(job)));
        }
    }
    for (place, (_, job)) in line.iter().enumerate() {
        // An exclusive waiter takes slots as they come free and holds them
        // while it waits for the rest: how many, and for how long.
        let wants = match (job.exclusive, held_by(job.pid)) {
            (true, 0) => format!("  [exclusive: waits for all {count} slots]"),
            (true, n) => {
                let first = busy.iter().filter(|j| j.pid == job.pid).map(|j| j.since).min().unwrap_or(now);
                format!("  [exclusive: holds {n} of {count} slots, the first for {}]", minutes(first))
            }
            (false, _) => String::new(),
        };
        // Each waiter takes the slot that comes free first; an exclusive one
        // waits for the last. A slot nothing can be told about is unknown,
        // never free, and so is everything after it.
        let starts = freeing.start(job.exclusive);
        let takes = usual(&past, &job.who, &job.what);
        let when = match starts {
            Some((0, _)) => "starts as soon as it is its turn".to_string(),
            Some((secs, false)) => format!("starts in about {}", span(secs)),
            Some((secs, true)) => format!("starts within about {}", span(secs)),
            None => "start unknown: a build ahead has run past its usual time or has none".to_string(),
        };
        let guess = match takes {
            Some(t) => format!("  [{when}, takes about {}]", span(t)),
            None => format!("  [{when}]"),
        };
        freeing.take(job.exclusive, starts.map(|(s, _)| s), takes.or(job.max_hold));
        out.push_str(&format!("  waiting {} {:<18} {}  {}{wants}{guess}\n", place + 1, job.who, job.what, details(job)));
    }
    out
}

/// Slot `i` for `job`, if nobody holds it.
fn try_slot(repo: &Repo, i: usize, job: &Job) -> Result<Option<Slot>> {
    let file = open(slots_dir(repo).join(format!("{i}.lock")))?;
    if file.try_lock().is_err() {
        return Ok(None);
    }
    let note = slots_dir(repo).join(format!("{i}.json"));
    let mut started = job.clone();
    started.since = now_unix();
    let _ = crate::repo::atomic_write(&note, &serde_json::to_vec(&started)?);
    Ok(Some(Slot { _lock: file, note, index: i }))
}

/// Minimum interval between repeated wait lines while waiting for a slot.
const WAIT_LINE_EVERY: Duration = Duration::from_secs(60);

/// Wait for every build slot at once, in the order of asking, for a run that
/// needs the machine to itself: a timing, a benchmark. It waits its turn like
/// any build. Once it is first in line it keeps each slot that comes free,
/// and nobody behind it can take one, so it starts as soon as the builds
/// already running have ended.
///
/// A wire may have one exclusive run in the line at a time. A series of them
/// is then a series of turns, with everyone else's builds in between.
pub fn acquire_all(repo: &Repo, who: &str, what: &str, max_hold: Option<Duration>) -> Result<Vec<Slot>> {
    let count = repo.build_slots();
    let mut job = Job::new(who, what);
    job.exclusive = true;
    job.max_hold = max_hold.map(|d| d.as_secs());
    let also_mine = |j: &Job| j.exclusive && j.who == who && j.pid != job.pid;
    if running(repo).iter().any(also_mine) || waiting(repo).iter().any(|(_, j)| also_mine(j)) {
        bail!(
            "`{who}` already has an exclusive run in the build line (`xt build --queue` shows it). \
             Start the next one when it has ended, or run this one without --exclusive."
        );
    }
    let mut ticket = take_ticket(repo, &job)?;
    let mut held: Vec<Option<Slot>> = (0..count).map(|_| None).collect();
    let mut last_told: Option<std::time::Instant> = None;
    loop {
        let line = waiting(repo);
        let Some(place) = line.iter().position(|(name, _)| *name == ticket.name) else {
            if ticket.lock_path.exists() {
                // Transient error reading the line: keep our ticket and retry.
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            // The ticket vanished (someone cleared the folder): release held
            // slots before re-queuing at the back, to avoid deadlocking with
            // another exclusive waiter at the head of the line.
            held.iter_mut().for_each(|s| *s = None);
            ticket = take_ticket(repo, &job)?;
            continue;
        };
        if place == 0 {
            for (i, slot) in held.iter_mut().enumerate() {
                if slot.is_none() {
                    *slot = try_slot(repo, i, &job)?;
                }
            }
        }
        let have = held.iter().flatten().count();
        if have == count {
            return Ok(held.into_iter().flatten().collect());
        }
        if last_told.is_none_or(|t| t.elapsed() >= WAIT_LINE_EVERY) {
            last_told = Some(std::time::Instant::now());
            let busy = running(repo);
            let past = history(repo);
            let eta = estimate_wait(&busy, &line, &ticket.name, count, &past).unwrap_or_default();
            eprintln!(
                "crosstalk: waiting for all {count} build slot(s): {have} held, {place} ahead of you in line{eta}. Running: {}. `xt build --queue` shows the line.",
                summarize_running(&busy, count, Some(job.pid))
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Wait for a free build slot, in the order of asking. Heavy builds from
/// many agents queue here instead of all starting at once. `who` and `what`
/// say whose build it is, for everyone else to see.
pub fn acquire_slot(repo: &Repo, who: &str, what: &str) -> Result<Slot> {
    acquire_slot_with(repo, who, what, None, None)
}

/// As [`acquire_slot`], taking slot `prefer` when it is free: the one whose
/// warm build folder last held this wire's files.
pub fn acquire_slot_preferring(repo: &Repo, who: &str, what: &str, prefer: Option<usize>) -> Result<Slot> {
    acquire_slot_with(repo, who, what, prefer, None)
}

/// As [`acquire_slot_preferring`], recording `max_hold` on the slot note for
/// waiters and `xt build --queue`.
pub fn acquire_slot_with(
    repo: &Repo,
    who: &str,
    what: &str,
    prefer: Option<usize>,
    max_hold: Option<Duration>,
) -> Result<Slot> {
    let count = repo.build_slots();
    let mut job = Job::new(who, what);
    job.max_hold = max_hold.map(|d| d.as_secs());
    let order: Vec<usize> = prefer.filter(|p| *p < count).into_iter().chain((0..count).filter(|i| Some(*i) != prefer)).collect();
    let take = |job: &Job| -> Result<Option<Slot>> {
        for &i in &order {
            if let Some(slot) = try_slot(repo, i, job)? {
                return Ok(Some(slot));
            }
        }
        Ok(None)
    };
    // Nobody waiting: no need to queue behind an empty line.
    if waiting(repo).is_empty() {
        if let Some(slot) = take(&job)? {
            return Ok(slot);
        }
    }
    let mut ticket = take_ticket(repo, &job)?;
    let mut last_told: Option<std::time::Instant> = None;
    loop {
        let line = waiting(repo);
        let place = match line.iter().position(|(name, _)| *name == ticket.name) {
            Some(place) => place,
            None if ticket.lock_path.exists() => {
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
            // The ticket vanished (someone cleared the folder): take a new one.
            None => {
                ticket = take_ticket(repo, &job)?;
                continue;
            }
        };
        // Only the head of the line may take a slot, so nobody jumps ahead.
        if place == 0 {
            if let Some(slot) = take(&job)? {
                return Ok(slot);
            }
        }
        if last_told.is_none_or(|t| t.elapsed() >= WAIT_LINE_EVERY) {
            last_told = Some(std::time::Instant::now());
            let busy = running(repo);
            let past = history(repo);
            let eta = estimate_wait(&busy, &line, &ticket.name, count, &past).unwrap_or_default();
            eprintln!(
                "crosstalk: all {count} build slot(s) are busy; {place} ahead of you in line{eta}. Running: {}. `xt build --queue` shows the line.",
                summarize_running(&busy, count, None)
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Wait for slot `index` in particular, as the warm-up does for each
/// slot's folder in turn. Not in the line: housekeeping that can wait.
pub fn acquire_index(repo: &Repo, index: usize, who: &str, what: &str) -> Result<Slot> {
    let job = Job::new(who, what);
    loop {
        if let Some(slot) = try_slot(repo, index, &job)? {
            return Ok(slot);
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
    let number: u64 = number.parse().ok().filter(|n| *n > 0).with_context(|| format!("`{text}` is not a length of time"))?;
    Ok(Duration::from_secs(number * scale))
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
    let child = start_command(repo, command, opts, false)?;
    wait_command(child, &command[0], opts.limit)
}

/// Read a command's stdout while enforcing the same timeout as a normal build.
pub fn run_piped(
    repo: &Repo, command: &[String], opts: RunOptions<'_>,
    read: impl FnOnce(std::process::ChildStdout) -> Result<()> + Send,
) -> Result<i32> {
    let mut child = start_command(repo, command, opts, true)?;
    let stdout = child.stdout.take().context("missing command output pipe")?;
    std::thread::scope(|scope| {
        let reader = scope.spawn(move || read(stdout));
        let code = wait_command(child, &command[0], opts.limit)?;
        reader.join().expect("reading build output")?;
        Ok(code)
    })
}

fn start_command(repo: &Repo, command: &[String], opts: RunOptions<'_>, pipe: bool) -> Result<std::process::Child> {
    let (program, args) = command.split_first().context("no command given")?;
    let env = crate::cache::prepare(repo);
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
    let apply_env = |c: &mut Command| {
        if pipe {
            c.stdout(std::process::Stdio::piped());
        }
        crate::cache::apply_with(c, &env, opts.keep_target_dir);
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
    Ok(child)
}

fn wait_command(mut child: std::process::Child, program: &str, limit: Option<Duration>) -> Result<i32> {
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
            eprintln!("crosstalk: stopped `{program}`: it ran longer than {} seconds (--max-hold).", limit.as_secs());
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
        };
        let busy = vec![
            make(42, "bench-lane", "python bench.py --warm", true, Some(600)),
            make(42, "bench-lane", "python bench.py --warm", true, Some(600)),
            make(42, "bench-lane", "python bench.py --warm", true, Some(600)),
            make(42, "bench-lane", "python bench.py --warm", true, Some(600)),
        ];
        let summary = summarize_running(&busy, 4, None);
        assert_eq!(summary.matches("bench-lane").count(), 1, "exclusive hold collapses to one entry: {summary}");
        assert!(summary.contains("exclusive, 4 slots") && summary.contains("max-hold 10 min"), "{summary}");
        let waiter = make(99, "other", "cargo test", false, None);
        let line = vec![("001-99".to_string(), waiter)];
        let eta = estimate_wait(&busy, &line, "001-99", 4, &[]).expect("max-hold gives an upper-bound estimate");
        assert!(eta.contains("starts within") && eta.contains("max-hold"), "{eta}");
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
        };
        // It usually takes 30 s and has run for 60: nothing says when it ends.
        let past = vec![Past { who: "w".into(), what: "cargo test".into(), seconds: 30, code: 0, exclusive: false, ended: now }];
        let busy = vec![job(1, 60)];
        let f = Freeing::of(&busy, 1, &past, now);
        assert_eq!(f.start(false), None, "unknown, not 0 s");
        assert_eq!(f.start(true), None);
        // With a second slot that frees in 10 s, a waiter starts within 10 s.
        let busy = vec![job(1, 60), job(2, 20)];
        let f = Freeing::of(&busy, 2, &past, now);
        assert_eq!(f.start(false), Some((10, true)));
        assert_eq!(f.start(true), None, "an exclusive waiter needs the unknown one too");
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
