//! Handlers for Claude Code hooks. Claude sends JSON on stdin. For worktree
//! creation it reads the new folder from the last line of stdout, so every
//! other message goes to stderr.

use anyhow::{Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::checkpoint;
use crate::notes;
use crate::repo::{dir_name, Repo};
use crate::wire;

fn read_input() -> Result<serde_json::Value> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    serde_json::from_str(&text).context("the hook input was not JSON")
}

fn input_cwd(input: &serde_json::Value) -> PathBuf {
    let cwd = input
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    crate::procs::long_name(&cwd).into_owned()
}

/// The model a hook's input names, when it names one: a text, or an object
/// with an `id`.
fn model_of(input: &serde_json::Value) -> Option<String> {
    let m = &input["model"];
    m.as_str().map(String::from).or_else(|| m["id"].as_str().map(String::from)).filter(|m| !m.trim().is_empty())
}

/// Who is behind a hook: its session and transcript come with its input.
fn author_of(repo: &Repo, input: &serde_json::Value, wire: &str) -> crate::ident::Author {
    let given = crate::ident::Given {
        model: model_of(input),
        session: input["session_id"].as_str().map(String::from),
        transcript: input["transcript_path"].as_str().map(String::from),
        fallback_model: Some("Claude Code".into()),
    };
    crate::ident::Author::with(Some(repo), wire, &given)
}

/// `WorktreeCreate`: make a cloned wire and print its path.
pub fn worktree_create() -> Result<()> {
    let input = read_input()?;
    let name = input
        .get("name")
        .and_then(|v| v.as_str())
        .context("the hook input has no `name`")?;
    let repo = Repo::open(&input_cwd(&input))?;

    // Claude reopens a worktree whose name it has seen: hand back the same one.
    let existing = repo.cfg.wires_root.join(dir_name(name));
    if existing.is_dir() {
        eprintln!("crosstalk: reusing wire {name}");
        println!("{}", existing.display());
        return Ok(());
    }
    // Asked for by a session in the main folder; it says what the wire is
    // for itself, once it is in it (the session note asks it to).
    let purpose = wire::Purpose { description: None, author: Some(author_of(&repo, &input, "main")) };
    let made = wire::create(&repo, name, None, false, false, purpose)?;
    let stats = made.record.stats.clone().unwrap_or_default();
    eprintln!(
        "crosstalk: wire {name} ready in {} ms ({} files, {} folders linked)",
        made.record.create_ms.unwrap_or(0),
        stats.files,
        made.record.linked.len()
    );
    println!("{}", made.record.path.display());
    Ok(())
}

/// `WorktreeRemove`: remove the wire unless it still holds work.
pub fn worktree_remove() -> Result<()> {
    let input = read_input()?;
    let path = input
        .get("worktree_path")
        .and_then(|v| v.as_str())
        .context("the hook input has no `worktree_path`")?;
    let start = if Path::new(path).is_dir() { PathBuf::from(path) } else { input_cwd(&input) };
    let repo = Repo::open(&start)?;
    // Step out of the wire, or this process itself would count as using it.
    let _ = std::env::set_current_dir(&repo.main);
    match wire::drop_wire(&repo, path, false) {
        Ok(d) => eprintln!("crosstalk: removed {}", d.path.display()),
        // Work that is not committed is never deleted by a hook.
        Err(e) => eprintln!("crosstalk: kept {path}: {e}"),
    }
    Ok(())
}

fn tool_file(input: &serde_json::Value) -> Option<PathBuf> {
    let tool_input = &input["tool_input"];
    let file = ["file_path", "notebook_path", "path"]
        .iter()
        .find_map(|k| tool_input.get(*k).and_then(|v| v.as_str()))?;
    let cwd = input_cwd(input);
    Some(if Path::new(file).is_absolute() { PathBuf::from(file) } else { cwd.join(file) })
}

/// A path as a shell command or its output spells it, read against `cwd`:
/// Git Bash's `/x/repo/w` is `X:\repo\w`.
fn path_in_text(token: &str, cwd: &Path) -> Option<PathBuf> {
    let t = token.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '(' | ')' | ',' | ';' | ':' | '.') || c.is_whitespace());
    if t.is_empty() || !t.contains(['/', '\\']) || t.contains("://") {
        return None;
    }
    let b = t.as_bytes();
    let msys = cfg!(windows) && b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/';
    let path = if msys { PathBuf::from(format!("{}:/{}", b[1] as char, &t[3..])) } else { PathBuf::from(t) };
    Some(if path.is_absolute() { path } else { cwd.join(path) })
}

