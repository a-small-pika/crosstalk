//! A small MCP server over stdio (JSON-RPC 2.0, one message per line). It
//! runs outside an agent's sandbox, so it can do what a sandboxed shell cannot.

mod bridge;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use crate::hook;
use crate::notes;
use crate::plug;
use crate::repo::{human, Repo};
use crate::wire;

/// Adds who is writing to a tool's properties.
fn signed(mut properties: Value) -> Value {
    properties["model"] = json!({ "type": "string", "description": "Your model's identifier, as you know it. Recorded with what you write" });
    properties["session"] = json!({ "type": "string", "description": "Your conversation's session id. Recorded with what you write" });
    properties["transcript"] = json!({ "type": "string", "description": "Where your conversation's transcript is. Recorded with what you write" });
    properties
}

/// `xt mcp --all-tools`: list a tool for every command.
static ALL_TOOLS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What `tools/list` answers. A client puts every tool it is told of in front
/// of the model for the whole session, so by default these are the ones
/// agents use, in few words and with the arguments they need. Nothing else is
/// lost: the server takes every tool and argument there is ([`tools`]), and
/// `xt_cli` runs any command.
fn listed(feedback: bool) -> Value {
    let all = tools(feedback);
    if ALL_TOOLS.load(std::sync::atomic::Ordering::Relaxed) {
        return all;
    }
    let find = |name: &str| all.as_array().into_iter().flatten().find(|t| t["name"] == name);
    let mut out = Vec::new();
    for (name, about, arguments) in SHORT {
        let Some(tool) = find(name) else { continue };
        let schema = &tool["inputSchema"];
        let mut properties = json!({});
        for (argument, about) in *arguments {
            let mut property = schema["properties"][argument].clone();
            match about.is_empty() {
                true => drop(property.as_object_mut().and_then(|p| p.remove("description"))),
                false => property["description"] = json!(about),
            }
            properties[argument] = property;
        }
        let mut short = json!({ "name": name, "description": about, "inputSchema": { "type": "object", "properties": properties } });
        if schema["required"].is_array() {
            short["inputSchema"]["required"] = schema["required"].clone();
        }
        out.push(short);
    }
    Value::Array(out)
}

const WIRE: (&str, &str) = ("wire", "Wire to act on. Default: the one this session is in");
const LATER: (&str, &str) = ("background", "Return a job_id at once, for `job`");
const WHO: [(&str, &str); 3] = [
    ("model", "Your model's id. Give these three once per connection: what you write is signed with them"),
    ("session", "Your conversation's id"),
    ("transcript", "Path of its transcript"),
];

