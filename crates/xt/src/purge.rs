//! Deliberately interactive, repository-scoped cold reset. No force flag.
use crate::{
    cargo, checks, evidence,
    git::{git, git_ok},
    links,
    repo::{Repo, WireRecord},
    slots, storage, tasks, wire,
};
use anyhow::{bail, Context, Result};
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

#[derive(serde::Serialize, Default)]
struct Preview {
    landed: Vec<String>,
    preserved: Vec<String>,
    caches: Vec<(String, PathBuf)>,
    #[serde(skip)]
    tips: std::collections::BTreeMap<String, (u64, String)>,
}

pub(crate) fn eligible(
    repo: &Repo,
    rec: &WireRecord,
    trunk: &str,
    records: &[checks::Record],
    tasks: &[tasks::Task],
) -> Result<String> {
    if rec.adopted
        || rec.removing.is_some()
        || rec.ready.is_some()
        || !rec.path.is_dir()
        || rec.path.ancestors().any(links::is_link)
        || !rec.path.starts_with(&repo.cfg.wires_root)
    {
        bail!("adopted, missing, ready or being removed")
    }
    if tasks.iter().any(|t| t.owner == rec.name && t.is_open()) || !evidence::waiting(repo, &rec.name).is_empty() {
        bail!("open work or pending evidence")
    }
    let head = git(&rec.path, ["rev-parse", "HEAD"])?;
    if git(&rec.path, ["symbolic-ref", "--short", "HEAD"])? != rec.branch.trim_start_matches("refs/heads/") {
        bail!("changed branch")
    }
    // A brand-new wire also starts at trunk. Ancestry alone proves nothing.
    let landed = records.iter().rev().any(|r| {
        r.state == "landed"
            && r.wire == rec.name
            && r.when_unix >= rec.created_unix
            && (head == r.commit || git_ok(&repo.main, ["merge-base", "--is-ancestor", &head, &r.commit]))
    });
    if !landed || !git_ok(&repo.main, ["merge-base", "--is-ancestor", &head, trunk]) {
        bail!("no confirmed landing of current tip")
    }
    if !wire::status(&rec.path, &[])?.trim().is_empty() {
        bail!("uncommitted changes")
    }
    let plan = wire::drop_plan(repo, &rec.name, &wire::DropOptions { scratch: Some(false), ..Default::default() })?;
    if plan.unlanded != 0 || plan.blocked(false) {
        bail!("in use or protected by wire drop checks")
    }
    if plan.ignored.iter().any(|p| !p.replace('\\', "/").starts_with("target/") && p != "target") {
        bail!("unpreserved ignored files. Inspect wire drop --dry-run")
    }
    Ok(head)
}

fn safe_tree(path: &Path) -> bool {
    path.is_dir()
        && !path.ancestors().any(links::is_link)
        && walkdir::WalkDir::new(path)
            .follow_root_links(false)
            .into_iter()
            .all(|entry| entry.is_ok_and(|e| !links::is_link(e.path()) && !e.file_name().eq_ignore_ascii_case(".git")))
}

fn candidates(repo: &Repo) -> Vec<(String, PathBuf)> {
    let mut out = vec![("Rust compile cache".into(), crate::rustcache::folder(repo))];
    let xt = &repo.cfg.xt_dir;
    if repo.cfg.sccache {
        if let Some(dir) = &repo.cfg.cache_dir {
            out.push(("sccache".into(), dir.join("sccache")))
        }
    }
    if let Ok(entries) = fs::read_dir(xt.join("gold/cargo")) {
        for e in entries.flatten() {
            if e.path().join("xt-built-at.txt").is_file() {
                out.push(("saved Cargo output".into(), e.path()))
            }
        }
    }
    let mut roots = vec![
        ("gate".to_string(), cargo::lane_path(repo)),
        ("trunk checks".to_string(), crate::trunkcheck::folder(repo)),
    ];
    if let Ok(entries) = fs::read_dir(xt.join("slots")) {
        for e in entries.flatten() {
            if let Some(i) = crate::warm::slot_index(repo, &e.file_name().to_string_lossy()) {
                if e.path() == crate::warm::folder(repo, i) && crate::warm::registered(repo, i) {
                    roots.push((format!("slot {i}"), e.path()));
                }
            }
        }
    }
    for (name, root) in roots {
        let target = root.join("target");
        if target.is_dir()
            && storage::verified(repo, &root)
            && git(&root, ["ls-files", "--", "target"]).is_ok_and(|s| s.is_empty())
            && (target.join("CACHEDIR.TAG").is_file()
                || crate::landed::profiles(&target).iter().any(|p| p.join(".fingerprint").is_dir()))
        {
            out.push((format!("{name} build cache"), target));
        }
    }
    out.retain(|(_, p)| p.is_dir());
    out.sort();
    out
}

