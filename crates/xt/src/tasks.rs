//! Tasks: notes with a status, an owner and a progress figure, so agents can
//! record what they are doing and people can see it. Each task is one
//! Markdown file on the notes ref, so it has history, is shared by every wire
//! and is found by search.

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::ident::Author;
use crate::notes;
use crate::repo::{now_unix, stamp, Repo};

/// `landed` is set by a plug: the owner's wire has landed, and somebody has
/// to say whether that finished the task (`done`) or not (`doing`).
pub const STATES: [&str; 5] = ["todo", "doing", "blocked", "landed", "done"];

#[derive(Serialize, Clone, PartialEq)]
pub struct Task {
    /// `t1`, `t2`, ...
    pub id: String,
    pub title: String,
    pub status: String,
    /// The wire that is working on it, or empty.
    pub owner: String,
    /// 0 to 100.
    pub progress: u8,
    /// When it was made and last changed, as `YYYY-MM-DD HH:MM UTC` (only
    /// the date in tasks written before 0.4), and in seconds since 1970.
    pub created: String,
    pub updated: String,
    pub created_unix: u64,
    pub updated_unix: u64,
    /// Who made it: wire, model, session and transcript.
    pub author: Option<Author>,
    /// One line per update, oldest first: when, who, what.
    pub log: Vec<String>,
    /// Where its owner's wire stands, when that says something the status
    /// does not: the wire is gone, or has landed with nothing new since.
    /// Worked out when tasks are listed, never stored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standing: Option<String>,
}

impl Task {
    /// Work not finished: to do, being done or blocked. A landed task waits
    /// for somebody to confirm it and is not work to pick up.
    pub fn is_open(&self) -> bool {
        matches!(self.status.as_str(), "todo" | "doing" | "blocked")
    }
}

fn file_of(id: &str) -> String {
    format!("task-{id}.md")
}

fn to_markdown(t: &Task) -> String {
    let mut out = format!(
        "# {}\n\n- status: {}\n- owner: {}\n- progress: {}\n- created: {}\n- updated: {}\n",
        t.title, t.status, t.owner, t.progress, t.created, t.updated
    );
    if t.created_unix > 0 {
        out.push_str(&format!("- created_unix: {}\n- updated_unix: {}\n", t.created_unix, t.updated_unix));
    }
    if let Some(a) = &t.author {
        out.push_str(&format!("- author: {}\n", a.line()));
    }
    out.push_str("\n## Log\n\n");
    for line in &t.log {
        out.push_str(&format!("- {line}\n"));
    }
    out
}

pub(crate) fn parse(id: &str, text: &str) -> Task {
    let mut t = Task {
        id: id.to_string(),
        title: String::new(),
        status: "todo".into(),
        owner: String::new(),
        progress: 0,
        created: String::new(),
        updated: String::new(),
        created_unix: 0,
        updated_unix: 0,
        author: None,
        log: Vec::new(),
        standing: None,
    };
    let mut in_log = false;
    for line in text.lines() {
        if let Some(title) = line.strip_prefix("# ") {
            t.title = title.trim().to_string();
        } else if line.starts_with("## Log") {
            in_log = true;
        } else if let Some(item) = line.strip_prefix("- ") {
            if in_log {
                t.log.push(item.to_string());
            } else if let Some((key, value)) = item.split_once(':') {
                let value = value.trim().to_string();
                match key.trim() {
                    "status" => t.status = value,
                    "owner" => t.owner = value,
                    "progress" => t.progress = value.parse().unwrap_or(0),
                    "created" => t.created = value,
                    "updated" => t.updated = value,
                    "created_unix" => t.created_unix = value.parse().unwrap_or(0),
                    "updated_unix" => t.updated_unix = value.parse().unwrap_or(0),
                    "author" => t.author = Some(Author::parse(&value)),
                    _ => {}
                }
            }
        }
    }
    t
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A log line's head: when, and who with their model and conversation.
fn said_by(when: &str, author: &Author) -> String {
    format!("{when} {} {}", author.wire, author.bracket())
}

/// Create a task. Returns it with its new id.
pub fn add(repo: &Repo, title: &str, note: Option<&str>, author: &Author) -> Result<Task> {
    let title = one_line(title);
    if title.is_empty() {
        bail!("a task needs a title");
    }
    let now = now_unix();
    let today = stamp(now);
    let who = said_by(&today, author);
    let made = std::cell::RefCell::new(None);
    notes::transact(repo, &format!("task: add ({})", author.wire), &|snap| {
        // The next free number, worked out on the state being written to.
        let next = snap
            .names()
            .filter_map(|n| n.strip_prefix("task-t")?.strip_suffix(".md")?.parse::<u32>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        let mut task = Task {
            id: format!("t{next}"),
            title: title.clone(),
            status: "todo".into(),
            owner: String::new(),
            progress: 0,
            created: today.clone(),
            updated: today.clone(),
            created_unix: now,
            updated_unix: now,
            author: Some(author.clone()),
            log: vec![format!("{who}: created")],
            standing: None,
        };
        if let Some(n) = note.map(one_line).filter(|n| !n.is_empty()) {
            task.log.push(format!("{who}: {n}"));
        }
        let file = file_of(&task.id);
        let body = to_markdown(&task);
        *made.borrow_mut() = Some(task);
        Ok((file, body))
    })?;
    made.into_inner().context("the task was not saved")
}

#[derive(Debug)]
pub struct ClaimConflict {
    pub id: String,
    pub owner: String,
}

impl std::fmt::Display for ClaimConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "task {} is owned by {}. For an agreed handoff use --takeover (MCP takeover: true).", self.id, self.owner)
    }
}

