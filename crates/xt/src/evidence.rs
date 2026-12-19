//! Evidence kept with a landing: what was verified outside the plug's own
//! checks, such as a long game run's log, before-and-after timings or
//! picture diffs. A landing record names only the gate's checks; the files
//! kept here say what else was looked at, and `xt status` and the notes page
//! point to them.
//!
//! Files are copied into Crosstalk's state, one folder per landed commit, so
//! they outlive the wire and the scratch folder they were written in.
//! Evidence given in a wire before it lands waits with the wire, and goes
//! with its landing when it plugs, whoever plugs it.

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

use crate::repo::Repo;

/// Larger files are refused: evidence is a log or a report, not a build.
const MAX_FILE: u64 = 200 << 20;

fn root(repo: &Repo) -> PathBuf {
    repo.state.join("evidence")
}

/// The folder of one landed commit's evidence, named by its first 12 digits.
fn folder(repo: &Repo, commit: &str) -> PathBuf {
    root(repo).join(&commit[..commit.len().min(12)])
}

/// Check that every evidence path is an existing file within [`MAX_FILE`].
pub fn validate(files: &[PathBuf]) -> Result<()> {
    for file in files {
        let meta = fs::metadata(file).with_context(|| {
            format!(
                "the evidence file {} cannot be read. Evidence is a file (a log, timings, a picture); for a few words \
                 of what you verified, give them as a note instead: --evidence-note \"<text>\" (`xt evidence add --note`)",
                file.display()
            )
        })?;
        if !meta.is_file() {
            bail!("{} is not a file: give the files themselves, or an archive of a folder", file.display());
        }
        if meta.len() > MAX_FILE {
            bail!(
                "{} is {}, more than evidence should be ({}): keep a summary, or a link to it in a note",
                file.display(),
                crate::repo::human(meta.len()),
                crate::repo::human(MAX_FILE)
            );
        }
    }
    Ok(())
}

/// Keep copies of `files` with the landing of `commit`. Returns where each
/// one is kept. A name already kept there gets a number.
pub fn add(repo: &Repo, commit: &str, files: &[PathBuf], alias: Option<&str>) -> Result<Vec<PathBuf>> {
    let kept = copy_into(&folder(repo, commit), files, alias)?;
    let _ = crate::web::write(repo);
    Ok(kept)
}

/// As [`add`], without rewriting the notes web page (for callers that write it once).
pub fn add_quiet(repo: &Repo, commit: &str, files: &[PathBuf]) -> Result<Vec<PathBuf>> {
    copy_into(&folder(repo, commit), files, None)
}

/// Where evidence given in a wire waits until the wire lands.
fn waiting_folder(repo: &Repo, wire: &str) -> PathBuf {
    root(repo).join("waiting").join(crate::repo::dir_name(wire))
}

/// Keep copies of `files` with `wire` until it lands; see [`land_waiting`].
pub fn add_waiting(repo: &Repo, wire: &str, files: &[PathBuf], alias: Option<&str>) -> Result<Vec<PathBuf>> {
    copy_into(&waiting_folder(repo, wire), files, alias)
}

/// Keep `text` as a note of evidence: with the landing of `commit`, or
/// waiting with `wire`. A note is a file like any other evidence.
pub fn add_note(repo: &Repo, to: Target, text: &str) -> Result<PathBuf> {
    let text = text.trim();
    if text.is_empty() {
        bail!("the note is empty: say what you verified, how, and what it showed");
    }
    // Written under its own name first, so that it is kept as `note.md`.
    let scratch = root(repo).join(format!(".note-{}", std::process::id()));
    fs::create_dir_all(&scratch)?;
    let file = scratch.join("note.md");
    fs::write(&file, format!("{text}\n"))?;
    let kept = match to {
        Target::Landing(commit) => add_quiet(repo, commit, std::slice::from_ref(&file)),
        Target::Waiting(wire) => add_waiting(repo, wire, std::slice::from_ref(&file), None),
    };
    let _ = fs::remove_dir_all(&scratch);
    Ok(kept?.remove(0))
}

