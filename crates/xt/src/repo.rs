//! Finding the repository and Crosstalk's state inside it.
//!
//! State lives in `<git-common-dir>/crosstalk/`, so any wire finds it through
//! Git itself and nothing is registered globally.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::fsclone::{self, TreeStats};
use crate::git::git;

pub const TRUNK_REF: &str = "refs/crosstalk/trunk";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    pub version: u32,
    /// Where wires are created.
    pub wires_root: PathBuf,
    /// Crosstalk's own folders: bases, goldens, gate lanes, staging.
    pub xt_dir: PathBuf,
    /// Folders a wire links to its base instead of holding. `*` means every
    /// top-level folder.
    #[serde(default)]
    pub linked: Vec<String>,
    /// Files outside linked folders are hard links to the protected base
    /// instead of clones: ordinary paths that every tool can read and search.
    #[serde(default)]
    pub hard: bool,
    /// Folders that stay real, writable clones even when `hard` is on.
    #[serde(default)]
    pub real: Vec<String>,
    /// Commands a plug must pass before it lands, run in the merged tree.
    #[serde(default)]
    pub checks: Vec<crate::checks::Check>,
    #[serde(default)]
    pub reuse_tree_checks: Vec<String>,
    /// Paths that programs write to inside linked folders, such as the output
    /// a test leaves beside its input. They are made real in every new wire
    /// and in the gate lane. `*` stands for every folder at that place, and a
    /// path ending in `/**` is made real with everything below it.
    #[serde(default)]
    pub owned: Vec<String>,
    /// Files Git ignores that are worth keeping when a wire is removed, such
    /// as pictures and reports a test run left: they are moved to a folder
    /// under `kept` in Crosstalk's own folder. A path names a file or a
    /// folder; `*` stands for part of a name and `**` for any folders.
    #[serde(default)]
    pub keep: Vec<String>,
    /// Above this many GB, the keep list's files are not moved out when a
    /// wire is removed: the removal is refused and says what would have
    /// moved. `None` means 1 GB.
    #[serde(default)]
    pub keep_limit_gb: Option<u64>,
    /// Files Git ignores that every new wire gets from the main folder, such
    /// as licensed assets that may not be committed or local settings: the
    /// keep list in reverse. Patterns as for `keep`.
    #[serde(default)]
    pub seed: Vec<String>,
    #[serde(default)]
    pub seed_groups: std::collections::BTreeMap<String, Vec<String>>,
    /// How many heavy builds may run at once. 0 picks a default from the CPU count.
    #[serde(default)]
    pub build_slots: usize,
    /// Seconds a single check may run before it is stopped. 0 means 30 minutes.
    #[serde(default)]
    pub check_timeout_secs: u64,
    /// How long `xt build` may hold a build slot when it does not say
    /// (`--max-hold`), for a command with no history; one with history gets
    /// three times its usual time and 10 minutes more, at least 30 minutes.
    /// `None` means 2 hours; `Some(0)` turns the lease off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_lease_secs: Option<u64>,
    /// The virtual disk file that holds the wires, when there is one. It is
    /// re-attached on demand, because Windows forgets it at every reboot.
    #[serde(default)]
    pub volume_file: Option<PathBuf>,
    /// The branch trunk stands for, such as `main`. Plugs build on this
    /// branch and move it, whatever the main folder has checked out. Empty in
    /// a configuration written before this was recorded.
    #[serde(default)]
    pub trunk_branch: String,
    /// Branch tip when the repository was first set up. Until a plug has
    /// landed, this is the baseline for path-limited checks.
    #[serde(default)]
    pub initial_trunk: Option<String>,
    /// Where package caches and temporary files go for the commands Crosstalk
    /// runs and for agent sessions: a folder on the volume, so builds use it
    /// for everything. `None` leaves them where the machine has them.
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
    /// A project whose named test runs keep evidence outside disposable TEMP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playtest_project: Option<PathBuf>,
    /// Remove a wire once it has landed: at once, or as soon as nothing uses
    /// it. On for repositories set up from 0.4 on; a configuration written
    /// before lacks it and keeps its wires.
    #[serde(default)]
    pub drop_after_plug: bool,
    /// How many saved build outputs of each kind to keep. 0 means 1.
    #[serde(default)]
    pub keep_goldens: usize,
    /// Days a folder of kept files stays before `xt gc` removes it. `None`
    /// means 14; 0 keeps them for good.
    #[serde(default)]
    pub kept_days: Option<u64>,
    /// Free space on the wires' volume below which `xt status` and
    /// `xt doctor` warn, in GB. `None` means 15% of a volume of their own (`volume_file`), else 10 GB.
    #[serde(default)]
    pub min_free_gb: Option<u64>,
    #[serde(default)]
    pub storage_limit_gb: u64,
    #[serde(default)]
    pub slot_limit_gb: u64,
    /// `Some(false)` builds in wires without incremental state
    /// (`CARGO_INCREMENTAL=0`); `None` leaves it to the project.
    #[serde(default)]
    pub cargo_incremental: Option<bool>,
    /// Compile through sccache, with its cache in the cache folder, when it
    /// is installed: compiled crates are shared between wires.
    #[serde(default)]
    pub sccache: bool,
    /// Slower checks that run against trunk itself, by `xt check`: what ships.
    #[serde(default)]
    pub trunk_checks: Vec<crate::checks::Check>,
    /// Start `xt check` after every this many landings. 0: only when asked.
    #[serde(default)]
    pub trunk_check_every: u32,
    /// Seconds one trunk check may run. 0 means two hours.
    #[serde(default)]
    pub trunk_check_timeout_secs: u64,
    /// Hours after which `xt doctor` calls the last trunk check old. 0 means 24.
    #[serde(default)]
    pub trunk_check_max_hours: u64,
    /// Compile Rust through the shared compile cache (`rustcache.rs`).
    /// `None` means on where the wires' volume shares blocks, where it costs
    /// no disk: see [`Repo::rust_cache_on`].
    #[serde(default)]
    pub rust_cache: Option<bool>,
    /// Days a kept compile stays unused before `xt gc` removes it. 0 means 14.
    #[serde(default)]
    pub rust_cache_days: u64,
    /// `xt build -- cargo ...` from a wire runs in its build slot's own
    /// folder with the wire's files (`warm.rs`). `None` means on where the
    /// wires' volume shares blocks: see [`Repo::warm_builds_on`].
    #[serde(default)]
    pub warm_builds: Option<bool>,
    #[serde(default)]
    pub single_target: Option<bool>,
    /// Agents may write down feedback on Crosstalk itself (`xt feedback`),
    /// for the owner to pass on. Off unless the owner turns it on.
    #[serde(default)]
    pub feedback: bool,
    /// Run plug checks in the order given, not shortest first.
    #[serde(default)]
    pub checks_in_given_order: bool,
    /// Refuse file edits aimed at the main folder even when the session is
    /// started in the main folder (opt-in via `xt init --guard-main on`).
    #[serde(default)]
    pub guard_main: bool,
}

