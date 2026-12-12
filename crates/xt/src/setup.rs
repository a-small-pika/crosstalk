//! Choosing which folders to link from the repository's history, and wiring
//! agents up to Crosstalk.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::git::git;
use crate::hook;
use crate::repo::Repo;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// One folder link: fastest, but search and edit tools do not look inside.
    FolderLink,
    /// Hard links: ordinary paths, read-only until `xt own`.
    HardLinks,
    /// Real, writable clones.
    Real,
}

pub struct Choice {
    pub folder: String,
    pub files: usize,
    /// Share of recent commits that touched the folder, in percent.
    pub touched: f64,
    pub kind: Kind,
}

/// Decide per top-level folder from its size and how often recent commits
/// touch it. Very large folders become one folder link, because creating an
/// entry per file is what makes a wire slow. Folders edited often stay real,
/// so formatters and generators just work. Everything else is hard-linked:
/// visible to every tool, costing no space, read-only until owned.
pub fn choose_links(repo: &Repo) -> Result<Vec<Choice>> {
    const RECENT_COMMITS: &str = "-400";
    const HOT_PERCENT: f64 = 10.0;
    const HUGE_FILES: usize = 5_000;

    let mut files: BTreeMap<String, usize> = BTreeMap::new();
    for path in git(&repo.main, ["ls-tree", "-r", "--name-only", "HEAD"])?.lines() {
        if let Some((top, _)) = path.split_once('/') {
            *files.entry(top.to_string()).or_default() += 1;
        }
    }
    let log = git(&repo.main, ["log", RECENT_COMMITS, "--name-only", "--format=format:@@"])?;
    let mut commits = 0usize;
    let mut touched: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen: Vec<String> = Vec::new();
    for line in log.lines().chain(std::iter::once("@@")) {
        if line == "@@" {
            for top in seen.drain(..) {
                *touched.entry(top).or_default() += 1;
            }
            commits += 1;
        } else if let Some((top, _)) = line.split_once('/') {
            if !seen.iter().any(|s| s == top) {
                seen.push(top.to_string());
            }
        }
    }
    let commits = commits.saturating_sub(1).max(1) as f64;
    let mut out: Vec<Choice> = files
        .into_iter()
        .filter(|(folder, _)| !folder.starts_with('.'))
        .map(|(folder, count)| {
            let share = 100.0 * touched.get(&folder).copied().unwrap_or(0) as f64 / commits;
            let kind = if count > HUGE_FILES {
                Kind::FolderLink
            } else if share >= HOT_PERCENT {
                Kind::Real
            } else {
                Kind::HardLinks
            };
            Choice { kind, folder, files: count, touched: share }
        })
        .collect();
    out.sort_by_key(|e| std::cmp::Reverse(e.files));
    Ok(out)
}

/// Whether a program could create `path` in a wire, given the owned paths: one
/// of them names it, or makes the folder it sits in real. Owning
/// `projects/*/.cache` makes `projects` and every folder in it real, so
/// `projects/demo/out.bin` can be written as well.
fn writable_by(owned: &[String], path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let folder = &parts[..parts.len().saturating_sub(1)];
    owned.iter().any(|pattern| {
        let pattern = pattern.strip_suffix("/**").unwrap_or(pattern);
        if crate::checks::matches(pattern, path) {
            return true;
        }
        let pattern: Vec<&str> = pattern.split('/').filter(|p| !p.is_empty()).collect();
        !folder.is_empty()
            && folder.len() < pattern.len()
            && folder.iter().zip(&pattern).all(|(name, part)| crate::checks::name_matches(part.as_bytes(), name.as_bytes()))
    })
}

