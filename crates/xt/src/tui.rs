//! `xt --interactive`: the wires, tasks, notes, feedback, builds and landings
//! that the commands print for agents, as views a person can move through
//! with the keys or the mouse: a list on the left, what the selected line
//! holds on the right, and each one open in full with Enter.
//!
//! It only reads, on a thread of its own, so the screen never waits for Git.
//! A window like this stays open all day beside agents that build and time
//! things, so it reads as little as it can: the lists every 15 seconds, the
//! wires' own files every few minutes (`r` asks for all of it at once), less
//! while nobody touches it, and nothing at all during a timing.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{Frame, Terminal};

use crate::repo::{now_unix, Repo};

/// How often the views are read again by themselves.
const REFRESH: Duration = Duration::from_secs(15);
/// The same when no key or mouse has touched them for `UNWATCHED`.
const REFRESH_UNWATCHED: Duration = Duration::from_secs(120);
const UNWATCHED: Duration = Duration::from_secs(600);
/// How long a look at a wire's files stands, at least; see [`fresh_for`].
const FILES: Duration = Duration::from_secs(180);
/// How many programs reading may run side by side.
const READERS: usize = 3;

/// How long the wires' files need not be looked at again, when looking took
/// `cost`: at most a twentieth of the time goes to it.
fn fresh_for(cost: Duration, watched: bool) -> Duration {
    let least = FILES.max(cost * 20);
    if watched { least } else { least * 5 }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Status,
    Wires,
    Tasks,
    Notes,
    Feedback,
    Builds,
    Landings,
}

impl Tab {
    pub const ALL: [Tab; 7] = [Tab::Status, Tab::Wires, Tab::Tasks, Tab::Notes, Tab::Feedback, Tab::Builds, Tab::Landings];

    fn title(self) -> &'static str {
        match self {
            Tab::Status => "Status",
            Tab::Wires => "Wires",
            Tab::Tasks => "Tasks",
            Tab::Notes => "Notes",
            Tab::Feedback => "Feedback",
            Tab::Builds => "Builds",
            Tab::Landings => "Landings",
        }
    }

    fn index(self) -> usize {
        Tab::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }
}

/// Where the views open: which tab, the line to select there (a wire's
/// name, a task's or feedback entry's id, a note's topic), and whether to
/// show settled lines (finished tasks, resolved feedback) from the start.
pub struct Start {
    pub tab: Tab,
    pub select: Option<String>,
    pub all: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Tone {
    #[default]
    Plain,
    Good,
    Warn,
    Bad,
    Dim,
    Accent,
}

impl Tone {
    fn style(self) -> Style {
        match self {
            Tone::Plain => Style::new(),
            Tone::Good => Style::new().fg(Color::Green),
            Tone::Warn => Style::new().fg(Color::Yellow),
            Tone::Bad => Style::new().fg(Color::Red),
            Tone::Dim => Style::new().fg(Color::DarkGray),
            Tone::Accent => Style::new().fg(Color::Cyan),
        }
    }
}

/// One line of a list, and what it holds.
#[derive(Clone, Debug, Default)]
pub struct Item {
    /// What selects it from the command line: a name or an id.
    pub key: String,
    pub cells: Vec<(String, Tone)>,
    pub detail: String,
    /// Shown only when everything is (`a`): a finished task, resolved
    /// feedback.
    pub settled: bool,
}

/// One tab's list.
#[derive(Clone, Debug, Default)]
pub struct View {
    pub headers: Vec<&'static str>,
    pub widths: Vec<Constraint>,
    pub items: Vec<Item>,
    /// A line above the list.
    pub summary: String,
    /// What went wrong reading it, if anything did.
    pub error: Option<String>,
}

/// Everything the views show, read at one time.
#[derive(Clone, Debug, Default)]
pub struct Model {
    pub repo: String,
    pub loaded_unix: u64,
    /// Not read again until the timing that runs has ended.
    pub paused: bool,
    /// `xt status`, as it prints.
    pub status: String,
    /// One per tab, in the order of `Tab::ALL`; the status tab's is empty.
    pub views: Vec<View>,
}

impl Model {
    fn view(&self, tab: Tab) -> Option<&View> {
        self.views.get(tab.index())
    }
}

// ---------------------------------------------------------------- reading

fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then);
    match s {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

fn first_line(text: &str, most: usize) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    match line.chars().count() > most {
        true => format!("{}…", line.chars().take(most.saturating_sub(1)).collect::<String>().trim_end()),
        false => line.to_string(),
    }
}

fn cell(text: impl Into<String>, tone: Tone) -> (String, Tone) {
    (text.into(), tone)
}

fn failed_view(headers: Vec<&'static str>, widths: Vec<Constraint>, e: anyhow::Error) -> View {
    View { headers, widths, error: Some(format!("{e:#}")), ..View::default() }
}

/// Everything, read now, except for what `looks` still knows of the wires.
pub fn load(repo: &Repo, cwd: &Path, looks: &crate::status::Looks) -> Model {
    let now = now_unix();
    let report = crate::status::gather_again(repo, cwd, looks);
    let status = match &report {
        Ok(r) => crate::status::render(r, false),
        Err(e) => format!("Could not read the status: {e:#}"),
    };
    let wires = match report {
        Ok(r) => wires_view(repo, &r, now),
        Err(e) => failed_view(wire_headers(), wire_widths(), e),
    };
    Model {
        repo: crate::web::repo_name(&repo.main),
        loaded_unix: now,
        paused: false,
        status,
        views: vec![
            View::default(),
            wires,
            tasks_view(repo).unwrap_or_else(|e| failed_view(task_headers(), task_widths(), e)),
            notes_view(repo).unwrap_or_else(|e| failed_view(note_headers(), note_widths(), e)),
            feedback_view(repo, now),
            builds_view(repo, now),
            landings_view(repo, now),
        ],
    }
}

fn wire_headers() -> Vec<&'static str> {
    vec!["Wire", "State", "Commits", "Edits", "Age", "What it is for"]
}

fn wire_widths() -> Vec<Constraint> {
    vec![
        Constraint::Length(22),
        Constraint::Length(12),
        Constraint::Length(9),
        Constraint::Length(6),
        Constraint::Length(5),
        Constraint::Fill(1),
    ]
}

