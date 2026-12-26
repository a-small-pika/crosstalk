//! Keeping build data from filling the wires' volume, without giving up
//! what makes builds fast.
//!
//! Three things grow with use and are removed by nothing else:
//!
//! - **rustc's older incremental sessions.** rustc keeps a crate's state in a
//!   session folder and starts each compile from the newest. It removes the
//!   one it started from when it finishes, but on Windows it cannot, because
//!   it still has that folder's files mapped. So every crate folder holds two
//!   full sessions, and the older is never read again: about 40% of a warm
//!   build folder's incremental state in a large repository.
//! - **Crate folders nothing compiles any more.** A crate gets a folder per
//!   shape it is compiled in (as a test or not, with other features, after a
//!   change to the lockfile). rustc removes a folder's old sessions, never a
//!   folder: one whose shape is no longer built stays for good.
//! - **Kept compiles nobody can use.** The compile cache keeps what a wire
//!   compiled for that wire alone when its outputs name the wire. Once the
//!   wire is gone, nothing can use them.
//!
//! - **Older versions of the same compile.** Each edit of a workspace crate
//!   is kept as a new compile of the same output (same crate, same shape).
//!   An older one is almost never asked for again: in one repository, 34 of 452 kept
//!   compiles of its own crates were ever reused, and almost none of those
//!   once a newer one existed. The newest two of each output are kept, and
//!   older ones go once they have not been used for an hour
//!   (`rustcache::orphans`).
//!
//! - **Whole build profiles nothing builds any more.** A slot keeps a folder
//!   per profile it was ever asked for (`debug`, `release`, a profiling
//!   profile ...), each several gigabytes in a large workspace. One build of
//!   a rarely used profile used to stay in every slot for good.
//!
//! The first and third are removed whenever they are found: nothing is lost.
//! A crate folder goes once the same crate has been compiled in another
//! folder a day after it was last written, and a whole profile once nothing
//! has built in it for three days (`PROFILE_IDLE`). Beyond that, only room
//! decides: when the volume falls below half its warning level, the least
//! recently used kept compiles and crate folders go first, and nothing used
//! in the last hour, until it is back above the warning level or removing
//! more gives back little (kept compiles share their blocks with build
//! folders, so removing them can free nothing). Between the two levels xt
//! only warns. Spare room is used for speed, and given back when work needs it.
//!
//! When the volume lives in a file that grows as it is used, the disk holding
//! that file counts too: the file never shrinks by itself, so a host disk
//! short of room (`volume::Space::host_low`) makes builds give back
//! everything idle for a day, whatever room the volume has, so that the file
//! stops growing; `xt volume compact` then returns the room to the host.

use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::repo::{human, Repo};

/// A crate folder that has not been written for this long, while the same
/// crate has been compiled since in another of its folders, is removed.
pub const DORMANT: Duration = Duration::from_secs(24 * 3600);
/// A build profile nothing has built in for this long is removed whole.
pub const PROFILE_IDLE: Duration = Duration::from_secs(3 * 24 * 3600);
/// When room is short, nothing used in this long is removed.
const RECENT: Duration = Duration::from_secs(3600);
/// Making room goes this far past the warning level, so that the next build
/// does not start it again at once.
const MARGIN: u64 = 2 << 30;
/// Tidying in passing happens at most this often.
const EVERY: Duration = Duration::from_secs(10 * 60);

/// What a clean-up removed.
#[derive(Default, Serialize, Clone, Debug)]
pub struct Freed {
    /// Older incremental sessions, which rustc never reads again.
    pub sessions: u64,
    /// Crate folders of incremental state.
    pub folders: u64,
    /// Test programs a newer build of the same name replaced.
    pub programs: u64,
    /// Kept compiles no build can be given.
    pub compiles: u64,
    /// Kept compiles a newer compile of the same output replaced.
    #[serde(default)]
    pub superseded: u64,
    /// Whole build profiles (`target/<profile>`) nothing has built in lately.
    #[serde(default)]
    pub profiles: u64,
    /// Their size by file size.
    pub bytes: u64,
    /// Build folders left alone because something is building in them.
    pub busy: Vec<String>,
}