/// Notes on linked folders that programs write into. Files Git ignores
/// inside such a folder in the main checkout are output some program left
/// there, and in a wire the same write is refused, because the folder is a
/// link to the protected base. Paths the repository already lists as owned
/// are left out.
pub fn written_in_links(repo: &Repo) -> Vec<String> {
    let folders: Vec<String> = match repo.cfg.linked.iter().any(|l| l == "*") {
        false => repo.cfg.linked.clone(),
        true => fs::read_dir(&repo.main)
            .map(|dir| {
                dir.flatten()
                    .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| !name.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default(),
    };
    let covered = |path: &str| writable_by(&repo.cfg.owned, path);
    let literal: [(&str, &std::ffi::OsStr); 1] = [("GIT_LITERAL_PATHSPECS", std::ffi::OsStr::new("1"))];
    let mut notes = Vec::new();
    for folder in folders {
        if !repo.main.join(&folder).is_dir() {
            continue;
        }
        let args = ["ls-files", "--others", "--ignored", "--exclude-standard", "--directory", "-z", "--", folder.as_str()];
        let Ok(out) = crate::git::git_env(&repo.main, args, &literal) else { continue };
        let found: Vec<&str> =
            out.split('\0').map(|p| p.trim_end_matches('/')).filter(|p| !p.is_empty() && !covered(p)).collect();
        if found.is_empty() {
            continue;
        }
        // `projects/demo/.cache` suggests `projects/*/.cache`: the same place in
        // every folder beside it. The shape most of the paths share is the
        // one worth suggesting.
        let shape = |path: &str| {
            let parts: Vec<&str> = path.split('/').collect();
            match parts.len() {
                n if n >= 3 => format!("{}/*/{}", parts[0], parts[2..].join("/")),
                _ => path.to_string(),
            }
        };
        let mut shapes: BTreeMap<String, (usize, &str)> = BTreeMap::new();
        for path in &found {
            shapes.entry(shape(path)).or_insert((0, path)).0 += 1;
        }
        let (pattern, (shared_by, example)) = shapes.iter().max_by_key(|(_, (count, _))| *count).unwrap();
        let more = match found.len() {
            1 => String::new(),
            n => format!(" and {} more", n - 1),
        };
        // Paths with nothing in common are more likely files somebody keeps
        // there than the output of a program: no pattern to suggest.
        let fix = match *shared_by > 1 || found.len() == 1 {
            true => format!("`xt init --own \"{pattern}\"` makes such a path real"),
            false => "`xt init --own \"<path>\"` makes a path real".to_string(),
        };
        notes.push(format!(
            "programs write inside the linked folder `{folder}`: the main folder has {example}{more} there, which Git ignores. \
             In a wire that write is refused until the path is owned. {fix} in every new wire and in the gate lane."
        ));
    }
    notes
}

fn read_json(path: &Path) -> Result<Value> {
    match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => {
            serde_json::from_str(&text).with_context(|| format!("{} is not valid JSON", path.display()))
        }
        _ => Ok(json!({})),
    }
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::repo::atomic_write(path, serde_json::to_string_pretty(value)? + "\n")?;
    Ok(())
}

/// Antigravity loads plugins from `.agents/plugins/<name>/` in the workspace;
/// this one only starts the MCP server.
pub const ANTIGRAVITY_MANIFEST: &str = ".agents/plugins/crosstalk/plugin.json";
pub const ANTIGRAVITY_MCP: &str = ".agents/plugins/crosstalk/mcp_config.json";

/// Merge Crosstalk's current hooks for `exe` into a Claude Code settings file,
/// replacing earlier Crosstalk hook entries while preserving all other hooks.
/// Returns `true` when the file was created or changed.
fn sync_hooks_file(path: &Path, exe: &str) -> Result<bool> {
    let before = fs::read_to_string(path).ok();
    let mut settings = read_json(path)?;
    let wanted = hook::hooks_json(exe);
    let hooks = settings
        .as_object_mut()
        .context("settings file is not a JSON object")?
        .entry("hooks")
        .or_insert_with(|| json!({}));
    for (event, entries) in wanted.as_object().unwrap() {
        let list = hooks
            .as_object_mut()
            .context("`hooks` is not a JSON object")?
            .entry(event.clone())
            .or_insert_with(|| json!([]));
        let list = list.as_array_mut().context("a hook list is not an array")?;
        // Replace earlier Crosstalk entries, also those of an xt that has
        // moved since; leave everyone else's alone.
        list.retain(|e| !e.to_string().contains(exe) && !hook::is_xt_hook_entry(e));
        list.extend(entries.as_array().unwrap().iter().cloned());
    }
    let rendered = serde_json::to_string_pretty(&settings)? + "\n";
    if before.as_deref() == Some(rendered.as_str()) {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::repo::atomic_write(path, rendered)?;
    Ok(true)
}

/// Whether `path` holds Crosstalk's exact current hooks for `exe`.
fn hooks_file_matches(path: &Path, exe: &str) -> bool {
    let Ok(before) = fs::read_to_string(path) else { return false };
    let Ok(mut settings) = serde_json::from_str::<Value>(&before) else { return false };
    let wanted = hook::hooks_json(exe);
    let Some(hooks) = settings.as_object_mut().and_then(|o| o.get_mut("hooks")).and_then(|h| h.as_object_mut()) else {
        return false;
    };
    for (event, entries) in wanted.as_object().unwrap() {
        let Some(list) = hooks.get_mut(event).and_then(|v| v.as_array_mut()) else { return false };
        let expected = entries.as_array().unwrap();
        let xt_entries: Vec<&Value> = list.iter().filter(|e| e.to_string().contains(exe) || hook::is_xt_hook_entry(e)).collect();
        if xt_entries.len() != expected.len() || xt_entries.iter().zip(expected).any(|(a, b)| *a != b) {
            return false;
        }
    }
    true
}

/// Connect Claude Code (hooks and MCP), Antigravity (MCP) and any AGENTS.md
/// reader to Crosstalk. Returns the files written.
pub fn install_agents(
    repo: &Repo,
    shared: bool,
    mcp_entry: bool,
    antigravity: bool,
    instructions: bool,
) -> Result<Vec<String>> {
    install_integrations(repo, !shared, shared, mcp_entry, antigravity, instructions)
}

fn install_integrations(
    repo: &Repo, local: bool, shared: bool, mcp_entry: bool, antigravity: bool, instructions: bool,
) -> Result<Vec<String>> {
    let mut written = Vec::new();
    let exe = std::env::current_exe()?.to_string_lossy().replace('\\', "/");

    // 1. Claude Code hooks.
    for (enabled, file) in [(local, "settings.local.json"), (shared, "settings.json")] {
        if enabled {
            let settings_path = repo.main.join(".claude").join(file);
            sync_hooks_file(&settings_path, &exe)?;
            written.push(settings_path.display().to_string());
        }
    }
    if local {
        // Local settings must never show up as an uncommitted file in a wire.
        let probe = ".claude/settings.local.json";
        if !crate::git::git_ok(&repo.main, ["check-ignore", "-q", "--", probe]) {
            let exclude = repo.common.join("info").join("exclude");
            fs::create_dir_all(exclude.parent().unwrap())?;
            let mut text = fs::read_to_string(&exclude).unwrap_or_default();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("/.claude/settings.local.json\n");
            crate::repo::atomic_write(&exclude, text)?;
        }
    }

    // 2. MCP server.
    let mcp_path = repo.main.join(".mcp.json");
    if mcp_entry {
        let mut mcp = read_json(&mcp_path)?;
        mcp.as_object_mut()
            .context(".mcp.json is not a JSON object")?
            .entry("mcpServers")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("`mcpServers` is not a JSON object")?
            .insert("crosstalk".into(), json!({ "command": exe, "args": ["mcp"] }));
        write_json(&mcp_path, &mcp)?;
        written.push(mcp_path.display().to_string());
    }
    // 2b. Antigravity's plugin. Added only when asked for; once it is there,
    //     every install brings it up to date. Antigravity does not say which
    //     folder it starts the server in, so the server is told the
    //     repository and uses the session's folder only when it is inside it.
    let plugin_mcp = repo.main.join(ANTIGRAVITY_MCP);
    if antigravity || plugin_mcp.is_file() {
        let main = repo.main.to_string_lossy().replace('\\', "/");
        let manifest = repo.main.join(ANTIGRAVITY_MANIFEST);
        write_json(&manifest, &json!({ "name": "crosstalk" }))?;
        write_json(
            &plugin_mcp,
            &json!({ "mcpServers": { "crosstalk": { "command": exe, "args": ["mcp", "--repo", main] } } }),
        )?;
        for rel in [ANTIGRAVITY_MANIFEST, ANTIGRAVITY_MCP] {
            crate::wire::ignore_locally(repo, rel)?;
        }
        written.push(manifest.display().to_string());
        written.push(plugin_mcp.display().to_string());
    }
    // 3. Instructions any agent reads. Added only when asked for; once the
    //    section is there, every install brings it up to date.
    let agents_path = repo.main.join("AGENTS.md");
    let existing = fs::read_to_string(&agents_path).unwrap_or_default();
    let previous = section_range(&existing).map(|_| existing.as_bytes());
    if instructions || previous.is_some() {
        let text = with_section(&existing, &hook::agents_md_for(Some(repo)));
        if text != existing {
            crate::repo::atomic_write(&agents_path, text)?;
            written.push(agents_path.display().to_string());
        }
    }

    // 4. Wires that already exist get the updated agent files and local Claude
    //    Code hooks in place, so no existing wire stays stuck on an old version
    //    of xt or misses newly added hooks. Tracked files are never touched.
    for rec in repo.records() {
        if rec.removing.is_none() && rec.path.is_dir() {
            for rel in crate::wire::carry_agent_files(repo, &rec.path, true, previous)? {
                written.push(rec.path.join(rel).display().to_string());
            }
            if local {
                let rel = ".claude/settings.local.json";
                let tracked = !git(&rec.path, ["ls-files", "--", rel])?.is_empty();
                if !tracked {
                    let wire_settings = rec.path.join(".claude").join("settings.local.json");
                    if sync_hooks_file(&wire_settings, &exe)? {
                        written.push(wire_settings.display().to_string());
                    }
                }
            }
        }
    }
    // 5. Keep the Rust compile-cache wrapper pointed at this xt executable.
    crate::rustcache::ensure(repo);
    Ok(written)
}

/// Refresh only the agent integrations already installed in `repo` (local or
/// shared hooks, `.mcp.json`, Antigravity plugin, `AGENTS.md` section, and
/// Rust cache wrapper) and propagate updates to every existing wire in place,
/// without turning on integrations the owner never asked for or touching work.
pub fn refresh_installed(repo: &Repo) -> Result<Vec<String>> {
    let local_hooks = repo.main.join(".claude").join("settings.local.json");
    let shared_hooks = repo.main.join(".claude").join("settings.json");
    let has_local = has_xt_hooks(&local_hooks);
    let has_shared = has_xt_hooks(&shared_hooks);
    let mcp_path = repo.main.join(".mcp.json");
    let has_mcp = fs::read_to_string(&mcp_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|v| v["mcpServers"]["crosstalk"].is_object());
    let has_antigravity = repo.main.join(ANTIGRAVITY_MCP).is_file();
    let existing_agents = fs::read_to_string(repo.main.join("AGENTS.md")).unwrap_or_default();
    let has_instructions = section_range(&existing_agents).is_some();

    if !has_local && !has_shared && !has_mcp && !has_antigravity && !has_instructions {
        crate::rustcache::ensure(repo);
        return Ok(Vec::new());
    }
    install_integrations(repo, has_local, has_shared, has_mcp, has_antigravity, has_instructions)
}

fn has_xt_hooks(path: &Path) -> bool {
    let Ok(settings) = read_json(path) else { return false };
    settings["hooks"].as_object().is_some_and(|hooks| {
        hooks.values().filter_map(Value::as_array).flatten().any(hook::is_xt_hook_entry)
    })
}

/// Names of existing wires whose `.claude/settings.local.json` hooks do not
/// match the running `xt` executable (e.g. missing newly added hooks or still
/// pointing at an older `xt` location).
pub fn stale_wire_hooks(repo: &Repo) -> Vec<String> {
    if !has_xt_hooks(&repo.main.join(".claude").join("settings.local.json")) {
        return Vec::new();
    }
    let Ok(exe) = std::env::current_exe() else { return Vec::new() };
    let exe = exe.to_string_lossy().replace('\\', "/");
    let mut stale = Vec::new();
    for rec in repo.records() {
        if rec.removing.is_some() || !rec.path.is_dir() {
            continue;
        }
        let wire_settings = rec.path.join(".claude").join("settings.local.json");
        if !hooks_file_matches(&wire_settings, &exe) {
            stale.push(rec.name);
        }
    }
    stale
}

/// Where the section `xt` wrote sits in an AGENTS.md: from its heading to the
/// next heading of the same or a higher level, in bytes.
fn section_range(text: &str) -> Option<(usize, usize)> {
    let mut at = 0;
    let mut start = None;
    for line in text.split_inclusive('\n') {
        match start {
            None if line.trim_end() == hook::AGENTS_HEADING => start = Some(at),
            Some(s) if line.starts_with("# ") || line.starts_with("## ") => return Some((s, at)),
            _ => {}
        }
        at += line.len();
    }
    start.map(|s| (s, text.len()))
}

/// `existing` with the Crosstalk section replaced where it stands, or added
/// at the end. Everything else in the file is left as it is.
pub fn with_section(existing: &str, section: &str) -> String {
    match section_range(existing) {
        Some((start, end)) => {
            let mut text = existing[..start].to_string();
            text.push_str(section);
            if end < existing.len() {
                text.push('\n');
                text.push_str(&existing[end..]);
            }
            text
        }
        None => {
            let mut text = existing.to_string();
            if !text.is_empty() && !text.ends_with("\n\n") {
                text.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
            }
            text.push_str(section);
            text
        }
    }
}

/// Whether this repository's AGENTS.md holds an out-of-date Crosstalk section.
pub fn instructions_are_stale(repo: &Repo) -> bool {
    let existing = fs::read_to_string(repo.main.join("AGENTS.md")).unwrap_or_default();
    section_range(&existing).is_some() && with_section(&existing, &hook::agents_md_for(Some(repo))) != existing
}

/// Whether this repository's AGENTS.md already carries Crosstalk's current
/// section, so `SessionStart` can send dynamic state only instead of repeating
/// the static rules.
pub fn has_current_instructions(repo: &Repo) -> bool {
    let existing = fs::read_to_string(repo.main.join("AGENTS.md")).unwrap_or_default();
    section_range(&existing).is_some() && with_section(&existing, &hook::agents_md_for(Some(repo))) == existing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agents_section_is_added_once_and_replaced_in_place() {
        let section = hook::agents_md();
        // Added after what is already there.
        let added = with_section("# Project\n\nHouse rules.\n", section);
        assert!(added.starts_with("# Project\n\nHouse rules.\n\n## Working in this repository (Crosstalk)\n"));
        assert_eq!(with_section(&added, section), added, "installing twice changes nothing");

        // An older copy is replaced; text before and after it is kept.
        let old = "# Project\n\n## Working in this repository (Crosstalk)\n\n- an old rule\n\n## Style\n\nTabs.\n";
        let new = with_section(old, section);
        assert!(!new.contains("an old rule") && new.contains(section.trim_end()));
        assert!(new.starts_with("# Project\n\n## Working") && new.ends_with("\n\n## Style\n\nTabs.\n"), "{new}");
        assert_eq!(new.matches("(Crosstalk)").count(), 1);
        assert_eq!(with_section(&new, section), new);

        // The section's own sub-headings do not end it.
        assert_eq!(section_range(section), Some((0, section.len())));
    }

    #[test]
    fn an_owned_path_also_covers_what_sits_beside_it() {
        let owned = vec!["projects/*/.cache".to_string(), "docs/out/**".to_string()];
        assert!(writable_by(&owned, "projects/demo/.cache"));
        assert!(writable_by(&owned, "projects/demo/game.exe"), "the project's folder is real");
        assert!(writable_by(&owned, "projects/scratch"), "and so is `projects`");
        assert!(!writable_by(&owned, "projects/demo/sub/cache"), "a folder below it is still a link");
        assert!(writable_by(&owned, "docs/out/a/b.txt"));
        assert!(!writable_by(&owned, "docs/notes/a.txt"));
        assert!(!writable_by(&[], "projects/demo/.cache"));
    }
}
