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
/// For a subagent hook that supplies `agent_transcript_path`, prefer it over
/// the parent session's `transcript_path`.
fn author_of(repo: &Repo, input: &serde_json::Value, wire: &str) -> crate::ident::Author {
    let transcript = input["agent_transcript_path"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| input["transcript_path"].as_str())
        .map(String::from);
    let given = crate::ident::Given {
        model: model_of(input),
        session: input["session_id"].as_str().map(String::from),
        transcript,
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
    let purpose = wire::Purpose {
        description: None,
        author: Some(author_of(&repo, &input, "main")),
        no_build_output: false,
        no_seed: false,
        selection: vec![],
    };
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

/// Refuse the tool call, saying why, as Claude Code's `PreToolUse` takes it.
fn deny(reason: &str) {
    println!(
        "{}",
        serde_json::json!({ "hookSpecificOutput": {
            "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason
        } })
    );
}

/// The simple commands of a shell command line, each as its words with
/// quotes taken off: `a && b | c; d` is four, and `$(e)` or `{ f }` one
/// more each. Quoted text is one word, so a commit message that mentions
/// `git stash` is not a command. Good enough to recognise a command by its
/// first words; not a shell parser.
fn simple_commands(command: &str) -> Vec<Vec<String>> {
    let (mut out, mut words, mut word) = (Vec::new(), Vec::new(), String::new());
    let mut quote: Option<char> = None;
    for c in command.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '{' | '}') => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                if c != ' ' && c != '\t' && !words.is_empty() {
                    out.push(std::mem::take(&mut words));
                }
            }
            None => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    if !words.is_empty() {
        out.push(words);
    }
    out
}

/// The words after a program's options: `git -C x stash pop` gives
/// `["stash", "pop"]` for `git`. Variables set in front (`A=1 git ...`) are
/// passed over. `None` when the command is not that program.
fn after_program<'a>(words: &'a [String], program: &str) -> Option<&'a [String]> {
    let mut i = 0;
    while i < words.len() && words[i].contains('=') && !words[i].starts_with('-') {
        i += 1;
    }
    let first = words.get(i)?;
    let stem = Path::new(first).file_stem()?.to_string_lossy().to_lowercase();
    if stem != program {
        return None;
    }
    i += 1;
    // Git's own options before the subcommand, some with a value.
    while i < words.len() && words[i].starts_with('-') {
        let takes_value = matches!(words[i].as_str(), "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace");
        i += if takes_value { 2 } else { 1 };
    }
    words.get(i..)
}

/// Whether the command line uses `git stash` in a way that saves, applies or
/// drops a stash (listing and showing them is harmless).
fn uses_git_stash(command: &str) -> bool {
    simple_commands(command).iter().any(|words| {
        let Some(rest) = after_program(words, "git") else { return false };
        rest.first().is_some_and(|w| w == "stash")
            && !rest.get(1).is_some_and(|sub| matches!(sub.as_str(), "list" | "show"))
    })
}

/// Git commands that write the files of another commit into the worktree.
const GIT_WRITES: [&str; 8] = ["cherry-pick", "merge", "rebase", "revert", "checkout", "switch", "reset", "restore"];

/// What each Git command in `command` will write, as `git diff` arguments:
/// a pick or merge brings what the other side changed, a revert what the
/// commit changed, the rest move to another commit's files.
pub fn git_writes_in(command: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for words in simple_commands(command) {
        let Some(rest) = after_program(&words, "git") else { continue };
        // `git -C <folder>` works in another folder: left alone.
        if words.iter().any(|w| w == "-C") {
            continue;
        }
        let Some(sub) = rest.first() else { continue };
        let options = || rest[1..].iter().take_while(|w| *w != "--");
        let revs: Vec<&str> = options().map(String::as_str).filter(|w| !w.starts_with('-')).collect();
        match sub.as_str() {
            "cherry-pick" | "merge" => {
                for rev in revs {
                    let tip = rev.rsplit("..").next().unwrap_or(rev);
                    out.push(vec![format!("HEAD...{tip}")]);
                }
            }
            "revert" => out.extend(revs.iter().map(|rev| vec![format!("{rev}^!")])),
            "rebase" | "checkout" | "switch" | "reset" => {
                out.extend(revs.first().map(|rev| vec!["HEAD".to_string(), rev.to_string()]));
            }
            "restore" => {
                let mut source = None;
                let mut it = options();
                while let Some(w) = it.next() {
                    if let Some(v) = w.strip_prefix("--source=") {
                        source = Some(v.to_string());
                    } else if w == "--source" || w == "-s" {
                        source = it.next().cloned();
                    }
                }
                out.extend(source.map(|rev| vec!["HEAD".to_string(), rev]));
            }
            _ => {}
        }
    }
    out
}

/// Before a Git command that writes another commit's files into a wire
/// (a pick, merge, rebase, revert, checkout, switch, reset or restore), make
/// those files the wire's own. Git cannot replace a file in a folder linked
/// to the base, and stops part way when it meets one: some files written,
/// others not, and the operation sometimes not recorded to abort.
fn own_before_git(repo: &Repo, command: &str, cwd: &Path) {
    let Some((root, _)) = wire::locate(repo, cwd) else { return };
    if repo.records().into_iter().find(|r| r.path == root).is_none_or(|r| r.linked.is_empty()) {
        return;
    }
    let mut folders = 0;
    for spec in git_writes_in(command) {
        // A word Git does not take as a commit is left alone.
        if let Ok(owned) = wire::own_diff(&root, &spec) {
            folders += owned.folders.len();
        }
    }
    if folders > 0 {
        eprintln!("crosstalk: made {folders} linked folder(s) editable for the files Git is about to write");
    }
}

/// The housekeeping command the line runs that belongs to the repository's
/// owner, such as `xt gc`, as it would be named to the agent.
fn owner_command_in(command: &str) -> Option<String> {
    simple_commands(command).iter().find_map(|words| {
        let rest = after_program(words, "xt")?;
        let sub = rest.first()?.as_str();
        let second = rest.get(1).map(String::as_str).unwrap_or("");
        // Its own options only: not those of the command after `--`.
        let has = |flag: &str| rest.iter().take_while(|w| *w != "--").any(|w| w == flag);
        // Reading about an owner's command changes nothing, and neither does
        // reading the setup (`xt init --show`, which takes no other option)
        // or asking what it would do (`--dry-run`, which a command without
        // one refuses before doing anything).
        if has("--help") || has("-h") || has("--dry-run") || sub == "help" || (sub == "init" && has("--show")) {
            return None;
        }
        let owners = match sub {
            "init" | "gc" | "golden" | "unlock" | "check" => true,
            "update" => !has("--check"),
            "volume" => second != "status",
            "agents" => second == "install",
            "wire" => second == "migrate",
            "build" => has("--trim") || has("--trim-all"),
            "cache" => has("--trim"),
            _ => false,
        };
        owners.then(|| match sub {
            "agents" | "wire" => format!("xt {sub} {second}"),
            "build" if has("--trim-all") => "xt build --trim-all".into(),
            "build" | "cache" => format!("xt {sub} --trim"),
            _ => format!("xt {sub}"),
        })
    })
}

/// The text given to `--description` (or `--about`) among a command's own
/// words, as the shell passed it on.
fn description_in(own: &[&str]) -> Option<String> {
    own.iter().enumerate().find_map(|(i, w)| {
        for flag in ["--description", "--about"] {
            if *w == flag {
                return own.get(i + 1).map(|d| d.to_string());
            }
            if let Some(d) = w.strip_prefix(&format!("{flag}=")) {
                return Some(d.to_string());
            }
        }
        None
    })
}

/// The wire a command line would delete by hand (`rm -rf <wire>`,
/// `Remove-Item -Recurse <wire>`, `rmdir /s <wire>`, `git worktree remove
/// <wire>`), or the folder holding wires: its name and path.
fn removes_a_wire(repo: &Repo, command: &str, cwd: &Path) -> Option<(String, PathBuf)> {
    let records = repo.records();
    let wires: Vec<(String, String, PathBuf)> =
        records.iter().map(|r| (r.name.clone(), crate::procs::fold(&r.path), r.path.clone())).collect();
    for words in simple_commands(command) {
        let lower: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        let stem = Path::new(&lower[0]).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let deletes = match stem.as_str() {
            "rm" => lower.iter().skip(1).any(|w| {
                w == "--recursive" || (w.starts_with('-') && !w.starts_with("--") && (w.contains('r') || w.contains('R')))
            }) || lower.iter().any(|w| w == "-recurse"),
            "remove-item" | "ri" | "del" | "rd" | "rmdir" => true,
            _ => after_program(&words, "git").is_some_and(|rest| {
                rest.first().is_some_and(|w| w == "worktree") && rest.get(1).is_some_and(|w| w == "remove")
            }),
        };
        if !deletes {
            continue;
        }
        // Each word as a path from the shell's folder, or as Git Bash writes
        // one (`/x/repo/w/name`).
        for word in words.iter().skip(1).filter(|w| !w.starts_with('-')) {
            for path in [Some(cwd.join(word)), path_in_text(word, cwd)].into_iter().flatten().filter(|p| p.exists()) {
                // `.` and `..` resolved: `rm -rf ../beta` names wire `beta`.
                let folded = crate::procs::fold(&std::path::absolute(&path).unwrap_or(path));
                // The wire itself, or a folder holding it; never a folder inside one.
                if let Some((name, _, at)) =
                    wires.iter().find(|(_, w, _)| *w == folded || crate::procs::within(w, &folded))
                {
                    return Some((name.clone(), at.clone()));
                }
            }
        }
    }
    None
}

/// What is missing when the command line makes a wire without saying what
/// it is for, or plugs a wire that was never described: every wire says,
/// in 8 to 32 words, so that others can tell what it holds.
fn undescribed(repo: &Repo, command: &str, cwd: &Path) -> Option<String> {
    for words in simple_commands(command) {
        let Some(rest) = after_program(&words, "xt") else { continue };
        let own: Vec<&str> = rest.iter().map(String::as_str).take_while(|w| *w != "--").collect();
        if own.iter().any(|w| matches!(*w, "--help" | "-h")) {
            continue;
        }
        let given = |flags: &[&str]| own.iter().any(|w| flags.iter().any(|f| w == f || w.starts_with(&format!("{f}="))));
        match own.as_slice() {
            ["wire", "new", name, ..] if !given(&["--description", "--about"]) => {
                return Some(format!(
                    "Crosstalk: say what the new wire is for and what done looks like, in 8 to 32 words: \
                     `xt wire new {name} --description \"<description>\"`."
                ));
            }
            ["wire", "new", name, ..] => {
                if let Some(Err(e)) = description_in(&own).map(|d| crate::repo::validate_description(&d)) {
                    return Some(format!(
                        "Crosstalk: {e:#}. Nothing was run. Say it again in 8 to 32 words: \
                         `xt wire new {name} --description \"<description>\"`."
                    ));
                }
            }
            ["plug", ..] => {
                let (root, _) = wire::locate(repo, cwd)?;
                let rec = repo.records().into_iter().find(|r| r.path == root)?;
                if !rec.described {
                    return Some(format!(
                        "Crosstalk: wire `{}` has no description yet. Say what it was for and what was done, in 8 to 32 \
                         words, with `xt wire describe \"<description>\"`, then plug again.",
                        rec.name
                    ));
                }
            }
            _ => {}
        }
    }
    None
}

