//! Space on the wires' volume, shared between build slots and plug checks.

use crate::repo::{atomic_write, human, Repo};
use crate::{fsclone, housekeep, slots, volume};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    mpsc, Arc,
};
use std::time::Duration;

// Poll the allocator only. A filesystem walk here would itself distort the build.
struct Peak {
    low: Arc<AtomicU64>,
    stop: mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Peak {
    fn start(root: &Path, before: u64) -> Self {
        let low = Arc::new(AtomicU64::new(before));
        let sample = low.clone();
        let path = root.to_owned();
        let (stop, rx) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("xt-space".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(Duration::from_secs(1)) {
                    if let Ok(v) = fsclone::volume_info(&path) {
                        sample.fetch_min(v.free, Ordering::Relaxed);
                    }
                }
            })
            .ok();
        Self { low, stop, worker }
    }

    fn finish(&self, before: u64, after: u64) -> u64 {
        before.saturating_sub(after.min(self.low.swap(after, Ordering::Relaxed)))
    }
}

impl Drop for Peak {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn family(command: &str) -> Option<String> {
    let mut args = command.split_whitespace();
    let program = Path::new(args.next()?).file_stem()?.to_str()?;
    if !program.eq_ignore_ascii_case("cargo") {
        return None;
    }
    let verb = args.find(|a| !a.starts_with(['+', '-']))?;
    if !matches!(
        verb,
        "check" | "build" | "test" | "clippy" | "run" | "bench" | "rustc" | "doc"
    ) {
        return None;
    }
    let mut profile = "dev";
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if arg == "--release" || arg == "-r" {
            profile = "release";
        }
        if arg == "--profile" {
            profile = args.next()?;
        }
        if let Some(name) = arg.strip_prefix("--profile=") {
            profile = name;
        }
    }
    Some(slots::key_of(&format!("family/{verb}/{profile}")))
}

const GB: u64 = 1 << 30;
const MARGIN: u64 = GB / 4;

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
    samples: Vec<(String, u64)>,
    active: Vec<Claim>,
    #[serde(default)]
    checks: Vec<CheckSample>,
}

// A gate keeps its output, while dry runs and trunk checks use separate
// targets. None of these should inherit the cost of preparing a standalone
// disposable clone, even if the Cargo command happens to be identical.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Suite {
    Gate,
    Preview,
    Trunk,
}

#[derive(Serialize, Deserialize)]
struct CheckSample {
    suite: Suite,
    key: String,
    family: Option<String>,
    peak: u64,
    retained: u64,
}

#[derive(Serialize, Deserialize)]
struct Claim {
    slot: usize,
    bytes: u64,
    overlapped: bool,
}

