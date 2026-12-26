//! Cargo build sharing. A "golden" is a saved `target/` folder. New wires get
//! a clone of it, so third-party crates are not compiled again.
//!
//! A build cache moved to another path can report crates as fresh that have
//! their old path baked in (measured; see docs/design-review.md). So the
//! workspace's own crates are always marked for rebuild in the new wire; only
//! third-party crates, whose sources sit at a fixed path, are reused.
//!
//! The gate lane is the exception: it is always at the same path, so output
//! saved from it is fully valid there and Cargo's own freshness check decides
//! what to rebuild. Cargo goes by file times, and a lane is written out anew
//! for every plug, so [`settle_times`] gives each file the time it had when
//! the output was built if its content is the same, and a new time if not.
//! The lane's output and output saved by hand from a wire are kept apart, so
//! that a save in a wire never costs the next plug its warm start.

use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::fsclone::{self, Cloner, TreeStats};
use crate::repo::Repo;

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// What `rustc -vV` prints in `dir`, remembered for an hour per toolchain
/// choice. Asking the compiler costs a tenth of a second through rustup, on
/// every wire and every plug. A stale answer only means a build output is
/// offered that Cargo then finds out of date and rebuilds.
fn compiler_identity(repo: &Repo, dir: &Path) -> Result<Vec<u8>> {
    let choice = [
        fs::read(dir.join("rust-toolchain.toml")).unwrap_or_default(),
        fs::read(dir.join("rust-toolchain")).unwrap_or_default(),
        std::env::var("RUSTUP_TOOLCHAIN").unwrap_or_default().into_bytes(),
    ]
    .concat();
    let cache = repo.state.join(format!("rustc-{:016x}.txt", fnv1a(&choice)));
    let fresh = fs::metadata(&cache)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < std::time::Duration::from_secs(3600));
    if fresh {
        if let Ok(known) = fs::read(&cache) {
            if !known.is_empty() {
                return Ok(known);
            }
        }
    }
    let rustc = crate::procs::command("rustc").arg("-vV").current_dir(dir).output().context("could not run rustc")?;
    if !rustc.status.success() {
        bail!("rustc -vV failed in {}", dir.display());
    }
    let _ = crate::repo::atomic_write(&cache, &rustc.stdout);
    Ok(rustc.stdout)
}

/// Identifies a compatible build: same lockfile, same compiler.
pub fn key(repo: &Repo, dir: &Path) -> Result<Option<String>> {
    let lock = dir.join("Cargo.lock");
    if !lock.is_file() {
        return Ok(None);
    }
    let rustc = compiler_identity(repo, dir)?;
    Ok(Some(format!("{:016x}-{:016x}", fnv1a(&fs::read(lock)?), fnv1a(&rustc))))
}

fn gold_dir(repo: &Repo) -> PathBuf {
    repo.cfg.xt_dir.join("gold").join("cargo")
}

/// A file in a saved build output naming the folder it was built in.
const BUILT_AT: &str = "xt-built-at.txt";
/// The commit whose files it was built from.
const BUILT_FROM: &str = "xt-built-from.txt";
/// The times of the lane's files that differed from its base when the output
/// was saved: one `<nanoseconds since 1970>\t<path>` per line.
const FILE_TIMES: &str = "xt-file-times.txt";
/// There while a saved build output is being brought up to date. One that has
/// it and whose lock is free was left half done, and must not be used.
const UPDATING: &str = "xt-updating.txt";
/// The files in a saved build output that are Crosstalk's.
const NOTES: [&str; 5] = [BUILT_AT, BUILT_FROM, FILE_TIMES, UPDATING, ".xt-clone"];
/// How long a landing waits for wires that are copying the saved output. It
/// then lands without saving: the lane keeps its own output, and the next
/// landing saves.
const LANDING_WAITS: Duration = Duration::from_secs(10);
/// Added to the key of output that was saved from anywhere but the gate lane.
const BY_HAND: &str = ".wire";

/// Where the gate lane is. Always the same path, so that build output saved
/// from one lane is valid in the next.
pub fn lane_path(repo: &Repo) -> PathBuf {
    repo.cfg.xt_dir.join("gate").join("lane")
}

