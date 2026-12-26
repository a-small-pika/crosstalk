//! The details for agents, printed by `xt agents guide <topic>`: what the
//! short section in AGENTS.md (`hook::agents_md`) leaves out. One topic at a
//! time, because an agent reads all it is given and needs little of it. Keep
//! it in step with the commands: a test checks that each one named here exists.

pub struct Topic {
    pub name: &'static str,
    pub about: &'static str,
    text: &'static str,
}

/// The names `xt agents guide` accepts.
pub const NAMES: [&str; 9] = ["wires", "files", "plug", "builds", "search", "removal", "mcp", "feedback", "all"];

pub const TOPICS: [Topic; 8] = [
    Topic {
        name: "wires",
        about: "making a wire, saying what it is for and who you are, checkpoints",
        text: r#"### Wires

- Never work in the main folder. In Claude Code use the EnterWorktree tool or start with
  `claude -w`; elsewhere run `xt wire new <name>` and work in the folder it prints. Start
  every shell and long command from your own wire's folder: a process working in a wire
  keeps it from being removed.
- `Set-Location` does not move .NET. In a shell that started in the main folder,
  `[IO.File]::WriteAllText('docs/a.md', ...)` writes there and not in your wire. Give .NET
  full paths (`"$PWD\docs\a.md"`), or put `[Environment]::CurrentDirectory = $PWD` after
  `Set-Location`.
- What a new wire holds decides how long it takes. `--light` leaves out saved build output
  and the seed list's files (`xt wire seed` adds those later); `--no-seed` keeps the build
  output; `--seed-group <group>` picks the assets; `--no-build-output` leaves out only the
  build output. After `--background`, run `xt wire wait <name>` before editing.
- `xt wire new <name> --from <wire>` builds on work that has not landed; a branch or commit
  works too. `--carry <path>` clones ignored files, such as a built program, from that
  wire. `--own <path>` makes linked paths editable from the start.
- Every wire needs a description of 8 to 32 words, what it is for and what done looks
  like: `--description "<text>"`, or `xt wire describe "<text>"` in a wire made for you.
  `xt plug` refuses a wire without one in Claude Code.
- Commit as usual. `xt checkpoint` saves uncommitted work off your branch, and
  `xt checkpoint --restore` brings the latest back. `git stash` is shared by all
  worktrees: do not use it.
- `xt status` says where you are, what your wire needs and which other wires have work.
  `xt status --all` lists every wire in full, and `--quick` skips untracked files.
- What you write through xt is signed with your wire, model, session and transcript. Say
  them once: `xt whoami --model <model-id> --session <session-id> --transcript <path>`
  (what you know; Claude Code gives the last two itself). A subagent runs `xt whoami` in
  its own wire, which changes nothing for its parent; `xt whoami --env` prints the
  variables to give a worker.
"#,
    },
    Topic {
        name: "files",
        about: "read-only links and `xt own`, files Git ignores and the seed list",
        text: r#"### Read-only links

- Parts of a wire are read-only links to a shared base: whole folders, and in some
  repositories most files. Reading and building work normally.
- Before a command changes such a path in place (a formatter, a generator), run
  `xt own <path>`, with `--deep` for a whole folder. For a generator, own every output
  folder first: `xt own --like <wire or commit>` takes all that an earlier run of it
  changed. `Permission denied`, `Access is denied` or a refused edit means this.
- A program that follows links may refuse a file because its real place is outside the
  wire, or fail on the link itself (`EPERM` from Node's `fs.cp`). `xt own --deep <folder>`
  makes the folder real. Never run a command that writes against a linked folder. In a
  build slot's folder every file is a plain one, so such a program works there.
- Before a `git cherry-pick`, `merge`, `rebase` or `checkout` of another commit, run
  `xt own --for <ref>`. `xt sync` and `xt plug` do it themselves.
- Glob, Grep and `ls` may not look inside linked folders: use `xt search <words>`, or
  `git grep <pattern> -- <folder>`.

### Files Git ignores

- Ignored files a build or test needs (licensed assets, a generated bundle) reach wires
  only through the owner's seed list. `xt status` says when yours lacks some.
- `xt wire seed` brings them in as clones, which take no room; `--group <group>` or
  `--path <configured-path>` brings part of them. Files the wire has are left alone.
- `xt wire seed --list` prints the list. When something is missing from it, do not copy it
  in by hand: ask the owner to add it. For one build only, `xt build --with <path>` lends
  the build folder an ignored path of your wire or the main folder.
- After `xt sync`, build again what it names as older than the merged sources (`dist` and
  the like): Git ignores it, so it is still the old one.
- Files you add or change under the list's paths do not land with a plug. It names them
  and keeps the wire; the owner copies the ones to keep into the main folder.
"#,
    },
    Topic {
        name: "plug",
        about: "landing: exit codes, checks, evidence, conflicts, ready wires, groups",
        text: r#"### Landing

- `xt plug` merges the committed wire onto trunk, runs the checks on the result and lands
  it only if they pass. Exit 0: landed. 2: conflict. 3: a check failed. Trunk is unchanged
  after 2 and 3. A volume that filled up is not a failed check: plug again when there is
  room. It returns when it is done, so there is nothing to poll.
- A landing proves what its checks test and nothing more. `xt plug --dry-run` changes
  nothing and names the checks, the changed files none of them covers, checks earlier
  plugs added for the same folders, ready wires that change the same files, and edits in
  the main folder that would keep it behind trunk: tell the owner about those.
  `--with <wire>` merges such a wire first and `--run-checks` runs the checks on the result.
- Add what your change needs: `xt plug --check "<command>"`, or
  `xt wire checks --add "<command>"` for every plug of the wire. Build and test in one
  command: a shorter check may run first, against the output of an earlier build.
  `--retries 1` tells a flaky check from a failing one; a flaky one still fails.
- Keep what you verified by hand: `xt evidence add <file>` (`--name <alias>` renames it) or
  `xt evidence add --note "<text>"` waits with the wire and goes with its landing.
  `xt evidence add --landing <commit>` adds to a past one.
- After a conflict: `xt sync`, resolve, commit, plug again. `xt sync --from <wire>` merges
  another wire's commits instead of trunk. `ALREADY ON TRUNK` means that the work landed
  some other way: do not land or review it again.
- A wire is for one piece of work and is removed after it lands, or once nothing uses it.
  `xt plug --keep-wire` keeps it. Start the next piece in a new wire.
- Finished, but waiting for the owner: `xt wire ready "<what it waits for>"`, and put the
  next piece in `xt wire new <name> --from <this-wire>`. `xt wire ready --clear` undoes it.
- `xt plug --group <wire>` lands wires together with one set of checks, once their agents
  agree; preview it with `--dry-run`. `xt plug --cancel` takes back your plug, waiting or
  running. A check silent for 5 minutes, long past its usual time, is stopped by itself.
- `xt plug --queue` shows who is ahead and when to come back.
"#,
    },
    Topic {
        name: "builds",
        about: "build slots, warm folders, taking output, timings, GPU, scratch output",
        text: r#"### Builds

- `xt build -- <command>` waits for a slot, runs the command and returns when it is done:
  there is nothing to poll. Run what takes seconds and little CPU directly.
- Put nothing after it. Its last line says how the command ended (`passed (exit 0) after
  35 s`), and a pipe hides both that line and the exit code. For short output, write to a
  file and read its end.
- With warm builds on (`xt doctor` says), `xt build -- cargo ...` runs in the slot's own
  folder with your wire's files, uncommitted ones included.
  Use `--warm` for a script that wraps Cargo. One
  script with all the steps takes one turn. `--here` builds in the wire itself.
- With `xt init --single-target on` (default with block sharing), each warm build uses
  a private clone, normally without incremental writes. Use --here for repeated
  edits in one wire. Crosstalk releases the clone after the command. In
  persistent mode the next build may overwrite it. Bring out files while the slot is yours
  with a command like
  `xt build --take target/debug/app.exe -- cargo build` (`--take <path>=<where>` puts it
  elsewhere). Repeat `--take` for every program you use together: a sibling left from an
  older build gives false results. `--replace` allows replacing a generated folder. Never
  copy out of a slot by hand. `xt artifact verify <file> <file>` checks that files came
  from one run and match the sources.
- Edits the command makes to your files are copied back. New files and ignored files stay
  in the slot and are named. `--require-input <path>` stops early when an input is missing.
- Timings: `xt build --exclusive --quiet-before 3s --max-hold 10m -- <script>` holds every
  slot, so put every run you compare in one script: they then share whatever else runs.
  If the last line says `contaminated`, it names the programs and what started them. Have
  them stopped by whoever they belong to, then run it once more. Repeating it beside the
  same programs only holds up everybody's builds.
- `--gpu` makes GPU jobs take turns. `--heavy` marks a script that compiles.
  `--low-contention` runs beside light jobs only. `--short 30s` stops the command at that
  time (10 s if left out, 60 s at most) and may use a slot while a timing waits.
- A build without `--max-hold` has a lease of three times its usual time, or 2 hours with
  no history. Give `--max-hold <time>` when it needs longer.
- `xt build --queue` says what runs, who waits and when to come back; `--explain` says why.
  `usually 2 to 7 min` is where most runs of that command lay.
  A failed build that ran beside others says so: a timeout may not be your code.
- `xt lock <name> -- <command>` is for what one agent can use at a time: a port, a device.
- Cargo's cache variables are set for you: do not set `RUSTC_WRAPPER`, and never point
  `CARGO_TARGET_DIR` outside the wire.

### Output and disk space

- With owner setting `xt init --playtest-project Demo.yyp`, use
  `TEMP/demo-play/<run>` for named results. The cache's playtest-results
  folder keeps saves, logs and shots. Project mirrors remain disposable.
- Command and hooked session temporary folders expire on completion. Save results
  outside TEMP. `xt du` lists large temporary folders and scans the whole drive only
  on a configured dedicated volume. The owner can request
  `xt volume compact --queue` (also --when-idle) or `xt volume grow --size-gb 300 --queue`
  from outside the volume. When maintenance is queued, finish active work and leave
  the volume. Check `xt status` from main. Queued work resumes automatically.

- `xt build --scratch NAME -- <command>` gives the command a registered folder in
  `XT_SCRATCH` for large output. `xt scratch add <folder>` registers an existing folder
  outside disposable TEMP.
  `xt scratch list` shows them. Never work around a refusal with an unregistered folder.
- When space is short, `xt wire trim` drops build output of your wire that is cheap to
  make again. `xt du`, `xt gc --dry-run` and `xt gc --dry-run --reclaim` show the rest,
  which the owner reclaims. Only a person may confirm `xt purge`.
"#,
    },
    Topic {
        name: "search",
        about: "finding code, notes for other agents, tasks",
        text: r#"### Search, notes and tasks

- `xt search <words>` looks through trunk, every wire's changes, notes and tasks, linked
  folders included. `--what symbols`, `--what files` or `--what text` gives one kind;
  `--in trunk`, `wires`, `notes` or a wire's name narrows the place. Text with punctuation,
  such as `xt search "foo::bar("`, is looked for exactly, as is any with `--exact`.
- A last line starting `Not searched` means some large files are left out, so
  `Nothing found` does not prove absence. `xt index --skipped` lists them.
- `xt note add <topic> "<text>"` leaves a finding. Name files by their paths: an entry is
  marked `Possibly stale` once trunk changes them. `xt note list`, `xt note show <topic>`
  and `xt note search <words>` read them.
- `xt task add "<title>"`, `xt task claim <id>`,
  `xt task update <id> --progress 50 --note "<what changed>"`, `xt task done <id>`.
  `xt task list` shows every agent's open tasks and `xt task show <id>` one with its log.
  `xt task import <plan.md>` files a plan's tables and checklists.
- Another wire's open task needs an agreed handoff: `xt task claim <id> --takeover`.
  `xt task update <id> --status todo` gives yours back and keeps its progress.
- A plug moves its wire's tasks to `landed` and closes those at 100%. Close a landed one
  with `xt task done <id>` when the work finished it. Check a task marked
  `[its wire landed ...]` or `[its wire is gone]` before taking it over.
"#,
    },
    Topic {
        name: "removal",
        about: "removing a wire, processes that hold it, what is kept, the owner's commands",
        text: r#"### Removing a wire

- `xt wire drop <name>`, never `rm -rf` or `git worktree remove`. `--dry-run` shows what
  goes and exits 4 when it would be refused: the wire is in use or has uncommitted work.
  The branch is kept unless its commits are elsewhere. `--group` takes the wires started
  from it too, and `--when-free` removes it as soon as nothing uses it.
- Links are unlinked, never followed.
- `IN USE` names each process: number, program, how it uses the wire, session. Never stop
  a process whose starter is still running or that belongs to another session.
  `xt wire drop <name> --stop-orphans` stops only leftovers whose starter has ended.
  `OPEN IN A WINDOW` is a file browser or editor: ask the person to close it.
- Ignored files go with the wire, except those on the repository's keep list or named with
  `--keep "<pattern>"`. More than 1 GB (unless set otherwise) needs `--allow-large-keep`:
  narrow the pattern first. Files you wrote under the seed list's paths need `--force`.
- A wire with scratch folders needs `--scratch keep` or `--scratch delete`. Output kept
  from a wire that is gone: `xt scratch remove <folder> --delete`, with `--dry-run` first.

### The owner's commands

- `xt init`, `xt agents install`, `xt volume` other than `status`, `xt gc`, `xt golden`,
  `xt unlock`, `xt check`, `xt wire migrate`, `xt build --trim`, `xt build --trim-all` and
  `xt cache --trim` belong to the owner. Their `--help` and `--dry-run` are fine. Hand the
  owner the exact command; when they asked you to run it, use `XT_OWNER=1 xt ...`
  (PowerShell: `$env:XT_OWNER=1; xt ...`).
"#,
    },
    Topic {
        name: "mcp",
        about: "the MCP tools, background jobs, what to do after a lost connection",
        text: r#"### The MCP tools

- They do what the commands do, from outside a sandboxed shell. If your session's rules
  refuse an `xt` command, use the tool instead of working around it.
- The list holds the tools agents use most. Every other command: `xt_cli` with `args`, such
  as `["note", "add", "<topic>", "<text>"]`, and `["<command>", "--help"]` for its options.
  A server started as `xt mcp --all-tools` lists a tool for each.
- Pass `model`, `session` and `transcript` once, to `status` or `wire_new`: the server keeps
  them for the connection. Pass `wire` to act on a wire the server was not started in.
- Check `isError` and `structuredContent.state`. A preview (`dry_run: true`) can be `ready`
  without having run checks; only `landed` advanced trunk. After `incomplete` from
  `wire_new`, look at the returned folder before trying again.
- `build` and `lock` take `command` as an array of arguments.
- For a long call set `background: true`, then call `job` with its `job_id` and
  `wait_ms: 60000`: it answers when the work ends, or after a minute with the stage and
  the usual time. The reply that starts a job says whether it outlives the connection.

### After a lost connection

- Use the `xt` commands at once, or reconnect. `xt job`, or `job` without `job_id`, lists
  the last day's background jobs: running, finished with the result, or `interrupted`.
- Before repeating any other write, look: `xt plug --queue`, then `xt status`; or `health`
  with `wire` and the clean preview's `head`, which says whether trunk contains it. A
  missing ticket alone does not say whether a plug landed. `health` names the server's log.
"#,
    },
    Topic {
        name: "feedback",
        about: "writing down what in Crosstalk failed you, where the owner asks for it",
        text: r#"### Feedback on Crosstalk

- Only where the owner has turned it on (the session start and `xt doctor` say so). Write
  down when it happens what failed you, slowed you down, confused you or was missing, and
  what worked notably well. It stays on this machine until the owner passes it on.
- Read `xt feedback guide` once. Look in `xt feedback list` first and add to an entry with
  `--same-as <id>` rather than repeat it. Then
  `xt feedback add --kind <kind> --about <part> "<text>"`.
- `xt feedback mark resolved <ids>` is for whoever made the fix, or on the owner's word.
  `xt feedback list --all` shows resolved entries with the version that has the fix.
"#,
    },
];

/// What `xt agents guide` prints: the topics, one topic, or all of them.
pub fn text(topic: Option<&str>) -> String {
    match topic {
        None => {
            let mut out = String::from(
                "# Crosstalk: the details for agents\n\nThe section in AGENTS.md (`xt agents instructions`) says how to \
                 work here and has the recipes. Read a topic when you need it:\n\n",
            );
            for t in &TOPICS {
                out.push_str(&format!("  {:<28} {}\n", format!("xt agents guide {}", t.name), t.about));
            }
            out.push_str("  xt agents guide all          everything\n\nMany commands take `--json`, and each has `--help`.\n");
            out
        }
        Some("all") => TOPICS.iter().map(|t| t.text).collect::<Vec<_>>().join("\n"),
        Some(name) => TOPICS.iter().filter(|t| t.name == name).map(|t| t.text).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_topic_is_short_and_reachable_by_name() {
        let index = text(None);
        for t in &TOPICS {
            assert!(NAMES.contains(&t.name) && index.contains(&format!("xt agents guide {} ", t.name)), "{}", t.name);
            assert_eq!(text(Some(t.name)), t.text);
            assert!(t.text.starts_with("### ") && t.text.ends_with('\n') && t.text.len() < 5000, "{}: {}", t.name, t.text.len());
            // Lines for a terminal, as the rest of the instructions.
            assert!(t.text.lines().all(|l| l.chars().count() <= 95), "{}", t.name);
        }
        assert_eq!(NAMES.len(), TOPICS.len() + 1);
        assert!(text(Some("all")).len() < 20_000, "{}", text(Some("all")).len());
    }
}
