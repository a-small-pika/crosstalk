//! Feedback on Crosstalk itself, from the agents that use it: what failed,
//! slowed them down, confused them or was missing, and what worked well.
//! Off unless the owner turns it on (`xt init --feedback on`). Entries stay on
//! this machine, one file each in Crosstalk's state folder: the owner gathers
//! the new ones with `xt feedback report` and passes them on. An entry is
//! never deleted: it is marked read once passed on, and resolved once dealt
//! with, and an addition from an agent who meets it again after its fix opens
//! it again.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

use crate::checks::ago;
use crate::ident::{Author, NOT_GIVEN};
use crate::repo::{now_unix, ymd, Repo};

/// The kinds an entry can be, in the order a report lists them.
pub const KINDS: [(&str, &str); 5] = [
    ("bug", "a wrong result, a crash, or work put at risk"),
    ("friction", "it works, but is slow, confusing or takes too many steps"),
    ("docs", "the instructions or messages are missing, unclear or wrong"),
    ("idea", "something missing that would have helped"),
    ("good", "something that worked well and should stay as it is"),
];

/// Fewest words a new entry may have: enough to say what happened and what
/// was expected. Shorter ones cannot be acted on.
const MIN_WORDS: usize = 12;
/// Most characters an entry may have: logs and code belong in files.
const MAX_CHARS: usize = 6000;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    /// `f1`, `f2`, ...
    pub id: String,
    pub at_unix: u64,
    pub kind: String,
    /// The command, tool or part it is about, such as `xt plug`.
    #[serde(default)]
    pub about: String,
    pub text: String,
    pub author: Author,
    /// The xt that was running.
    pub version: String,
    /// Others who met the same thing, with what was new to them.
    #[serde(default)]
    pub also: Vec<Also>,
    /// Set when the owner or Crosstalk's developers have it. Before 0.11 this
    /// was `done`, "passed on".
    #[serde(default, alias = "done", skip_serializing_if = "Option::is_none")]
    pub read: Option<Mark>,
    /// Set when it has been dealt with: fixed, or decided against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Mark>,
    /// Resolutions undone since, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reopened: Vec<Reopened>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Also {
    pub at_unix: u64,
    pub text: String,
    pub author: Author,
    pub version: String,
}

/// An entry marked read or resolved: when, by whom, and what became of it.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Mark {
    pub at_unix: u64,
    #[serde(default)]
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<Author>,
    /// For a resolution: the version of xt that has the fix.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
}

/// A resolution undone: the entry was met again after it, or opened again
/// by hand.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Reopened {
    pub at_unix: u64,
    #[serde(default)]
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<Author>,
    pub was: Mark,
}

/// Where an entry stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Nobody has read it yet, or something was added since it was read.
    Open,
    /// The owner or Crosstalk's developers have it.
    Read,
    /// Dealt with: fixed, or decided against.
    Resolved,
}

impl State {
    pub fn parse(word: &str) -> Result<State> {
        Ok(match word.trim().to_lowercase().as_str() {
            "open" | "reopen" | "unread" | "new" => State::Open,
            "read" | "seen" => State::Read,
            "resolved" | "resolve" | "fixed" | "closed" | "completed" => State::Resolved,
            _ => bail!("`{word}` is not a state of feedback: give read, resolved (or fixed) or open"),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            State::Open => "open",
            State::Read => "read",
            State::Resolved => "resolved",
        }
    }
}

impl Entry {
    pub fn state(&self) -> State {
        match (&self.resolved, &self.read) {
            (Some(_), _) => State::Resolved,
            (None, Some(read)) if read.at_unix >= self.latest() => State::Read,
            _ => State::Open,
        }
    }

    /// When it or the latest addition to it was written.
    fn latest(&self) -> u64 {
        self.also.iter().map(|a| a.at_unix).chain(std::iter::once(self.at_unix)).max().unwrap_or(self.at_unix)
    }

    fn number(&self) -> u64 {
        self.id.trim_start_matches('f').parse().unwrap_or(0)
    }