/// Where evidence goes.
pub enum Target<'a> {
    /// With the landing of this commit.
    Landing(&'a str),
    /// With this wire, until it lands.
    Waiting(&'a str),
}

/// The evidence waiting with `wire`, oldest first.
pub fn waiting(repo: &Repo, wire: &str) -> Vec<PathBuf> {
    files_in(&waiting_folder(repo, wire))
}

/// Move what waits with `wire` to the landing of `commit`. Returns where
/// each file is kept now.
pub fn land_waiting(repo: &Repo, wire: &str, commit: &str) -> Vec<PathBuf> {
    let from = waiting_folder(repo, wire);
    let files = files_in(&from);
    if files.is_empty() {
        return Vec::new();
    }
    match copy_into(&folder(repo, commit), &files, None) {
        Ok(kept) => {
            let _ = fs::remove_dir_all(&from);
            kept
        }
        Err(e) => {
            eprintln!("crosstalk: the evidence waiting with wire {wire} could not be moved to its landing: {e:#}");
            Vec::new()
        }
    }
}

/// Forget what waits with a wire that is removed without landing.
pub fn forget_waiting(repo: &Repo, wire: &str) {
    let _ = fs::remove_dir_all(waiting_folder(repo, wire));
}

fn copy_into(dir: &Path, files: &[PathBuf], alias: Option<&str>) -> Result<Vec<PathBuf>> {
    if let Some(n) = alias {
        if files.len() != 1
            || n.is_empty()
            || n.contains(['/', '\\', ':'])
            || n.ends_with([' ', '.'])
            || n.chars().any(char::is_control)
        {
            bail!("--name requires one file and a plain filename");
        }
    }
    validate(files)?;
    let dir = dir.to_path_buf();
    fs::create_dir_all(&dir)?;
    let mut kept = Vec::new();
    for file in files {
        let name = alias
            .map(String::from)
            .or_else(|| file.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "evidence".into());
        let mut dest = dir.join(&name);
        let mut n = 2;
        while dest.exists() {
            let (stem, ext) = match name.rsplit_once('.') {
                Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
                _ => (name.clone(), String::new()),
            };
            dest = dir.join(format!("{stem}-{n}{ext}"));
            n += 1;
        }
        fs::copy(file, &dest).with_context(|| format!("keeping {}", file.display()))?;
        kept.push(dest);
    }
    Ok(kept)
}

/// The evidence kept with the landing of `commit`, oldest first.
pub fn of(repo: &Repo, commit: &str) -> Vec<PathBuf> {
    if commit.is_empty() {
        return Vec::new();
    }
    files_in(&folder(repo, commit))
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<(std::time::SystemTime, PathBuf)> = fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().is_file())
                .map(|e| (e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), e.path()))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out.into_iter().map(|(_, p)| p).collect()
}

/// The landed commit `which` names: `last` (or nothing) for the latest
/// landing, else a commit or the start of one, which must have landed.
pub fn landing(repo: &Repo, which: Option<&str>) -> Result<crate::checks::Record> {
    let landed: Vec<crate::checks::Record> =
        crate::checks::records(repo).into_iter().filter(|r| r.state == "landed").collect();
    match which {
        None | Some("last") => landed.last().cloned().context("nothing has landed yet"),
        Some(c) => {
            let c = c.trim().to_lowercase();
            landed
                .iter()
                .rev()
                .find(|r| r.commit.starts_with(&c) || r.wire.to_lowercase() == c)
                .cloned()
                .with_context(|| format!("no landing on record matches `{c}`: give a landed commit or wire name, or `last`"))
        }
    }
}

/// Where the evidence of every landing on record is, newest first, for the
/// notes page: (wire, commit, files).
pub fn all(repo: &Repo) -> Vec<(String, String, Vec<PathBuf>)> {
    let mut out = Vec::new();
    for r in crate::checks::records(repo).into_iter().rev().filter(|r| r.state == "landed") {
        let files = of(repo, &r.commit);
        if !files.is_empty() {
            out.push((r.wire.clone(), r.commit.clone(), files));
        }
    }
    out
}

/// Whether `path` is a kept evidence file, so the page may link to it.
#[allow(dead_code)]
pub fn is_evidence(repo: &Repo, path: &Path) -> bool {
    path.starts_with(root(repo))
}