fn wires_view(repo: &Repo, report: &crate::status::Report, now: u64) -> View {
    let records = repo.records();
    let items: Vec<Item> = report
        .wires
        .iter()
        .map(|w| {
            let rec = records.iter().find(|r| r.name == w.name);
            let about = rec.map(|r| r.about()).unwrap_or_default();
            let state = if w.refused.is_some() {
                cell("refused", Tone::Bad)
            } else if w.ready.is_some() {
                cell("ready", Tone::Accent)
            } else if w.queued {
                cell("goes soon", Tone::Dim)
            } else if w.landed {
                cell("landed", Tone::Good)
            } else if w.in_use && !w.in_use_harmless {
                cell("in use", Tone::Warn)
            } else if w.removable {
                cell("removable", Tone::Dim)
            } else {
                cell("idle", Tone::Plain)
            };
            let commits = cell(
                format!("+{} -{}", w.ahead, w.behind),
                if w.behind > 50 { Tone::Warn } else { Tone::Plain },
            );
            let edits = cell(w.uncommitted.to_string(), if w.uncommitted > 0 { Tone::Accent } else { Tone::Dim });
            let mut d = format!("{}\n\n{about}\n\n", w.name);
            d.push_str(&format!("Folder: {}\nBranch: {}\n", w.path.display(), w.branch));
            if let Some(from) = &w.from {
                d.push_str(&format!("Started from: {from}\n"));
            }
            if let Some(r) = rec {
                d.push_str(&format!("Made: {} ({})\n", crate::repo::stamp(r.created_unix), ago(now, r.created_unix)));
                if let Some(a) = &r.author {
                    d.push_str(&format!("Made by: {}\n", a.line()));
                }
            }
            d.push_str(&format!(
                "Commits trunk lacks: {}\nCommits it lacks from trunk: {}\nUncommitted files: {}\n",
                w.ahead,
                w.behind,
                if w.unchecked { "not looked at".to_string() } else { w.uncommitted.to_string() }
            ));
            if let Some(by) = &w.in_use_by {
                d.push_str(&format!("In use by: {by}\n"));
            }
            for h in &w.holders {
                d.push_str(&format!(
                    "  - pid {} {}{}\n",
                    h.pid,
                    h.program,
                    h.command.as_ref().map(|c| format!(": {c}")).unwrap_or_default()
                ));
            }
            if let Some(r) = &w.ready {
                d.push_str(&format!(
                    "\nMarked ready {}{}: {}\n",
                    ago(now, r.at_unix),
                    if r.changed { ", and changed since" } else { "" },
                    r.note
                ));
            }
            if w.landed {
                d.push_str("\nIt has landed and holds nothing else.\n");
            }
            if let Some(why) = &w.refused {
                d.push_str(&format!("\nGit refuses to work in it: {why}\n"));
            }
            if !w.overlaps.is_empty() {
                d.push_str("\nChanges some of the same files as wires marked ready:\n");
                for (other, files) in &w.overlaps {
                    d.push_str(&format!("  - {other}: {}\n", files.join(", ")));
                }
            }
            if !w.seed_missing.is_empty() {
                d.push_str(&format!("\nNot seeded: {} (`xt wire seed {}`)\n", w.seed_missing.join(", "), w.name));
            }
            if let Some(bytes) = w.owns {
                d.push_str(&format!("\nOwns {} on the volume, as last measured.\n", crate::repo::human(bytes)));
            }
            Item {
                key: w.name.clone(),
                cells: vec![
                    cell(w.name.clone(), Tone::Plain),
                    state,
                    commits,
                    edits,
                    cell(format!("{} d", w.age_days), Tone::Dim),
                    cell(first_line(&about, 200), Tone::Plain),
                ],
                detail: d,
                settled: false,
            }
        })
        .collect();
    let summary = format!("{} wire(s). {}", items.len(), report.here);
    View { headers: wire_headers(), widths: wire_widths(), items, summary, error: None }
}

fn task_headers() -> Vec<&'static str> {
    vec!["Task", "Status", "Progress", "Owner", "Title"]
}

fn task_widths() -> Vec<Constraint> {
    vec![Constraint::Length(6), Constraint::Length(8), Constraint::Length(16), Constraint::Length(20), Constraint::Fill(1)]
}

fn progress_bar(percent: u8) -> String {
    let filled = (usize::from(percent.min(100)) + 5) / 10;
    format!("{}{} {:>3}%", "█".repeat(filled), "░".repeat(10 - filled), percent)
}

fn tasks_view(repo: &Repo) -> Result<View> {
    let mut list = crate::tasks::list(repo)?;
    crate::tasks::note_standing(repo, &mut list);
    let items: Vec<Item> = list
        .iter()
        .map(|t| {
            let tone = match t.status.as_str() {
                "doing" => Tone::Accent,
                "blocked" => Tone::Bad,
                "done" => Tone::Dim,
                "landed" => Tone::Good,
                _ => Tone::Plain,
            };
            Item {
                key: t.id.clone(),
                cells: vec![
                    cell(t.id.clone(), Tone::Dim),
                    cell(t.status.clone(), tone),
                    cell(progress_bar(t.progress), tone),
                    cell(if t.owner.is_empty() { "-".to_string() } else { t.owner.clone() }, Tone::Plain),
                    cell(
                        match &t.standing {
                            Some(s) => format!("{}  [{s}]", t.title),
                            None => t.title.clone(),
                        },
                        Tone::Plain,
                    ),
                ],
                detail: crate::tasks::render_one(t),
                settled: t.status == "done",
            }
        })
        .collect();
    let open = list.iter().filter(|t| t.is_open()).count();
    Ok(View {
        headers: task_headers(),
        widths: task_widths(),
        summary: format!("{} task(s), {open} open.", items.len()),
        items,
        error: None,
    })
}

fn note_headers() -> Vec<&'static str> {
    vec!["Topic", "Entries", "Updated", "Latest"]
}

fn note_widths() -> Vec<Constraint> {
    vec![Constraint::Length(28), Constraint::Length(8), Constraint::Length(11), Constraint::Fill(1)]
}