    /// How it stands, for a list: empty while open and never read.
    fn state_label(&self) -> String {
        match self.state() {
            State::Resolved => match self.resolved.as_ref().map(|r| r.version.as_str()).unwrap_or("") {
                "" => "resolved".to_string(),
                v => format!("resolved in {v}"),
            },
            State::Read => "read".to_string(),
            State::Open => {
                let read_at = self.read.as_ref().map(|r| r.at_unix);
                match self.reopened.last() {
                    Some(r) if read_at.is_none_or(|at| r.at_unix >= at) => "open again".to_string(),
                    _ if read_at.is_some() => "new since read".to_string(),
                    _ => String::new(),
                }
            }
        }
    }
}

/// `0.10.0` as numbers to compare, leaving out a `v` and any `-rc` part.
fn version_key(version: &str) -> Vec<u64> {
    let core = version.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+']).next().unwrap_or("");
    core.split('.').map(|part| part.parse().unwrap_or(0)).collect()
}

/// A version of xt as given for `--in`, checked.
fn checked_version(version: &str) -> Result<String> {
    let v = version.trim().trim_start_matches(['v', 'V']);
    let core = v.split(['-', '+']).next().unwrap_or("");
    if core.is_empty() || !core.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
        bail!("`{version}` is not a version of xt: give one such as 0.10.0 (`xt --version` shows the one running)");
    }
    Ok(v.to_string())
}

fn folder(repo: &Repo) -> PathBuf {
    repo.state.join("feedback")
}

fn file_of(repo: &Repo, id: &str) -> PathBuf {
    folder(repo).join(format!("{id}.json"))
}

/// `f3`, `F3` or `3` as `f3`.
fn tidy_id(id: &str) -> String {
    format!("f{}", id.trim().trim_start_matches(['f', 'F']))
}

fn save(repo: &Repo, entry: &Entry) -> Result<()> {
    fs::create_dir_all(folder(repo))?;
    crate::repo::atomic_write(file_of(repo, &entry.id), serde_json::to_vec_pretty(entry)?)
}

/// Every entry, oldest first.
pub fn list(repo: &Repo) -> Vec<Entry> {
    let mut out: Vec<Entry> = fs::read_dir(folder(repo))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .filter_map(|e| serde_json::from_slice(&fs::read(e.path()).ok()?).ok())
        .collect();
    out.sort_by_key(Entry::number);
    out
}

pub fn get(repo: &Repo, id: &str) -> Result<Entry> {
    let id = tidy_id(id);
    let bytes = fs::read(file_of(repo, &id)).with_context(|| format!("no feedback entry {id} (`xt feedback list --all`)"))?;
    serde_json::from_slice(&bytes).with_context(|| format!("reading feedback entry {id}"))
}

/// Why feedback cannot be written here, when it cannot.
pub fn refused(repo: &Repo) -> Option<String> {
    (!repo.cfg.feedback).then(|| {
        "Feedback is off in this repository: the owner turns it on with `xt init --feedback on`. \
         Nothing was recorded."
            .to_string()
    })
}

