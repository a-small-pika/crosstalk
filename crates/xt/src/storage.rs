//! Storage accounting and conservative maintenance of regenerable build files.
use crate::{
    fsclone, git, landed, links,
    repo::{human, Repo},
    slots, warm,
};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Serialize, Default)]
pub struct Plan {
    pub dry_run: bool,
    pub estimated_bytes: u64,
    pub removed_files: u64,
    pub items: Vec<Item>,
    pub skipped: Vec<String>,
    pub notes: Vec<String>,
    pub volume: Option<crate::volume::Space>,
    pub recovered_bytes: Option<u64>,
}
#[derive(Serialize)]
pub struct Item {
    pub action: String,
    pub path: PathBuf,
    pub files: u64,
    pub logical_bytes: u64,
    pub owned_bytes: u64,
}

impl Plan {
    fn item(&mut self, action: &str, path: PathBuf, f: &fsclone::Footprint) {
        self.estimated_bytes += f.owned;
        self.items.push(Item {
            action: action.into(),
            path,
            files: f.files,
            logical_bytes: f.logical,
            owned_bytes: f.owned,
        });
    }
    pub fn print(&self, json: bool) -> Result<()> {
        if json {
            println!("{}", serde_json::to_string_pretty(self)?);
            return Ok(());
        }
        if self.dry_run {
            println!("Dry run. Nothing removed. Estimates count unique file blocks where available.")
        }
        for i in &self.items {
            println!(
                "  {}  {} unique ({} in {} files)  {}",
                i.action,
                human(i.owned_bytes),
                human(i.logical_bytes),
                i.files,
                i.path.display()
            );
        }
        for s in &self.skipped {
            println!("  Skipped {s}");
        }
        for n in &self.notes {
            println!("  {n}");
        }
        println!("Estimated reclaimable: {}. Removed {} file(s).", human(self.estimated_bytes), self.removed_files);
        if let Some(v) = &self.volume {
            println!("{} has {} free of {}.", v.root.display(), human(v.free), human(v.total));
            if let (Some(file), Some(host)) = (v.file_bytes, v.host_free) {
                println!("Host free {}. VHDX {} on host, {} in use inside. Cleanup frees space inside. Only compact with every user idle.",human(host),human(file),human(v.total.saturating_sub(v.free)));
            }
        }
        if let Some(n) = self.recovered_bytes {
            println!("Observed volume free-space increase {} (includes concurrent work).", human(n))
        }
        Ok(())
    }
}

// No recursion through links, no tracked target files, no arbitrary files
// left by wrappers. Keep final binaries and all project data.
fn dependency(p: &Path) -> bool {
    let Some(name) = p.file_stem().and_then(|s| s.to_str()) else { return false };
    let Some((_, hash)) = name.rsplit_once('-') else { return false };
    hash.len() == 16
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && matches!(p.extension().and_then(|s| s.to_str()), Some("rlib" | "rmeta" | "pdb" | "d" | "o" | "obj"))
}

fn incremental(p: &Path) -> bool {
    let Some(parent) = p.parent().and_then(|d| d.file_name()).and_then(|s| s.to_str()) else { return false };
    parent.starts_with("s-")
        && (matches!(
            p.file_name().and_then(|s| s.to_str()),
            Some("dep-graph.bin" | "query-cache.bin" | "work-products.bin" | "thin-lto-past-keys.bin")
        ) || matches!(p.extension().and_then(|s| s.to_str()), Some("o" | "obj" | "pre-lto" | "bc")))
}

struct Batch {
    path: PathBuf,
    files: Vec<(PathBuf, u64, SystemTime)>,
    footprint: fsclone::Footprint,
    last: SystemTime,
    sizes: Vec<u64>,
    _guard: Vec<fs::File>,
}