fn notes_view(repo: &Repo) -> Result<View> {
    let snap = crate::notes::snapshot(repo)?;
    let names: Vec<String> = snap.names().filter(|n| !n.starts_with("task-") && n.ends_with(".md")).map(String::from).collect();
    let mut notes: Vec<(String, usize, String, String)> = Vec::new();
    for name in names {
        let Some(text) = snap.read(&name)? else { continue };
        let heads: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("## ")).collect();
        // Entry headings are `## YYYY-MM-DD by <author>`.
        let updated = heads
            .iter()
            .filter_map(|h| h.get(..10))
            .filter(|d| d.as_bytes().get(4) == Some(&b'-') && d.as_bytes().get(7) == Some(&b'-'))
            .max()
            .unwrap_or("")
            .to_string();
        notes.push((name.trim_end_matches(".md").to_string(), heads.len(), updated, text));
    }
    notes.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let items: Vec<Item> = notes
        .into_iter()
        .map(|(topic, entries, updated, text)| {
            let latest = text.lines().rev().find(|l| !l.trim().is_empty() && !l.starts_with('#')).unwrap_or("");
            Item {
                key: topic.clone(),
                cells: vec![
                    cell(topic, Tone::Accent),
                    cell(entries.to_string(), Tone::Dim),
                    cell(updated, Tone::Dim),
                    cell(first_line(latest, 200), Tone::Plain),
                ],
                detail: text,
                settled: false,
            }
        })
        .collect();
    Ok(View {
        headers: note_headers(),
        widths: note_widths(),
        summary: format!("{} topic(s).", items.len()),
        items,
        error: None,
    })
}

fn feedback_view(repo: &Repo, now: u64) -> View {
    use crate::feedback::State;
    let list = crate::feedback::list(repo);
    let items: Vec<Item> = list
        .iter()
        .rev()
        .map(|e| {
            let latest = e.also.iter().map(|a| a.at_unix).chain([e.at_unix]).max().unwrap_or(e.at_unix);
            let kind_tone = match e.kind.as_str() {
                "bug" => Tone::Bad,
                "friction" => Tone::Warn,
                "good" => Tone::Good,
                _ => Tone::Accent,
            };
            let state = match e.state() {
                State::Open => cell("open", Tone::Warn),
                State::Read => cell("read", Tone::Plain),
                State::Resolved => cell(
                    match e.resolved.as_ref().map(|r| r.version.as_str()).unwrap_or("") {
                        "" => "resolved".to_string(),
                        v => format!("fixed {v}"),
                    },
                    Tone::Good,
                ),
            };
            Item {
                key: e.id.clone(),
                cells: vec![
                    cell(e.id.clone(), Tone::Dim),
                    cell(e.kind.clone(), kind_tone),
                    cell(first_line(&e.about, 30), Tone::Plain),
                    cell(if e.also.is_empty() { String::new() } else { format!("+{}", e.also.len()) }, Tone::Accent),
                    state,
                    cell(ago(now, latest), Tone::Dim),
                    cell(first_line(&e.text, 200), Tone::Plain),
                ],
                detail: crate::feedback::render_one(e),
                settled: e.state() == State::Resolved,
            }
        })
        .collect();
    let open = list.iter().filter(|e| e.state() != State::Resolved).count();
    View {
        headers: vec!["Id", "Kind", "About", "Also", "State", "When", "What"],
        widths: vec![
            Constraint::Length(5),
            Constraint::Length(9),
            Constraint::Length(24),
            Constraint::Length(4),
            Constraint::Length(13),
            Constraint::Length(10),
            Constraint::Fill(1),
        ],
        summary: format!("{} entr(ies), {open} not resolved.", list.len()),
        items,
        error: None,
    }
}

fn job_detail(job: &crate::slots::Job, word: &str, est: Option<u64>, now: u64) -> String {
    let mut d = format!("{}\n\n{word} in {} for {}.\n", job.what, job.who, crate::slots::span(now.saturating_sub(job.since)));
    d.push_str(&format!("Process: pid {}\n", job.pid));
    if let Some(s) = &job.session {
        d.push_str(&format!("Agent session: {s}\n"));
    }
    if job.exclusive {
        d.push_str(if word == "Waiting" {
            "Waiting for every build slot. Short jobs may run until the timing starts.\n"
        } else {
            "This timing holds every slot.\n"
        });
    }
    if let Some(h) = job.max_hold {
        d.push_str(&format!(
            "Stopped if still running after {} ({}).\n",
            crate::slots::span(h),
            if job.lease { "its lease" } else { "--max-hold" }
        ));
    }
    if let Some(e) = est {
        d.push_str(&format!("This command usually takes about {}.\n", crate::slots::span(e)));
    }
    d
}

fn builds_view(repo: &Repo, now: u64) -> View {
    let mut items = Vec::new();
    let (busy, line) = crate::slots::snapshot(repo);
    let past = crate::slots::history(repo);
    for (job, slots) in crate::slots::collapse_running(&busy) {
        let est = crate::slots::estimate_for(repo, &job);
        let left = est.map(|e| {
            let ran = now.saturating_sub(job.since);
            match e > ran {
                true => format!("about {} left", crate::slots::span(e - ran)),
                false => format!("over its usual {}", crate::slots::span(e)),
            }
        });
        items.push(Item {
            key: job.who.clone(),
            cells: vec![
                cell("running", Tone::Accent),
                cell(job.who.clone(), Tone::Plain),
                cell(job.activity(slots), Tone::Plain),
                cell(ago(now, job.since).replace(" ago", ""), Tone::Dim),
                cell(left.unwrap_or_default(), Tone::Dim),
            ],
            detail: job_detail(&job, "Running", est, now),
            settled: false,
        });
    }
    let estimates = crate::slots::predictions(repo, &busy, &line, &past, now);
    for ((_, job), (est, when)) in line.iter().zip(estimates) {
        let detail = job_detail(job, "Waiting", est.map(|e| e.secs), now);
        items.push(Item {
            key: job.who.clone(),
            cells: vec![
                cell("waiting", Tone::Warn),
                cell(job.who.clone(), Tone::Plain),
                cell(job.what.clone(), Tone::Plain),
                cell(ago(now, job.since).replace(" ago", ""), Tone::Dim),
                cell(when.trim_start_matches("starts ").to_owned(), Tone::Dim),
            ],
            detail: format!("{detail}This job {when}.\n"),
            settled: false,
        });
    }
    for p in past.iter().rev().take(300) {
        let (word, tone) = match p.code {
            0 => ("passed", Tone::Good),
            crate::slots::STOPPED => ("stopped", Tone::Bad),
            _ => ("failed", Tone::Bad),
        };
        let mut d = format!("{}\n\n{word} (exit {}) in {} after {}.\n", p.what, p.code, p.who, crate::slots::span(p.seconds));
        d.push_str(&format!("Ended: {} ({})\n", crate::repo::stamp(p.ended), ago(now, p.ended)));
        if let Some(w) = p.waited {
            d.push_str(&format!("Waited for a slot: {}\n", crate::slots::span(w)));
        }
        if let Some(s) = p.slot {
            d.push_str(&format!("Slot: {s}\n"));
        }
        if let Some(l) = p.load {
            d.push_str(&format!("Builds running when it started, itself included: {l}\n"));
        }
        if let Some(s) = p.said {
            d.push_str(&format!("The queue's estimate: {}\n", crate::slots::span(s)));
        }
        if p.exclusive {
            d.push_str("Exclusive: it held every slot.\n");
        }
        items.push(Item {
            key: p.who.clone(),
            cells: vec![
                cell(word, tone),
                cell(p.who.clone(), Tone::Plain),
                cell(p.what.clone(), Tone::Plain),
                cell(ago(now, p.ended), Tone::Dim),
                cell(crate::slots::span(p.seconds), Tone::Plain),
            ],
            detail: d,
            settled: false,
        });
    }
    let summary = format!(
        "Build slots: {} of {} in use, {} waiting. Below: the last {} finished build(s), newest first.",
        busy.len(),
        repo.build_slots(),
        line.len(),
        past.len().min(300)
    );
    View {
        headers: vec!["", "Wire", "Command", "When", "Time / ETA"],
        widths: vec![
            Constraint::Length(8),
            Constraint::Length(22),
            Constraint::Fill(1),
            Constraint::Length(11),
            Constraint::Length(16),
        ],
        items,
        summary,
        error: None,
    }
}