impl Ledger {
    fn read(repo: &Repo) -> Self {
        fs::read(repo.state.join("growth.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save(&self, repo: &Repo) -> Result<()> {
        atomic_write(repo.state.join("growth.json"), serde_json::to_vec(self)?)
    }

    fn record(&mut self, key: &str, bytes: u64) {
        self.samples.push((key.to_owned(), bytes));
        if self.samples.len() > 1000 {
            self.samples.drain(..self.samples.len() - 1000);
        }
    }

    // A sequence of checks shares one target. Retained growth accumulates.
    // Space released between checks can cover the next transient peak.
    fn suite_request(&self, suite: Suite, commands: &[&str], cold: bool) -> u64 {
        let mut retained = 0u64;
        let mut required = 0u64;
        let mut unknown = std::collections::HashSet::new();
        for command in commands {
            let key = slots::key_of(command);
            let recent = |sample: &&CheckSample| sample.suite == suite;
            let exact = self.checks.iter().rev().filter(recent).filter(|s| s.key == key).take(5);
            let (peak, kept) = if let Some(peak) = exact.clone().map(|s| s.peak).max() {
                (peak, exact.map(|s| s.retained).max().unwrap_or(0))
            } else if self.samples.iter().any(|(k, _)| k == &key) {
                // Pre-upgrade exact measurements have no retained-byte field.
                // Never import the old cross-package family maximum here.
                let old = self.estimate(&[&key], false);
                (old, old)
            } else if let Some(group) = family(command) {
                // Reserve a floor per new check and the family premium once.
                let peak = if unknown.insert(group.clone()) {
                    self.checks
                        .iter()
                        .rev()
                        .filter(recent)
                        .filter(|s| s.family.as_ref() == Some(&group))
                        .take(5)
                        .map(|s| s.peak)
                        .max()
                        .unwrap_or(0)
                        .max(GB)
                } else {
                    GB
                };
                (peak, peak)
            } else {
                (0, 0)
            };
            required = required.max(retained.saturating_add(peak));
            retained = retained.saturating_add(kept.min(peak));
        }
        required.max(if cold {
            2 * GB
        } else if commands.iter().any(|c| family(c).is_some()) {
            GB
        } else {
            0
        })
    }

    fn request(&self, commands: &[&str], cold: bool) -> u64 {
        let mut total = 0u64;
        for cmd in commands {
            let legacy = slots::key_of(cmd);
            let scoped = format!("build/{legacy}");
            let key = if self.samples.iter().any(|(k, _)| k == &scoped) {
                scoped
            } else {
                legacy
            };
            let mut peak = self.estimate(&[&key], false);
            if let Some(group) = family(cmd) {
                if !self.samples.iter().any(|(k, _)| k == &key) {
                    peak = self.estimate(&[&group], false);
                }
                peak = peak.max(GB);
            }
            total = total.saturating_add(peak);
        }
        total.max(if cold { 2 * GB } else { 0 })
    }

    fn estimate(&self, keys: &[&str], cold: bool) -> u64 {
        let mut total = 0u64;
        for &key in keys {
            let peak = self
                .samples
                .iter()
                .rev()
                .filter(|(k, _)| k == key)
                .take(5)
                .map(|(_, bytes)| *bytes)
                .max()
                .unwrap_or(0);
            total = total.saturating_add(peak);
        }
        total.max(if cold { 2 * GB } else { 0 })
    }
}

fn short(free: u64, own: u64, other: u64) -> bool {
    free < own.saturating_add(other).saturating_add(MARGIN)
}

/// Each live claim has an OS lock. A killed process cannot leave a
/// reservation behind. Free-space deltas from overlapping work are noisy,
/// so only uncontended runs teach the next estimate.
pub struct Budget<'a> {
    repo: &'a Repo,
    slot: usize,
    _live: slots::Named,
    before: u64,
    peak: Peak,
    suite: Option<Suite>,
    samples: Vec<(String, Option<String>, u64, u64, bool)>,
}

fn free(repo: &Repo) -> Option<u64> {
    fsclone::volume_info(&repo.cfg.wires_root).ok().map(|v| v.free)
}

impl<'a> Budget<'a> {
    pub fn start(repo: &'a Repo, slot: usize, at: &Path, commands: &[&str], cold: bool) -> Result<Option<Self>> {
        Self::reserve(repo, slot, at, commands, cold, None)
    }

    pub fn checks(repo: &'a Repo, slot: usize, at: &Path, commands: &[&str], suite: Suite) -> Result<Option<Self>> {
        Self::reserve(repo, slot, at, commands, !at.join("target").is_dir(), Some(suite))
    }

