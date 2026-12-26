//! `xt status`: where you are, and what state each wire is in.

use anyhow::Result;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::git::git;
use crate::repo::{is_inside, now_unix, Repo, Tier};
use crate::wire::{self, Listed};

#[derive(Serialize)]
pub struct WireStatus {
    pub name: String,
    pub path: PathBuf,
    pub branch: String,
    /// "wire" or "adopted".
    pub kind: &'static str,
    /// Files changed or untracked, not yet committed.
    pub uncommitted: usize,
    /// Nobody looked for uncommitted files (the short view's other wires).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unchecked: bool,
    /// Commits the wire has that trunk lacks.
    pub ahead: u64,
    /// Commits trunk has that the wire lacks.
    pub behind: u64,
    pub age_days: u64,
    /// What it is for, as its maker said.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Some process has this folder, or something inside it, open.
    pub in_use: bool,
    /// Only file browser or editor windows hold it, by its folders: nobody's
    /// work, though it cannot be removed until they let go.
    pub in_use_harmless: bool,
    /// What is using it, in words.
    pub in_use_by: Option<String>,
    /// The processes using it, as far as they can be named.
    pub holders: Vec<wire::Holder>,
    /// What it was started from, when not trunk.
    pub from: Option<String>,
    /// It has landed since it was made, and holds nothing else.
    pub landed: bool,
    /// It holds nothing that trunk lacks and nothing uses it: `xt gc
    /// --landed` removes it.
    pub removable: bool,
    /// It landed while in use, and goes as soon as nothing uses it.
    pub queued: bool,
    /// What it owns on the volume, as `xt du` last measured it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owns: Option<u64>,
    /// Folders outside it that hold its output (`xt scratch add`), with
    /// their size now; `None` for one that is gone.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub scratch: Vec<(PathBuf, Option<u64>)>,
    /// Marked as finished and waiting for somebody (`xt wire ready`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready: Option<ReadyState>,
    /// Paths on the seed list that it does not have (`xt wire seed`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub seed_missing: Vec<String>,
    pub seed_groups: Vec<String>,
    pub seed_changed: Option<usize>,
    /// Git refuses to work in it, and why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// Other wires marked ready that change some of the same files, each
    /// with those files: whichever lands second was not tested with the other.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overlaps: Vec<(String, Vec<String>)>,
}

/// A wire's ready mark, as it stands now.
#[derive(Serialize)]
pub struct ReadyState {
    pub at_unix: u64,
    pub note: String,
    /// The wire has new commits or uncommitted changes since it was marked.
    pub changed: bool,
}

/// What `xt du` measured, kept so that `xt status` can show it without
/// taking a minute to measure again.
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Measured {
    /// Each wire: (name, bytes it owns, when measured).
    pub wires: Vec<(String, u64, u64)>,
    /// Crosstalk's own folders: (what, bytes owned, when measured).
    pub folders: Vec<(String, u64, u64)>,
    /// Scratch folders: (folded path, bytes of their files, when measured).
    #[serde(default)]
    pub scratch: Vec<(String, u64, u64)>,
}

/// Why Git would not look at a wire, in a line.
fn refusal(path: &Path, e: &anyhow::Error) -> String {
    if let Some(why) = crate::owner::refusal(path) {
        return why;
    }
    let said = format!("{e:#}");
    let line = said.lines().find(|l| l.contains("fatal:")).unwrap_or_else(|| said.lines().next().unwrap_or(""));
    format!("Git refuses it: {}", line.trim())
}

fn measured_file(repo: &Repo) -> PathBuf {
    repo.state.join("du.json")
}