fn batches(root: &Path, plan: &mut Plan) -> Vec<Batch> {
    let mut out = Vec::new();
    let target = root.join("target");
    if !target.is_dir() || links::is_link(&target) {
        return out;
    }
    if !git::git(root, ["ls-files", "--", "target"]).is_ok_and(|s| s.is_empty()) {
        plan.skipped.push(format!("{} has tracked or unreadable inputs", target.display()));
        return out;
    }
    for profile in landed::profiles(&target) {
        if !profile.join(".fingerprint").is_dir() || links::is_link(&profile.join(".fingerprint")) {
            continue;
        }
        let Some(guard) = landed::hold_cargo(&profile) else {
            plan.skipped.push(format!("{} Cargo busy", profile.display()));
            continue;
        };
        let mut files = Vec::new();
        for name in ["deps", "incremental"] {
            let dir = profile.join(name);
            if !dir.is_dir() || links::is_link(&dir) {
                continue;
            }
            for entry in walkdir::WalkDir::new(&dir)
                .follow_root_links(false)
                .max_depth(if name == "deps" { 1 } else { 3 })
                .into_iter()
                .filter_entry(|e| !links::is_link(e.path()))
                .flatten()
            {
                let path = entry.path();
                if !entry.file_type().is_file() || !(if name == "deps" { dependency(path) } else { incremental(path) })
                {
                    continue;
                }
                let Ok(m) = entry.metadata() else { continue };
                if let Ok(time) = m.modified() {
                    files.push((path.to_path_buf(), m.len(), time));
                }
            }
        }
        let Some(last) = files.iter().map(|f| f.2).max() else { continue };
        let mut sizes = Vec::new();
        let footprint =
            fsclone::selected(&profile, files.iter().map(|(p, len, _)| (p.clone(), *len)).collect(), Some(&mut sizes));
        out.push(Batch { path: profile, files, footprint, last, sizes, _guard: guard });
    }
    out
}

fn trim(root: &Path, limit: u64, plan: &mut Plan) {
    trim_groups(root, batches(root, plan), limit, plan);
}

fn reclaim_for_limit(root: &Path, bytes: u64, plan: &mut Plan) {
    let groups = batches(root, plan);
    let total = groups.iter().map(|g| g.footprint.owned).sum::<u64>();
    trim_groups(root, groups, total.saturating_sub(bytes), plan);
}

fn trim_groups(root: &Path, mut groups: Vec<Batch>, limit: u64, plan: &mut Plan) {
    let mut owned = groups.iter().map(|g| g.footprint.owned).sum::<u64>();
    // Prefer old profiles with the most uniquely held blocks. Shared-only
    // batches buy no space. Rebuilding one leaves newer profiles warm.
    groups.sort_by_key(|g| {
        (
            g.last.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs() / 86400,
            std::cmp::Reverse(g.footprint.owned),
        )
    });
    for group in groups {
        if owned <= limit {
            break;
        }
        if group.footprint.owned == 0 {
            continue;
        }
        // Treat a rustc session as one cache entry. Removing an individual
        // object would leave its work-product table inconsistent.
        let mut sets = std::collections::BTreeMap::<PathBuf, Vec<usize>>::new();
        for (idx, (p, _, _)) in group.files.iter().enumerate() {
            let key = if incremental(p) { p.parent().unwrap().to_owned() } else { p.clone() };
            sets.entry(key).or_default().push(idx);
        }
        let mut order = sets
            .into_values()
            .map(|indices| {
                let bytes = indices.iter().map(|&i| group.sizes[i]).sum::<u64>();
                let age = indices.iter().map(|&i| group.files[i].2).max().unwrap();
                (age, std::cmp::Reverse(bytes), indices)
            })
            .collect::<Vec<_>>();
        order.sort_unstable();
        let mut picked = Vec::new();
        let mut f = fsclone::Footprint::default();
        for (_, std::cmp::Reverse(bytes), indices) in order {
            if owned <= limit {
                break;
            }
            if bytes == 0 {
                continue;
            }
            owned = owned.saturating_sub(bytes);
            f.owned += bytes;
            for i in indices {
                picked.push(i);
                f.files += 1;
                f.logical += group.files[i].1;
            }
        }
        plan.item("Cargo intermediates", group.path.clone(), &f);
        if plan.dry_run {
            continue;
        }
        let mut refused = 0;
        for i in picked {
            let (p, len, time) = &group.files[i];
            if !p.ancestors().take_while(|a| *a != root).any(links::is_link)
                && fs::symlink_metadata(p)
                    .is_ok_and(|m| m.is_file() && m.len() == *len && m.modified().ok() == Some(*time))
                && fs::remove_file(p).is_ok()
            {
                plan.removed_files += 1
            } else {
                refused += 1
            }
        }
        if refused > 0 {
            plan.skipped.push(format!("{}: {refused} changed or locked files", group.path.display()));
        }
    }
}