fn kind_of(kind: &str) -> Result<String> {
    let k = kind.trim().to_lowercase();
    match KINDS.iter().find(|(name, _)| *name == k) {
        Some((name, _)) => Ok(name.to_string()),
        None => bail!(
            "`{kind}` is not a kind of feedback: give one of {}",
            KINDS.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn checked_text(text: &str, min_words: usize) -> Result<String> {
    let text = text.trim().replace("\r\n", "\n");
    let words = text.split_whitespace().count();
    if words < min_words {
        bail!(
            "Too short to act on ({words} word(s); at least {min_words}). Say what you did (the command), what \
             happened, what you expected and what it cost you: `xt feedback guide` has the details. Nothing was \
             recorded."
        );
    }
    if text.chars().count() > MAX_CHARS {
        bail!(
            "Too long ({} characters; at most {MAX_CHARS}). Keep the lines of output that matter, and name files \
             instead of pasting them. Nothing was recorded.",
            text.chars().count()
        );
    }
    Ok(text)
}

/// What [`add`] wrote.
pub struct Added {
    pub entry: Entry,
    /// It went to an entry that was already there.
    pub joined: bool,
    /// The author's session had not read the guide: show it now.
    pub show_guide: bool,
    /// What the addition did to a resolved entry, to tell its writer.
    pub resolution: Option<String>,
}

/// Write one entry, or add to an existing one (`same_as`).
pub fn add(
    repo: &Repo,
    kind: Option<&str>,
    about: Option<&str>,
    text: &str,
    same_as: Option<&str>,
    author: &Author,
) -> Result<Added> {
    if let Some(why) = refused(repo) {
        bail!(why);
    }
    let version = env!("CARGO_PKG_VERSION").to_string();
    let _turn = crate::slots::acquire_quiet(repo, "feedback")?;
    let mut resolution = None;
    let (entry, joined) = match same_as {
        Some(id) => {
            let mut entry = get(repo, id)?;
            let text = checked_text(text, 3)?;
            if let Some(fix) = entry.resolved.clone() {
                // Met again: with the fix in hand, it is not fixed after all.
                let fixed_in = if fix.version.is_empty() { String::new() } else { format!(" in xt {}", fix.version) };
                if fix.version.is_empty() || version_key(&version) >= version_key(&fix.version) {
                    entry.reopened.push(Reopened {
                        at_unix: now_unix(),
                        why: "met again".to_string(),
                        by: Some(author.clone()),
                        was: fix,
                    });
                    entry.resolved = None;
                    // New again to the developers, whoever read it before.
                    entry.read = None;
                    resolution = Some(format!(
                        "{} had been marked resolved{fixed_in}; this addition opens it again.",
                        entry.id
                    ));
                } else {
                    resolution = Some(format!(
                        "{} is resolved{fixed_in}, newer than the xt you ran ({version}): the fix is not installed \
                         here yet, so it stays resolved. Your addition is kept with it.",
                        entry.id
                    ));
                }
            }
            entry.also.push(Also { at_unix: now_unix(), text, author: author.clone(), version });
            (entry, true)
        }
        None => {
            let kind = kind_of(kind.context(
                "give the kind of feedback: bug, friction, docs, idea or good (`xt feedback guide`); or add to an \
                 entry already there with its id",
            )?)?;
            let text = checked_text(text, MIN_WORDS)?;
            let next = list(repo).last().map(|e| e.number()).unwrap_or(0) + 1;
            let about = about.map(|a| a.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default();
            let entry = Entry {
                id: format!("f{next}"),
                at_unix: now_unix(),
                kind,
                about,
                text,
                author: author.clone(),
                version,
                also: Vec::new(),
                read: None,
                resolved: None,
                reopened: Vec::new(),
            };
            (entry, false)
        }
    };
    save(repo, &entry)?;
    let show_guide = !read_guide(repo, author);
    Ok(Added { entry, joined, show_guide, resolution })
}

/// Text for the one who wrote it: what was recorded, and what became of a
/// resolved entry it was added to.
pub fn added_message(added: &Added) -> String {
    let mut out = match added.joined {
        true => format!("Added to feedback {} ({} agents have met it). Thank you.", added.entry.id, added.entry.also.len() + 1),
        false => format!("Recorded feedback {}. Thank you.", added.entry.id),
    };
    if let Some(resolution) = &added.resolution {
        out.push(' ');
        out.push_str(resolution);
    }
    out
}

fn guide_marker(repo: &Repo, author: &Author) -> Option<PathBuf> {
    let session = author.session.trim();
    (!session.is_empty() && session != NOT_GIVEN && session != "none").then(|| {
        let key: String =
            session.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(80).collect();
        folder(repo).join("guide-read").join(key)
    })
}

/// Record that this session has the guide in front of it.
pub fn mark_guide_read(repo: &Repo, author: &Author) {
    if let Some(marker) = guide_marker(repo, author) {
        if let Some(parent) = marker.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(marker, now_unix().to_string());
    }
}

/// Whether this session has read the guide; marks it read from now on.
fn read_guide(repo: &Repo, author: &Author) -> bool {
    let read = guide_marker(repo, author).is_some_and(|m| m.is_file());
    mark_guide_read(repo, author);
    read
}

/// What [`mark`] did.
pub struct Marked {
    pub state: State,
    /// The entries it changed, as they are now.
    pub changed: Vec<Entry>,
    /// Ids that were in that state already, or (for read) resolved.
    pub unchanged: Vec<(String, State)>,
}

impl Marked {
    pub fn describe(&self) -> String {
        let ids = |v: &[Entry]| v.iter().map(|e| e.id.as_str()).collect::<Vec<_>>().join(", ");
        let mut out = String::new();
        if !self.changed.is_empty() {
            let fixed_in = self.changed[0].resolved.as_ref().map(|r| r.version.as_str()).unwrap_or("");
            out.push_str(&match self.state {
                State::Read => format!("Marked read: {}. They stay on the list until resolved.", ids(&self.changed)),
                State::Resolved if !fixed_in.is_empty() => {
                    format!("Marked resolved in xt {fixed_in}: {}. `xt feedback list --all` still shows them.", ids(&self.changed))
                }
                State::Resolved => format!("Marked resolved: {}. `xt feedback list --all` still shows them.", ids(&self.changed)),
                State::Open => format!("Open again: {}.", ids(&self.changed)),
            });
        }
        for state in [State::Open, State::Read, State::Resolved] {
            let these: Vec<&str> = self.unchanged.iter().filter(|(_, s)| *s == state).map(|(id, _)| id.as_str()).collect();
            if these.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&match (self.state, state) {
                (State::Read, State::Resolved) => format!("Left as resolved: {}.", these.join(", ")),
                (_, State::Open) => format!("Not read or resolved, so left open: {}.", these.join(", ")),
                (_, s) => format!("Already {}: {}.", s.name(), these.join(", ")),
            });
        }
        if out.is_empty() {
            out = format!("Nothing to mark {}: no entry is in another state.", self.state.name());
        }
        out
    }
}

/// Mark entries read, resolved or open again: ids, or `all` for every entry
/// the mark would change. `version` is the xt that has the fix, for a
/// resolution. Nothing is deleted.
pub fn mark(repo: &Repo, ids: &[String], state: State, note: &str, version: Option<&str>, by: &Author) -> Result<Marked> {
    let version = match version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) if state == State::Resolved => checked_version(v)?,
        Some(_) => bail!("`--in` names the version of xt that has the fix: give it only when marking entries resolved"),
        None => String::new(),
    };
    let _turn = crate::slots::acquire_quiet(repo, "feedback")?;
    let all = ids.iter().any(|i| i.trim().eq_ignore_ascii_case("all"));
    let chosen: Vec<Entry> = match all {
        true => list(repo),
        false => ids.iter().map(|id| get(repo, id)).collect::<Result<_>>()?,
    };
    let now = now_unix();
    let stamp = Mark { at_unix: now, note: note.trim().to_string(), by: Some(by.clone()), version };
    let mut marked = Marked { state, changed: Vec::new(), unchanged: Vec::new() };
    for mut entry in chosen {
        let was = entry.state();
        let changes = match state {
            State::Read => was == State::Open,
            State::Resolved => was != State::Resolved,
            State::Open => was != State::Open || entry.read.is_some(),
        };
        if !changes {
            if !all {
                marked.unchanged.push((entry.id.clone(), was));
            }
            continue;
        }
        match state {
            State::Read => entry.read = Some(stamp.clone()),
            State::Resolved => entry.resolved = Some(stamp.clone()),
            State::Open => {
                if let Some(fix) = entry.resolved.take() {
                    entry.reopened.push(Reopened { at_unix: now, why: stamp.note.clone(), by: stamp.by.clone(), was: fix });
                }
                entry.read = None;
            }
        }
        save(repo, &entry)?;
        marked.changed.push(entry);
    }
    Ok(marked)
}

fn first_line(text: &str, most: usize) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    match line.chars().count() > most {
        true => format!("{}...", line.chars().take(most).collect::<String>().trim_end()),
        false => line.to_string(),
    }
}