pub fn measured(repo: &Repo) -> Measured {
    std::fs::read(measured_file(repo)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Keep what `xt du` measured. Wires that are gone are forgotten.
pub fn save_measured(repo: &Repo, wires: &[(String, u64)], folders: &[(String, u64)], scratch: &[(PathBuf, u64)]) {
    let now = now_unix();
    let records = repo.records();
    let names: Vec<String> = records.iter().map(|r| r.name.clone()).collect();
    let mut m = measured(repo);
    m.wires.retain(|(n, _, _)| names.contains(n) && !wires.iter().any(|(w, _)| w == n));
    m.wires.extend(wires.iter().map(|(n, b)| (n.clone(), *b, now)));
    if !folders.is_empty() {
        m.folders = folders.iter().map(|(n, b)| (n.clone(), *b, now)).collect();
    }
    let still: Vec<String> = records.iter().flat_map(|r| r.scratch.iter().map(|p| crate::procs::fold(p))).collect();
    let fresh: Vec<(String, u64)> = scratch.iter().map(|(p, b)| (crate::procs::fold(p), *b)).collect();
    m.scratch.retain(|(p, _, _)| still.contains(p) && !fresh.iter().any(|(f, _)| f == p));
    m.scratch.extend(fresh.into_iter().map(|(p, b)| (p, b, now)));
    if let Ok(bytes) = serde_json::to_vec(&m) {
        let _ = crate::repo::atomic_write(measured_file(repo), &bytes);
    }
}

#[derive(Serialize)]
pub struct Report {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maintenance: Option<String>,
    pub tier: Tier,
    /// "main folder", "wire <name>" or "outside the repository's folders".
    pub here: String,
    pub wires: Vec<WireStatus>,
    /// Worktrees of the repository that Crosstalk does not manage.
    pub others: Vec<Listed>,
    /// The most recent plug that reached the checks or landed, with what it ran.
    pub last_plug: Option<crate::checks::Record>,
    /// Files kept with the last plug's landing as evidence.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub last_plug_evidence: Vec<PathBuf>,
    /// The most recent run of the trunk checks, when there are any.
    pub last_trunk_check: Option<crate::trunkcheck::Run>,
    /// Trunk checks are configured.
    pub trunk_checks: bool,
    /// Room on the wires' volume.
    pub volume: Option<crate::volume::Space>,
    pub storage: String,
    /// How many tasks are not done, when that could be read.
    pub open_tasks: Option<usize>,
    /// When `xt du` last measured the wires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measured_unix: Option<u64>,
    /// When `xt du` last measured whatever appears in `largest` (wires or
    /// Crosstalk's own folders).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub largest_measured_unix: Option<u64>,
    /// When the volume is short: what holds most of it, as last measured,
    /// largest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub largest: Vec<(String, u64)>,
    /// The seed list and what it last found, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<String>,
    /// A newer Crosstalk release detected from GitHub releases/tags (cached).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_available: Option<crate::update::UpdateNotice>,
    /// The main folder is behind trunk: how far and why.
    /// Wires being made, or left half made.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub being_made: Vec<String>,
    pub main_behind: Option<String>,
    /// What this wire changes that trunk has already, in words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub already: Option<String>,
}

/// Gather status for every wire. With `quick`, skips untracked-file walks,
/// global handle-table probes, and cross-wire overlap diffs for faster status
/// checks in large repositories.
pub fn gather(repo: &Repo, cwd: &Path, quick: bool) -> Result<Report> {
    collect(repo, cwd, quick, false, None)
}

/// What was last seen in each wire, for something that asks again and again
/// (`xt --interactive`): asking Git about a wire of many files costs a second
/// or more of CPU time, and a window left open would do that all day.
#[derive(Default)]
pub struct Looks {
    /// How long a look at a wire's files is good for.
    pub fresh_for: std::time::Duration,
    /// How long looking at all of them took, for whoever sets `fresh_for`.
    pub cost: std::time::Duration,
    seen: std::sync::Mutex<std::collections::HashMap<String, Look>>,
}

#[derive(Clone, Default)]
struct Look {
    /// The trunk and wire commits that `counts` compares: it holds for good.
    commits: (String, String),
    counts: String,
    /// When the files were looked at, with the wire at which commit.
    files: Option<(std::time::Instant, String, usize, Option<String>)>,
}

impl Looks {
    fn of(&self, fold: &str) -> Look {
        self.seen.lock().ok().and_then(|seen| seen.get(fold).cloned()).unwrap_or_default()
    }

    fn keep(&self, fold: &str, look: Look) {
        if let Ok(mut seen) = self.seen.lock() {
            seen.insert(fold.to_string(), look);
        }
    }
}

/// [`gather`] with `quick`, taking what `looks` still knows from there.
pub fn gather_again(repo: &Repo, cwd: &Path, looks: &Looks) -> Result<Report> {
    collect(repo, cwd, true, false, Some(looks))
}

/// What [`brief`] needs and no more. In a wire, the other wires are only
/// counted against trunk: asking Git about each takes a second or more where
/// there are many files, all of them at once several.
pub fn gather_brief(repo: &Repo, cwd: &Path, quick: bool) -> Result<Report> {
    collect(repo, cwd, quick, true, None)
}

fn collect(repo: &Repo, cwd: &Path, quick: bool, brief: bool, looks: Option<&Looks>) -> Result<Report> {
    let records = repo.records();
    let record_folds: Vec<String> = records.iter().map(|r| crate::procs::fold(&r.path)).collect();
    let mine = wire::locate(repo, cwd).map(|(root, _)| crate::procs::fold(&root));
    let here = match &mine {
        Some(root_fold) => {
            match records.iter().zip(&record_folds).find(|(_, f)| *f == root_fold) {
                Some((r, _)) => format!("wire {}", r.name),
                None => "a wire".to_string(),
            }
        }
        None if is_inside(cwd, &repo.main) => "main folder".to_string(),
        None => "outside the repository's folders".to_string(),
    };
    let trunk = repo.trunk_commit().unwrap_or_default();
    let (managed, others): (Vec<Listed>, Vec<Listed>) =
        wire::list(repo)?.into_iter().partition(|w| w.kind != "unregistered");
    // Where each worktree stands, so a wire level with trunk needs no count.
    let heads: Vec<(String, String)> = crate::git::worktrees(&repo.main)
        .unwrap_or_default()
        .into_iter()
        .map(|w| (crate::procs::fold(&w.path), w.head))
        .collect();
    let now = now_unix();
    // A session in a wire need not be told that it uses it.
    let users = (!brief || mine.is_none()).then(|| wire::Users::look(repo));
    let landings = crate::checks::records(repo);
    let sizes = measured(repo);
    let seed_state = match repo.cfg.seed.is_empty() || (brief && mine.is_none()) {
        true => None,
        false => crate::seed::state(repo),
    };
    // Read while the wires are looked at: they need none of it.
    let (wires, (open_tasks, volume)) = rayon::join(
        || {
            managed
                .into_par_iter()
                .map(|w| {
                    let exists = w.path.is_dir();
                    let w_fold = crate::procs::fold(&w.path);
                    let head = heads.iter().find(|(p, _)| *p == w_fold).map(|(_, h)| h.clone()).unwrap_or_default();
                    let level = exists && !trunk.is_empty() && head == trunk;
                    let mut look = looks.map(|l| l.of(&w_fold)).unwrap_or_default();
                    let commits = (trunk.clone(), head.clone());
                    let counts = match !exists || level {
                        true => "0 0".to_string(),
                        false if look.commits == commits && !look.counts.is_empty() => look.counts.clone(),
                        false => git(&w.path, ["rev-list", "--left-right", "--count", &format!("{trunk}...HEAD")])
                            .unwrap_or_default(),
                    };
                    if !level {
                        (look.commits, look.counts) = (commits, counts.clone());
                    }
                    let mut nums = counts.split_whitespace().filter_map(|n| n.parse::<u64>().ok());
                    let (behind, ahead) = (nums.next().unwrap_or(0), nums.next().unwrap_or(0));
                    let record = records.iter().zip(&record_folds).find(|(_, f)| **f == w_fold).map(|(r, _)| r);
                    let created = record.map(|r| r.created_unix).unwrap_or(now);
                    let from = record.and_then(|r| r.from.clone());
                    let used = match (&users, exists) {
                        (Some(users), true) if quick || brief => users.of_quickly(&w.path),
                        (Some(users), true) => users.of_named(&w.path),
                        _ => None,
                    };
                    // Held by anything at all, this command's own shell
                    // included, it cannot be removed; shown as in use only
                    // when something else uses it.
                    let held = used.is_some();
                    let used = used.and_then(|u| u.without_this_command());
                    // Something nobody can name has a wire open that was just
                    // made: a virus scanner or an indexer reading its new files.
                    let used = used.filter(|u| !u.holders.is_empty() || now.saturating_sub(created) > 600);
                    let in_use = used.is_some();
                    let has_landed =
                        landings.iter().any(|r| r.wire == w.name && r.state == "landed" && r.when_unix >= created);
                    // A timing that began since: what was seen last must do.
                    let hold = looks.is_some() && crate::slots::timing_under_way(repo);
                    let closely = match (brief, &mine) {
                        _ if looks.is_some() && hold && look.files.is_none() => false,
                        // Landed and at rest: the same for a window as for the short view.
                        _ if looks.is_some() => !has_landed || ahead > 0 || in_use,
                        (false, _) => true,
                        (true, Some(mine)) => *mine == w_fold,
                        // Many landed wires at rest would each cost a look at every file.
                        (true, None) => !has_landed || ahead > 0 || in_use,
                    };
                    // A wire Git refuses is not clean: nobody can work in it.
                    let status_args: &[&str] = if quick { &["--untracked-files=no"] } else { &[] };
                    let known = look.files.as_ref().filter(|(at, then, _, _)| {
                        hold || *then == head && looks.is_some_and(|l| at.elapsed() < l.fresh_for)
                    });
                    let (uncommitted, refused) = match exists && closely {
                        true if known.is_some() => known.map(|(_, _, n, why)| (*n, why.clone())).unwrap_or_default(),
                        true => match wire::status(&w.path, status_args) {
                            Ok(s) => (s.lines().count(), None),
                            Err(e) => (0, Some(refusal(&w.path, &e))),
                        },
                        false => (0, None),
                    };
                    if let Some(looks) = looks {
                        if known.is_none() && exists && closely {
                            look.files = Some((std::time::Instant::now(), head, uncommitted, refused.clone()));
                        }
                        looks.keep(&w_fold, look);
                    }
                    // As `xt du` last measured them: walking a scratch folder
                    // (a build's output) on every status would take long.
                    let scratch = record
                        .map(|r| {
                            r.scratch
                                .iter()
                                .map(|p| {
                                    let folded = crate::procs::fold(p);
                                    (p.clone(), sizes.scratch.iter().find(|(f, _, _)| *f == folded).map(|(_, b, _)| *b))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let owns = sizes.wires.iter().find(|(n, _, _)| *n == w.name).map(|(_, b, _)| *b);
                    let ready = record.and_then(|r| r.ready.as_ref()).map(|r| ReadyState {
                        at_unix: r.at_unix,
                        note: r.note.clone(),
                        changed: uncommitted > 0 || !heads.iter().any(|(p, h)| *p == w_fold && *h == r.head),
                    });
                    let seed_missing = match (&seed_state, exists) {
                        // Left out on purpose: nothing is missing.
                        (Some(s), true) if closely && !record.is_some_and(|r| r.no_seed) => crate::seed::missing(s, &w.path),
                        _ => Vec::new(),
                    };
                    let clean = exists && refused.is_none() && uncommitted == 0 && ahead == 0;
                    let landed = clean && has_landed;
                    let seed_changed = record
                        .filter(|r| r.seeded.is_some() && exists && !quick && closely && !(brief && mine.is_none()))
                        .map(|r| crate::seed::changed(repo, r).len());
                    WireStatus {
                        seed_changed,
                        in_use,
                        in_use_harmless: used.as_ref().is_some_and(|u| u.harmless()),
                        in_use_by: used.as_ref().map(|u| u.describe()),
                        holders: used.map(|u| u.holders).unwrap_or_default(),
                        from,
                        landed,
                        removable: clean && closely && !quick && !held && w.kind == "wire" && seed_changed.unwrap_or(0) == 0,
                        queued: record.is_some_and(|r| r.remove_when_free.is_some()),
                        owns,
                        scratch,
                        ready,
                        seed_groups: seed_state
                            .as_ref()
                            .filter(|_| exists && !quick && !brief)
                            .map(|s| crate::seed::groups(repo, s, &seed_missing))
                            .unwrap_or_default(),
                        seed_missing,
                        refused,
                        overlaps: Vec::new(),
                        description: record.filter(|r| r.described).map(|r| r.description.clone()).unwrap_or_default(),
                        name: w.name,
                        path: w.path,
                        branch: w.branch,
                        kind: w.kind,
                        uncommitted,
                        unchecked: exists && !closely,
                        ahead,
                        behind,
                        age_days: now.saturating_sub(created) / 86_400,
                    }
                })
                .collect::<Vec<_>>()
        },
        || {
            let open = crate::tasks::list(repo).ok().map(|all| all.iter().filter(|t| t.is_open()).count());
            (open, crate::volume::space(repo))
        },
    );
    let mut wires = wires;
    // Ready wires that change the same files, as they stand.
    let ready: Vec<(usize, Vec<String>)> = if quick {
        Vec::new()
    } else {
        wires
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.landed && w.ready.as_ref().is_some_and(|r| !r.changed))
            .filter_map(|(i, w)| {
                let fold = crate::procs::fold(&w.path);
                let head = heads.iter().find(|(p, _)| *p == fold).map(|(_, h)| h.clone())?;
                Some((i, crate::plug::changes_since(repo, &trunk, &head)))
            })
            .collect()
    };
    for (i, mine) in &ready {
        for (j, theirs) in ready.iter().filter(|(j, _)| j != i) {
            let shared: Vec<String> = mine.iter().filter(|f| theirs.contains(f)).cloned().collect();
            if !shared.is_empty() {
                let other = wires[*j].name.clone();
                wires[*i].overlaps.push((other, shared));
            }
        }
    }
    // Work picked up again after a while may have landed another way.
    let already = mine
        .as_ref()
        .and_then(|fold| wires.iter().find(|w| crate::procs::fold(&w.path) == *fold))
        .filter(|w| !quick && w.behind > 0 && (w.uncommitted > 0 || w.ahead > 0) && (w.age_days > 0 || w.behind >= 10))
        .and_then(|w| crate::already::on_trunk(repo, &w.path))
        .map(|a| a.describe());
    let last_plug = landings.last().cloned();
    let last_trunk_check = crate::trunkcheck::records(repo).pop();
    let measured_unix = sizes.wires.iter().map(|(_, _, when)| *when).min();
    let largest_measured_unix = sizes
        .wires
        .iter()
        .map(|(_, _, when)| *when)
        .chain(sizes.folders.iter().map(|(_, _, when)| *when))
        .min();
    let largest = match volume.as_ref().is_some_and(|v| v.short()) {
        false => Vec::new(),
        true => {
            let mut all: Vec<(String, u64)> = sizes
                .wires
                .iter()
                .map(|(n, b, _)| (format!("wire {n}"), *b))
                .chain(sizes.folders.iter().map(|(n, b, _)| (n.clone(), *b)))
                .chain(wires.iter().flat_map(|w| {
                    w.scratch.iter().filter_map(move |(p, b)| b.map(|b| (format!("{}'s scratch {}", w.name, p.display()), b)))
                }))
                .filter(|(_, b)| *b >= 256 << 20)
                .collect();
            all.sort_by_key(|e| std::cmp::Reverse(e.1));
            all.truncate(5);
            all
        }
    };
    Ok(Report {
        maintenance: crate::admin::notice(repo),
        tier: repo.tier(),
        here,
        wires,
        others,
        last_plug_evidence: last_plug.as_ref().map(|r| crate::evidence::of(repo, &r.commit)).unwrap_or_default(),
        last_plug,
        last_trunk_check,
        trunk_checks: !repo.cfg.trunk_checks.is_empty(),
        storage: crate::storage::brief(repo),
        volume,
        open_tasks,
        measured_unix,
        largest_measured_unix,
        largest,
        seed: (!repo.cfg.seed.is_empty()).then(|| crate::seed::summary(repo, seed_state.as_ref())),
        update_available: crate::update::available(),
        main_behind: crate::mainfollow::behind_line(repo),
        being_made: crate::wire::making_lines(repo),
        already,
    })
}

/// The wires in the order to show them: each one that others were started
/// from is followed by those, indented, so a lane group reads as one.
fn grouped(wires: &[WireStatus]) -> Vec<(usize, &WireStatus)> {
    fn parent_of<'a>(w: &'a WireStatus, wires: &[WireStatus]) -> Option<&'a str> {
        w.from.as_deref().filter(|f| *f != w.name && wires.iter().any(|o| o.name == *f))
    }
    fn visit<'a>(w: &'a WireStatus, depth: usize, wires: &'a [WireStatus], out: &mut Vec<(usize, &'a WireStatus)>) {
        if out.iter().any(|(_, seen)| seen.name == w.name) || depth > 8 {
            return;
        }
        out.push((depth, w));
        for child in wires.iter().filter(|c| parent_of(c, wires) == Some(w.name.as_str())) {
            visit(child, depth + 1, wires, out);
        }
    }
    let mut out: Vec<(usize, &WireStatus)> = Vec::new();
    for w in wires.iter().filter(|w| parent_of(w, wires).is_none()) {
        visit(w, 0, wires, &mut out);
    }
    // Anything left over is in a loop of `from`s: shown as it is.
    for w in wires {
        if !out.iter().any(|(_, seen)| seen.name == w.name) {
            out.push((0, w));
        }
    }
    out
}

/// Before anything else: it stops builds and new wires, and puts work at risk.
fn disk_alarm(report: &Report) -> String {
    match report.volume.as_ref().and_then(|s| s.host_refusal(1 << 30)) {
        Some(why) => format!(
            "DISK ALMOST FULL. {why} Builds and new wires are refused until then. Commit or checkpoint your work.\n\n"
        ),
        None => String::new(),
    }
}

fn versus(w: &WireStatus) -> String {
    match (w.ahead, w.behind) {
        (0, 0) => "level with trunk".to_string(),
        (a, 0) => format!("{a} ahead of trunk"),
        (0, b) => format!("{b} behind trunk"),
        (a, b) => format!("{a} ahead, {b} behind trunk"),
    }
}

fn work(w: &WireStatus) -> String {
    match (w.uncommitted, &w.refused) {
        (_, Some(_)) => "GIT REFUSES IT".to_string(),
        (0, None) => "clean".to_string(),
        (n, None) => format!("{n} uncommitted"),
    }
}

fn age(w: &WireStatus) -> String {
    match w.age_days {
        0 => "today".to_string(),
        1 => "1 day old".to_string(),
        n => format!("{n} days old"),
    }
}

/// `text`, cut at a word near `limit` characters.
fn cut(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let short: String = text.chars().take(limit).collect();
    format!("{}...", short.rsplit_once(' ').map_or(short.as_str(), |(start, _)| start))
}

/// What needs doing about a wire, a line each.
fn needs(w: &WireStatus) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(why) = &w.refused {
        out.push(why.clone());
    }
    if let Some(r) = w.ready.as_ref().filter(|_| !w.landed) {
        let note = if r.note.is_empty() { String::new() } else { format!(" ({})", cut(&r.note, 80)) };
        out.push(match r.changed {
            true => format!("Marked ready{note} and changed since: `xt wire ready` again, or `xt wire ready --clear`."),
            false => format!("Marked ready{note}: new work goes in a new wire (`xt wire new <name> --from {}`).", w.name),
        });
    }
    for (other, files) in &w.overlaps {
        out.push(format!("Changes some of the same files as ready wire {other}: {}.", crate::checks::name_some(files, 2)));
    }
    if let Some(n) = w.seed_changed.filter(|n| *n > 0) {
        out.push(format!("{n} changed seeded file(s), which a plug does not land."));
    }
    if !w.seed_missing.is_empty() {
        out.push(format!("Lacks {} path(s) of the seed list. If a build needs them: `xt wire seed`.", w.seed_missing.len()));
    }
    out
}