fn landings_view(repo: &Repo, now: u64) -> View {
    let records = crate::checks::records(repo);
    let mut items: Vec<Item> = records
        .iter()
        .rev()
        .map(|l| {
            let landed = l.state == "landed";
            let total: u64 = l.checks.iter().map(|c| c.seconds).sum();
            let failed = l.checks.iter().filter(|c| !c.passed).count();
            let mut d = format!("{}\n\n", if l.description.is_empty() { &l.wire } else { &l.description });
            d.push_str(&format!(
                "Wire {} {} at {} ({}), onto {}.\n",
                l.wire,
                if landed { "landed" } else { "failed its checks" },
                crate::repo::stamp(l.when_unix),
                ago(now, l.when_unix),
                &l.onto[..l.onto.len().min(10)]
            ));
            d.push_str(&format!("Commit: {}\n", l.commit));
            if let Some(a) = &l.author {
                d.push_str(&format!("Plugged by: {}\n", a.line()));
            }
            d.push_str(&format!("\n## Checks ({} in all)\n", crate::slots::span(total)));
            for c in &l.checks {
                d.push_str(&format!(
                    "- {} {} ({}){}{}\n",
                    if c.passed { "passed" } else { "FAILED" },
                    c.command,
                    crate::slots::span(c.seconds),
                    if c.runs > 1 { format!(", failed {} of {} runs", c.failures, c.runs) } else { String::new() },
                    if c.own { ", the wire's own" } else { "" }
                ));
            }
            if let Some(p) = l.phases {
                d.push_str(&format!(
                    "Queue {} ms, prep {} ms, slot wait {} ms, checks {} ms, landing {} ms\n",
                    p.queue_ms, p.preparation_ms, p.slot_wait_ms, p.checks_ms, p.landing_ms
                ));
            }
            for s in &l.skipped {
                d.push_str(&format!("- left out: {s}\n"));
            }
            if !l.uncovered.is_empty() {
                d.push_str(&format!("\nChanged files no check limited to paths covered: {}\n", l.uncovered.join(", ")));
            }
            if !l.build_output.is_empty() {
                d.push_str(&format!("\nBuild output: {}\n", l.build_output));
            }
            if landed {
                let evidence = crate::evidence::of(repo, &l.commit);
                if !evidence.is_empty() {
                    d.push_str("\n## Evidence\n");
                    for p in evidence {
                        d.push_str(&format!("- {}\n", p.display()));
                    }
                }
            }
            Item {
                key: l.wire.clone(),
                cells: vec![
                    cell(ago(now, l.when_unix), Tone::Dim),
                    if landed { cell("landed", Tone::Good) } else { cell("failed", Tone::Bad) },
                    cell(l.wire.clone(), Tone::Plain),
                    cell(
                        match failed {
                            0 => format!("{} in {}", l.checks.len(), crate::slots::span(total)),
                            n => format!("{n} of {} failed", l.checks.len()),
                        },
                        if failed > 0 { Tone::Bad } else { Tone::Plain },
                    ),
                    cell(first_line(&l.description, 200), Tone::Plain),
                ],
                detail: d,
                settled: false,
            }
        })
        .collect();
    let completed = items.len();
    let pending = crate::plug::queue(repo);
    for (i, row) in pending.iter().enumerate().rev() {
        items.insert(
            0,
            Item {
                key: row.wire.clone(),
                cells: vec![
                    cell(format!("#{}", i + 1), Tone::Accent),
                    cell("queued", Tone::Warn),
                    cell(row.wire.clone(), Tone::Plain),
                    cell(crate::slots::span(now.saturating_sub(row.since)), Tone::Dim),
                    cell(row.stage.clone(), Tone::Plain),
                ],
                detail: row.describe(i),
                settled: false,
            },
        );
    }
    View {
        headers: vec!["When", "", "Wire", "Checks", "What it was for"],
        widths: vec![
            Constraint::Length(10),
            Constraint::Length(7),
            Constraint::Length(22),
            Constraint::Length(16),
            Constraint::Fill(1),
        ],
        summary: format!("{} plug(s) in order, then the last {completed} completed.", pending.len()),
        items,
        error: None,
    }
}

// ---------------------------------------------------------------- the screen

/// What is on the screen and where, kept between frames for the mouse.
struct App {
    model: Model,
    tab: Tab,
    /// Per tab: the selected line among those shown, and the first shown.
    selected: [usize; 7],
    offsets: [usize; 7],
    /// The selected line open in full, scrolled this far.
    open: Option<u16>,
    preview_scroll: u16,
    status_scroll: u16,
    filter: String,
    typing: bool,
    all: bool,
    loading: bool,
    quit: bool,
    /// A line to select once the model holds it.
    pending: Option<String>,
    refresh: Option<mpsc::Sender<()>>,
    // Where things were drawn last.
    tab_hits: Vec<(u16, u16, Tab)>,
    list_area: Rect,
    text_area: Rect,
}