impl Freed {
    pub fn add(&mut self, other: Freed) {
        self.sessions += other.sessions;
        self.folders += other.folders;
        self.programs += other.programs;
        self.compiles += other.compiles;
        self.superseded += other.superseded;
        self.profiles += other.profiles;
        self.bytes += other.bytes;
        self.busy.extend(other.busy);
    }

    pub fn is_empty(&self) -> bool {
        self.sessions + self.folders + self.programs + self.compiles + self.superseded + self.profiles == 0
    }

    /// One line, or nothing when nothing was removed.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.sessions > 0 {
            parts.push(format!("{} older incremental session(s)", self.sessions));
        }
        if self.folders > 0 {
            parts.push(format!("{} crate folder(s) of incremental state", self.folders));
        }
        if self.programs > 0 {
            parts.push(format!("{} replaced test program(s) and debug file(s)", self.programs));
        }
        if self.compiles > 0 {
            parts.push(format!("{} kept compile(s)", self.compiles));
        }
        if self.superseded > 0 {
            parts.push(format!("{} older kept compile(s) that newer ones replaced", self.superseded));
        }
        if self.profiles > 0 {
            parts.push(format!("{} build profile folder(s) nothing had built in lately", self.profiles));
        }
        if parts.is_empty() {
            return String::new();
        }
        format!("removed {}: {} by file size", parts.join(", "), human(self.bytes))
    }
}

/// One session folder of a crate folder: `s-<time>-<random>-<hash>` once
/// rustc has finished it, `s-<time>-<random>-working` while it writes it.
struct Session {
    path: PathBuf,
    lock: PathBuf,
    /// When it began, in microseconds since 1970, as rustc writes it.
    began: u64,
    finished: bool,
}

/// rustc writes a session's time in base 36.
fn base36(text: &str) -> Option<u64> {
    text.chars().try_fold(0u64, |n, c| n.checked_mul(36)?.checked_add(c.to_digit(36)? as u64))
}

fn sessions(crate_folder: &Path) -> Vec<Session> {
    let Ok(list) = fs::read_dir(crate_folder) else { return Vec::new() };
    list.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let parts: Vec<&str> = name.split('-').collect();
            let [s, time, random, last] = parts[..] else { return None };
            if s != "s" {
                return None;
            }
            Some(Session {
                lock: crate_folder.join(format!("s-{time}-{random}.lock")),
                began: base36(time)?,
                finished: last != "working",
                path: e.path(),
            })
        })
        .collect()
}

fn remove_tree(path: &Path) -> Option<u64> {
    let bytes = crate::fsclone::measure(path).1;
    fs::remove_dir_all(path).ok().map(|_| bytes)
}

/// A crate folder of incremental state: `<crate>-<hash>`.
struct CrateFolder {
    path: PathBuf,
    name: String,
    /// When its newest session began.
    last: SystemTime,
}

/// Remove the sessions rustc will not read again from each crate folder of
/// an `incremental` folder, and return the crate folders that are left.
/// The caller holds Cargo's locks on the build folder.
fn older_sessions(incremental: &Path, out: &mut Freed) -> Vec<CrateFolder> {
    let Ok(list) = fs::read_dir(incremental) else { return Vec::new() };
    let mut folders = Vec::new();
    for entry in list.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())) {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((crate_name, _)) = name.rsplit_once('-') else { continue };
        let all = sessions(&path);
        let newest = all.iter().filter(|s| s.finished).map(|s| s.began).max();
        let an_hour_ago = (SystemTime::now() - RECENT).duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0);
        for s in &all {
            // rustc starts from the newest finished session. Unfinished ones
            // are compiles that died, unless one is running now.
            let stale = match s.finished {
                true => Some(s.began) != newest,
                false => s.began < an_hour_ago,
            };
            if !stale {
                continue;
            }
            if let Some(bytes) = remove_tree(&s.path) {
                let _ = fs::remove_file(&s.lock);
                out.sessions += 1;
                out.bytes += bytes;
            }
        }
        let last = match newest {
            Some(micros) => UNIX_EPOCH + Duration::from_micros(micros),
            None => entry.metadata().and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH),
        };
        folders.push(CrateFolder { path, name: crate_name.to_string(), last });
    }
    folders
}