/// The value a command gives Cargo's build folder: `CARGO_TARGET_DIR=<x>`,
/// `$env:CARGO_TARGET_DIR = "<x>"`, `set CARGO_TARGET_DIR=<x>` or
/// `--target-dir <x>`.
fn target_dir_in(command: &str) -> Option<String> {
    let value_after = |at: usize| -> Option<String> {
        let rest = command[at..].trim_start().trim_start_matches('=').trim_start();
        let rest = rest.strip_prefix('"').map(|r| r.split('"').next().unwrap_or("")).or_else(|| {
            rest.strip_prefix('\'').map(|r| r.split('\'').next().unwrap_or(""))
        });
        let value = match rest {
            Some(quoted) => quoted.to_string(),
            None => command[at..].trim_start().trim_start_matches('=').trim_start().split(|c: char| c.is_whitespace() || c == ';' || c == '&').next()?.to_string(),
        };
        (!value.is_empty() && !value.starts_with('$') && !value.starts_with('%')).then_some(value)
    };
    for (at, _) in command.match_indices("CARGO_TARGET_DIR") {
        let after = command[at + "CARGO_TARGET_DIR".len()..].trim_start();
        if after.starts_with('=') {
            return value_after(at + "CARGO_TARGET_DIR".len());
        }
    }
    command.match_indices("--target-dir").find_map(|(at, _)| value_after(at + "--target-dir".len()))
}

/// `PreToolUse` for shell commands: refuse one that points Cargo's build
/// folder outside the wire. Every wire builds into its own `target`; a shared
/// one makes agents wait on each other's builds and mixes their output.
fn guard_shell(input: &serde_json::Value) -> Result<()> {
    let command = input["tool_input"]["command"].as_str().unwrap_or("");
    if !command.contains("CARGO_TARGET_DIR") && !command.contains("--target-dir") {
        return Ok(());
    }
    let Some(value) = target_dir_in(command) else { return Ok(()) };
    let cwd = input_cwd(input);
    let Ok(repo) = Repo::open(&cwd) else { return Ok(()) };
    let Some((root, _)) = wire::locate(&repo, &cwd) else { return Ok(()) };
    let Some(target) = path_in_text(&value, &cwd).or_else(|| Some(cwd.join(&value))) else { return Ok(()) };
    if wire::locate(&repo, &target).is_some_and(|(r, _)| r == root) {
        return Ok(());
    }
    let reason = format!(
        "Crosstalk: in a wire, Cargo builds into the wire's own `target` folder ({}). This command points it at {}, \
         outside the wire, where other agents' builds would wait on it and mix with it. Run it without \
         CARGO_TARGET_DIR or --target-dir.",
        root.join("target").display(),
        target.display()
    );
    println!(
        "{}",
        serde_json::json!({ "hookSpecificOutput": {
            "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason
        } })
    );
    Ok(())
}

/// `PostToolUse` for shell commands: when a command was refused a write,
/// say whether that was a read-only link to the shared base, and the
/// `xt own` that fixes it. The operating system's own message never says.
fn explain_refusal(input: &serde_json::Value) -> Result<()> {
    let said = input["tool_response"].to_string();
    let lower = said.to_lowercase();
    let refused = ["access is denied", "permission denied", "os error 5)", "eacces", "eperm", "read-only file system"];
    if !refused.iter().any(|r| lower.contains(r)) {
        return Ok(());
    }
    let cwd = input_cwd(input);
    let Ok(repo) = Repo::open(&cwd) else { return Ok(()) };
    let Some((root, _)) = wire::locate(&repo, &cwd) else { return Ok(()) };
    let command = input["tool_input"]["command"].as_str().unwrap_or("");
    // The paths named in the command and its output that are read-only here.
    let mut fixes: Vec<String> = Vec::new();
    let text = format!("{command}\n{}", said.replace("\\\\", "\\").replace("\\n", "\n"));
    for token in text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '`' | '\'' | '(' | ')' | ',' | '[' | ']')) {
        let Some(path) = path_in_text(token, &cwd) else { continue };
        let Some((r, rel)) = wire::locate(&repo, &path) else { continue };
        if r != root || rel.as_os_str().is_empty() {
            continue;
        }
        // The deepest folder on the way that is still a link, or the file
        // itself when it is a protected link.
        let mut at = root.clone();
        let mut fix = None;
        for part in rel.components() {
            at.push(part);
            if crate::links::is_link(&at) {
                fix = Some(format!("xt own --deep {}", rel.parent().unwrap_or(&rel).display()));
                break;
            }
        }
        if fix.is_none() && path.is_file() && crate::fsclone::is_protected(&path) {
            fix = Some(format!("xt own {}", rel.display()));
        }
        if let Some(fix) = fix.map(|f| f.replace('\\', "/")) {
            if !fixes.contains(&fix) {
                fixes.push(fix);
            }
        }
    }
    let rec = repo.records().into_iter().find(|r| r.path == root);
    let linked = rec.map(|r| r.linked).unwrap_or_default();
    let note = match (fixes.is_empty(), linked.is_empty()) {
        (false, _) => format!(
            "Crosstalk: the refused write was to a read-only link to the shared base. Run `{}`, then run the command again.",
            fixes.join("`, `")
        ),
        (true, false) => format!(
            "Crosstalk: if the refused write was inside {} (read-only links to the shared base) or to a protected file, \
             run `xt own <path>` (`--deep` for a folder), then run the command again.",
            linked.join(", ")
        ),
        (true, true) if repo.cfg.hard => "Crosstalk: if the refused write was to a file Git tracks, it is a protected link to the \
             shared base: run `xt own <path>` (`--deep` for a folder), then run the command again."
            .to_string(),
        (true, true) => return Ok(()),
    };
    println!(
        "{}",
        serde_json::json!({ "hookSpecificOutput": { "hookEventName": "PostToolUse", "additionalContext": note } })
    );
    Ok(())
}