/// The processes a command line stops: by id (`taskkill /pid 12`,
/// `Stop-Process -Id 12`) and by program name (`taskkill /im cargo.exe`,
/// `Stop-Process -Name cargo`, `pkill cargo`), names in lower case. Git
/// Bash's own `kill` takes its own process ids, so only PowerShell's is read.
fn stops_in(command: &str, powershell: bool) -> (Vec<u32>, Vec<String>) {
    let (mut ids, mut names) = (Vec::new(), Vec::new());
    for words in simple_commands(command) {
        let lower: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        let Some(first) = lower.iter().position(|w| !w.contains('=')) else { continue };
        let program = Path::new(&lower[first]).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let args = &lower[first + 1..];
        let after = |flags: &[&str]| -> Vec<String> {
            args.windows(2)
                .filter(|w| flags.contains(&w[0].as_str()))
                .flat_map(|w| w[1].split(',').map(str::to_string).collect::<Vec<_>>())
                .filter(|v| !v.is_empty())
                .collect()
        };
        let numbers = |list: &[String]| -> Vec<u32> { list.iter().flat_map(|a| a.split(',')).filter_map(|a| a.parse().ok()).collect() };
        match program.as_str() {
            "taskkill" => {
                ids.extend(numbers(&after(&["/pid", "//pid", "-pid"])));
                names.extend(after(&["/im", "//im", "-im"]));
            }
            "stop-process" | "spps" => {
                ids.extend(numbers(args));
                names.extend(after(&["-name", "-processname"]));
            }
            "kill" if powershell => {
                ids.extend(numbers(args));
                names.extend(after(&["-name", "-processname"]));
            }
            "pkill" | "killall" => names.extend(args.iter().filter(|a| !a.starts_with('-')).cloned()),
            _ => {}
        }
    }
    (ids, names)
}

/// Of the processes named, those that belong to another agent session that
/// is still running: their id, program and session. A process whose session
/// has ended, or whose starter has (an orphan), is not.
fn others_processes(repo: &Repo, mine: Option<&str>, ids: &[u32], names: &[String]) -> Vec<(u32, String, String)> {
    if ids.is_empty() && names.is_empty() {
        return Vec::new();
    }
    let procs = crate::procs::list();
    let bare = |n: &str| n.to_lowercase().trim_end_matches(".exe").to_string();
    let wanted = |p: &crate::procs::Proc| ids.contains(&p.pid) || names.iter().any(|n| bare(n) == bare(&p.name));
    let mut out = Vec::new();
    for p in procs.iter().filter(|p| wanted(p)) {
        let Some(session) = crate::procs::session_of(p.pid) else { continue };
        if mine == Some(session.as_str())
            || crate::procs::is_orphan(p, &procs)
            || crate::ident::session_running(&repo.state, &session, &procs) == Some(false)
        {
            continue;
        }
        out.push((p.pid, p.name.clone(), session));
    }
    out
}

/// `PreToolUse` for shell commands. Refuses, each with what to do instead:
/// `git stash` (stashes are shared by every worktree); deleting a wire by
/// hand; the owner's housekeeping commands, unless `XT_OWNER=1`; and a
/// command that points Cargo's build folder outside the wire (every wire
/// builds into its own `target`; a shared one makes agents wait on each
/// other's builds and mixes their output).
fn guard_shell(input: &serde_json::Value) -> Result<()> {
    let command = input["tool_input"]["command"].as_str().unwrap_or("");
    // Looked at as text first: most commands are none of these, and opening
    // the repository costs more than reading the line.
    if command.to_ascii_lowercase().contains("purge")
        && simple_commands(command).iter().any(|w| {
            after_program(w, "xt").is_some_and(|args| {
                args.iter().any(|s| s == "purge") && !args.iter().any(|s| s == "--dry-run" || s == "--help")
            })
        })
    {
        deny("Crosstalk: purge is human-only. Use xt purge --dry-run. Never run it for the owner.");
        return Ok(());
    }
    let stash = command.contains("stash") && uses_git_stash(command);
    let powershell = input["tool_name"].as_str() == Some("PowerShell");
    let by_owner = std::env::var_os("XT_OWNER").is_some() || command.contains("XT_OWNER=1");
    let owner = (command.contains("xt") && !by_owner).then(|| owner_command_in(command)).flatten();
    let removal = ["rm", "Remove-Item", "rmdir", "rd ", "del ", "ri ", "worktree"].iter().any(|w| command.contains(w));
    let target = command.contains("CARGO_TARGET_DIR") || command.contains("--target-dir");
    let lower = command.to_lowercase();
    let legacy = lower.contains("xt-offload") && !lower.contains("scratch add") && !by_owner;
    let stops = !by_owner
        && (["taskkill", "stop-process", "spps", "pkill", "killall"].iter().any(|w| lower.contains(w))
            || (powershell && lower.contains("kill")));
    let wire_rules = !by_owner && command.contains("xt") && (command.contains("plug") || command.contains("new"));
    let git_writes = command.contains("git") && GIT_WRITES.iter().any(|w| command.contains(w));
    if !legacy && !stash && owner.is_none() && !removal && !target && !stops && !wire_rules && !git_writes {
        return Ok(());
    }
    let cwd = input_cwd(input);
    let Ok(repo) = Repo::open(&cwd) else { return Ok(()) };
    if !repo.initialised {
        return Ok(());
    }
    if legacy {
        let who = crate::wire::locate(&repo, &cwd)
            .and_then(|(p, _)| repo.records().into_iter().find(|r| r.path == p))
            .map(|r| r.name)
            .unwrap_or_default();
        if crate::storage::check_output(&repo, &who, &[command.to_owned()]).is_err() {
            deny(crate::storage::SCRATCH_HELP);
            return Ok(());
        }
    }
    if stash {
        deny(
            "Crosstalk: `git stash` is refused here. Stashes are shared by every worktree of this repository, so \
             another agent's `git stash pop` can take yours. Save uncommitted work with `xt checkpoint` (a commit \
             off your branch), bring it back with `xt checkpoint --restore`, or commit it.",
        );
        return Ok(());
    }
    if let Some(name) = owner {
        // In auto mode nobody approves the command, and Claude Code refuses
        // one that sets XT_OWNER as getting round oversight.
        let auto = input["permission_mode"].as_str() == Some("auto");
        let shown = match command.trim() {
            c if c.chars().count() <= 200 => c.to_string(),
            _ => format!("{name} ..."),
        };
        deny(&format!(
            "Crosstalk: `{name}` is set-up or housekeeping that belongs to the repository's owner, and is refused for \
             agents. Builds and plugs give back room on their own when the volume is short. `--help` and `--dry-run` \
             are fine. If it should run, hand the owner the exact command to run themselves: `{shown}`.{}",
            match auto {
                true => String::new(),
                false => format!(
                    " Only if the owner asked you to run it in this conversation, run it again as `{}{name} ...`.",
                    if powershell { "$env:XT_OWNER=1; " } else { "XT_OWNER=1 " }
                ),
            }
        ));
        return Ok(());
    }
    if wire_rules {
        if let Some(missing) = undescribed(&repo, command, &cwd) {
            deny(&missing);
            return Ok(());
        }
    }
    if stops {
        let (ids, names) = stops_in(command, powershell);
        let mine = input["session_id"].as_str();
        if let Some((pid, name, session)) = others_processes(&repo, mine, &ids, &names).into_iter().next() {
            deny(&format!(
                "Crosstalk: this would stop process {pid} ({name}), which belongs to another agent session ({session}) \
                 that is still running, and would break that agent's work. Leave it running, and stop only your own \
                 processes, by their id. If it holds something you need (a lock, a port, a file), wait for it or ask \
                 the owner; only if the owner asked you to stop it, run the command again as `{}...`.",
                if powershell { "$env:XT_OWNER=1; " } else { "XT_OWNER=1 " }
            ));
            return Ok(());
        }
    }
    if removal {
        if let Some((name, path)) = removes_a_wire(&repo, command, &cwd) {
            deny(&format!(
                "Crosstalk: this command would delete wire `{name}` ({}) by hand. Remove a wire with \
                 `xt wire drop {name}` (`--dry-run` first): it checks for uncommitted work and processes still in \
                 it, keeps unlanded commits on their branch, and never follows a link into the shared base.",
                path.display()
            ));
            return Ok(());
        }
    }
    if git_writes {
        own_before_git(&repo, command, &cwd);
    }
    if !target {
        return Ok(());
    }
    let Some(value) = target_dir_in(command) else { return Ok(()) };
    let Some((root, _)) = wire::locate(&repo, &cwd) else { return Ok(()) };
    let Some(target) = path_in_text(&value, &cwd).or_else(|| Some(cwd.join(&value))) else { return Ok(()) };
    if wire::locate(&repo, &target).is_some_and(|(r, _)| r == root) {
        return Ok(());
    }
    deny(&format!(
        "Crosstalk: this command points Cargo's build folder at {}, outside the wire, where other agents' builds would \
         wait on it and mix with it. Run it without CARGO_TARGET_DIR or --target-dir: Cargo then builds into the wire's \
         own `target` folder ({}){}.",
        target.display(),
        root.join("target").display(),
        match repo.warm_builds_on() {
            true => ", or, run through `xt build`, in the build slot's warm folder (`--take <path>` copies a built file \
                     into the wire)",
            false => "",
        }
    ));
    Ok(())
}

