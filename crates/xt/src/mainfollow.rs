//! Bringing the main folder up to trunk after a landing, and saying exactly
//! what stopped it when that is not possible.
//!
//! Git's fast-forward stops on a local change to a file it has to write, and
//! on Windows also on a file another program holds open. In the second case
//! it has often written most files already, while HEAD and the index stay
//! where they were: those files then look like local changes, and every
//! later fast-forward stops on them as well. So before giving up, each file
//! trunk changes is compared with both versions. Files already at trunk's
//! version are staged as they are, which lets Git finish; only real local
//! changes, and files Git could not write, are left for a person.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::git::{git, git_stdin};
use crate::repo::{now_unix, Repo};
use crate::wire;

/// Files a note names at most.
const NAMED: usize = 6;

/// One path trunk changes, as `git diff-tree --raw` gives it.
#[derive(Clone, Debug)]
struct Change {
    path: String,
    old_mode: String,
    old: String,
    new_mode: String,
    new: String,
}

fn is_null(id: &str) -> bool {
    id.bytes().all(|b| b == b'0')
}

/// Every path that differs between `from` and `to`, with both blobs.
fn changes(main: &Path, from: &str, to: &str) -> Result<Vec<Change>> {
    let raw = git(main, ["diff-tree", "-r", "-z", "--no-renames", "--no-commit-id", from, to])?;
    let mut out = Vec::new();
    let mut fields = raw.split('\0');
    while let Some(meta) = fields.next() {
        let Some(meta) = meta.strip_prefix(':') else { continue };
        let Some(path) = fields.next() else { break };
        let parts: Vec<&str> = meta.split(' ').collect();
        if parts.len() < 4 {
            continue;
        }
        out.push(Change {
            path: path.to_string(),
            old_mode: parts[0].to_string(),
            new_mode: parts[1].to_string(),
            old: parts[2].to_string(),
            new: parts[3].to_string(),
        });
    }
    Ok(out)
}

/// Where a file trunk changes stands in the main folder.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stands {
    /// Already as trunk has it.
    New,
    /// As the folder's own commit has it, or missing where trunk has it:
    /// Git may write it.
    Old,
    /// Neither: a change of someone's own, which Git must not overwrite.
    Local,
}

/// Where each change stands, by hashing the files the folder has, as Git
/// would store them.
fn classify(main: &Path, list: &[Change]) -> Vec<Stands> {
    let present: Vec<usize> = (0..list.len())
        .filter(|&i| fs::symlink_metadata(main.join(&list[i].path)).is_ok_and(|m| m.is_file()))
        .collect();
    let input: String = present.iter().map(|&i| format!("{}\n", list[i].path)).collect();
    let hashes: Vec<String> = match present.is_empty() {
        true => Vec::new(),
        false => git_stdin(main, ["hash-object", "--stdin-paths"], input.as_bytes(), &[])
            .map(|out| out.lines().map(String::from).collect())
            .unwrap_or_default(),
    };
    list.iter()
        .enumerate()
        .map(|(i, c)| match present.iter().position(|&p| p == i) {
            // Missing: right where trunk deletes it, otherwise still to write.
            None if is_null(&c.new) => Stands::New,
            None if fs::symlink_metadata(main.join(&c.path)).is_err() => Stands::Old,
            None => Stands::Local,
            Some(at) => match hashes.get(at) {
                Some(h) if *h == c.new => Stands::New,
                Some(h) if *h == c.old => Stands::Old,
                _ => Stands::Local,
            },
        })
        .collect()
}

/// Stage `list` as trunk has it (or as `from` had it, to undo that).
fn set_index(main: &Path, list: &[&Change], trunks: bool) -> Result<()> {
    let mut input = Vec::new();
    for c in list {
        let (mode, id) = match trunks {
            true => (&c.new_mode, &c.new),
            false => (&c.old_mode, &c.old),
        };
        let line = match is_null(id) {
            true => format!("0 {}\t{}", "0".repeat(id.len().max(40)), c.path),
            false => format!("{mode} {id}\t{}", c.path),
        };
        input.extend_from_slice(line.as_bytes());
        input.push(0);
    }
    git_stdin(main, ["update-index", "-z", "--index-info"], &input, &[])?;
    Ok(())
}

/// What Git said, without its progress lines and the file lists that the
/// note gives in its own words.
fn git_reason(error: &str) -> String {
    let text = error.split_once(" failed: ").map(|(_, rest)| rest).unwrap_or(error);
    let lines: Vec<&str> = text
        .split(['\n', '\r'])
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty() && !l.starts_with('\t') && !l.starts_with("    "))
        .filter(|l| !l.starts_with("Updating") && !l.starts_with("Aborting") && !l.starts_with("Please "))
        .collect();
    let errors: Vec<&str> = lines.iter().copied().filter(|l| l.starts_with("error:") || l.starts_with("fatal:")).collect();
    let chosen = if errors.is_empty() { lines } else { errors };
    let mut reason: Vec<String> =
        chosen.iter().take(3).map(|l| l.trim().trim_end_matches([':', '.']).to_string()).collect();
    if chosen.len() > 3 {
        reason.push(format!("and {} more", chosen.len() - 3));
    }
    reason.join("; ")
}