/// `PreToolUse` for file-editing tools: if the file sits in a linked folder,
/// make that folder real first so the edit lands in the wire, not the base.
/// Never blocks the tool. For shell commands, see [`guard_shell`].
pub fn pre_tool_use() -> Result<()> {
    let Ok(input) = read_input() else { return Ok(()) };
    if input["tool_name"].as_str() == Some("Bash") {
        return guard_shell(&input);
    }
    let Some(file) = tool_file(&input) else { return Ok(()) };
    let Ok(repo) = Repo::open(&input_cwd(&input)) else { return Ok(()) };
    if let Some((root, rel)) = wire::locate(&repo, &file) {
        match wire::own(&root, &rel, false) {
            Ok(o) if !o.folders.is_empty() => {
                eprintln!("crosstalk: made {} linked folder(s) editable", o.folders.len())
            }
            Ok(_) => {}
            Err(e) => eprintln!("crosstalk: could not make {} editable: {e:#}", file.display()),
        }
    }
    Ok(())
}

/// `PostToolUse` for file-editing tools: checkpoint the wire's uncommitted
/// work, at most every 30 seconds. Never blocks the tool.
pub fn post_tool_use() -> Result<()> {
    let Ok(input) = read_input() else { return Ok(()) };
    if input["tool_name"].as_str() == Some("Bash") {
        return explain_refusal(&input);
    }
    let cwd = input_cwd(&input);
    let Ok(repo) = Repo::open(&cwd) else { return Ok(()) };
    let place = tool_file(&input).and_then(|f| wire::locate(&repo, &f)).or_else(|| wire::locate(&repo, &cwd));
    if let Some((root, _)) = place {
        if let Some(rec) = repo.records().into_iter().find(|r| r.path == root) {
            let _ = checkpoint::save_debounced(&repo, &root, &rec.name);
        }
    }
    Ok(())
}