/// One wire in full: `xt wire show`.
pub fn one(report: &Report, w: &WireStatus) -> String {
    let mut out = format!("Wire {} ({}, {}, {})\n", w.name, work(w), versus(w), age(w));
    out.push_str(&format!("  Folder: {}\n  Branch: {}\n", w.path.display(), w.branch));
    if !w.description.is_empty() {
        out.push_str(&format!("  For: {}\n", w.description));
    }
    if let Some(from) = &w.from {
        out.push_str(&format!("  Started from: {from}\n"));
    }
    if w.landed {
        let goes = if w.queued { "it goes when nothing uses it" } else { "`xt gc --landed` removes it once nothing uses it" };
        out.push_str(&format!("  Landed, and holds nothing else: {goes}.\n"));
    }
    if let Some(by) = &w.in_use_by {
        out.push_str(&format!("  In use: {by}\n"));
    }
    for line in needs(w) {
        out.push_str(&format!("  {line}\n"));
    }
    if let Some(line) = report.already.as_ref().filter(|_| report.here == format!("wire {}", w.name)) {
        out.push_str(&format!("  {line}\n"));
    }
    out
}

/// The names in `wires`, a few of them, and how many more there are.
fn names(wires: &[&WireStatus], limit: usize) -> String {
    let name = |w: &&WireStatus| format!("{}{}", w.name, if w.in_use && !w.in_use_harmless { " (in use)" } else { "" });
    let mut out = wires.iter().take(limit).map(name).collect::<Vec<_>>().join(", ");
    if wires.len() > limit {
        out.push_str(&format!(" and {} more", wires.len() - limit));
    }
    out
}

