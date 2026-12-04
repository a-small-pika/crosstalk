//! Shared notes: Markdown files that live on `refs/crosstalk/notes`, outside
//! every wire, with full Git history. One file per topic. Tasks are stored
//! the same way (see `tasks.rs`).

use anyhow::{bail, Context, Result};

use crate::git::{git, git_stdin, identity};
use crate::repo::{now_unix, Repo};

pub const NOTES_REF: &str = "refs/crosstalk/notes";

fn valid_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic.len() <= 60
        && !topic.starts_with("task-")
        && topic.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
}

/// The stored files as they are at one moment. One Git process serves the
/// whole snapshot: the list of files and then each file that is read. Asking
/// Git separately for each note took a twentieth of a second apiece, at
/// every session start.
pub struct Snapshot {
    /// The commit the snapshot is of, or `None` when nothing is stored yet.
    head: Option<String>,
    /// `(file name, blob id)`.
    files: Vec<(String, String)>,
    reader: std::cell::RefCell<Option<crate::git::Reader>>,
}

impl Snapshot {
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.files.iter().map(|(n, _)| n.as_str())
    }

    pub fn read(&self, file: &str) -> Result<Option<String>> {
        let Some((_, blob)) = self.files.iter().find(|(n, _)| n == file) else { return Ok(None) };
        let mut reader = self.reader.borrow_mut();
        let Some(reader) = reader.as_mut() else { return Ok(None) };
        match reader.get(blob)? {
            Some((_, _, body)) => Ok(Some(String::from_utf8_lossy(&body).trim_end().to_string())),
            None => Ok(None),
        }
    }
}

pub fn snapshot(repo: &Repo) -> Result<Snapshot> {
    let empty = || Snapshot { head: None, files: Vec::new(), reader: std::cell::RefCell::new(None) };
    // No notes yet: Git's files say so without starting Git.
    let Some(head) = crate::git::ref_commit(&repo.main, NOTES_REF) else { return Ok(empty()) };
    let mut reader = crate::git::Reader::open(&repo.main)?;
    let Some((_, _, tree)) = reader.get(&format!("{head}^{{tree}}"))? else { return Ok(empty()) };
    let files = crate::git::parse_tree(&tree).into_iter().filter(|(_, _, folder)| !folder).map(|(n, id, _)| (n, id)).collect();
    Ok(Snapshot { head: Some(head), files, reader: std::cell::RefCell::new(Some(reader)) })
}

/// Write one file: `change` sees the current files and returns the file to
/// write and its new content. If another writer gets in first, `change` runs
/// again on the newer state, so nobody's entry is lost.
pub fn transact(
    repo: &Repo,
    message: &str,
    change: &dyn Fn(&Snapshot) -> Result<(String, String)>,
) -> Result<String> {
    let main = &repo.main;
    // Writers on this machine take turns, so any number at once all get in.
    // The compare-and-swap below stays as the guard against a writer that
    // does not take the lock, such as an older xt.
    let _turn = crate::slots::acquire_quiet(repo, "notes")?;
    for attempt in 0..8u64 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(40 * attempt));
        }
        let snap = snapshot(repo)?;
        let old = snap.head.clone();
        let (file, body) = change(&snap)?;
        let blob = git_stdin(main, ["hash-object", "-w", "--stdin"], body.as_bytes(), &[])?;
        let mut list = snap.files.clone();
        list.retain(|(n, _)| *n != file);
        list.push((file.clone(), blob));
        list.sort();
        let tree_input: String = list.iter().map(|(n, b)| format!("100644 blob {b}\t{n}\n")).collect();
        let tree = git_stdin(main, ["mktree"], tree_input.as_bytes(), &[])?;
        let mut args = vec!["commit-tree".to_string(), tree, "-m".to_string(), message.to_string()];
        if let Some(parent) = &old {
            args.push("-p".into());
            args.push(parent.clone());
        }
        let commit = git_stdin(main, &args, b"", &identity())?;
        // Compare-and-swap: another agent may have written in between.
        let expected = old.clone().unwrap_or_else(|| "0".repeat(40));
        if git(main, ["update-ref", NOTES_REF, &commit, &expected]).is_ok() {
            // The people's page follows every change. It is written while the
            // turn is still held, so pages from two writers never cross. A
            // page that cannot be written does not undo the save.
            if let Err(e) = crate::web::write_from(repo, &snap, Some((&file, &body))) {
                eprintln!("xt: saved, but the notes page was not updated: {e:#}");
            }
            return Ok(file);
        }
    }
    bail!("could not save: other writers kept winning")
}