impl Config {
    pub fn kept_days(&self) -> u64 {
        self.kept_days.unwrap_or(14)
    }

    /// The most the keep list may move when a wire is removed, in bytes.
    pub fn keep_limit(&self) -> u64 {
        self.keep_limit_gb.unwrap_or(1).saturating_mul(1 << 30)
    }

    pub fn keep_goldens(&self) -> usize {
        self.keep_goldens.max(1)
    }

    pub fn trunk_check_max_hours(&self) -> u64 {
        match self.trunk_check_max_hours {
            0 => 24,
            n => n,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct WireRecord {
    pub name: String,
    pub path: PathBuf,
    pub branch: String,
    /// Commit of the base the wire links into. Usually an ancestor of the
    /// commit the wire was created at; see `base::choose`.
    pub base: String,
    pub created_unix: u64,
    /// True when the worktree was made by something else and registered later.
    pub adopted: bool,
    pub stats: Option<TreeStats>,
    pub create_ms: Option<u64>,
    /// Folders that were linked to the base when the wire was made.
    #[serde(default)]
    pub linked: Vec<String>,
    /// What the wire was started from, when not trunk: another wire's name,
    /// a branch or a commit, as it was given.
    #[serde(default)]
    pub from: Option<String>,
    /// Set when the wire landed while something was using it: the commit it
    /// landed at. It is removed as soon as nothing uses it, unless it has
    /// moved on since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove_when_free: Option<String>,
    /// How the caller of `xt wire drop --when-free` asked for it to be
    /// removed. Absent for a wire marked by its landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove_options: Option<RemoveOptions>,
    /// Set when a removal began deleting the wire's files: the commit the
    /// wire was at. A removal that stopped part way is finished by the next
    /// one, which does not count the files already deleted as changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removing: Option<String>,
    /// What the wire is for, in 8 to 32 words, or a stand-in saying that
    /// nobody has said yet (see `described`).
    #[serde(default)]
    pub description: String,
    /// Its maker gave the description; `false` while it is the stand-in.
    #[serde(default)]
    pub described: bool,
    /// Who made it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<crate::ident::Author>,
    /// Commands this wire's plug runs beside the repository's checks
    /// (`xt wire checks --add`), recorded with the landing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
    /// Folders outside the wire that hold its output (`xt scratch add`):
    /// counted by `xt status`, and named when the wire is removed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scratch: Vec<PathBuf>,
    /// Marked as finished and waiting for somebody's review or go-ahead
    /// (`xt wire ready`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<Ready>,
    /// What the seed list brought into it, and when (`seed.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeded: Option<crate::seed::Mark>,
    /// It was made without the seed list's files on purpose (`--light`,
    /// `--no-seed`), so that nobody is told it lacks them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_seed: bool,
}

/// The choices a deferred removal was asked for with, kept until it happens.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct RemoveOptions {
    pub force: bool,
    pub keep: Vec<String>,
    pub stop_orphans: bool,
    pub allow_large_keep: bool,
    /// Delete the scratch folders with the wire, or leave them where they are.
    pub delete_scratch: bool,
}

/// The mark on a wire whose work is finished and waits for somebody: the
/// next piece of work belongs in a new wire.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Ready {
    pub at_unix: u64,
    /// The wire's commit when it was marked, so that later work shows.
    pub head: String,
    /// What it waits for, when its maker said.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// A wire removed with commits trunk did not have yet: where its work ended,
/// and the branch that held it then, if any.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DroppedWire {
    pub name: String,
    /// Its last commit.
    pub tip: String,
    /// Another branch holding every commit of it, as a lane merged into an
    /// integration wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub also_on: Option<String>,
    pub dropped_unix: u64,
}

impl WireRecord {
    /// What the wire is for, as people should read it.
    pub fn about(&self) -> String {
        match self.description.is_empty() {
            true => "Not described yet.".to_string(),
            false => self.description.clone(),
        }
    }
}

/// Preferred and hard word bounds for a wire's description: 8 to 32 words are
/// preferred, 33 to 48 are accepted with a note (avoiding wasted agent retry
/// turns over a couple of words), and anything outside 8..=48 is refused.
pub const DESCRIPTION_MIN: usize = 8;
pub const DESCRIPTION_TARGET_MAX: usize = 32;
pub const DESCRIPTION_HARD_MAX: usize = 48;

/// Validate a wire's description without printing. Returns the normalized text
/// and an optional soft warning when it is between 33 and 48 words.
pub fn validate_description(text: &str) -> Result<(String, Option<String>)> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() < DESCRIPTION_MIN {
        bail!(
            "a wire's description is 8 to 32 words (space-separated) saying what the wire is for and what done looks \
             like; this one has {} (add at least {} more)",
            words.len(),
            DESCRIPTION_MIN - words.len()
        );
    }
    if words.len() > DESCRIPTION_HARD_MAX {
        let over = words.len() - DESCRIPTION_HARD_MAX;
        let excess = words[DESCRIPTION_TARGET_MAX..].join(" ");
        bail!(
            "a wire's description is 8 to 32 words (space-separated, accepted up to {DESCRIPTION_HARD_MAX}) saying what \
             the wire is for and what done looks like; this one has {} ({over} over {DESCRIPTION_HARD_MAX}; word 32 is \
             \"{}\", followed by: \"{excess}\")",
            words.len(),
            words[DESCRIPTION_TARGET_MAX - 1]
        );
    }
    let note = (words.len() > DESCRIPTION_TARGET_MAX).then(|| {
        format!(
            "description has {} words (prefer 8 to 32); kept as given",
            words.len()
        )
    });
    Ok((words.join(" "), note))
}

