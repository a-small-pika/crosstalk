//! A read-only web page of the shared notes, the tasks and the wires, for
//! people to look at.
//! It is one self-contained file in Crosstalk's folder: no server, nothing to
//! install, and it opens from disk. Every note or task change writes it again
//! (see `notes::transact`), and `xt web` writes it on request.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::notes::Snapshot;
use crate::repo::{now_unix, Repo};
use crate::tasks::{self, Task};

const TEMPLATE: &str = include_str!("web.html");
/// Where the data goes in the template. It appears there exactly once.
const SLOT: &str = "__XT_DATA__";

#[derive(Serialize)]
struct Note {
    topic: String,
    entries: usize,
    /// The date of the newest entry, `YYYY-MM-DD`, or empty.
    updated: String,
    text: String,
}

/// A wire as the page shows it.
#[derive(Serialize)]
struct Wire {
    name: String,
    description: String,
    described: bool,
    branch: String,
    adopted: bool,
    from: Option<String>,
    created_unix: u64,
    author: Option<crate::ident::Author>,
    /// When it last landed, if it has since it was made.
    landed_unix: Option<u64>,
    /// Removed as soon as nothing uses it.
    queued: bool,
}

/// A landing, which stays on the page after its wire is removed.
#[derive(Serialize)]
struct Landing {
    wire: String,
    commit: String,
    when_unix: u64,
    description: String,
    author: Option<crate::ident::Author>,
    /// Each check run, as `command (12 s)`.
    checks: Vec<String>,
    /// Changed files no check limited to paths covered.
    uncovered: Vec<String>,
    /// Files kept with the landing (`xt evidence`), as `file:` links.
    evidence: Vec<(String, String)>,
}

#[derive(Serialize)]
struct Data {
    repo: String,
    generated: u64,
    notes: Vec<Note>,
    tasks: Vec<Task>,
    wires: Vec<Wire>,
    landings: Vec<Landing>,
}

/// The wires and the recent landings, from Crosstalk's own files.
fn wires_and_landings(repo: &Repo) -> (Vec<Wire>, Vec<Landing>) {
    let records = crate::checks::records(repo);
    let wires = repo
        .records()
        .into_iter()
        .map(|r| Wire {
            landed_unix: records
                .iter()
                .rev()
                .find(|l| l.wire == r.name && l.state == "landed" && l.when_unix >= r.created_unix)
                .map(|l| l.when_unix),
            description: r.about(),
            described: r.described,
            queued: r.remove_when_free.is_some(),
            name: r.name,
            branch: r.branch,
            adopted: r.adopted,
            from: r.from,
            created_unix: r.created_unix,
            author: r.author,
        })
        .collect();
    let landings = records
        .iter()
        .rev()
        .filter(|l| l.state == "landed")
        .take(50)
        .map(|l| Landing {
            wire: l.wire.clone(),
            commit: l.commit[..l.commit.len().min(10)].to_string(),
            when_unix: l.when_unix,
            description: l.description.clone(),
            author: l.author.clone(),
            checks: l.checks.iter().map(|c| format!("{} ({} s)", c.command, c.seconds)).collect(),
            uncovered: l.uncovered.iter().take(8).cloned().collect(),
            evidence: crate::evidence::of(repo, &l.commit)
                .iter()
                .map(|p| {
                    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    let url = format!("file:///{}", p.to_string_lossy().replace('\\', "/").trim_start_matches('/'));
                    (name, url)
                })
                .collect(),
        })
        .collect();
    (wires, landings)
}

pub fn path(repo: &Repo) -> PathBuf {
    repo.state.join("web").join("index.html")
}

/// Write the page from the notes as they are now.
pub fn write(repo: &Repo) -> Result<PathBuf> {
    let snap = crate::notes::snapshot(repo)?;
    write_from(repo, &snap, None)
}