/// What an agent needs to know, given where it is.
pub fn context_for(cwd: &Path) -> Option<String> {
    let repo = Repo::open(cwd).ok()?;
    let mut text = if let Some((root, _)) = wire::locate(&repo, cwd) {
        let rec = repo.records().into_iter().find(|r| r.path == root)?;
        let mut text = format!(
            "Crosstalk: you are in wire `{}` (branch `{}`), an isolated Git worktree shared with no other agent. \
             Commit here as usual. When the work is done and committed, run `xt plug`: it merges your wire onto \
             trunk, runs the project's checks on the result and lands it only if they pass. If it reports a \
             conflict, run `xt sync`, resolve, commit and plug again. If it says the wires' volume filled up, \
             no check failed: plug again once there is room. A wire is for one piece of work: once it \
             has landed it is removed when this session ends, unless you commit or edit in it again first, so \
             start the next piece in a new worktree (`xt plug --keep-wire` keeps the wire). Cargo builds into \
             this wire's own `target`: never set CARGO_TARGET_DIR or --target-dir to a folder outside it. \
             Run heavy builds and test suites as \
             `xt build -- <command>` so agents do not all build at once (`xt build --exclusive -- <command>` \
             for a timing that needs the machine to itself: every other build waits, so keep it short), and \
             anything only one agent may use at a time as `xt lock <name> -- <command>`. Do not use \
             `git stash`: `xt checkpoint` saves uncommitted work, and `xt checkpoint --restore` brings the \
             latest one back. Start shells, watchers and other long-running commands from this wire's \
             folder, never from another wire's: a process working in a wire keeps it from being removed. \
             If the shell refuses an `xt` command, the `crosstalk` MCP tool of the same name does the same.",
            rec.name, rec.branch
        );
        text.push_str(
            " A landing proves only what its checks test: when your change needs one the repository does not run \
             (a soak test, a benchmark), add it with `xt plug --check \"<command>\"` or, for every plug of this \
             wire, `xt wire checks --add \"<command>\"`; keep what you verified by hand with the landing with \
             `xt plug --evidence <file>`. Output you keep outside the wire: record its folder with \
             `xt scratch add <folder>`.",
        );
        if !rec.checks.is_empty() {
            text.push_str(&format!(" This wire's plug also runs: {}.", rec.checks.join("; ")));
        }
        if repo.warm_builds_on() {
            text.push_str(
                " `xt build -- cargo ...` builds in a warm folder of its build slot with this wire's files, uncommitted \
                 ones included, so a rebuild after an edit is incremental even in a new wire. The build output stays \
                 in that folder: run what you built through `xt build` as well (`xt build -- cargo test ...`); files \
                 the command changes outside `target` are copied back here.",
            );
        }
        if repo.rust_cache_on() {
            text.push_str(
                " Cargo here compiles through a cache shared by every wire: a crate another wire compiled from the \
                 same sources comes from it at once, so build and test as usual, as often as you like, and do not \
                 set RUSTC_WRAPPER.",
            );
        }
        if !rec.described {
            text.push_str(
                " This wire has no description yet. First, say what it is for and what done looks like, in 8 to 32 \
                 words: `xt wire describe \"<description>\"`.",
            );
        }
        if !rec.linked.is_empty() {
            text.push_str(&format!(
                " These folders are read-only links to a shared base: {}. Reading a file by path and building \
                 work normally. File-search tools (Glob, Grep, `ls`) do NOT see inside them: use \
                 `xt search <words>`, or `git ls-files <folder>` and `git grep <pattern> -- <folder>`. Before editing or writing \
                 anything there, by any tool, run `xt own <path>` (add `--deep` for a whole folder), then read \
                 the file again. An edit refused as a `shared-checkout path`, `Permission denied` or \
                 `Access is denied` all mean exactly this.",
                rec.linked.join(", ")
            ));
        }
        if repo.cfg.hard {
            let real = if repo.cfg.real.is_empty() {
                String::new()
            } else {
                format!(" (except in {}, which are ordinary writable folders)", repo.cfg.real.join(", "))
            };
            text.push_str(&format!(
                " Most other files{real} are protected links to the shared base: they read and search normally, \
                 and the Edit and Write tools make a file editable automatically. A shell command that writes \
                 such a file in place (formatters, code generators, `sed -i`) fails with `Permission denied` or \
                 `Access is denied` until you run `xt own <path>` (`--deep` for a folder)."
            ));
        }
        text
    } else {
        "Crosstalk is set up in this repository. Do your work in a wire, not in the main folder: enter a \
         worktree (the EnterWorktree tool, or `xt wire new <name>`), commit there, and finish with `xt plug`."
            .to_string()
    };
    if let Ok(list) = notes::list(&repo) {
        if !list.is_empty() {
            let topics: Vec<String> = list.iter().take(5).map(|n| n.topic.clone()).collect();
            text.push_str(&format!(
                " Shared notes from other agents exist on: {}. Read one with `xt note show <topic>`; leave \
                 findings worth keeping with `xt note add <topic> \"<text>\"`.",
                topics.join(", ")
            ));
        }
    }
    if let Ok(mut all) = crate::tasks::list(&repo) {
        // This session's wire's tasks, the ones that look abandoned, and a
        // count of the rest: a long list read by every session helps no one.
        let here = wire::locate(&repo, cwd)
            .and_then(|(root, _)| repo.records().into_iter().find(|r| r.path == root))
            .map(|r| r.name)
            .unwrap_or_default();
        crate::tasks::note_standing(&repo, &mut all);
        let line = |t: &crate::tasks::Task| {
            let owner = if t.owner.is_empty() { String::new() } else { format!(", {}", t.owner) };
            let standing = t.standing.as_ref().map(|s| format!(": {s}")).unwrap_or_default();
            format!("{} \"{}\" ({} {}%{owner}{standing})", t.id, t.title, t.status, t.progress)
        };
        let open: Vec<&crate::tasks::Task> = all.iter().filter(|t| t.is_open()).collect();
        let mine: Vec<String> = open.iter().filter(|t| !here.is_empty() && t.owner == here).map(|t| line(t)).collect();
        let abandoned: Vec<String> =
            open.iter().filter(|t| t.owner != here && t.standing.is_some()).take(5).map(|t| line(t)).collect();
        let unowned: Vec<String> = open
            .iter()
            .filter(|t| t.owner.is_empty() && t.status == "todo")
            .take(if here.is_empty() { 3 } else { 0 })
            .map(|t| line(t))
            .collect();
        let rest = open.len().saturating_sub(mine.len() + abandoned.len() + unowned.len());
        if !open.is_empty() {
            let mut parts = Vec::new();
            if !mine.is_empty() {
                parts.push(format!("This wire's tasks: {}.", mine.join("; ")));
            }
            if !abandoned.is_empty() {
                parts.push(format!(
                    "Tasks that look abandoned (their wire is gone, idle or landed): {}. Take one over with `xt task claim <id>`, \
                     or close it with `xt task done <id>` if its work is on trunk.",
                    abandoned.join("; ")
                ));
            }
            if !unowned.is_empty() {
                parts.push(format!("Tasks nobody has taken: {}.", unowned.join("; ")));
            }
            if rest > 0 {
                parts.push(format!("{rest} other open task(s): `xt task list` shows them."));
            }
            text.push_str(&format!(
                " {} If your work matches a task, take it with `xt task claim <id>`, record progress with \
                 `xt task update <id> --progress <0-100> --note \"<what changed>\"`, and close it with \
                 `xt task done <id>`. A plug moves your wire's tasks to `landed`, and closes one already at 100%.",
                parts.join(" ")
            ));
        } else if let Some(t) = all.iter().find(|t| t.status == "landed") {
            text.push_str(&format!(
                " No open tasks; some have landed and wait for someone to close them, such as {} \"{}\". \
                 A written plan's pieces can be filed with `xt task import <plan.md>`.",
                t.id, t.title
            ));
        }
    }
    text.push_str(
        " Everything you write through xt (wires, notes, task changes) is signed with your wire, your model, this \
         conversation's session id and its transcript path, so others can trace it. Claude Code gives xt the session \
         id and transcript; give your model's identifier once per session with `xt whoami --model <model id>` \
         (`xt whoami` shows what is recorded); in a wire it is kept for the wire, so later commands there need \
         nothing. Through the MCP tools, pass `model`, `session` and `transcript`.",
    );
    text.push_str(
        " To find code, declared names or notes anywhere, including inside linked folders and other agents' \
         wires, use `xt search <words>` (`--what symbols` for declared names only, `--what files` for paths; \
         text with punctuation is looked for exactly as typed). It is quicker than grep. If its result ends with a \
         `Not searched` line, some large files are not in the index and `Nothing found` does not prove absence.",
    );
    Some(text)
}

