//! Owned TEMP trees. A private receipt outside the tree and a matching marker
//! inside it distinguish our output from arbitrary files in a shared cache.
use crate::{procs, repo::Repo, wire};
use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(serde::Serialize, serde::Deserialize)]
struct Owner {
    pid: u32,
    session: Option<String>,
    token: String,
    #[serde(default)]
    playtest: Option<String>,
}

pub struct Temp {
    receipt: PathBuf,
    path: PathBuf,
    source: Option<PathBuf>,
    token: String,
    playtest: Option<String>,
}

fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))[..24].to_string()
}

pub fn plain(path: &Path) -> bool {
    path.ancestors().all(|p| match fs::symlink_metadata(p) {
        Ok(m) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if m.file_attributes() & 0x400 != 0 {
                    return false;
                }
            }
            !m.is_symlink()
        }
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    })
}

fn receipt_root(repo: &Repo) -> PathBuf {
    repo.state.join("temp-owners")
}

impl Temp {
    fn open(repo: &Repo, owner: &Owner) -> Option<Self> {
        if owner.token.len() != 24 || !owner.token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let path = repo
            .cfg
            .cache_dir
            .as_ref()?
            .join("tmp")
            .join(format!("xt-{}", owner.token));
        let receipt = receipt_root(repo).join(&owner.token);
        Some(Self {
            receipt,
            path,
            source: repo.cfg.playtest_project.as_deref().and_then(Path::parent).map(Path::to_owned),
            token: owner.token.clone(),
            playtest: owner.playtest.clone().or_else(|| crate::playtests::name(repo)),
        })
    }

    fn create(repo: &Repo, session: Option<&str>) -> Result<Self> {
        // A hook lives for milliseconds. Never use its PID as the lease
        // for a session. Without a parent, require explicit SessionEnd.
        let pid = if session.is_some() {
            procs::agent().map_or(0, |a| a.pid)
        } else {
            std::process::id()
        };
        let session = session.map(digest);
        let token = digest(&format!("{:?}-{pid}-{:?}", repo.state, std::time::SystemTime::now()));
        let owner = Owner { pid, session, token, playtest: crate::playtests::name(repo) };
        let temp = Self::open(repo, &owner).unwrap();
        ensure!(plain(&temp.receipt) && plain(&temp.path), "linked temporary path");
        fs::create_dir_all(receipt_root(repo))?;
        fs::create_dir_all(temp.path.parent().unwrap())?;
        fs::create_dir(&temp.path)?;
        fs::write(temp.path.join(".xt-owner"), &temp.token)?;
        crate::repo::atomic_write(&temp.receipt, serde_json::to_vec(&owner)?)?;
        Ok(temp)
    }

    fn owned(&self) -> bool {
        let marker = self.path.join(".xt-owner");
        plain(&marker)
            && plain(&self.receipt)
            && fs::read_to_string(marker).ok().as_ref() == Some(&self.token)
            && fs::read(&self.receipt)
                .ok()
                .and_then(|b| serde_json::from_slice::<Owner>(&b).ok())
                .is_some_and(|r| r.token == self.token)
    }

    fn clear(&self) {
        if !self.owned() || wire::is_in_use(&self.path) {
            return;
        }
        if let Some(project) = &self.playtest {
            if let Err(err) = crate::playtests::preserve(&self.path, &self.token, project, self.source.as_deref()) {
                eprintln!("crosstalk: keeping TEMP {} until playtest results can be saved: {err}", self.path.display());
                return;
            }
        }
        if self.owned() && release(&self.path, ".xt-owner").is_ok() {
            let _ = fs::remove_file(&self.receipt);
        }
    }
}

/// Keep the marker until all the contents are gone. A locked file or an
/// interrupted deletion leaves proof of ownership for the next sweep.
pub fn release(dir: &Path, marker: &str) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == marker {
            continue;
        }
        let path = entry.path();
        if crate::links::is_link(&path) {
            crate::links::remove(&path)?;
        } else if entry.file_type()?.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    fs::remove_file(dir.join(marker))?;
    fs::remove_dir(dir)
}