impl std::error::Error for ClaimConflict {}

pub struct Change<'a> {
    pub status: Option<&'a str>,
    pub progress: Option<u8>,
    pub note: Option<&'a str>,
    /// Set the owner; `Some("")` clears it.
    pub owner: Option<&'a str>,
    pub takeover: bool,
}

/// Change a task's status, progress or owner, and record a log line.
pub fn update(repo: &Repo, id: &str, change: &Change, author: &Author) -> Result<Task> {
    update_if(repo, id, change, author, None)
}

fn update_if(repo: &Repo, id: &str, change: &Change, author: &Author, expected: Option<&Task>) -> Result<Task> {
    if let Some(s) = change.status {
        if !STATES.contains(&s) {
            bail!("status is one of: {}", STATES.join(", "));
        }
    }
    if change.progress.is_some_and(|p| p > 100) {
        bail!("progress is a number from 0 to 100");
    }
    let id = id.trim().to_lowercase();
    let now = now_unix();
    let today = stamp(now);
    let who = said_by(&today, author);
    let saved = std::cell::RefCell::new(None);
    notes::transact(repo, &format!("task: {id} ({})", author.wire), &|snap| {
        let text = snap.read(&file_of(&id))?.with_context(|| format!("there is no task {id}"))?;
        let mut t = parse(&id, &text);
        // Both checks must run under the notes transaction, including on retries.
        if expected.is_some_and(|old| old != &t) {
            bail!("task {id} changed while the plug ran");
        }
        let mut said = Vec::new();
        // Returning partial work to the backlog releases the claim in
        // the same transaction. An explicit assignment still takes precedence.
        let owner = change.owner.or(match change.status {
            Some("doing") => Some(author.wire.as_str()),
            Some("todo") if !t.owner.is_empty() => Some(""),
            _ => None,
        });
        if let Some(next) = owner {
            let release = next.is_empty() && t.owner == author.wire;
            if !release && !t.owner.is_empty() && t.owner != next && t.is_open() {
                if !change.takeover {
                    return Err(ClaimConflict { id: id.clone(), owner: t.owner }.into());
                }
                said.push(format!("taken over from {}", t.owner));
            }
        }
        if let Some(s) = change.status {
            if t.status != s {
                t.status = s.to_string();
                said.push(s.to_string());
            }
            if s == "done" {
                t.progress = 100;
            }
        }
        if let Some(p) = change.progress {
            t.progress = p;
            said.push(format!("{p}%"));
            if change.status.is_none() && t.status == "todo" && p > 0 {
                t.status = "doing".into();
            }
        }
        if let Some(o) = owner {
            t.owner = o.to_string();
            said.push(if o.is_empty() { "unassigned".to_string() } else { format!("owner {o}") });
        }
        if let Some(n) = change.note.map(one_line).filter(|n| !n.is_empty()) {
            said.push(n);
        }
        if said.is_empty() {
            bail!("nothing to change: give a status, a progress figure, an owner or a note");
        }
        t.updated = today.clone();
        t.updated_unix = now;
        if t.created_unix == 0 {
            // Written before times were kept: the day is all that is known.
            t.created_unix = now;
        }
        t.log.push(format!("{who}: {}", said.join("; ")));
        let body = to_markdown(&t);
        *saved.borrow_mut() = Some(t);
        Ok((file_of(&id), body))
    })?;
    saved.into_inner().context("the task was not saved")
}