/// Most wires with work that the main folder's view lists one by one.
const LISTED: usize = 15;

/// `xt status` as an agent needs it at the start and between steps: where it
/// is, what stands in its way, and what waits for it. [`render`] has the rest.
pub fn brief(report: &Report) -> String {
    let mut out = disk_alarm(report);
    if let Some(note) = &report.maintenance { out.push_str(note); out.push('\n'); }
    let me = report.here.strip_prefix("wire ").and_then(|name| report.wires.iter().find(|w| w.name == name));
    match me {
        Some(w) => {
            let landed = match (w.queued, w.landed) {
                (true, _) => ", landed: it goes when nothing uses it, so start the next work in a new wire",
                (_, true) => ", landed: start the next work in a new wire",
                _ => "",
            };
            out.push_str(&format!("You are in: wire {} ({}, {}, {}{landed})\n", w.name, work(w), versus(w), age(w)));
            match w.description.is_empty() {
                false => out.push_str(&format!("  For: {}\n", cut(&w.description, 200))),
                true if w.kind == "wire" => {
                    out.push_str("  Not described yet: `xt wire describe \"<8 to 32 words: what for, what done looks like>\"`.\n")
                }
                true => {}
            }
            for line in needs(w) {
                out.push_str(&format!("  {line}\n"));
            }
            if let Some(line) = &report.already {
                out.push_str(&format!("  {line}\n"));
            }
        }
        None => out.push_str(&format!("You are in: {}. Work goes in a wire: `xt wire new <name>`.\n", report.here)),
    }
    if let Some(line) = &report.main_behind {
        out.push_str(&format!("{line}\n"));
    }
    for line in &report.being_made {
        out.push_str(&format!("{line}\n"));
    }
    let others: Vec<&WireStatus> = report.wires.iter().filter(|w| me.is_none_or(|m| m.name != w.name)).collect();
    let busy = |w: &&WireStatus| w.ahead > 0 || w.uncommitted > 0 || w.refused.is_some() || (w.ready.is_some() && !w.landed);
    let (with_work, idle): (Vec<&WireStatus>, Vec<&WireStatus>) = others.into_iter().partition(busy);
    if me.is_some() {
        if !with_work.is_empty() {
            let each: Vec<String> = with_work
                .iter()
                .take(6)
                .map(|w| format!("{} ({} ahead{})", w.name, w.ahead, if w.ready.is_some() { ", READY" } else { "" }))
                .collect();
            let more = if with_work.len() > 6 { format!(" and {} more", with_work.len() - 6) } else { String::new() };
            out.push_str(&format!("Other wires with commits to land: {}{more}.\n", each.join(", ")));
        }
    } else {
        if !with_work.is_empty() {
            out.push_str(&format!("Wires with work ({}):\n", with_work.len()));
        }
        for w in with_work.iter().take(LISTED) {
            let mark = match &w.ready {
                Some(r) if r.changed => "  READY, CHANGED SINCE".to_string(),
                Some(r) if !r.note.is_empty() => format!("  READY ({})", cut(&r.note, 80)),
                Some(_) => "  READY".to_string(),
                None => String::new(),
            };
            let used = match (w.in_use, w.in_use_harmless) {
                (true, false) => "  IN USE",
                (true, true) => "  OPEN IN A WINDOW",
                _ => "",
            };
            out.push_str(&format!("  {:<26} {:<14} {:<25} {}{used}{mark}\n", w.name, work(w), versus(w), age(w)));
            if let Some(why) = &w.refused {
                out.push_str(&format!("      {why}\n"));
            }
            for (other, files) in &w.overlaps {
                out.push_str(&format!("      same files as ready wire {other}: {}\n", crate::checks::name_some(files, 2)));
            }
        }
        if with_work.len() > LISTED {
            out.push_str(&format!("  and {} more: `xt status --all`\n", with_work.len() - LISTED));
        }
        let (landed, unused): (Vec<&WireStatus>, Vec<&WireStatus>) = idle.into_iter().partition(|w| w.landed);
        if !landed.is_empty() {
            // Without the look, say so; the removal looks for itself.
            let but = match landed.iter().any(|w| w.unchecked) {
                true => "not looked at for uncommitted files; `xt gc --landed` removes those that have none and are not in use",
                false => "`xt gc --landed` removes those not in use",
            };
            out.push_str(&format!("Landed ({}): {} ({but}).\n", landed.len(), names(&landed, 6)));
        }
        if !unused.is_empty() {
            out.push_str(&format!("Without changes ({}): {}.\n", unused.len(), names(&unused, 6)));
        }
        if report.wires.is_empty() {
            out.push_str("No wires yet.\n");
        }
    }
    let now = now_unix();
    if let Some(last) = &report.last_plug {
        // In full when it is this wire's own and something went wrong.
        let own_failure = last.state != "landed" && me.is_some_and(|w| w.name == last.wire);
        let when = crate::checks::ago(now.saturating_sub(last.when_unix));
        out.push_str(&match (own_failure, last.state.as_str()) {
            (true, _) => crate::checks::describe_last(last, &report.last_plug_evidence, now),
            (_, "landed") => format!(
                "Last plug: wire {} landed as {}, {when} ago.\n",
                last.wire,
                &last.commit[..last.commit.len().min(10)]
            ),
            _ => format!("Last plug: wire {} did not land, {when} ago.\n", last.wire),
        });
    }
    match &report.last_trunk_check {
        Some(run) if !run.passed => out.push_str(&crate::trunkcheck::describe(run, now)),
        Some(run) => out.push_str(&format!(
            "Trunk checks passed on {}, {} ago.\n",
            &run.commit[..run.commit.len().min(10)],
            crate::checks::ago(now.saturating_sub(run.when_unix))
        )),
        None => {}
    }
    if let Some(space) = &report.volume {
        for line in crate::volume::status_advice(space) {
            out.push_str(&format!("Disk: {line}\n"));
        }
    }
    if let Some(n) = report.open_tasks.filter(|n| *n > 0) {
        out.push_str(&format!("{n} open task(s): `xt task list`.\n"));
    }
    if let Some(u) = &report.update_available {
        out.push_str(&format!("Update: Crosstalk {} is available (running {}): `xt update`.\n", u.latest, u.current));
    }
    out
}