type Listed = (&'static str, &'static str, &'static [(&'static str, &'static str)]);

/// The tools `tools/list` names: what each is for, and its arguments with a
/// few words on those that do not speak for themselves.
const SHORT: &[Listed] = &[
    (
        "status",
        "Where you are, what your wire needs, which wires have work, queues and open tasks. Call it first: it also gives this repository's rules.",
        &[("all", "Every wire in full, with seeds and storage"), ("quick", "Skip untracked files"), WHO[0], WHO[1], WHO[2]],
    ),
    (
        "wire_new",
        "Make a wire: your own Git worktree on its own branch, at the folder it returns. Work and commit there. If the state is `incomplete`, look at the folder before trying again.",
        &[
            ("name", "Letters, digits, . _ - and /"),
            ("description", "What it is for and what done looks like, in 8 to 32 words"),
            ("from", "Start from this wire (its unlanded work), branch or commit instead of trunk"),
            ("light", "Quickest: no saved build output, no seeded files. For reading, docs and scripts"),
            ("no_seed", "Keep the build output, leave out seeded files. For compiled code"),
            ("seed_groups", "Only these groups of seeded files"),
            ("carry", "With `from`: ignored files to bring from that wire, such as a built program"),
            ("own", "Linked paths to make editable from the start"),
            LATER,
            WHO[0],
            WHO[1],
            WHO[2],
        ],
    ),
    (
        "wire_drop",
        "Remove a wire and its folder. Refused while something uses it or it has uncommitted work; its branch stays unless its commits are elsewhere. Ignored files go with it. Call with dry_run first.",
        &[
            ("name", ""),
            ("dry_run", "Say what would go and what blocks it; change nothing"),
            ("when_free", "Remove it as soon as nothing uses it, such as your own session"),
            ("force", "Despite uncommitted work, which is saved as a checkpoint first"),
            ("keep", "Patterns of ignored files to move out first"),
            ("scratch", "What to do with its scratch folders, if it has any"),
            ("stop_orphans", "First stop leftover processes whose starter has ended"),
        ],
    ),
    (
        "wire_seed",
        "Bring ignored files that builds need (the owner's seed list) into a wire, as clones. Existing files stay as they are.",
        &[("groups", "Only these seed groups"), ("paths", "Only these configured paths"), WIRE, LATER],
    ),
    (
        "own",
        "Make read-only linked paths in a wire editable. Call it before a shell command writes there (formatter, generator), or after `Permission denied`, `Access is denied` or a refused edit.",
        &[
            ("paths", "Files or folders"),
            ("deep", "Everything below a folder too"),
            ("for", "Instead of paths: all that a merge or checkout of this commit would write"),
            WIRE,
        ],
    ),
    (
        "build",
        "Run a heavy build or test suite in a build slot, where agents take turns. Returns when the command is done, or a job_id with background. Use `take` for files to keep. Single-target builds discard the private Cargo target after publication. TEMP is disposable except for configured playtest results. Run quick commands in your shell instead.",
        &[
            ("command", "The program and its arguments, one per item"),
            ("take", "Output to copy into the wire after success: `<path>` or `<path>=<where>`. List every program you use together"),
            ("warm", "Run a script in the slot. Single-target clones normally skip incremental state"),
            ("here", "Run in the wire itself, such as a program you built"),
            ("exclusive", "Hold every slot, for a timing. Put all runs you compare in one script"),
            ("quiet_before", "With exclusive: first wait for this long a quiet spell, such as 3s"),
            ("max_hold", "Stop it after this long, such as 10m. Default: three times its usual time"),
            ("short", "Stop it after this long, 60s at most; may use a slot while a timing waits"),
            ("heavy", "It compiles, though it is not Cargo itself"),
            ("gpu", "Take turns with other GPU jobs"),
            ("require_input", "Do not start without these files"),
            ("with", "Ignored files or folders to lend the build folder for this build only"),
            ("scratch", "Name of a registered folder for large output, given to the command as XT_SCRATCH"),
            WIRE,
            LATER,
        ],
    ),
    (
        "plug",
        "Land a committed wire: merge it onto trunk, run the checks, and advance trunk only if they pass. Only the state `landed` did. Returns when done. Preview with dry_run first. After a conflict: sync, resolve, commit, plug again.",
        &[
            ("dry_run", "Change nothing: whether it merges, which checks would run, which changed files none covers"),
            ("run_checks", "With dry_run: run the checks on the merged result"),
            ("with", "With dry_run: merge these wires first, as if they had landed"),
            ("checks", "Commands to run beside the repository's. Build and test in one command"),
            ("retries", "Run a failed check again, to tell a flaky one. It still fails the plug"),
            ("evidence_note", "What you verified by hand and how, kept with the landing"),
            ("evidence", "Files to keep with the landing"),
            ("group", "Land these wires with it, once their agents agree"),
            ("keep_wire", "Keep the wire after it lands"),
            ("cancel", "Take back your waiting or running plug"),
            WIRE,
            LATER,
        ],
    ),
    (
        "plug_queue",
        "The plugs running and waiting, and when to come back. Your own plug needs no watching: it returns when done.",
        &[],
    ),
    (
        "job",
        "The state or result of a call made with background. It answers when the job ends or wait_ms is over. Without job_id: the last day's jobs, also after a lost connection.",
        &[("job_id", ""), ("wait_ms", "Up to 60000, which saves asking again")],
    ),
    (
        "sync",
        "Merge the latest trunk into a wire, after a conflict or to pick up landed work. A conflict is left in the wire as an ordinary Git merge and its files are named.",
        &[("from", "Another wire, branch or commit instead of trunk"), WIRE],
    ),
    (
        "evidence_add",
        "Keep files or a note on what you verified outside the checks. They wait with the wire and go with its landing.",
        &[("files", ""), ("note", ""), ("name", "File name to keep a single file under"), ("landing", "Add to a past landing: `last`, a commit or a wire"), WIRE],
    ),
    (
        "artifact",
        "Whether built files are what you think: which run made them and whether the sources still match. Lists receipts without arguments.",
        &[("path", "Inspect this file"), ("verify", "Check that these files came from one run and match the sources"), WIRE],
    ),
    (
        "search",
        "Search trunk, every wire's changes, notes and tasks at once, linked folders included. Quicker than grep. A last line `Not searched` means large files are left out.",
        &[
            ("query", "Words that must all appear, or text with punctuation, taken exactly"),
            ("what", ""),
            ("exact", "Take the text exactly as typed"),
            ("in", "all (default), trunk, wires, notes or a wire's name"),
            ("limit", "Results per kind. Default 20"),
        ],
    ),
    (
        "task_list",
        "Open tasks of every agent, with owner, progress and whether they look abandoned.",
        &[("all", "Finished ones too"), ("id", "One task with its log")],
    ),
    (
        "task_update",
        "Claim a task (status doing), record progress, give it back (todo) or close it (done).",
        &[
            ("id", ""),
            ("status", ""),
            ("progress", ""),
            ("note", "What changed"),
            ("takeover", "Take another wire's open task, only after an agreed handoff"),
            WIRE,
        ],
    ),
    (
        "health",
        "Server, trunk and queue after a lost connection. With wire and the clean preview's head, says whether trunk already holds that plug.",
        &[("wire", ""), ("head", "Full commit id from the preview")],
    ),
    (
        "xt_cli",
        "Run any other xt command, such as [\"note\", \"add\", \"<topic>\", \"<text>\"], [\"checkpoint\"], [\"wire\", \"ready\"] or [\"build\", \"--help\"]. Commands of the owner need XT_OWNER=1 on the server.",
        &[("args", "The arguments, without xt"), WIRE, LATER],
    ),
    (
        "feedback",
        "Write down what in Crosstalk failed you, slowed you down, confused you or was missing, or worked notably well. The owner collects it.",
        &[
            ("text", "At least 12 words, facts first, no secrets or long logs"),
            ("kind", ""),
            ("about", "The command, tool or part, such as `xt plug`"),
            ("same_as", "Id of an entry to add this to"),
            WIRE,
        ],
    ),
    (
        "feedback_list",
        "Feedback already written, so that you add to an entry rather than repeat it. With guide, how to write some.",
        &[("guide", ""), ("all", "Resolved ones too"), ("id", "One entry in full")],
    ),
];

/// Every tool there is: the feedback tools only where the owner has turned
/// feedback on.
fn tools(feedback: bool) -> Value {
    let mut all = base_tools();
    if feedback {
        if let Some(list) = all.as_array_mut() {
            list.extend(feedback_tools());
        }
    }
    let list = all.as_array_mut().unwrap();
    list.push(json!({"name":"seed_group","description":"Preview adding paths to the seed list and group without replacing any members. Set dry_run=false to apply on an owner server (XT_OWNER=1). Hydrate existing wires with wire_seed.",
        "inputSchema":{"type":"object","properties":{"group":{"type":"string"},"paths":{"type":"array","items":{"type":"string"}},"dry_run":{"type":"boolean","default":true}},"required":["group","paths"]}}));
    list.push(json!({"name":"health","description":"Read the server version, repository, trunk and plug queue after reconnecting. Pass wire and the original clean preview.head to check trunk ancestry before retrying an interrupted plug.",
        "inputSchema":{"type":"object","properties":{"wire":{"type":"string"},"head":{"type":"string","description":"Original full Git commit ID"}}}}));
    bridge::extend(list, feedback);
    for tool in list.iter_mut() {
        tool["inputSchema"]["properties"]["background"] = json!({"type":"boolean","description":"Return a job_id at once. The work runs as its own process and keeps its result for any later connection. The reply says whether it goes on if this connection is lost. Poll job for the full result."});
    }
    list.push(json!({"name":"job","description":"Read a background operation: its stage, path, elapsed and usual time while it runs, then its original result, including errors. Works on any connection to this repository, so also after a lost one. Omit job_id to list the jobs of the last day.",
        "inputSchema":{"type":"object","properties":{"job_id":{"type":"string"},"wait_ms":{"type":"integer","minimum":0,"maximum":60000,"description":"Wait this long for it to finish before answering"}}}}));
    all
}

fn feedback_tools() -> Vec<Value> {
    let wire = json!({ "type": "string", "description": "The wire you work in, by name, recorded with the entry. Default: the wire the session folder is in" });
    vec![
        json!({
            "name": "feedback",
            "description": "Write down feedback on Crosstalk itself for the repository's owner, who passes it to Crosstalk's developers: something in xt, its hooks, these tools or its instructions that failed you, slowed you down, confused you or was missing, or that worked notably well. Write it when it happens, then carry on. One issue per entry: what you did (the exact command or tool call), what happened, what you expected and why, what it cost you (minutes, retries, work redone), and what would have helped. Not about the project's own code. Read the guide first (feedback_list with guide), and add to an entry already there with same_as rather than repeating it.",
            "inputSchema": { "type": "object", "required": ["text"], "properties": signed(json!({
                "text": { "type": "string", "description": "The feedback, in your own words: at least 12 words, facts first, no secrets or long logs" },
                "kind": { "type": "string", "enum": ["bug", "friction", "docs", "idea", "good"], "description": "bug: wrong result, crash or work at risk; friction: works but slow, confusing or too many steps; docs: instructions or messages missing, unclear or wrong; idea: something missing; good: worked well, keep it. Needed unless same_as is given" },
                "about": { "type": "string", "description": "The command, tool or part it is about, such as `xt plug`, `seed list` or `MCP status`" },
                "same_as": { "type": "string", "description": "The id of an entry already there (feedback_list) to add this to: another case, or what it cost you" },
                "wire": wire
            })) }
        }),
        json!({
            "name": "feedback_list",
            "description": "The feedback on Crosstalk written so far in this repository, one line per entry with its state (read, resolved), so that you add to an entry (feedback with same_as) rather than repeat it. With guide, also how to write feedback that helps: read it before your first entry. With id, one entry in full.",
            "inputSchema": { "type": "object", "properties": {
                "guide": { "type": "boolean", "description": "Also return the guide to writing feedback" },
                "all": { "type": "boolean", "description": "Include resolved entries" },
                "id": { "type": "string", "description": "Show this entry in full" }
            } }
        }),
        json!({
            "name": "feedback_mark",
            "description": "Mark feedback entries read (passed on to Crosstalk's developers), resolved (fixed, or decided against: say which in note, and give the version of xt that has the fix) or open again. Nothing is deleted: resolved entries leave feedback_list unless all is set. Mark an entry resolved only when you know it was dealt with: you made the fix, or the owner asked you to.",
            "inputSchema": { "type": "object", "required": ["ids", "state"], "properties": signed(json!({
                "ids": { "type": "array", "items": { "type": "string" }, "description": "Entry ids such as f3, or [\"all\"] for every entry the mark changes" },
                "state": { "type": "string", "enum": ["read", "resolved", "open"] },
                "note": { "type": "string", "description": "What became of them: what fixed it, why nothing will change, where it was sent" },
                "version": { "type": "string", "description": "For resolved: the version of xt that has the fix, such as 0.10.0" },
                "wire": wire
            })) }
        }),
    ]
}

fn base_tools() -> Value {
    // Tools that act on one wire take its name, so they also work when the
    // server was started in the main folder.
    let wire = json!({ "type": "string", "description": "The wire to act on, by name. Default: the wire the session folder is in" });
    json!([
        {
            "name": "status",
            "description": "Where you are (main folder or a wire), what your wire needs, the rules for this repository, which other wires have work, the queues, the last plug and open tasks. With `all`, every wire in full: uncommitted files, commits ahead of or behind trunk, age, what it was started from, whether it has landed, what uses it, and the seed list and storage",
            "inputSchema": { "type": "object", "properties": signed(json!({
                "all": { "type": "boolean", "description": "Every wire in full, with seeds and storage, and worktrees that Crosstalk does not manage" },
                "verbose": { "type": "boolean", "description": "Show the full seed list" },
                "quick": { "type": "boolean", "description": "Faster status in large repositories: skips untracked-file scans, handle-table probes, and cross-wire overlap checks" }
            })) }
        },
        {
            "name": "wire_new",
            "description": "Create a wire: an isolated Git worktree on its own branch, filled from trunk without copying data. Returns its folder. A state of incomplete means the wire exists and needs inspection before retrying. Do your work there and commit as usual. Give a description of 8 to 32 words saying what the wire is for and what done looks like, and say who you are (model, session, transcript): both are recorded with the wire.",
            "inputSchema": { "type": "object", "required": ["name", "description"], "properties": signed(json!({
                "name": { "type": "string", "description": "Letters, digits, . _ - and /" },
                "description": { "type": "string", "description": "What the wire is for and what done looks like, in 8 to 32 words" },
                "from": { "type": "string", "description": "What to start from instead of trunk: another wire's name (to stack on its unlanded work), a branch or a commit" },
                "verify": {"type":"boolean","description":"Check that the new worktree matches its commit"},
                "full": { "type": "boolean", "description": "Make every folder a real, writable copy instead of linking any to the shared base. Slower" },
                "no_seed":{"type":"boolean","description":"Skip seeds while keeping saved build output"},
                "seed_groups":{"type":"array","items":{"type":"string"},"description":"Only these configured seed groups"},
                "no_build_output": { "type": "boolean", "description": "Leave out the saved build output, for work that builds nothing, such as documentation: quicker, and takes no room" },
                "light": { "type": "boolean", "description": "Quickest: leave out the saved build output and the seed list's files (the `wire_seed` tool or `xt wire seed` adds those later). Builds through xt lose nothing" },
                "carry": { "type": "array", "items": { "type": "string" }, "description": "With `from` naming an existing wire: block-clone these ignored files or folders (such as a built binary or bundle) from that wire into the new one" },
                "own": { "type": "array", "items": { "type": "string" }, "description": "Relative files or folders inside the new wire to make editable upfront (deep for folders) instead of leaving read-only linked to the base" }
            })) }
        },
        {
            "name": "plug",
            "description": "For previews set dry_run to true. Read structuredContent.state and isError. Only landed advances trunk. Read phases for timings and saved bytes. Merge a wire onto trunk, run the project's checks on the merged result, and land it only if they pass. Commit first: uncommitted work is not plugged. Returns landed (with the commit, exactly which checks were run on the merged result, which were left out because the merge changes nothing they cover, and whether the main folder followed) or nothing to plug. After a landing the wire is removed, or, while a session or other process uses it, removed as soon as nothing does, unless it gets new work first (and unless the repository keeps landed wires, or keep_wire is true). Start the next piece of work in a new wire with wire_new. A landing proves only what those checks test; with none configured it proves only that the merge was clean. A conflict (with the files; call sync, resolve, commit, plug again) and a failed or timed-out check (with the last lines of the log) come back as error results; trunk is unchanged in both. A result saying the wires' volume filled up is not a failed check: the work is not at fault, so plug again once there is room. Trunk is a fixed branch, whatever the main folder has checked out.",
            "inputSchema": { "type": "object", "properties": signed(json!({
                "wire": wire.clone(),
                "cancel":{"type":"boolean","description":"Take back this session's plug of the wire: a waiting one leaves the line, a running one stops with its check"},
                "group":{"type":"array","items":{"type":"string"},"description":"Include these clean wires and their checks in a single checked landing. Other wires are retained."},
                "keep_wire": { "type": "boolean", "description": "Keep the wire after it lands, to carry on in it" },
                "dry_run": { "type": "boolean", "description": "Change nothing: say whether it merges, which checks would run, which changed files no check covers, and which other ready wires change the same files" },
                "with": { "type": "array", "items": { "type": "string" }, "description": "Requires dry_run: true. Other wires to merge onto trunk first, in order, as if they had landed before this one, to see whether they merge together" },
                "run_checks": { "type": "boolean", "description": "Requires dry_run: true. Also run the checks a plug would run on the merged result (with the wires in `with`), in a build slot's folder; nothing lands" },
                "checks": { "type": "array", "items": { "type": "string" }, "description": "Keep checks self-contained. They may run shortest first and see stale gate output. Build and test together. Commands for this plug only, beside the repository's checks and the wire's own (wire_checks), such as a soak test only this work needs; recorded with the landing" },
                "retries": { "type": "integer", "minimum": 0, "description": "Run a failed check up to this many times more, to tell a flaky check from a failing one. A check that failed once still fails the plug" },
                "evidence": { "type": "array", "items": { "type": "string" }, "description": "Files to keep with the landing as evidence of what was verified outside the checks: a long run's log, timings, picture diffs (200 MB each at most). Evidence given earlier with evidence_add in the wire goes with the landing too" },
                "evidence_note": { "type": "string", "description": "A few words of what was verified by hand and how, kept with the landing as a note" }
            })) }
        },
        {
            "name": "sync",
            "description": "Merge the latest trunk into a wire. Use after plug reports a conflict, or to pick up work other agents have landed. On a conflict it leaves an ordinary Git merge in the wire and returns an error result that lists the files to resolve.",
            "inputSchema": { "type": "object", "properties": {
                "from": { "type": "string", "description": "Merge this instead of trunk: another wire's name, a branch or a commit. For a wire stacked on work that has not landed" },
                "wire": wire.clone()
            } }
        },
        {
            "name": "own",
            "description": "Make read-only linked paths in a wire editable: folders linked to the shared base, and files that are protected links to it. Call before a shell command writes there (formatters, code generators, in-place edits), or after `Permission denied`, `Access is denied` or an edit refused as a shared-checkout path. Give `paths`, or `for` before a manual merge or checkout.",
            "inputSchema": { "type": "object", "properties": {
                "paths": { "type": "array", "items": { "type": "string" }, "description": "Files or folders, absolute or relative to the session folder" },
                "deep": { "type": "boolean", "description": "Also make everything below a folder editable" },
                "for": { "type": "string", "description": "A commit or branch: make editable everything a merge or checkout of it would write. sync and plug do this themselves" },
                "like": { "type": "string", "description": "A wire (landed or not) or commit: make editable everything it changed, as before running the same generator again" },
                "wire": wire.clone()
            } }
        },
        {
            "name": "checkpoint",
            "description": "Save a wire's uncommitted work as a Git commit outside its branch, so it survives a crash or a discarded change and other agents' search can see it. Files Git ignores are not saved. With restore, put the files of the latest checkpoint back into the wire instead; nothing is staged.",
            "inputSchema": { "type": "object", "properties": {
                "restore": { "type": "boolean", "description": "Bring back the latest checkpoint's files instead of saving" },
                "wire": wire.clone()
            } }
        },
        {
            "name": "note_add",
            "description": "Leave a finding for other agents and future sessions. Notes live outside every wire, keep their history, and are found by search.",
            "inputSchema": { "type": "object", "required": ["topic", "text"], "properties": signed(json!({
                "topic": { "type": "string", "description": "Lower-case letters, digits, - _ ." },
                "text": { "type": "string" },
                "wire": { "type": "string", "description": "The wire to sign the entry as. Default: the wire the session folder is in" }
            })) }
        },
        {
            "name": "note_search",
            "description": "Read shared notes. With no arguments, lists topics. With `topic`, returns that note in full. With `query`, returns the lines that mention it.",
            "inputSchema": { "type": "object", "properties": {
                "query": { "type": "string" },
                "topic": { "type": "string" }
            } }
        },
        {
            "name": "search",
            "description": "Search the whole repository at once: trunk, every other wire's changes (including uncommitted work that has been checkpointed) and the shared notes and tasks. Finds declared names (functions, types, headings) first, then file paths, then words in files, with the matching lines. Text with punctuation in it, such as `foo::bar(`, is looked for exactly as typed; so is any text when no whole word matches, which also finds fragments of words. It starts no other program and answers in tens of milliseconds, so prefer it to grep; it also sees inside linked folders. Binary and Git LFS files are not searched, nor are very large text files such as encoded data: when any of those exist, the result ends with a `Not searched` line, so `Nothing found` does not prove absence. Pass skipped to list them.",
            "inputSchema": { "type": "object", "properties": {
                "query": { "type": "string", "description": "Words that must all appear. load_atlas and LoadAtlas both work" },
                "what": { "type": "string", "enum": ["all", "text", "symbols", "files"], "description": "text = words in files; symbols = declared names; files = paths. Default all" },
                "exact": { "type": "boolean", "description": "Look for the text exactly as typed, not word by word. Capital letters in it make the case matter" },
                "in": { "type": "string", "description": "all (default), trunk, wires, notes, or one wire's name" },
                "limit": { "type": "integer", "description": "Most results per kind. Default 20" },
                "skipped": { "type": "boolean", "description": "Instead of searching, list the large text files that are not in the index" }
            } }
        },
        {
            "name": "task_list",
            "description": "List open tasks with their status, owner and progress. Tasks are shared by every agent and wire. A task whose owner's wire has landed with nothing new since, or is gone, says so in brackets: it is probably finished or abandoned.",
            "inputSchema": { "type": "object", "properties": {
                "all": { "type": "boolean", "description": "Include finished tasks" },
                "id": { "type": "string", "description": "Show one task with its full log instead" }
            } }
        },
        {
            "name": "task_add",
            "description": "Create a task so that your work can be tracked and reported. Returns its id, such as t3. It starts as todo with no owner.",
            "inputSchema": { "type": "object", "required": ["title"], "properties": signed(json!({
                "title": { "type": "string" },
                "note": { "type": "string", "description": "A first log line" },
                "wire": { "type": "string", "description": "The wire to sign the entry as. Default: the wire the session folder is in" }
            })) }
        },
        {
            "name": "task_update",
            "description": "Record progress on a task: a status (todo, doing, blocked, landed, done), a progress figure from 0 to 100, and a note saying what changed. Each call adds a dated line to the task's log. Set status to doing to claim a task. An open task held by another wire requires explicit takeover. Explicit todo releases your claim while keeping partial progress. Progress alone moves todo to doing. Status done sets progress to 100. A plug moves unchanged tasks of the submitted work to landed: set done when that finished the task, or doing to carry on.",
            "inputSchema": { "type": "object", "required": ["id"], "properties": signed(json!({
                "id": { "type": "string" },
                "status": { "type": "string", "enum": ["todo", "doing", "blocked", "landed", "done"] },
                "progress": { "type": "integer", "minimum": 0, "maximum": 100 },
                "note": { "type": "string" },
                "owner": { "type": "string", "description": "Who is working on it; an empty string clears it" },
                "takeover": { "type": "boolean", "description": "Allow reassignment of an open task after confirming a handoff" },
                "wire": { "type": "string", "description": "The wire to sign the entry as. Default: the wire the session folder is in" }
            })) }
        },
        {
            "name": "wire_drop",
            "description": "Remove a wire: its folder, and its branch only when every commit on it is already on trunk or on another branch (otherwise the branch is kept). Refuses while a process is using the wire: a session, terminal or editor working anywhere in it, including in a linked folder, a program run from it, or a file open in it. The refusal names each process: its number, program, command, how it uses the wire, when it started and whether what started it has ended. Refuses while it has uncommitted work unless force is true; force saves that work as a checkpoint commit first. Files Git ignores (build output, local settings) are deleted with the wire and never saved, except those on the repository's keep list or in keep, which are moved out first; the reply names both. Call with dry_run first to see exactly what would be removed and kept: a line starting BLOCKED means the removal would be refused.",
            "inputSchema": { "type": "object", "required": ["name"], "properties": {
                "name": { "type": "string" },
                "dry_run": { "type": "boolean", "description": "Report what would happen and change nothing" },
                "force": { "type": "boolean", "description": "Remove even with uncommitted work, after saving it as a checkpoint" },
                "stop_orphans": { "type": "boolean", "description": "First stop the processes holding the wire whose starter has ended and that work in the wire or only read (tail -f, grep, sleep loops): watchers a finished agent left. A process whose starter is still running is never stopped" },
                "keep": { "type": "array", "items": { "type": "string" }, "description": "Ignored files to move out first, beside the keep list, such as **/report*.txt" },
                "allow_large_keep": { "type": "boolean", "description": "Move the kept files out even when they come to more than the repository's limit (1 GB unless set); without it such a removal is refused" },
                "scratch": { "type": "string", "enum": ["keep", "delete"], "description": "What to do with the wire's scratch folders (scratch_add): needed when it has any. delete never follows a link" },
                "group": { "type": "boolean", "description": "Also remove every wire started from this one, and from those: a lane group, lanes first" },
                "verbose": { "type": "boolean", "description": "Expand routine links in a drop preview." },
                "when_free": { "type": "boolean", "description": "Remove it as soon as nothing uses it: now if nothing does, else a process in the background waits for that, up to a day. New commits or uncommitted work in it keep it. The other options here apply to that removal too. Returns state removed, queued or kept. For a wire your own session still has open" }
            } }
        },
        {
            "name": "wire_checks",
            "description": "Set the checks a wire's plug runs beside the repository's, such as a soak test or benchmark only this work needs. They run on every plug of the wire and are recorded with the landing. With neither add nor remove, lists them.",
            "inputSchema": { "type": "object", "properties": {
                "add": { "type": "array", "items": { "type": "string" }, "description": "Commands to add" },
                "remove": { "type": "array", "items": { "type": "string" }, "description": "Commands to remove, or `all`" },
                "wire": wire.clone()
            } }
        },
        {
            "name": "scratch_add",
            "description": "Record a folder outside the wire and disposable TEMP that holds the wire's output, such as a game's screenshots or a long run's logs. Status counts it with the wire, and removing the wire asks whether to keep or delete it, instead of leaving it behind unseen.",
            "inputSchema": { "type": "object", "required": ["path"], "properties": {
                "path": { "type": "string", "description": "The folder, absolute or relative to the session folder" },
                "wire": wire.clone()
            } }
        },
        {
            "name": "evidence_add",
            "description": "Keep files, or a note, as evidence of what was verified outside the checks. For a wire (given, or the session's), they wait with it and go with its landing when it plugs, whoever plugs it; with `landing`, they go with a landing that has happened. Status and the notes page point to them.",
            "inputSchema": { "type": "object", "properties": signed(json!({
                "name":{"type":"string","description":"Filename for a single attachment"},
                "files": { "type": "array", "items": { "type": "string" }, "description": "Files, absolute or relative to the session folder, 200 MB each at most" },
                "note": { "type": "string", "description": "A few words of what was verified and how, kept as a note" },
                "wire": wire.clone(),
                "landing": { "type": "string", "description": "A landing that has happened: `last`, a landed commit, or the wire that landed. Default: the wire's coming landing; outside a wire, the last landing" }
            })) }
        },
        {
            "name": "wire_describe",
            "description": "Say what a wire is for and what done looks like, in 8 to 32 words. Recorded with the wire and shown by status and on the notes page. Call it first in a wire that was made for you without one.",
            "inputSchema": { "type": "object", "required": ["description"], "properties": signed(json!({
                "description": { "type": "string", "description": "8 to 32 words" },
                "wire": wire.clone()
            })) }
        },
        {
            "name": "wire_ready",
            "description": "Mark a wire as finished and waiting for somebody's review or go-ahead, when it is not plugged yet. Status shows the mark, and says when the wire has changed since. The next piece of work then goes in a new wire (wire_new, with `from` set to this wire to build on it), not into this one.",
            "inputSchema": { "type": "object", "properties": {
                "note": { "type": "string", "description": "What it waits for, in a few words" },
                "clear": { "type": "boolean", "description": "Take the mark off" },
                "wire": wire.clone()
            } }
        },
        {
            "name": "wire_seed",
            "description": "Bring the repository's seed list (files Git ignores that every wire gets, such as licensed assets or a generated bundle a build needs) into a wire that lacks some, as clones. Files the wire has are left as they are. When a build needs an ignored file the list does not name, ask the owner to add it rather than copying it in by hand.",
            "inputSchema": { "type": "object", "properties": {
                "groups":{"type":"array","items":{"type":"string"}},
                "paths":{"type":"array","items":{"type":"string"}},
                "wire": wire.clone()
            } }
        },
        {
            "name": "build_queue",
            "description": "Show maintenance grouped by slot count, --take success during cleanup, the ordered plug queue with active check progress and start estimates, what is running in the repository's build slots, who is waiting in fair dispatch order, estimated starts, backfill opportunities and separate lease limits, and any named locks currently held. Read-only and instant.",
            "inputSchema": { "type": "object", "properties": {"explain":{"type":"boolean","description":"Explain why each waiting job can or cannot start"}} }
        },
        {
            "name":"metrics",
            "description":"Read local scheduling, benchmark, gate and wire creation statistics. Optional FIFO simulation.",
            "inputSchema":{"type":"object","properties":{"replay":{"type":"boolean"}}}
        },
        {
            "name":"artifact",
            "description":"List receipts, inspect a file or verify paths against one invocation and the current Git inputs.",
            "inputSchema":{"type":"object","properties":{"wire":wire.clone(),"path":{"type":"string"},"verify":{"type":"array","items":{"type":"string"}}}}
        }
    ])
}

/// What the server tells a client when it connects.
pub(crate) const INSTRUCTIONS: &str = "Crosstalk gives each agent an isolated Git worktree (a wire) that shares disk space \
with the others, and a queue that merges finished wires onto trunk after the project's checks pass. Call `status` \
first: it says where you are and what the rules are. \
\n\nWork: `wire_new` with a description of 8 to 32 words (`light` for docs and scripts, `no_seed` for compiled code), \
work and commit there with Git, then `plug` with `dry_run`, then `plug`. A landing proves only what its checks test: \
add `checks`, and `evidence_add` for what you verified by hand. After a conflict: `sync`, resolve, commit, plug again. \
A wire is for one piece of work and goes after it lands. Finished work that waits for the owner: `xt wire ready`. \
Give `model`, `session` and `transcript` once, to `status` or `wire_new`. \
\n\nHeavy builds and tests: `build`, or `xt build -- <command>` in a shell with nothing piped after it. One user at a \
time: `xt lock <name> -- <command>`. A refused write: `own`. Find code, notes and tasks: `search`; claim a task with \
`task_update`. Save uncommitted work with `xt checkpoint`. Keep output via `take` or registered scratch. Use `xt build --here -- cargo check` for repeated edits in a wire. When status shows volume maintenance queued, save work and leave the volume until it clears. TEMP expires. With playtest retention, named saves, logs and shots move to playtest-results under the cache. \
`xt du` scans the whole drive only for a configured dedicated volume. \
\n\nWaiting: `build` and `plug` return when done. For a long one use background=true, then `job` with wait_ms=60000; do \
not poll the queues. Read isError and structuredContent.state: only `landed` advanced trunk. After a lost connection \
call `job` without job_id (or `xt job`), then `health` with wire and the preview's head, before repeating a write. \
\n\nThe list holds the tools used most. `xt_cli` runs every other command, and `xt agents guide <topic>` has the \
details: wires, files, plug, builds, search, removal, mcp. Actions of the owner need XT_OWNER=1 on the server, and \
only a person may purge.";

/// The wire a question about the queues is asked from, by name.
fn whose(repo: &Repo, cwd: &Path, args: &Value) -> Option<String> {
    match args["wire"].as_str() {
        Some(name) => Some(name.to_string()),
        None => target(repo, cwd, args).ok().map(|(_, name)| name),
    }
}

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    if Path::new(p).is_absolute() {
        PathBuf::from(p)
    } else {
        cwd.join(p)
    }
}