fn is_lane(repo: &Repo, dir: &Path) -> bool {
    crate::procs::fold(dir) == crate::procs::fold(&lane_path(repo))
}

#[derive(Serialize)]
pub struct Saved {
    pub key: String,
    /// The files that were copied.
    pub stats: TreeStats,
    /// Files that the last save had already, unchanged.
    pub unchanged: u64,
    /// Files and folders the last save had that are gone.
    pub removed: u64,
    /// Nothing was saved: new wires were copying the last save.
    pub skipped: bool,
    pub ms: u64,
}

/// The lock on one saved build output: shared by those who copy it, held
/// alone by whoever changes it.
fn lock_name(saved: &Path) -> String {
    format!("gold-{}", saved.file_name().unwrap_or_default().to_string_lossy())
}

fn usable(saved: &Path) -> bool {
    saved.join(BUILT_AT).is_file() && !saved.join(UPDATING).exists()
}

/// Delete a saved build output, unless a new wire is copying it.
pub fn remove_saved(repo: &Repo, saved: &Path) -> bool {
    match crate::slots::try_quiet(repo, &lock_name(saved)) {
        Ok(Some(_held)) => fs::remove_dir_all(saved).is_ok(),
        _ => false,
    }
}

fn nanos(t: SystemTime) -> u128 {
    t.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

/// The names `git diff` gives for what differs between two commits.
fn differing(repo: &Repo, from: &str, to: &str) -> Result<Vec<String>> {
    let out = crate::git::git(&repo.main, ["diff", "--name-only", "--no-renames", "-z", from, to])?;
    Ok(out.split('\0').filter(|f| !f.is_empty()).map(String::from).collect())
}

/// What a gate lane holds when its build output is saved.
pub struct LaneSource<'a> {
    /// The commit the lane's files are at.
    pub commit: &'a str,
    /// The commit of the base the lane was made from.
    pub base: &'a str,
}

/// Save `from/target` as the golden for its lockfile and compiler. A gate
/// lane says what it was built from; anything else is asked for its commit.
///
/// A landing changes few files of a large `target`, often none, so the last
/// save is brought up to date where there is one: comparing 57,600 files
/// takes a second or two, where cloning them all took 45 s of every landing.
pub fn save(repo: &Repo, from: &Path, lane: Option<LaneSource>, report: Option<fsclone::Progress>) -> Result<Saved> {
    let started = Instant::now();
    let target = from.join("target");
    if !target.is_dir() {
        bail!("{} has no target folder: build there first", from.display());
    }
    let key = key(repo, from)?.with_context(|| format!("{} has no Cargo.lock", from.display()))?;
    // Output saved by hand goes beside the lane's, never over it.
    let lane_kind = lane.is_some() || is_lane(repo, from);
    let name = if lane_kind { key.clone() } else { format!("{key}{BY_HAND}") };
    let root = gold_dir(repo);
    fs::create_dir_all(&root)?;
    let dest = root.join(&name);
    let cloner = Cloner::for_paths(&target, &root);
    // Incremental state is good only at the path it was built at: rustc
    // throws it away anywhere else. The gate lane is always at the same
    // path, so its own is kept, and its next plug compiles only what changed.
    // Notes of an earlier save may have come along inside `target`.
    let keep = move |rel: &Path, is_dir: bool| {
        (lane_kind || !(is_dir && rel.file_name().is_some_and(|n| n == "incremental")))
            && !NOTES.iter().any(|n| rel == Path::new(n))
    };
    let ms = || started.elapsed().as_millis() as u64;
    let limit = if lane.is_some() { LANDING_WAITS } else { Duration::from_secs(600) };
    let lock = lock_name(&dest);
    let Some(held) = crate::slots::wait_quiet(repo, &lock, limit)? else {
        return Ok(Saved { key, stats: TreeStats::default(), unchanged: 0, removed: 0, skipped: true, ms: ms() });
    };
    if usable(&dest) {
        let update = || -> Result<fsclone::Mirrored> {
            fs::write(dest.join(UPDATING), b"")?;
            let done = fsclone::mirror(&target, &dest, &cloner, &keep, &NOTES, report)?;
            write_notes(repo, from, &dest, lane.as_ref())?;
            fs::remove_file(dest.join(UPDATING))?;
            Ok(done)
        };
        match update() {
            Ok(done) => {
                return Ok(Saved { key, stats: done.cloned, unchanged: done.same, removed: done.removed, skipped: false, ms: ms() })
            }
            Err(e) => eprintln!("crosstalk: the saved build output could not be brought up to date ({e:#}); saving it whole"),
        }
    }
    // None yet, or one that was left half done: made whole beside its place.
    if dest.exists() {
        fs::remove_dir_all(&dest)?;
    }
    drop(held);
    let staging = root.join(format!("{name}.tmp{}", std::process::id()));
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    let whole = || -> Result<TreeStats> {
        let stats = fsclone::clone_reporting(&target, &staging, &cloner, &keep, report)?;
        write_notes(repo, from, &staging, lane.as_ref())?;
        let _held = crate::slots::acquire_quiet(repo, &lock)?;
        if dest.exists() {
            fs::remove_dir_all(&dest)?;
        }
        fs::rename(&staging, &dest)?;
        Ok(stats)
    };
    match whole() {
        Ok(stats) => Ok(Saved { key, stats, unchanged: 0, removed: 0, skipped: false, ms: ms() }),
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            Err(e).context("saving the build output")
        }
    }
}