/// A retired slot may contain arbitrary test results. Only trim the same
/// uniquely held files as reclaim, never whole profiles or user output.
pub fn retire_cache(path: &Path, plan: &mut Plan) {
    trim(path, 0, plan);
}

fn slot_folders(repo: &Repo, i: usize) -> impl Iterator<Item = PathBuf> {
    let legacy = repo.cfg.xt_dir.join("slots").join(i.to_string());
    std::iter::once(warm::folder(repo, i))
        .chain(repo.single_target().then_some(legacy))
        .filter(|p| p.join("target").is_dir())
}

fn check_folders(repo: &Repo) -> impl Iterator<Item = PathBuf> {
    std::iter::once(crate::trunkcheck::folder(repo))
        .chain(repo.single_target().then(|| repo.cfg.xt_dir.join("check/trunk")))
        .filter(|p| p.join("target").is_dir())
}

pub fn plan(repo: &Repo, dry_run: bool, reclaim: bool, landed: bool) -> Result<Plan> {
    let Some(_barrier) = slots::maintenance(repo)? else {
        bail!("exclusive timing active or waiting. Retry storage maintenance later")
    };
    let before = crate::volume::space(repo);
    let mut report = Plan { dry_run, ..Default::default() };
    if !reclaim {
        crate::gc::preview(repo, landed, &mut report)?;
    } else {
        let users = crate::wire::Users::look(repo);
        for i in 0..repo.build_slots() {
            if slot_folders(repo, i).next().is_none() {
                continue;
            }
            let _slot = if dry_run {
                if !idle(repo, i) {
                    report.skipped.push(format!("slot {i} busy"));
                    continue;
                }
                None
            } else {
                let Some(slot) = slots::try_index(repo, i, "xt", "reclaiming Cargo cache")? else {
                    report.skipped.push(format!("slot {i} busy"));
                    continue;
                };
                Some(slot)
            };
            for path in slot_folders(repo, i) {
                if !warm::registered_at(repo, &path) || users.of(&path).is_some() {
                    report.skipped.push(format!("slot {i} unverified or in use"));
                    continue;
                }
                trim(&path, 0, &mut report);
            }
        }
        for path in check_folders(repo) {
            if let Some(_lock) = slots::try_named(repo, "trunk-check")? {
                if verified(repo, &path) && users.of(&path).is_none() {
                    trim(&path, 0, &mut report)
                } else {
                    report.skipped.push("trunk checks unverified or in use".into())
                }
            } else {
                report.skipped.push("trunk checks busy".into())
            }
        }
        report.notes.push("Reclaim only targets idle, verified Cargo intermediates. No wires, scratch, gate snapshots or final programs are removed.".into());
    }
    report.notes.extend(audit(repo));
    report.volume = crate::volume::space(repo);
    if !dry_run {
        report.recovered_bytes = before.zip(report.volume.as_ref()).map(|(a, b)| b.free.saturating_sub(a.free));
    }
    Ok(report)
}