fn names(list: &[&Change]) -> String {
    let paths: Vec<String> = list.iter().map(|c| c.path.clone()).collect();
    crate::checks::name_some(&paths, NAMED)
}

/// Programs holding any of `paths` open, by name and process id.
fn holders(main: &Path, paths: &[&Change]) -> Vec<String> {
    let roots: Vec<String> = paths.iter().take(NAMED).map(|c| crate::procs::fold(&main.join(&c.path))).collect();
    let open = crate::procs::open_under(&roots);
    if open.is_empty() {
        return Vec::new();
    }
    let procs = crate::procs::list();
    let mut out: Vec<String> = Vec::new();
    for (pid, _) in open {
        let name = procs.iter().find(|p| p.pid == pid).map(|p| p.name.clone()).unwrap_or_else(|| "a program".into());
        let one = format!("{name} (pid {pid})");
        if !out.contains(&one) {
            out.push(one);
        }
    }
    out
}

/// What the main folder's own files mean for a landing of `merged`, before it
/// is made: said in a dry run, when there is something to say.
#[derive(Serialize, Debug, Default)]
pub struct Foreseen {
    /// Changed there, and otherwise by the landing: the folder stays behind.
    pub in_the_way: Vec<String>,
    /// Changed there just as the landing has them.
    pub same: Vec<String>,
}

pub fn foresee(repo: &Repo, merged: &str) -> Option<Foreseen> {
    let branch = crate::plug::trunk_branch_recorded(repo)?;
    if crate::plug::main_branch_of(repo).as_deref() != Some(branch.as_str()) {
        return None;
    }
    let list = changes(&repo.main, "HEAD", merged).ok()?;
    let mut out = Foreseen::default();
    for (change, stands) in list.iter().zip(classify(&repo.main, &list)) {
        // A file trunk deletes that is gone already is nobody's edit to name.
        match stands {
            Stands::Local => out.in_the_way.push(change.path.clone()),
            Stands::New if !is_null(&change.new) => out.same.push(change.path.clone()),
            _ => {}
        }
    }
    (!out.in_the_way.is_empty() || !out.same.is_empty()).then_some(out)
}

impl Foreseen {
    pub fn describe(&self) -> String {
        let mut out = String::new();
        if !self.in_the_way.is_empty() {
            out.push_str(&format!(
                "MAIN FOLDER: {} file(s) this changes also have uncommitted edits there: {}. The work still lands on \
                 trunk, and the edits stay, but the main folder is left behind trunk until its owner commits, moves or \
                 discards them.",
                self.in_the_way.len(),
                crate::checks::name_some(&self.in_the_way, NAMED)
            ));
        }
        if !self.same.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&format!(
                "Uncommitted in the main folder with the very content that would land, so taken as they are: {}.",
                crate::checks::name_some(&self.same, NAMED)
            ));
        }
        out
    }
}

