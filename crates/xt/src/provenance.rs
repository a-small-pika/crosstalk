//! Local build receipts for files published from one successful invocation.
//! Source identity covers Git inputs. Ignored data and toolchain environments
//! are not inferred from a matching file hash.
use crate::{
    git::git,
    procs::fold,
    repo::{atomic_write, now_unix, Repo},
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Show receipts in this checkout.
    List,
    /// Show the source, build options, related files and hash.
    Inspect { path: PathBuf },
    /// Verify bytes, source tree and common invocation for one or more files.
    Verify {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    wire: String,
    run: String,
    root: PathBuf,
    path: PathBuf,
    sha256: String,
    origin: String,
    source_commit: String,
    source_tree: String,
    built_unix: u64,
    recorded_unix: u64,
    command: Vec<String>,
    command_hash: String,
    compiler: String,
    related: Vec<PathBuf>,
}
fn dir(repo: &Repo, root: &Path) -> PathBuf {
    repo.state.join("artifacts").join(format!("{:x}", Sha256::digest(fold(root).as_bytes())))
}
fn key(path: &Path) -> String {
    format!("{:x}.json", Sha256::digest(fold(path).as_bytes()))
}

fn digest(path: &Path) -> Result<String> {
    let mut f = fs::File::open(path)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut f, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn source(root: &Path, commit: Option<&str>) -> Result<String> {
    let rev = match commit {
        Some(c) => c.to_owned(),
        None => crate::checkpoint::snapshot(root, "artifact inputs")?.unwrap_or_else(|| "HEAD".into()),
    };
    git(root, ["rev-parse", &format!("{rev}^{{tree}}")])
}

pub struct Capture {
    root: PathBuf,
    head: String,
    tree: String,
    since: SystemTime,
    compiler: String,
}
impl Capture {
    pub fn begin(root: &Path, cmd: &[String], warm: bool) -> Self {
        let compiler = if crate::cargo::is_cargo(cmd) {
            let mut proc = crate::procs::command("rustc");
            if let Some(tc) = cmd.get(1).filter(|a| a.starts_with('+')) {
                proc.arg(tc);
            }
            proc.current_dir(root)
                .arg("-vV")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        Self {
            root: root.to_owned(),
            head: git(root, ["rev-parse", "HEAD"]).unwrap_or_default(),
            tree: if warm { String::new() } else { source(root, None).unwrap_or_default() },
            since: SystemTime::now(),
            compiler,
        }
    }

    pub fn warm(&mut self, commit: &str) {
        self.tree = source(&self.root, Some(commit)).unwrap_or_default();
    }

    pub fn programs(&self, repo: &Repo, who: &str, cmd: &[String], outputs: &crate::warm::Outputs) -> Result<()> {
        let mut files = Vec::new();
        for path in &outputs.programs {
            if let (Ok(rel), Some(kind)) = (path.strip_prefix(&self.root), outputs.cargo_origin(path)) {
                files.push((rel.to_path_buf(), kind));
            }
        }
        if !files.is_empty() {
            self.save(repo, who, cmd, files)?;
        }
        Ok(())
    }

    pub fn record(
        &self,
        repo: &Repo,
        who: &str,
        cmd: &[String],
        plan: &[crate::artifact::Take],
        ran: &Path,
        outputs: Option<&crate::warm::Outputs>,
    ) -> Result<()> {
        let mut files = vec![];
        for take in plan {
            for entry in walkdir::WalkDir::new(&take.dest).follow_root_links(false) {
                let entry = entry?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let dest = entry.path();
                let mut from = ran.join(&take.source);
                let sub = dest.strip_prefix(&take.dest)?;
                if !sub.as_os_str().is_empty() {
                    from.push(sub);
                }
                let origin = if let Some(kind) = outputs.and_then(|o| o.cargo_origin(&from)) {
                    kind
                } else if fs::metadata(&from)?.modified()? >= self.since {
                    "written"
                } else {
                    "pre-existing"
                };
                files.push((dest.strip_prefix(&self.root)?.to_owned(), origin));
            }
        }
        self.save(repo, who, cmd, files)
    }

    /// Related Windows tools are often located beside the launcher. An
    /// older sibling can silently take precedence over a pinned tool.
    fn warn_siblings(&self, folder: &Path, files: &[(PathBuf, &str)]) {
        let exe = |p: &Path| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        let current: std::collections::HashSet<_> =
            files.iter().filter(|(p, _)| exe(p)).map(|(p, _)| fold(p)).collect();
        for (path, _) in files.iter().filter(|(p, _)| exe(p)).take(64) {
            let Some(parent) = path.parent() else { continue };
            let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
            let Ok(time) = fs::metadata(self.root.join(path)).and_then(|m| m.modified()) else { continue };
            let Ok(entries) = fs::read_dir(self.root.join(parent)) else { continue };
            for entry in entries.flatten() {
                let sibling = parent.join(entry.file_name());
                if !exe(&sibling) || current.contains(&fold(&sibling)) {
                    continue;
                }
                let other = sibling.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
                if !other.starts_with(&format!("{stem}-")) && !stem.starts_with(&format!("{other}-")) {
                    continue;
                }
                let Ok(old) = entry.metadata().and_then(|m| m.modified()) else { continue };
                let restored = fs::read(folder.join(key(&sibling)))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Receipt>(&b).ok())
                    .is_some_and(|r| {
                        r.origin == "restored"
                            && r.built_unix == old.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs()
                    });
                if restored || time.duration_since(old).is_ok_and(|d| d.as_secs() >= 86400) {
                    eprintln!("crosstalk: possible stale sibling {} beside {} ({}). Rebuild and --take both together, or pin the intended path and check xt artifact verify.", sibling.display(), path.display(), if restored { "restored" } else { "over a day older" });
                    return;
                }
            }
        }
    }

    fn save(&self, repo: &Repo, who: &str, cmd: &[String], files: Vec<(PathBuf, &str)>) -> Result<()> {
        let folder = dir(repo, &self.root);
        fs::create_dir_all(&folder)?;
        let run = format!("{}-{}", std::process::id(), self.since.duration_since(SystemTime::UNIX_EPOCH)?.as_nanos());
        let related = files.iter().map(|(p, _)| p.clone()).take(64).collect::<Vec<_>>();
        let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(cmd)?));
        // Do not retain arbitrary scripts or credentials in the shared state.
        let command = if crate::cargo::is_cargo(cmd) {
            let mut args = cmd.iter().take_while(|a| a.as_str() != "--");
            let mut shown = vec![];
            while let Some(arg) = args.next() {
                if matches!(arg.as_str(), "--config" | "--token" | "--registry-token") {
                    args.next();
                    continue;
                }
                if !arg.starts_with("--config=") && !arg.contains("token=") {
                    shown.push(arg.clone());
                }
            }
            shown
        } else {
            cmd.first().cloned().into_iter().collect()
        };
        if cfg!(windows) && !cmd.is_empty() {
            self.warn_siblings(&folder, &files);
        }
        for (path, origin) in files {
            let absolute = self.root.join(&path);
            let receipt = Receipt {
                wire: who.into(),
                run: run.clone(),
                root: self.root.clone(),
                path: path.clone(),
                sha256: digest(&absolute)?,
                source_commit: self.head.clone(),
                source_tree: self.tree.clone(),
                command: command.clone(),
                command_hash: hash.clone(),
                built_unix: fs::metadata(&absolute)?.modified()?.duration_since(SystemTime::UNIX_EPOCH)?.as_secs(),
                recorded_unix: now_unix(),
                compiler: self.compiler.clone(),
                origin: origin.into(),
                related: related.clone(),
            };
            atomic_write(folder.join(key(&path)), serde_json::to_vec_pretty(&receipt)?)?;
        }
        Ok(())
    }
}