/// `PreToolUse` for file-editing tools: refuse an edit aimed at the main
/// folder (which follows trunk) when the session works in a wire, OR when the
/// repository opted into `xt init --guard-main on` (even from the main folder).
/// Agent setup files (`.claude/`, `.agents/`, `AGENTS.md`, `CLAUDE.md`,
/// `.mcp.json`) and sessions with `XT_ALLOW_MAIN` are left alone.
fn guard_main(repo: &Repo, input: &serde_json::Value, file: &Path) -> bool {
    if std::env::var_os("XT_ALLOW_MAIN").is_some() {
        return false;
    }
    let cwd = input_cwd(input);
    let in_wire = wire::locate(repo, &cwd);
    if in_wire.is_none() && !repo.cfg.guard_main {
        return false;
    }
    // Named in full, as the wire is: `C:\Users\RUNNER~1` is `C:\Users\runneradmin`.
    let file: &Path = &crate::procs::long_name(file);
    let (main, at) = (crate::procs::fold(&repo.main), crate::procs::fold(file));
    if !crate::procs::within(&at, &main) || crate::procs::within(&at, &crate::procs::fold(&repo.cfg.xt_dir)) {
        return false;
    }
    let rel = at[main.len()..].trim_start_matches('\\');
    if rel.is_empty() || rel == ".git" || rel.starts_with(".git\\") {
        return false;
    }
    // In coordinator guard mode (outside a wire), still let agent config files
    // in the main folder be maintained.
    if in_wire.is_none() {
        let allowed = rel == ".claude"
            || rel.starts_with(".claude\\")
            || rel == ".agents"
            || rel.starts_with(".agents\\")
            || matches!(rel, "agents.md" | "claude.md" | "claude.local.md" | ".mcp.json");
        if allowed {
            return false;
        }
    }
    // Inside another worktree that happens to sit in the main folder (as
    // Claude Code's `.claude/worktrees/...` do): not the main checkout.
    let mut dir = file.parent();
    while let Some(d) = dir {
        if crate::procs::fold(d) == main {
            break;
        }
        if d.join(".git").exists() {
            return false;
        }
        dir = d.parent();
    }
    // The path relative to the main folder, with its own letter case.
    let text = file.to_string_lossy().replace('/', "\\");
    let rel = text.get(text.len().saturating_sub(rel.len())..).unwrap_or(rel);
    match in_wire {
        Some((root, _)) => deny(&format!(
            "Crosstalk: this session works in a wire ({}), but this edit is aimed at the main folder ({}), which follows \
             trunk: it would not be in your wire, would not land with `xt plug`, and can block the next landing. Make \
             the edit in your wire instead: {}.",
            root.display(),
            file.display(),
            root.join(rel).display()
        )),
        None => deny(&format!(
            "Crosstalk: this repository guards the main folder against direct edits ({}). Start a wire with \
             EnterWorktree or `xt wire new <name> --description \"...\"` and make the edit there (or set XT_ALLOW_MAIN=1 \
             only when the owner asks to edit the main folder directly).",
            file.display()
        )),
    }
    true
}

/// Whether the shell command a `PostToolUse*` hook is about failed. Claude
/// Code reports a failed command as `PostToolUseFailure`; others give an
/// exit code with the response.
fn command_failed(input: &serde_json::Value) -> bool {
    input["hook_event_name"].as_str() == Some("PostToolUseFailure")
        || ["exit_code", "exitCode", "returncode"].iter().any(|k| input["tool_response"][k].as_i64().is_some_and(|c| c != 0))
}

/// `PostToolUse` for shell commands: when a command was refused a write,
/// say whether that was a read-only link to the shared base, and the
/// `xt own` that fixes it. The operating system's own message never says.
///
/// A command that did not fail may only have printed the words (a guide, a
/// log, a search result): then nothing is said, unless a line of its output
/// has both the refusal and a path that is read-only here, as with
/// `cp a b || true`.
fn explain_refusal(input: &serde_json::Value) -> Option<String> {
    // What the command printed: `tool_response` when it succeeded, `error`
    // when it failed (`PostToolUseFailure`), as most refused writes do.
    fn strings(value: &serde_json::Value, out: &mut String) {
        match value {
            serde_json::Value::String(s) => {
                out.push_str(s);
                out.push('\n');
            }
            serde_json::Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
            serde_json::Value::Object(o) => o.values().for_each(|v| strings(v, out)),
            _ => {}
        }
    }
    let mut said = String::new();
    strings(&input["tool_response"], &mut said);
    strings(&input["error"], &mut said);
    let lower = said.to_lowercase();
    // Git says `unable to unlink old '<path>': Invalid argument` when it
    // cannot replace a file in a folder linked to the base.
    let refused = [
        "access is denied",
        "permission denied",
        "os error 5)",
        "eacces",
        "eperm",
        "read-only file system",
        "unable to unlink old",
    ];
    let failed = command_failed(input);
    // A program that follows a link and then finds the file outside its own
    // folder refuses to read it, in words of its own. Only a guess, so only
    // for a command that failed and names a path that is behind a link.
    let behind_a_link = [
        "symlink",
        "symbolic link",
        "junction",
        "reparse point",
        "escapes",
        "outside of",
        "outside the",
        "not within",
        "not inside",
        "path traversal",
    ];
    let write = refused.iter().any(|r| lower.contains(r));
    let read = !write && failed && behind_a_link.iter().any(|r| lower.contains(r));
    if !write && !read {
        return None;
    }
    let cwd = input_cwd(input);
    let repo = Repo::open(&cwd).ok()?;
    let command = input["tool_input"]["command"].as_str().unwrap_or("");
    // Python and others print a path with its backslashes doubled.
    let said = said.replace("\\\\", "\\");
    let text = match failed {
        true => format!("{command}\n{said}"),
        // Only the lines that report a refusal: not one that quotes the
        // words (`Permission denied`), and not a search hit (`file:12: ...`).
        false => said
            .lines()
            .filter(|l| {
                let l = l.to_lowercase();
                let hit = l.split_once(':').is_some_and(|(_, rest)| {
                    rest.split_once(':').is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                });
                !hit && refused.iter().any(|r| {
                    l.match_indices(r).any(|(at, _)| !l[..at].ends_with(['`', '"', '\'']))
                })
            })
            .collect::<Vec<_>>()
            .join("\n"),
    };
    if text.is_empty() {
        return None;
    }
    let tokens = || text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '`' | '\'' | '(' | ')' | ',' | '[' | ']'));
    // The wire the command ran in, else the first wire a path in the command
    // or its output is in (a script run from elsewhere writing into a wire).
    let root = wire::locate(&repo, &cwd)
        .map(|(root, _)| root)
        .or_else(|| tokens().find_map(|t| path_in_text(t, &cwd).and_then(|p| wire::locate(&repo, &p)).map(|(r, _)| r)))?;
    // The paths named in the command and its output that are read-only here.
    let mut fixes: Vec<String> = Vec::new();
    for token in tokens() {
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
                // The folder the file is in, made real with all it holds;
                // for the linked folder itself, that folder alone.
                fix = Some(match rel.parent().filter(|p| !p.as_os_str().is_empty()) {
                    // A folder a program would not read is made real itself.
                    _ if read && path.is_dir() => format!("xt own --deep {}", rel.display()),
                    Some(folder) => format!("xt own --deep {}", folder.display()),
                    None => format!("xt own {}", rel.display()),
                });
                break;
            }
        }
        if fix.is_none() && !read && path.is_file() && crate::fsclone::is_protected(&path) {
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
    if read {
        return (!fixes.is_empty()).then(|| {
            format!(
                "Crosstalk: a path this command names is behind a read-only link to the shared base, so the file's real \
                 place is outside this wire. If the program refused it for that reason, run `{}` to make the folder real \
                 in the wire, then run the command again. Do not write into the linked folder to get around it.",
                fixes.join("`, `")
            )
        });
    }
    // Git stopped part way through writing another commit's files.
    let git_part_way = failed && !git_writes_in(command).is_empty();
    let git_note = match git_part_way {
        true => " Git may have stopped part way: `git status` shows what it wrote. `git cherry-pick --abort`, \
                 `git merge --abort`, `git rebase --abort` or `git revert --abort` undo it when Git recorded the \
                 operation; otherwise put back what it wrote (`git checkout -- <files>`, and remove the new files it \
                 added). Then run `xt own --for <commit>`, which makes everything a pick, merge or checkout of that \
                 commit would write editable, and run the Git command again.",
        false => "",
    };
    let note = match (fixes.is_empty(), linked.is_empty()) {
        (true, _) if !failed => return None,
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
        (true, true) => return None,
    };
    Some(format!("{note}{git_note}"))
}

/// After a command that ran `xt build` and did not fail as a whole: when the
/// build itself failed, say so. A pipe (`xt build ... | tail`), a `;` or an
/// `|| true` after it gives the command the exit status of what came last,
/// and `head` can cut the line that says how the build ended.
fn hidden_build_failure(input: &serde_json::Value) -> Option<String> {
    if command_failed(input) {
        return None;
    }
    let command = input["tool_input"]["command"].as_str().filter(|c| c.contains("build"))?;
    let ran = simple_commands(command).iter().any(|words| {
        after_program(words, "xt").is_some_and(|rest| rest.first().is_some_and(|w| w == "build") && rest.iter().any(|w| w == "--"))
    });
    if !ran {
        return None;
    }
    let cwd = input_cwd(input);
    let repo = Repo::open(&cwd).ok().filter(|r| r.initialised)?;
    let who = wire::locate(&repo, &cwd)
        .and_then(|(root, _)| repo.records().into_iter().find(|r| r.path == root))
        .map(|r| r.name)
        .unwrap_or_else(|| "main".into());
    let past = crate::slots::last_of(&repo, &who)?;
    // The build this command ran: it ended just now, and its words are in
    // the command.
    let plain = |s: &str| s.replace(['"', '\''], "").split_whitespace().collect::<Vec<_>>().join(" ");
    if past.code == 0 || crate::repo::now_unix().saturating_sub(past.ended) > 60 || !plain(command).contains(&plain(&past.what)) {
        return None;
    }
    Some(format!(
        "Crosstalk: the build FAILED: `xt build -- {}` ended with exit code {} after {}. The command as a whole did \
         not fail, because what follows `xt build` (a pipe such as `| tail`, a `;`, `|| true`) set its exit status and \
         may have cut the output. Run `xt build` as the last command with nothing after it; to keep the output short, \
         send it to a file and read the end. Its last line always says how the build ended.",
        past.what,
        past.code,
        crate::slots::span(past.seconds)
    ))
}