impl App {
    fn new(start: Start, refresh: Option<mpsc::Sender<()>>) -> App {
        App {
            model: Model::default(),
            tab: start.tab,
            selected: [0; 7],
            offsets: [0; 7],
            open: None,
            preview_scroll: 0,
            status_scroll: 0,
            filter: String::new(),
            typing: false,
            all: start.all,
            loading: true,
            quit: false,
            pending: start.select,
            refresh,
            tab_hits: Vec::new(),
            list_area: Rect::default(),
            text_area: Rect::default(),
        }
    }

    fn take(&mut self, model: Model) {
        // Keep the same line selected across a reload, by its key.
        let keep = self.current().map(|i| i.key.clone());
        self.model = model;
        self.loading = false;
        if let Some(key) = self.pending.take().or(keep) {
            let found = self.shown().iter().position(|i| self.item(*i).is_some_and(|it| it.key == key));
            match found {
                Some(at) => self.selected[self.tab.index()] = at,
                None if self.open.is_some() => self.open = None,
                None => {}
            }
        }
        let n = self.shown().len();
        let sel = &mut self.selected[self.tab.index()];
        *sel = (*sel).min(n.saturating_sub(1));
    }

    fn view(&self) -> Option<&View> {
        self.model.view(self.tab)
    }

    fn item(&self, index: usize) -> Option<&Item> {
        self.view().and_then(|v| v.items.get(index))
    }

    /// The indices of the lines shown: settled ones only with `a`, and
    /// only those the filter finds.
    fn shown(&self) -> Vec<usize> {
        let Some(view) = self.view() else { return Vec::new() };
        let needle = self.filter.to_lowercase();
        view.items
            .iter()
            .enumerate()
            .filter(|(_, i)| self.all || !i.settled)
            .filter(|(_, i)| {
                needle.is_empty()
                    || i.cells.iter().any(|(c, _)| c.to_lowercase().contains(&needle))
                    || i.detail.to_lowercase().contains(&needle)
            })
            .map(|(n, _)| n)
            .collect()
    }

    fn current(&self) -> Option<&Item> {
        let shown = self.shown();
        shown.get(self.selected[self.tab.index()]).and_then(|i| self.item(*i))
    }

    fn switch(&mut self, tab: Tab) {
        if tab != self.tab {
            self.tab = tab;
            self.open = None;
            self.preview_scroll = 0;
        }
    }

    fn step_tab(&mut self, by: isize) {
        let n = Tab::ALL.len() as isize;
        let at = (self.tab.index() as isize + by).rem_euclid(n) as usize;
        self.switch(Tab::ALL[at]);
    }

    fn move_by(&mut self, by: isize) {
        if self.tab == Tab::Status {
            self.status_scroll = (self.status_scroll as isize + by).max(0) as u16;
            return;
        }
        if let Some(scroll) = self.open.as_mut() {
            *scroll = (*scroll as isize + by).max(0) as u16;
            return;
        }
        let n = self.shown().len();
        if n == 0 {
            return;
        }
        let sel = &mut self.selected[self.tab.index()];
        *sel = (*sel as isize + by).clamp(0, n as isize - 1) as usize;
        self.preview_scroll = 0;
    }

    fn page(&self) -> isize {
        (self.list_area.height.saturating_sub(3)).max(1) as isize
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.typing {
            match key.code {
                KeyCode::Char(c) => self.filter.push(c),
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Esc => {
                    self.filter.clear();
                    self.typing = false;
                }
                KeyCode::Enter => self.typing = false,
                _ => {}
            }
            self.selected[self.tab.index()] = 0;
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc | KeyCode::Backspace => {
                if self.open.is_some() {
                    self.open = None;
                } else if !self.filter.is_empty() {
                    self.filter.clear();
                } else if key.code == KeyCode::Esc {
                    self.quit = true;
                }
            }
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => self.step_tab(1),
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => self.step_tab(-1),
            KeyCode::Char(c @ '1'..='7') => self.switch(Tab::ALL[c as usize - '1' as usize]),
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.move_by(self.page()),
            KeyCode::PageUp => self.move_by(-self.page()),
            KeyCode::Home | KeyCode::Char('g') => self.move_by(-100_000),
            KeyCode::End | KeyCode::Char('G') => self.move_by(100_000),
            KeyCode::Enter => {
                if self.tab != Tab::Status && self.current().is_some() {
                    self.open = Some(0);
                }
            }
            KeyCode::Char('/') => {
                self.typing = true;
                self.open = None;
            }
            KeyCode::Char('a') => {
                self.all = !self.all;
                self.selected[self.tab.index()] = 0;
            }
            KeyCode::Char('r') => self.reload(),
            _ => {}
        }
    }

    fn reload(&mut self) {
        if let Some(tx) = &self.refresh {
            self.loading = tx.send(()).is_ok();
        }
    }