/// Write the page from `snap`, with `changed` (file name, new text) in place
/// of that file. A writer passes what it has just saved, so the page costs no
/// further Git process: the snapshot's reader is still open.
pub fn write_from(repo: &Repo, snap: &Snapshot, changed: Option<(&str, &str)>) -> Result<PathBuf> {
    let _step = crate::trace::span("web page");
    let mut names: Vec<String> = snap.names().map(String::from).collect();
    if let Some((file, _)) = changed {
        if !names.iter().any(|n| n == file) {
            names.push(file.to_string());
        }
    }
    let mut notes = Vec::new();
    let mut task_list = Vec::new();
    for name in &names {
        let text = match changed {
            Some((file, body)) if file == name => body.trim_end().to_string(),
            _ => match snap.read(name)? {
                Some(text) => text,
                None => continue,
            },
        };
        if let Some(id) = name.strip_prefix("task-").and_then(|n| n.strip_suffix(".md")) {
            task_list.push(tasks::parse(id, &text));
        } else if let Some(topic) = name.strip_suffix(".md") {
            notes.push(note_of(topic, text));
        }
    }
    task_list.sort_by_key(|t| t.id.strip_prefix('t').and_then(|n| n.parse::<u32>().ok()).unwrap_or(u32::MAX));
    notes.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| a.topic.cmp(&b.topic)));
    let (wires, landings) = wires_and_landings(repo);
    let data = Data { repo: repo_name(&repo.main), generated: now_unix(), notes, tasks: task_list, wires, landings };
    save(&path(repo), &render(&data)?)
}

fn note_of(topic: &str, text: String) -> Note {
    let heads: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("## ")).collect();
    // Entry headings are `## YYYY-MM-DD by <author>`.
    let updated = heads
        .iter()
        .filter_map(|h| h.get(..10))
        .filter(|d| d.as_bytes().get(4) == Some(&b'-') && d.as_bytes().get(7) == Some(&b'-'))
        .max()
        .unwrap_or("")
        .to_string();
    Note { topic: topic.to_string(), entries: heads.len(), updated, text }
}

fn repo_name(main: &Path) -> String {
    main.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| main.display().to_string())
}

fn render(data: &Data) -> Result<String> {
    // `<` only ever appears inside JSON strings, where `\u003c` means the
    // same; escaping it keeps a note containing `</script>` from ending the
    // block the data sits in.
    let json = serde_json::to_string(data)?.replace('<', "\\u003c");
    Ok(TEMPLATE.replacen(SLOT, &json, 1))
}

/// Write through a temporary file and a rename, so a browser never reads a
/// half-written page and two writers never interleave.
fn save(file: &Path, page: &str) -> Result<PathBuf> {
    let dir = file.parent().context("the page has no folder")?;
    fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let tmp = dir.join(format!("index.html.{}.tmp", std::process::id()));
    fs::write(&tmp, page).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, file) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot replace {}", file.display()));
    }
    Ok(file.to_path_buf())
}

/// Open the page in the default browser.
pub fn open(page: &Path) -> Result<()> {
    let mut cmd = if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else {
        std::process::Command::new("xdg-open")
    };
    cmd.arg(page).status().context("could not start the browser")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_template_has_one_place_for_the_data() {
        assert_eq!(TEMPLATE.matches(SLOT).count(), 1);
    }

    #[test]
    fn note_text_cannot_end_the_data_block() {
        let data = Data {
            repo: "r".into(),
            generated: 0,
            notes: vec![note_of("x", "# x\n\n## 2026-11-29 by main\n\n</script><b>hi</b>".into())],
            tasks: Vec::new(),
            wires: Vec::new(),
            landings: Vec::new(),
        };
        let page = render(&data).unwrap();
        assert!(!page.contains("</script><b>"));
        assert!(page.contains("\\u003c/script>"));
    }

    #[test]
    fn a_note_is_dated_by_its_newest_entry() {
        let n = note_of("x", "# x\n\n## 2026-11-02 by a\n\none\n\n## 2026-11-29 by b\n\ntwo\n".into());
        assert_eq!((n.entries, n.updated.as_str()), (2, "2026-11-29"));
    }
}