/// One line per entry, for `xt feedback list`.
pub fn render_list(entries: &[Entry], all: bool, on: bool) -> String {
    let now = now_unix();
    let shown: Vec<&Entry> = entries.iter().filter(|e| all || e.state() != State::Resolved).collect();
    let hidden = entries.len() - shown.len();
    let mut out = String::new();
    if !on {
        out.push_str("Feedback is off in this repository (`xt init --feedback on` turns it on).\n");
    }
    if shown.is_empty() {
        out.push_str(&match hidden {
            0 => "No feedback recorded.\n".to_string(),
            n => format!("No open feedback: {n} resolved entry(ies), shown by `xt feedback list --all`.\n"),
        });
        return out;
    }
    for e in shown {
        let about = if e.about.is_empty() { String::new() } else { format!("  [{}]", e.about) };
        let also = if e.also.is_empty() { String::new() } else { format!("  +{}", e.also.len()) };
        let state = match e.state_label() {
            s if s.is_empty() => s,
            s => format!("  ({s})"),
        };
        out.push_str(&format!(
            "{:<4} {:<8}{about}{also}{state}  {}  ({}, {} ago)\n",
            e.id,
            e.kind,
            first_line(&e.text, 90),
            e.author.wire,
            ago(now.saturating_sub(e.at_unix))
        ));
    }
    if hidden > 0 {
        out.push_str(&format!("{hidden} resolved entry(ies) not shown: `xt feedback list --all` includes them.\n"));
    }
    out.push_str("`xt feedback show <id>` shows one in full; `--same-as <id>` adds to one rather than repeating it.\n");
    out
}

