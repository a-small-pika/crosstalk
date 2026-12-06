//! Feedback on Crosstalk itself, from the agents that use it: what failed,
//! slowed them down, confused them or was missing, and what worked well.
//! Off unless the owner turns it on (`xt init --feedback on`). Entries stay on
//! this machine, one file each in Crosstalk's state folder, until the owner
//! gathers them with `xt feedback report` and passes them on.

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
    /// Set when the owner has passed it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<Done>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Also {
    pub at_unix: u64,
    pub text: String,
    pub author: Author,
    pub version: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Done {
    pub at_unix: u64,
    #[serde(default)]
    pub note: String,
}

impl Entry {
    pub fn is_open(&self) -> bool {
        self.done.is_none()
    }

    fn number(&self) -> u64 {
        self.id.trim_start_matches('f').parse().unwrap_or(0)
    }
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
    let (entry, joined) = match same_as {
        Some(id) => {
            let mut entry = get(repo, id)?;
            let text = checked_text(text, 3)?;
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
                done: None,
            };
            (entry, false)
        }
    };
    save(repo, &entry)?;
    let show_guide = !read_guide(repo, author);
    Ok(Added { entry, joined, show_guide })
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

/// Mark entries as passed on; `all` marks every open one. Returns the ids marked.
pub fn mark_done(repo: &Repo, ids: &[String], note: &str) -> Result<Vec<String>> {
    let _turn = crate::slots::acquire_quiet(repo, "feedback")?;
    let chosen: Vec<Entry> = match ids.iter().any(|i| i == "all") {
        true => list(repo).into_iter().filter(Entry::is_open).collect(),
        false => ids.iter().map(|id| get(repo, id)).collect::<Result<_>>()?,
    };
    let mut marked = Vec::new();
    for mut entry in chosen {
        if entry.is_open() {
            entry.done = Some(Done { at_unix: now_unix(), note: note.trim().to_string() });
            save(repo, &entry)?;
            marked.push(entry.id);
        }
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
    let shown: Vec<&Entry> = entries.iter().filter(|e| all || e.is_open()).collect();
    let mut out = String::new();
    if !on {
        out.push_str("Feedback is off in this repository (`xt init --feedback on` turns it on).\n");
    }
    if shown.is_empty() {
        out.push_str(match all {
            true => "No feedback recorded.\n",
            false => "No open feedback. `xt feedback list --all` includes what was passed on.\n",
        });
        return out;
    }
    for e in shown {
        let about = if e.about.is_empty() { String::new() } else { format!("  [{}]", e.about) };
        let also = if e.also.is_empty() { String::new() } else { format!("  +{}", e.also.len()) };
        let done = if e.is_open() { "" } else { "  (passed on)" };
        out.push_str(&format!(
            "{:<4} {:<8}{about}{also}{done}  {}  ({}, {} ago)\n",
            e.id,
            e.kind,
            first_line(&e.text, 90),
            e.author.wire,
            ago(now.saturating_sub(e.at_unix))
        ));
    }
    out.push_str("`xt feedback show <id>` shows one in full; `--same-as <id>` adds to one rather than repeating it.\n");
    out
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
    if let Some(d) = &e.done {
        let note = if d.note.is_empty() { String::new() } else { format!(": {}", d.note) };
        out.push_str(&format!("\nPassed on {}{note}\n", ymd(d.at_unix)));
    }
    out
}

/// The entries as a Markdown report for Crosstalk's developers.
pub fn report(repo: &Repo, entries: &[Entry], all: bool) -> String {
    let chosen: Vec<&Entry> = entries.iter().filter(|e| all || e.is_open()).collect();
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
        if all { "entries" } else { "entries not yet passed on" },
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
            let done = if e.is_open() { "" } else { " · passed on" };
            out.push_str(&format!("\n### {}{about}{seen}{done}\n\n{}\n\n", e.id, e.text));
            out.push_str(&format!("_{}_\n", signed(&e.author, e.at_unix, &e.version)));
            for a in &e.also {
                out.push_str(&format!("\nAlso: {}\n\n_{}_\n", a.text, signed(&a.author, a.at_unix, &a.version)));
            }
        }
    }
    out
}

/// A line for `xt doctor`.
pub fn describe(repo: &Repo) -> String {
    let entries = list(repo);
    let open = entries.iter().filter(|e| e.is_open()).count();
    match (repo.cfg.feedback, open) {
        (false, 0) => "off  [`xt init --feedback on` lets agents write down what to improve in Crosstalk]".to_string(),
        (false, n) => format!("off, {n} entry(ies) from before not yet passed on  [`xt feedback report`]"),
        (true, 0) => "on, nothing written yet  [`xt feedback report` gathers it]".to_string(),
        (true, n) => format!("on, {n} entry(ies) not yet passed on  [`xt feedback report` gathers them; `xt feedback done all` once passed on]"),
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
them. The owner gathers everything with `xt feedback report`; nothing leaves this
machine unless they pass it on.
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
}