/// A wire's description: 8 to 32 words preferred, accepted up to 48 with a note.
pub fn check_description(text: &str) -> Result<String> {
    let (cleaned, note) = validate_description(text)?;
    if let Some(note) = note {
        eprintln!("crosstalk: note: {note}");
    }
    Ok(cleaned)
}

#[cfg(test)]
mod description_tests {
    use super::validate_description;

    #[test]
    fn description_errors_say_how_words_are_counted_and_where_the_limit_falls() {
        let short = validate_description("only three words").unwrap_err().to_string();
        assert!(short.contains("8 to 32 words") && short.contains("add at least 5 more"), "{short}");
        // Slightly over 32 words is accepted with a soft note instead of forcing a retry.
        let slightly_long: String = (1..=35).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" ");
        let (kept, note) = validate_description(&slightly_long).unwrap();
        assert_eq!(kept, slightly_long);
        assert!(note.as_deref().is_some_and(|n| n.contains("35 words")), "{note:?}");
        // Over the hard cap (48 words) is still refused with exact cut-point diagnostics.
        let too_long: String = (1..=50).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" ");
        let err = validate_description(&too_long).unwrap_err().to_string();
        assert!(
            err.contains("8 to 32 words")
                && err.contains("50 (2 over 48")
                && err.contains("word 32 is \"w32\"")
                && err.contains("w33 w34"),
            "{err}"
        );
    }
}