pub fn verified(repo: &Repo, path: &Path) -> bool {
    path.starts_with(&repo.cfg.xt_dir)
        && !path.ancestors().any(links::is_link)
        && path.join(".git").is_file()
        && !links::is_link(&path.join(".git"))
        && git::worktrees(&repo.main)
            .is_ok_and(|trees| trees.iter().any(|w| w.branch.is_none() && crate::repo::same_path(path, &w.path)))
}

impl Plan {
    pub fn candidate(&mut self, why: &str, p: &Path) {
        if p.ancestors().any(links::is_link) {
            self.skipped.push(format!("linked path {}", p.display()));
            return;
        }
        self.item(why, p.to_path_buf(), &fsclone::footprint(p));
    }
}
pub fn idle(repo: &Repo, i: usize) -> bool {
    let p = repo.state.join("slots").join(format!("{i}.lock"));
    !p.exists() || fs::OpenOptions::new().read(true).write(true).open(p).is_ok_and(|lock| lock.try_lock().is_ok())
}
pub fn profile_preview(plan: &mut Plan, target: &Path) {
    for p in landed::profiles(target) {
        if let Some(_guard) = landed::hold_cargo(&p) {
            if crate::housekeep::profile_last_built(&p).elapsed().is_ok_and(|age| age > crate::housekeep::PROFILE_IDLE)
            {
                plan.candidate("idle Cargo profile", &p)
            }
        } else {
            plan.skipped.push(format!("Cargo busy {}", p.display()))
        }
    }
}
const GIB: u64 = 1 << 30;
pub fn limit(gb: u64) -> u64 {
    gb.saturating_mul(GIB)
}

/// On a dedicated volume the allocator already counts shared extents once.
/// Otherwise combine managed trees by filesystem, deduplicating nested roots.
pub fn used(repo: &Repo, space: &crate::volume::Space) -> u64 {
    let dedicated = space.dedicated();
    let mut used = if dedicated { space.total.saturating_sub(space.free) } else { 0 };
    let mut paths = vec![repo.cfg.xt_dir.clone()];
    if let Some(cache) = &repo.cfg.cache_dir {
        paths.push(cache.clone());
    }
    for r in repo.records() {
        paths.push(r.path);
        paths.extend(r.scratch);
    }
    paths.extend(retained(repo).into_iter().map(|(_, p)| p));
    paths.sort_by_key(|p| p.components().count());
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut blocks = std::collections::HashMap::<String, fsclone::Shared>::new();
    for p in paths {
        if !p.is_dir() || p.ancestors().any(links::is_link) || seen.iter().any(|s| crate::procs::within(&crate::procs::fold(&p), &crate::procs::fold(s))) {
            continue;
        }
        let volume =
            fsclone::volume_info(&p).map(|v| crate::procs::fold(&v.root)).unwrap_or_else(|_| crate::procs::fold(&p));
        if dedicated && volume == crate::procs::fold(&space.root) {
            continue;
        }
        let size = fsclone::footprint(&p);
        used = used.saturating_add(size.owned);
        blocks.entry(volume).or_default().add(&size.shared);
        seen.push(p);
    }
    blocks.into_values().fold(used, |total, b| total.saturating_add(b.bytes()))
}