/// Say in `saved` where its output was built, from what, and the times of the
/// files it was built from.
fn write_notes(repo: &Repo, from: &Path, saved: &Path, lane: Option<&LaneSource>) -> Result<()> {
    let _ = fs::remove_file(saved.join(BUILT_FROM));
    let _ = fs::remove_file(saved.join(FILE_TIMES));
    match lane {
        Some(source) => {
            fs::write(saved.join(BUILT_FROM), source.commit)?;
            // Every file the lane wrote itself, with the time it has now.
            let mut times = String::new();
            for file in differing(repo, source.base, source.commit).unwrap_or_default() {
                if let Ok(when) = fs::metadata(from.join(&file)).and_then(|m| m.modified()) {
                    times.push_str(&format!("{}\t{file}\n", nanos(when)));
                }
            }
            fs::write(saved.join(FILE_TIMES), times)?;
        }
        None => {
            if let Ok(head) = crate::git::git(from, ["rev-parse", "HEAD"]) {
                fs::write(saved.join(BUILT_FROM), head)?;
            }
        }
    }
    // Where it was built: output is only fully valid again at that path. Its
    // own time says when the output was saved.
    fs::write(saved.join(BUILT_AT), from.to_string_lossy().as_bytes())?;
    Ok(())
}

#[derive(Serialize)]
pub struct Restored {
    pub key: String,
    pub stats: TreeStats,
    /// Workspace crates marked for rebuild.
    pub reset: u64,
    /// The output was built in this very folder, so all of it is valid here.
    pub built_here: bool,
    /// The commit the output was built from, when that was recorded.
    pub built_from: Option<String>,
    /// When it was saved, in seconds since 1970.
    pub saved_unix: u64,
    /// File times recorded with it; see [`settle_times`].
    #[serde(skip)]
    times: Vec<(String, SystemTime)>,
}

/// One saved build output, for `xt doctor`.
#[derive(Serialize)]
pub struct Golden {
    pub key: String,
    /// Saved by a plug from the gate lane, or by hand from a wire.
    pub from_lane: bool,
    pub built_at: String,
    pub built_from: Option<String>,
    pub saved_unix: u64,
}