/// After Cargo built or tested in a wire outside `xt build`: once per
/// session, say that heavy builds go through it, so that agents on this
/// machine take turns instead of all building at once.
fn build_hint(input: &serde_json::Value) -> Option<String> {
    let command = input["tool_input"]["command"].as_str().filter(|c| c.contains("cargo"))?;
    let heavy = simple_commands(command).iter().any(|words| {
        after_program(words, "cargo")
            .and_then(|rest| rest.iter().find(|w| !w.starts_with('+')))
            .is_some_and(|sub| matches!(sub.as_str(), "build" | "b" | "test" | "t" | "bench" | "clippy" | "nextest" | "run" | "r"))
    });
    if !heavy {
        return None;
    }
    let cwd = input_cwd(input);
    let repo = Repo::open(&cwd).ok().filter(|r| r.initialised)?;
    wire::locate(&repo, &cwd)?;
    let session = input["session_id"].as_str().map(crate::ident::safe).unwrap_or_default();
    let told = repo.state.join("sessions").join("told");
    let mark = told.join(format!("xt-build-{session}"));
    if session.is_empty() || mark.exists() {
        return None;
    }
    crate::ident::prune(&told);
    let _ = std::fs::create_dir_all(&told);
    let _ = std::fs::write(&mark, "");
    Some(
        "Crosstalk: run heavy builds and test suites as `xt build -- <command>` (here: `xt build -- cargo ...`). It \
         takes one of the machine's build slots, so agents on this machine take turns instead of all building at once."
            .into(),
    )
}

/// `PreToolUse` for file-editing tools: if the file sits in a linked folder,
/// make that folder real first so the edit lands in the wire, not the base.
/// Never blocks the tool. For shell commands, see [`guard_shell`].
pub fn pre_tool_use() -> Result<()> {
    let Ok(input) = read_input() else { return Ok(()) };
    if is_shell(&input) {
        return guard_shell(&input);
    }
    let Some(file) = tool_file(&input) else { return Ok(()) };
    let Ok(repo) = Repo::open(&input_cwd(&input)) else { return Ok(()) };
    if !repo.initialised {
        return Ok(());
    }
    if let Some((root, rel)) = wire::locate(&repo, &file) {
        match wire::own(&root, &rel, false) {
            Ok(o) if !o.folders.is_empty() => {
                eprintln!("crosstalk: made {} linked folder(s) editable", o.folders.len())
            }
            Ok(_) => {}
            Err(e) => eprintln!("crosstalk: could not make {} editable: {e:#}", file.display()),
        }
    } else {
        guard_main(&repo, &input, &file);
    }
    Ok(())
}

/// `PostToolUse` for file-editing tools: checkpoint the wire's uncommitted
/// work, at most every 30 seconds. Never blocks the tool.
pub fn post_tool_use() -> Result<()> {
    let Ok(input) = read_input() else { return Ok(()) };
    if is_shell(&input) {
        let notes: Vec<String> =
            [explain_refusal(&input), hidden_build_failure(&input), build_hint(&input)].into_iter().flatten().collect();
        if !notes.is_empty() {
            let event = input["hook_event_name"].as_str().unwrap_or("PostToolUse");
            println!(
                "{}",
                serde_json::json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": notes.join(" ") } })
            );
        }
        return Ok(());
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

/// What an agent needs to know, given where it is. When AGENTS.md already
/// carries Crosstalk's current section, omit the static workflow rules that
/// AGENTS.md already gives and send only dynamic state (this wire, linked
/// folders, tasks, notes, and missing identity).
pub fn context_for(cwd: &Path, model_known: bool) -> Option<String> {
    let repo = Repo::open(cwd).ok()?;
    let compact = crate::setup::has_current_instructions(&repo);
    let mut text = if let Some((root, _)) = wire::locate(&repo, cwd) {
        let rec = repo.records().into_iter().find(|r| r.path == root)?;
        let mut text = match compact {
            true => format!("Crosstalk: in wire `{}` (branch `{}`).", rec.name, rec.branch),
            false => format!(
                "Crosstalk: you are in wire `{}` (branch `{}`), a Git worktree of your own; start every shell and \
                 long-running command from its folder. Commit here; when done, `xt plug` merges onto trunk, runs the \
                 checks and lands only if they pass (after a conflict: `xt sync`, resolve, commit, plug again; a full \
                 volume is not a failed check). A landing proves only what its checks test: add one with \
                 `--check \"<command>\"`; keep what you verified by hand with `xt evidence add <file>` or \
                 `--note \"<text>\"`, which goes with this wire's landing. Once landed, the \
                 wire is removed: start the next piece in a new one. Heavy builds and tests: `xt build -- <command>`, \
                 with nothing piped after it (its last line says how it ended). \
                 Uncommitted work: `xt checkpoint`, not `git stash`. If the shell refuses an `xt` command, the \
                 `crosstalk` MCP tool of the same name does the same. For previews set dry_run to true and read structuredContent.state.",
                rec.name, rec.branch
            ),
        };
        if !compact {
            text.push_str(" Use `xt plug --queue` for landing order and `xt build --queue` for estimates. Use --short TIME for enforced probes (10s default, max 60s), --estimate for a hint, --gpu for shared GPU tests, --quiet-before with --exclusive, --require-input to preflight assets, --heavy for compiler scripts or --low-contention for sensitive tests. Check --take destinations first. Use --replace only for disposable output folders. Use --no-seed or --seed-group on wire new, xt wire wait after --background, xt wire seed --group or --path to hydrate. Check xt build --queue --explain and xt metrics. Use xt plug --group only for agreed combined checks, --cancel for your waiting ticket, xt evidence add --name for an alias, xt artifact verify for related outputs. Expand seed and drop previews with --verbose. If disk space is short, use `xt wire trim` in a finished wire or ask the owner for shared cleanup.");
        }
        if !rec.checks.is_empty() {
            text.push_str(&format!(" This wire's plug also runs: {}.", rec.checks.join("; ")));
        }
        if repo.warm_builds_on() {
            text.push_str(match compact {
                true => " Warm builds on: `xt build -- cargo ...` runs in a slot folder (`--take <path>` copies output here; `--here` builds in the wire).",
                false => " `xt build -- cargo ...` runs in a warm build folder with this wire's files, so rebuilds are \
                 incremental; run what you built through `xt build` too, or copy it into the wire with \
                 `xt build --take <path> -- cargo ...`.",
            });
        }
        if repo.rust_cache_on() {
            text.push_str(match compact {
                true => " Rust compile cache on: do not set RUSTC_WRAPPER.",
                false => " Cargo compiles through a cache shared by every wire: build as usual; do not set RUSTC_WRAPPER.",
            });
        }
        if !rec.described {
            text.push_str(
                " This wire has no description yet. First, say what it is for and what done looks like, in 8 to 32 \
                 words: `xt wire describe \"<description>\"`.",
            );
        }
        if let Some(ready) = &rec.ready {
            text.push_str(&format!(
                " This wire is marked ready{}: its work is finished and waits for review or a go-ahead. Do not add \
                 another piece of work to it: `xt wire new <name> --from {}` starts a wire that builds on it. If it is \
                 not finished after all, `xt wire ready --clear`.",
                if ready.note.is_empty() { String::new() } else { format!(" ({})", ready.note) },
                rec.name
            ));
        }
        if !rec.linked.is_empty() {
            text.push_str(&match compact {
                true => format!(
                    " Linked folders (read-only; Glob/Grep skip them—use `xt search` or `git grep`; run `xt own --deep <folder>` before writing or if a tool rejects links): {}.",
                    rec.linked.join(", ")
                ),
                false => format!(
                    " These folders are read-only links to a shared base: {}. Reading and building work normally, but \
                     Glob, Grep and `ls` do NOT see inside them: use `xt search <words>` or `git grep <pattern> -- \
                     <folder>`. Before writing there by any tool, run `xt own <path>` (`--deep` for a folder) and read \
                     the file again; a `shared-checkout path`, `Permission denied` or `Access is denied` refusal means \
                     this, and so does a program that refuses to read a file there because its real place is outside \
                     the wire.",
                    rec.linked.join(", ")
                ),
            });
        }
        if repo.cfg.hard {
            let real = if repo.cfg.real.is_empty() {
                String::new()
            } else {
                format!(" (except in {})", repo.cfg.real.join(", "))
            };
            text.push_str(&match compact {
                true => format!(" Other tracked files{real} are hard-linked (read-only for shell tools until `xt own <path>`)."),
                false => format!(
                    " Most other files{real} are protected links to the shared base: Edit and Write make one editable \
                     by themselves; a shell command that writes one in place (a formatter, `sed -i`) needs \
                     `xt own <path>` first."
                ),
            });
        }
        text
    } else {
        match compact {
            true => "Crosstalk: in the main folder. Start work in a wire, not here.".to_string(),
            false => "Crosstalk is set up in this repository. Do your work in a wire, not in the main folder: enter a \
             worktree (the EnterWorktree tool, or `xt wire new <name>`), commit there, and finish with `xt plug`."
                .to_string(),
        }
    };
    // What runs from the main folder is old while it is behind trunk.
    if wire::locate(&repo, cwd).is_none() {
        if let Some(line) = crate::mainfollow::behind_line(&repo) {
            text.push(' ');
            text.push_str(&line);
        }
    }
    if let Ok(list) = notes::list(&repo) {
        if !list.is_empty() {
            let topics: Vec<String> = list.iter().take(5).map(|n| n.topic.clone()).collect();
            text.push_str(&format!(
                " Shared notes exist on: {} (`xt note show <topic>`; add yours with `xt note add`).",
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
                    "Tasks that look abandoned (their wire is gone, idle or landed): {}. After confirming a handoff, use `xt task claim <id> --takeover`, \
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
                " {} Claim with `xt task claim <id>` (only use --takeover for an agreed handoff). Report progress with `xt task update <id> --progress \
                 <0-100>` and `xt task done <id>` follow it.",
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
    if !compact {
        text.push_str(" MCP supports build, lock, plug_queue, additive seed_group previews and xt_cli. Use background=true and poll job for long calls. Keep plug checks self-contained to avoid stale output. Read phases for timings. After transport loss run `xt job`, or reconnect and call job without job_id or health with wire and preview.head, before retrying a plug. Build queues group cleanup after --take. Explicit todo releases your task claim.");
    }
    if !compact {
        text.push_str(" Use xt build --scratch NAME for generated output and write to XT_SCRATCH. Inspect xt gc --dry-run --reclaim before requesting cache cleanup. Never create unmanaged offloads or execute human-only purge.");
    }
    // Asked for only while it is not known: what xt writes is signed with it.
    let here = wire::locate(&repo, cwd)
        .and_then(|(root, _)| repo.records().into_iter().find(|r| r.path == root))
        .map(|r| r.name)
        .unwrap_or_else(|| "main".into());
    if !model_known && crate::ident::Author::here(Some(&repo), &here).model.starts_with(crate::ident::NOT_GIVEN) {
        text.push_str(
            " What you write through xt is signed with your model and this session: say your model once with \
             `xt whoami --model <model id>` (through the MCP tools, pass `model`).",
        );
    }
    if !compact {
        text.push_str(
            " Find code, declared names and notes anywhere, linked folders and other wires included, with \
             `xt search <words>`; a `Not searched` line means some large files were left out. `xt agents guide` has \
             the details.",
        );
    }
    if repo.cfg.feedback {
        text.push_str(match compact {
            true => " Feedback on Crosstalk is on: read `xt feedback guide` once, check `xt feedback list`, and file issues with `xt feedback add`.",
            false => FEEDBACK_CONTEXT,
        });
    }
    Some(text)
}

const ENV_BEGIN: &str = "# crosstalk: begin (rewritten at each session start)";
const ENV_END: &str = "# crosstalk: end";

/// The session's environment file with xt's `lines` in it once: the block
/// written before is replaced, and so are the unmarked lines older versions
/// added for the same variables. What others wrote stays as it was.
pub fn env_file_with(before: &str, lines: &str) -> String {
    let ours: Vec<String> = lines
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            l.strip_prefix("export ")
                .and_then(|r| r.split_once('='))
                .map(|(name, _)| format!("export {name}="))
                .or_else(|| l.starts_with("unset ").then(|| l.to_string()))
        })
        .collect();
    let mut out = String::new();
    let mut inside = false;
    for line in before.lines() {
        let t = line.trim();
        if t == ENV_BEGIN {
            inside = true;
            continue;
        }
        if t == ENV_END {
            inside = false;
            continue;
        }
        if inside || ours.iter().any(|o| t.starts_with(o.as_str()) || t == o) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !lines.is_empty() {
        out.push_str(ENV_BEGIN);
        out.push('\n');
        out.push_str(lines);
        if !lines.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(ENV_END);
        out.push('\n');
    }
    out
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
            }
            // Kept for the session and for Claude Code's process, for the MCP
            // server and for commands that do not get the variables.
            if input["session_id"].as_str().is_some() {
                let _ = author_of(&repo, &input, "main").save(&repo);
            }
            let lines = crate::cache::shell_lines(&crate::cache::for_session(&repo)) + crate::cache::UNSET_TARGET_DIR + &who;
            // The hook runs again on every resume and compaction, with the
            // same file: replace what it wrote before, or the file grows
            // until the shell cannot take it in.
            let before = std::fs::read_to_string(&file).unwrap_or_default();
            let after = env_file_with(&before, &lines);
            if after != before {
                let _ = crate::repo::atomic_write(&file, after.as_bytes());
            }
        }
    }
    if let Some(text) = context_for(&cwd, model_of(&input).is_some()) {
        println!(
            "{}",
            serde_json::json!({
                "hookSpecificOutput": { "hookEventName": "SessionStart", "additionalContext": text }
            })
        );
    }
    Ok(())
}

/// `SubagentStart`: concise wire and identity context for a Claude Code
/// subagent, without repeating AGENTS.md.
pub fn subagent_start() -> Result<()> {
    let input = read_input().unwrap_or(serde_json::Value::Null);
    let cwd = match input.is_null() {
        true => PathBuf::from("."),
        false => input_cwd(&input),
    };
    let Ok(repo) = Repo::open(&cwd) else { return Ok(()) };
    if !repo.initialised {
        return Ok(());
    }
    let mut text = if let Some((root, _)) = wire::locate(&repo, &cwd) {
        if let Some(rec) = repo.records().into_iter().find(|r| r.path == root) {
            let mut s = format!("Crosstalk (subagent): in wire `{}` (branch `{}`).", rec.name, rec.branch);
            if !rec.linked.is_empty() {
                s.push_str(&format!(
                    " Linked folders (read-only; use `xt search` / `git grep`, `xt own --deep` before writing): {}.",
                    rec.linked.join(", ")
                ));
            }
            if !rec.described {
                s.push_str(" Undescribed wire: run `xt wire describe \"<description>\"`.");
            }
            s
        } else {
            "Crosstalk (subagent): in a wire.".to_string()
        }
    } else {
        "Crosstalk (subagent): in the main folder; work in a wire (`xt wire new <name> --description \"...\"`), not here."
            .to_string()
    };
    let sub_transcript = input["agent_transcript_path"].as_str().filter(|s| !s.trim().is_empty());
    match sub_transcript {
        Some(path) => text.push_str(&format!(
            " If your model differs from the parent session, pass `--model <id>` or run `xt whoami --model <id> --transcript \"{path}\"` \
             inside your wire (kept for that wire alone without overwriting the parent session)."
        )),
        None => text.push_str(
            " If your model differs from the parent session, pass `--model <id>` or run `xt whoami --model <id>` inside \
             your wire (kept for that wire alone without overwriting the parent session).",
        ),
    }
    println!(
        "{}",
        serde_json::json!({
            "hookSpecificOutput": { "hookEventName": "SubagentStart", "additionalContext": text }
        })
    );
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
        "SubagentStart": [{ "hooks": [hook("subagent-start")] }],
        "PreToolUse": [
            { "matcher": edits, "hooks": [hook("pre-tool-use")] },
            // Refuses `git stash`, deleting a wire by hand, owner commands
            // and a build folder outside the wire.
            { "matcher": SHELLS, "hooks": [hook("pre-tool-use")] }
        ],
        "PostToolUse": [
            { "matcher": edits, "hooks": [background] },
            // Explains a write refused by a read-only link.
            { "matcher": SHELLS, "hooks": [hook("post-tool-use")] }
        ],
        // The same for a command that failed, as most refused writes do.
        "PostToolUseFailure": [{ "matcher": SHELLS, "hooks": [hook("post-tool-use")] }],
    })
}