/// `by <wire> · model ... · session ...`, or nothing when not known.
fn by_whom(by: &Option<Author>) -> String {
    by.as_ref().map(|a| format!(" by {}", a.line())).unwrap_or_default()
}

fn with_note(note: &str) -> String {
    match note.trim() {
        "" => String::new(),
        n => format!(": {n}"),
    }
}

/// `Resolved 2026-12-08 in xt 0.10.0 by ...: what fixed it`.
fn resolution_line(word: &str, m: &Mark) -> String {
    let fixed_in = if m.version.is_empty() { String::new() } else { format!(" in xt {}", m.version) };
    format!("{word} {}{fixed_in}{}{}", ymd(m.at_unix), by_whom(&m.by), with_note(&m.note))
}

fn signed(author: &Author, at: u64, version: &str) -> String {
    format!("{} · {} · xt {version}", ymd(at), author.line())
}

/// One entry in full.
pub fn render_one(e: &Entry) -> String {
    let mut out = format!("{} · {}", e.id, e.kind);
    if !e.about.is_empty() {
        out.push_str(&format!(" · {}", e.about));
    }
    out.push_str(&format!("\n{}\n\n{}\n", signed(&e.author, e.at_unix, &e.version), e.text));
    for a in &e.also {
        out.push_str(&format!("\nAlso, {}:\n{}\n", signed(&a.author, a.at_unix, &a.version), a.text));
    }
    out.push_str(&format!("\nState: {}\n", match e.state_label() {
        s if s.is_empty() => "open".to_string(),
        s => s,
    }));
    for r in &e.reopened {
        out.push_str(&format!(
            "{}; opened again {}{}{}\n",
            resolution_line("Resolved", &r.was),
            ymd(r.at_unix),
            by_whom(&r.by),
            with_note(&r.why)
        ));
    }
    if let Some(read) = &e.read {
        out.push_str(&format!("{}\n", resolution_line("Read", read)));
    }
    if let Some(fix) = &e.resolved {
        out.push_str(&format!("{}\n", resolution_line("Resolved", fix)));
    }
    out
}

/// The entries as a Markdown report for Crosstalk's developers.
pub fn report(repo: &Repo, entries: &[Entry], all: bool) -> String {
    let chosen: Vec<&Entry> = entries.iter().filter(|e| all || e.state() == State::Open).collect();
    let name = repo.main.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut out = format!("# Crosstalk feedback from agents in `{name}`\n\n");
    if chosen.is_empty() {
        out.push_str("No feedback to report.\n");
        return out;
    }
    let (first, last) = (
        chosen.iter().map(|e| e.at_unix).min().unwrap_or(0),
        chosen.iter().flat_map(|e| std::iter::once(e.at_unix).chain(e.also.iter().map(|a| a.at_unix))).max().unwrap_or(0),
    );
    let mut versions: Vec<&str> =
        chosen.iter().flat_map(|e| std::iter::once(e.version.as_str()).chain(e.also.iter().map(|a| a.version.as_str()))).collect();
    versions.sort_unstable();
    versions.dedup();
    let counts: Vec<String> = KINDS
        .iter()
        .filter_map(|(k, _)| {
            let n = chosen.iter().filter(|e| e.kind == *k).count();
            (n > 0).then(|| format!("{k} {n}"))
        })
        .collect();
    out.push_str(&format!(
        "{} {} from {} to {}, written with xt {}. {}. Made by `xt feedback report` on {}.\n",
        chosen.len(),
        if all { "entries" } else { "entries new or added to since read" },
        ymd(first),
        ymd(last),
        versions.join(", "),
        counts.join(", "),
        ymd(now_unix())
    ));
    for (kind, meaning) in KINDS {
        let of_kind: Vec<&&Entry> = chosen.iter().filter(|e| e.kind == kind).collect();
        if of_kind.is_empty() {
            continue;
        }
        out.push_str(&format!("\n## {kind}: {meaning}\n"));
        for e in of_kind {
            let about = if e.about.is_empty() { String::new() } else { format!(" · {}", e.about) };
            let seen = match e.also.len() {
                0 => String::new(),
                n => format!(" · met by {} agents", n + 1),
            };
            let state = match e.state_label() {
                s if s.is_empty() => s,
                s => format!(" · {s}"),
            };
            out.push_str(&format!("\n### {}{about}{seen}{state}\n\n{}\n\n", e.id, e.text));
            out.push_str(&format!("_{}_\n", signed(&e.author, e.at_unix, &e.version)));
            let read_at = e.read.as_ref().map(|r| r.at_unix);
            for a in &e.also {
                let new = match read_at {
                    Some(at) if a.at_unix > at => " (new since read)",
                    _ => "",
                };
                out.push_str(&format!("\nAlso{new}: {}\n\n_{}_\n", a.text, signed(&a.author, a.at_unix, &a.version)));
            }
            for r in &e.reopened {
                out.push_str(&format!("\n_{}; opened again {}{}_\n", resolution_line("Resolved", &r.was), ymd(r.at_unix), with_note(&r.why)));
            }
            if let Some(fix) = &e.resolved {
                out.push_str(&format!("\n_{}_\n", resolution_line("Resolved", fix)));
            }
        }
    }
    out
}