/// Files to write: `(path, content)`.
type Entries = Vec<(String, String)>;

/// Write multiple files in one commit on the notes ref, regenerating the web
/// page once.
pub fn transact_many(
    repo: &Repo,
    message: &str,
    change: &dyn Fn(&Snapshot) -> Result<Entries>,
) -> Result<usize> {
    let main = &repo.main;
    let _turn = crate::slots::acquire_quiet(repo, "notes")?;
    for attempt in 0..8u64 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(40 * attempt));
        }
        let snap = snapshot(repo)?;
        let old = snap.head.clone();
        let updates = change(&snap)?;
        if updates.is_empty() {
            return Ok(0);
        }
        let mut list = snap.files.clone();
        for (file, body) in &updates {
            let blob = git_stdin(main, ["hash-object", "-w", "--stdin"], body.as_bytes(), &[])?;
            list.retain(|(n, _)| n != file);
            list.push((file.clone(), blob));
        }
        list.sort();
        let tree_input: String = list.iter().map(|(n, b)| format!("100644 blob {b}\t{n}\n")).collect();
        let tree = git_stdin(main, ["mktree"], tree_input.as_bytes(), &[])?;
        let mut args = vec!["commit-tree".to_string(), tree, "-m".to_string(), message.to_string()];
        if let Some(parent) = &old {
            args.push("-p".into());
            args.push(parent.clone());
        }
        let commit = git_stdin(main, &args, b"", &identity())?;
        let expected = old.clone().unwrap_or_else(|| "0".repeat(40));
        if git(main, ["update-ref", NOTES_REF, &commit, &expected]).is_ok() {
            if let Err(e) = crate::web::write(repo) {
                eprintln!("xt: saved, but the notes page was not updated: {e:#}");
            }
            return Ok(updates.len());
        }
    }
    bail!("could not save: other writers kept winning")
}

/// Append an entry to a topic, creating the topic if needed. The entry is
/// headed with its time and wire, and says which model, conversation and
/// transcript wrote it.
pub fn add(repo: &Repo, topic: &str, text: &str, author: &crate::ident::Author) -> Result<()> {
    if !valid_topic(topic) {
        bail!("topic names use lower-case letters, digits, `-`, `_` and `.`, and do not start with `task-`");
    }
    let file = format!("{topic}.md");
    let who = &author.wire;
    let by = author.bracket();
    let by = by.trim_start_matches('[').trim_end_matches(']');
    // What the entry was written against, so that a reader learns when the
    // files it talks about have changed since.
    let against = match repo.trunk_commit() {
        Ok(trunk) => {
            let paths = mentioned(repo, &trunk, text);
            match paths.is_empty() {
                true => String::new(),
                false => format!(
                    "{MARK}{}; mentions {}.*\n",
                    &trunk[..trunk.len().min(12)],
                    paths.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ")
                ),
            }
        }
        Err(_) => String::new(),
    };
    transact(repo, &format!("note: {topic} ({who})"), &|snap| {
        let before = match snap.read(&file)? {
            Some(text) => text + "\n",
            None => format!("# {topic}\n"),
        };
        Ok((
            file.clone(),
            format!("{before}\n## {} by {who}\n\n*{by}*\n{against}\n{}\n", crate::repo::stamp(now_unix()), text.trim()),
        ))
    })?;
    Ok(())
}

/// How an entry says what it was written against.
const MARK: &str = "*Written against trunk ";

/// The paths in `text` that trunk has, files or folders: words with a `/`
/// or an extension, looked up in one call.
fn mentioned(repo: &Repo, trunk: &str, text: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || "`'\"()[]<>,;".contains(c)) {
        let w = word.trim_matches(|c: char| ".:!?*".contains(c)).replace('\\', "/");
        let w = w.trim_start_matches("./").trim_end_matches('/').to_string();
        if w.len() < 3 || w.len() > 200 || w.contains("://") || w.starts_with('-') || w.contains("..") {
            continue;
        }
        let has_ext = w.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && (1..=6).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric())
        });
        if (w.contains('/') || has_ext) && !words.contains(&w) {
            words.push(w);
        }
    }
    words.truncate(40);
    if words.is_empty() {
        return words;
    }
    let mut args = vec!["--literal-pathspecs", "ls-tree", "--name-only", trunk, "--"];
    args.extend(words.iter().map(String::as_str));
    let found = git(&repo.main, args).unwrap_or_default();
    let found: Vec<&str> = found.lines().collect();
    words.into_iter().filter(|w| found.contains(&w.as_str())).collect()
}