/// `SessionStart`: tell the agent where it is.
pub fn session_start() -> Result<()> {
    let input = read_input().unwrap_or(serde_json::Value::Null);
    let cwd = match input.is_null() {
        true => PathBuf::from("."),
        false => input_cwd(&input),
    };
    // Claude Code reads this file before each shell command of the session,
    // so plain `cargo build` uses the cache folders too, and everything the
    // session writes through xt is signed with its session and transcript.
    if let Some(file) = std::env::var_os("CLAUDE_ENV_FILE") {
        if let Some(repo) = crate::repo::Repo::discover(&cwd).ok().filter(|r| r.initialised) {
            let quote = |v: &str| format!("'{}'", v.replace('\'', r"'\''"));
            let mut who = String::new();
            if let Some(s) = input["session_id"].as_str() {
                who.push_str(&format!("export XT_SESSION={}\n", quote(s)));
            }
            if let Some(t) = input["transcript_path"].as_str() {
                who.push_str(&format!("export XT_TRANSCRIPT={}\n", quote(t)));
            }
            if let Some(m) = model_of(&input) {
                who.push_str(&format!("export XT_MODEL={}\n", quote(&m)));
                // Kept for the session, for the MCP server and other tools.
                let _ = author_of(&repo, &input, "main").save(&repo);
            }
            let lines = crate::cache::shell_lines(&crate::cache::for_session(&repo)) + crate::cache::UNSET_TARGET_DIR + &who;
            if !lines.is_empty() {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&file) {
                    let _ = f.write_all(lines.as_bytes());
                }
            }
        }
    }
    if let Some(text) = context_for(&cwd) {
        println!(
            "{}",
            serde_json::json!({
                "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": text }
            })
        );
    }
    Ok(())
}

