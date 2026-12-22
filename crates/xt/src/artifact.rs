//! Validate all destinations before queueing. Stage on each destination's
//! own volume so replacement and rollback both use renames, but outside the
//! destination: a program that is still running keeps its old file, and a
//! folder that is packaged or scanned must not hold it.
use crate::procs::fold;
use crate::repo::Repo;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub struct Take {
    pub(crate) source: PathBuf,
    pub(crate) dest: PathBuf,
    replace: bool,
}

fn relative(s: &str) -> Result<PathBuf> {
    let path = Path::new(s);
    if path.file_name().is_none()
        || path.components().any(|part| match part {
            Component::Normal(n) => {
                let n = n.to_string_lossy();
                n.eq_ignore_ascii_case(".git") || n.contains(':') || n.ends_with([' ', '.'])
            }
            Component::CurDir => false,
            _ => true,
        })
    {
        bail!("--take needs a relative path inside the working folder: {s}");
    }
    Ok(path.components().collect())
}

fn check_path(p: &Path) -> Result<()> {
    for part in p.ancestors() {
        if crate::links::is_link(part) {
            bail!("--take refuses a link: {}", part.display());
        }
        if part != p && part.is_file() {
            bail!("--take needs a folder at {}", part.display());
        }
    }
    Ok(())
}

fn overlap(a: &Path, b: &Path) -> bool {
    let a = fold(a);
    let b = fold(b);
    a == b || a.starts_with(&format!("{b}\\")) || b.starts_with(&format!("{a}\\"))
}

impl Take {
    fn check(&self) -> Result<()> {
        check_path(&self.dest)?;
        if self.dest.is_dir() && (!self.replace || self.dest.join(".git").exists()) {
            bail!("--take destination {} is an existing folder. Use a trailing slash to put a file inside, or --replace for a generated folder outside Git metadata", self.dest.display())
        }
        Ok(())
    }
}

pub fn plan(cwd: &Path, specs: &[String], replace: bool, warm: bool) -> Result<Vec<Take>> {
    let mut plan: Vec<Take> = Vec::new();
    for spec in specs {
        let (what, to) = spec.split_once('=').unwrap_or((spec, spec));
        let source = relative(what)?;
        let mut dest = cwd.join(relative(to)?);
        if what != to && to.ends_with(['/', '\\']) {
            dest.push(source.file_name().unwrap());
        }
        let item = Take { source, dest, replace };
        if warm || fold(&cwd.join(&item.source)) != fold(&item.dest) {
            item.check()?;
        }
        if plan.iter().any(|other| overlap(&item.dest, &other.dest)) {
            bail!("--take destinations overlap at {}", item.dest.display());
        }
        plan.push(item);
    }
    if !warm {
        for a in &plan {
            for b in &plan {
                let src = cwd.join(&b.source);
                if overlap(&a.dest, &src) && !(std::ptr::eq(a, b) && fold(&src) == fold(&a.dest)) {
                    bail!("--take destination overlaps a source at {}", a.dest.display());
                }
            }
        }
    }
    Ok(plan)
}

struct Stage<'a> {
    item: &'a Take,
    dir: PathBuf,
    installed: bool,
    saved: bool,
}

impl Stage<'_> {
    fn install(&mut self) -> Result<()> {
        self.item.check()?;
        let dest = &self.item.dest;
        if dest.try_exists()? {
            fs::rename(dest, self.dir.join("old"))
                .with_context(|| format!("cannot replace {} (is it running?)", dest.display()))?;
            self.saved = true;
        }
        fs::rename(self.dir.join("new"), dest).with_context(|| format!("installing {}", dest.display()))?;
        self.installed = true;
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        if self.installed {
            fs::rename(&self.item.dest, self.dir.join("new"))?;
            self.installed = false;
        }
        if self.saved {
            fs::rename(self.dir.join("old"), &self.item.dest)?;
            self.saved = false;
        }
        Ok(())
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if self.saved {
            eprintln!(
                "crosstalk: recovery copy for {} at {}",
                self.item.dest.display(),
                self.dir.join("old").display()
            );
        } else if fs::remove_dir_all(&self.dir).is_err() {
            // The replaced program still runs. Nothing needs the copy, so a
            // later build deletes it.
            let _ = fs::write(self.dir.join(DONE), "");
        }
    }
}