/// Fast-forward the main folder, at `head`, to `trunk`. Returns whether its
/// files now match trunk, and a note that names whatever stopped it.
pub fn fast_forward(repo: &Repo, head: &str, trunk: &str) -> (bool, String) {
    let main = &repo.main;
    let list = match changes(main, head, trunk) {
        Ok(list) => list,
        Err(e) => return (false, format!("could not compare it with trunk: {}", git_reason(&format!("{e:#}")))),
    };
    // Files trunk adds that the folder already has, untracked or ignored:
    // Git would refuse the first kind and overwrite the second without asking.
    // The same content is no loss either way; anything else is.
    let in_way: Vec<Change> = list
        .iter()
        .filter(|c| is_null(&c.old) && fs::symlink_metadata(main.join(&c.path)).is_ok())
        .cloned()
        .collect();
    let mut staged: Vec<Change> = Vec::new();
    if !in_way.is_empty() {
        let stands = classify(main, &in_way);
        let blocked: Vec<&Change> = in_way.iter().zip(&stands).filter(|(_, s)| **s != Stands::New).map(|(c, _)| c).collect();
        if !blocked.is_empty() {
            let note = format!(
                "files trunk adds are already here, untracked or ignored, with other content: {}. Git would overwrite \
                 or refuse them; move them away, then `xt sync` in the main folder",
                names(&blocked)
            );
            remember(repo, trunk, &note);
            return (false, note);
        }
        staged = in_way;
    }
    let first = (|| -> Result<()> {
        if !staged.is_empty() {
            set_index(main, &staged.iter().collect::<Vec<_>>(), true)?;
        }
        wire::move_to(repo, main, trunk)
    })();
    let error = match first {
        Ok(()) => return done(repo, main, 0),
        Err(e) => format!("{e:#}"),
    };
    // Stopped: see where every file stands.
    let stands = classify(main, &list);
    let pick = |want: Stands| -> Vec<&Change> { list.iter().zip(&stands).filter(|(_, s)| **s == want).map(|(c, _)| c).collect() };
    let (new, old, local) = (pick(Stands::New), pick(Stands::Old), pick(Stands::Local));
    // Written by an earlier attempt, or by hand: take them as they are.
    let to_stage: Vec<&Change> = new.iter().copied().filter(|c| !is_null(&c.new)).collect();
    if local.is_empty() && !to_stage.is_empty() {
        let again = set_index(main, &to_stage, true).and_then(|_| wire::move_to(repo, main, trunk));
        match again {
            Ok(()) => return done(repo, main, to_stage.len()),
            Err(_) => {
                // Leave the index as it was found.
                let mut undo: Vec<&Change> = to_stage.clone();
                undo.extend(staged.iter());
                let _ = set_index(main, &undo, false);
            }
        }
    } else if !staged.is_empty() {
        let _ = set_index(main, &staged.iter().collect::<Vec<_>>(), false);
    }
    let mut parts = vec![format!("Git stopped: {}", git_reason(&error))];
    if !local.is_empty() {
        parts.push(format!(
            "changed here and by trunk: {} (commit, move or discard these changes)",
            names(&local)
        ));
    }
    let written = new.len();
    if written > 0 && !old.is_empty() {
        parts.push(format!(
            "PARTLY UPDATED: {written} of {} file(s) are already at trunk's version, while the branch and index are not; \
             still old: {}",
            list.len(),
            names(&old)
        ));
        let held = holders(main, &old);
        if !held.is_empty() {
            parts.push(format!("held open by {}: close it", held.join(", ")));
        }
    }
    parts.push(
        "trunk itself is safe; `xt sync` in the main folder tries again, and so does the next landing".to_string(),
    );
    // One sentence per part, each starting with a capital.
    let note = parts
        .iter()
        .map(|p| {
            let mut chars = p.chars();
            chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(". ");
    remember(repo, trunk, &note);
    (false, note)
}

fn done(repo: &Repo, main: &Path, taken: usize) -> (bool, String) {
    wire::after_merge(repo, main);
    let _ = fs::remove_file(file(repo));
    match taken {
        0 => (true, "fast-forwarded".into()),
        n => (
            true,
            format!("fast-forwarded; {n} file(s) an earlier attempt had already brought to trunk's version were taken as they were"),
        ),
    }
}

/// Why the main folder was last left behind, for `xt status` and the
/// session note.
#[derive(Serialize, Deserialize)]
struct Behind {
    at_unix: u64,
    trunk: String,
    note: String,
}

fn file(repo: &Repo) -> PathBuf {
    repo.state.join("main-behind.json")
}

/// Record why the main folder did not follow.
pub fn remember(repo: &Repo, trunk: &str, note: &str) {
    let behind = Behind { at_unix: now_unix(), trunk: trunk.to_string(), note: note.to_string() };
    if let Ok(body) = serde_json::to_vec_pretty(&behind) {
        let _ = crate::repo::atomic_write(file(repo), body);
    }
}

/// One line when the main folder is on the trunk branch and behind trunk:
/// how far, since when, and why. `None` when it is level, or follows
/// nothing.
pub fn behind_line(repo: &Repo) -> Option<String> {
    let branch = crate::plug::trunk_branch_recorded(repo)?;
    if crate::plug::main_branch_of(repo).as_deref() != Some(branch.as_str()) {
        return None;
    }
    let tip = crate::git::ref_commit(&repo.main, &format!("refs/heads/{branch}"))?;
    let trunk = repo.trunk_commit().ok().filter(|t| !t.is_empty())?;
    if tip == trunk || !crate::git::git_ok(&repo.main, ["merge-base", "--is-ancestor", &tip, &trunk]) {
        return None;
    }
    let count = git(&repo.main, ["rev-list", "--count", &format!("{tip}..{trunk}")]).ok()?;
    let why = fs::read(file(repo))
        .ok()
        .and_then(|b| serde_json::from_slice::<Behind>(&b).ok())
        .map(|b| format!(" since {} ago: {}", crate::checks::ago(now_unix().saturating_sub(b.at_unix)), b.note))
        .unwrap_or_else(|| ". `xt sync` in the main folder brings it up".to_string());
    Some(format!("MAIN FOLDER BEHIND: {count} commit(s) behind trunk, so what runs from it is old{why}."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gits_reason_leaves_out_progress_and_file_lists() {
        let err = "git -c x merge --ff-only --quiet abc failed: Updating files:  50% (1/2)\rUpdating files: 100% (2/2), done.\n\
                   error: unable to unlink old 'a/b.txt': Invalid argument\nAborting";
        assert_eq!(git_reason(err), "error: unable to unlink old 'a/b.txt': Invalid argument");
        let err = "git merge failed: error: Your local changes to the following files would be overwritten by merge:\n\
                   \tsrc/x.rs\nPlease commit your changes or stash them before you merge.\nAborting";
        assert_eq!(git_reason(err), "error: Your local changes to the following files would be overwritten by merge");
    }
}