pub struct CommandTemp(Option<Temp>);
impl Drop for CommandTemp {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            t.clear();
        }
    }
}

pub fn assign(repo: &Repo, vars: &mut [(&str, PathBuf)], session: Option<&str>) -> Result<CommandTemp> {
    if repo.cfg.cache_dir.is_none() {
        return Ok(CommandTemp(None));
    }
    let temp = if let Some(id) = session {
        // SessionStart also runs on resume and context compaction.
        let key = digest(id);
        let previous = fs::read_dir(receipt_root(repo))
            .into_iter()
            .flatten()
            .flatten()
            .find_map(|file| {
                if !file.file_type().ok()?.is_file() {
                    return None;
                }
                let owner: Owner = serde_json::from_slice(&fs::read(file.path()).ok()?).ok()?;
                let t = Temp::open(repo, &owner)?;
                (owner.session.as_ref() == Some(&key)
                    && t.receipt == file.path()
                    && t.owned()
                    && owner.pid == procs::agent().map_or(0, |a| a.pid))
                .then_some(t)
            });
        match previous {
            Some(t) => t,
            None => Temp::create(repo, session)?,
        }
    } else {
        Temp::create(repo, None)?
    };
    for (name, dir) in vars {
        if matches!(*name, "TEMP" | "TMP" | "TMPDIR") {
            *dir = temp.path.clone();
        }
    }
    Ok(CommandTemp(session.is_none().then_some(temp)))
}

/// A SessionEnd hook closes its session. A later command can recover trees
/// from killed Windows processes. Missing process information is not proof.
pub fn sweep(repo: &Repo, ending: Option<&str>, mut preview: Option<&mut crate::storage::Plan>) {
    let dir = receipt_root(repo);
    if !plain(&dir) || !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(&dir) else { return };
    let ending = ending.map(digest);
    for file in entries.flatten() {
        if !file.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let Some(owner) = fs::read(file.path())
            .ok()
            .and_then(|b| serde_json::from_slice::<Owner>(&b).ok())
        else {
            continue;
        };
        let Some(t) = Temp::open(repo, &owner) else { continue };
        if file.path() != t.receipt {
            continue;
        }
        if ending.is_some() {
            if ending != owner.session {
                continue;
            }
        } else if !procs::confirmed_gone(owner.pid) {
            continue;
        }
        if let Some(plan) = preview.as_deref_mut() {
            if t.owned() && !wire::is_in_use(&t.path) {
                if t.playtest.is_some() {
                    plan.notes.push(format!("Finished TEMP {} will keep named playtest results before cleanup", t.path.display()));
                } else {
                    plan.candidate("finished temporary files", &t.path);
                }
            }
        } else {
            t.clear();
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn sweep_waits_for_the_recorded_process_and_keeps_unmarked_files() {
        let root = std::env::temp_dir().join(format!("xt-temp-{}-{}", std::process::id(), crate::repo::now_unix()));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
        let mut repo = Repo::discover(&root).unwrap();
        repo.cfg.cache_dir = Some(root.join("cache"));
        let t = Temp::create(&repo, None).unwrap();
        let mut child = procs::command("cmd.exe")
            .args(["/d", "/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn().unwrap();
        let owner = Owner { pid: child.id(), session: None, token: t.token.clone(), playtest: None };
        fs::write(&t.receipt, serde_json::to_vec(&owner).unwrap()).unwrap();
        sweep(&repo, None, None);
        assert!(t.path.exists());
        drop(child.stdin.take());
        child.wait().unwrap();
        // Exercise the case where another program still holds the process handle.
        assert!(procs::confirmed_gone(child.id()));
        let legacy = t.path.parent().unwrap().join("unmarked");
        fs::write(&legacy, b"keep").unwrap();
        let mut plan = crate::storage::Plan { dry_run: true, ..Default::default() };
        sweep(&repo, None, Some(&mut plan));
        assert_eq!(plan.items.len(), 1);
        assert!(t.path.exists());
        sweep(&repo, None, None);
        assert!(!t.path.exists() && !t.receipt.exists() && legacy.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
