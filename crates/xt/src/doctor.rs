//! `xt doctor`: what storage tier this repository gets, and why.

use anyhow::Result;
use std::path::Path;

use crate::fsclone::volume_info;
use crate::git::{git, worktrees};
use crate::checks;
use crate::repo::{human, now_unix, Repo, Tier};

/// Checks that take less than this in all prove little about a large change.
const THIN_SECONDS: u64 = 10;

fn tool_version(tool: &str) -> String {
    crate::procs::command(tool)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").trim().to_string())
        .unwrap_or_else(|| "not found".into())
}

fn describe(label: &str, path: &Path) {
    match volume_info(path) {
        Ok(v) => println!(
            "  {label:<12} {}  [{} on {}, {} free, block sharing: {}]",
            path.display(),
            v.fs_name,
            v.root.display(),
            human(v.free),
            if v.supports_clone { "yes" } else { "no" }
        ),
        Err(e) => println!("  {label:<12} {}  [unreadable: {e}]", path.display()),
    }
}

pub fn run(repo: &Repo) -> Result<()> {
    let update_notice = crate::update::available();
    println!("Repository   {}", repo.main.display());
    println!(
        "Version      xt {}{}",
        env!("CARGO_PKG_VERSION"),
        match &update_notice {
            Some(u) => format!("  [{} available; run `xt update`]", u.latest),
            None => String::new(),
        }
    );
    println!("Set up       {}", if repo.initialised { "yes" } else { "no (run `xt init`)" });
    println!("Tools        {} | claude {}", tool_version("git"), tool_version("claude"));
    if repo.initialised {
        match repo.cfg.trunk_branch.as_str() {
            "" => println!("Trunk branch not recorded yet; the next plug records the branch the main folder is on"),
            b => println!("Trunk branch {b}"),
        }
    }
    println!("Folders");
    describe("main", &repo.main);
    describe("wires", &repo.cfg.wires_root);
    describe("crosstalk", &repo.cfg.xt_dir);
    match &repo.cfg.cache_dir {
        Some(dir) => describe("caches", dir),
        None => println!("  {:<12} where the machine keeps them", "caches"),
    }

    if let Some(file) = &repo.cfg.volume_file {
        match crate::volume::sizes(file) {
            Ok((on_host, capacity)) => println!(
                "Volume file  {}  [{} on the host disk, capacity {}]",
                file.display(),
                human(on_host),
                human(capacity)
            ),
            Err(e) => println!("Volume file  {}  [unreadable: {e}]", file.display()),
        }
    }
    match repo.tier() {
        Tier::Shared => println!("Storage      SHARED: wires share blocks with their base."),
        Tier::Plain => {
            println!("Storage      PLAIN: every wire is a full copy.");
            println!("             Block sharing needs wires and Crosstalk's folder on one");
            println!("             volume that supports it (ReFS Dev Drive, APFS, Btrfs, XFS).");
        }
    }

    let mut notes = Vec::new();
    // The volume the wires are on is what stops work when it fills, whatever
    // the other disks have.
    if repo.initialised {
        if let Some(space) = crate::volume::space(repo) {
            println!(
                "Wires' disk  {}  [{} free of {}; warns below {}]",
                space.root.display(),
                human(space.free),
                human(space.total),
                human(space.minimum)
            );
            println!("{}", crate::storage::brief(repo));
            println!("Inspect xt gc --dry-run and xt gc --dry-run --reclaim. {}", crate::storage::SCRATCH_HELP);
            notes.extend(crate::volume::advice(&space));
        }
    }
    // Git refuses a worktree another account owns: one made from a session
    // run as administrator is given back here, any other is named.
    if repo.initialised {
        let main = crate::procs::fold(&repo.main);
        let (mut given, mut left) = (0, 0);
        for w in crate::git::worktrees(&repo.main).unwrap_or_default() {
            if crate::procs::fold(&w.path) == main || !w.path.exists() {
                continue;
            }
            let done = crate::owner::repair(&w.path);
            given += done.fixed.len() + done.rebuilt.len();
            left += usize::from(!done.whole());
            if let Some(line) = crate::owner::describe(&w.path, &done) {
                let mut chars = line.chars();
                let first = chars.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
                notes.push(format!("{first}{}.", chars.as_str()));
            }
        }
        match (given, left) {
            (0, 0) => println!("Owners       every wire and build slot is this account's"),
            (n, 0) => println!("Owners       gave {n} place(s) of wires or build slots back to this account (see below)"),
            (_, n) => println!("Owners       Git refuses {n} wire(s) or build slot(s) another account owns (see below)"),
        }
    }
    // A volume that grows as it is used lives in a file on another disk, and
    // can only grow while that disk has room.
    if let Some(file) = &repo.cfg.volume_file {
        let host_free = file.parent().and_then(|dir| volume_info(dir).ok()).map(|v| v.free);
        if let (Ok((on_host, capacity)), Some(host_free)) = (crate::volume::sizes(file), host_free) {
            let can_grow = capacity.saturating_sub(on_host);
            if host_free < can_grow {
                notes.push(format!(
                    "The volume file may grow by another {}, but the disk it is on has {} free. Writes to the volume will fail when that disk is full, before the volume is.",
                    human(can_grow),
                    human(host_free)
                ));
            }
        }
    }
    if repo.initialised {
        // What a landing proves, and when that was last put to the test.
        let record = checks::records(repo);
        let last_landing = record.iter().rev().find(|r| r.state == "landed");
        let last_run = |command: &str| {
            record.iter().rev().find_map(|r| r.checks.iter().find(|c| c.command == command).map(|c| (r.when_unix, c.clone())))
        };
        match repo.cfg.checks.is_empty() {
            true => println!("Checks       none"),
            false => println!("Checks"),
        }
        for check in &repo.cfg.checks {
            let ran = match last_run(&check.run) {
                Some((when, run)) => format!(
                    "last run {} ago: {} in {} s",
                    checks::ago(now_unix().saturating_sub(when)),
                    if run.passed { "passed" } else { "FAILED" },
                    run.seconds
                ),
                None => "not run yet".to_string(),
            };
            println!("  {}  [{ran}]", check.describe());
        }
        if repo.cfg.checks.is_empty() {
            notes.push(
                "No checks are configured: a plug lands whenever it merges cleanly, and a landing proves nothing more. `xt init --check \"<command>\"` adds one."
                    .to_string(),
            );
        } else if let Some(last) = last_landing {
            let seconds: u64 = last.checks.iter().map(|c| c.seconds).sum();
            if last.checks.is_empty() {
                notes.push(format!(
                    "The last landing (wire {}) ran no check: nothing configured covers what it changed. A check without paths runs on every plug.",
                    last.wire
                ));
            } else if seconds < THIN_SECONDS {
                notes.push(format!(
                    "The last landing's checks took {seconds} s in all. A landing proves only what they test. A heavier check can be limited to the paths it covers with `xt init --check-when \"<paths>\" \"<command>\"`, so that other plugs do not pay for it."
                ));
            }
        }
        // What ships is checked by the trunk checks, if by anything.
        let runs = crate::trunkcheck::records(repo);
        match repo.cfg.trunk_checks.is_empty() {
            true => {
                println!("Trunk checks none");
                notes.push(
                    "No trunk checks: nothing builds what ships, so a break that only a release build sees reaches trunk unnoticed. \
                     `xt init --trunk-check \"<command>\" --trunk-check-every 10` runs one against trunk after every ten landings, in a build slot; `xt check` runs it now."
                        .to_string(),
                );
            }
            false => {
                let every = match repo.cfg.trunk_check_every {
                    0 => "when `xt check` is run".to_string(),
                    n => format!("after every {n} landing(s)"),
                };
                println!("Trunk checks ({every})");
                for check in &repo.cfg.trunk_checks {
                    let last = runs.iter().rev().find_map(|r| {
                        r.checks.iter().find(|c| c.command == check.run).map(|c| (r.when_unix, r.commit.clone(), c.clone()))
                    });
                    let ran = match &last {
                        Some((when, commit, run)) => format!(
                            "last run {} ago on {}: {} in {} s",
                            checks::ago(now_unix().saturating_sub(*when)),
                            &commit[..commit.len().min(10)],
                            if run.passed { "passed" } else { "FAILED" },
                            run.seconds
                        ),
                        None => "not run yet".to_string(),
                    };
                    println!("  {}  [{ran}]", check.describe());
                }
                let max = repo.cfg.trunk_check_max_hours();
                match runs.last() {
                    None => notes.push("The trunk checks have never run: `xt check` runs them now.".to_string()),
                    Some(last) if !last.passed => notes.push(format!(
                        "The last trunk check FAILED on {}: trunk does not build what ships. The logs are named in `xt status`.",
                        &last.commit[..last.commit.len().min(10)]
                    )),
                    Some(last) if now_unix().saturating_sub(last.when_unix) > max * 3600 => notes.push(format!(
                        "The trunk checks last ran {} ago, more than the {max} h this repository allows: `xt check` runs them now.",
                        checks::ago(now_unix().saturating_sub(last.when_unix))
                    )),
                    Some(_) => {}
                }
            }
        }
        if !repo.cfg.owned.is_empty() {
            println!("Owned paths  {}  [real in every new wire and in the gate lane]", repo.cfg.owned.join(", "));
        }
        println!(
            "Landed wires {}",
            match repo.cfg.drop_after_plug {
                true => "removed after their plug, or as soon as nothing uses them",
                false => "kept after their plug",
            }
        );
        if !repo.cfg.drop_after_plug {
            notes.push(
                "Landed wires are kept, with their build output, until someone removes them. `xt init --drop-after-plug on` removes each one after its plug, or as soon as nothing uses it; `xt gc --landed` removes the ones there are now."
                    .to_string(),
            );
        }
        match repo.rust_cache_on() {
            true => {
                let r = crate::rustcache::report(repo);
                let total = r.hits + r.misses;
                println!(
                    "Rust cache   on  [{} compile(s) kept; last 7 days: {}]",
                    r.entries,
                    match total {
                        0 => "nothing compiled through it".to_string(),
                        t => format!("{} of {t} from the cache", r.hits),
                    }
                );
                for (file, named) in crate::rustcache::installed(repo) {
                    match named {
                        Some(exe) if exe.is_file() => {}
                        Some(exe) => notes.push(format!(
                            "{} names {}, which is not there any more: `xt init --rust-cache on` writes it again.",
                            file.display(),
                            exe.display()
                        )),
                        None => notes.push(format!(
                            "{} does not send compiles through the cache: `xt init --rust-cache on` writes it.",
                            file.display()
                        )),
                    }
                }
            }
            false => {
                println!("Rust cache   off");
                if repo.main.join("Cargo.lock").is_file() {
                    notes.push(
                        "Every wire compiles its own copy of each crate it builds. `xt init --rust-cache on` shares what one wire compiled with every other, as clones that take no disk."
                            .to_string(),
                    );
                }
            }
        }
        println!(
            "Warm builds  {}",
            match repo.warm_builds_on() {
                true => "on  [`xt build -- cargo ...` from a wire builds in its slot's own folder]",
                false => "off",
            }
        );
        if !repo.warm_builds_on() && repo.main.join("Cargo.lock").is_file() {
            notes.push(
                "A crate a wire edits is compiled in full the first time in that wire: rustc keeps incremental state only in the folder that made it. `xt init --warm-builds on` runs `xt build -- cargo ...` in a folder per build slot that stays warm from build to build."
                    .to_string(),
            );
        }
        if repo.cfg.sccache && crate::slots::on_path("sccache").is_none() {
            notes.push("sccache is asked for (`--sccache on`) but is not on PATH, so builds do not use it.".to_string());
        }
        let shared_target = std::env::var_os("CARGO_TARGET_DIR").map(std::path::PathBuf::from);
        if let Some(dir) = shared_target {
            notes.push(format!(
                "CARGO_TARGET_DIR is set to {} in this environment. Every wire should build into its own `target`: commands xt runs and Claude Code sessions drop it, but other shells do not.",
                dir.display()
            ));
        }
        if !repo.cfg.keep.is_empty() {
            println!(
                "Kept paths   {}  [moved to {} when a wire is removed]",
                repo.cfg.keep.join(", "),
                repo.cfg.xt_dir.join("kept").display()
            );
        }
        if !repo.cfg.seed.is_empty() {
            println!("Seed list    {}", crate::seed::describe_state(repo, crate::seed::state(repo).as_ref()));
        }
        println!("Feedback     {}", crate::feedback::describe(repo));
        if repo.cfg.guard_main {
            println!("Main guard   on  [edits to the main folder are refused even when started in main]");
        }
        let outputs = crate::cargo::goldens(repo);
        if !outputs.is_empty() {
            println!(
                "Build output  [the newest {} of each kind is kept; `xt du` shows the room it takes]",
                repo.cfg.keep_goldens()
            );
        }
        for g in &outputs {
            println!(
                "  saved {} ago {}{}",
                checks::ago(now_unix().saturating_sub(g.saved_unix)),
                match g.from_lane {
                    true => "by a plug, from the gate lane".to_string(),
                    false => format!("by hand, from {}", g.built_at),
                },
                match &g.built_from {
                    Some(commit) => format!(", at commit {}", &commit[..commit.len().min(10)]),
                    None => String::new(),
                }
            );
        }
        notes.extend(crate::setup::written_in_links(repo));
    }
    let count = worktrees(&repo.main)?.len().saturating_sub(1);
    if count > 0 {
        notes.push(format!("{count} worktree(s) exist; `xt wire list` shows which are registered."));
    }
    let local = git(&repo.main, ["config", "--local", "--list"]).unwrap_or_default();
    if local.lines().any(|l| l.starts_with("filter.lfs.")) {
        notes.push("Git LFS is set up in this repository's own config: worktrees that Claude Code creates by itself get pointer files. Wires made by xt are unaffected.".into());
    }
    for h in crate::checks::history(repo) {
        let line = h.describe();
        if !line.is_empty() {
            notes.push(format!("Check `{}`: {line}.", h.command));
        }
    }
    // Pointer files where contents should be: tests that read them fail in
    // ways that do not say why.
    for rec in repo.records().iter().filter(|r| r.path.is_dir()) {
        if let Some(line) = crate::wire::describe_lfs(&crate::wire::lfs_pointers(&rec.path)) {
            notes.push(format!("Wire {}: {line}", rec.name));
        }
    }
    if git(&repo.main, ["rev-parse", "--is-shallow-repository"]).map(|s| s == "true").unwrap_or(false) {
        notes.push("This is a shallow clone, which Crosstalk does not support.".into());
    }
    if repo.cfg.cache_dir.is_none() && repo.cfg.volume_file.is_some() {
        notes.push(format!(
            "Package caches and temporary files stay on the system drive. `xt init --cache-dir {}` moves them to the volume for commands xt runs and for Claude Code sessions.",
            crate::cache::default_dir(&repo.cfg.xt_dir).display()
        ));
    }
    // Inputs a build may need that no wire gets: agents find out by a failed
    // build and copy gigabytes by hand.
    let unseeded_deps = crate::seed::unseeded_deps(repo);
    if !unseeded_deps.is_empty() {
        let flags: Vec<String> = unseeded_deps.iter().take(5).map(|d| format!("--add-seed \"{d}\"")).collect();
        notes.push(format!(
            "Dependency folders Git ignores in the main folder that new wires and the gate lane do not get: {}. To give \
             every wire and build slot block-shared clones instead of installing in each wire, run `xt init {}`.",
            crate::checks::name_some(&unseeded_deps, 5),
            flags.join(" ")
        ));
    }
    let unseeded = crate::seed::unseeded(repo);
    if !unseeded.is_empty() {
        let named: Vec<String> = unseeded
            .iter()
            .take(5)
            .map(|r| {
                let over = if r.files >= crate::seed::UNSEEDED_CAP { "over " } else { "" };
                format!("{} ({over}{} files, {over}{})", r.path, r.files, crate::repo::human(r.bytes))
            })
            .collect();
        notes.push(format!(
            "Other large folders Git ignores in the main folder that new wires do not get, largest first: {}. If a build \
             or test needs one, put it on the seed list, `xt init --add-seed \"<folder>\"`, and every new wire, build \
             slot and gate lane gets clones of it. Caches are left out of this list: folders holding CACHEDIR.TAG and \
             names starting with `.`.",
            named.join("; ")
        ));
    }
    if let Some(u) = &update_notice {
        let link = if u.url.is_empty() { String::new() } else { format!(" ({})", u.url) };
        notes.push(format!(
            "Crosstalk {} is available (running {}){link}. Run `xt update` to upgrade in place without losing work or leaving wires on an older version.",
            u.latest, u.current
        ));
    }
    if crate::setup::instructions_are_stale(repo) {
        notes.push("The Crosstalk section of AGENTS.md was written by an earlier xt; `xt agents install` brings it up to date.".into());
    }
    let stale_hooks = crate::setup::stale_wire_hooks(repo);
    if !stale_hooks.is_empty() {
        notes.push(format!(
            "Wire(s) {} have out-of-date `.claude/settings.local.json` hooks; `xt agents install --refresh` updates every existing wire in place without touching work.",
            crate::checks::name_some(&stale_hooks, 5)
        ));
    }
    if !notes.is_empty() {
        println!("Notes");
        for n in notes {
            println!("  - {n}");
        }
    }
    Ok(())
}