    fn on_mouse(&mut self, m: MouseEvent) {
        let inside = |r: Rect| m.column >= r.x && m.column < r.x + r.width && m.row >= r.y && m.row < r.y + r.height;
        match m.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let by = if m.kind == MouseEventKind::ScrollDown { 3 } else { -3 };
                if self.open.is_none() && self.tab != Tab::Status && inside(self.text_area) {
                    self.preview_scroll = (self.preview_scroll as isize + by).max(0) as u16;
                } else {
                    self.move_by(by);
                }
            }
            MouseEventKind::Down(MouseButton::Right) => self.open = None,
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some((_, _, tab)) = self.tab_hits.iter().find(|(x, w, _)| m.row == 0 && m.column >= *x && m.column < x + w) {
                    self.switch(*tab);
                    return;
                }
                if self.open.is_some() || self.tab == Tab::Status || !inside(self.list_area) {
                    return;
                }
                // Below the list's top border and its header.
                let Some(line) = m.row.checked_sub(self.list_area.y + 2) else { return };
                let at = self.offsets[self.tab.index()] + line as usize;
                if at >= self.shown().len() {
                    return;
                }
                // A click on the selected line opens it.
                match self.selected[self.tab.index()] == at {
                    true => self.open = Some(0),
                    false => {
                        self.selected[self.tab.index()] = at;
                        self.preview_scroll = 0;
                    }
                }
            }
            _ => {}
        }
    }

    fn draw(&mut self, f: &mut Frame) {
        let [top, summary, body, help] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .areas(f.area());
        self.draw_tabs(f, top);
        let line = match self.view() {
            _ if self.model.loaded_unix == 0 => "Reading the repository...".to_string(),
            _ if self.tab == Tab::Status => format!("{}: as `xt status` says it.", self.model.repo),
            Some(v) => match (&v.error, self.filter.is_empty()) {
                (Some(e), _) => format!("Could not read this: {e}"),
                (None, true) => v.summary.clone(),
                (None, false) => format!("{}  Filter \"{}\": {} line(s).", v.summary, self.filter, self.shown().len()),
            },
            None => String::new(),
        };
        f.render_widget(Paragraph::new(Line::from(Span::styled(line, Tone::Dim.style()))), summary);
        self.list_area = Rect::default();
        self.text_area = Rect::default();
        if self.tab == Tab::Status {
            self.text_area = body;
            let text = match self.loading && self.model.status.is_empty() {
                true => "Reading...".to_string(),
                false => self.model.status.clone(),
            };
            let block = Block::default().borders(Borders::ALL).title(" Status ");
            f.render_widget(
                Paragraph::new(styled(&text)).block(block).wrap(Wrap { trim: false }).scroll((self.status_scroll, 0)),
                body,
            );
        } else if let (Some(scroll), Some(item)) = (self.open, self.current()) {
            let title = format!(" {} ", item.key);
            let text = styled(&item.detail);
            self.text_area = body;
            let block = Block::default().borders(Borders::ALL).title(title).title_bottom(" Esc: back ");
            f.render_widget(Paragraph::new(text).block(block).wrap(Wrap { trim: false }).scroll((scroll, 0)), body);
        } else if body.width >= 140 {
            // Beside the list when there is room for both; below that, the
            // list takes the width and Enter opens a line.
            let [list, preview] = Layout::horizontal([Constraint::Percentage(62), Constraint::Percentage(38)]).areas(body);
            self.draw_list(f, list);
            self.draw_preview(f, preview);
        } else {
            self.draw_list(f, body);
        }
        let keys = match (self.typing, self.open.is_some()) {
            (true, _) => format!("Filter: {}▏  Enter keeps it · Esc clears it", self.filter),
            (false, true) => "↑↓ PgUp PgDn scroll · Esc or right-click: back · q quit".to_string(),
            (false, false) => format!(
                "←→ 1-7 tabs · ↑↓ select · Enter or click: open · / filter · a {} · r reload{} · q quit",
                if self.all { "hide settled" } else { "show all" },
                if self.loading { " (reading...)" } else { "" }
            ),
        };
        f.render_widget(Paragraph::new(Line::from(Span::styled(keys, Style::new().fg(Color::Black).bg(Color::Gray)))), help);
    }

    fn draw_tabs(&mut self, f: &mut Frame, area: Rect) {
        let mut spans = vec![Span::styled(" xt ", Style::new().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD))];
        let mut x = area.x + 4;
        self.tab_hits.clear();
        for (n, tab) in Tab::ALL.iter().enumerate() {
            let count = match self.model.view(*tab) {
                Some(v) if *tab != Tab::Status => {
                    format!(" {}", v.items.iter().filter(|i| self.all || !i.settled).count())
                }
                _ => String::new(),
            };
            let label = format!(" {} {}{} ", n + 1, tab.title(), count);
            let width = label.chars().count() as u16;
            let style = match *tab == self.tab {
                true => Style::new().fg(Color::Black).bg(Color::White).add_modifier(Modifier::BOLD),
                false => Style::new(),
            };
            self.tab_hits.push((x, width, *tab));
            x += width;
            spans.push(Span::styled(label, style));
        }
        if self.model.loaded_unix > 0 {
            let paused = if self.model.paused { " · paused during a timing" } else { "" };
            let read = format!("  {} · read {}{paused}", self.model.repo, ago(now_unix(), self.model.loaded_unix));
            spans.push(Span::styled(read, Tone::Dim.style()));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn draw_list(&mut self, f: &mut Frame, area: Rect) {
        self.list_area = area;
        let shown = self.shown();
        let Some(view) = self.view() else {
            f.render_widget(Block::default().borders(Borders::ALL).title(" Reading... "), area);
            return;
        };
        let header = Row::new(view.headers.iter().map(|h| Cell::from(*h))).style(Style::new().add_modifier(Modifier::BOLD));
        let rows: Vec<Row> = shown
            .iter()
            .filter_map(|i| view.items.get(*i))
            .map(|item| Row::new(item.cells.iter().map(|(text, tone)| Cell::from(Span::styled(text.clone(), tone.style())))))
            .collect();
        let empty = rows.is_empty();
        let title = match (self.loading && view.items.is_empty(), empty) {
            (true, _) => " Reading... ".to_string(),
            (false, true) if !self.filter.is_empty() => " Nothing matches the filter ".to_string(),
            (false, true) => " Nothing here ".to_string(),
            (false, false) => format!(" {} of {} ", self.selected[self.tab.index()] + 1, shown.len()),
        };
        let table = Table::new(rows, view.widths.clone())
            .header(header)
            .block(Block::default().borders(Borders::ALL).title(title))
            .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
            .column_spacing(1);
        let mut state = TableState::default().with_offset(self.offsets[self.tab.index()]);
        if !empty {
            state.select(Some(self.selected[self.tab.index()]));
        }
        f.render_stateful_widget(table, area, &mut state);
        self.offsets[self.tab.index()] = state.offset();
    }

    fn draw_preview(&mut self, f: &mut Frame, area: Rect) {
        self.text_area = area;
        let block = Block::default().borders(Borders::ALL).title(" Enter: open in full ");
        let text = self.current().map(|i| styled(&i.detail)).unwrap_or_default();
        f.render_widget(Paragraph::new(text).block(block).wrap(Wrap { trim: false }).scroll((self.preview_scroll, 0)), area);
    }
}

