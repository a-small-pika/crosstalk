//! Cooperative volume maintenance. Tickets convey intent only. An elevated
//! command never takes a path, size, or executable from the queue.
use crate::repo::{now_unix, Repo};
use anyhow::{bail, Context, Result};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SCHEDULED: &str = "scheduled.compact";
const HOUR: u64 = 3600;
const WINDOW: u64 = 600;

struct Lease {
    file: Option<File>,
    path: PathBuf,
}
impl Lease {
    fn new(dir: &Path, name: &str) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join(name);
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock()?;
        Ok(Self {
            file: Some(file),
            path,
        })
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
    }
}

/// A session hook can run before Task Scheduler launches the owner worker.
/// During startup, wait on the host drive before touching the wires' drive.
/// Once the worker owns its ticket, it holds it through verified remount.
#[cfg(any(windows, test))]
fn needs_boot_check(uptime: Duration, stamp_age: Option<Duration>) -> bool {
    uptime < Duration::from_secs(WINDOW) && stamp_age.is_none_or(|age| age > uptime)
}

#[cfg(windows)]
pub fn await_boot(state: &Path) -> Result<()> {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    // SAFETY: the monotonic time since boot takes no pointers or handles.
    let uptime = || Duration::from_millis(unsafe { GetTickCount64() });
    if uptime() >= Duration::from_secs(WINDOW) {
        return Ok(());
    }
    let queue = state.join("maintenance-queue");
    let Ok(profile) = fs::read_to_string(queue.join("boot.profile")) else {
        return Ok(());
    };
    let profile = profile.trim();
    if profile.is_empty()
        || profile.len() > 48
        || !profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Ok(());
    }
    let programs = std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .context("cannot locate the volume maintenance profile")?;
    let stamp = PathBuf::from(programs)
        .join(format!("Crosstalk {profile} Maintenance"))
        .join("boot.utc");
    let mut waiter = None;
    loop {
        let age = fs::metadata(&stamp)
            .and_then(|s| s.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        if !needs_boot_check(uptime(), age) {
            break;
        }
        if waiter.is_none() {
            eprintln!("crosstalk: waiting for Windows startup volume maintenance before opening the repository");
            waiter = Some(wait_lease(state)?);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}

fn wait_lease(state: &Path) -> Result<Lease> {
    let name = format!("{}.wait", std::process::id());
    Lease::new(&state.join("maintenance-waiters"), &name)
}

pub struct Ticket(Lease);
impl Ticket {
    pub fn take(repo: &Repo, action: &str) -> Result<Self> {
        let dir = repo.state.join("maintenance-queue");
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let name = format!("{time:020}-{}.{action}", std::process::id());
        let ticket = Self(Lease::new(&dir, &name)?);
        eprintln!("crosstalk: queued volume {action}. Leave this owner command running. Ctrl+C cancels while waiting.");
        Ok(ticket)
    }

    pub fn first(&self) -> Result<bool> {
        let path = &self.0.path;
        let head = front(path.parent().unwrap())?.context("maintenance ticket disappeared")?;
        Ok(head == *path)
    }
}

// A live lock, not a file or PID, is authoritative. Crashes release it.
fn front(dir: &Path) -> Result<Option<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut oldest = None;
    for item in entries {
        let item = item?;
        let path = item.path();
        let name = item.file_name();
        let name = name.to_string_lossy();
        if name != SCHEDULED {
            let Some((stem, "grow" | "compact")) = name.rsplit_once('.') else {
                continue;
            };
            let Some((time, pid)) = stem.split_once('-') else {
                continue;
            };
            if time.len() != 20 || time.parse::<u64>().is_err() || pid.parse::<u32>().is_err() {
                continue;
            }
        }
        if !item.file_type()?.is_file() || !crate::temporary::plain(&path) {
            continue;
        }
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        match file.try_lock_shared() {
            Ok(()) => continue,
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            Err(std::fs::TryLockError::WouldBlock) => {}
        }
        if name == SCHEDULED {
            return Ok(Some(path));
        }
        if oldest.as_ref().is_none_or(|other| &path < other) {
            oldest = Some(path);
        }
    }
    Ok(oldest)
}

fn active(path: &Path, now: u64) -> bool {
    // The scheduled worker enforces its own hourly budget and keeps the
    // lock through verified remount. Foreground waits also have a duty cycle.
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if name == SCHEDULED {
        return true;
    }
    let Some(start) = name.split('-').next().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    now.saturating_sub(start / 1_000_000_000) % HOUR < WINDOW
}

fn pending(repo: &Repo) -> Option<PathBuf> {
    repo.cfg.volume_file.as_ref()?;
    front(&repo.state.join("maintenance-queue")).ok().flatten()
}

pub fn notice(repo: &Repo) -> Option<String> {
    let path = pending(repo)?;
    let action = if path.extension()?.to_str()? == "grow" {
        "growth"
    } else {
        "compaction"
    };
    let phase = if active(&path, now_unix()) {
        "New work waits."
    } else {
        "Waiting for the next window."
    };
    Some(format!(
        "Volume {action} queued. {phase} Finish active work, save edits, then leave the volume \
         (including terminals and file viewers). Use xt status from {}. Resume when this notice clears.",
        repo.main.display()
    ))
}

/// Called before taking a build slot, landing ticket or creation lock. Never
/// make an already-running build wait for maintenance that is waiting for it.
pub fn admit(repo: &Repo) -> Result<()> {
    if std::env::var_os("XT_BUILD_RUN").is_some() {
        return Ok(());
    }
    let mut waiter = None;
    let started = Instant::now();
    while let Some(path) = pending(repo) {
        if !active(&path, now_unix()) {
            break;
        }
        if waiter.is_none() {
            if let Some(note) = notice(repo) {
                eprintln!("crosstalk: {note}");
            }
            waiter = Some(wait_lease(&repo.state)?);
        }
        if started.elapsed() >= Duration::from_secs(WINDOW) {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    if waiter.is_some() && !repo.cfg.xt_dir.is_dir() {
        bail!("volume still unavailable. Retry after its verified remount")
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_waits_for_current_boot_only_and_recovers_from_missing_worker() {
        let up = Duration::from_secs(45);
        assert!(needs_boot_check(up, None));
        assert!(needs_boot_check(up, Some(Duration::from_secs(3600))));
        assert!(!needs_boot_check(up, Some(Duration::from_secs(2))));
        assert!(!needs_boot_check(Duration::from_secs(600), None));
    }

    #[test]
    fn maintenance_uses_live_tickets_in_order_and_expires_holds() {
        let dir =
            std::env::temp_dir().join(format!("xt-admin-{}-{}", std::process::id(), now_unix()));
        fs::create_dir(&dir).unwrap();
        let old = "00000001000000000000-13.compact";
        fs::write(dir.join(old), b"").unwrap();
        assert!(front(&dir).unwrap().is_none());
        let a = Ticket(Lease::new(&dir, "00000002000000000000-14.grow").unwrap());
        let b = Ticket(Lease::new(&dir, "00000003000000000000-15.compact").unwrap());
        assert!(a.first().unwrap() && !b.first().unwrap());
        assert!(active(&a.0.path, 2599));
        assert!(!active(&a.0.path, 2600));
        assert!(active(&a.0.path, 5600));
        let task = Lease::new(&dir, SCHEDULED).unwrap();
        assert!(!a.first().unwrap());
        drop(task);
        drop(a);
        assert!(b.first().unwrap());
        drop(b);
        fs::remove_file(dir.join(old)).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