/// A line for `xt doctor`.
pub fn describe(repo: &Repo) -> String {
    let entries = list(repo);
    let count = |state: State| entries.iter().filter(|e| e.state() == state).count();
    let (new, read, resolved) = (count(State::Open), count(State::Read), count(State::Resolved));
    let counts = format!("{new} new, {read} read, {resolved} resolved");
    match (repo.cfg.feedback, entries.is_empty(), new) {
        (false, true, _) => "off  [`xt init --feedback on` lets agents write down what to improve in Crosstalk]".to_string(),
        (false, false, _) => format!("off, {counts} from before  [`xt feedback report`]"),
        (true, true, _) => "on, nothing written yet  [`xt feedback report` gathers it]".to_string(),
        (true, false, 0) => format!("on, {counts}"),
        (true, false, _) => format!(
            "on, {counts}  [`xt feedback report` gathers the new ones; `xt feedback mark read all` once passed on]"
        ),
    }
}

/// How to write feedback that helps, printed by `xt feedback guide`. Keep
/// this in step with the commands: a test checks that each one named here
/// exists.
pub fn guide() -> &'static str {
    r#"# Feedback on Crosstalk: how to write it

The owner of this repository collects feedback on Crosstalk itself (`xt`, its hooks, its
MCP tools and the instructions it gives agents) and passes it to Crosstalk's developers,
who use it to decide what to fix and improve. It is about Crosstalk, not about this
project's code: problems in the project's own build, tests or tools belong elsewhere,
unless the trouble was how Crosstalk ran them.

### When to write it

Write it when it happens, while the details are fresh, then carry on with your work. It
takes a minute and is not a task of its own. Write one when:

- an `xt` command or tool failed, refused, or did something you did not expect;
- you lost time to Crosstalk: waiting on a build slot or a plug, retrying, working around
  something, or reading output to find out what had happened;