/// Every task, lowest number first.
pub fn list(repo: &Repo) -> Result<Vec<Task>> {
    let snap = notes::snapshot(repo)?;
    let mut ids: Vec<u32> = snap
        .names()
        .filter_map(|n| n.strip_prefix("task-t")?.strip_suffix(".md")?.parse().ok())
        .collect();
    ids.sort_unstable();
    let mut out = Vec::new();
    for n in ids {
        let id = format!("t{n}");
        if let Some(text) = snap.read(&file_of(&id))? {
            out.push(parse(&id, &text));
        }
    }
    Ok(out)
}

pub fn get(repo: &Repo, id: &str) -> Result<Task> {
    let id = id.trim().to_lowercase();
    let text = notes::snapshot(repo)?
        .read(&file_of(&id))?
        .with_context(|| format!("there is no task {id}"))?;
    Ok(parse(&id, &text))
}

/// Say where the owner's wire stands for each task somebody is working on.
/// A task stays "doing" when the session that claimed it ends, so the status
/// alone cannot tell work in progress from work that landed hours ago.
pub fn note_standing(repo: &Repo, tasks: &mut [Task]) {
    let busy = |t: &Task| (t.status == "doing" || t.status == "blocked") && !t.owner.is_empty() && t.owner != "main";
    if !tasks.iter().any(busy) {
        return;
    }
    let wires = repo.records();
    let landings = crate::checks::records(repo);
    let trunk = repo.trunk_commit().unwrap_or_default();
    let now = now_unix();
    for t in tasks.iter_mut().filter(|t| busy(t)) {
        let last_landing = landings.iter().rev().find(|r| r.wire == t.owner && r.state == "landed");
        let Some(wire) = wires.iter().find(|w| w.name == t.owner && w.path.is_dir()) else {
            // Removed with work trunk lacked: where that work is now.
            let gone = repo.dropped(&t.owner);
            let landed_since = gone.as_ref().is_some_and(|g| {
                !trunk.is_empty() && crate::git::git_ok(&repo.main, ["merge-base", "--is-ancestor", &g.tip, &trunk])
            });
            t.standing = Some(match (last_landing, gone) {
                (_, Some(g)) if landed_since => format!(
                    "its wire was removed {} ago and its commits are on trunk now",
                    crate::checks::ago(now.saturating_sub(g.dropped_unix))
                ),
                (landed, Some(g)) => match (&g.also_on, landed) {
                    (Some(other), _) => format!(
                        "its wire was removed {} ago; its commits are on {other}, not yet on trunk",
                        crate::checks::ago(now.saturating_sub(g.dropped_unix))
                    ),
                    (None, Some(l)) => format!(
                        "its wire landed {} ago and is gone; commits it made after that are on its branch, not on trunk",
                        crate::checks::ago(now.saturating_sub(l.when_unix))
                    ),
                    (None, None) => format!(
                        "its wire was removed {} ago; its commits are on its branch, not on trunk",
                        crate::checks::ago(now.saturating_sub(g.dropped_unix))
                    ),
                },
                (Some(l), None) => format!(
                    "its wire landed {} ago and is gone",
                    crate::checks::ago(now.saturating_sub(l.when_unix))
                ),
                (None, None) => "its wire is gone".to_string(),
            });
            continue;
        };
        let Some(landed) = last_landing else {
            // Idle: nothing committed in the wire for two days.
            let last = crate::git::git(&repo.main, ["log", "-1", "--format=%ct", &format!("refs/heads/{}", wire.branch.trim_start_matches("refs/heads/"))])
                .ok()
                .and_then(|t| t.trim().parse::<u64>().ok());
            if let Some(when) = last.filter(|when| now.saturating_sub(*when) > 2 * 86_400 && *when >= wire.created_unix) {
                t.standing = Some(format!("its wire has had no commit for {}", crate::checks::ago(now - when)));
            } else if last.is_none_or(|when| when < wire.created_unix) && now.saturating_sub(wire.created_unix) > 2 * 86_400 {
                t.standing = Some(format!(
                    "its wire has no commit of its own after {}",
                    crate::checks::ago(now.saturating_sub(wire.created_unix))
                ));
            }
            continue;
        };
        // Nothing new since: the wire's commit is on trunk already.
        let tip = crate::git::ref_commit(&repo.main, &format!("refs/heads/{}", wire.branch.trim_start_matches("refs/heads/")));
        let on_trunk = tip.as_deref().is_some_and(|tip| {
            tip == trunk || tip == landed.commit || crate::git::git_ok(&repo.main, ["merge-base", "--is-ancestor", tip, &trunk])
        });
        if on_trunk {
            t.standing = Some(format!(
                "its wire landed {} ago and has no commits since",
                crate::checks::ago(now.saturating_sub(landed.when_unix))
            ));
        }
    }
}