fn preview(repo: &Repo) -> Result<Preview> {
    let mut result = Preview::default();
    let trunk = repo.trunk_commit()?;
    let records = checks::records(repo);
    let tasks = tasks::list(repo)?;
    for r in repo.records() {
        match eligible(repo, &r, &trunk, &records, &tasks) {
            Ok(head) => {
                result.tips.insert(r.name.clone(), (r.created_unix, head));
                result.landed.push(r.name);
            }
            Err(e) => result.preserved.push(format!("{}: {e}", r.name)),
        }
    }
    for (label, path) in candidates(repo) {
        if safe_tree(&path) {
            result.caches.push((label, path))
        } else {
            result.preserved.push(format!("{}: linked or unreadable cache", path.display()))
        }
    }
    Ok(result)
}

fn interactive() -> bool {
    io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && ![
            "CI",
            "XT_MCP_CHILD",
            "CODEX_THREAD_ID",
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
            "XT_AGENT_ID",
            "XT_BUILD_RUN",
            "GEMINI_CLI",
        ]
        .iter()
        .any(|v| std::env::var_os(v).is_some())
        && !crate::procs::agents().iter().any(|a| {
            let n = a.name.to_lowercase();
            ["codex", "claude", "gemini", "opencode", "antigravity", "xt"]
                .iter()
                .any(|s| n.trim_end_matches(".exe") == *s)
        })
}

pub fn run(repo: &Repo, dry: bool, json: bool) -> Result<()> {
    if !dry && (json || !interactive()) {
        bail!("purge is human-only. Use an interactive terminal outside an agent or CI. No pipe, --yes, MCP or XT_OWNER override. Inspect with xt purge --dry-run.")
    }
    if !dry && !crate::repo::same_path(&std::env::current_dir()?, &repo.main) {
        bail!("run purge from the main checkout")
    }
    let view = {
        let _guard = slots::maintenance(repo)?.context("exclusive timing active or waiting")?;
        preview(repo)?
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&view)?);
        return Ok(());
    }
    println!("Cold rebuild preview for {}. Unregistered data, in-progress wires, seeds, package downloads and evidence stay.",repo.main.display());
    for w in &view.landed {
        println!("  Remove landed wire {w}")
    }
    for (label, p) in &view.caches {
        println!("  Clear {label}  {}", p.display())
    }
    for s in &view.preserved {
        println!("  Keep {s}")
    }
    if dry || (view.landed.is_empty() && view.caches.is_empty()) {
        return Ok(());
    }
    let token = format!(
        "PURGE {}",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.subsec_nanos() % 1_000_000
    );
    print!("This deletes the listed data permanently. Type {token} to proceed: ");
    io::stdout().flush()?;
    let mut reply = String::new();
    io::stdin().read_line(&mut reply)?;
    if reply.trim() != token {
        bail!("confirmation did not match. Nothing removed")
    }
    let _barrier = slots::cold_reset(repo)?;
    let _plug = slots::try_named(repo, "plug-queue")?.context("plug active")?;
    let _check = slots::try_named(repo, "trunk-check")?.context("trunk check active")?;
    let _config = slots::try_quiet(repo, "config.edit")?.context("configuration change active")?;
    if !wire::making(repo).is_empty() || !crate::plug::queue(repo).is_empty() {
        bail!("wire creation or plug pending. Retry when idle")
    }
    let now = preview(repo)?;
    if now.tips != view.tips || now.caches != view.caches {
        bail!("scope changed. Preview again")
    }
    for name in &view.landed {
        let _turn = slots::try_quiet(repo, &format!("remove-{}", crate::repo::dir_name(name)))?
            .context("wire removal in progress")?;
        let r = repo.record(name).context("wire no longer exists")?;
        let head = eligible(repo, &r, &repo.trunk_commit()?, &checks::records(repo), &tasks::list(repo)?)?;
        if view.tips.get(name) != Some(&(r.created_unix, head)) {
            bail!("wire changed during purge")
        }
        wire::drop_wire_in_turn(repo, name, &wire::DropOptions::automatic(false))?;
        println!("Removed landed wire {name}");
    }
    let users = wire::Users::look(repo);
    let mut skipped = 0;
    for (label, p) in view.caches {
        if !p.exists() {
            continue;
        }
        if !safe_tree(&p)
            || users.of(&p).is_some()
            || crate::landed::profiles(&p).iter().any(|d| crate::landed::hold_cargo(d).is_none())
        {
            eprintln!("Kept busy or changed {label} at {}", p.display());
            skipped += 1;
            continue;
        }
        fs::remove_dir_all(&p).with_context(|| format!("clearing {}", p.display()))?;
        println!("Cleared {label} at {}", p.display());
    }
    if skipped != 0 {
        bail!("{skipped} cache(s) retained. Retry when idle")
    }
    Ok(())
}