/// Claude Code's tools that run shell commands.
const SHELLS: &str = "Bash|PowerShell";

fn is_shell(input: &serde_json::Value) -> bool {
    input["tool_name"].as_str().is_some_and(|t| SHELLS.split('|').any(|s| s == t))
}

/// Whether a hook entry in Claude Code's settings runs `xt hook ...`, from
/// wherever xt was when it was written.
pub fn is_xt_hook_entry(entry: &serde_json::Value) -> bool {
    entry["hooks"].as_array().is_some_and(|hooks| {
        hooks.iter().filter_map(|h| h["command"].as_str()).any(|c| {
            let Some(rest) = c.strip_prefix('"') else { return false };
            let Some((exe, tail)) = rest.split_once('"') else { return false };
            tail.starts_with(" hook ")
                && Path::new(exe).file_stem().is_some_and(|s| s.to_string_lossy().eq_ignore_ascii_case("xt"))
        })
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

/// What the session start adds where the owner has turned feedback on.
const FEEDBACK_CONTEXT: &str = " Please write feedback on Crosstalk itself: the owner collects it to improve \
Crosstalk. When xt, its hooks or its instructions fail you, slow you down, confuse you or lack something (or \
something works notably well), write it down when it happens and carry on; before you finish a task, think back \
over what cost you time. Read `xt feedback guide` before your first entry and look in `xt feedback list` for the \
same thing (add to it with `--same-as <id>`), then `xt feedback add --kind <kind> --about <part> \"<what \
happened>\"` (through the MCP tools: `feedback_list` with `guide`, then `feedback`).";

/// The bullet AGENTS.md gets where the owner has turned feedback on.
pub const FEEDBACK_BULLET: &str = "- Please write feedback on Crosstalk itself: the owner collects it to improve
  Crosstalk. When `xt`, its hooks or these instructions fail you, slow you down,
  confuse you or lack something, or something works notably well, write it down then
  and carry on; before you finish a task, think back over what cost you time. Read
  `xt feedback guide` once, look in `xt feedback list` (add to an entry there with
  `--same-as <id>`), then `xt feedback add --kind <kind> --about <part> \"<text>\"`.
";

/// The AGENTS.md section for this repository: [`agents_md`], with the
/// feedback bullet where the owner has turned feedback on.
pub fn agents_md_for(repo: Option<&Repo>) -> String {
    let base = agents_md();
    if !repo.is_some_and(|r| r.cfg.feedback) {
        return base.to_string();
    }
    // Before the last bullet, which points to the rest.
    match base.rfind("\n- ") {
        Some(at) => format!("{}{FEEDBACK_BULLET}{}", &base[..at + 1], &base[at + 1..]),
        None => format!("{base}{FEEDBACK_BULLET}"),
    }
}

/// Instructions for agents that read AGENTS.md or CLAUDE.md: loaded into
/// every session, so only what every session needs. The details are in
/// [`agents_guide`], printed on demand; the hooks enforce the rules they can
/// and explain them when they refuse. Keep this in step with the commands: a
/// test checks that each one named here exists.
pub fn agents_md() -> &'static str {
    r#"## Working in this repository (Crosstalk)

This repository uses Crosstalk (`xt`). Each agent works in its own wire: a Git worktree on
its own branch that shares disk space with the others. Work reaches trunk only through
`xt plug`.

- Start work in a wire, never in the main folder: in Claude Code, the EnterWorktree tool
  or `claude -w`; elsewhere `xt wire new <name> --description "<8 to 32 words: what it is
  for and what done looks like>"`. In a wire made for you, say what it is for with
  `xt wire describe "<description>"`. Build on another wire with `--from <wire>`. Run
  every shell and long command from your wire's folder.
- Commit in the wire as usual. `xt checkpoint` saves uncommitted work; `git stash` is
  shared by every worktree, so do not use it.
- Land with `xt plug`: it merges onto trunk, runs the checks and lands only if they pass.
  A landing proves only what its checks test: `xt plug --dry-run` names the checks and
  the changed files none covers; test what you changed, add checks with `--check`, and
  keep what you verified by hand: `xt evidence add <file>` or `--note "<text>"` in the
  wire goes with its landing, whoever plugs it. After a conflict: `xt sync`, resolve,
  commit, plug again.
- Share the machine: heavy builds and test suites as `xt build -- <command>` (quick
  commands directly), with nothing piped after it: its last line says how it ended.
  Use `xt build --exclusive -- <command>` for timings. Short builds can run while it
  waits for every slot. `xt build --short 30s -- <command>` enforces the time limit
  (10s if omitted, maximum 60s). Use `--estimate` for hints, `--gpu` to serialize
  GPU work or `--quiet-before 3s` with `--exclusive`. Use
  `--heavy` for compiler scripts or `--low-contention` for sensitive tests. Repeat
  `--take` for a set of outputs. Use `--replace` only for disposable folders.
  Check required assets with `--require-input <path>`. Verify related outputs
  together with `xt artifact verify <file> <file>`. `xt build --queue --explain`
  and `xt metrics` explain waits. Use `xt wire new <name> --no-seed` to keep
  saved builds without copying assets, or `--seed-group <group>`. After
  `--background`, run `xt wire wait <name>` before editing. Hydrate missing
  inputs with `xt wire seed --group <group>` or `--path <configured-path>`.
  Use `xt plug --group <wire>` only for agreed combined landings. Withdraw
  your waiting ticket with `xt plug --cancel`. Name evidence with `--name`.
  See `xt plug --queue` for progress, `xt status --verbose` for seeds and
  `xt wire drop <name> --dry-run --verbose` for all links. For shared tools use `xt lock <name> -- <command>`.
  If the disk budget is short, trim your finished wire with `xt wire trim`.
- If a write is refused inside a wire, or a program refuses a file it reaches through a
  link, run `xt own <path>` (`--deep` for a folder). Before a `git cherry-pick`, `merge`,
  `rebase` or `checkout` of another commit, run `xt own --for <commit>`.
- Files Git ignores that builds need (licensed assets, generated bundles) reach wires
  only through the owner's seed list, which `xt status` names; `xt wire seed` brings it
  into a wire that lacks it. If one is missing, ask the owner to add it rather than
  copying it in by hand. Seeded files you add or change do not land with a plug.
- Find code, declared names and notes anywhere, linked folders and other wires included,
  with `xt search <words>`. Leave findings with `xt note add <topic> "<text>"` (an entry
  naming files is marked `Possibly stale` once trunk changes them); track work with
  `xt task claim <id>`. Use `xt task claim <id> --takeover` only for an agreed handoff.
  Return partial work with `xt task update <id> --status todo --progress 30` to release your claim.
- For large generated output use `xt build --scratch NAME -- <command>` and write
  to `XT_SCRATCH`. Register other external output with `xt scratch add <folder>`.
  Never create unmanaged offloads. Preserve evidence before removing a wire.
  Check `xt du` and `xt gc --dry-run --reclaim` when space is short. Ask the
  owner to reclaim caches. Cold reset with `xt purge` is human-only.
- Keep plug checks self-contained. Build and test in one command to avoid stale output.
- MCP has `build` and `lock` with command arrays, `plug_queue`, `seed_group` previews and
  `xt_cli` for exact CLI options. For long calls such as `wire_new`, set `background: true`
  and poll `job` with the returned `job_id` and `wait_ms`. Read `phases` for plug timings.
  If the connection is lost, `xt job` or `job` on a new one says whether it still runs,
  finished or was interrupted. For any other lost write, use `health` with `wire` and the
  original clean `preview.head`, and check the queue and trunk before retrying.
  A successful `--take` makes outputs available while cleanup finishes.
- MCP previews require `dry_run: true`. Check `isError` and `structuredContent.state`.
  If wire setup reports `incomplete`, inspect the returned folder before retrying.
- If `xt whoami` shows no model, say yours once: `xt whoami --model <model-id>`.
- A wire is for one piece of work; it is removed after it lands. Work that is finished
  and waits for the owner: `xt wire ready`, and the next piece goes in a new wire.
  Remove a wire by hand with `xt wire drop <name>`, never by deleting its folder.
- `xt status` shows where you are and how every wire stands. `xt agents guide` has the
  details: plug's exit codes, builds, read-only links, removal, the MCP tools.
"#
}

/// The details for agents, printed by `xt agents guide`: what the short
/// section in AGENTS.md leaves out. Keep this in step with the commands: a
/// test checks that each one named here exists.
pub fn agents_guide() -> &'static str {
    r#"# Crosstalk: the details for agents

The section in AGENTS.md says how to work in this repository. This is the rest, for when
it matters. Each agent works in its own wire: an isolated Git worktree on its own branch
that shares disk space with the others. Finished work reaches trunk only through
`xt plug`.

### Work in a wire

- Never work in the main folder. In Claude Code, use the EnterWorktree tool or start
  with `claude -w`. Elsewhere, run `xt wire new <name>` and work in the folder it prints.
  In a large repository it takes most of a minute and prints each stage as it goes.
  `--light` is quickest: it leaves out build output and the seed list's files, which
  `xt build` does not need from the wire (`xt wire seed` brings them in later).
  In a session that works in a wire, Claude Code's hook refuses an edit aimed at the
  main folder and names the same file in the wire.
- To build on another wire's work before it has landed, start from it:
  `xt wire new <name> --from <other-wire>`. Pass `--carry <path>` (repeatable) to
  block-clone ignored build output or dependencies from `<other-wire>` into the new
  wire. Pass `--own <path>` (repeatable) to make read-only linked or hard-linked
  paths editable upfront. A branch or commit works too.
- `xt status` says where you are, how every wire stands and which are in use (`--quick`
  skips untracked-file and handle-table scans in large repositories).
- Start every shell, watcher and long-running command from your own wire's folder,
  never from another wire's. A process working in a wire keeps it from being removed,
  and nobody can tell whose it is.
- Commit in your wire as usual. Do not use `git stash`: stashes are shared between all
  worktrees (Claude Code's hook refuses it). `xt checkpoint` saves uncommitted work as a
  commit off your branch, and `xt checkpoint --restore` brings the latest one back.

### Files Git ignores

- A wire holds what Git tracks, plus the build output it was given. Files Git ignores
  that a build or test needs (licensed assets, a generated bundle) come only through the
  repository's seed list, which the owner sets. `xt status` names the list and what it
  holds, and says when a wire lacks part of it.
- `xt wire seed` brings the list's files into a wire that lacks them (one made before
  they were on the list, say), and `xt wire seed --all` seeds every existing wire, idle
  build slot, and the gate lane at once; files a wire has are left alone. They arrive as
  clones: no room taken, and editing one changes nothing anywhere else. Build slots,
  the gate lane and the trunk checks get them too.
- When a build fails for want of an ignored file the main folder has, do not copy it
  in by hand: that is a full copy in every wire, gigabytes for assets. Ask the owner to
  put it on the seed list, then run `xt wire seed`.
- Files you add or change under the seed list's paths are your work, but Git does not
  carry them. `xt plug` lands the commits, says which of these files it left behind and
  keeps the wire; `xt plug --dry-run` names them first; `xt wire drop` refuses without
  `--force`. The owner copies the ones to keep into the main folder, where new wires get
  them from.

### Say what your wire is for, and who you are

- Give every wire a description of 8 to 32 words saying what it is for and what done
  looks like: `xt wire new <name> --description "<description>"`, or, for a wire made
  for you (as Claude Code's worktrees are), `xt wire describe "<description>"` from
  inside it. A wire without one is recorded as not described, and `xt status` and the
  notes page say so; Claude Code's hook refuses `xt wire new` without one, and `xt plug`
  from a wire that has none.
- Everything you write through xt (wires, notes, task changes, plugs) is signed with
  your wire, your model's identifier, your conversation's session id and the path of its
  transcript, so that whoever reads it can find the conversation. Say them once per
  session with
  `xt whoami --model <model-id> --session <session-id> --transcript <transcript-path>`
  (give what you know: a model alone is fine), give the same options to any command,
  or set `XT_MODEL`, `XT_SESSION` and `XT_TRANSCRIPT`. Claude Code gives xt the session
  id and transcript; give the model yourself. What `xt whoami` is told is kept for the
  program that runs your commands (Claude Code's own process, say), in the main folder
  as in a wire, and in a wire for the wire too, so later commands that are given nothing
  (as from a tool that starts every command afresh) are signed with it: say it once,
  not on every command. Whatever is missing is recorded as `not given`, and the command
  says so: in full once, then in one line.
- Through the MCP tools, pass `model`, `session` and `transcript` to the first tool
  that writes (`wire_new`, `wire_describe`, `note_add`, `task_add`, `task_update`): the
  server keeps them for the rest of the connection. Check `isError` and
  `structuredContent.state`. A preview with `dry_run: true` can be `ready` without
  running checks. Only `landed` means the plug advanced trunk. If `wire_new` reports
  `incomplete`, inspect its returned folder before retrying.
- A subagent sharing its parent's session id should not overwrite the parent's model or
  transcript: pass `--model <id>` and `--transcript <path>` (its own file under the
  session's `subagents/` folder, when known) on its commands, or run `xt whoami` inside
  its own wire, which keeps a different model or transcript for that wire alone without
  changing what is saved for the parent session. Creating a wire with an identity seeds
  that wire's saved identity for fresh shells inside it, and `xt whoami --env` prints
  `XT_MODEL`, `XT_SESSION`, and `XT_TRANSCRIPT` lines for spawning subshells or workers.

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
- `xt plug --dry-run` says all of that before anything runs: whether the wire merges,
  which checks would run, which changed files no check limited to paths covers, and
  the checks earlier plugs added for themselves when they changed files in the same
  folders. It changes nothing, and exits with 2 on a conflict and 1 when changes are
  not committed. It also names other wires marked ready that change the same files:
  `--with <wire>` merges such a wire first, as if it had landed before yours, and
  `--run-checks` runs the checks on the merged result in a build slot's folder (exit 3
  when one fails), so you need not merge them by hand to know they work together.
- When your change needs a check the repository does not run (a soak test, a
  benchmark), add it: `xt plug --check "<command>"` for this plug, or
  `xt wire checks --add "<command>"` for every plug of the wire. It is recorded with
  the landing. `xt plug --retries 1` runs a failed check once more to tell a flaky
  check from a failing one; a flaky check still fails the plug, and the result says
  how often that check has failed before, and in which wires.
- Keep what you verified outside the checks with the landing. In the wire,
  `xt evidence add <file>` (a long run's log, timings, picture diffs) or
  `xt evidence add --note "<text>"` keeps it with the wire, and it goes with the
  landing whoever plugs it. `xt plug --evidence <file>` and `--evidence-note "<text>"`
  attach it at the plug; `xt evidence add --landing <commit>` adds to a landing after
  it. `xt status` and the notes page point to it.
- A wire is for one piece of work. After a landing it is removed, or, while your session
  or another process is still in it, removed as soon as nothing uses it (unless it gets
  new commits or edits first). Start the next piece of work in a new wire. To carry on
  in the same one, plug with `xt plug --keep-wire`.
- Work that is finished but must wait for the owner's review or go-ahead before it is
  plugged: mark the wire with `xt wire ready "<what it waits for>"`. `xt status` shows
  `READY`, and `READY, CHANGED SINCE` once it has new commits or edits. Another piece
  of work then goes in a new wire, not into this one: `xt wire new <name> --from
  <this-wire>` builds on it. `xt wire ready --clear` takes the mark off.
- After a conflict, run `xt sync`, resolve, commit and plug again. `xt sync` also picks
  up work other agents have landed. `xt sync --from <other-wire>` merges that wire's
  latest commits instead of trunk, for a wire stacked on it.

### Share the machine

- Run heavy builds and test suites as `xt build -- <command>`, so agents take turns.
  An ordinary job gets a turn between exclusive runs. Jobs with a short history
  can use idle slots while a timing waits. `xt build --queue` shows
  what is running and who is waiting. Keep quick commands out of it: anything that
  takes seconds and little CPU should be run directly, or it waits behind full builds.
- `xt build` ends with a line that says how the command ended: `crosstalk: xt build:
  passed (exit 0) after 35 s`, or `FAILED (exit 101)`. Run it with nothing after it.
  A pipe (`xt build ... | tail`) gives the command the pipe's exit code, so a failed
  build looks like a success, and `head` cuts that last line. To keep the output
  short, send it to a file and read the end.
- `xt plug --queue` shows ordered wires, stages and estimated starts. A conflict
  forecast is advisory. Every landing still needs its actual merge and checks.
  Use `xt status --verbose` and `xt wire drop <name> --dry-run --verbose` for full lists.
- Cargo compiles automatically count as heavy. Use `xt build --heavy -- <command>`
  for scripts that compile. Use `--low-contention` to run beside light commands
  only, or `--short 30s` for probes that can be stopped at their limit
  (up to 60 seconds, default 10). `--estimate 20s` only gives a hint. Use
  `--gpu` to serialize GPU jobs and `--exclusive --quiet-before 3s` to observe
  load before a timing. Inspect `xt build --queue --explain` or
  `xt metrics --replay` for waits. Check inputs with `--require-input <path>`.
  Use
  repeated `--take` to stage related artifacts together. A destination ending
  in / receives a file under its original name. `--replace` allows a whole
  existing generated folder to be replaced. Rebuild restored executables.
  `xt artifact list`, `xt artifact inspect <file>` and `xt artifact verify <file>`
  show receipts, hash and Git input checks. Pass multiple files to check one run.
- `xt wire new <name> --no-seed` keeps build output. Choose `--seed-group <group>`
  for specific assets. Wait for a background wire with `xt wire wait <name>`.
  Hydrate with `xt wire seed --group <group>` or `--path <configured-path>`.
  The owner defines groups with `xt init --seed-group <group>=<pattern>`.
- Preview a combined landing with `xt plug --dry-run --group <wire>`. Get
  agreement from each wire owner before landing it with `xt plug --group <wire>`.
  `xt plug --cancel` withdraws your session's waiting ticket. Only the owner
  should declare a tree-only check with `xt init --reuse-tree-check <command>`.
  `xt evidence add <file> --name <alias>` keeps a file under a distinct name.
- `xt build --queue` also says how long each build usually takes and when each waiter
  should start, from earlier runs of the same command: decide from it whether to wait
  or do something else first.
- A run that needs the machine to itself, such as a timing, goes through
  `xt build --exclusive -- <command>`. It waits its turn, then holds every slot, so
  every other build waits for it: keep it short, or add `--max-hold 10m` to have it
  stopped after that long. Every build without `--max-hold` has a lease of three
  times its usual time (2 hours with no history): one that needs longer says
  `--max-hold <time>`. A wire may have one exclusive run in the line at a time.
  It ends by saying whether other processes loaded the machine meanwhile
  (`contaminated: 18% CPU from other processes ...`): do not compare a contaminated
  timing with a clean one; run it again.
- `xt build` uses the build slots of the repository it runs in. From a folder outside
  it, give the repository with `--repo <folder>`.
- For anything only one agent can use at a time (a port, a device, a database), run it
  as `xt lock <name> -- <command>`.
- `cargo` run directly builds into your wire's own `target` folder; through `xt build`
  with warm builds on, into its build slot's folder (see below). Never point
  `CARGO_TARGET_DIR` or `--target-dir` outside the wire: other agents' builds would
  wait on yours and mix with them. Claude Code's hook refuses such a command.
- `xt wire trim` removes build output of your wire that is cheap to make again
  (incremental state, test programs a newer build replaced) when the disk is short.
- Output you keep outside the wire (videos, archives, long runs' logs on another
  drive): record the folder with `xt scratch add <folder>`. `xt status` then shows its
  size with the wire, and removing the wire asks whether to keep or delete it.
- `xt build` passes the caller's environment through, except that it sets the
  repository's configured cache and Rust build variables (`CARGO_HOME`, `TEMP`,
  `RUSTC_WRAPPER`, etc.) and clears `CARGO_TARGET_DIR` when building in a warm slot or
  when it points outside the wire (a `CARGO_TARGET_DIR` pointing inside this wire is
  kept for `--here` and non-cargo commands; when cleared, `xt build` says so).
- When a non-exclusive `xt build` fails while other builds were running or the machine
  was heavily loaded, `xt build` notes the contention so timeout failures are not
  mistaken for code regressions.
- When the repository has warm builds on (`xt doctor` says), `xt build -- cargo ...`
  from a wire runs in its build slot's own folder with your wire's files as they are
  (uncommitted ones and the seed list included; other Git-ignored files in the wire are
  not carried, and on failure `xt build` names any ignored paths the wire has that the
  slot lacks). That folder keeps its build output and incremental state
  from build to build, so a rebuild after an edit is quick even in a new wire. What
  the build makes stays there: run what you built through `xt build` too
  (`xt build -- cargo test ...`, `xt build -- cargo run ...`). Changes the command
  makes to your wire's own files outside `target` (a formatter's edits, updated
  snapshots) are copied back into your wire. New files it makes, and files Git
  ignores, stay in the slot's folder and are named: `--take <path>` brings one in.
  Ignored files a build made there are removed before another wire builds there.
  `xt build --here -- <command>` builds in your wire itself.
  Use `xt build --warm -- <command>` for a script that wraps Cargo.
  Builds and plug checks share a disk budget. If concurrent work would exceed it,
  wait for that work to finish or use `xt wire trim` in your finished wire.
- To use a built program outside `xt build`, have the build copy it into your wire
  while the slot is still yours: `xt build --take target/debug/app.exe -- cargo build`
  (`--take <path>=<where>` puts it elsewhere; repeatable). The command must write
  the file or Cargo must report it as an artifact of this build. Never copy files out of a
  slot's folder by hand: the next build there, yours or another agent's, replaces
  them, and a failed build leaves an older program in place.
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
- A program that follows links may refuse a file it reaches through one, because the
  file's real place is outside the wire (a loader or test suite that rejects links or
  reparse points, or says a path escapes its folder). Recursive copy tools such as
  Node's `fs.cp` can also fail with `EPERM` on a directory link unless given
  `dereference: true`. That is a linked-folder refusal, not a broken checkout:
  `xt own --deep <folder>` makes the folder real. Do not run a command that writes
  (`git lfs checkout`, a generator) against a linked folder to get around it.
- Before a `git cherry-pick`, `merge`, `rebase` or `checkout` of another commit by
  hand, run `xt own --for <ref>`. `xt sync` and `xt plug` do this themselves, and in
  Claude Code the hook does it before such a command runs.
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
  with its log. Another wire's open assignment blocks a claim. For an agreed handoff,
  use `xt task claim <id> --takeover` or `xt task update <id> --owner <wire> --takeover`.
  In MCP use `task_update` with status `doing` and `takeover: true` for a handoff.
- A plug leaves tasks claimed or edited while it ran for the next plug.
  If the wire advances beyond the submitted commit, its own tasks stay open.
  Otherwise a plug moves the tasks its wire is working on to `landed`, and so the tasks of wires
  whose commits it brings to trunk (lanes merged into the wire that plugs, kept or
  removed since). One already at 100% is closed. Close a landed one with
  `xt task done <id>` when that finished it, or `xt task claim <id>` to carry on. A task
  marked `[its wire landed ...]`, `[its wire is gone]` or `[... no commit for ...]` is
  worth checking before closing it or taking it over. One marked
  `[its wire was removed ...; its commits are on ...]` lands with that wire.
- To work to a written plan, file its pieces as tasks in one go:
  `xt task import <plan.md>` takes the rows of its tables and its open checklist items
  (`--dry-run` lists them first).

### Feedback on Crosstalk

- Where the owner has turned feedback on (the session start says so, and `xt doctor`
  shows it), write down what in Crosstalk failed you, slowed you down, confused you or
  was missing, and what worked notably well, when it happens: `xt feedback guide` says
  how, `xt feedback list` shows what is already there (add to an entry with
  `--same-as <id>` rather than repeating it), and `xt feedback add --kind <kind>
  --about <part> "<text>"` writes one. It stays on this machine until the owner passes
  it on. Through the MCP tools: `feedback_list` and `feedback`.
- Entries are never deleted. They are marked read once passed on and resolved once
  dealt with (`xt feedback mark read|resolved|open <ids> [--in <version>] [--note
  "<text>"]`, MCP `feedback_mark`); resolved ones leave the list, and `--all` shows
  them with the version that has the fix. Meeting one again with that version or a
  newer one, add to it with `--same-as`, which opens it again. Mark an entry resolved
  only when you know it was dealt with: you made the fix, or the owner asked you to.

### Finish

- Remove a wire with `xt wire drop <name>` (several names at once if you like), never
  with `rm -rf` or `git worktree remove` (Claude Code's hook refuses those on a wire's
  folder). `--dry-run` shows what would be removed, and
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
- `OPEN IN A WINDOW` instead of `IN USE` means only a file browser or editor window
  (Explorer, VS Code and the like) holds a folder of the wire open to show or watch it:
  nobody's work, and safe to close, but the wire cannot be removed until it lets go.
  Ask the person whose window it is; xt never stops it.
- Files Git ignores go with the wire and are not saved, except those the repository's
  keep list names, which are moved out first. What you wrote under the seed list's
  paths needs `--force` (see above). Add more for one removal with
  `xt wire drop <name> --keep "<pattern>"`, such as `--keep "**/report*.txt"`. The
  dry run says how much that moves; above the repository's limit (1 GB unless set) the
  removal is refused unless you add `--allow-large-keep`, so narrow the pattern first.
- A wire with scratch folders (`xt scratch add`) is removed only with
  `--scratch keep` or `--scratch delete`: decide which. Delete never follows a link,
  and refuses a drive's root and anything holding the repository. `--when-free` keeps
  these choices for the removal that waits. Output kept from a wire that has gone is
  deleted with `xt scratch remove <folder> --delete` (`--dry-run` first).
- When the dry run names processes that were started by something that has ended and
  only work in the wire or only read (`tail -f`, `grep`, a `sleep` loop),
  `xt wire drop <name> --stop-orphans` stops those first. It leaves alone a process of
  another agent session that is still running, a terminal, a desktop window, and the
  other side of a live command's pipe (named `started ... with pid <n>`). Never
  stop a process whose starter is still running: it is another agent's work. Claude
  Code's hook refuses `taskkill`, `Stop-Process` and `pkill` aimed at a process of
  another session that is still running.
- Set-up and housekeeping (`xt init`, `xt agents install`, `xt volume` other than
  `status`, `xt gc`, `xt golden`, `xt unlock`, `xt check`, `xt wire migrate`,
  `xt build --trim`, `xt build --trim-all`, `xt cache --trim`) belong to the repository's owner: do not run them
  unless asked (their `--help` and `--dry-run` are fine). Claude Code's hook refuses them.
  If one should run, hand the owner the exact command to run themselves; when the owner
  asked you in the conversation to run it and someone approves your commands, run it as
  `XT_OWNER=1 xt ...` (in PowerShell, `$env:XT_OWNER=1; xt ...`). Builds and plugs give
  back room on their own when the volume is short. `xt status` shows how
  the last trunk check (`xt check`) went.
- Use `xt scratch list` to review external output. `xt build --scratch NAME -- <command>`
  registers a folder and supplies `XT_SCRATCH` to the command. Keep shared inputs,
  source and final evidence separate. Review retained output before deletion.
  Never work around a storage refusal with an unmanaged directory. Read `xt du`,
  `xt gc --dry-run` and `xt gc --dry-run --reclaim` or MCP gc with dry_run.
  Cleanup frees internal space. Compacting a VHDX requires an idle volume.
  Only a person may confirm `xt purge`. Agents can use `xt purge --dry-run`.
- Many commands take `--json`. If a `crosstalk` MCP server is connected, its tools do
  the same things from outside a sandboxed shell. If your session's permission rules
  refuse an `xt` command in the shell, use the tool of the same name (`sync`, `plug`,
  `own`, `wire_drop`) instead of working around it. `wire_drop` takes `stop_orphans`,
  `keep`, `allow_large_keep`, `scratch` and `group` too, and `plug` takes `checks`,
  `retries` and `evidence`. Keep checks self-contained. A shorter check can run first
  against stale gate output. Build and test together. Read `phases` and `plug_queue`.
- For MCP `build` or `lock` pass `command` as an argument array. Set `exclusive: true`
  for timings. Use `xt_cli` with `args` for exact noninteractive options. For slow
  operations set `background: true` and poll `job` with `job_id`: it gives the stage,
  the path, the time so far and the usual time, then the result.
  Preview additive changes with `seed_group`. An owner server can apply them with
  `dry_run: false`. Hydrate with `wire_seed`. Setting `todo` releases your task claim
  even with partial progress. Rebuild related executables together and check for
  running processes before replacing an executable on Windows. Multiple slots
  held by one cleanup appear together. A successful `--take` precedes cleanup.
- If MCP closes, reconnect to the same repository, or use the `xt` commands. `xt job`,
  or `job` without `job_id`, lists the background jobs of the last day: running, finished
  with the result, or `interrupted`. Some programs end a job together with its server;
  the reply that starts it says which. For another write, use `health` with `wire` and
  the original clean preview's `head`. Check `trunk_contains_head` and the queue.
  A missing ticket alone cannot tell you whether a plug landed. Check evidence
  and current wire state before retrying. `health` names the server's log.
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &[&str]) -> Vec<String> {
        line.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn a_command_line_is_cut_into_its_simple_commands() {
        let cut = simple_commands("cd a && git status | head -3; echo \"x; y\" $(git stash)\nls");
        assert_eq!(cut, vec![
            words(&["cd", "a"]),
            words(&["git", "status"]),
            words(&["head", "-3"]),
            words(&["echo", "x; y", "$"]),
            words(&["git", "stash"]),
            words(&["ls"]),
        ]);
        assert_eq!(after_program(&words(&["A=1", "git", "-C", "w", "-c", "k=v", "stash", "pop"]), "git"), Some(&words(&["stash", "pop"])[..]));
        assert_eq!(after_program(&words(&["C:/Tools/xt.exe", "gc"]), "xt"), Some(&words(&["gc"])[..]));
        assert_eq!(after_program(&words(&["xtask", "gc"]), "xt"), None);
    }

    #[test]
    fn the_session_env_file_holds_xts_lines_once() {
        let lines = "export CARGO_HOME='X:/c'\nunset CARGO_TARGET_DIR\nexport XT_SESSION='s1'\n";
        // An older version appended the same lines at every session start.
        let old = format!("export OTHER=1\n{lines}{lines}export XT_SESSION='s0'\n");
        let once = env_file_with(&old, lines);
        assert_eq!(once, format!("export OTHER=1\n{ENV_BEGIN}\n{lines}{ENV_END}\n"));
        // Run again (a resume, a compaction): nothing grows.
        assert_eq!(env_file_with(&once, lines), once);
        let later = env_file_with(&once, "export XT_SESSION='s2'\n");
        assert_eq!(later, format!("export OTHER=1\n{ENV_BEGIN}\nexport XT_SESSION='s2'\n{ENV_END}\n"));
    }

    #[test]
    fn git_commands_that_write_another_commits_files_are_found() {
        let s = |v: &[&str]| v.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(git_writes_in("git cherry-pick abc123"), vec![s(&["HEAD...abc123"])]);
        assert_eq!(git_writes_in("cd w && git cherry-pick -x a..b"), vec![s(&["HEAD...b"])]);
        assert_eq!(git_writes_in("git merge --no-ff wire/x"), vec![s(&["HEAD...wire/x"])]);
        assert_eq!(git_writes_in("git revert abc"), vec![s(&["abc^!"])]);
        assert_eq!(git_writes_in("git checkout main -- docs/a.md"), vec![s(&["HEAD", "main"])]);
        assert_eq!(git_writes_in("git reset --hard HEAD~1"), vec![s(&["HEAD", "HEAD~1"])]);
        assert_eq!(git_writes_in("git restore --source=v1 docs"), vec![s(&["HEAD", "v1"])]);
        for none in ["git merge --abort", "git rebase --continue", "git status", "echo git merge x", "git -C ../w merge x"] {
            assert!(git_writes_in(none).is_empty(), "{none}");
        }
    }

    #[test]
    fn git_stash_is_recognised_but_not_its_mention() {
        for yes in ["git stash", "git stash push -m wip", "git -C ../w stash pop", "cd w && git stash", "x=$(git stash create)"] {
            assert!(uses_git_stash(yes), "{yes}");
        }
        for no in ["git stash list", "git stash show -p", "echo git stash", "git commit -m \"no git stash; git stash here\"", "git status"] {
            assert!(!uses_git_stash(no), "{no}");
        }
    }

    #[test]
    fn owner_commands_are_named_and_others_pass() {
        let cases = [
            ("xt gc --landed", Some("xt gc")),
            ("cd /x && ./target/release/xt.exe init --link docs", Some("xt init")),
            ("& \"C:\\Tools\\xt.exe\" golden save", Some("xt golden")),
            ("xt volume grow --size-gb 200", Some("xt volume")),
            ("xt agents install", Some("xt agents install")),
            ("xt wire migrate", Some("xt wire migrate")),
            ("xt build --trim", Some("xt build --trim")),
            ("xt build --trim-all", Some("xt build --trim-all")),
            ("xt cache --trim", Some("xt cache --trim")),
            ("xt check", Some("xt check")),
            ("xt volume status", None),
            ("xt golden --help", None),
            ("xt init --show", None),
            ("xt init -h", None),
            ("xt help gc", None),
            ("xt build --trim -- cargo --help", Some("xt build --trim")),
            ("xt volume compact --dry-run", None),
            ("xt wire migrate --dry-run", None),
            ("xt build --trim -- cargo --dry-run", Some("xt build --trim")),
            ("xt wire seed", None),
            ("xt agents guide", None),
            ("xt feedback done all", None),
            ("xt feedback mark resolved f3 --in 0.10.0", None),
            ("xt feedback add --kind docs \"xt init is refused\"", None),
            ("xt feedback report", None),
            ("xt wire new a --description \"run xt gc\"", None),
            ("xt build -- cargo sweep --trim", None),
            ("xt plug", None),
            ("xt checkpoint", None),
            ("cargo xtask gc", None),
        ];
        for (line, want) in cases {
            assert_eq!(owner_command_in(line).as_deref(), want, "{line}");
        }
    }

    #[test]
    fn the_processes_a_command_stops_are_read() {
        let cases: [(&str, bool, Vec<u32>, Vec<&str>); 7] = [
            ("taskkill /F /PID 12 /PID 34", false, vec![12, 34], vec![]),
            ("taskkill /IM cargo.exe /F", false, vec![], vec!["cargo.exe"]),
            ("Stop-Process -Id 12,34 -Force", true, vec![12, 34], vec![]),
            ("Stop-Process -Name cargo", true, vec![], vec!["cargo"]),
            ("kill 56", true, vec![56], vec![]),
            ("kill 56", false, vec![], vec![]),
            ("pkill -9 rustc", false, vec![], vec!["rustc"]),
        ];
        for (line, powershell, ids, names) in cases {
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            assert_eq!(stops_in(line, powershell), (ids, names), "{line}");
        }
    }

    #[test]
    fn hook_entries_of_a_moved_xt_are_recognised() {
        let ours = serde_json::json!({ "hooks": [{ "type": "command", "command": "\"C:/old/place/xt.exe\" hook session-start" }] });
        let theirs = serde_json::json!({ "hooks": [{ "type": "command", "command": "\"C:/bin/lint.exe\" hook x" }] });
        let plain = serde_json::json!({ "hooks": [{ "type": "command", "command": "xt hook session-start" }] });
        assert!(is_xt_hook_entry(&ours));
        assert!(!is_xt_hook_entry(&theirs));
        assert!(!is_xt_hook_entry(&plain), "only the quoted form xt writes");
        assert!(is_xt_hook_entry(&hooks_json("D:/new/xt.exe")["SessionStart"][0]));
    }
}