/// `YYYY-MM-DD HH:MM UTC` for a Unix time.
pub fn stamp(unix: u64) -> String {
    let day = unix % 86_400;
    format!("{} {:02}:{:02} UTC", ymd(unix), day / 3600, day % 3600 / 60)
}

pub struct Repo {
    /// The main checkout.
    pub main: PathBuf,
    /// The shared `.git` directory.
    pub common: PathBuf,
    pub state: PathBuf,
    pub cfg: Config,
    pub initialised: bool,
    tier_cache: std::sync::OnceLock<(PathBuf, PathBuf, Tier)>,
}

/// Write `bytes` to `path` atomically via a sibling temporary file and rename,
/// retrying transient sharing violations on Windows.
pub fn atomic_write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) -> Result<()> {
    let (path, bytes) = (path.as_ref(), bytes.as_ref());
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    let mut last_err = None;
    for attempt in 0..5u64 {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if cfg!(windows) && attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(10 << attempt));
                    continue;
                }
                break;
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap()).with_context(|| format!("replacing {}", path.display()))
}

/// Storage tier of a repository's wires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Tier {
    /// Blocks are shared between wires, bases and goldens.
    Shared,
    /// Wires are full copies.
    Plain,
}

/// `path` with `.` and `..` worked out as text, links left alone.
fn tidy(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The repository's shared Git folder, found from files alone: walk up to
/// the first `.git`. A folder is the main checkout's own; a file belongs to a
/// worktree and points at its private folder, whose `commondir` names the
/// shared one. This is what `git rev-parse --git-common-dir` does, without
/// the cost of starting Git, which every command would otherwise pay.
fn common_dir_from_files(cwd: &Path) -> Option<PathBuf> {
    let start = std::path::absolute(cwd).ok()?;
    for dir in start.ancestors() {
        let dot = dir.join(".git");
        let Ok(meta) = fs::metadata(&dot) else { continue };
        if meta.is_dir() {
            return dot.join("HEAD").is_file().then_some(dot);
        }
        let text = fs::read_to_string(&dot).ok()?;
        let pointer = text.strip_prefix("gitdir:")?.trim();
        let private = if Path::new(pointer).is_absolute() { PathBuf::from(pointer) } else { dir.join(pointer) };
        let shared = fs::read_to_string(private.join("commondir")).ok()?;
        let shared = shared.trim();
        let common = if Path::new(shared).is_absolute() { PathBuf::from(shared) } else { private.join(shared) };
        let common = tidy(&common);
        return common.join("HEAD").is_file().then_some(common);
    }
    None
}

impl Repo {
    pub fn discover(cwd: &Path) -> Result<Repo> {
        let mut repo = Self::on_host(cwd)?;
        #[cfg(windows)]
        if repo.initialised && repo.cfg.volume_file.is_some() {
            crate::admin::await_boot(&repo.state)?;
        }
        let cfg = &mut repo.cfg;
        cfg.wires_root = crate::procs::long_name(&cfg.wires_root).into_owned();
        cfg.xt_dir = crate::procs::long_name(&cfg.xt_dir).into_owned();
        crate::owner::manage(&[&cfg.wires_root, &cfg.xt_dir, &repo.common.join("worktrees")]);
        Ok(repo)
    }

    /// MCP can initialize, list tools and open its host-side log during
    /// startup. Actual work must use discover/open before accessing wires.
    pub(crate) fn on_host(cwd: &Path) -> Result<Repo> {
        let common = match common_dir_from_files(cwd) {
            Some(found) => found,
            // Anything unusual: let Git say where the repository is.
            None => PathBuf::from(
                git(cwd, ["rev-parse", "--path-format=absolute", "--git-common-dir"])
                    .context("not inside a Git repository")?,
            ),
        };
        if common.file_name().map(|n| n != ".git").unwrap_or(true) {
            bail!(
                "bare or unusual repository layouts are not supported yet ({})",
                common.display()
            );
        }
        // Paths are kept in their long form (see `procs::long_name`), which is
        // how Git names worktrees, so that they compare equal to Git's.
        let common = crate::procs::long_name(&common).into_owned();
        let main = common
            .parent()
            .map(Path::to_path_buf)
            .context("repository has no parent folder")?;
        if main.parent().is_none() {
            bail!(
                "refusing to treat the drive root {} as a repository: a stray .git there \
                 captures every folder below it. Run `git init` in your project folder.",
                main.display()
            );
        }
        let state = common.join("crosstalk");
        let cfg_path = state.join("config.json");
        let (cfg, initialised): (Config, bool) = match fs::read(&cfg_path) {
            Ok(bytes) => (
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("unreadable {}", cfg_path.display()))?,
                true,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Repo::default_config(&main), false),
            Err(e) => return Err(e).with_context(|| format!("reading {}", cfg_path.display())),
        };
        Ok(Repo { main, common, state, cfg, initialised, tier_cache: std::sync::OnceLock::new() })
    }

    /// Like [`Repo::discover`], but the repository must have been set up.
    pub fn open(cwd: &Path) -> Result<Repo> {
        let repo = Repo::discover(cwd)?;
        if !repo.initialised {
            bail!("Crosstalk is not set up in {}. Run `xt init` there first.", repo.main.display());
        }
        if let Some(file) = &repo.cfg.volume_file {
            if repo.cfg.xt_dir.ancestors().last().is_some_and(|p| !p.exists()) {
                if let Some(note) = crate::admin::notice(&repo) {
                    bail!("{note} Waiting for the owner to remount the volume.");
                }
            }
            crate::volume::ensure(file, &repo.cfg.xt_dir)?;
        }
        Ok(repo)
    }

    pub fn default_config(main: &Path) -> Config {
        let name = main
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "repo".into());
        Config {
            version: 1,
            wires_root: main.join(".claude").join("worktrees"),
            xt_dir: main.with_file_name(format!("{name}.xt")),
            linked: Vec::new(),
            hard: false,
            real: Vec::new(),
            checks: Vec::new(),
            reuse_tree_checks: Vec::new(),
            owned: Vec::new(),
            keep: Vec::new(),
            build_slots: 0,
            check_timeout_secs: 0,
            build_lease_secs: None,
            volume_file: None,
            trunk_branch: String::new(),
            initial_trunk: None,
            cache_dir: None,
            playtest_project: None,
            drop_after_plug: true,
            keep_goldens: 0,
            kept_days: None,
            keep_limit_gb: None,
            seed: Vec::new(),
            seed_groups: Default::default(),
            min_free_gb: None,
            storage_limit_gb: 0,
            slot_limit_gb: 0,
            cargo_incremental: None,
            sccache: false,
            trunk_checks: Vec::new(),
            trunk_check_every: 0,
            trunk_check_timeout_secs: 0,
            trunk_check_max_hours: 0,
            rust_cache: None,
            rust_cache_days: 0,
            warm_builds: None,
            single_target: None,
            feedback: false,
            checks_in_given_order: false,
            guard_main: false,
        }
    }

    /// Whether compiles go through the shared Rust compile cache: as set, or
    /// by default where the wires' volume shares blocks. Elsewhere every
    /// kept compile would be a real copy.
    pub fn rust_cache_on(&self) -> bool {
        self.cfg.rust_cache.unwrap_or_else(|| self.tier() == Tier::Shared)
    }

    /// Whether `xt build -- cargo ...` from a wire runs in a warm folder: as
    /// set, or by default where the wires' volume shares blocks, since each
    /// folder is a copy of the repository.
    pub fn warm_builds_on(&self) -> bool {
        self.cfg.warm_builds.unwrap_or_else(|| self.tier() == Tier::Shared)
    }

    pub fn single_target(&self) -> bool {
        self.cfg.single_target.unwrap_or_else(|| self.tier() == Tier::Shared)
    }

    pub fn build_slots(&self) -> usize {
        if self.cfg.build_slots > 0 {
            return self.cfg.build_slots;
        }
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        (cores / 16).max(1)
    }

    pub fn save_config(&self) -> Result<()> {
        fs::create_dir_all(self.state.join("wires"))?;
        atomic_write(self.state.join("config.json"), &serde_json::to_vec_pretty(&self.cfg)?)?;
        Ok(())
    }

    /// Commit new wires start from: trunk when the queue manages it, else the
    /// main checkout's HEAD.
    pub fn trunk_commit(&self) -> Result<String> {
        if let Some(trunk) = crate::git::ref_commit(&self.main, TRUNK_REF) {
            return Ok(trunk);
        }
        // Before the first plug, trunk is the tip of its branch, not whatever
        // the main folder happens to have checked out.
        if !self.cfg.trunk_branch.is_empty() {
            if let Some(tip) = crate::git::ref_commit(&self.main, &format!("refs/heads/{}", self.cfg.trunk_branch)) {
                return Ok(tip);
            }
        }
        crate::git::ref_commit(&self.main, "HEAD").context("the repository has no commits yet")
    }

    pub fn tier(&self) -> Tier {
        if let Some((xt, wires, tier)) = self.tier_cache.get() {
            if xt == &self.cfg.xt_dir && wires == &self.cfg.wires_root {
                return *tier;
            }
        }
        let cloner = fsclone::Cloner::for_paths(&self.cfg.xt_dir, &self.cfg.wires_root);
        let tier = if cloner.share { Tier::Shared } else { Tier::Plain };
        let _ = self.tier_cache.set((self.cfg.xt_dir.clone(), self.cfg.wires_root.clone(), tier));
        tier
    }

    fn record_path(&self, name: &str) -> PathBuf {
        self.state.join("wires").join(format!("{}.json", dir_name(name)))
    }

    pub fn record(&self, name: &str) -> Option<WireRecord> {
        let bytes = fs::read(self.record_path(name)).ok()?;
        let mut rec = serde_json::from_slice::<WireRecord>(&bytes).ok()?;
        rec.path = crate::procs::long_name(&rec.path).into_owned();
        Some(rec)
    }

    pub fn save_record(&self, rec: &WireRecord) -> Result<()> {
        fs::create_dir_all(self.state.join("wires"))?;
        atomic_write(self.record_path(&rec.name), &serde_json::to_vec_pretty(rec)?)?;
        Ok(())
    }

    pub fn remove_record(&self, name: &str) {
        if let Some(rec) = self.record(name) {
            if let Err(e) = crate::storage::remember_scratch(self, &rec) {
                eprintln!("crosstalk: retaining wire record because scratch tracking failed: {e}");
                return;
            }
        }
        let _ = fs::remove_file(self.record_path(name));
    }

    /// Remember where a removed wire's work ended, so that a later landing
    /// that holds those commits, such as an integration wire's that a lane
    /// was merged into, can still tell the lane's tasks. Records older than
    /// 30 days are pruned here.
    pub fn save_dropped(&self, rec: &DroppedWire) {
        let dir = self.state.join("dropped");
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let old = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age.as_secs() > 30 * 86_400);
                if old {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let _ = fs::create_dir_all(&dir);
        if let Ok(bytes) = serde_json::to_vec_pretty(rec) {
            let _ = atomic_write(dir.join(format!("{}.json", dir_name(&rec.name))), &bytes);
        }
    }

    /// What was remembered of a removed wire of this name.
    pub fn dropped(&self, name: &str) -> Option<DroppedWire> {
        let file = self.state.join("dropped").join(format!("{}.json", dir_name(name)));
        serde_json::from_slice(&fs::read(file).ok()?).ok()
    }

    pub fn forget_dropped(&self, name: &str) {
        let _ = fs::remove_file(self.state.join("dropped").join(format!("{}.json", dir_name(name))));
    }

    pub fn records(&self) -> Vec<WireRecord> {
        let mut out = Vec::new();
        if let Ok(dir) = fs::read_dir(self.state.join("wires")) {
            for entry in dir.flatten() {
                if let Ok(bytes) = fs::read(entry.path()) {
                    if let Ok(mut rec) = serde_json::from_slice::<WireRecord>(&bytes) {
                        rec.path = crate::procs::long_name(&rec.path).into_owned();
                        out.push(rec);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
}

/// Folder name for a wire: `/` becomes `+`, as Claude Code does.
pub fn dir_name(name: &str) -> String {
    name.replace('/', "+")
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.split('/').all(|seg| {
            !seg.is_empty()
                && seg != "."
                && seg != ".."
                // A leading dash would be read as an option by Git and by xt.
                && !seg.starts_with('-')
                && seg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        })
}

/// True when both paths exist and name the same folder.
pub fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// True when `child` is inside `parent` (both must exist).
pub fn is_inside(child: &Path, parent: &Path) -> bool {
    match (fs::canonicalize(child), fs::canonicalize(parent)) {
        (Ok(c), Ok(p)) => c.starts_with(p),
        _ => false,
    }
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// `YYYY-MM-DD` for a Unix time, in UTC.
pub fn ymd(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}