/// Plain text with its headings, lists and verdicts picked out.
fn styled(text: &str) -> Text<'static> {
    let lines: Vec<Line> = text
        .lines()
        .enumerate()
        .map(|(n, l)| {
            let owned = l.to_string();
            let trimmed = l.trim_start();
            let style = if n == 0 || l.starts_with("# ") || l.starts_with("## ") {
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else if trimmed.contains("FAILED") || trimmed.contains("STOPPED") || trimmed.starts_with("Git refuses") {
                Tone::Bad.style()
            } else if trimmed.starts_with("- passed") {
                Tone::Good.style()
            } else {
                Style::new()
            };
            Line::from(Span::styled(owned, style))
        })
        .collect();
    Text::from(lines)
}

// ---------------------------------------------------------------- running

/// Puts the terminal back as it was, however the views end.
struct Screen {
    #[cfg(windows)]
    stderr: Option<(std::fs::File, windows_sys::Win32::Foundation::HANDLE)>,
}

impl Screen {
    fn enter() -> Result<Screen> {
        enable_raw_mode()?;
        let mut out = std::io::stdout();
        if let Err(e) = execute!(out, EnterAlternateScreen, EnableMouseCapture) {
            let _ = disable_raw_mode();
            return Err(e.into());
        }
        Ok(Screen {
            #[cfg(windows)]
            stderr: quiet_stderr(),
        })
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some((_, old)) = self.stderr.take() {
            unsafe { windows_sys::Win32::System::Console::SetStdHandle(windows_sys::Win32::System::Console::STD_ERROR_HANDLE, old) };
        }
        let _ = execute!(std::io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

/// What reading prints to stderr would land on the views: send it nowhere
/// while they are up.
#[cfg(windows)]
fn quiet_stderr() -> Option<(std::fs::File, windows_sys::Win32::Foundation::HANDLE)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::{GetStdHandle, SetStdHandle, STD_ERROR_HANDLE};
    let nul = std::fs::OpenOptions::new().write(true).open("NUL").ok()?;
    let old = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    let ok = unsafe { SetStdHandle(STD_ERROR_HANDLE, nul.as_raw_handle() as _) } != 0;
    ok.then_some((nul, old))
}

/// Reads the views on a thread of its own: at once, every `REFRESH`, and
/// whenever asked. `touched` is when a key or the mouse last moved something.
fn reader(cwd: PathBuf, touched: Arc<AtomicU64>) -> (mpsc::Sender<()>, mpsc::Receiver<Model>) {
    let (ask, asked) = mpsc::channel::<()>();
    let (send, models) = mpsc::channel::<Model>();
    let read = move || {
        // Without this, every wire's `git status` runs at the same moment.
        let pool = rayon::ThreadPoolBuilder::new().num_threads(READERS).stack_size(32 << 20).build().ok();
        let mut looks = crate::status::Looks::default();
        let mut last = Model::default();
        let mut wanted = true;
        loop {
            let watched = now_unix().saturating_sub(touched.load(Ordering::Relaxed)) < UNWATCHED.as_secs();
            let model = match Repo::open(&cwd) {
                Ok(repo) if !wanted && crate::slots::timing_under_way(&repo) => Model { paused: true, ..last.clone() },
                Ok(repo) => {
                    let began = Instant::now();
                    let all = looks.fresh_for.is_zero();
                    let model = match &pool {
                        Some(pool) => pool.install(|| load(&repo, &cwd, &looks)),
                        None => load(&repo, &cwd, &looks),
                    };
                    // Judged by the reads that looked at every wire.
                    let cost = if all { began.elapsed() } else { looks.cost };
                    (looks.cost, looks.fresh_for) = (cost, fresh_for(cost, watched));
                    model
                }
                Err(e) => Model { status: format!("Could not open the repository: {e:#}"), ..Model::default() },
            };
            last = model.clone();
            if send.send(model).is_err() {
                return;
            }
            wanted = match asked.recv_timeout(if watched { REFRESH } else { REFRESH_UNWATCHED }) {
                Ok(()) => true,
                Err(mpsc::RecvTimeoutError::Timeout) => false,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            while asked.try_recv().is_ok() {}
            if wanted {
                looks.fresh_for = Duration::ZERO;
            }
        }
    };
    let _ = std::thread::Builder::new().name("xt-views".into()).stack_size(32 << 20).spawn(read);
    (ask, models)
}

/// Whether the views can be shown here, and why not.
pub fn usable() -> Result<()> {
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        bail!(
            "`--interactive` shows views in a terminal, and this is not one (its input or output is a pipe or a \
             file). Run it in a terminal window; without `--interactive`, commands print plain text for agents \
             and scripts"
        );
    }
    Ok(())
}

pub fn run(cwd: &Path, start: Start) -> Result<i32> {
    usable()?;
    // Fail here, before the screen changes, if this is no repository.
    Repo::open(cwd)?;
    let touched = Arc::new(AtomicU64::new(now_unix()));
    let (ask, models) = reader(cwd.to_path_buf(), touched.clone());
    let screen = Screen::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    let mut app = App::new(start, Some(ask));
    let outcome = event_loop(&mut terminal, &mut app, &models, &touched);
    drop(screen);
    outcome.map(|_| 0)
}

fn event_loop<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    models: &mpsc::Receiver<Model>,
    touched: &AtomicU64,
) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    let mut dirty = true;
    let mut drawn = Instant::now();
    while !app.quit {
        while let Ok(model) = models.try_recv() {
            app.take(model);
            dirty = true;
        }
        // Once a second at least, for "read 2 min ago".
        if dirty || drawn.elapsed() >= Duration::from_secs(1) {
            terminal.draw(|f| app.draw(f))?;
            drawn = Instant::now();
            dirty = false;
        }
        if event::poll(Duration::from_millis(150))? {
            // Back at a window left alone: it shows what is minutes old.
            let left = now_unix().saturating_sub(touched.swap(now_unix(), Ordering::Relaxed));
            if left >= UNWATCHED.as_secs() {
                app.reload();
            }
            match event::read()? {
                Event::Key(k) if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('l') => {
                    terminal.clear()?;
                }
                Event::Key(k) => app.on_key(k),
                Event::Mouse(m) => app.on_mouse(m),
                _ => {}
            }
            dirty = true;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_window_spends_little_on_the_wires_files() {
        let secs = Duration::from_secs;
        assert_eq!(fresh_for(secs(0), true), FILES);
        assert_eq!(fresh_for(secs(6), true), FILES);
        assert_eq!(fresh_for(secs(30), true), secs(600), "a twentieth of the time at most");
        assert_eq!(fresh_for(secs(30), false), secs(3000), "less with nobody there");
    }

    #[test]
    fn waiting_timings_do_not_claim_to_hold_slots() {
        let mut job = crate::slots::Job::new("benchmark", "measure");
        job.exclusive = true;
        let detail = job_detail(&job, "Waiting", None, job.since);
        assert!(!detail.contains("holds every slot"), "{detail}");
    }
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyEventState;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent { code, modifiers: KeyModifiers::NONE, kind: KeyEventKind::Press, state: KeyEventState::NONE }
    }

    fn click(column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column, row, modifiers: KeyModifiers::NONE }
    }