pub fn enforce(repo: &Repo, space: &crate::volume::Space, reserved: u64) -> Result<()> {
    let gb = repo.cfg.storage_limit_gb;
    if gb == 0 {
        return Ok(());
    }
    let mut occupied = used(repo, space);
    let cap = limit(gb);
    // A high-water crossing should buy breathing room for the next build.
    // The lower goal is best effort. Only the configured limit can refuse work.
    let goal = cap.saturating_sub((cap / 20).min(4 * GIB));
    let excess = |n: u64| n.saturating_add(reserved).saturating_sub(goal);
    if occupied.saturating_add(reserved) > cap && reserved <= cap {
        // Aggregate limits include other volumes. The free-space trigger on
        // the build volume alone can never see this shortfall.
        let wanted = space.free.saturating_add(excess(occupied));
        if let Some(room) = crate::housekeep::make_room(repo, None, crate::housekeep::Need::Budget(wanted)) {
            eprintln!("crosstalk: {}", room.describe());
        }
        let remeasure = || {
            crate::volume::space(repo)
                .map(|s| used(repo, &s))
                .context("cannot recheck storage limit")
        };
        occupied = remeasure()?;
        let mut plan = Plan::default();
        for index in 0..repo.build_slots() {
            if excess(occupied) == 0 {
                break;
            }
            if slot_folders(repo, index).next().is_none() {
                continue;
            }
            let Ok(Some(_slot)) = slots::try_index(repo, index, "xt", "making room before admission") else {
                continue;
            };
            for path in slot_folders(repo, index) {
                if excess(occupied) == 0 {
                    break;
                }
                if crate::wire::is_in_use(&path) {
                    continue;
                }
                if repo.single_target() && path == warm::folder(repo, index) {
                    let _ = warm::BuildTarget::recover(repo, &path);
                } else if warm::registered_at(repo, &path) {
                    reclaim_for_limit(&path, excess(occupied), &mut plan);
                }
                occupied = remeasure()?;
            }
        }
        if excess(occupied) > 0 {
            if let Ok(Some(_guard)) = slots::try_quiet(repo, "trunk-check") {
                for path in check_folders(repo) {
                    if excess(occupied) == 0 {
                        break;
                    }
                    if !verified(repo, &path) || crate::wire::is_in_use(&path) {
                        continue;
                    }
                    if repo.single_target() && path == crate::trunkcheck::folder(repo) {
                        let _ = warm::BuildTarget::recover(repo, &path);
                    } else {
                        reclaim_for_limit(&path, excess(occupied), &mut plan);
                    }
                    occupied = remeasure()?;
                }
            }
        }
        if plan.removed_files > 0 {
            eprintln!(
                "crosstalk: released {} idle Cargo intermediates before rechecking the storage limit",
                plan.removed_files
            );
        }
    }
    if occupied.saturating_add(reserved) > cap {
        crate::metrics::emit(repo, "storage_refused", serde_json::json!({
            "limit": cap, "occupied": occupied, "reserved": reserved,
            "volume_free": space.free, "host_free": space.host_free
        }));
        bail!("storage limit of {gb} GiB reached. {} in use plus {} for this request, active reservations and margin. Run xt gc --dry-run --reclaim and xt du. Keep outputs in the wire or registered scratch. No command started.",human(occupied),human(reserved))
    }
    Ok(())
}

/// Invoked while this process still owns the build slot and after --take.
/// Only cache files can be evicted. Never delete a wire or its artifacts.
pub fn bound_slot(repo: &Repo, index: usize) {
    if repo.cfg.slot_limit_gb == 0 {
        return;
    }
    let path = warm::folder(repo, index);
    if !path.join("target").is_dir() || !warm::registered(repo, index) {
        return;
    }
    if crate::wire::is_in_use(&path) {
        eprintln!("crosstalk: slot {index} cache maintenance deferred while in use");
        return
    }
    let mut plan = Plan::default();
    trim(&path, limit(repo.cfg.slot_limit_gb), &mut plan);
    if plan.removed_files > 0 {
        eprintln!(
            "crosstalk: slot {index} cache limit {} GiB. Evicted {} Cargo intermediates (estimated {} unique).",
            repo.cfg.slot_limit_gb,
            plan.removed_files,
            human(plan.estimated_bytes)
        );
    }
    for s in plan.skipped {
        eprintln!("crosstalk: slot limit deferred: {s}");
    }
}

// Managed scratch lives beside xt_dir on the same volume, never below the
// wire, the repository, or a cache that maintenance can delete.
fn scratch_root(repo: &Repo) -> PathBuf {
    let mut name = repo.cfg.xt_dir.file_name().unwrap_or_default().to_owned();
    name.push(".scratch");
    repo.cfg.xt_dir.with_file_name(name)
}