fn saved_unix(dir: &Path) -> u64 {
    fs::metadata(dir.join(BUILT_AT))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn built_from(dir: &Path) -> Option<String> {
    fs::read_to_string(dir.join(BUILT_FROM)).ok().map(|c| c.trim().to_string()).filter(|c| !c.is_empty())
}

/// Every saved build output, newest first.
pub fn goldens(repo: &Repo) -> Vec<Golden> {
    let mut out: Vec<Golden> = fs::read_dir(gold_dir(repo))
        .map(|dir| {
            dir.flatten()
                .filter(|e| e.path().join(BUILT_AT).is_file())
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let built_at = fs::read_to_string(e.path().join(BUILT_AT)).unwrap_or_default().trim().to_string();
                    Golden {
                        // By where it was built, not by its name: output saved
                        // by an earlier xt has one name for both kinds.
                        from_lane: is_lane(repo, Path::new(&built_at)),
                        key: name.trim_end_matches(BY_HAND).to_string(),
                        built_at,
                        built_from: built_from(&e.path()),
                        saved_unix: saved_unix(&e.path()),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|g| std::cmp::Reverse(g.saved_unix));
    out
}

/// The workspace's own crates: the packages its lockfile lists without a
/// source, since those are built from this folder. Read from the file, where
/// `cargo metadata` used to be run for the same list at a third of a second
/// per wire.
fn workspace_members(wire: &Path) -> Result<Vec<String>> {
    let lock = fs::read_to_string(wire.join("Cargo.lock")).context("reading Cargo.lock")?;
    let mut members = Vec::new();
    for package in lock.split("[[package]]").skip(1) {
        let field = |key: &str| {
            package
                .lines()
                .find_map(|l| l.trim().strip_prefix(key).and_then(|rest| rest.trim().strip_prefix('=')))
                .map(|v| v.trim().trim_matches('"').to_string())
        };
        if field("source").is_none() {
            if let Some(name) = field("name") {
                // Cargo names build folders with underscores kept as written.
                members.push(name);
            }
        }
    }
    if members.is_empty() {
        bail!("no workspace crate found in Cargo.lock");
    }
    Ok(members)
}

/// Remove the freshness records of the workspace's own crates, so Cargo
/// rebuilds them here. Returns how many were removed.
fn reset_members(target: &Path, members: &[String]) -> u64 {
    let mut removed = 0;
    let fingerprints = walkdir::WalkDir::new(target)
        .max_depth(3)
        .into_iter()
        .flatten()
        .filter(|e| e.file_type().is_dir() && e.file_name() == ".fingerprint");
    for dir in fingerprints {
        let Ok(entries) = fs::read_dir(dir.path()) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((package, hash)) = name.rsplit_once('-') else { continue };
            let is_hash = hash.len() == 16 && hash.chars().all(|c| c.is_ascii_hexdigit());
            if is_hash && members.iter().any(|m| m == package) && fs::remove_dir_all(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// The CMake folders that build scripts made in one crate's `out`: the `cmake`
/// crate uses `out/build`, others `out` itself or a folder for each library.
fn cmake_folders(out: &Path) -> Vec<PathBuf> {
    let mut found = vec![out.to_path_buf()];
    for dir in fs::read_dir(out).into_iter().flatten().flatten() {
        if dir.file_type().is_ok_and(|t| t.is_dir()) {
            found.push(dir.path());
            found.push(dir.path().join("build"));
        }
    }
    found.retain(|dir| dir.join("CMakeCache.txt").is_file());
    found
}

/// Build output copied from another folder holds CMake caches that name that
/// folder, and CMake refuses to run with one ("is different than the directory
/// where CMakeCache.txt was created"): a crate with C++ in it then fails to
/// build as soon as its build script has a reason to run again. Remove such
/// caches, as `cmake --fresh` does; the libraries beside them stay, and are
/// used for as long as Cargo finds the crate fresh. Returns how many.
pub fn settle_cmake(target: &Path) -> usize {
    let mut removed = 0;
    for profile in crate::landed::profiles(target) {
        for package in fs::read_dir(profile.join("build")).into_iter().flatten().flatten().map(|e| e.path()) {
            // `build/<package>-<hash>/out`, or from Cargo 1.100 on
            // `build/<package>/<hash>/out`.
            let outs: Vec<PathBuf> = match package.join("out") {
                out if out.is_dir() => vec![out],
                _ => fs::read_dir(&package).into_iter().flatten().flatten().map(|e| e.path().join("out")).collect(),
            };
            for dir in outs.iter().flat_map(|out| cmake_folders(out)) {
                let cache = dir.join("CMakeCache.txt");
                let Ok(bytes) = fs::read(&cache) else { continue };
                let text = String::from_utf8_lossy(&bytes);
                let made_in = text.lines().find_map(|l| l.strip_prefix("CMAKE_CACHEFILE_DIR:INTERNAL="));
                let moved = made_in.is_some_and(|at| !crate::repo::same_path(Path::new(at.trim()), &dir));
                if moved && fs::remove_file(&cache).is_ok() {
                    let _ = fs::remove_dir_all(dir.join("CMakeFiles"));
                    removed += 1;
                }
            }
        }
    }
    removed
}

/// Give a new wire the golden build output for its lockfile, if one exists.
pub fn restore(repo: &Repo, wire: &Path) -> Result<Option<Restored>> {
    restore_into(repo, wire, false)
}

/// Only a newly created, marked build clone can be populated in place.
pub(crate) fn restore_into(repo: &Repo, wire: &Path, private: bool) -> Result<Option<Restored>> {
    // Nothing saved yet: nothing to ask the compiler about.
    let any_saved = fs::read_dir(gold_dir(repo)).map(|mut d| d.next().is_some()).unwrap_or(false);
    if !any_saved || (!private && wire.join("target").exists()) {
        return Ok(None);
    }
    let Some(key) = key(repo, wire)? else { return Ok(None) };
    // The lane takes its own output when there is some, since that needs no
    // crate rebuilt. A wire takes whichever was saved last.
    let (lanes, by_hand) = (gold_dir(repo).join(&key), gold_dir(repo).join(format!("{key}{BY_HAND}")));
    let mut found: Vec<PathBuf> = [lanes, by_hand].into_iter().filter(|d| d.join(BUILT_AT).is_file()).collect();
    if !is_lane(repo, wire) {
        found.sort_by_key(|d| std::cmp::Reverse(saved_unix(d)));
    }
    let target = wire.join("target");
    // Whoever brings one up to date does so in seconds, and is waited for.
    let mut held = None;
    let gold = found.into_iter().find(|gold| {
        held = crate::slots::share_quiet(repo, &lock_name(gold)).ok();
        held.is_some() && usable(gold)
    });
    let Some(gold) = gold.filter(|_| private || !target.exists()) else {
        return Ok(None);
    };
    let cloner = Cloner::for_paths(&gold, wire);
    // The lane's incremental state is no use anywhere but in the lane.
    let here_too = is_lane(repo, wire);
    let stats = fsclone::clone_tree(&gold, &target, &cloner, &|rel, is_dir| {
        let incremental = is_dir && rel.file_name().is_some_and(|n| n == "incremental");
        !NOTES.iter().any(|n| rel == Path::new(n)) && (here_too || !incremental)
    })?;
    let times: Vec<(String, SystemTime)> = fs::read_to_string(gold.join(FILE_TIMES))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (when, file) = line.split_once('\t')?;
            let when: u128 = when.parse().ok()?;
            let when = SystemTime::UNIX_EPOCH
                + Duration::new((when / 1_000_000_000) as u64, (when % 1_000_000_000) as u32);
            Some((file.to_string(), when))
        })
        .collect();
    let (built_from, saved_unix) = (built_from(&gold), saved_unix(&gold));
    let built_at = fs::read_to_string(gold.join(BUILT_AT));
    drop(held);
    settle_cmake(&target);
    // Build output moved to another folder can call the workspace's own
    // crates fresh while they still hold the old folder's path, so those are
    // rebuilt. At the very folder it was built in, none of that applies and
    // Cargo's own freshness check is the right one: only what changed is
    // rebuilt. The gate lane is always at the same path for this reason.
    let built_here = built_at
        .map(|at| crate::repo::same_path(Path::new(at.trim()), wire))
        .unwrap_or(false);
    if built_here && std::env::var_os("XT_COLD_CHECKS").is_none() {
        return Ok(Some(Restored { key, stats, reset: 0, built_here: true, built_from, saved_unix, times }));
    }
    match workspace_members(wire) {
        Ok(members) => {
            let reset = reset_members(&target, &members);
            Ok(Some(Restored { key, stats, reset, built_here: false, built_from, saved_unix, times: Vec::new() }))
        }
        Err(e) => {
            // Without the member list nothing can be trusted: start cold.
            let _ = fs::remove_dir_all(&target);
            Err(e)
        }
    }
}

/// What [`settle_times`] did to a lane's files.
#[derive(Serialize, Default, Clone)]
pub struct Settled {
    /// Files written anew whose content the build output was built from, given
    /// back the time they had then.
    pub kept: usize,
    /// Files that differ from what the output was built from but carried an
    /// old time, given a new one.
    pub touched: usize,
    /// The output could not be compared with the lane, so the workspace's own
    /// crates were marked for rebuild.
    pub reset: u64,
    /// Folders the lane made, given a time older than any build.
    pub folders: usize,
    /// Folders that gained or lost a file since the output was built, given
    /// the time of now.
    pub folders_changed: usize,
}

fn set_time(path: &Path, when: SystemTime) -> std::io::Result<()> {
    fs::OpenOptions::new().write(true).open(path)?.set_modified(when)
}

fn set_folder_time(path: &Path, when: SystemTime) -> std::io::Result<()> {
    #[cfg(windows)]
    let folder = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?
    };
    #[cfg(not(windows))]
    let folder = fs::File::open(path)?;
    folder.set_modified(when)
}

/// A time older than any build output: 1 January 2000.
fn long_ago() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(946_684_800)
}

/// Put right the times of the lane's folders.
///
/// A build script may name a folder in `rerun-if-changed`, and Cargo then
/// compares the newest time of anything in it, the folders included, with
/// the script's last run. Every folder in a new lane is made anew, so without
/// this each such script runs again in every plug and everything that depends
/// on it is rebuilt, even when the plug changed no Rust at all (about 45 s of
/// each such plug where it was measured).
///
/// A folder's own time only says that an entry was added, removed or renamed;
/// the files carry their own times, which [`settle_times`] has put right. So
/// every folder the lane made gets a time older than any build, and then the
/// nearest folder above each file that changed since the output was built
/// gets the time of now, so an added or removed file still counts.
fn settle_folders(lane: &Path, changed: &[String], since: SystemTime, now: SystemTime, done: &mut Settled) {
    let walk = walkdir::WalkDir::new(lane).min_depth(1).into_iter().filter_entry(|e| {
        // Links to shared folders are not followed: their folders are the
        // base's, with the base's times.
        e.file_type().is_dir() && !(e.depth() == 1 && (e.file_name() == "target" || e.file_name() == ".git"))
    });
    for entry in walk.flatten() {
        let made_here = entry.metadata().ok().and_then(|m| m.modified().ok()).is_some_and(|t| t >= since);
        // A protected base folder refuses the new time; it is not counted.
        if made_here && set_folder_time(entry.path(), long_ago()).is_ok() {
            done.folders += 1;
        }
    }
    let mut renewed = std::collections::HashSet::new();
    for file in changed {
        let mut folder = lane.join(file);
        // The nearest folder that is still there: a removed file's own, or
        // the one above a removed folder.
        while folder.pop() && folder.starts_with(lane) && !folder.is_dir() {}
        if folder.starts_with(lane)
            && folder != lane
            && renewed.insert(folder.clone())
            && set_folder_time(&folder, now).is_ok()
        {
            done.folders_changed += 1;
        }
    }
}

/// Make the file times in a gate lane say what Cargo needs to hear, once the
/// lane holds `commit` and the build output in `restored`.
///
/// Cargo rebuilds a crate when one of its files is newer than the output. A
/// lane starts as a clone of the base, whose files keep their old times, and
/// has every file that differs from the base written anew, with the time of
/// writing. Left alone, that is wrong in both directions:
///
/// - A file written anew looks changed although the output was built from the
///   very same content. Every crate touched since the base was made would be
///   rebuilt in every plug. Such a file gets back the exact time it had when
///   the output was built, so Cargo judges it as it did then.
/// - A file that went back to the base's content, as after a revert, is a
///   clone with an old time, and looks unchanged although the output was built
///   from something else. Such a file gets the time of now, so that it is
///   rebuilt. Without this a check could pass on code that is not in the
///   merge.
///
/// `since` is a time from before the lane was made: only files written after
/// it are the lane's own. Files that are still links to the base are never
/// given another time.
pub fn settle_times(repo: &Repo, lane: &Path, restored: &Restored, commit: &str, since: SystemTime) -> Settled {
    let mut done = Settled::default();
    if !restored.built_here {
        // Built in another folder: the workspace's crates rebuild anyway.
        return done;
    }
    let changed = match restored.built_from.as_deref().map(|from| differing(repo, from, commit)) {
        Some(Ok(changed)) => changed,
        // An output from before this was recorded, or a commit that is gone.
        _ => {
            if let Ok(members) = workspace_members(lane) {
                done.reset = reset_members(&lane.join("target"), &members);
            }
            return done;
        }
    };
    let now = SystemTime::now();
    let written_here = |path: &Path| {
        fs::metadata(path).ok().filter(|m| m.is_file()).and_then(|m| m.modified().ok()).map(|t| t >= since)
    };
    for file in &changed {
        let path = lane.join(file);
        if written_here(&path) == Some(false)
            && crate::wire::own(lane, Path::new(file), false).is_ok()
            && set_time(&path, now).is_ok()
        {
            done.touched += 1;
        }
    }
    let changed: std::collections::HashSet<&str> = changed.iter().map(String::as_str).collect();
    for (file, when) in &restored.times {
        let path = lane.join(file);
        if changed.contains(file.as_str()) || written_here(&path) != Some(true) || fsclone::is_protected(&path) {
            continue;
        }
        if set_time(&path, *when).is_ok() {
            done.kept += 1;
        }
    }
    let changed: Vec<String> = changed.into_iter().map(String::from).collect();
    settle_folders(lane, &changed, since, now, &mut done);
    done
}

pub fn is_cargo(cmd: &[String]) -> bool {
    cmd.first().and_then(|c| Path::new(c).file_stem()).is_some_and(|n| n.eq_ignore_ascii_case("cargo"))
}

pub fn compiles(cmd: &[String]) -> bool {
    is_cargo(cmd)
        && cmd.iter().take_while(|a| *a != "--").any(|a| {
            matches!(
                a.as_str(),
                "build"
                    | "b"
                    | "check"
                    | "c"
                    | "test"
                    | "t"
                    | "run"
                    | "r"
                    | "bench"
                    | "rustc"
                    | "clippy"
                    | "doc"
                    | "nextest"
                    | "install"
            )
        })
}

fn option(cmd: &[String], name: &str) -> Option<String> {
    let mut args = cmd.iter().take_while(|a| *a != "--");
    while let Some(a) = args.next() {
        if a == name {
            return args.next().cloned();
        }
        if let Some(value) = a.strip_prefix(name).and_then(|s| s.strip_prefix('=')) {
            return Some(value.into());
        }
    }
    None
}

/// Resolve workspace/config defaults before joining the slot queue. Metadata
/// is offline and does not build dependencies. An invalid manifest should
/// still get Cargo's own error from the actual command.
pub fn target_lock(cwd: &Path, cmd: &[String], keep: bool) -> (String, PathBuf) {
    let raw = option(cmd, "--target-dir")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").filter(|_| keep).map(PathBuf::from))
        .or_else(|| {
            let mut c = std::process::Command::new(&cmd[0]);
            c.current_dir(cwd).env_remove("CARGO_TARGET_DIR");
            if let Some(toolchain) = cmd.get(1).filter(|s| s.starts_with('+')) {
                c.arg(toolchain);
            }
            c.args(["metadata", "--offline", "--no-deps", "--format-version", "1"]);
            for flag in ["--manifest-path", "--config"] {
                if let Some(value) = option(cmd, flag) {
                    c.arg(flag).arg(value);
                }
            }
            let o = c.output().ok()?;
            let meta: serde_json::Value = serde_json::from_slice(&o.stdout).ok()?;
            Some(PathBuf::from(meta["target_directory"].as_str()?))
        })
        .unwrap_or_else(|| "target".into());
    let path = std::path::absolute(cwd.join(raw)).unwrap_or_else(|_| cwd.join("target"));
    let normalized = path
        .ancestors()
        .find_map(|parent| {
            let base = parent.canonicalize().ok()?;
            Some(base.join(path.strip_prefix(parent).ok()?))
        })
        .unwrap_or(path);
    (format!("cargo-target-{}", crate::slots::key_of(&crate::procs::fold(&normalized))), normalized)
}

/// Windows refuses to replace an executable in use. A process under this
/// target is a lead, not proof that the compile failed for this reason.
pub fn running_targets(path: &Path) {
    let prefix = format!("{}\\", crate::procs::fold(path));
    let active: Vec<_> = crate::procs::list()
        .into_iter()
        .filter(|p| p.exe.as_ref().is_some_and(|exe| exe.starts_with(&prefix)))
        .take(6)
        .map(|p| format!("{} (PID {})", p.name, p.pid))
        .collect();
    if !active.is_empty() {
        eprintln!("crosstalk: running under {}: {}. For access denied (OS error 5) or a sharing violation, wait for the program to exit or use a warm build and --take to a separate destination. xt own cannot unlock a running executable.", path.display(), active.join(", "));
    }
}

/// A locality hint only. Cargo still validates every dependency and artifact.
/// Include the invocation directory, toolchain, tracked dependency inputs,
/// compilation options (including packages, features, target and profile) and
/// local manifest changes. Exclude program arguments after the separator.
pub fn affinity(root: &Path, cwd: &Path, cmd: &[String]) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut add = |bytes: &[u8]| {
        h.update(bytes.len().to_le_bytes());
        h.update(bytes);
    };
    add(cwd.strip_prefix(root).ok()?.as_os_str().as_encoded_bytes());
    for arg in cmd.iter().skip(1).take_while(|arg| *arg != "--") {
        if !matches!(arg.as_str(), "--offline" | "--locked" | "--quiet" | "-q" | "--verbose" | "-v") {
            add(arg.as_bytes());
        }
    }
    for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET", "RUSTUP_TOOLCHAIN", "RUSTC"] {
        add(std::env::var_os(name).unwrap_or_default().as_encoded_bytes());
    }
    for path in
        ["Cargo.lock", "Cargo.toml", ".cargo/config.toml", ".cargo/config", "rust-toolchain.toml", "rust-toolchain"]
    {
        add(&fs::read(root.join(path)).unwrap_or_default());
    }
    let tree = crate::git::git(root, ["ls-tree", "HEAD", "--", "vendor", "third_party", "third-party"]).ok()?;
    add(tree.as_bytes());
    let manifests = crate::git::git(root, ["ls-files", "-z", "--cached", "--", "*/Cargo.toml"]).ok()?;
    for path in manifests.split_terminator('\0') {
        if !path.starts_with("vendor/") && !path.starts_with("third_party/") && !path.starts_with("third-party/") {
            add(path.as_bytes());
            add(&fs::read(root.join(path)).unwrap_or_default());
        }
    }
    Some(format!("{:x}", h.finalize())[..24].to_string())
}

