//! Operations an MCP call started in the background. Each runs as a process
//! of its own and keeps its state in the repository, so that any later
//! connection, or `xt job`, can read how it stands and what came of it.
//!
//! An agent's program can end a server together with everything below it, so
//! the job's process is started by one in between that ends at once: nothing
//! then finds it by its parents. A program that holds its servers in a Windows
//! job nothing may leave still ends it (`procs::held_by_host`). That is the
//! program's choice and is not worked around: the job is told as interrupted.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::ident::Given;
use crate::repo::{atomic_write, now_unix, Repo};
use crate::{mcp, plug, procs, slots, wire};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Job {
    pub id: String,
    pub tool: String,
    /// What to compare its time with: the tool, and what makes it slow or fast.
    kind: String,
    #[serde(default)]
    pub wire: Option<String>,
    /// What it was called with, until it has finished.
    #[serde(default)]
    args: Value,
    cwd: PathBuf,
    #[serde(default)]
    given: Given,
    /// The server that was asked.
    server: u32,
    /// Whether the server's host ends the job together with the server.
    #[serde(default)]
    pub held: bool,
    asked_unix: u64,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default)]
    finished_unix: Option<u64>,
    #[serde(default)]
    elapsed_ms: Option<u64>,
    /// Whether the tool's result is an error, once there is one. The result
    /// itself can be large and has a file of its own.
    #[serde(default)]
    failed: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum State {
    Running,
    Finished,
    /// Its process ended without leaving a result.
    Lost,
}

/// Most at a time for one server.
const AT_ONCE: usize = 8;
/// Finished jobs kept, and for how long.
const KEPT: usize = 200;
const KEPT_SECS: u64 = 7 * 86_400;
/// How long a process may take to start before it counts as lost.
const STARTING_SECS: u64 = 20;
/// The files of a job: its record, its result, what it says and its lock.
const FILES: [&str; 4] = ["json", "result", "log", "lock"];

fn dir(repo: &Repo) -> PathBuf {
    repo.state.join("jobs")
}

fn file(repo: &Repo, id: &str, kind: &str) -> PathBuf {
    dir(repo).join(format!("{id}.{kind}"))
}

fn number(id: &str) -> Option<u64> {
    id.strip_prefix('j').filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))?.parse().ok()
}