pub fn scratch(repo: &Repo, wire: &str, name: &str) -> Result<PathBuf> {
    if !crate::repo::valid_name(name) || name.contains('/') || name.ends_with('.') {
        bail!("--scratch needs one simple name")
    }
    let _turn = slots::acquire_quiet(repo, &format!("remove-{}", crate::repo::dir_name(wire)))?;
    let rec = repo.record(wire).filter(|r| r.removing.is_none()).context("--scratch requires a live wire")?;
    let root = scratch_root(repo);
    let parent = root.join(format!("{}-{}", crate::repo::dir_name(wire), rec.created_unix));
    let path = parent.join(name);
    if path.ancestors().any(links::is_link) || crate::wire::scratch_refusal(repo, &path).is_some() {
        bail!("unsafe scratch destination {}", path.display());
    }
    if path.exists() {
        if !path.is_dir() || !rec.scratch.iter().any(|p| crate::repo::same_path(&path, p)) {
            bail!("scratch path already exists without this wire's registration")
        }
    } else {
        fs::create_dir_all(&parent)?;
        fs::create_dir(&path)?;
        crate::wire::set_scratch(repo, wire, Some(&path), None)?;
    }
    eprintln!("crosstalk: registered XT_SCRATCH={} for {wire}. Review with xt scratch list. Wire drop accepts --scratch keep or delete.",path.display());
    Ok(path)
}

pub fn remember_scratch(repo: &Repo, rec: &crate::repo::WireRecord) -> Result<()> {
    let paths = rec.scratch.iter().filter(|p| p.exists()).collect::<Vec<_>>();
    if !paths.is_empty() {
        let dir = repo.state.join("retained-scratch");
        fs::create_dir_all(&dir)?;
        crate::repo::atomic_write(
            dir.join(format!("{}-{}.json", crate::repo::dir_name(&rec.name), rec.created_unix)),
            serde_json::to_vec(&(&rec.name, paths))?,
        )?;
    }
    Ok(())
}

/// The scratch folders on record of wires that have gone, by record file.
fn retained_files(repo: &Repo) -> Vec<(PathBuf, String, Vec<PathBuf>)> {
    fs::read_dir(repo.state.join("retained-scratch"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let (name, paths) = serde_json::from_slice(&fs::read(e.path()).ok()?).ok()?;
            Some((e.path(), name, paths))
        })
        .collect()
}

pub fn retained(repo: &Repo) -> Vec<(String, PathBuf)> {
    retained_files(repo)
        .into_iter()
        .flat_map(|(_, name, paths)| paths.into_iter().map(move |p| (name.clone(), p)))
        .filter(|(_, p)| p.is_dir() && !p.ancestors().any(links::is_link))
        .collect()
}