- the instructions (AGENTS.md, `xt agents guide`, a hook's message, `--help`, an error)
  were missing, unclear or wrong, and you had to guess;
- something you needed was missing, so you did it by hand (copied files, ran Git
  yourself, deleted something);
- something worked notably well and should stay as it is.

Do not write one for every command that worked as expected, and do not invent problems
to have something to say. One honest entry about a real hour lost is worth more than
ten guesses.

### Before writing

Run `xt feedback list`. When the same thing is there already, add to it rather than
writing it again: `xt feedback add --same-as <id> "<what is new>"`, saying only what is
new (another case, a different command, what it cost you). Several agents meeting the
same thing is what tells the owner what to fix first.

The list leaves out entries marked resolved; `xt feedback list --all` shows them, with
the version of xt that has the fix. When you meet one of those again with that version
or a newer one (`xt --version`), add to it with `--same-as`: that opens it again.

### What to put in it

One issue per entry. Facts first: say what you saw, not what you guess the cause is,
and mark a guess as a guess.

1. What you were doing, and the exact command or tool call, with its options.
2. What happened: the message or output, cut to the lines that matter.
3. What you expected instead, and why: what you had read that made you expect it.
4. What it cost: minutes waited, retries, tokens, work redone, or a wrong result
   that went unnoticed for a while.
5. What you did instead, if you worked around it.
6. What would have helped, if you have an idea: a clearer message, an option, a
   different default. Optional.

Leave out secrets, tokens, passwords and personal data. Do not paste long logs or
pieces of the project's code: name the files and lines instead. The entry is signed
with your wire, model, session and transcript (as `xt whoami` has them), so the
developers can read the conversation if they need more.

### The kinds

- `bug`: a wrong result, a crash, or work put at risk (lost files, a bad landing).
- `friction`: it works, but is slow, confusing, or takes too many steps.
- `docs`: the instructions or messages are missing, unclear or wrong.
- `idea`: something missing that would have helped.
- `good`: something that worked well and should stay as it is.

### Writing it

    xt feedback add --kind friction --about "xt build" "Waited 14 min for a build
    slot with `xt build -- cargo test -p parser`; `xt build --queue` named the
    holder but not how long its build usually takes, so I could not decide whether
    to do something else first. Expected an estimate per holder. Cost: 14 min idle.
    Would help: the holder's elapsed and usual time in the queue listing."

`--about` names the command, tool or part (`xt plug`, `seed list`, `hook`, `MCP
status`). Through the MCP tools, `feedback` writes an entry and `feedback_list` lists
them. The owner gathers the new entries with `xt feedback report`; nothing leaves this
machine unless they pass it on.

### What becomes of it

Entries are never deleted. Once the owner has passed them on they are marked read
(`xt feedback mark read <id>`, or `all`), and once dealt with, resolved, with the
version that has the fix and a note of what changed or why nothing will:

    xt feedback mark resolved f3 --in 0.10.0 --note "the hook rewrites its own block"

`xt feedback mark open <id>` undoes either. Mark an entry resolved only when you know it
was dealt with: you made the fix, or the owner asked you to. Through the MCP tools,
`feedback_mark` does the same.
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_need_enough_words_and_a_known_kind() {
        assert!(checked_text("plug is slow", MIN_WORDS).is_err());
        let enough = "xt plug waited four minutes on the gate lane before the check started, expected seconds";
        assert_eq!(checked_text(&format!("  {enough}\r\n"), MIN_WORDS).unwrap(), enough);
        assert!(checked_text(&"word ".repeat(2000), MIN_WORDS).is_err(), "logs belong in files");
        assert_eq!(kind_of(" Friction ").unwrap(), "friction");
        assert!(kind_of("complaint").is_err());
        assert_eq!(tidy_id("F12"), "f12");
        assert_eq!(tidy_id("7"), "f7");
        assert_eq!(first_line("\n  a long first line here\nsecond", 6), "a long...");
    }

    #[test]
    fn an_entry_is_open_read_or_resolved_and_old_entries_read_as_read() {
        let author = Author { wire: "main".into(), model: "m".into(), session: "s".into(), transcript: String::new() };
        let old = serde_json::json!({
            "id": "f2", "at_unix": 100, "kind": "bug", "text": "t", "author": author, "version": "0.9.0",
            "done": { "at_unix": 200, "note": "sent" }
        });
        let mut e: Entry = serde_json::from_value(old).unwrap();
        assert_eq!((e.state(), e.state_label().as_str()), (State::Read, "read"));
        let saved = serde_json::to_string(&e).unwrap();
        assert!(saved.contains("\"read\"") && !saved.contains("\"done\"") && !saved.contains("resolved"), "{saved}");
        // An addition after it was read makes it new again.
        e.also.push(Also { at_unix: 300, text: "again".into(), author: author.clone(), version: "0.9.0".into() });
        assert_eq!((e.state(), e.state_label().as_str()), (State::Open, "new since read"));
        e.resolved = Some(Mark { at_unix: 400, note: "fixed".into(), by: None, version: "0.10.0".into() });
        assert_eq!((e.state(), e.state_label().as_str()), (State::Resolved, "resolved in 0.10.0"));
        assert_eq!(State::parse(" Fixed").unwrap(), State::Resolved);
        assert_eq!(State::parse("read").unwrap(), State::Read);
        assert!(State::parse("gone").is_err());
        assert!(version_key("0.9.2") < version_key("0.10.0") && version_key("v0.10.0-rc1") == version_key("0.10.0"));
        assert_eq!(checked_version("v0.10.0").unwrap(), "0.10.0");
        assert!(checked_version("latest").is_err() && checked_version("0..1").is_err());
    }
}