/// The crate folders of no further use: each that has not been written for
/// `dormant` while the same crate was compiled since, in another folder,
/// more than `dormant` after it. A crate nobody edits keeps all of its.
fn dormant_folders(folders: &[CrateFolder], dormant: Duration) -> Vec<&CrateFolder> {
    folders
        .iter()
        .filter(|f| {
            let newest = folders.iter().filter(|o| o.name == f.name).map(|o| o.last).max().unwrap_or(f.last);
            newest.duration_since(f.last).is_ok_and(|gap| gap > dormant)
        })
        .collect()
}

/// When something last built in a profile folder: the newest time among the
/// folder's own entries and those of the folders a build writes to. A build
/// that changes anything writes there; one that changes nothing leaves the
/// times alone, which is why the idle limits are counted in days.
pub(crate) fn profile_last_built(profile: &Path) -> SystemTime {
    let newest_in = |dir: &Path| -> Option<SystemTime> {
        let list = fs::read_dir(dir).ok()?;
        list.flatten().filter_map(|e| e.metadata().ok()?.modified().ok()).max()
    };
    let mut last = fs::metadata(profile).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH);
    for dir in [profile.to_path_buf(), profile.join("deps"), profile.join(".fingerprint"), profile.join("incremental"), profile.join("build")] {
        if let Some(t) = newest_in(&dir) {
            last = last.max(t);
        }
    }
    last
}

/// Remove the whole profile folders of a Cargo `target` that nothing has
/// built in for `idle`. A folder with a build running in it is left alone.
pub fn idle_profiles(target: &Path, idle: Duration) -> Freed {
    let mut out = Freed::default();
    let Some(before) = SystemTime::now().checked_sub(idle) else { return out };
    for profile in crate::landed::profiles(target) {
        if profile_last_built(&profile) >= before {
            continue;
        }
        // Cargo's locks say whether a build is running there; they are let go
        // before removing, since Windows cannot delete a folder with an open
        // file. The caller holds the build slot, so no build starts meanwhile.
        match crate::landed::hold_cargo(&profile) {
            None => {
                out.busy.push(profile.display().to_string());
                continue;
            }
            Some(held) => drop(held),
        }
        if let Some(bytes) = remove_tree(&profile) {
            out.profiles += 1;
            out.bytes += bytes;
        }
    }
    out
}

/// Trim a Cargo `target` folder that keeps incremental state from build to
/// build: older sessions always, replaced test programs, and with `dormant`
/// the crate folders nothing compiles any more and the whole profiles nothing
/// has built in for `PROFILE_IDLE`. Build folders with a build running in
/// them are left alone.
pub fn trim_target(target: &Path, dormant: Option<Duration>) -> Freed {
    let mut out = Freed::default();
    if dormant.is_some() {
        out.add(idle_profiles(target, PROFILE_IDLE));
    }
    for profile in crate::landed::profiles(target) {
        let Some(held) = crate::landed::hold_cargo(&profile) else {
            out.busy.push(profile.display().to_string());
            continue;
        };
        let folders = older_sessions(&profile.join("incremental"), &mut out);
        if let Some(dormant) = dormant {
            for f in dormant_folders(&folders, dormant) {
                if let Some(bytes) = remove_tree(&f.path) {
                    out.folders += 1;
                    out.bytes += bytes;
                }
            }
        }
        for (path, bytes) in crate::landed::superseded(&profile.join("deps")) {
            if fs::remove_file(&path).is_ok() {
                out.programs += 1;
                out.bytes += bytes;
            }
        }
        drop(held);
    }
    out
}

fn slot_target(repo: &Repo, index: usize) -> PathBuf {
    crate::warm::folder(repo, index).join("target")
}

/// Trim build slot `index`'s warm folder. The caller holds the slot.
pub fn trim_slot(repo: &Repo, index: usize) -> Freed {
    if crate::links::is_link(&repo.cfg.xt_dir) || crate::links::is_link(&repo.cfg.xt_dir.join("slots")) {
        return Freed::default();
    }
    trim_target(&slot_target(repo, index), Some(DORMANT))
}

