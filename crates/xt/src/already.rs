//! What a wire picked up again after days may hold without knowing it: work
//! that trunk has already, and output built from sources that have changed.

use anyhow::Result;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::checks::name_some;
use crate::git::{git, git_stdin};
use crate::repo::Repo;

/// More changed files than this are not compared.
const MOST: usize = 2000;

/// Files a wire changes, committed or not, that are on trunk just as they are
/// in the wire: they landed some other way, as when somebody carried them over.
pub struct Already {
    pub same: Vec<String>,
    /// The rest of what the wire changes.
    pub rest: Vec<String>,
    /// The landing that brought the last of them, and what it was.
    pub since: Option<(String, String)>,
}

/// The object that `<commit>:<path>` names, for each path; `None` where the
/// commit has no such file.
fn objects(root: &Path, commit: &str, paths: &[String]) -> Result<Vec<Option<String>>> {
    let input: String = paths.iter().map(|p| format!("{commit}:{p}\n")).collect();
    let out = git_stdin(root, ["cat-file", "--batch-check=%(objectname)"], input.as_bytes(), &[])?;
    Ok(out.lines().map(|l| (!l.ends_with(" missing")).then(|| l.trim().to_string())).collect())
}

pub fn on_trunk(repo: &Repo, root: &Path) -> Option<Already> {
    let trunk = repo.trunk_commit().ok().filter(|t| !t.is_empty())?;
    let base = git(root, ["merge-base", "HEAD", &trunk]).ok()?;
    if base == trunk {
        return None;
    }
    let mut files: BTreeSet<String> = git(root, ["diff", "--name-only", "--no-renames", "-z", &base, "HEAD"])
        .ok()?
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(String::from)
        .collect();
    let listing = crate::wire::status(root, &["-z", "--untracked-files=all"]).ok()?;
    files.extend(crate::warm::entries(&listing).into_iter().map(|(_, rel)| rel));
    files.retain(|f| !f.contains('\n'));
    if files.is_empty() || files.len() > MOST {
        return None;
    }
    let files: Vec<String> = files.into_iter().collect();
    let (then, now) = (objects(root, &base, &files).ok()?, objects(root, &trunk, &files).ok()?);
    let present: Vec<bool> = files.iter().map(|f| root.join(f).is_file()).collect();
    let input: String = files.iter().zip(&present).filter(|(_, here)| **here).map(|(f, _)| format!("{f}\n")).collect();
    let hashed = git_stdin(root, ["hash-object", "--stdin-paths"], input.as_bytes(), &[]).ok()?;
    let mut hashes = hashed.lines().map(|l| l.trim().to_string());
    let here: Vec<Option<String>> = present.iter().map(|p| if *p { hashes.next() } else { None }).collect();
    if [then.len(), now.len(), here.len()] != [files.len(); 3] {
        return None;
    }
    let (mut same, mut rest) = (Vec::new(), Vec::new());
    for (i, file) in files.into_iter().enumerate() {
        match (here[i] == now[i], now[i] == then[i]) {
            (true, false) => same.push(file),
            // Put back as it was: nothing the wire changes.
            (true, true) => {}
            (false, _) => rest.push(file),
        }
    }
    if same.is_empty() {
        return None;
    }
    let range = format!("{base}..{trunk}");
    let mut args = vec!["--literal-pathspecs", "log", "-1", "--first-parent", "--format=%h%x09%s", range.as_str(), "--"];
    args.extend(same.iter().take(50).map(String::as_str));
    let since = git(root, args).ok().and_then(|l| l.split_once('\t').map(|(c, s)| (c.to_string(), s.to_string())));
    Some(Already { same, rest, since })
}

impl Already {
    pub fn describe(&self) -> String {
        let since = match &self.since {
            Some((commit, what)) => format!(", since {commit} ({what})"),
            None => String::new(),
        };
        let all = self.same.len() + self.rest.len();
        match self.rest.is_empty() {
            true => format!(
                "ALREADY ON TRUNK: all {all} file(s) this wire changes, uncommitted ones included, are there just as they \
                 are here{since}. Nothing is left to land."
            ),
            false => format!(
                "Already on trunk just as they are here: {} of the {all} file(s) this wire changes ({}){since}. They can be \
                 discarded without loss; only the rest is still this wire's: {}.",
                self.same.len(),
                name_some(&self.same, 4),
                name_some(&self.rest, 6)
            ),
        }
    }
}

/// Folder names that hold what a build made from the files beside them.
const OUTPUT: [&str; 3] = ["dist", "build", "out"];

/// Output folders Git ignores in the wire at `root`, beside or above files
/// that differ between the commits `from` and `to`, and written before
/// `began`, with their age in seconds: a test that serves one runs the old
/// sources, and fails in ways that say nothing of it.
pub fn stale_output(root: &Path, from: &str, to: &str, began: SystemTime) -> Vec<(String, u64)> {
    let Ok(changed) = git(root, ["diff", "--name-only", "--no-renames", "-z", from, to]) else { return Vec::new() };
    let mut folders: BTreeSet<PathBuf> = BTreeSet::new();
    for file in changed.split('\0').filter(|f| !f.is_empty()) {
        for dir in Path::new(file).ancestors().skip(1).filter(|d| !d.as_os_str().is_empty()) {
            if !folders.insert(dir.to_path_buf()) {
                break;
            }
        }
    }
    let found: Vec<String> = folders
        .iter()
        .flat_map(|dir| OUTPUT.iter().map(move |name| dir.join(name)))
        .filter(|rel| root.join(rel).is_dir())
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .collect();
    if found.is_empty() {
        return Vec::new();
    }
    // Fails when it ignores none of them.
    let input: String = found.iter().map(|f| format!("{f}/\n")).collect();
    let ignored = git_stdin(root, ["check-ignore", "--stdin"], input.as_bytes(), &[]).unwrap_or_default();
    ignored
        .lines()
        .map(|l| l.trim_end_matches('/').to_string())
        .filter_map(|rel| {
            let newest = walkdir::WalkDir::new(root.join(&rel))
                .max_depth(4)
                .into_iter()
                .flatten()
                .take(5000)
                .filter(|e| e.file_type().is_file())
                .filter_map(|e| e.metadata().ok()?.modified().ok())
                .max()?;
            let age = began.duration_since(newest).ok()?.as_secs();
            Some((rel, age))
        })
        .collect()
}

pub fn describe_stale(found: &[(String, u64)]) -> Option<String> {
    let oldest = found.iter().map(|(_, age)| *age).max()?;
    let names: Vec<String> = found.iter().map(|(rel, _)| rel.clone()).collect();
    Some(format!(
        "Built before this merge, from files it changed beside them, and ignored by Git, so still the old ones: {} (up to \
         {} old). Build them again before anything serves or tests them.",
        name_some(&names, 4),
        crate::checks::ago(oldest)
    ))
}