pub fn restored(repo: &Repo, wire: &str, root: &Path, gold: &crate::cargo::Restored) -> Result<()> {
    let head = gold.built_from.clone().unwrap_or_default();
    let cap =
        Capture { root: root.into(), head, tree: String::new(), compiler: String::new(), since: SystemTime::now() };
    let files = crate::cargo::restored_executables(root).into_iter().map(|path| (path, "restored")).collect::<Vec<_>>();
    if !files.is_empty() {
        cap.save(repo, wire, &[], files)?;
    }
    Ok(())
}

pub fn show(repo: &Repo, root: &Path, cwd: &Path, cmd: Command, _json: bool) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&query(repo, root, cwd, cmd)?)?);
    Ok(())
}

pub fn query(repo: &Repo, root: &Path, cwd: &Path, cmd: Command) -> Result<serde_json::Value> {
    let folder = dir(repo, root);
    let get = |p: &Path| -> Result<Receipt> {
        let abs = std::path::absolute(cwd.join(p))?;
        let relative = abs.strip_prefix(root).context("artifact must be in this checkout")?;
        if relative.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
            bail!("invalid artifact path")
        }
        let data = fs::read(folder.join(key(relative)))
            .with_context(|| format!("no receipt for {}. Build with --take", p.display()))?;
        let receipt: Receipt = serde_json::from_slice(&data)?;
        if fold(&receipt.path) != fold(relative) || fold(&receipt.root) != fold(root) {
            bail!("wrong checkout or file")
        }
        Ok(receipt)
    };
    match cmd {
        Command::List => {
            let mut rows = Vec::new();
            if folder.exists() {
                for f in fs::read_dir(folder)? {
                    let path = f?.path();
                    if path.extension().is_some_and(|ext| ext == "json") {
                        rows.push(serde_json::from_slice::<Receipt>(&fs::read(path)?)?);
                    }
                }
            }
            rows.sort_by_key(|r| r.path.clone());
            Ok(serde_json::json!({"artifacts":rows}))
        }
        Command::Inspect { path } => Ok(serde_json::to_value(get(&path)?)?),
        Command::Verify { paths } => {
            let tree = source(root, None)?;
            let mut run = None;
            for path in &paths {
                let r = get(path)?;
                if matches!(r.origin.as_str(), "restored" | "pre-existing") {
                    bail!("{} is {}. Rebuild before verification", path.display(), r.origin)
                }
                if digest(&cwd.join(path))? != r.sha256 {
                    bail!("{} changed since the build", path.display())
                }
                if tree != r.source_tree {
                    bail!("source inputs changed since building {}", path.display())
                }
                if run.as_ref().is_some_and(|id| id != &r.run) {
                    bail!("artifacts came from different invocations")
                }
                run = Some(r.run);
            }
            Ok(
                serde_json::json!({"verified":true,"run":run,"tree":tree,"scope":"file hashes, common invocation and Git inputs. Excludes ignored inputs and the environment"}),
            )
        }
    }
}