    fn item(key: &str, cells: &[&str], detail: &str, settled: bool) -> Item {
        Item {
            key: key.into(),
            cells: cells.iter().map(|c| (c.to_string(), Tone::Plain)).collect(),
            detail: detail.into(),
            settled,
        }
    }

    fn model() -> Model {
        let mut views = vec![View::default(); 7];
        views[Tab::Tasks.index()] = View {
            headers: vec!["Task", "Status", "Title"],
            widths: vec![Constraint::Length(6), Constraint::Length(8), Constraint::Fill(1)],
            items: vec![
                item("t1", &["t1", "doing", "Port the parser"], "t1  Port the parser\n  - started by alpha", false),
                item("t2", &["t2", "done", "Write the guide"], "t2  Write the guide", true),
                item("t3", &["t3", "todo", "Measure the cache"], "t3  Measure the cache\n  - nobody yet", false),
            ],
            summary: "3 task(s), 2 open.".into(),
            error: None,
        };
        views[Tab::Feedback.index()] = View {
            headers: vec!["Id", "What"],
            widths: vec![Constraint::Length(5), Constraint::Fill(1)],
            items: vec![item("f9", &["f9", "Slow wires"], "f9 · friction\nWires take a minute.", false)],
            summary: "1 entr(ies).".into(),
            error: None,
        };
        Model { repo: "demo".into(), loaded_unix: now_unix(), paused: false, status: "Storage: SHARED.\nWires: 2".into(), views }
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn app(tab: Tab) -> App {
        let mut app = App::new(Start { tab, select: None, all: false }, None);
        app.take(model());
        app
    }

    #[test]
    fn a_tab_lists_its_lines_and_previews_the_selected_one() {
        let mut app = app(Tab::Tasks);
        let shown = screen(&mut app, 150, 20);
        assert!(shown.contains("3 Tasks 2"), "settled lines are not counted:\n{shown}");
        assert!(shown.contains("Port the parser") && shown.contains("Measure the cache"), "{shown}");
        assert!(!shown.contains("Write the guide"), "a finished task waits for `a`:\n{shown}");
        assert!(shown.contains("started by alpha"), "the preview holds the selected line:\n{shown}");
        app.on_key(key(KeyCode::Char('a')));
        assert!(screen(&mut app, 150, 20).contains("Write the guide"));
    }

    #[test]
    fn keys_move_open_filter_and_switch_tabs() {
        let mut app = app(Tab::Tasks);
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.current().map(|i| i.key.as_str()), Some("t3"));
        app.on_key(key(KeyCode::Enter));
        let open = screen(&mut app, 80, 20);
        assert!(open.contains("nobody yet") && open.contains("Esc: back"), "{open}");
        app.on_key(key(KeyCode::Esc));
        assert!(app.open.is_none() && !app.quit);
        app.on_key(key(KeyCode::Char('/')));
        for c in "parser".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.shown().len(), 1);
        assert_eq!(app.current().map(|i| i.key.as_str()), Some("t1"));
        app.on_key(key(KeyCode::Esc));
        assert!(app.filter.is_empty() && !app.quit, "Esc clears a filter before it quits");
        app.on_key(key(KeyCode::Char('5')));
        assert_eq!(app.tab, Tab::Feedback);
        app.on_key(key(KeyCode::Right));
        assert_eq!(app.tab, Tab::Builds);
        app.on_key(key(KeyCode::Char('q')));
        assert!(app.quit);
    }

    #[test]
    fn the_mouse_switches_tabs_selects_and_opens_lines() {
        let mut app = app(Tab::Status);
        let shown = screen(&mut app, 140, 20);
        assert!(shown.contains("Storage: SHARED."), "{shown}");
        // Click the Feedback tab's label.
        let (x, _, _) = *app.tab_hits.iter().find(|(_, _, t)| *t == Tab::Feedback).unwrap();
        app.on_mouse(click(x + 2, 0));
        assert_eq!(app.tab, Tab::Feedback);
        app.on_key(key(KeyCode::Char('3')));
        screen(&mut app, 140, 20);
        // The list starts below the two top lines; its first line is under
        // its border and header.
        let first = app.list_area.y + 2;
        app.on_mouse(click(5, first + 1));
        assert_eq!(app.current().map(|i| i.key.as_str()), Some("t3"));
        assert!(app.open.is_none());
        app.on_mouse(click(5, first + 1));
        assert!(app.open.is_some(), "a click on the selected line opens it");
    }

    #[test]
    fn a_reload_keeps_the_selected_line_and_a_start_selects_one() {
        let mut app = app(Tab::Tasks);
        app.on_key(key(KeyCode::Down));
        app.take(model());
        assert_eq!(app.current().map(|i| i.key.as_str()), Some("t3"));
        let mut asked = App::new(Start { tab: Tab::Feedback, select: Some("f9".into()), all: false }, None);
        asked.take(model());
        assert_eq!(asked.current().map(|i| i.key.as_str()), Some("f9"));
    }

    #[test]
    fn a_narrow_terminal_gives_the_list_the_width_and_says_while_it_reads() {
        let mut app = app(Tab::Tasks);
        let narrow = screen(&mut app, 100, 20);
        assert!(narrow.contains("Port the parser") && !narrow.contains("started by alpha"), "{narrow}");
        let mut reading = App::new(Start { tab: Tab::Wires, select: None, all: false }, None);
        let shown = screen(&mut reading, 150, 20);
        assert!(shown.contains("Reading the repository...") && shown.contains(" Reading... "), "{shown}");
    }

    #[test]
    fn a_progress_bar_fills_by_tenths() {
        assert_eq!(progress_bar(0), "░░░░░░░░░░   0%");
        assert_eq!(progress_bar(60), "██████░░░░  60%");
        assert_eq!(progress_bar(100), "██████████ 100%");
    }
}