/// The `hooks` object for Claude Code settings.
pub fn hooks_json(exe: &str) -> serde_json::Value {
    let hook = |sub: &str| serde_json::json!({ "type": "command", "command": format!("\"{exe}\" hook {sub}") });
    let edits = "Edit|Write|MultiEdit|NotebookEdit";
    let mut background = hook("post-tool-use");
    background["async"] = serde_json::json!(true);
    serde_json::json!({
        "WorktreeCreate": [{ "hooks": [hook("worktree-create")] }],
        "WorktreeRemove": [{ "hooks": [hook("worktree-remove")] }],
        "SessionStart": [{ "hooks": [hook("session-start")] }],
        "PreToolUse": [
            { "matcher": edits, "hooks": [hook("pre-tool-use")] },
            // Keeps Cargo's build folder inside the wire.
            { "matcher": "Bash", "hooks": [hook("pre-tool-use")] }
        ],
        "PostToolUse": [
            { "matcher": edits, "hooks": [background] },
            // Explains a write refused by a read-only link.
            { "matcher": "Bash", "hooks": [hook("post-tool-use")] }
        ],
    })
}

/// Settings text that connects Claude Code to `xt`, for people who prefer
/// to paste it themselves.
pub fn settings_snippet() -> Result<String> {
    let exe = std::env::current_exe()?.to_string_lossy().replace('\\', "/");
    let settings = serde_json::json!({ "hooks": hooks_json(&exe) });
    let mcp = serde_json::json!({ "mcpServers": { "crosstalk": { "command": exe, "args": ["mcp"] } } });
    Ok(format!(
        "Add to .claude/settings.local.json (or .claude/settings.json to share it):\n{}\n\nAdd to .mcp.json:\n{}",
        serde_json::to_string_pretty(&settings)?,
        serde_json::to_string_pretty(&mcp)?
    ))
}

/// The first line of the section `xt` writes into AGENTS.md, by which an
/// earlier copy is found and replaced.
pub const AGENTS_HEADING: &str = "## Working in this repository (Crosstalk)";

/// Instructions for agents that read AGENTS.md or CLAUDE.md. Keep this in
/// step with the commands: a test checks that each one named here exists.
pub fn agents_md() -> &'static str {
    r#"## Working in this repository (Crosstalk)

This repository uses Crosstalk (`xt`). Each agent works in its own wire: an isolated Git
worktree on its own branch that shares disk space with the others. Finished work reaches
trunk only through `xt plug`.

### Work in a wire

- Never work in the main folder. In Claude Code, use the EnterWorktree tool or start
  with `claude -w`. Elsewhere, run `xt wire new <name>` and work in the folder it prints.
- To build on another wire's work before it has landed, start from it:
  `xt wire new <name> --from <other-wire>`. A branch or commit works too.
- `xt status` says where you are, how every wire stands and which are in use.
- Start every shell, watcher and long-running command from your own wire's folder,
  never from another wire's. A process working in a wire keeps it from being removed,
  and nobody can tell whose it is.
- Commit in your wire as usual. Do not use `git stash`: stashes are shared between all
  worktrees. `xt checkpoint` saves uncommitted work as a commit off your branch, and
  `xt checkpoint --restore` brings the latest one back.

### Say what your wire is for, and who you are