/// The wire the session is in, and its name.
fn here(repo: &Repo, cwd: &Path) -> Result<(PathBuf, String)> {
    let (root, _) = wire::locate(repo, cwd).context("the session folder is not inside a wire")?;
    let name = repo
        .records()
        .into_iter()
        .find(|r| r.path == root)
        .map(|r| r.name)
        .context("this wire is not registered")?;
    Ok((root, name))
}

/// The wire a call is about: the one it names, or the one the session is in.
fn target(repo: &Repo, cwd: &Path, args: &Value) -> Result<(PathBuf, String)> {
    match args["wire"].as_str().map(str::trim).filter(|w| !w.is_empty()) {
        Some(wanted) => {
            let rec = repo
                .records()
                .into_iter()
                .find(|r| r.name == wanted || crate::repo::same_path(&r.path, Path::new(wanted)))
                .with_context(|| format!("there is no wire named `{wanted}`; `status` lists them"))?;
            if !rec.path.is_dir() {
                anyhow::bail!("the folder of wire `{}` is missing: {}", rec.name, rec.path.display());
            }
            Ok((rec.path, rec.name))
        }
        None => here(repo, cwd).context("pass `wire` to say which wire, or start the session inside one"),
    }
}

/// The client that connected, as it named itself: the stand-in for a model
/// nobody gave.
static CLIENT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The strings of a JSON array; nothing for anything else.
fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// Who an entry is signed with: the wire, and the model, session and
/// transcript the call gives, else the server's variables, else what was
/// saved for the session.
fn author(repo: &Repo, cwd: &Path, args: &Value, given: &crate::ident::Given) -> Result<crate::ident::Author> {
    let wire = match args.get("wire") {
        None => here(repo, cwd).map(|(_, n)| n).unwrap_or_else(|_| "main".into()),
        Some(v) if v.as_str().is_some_and(|w| !w.trim().is_empty()) => target(repo, cwd, args)?.1,
        _ => anyhow::bail!("pass a wire name or omit `wire`"),
    };
    Ok(crate::ident::Author::with(Some(repo), &wire, given))
}