/// The commit and paths an entry's mark line names.
fn read_mark(line: &str) -> Option<(String, Vec<String>)> {
    let rest = line.strip_prefix(MARK)?;
    let (commit, rest) = rest.split_once(';')?;
    let paths = rest.split('`').skip(1).step_by(2).map(String::from).collect::<Vec<_>>();
    Some((commit.trim().to_string(), paths))
}

/// `text` with a line after each entry whose files trunk has changed since
/// it was written.
fn flag_stale(repo: &Repo, text: &str) -> String {
    let Ok(trunk) = repo.trunk_commit() else { return text.to_string() };
    let mut changed_since: std::collections::HashMap<String, Option<Vec<String>>> = Default::default();
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        out.push_str(line);
        out.push('\n');
        let Some((commit, paths)) = read_mark(line) else { continue };
        if trunk.starts_with(&commit) {
            continue;
        }
        let changed = changed_since.entry(commit.clone()).or_insert_with(|| {
            git(&repo.main, ["diff", "--name-only", "--no-renames", &commit, &trunk])
                .ok()
                .map(|o| o.lines().map(String::from).collect())
        });
        let Some(changed) = changed else { continue };
        let hit: Vec<String> = paths
            .iter()
            .filter(|p| changed.iter().any(|f| f == *p || f.starts_with(&format!("{p}/"))))
            .map(|p| format!("`{p}`"))
            .collect();
        if !hit.is_empty() {
            out.push_str(&format!(
                "*Possibly stale: trunk has changed {} since this was written; check before relying on it.*\n",
                hit.join(", ")
            ));
        }
    }
    out
}

pub struct Summary {
    pub topic: String,
    pub entries: usize,
    pub last_line: String,
}

/// Every note topic, most recently changed first. Tasks are not notes.
pub fn list(repo: &Repo) -> Result<Vec<Summary>> {
    let snap = snapshot(repo)?;
    let mut out = Vec::new();
    // Order by the latest recent commit that touched each file (bounded so
    // long task histories do not slow down every session start).
    let recent = git(&repo.main, ["log", "-n", "200", "--format=", "--name-only", NOTES_REF]).unwrap_or_default();
    let mut order: Vec<String> = Vec::new();
    for name in recent.lines().filter(|l| !l.is_empty()) {
        if !order.iter().any(|n| n == name) {
            order.push(name.to_string());
        }
    }
    let all: Vec<String> = snap.names().map(String::from).collect();
    for name in order.iter().chain(all.iter().filter(|n| !order.contains(n))) {
        if name.starts_with("task-") {
            continue;
        }
        let Some(text) = snap.read(name)? else { continue };
        out.push(Summary {
            topic: name.trim_end_matches(".md").to_string(),
            entries: text.lines().filter(|l| l.starts_with("## ")).count(),
            last_line: text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").to_string(),
        });
    }
    Ok(out)
}

/// A topic in full, with a line after each entry whose files have changed
/// on trunk since it was written.
pub fn show(repo: &Repo, topic: &str) -> Result<String> {
    let text = snapshot(repo)?
        .read(&format!("{topic}.md"))?
        .with_context(|| format!("no note called `{topic}`"))?;
    Ok(flag_stale(repo, &text))
}

/// Lines containing `query`, case-insensitively, as `(topic, line)`.
pub fn search(repo: &Repo, query: &str) -> Result<Vec<(String, String)>> {
    let snap = snapshot(repo)?;
    let needle = query.to_lowercase();
    let mut hits = Vec::new();
    let names: Vec<String> = snap.names().map(String::from).collect();
    for name in names {
        let Some(text) = snap.read(&name)? else { continue };
        for line in text.lines() {
            if line.to_lowercase().contains(&needle) {
                hits.push((name.trim_end_matches(".md").to_string(), line.to_string()));
            }
        }
    }
    Ok(hits)
}