/// Stop counting `path` as scratch of the wire that has it, or of one that
/// has gone, and delete it when asked to.
pub fn release_scratch(repo: &Repo, path: &Path, wire: Option<&str>, delete: bool, dry_run: bool) -> Result<String> {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let same = |p: &PathBuf| crate::repo::same_path(p, &path);
    let wanted = |name: &str| wire.is_none_or(|w| w == name);
    let holders: Vec<String> =
        repo.records().into_iter().filter(|r| r.scratch.iter().any(same)).map(|r| r.name).collect();
    let live = holders.iter().find(|n| wanted(n)).cloned();
    let gone = retained_files(repo).into_iter().find(|(_, name, paths)| wanted(name) && paths.iter().any(same));
    let (name, was) = match (&live, &gone) {
        (Some(name), _) => (name.clone(), ""),
        (None, Some((_, name, _))) => (name.clone(), ", which has gone"),
        (None, None) => bail!(
            "{} is not a recorded scratch folder{}. `xt scratch list` names them. Nothing was changed.",
            path.display(),
            wire.map(|w| format!(" of wire {w}")).unwrap_or_default()
        ),
    };
    if delete {
        if let Some(other) = holders.iter().find(|n| **n != name) {
            bail!("{} is also the scratch folder of wire {other}. Nothing was deleted.", path.display());
        }
        if let Some(why) = crate::wire::scratch_refusal(repo, &path) {
            bail!("{} was left alone: {why}. Nothing was deleted.", path.display());
        }
        if path.ancestors().skip(1).any(links::is_link) {
            bail!("{} is behind a link. Nothing was deleted.", path.display());
        }
    }
    let (files, bytes) = fsclone::measure(&path);
    let size = format!("{files} file(s), {}", human(bytes));
    if dry_run {
        let what = if delete { "Would delete" } else { "Would stop counting" };
        return Ok(format!("{what} {} of wire {name}{was}: {size}. Nothing was changed.\n", path.display()));
    }
    if delete && fs::symlink_metadata(&path).is_ok() {
        crate::wire::delete_scratch(repo, &path)?;
    }
    if live.is_some() {
        crate::wire::set_scratch(repo, &name, None, Some(&path))?;
    }
    if let Some((file, name, mut paths)) = gone {
        paths.retain(|p| !same(p));
        match paths.is_empty() {
            true => fs::remove_file(&file)?,
            false => crate::repo::atomic_write(&file, serde_json::to_vec(&(name, paths))?)?,
        }
    }
    Ok(match delete {
        true => format!("Deleted {} of wire {name}{was}: {size}.\n", path.display()),
        false => format!("{} is no longer counted as wire {name}'s. Nothing was deleted.\n", path.display()),
    })
}

pub const SCRATCH_HELP:&str="Use xt build --scratch NAME and write to XT_SCRATCH. Register other output using xt scratch add before building. Do not create unmanaged offload directories.";

/// Recognize legacy drive-root redirects even when a wrapper passes a
/// path in an option or a quoted command. Never auto-claim somebody else's directory.
pub fn check_output(repo: &Repo, who: &str, command: &[String]) -> Result<()> {
    let known = repo.record(who).map(|r| r.scratch).unwrap_or_default();
    for arg in command {
        let mut text = arg.replace('\\', "/").to_lowercase();
        for p in &known {
            let registered = p.to_string_lossy().replace('\\', "/").to_lowercase();
            text = text.replace(&(registered.clone() + "/"), "registered/");
            if text == registered {
                text.clear()
            }
        }
        if text.contains("/xt-offload/")
            || text.ends_with("/xt-offload")
            || (["/air-builds/", "/air-build-targets/"].iter().any(|d| text.contains(d)) && text.contains("x:/"))
        {
            bail!("unregistered legacy output path. {SCRATCH_HELP}")
        }
    }
    Ok(())
}

pub fn audit(repo: &Repo) -> Vec<String> {
    let mut rows = Vec::new();
    let mut known = std::collections::HashSet::new();
    for (owner, p) in repo
        .records()
        .into_iter()
        .flat_map(|r| r.scratch.into_iter().map(move |p| (r.name.clone(), p)))
        .chain(retained(repo).into_iter().map(|(n, p)| (format!("{n} (retained)"), p)))
    {
        if !known.insert(crate::procs::fold(&p)) {
            continue;
        }
        if p.ancestors().any(links::is_link) {
            rows.push(format!("Scratch {owner}: {} linked, not followed", p.display()));
            continue;
        }
        rows.push(format!("Scratch {owner}: {} at {} (review only)", human(fsclone::measure(&p).1), p.display()));
    }
    let children = |p: &Path| fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let root = scratch_root(repo);
    if !root.ancestors().any(links::is_link) {
        for d in children(&root).into_iter().filter(|d| d.is_dir() && !links::is_link(d)) {
            for p in children(&d) {
                if !known.contains(&crate::procs::fold(&p)) {
                    rows.push(format!("Unregistered scratch {} (review only)", p.display()))
                }
            }
        }
    }
    if let Some(file) = &repo.cfg.volume_file {
        if let Some(base) = file.ancestors().last() {
            let legacy = base.join("xt-offload");
            if legacy.is_dir() {
                rows.push(format!("Legacy external output {}. Review manually. Never removed by GC.", legacy.display()))
            }
        }
        if let Some(space) = crate::volume::space(repo).filter(|s| !crate::is_system_volume(&s.root)) {
            for p in children(&space.root) {
                if links::is_link(&p) {
                    if let Ok(to) = links::target(&p) {
                        rows.push(format!("Off-volume link {} -> {} (not followed)", p.display(), to.display()));
                    }
                } else if p.is_dir()
                    && ![&repo.cfg.xt_dir, &repo.cfg.wires_root].iter().any(|q| q.starts_with(&p))
                    && p.file_name().is_some_and(|s| s.to_string_lossy().to_lowercase().contains("build"))
                {
                    rows.push(format!("Unmanaged build folder {} (review only)", p.display()))
                }
            }
        }
    }
    rows
}