    fn reserve(
        repo: &'a Repo,
        slot: usize,
        at: &Path,
        commands: &[&str],
        cold: bool,
        suite: Option<Suite>,
    ) -> Result<Option<Self>> {
        crate::temporary::sweep(repo, None, None);
        let Some(space) = volume::space(repo) else {
            if repo.cfg.storage_limit_gb > 0 {
                anyhow::bail!("cannot measure storage limit. Check xt doctor")
            }
            return Ok(None);
        };
        if repo.cfg.storage_limit_gb == 0
            && !fsclone::volume_info(at).is_ok_and(|v| crate::procs::fold(&v.root) == crate::procs::fold(&space.root))
        {
            return Ok(None);
        }
        let _turn = slots::acquire_quiet(repo, ".space-budget")?;
        let mut book = Ledger::read(repo);
        let lock = |i| format!("space-claim-{i}");
        book.active
            .retain(|c| !matches!(slots::try_named(repo, &lock(c.slot)), Ok(Some(_))));
        let Some(live) = slots::try_named(repo, &lock(slot))? else {
            return Ok(None);
        };
        let own = match suite {
            Some(kind) => book.suite_request(kind, commands, cold),
            None => book.request(commands, cold),
        };
        let other = book.active.iter().fold(0u64, |n, c| n.saturating_add(c.bytes));
        let wanted = own.saturating_add(other).saturating_add(MARGIN);
        let available = free(repo).unwrap_or(space.free);
        if short(available, own, other) || space.needs_room() {
            if let Some(room) = housekeep::make_room(repo, None, housekeep::Need::Budget(wanted)) {
                eprintln!("crosstalk: {}", room.describe());
            }
        }
        if repo.cfg.storage_limit_gb > 0 {
            let current = volume::space(repo).unwrap_or_else(|| space.clone());
            if let Err(e) = crate::storage::enforce(repo, &current, wanted) {
                return Err(e.context(format!(
                    "disk reservation for {} command(s): {} estimated growth, {} other active work, {} margin",
                    commands.len(),
                    human(own),
                    human(other),
                    human(MARGIN)
                )));
            }
        }
        // Room inside the volume is no use when its file cannot grow.
        if let Some(why) = volume::space(repo).and_then(|s| s.host_refusal(wanted)) {
            anyhow::bail!("{why} No command was started.");
        }
        let before = free(repo).unwrap_or(available);
        if short(before, own, other) || (cold && !book.active.is_empty()) || before < space.act {
            eprintln!(
                "crosstalk: disk budget on {}: {} free, {} estimated growth{} plus {} for other active work. {}",
                space.root.display(),
                human(before),
                human(own),
                if cold { " (cold build folder)" } else { "" },
                human(other),
                if short(before, own, other) {
                    "Risk of running out of space. Use `xt du` and `xt wire trim` in a finished wire."
                } else {
                    "Estimates exclude untracked system activity."
                }
            );
        }
        if short(before, own, other) && own > 0 && other > 0 {
            anyhow::bail!("insufficient disk budget for concurrent builds after cleanup. Wait for active work to finish or free space, then retry. No command started in this slot.");
        }
        for c in &mut book.active {
            c.overlapped = true;
        }
        book.active.push(Claim {
            slot,
            bytes: own,
            overlapped: !book.active.is_empty(),
        });
        book.save(repo)?;
        Ok(Some(Self {
            repo,
            slot,
            suite,
            _live: live,
            before,
            peak: Peak::start(&space.root, before),
            samples: Vec::new(),
        }))
    }

    pub fn finished(&mut self, command: &str, passed: bool) {
        if let Some(after) = free(self.repo) {
            let bytes = self.peak.finish(self.before, after);
            let retained = self.before.saturating_sub(after);
            self.samples
                .push((slots::key_of(command), family(command), bytes, retained, passed));
            self.before = after;
        }
    }
}

impl Drop for Budget<'_> {
    fn drop(&mut self) {
        let Ok(_turn) = slots::acquire_quiet(self.repo, ".space-budget") else {
            return;
        };
        let mut book = Ledger::read(self.repo);
        let isolated = book.active.iter().any(|c| c.slot == self.slot && !c.overlapped);
        for (key, family, bytes, retained, passed) in &self.samples {
            if isolated {
                if let Some(suite) = self.suite {
                    book.checks.push(CheckSample {
                        suite,
                        key: key.clone(),
                        family: family.clone(),
                        peak: *bytes,
                        retained: *retained,
                    });
                } else {
                    book.record(&format!("build/{key}"), *bytes);
                    if let Some(k) = family {
                        book.record(k, *bytes);
                    }
                }
            }
            crate::metrics::emit(
                self.repo,
                "space_peak",
                serde_json::json!({
                    "key": key, "bytes": bytes, "retained": retained, "suite": self.suite,
                    "passed": passed, "overlap": !isolated
                }),
            );
        }
        if book.checks.len() > 1000 {
            book.checks.drain(..book.checks.len() - 1000);
        }
        book.active.retain(|c| c.slot != self.slot);
        let _ = book.save(self.repo);
    }
}