- Give every wire a description of 8 to 32 words saying what it is for and what done
  looks like: `xt wire new <name> --description "<description>"`, or, for a wire made
  for you (as Claude Code's worktrees are), `xt wire describe "<description>"` from
  inside it. A wire without one is recorded as not described, and `xt status` and the
  notes page say so.
- Everything you write through xt (wires, notes, task changes, plugs) is signed with
  your wire, your model's identifier, your conversation's session id and the path of its
  transcript, so that whoever reads it can find the conversation. Say them once per
  session with
  `xt whoami --model <model-id> --session <session-id> --transcript <transcript-path>`,
  give the same options to any command, or set `XT_MODEL`, `XT_SESSION` and
  `XT_TRANSCRIPT`. Claude Code's hook sets the session id and transcript for you; give
  the model yourself. In a wire, what `xt whoami` was told is also kept for the wire,
  so a later command there that is given no session at all (as from a tool that starts
  every command afresh) is signed with it: say it once per wire, not on every command.
  Whatever is missing is recorded as `not given`, and the command says so.
- Through the MCP tools, pass `model`, `session` and `transcript` to the first tool
  that writes (`wire_new`, `wire_describe`, `note_add`, `task_add`, `task_update`): the
  server keeps them for the rest of the connection.

### Land the work

- When the work is committed, run `xt plug`: it merges the wire onto trunk, runs the
  project's checks on the result and lands it only if they pass. It exits with 0 when
  the work landed, 2 on a conflict and 3 when a check failed; trunk is unchanged after
  either failure. A plug that says the wires' volume filled up did not fail a check:
  the work is not at fault, so do not debug the check. Plug again once there is room.
- A landing names the checks that were run. It proves what those checks test and
  nothing more, so test what you changed yourself before you plug. Some checks run
  only when the merge changes the paths they cover; the landing names the ones it
  left out, and the changed files that no such check covered.
- When your change needs a check the repository does not run (a soak test, a
  benchmark), add it: `xt plug --check "<command>"` for this plug, or
  `xt wire checks --add "<command>"` for every plug of the wire. It is recorded with
  the landing. `xt plug --retries 1` runs a failed check once more to tell a flaky
  check from a failing one; a flaky check still fails the plug, and the result says
  how often that check has failed before, and in which wires.
- Keep what you verified outside the checks with the landing: `xt plug --evidence
  <file>` (repeatable: a long run's log, timings, picture diffs), or after it
  `xt evidence add <file>`. `xt status` and the notes page point to it.
- A wire is for one piece of work. After a landing it is removed, or, while your session
  or another process is still in it, removed as soon as nothing uses it (unless it gets
  new commits or edits first). Start the next piece of work in a new wire. To carry on
  in the same one, plug with `xt plug --keep-wire`.
- After a conflict, run `xt sync`, resolve, commit and plug again. `xt sync` also picks
  up work other agents have landed. `xt sync --from <other-wire>` merges that wire's
  latest commits instead of trunk, for a wire stacked on it.

### Share the machine

- Run heavy builds and test suites as `xt build -- <command>`, so agents take turns.
  Slots are few and are given out in the order asked for; `xt build --queue` shows
  what is running and who is waiting. Keep quick commands out of it: anything that
  takes seconds and little CPU should be run directly, or it waits behind full builds.
- `xt build --queue` also says how long each build usually takes and when each waiter
  should start, from earlier runs of the same command: decide from it whether to wait
  or do something else first.
- A run that needs the machine to itself, such as a timing, goes through
  `xt build --exclusive -- <command>`. It waits its turn, then holds every slot, so
  every other build waits for it: keep it short, or add `--max-hold 10m` to have it
  stopped after that long. A wire may have one exclusive run in the line at a time.
  It ends by saying whether other processes loaded the machine meanwhile
  (`contaminated: 18% CPU from other processes ...`): do not compare a contaminated
  timing with a clean one; run it again.
- `xt build` uses the build slots of the repository it runs in. From a folder outside
  it, give the repository with `--repo <folder>`.
- For anything only one agent can use at a time (a port, a device, a database), run it
  as `xt lock <name> -- <command>`.
- Cargo builds into your wire's own `target` folder. Never point `CARGO_TARGET_DIR` or
  `--target-dir` outside the wire: other agents' builds would wait on yours and mix with
  them. Claude Code's hook refuses such a command.
- `xt wire trim` removes build output of your wire that is cheap to make again
  (incremental state, test programs a newer build replaced) when the disk is short.
- Output you keep outside the wire (videos, archives, long runs' logs on another
  drive): record the folder with `xt scratch add <folder>`. `xt status` then shows its
  size with the wire, and removing the wire asks whether to keep or delete it.
- When the repository has warm builds on (`xt doctor` says), `xt build -- cargo ...`
  from a wire runs in its build slot's own folder with your wire's files as they are,
  uncommitted ones included. That folder keeps its build output and incremental state
  from build to build, so a rebuild after an edit is quick even in a new wire. What
  the build makes stays there: run what you built through `xt build` too
  (`xt build -- cargo test ...`, `xt build -- cargo run ...`). Files the command
  changes outside `target` (a formatter's edits, test output) are copied back into
  your wire. `xt build --here -- <command>` builds in your wire itself.
- When the repository's Rust compile cache is on (`xt doctor` says), `cargo` in a wire
  compiles through it by itself: a crate another wire already compiled from the same
  sources comes from the cache in a moment. Build as usual, and do not set
  `RUSTC_WRAPPER` yourself. `xt cache` shows how often it helped.

### Read-only links

- To save space, parts of a wire are read-only links to a shared base: whole folders,
  and in some repositories most individual files. Reading a file by path and building
  work normally.
- Before a command changes such a path in place, run `xt own <path>` (`--deep` for a
  whole folder). A refused edit, `Permission denied` or `Access is denied` inside a
  wire means this. In Claude Code, the hook names the `xt own` to run after a shell
  command is refused a write.
- Before a `git merge` or `git checkout` of another commit by hand, run
  `xt own --for <ref>`. `xt sync` and `xt plug` do this themselves.
- File-search tools may not look inside linked folders. Use `xt search`, or
  `git ls-files <folder>` and `git grep <pattern> -- <folder>`.

### Find things

- `xt search <words>` looks in one go through trunk, every other wire's changes and the
  shared notes and tasks. It finds declared names (functions, types, headings), file
  paths, and words in files, and answers in a fraction of a second. `--what symbols`,
  `--what files` or `--what text` gives one kind only; `--in trunk`, `wires`, `notes` or
  a wire's name narrows the place.
- Text with punctuation, such as `xt search "foo::bar("`, is looked for exactly as
  typed, and so is any text with `--exact`.
- A last line starting `Not searched` means some large files are not in the index, so
  `Nothing found` does not prove absence. `xt index --skipped` lists them.

### Notes and tasks

- Leave findings other agents should know with `xt note add <topic> "<text>"`; read
  them with `xt note list`, `xt note show <topic>` and `xt note search <words>`. Name
  the files a finding is about by their paths: each entry records the trunk commit and
  the paths it mentions, and `xt note show` marks an entry `Possibly stale` once trunk
  has changed those files.
- Track work as a task: `xt task add "<title>"`, `xt task claim <id>`,
  `xt task update <id> --progress 50 --note "<what changed>"` and `xt task done <id>`.
  `xt task list` shows the open tasks of every agent; `xt task show <id>` shows one
  with its log.
- A plug moves the tasks its wire is working on to `landed`, and so the tasks of wires
  whose commits it holds (lanes merged into the wire that plugs). One already at 100%
  is closed. Close a landed one with
  `xt task done <id>` when that finished it, or `xt task claim <id>` to carry on. A task
  marked `[its wire landed ...]`, `[its wire is gone]` or `[... no commit for ...]` is
  probably finished or abandoned: close it, or claim it.
- To work to a written plan, file its pieces as tasks in one go:
  `xt task import <plan.md>` takes the rows of its tables and its open checklist items
  (`--dry-run` lists them first).

### Finish

- Remove a wire with `xt wire drop <name>` (several names at once if you like), never
  with `rm -rf` or `git worktree remove`. `--dry-run` shows what would be removed, and
  exits with 4 when the removal would be refused. It refuses while the wire is in use or
  holds uncommitted work, and it keeps the branch if its commits are neither on trunk
  nor on another branch. `--group` also removes every wire started from it (a lane
  group), lanes first.
- Removal never follows a link: a folder link, junction or symbolic link inside the
  wire is unlinked and what it points to is left alone. The dry run lists each one as
  `unlinked, not followed`.
- A wire that is in use is listed with each process using it: its number, program,
  command, how it uses the wire, when it started, whether what started it has ended,
  and the agent session it belongs to. `xt status` shows the same. Never stop a process
  of another session.
- Files Git ignores go with the wire and are not saved, except those the repository's
  keep list names, which are moved out first. Add more for one removal with
  `xt wire drop <name> --keep "<pattern>"`, such as `--keep "**/report*.txt"`. The
  dry run says how much that moves; above the repository's limit (1 GB unless set) the
  removal is refused unless you add `--allow-large-keep`, so narrow the pattern first.
- A wire with scratch folders (`xt scratch add`) is removed only with
  `--scratch keep` or `--scratch delete`: decide which. Delete never follows a link,
  and refuses a drive's root and anything holding the repository.
- When the dry run names processes that were started by something that has ended and
  only work in the wire or only read (`tail -f`, `grep`, a `sleep` loop),
  `xt wire drop <name> --stop-orphans` stops those first. Never stop a process whose
  starter is still running: it is another agent's work.
- Set-up and housekeeping (`xt init`, `xt agents`, `xt volume`, `xt gc`, `xt golden`,
  `xt unlock`, `xt check`, `xt wire migrate`, `xt build --trim`, `xt cache --trim`)
  belong to the repository's owner: do not run them unless asked. Builds and plugs give
  back room on their own when the volume is short. `xt status` shows how the last
  trunk check (`xt check`) went.
- Many commands take `--json`. If a `crosstalk` MCP server is connected, its tools do
  the same things from outside a sandboxed shell. If your session's permission rules
  refuse an `xt` command in the shell, use the tool of the same name (`sync`, `plug`,
  `own`, `wire_drop`) instead of working around it. `wire_drop` takes `stop_orphans`,
  `keep`, `allow_large_keep`, `scratch` and `group` too, and `plug` takes `checks`,
  `retries` and `evidence`.
"#
}