/// The commits where the work of the wire called `owner` ends, newest
/// first: its branch while the wire exists, and what was remembered when a
/// wire of that name was removed with work trunk lacked (unless a newer wire
/// has the name now). The second part says whether the tip is a removed
/// wire's.
fn tips_of(repo: &Repo, records: &[crate::repo::WireRecord], owner: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let live = records.iter().find(|r| r.name == owner);
    let branch = match live {
        Some(w) => format!("refs/heads/{}", w.branch.trim_start_matches("refs/heads/")),
        None => format!("refs/heads/wire/{owner}"),
    };
    if let Some(tip) = crate::git::ref_commit(&repo.main, &branch) {
        out.push((tip, false));
    }
    if let Some(gone) = repo.dropped(owner) {
        if live.is_none_or(|w| w.created_unix <= gone.dropped_unix) && !out.iter().any(|(t, _)| *t == gone.tip) {
            out.push((gone.tip, true));
        }
    }
    out
}

/// Move each task the wire `name` is working on to `landed`, with a line
/// naming the commit; so too the tasks of other wires whose work this
/// landing brought to trunk, such as lanes merged into an integration wire
/// that plugs once, whether the lanes still exist or were removed after the
/// merge. `before` is trunk before the landing: work already on it was
/// brought by an earlier landing, not this one. Whether that finished the
/// task is for its owner or a coordinator to say (`done`, or `doing` again):
/// a wire may land part of a task. A task its owner had already put at 100%
/// is closed (`done`) at once. Never fails a plug.
pub fn note_landing(repo: &Repo, author: &Author, commit: &str, before: &str, all: &[Task], advanced: bool) {
    let name = author.wire.as_str();
    let short = &commit[..commit.len().min(10)];
    let busy = |t: &&Task| t.status == "doing" || t.status == "blocked";
    let is_ancestor = |a: &str, b: &str| crate::git::git_ok(&repo.main, ["merge-base", "--is-ancestor", a, b]);
    // Other wires with work in progress that this landing brought.
    let records = repo.records();
    let mut owners = Vec::new();
    if !advanced {
        owners.push((name.to_string(), false));
    }
    for t in all.iter().filter(busy) {
        if t.owner == name || owners.iter().any(|(o, _)| *o == t.owner) || t.owner.is_empty() || t.owner == "main" {
            continue;
        }
        let brought = tips_of(repo, &records, &t.owner)
            .into_iter()
            .find(|(tip, _)| is_ancestor(tip, commit) && (before.is_empty() || !is_ancestor(tip, before)));
        if let Some((_, removed)) = brought {
            owners.push((t.owner.clone(), removed));
        }
    }
    for t in all.iter().filter(busy) {
        let Some((_, removed)) = owners.iter().find(|(o, _)| *o == t.owner) else { continue };
        let what = match (t.owner == name, removed) {
            (true, _) => format!("wire landed on trunk as {short}"),
            (false, false) => format!("wire landed on trunk as {short} with wire {name}, which holds its wire's commits"),
            (false, true) => format!(
                "its wire's commits landed on trunk as {short} with wire {name}, which holds them (wire {} was removed earlier)",
                t.owner
            ),
        };
        let (status, line) = match t.progress >= 100 {
            true => ("done", format!("{what}; closed, as it was at 100%")),
            false => ("landed", what),
        };
        let change = Change { status: Some(status), progress: None, note: Some(&line), owner: None, takeover: false };
        if let Err(e) = update_if(repo, &t.id, &change, author, Some(t)) {
            eprintln!("crosstalk: left {} unchanged: {e}", t.id);
        }
    }
    // A removed wire whose work has landed needs remembering no longer.
    for (owner, _) in owners.iter().filter(|(_, removed)| *removed) {
        repo.forget_dropped(owner);
    }
}