/// The whole short view: [`brief`], and the queues and locks while there are any.
pub fn short(repo: &Repo, cwd: &Path, quick: bool) -> Result<String> {
    let mut out = brief(&gather_brief(repo, cwd, quick)?);
    out.push_str(&crate::slots::describe(repo));
    out.push_str(&crate::plug::describe_queue(repo, false));
    out.push_str(&crate::slots::describe_locks(repo));
    out.push_str("More: `xt status --all` (every wire in full, seeds, storage).\n");
    Ok(out)
}

pub fn render(report: &Report, all: bool) -> String {
    let mut out = disk_alarm(report);
    if let Some(note) = &report.maintenance { out.push_str(note); out.push('\n'); }
    out.push_str(match report.tier {
        Tier::Shared => "Storage: SHARED. Wires share blocks with their base.\n",
        Tier::Plain => "Storage: PLAIN. Every wire is a full copy; `xt doctor` explains why.\n",
    });
    out.push_str(&format!("You are in: {}\n", report.here));
    if let Some(line) = &report.already {
        out.push_str(&format!("{line}\n"));
    }
    if let Some(line) = &report.main_behind {
        out.push_str(&format!("{line}\n"));
    }
    for line in &report.being_made {
        out.push_str(&format!("{line}\n"));
    }
    if report.wires.is_empty() {
        out.push_str("No wires yet. `xt wire new <name>` makes one.\n");
    }
    for (depth, w) in grouped(&report.wires) {
        let (work, versus, age) = (work(w), versus(w), age(w));
        let fate = match (w.landed, w.queued, w.removable, &w.ready) {
            (_, true, _, _) => "  landed, goes when nothing uses it",
            (true, _, true, _) => "  landed, removable",
            (true, _, false, _) => "  landed",
            (_, _, _, Some(r)) if r.changed => "  READY, CHANGED SINCE",
            (_, _, _, Some(_)) => "  READY",
            _ => "",
        };
        // Lanes sit under the wire they came from.
        let indent = "  ".repeat(depth);
        let name = format!("{indent}{}", w.name);
        out.push_str(&format!(
            "  {:<26} {:<16} {:<26} {:<11}{}{}{}{}\n",
            name,
            work,
            versus,
            age,
            w.owns.map(|b| format!("  owns {}", crate::repo::human(b))).unwrap_or_default(),
            match (w.in_use, w.in_use_harmless) {
                (true, true) => "  OPEN IN A WINDOW",
                (true, false) => "  IN USE",
                _ => "",
            },
            match (&w.from, w.kind) {
                (Some(from), _) => format!("  (from {from})"),
                (None, "adopted") => "  (adopted)".to_string(),
                _ => String::new(),
            },
            fate,
        ));
        for (path, bytes) in &w.scratch {
            let size = match (path.exists(), bytes) {
                (false, _) => "gone".to_string(),
                (true, Some(b)) => crate::repo::human(*b),
                (true, None) => "not measured: `xt du`".to_string(),
            };
            out.push_str(&format!("      {indent}scratch {} ({size})\n", path.display()));
        }
        if let Some(why) = &w.refused {
            out.push_str(&format!("      {indent}{why}\n"));
        }
        if let Some(n) = w.seed_changed.filter(|n| *n > 0) {
            out.push_str(&format!(
                "      {indent}{n} changed seeded file(s). Review with `xt wire drop {} --dry-run` before removal.\n",
                w.name
            ));
        }
        if !w.seed_groups.is_empty() {
            out.push_str(&format!("    Seed groups: {}\n", w.seed_groups.join(", ")));
        }
        if !w.seed_missing.is_empty() {
            out.push_str(&format!(
                "      {indent}lacks files the seed list gives every wire: {}. `xt wire seed --wire {}` brings them.\n",
                crate::checks::name_some(&w.seed_missing, 3),
                w.name
            ));
        }
        if let Some(r) = w.ready.as_ref().filter(|_| !w.landed) {
            let when = crate::checks::ago(now_unix().saturating_sub(r.at_unix));
            let note = if r.note.is_empty() { String::new() } else { format!(": {}", r.note) };
            out.push_str(&match r.changed {
                false => format!(
                    "      {indent}marked ready {when} ago{note}. New work goes in a new wire (`xt wire new <name> --from {}`).\n",
                    w.name
                ),
                true => format!(
                    "      {indent}marked ready {when} ago{note}, and changed since: mark it again (`xt wire ready`) or \
                     take the mark off (`xt wire ready --clear`).\n"
                ),
            });
        }
        for (other, files) in &w.overlaps {
            out.push_str(&format!(
                "      {indent}changes some of the same files as ready wire {other}: {}. From {}, `xt plug --dry-run \
                 --with {other} --run-checks` tries the two together.\n",
                crate::checks::name_some(files, 3),
                w.name
            ));
        }
        // Who holds it, so that a leftover can be told from live work.
        if w.in_use {
            for h in w.holders.iter().take(3) {
                out.push_str(&format!("      {}\n", h.describe()));
            }
            match w.holders.len() {
                0 => out.push_str(&format!("      {}\n", w.in_use_by.as_deref().unwrap_or(""))),
                n if n > 3 => out.push_str(&format!("      and {} more (`xt wire drop {} --dry-run` lists them)\n", n - 3, w.name)),
                _ => {}
            }
            if w.holders.iter().any(|h| h.stoppable) {
                out.push_str(&format!(
                    "      Some of these were started by something that has ended: `xt wire drop {} --stop-orphans` stops them.\n",
                    w.name
                ));
            }
        }
    }
    if let Some(when) = report.measured_unix {
        out.push_str(&format!(
            "What each wire owns is as `xt du` measured it {} ago.\n",
            crate::checks::ago(now_unix().saturating_sub(when))
        ));
    }
    let groups: Vec<&str> = report
        .wires
        .iter()
        .filter(|w| report.wires.iter().any(|c| c.from.as_deref() == Some(w.name.as_str()) && c.name != w.name))
        .map(|w| w.name.as_str())
        .collect();
    if !groups.is_empty() {
        out.push_str(&format!(
            "Lane groups: {}. `xt wire drop <wire> --group` removes one, lanes first.\n",
            groups.join(", ")
        ));
    }
    if let Some(seed) = &report.seed {
        out.push_str(&format!("Seed list (files Git ignores that every wire gets): {seed}.\n"));
    }
    let removable = report.wires.iter().filter(|w| w.landed && w.removable && !w.queued).count();
    if removable > 0 {
        out.push_str(&format!(
            "{removable} wire(s) have landed and hold nothing else: `xt gc --landed` removes them.\n"
        ));
    }
    if let Some(last) = &report.last_plug {
        out.push_str(&crate::checks::describe_last(last, &report.last_plug_evidence, now_unix()));
    }
    match (&report.last_trunk_check, report.trunk_checks) {
        (Some(run), _) => out.push_str(&crate::trunkcheck::describe(run, now_unix())),
        (None, true) => out.push_str("Trunk checks: configured, not run yet. `xt check` runs them.\n"),
        (None, false) => {}
    }
    out.push_str(&format!("{}\n", report.storage));
    if let Some(space) = &report.volume {
        for line in crate::volume::status_advice(space) {
            out.push_str(&format!("Disk: {line}\n"));
        }
        let now = now_unix();
        let fresh_du = report.largest_measured_unix.is_some_and(|t| now.saturating_sub(t) < 86_400);
        if space.needs_room() || (space.short() && fresh_du && !report.largest.is_empty()) {
            match report.largest.is_empty() {
                true => out.push_str("Disk: `xt du` measures what each wire and Crosstalk folder holds; status then names the largest.\n"),
                false => {
                    let when = match report.largest_measured_unix {
                        Some(t) => {
                            let age = now.saturating_sub(t);
                            let ago = crate::checks::ago(age);
                            match age >= 86_400 {
                                true => format!(" (measured {ago} ago; `xt du` refreshes)"),
                                false => format!(" (measured {ago} ago)"),
                            }
                        }
                        None => String::new(),
                    };
                    out.push_str(&format!(
                        "Disk: largest{when}: {}.\n",
                        report
                            .largest
                            .iter()
                            .map(|(what, b)| format!("{what} {}", crate::repo::human(*b)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            }
        }
    }
    if let Some(u) = &report.update_available {
        let link = if u.url.is_empty() { String::new() } else { format!("; {}", u.url) };
        out.push_str(&format!(
            "Update: Crosstalk {} is available (running {}{link}). Run `xt update` to upgrade in place.\n",
            u.latest, u.current
        ));
    }
    if report.open_tasks == Some(0) {
        out.push_str(
            "No open tasks. Working to a written plan? File its pieces with `xt task add \"<title>\"`, or all at once with `xt task import <plan.md>`.\n",
        );
    }
    if !report.others.is_empty() {
        if all {
            out.push_str("Other worktrees, not managed by Crosstalk:\n");
            for w in &report.others {
                out.push_str(&format!("  {:<34} {}\n", w.name, w.branch));
            }
        } else {
            out.push_str(&format!(
                "{} other worktree(s) not managed by Crosstalk (`xt status --all` lists them).\n",
                report.others.len()
            ));
        }
    }
    out
}