/// Marks a staging folder whose outputs are in place: what is left in it is
/// only an old file that was in use. Without it, it may hold the one copy of
/// a file that an interrupted run had moved aside.
const DONE: &str = "installed";

/// Crosstalk's own folders that can hold a stage: beside the wires, or in
/// the repository's state for a destination in the main folder.
fn stage_roots(repo: &Repo) -> [PathBuf; 2] {
    [repo.cfg.xt_dir.join("take"), repo.state.join("take")]
}

/// Where to stage what goes to `parent`: a folder of Crosstalk's own on the
/// same volume, else `parent` itself, since a rename cannot leave a volume.
fn stage_root(repo: &Repo, parent: &Path) -> PathBuf {
    let volume = |p: &Path| crate::fsclone::volume_info(p).ok().map(|v| fold(&v.root));
    let wanted = volume(parent);
    stage_roots(repo)
        .into_iter()
        .find(|dir| wanted.is_some() && fs::create_dir_all(dir).is_ok() && volume(dir) == wanted)
        .unwrap_or_else(|| parent.to_path_buf())
}

/// Delete what earlier runs left because a program was still running.
fn sweep(repo: &Repo) {
    for dir in stage_roots(repo).iter().filter_map(|d| fs::read_dir(d).ok()).flatten().flatten() {
        let dir = dir.path();
        if !crate::links::is_link(&dir) && dir.join(DONE).is_file() {
            // The mark goes last, so that a file still in use is tried again.
            let old = dir.join("old");
            let gone = if old.is_dir() { fs::remove_dir_all(&old) } else { fs::remove_file(&old) };
            if gone.is_ok() || !old.exists() {
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }
}

pub fn publish(
    repo: &Repo,
    root: &Path,
    plan: &[Take],
    outputs: Option<&crate::warm::Outputs>,
) -> Result<Vec<String>> {
    sweep(repo);
    let mut stages = Vec::new();
    let mut taken = Vec::new();
    for (i, item) in plan.iter().enumerate() {
        let from = root.join(&item.source);
        check_path(&from)?;
        if !from.try_exists()? {
            bail!("{} was not built: {} does not exist", item.source.display(), from.display());
        }
        if let Some(o) = outputs {
            o.verify(&from)?;
        }
        let dest = &item.dest;
        if fold(&from) == fold(dest) {
            taken.push(format!("{} is already at {}", item.source.display(), dest.display()));
            continue;
        }
        item.check()?;
        if dest.exists() && from.is_dir() != dest.is_dir() {
            bail!("--take file and folder types differ at {}", dest.display())
        }
        if from.is_dir() && outputs.is_none() {
            for child in walkdir::WalkDir::new(&from) {
                let child = child?;
                if child.file_type().is_symlink() || child.file_name().eq_ignore_ascii_case(".git") {
                    bail!("--take refuses {}", child.path().display());
                }
            }
        }
        let parent = dest.parent().context("missing --take parent")?;
        fs::create_dir_all(parent)?;
        let name = format!(".xt-take-{}-{}-{i}", crate::repo::now_unix(), std::process::id());
        let dir = stage_root(repo, parent).join(name);
        fs::create_dir(&dir).with_context(|| format!("staging in {}", dir.display()))?;
        let stage = Stage { item, dir, installed: false, saved: false };
        let new = stage.dir.join("new");
        let cloner = crate::fsclone::Cloner::for_paths(&from, &new);
        if from.is_dir() {
            crate::fsclone::clone_tree(&from, &new, &cloner, &|_, _| true)?;
        } else {
            cloner.clone_file(&from, &new)?;
        }
        stages.push(stage);
        taken.push(format!("{} to {}", item.source.display(), dest.display()));
    }
    for i in 0..stages.len() {
        if let Err(e) = stages[i].install() {
            for stage in stages[..=i].iter_mut().rev() {
                if let Err(r) = stage.rollback() {
                    eprintln!("crosstalk: rollback of {} failed: {r:#}", stage.item.dest.display());
                }
            }
            return Err(e);
        }
    }
    for stage in &mut stages {
        stage.saved = false;
    }
    Ok(taken)
}