/// A line to add to a reply when the caller did not say who it is.
fn ask_who(a: &crate::ident::Author) -> String {
    match a.missing().as_slice() {
        [] => String::new(),
        missing => format!(
            "\nRecorded as written by {}. Pass {} next time, so that readers can find your conversation.",
            a.line(),
            missing.iter().map(|m| format!("`{m}`")).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// Whether this MCP connection has already received the full session-rules
/// boilerplate on an earlier `status` call.
static SENT_RULES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn string_list(args: &Value, key: &str) -> Result<Vec<String>> {
    let Some(value) = args.get(key) else { return Ok(Vec::new()) };
    let list = value.as_array().with_context(|| format!("{key} must be an array of strings"))?;
    list.iter().map(|v| {
        v.as_str().filter(|s| !s.trim().is_empty()).map(String::from)
            .with_context(|| format!("{key} requires nonempty strings"))
    }).collect()
}

fn flag(args: &Value, key: &str) -> Result<bool> {
    match args.get(key) {
        Some(value) => value.as_bool().with_context(|| format!("{key} must be a boolean")),
        None => Ok(false),
    }
}

pub(crate) const RECOVERY: &str = "After transport loss reconnect to the same repository. Do not retry a write blindly. Call job without job_id, or `xt job` in a shell, first: it tells whether a background job still runs, finished (with its result) or was interrupted. Else check the queue and original head against trunk. If queued, wait. If included, inspect the landing and evidence. Otherwise verify the wire still has the expected head and preview again before deciding to retry. A missing ticket alone proves nothing.";

fn health(repo: &Repo, args: &Value, data: &mut Value) -> Result<String> {
    let wire = args["wire"].as_str();
    if wire.is_some_and(|w| !crate::repo::valid_name(w)) {
        anyhow::bail!("invalid wire name")
    }
    let head = args
        .get("head")
        .map(|value| {
            value
                .as_str()
                .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .context("head must be a full commit ID")
        })
        .transpose()?;
    // Sample the queue before trunk so a landing that completes between
    // the reads cannot appear to have vanished from both.
    let queue = plug::queue(repo);
    let trunk = repo.trunk_commit()?;
    let contains = head.and_then(|id| {
        crate::git::git(&repo.main, ["merge-base", id, &trunk]).ok().map(|base| base.eq_ignore_ascii_case(id))
    });
    let present = wire.map(|w| repo.record(w).is_some_and(|r| r.path.is_dir()));
    let last = wire
        .and_then(|name| crate::checks::records(repo).into_iter().rev().find(|r| r.wire == name))
        .map(|r| json!({"state":r.state,"commit":r.commit,"when_unix":r.when_unix}));
    *data = json!({"state":"ok","version":env!("CARGO_PKG_VERSION"),"repository":repo.main,
        "trunk":trunk,"head":head,"trunk_contains_head":contains,"wire":wire,"wire_present":present,
        "queue":queue,"last_plug":last,"server":{"pid":std::process::id(),"log":log_file(),"jobs_outlive_connection":!held()},"recovery":RECOVERY});
    Ok(serde_json::to_string_pretty(data)?)
}

fn seed_group(repo: &Repo, args: &Value, data: &mut Value) -> Result<String> {
    let preview = args.get("dry_run").is_none() || flag(args, "dry_run")?;
    let group = args["group"].as_str().filter(|s| crate::repo::valid_name(s)).context("invalid seed group name")?;
    let paths = string_list(args, "paths")?;
    if paths.is_empty() {
        anyhow::bail!("provide at least one relative seed pattern")
    }
    if !preview {
        bridge::owner()?;
    }
    let _lock = crate::slots::acquire_quiet(repo, "config.edit")?;
    let mut current = Repo::open(&repo.main)?;
    let before = current.cfg.seed_groups.get(group).cloned().unwrap_or_default();
    let mut after = before.clone();
    let mut added = Vec::new();
    for path in paths {
        let path = path.trim().replace('\\', "/");
        let path = path.trim_end_matches('/');
        if path == "none"
            || path.contains(':')
            || path.split('/').any(|p| matches!(p, "" | "." | "..") || p.eq_ignore_ascii_case(".git"))
        {
            anyhow::bail!("invalid relative seed pattern {path}")
        }
        if !current.cfg.seed.iter().any(|p| p == path) {
            current.cfg.seed.push(path.into());
            added.push(path.to_owned());
        }
        after.push(path.into());
    }
    after.sort();
    after.dedup();
    if !preview {
        current.cfg.seed_groups.insert(group.to_owned(), after.clone());
        current.save_config()?;
    }
    *data = json!({"state":if preview {"preview"}else{"updated"},"group":group,
        "before":before,"after":after,"added_to_seed_list":added});
    Ok(serde_json::to_string_pretty(data)?)
}

fn call(name: &str, args: &Value, cwd: &Path, data: &mut Value, given: &crate::ident::Given) -> Result<String> {
    let author = |r: &Repo, c: &Path, a: &Value| author(r, c, a, given);
    let cwd = cwd.to_path_buf();
    if matches!(name, "xt_cli" | "init" | "volume_create" | "volume_status" | "volume_remove" | "update" | "unlock") {
        return bridge::run(name, args, &cwd, data, given);
    }
    let repo = Repo::open(&cwd)?;
    if !repo.cfg.feedback && name.starts_with("feedback") { anyhow::bail!("feedback is disabled"); }
    if args.get("wire").is_some_and(|v| v.as_str().is_none_or(|s| s.trim().is_empty())) {
        anyhow::bail!("pass a wire name or omit the wire argument");
    }
    match name {
        "health" => health(&repo, args, data),
        "seed_group" => seed_group(&repo, args, data),
        "status" => {
            let all = args["all"].as_bool().unwrap_or(false);
            let quick = args["quick"].as_bool().unwrap_or(false);
            let verbose = flag(args, "verbose")?;
            let mut text = if all || verbose {
                let mut report = crate::status::gather(&repo, &cwd, quick)?;
                if verbose && report.seed.is_some() {
                    report.seed = Some(crate::seed::describe_state(&repo, crate::seed::state(&repo).as_ref()));
                }
                let mut text = crate::status::render(&report, all);
                text.push_str(&crate::slots::describe(&repo));
                text.push_str(&crate::plug::describe_queue(&repo, false));
                text.push_str(&crate::slots::describe_locks(&repo));
                text
            } else {
                crate::status::short(&repo, &cwd, quick)?
            };
            if !SENT_RULES.swap(true, std::sync::atomic::Ordering::Relaxed) {
                if let Some(ctx) = hook::context_for(&cwd, args["model"].as_str().is_some_and(|m| !m.trim().is_empty())) {
                    text.push_str(&ctx);
                }
            }
            Ok(text)
        }
        "metrics" => {
            *data = crate::metrics::report(&repo, flag(args, "replay")?);
            Ok(serde_json::to_string_pretty(data)?)
        }
        "artifact" => {
            use crate::provenance::Command;
            let (root, base) = if args.get("wire").is_some() {
                let (p, _) = target(&repo, &cwd, args)?;
                (p.clone(), p)
            } else {
                (wire::locate(&repo, &cwd).map(|w| w.0).unwrap_or_else(|| repo.main.clone()), cwd.clone())
            };
            let cmd = if args.get("verify").is_some() {
                let paths: Vec<PathBuf> = string_list(args, "verify")?.into_iter().map(Into::into).collect();
                if paths.is_empty() || args.get("path").is_some() {
                    anyhow::bail!("verify needs paths and cannot be combined with path")
                }
                Command::Verify { paths }
            } else if let Some(p) = args.get("path") {
                Command::Inspect { path: p.as_str().context("path must be a string")?.into() }
            } else {
                Command::List
            };
            *data = crate::provenance::query(&repo, &root, &base, cmd)?;
            Ok(serde_json::to_string_pretty(data)?)
        }
        "build_queue" => {
            let mut text = match crate::slots::describe(&repo).as_str() {
                "" => format!("Build slots: all {} free, nobody waiting.\n", repo.build_slots()),
                line => line.to_string(),
            };
            text.push_str(&crate::plug::describe_queue(&repo, false));
            text.push_str(&crate::slots::describe_locks(&repo));
            text.push_str(&crate::slots::outlook(&repo, whose(&repo, &cwd, args).as_deref()));
            if flag(args, "explain")? {
                text.push_str(&crate::slots::explain(&repo));
                text.push_str(&format!("\n{} {}", crate::storage::brief(&repo), crate::storage::SCRATCH_HELP));
            }
            Ok(text)
        }
        "plug_queue" => {
            let rows = crate::plug::queue(&repo);
            let mut text = crate::plug::describe_queue(&repo, true);
            if let Some(note) = crate::admin::notice(&repo) {
                text.push_str(&format!("{note}\n"));
            } else {
                text.push_str(&crate::plug::outlook(&rows, whose(&repo, &cwd, args).as_deref()));
            }
            *data = json!({ "state": "ok", "output": rows });
            Ok(text)
        }
        "wire_new" => {
            crate::admin::admit(&repo)?;
            let wire_name = args["name"].as_str().context("`name` is required")?;
            let full = flag(args, "full")?;
            let by = author(&repo, &cwd, &json!({ "model": args["model"], "session": args["session"], "transcript": args["transcript"] }))?;
            let description = args["description"].as_str().filter(|d| !d.trim().is_empty()).map(String::from);
            let asked = description.is_none();
            let light = flag(args, "light")?;
            let no_build_output = flag(args, "no_build_output")? || light;
            let no_seed = light || flag(args, "no_seed")?;
            let selection = crate::seed::selection(&repo, &string_list(args, "seed_groups")?, &[])?;
            if no_seed && !selection.is_empty() {
                anyhow::bail!("cannot select groups while skipping seeds")
            }
            let purpose = wire::Purpose { description, author: Some(by.clone()), no_build_output, no_seed, selection };
            let from_arg = args.get("from").map(|v| v.as_str().context("from must be a string")).transpose()?;
            let inputs =
                wire::Inputs::validate(&repo, from_arg, &string_list(args, "carry")?, &string_list(args, "own")?)?;
            let mut created = None;
            wire::launch(&repo, wire_name, false, || {
                let made = wire::create(&repo, wire_name, from_arg, flag(args, "verify")?, full, purpose)?;
                *data = json!({ "state": "incomplete", "wire": wire_name, "path": made.record.path, "branch": made.record.branch });
                let (carried, owned) = inputs.apply(&made.record)?;
                created = Some((made, carried, owned));
                Ok(0)
            })?;
            let (made, carried, owned) = created.context("wire did not finish creation")?;
            data["state"] = json!("created");
            let owned_names: Vec<String> = owned.iter().map(|(p, _)| p.clone()).collect();
            let s = made.record.stats.clone().unwrap_or_default();
            let mut text = format!(
                "Wire {} is ready at {}\nbranch {}, {} files in {} ms",
                made.record.name,
                made.record.path.display(),
                made.record.branch,
                s.files,
                made.record.create_ms.unwrap_or(0)
            );
            for (rel, done) in &owned {
                match (done.folders.len(), done.files) {
                    (0, 0) => text.push_str(&format!("\nOwned `{rel}` (already editable).")),
                    (d, f) => text.push_str(&format!("\nOwned `{rel}` (editable: {d} linked folder(s) split, {f} file(s) privatised).")),
                }
            }
            let still_linked: Vec<String> = made
                .record
                .linked
                .iter()
                .filter(|d| crate::links::is_link(&made.record.path.join(d)))
                .cloned()
                .collect();
            let hard = wire::hard_linked_dirs(&repo, &made.record.path, &still_linked, full, &owned_names);
            if !still_linked.is_empty() {
                text.push_str(&format!(
                    "\nRead-only linked folders: {}.",
                    still_linked.join(", ")
                ));
            }
            if !hard.is_empty() {
                text.push_str(&format!(
                    "\nRead-only hard-linked folders: {}.",
                    hard.join(", ")
                ));
            }
            if !still_linked.is_empty() || !hard.is_empty() {
                text.push_str(" Call `own` (or pass `own` on `wire_new`) before editing or running tools that write there.");
            }
            if let Some(c) = made.cargo {
                text.push_str(&format!(
                    "\nBuild output restored ({}); {} workspace crates will rebuild.",
                    human(c.stats.bytes),
                    c.reset
                ));
            }
            for c in &carried {
                text.push_str(&format!("\nCarried `{}` ({} file(s), {}).", c.path, c.files, human(c.bytes)));
            }
            if let Some(src_name) = made.record.from.as_deref() {
                if let Some(src) = repo.record(src_name).filter(|r| r.path.is_dir()) {
                    let missing: Vec<String> = crate::seed::ignored_inputs_in(&src.path)
                        .into_iter()
                        .filter(|rel| std::fs::symlink_metadata(made.record.path.join(rel)).is_err())
                        .collect();
                    if !missing.is_empty() {
                        text.push_str(&format!(
                            "\nIgnored path(s) in `{src_name}` not carried here: {} (pass `carry` on `wire_new`, \
                             install/build here, or ask the owner to run `xt init --add-seed`).",
                            crate::checks::name_some(&missing, 4)
                        ));
                    }
                }
            } else if repo.cfg.seed.is_empty() {
                let deps = crate::seed::unseeded_deps(&repo);
                if !deps.is_empty() {
                    text.push_str(&format!(
                        "\nUnseeded dependency folder(s) in main: {} (ask the owner to run `xt init --add-seed`).",
                        crate::checks::name_some(&deps, 4)
                    ));
                }
            }
            if asked {
                text.push_str("\nIt has no description: call `wire_describe` with 8 to 32 words saying what it is for.");
            }
            text.push_str(&ask_who(&by));
            Ok(text)
        }
        "plug" => {
            let (root, wire_name) = target(&repo, &cwd, args)?;
            let author = author(&repo, &cwd, args)?;
            let base = match args["wire"].as_str().map(str::trim).filter(|w| !w.is_empty()) {
                Some(_) => root.as_path(),
                None => cwd.as_path(),
            };
            if flag(args, "cancel")? {
                if [
                    "group",
                    "with",
                    "dry_run",
                    "checks",
                    "run_checks",
                    "evidence",
                    "keep_wire",
                    "retries",
                    "evidence_note",
                ]
                .iter()
                .any(|k| args.get(*k).is_some())
                {
                    anyhow::bail!("cancel is separate from preview and landing options")
                }
                let running = plug::withdraw(&repo, &wire_name, &author.session)?;
                *data = json!({"state": if running { "stopping" } else { "withdrawn" }});
                return Ok(plug::describe_withdrawn(&wire_name, running));
            }
            let dry_run = flag(args, "dry_run")?;
            let run_checks = flag(args, "run_checks")?;
            if !dry_run && (run_checks || args.get("with").is_some()) {
                anyhow::bail!("with and run_checks require dry_run: true. Nothing was plugged.");
            }
            let keep_wire = flag(args, "keep_wire")?;
            let checks = string_list(args, "checks")?;
            let group = string_list(args, "group")?;
            if !group.is_empty() && args.get("with").is_some() {
                anyhow::bail!("choose with or group")
            }
            if dry_run {
                let with = string_list(args, "with")?;
                let mut preview =
                    plug::preview(&repo, &root, &wire_name, &checks, if group.is_empty() { &with } else { &group })?;
                if run_checks {
                    // The server already ties children to its lifetime.
                    plug::try_checks(&repo, &mut preview, &wire_name)?;
                }
                let (state, code) = preview.verdict();
                *data = json!({ "state": state, "dry_run": true, "preview": preview });
                let text = plug::describe_preview(&preview);
                if code != 0 {
                    anyhow::bail!(text);
                }
                return Ok(text);
            }
            let options = plug::PlugOptions {
                group,
                author,
                keep_wire,
                checks,
                retries: args["retries"].as_u64().unwrap_or(0).min(10) as u32,
                evidence: strings(&args["evidence"]).iter().map(|p| resolve(base, p)).collect(),
                evidence_notes: args["evidence_note"].as_str().map(|n| vec![n.to_string()]).unwrap_or_default(),
            };
            let outcome = plug::plug(&repo, &root, &wire_name, &options)?;
            *data = serde_json::to_value(&outcome)?;
            data["dry_run"] = json!(false);
            data["wire"] = json!(wire_name);
            let text = plug::describe(&outcome);
            // Work that did not land is reported as an error result, as the
            // command reports it with its exit code.
            match outcome {
                plug::Outcome::Landed { .. } | plug::Outcome::UpToDate => Ok(text),
                _ => anyhow::bail!(text),
            }
        }
        "sync" => {
            let (root, _) = target(&repo, &cwd, args)?;
            let s = wire::sync(&repo, &root, args["from"].as_str().filter(|f| !f.trim().is_empty()))?;
            if s.conflicts.is_empty() {
                Ok(s.describe())
            } else {
                anyhow::bail!(s.describe())
            }
        }
        "own" => {
            let deep = args["deep"].as_bool().unwrap_or(false);
            let paths = args["paths"].as_array().map(|a| a.as_slice()).unwrap_or(&[]);
            let reference = args["for"].as_str().filter(|r| !r.trim().is_empty());
            let like = args["like"].as_str().filter(|r| !r.trim().is_empty());
            if paths.is_empty() && reference.is_none() && like.is_none() {
                anyhow::bail!("give `paths`, `for` with a commit or branch, or `like` with a wire or commit");
            }
            let mut total = wire::Owned::default();
            if let Some(what) = like {
                let (root, _) = target(&repo, &cwd, args)?;
                let got = wire::own_like(&repo, &root, what)?;
                total.files += got.files;
                total.folders.extend(got.folders);
            }
            if let Some(reference) = reference {
                let (root, _) = target(&repo, &cwd, args)?;
                let got = wire::own_for(&root, reference)?;
                total.files += got.files;
                total.folders.extend(got.folders);
            }
            // A relative path is read against the named wire, if one is named.
            let base = match args["wire"].as_str() {
                Some(_) => target(&repo, &cwd, args)?.0,
                None => cwd.clone(),
            };
            for p in paths {
                let Some(p) = p.as_str() else { continue };
                let abs = resolve(&base, p);
                let (r, rel) = wire::locate(&repo, &abs).with_context(|| format!("{p} is not inside a wire"))?;
                let got = wire::own(&r, &rel, deep)?;
                total.files += got.files;
                total.folders.extend(got.folders);
            }
            Ok(format!(
                "Now editable: {} linked folder(s) and {} file(s) given their own copy.",
                total.folders.len(),
                total.files
            ))
        }
        "checkpoint" => {
            let (root, wire_name) = target(&repo, &cwd, args)?;
            if args["restore"].as_bool().unwrap_or(false) {
                let c = crate::checkpoint::restore(&repo, &root, &wire_name)?;
                return Ok(format!("Restored the files of checkpoint {} into wire {wire_name}.", &c[..c.len().min(10)]));
            }
            Ok(match crate::checkpoint::save(&repo, &root, &wire_name)? {
                Some(c) => format!(
                    "Saved the uncommitted work of wire {wire_name} as {} on {}.",
                    &c[..c.len().min(10)],
                    crate::checkpoint::ref_for(&wire_name)
                ),
                None => format!("Wire {wire_name} has nothing uncommitted to save."),
            })
        }
        "note_add" => {
            let topic = args["topic"].as_str().context("`topic` is required")?;
            let text = args["text"].as_str().context("`text` is required")?;
            let author = author(&repo, &cwd, args)?;
            notes::add(&repo, topic, text, &author)?;
            Ok(format!("Saved to note `{topic}`.{}", ask_who(&author)))
        }
        "note_search" => {
            if let Some(topic) = args["topic"].as_str() {
                return notes::show(&repo, topic);
            }
            match args["query"].as_str() {
                Some(q) => {
                    let hits = notes::search(&repo, q)?;
                    if hits.is_empty() {
                        return Ok(format!("No note mentions `{q}`."));
                    }
                    Ok(hits.iter().take(20).map(|(t, l)| format!("{t}: {l}")).collect::<Vec<_>>().join("\n"))
                }
                None => Ok(notes::list(&repo)?
                    .iter()
                    .map(|n| format!("{} ({} entries)", n.topic, n.entries))
                    .collect::<Vec<_>>()
                    .join("\n")),
            }
        }
        "search" => {
            if args["skipped"].as_bool().unwrap_or(false) {
                crate::index::update(&repo)?;
                let left_out = crate::index::unsearched(&repo)?;
                if left_out.is_empty() {
                    return Ok("No text file is left out of the index for its size.".to_string());
                }
                let mut text = String::from("Large text files that search cannot see inside:\n");
                for f in &left_out {
                    text.push_str(&format!("  {:>10}  {}  ({})\n", human(f.bytes), f.path, f.place));
                }
                return Ok(text);
            }
            let query = args["query"].as_str().context("`query` is required")?;
            let found = crate::index::search(
                &repo,
                &crate::index::Query {
                    text: query,
                    what: args["what"].as_str().unwrap_or("all"),
                    place: args["in"].as_str().unwrap_or("all"),
                    limit: args["limit"].as_u64().unwrap_or(20) as usize,
                    exact: args["exact"].as_bool().unwrap_or(false),
                },
            )?;
            Ok(crate::index::render(&found, "Call `search` with `skipped: true` to list them."))
        }
        "task_list" => {
            if let Some(id) = args["id"].as_str() {
                let mut one = vec![crate::tasks::get(&repo, id)?];
                crate::tasks::note_standing(&repo, &mut one);
                *data = json!({ "state": "ok", "task": one[0] });
                return Ok(crate::tasks::render_one(&one[0]));
            }
            let mut all = crate::tasks::list(&repo)?;
            crate::tasks::note_standing(&repo, &mut all);
            let include_done = flag(args, "all")?;
            *data = json!({ "state": "ok", "tasks": all.iter().filter(|t| include_done || t.status != "done").collect::<Vec<_>>() });
            Ok(crate::tasks::render(&all, include_done))
        }
        "task_add" => {
            let title = args["title"].as_str().context("`title` is required")?;
            let author = author(&repo, &cwd, args)?;
            let t = crate::tasks::add(&repo, title, args["note"].as_str(), &author)?;
            *data = json!({ "state": "created", "task": t });
            Ok(format!("Created {}: {}{}", t.id, t.title, ask_who(&author)))
        }
        "task_update" => {
            let id = args["id"].as_str().context("`id` is required")?;
            let author = author(&repo, &cwd, args)?;
            let change = crate::tasks::Change {
                status: args["status"].as_str(),
                progress: args["progress"].as_u64().map(|p| p.min(255) as u8),
                note: args["note"].as_str(),
                owner: args["owner"].as_str(),
                takeover: flag(args, "takeover")?,
            };
            let task = crate::tasks::update(&repo, id, &change, &author)?;
            *data = json!({ "state": "updated", "task": task });
            Ok(crate::tasks::render_one(&task) + &ask_who(&author))
        }
        "wire_drop" => {
            let wire_name = args["name"].as_str().context("`name` is required")?;
            let force = args["force"].as_bool().unwrap_or(false);
            let keep: Vec<String> = args["keep"]
                .as_array()
                .map(|a| a.iter().filter_map(|k| k.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let stop_orphans = args["stop_orphans"].as_bool().unwrap_or(false);
            let scratch = match args["scratch"].as_str() {
                None => None,
                Some("keep") => Some(false),
                Some("delete") => Some(true),
                Some(other) => anyhow::bail!("`scratch` is `keep` or `delete`, not `{other}`"),
            };
            let dry_run = flag(args, "dry_run")?;
            let options = wire::DropOptions {
                force,
                keep,
                stop_orphans,
                allow_large_keep: args["allow_large_keep"].as_bool().unwrap_or(false),
                scratch,
                list_links: dry_run,
                verbose: flag(args, "verbose")?,
            };
            let names = match args["group"].as_bool().unwrap_or(false) {
                true => wire::group_of(&repo, wire_name),
                false => vec![wire_name.to_string()],
            };
            if args["when_free"].as_bool().unwrap_or(false) && !dry_run {
                let mut text = String::new();
                let mut rows = Vec::new();
                for name in &names {
                    let (state, said) = match crate::landed::remove_when_free(&repo, name, &options) {
                        Ok(asked) => (asked.state, asked.text),
                        Err(e) => ("refused", format!("Not removed: {name}: {e:#}\n")),
                    };
                    text.push_str(&said);
                    rows.push(json!({ "wire": name, "state": state }));
                }
                // The one state worth acting on first, when there are several.
                let has = |state: &str| rows.iter().any(|r| r["state"] == state);
                let state = ["refused", "kept", "queued", "removed"].into_iter().find(|s| has(s)).unwrap_or("removed");
                *data = json!({ "state": state, "dry_run": false, "wires": rows });
                if state == "refused" {
                    anyhow::bail!(text.trim_end().to_string());
                }
                return Ok(text);
            }
            let mut text = String::new();
            let mut refused = Vec::new();
            let mut blocked = Vec::new();
            for name in &names {
                let one = match dry_run {
                    true => wire::drop_plan(&repo, name, &options).map(|p| {
                        if p.blocked(force) {
                            blocked.push(name.clone());
                        }
                        wire::describe_plan(&p, &options)
                    }),
                    false => wire::drop_wire_with(&repo, name, &options).map(|d| wire::describe_drop(&d)),
                };
                match one {
                    Ok(t) => text.push_str(&t),
                    Err(e) => {
                        text.push_str(&format!("Not removed: {name}: {e:#}\n"));
                        refused.push(name.clone());
                    }
                }
            }
            let state = match (dry_run, refused.is_empty(), blocked.is_empty()) {
                (_, false, _) => "error",
                (true, true, false) => "blocked",
                (true, true, true) => "ready",
                (false, true, _) => "removed",
            };
            *data = json!({ "state": state, "dry_run": dry_run, "wires": names, "blocked": blocked, "errors": refused });
            match refused.is_empty() {
                true => Ok(text),
                false if names.len() == 1 => anyhow::bail!(text.trim_start_matches(&format!("Not removed: {wire_name}: ")).trim_end().to_string()),
                false => anyhow::bail!(text),
            }
        }
        "wire_checks" => {
            let (_, wire_name) = target(&repo, &cwd, args)?;
            let (add, remove) = (strings(&args["add"]), strings(&args["remove"]));
            let rec = match add.is_empty() && remove.is_empty() {
                true => repo.records().into_iter().find(|r| r.name == wire_name).context("this wire is not registered")?,
                false => wire::set_checks(&repo, &wire_name, &add, &remove)?,
            };
            Ok(match rec.checks.is_empty() {
                true => format!("Wire {}'s plug runs the repository's checks only.", rec.name),
                false => format!("Wire {}'s plug also runs: {}.", rec.name, rec.checks.join("; ")),
            })
        }
        "scratch_add" => {
            let (root, wire_name) = target(&repo, &cwd, args)?;
            let base = match args["wire"].as_str().map(str::trim).filter(|w| !w.is_empty()) {
                Some(_) => root.as_path(),
                None => cwd.as_path(),
            };
            let path = resolve(base, args["path"].as_str().context("`path` is required")?);
            let rec = wire::set_scratch(&repo, &wire_name, Some(&path), None)?;
            Ok(format!(
                "Wire {} keeps output in {} folder(s) outside it; removing the wire asks whether to keep or delete them.",
                rec.name,
                rec.scratch.len()
            ))
        }
        "evidence_add" => {
            let files: Vec<PathBuf> = strings(&args["files"]).iter().map(|p| resolve(&cwd, p)).collect();
            let note = args["note"].as_str().filter(|n| !n.trim().is_empty());
            if files.is_empty() && note.is_none() {
                anyhow::bail!("give `files`, a `note`, or both");
            }
            crate::evidence::validate(&files)?;
            let wire_here = match args["landing"].as_str() {
                Some(_) => None,
                None => target(&repo, &cwd, args).ok().map(|(_, name)| name),
            };
            let landed = match &wire_here {
                Some(_) => None,
                None => Some(crate::evidence::landing(&repo, args["landing"].as_str())?),
            };
            let (to, said) = match (&wire_here, &landed) {
                (Some(name), _) => (crate::evidence::Target::Waiting(name), format!("Kept with wire {name}, to go with its landing when it plugs")),
                (None, Some(r)) => (
                    crate::evidence::Target::Landing(&r.commit),
                    format!("Kept with the landing of wire {} ({})", r.wire, &r.commit[..r.commit.len().min(10)]),
                ),
                (None, None) => unreachable!("a landing is looked up when no wire is named"),
            };
            let mut kept = match &to {
                crate::evidence::Target::Waiting(name) => {
                    crate::evidence::add_waiting(&repo, name, &files, args["name"].as_str())?
                }
                crate::evidence::Target::Landing(commit) => {
                    crate::evidence::add(&repo, commit, &files, args["name"].as_str())?
                }
            };
            if let Some(text) = note {
                kept.push(crate::evidence::add_note(&repo, to, text)?);
            }
            Ok(format!("{said}: {}", kept.iter().map(|k| k.display().to_string()).collect::<Vec<_>>().join(", ")))
        }
        "wire_describe" => {
            let text = args["description"].as_str().context("`description` is required")?;
            let (_, wire_name) = target(&repo, &cwd, args)?;
            let by = author(&repo, &cwd, args)?;
            let rec = wire::describe(&repo, &wire_name, text)?;
            Ok(format!("Wire {}: {}{}", rec.name, rec.description, ask_who(&by)))
        }
        "wire_ready" => {
            let (_, wire_name) = target(&repo, &cwd, args)?;
            let clear = args["clear"].as_bool().unwrap_or(false);
            let rec = wire::set_ready(&repo, &wire_name, args["note"].as_str().unwrap_or(""), clear)?;
            Ok(wire::describe_ready(&rec))
        }
        "wire_seed" => {
            let (_, wire_name) = target(&repo, &cwd, args)?;
            let (rec, seeded) = wire::seed(
                &repo,
                &wire_name,
                &crate::seed::selection(&repo, &string_list(args, "groups")?, &string_list(args, "paths")?)?,
            )?;
            let mut text = match crate::seed::describe(&seeded) {
                Some(line) => format!("Wire {}: {line}.", rec.name),
                None => format!("Wire {}: the seed list ({}) names nothing in the main folder.", rec.name, repo.cfg.seed.join(", ")),
            };
            for failed in &seeded.failed {
                text.push_str(&format!("\nNot seeded: {failed}"));
            }
            match seeded.failed.is_empty() {
                true => Ok(text),
                false => anyhow::bail!("{text}"),
            }
        }
        "feedback" => {
            let by = author(&repo, &cwd, args)?;
            let added = crate::feedback::add(
                &repo,
                args["kind"].as_str().filter(|k| !k.trim().is_empty()),
                args["about"].as_str().filter(|a| !a.trim().is_empty()),
                args["text"].as_str().context("`text` is required")?,
                args["same_as"].as_str().filter(|i| !i.trim().is_empty()),
                &by,
            )?;
            let mut text = crate::feedback::added_message(&added);
            if added.show_guide {
                text.push_str(&format!("\n\nFor the next one, the guide:\n\n{}", crate::feedback::guide()));
            }
            text.push_str(&ask_who(&by));
            Ok(text)
        }
        "feedback_list" => {
            if let Some(id) = args["id"].as_str().filter(|i| !i.trim().is_empty()) {
                return Ok(crate::feedback::render_one(&crate::feedback::get(&repo, id)?));
            }
            let mut text = crate::feedback::render_list(
                &crate::feedback::list(&repo),
                args["all"].as_bool().unwrap_or(false),
                repo.cfg.feedback,
            );
            if args["guide"].as_bool().unwrap_or(false) {
                crate::feedback::mark_guide_read(&repo, &author(&repo, &cwd, args)?);
                text.push_str(&format!("\n{}", crate::feedback::guide()));
            }
            Ok(text)
        }
        "feedback_mark" => {
            let state = crate::feedback::State::parse(args["state"].as_str().context("`state` is required: read, resolved or open")?)?;
            let ids: Vec<String> = match &args["ids"] {
                Value::Array(items) => items.iter().filter_map(|i| i.as_str()).map(str::to_string).collect(),
                Value::String(s) => s.split([',', ' ']).filter(|i| !i.trim().is_empty()).map(str::to_string).collect(),
                _ => Vec::new(),
            };
            if ids.is_empty() {
                anyhow::bail!("`ids` is required: entry ids such as f3, or [\"all\"]");
            }
            let by = author(&repo, &cwd, args)?;
            let marked = crate::feedback::mark(
                &repo,
                &ids,
                state,
                args["note"].as_str().unwrap_or(""),
                args["version"].as_str(),
                &by,
            )?;
            Ok(marked.describe())
        }
        other => bridge::run(other, args, &cwd, data, given),
    }
}

/// The folder tools act from: the one the server was started in, unless
/// `repo` names a repository that folder is not inside. Then the repository's
/// main folder, and tools name their wire.
fn session_folder(repo: Option<&Path>) -> Result<PathBuf> {
    let here = crate::procs::long_name(&std::env::current_dir()?).into_owned();
    let Some(wanted) = repo else { return Ok(here) };
    let wanted_main = Repo::on_host(wanted)
        .with_context(|| format!("--repo {}: not a repository", wanted.display()))?
        .main;
    let same = |a: &Path, b: &Path| a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase();
    match Repo::on_host(&here) {
        Ok(r) if same(&r.main, &wanted_main) => Ok(here),
        _ => Ok(wanted_main),
    }
}

fn response(text: String, data: Value, failed: bool) -> Value {
    json!({"content":[{"type":"text","text":text}], "structuredContent":data, "isError":failed})
}

fn failure(e: anyhow::Error, mut data: Value) -> Value {
    if let Some(c) = e.downcast_ref::<crate::tasks::ClaimConflict>() {
        data = json!({"state":"owned","id":c.id,"owner":c.owner});
    }
    if data.is_null() {
        data = json!({"state":"error"});
    }
    response(format!("{e:#}"), data, true)
}

/// Call a tool and put what came of it into a result. A tool that panics
/// ends its own call, not the server.
pub(crate) fn execute(name: &str, args: &Value, cwd: &Path, given: &crate::ident::Given) -> Value {
    let mut data = Value::Null;
    let outcome = catch_unwind(AssertUnwindSafe(|| call(name, args, cwd, &mut data, given)));
    settle(name, data, outcome)
}

fn settle(name: &str, mut data: Value, outcome: std::thread::Result<Result<String>>) -> Value {
    match outcome {
        Ok(Err(e)) => failure(e, data),
        Ok(Ok(text)) => {
            if data.is_null() {
                data = json!({"state":"ok"});
            }
            response(text, data, false)
        }
        Err(panic) => {
            let why = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("no reason given");
            let text = format!(
                "`{name}` stopped on an internal error in Crosstalk: {why}. The server is still running. The call may have \
                 stopped part way: check `status` and `health` before you repeat a write."
            );
            response(text, json!({ "state": "error", "internal": true, "tool": name, "before": data }), true)
        }
    }
}

/// The reply about a job: its result once it has one, else how it stands.
fn job_reply(repo: &Repo, job: &crate::jobs::Job, state: crate::jobs::State) -> Result<Value> {
    if state == crate::jobs::State::Finished {
        return crate::jobs::result(repo, job);
    }
    let (mut text, data) = crate::jobs::describe(repo, job, state);
    if state == crate::jobs::State::Running {
        text.push_str(&format!(
            "\nPoll job with job_id {} and wait_ms up to 60000. {} Any later connection, or `xt job {}`, can read it.",
            job.id,
            match job.held {
                true => "The program that runs this server ends the job if this connection is lost; it is then `interrupted`.",
                false => "It runs on if this connection is lost.",
            },
            job.id
        ));
    }
    Ok(response(text, data, state == crate::jobs::State::Lost))
}

fn dispatch(known: &mut crate::ident::Given, name: &str, mut args: Value, cwd: &Path) -> Result<Value> {
    if name == "job" {
        let wait = match args.get("wait_ms") {
            None => 0,
            Some(n) => n.as_u64().filter(|n| *n <= 60000).context("wait_ms must be 0..60000")?,
        };
        let repo = Repo::open(cwd)?;
        let Some(id) = args.get("job_id") else {
            let (text, data) = crate::jobs::list(&repo);
            return Ok(response(text, data, false));
        };
        let id = id.as_str().context("job_id must be a string")?;
        let (job, state) = crate::jobs::poll(&repo, id, std::time::Duration::from_millis(wait))?;
        return job_reply(&repo, &job, state);
    }
    let background = flag(&args, "background")?;
    for (key, slot) in
        [("model", &mut known.model), ("session", &mut known.session), ("transcript", &mut known.transcript)]
    {
        if let Some(v) = args[key].as_str().filter(|s| !s.trim().is_empty()) {
            *slot = Some(v.to_owned());
        }
    }
    known.fallback_model = CLIENT.get().cloned();
    // Jobs are kept in the repository's state: before `init` there is none,
    // and the call is simply made.
    if let (true, Ok(repo)) = (background, Repo::open(cwd)) {
        if let Some(args) = args.as_object_mut() {
            args.remove("background");
        }
        let job = crate::jobs::start(&repo, name, &args, cwd, known)?;
        return job_reply(&repo, &job, crate::jobs::State::Running);
    }
    Ok(execute(name, &args, cwd, known))
}

/// The server's log: when it started, each call, and why it ended. A log
/// without an end is a server that was stopped from outside.
static LOG_FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn log_file() -> Option<&'static PathBuf> {
    LOG_FILE.get()
}

/// Open the log once the repository has a place for it.
fn open_log(cwd: &Path) {
    if LOG_FILE.get().is_some() {
        return;
    }
    let Ok(repo) = Repo::on_host(cwd) else { return };
    if !repo.initialised { return; }
    let dir = repo.state.join("mcp");
    let mut old: Vec<PathBuf> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect();
    old.sort();
    // Named by when they started, so the oldest come first.
    for path in &old[..old.len().saturating_sub(49)] {
        let _ = std::fs::remove_file(path);
    }
    let path = dir.join(format!("{}-{}.log", crate::repo::now_unix(), std::process::id()));
    if crate::say::to_file(&path).is_ok() {
        let _ = LOG_FILE.set(path);
        eprintln!("started: xt {} in {}", env!("CARGO_PKG_VERSION"), cwd.display());
    }
}

/// A message, or the id of one that cannot be read, so that its sender gets
/// an answer instead of waiting for one.
fn read_message(line: &[u8]) -> std::result::Result<Value, Option<Value>> {
    serde_json::from_slice(line).map_err(|_| {
        let id = serde_json::from_str::<Value>(&String::from_utf8_lossy(line)).ok()?.get("id")?.clone();
        (id.is_string() || id.is_number()).then_some(id)
    })
}

/// Whether this server's host ends a background job together with the server.
static HELD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

pub(crate) fn held() -> bool {
    HELD.get().copied().unwrap_or(false)
}

pub fn serve(repo: Option<&Path>, all_tools: bool) -> Result<()> {
    ALL_TOOLS.store(all_tools, std::sync::atomic::Ordering::Relaxed);
    let _ = HELD.set(crate::procs::held_by_host());
    // Checks started by `plug` must not outlive a server that is killed.
    let _tie = crate::procs::Tie::new();
    std::env::set_var("XT_MCP_CHILD", "1");
    let cwd = session_folder(repo)?;
    open_log(&cwd);
    let ended = talk(&cwd, &mut std::io::stdin().lock(), &mut std::io::stdout());
    match &ended {
        Ok(()) => crate::say::last(format_args!("ended: the client closed the connection")),
        Err(e) => crate::say::last(format_args!("ended: {e:#}")),
    }
    ended
}

fn talk(cwd: &Path, input: &mut impl BufRead, out: &mut impl Write) -> Result<()> {
    let mut known = crate::ident::Given::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line).context("could not read from the client")? == 0 {
            return Ok(());
        }
        let msg = match read_message(&line) {
            Ok(msg) => msg,
            Err(id) => {
                if !line.trim_ascii().is_empty() {
                    eprintln!("skipped a message of {} bytes that is not JSON in UTF-8", line.len());
                }
                if let Some(id) = id {
                    let error = json!({ "code": -32700, "message": "the message is not valid UTF-8; nothing was done" });
                    send(out, &json!({ "jsonrpc": "2.0", "id": id, "error": error }))?;
                }
                continue;
            }
        };
        let id = msg.get("id").cloned();
        let method = msg["method"].as_str().unwrap_or("");
        let reply: Option<std::result::Result<Value, (i64, String)>> = match method {
            "initialize" => Some(Ok({
                let client = &msg["params"]["clientInfo"];
                if let Some(name) = client["name"].as_str() {
                    let version = client["version"].as_str().map(|v| format!(" {v}")).unwrap_or_default();
                    eprintln!("client: {name}{version}");
                    let _ = CLIENT.set(format!("via {name}{version}"));
                }
                json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "crosstalk", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS
            })
            })),
            "ping" => Some(Ok(json!({}))),
            "tools/list" => {
                // Read at each listing, so that turning feedback on needs no restart.
                let feedback = Repo::on_host(cwd).map(|r| r.initialised && r.cfg.feedback).unwrap_or(false);
                Some(Ok(json!({ "tools": listed(feedback) })))
            }
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or("");
                let args = msg["params"].get("arguments").cloned().unwrap_or(json!({}));
                open_log(cwd);
                let began = std::time::Instant::now();
                eprintln!("call: {name}");
                // A call that panics outside its tool must not end the server either.
                let result = catch_unwind(AssertUnwindSafe(|| dispatch(&mut known, name, args, cwd)))
                    .unwrap_or_else(|panic| Ok(settle(name, Value::Null, Err(panic))))
                    .unwrap_or_else(|e| failure(e, Value::Null));
                let how = if result["isError"] == json!(true) { "error" } else { "ok" };
                eprintln!("done: {name} {how} in {} ms", began.elapsed().as_millis());
                Some(Ok(result))
            }
            _ if id.is_some() => Some(Err((-32601, format!("method not found: {method}")))),
            _ => None, // a notification: no reply
        };
        if let (Some(id), Some(reply)) = (id, reply) {
            send(
                out,
                &match reply {
                    Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    Err((code, message)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
                },
            )?;
        }
    }
}

fn send(out: &mut impl Write, body: &Value) -> Result<()> {
    writeln!(out, "{body}").and_then(|()| out.flush()).context("could not write to the client")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_that_panics_is_an_error_result() {
        let outcome = catch_unwind(|| -> Result<String> { panic!("no such index {}", 7) });
        let reply = settle("plug", json!({"state":"incomplete"}), outcome);
        assert_eq!(reply["isError"], true);
        assert_eq!(reply["structuredContent"]["internal"], true);
        assert_eq!(reply["structuredContent"]["before"]["state"], "incomplete");
        assert!(reply["content"][0]["text"].as_str().unwrap().contains("no such index 7"), "{reply}");
    }

    #[test]
    fn a_message_that_cannot_be_read_is_answered_when_it_has_an_id() {
        assert!(read_message(br#"{"id":1,"method":"ping"}"#).is_ok());
        assert_eq!(read_message(b"{\"id\":7,\"method\":\"ping\",\"x\":\"\xff\"}"), Err(Some(json!(7))));
        assert_eq!(read_message(b"{\"method\":\"ping\",\"x\":\"\xff\"}"), Err(None));
        assert_eq!(read_message(b"not json"), Err(None));
    }
}