pub fn brief(repo: &Repo) -> String {
    let fmt = |n: u64| if n == 0 { "off".into() } else { format!("{n} GiB") };
    let mut line = format!(
        "Storage limits: aggregate {}, warm cache per slot {}.",
        fmt(repo.cfg.storage_limit_gb),
        fmt(repo.cfg.slot_limit_gb)
    );
    if repo.single_target() {
        line.push_str(" Single Cargo target, private build clones.");
    }
    if let Some(s) = crate::volume::space(repo) {
        if let (Some(bytes), Some(host)) = (s.file_bytes, s.host_free) {
            line.push_str(&format!(
                " Host free {}, VHDX {}, internal used {}, internal free {}.",
                human(host),
                human(bytes),
                human(s.total.saturating_sub(s.free)),
                human(s.free)
            ));
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_admission_reclaims_only_idle_verified_files_and_measures_again() {
        let root = std::env::temp_dir().join(format!(
            "xt-pressure-{}-{}",
            std::process::id(),
            crate::repo::now_unix()
        ));
        fs::create_dir(&root).unwrap();
        let main = root.join("main");
        fs::create_dir(&main).unwrap();
        git::git(&main, ["init", "-q", "-b", "main"]).unwrap();
        git::git(
            &main,
            [
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-qm",
                "initial",
            ],
        )
        .unwrap();
        let mut repo = Repo::discover(&main).unwrap();
        repo.cfg.xt_dir = root.join("xt");
        repo.cfg.wires_root = root.join("wires");
        repo.cfg.storage_limit_gb = 1;
        repo.cfg.min_free_gb = Some(0);
        repo.cfg.single_target = Some(false);
        fs::create_dir(&repo.cfg.wires_root).unwrap();
        let at = crate::trunkcheck::folder(&repo);
        git::git(&main, ["worktree", "add", "--detach", at.to_str().unwrap(), "HEAD"]).unwrap();
        let profile = at.join("target/debug");
        fs::create_dir_all(profile.join("deps")).unwrap();
        fs::create_dir_all(profile.join(".fingerprint")).unwrap();
        let cache = profile.join("deps/libdemo-0123456789abcdef.rlib");
        let note = profile.join("deps/keep.txt");
        fs::write(&cache, vec![42; 2 << 20]).unwrap();
        fs::File::options()
            .write(true)
            .open(&cache)
            .unwrap()
            .sync_all()
            .unwrap();
        fs::write(&note, "keep").unwrap();
        let space = crate::volume::space(&repo).unwrap();
        let reserve = GIB - used(&repo, &space) + (1 << 20);
        assert!(reserve < GIB);
        let lock = slots::acquire_quiet(&repo, "trunk-check").unwrap();
        assert!(enforce(&repo, &space, reserve).is_err());
        assert!(cache.exists());
        drop(lock);
        enforce(&repo, &space, reserve).unwrap();
        assert!(!cache.exists() && note.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