// Cheap queue hint. The locked admission check still includes external scratch.
// Never block the first worker here: it can reclaim space or report a refusal.
pub fn crowded(repo: &Repo, command: &str, running: usize) -> bool {
    if running == 0 {
        return false;
    }
    let Some(space) = volume::space(repo) else {
        return false;
    };
    let cap = crate::storage::limit(repo.cfg.storage_limit_gb);
    let headroom = if space.dedicated() && cap > 0 {
        cap.saturating_sub(space.total.saturating_sub(space.free))
            .min(space.free)
    } else {
        space.free.saturating_sub(space.act)
    };
    let book = Ledger::read(repo);
    let active = book.active.iter().fold(0u64, |n, c| n.saturating_add(c.bytes));
    // Include newly dispatched jobs which have not yet registered a claim.
    let demand = active.max((running as u64).saturating_mul(2 * GB));
    short(headroom, book.request(&[command], true).saturating_add(2 * GB), demand)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peaks_survive_cleanup_and_transfer_only_within_a_profile() {
        let peak = Peak::start(Path::new("."), 10 * GB);
        peak.low.store(6 * GB, Ordering::Relaxed);
        assert_eq!(peak.finish(10 * GB, 9 * GB), 4 * GB);
        assert_eq!(peak.finish(9 * GB, 9 * GB), 0);
        let mut book = Ledger::default();
        let key = family("cargo check --profile fast -p a").unwrap();
        for bytes in [4 * GB, 0, 0] {
            book.record(&key, bytes);
        }
        assert_eq!(book.request(&["cargo check -p b --profile=fast"], false), 4 * GB);
        assert_eq!(book.request(&["cargo check --release"], false), GB);
        assert_eq!(book.request(&["git status"], false), 0);
    }

    #[test]
    fn large_disposable_builds_do_not_multiply_across_gate_checks() {
        let mut book: Ledger = serde_json::from_str(r#"{"active":[],"samples":[]}"#).unwrap();
        let commands = [
            "cargo test --profile fast -p a",
            "cargo test --profile fast -p b",
            "cargo test --profile fast -p c",
        ];
        book.record(&family(commands[0]).unwrap(), 14 * GB);
        book.record(&slots::key_of(commands[0]), GB);
        assert_eq!(book.suite_request(Suite::Gate, &commands, false), 3 * GB);
        assert_eq!(book.request(&commands[..1], false), GB);
        assert_eq!(book.request(&commands[1..2], false), 14 * GB);
        book.record(&format!("build/{}", slots::key_of(commands[0])), 18 * GB);
        assert_eq!(book.request(&commands[..1], false), 18 * GB);
        assert_eq!(book.suite_request(Suite::Gate, &commands, false), 3 * GB);
        book.checks.push(CheckSample {
            suite: Suite::Gate,
            key: slots::key_of(commands[0]),
            family: family(commands[0]),
            peak: 6 * GB,
            retained: 2 * GB,
        });
        // First peak leaves 2 GiB. Only one unseen sibling inherits the 6 GiB estimate.
        assert_eq!(book.suite_request(Suite::Gate, &commands, false), 9 * GB);
        assert_eq!(book.suite_request(Suite::Trunk, &commands, false), 3 * GB);
        assert_eq!(book.suite_request(Suite::Preview, &commands, false), 3 * GB);
        book.checks.push(CheckSample {
            suite: Suite::Gate,
            key: slots::key_of(commands[1]),
            family: family(commands[1]),
            peak: 5 * GB,
            retained: 3 * GB,
        });
        assert_eq!(book.suite_request(Suite::Gate, &commands[..2], false), 7 * GB);
    }

    #[test]
    fn overlapping_commands_do_not_learn_each_others_growth_or_keep_dead_claims() {
        let root = std::env::temp_dir().join(format!("xt-budget-{}-{}", std::process::id(), crate::repo::now_unix()));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
        let mut repo = Repo::discover(&root).unwrap();
        repo.cfg.min_free_gb = Some(0);
        let mut book = Ledger::default();
        book.active.push(Claim {
            slot: 7,
            bytes: u64::MAX,
            overlapped: false,
        });
        book.save(&repo).unwrap();
        let start = |slot| Budget::start(&repo, slot, &root, &["build"], false).unwrap().unwrap();
        let mut one = start(0);
        let mut two = start(1);
        assert_eq!(Ledger::read(&repo).active.len(), 2);
        one.finished("build", true);
        drop(one);
        two.finished("build", true);
        drop(two);
        let book = Ledger::read(&repo);
        assert!(book.samples.is_empty() && book.active.is_empty());
        start(0).finished("build", false);
        assert_eq!(Ledger::read(&repo).samples.len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_cold_build_and_two_checks_must_fit_together() {
        let mut book = Ledger::default();
        book.record("compile", 3 * GB);
        book.record("test", GB);
        let gate = book.estimate(&["compile", "test"], false);
        let cold = book.estimate(&["cargo"], true);
        assert_eq!(gate, 4 * GB);
        assert_eq!(cold, 2 * GB);
        assert!(!short(5 * GB, gate, 0));
        assert!(short(5 * GB, gate, cold));
        assert!(!short(7 * GB, gate, cold));
    }
}