/// The build slots that are free now, taken so that nothing builds in them
/// while they are trimmed, besides `holding`, which the caller has already.
fn take_free_slots(repo: &Repo, holding: Option<usize>, activity: &str) -> (Vec<(usize, Option<crate::slots::Slot>)>, Vec<usize>) {
    let mut taken = Vec::new();
    let mut busy = Vec::new();
    if crate::links::is_link(&repo.cfg.xt_dir) || crate::links::is_link(&repo.cfg.xt_dir.join("slots")) {
        return (taken, busy);
    }
    for index in 0..repo.build_slots() {
        if Some(index) == holding {
            taken.push((index, None));
            continue;
        }
        if !crate::warm::folder(repo, index).is_dir() {
            continue;
        }
        match crate::slots::try_index(repo, index, "xt", activity) {
            Ok(Some(slot)) => taken.push((index, Some(slot))),
            _ => busy.push(index),
        }
    }
    (taken, busy)
}

/// Trim every build slot's warm folder that nothing is building in. With
/// `all_state`, each loses all of its incremental state, and its next build
/// compiles each crate it edits in full once.
pub fn trim_slots(repo: &Repo, all_state: bool) -> Freed {
    let (taken, busy) = take_free_slots(repo, None, "trimming build data");
    let mut out = Freed::default();
    for (index, _slot) in &taken {
        if all_state {
            out.add(idle_profiles(&slot_target(repo, *index), DORMANT));
            for profile in crate::landed::profiles(&slot_target(repo, *index)) {
                let Some(_held) = crate::landed::hold_cargo(&profile) else {
                    out.busy.push(profile.display().to_string());
                    continue;
                };
                let incremental = profile.join("incremental");
                let count = fs::read_dir(&incremental).map(|l| l.count() as u64).unwrap_or(0);
                if let Some(bytes) = remove_tree(&incremental) {
                    out.folders += count;
                    out.bytes += bytes;
                }
            }
        }
        out.add(trim_slot(repo, *index));
    }
    out.busy.extend(busy.iter().map(|i| format!("build slot {i}")));
    out
}

/// Remove the kept compiles no folder can use any more, and older ones a
/// newer compile of the same output replaced.
pub fn trim_cache(repo: &Repo) -> Freed {
    let t = crate::rustcache::orphans(repo);
    Freed { compiles: t.unusable as u64, superseded: t.superseded as u64, bytes: t.bytes, ..Freed::default() }
}

fn stamp_file(repo: &Repo) -> PathBuf {
    repo.state.join("housekeep-last")
}

/// Whether tidying in passing is due, and if so, mark it done now.
fn due(repo: &Repo) -> bool {
    let file = stamp_file(repo);
    let recent = fs::metadata(&file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < EVERY);
    if recent {
        return false;
    }
    let _ = fs::write(&file, b"");
    true
}

/// Trim only the slot the caller just built in (still holding that slot).
pub fn after_slot(repo: &Repo, index: Option<usize>) -> Freed {
    match index {
        Some(index) => trim_slot(repo, index),
        None => Freed::default(),
    }
}

/// Global periodic housekeeping and low-disk room recovery, called *after* the
/// build slot is released so waiting builds are not blocked. Runs at most one
/// global pass at a time across processes.
pub fn after_build_global(repo: &Repo, already_trimmed: Option<usize>, published: bool) -> (Freed, Option<Room>) {
    let Ok(Some(_guard)) = crate::slots::try_named(repo, "housekeep") else {
        return (Freed::default(), None);
    };
    let mut out = Freed::default();
    let is_due = due(repo);
    let activity = if published { "trimming build data (--take succeeded)" } else { "trimming build data" };
    let low = crate::volume::space(repo).is_some_and(|s| s.needs_room());
    if is_due && crate::slots::waiting(repo).is_empty() {
        crate::warm::remove_idle(repo, repo.build_slots());
        crate::temporary::sweep(repo, None, None);
        crate::playtests::sweep(repo, None, true);
    }
    if is_due && !low {
        out.add(trim_cache(repo));
        // Trim other idle slots one at a time, only while nobody is waiting in
        // line for a build slot.
        if crate::slots::waiting(repo).is_empty() {
            for i in 0..repo.build_slots() {
                if Some(i) == already_trimmed || !crate::slots::waiting(repo).is_empty() {
                    continue;
                }
                if let Ok(Some(_slot)) = crate::slots::try_index(repo, i, "xt", activity) {
                    out.add(trim_slot(repo, i));
                }
            }
        }
    }
    let room = if low { make_room_for(repo, None, Need::Passing, activity) } else { None };
    (out, room)
}