/// Titles of work in a written plan: the unchecked items of its checklists
/// (`- [ ] ...`), and the rows of its tables, from the column headed task,
/// title, package, item, step or what (else the first column that is not a
/// number, status or owner). Rows whose status column says done are left out.
pub fn plan_titles(text: &str) -> Vec<String> {
    fn clean(cell: &str) -> String {
        let mut s = cell.trim().to_string();
        // [text](link) -> text
        while let (Some(open), Some(mid)) = (s.find('['), s.find("](")) {
            let Some(close) = s[mid..].find(')').map(|c| c + mid) else { break };
            if open > mid {
                break;
            }
            s = format!("{}{}{}", &s[..open], &s[open + 1..mid], &s[close + 1..]);
        }
        let s = s.replace("**", "").replace("__", "").replace('`', "");
        s.split_whitespace().collect::<Vec<_>>().join(" ")
    }
    fn cells(line: &str) -> Vec<String> {
        let line = line.trim().trim_start_matches('|').trim_end_matches('|');
        line.split('|').map(clean).collect()
    }
    let is_rule = |line: &str| {
        let l = line.trim();
        l.starts_with('|') && l.contains('-') && l.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim_start();
        if let Some(rest) = line.strip_prefix("- [ ] ").or_else(|| line.strip_prefix("* [ ] ")) {
            out.push(clean(rest));
            i += 1;
            continue;
        }
        if line.starts_with('|') && i + 1 < lines.len() && is_rule(lines[i + 1]) {
            let header: Vec<String> = cells(line).iter().map(|h| h.to_lowercase()).collect();
            let named = ["task", "title", "package", "work package", "item", "step", "what", "work", "deliverable", "name"];
            let skip = ["#", "id", "no", "no.", "n", "status", "state", "owner", "lane", "wire", "who", "size", "estimate", "priority", "order"];
            let column = header
                .iter()
                .position(|h| named.contains(&h.as_str()))
                .or_else(|| header.iter().position(|h| !skip.contains(&h.as_str())))
                .unwrap_or(0);
            let status = header.iter().position(|h| h == "status" || h == "state");
            i += 2;
            while i < lines.len() && lines[i].trim_start().starts_with('|') {
                let row = cells(lines[i]);
                let done = status.and_then(|s| row.get(s)).is_some_and(|s| {
                    let s = s.to_lowercase();
                    ["done", "landed", "complete", "finished", "✓", "✅", "merged"].iter().any(|w| s.contains(w))
                });
                if let Some(title) = row.get(column).filter(|t| !t.is_empty() && !done) {
                    out.push(title.clone());
                }
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|t| !t.is_empty() && t.chars().any(|c| c.is_alphabetic()) && seen.insert(t.to_lowercase()));
    out
}

/// File the pieces of a written plan as tasks, leaving out titles a task
/// already has. Returns the titles filed (or, with `dry_run`, that would be).
pub fn import(repo: &Repo, plan: &std::path::Path, author: &Author, dry_run: bool) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(plan).with_context(|| format!("reading {}", plan.display()))?;
    let candidates = plan_titles(&text);
    if dry_run {
        let existing: std::collections::HashSet<String> = list(repo)?.iter().map(|t| t.title.to_lowercase()).collect();
        return Ok(candidates.into_iter().filter(|t| !existing.contains(&t.to_lowercase())).collect());
    }
    let from = format!("from {}", plan.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    let now = now_unix();
    let today = stamp(now);
    let who = said_by(&today, author);
    let filed = std::cell::RefCell::new(Vec::new());
    notes::transact_many(repo, &format!("task: import ({})", author.wire), &|snap| {
        let mut existing: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut max_id = 0u32;
        for name in snap.names() {
            if let Some(num) = name.strip_prefix("task-t").and_then(|s| s.strip_suffix(".md")).and_then(|s| s.parse::<u32>().ok()) {
                max_id = max_id.max(num);
                if let Some(body) = snap.read(name)? {
                    let t = parse(&format!("t{num}"), &body);
                    existing.insert(t.title.to_lowercase());
                }
            }
        }
        let mut updates = Vec::new();
        let mut titles = Vec::new();
        for title in &candidates {
            let title = one_line(title);
            if title.is_empty() || !existing.insert(title.to_lowercase()) {
                continue;
            }
            max_id += 1;
            let id = format!("t{max_id}");
            let task = Task {
                id: id.clone(),
                title: title.clone(),
                status: "todo".into(),
                owner: String::new(),
                progress: 0,
                created: today.clone(),
                updated: today.clone(),
                created_unix: now,
                updated_unix: now,
                author: Some(author.clone()),
                log: vec![format!("{who}: created"), format!("{who}: {from}")],
                standing: None,
            };
            updates.push((file_of(&id), to_markdown(&task)));
            titles.push(title);
        }
        *filed.borrow_mut() = titles;
        Ok(updates)
    })?;
    Ok(filed.into_inner())
}

/// One line per task. Finished tasks are left out unless `all` is set.
pub fn render(tasks: &[Task], all: bool) -> String {
    let shown: Vec<&Task> = tasks.iter().filter(|t| all || t.status != "done").collect();
    if shown.is_empty() {
        return if tasks.is_empty() { "No tasks yet.\n".into() } else { "No open tasks.\n".into() };
    }
    let mut out = String::new();
    for t in shown {
        out.push_str(&format!(
            "{:<5} {:<8} {:>3}%  {:<18} {}{}\n",
            t.id,
            t.status,
            t.progress,
            if t.owner.is_empty() { "-" } else { &t.owner },
            t.title,
            match &t.standing {
                Some(standing) => format!("  [{standing}]"),
                None => String::new(),
            }
        ));
    }
    let done = tasks.iter().filter(|t| t.status == "done").count();
    if !all && done > 0 {
        out.push_str(&format!("{done} finished task(s) not shown.\n"));
    }
    out
}

pub fn render_one(t: &Task) -> String {
    let mut out = format!(
        "{}  {}\n  status {}   progress {}%   owner {}\n  created {}   updated {}\n",
        t.id,
        t.title,
        t.status,
        t.progress,
        if t.owner.is_empty() { "-" } else { &t.owner },
        t.created,
        t.updated
    );
    if let Some(a) = &t.author {
        out.push_str(&format!("  made by {}\n", a.line()));
    }
    if let Some(standing) = &t.standing {
        out.push_str(&format!("  note: {standing}\n"));
    }
    for line in &t.log {
        out.push_str(&format!("  - {line}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_gives_its_tables_and_checklists_as_titles() {
        let plan = "# Demo plan\n\n\
            | # | Package | Owner | Status |\n\
            |---|---------|-------|--------|\n\
            | 1 | **Vehicle physics** | fh-vehicle | done |\n\
            | 2 | [Net replication](docs/net.md) | | todo |\n\
            | 3 | `Audio` mixer | | |\n\n\
            - [ ] Write the release notes\n\
            - [x] Cut the branch\n\
            - [ ] audio mixer\n";
        assert_eq!(plan_titles(plan), ["Net replication", "Audio mixer", "Write the release notes"]);
    }

    #[test]
    fn a_task_survives_writing_and_reading() {
        let task = Task {
            id: "t7".into(),
            title: "Port the atlas loader".into(),
            status: "doing".into(),
            owner: "fix-atlas".into(),
            progress: 40,
            created: "2026-11-29".into(),
            updated: "2026-11-30".into(),
            log: vec!["2026-11-29 main: created".into(), "2026-11-30 fix-atlas: 40%; parser done".into()],
            created_unix: 1_796_000_000,
            updated_unix: 1_796_100_000,
            author: Some(Author { wire: "main".into(), model: "m-1".into(), session: "s-1".into(), transcript: String::new() }),
            standing: None,
        };
        let back = parse("t7", &to_markdown(&task));
        assert_eq!((back.title, back.status, back.owner, back.progress), (task.title, task.status, task.owner, 40));
        assert_eq!(back.log, task.log);
        assert_eq!((back.created.as_str(), back.updated.as_str()), ("2026-11-29", "2026-11-30"));
        assert_eq!((back.created_unix, back.updated_unix), (1_796_000_000, 1_796_100_000));
        assert_eq!(back.author, task.author);
    }
}
