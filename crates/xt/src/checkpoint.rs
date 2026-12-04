//! Checkpoints: uncommitted work in a wire, saved as a Git commit on
//! `refs/crosstalk/keep/<wire>`. The wire's own index and branch are untouched.

use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::git::{git, git_env, git_stdin, identity};
use crate::repo::{dir_name, now_unix, ymd, Repo};
use crate::wire;

pub fn ref_for(name: &str) -> String {
    format!("refs/crosstalk/keep/{}", dir_name(name))
}

/// Save the wire's uncommitted work. Returns the checkpoint commit, or
/// `None` when there was nothing to save.
///
/// Only the paths that differ are put into the checkpoint's index. Asking
/// Git to add everything (`git add -A`) made it look at every file of the
/// repository again, which took several seconds in a large one, after every
/// burst of edits.
pub fn save(repo: &Repo, root: &Path, name: &str) -> Result<Option<String>> {
    let Some(commit) = snapshot(root, &format!("checkpoint of {name} on {}", ymd(now_unix())))? else { return Ok(None) };
    git(&repo.main, ["update-ref", &ref_for(name), &commit])?;
    Ok(Some(commit))
}

/// A commit of the worktree's files as they are now, uncommitted and
/// untracked ones included, on top of its HEAD, made without touching its
/// branch, its index or any ref. `None` when nothing is uncommitted.
pub fn snapshot(root: &Path, message: &str) -> Result<Option<String>> {
    let listing = wire::status(root, &["-z", "--untracked-files=all"])?;
    snapshot_from(root, &listing, message)
}

/// As [`snapshot`], from a listing of `git status --porcelain -z
/// --untracked-files=all` the caller already has.
pub fn snapshot_from(root: &Path, listing: &str, message: &str) -> Result<Option<String>> {
    // Each entry is `XY path`; a rename or copy is followed by its old path.
    let mut paths: Vec<&str> = Vec::new();
    let mut fields = listing.split('\0');
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (state, path) = entry.split_at(3);
        paths.push(path);
        if state.contains('R') || state.contains('C') {
            if let Some(old) = fields.next() {
                paths.push(old);
            }
        }
    }
    if paths.is_empty() {
        return Ok(None);
    }
    let git_dir = wire::git_dir(root)?;
    // One per process: a checkpoint and a warm build may snapshot at once.
    let scratch = git_dir.join(format!("xt-checkpoint-index-{}", std::process::id()));
    fs::copy(git_dir.join("index"), &scratch).context("copying the index")?;
    let index: (&str, &OsStr) = ("GIT_INDEX_FILE", scratch.as_os_str());
    let result = (|| -> Result<String> {
        let input = paths.join("\0") + "\0";
        git_stdin(root, ["update-index", "--add", "--remove", "-z", "--stdin"], input.as_bytes(), &[index])?;
        let tree = git_env(root, ["write-tree"], &[index])?;
        git_stdin(root, ["commit-tree", &tree, "-p", "HEAD", "-m", message], b"", &identity())
    })();
    let _ = fs::remove_file(&scratch);
    result.map(Some)
}

/// As [`save`], but at most once every 30 seconds per wire. For hooks.
pub fn save_debounced(repo: &Repo, root: &Path, name: &str) -> Result<Option<String>> {
    let stamp = repo.state.join("checkpoints").join(format!("{}.stamp", dir_name(name)));
    let recent = fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|age| age < Duration::from_secs(30))
        .unwrap_or(false);
    if recent {
        return Ok(None);
    }
    if let Some(parent) = stamp.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&stamp, b"")?;
    save(repo, root, name)
}

/// Put the latest checkpoint's files back into the wire. Only files change:
/// nothing is staged, so an edit comes back as an edit and a new file as an
/// untracked file, as they were when the checkpoint was taken.
pub fn restore(repo: &Repo, root: &Path, name: &str) -> Result<String> {
    let reference = ref_for(name);
    let commit = git(&repo.main, ["rev-parse", "--verify", &reference])
        .with_context(|| format!("wire `{name}` has no checkpoint"))?;
    wire::own_for(root, &commit)?;
    git(root, ["restore", "--source", &commit, "--worktree", "--", "."])?;
    Ok(commit)
}