/// Why room is made, which decides from what level and how soon again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Need {
    /// In passing, by a build or a plug: only below the level where they act
    /// (`volume::Space::act`), and not again soon after a pass that ended
    /// short, unless room has fallen further since.
    Passing,
    /// Anticipated growth in this and other occupied slots, with a margin.
    Budget(u64),
    /// Now: a check stopped on a full disk, or the owner asked
    /// (`xt gc`, `xt cache --trim`). From the warning level, whatever came before.
    Now,
}

/// What making room did.
#[derive(Serialize, Clone, Debug)]
pub struct Room {
    pub free_before: u64,
    pub free_after: u64,
    /// The level it aimed for (`u64::MAX` when the host disk was short: then
    /// everything idle for a day goes).
    pub wanted: u64,
    pub freed: Freed,
    /// The room the disk holding the volume's file had, when that disk was
    /// below its own warning level.
    #[serde(default)]
    pub host_free: Option<u64>,
    /// It stopped because removing more gave back little room: what is left
    /// shares its blocks with build folders that are kept.
    #[serde(default)]
    pub little_back: bool,
}

impl Room {
    pub fn describe(&self) -> String {
        let what = match self.freed.describe() {
            s if s.is_empty() => "nothing could be removed".to_string(),
            s => s,
        };
        if let Some(host_free) = self.host_free {
            return format!(
                "The disk holding the wires' volume file had only {} free, and that file never shrinks by itself; {what}. The volume now has {} free, which it fills before its file grows; `xt volume compact` gives the room back to that disk.",
                human(host_free),
                human(self.free_after)
            );
        }
        let stopped = match (self.little_back, self.free_after < self.wanted) {
            (true, _) => ", still short: removing more would give back little, because what is left shares its \
                 blocks with build folders that are kept. Builds and plugs will not try again for half an hour unless \
                 room falls further; removing wires (`xt gc --landed`, `xt du` shows what each owns) frees real room",
            (false, true) => ", still short",
            (false, false) => "",
        };
        format!(
            "The wires' volume had {} free before cleanup; {what}. It now has {} free{stopped}.",
            human(self.free_before),
            human(self.free_after),
        )
    }
}

fn free_now(repo: &Repo) -> u64 {
    crate::fsclone::volume_info(&repo.cfg.wires_root).map(|v| v.free).unwrap_or(u64::MAX)
}

/// Free room once the file system has caught up. ReFS gives back the room of
/// deleted files seconds later, so a reading taken at once says too little,
/// and acting on it removes more than needed. Waits at least half a second
/// and at most three, until two readings in a row agree.
fn settled_free(repo: &Repo) -> u64 {
    let mut last = free_now(repo);
    if last == u64::MAX {
        return last;
    }
    for step in 0..12 {
        std::thread::sleep(Duration::from_millis(250));
        let now = free_now(repo);
        if step >= 1 && now <= last {
            return now.max(last);
        }
        last = last.max(now);
    }
    last
}

/// A batch of removals is judged once it is this large by file size...
const BATCH: u64 = 2 << 30;
/// ...or this many items, whichever comes first.
const BATCH_ITEMS: usize = 64;
/// A batch that gave back less than one part in this many of its size by
/// file size freed mostly blocks that other files still hold.
const POOR: u64 = 4;
/// After a pass that ended short, builds and plugs leave room alone this
/// long, unless room falls by more than [`FALLEN`] since.
const BACK_OFF: Duration = Duration::from_secs(30 * 60);
const FALLEN: u64 = 2 << 30;

#[derive(Serialize, serde::Deserialize)]
struct LastPass {
    at_unix: u64,
    free_after: u64,
    short: bool,
}

fn last_pass_file(repo: &Repo) -> PathBuf {
    repo.state.join("room.json")
}