pub fn restored_executables(root: &Path) -> Vec<PathBuf> {
    let target = root.join("target");
    walkdir::WalkDir::new(&target)
        .min_depth(2)
        .max_depth(3)
        .into_iter()
        .filter_entry(|e| !matches!(e.file_name().to_str(), Some("deps" | "incremental" | "build" | ".fingerprint")))
        .flatten()
        .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|s| s.eq_ignore_ascii_case("exe")))
        .map(|e| e.path().strip_prefix(root).unwrap_or(e.path()).to_path_buf())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CMake cache works only in the folder it was made in.
    #[test]
    fn copied_cmake_caches_go_and_what_was_built_stays() {
        let root = std::env::temp_dir().join(format!("xt-cmake-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let target = root.join("target");
        fs::create_dir_all(target.join("debug").join("deps")).unwrap();
        let folder = |package: &str| target.join("debug").join("build").join(package).join("out").join("build");
        let make = |package: &str, made_in: &Path| {
            let dir = folder(package);
            fs::create_dir_all(dir.join("CMakeFiles")).unwrap();
            let made_in = made_in.to_string_lossy().replace('\\', "/");
            let cache = format!("# a cache\nCMAKE_BUILD_TYPE:STRING=Release\nCMAKE_CACHEFILE_DIR:INTERNAL={made_in}\n");
            fs::write(dir.join("CMakeCache.txt"), cache).unwrap();
            fs::write(dir.join("jolt.lib"), "built").unwrap();
        };
        make("copied-1", &root.join("lane").join("target"));
        make("own-2", &folder("own-2"));
        assert_eq!(settle_cmake(&target), 1);
        let (copied, own) = (folder("copied-1"), folder("own-2"));
        assert!(!copied.join("CMakeCache.txt").exists() && !copied.join("CMakeFiles").exists());
        assert!(copied.join("jolt.lib").is_file(), "the library is still good");
        assert!(own.join("CMakeCache.txt").is_file() && own.join("CMakeFiles").is_dir());
        assert_eq!(settle_cmake(&target), 0, "nothing left to do");
        let _ = fs::remove_dir_all(&root);
    }
}