fn load(repo: &Repo, id: &str) -> Option<Job> {
    number(id)?;
    // A reader can meet the moment in which the file is replaced.
    for _ in 0..5 {
        match fs::read(file(repo, id, "json")) {
            Ok(bytes) => {
                if let Ok(job) = serde_json::from_slice(&bytes) {
                    return Some(job);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

fn save(repo: &Repo, job: &Job) -> Result<()> {
    atomic_write(file(repo, &job.id, "json"), serde_json::to_vec(job)?)
}

fn numbers(repo: &Repo) -> Vec<u64> {
    let mut all: Vec<u64> = fs::read_dir(dir(repo))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| number(e.file_name().to_str()?.strip_suffix(".json")?))
        .collect();
    all.sort_unstable();
    all
}

/// Every job on record, oldest first, with its state.
fn all(repo: &Repo) -> Vec<(Job, State)> {
    numbers(repo).into_iter().filter_map(|n| load(repo, &format!("j{n}"))).map(|j| standing(repo, j)).collect()
}

/// Whether the job's process still holds its lock, which the system lets go
/// of when the process ends, however it ends.
fn alive(repo: &Repo, id: &str) -> bool {
    match OpenOptions::new().read(true).write(true).open(file(repo, id, "lock")) {
        Ok(lock) => lock.try_lock().is_err(),
        Err(_) => false,
    }
}

fn standing(repo: &Repo, job: Job) -> (Job, State) {
    if job.failed.is_some() {
        return (job, State::Finished);
    }
    if alive(repo, &job.id) {
        return (job, State::Running);
    }
    // It may have started or finished between the two looks.
    let job = load(repo, &job.id).unwrap_or(job);
    let state = match (job.failed, job.pid) {
        (Some(_), _) => State::Finished,
        (None, None) if now_unix().saturating_sub(job.asked_unix) < STARTING_SECS => State::Running,
        _ if alive(repo, &job.id) => State::Running,
        _ => State::Lost,
    };
    (job, state)
}

/// The oldest finished jobs beyond what is kept. The newest stays, so that
/// an id is not given twice.
fn prune(jobs: &[(Job, State)], now: u64) -> Vec<String> {
    let done = jobs.iter().filter(|(_, s)| *s != State::Running).count();
    let mut surplus = done.saturating_sub(KEPT);
    let mut out = Vec::new();
    for (job, state) in &jobs[..jobs.len().saturating_sub(1)] {
        if *state == State::Running {
            continue;
        }
        let old = now.saturating_sub(job.finished_unix.unwrap_or(job.asked_unix)) > KEPT_SECS;
        if surplus > 0 || old {
            surplus = surplus.saturating_sub(1);
            out.push(job.id.clone());
        }
    }
    out
}

fn kind(tool: &str, args: &Value) -> String {
    let words = |key: &str| {
        let list = args[key].as_array().map(Vec::as_slice).unwrap_or_default();
        slots::key_of(&list.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
    };
    match tool {
        "wire_new" => ["light", "no_seed", "no_build_output"]
            .iter()
            .filter(|k| args[**k] == json!(true))
            .fold(tool.to_string(), |out, k| format!("{out} {k}")),
        "build" | "lock" => format!("{tool} {}", words("command")),
        "xt_cli" => format!("{tool} {}", words("args")),
        _ => tool.to_string(),
    }
}

/// Start `tool` as a process of its own.
pub fn start(repo: &Repo, tool: &str, args: &Value, cwd: &std::path::Path, given: &Given) -> Result<Job> {
    let jobs = all(repo);
    let me = std::process::id();
    if jobs.iter().filter(|(j, s)| *s == State::Running && j.server == me).count() >= AT_ONCE {
        bail!("eight jobs are already running for this connection");
    }
    for id in prune(&jobs, now_unix()) {
        for kind in FILES {
            let _ = fs::remove_file(file(repo, &id, kind));
        }
    }
    let place = wire::locate(repo, cwd)
        .and_then(|(root, _)| repo.records().into_iter().find(|r| r.path == root))
        .map(|r| r.name);
    let named = |key: &str| args[key].as_str().map(str::trim).filter(|w| !w.is_empty()).map(String::from);
    let signer = named("wire").or_else(|| place.clone()).unwrap_or_else(|| "main".into());
    let wire = named("wire").or_else(|| named("name").filter(|_| tool.starts_with("wire_"))).or(place);
    fs::create_dir_all(dir(repo))?;
    let mut next = numbers(repo).last().copied().unwrap_or(0) + 1;
    let id = loop {
        let id = format!("j{next}");
        match OpenOptions::new().write(true).create_new(true).open(file(repo, &id, "json")) {
            Ok(_) => break id,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => next += 1,
            Err(e) => return Err(e).context("could not record the job"),
        }
    };
    let job = Job {
        id,
        tool: tool.into(),
        kind: kind(tool, args),
        wire,
        args: args.clone(),
        cwd: cwd.to_path_buf(),
        given: given.settled(repo, &signer),
        server: me,
        held: mcp::held(),
        asked_unix: now_unix(),
        pid: None,
        finished_unix: None,
        elapsed_ms: None,
        failed: None,
    };
    save(repo, &job)?;
    let mut cmd = procs::command(std::env::current_exe()?);
    cmd.args(["job", &job.id, "--launch"]).current_dir(&repo.main);
    if let Err(e) = procs::spawn_detached(&mut cmd) {
        let _ = fs::remove_file(file(repo, &job.id, "json"));
        return Err(e).context("could not start the job's process");
    }
    Ok(job)
}

/// The process in between: start the job's own, and end.
pub fn launch(repo: &Repo, id: &str) -> Result<i32> {
    load(repo, id).with_context(|| format!("there is no job {id}"))?;
    let mut cmd = procs::command(std::env::current_exe()?);
    cmd.args(["job", id, "--run"]).current_dir(&repo.main);
    procs::spawn_detached(&mut cmd)?;
    Ok(0)
}

/// The job's own process: do the work and leave the result.
pub fn run(repo: &Repo, id: &str) -> Result<i32> {
    let mut job = load(repo, id).with_context(|| format!("there is no job {id}"))?;
    if job.pid.is_some() {
        bail!("job {id} has already run");
    }
    let lock = File::create(file(repo, id, "lock"))?;
    lock.lock()?;
    crate::say::to_file(&file(repo, id, "log"))?;
    crate::trace::progress_on();
    // What it starts must not outlive it, should it be stopped.
    let tie = procs::Tie::new();
    job.pid = Some(std::process::id());
    save(repo, &job)?;
    let began = Instant::now();
    let result = mcp::execute(&job.tool, &job.args, &job.cwd, &job.given);
    let failed = result["isError"] == json!(true);
    job.args = Value::Null;
    job.finished_unix = Some(now_unix());
    job.elapsed_ms = Some(began.elapsed().as_millis() as u64);
    job.failed = Some(failed);
    // The result first: a record that says finished has one.
    let kept = atomic_write(file(repo, id, "result"), serde_json::to_vec(&result)?).and_then(|()| save(repo, &job));
    crate::say::last(format_args!("{} after {} s", if failed { "failed" } else { "finished" }, began.elapsed().as_secs()));
    kept?;
    tie.finished();
    Ok(0)
}

/// How a job stands, waiting up to `wait` for it to finish.
pub fn poll(repo: &Repo, id: &str, wait: Duration) -> Result<(Job, State)> {
    let began = Instant::now();
    loop {
        let job = load(repo, id).with_context(|| {
            format!(
                "unknown or expired job {id}. List the jobs of this repository with `job` and no job_id, or `xt job`. If it \
                 was a write, check health and reconcile it before retrying"
            )
        })?;
        let (job, state) = standing(repo, job);
        let left = wait.saturating_sub(began.elapsed());
        if state != State::Running || left.is_zero() {
            return Ok((job, state));
        }
        std::thread::sleep(left.min(Duration::from_millis(if began.elapsed().as_secs() < 5 { 50 } else { 250 })));
    }
}

/// What a finished job's tool returned.
pub fn result(repo: &Repo, job: &Job) -> Result<Value> {
    let bytes = fs::read(file(repo, &job.id, "result"))
        .with_context(|| format!("the result of job {} is gone; check `status` and `health` for what it did", job.id))?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// The middle time of the last few jobs of the same kind that went well, in seconds.
fn usual(repo: &Repo, job: &Job) -> Option<u64> {
    let mut times: Vec<u64> = numbers(repo)
        .into_iter()
        .rev()
        .take(60)
        .filter_map(|n| load(repo, &format!("j{n}")))
        .filter(|j| j.kind == job.kind && j.failed == Some(false))
        .filter_map(|j| j.elapsed_ms)
        .take(9)
        .collect();
    times.sort_unstable();
    times.get(times.len() / 2).map(|ms| ms.div_ceil(1000))
}

/// What a job is doing, for a reply: in words, and as data.
pub fn describe(repo: &Repo, job: &Job, state: State) -> (String, Value) {
    let of = job.wire.as_ref().map(|w| format!(" of wire {w}")).unwrap_or_default();
    let log = file(repo, &job.id, "log");
    let said = crate::say::last_line(&log);
    let mut data = json!({ "job_id": job.id, "tool": job.tool, "wire": job.wire, "log": log });
    match state {
        State::Finished => {
            let failed = job.failed == Some(true);
            let took = job.elapsed_ms.unwrap_or(0) / 1000;
            data["state"] = json!(if failed { "failed" } else { "finished" });
            data["elapsed_s"] = json!(took);
            let how = if failed { "FAILED" } else { "finished" };
            (format!("{} {}{of}: {how} after {}", job.id, job.tool, slots::span(took)), data)
        }
        State::Lost => {
            data["state"] = json!("interrupted");
            data["stage"] = json!(said);
            data["recovery"] = json!(mcp::RECOVERY);
            let last = said.map(|s| format!(" It last said: {s}.")).unwrap_or_default();
            let why = match job.held {
                true => " The program that ran its MCP server ends jobs together with the server.",
                false => "",
            };
            (
                format!(
                    "{} {}{of}: INTERRUPTED. Its process ended without a result.{why}{last} Check `health`, `status` and the plug \
                     queue before you repeat it.",
                    job.id, job.tool
                ),
                data,
            )
        }
        State::Running => {
            let elapsed = now_unix().saturating_sub(job.asked_unix);
            let mut path = job.wire.as_ref().and_then(|w| repo.record(w)).map(|r| r.path);
            let mut stage = said;
            let mut usual = usual(repo, job);
            if let Some(name) = &job.wire {
                if job.tool == "wire_new" {
                    if let Some(m) = wire::making(repo).into_iter().find(|m| m.name == *name) {
                        path = Some(m.path);
                        stage = Some(m.stage).filter(|s| !s.is_empty()).or(stage);
                    }
                } else if job.tool == "plug" {
                    if let Some((i, row)) = plug::queue(repo).into_iter().enumerate().find(|(_, r)| r.wire == *name) {
                        if let Some(end) = row.expected_end.filter(|end| *end > now_unix()) {
                            usual = Some(elapsed + end - now_unix());
                        }
                        data["queue_position"] = json!(i + 1);
                        stage = Some(match i {
                            0 => row.stage,
                            n => format!("{} ({n} plug(s) ahead)", row.stage),
                        });
                    }
                }
            }
            let stage = stage.unwrap_or_else(|| "starting".into());
            data["state"] = json!("running");
            data["stage"] = json!(stage);
            data["elapsed_s"] = json!(elapsed);
            data["usual_s"] = json!(usual);
            data["path"] = json!(path);
            let usual = usual.map(|s| format!(", usually about {}", slots::span(s))).unwrap_or_default();
            let at = path.map(|p| format!(" Path: {}.", p.display())).unwrap_or_default();
            (format!("{} {}{of}: running, {stage}. {} so far{usual}.{at}", job.id, job.tool, slots::span(elapsed)), data)
        }
    }
}

/// The jobs that run, and the last ones that ended, newest first.
pub fn list(repo: &Repo) -> (String, Value) {
    let day_ago = now_unix().saturating_sub(86_400);
    let mut jobs = all(repo);
    jobs.reverse();
    let shown: Vec<(String, Value)> = jobs
        .iter()
        .filter(|(j, s)| *s == State::Running || j.finished_unix.unwrap_or(j.asked_unix) >= day_ago)
        .take(20)
        .map(|(j, s)| describe(repo, j, *s))
        .collect();
    let text = match shown.is_empty() {
        true => "No background jobs in the last day.".to_string(),
        false => shown.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join("\n"),
    };
    (text, json!({ "state": "ok", "jobs": shown.into_iter().map(|(_, d)| d).collect::<Vec<_>>() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, finished: Option<u64>) -> Job {
        Job {
            id: id.into(),
            tool: "plug".into(),
            kind: "plug".into(),
            wire: None,
            args: Value::Null,
            cwd: PathBuf::new(),
            given: Given::default(),
            server: 0,
            held: false,
            asked_unix: 1_000_000,
            pid: None,
            finished_unix: finished,
            elapsed_ms: None,
            failed: None,
        }
    }

    #[test]
    fn only_a_job_id_names_a_file() {
        assert_eq!(number("j12"), Some(12));
        for bad in ["", "j", "12", "j-1", "j1/../x", "..", "j1.json"] {
            assert_eq!(number(bad), None, "{bad}");
        }
    }

    #[test]
    fn old_and_surplus_jobs_go_but_never_a_running_one_or_the_newest() {
        let now = 1_000_000 + KEPT_SECS + 10;
        let jobs = vec![
            (job("j1", Some(1_000_000)), State::Finished),
            (job("j2", None), State::Running),
            (job("j3", Some(now)), State::Finished),
            (job("j4", Some(1_000_000)), State::Finished),
        ];
        assert_eq!(prune(&jobs, now), ["j1"]);
        let many: Vec<_> = (0..KEPT + 3).map(|n| (job(&format!("j{n}"), Some(now)), State::Finished)).collect();
        assert_eq!(prune(&many, now), ["j0", "j1", "j2"]);
        assert!(prune(&[], now).is_empty());
    }

    #[test]
    fn a_light_wire_is_not_timed_with_a_full_one() {
        assert_eq!(kind("wire_new", &json!({"name":"a"})), "wire_new");
        assert_eq!(kind("wire_new", &json!({"name":"b","light":true})), "wire_new light");
        assert_ne!(kind("build", &json!({"command":["cargo","test"]})), kind("build", &json!({"command":["cargo","check"]})));
    }
}