/// Whether a pass in passing should wait: the last one ended short a short
/// while ago, and room has not fallen much since.
fn backing_off(repo: &Repo, free: u64) -> bool {
    let Some(last) = fs::read(last_pass_file(repo)).ok().and_then(|b| serde_json::from_slice::<LastPass>(&b).ok()) else {
        return false;
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    last.short && now.saturating_sub(last.at_unix) < BACK_OFF.as_secs() && free.saturating_add(FALLEN) > last.free_after
}

/// Whether a batch that removed `removed` bytes by file size and gave back
/// `gained` freed mostly shared blocks.
pub fn poor_batch(removed: u64, gained: u64) -> bool {
    removed >= (256 << 20) && gained < removed / POOR
}

/// When the wires' volume is below its warning level, give back room that
/// builds took for speed, least recently used first, until it is above it
/// again: kept compiles no folder can use, whole build profiles nothing has
/// built in for a day, crate folders nothing compiles, then kept compiles and
/// the crate folders of slots nothing is building in, by when each was last
/// used. Nothing used in the last hour is removed.
///
/// When the disk holding the volume's file is short instead, room inside the
/// volume cannot be measured against it (the file does not shrink until
/// `xt volume compact`), so everything above that has not been used for a
/// day goes, keeping the file from growing further.
/// Removal goes in batches, and each batch is judged by the room it really
/// gave back: kept compiles are clones of build output, so while a build
/// folder holds the same output, removing them frees nothing but the cache.
/// A poor batch ends the kept compiles' turn, and a poor batch without them
/// ends the pass ([`Room::little_back`]).
///
/// `holding` is the slot the caller holds. `None` when there is room, or
/// (in passing) while backing off after a pass that ended short.
pub fn make_room(repo: &Repo, holding: Option<usize>, need: Need) -> Option<Room> {
    make_room_for(repo, holding, need, "trimming build data")
}

fn make_room_for(repo: &Repo, holding: Option<usize>, need: Need, activity: &str) -> Option<Room> {
    let space = crate::volume::space(repo)?;
    let go = match need {
        Need::Passing => space.needs_room() && !backing_off(repo, space.free),
        Need::Now => space.short(),
        Need::Budget(bytes) => (space.needs_room() || space.free < bytes) && !backing_off(repo, space.free),
    };
    if !go {
        return None;
    }
    let wanted = match space.host_low {
        true => u64::MAX,
        false => space.minimum.saturating_add(MARGIN).max(match need {
            Need::Budget(bytes) => bytes,
            _ => 0,
        }),
    };
    // What has been used within this long is kept.
    let keep = match space.low {
        true => RECENT,
        false => DORMANT,
    };
    let mut freed = trim_cache(repo);
    let (taken, busy) = take_free_slots(repo, holding, activity);
    freed.busy.extend(busy.iter().map(|i| format!("build slot {i}")));
    for (index, _) in &taken {
        freed.add(idle_profiles(&slot_target(repo, *index), DORMANT));
    }
    // Each slot's build folders, held against builds while they are trimmed.
    let mut held = Vec::new();
    let mut candidates: Vec<(SystemTime, PathBuf, bool)> = Vec::new();
    for (index, _) in &taken {
        for profile in crate::landed::profiles(&slot_target(repo, *index)) {
            let Some(locks) = crate::landed::hold_cargo(&profile) else {
                freed.busy.push(profile.display().to_string());
                continue;
            };
            held.push(locks);
            let mut f = Freed::default();
            let folders = older_sessions(&profile.join("incremental"), &mut f);
            for gone in dormant_folders(&folders, RECENT) {
                if let Some(bytes) = remove_tree(&gone.path) {
                    f.folders += 1;
                    f.bytes += bytes;
                }
            }
            for (gone, bytes) in crate::landed::superseded(&profile.join("deps")) {
                if fs::remove_file(&gone).is_ok() {
                    f.programs += 1;
                    f.bytes += bytes;
                }
            }
            freed.add(f);
            candidates.extend(folders.into_iter().filter(|f| f.path.exists()).map(|f| (f.last, f.path, false)));
        }
    }
    candidates.extend(crate::rustcache::kept(repo).into_iter().map(|k| (k.last, k.path, true)));
    candidates.sort_by_key(|(last, _, _)| *last);
    let recent = SystemTime::now() - keep;
    // Room at the start of the current batch, read once the removals above
    // have been given back.
    let mut mark = settled_free(repo);
    let (mut batch_bytes, mut batch_items, mut batch_compiles) = (0u64, 0usize, false);
    let (mut skip_compiles, mut little_back) = (false, false);
    if mark < wanted {
        for (last, path, compile) in candidates {
            if last > recent {
                break;
            }
            if compile && skip_compiles {
                continue;
            }
            let removed = match compile {
                true => crate::rustcache::remove(&path),
                false => remove_tree(&path),
            };
            let Some(bytes) = removed else { continue };
            freed.bytes += bytes;
            match compile {
                true => freed.compiles += 1,
                false => freed.folders += 1,
            }
            batch_bytes += bytes;
            batch_items += 1;
            batch_compiles |= compile;
            if batch_bytes < BATCH && batch_items < BATCH_ITEMS {
                continue;
            }
            let now = settled_free(repo);
            if now >= wanted {
                break;
            }
            if poor_batch(batch_bytes, now.saturating_sub(mark)) {
                match batch_compiles && !skip_compiles {
                    // Most likely the kept compiles, clones of what build
                    // folders hold: leave the rest of them alone.
                    true => skip_compiles = true,
                    false => {
                        little_back = true;
                        break;
                    }
                }
            }
            (mark, batch_bytes, batch_items, batch_compiles) = (now, 0, 0, false);
        }
    }
    drop(held);
    drop(taken);
    crate::rustcache::tidy_index(repo);
    let host_free = space.host_free.filter(|_| space.host_low);
    let free_after = settled_free(repo);
    let short = free_after < wanted;
    let pass = LastPass {
        at_unix: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        free_after,
        short,
    };
    if let Ok(body) = serde_json::to_vec(&pass) {
        let _ = crate::repo::atomic_write(last_pass_file(repo), body);
    }
    Some(Room { free_before: space.free, free_after, wanted, freed, host_free, little_back })
}

/// Whether a command's output says it stopped because the disk was full:
/// Windows' error 112, or `ENOSPC` elsewhere.
pub fn says_disk_full(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("os error 112")
        || lower.contains("not enough space on the disk")
        || lower.contains("no space left on device")
        || lower.contains("enospc")
        || lower.contains("os error 28)")
}

/// Whether a log file says so, from its last 256 KB (without reading a huge
/// log file completely into memory).
pub fn log_says_disk_full(log: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = fs::File::open(log) else { return false };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(256 * 1024);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut bytes = Vec::with_capacity((len - start) as usize);
    if f.read_to_end(&mut bytes).is_err() {
        return false;
    }
    says_disk_full(&String::from_utf8_lossy(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_time_is_read_as_rustc_writes_it() {
        // `hopgc5lvh5` was written on 2 December 2026.
        let micros = base36("hopgc5lvh5").unwrap();
        let when = UNIX_EPOCH + Duration::from_micros(micros);
        assert_eq!(crate::repo::ymd(when.duration_since(UNIX_EPOCH).unwrap().as_secs()), "2026-12-02");
        assert!(base36("not-base36!").is_none());
    }

    fn session_name(when: SystemTime, tail: &str) -> String {
        let mut n = when.duration_since(UNIX_EPOCH).unwrap().as_micros() as u64;
        let mut digits = Vec::new();
        while n > 0 {
            digits.push(std::char::from_digit((n % 36) as u32, 36).unwrap());
            n /= 36;
        }
        format!("s-{}-abc-{tail}", digits.iter().rev().collect::<String>())
    }

    #[test]
    fn only_sessions_and_folders_nothing_reads_are_trimmed() {
        let dir = std::env::temp_dir().join(format!("xt-housekeep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let incremental = dir.join("target").join("debug").join("incremental");
        fs::create_dir_all(dir.join("target").join("debug").join("deps")).unwrap();
        let now = SystemTime::now();
        let day = Duration::from_secs(86_400);
        let make = |folder: &str, when: SystemTime, tail: &str| {
            let name = session_name(when, tail);
            let path = incremental.join(folder).join(&name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("dep-graph.bin"), vec![0u8; 1000]).unwrap();
            let lock = name.rsplit_once('-').unwrap().0.to_string();
            fs::write(incremental.join(folder).join(format!("{lock}.lock")), b"").unwrap();
            name
        };
        // A crate compiled now in two shapes, each with the session it began from.
        let lib_old = make("app-aaa", now - Duration::from_secs(600), "h1");
        let lib_new = make("app-aaa", now - Duration::from_secs(60), "h2");
        let test_old = make("app-bbb", now - Duration::from_secs(900), "h3");
        let test_new = make("app-bbb", now - Duration::from_secs(120), "h4");
        // A shape of it last built three days ago: nothing compiles it now.
        make("app-ccc", now - 3 * day, "h5");
        // A crate nobody has edited for a week keeps its only folder.
        make("quiet-ddd", now - 7 * day, "h6");
        // A compile that is running now is left alone.
        let working = make("app-aaa", now, "working");

        let freed = trim_target(&dir.join("target"), Some(DORMANT));
        assert_eq!(freed.sessions, 2, "{freed:?}");
        assert_eq!(freed.folders, 1, "{freed:?}");
        let aaa = incremental.join("app-aaa");
        assert!(!aaa.join(&lib_old).exists() && aaa.join(&lib_new).exists() && aaa.join(&working).exists());
        assert!(!aaa.join(format!("{}.lock", lib_old.rsplit_once('-').unwrap().0)).exists());
        let bbb = incremental.join("app-bbb");
        assert!(!bbb.join(&test_old).exists() && bbb.join(&test_new).exists());
        assert!(!incremental.join("app-ccc").exists());
        assert!(incremental.join("quiet-ddd").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_linked_target_is_never_a_cleanup_candidate() {
        let dir = std::env::temp_dir().join(format!("xt-linked-target-{}-{}", std::process::id(), crate::repo::now_unix()));
        let other = dir.join("other");
        fs::create_dir_all(other.join("release/deps")).unwrap();
        fs::write(other.join("release/deps/keep"), "test").unwrap();
        let target = dir.join("target");
        crate::links::make(&target, &other).unwrap();
        let removed = idle_profiles(&target, Duration::ZERO);
        crate::links::remove(&target).unwrap();
        let preserved = other.join("release/deps/keep").exists();
        fs::remove_dir_all(&dir).unwrap();
        assert!(preserved && removed.profiles == 0);
    }

    #[test]
    fn whole_profiles_go_only_when_idle_and_not_building() {
        let dir = std::env::temp_dir().join(format!("xt-idle-profiles-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("target");
        for profile in ["debug", "release", "fast"] {
            fs::create_dir_all(target.join(profile).join("deps")).unwrap();
            fs::write(target.join(profile).join("deps").join("lib.rlib"), vec![0u8; 4096]).unwrap();
            fs::write(target.join(profile).join(".cargo-lock"), b"").unwrap();
        }
        // Built in just now: kept while the idle limit is an hour.
        let freed = idle_profiles(&target, RECENT);
        assert_eq!(freed.profiles, 0, "{freed:?}");
        assert!(target.join("debug").is_dir());
        // A build running in `fast` holds Cargo's lock there.
        let running = fs::OpenOptions::new().read(true).write(true).open(target.join("fast").join(".cargo-lock")).unwrap();
        running.lock().unwrap();
        let freed = idle_profiles(&target, Duration::ZERO);
        assert_eq!(freed.profiles, 2, "{freed:?}");
        assert!(freed.bytes >= 2 * 4096 && freed.busy.len() == 1, "{freed:?}");
        assert!(!target.join("debug").exists() && !target.join("release").exists() && target.join("fast").is_dir());
        drop(running);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_short_host_disk_is_told_apart_from_a_short_volume() {
        let room = Room { free_before: 70 << 30, free_after: 74 << 30, wanted: u64::MAX, freed: Freed::default(), little_back: false, host_free: Some(7 << 30) };
        let text = room.describe();
        assert!(text.contains("disk holding the wires' volume file") && text.contains("xt volume compact") && !text.contains("still short"), "{text}");
    }

    #[test]
    fn a_full_disk_is_told_from_a_failed_check() {
        assert!(says_disk_full(
            r"error: failed to write X:\repo\xt\gate\lane\target\fast\deps\rustcDsuDs3\lib.rmeta: There is not enough space on the disk. (os error 112)"
        ));
        assert!(says_disk_full("error: could not write output: No space left on device (os error 28)"));
        assert!(poor_batch(14 << 30, 0));
        // 14 GB by file size gave back 2.4 GB in one agent's report.
        assert!(poor_batch(14 << 30, (24 << 30) / 10));
        assert!(!poor_batch(2 << 30, 1 << 30));
        // Too little removed to judge.
        assert!(!poor_batch(100 << 20, 0));
        assert!(!says_disk_full("test result: FAILED. 3 passed; 1 failed"));
    }
}
