//! Space on the wires' volume, shared between build slots and plug checks.

use crate::repo::{atomic_write, human, Repo};
use crate::{fsclone, housekeep, slots, volume};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

const GB: u64 = 1 << 30;
const MARGIN: u64 = GB / 4;

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
    samples: Vec<(String, u64)>,
    active: Vec<Claim>,
}

#[derive(Serialize, Deserialize)]
struct Claim {
    slot: usize,
    bytes: u64,
    overlapped: bool,
}

impl Ledger {
    fn read(repo: &Repo) -> Self {
        fs::read(repo.state.join("growth.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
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

    fn estimate(&self, keys: &[&str], cold: bool) -> u64 {
        let mut total = 0u64;
        for &key in keys {
            let mut samples: Vec<_> = self.samples.iter().rev().filter(|(k, _)| k == key).take(5).map(|(_, bytes)| *bytes).collect();
            samples.sort_unstable();
            if let Some(bytes) = samples.get(samples.len() / 2) {
                total = total.saturating_add(*bytes);
            }
        }
        total.max(if cold { 2 * GB } else { 0 })
    }
}

fn short(free: u64, own: u64, other: u64) -> bool {
    free < own.saturating_add(other).saturating_add(MARGIN)
}

/// Each live claim has an OS lock. A killed process cannot leave a
/// reservation behind. Free-space deltas from overlapping work are noisy,
/// so only uncontended, successful runs teach the next estimate.
pub struct Budget<'a> {
    repo: &'a Repo,
    slot: usize,
    _live: slots::Named,
    before: u64,
    samples: Vec<(String, u64)>,
}

fn free(repo: &Repo) -> Option<u64> {
    fsclone::volume_info(&repo.cfg.wires_root).ok().map(|v| v.free)
}

impl<'a> Budget<'a> {
    pub fn start(repo: &'a Repo, slot: usize, at: &Path, commands: &[&str], cold: bool) -> Result<Option<Self>> {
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
        book.active.retain(|c| !matches!(slots::try_named(repo, &lock(c.slot)), Ok(Some(_))));
        let Some(live) = slots::try_named(repo, &lock(slot))? else { return Ok(None) };
        let keys: Vec<_> = commands.iter().map(|c| slots::key_of(c)).collect();
        let own = book.estimate(&keys.iter().map(String::as_str).collect::<Vec<_>>(), cold);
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
            crate::storage::enforce(repo, &current, wanted)?;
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
        book.active.push(Claim { slot, bytes: own, overlapped: !book.active.is_empty() });
        book.save(repo)?;
        Ok(Some(Self { repo, slot, _live: live, before, samples: Vec::new() }))
    }

    pub fn finished(&mut self, command: &str, passed: bool) {
        if let Some(after) = free(self.repo) {
            if passed {
                self.samples.push((slots::key_of(command), self.before.saturating_sub(after)));
            }
            self.before = after;
        }
    }
}

impl Drop for Budget<'_> {
    fn drop(&mut self) {
        let Ok(_turn) = slots::acquire_quiet(self.repo, ".space-budget") else { return };
        let mut book = Ledger::read(self.repo);
        if book.active.iter().any(|c| c.slot == self.slot && !c.overlapped) {
            for (key, bytes) in &self.samples {
                book.record(key, *bytes);
            }
        }
        book.active.retain(|c| c.slot != self.slot);
        let _ = book.save(self.repo);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_commands_do_not_learn_each_others_growth_or_keep_dead_claims() {
        let root = std::env::temp_dir().join(format!("xt-budget-{}-{}", std::process::id(), crate::repo::now_unix()));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
        let mut repo = Repo::discover(&root).unwrap();
        repo.cfg.min_free_gb = Some(0);
        let mut book = Ledger::default();
        book.active.push(Claim { slot: 7, bytes: u64::MAX, overlapped: false });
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
        start(0).finished("build", true);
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
