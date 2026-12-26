// First: its macros are what every other module says things with.
#[macro_use]
mod say;

mod admin;
mod already;
mod artifact;
mod base;
mod budget;
mod cache;
mod cargo;
mod checkpoint;
mod checks;
mod doctor;
mod evidence;
mod feedback;
mod fsclone;
mod gc;
mod git;
mod guide;
mod hook;
mod housekeep;
mod ident;
mod index;
mod jobs;
mod landed;
mod links;
mod mainfollow;
mod mcp;
mod metrics;
mod notes;
mod owner;
mod playtests;
mod plug;
mod procs;
mod provenance;
mod purge;
mod pwsh;
mod repo;
mod rustcache;
mod seed;
mod setup;
mod slots;
mod status;
mod storage;
mod symbols;
mod tasks;
mod temporary;
mod trace;
mod trunkcheck;
mod tui;
mod update;
mod volume;
mod warm;
mod web;
mod wire;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

use repo::{human, Repo, Tier};

#[derive(Parser)]
#[command(
    name = "xt",
    version,
    about = "Crosstalk: copy-on-write wires for many agents on one Git repository",
    arg_required_else_help = true
)]
struct Cli {
    /// For people: show the wires, tasks, notes, feedback, builds and
    /// landings as views to scroll, filter and open, with the keys or the
    /// mouse. `xt --interactive` opens on the status; with a command that
    /// lists or shows (`xt task list -i`, `xt feedback show f3 -i`) it opens
    /// on that. Without it, commands print plain text for agents.
    #[arg(long, short = 'i', global = true)]
    interactive: bool,
    /// Print machine-readable JSON where the command supports it.
    #[arg(long, global = true)]
    json: bool,
    /// The model writing, as the agent knows it: recorded with notes, tasks
    /// and wires (else XT_MODEL, else what `xt whoami` saved).
    #[arg(long, global = true, value_name = "ID")]
    model: Option<String>,
    /// The conversation's session id (else XT_SESSION).
    #[arg(long, global = true, value_name = "ID")]
    session: Option<String>,
    /// Where the conversation's transcript is (else XT_TRANSCRIPT).
    #[arg(long, global = true, value_name = "PATH")]
    transcript: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

/// Where `--interactive` opens for a command, or why it has nothing to show
/// for it.
fn views_for(cmd: Option<&Cmd>) -> Result<tui::Start> {
    use tui::{Start, Tab};
    let at = |tab| Ok(Start { tab, select: None, all: false });
    let on = |tab, key: &str| Ok(Start { tab, select: Some(key.to_string()), all: true });
    match cmd {
        None | Some(Cmd::Status { .. }) => at(Tab::Status),
        Some(Cmd::Wire { cmd: WireCmd::List }) => at(Tab::Wires),
        Some(Cmd::Task { cmd: TaskCmd::List { all } }) => Ok(Start { tab: Tab::Tasks, select: None, all: *all }),
        Some(Cmd::Task { cmd: TaskCmd::Show { id } }) => on(Tab::Tasks, id),
        Some(Cmd::Note { cmd: NoteCmd::List }) => at(Tab::Notes),
        Some(Cmd::Note { cmd: NoteCmd::Show { topic } }) => on(Tab::Notes, topic),
        Some(Cmd::Feedback { cmd: FeedbackCmd::List { all } }) => Ok(Start { tab: Tab::Feedback, select: None, all: *all }),
        Some(Cmd::Feedback { cmd: FeedbackCmd::Show { id } }) => on(Tab::Feedback, id),
        Some(Cmd::Plug { queue: true, .. }) => at(Tab::Landings),
        Some(Cmd::Build { queue: true, .. }) => at(Tab::Builds),
        Some(_) => bail!(
            "`--interactive` shows views of what is there; this command does something, and runs without it. \
             Views open from `xt -i`, `xt status -i`, `xt wire list -i`, `xt task list -i`, `xt task show <id> -i`, \
             `xt note list -i`, `xt note show <topic> -i`, `xt feedback list -i`, `xt feedback show <id> -i` and \
             `xt build --queue -i`"
        ),
    }
}

// Parsed once per run: the size of its largest variant does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Cmd {
    /// Set Crosstalk up in this repository.
    Init {
        /// Where wires are created (default: .claude/worktrees in the repository).
        #[arg(long)]
        wires_root: Option<PathBuf>,
        /// Where Crosstalk keeps bases and snapshots (default: beside the repository).
        #[arg(long)]
        xt_dir: Option<PathBuf>,
        /// A folder wires link to the base instead of holding (repeatable).
        #[arg(long)]
        link: Vec<String>,
        /// Link every top-level folder. Fastest; folders become real when edited.
        #[arg(long)]
        link_all: bool,
        /// Choose from history: folder links for very large folders, real
        /// folders where edits are frequent, hard links for the rest.
        #[arg(long)]
        link_auto: bool,
        /// Hard-link files to the base instead of cloning them.
        #[arg(long)]
        hardlink: bool,
        /// A folder to keep as real, writable clones under --hardlink (repeatable).
        #[arg(long)]
        real: Vec<String>,
        /// A command every plug must pass, run in the merged tree (repeatable).
        /// Given with or without --check-when, the checks named replace the
        /// ones set before.
        #[arg(long)]
        check: Vec<String>,
        /// A check that runs only when a plug changes files under the paths:
        /// a comma-separated list, then the command (repeatable). `*` stands
        /// for part of a name and `**` for any folders, as in
        /// --check-when "crates/**,Cargo.lock" "cargo test".
        #[arg(long, num_args = 2, value_names = ["PATHS", "COMMAND"])]
        check_when: Vec<String>,
        /// Add a check to the ones set before, keeping them (repeatable).
        #[arg(long, value_name = "COMMAND")]
        add_check: Vec<String>,
        /// Add a check limited to paths, keeping the others: the paths, then
        /// the command, as for --check-when (repeatable).
        #[arg(long, num_args = 2, value_names = ["PATHS", "COMMAND"])]
        add_check_when: Vec<String>,
        /// Remove one check, keeping the others: its number as `xt init
        /// --show` lists them, or its command (repeatable).
        #[arg(long, value_name = "N|COMMAND")]
        remove_check: Vec<String>,
        /// The order plugs run checks in: `fastest` (the default: by how long
        /// each usually takes, shortest first, so that a quick check that
        /// fails does so before a long build) or `given`.
        #[arg(long, value_name = "fastest|given")]
        check_order: Option<String>,
        /// Declare a configured check deterministic on the Git tree alone.
        /// Repeat for multiple commands, or use none to clear.
        #[arg(long, value_name = "COMMAND")]
        reuse_tree_check: Vec<String>,
        /// A path programs write to inside a linked folder, made real in every
        /// new wire (repeatable; `none` clears the list; the gate lane and
        /// build slots hold real copies of everything). `*` stands for every
        /// folder at that place, as in "projects/*/.cache"; end with `/**` to
        /// include everything below.
        #[arg(long)]
        own: Vec<String>,
        /// Add a path to the owned list, keeping the rest (repeatable).
        #[arg(long)]
        add_own: Vec<String>,
        /// Remove a path from the owned list, keeping the rest (repeatable).
        #[arg(long)]
        remove_own: Vec<String>,
        /// Print the setup's lists (checks numbered) and the whole of them as
        /// one `xt init` command, and change nothing. Given alone.
        #[arg(long, exclusive = true)]
        show: bool,
        /// Files Git ignores that are worth keeping when a wire is removed,
        /// such as "**/report*.txt" (repeatable; `none` clears the list). They
        /// are moved to a folder under `kept` in Crosstalk's own folder.
        #[arg(long)]
        keep: Vec<String>,
        /// How many heavy builds may run at once (default: from the CPU count).
        #[arg(long)]
        build_slots: Option<usize>,
        /// Seconds one check may run before it is stopped (default: 1800).
        #[arg(long)]
        check_timeout: Option<u64>,
        /// How long a build may hold a build slot when it gives no
        /// `--max-hold` and its command has no history, as 90m or 2h (the
        /// default); `off` lets such builds hold a slot for as long as they
        /// run. A command with history may hold one for three times its
        /// usual time and 10 minutes more, and at least 30 minutes.
        #[arg(long, value_name = "TIME|off")]
        build_lease: Option<String>,
        /// The virtual disk file holding the wires; re-attached when missing.
        #[arg(long)]
        volume_file: Option<PathBuf>,
        /// The branch plugs land on (default: the branch the main folder is
        /// on when Crosstalk is first set up).
        #[arg(long)]
        trunk_branch: Option<String>,
        /// Where package caches and temporary files go for commands xt runs and
        /// for agent sessions, or `none` (default on a volume: `cache` at its root).
        #[arg(long)]
        cache_dir: Option<String>,
        /// Keep named playtest results outside TEMP and trim verified idle mirror files. A .yyp path or none.
        #[arg(long, value_name = "FILE|none")]
        playtest_project: Option<String>,
        /// Remove a wire once it has landed, or as soon as nothing uses it:
        /// `on` (the default for repositories set up from 0.4 on) or `off`.
        #[arg(long, value_name = "on|off")]
        drop_after_plug: Option<String>,
        /// How many saved build outputs of each kind to keep (default 1).
        #[arg(long)]
        keep_goldens: Option<usize>,
        /// Days a folder of kept files stays before `xt gc` removes it
        /// (default 14; 0 keeps them for good).
        #[arg(long)]
        kept_days: Option<u64>,
        /// Refuse to remove a wire whose kept files come to more than this
        /// many GB unless `--allow-large-keep` is given (default 1).
        #[arg(long)]
        keep_limit_gb: Option<u64>,
        /// Files Git ignores that every new wire, build slot, the gate lane and the
        /// trunk checks get from the main folder, such as licensed assets or
        /// a bundle a build needs: patterns as for --keep (repeatable; the
        /// list is replaced, so name every path; `none` clears it). When the
        /// main folder cannot share blocks with the wires, one copy is kept
        /// on the wires' volume and each wire gets clones of it.
        #[arg(long)]
        seed: Vec<String>,
        /// Append an existing seed pattern to a group without replacing other members.
        /// Repeat to add more. GROUP=none clears that group.
        #[arg(long, value_name = "GROUP=PATTERN")]
        seed_group: Vec<String>,
        /// Add a path to the seed list, keeping the rest (repeatable).
        #[arg(long, value_name = "PATH")]
        add_seed: Vec<String>,
        /// Remove a path from the seed list, keeping the rest (repeatable).
        #[arg(long, value_name = "PATH")]
        remove_seed: Vec<String>,
        /// Warn when the wires' volume has less than this many GB free, and
        /// have builds and plugs give back room from build data below it
        /// (default: 15% of a volume of their own, else 10 GB).
        #[arg(long)]
        min_free_gb: Option<u64>,
        /// Maximum managed physical GiB for build and check admission, including active reservations. 0 disables.
        #[arg(long)]
        storage_limit_gb: Option<u64>,
        /// Unique Cargo intermediate cache GiB per warm slot. 0 disables eviction by size.
        #[arg(long)]
        slot_limit_gb: Option<u64>,
        /// Incremental state in wires' builds: `off` (no `incremental` folder,
        /// a full rebuild of each changed crate), `on`, or `default` (as the
        /// project's profiles say).
        #[arg(long, value_name = "on|off|default")]
        incremental: Option<String>,
        /// Compile through sccache when it is installed, so that wires share
        /// compiled crates: `on` or `off`. Turns incremental state off.
        #[arg(long, value_name = "on|off")]
        sccache: Option<String>,
        /// Compile Rust through xt's own cache shared by every wire: a crate
        /// one wire compiled, another gets without compiling it, as clones
        /// that take no disk. `on` or `off`.
        #[arg(long, value_name = "on|off")]
        rust_cache: Option<String>,
        /// Days a kept compile stays unused before `xt gc` removes it (default 14).
        #[arg(long)]
        rust_cache_days: Option<u64>,
        /// Build in an isolated slot with this wire's files. See --single-target
        /// for build output retention.
        #[arg(long, value_name = "on|off")]
        warm_builds: Option<String>,
        /// Clone one saved Cargo target for each warm build and discard private changes after --take. Defaults on with block sharing.
        #[arg(long, value_name = "on|off")]
        single_target: Option<String>,
        /// Let agents write down feedback on Crosstalk itself (`xt feedback`):
        /// what failed, slowed them down, confused them or was missing, and
        /// what worked well, for you to pass on. `on` or `off` (the default).
        #[arg(long, value_name = "on|off")]
        feedback: Option<String>,
        /// Refuse file edits in the main folder even when a Claude Code session
        /// starts in the main folder: `on` or `off` (default: `off`). Edits to
        /// the main folder from inside a wire are always refused.
        #[arg(long, value_name = "on|off")]
        guard_main: Option<String>,
        /// A slower check run against trunk itself by `xt check`, such as a
        /// release build of what ships (repeatable; `none` clears the list).
        #[arg(long)]
        trunk_check: Vec<String>,
        /// Start `xt check` in the background after every this many landings
        /// (0: only when asked).
        #[arg(long)]
        trunk_check_every: Option<u32>,
        /// Seconds one trunk check may run (default: 7200).
        #[arg(long)]
        trunk_check_timeout: Option<u64>,
        /// Hours after which `xt doctor` calls the last trunk check old (default 24).
        #[arg(long)]
        trunk_check_max_age: Option<u64>,
    },
    /// Report the storage tier and anything that limits it.
    Doctor,
    /// List, inspect or verify published build artifacts.
    Artifact {
        #[command(subcommand)]
        cmd: provenance::Command,
    },
    /// Summarize queue, benchmark, wire and landing observations.
    Metrics {
        /// Simulate FIFO with recorded durations, without running commands.
        #[arg(long)]
        replay: bool,
    },
    /// Where you are, and the state of every wire.
    Status {
        /// Every wire in full, with seeds, storage and worktrees that
        /// Crosstalk does not manage. Without it: where you are, what your
        /// wire needs and which wires have work.
        #[arg(long)]
        all: bool,
        /// Faster status in large repositories: skips untracked-file walks,
        /// handle-table scans, and cross-wire overlap checks.
        #[arg(long)]
        quick: bool,
        /// Expand the complete seed list.
        #[arg(long)]
        verbose: bool,
    },
    /// Create, list or remove wires.
    Wire {
        #[command(subcommand)]
        cmd: WireCmd,
    },
    /// Merge this wire onto trunk, run the checks, and land it if they pass.
    /// A wire that landed is then removed, or as soon as nothing uses it.
    Plug {
        /// Show running and waiting plugs in order, without landing anything.
        #[arg(long, conflicts_with_all = ["keep_wire","checks","retries","evidence","evidence_note","dry_run","with","run_checks"])]
        queue: bool,
        /// Take back this session's plug of this wire: one that waits leaves
        /// the line, one that runs stops with its check.
        #[arg(long,conflicts_with_all=["queue","group","dry_run","keep_wire","checks","retries","evidence","evidence_note"])]
        cancel: bool,
        /// Also merge this clean wire and run its checks on the combined tree (repeatable).
        #[arg(long,conflicts_with_all=["with","queue"])]
        group: Vec<String>,
        /// Keep the wire after it lands.
        #[arg(long)]
        keep_wire: bool,
        /// A check for this plug only, run beside the repository's and the
        /// wire's own (`xt wire checks`), and recorded with the landing
        /// (repeatable).
        #[arg(long = "check", value_name = "COMMAND")]
        checks: Vec<String>,
        /// Run a failed check up to this many times more, to tell a flaky
        /// check from a failing one. A check that failed once still fails
        /// the plug.
        #[arg(long, default_value_t = 0)]
        retries: u32,
        /// A file to keep with the landing as evidence of what was verified
        /// outside the checks: a long run's log, timings, picture diffs
        /// (repeatable). Evidence given earlier in the wire with `xt evidence
        /// add` goes with the landing too.
        #[arg(long, value_name = "FILE")]
        evidence: Vec<PathBuf>,
        /// A few words of what was verified and how, kept with the landing as
        /// a note (repeatable).
        #[arg(long, value_name = "TEXT")]
        evidence_note: Vec<String>,
        /// Say what a plug would do and change nothing: whether it merges,
        /// which checks would run, and which changed files no check covers.
        #[arg(long)]
        dry_run: bool,
        /// With --dry-run: merge this wire onto trunk first, as if it had
        /// landed before (repeatable, in order), to see whether they merge
        /// together.
        #[arg(long, value_name = "WIRE", requires = "dry_run")]
        with: Vec<String>,
        /// With --dry-run: also run the checks a plug would run on the merged
        /// result, in a build slot's folder.
        #[arg(long, requires = "dry_run")]
        run_checks: bool,
    },
    /// Keep files with a landing as evidence of what was verified outside
    /// the plug's checks, or list what is kept.
    Evidence {
        #[command(subcommand)]
        cmd: EvidenceCmd,
    },
    /// Folders outside a wire that hold its output, such as a game's
    /// screenshots: counted with the wire, and named when it is removed.
    Scratch {
        #[command(subcommand)]
        cmd: ScratchCmd,
    },
    /// How the shared Rust compile cache stands: what it holds, and how often
    /// it saved a compile.
    Cache {
        /// Remove everything it holds.
        #[arg(long)]
        clear: bool,
        /// Remove what no wire can use any more (compiles kept for one wire
        /// that is gone), and, when the volume is short, the least recently
        /// used until it is above its warning level.
        #[arg(long, conflicts_with = "clear")]
        trim: bool,
    },
    /// Say who is writing: the model, the conversation's session id and its
    /// transcript, recorded with every note, task change and wire. Given
    /// once with the session id, they are kept for the session.
    Whoami {
        /// Print `XT_MODEL=...`, `XT_SESSION=...`, `XT_TRANSCRIPT=...` lines
        /// for passing identity into spawned subshells or worker processes.
        #[arg(long)]
        env: bool,
    },
    /// Run the trunk checks against trunk now: slower checks, such as a
    /// release build, that plugs do not run.
    Check {
        /// Only when trunk has moved since the last run.
        #[arg(long)]
        if_due: bool,
    },
    /// Merge the latest trunk into this wire, or another wire or branch.
    Sync {
        /// Merge this instead of trunk: another wire's name, a branch or a
        /// commit. For a wire stacked on work that has not landed yet.
        #[arg(long)]
        from: Option<String>,
    },
    /// Make linked paths in a wire editable.
    Own {
        /// Files or folders inside a wire.
        paths: Vec<PathBuf>,
        /// Own everything a merge or checkout of this ref would write.
        #[arg(long = "for")]
        for_ref: Option<String>,
        /// Own everything that an earlier wire (landed or not) or commit
        /// changed: before running the same generator again.
        #[arg(long, value_name = "WIRE|COMMIT")]
        like: Option<String>,
        /// Also make everything below a folder editable.
        #[arg(long)]
        deep: bool,
    },
    /// Run a heavy command in a build slot, so agents take turns. Slots are
    /// shared fairly between ordinary builds and isolated timings. Proven
    /// short jobs may use idle slots while a timing waits. The caller's environment is
    /// passed through, except that Crosstalk sets its configured cache and
    /// Rust build variables (`CARGO_HOME`, `TEMP`, `RUSTC_WRAPPER`, etc.) and
    /// clears `CARGO_TARGET_DIR` in a warm slot or when it points outside the
    /// wire.
    Build {
        /// Show what is running in the slots and who is waiting, in order.
        #[arg(long)]
        queue: bool,
        /// Take every slot, so that nothing else builds while the command
        /// runs: for timings. It waits its turn, then for running builds to end.
        #[arg(long)]
        exclusive: bool,
        /// Enforced short runtime (default 10s, maximum 60s).
        #[arg(long,num_args=0..=1,default_missing_value="10s", conflicts_with_all = ["heavy","exclusive","warm_up","queue","trim","trim_all"])]
        short: Option<String>,
        /// Expected runtime. Does not grant admission or extend a timeout.
        #[arg(long, conflicts_with = "queue")]
        estimate: Option<String>,
        /// Explain admission, backfill and recent runtime ranges.
        #[arg(long, requires = "queue")]
        explain: bool,
        /// Serialize GPU jobs independently of CPU builds.
        #[arg(long,conflicts_with_all=["queue","warm_up","trim","trim_all"])]
        gpu: bool,
        /// Observe a quiet period after acquiring all slots.
        #[arg(long, requires = "exclusive")]
        quiet_before: Option<String>,
        /// Refuse to run without this relative input (repeatable).
        #[arg(long,conflicts_with_all=["queue","warm_up","trim","trim_all"])]
        require_input: Vec<PathBuf>,
        /// Copy this file or folder that Git ignores into the build folder,
        /// for this build only: from this wire, else from the main folder
        /// (repeatable). A build slot's folder has the tracked files and the
        /// seed list's, all of them plain files; ignored ones in the wire
        /// are not there otherwise.
        #[arg(long, value_name = "PATH", conflicts_with_all=["here","queue","warm_up","trim","trim_all"])]
        with: Vec<PathBuf>,
        /// Apply the compile concurrency limit to a script or other heavy job.
        #[arg(long, conflicts_with_all = ["exclusive","warm_up","queue","trim","trim_all"])]
        heavy: bool,
        /// Run beside light commands only. Use --exclusive for timings.
        #[arg(long,conflicts_with_all=["short","heavy","exclusive","warm_up","queue","trim","trim_all"])]
        low_contention: bool,
        /// Stop the command if it is still running after this long, as 90s,
        /// 10m or 2h. It then exits with 124. Without it, the build has a
        /// lease: three times its command's usual time and 10 minutes more
        /// (at least 30 minutes), or 2 hours for a command with no history
        /// (`xt init --build-lease`). `none` holds the slot for as long as
        /// the command runs.
        #[arg(long, value_name = "TIME|none")]
        max_hold: Option<String>,
        /// Run in this wire itself, not in the build slot's warm folder.
        #[arg(long, conflicts_with = "warm")]
        here: bool,
        /// Run in the build slot's warm folder with this wire's files, even
        /// where the repository does not do so by itself.
        #[arg(long)]
        warm: bool,
        /// Warm the saved Cargo target once from trunk in single-target mode.
        /// With persistent targets, warm each slot in turn.
        #[arg(long, conflicts_with_all = ["here", "warm", "exclusive"])]
        warm_up: bool,
        /// Trim every warm folder nothing is building in: incremental
        /// sessions rustc will not read again, crate folders nothing has
        /// compiled for a day, test programs a newer build replaced. Builds
        /// stay as fast. Each build does this for its own slot.
        #[arg(long, conflicts_with_all = ["here", "warm", "exclusive", "warm_up"])]
        trim: bool,
        /// As --trim, plus all incremental state and profiles idle for a day.
        /// A removed profile needs a full rebuild.
        #[arg(long, conflicts_with_all = ["here", "warm", "exclusive", "warm_up"])]
        trim_all: bool,
        /// The repository whose build slots to use, when running from a
        /// folder outside it: the command runs here, holding one of its
        /// slots.
        #[arg(long, value_name = "FOLDER")]
        repo: Option<PathBuf>,
        /// After the command succeeds, copy this file or folder it built out
        /// of the build folder: `<path>` to the same place in this wire, or
        /// `<path>=<destination>`. Paths are read from the folder the
        /// command runs in. Repeat for every output you need before the
        /// private target is released or a later command overwrites it.
        #[arg(long, value_name = "PATH[=TO]")]
        take: Vec<String>,
        /// Create or reuse registered output outside this wire and pass its folder as XT_SCRATCH.
        #[arg(long, conflicts_with_all=["trim","trim_all","queue","warm_up"])]
        scratch: Option<String>,
        /// Allow replacing an existing generated folder with --take.
        #[arg(long, requires = "take")]
        replace: bool,
        #[arg(trailing_var_arg = true, required_unless_present_any = ["queue", "trim", "trim_all"])]
        command: Vec<String>,
    },
    /// Run a command while holding a named lock.
    Lock {
        name: String,
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,
    },
    /// Show an operation that an MCP call started in the background, or list
    /// those of the last day: still running, finished with its result, or
    /// interrupted. Works when the connection that asked for it is lost.
    Job {
        /// The job's id, such as j3.
        #[arg(required_if_eq("run", "true"))]
        id: Option<String>,
        /// Wait up to this long for it to finish, such as 10m.
        #[arg(long, requires = "id")]
        wait: Option<String>,
        /// Do the job's work (how the MCP server starts one).
        #[arg(long, hide = true)]
        run: bool,
        /// Start the process that does it.
        #[arg(long, hide = true, conflicts_with = "run", requires = "id")]
        launch: bool,
    },
    /// Shared notes that live outside every wire.
    Note {
        #[command(subcommand)]
        cmd: NoteCmd,
    },
    /// Save this wire's uncommitted work as a Git commit, or bring it back.
    Checkpoint {
        /// Put the latest checkpoint's files back into the wire.
        #[arg(long)]
        restore: bool,
        /// Checkpoint every wire.
        #[arg(long)]
        all: bool,
    },
    /// Saved build output that new wires start from.
    Golden {
        #[command(subcommand)]
        cmd: GoldenCmd,
    },
    /// Connect agents to Crosstalk: Claude Code hooks, the MCP server, AGENTS.md.
    Agents {
        #[command(subcommand)]
        cmd: AgentsCmd,
    },
    /// Register a worktree that something else created.
    Adopt {
        /// The worktree folder (default: the current folder).
        path: Option<PathBuf>,
    },
    /// Measure repository storage. Whole-drive accounting runs only on a configured dedicated volume.
    Du {
        /// Measure only this wire.
        #[arg(long)]
        wire: Option<String>,
    },
    /// Run the MCP server on stdin and stdout.
    Mcp {
        /// The repository to serve when the server is started outside it
        /// (default: the current folder's).
        #[arg(long)]
        repo: Option<PathBuf>,
        /// List a tool for every command, not only the ones agents use most.
        /// The others work either way, through `xt_cli` or by name.
        #[arg(long)]
        all_tools: bool,
    },
    /// Entry points for agent hooks.
    Hook {
        #[command(subcommand)]
        cmd: HookCmd,
    },
    /// Search trunk, every wire and the notes for words or declared names.
    Search {
        /// Words to find. Each must appear; `load_atlas` and `LoadAtlas` both work.
        #[arg(required = true)]
        query: Vec<String>,
        /// What to look for: text, symbols (declared names), files (paths), or all.
        #[arg(long, default_value = "all")]
        what: String,
        /// Look for the text exactly as typed, not word by word.
        #[arg(long)]
        exact: bool,
        /// Where to look: all, trunk, wires, notes, or one wire's name.
        #[arg(long = "in", default_value = "all")]
        place: String,
        /// Most results to return, per kind.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Bring the search index up to date and show what it holds.
    Index {
        /// Throw the index away and build it again.
        #[arg(long)]
        rebuild: bool,
        /// List the text files left out for their size, which search cannot see inside.
        #[arg(long)]
        skipped: bool,
    },
    /// Tasks: notes with a status, an owner and progress.
    Task {
        #[command(subcommand)]
        cmd: TaskCmd,
    },
    /// Feedback on Crosstalk itself from the agents that use it: what failed,
    /// slowed them down, confused them or was missing. Written only where the
    /// owner has turned it on (`xt init --feedback on`); stays on this machine
    /// until the owner passes it on.
    Feedback {
        #[command(subcommand)]
        cmd: FeedbackCmd,
    },
    /// Write the read-only web page of notes and tasks and print where it is.
    /// Every note or task change also writes it.
    Web {
        /// Also open it in the default browser.
        #[arg(long)]
        open: bool,
    },
    /// Create, remove or inspect the shared volume (a Dev Drive in a file).
    Volume {
        #[command(subcommand)]
        cmd: VolumeCmd,
    },
    /// Lift the write protection of Crosstalk's bases under a folder, so that
    /// the folder can be deleted with ordinary tools. Deletes nothing.
    Unlock {
        /// The folder: a base, Crosstalk's folder, or a whole volume folder.
        path: PathBuf,
        /// Unlock even a base that this repository's wires still link into.
        #[arg(long)]
        force: bool,
    },
    /// Human-only cold reset. Review confirmed landed wires and managed build caches before typing confirmation.
    Purge {
        /// Preview only. No interactive confirmation and no deletion.
        #[arg(long)]
        dry_run: bool,
    },
    /// Clean stale data. Preview with --dry-run. Use --reclaim for idle Cargo caches. Full cold reset is human-only.
    Gc {
        /// Preview candidates and estimated unique bytes without deleting anything.
        #[arg(long)]
        dry_run: bool,
        /// Only clear regenerable Cargo intermediates in idle verified slots and trunk checks.
        #[arg(long, conflicts_with = "landed")]
        reclaim: bool,
        /// Also remove unused clean wires with confirmed landings. Fresh wires and open work stay.
        #[arg(long)]
        landed: bool,
    },
    /// Check GitHub releases/tags for a newer Crosstalk version or upgrade
    /// `xt` and existing wires in place without disrupting work or running MCP
    /// servers.
    Update {
        /// Only check GitHub for a newer release; change nothing.
        #[arg(long, conflicts_with_all = ["from", "tag"])]
        check: bool,
        /// Install a specific GitHub release tag (such as `v0.15.0`), allowing
        /// pinning or rolling back to an earlier release.
        #[arg(long, value_name = "TAG", conflicts_with = "from")]
        tag: Option<String>,
        /// Install from a local `xt` executable instead of downloading from GitHub.
        #[arg(long, value_name = "FILE")]
        from: Option<PathBuf>,
        /// Replace `xt` only; do not refresh hooks, MCP configs, or existing
        /// wires in the current repository.
        #[arg(long)]
        no_sync: bool,
        /// Silent background cache refresh spawned by `xt status` and `xt doctor`.
        #[arg(long, hide = true)]
        check_background: bool,
    },
    /// Clone one folder into another and report how (for experiments).
    #[command(hide = true)]
    CloneTree { src: PathBuf, dst: PathBuf },
    /// Count files and bytes under each folder, in parallel (for experiments).
    #[command(hide = true)]
    Measure { paths: Vec<PathBuf> },
}

#[derive(Subcommand)]
enum WireCmd {
    /// Wait until creation, carry and own are complete.
    Wait { name: String },
    /// Create a wire by cloning the base.
    New {
        name: String,
        /// What the wire is for and what done looks like, in 8 to 32 words.
        #[arg(long, visible_alias = "about", value_name = "WORDS")]
        description: Option<String>,
        /// Start from this commit or branch instead of trunk.
        #[arg(long)]
        from: Option<String>,
        /// Check with `git status` that the wire matches its commit.
        #[arg(long)]
        verify: bool,
        /// Clone every folder; link none.
        #[arg(long)]
        full: bool,
        /// Leave out the saved build output, for work that builds nothing,
        /// such as documentation: quicker, and takes no room. Cargo makes
        /// what a build needs again.
        #[arg(long)]
        no_build_output: bool,
        /// Quickest: leave out both the saved build output and the seed
        /// list's files (`xt wire seed <name>` adds those later). `xt build`
        /// loses nothing, since build slots have the seed list's files of their own
        #[arg(long)]
        light: bool,
        /// Start creation asynchronously. Use wire wait before editing.
        #[arg(long)]
        background: bool,
        /// Skip seeds but retain saved build output.
        #[arg(long, conflicts_with = "seed_group")]
        no_seed: bool,
        /// Only clone inputs in this configured group (repeatable).
        #[arg(long, conflicts_with = "light")]
        seed_group: Vec<String>,
        /// With `--from <wire>`: block-clone this ignored file or folder (such
        /// as a built binary or generated bundle) from the source wire into
        /// the new wire (repeatable).
        #[arg(long, requires = "from", value_name = "PATH")]
        carry: Vec<String>,
        /// Make this relative file or folder editable upfront instead of
        /// leaving it read-only linked to the base (repeatable; deep for
        /// folders).
        #[arg(long, value_name = "PATH")]
        own: Vec<String>,
    },
    /// List every worktree of the repository.
    List,
    /// Print a wire's folder. Default: this wire's.
    Path { name: Option<String> },
    /// Show one wire: its folder, what it is for, its work and what needs
    /// doing about it. Default: this wire.
    Show { name: Option<String> },
    /// Remove wires. Refuses while a process is using one. Uncommitted work
    /// blocks this unless --force is given; it is then saved as a checkpoint.
    Drop {
        /// One or more wires.
        #[arg(required = true)]
        names: Vec<String>,
        #[arg(long)]
        force: bool,
        /// Files Git ignores to move out first, beside the repository's keep
        /// list, such as ".test-tmp/**/*.png" (repeatable).
        #[arg(long)]
        keep: Vec<String>,
        /// First stop the processes inside the wire that were started by
        /// something that has ended: watchers a finished agent left behind.
        #[arg(long)]
        stop_orphans: bool,
        /// Say what would be removed and kept, and change nothing. Exits with
        /// 4 when the removal would be refused.
        #[arg(long)]
        dry_run: bool,
        /// Show every routine link in a removal preview.
        #[arg(long, requires = "dry_run")]
        verbose: bool,
        /// Remove the wire as soon as nothing uses it: now if nothing does,
        /// else a process in the background waits for that (up to a day).
        /// New commits or uncommitted work in it keep it.
        #[arg(long)]
        when_free: bool,
        /// The background wait `--when-free` starts.
        #[arg(long, hide = true)]
        waiting: bool,
        /// Move the kept files out even when they come to more than the
        /// repository's limit (`xt init --keep-limit-gb`, 1 GB by default).
        #[arg(long)]
        allow_large_keep: bool,
        /// What to do with the wire's scratch folders (`xt scratch add`):
        /// `keep` or `delete`. Needed when it has any.
        #[arg(long, value_name = "keep|delete")]
        scratch: Option<String>,
        /// Also remove every wire started from these, and from those: a
        /// lane group, lanes first.
        #[arg(long)]
        group: bool,
    },
    /// Set the checks this wire's plug runs beside the repository's, such
    /// as a soak test only this work needs. Default: this wire.
    Checks {
        /// A command to add (repeatable).
        #[arg(long)]
        add: Vec<String>,
        /// A command to remove, or `all` (repeatable).
        #[arg(long)]
        remove: Vec<String>,
        /// The wire, by name.
        #[arg(long)]
        wire: Option<String>,
    },
    /// Mark a wire as finished and waiting for somebody's review or
    /// go-ahead. `xt status` shows it, and says when the wire has changed
    /// since: the next piece of work goes in a new wire. Default: this wire.
    Ready {
        /// What it waits for, in a few words.
        note: Option<String>,
        /// Take the mark off.
        #[arg(long)]
        clear: bool,
        /// The wire, by name.
        #[arg(long)]
        wire: Option<String>,
    },
    /// Bring the seed list's files (files Git ignores that every wire gets,
    /// `xt init --seed`) into a wire that lacks some, such as one made
    /// before they were on the list. Files it has are left as they are.
    /// Default: this wire; `--all` seeds every existing wire, idle build slot,
    /// and the gate lane.
    Seed {
        /// Only hydrate this seed group (repeatable).
        #[arg(long, conflicts_with = "all")]
        group: Vec<String>,
        /// Only hydrate this configured seed path (repeatable).
        #[arg(long, conflicts_with = "all")]
        path: Vec<String>,
        /// The wire, by name.
        #[arg(long, conflicts_with = "all")]
        wire: Option<String>,
        /// Refresh the seed copy once and clone into every existing wire, idle
        /// warm build slot, and idle gate lane.
        #[arg(long)]
        all: bool,
        /// Only print the seed list and its groups.
        #[arg(long, conflicts_with_all = ["all", "group", "path"])]
        list: bool,
    },
    /// Say what a wire is for, in 8 to 32 words. Default: this wire.
    Describe {
        /// The description.
        text: String,
        /// The wire to describe, by name.
        #[arg(long)]
        wire: Option<String>,
    },
    /// Remove build output that is cheap to make again: incremental state,
    /// and test programs a newer build replaced. Default: this wire.
    Trim { names: Vec<String> },
    /// Move an adopted worktree onto the wires' volume as a wire of its own,
    /// so that it shares disk space: same branch, uncommitted work carried
    /// over. The old folder is removed.
    Migrate {
        name: String,
        /// Files Git ignores to copy over, beside the repository's keep list
        /// (repeatable).
        #[arg(long)]
        keep: Vec<String>,
        /// Say what would be moved and left, and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum TaskCmd {
    /// Create a task.
    Add {
        title: String,
        /// A first log line.
        #[arg(long)]
        note: Option<String>,
    },
    /// List open tasks. --all includes finished ones.
    List {
        #[arg(long)]
        all: bool,
    },
    /// Show one task with its log.
    Show { id: String },
    /// Record progress, a status change or a note.
    Update {
        id: String,
        /// todo, doing, blocked or done.
        #[arg(long)]
        status: Option<String>,
        /// 0 to 100.
        #[arg(long)]
        progress: Option<u8>,
        #[arg(long)]
        note: Option<String>,
        /// Who is working on it. An empty value clears it.
        #[arg(long)]
        owner: Option<String>,
        /// Allow replacing another wire's active assignment.
        #[arg(long)]
        takeover: bool,
    },
    /// Take a task: you become its owner and it is marked as being worked on.
    Claim {
        id: String,
        /// Explicitly take an active task from another wire.
        #[arg(long)]
        takeover: bool,
    },
    /// Mark a task finished.
    Done {
        id: String,
        #[arg(long)]
        note: Option<String>,
    },
    /// File the pieces of a written plan as tasks: the rows of its tables
    /// and the unchecked items of its checklists.
    Import {
        file: PathBuf,
        /// List what would be filed, and file nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum FeedbackCmd {
    /// How to write feedback that helps: when, what to put in it, and the
    /// kinds. Read it before your first entry.
    Guide,
    /// Write down one thing about Crosstalk: what you did (the command), what
    /// happened, what you expected, and what it cost you.
    Add {
        /// The feedback, in your own words (`xt feedback guide`).
        text: String,
        /// bug, friction, docs, idea or good.
        #[arg(long, required_unless_present = "same_as")]
        kind: Option<String>,
        /// The command, tool or part it is about, such as "xt plug" or "seed list".
        #[arg(long)]
        about: Option<String>,
        /// Add to an entry already there instead of writing it again: another
        /// case, or what it cost you (`xt feedback list` shows them).
        #[arg(long, value_name = "ID")]
        same_as: Option<String>,
    },
    /// List the entries not yet passed on. --all includes the rest.
    List {
        #[arg(long)]
        all: bool,
    },
    /// Show one entry in full.
    Show { id: String },
    /// The entries not yet read, or added to since, as a Markdown report for
    /// Crosstalk's developers. --all includes every entry, with its state.
    Report {
        #[arg(long)]
        all: bool,
        /// Write it to this file instead of printing it.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Mark entries read (passed on), resolved (fixed, or decided against) or
    /// open again. Nothing is deleted: resolved entries leave the list, and
    /// `xt feedback list --all` still shows them.
    Mark {
        /// read, resolved (or fixed), or open.
        state: String,
        /// Entry ids (f3 or 3), or `all` for every entry the mark changes.
        #[arg(required = true)]
        ids: Vec<String>,
        /// What became of them: what fixed it, why nothing will change, where
        /// it was sent.
        #[arg(long)]
        note: Option<String>,
        /// For `resolved`: the version of xt that has the fix, such as 0.10.0.
        #[arg(long = "in", value_name = "VERSION")]
        fixed_in: Option<String>,
    },
    /// The same as `xt feedback mark read`.
    #[command(hide = true)]
    Done {
        #[arg(required = true)]
        ids: Vec<String>,
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Subcommand)]
enum VolumeCmd {
    /// Create a ReFS Dev Drive in a new virtual disk file. Asks Windows for
    /// administrator rights. Touches no existing disk.
    Create {
        /// Full path of the new .vhdx file.
        #[arg(long)]
        file: PathBuf,
        /// Capacity in GB (Windows needs at least 50).
        #[arg(long, default_value_t = 100)]
        size_gb: u64,
        /// Drive letter to give it.
        #[arg(long, default_value_t = 'X')]
        letter: char,
        /// Reserve the whole size now instead of growing as used.
        #[arg(long)]
        fixed: bool,
        /// Print the exact steps instead of doing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Detach the volume and delete its file, with everything on it.
    Remove {
        /// The .vhdx file (default: this repository's volume file).
        #[arg(long, conflicts_with = "letter")]
        file: Option<PathBuf>,
        /// Remove the volume mounted at this drive letter, from anywhere.
        /// Only a volume inside a virtual disk file is accepted.
        #[arg(long)]
        letter: Option<char>,
        /// Confirm that everything on the volume may be deleted.
        #[arg(long)]
        yes: bool,
        /// Print the exact steps instead of doing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Make the volume larger. Detaches it for a moment, so every wire must be
    /// idle; asks Windows for administrator rights.
    Grow {
        /// Wait in the owner queue for a quiet volume. Ctrl+C cancels the wait.
        #[arg(long)]
        queue: bool,
        /// The new capacity in GB.
        #[arg(long)]
        size_gb: u64,
        /// Print the exact steps instead of doing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Give the host disk back the room freed inside the volume. Detaches it
    /// for a moment, so every wire must be idle; asks for administrator rights.
    Compact {
        /// Wait up to a day for two idle observations, then compact once.
        #[arg(long, visible_alias = "queue")]
        when_idle: bool,
        /// Owner only. Stay running elevated and compact idle volumes with at least 8 GiB potential savings.
        #[arg(long, conflicts_with = "when_idle")]
        watch: bool,
        /// Print the exact steps instead of doing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show how much room the volume file takes on the host disk.
    Status {
        /// The .vhdx file (default: this repository's volume file).
        #[arg(long, conflicts_with = "letter")]
        file: Option<PathBuf>,
        /// The volume mounted at this drive letter.
        #[arg(long)]
        letter: Option<char>,
    },
}

#[derive(Subcommand)]
enum EvidenceCmd {
    /// Copy files to keep with a landing (200 MB each at most). In a wire,
    /// they wait with the wire and go with its landing when it plugs,
    /// whoever plugs it; `--landing` names one that has happened.
    Add {
        #[arg(required_unless_present = "note")]
        files: Vec<PathBuf>,
        /// Store a single file under this filename.
        #[arg(long)]
        name: Option<String>,
        /// A few words of what was verified and how, kept as a note.
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        /// A landing that has happened: `last`, a landed commit, or the wire
        /// that landed. Default: in a wire, its own coming landing; in the
        /// main folder, the last landing.
        #[arg(long)]
        landing: Option<String>,
    },
    /// List what is kept with a landing, or with every landing; in a wire,
    /// also what waits to go with its landing.
    List {
        /// The landing: `last` (the default), a landed commit, or the wire
        /// that landed.
        #[arg(long)]
        landing: Option<String>,
        /// Every landing that has evidence.
        #[arg(long, conflicts_with = "landing")]
        all: bool,
    },
}

#[derive(Subcommand)]
enum ScratchCmd {
    /// Say that a folder outside the wire holds its output.
    Add {
        path: PathBuf,
        /// The wire, by name. Default: this wire.
        #[arg(long)]
        wire: Option<String>,
    },
    /// List the scratch folders of a wire, or of every wire, with their size.
    List {
        /// The wire, by name. Default: this wire, or every wire outside one.
        #[arg(long)]
        wire: Option<String>,
    },
    /// Stop counting a folder as a wire's, one that has gone included.
    /// Nothing is deleted unless --delete is given.
    Remove {
        path: PathBuf,
        /// The wire, by name. Default: the wire that has the folder.
        #[arg(long)]
        wire: Option<String>,
        /// Also delete the folder. A link is never followed.
        #[arg(long)]
        delete: bool,
        /// Say what would be deleted, and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum NoteCmd {
    /// Append an entry to a topic.
    Add { topic: String, text: String },
    /// List topics, most recently changed first.
    List,
    /// Print one topic.
    Show { topic: String },
    /// Find lines that mention a word or phrase.
    Search { query: String },
}

#[derive(Subcommand)]
enum GoldenCmd {
    /// Save a folder's target/ as the build output new wires start from.
    Save {
        /// Folder that holds target/ (default: the current folder).
        #[arg(long)]
        from: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum AgentsCmd {
    /// Write the Claude Code hooks. The session-start hook gives agents their
    /// instructions, so nothing else is required.
    Install {
        /// Write hooks to .claude/settings.json (shared) instead of settings.local.json.
        #[arg(long)]
        shared: bool,
        /// Also add the MCP server to .mcp.json, for agents whose shell is sandboxed.
        #[arg(long)]
        mcp: bool,
        /// Also add an Antigravity plugin that starts the MCP server, in
        /// .agents/plugins/crosstalk. Once it is there, every install updates it.
        #[arg(long)]
        antigravity: bool,
        /// Also add a section to AGENTS.md, for agents that have no hooks. Once the
        /// section is there, every install brings it up to date.
        #[arg(long)]
        instructions: bool,
        /// Refresh only the integrations already installed in this repository
        /// and propagate updated hooks and agent files into every existing wire
        /// in place.
        #[arg(long)]
        refresh: bool,
    },
    /// Print the settings instead of writing them.
    Print,
    /// Print the AGENTS.md section.
    Instructions,
    /// Print the details for agents that the short AGENTS.md section leaves
    /// out, one topic at a time. Without a topic, lists them.
    Guide {
        #[arg(value_parser = guide::NAMES)]
        topic: Option<String>,
    },
}

#[derive(Subcommand)]
enum HookCmd {
    WorktreeCreate,
    WorktreeRemove,
    SessionStart,
    /// Release only the temporary folder owned by this finished Claude Code session.
    SessionEnd,
    SubagentStart,
    PreToolUse,
    PostToolUse,
}

fn main() {
    // Started by Cargo as `RUSTC_WRAPPER`: compile through the cache, and
    // say nothing of its own, since Cargo reads what rustc says.
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if rustcache::is_wrapper_call(&argv) {
        std::process::exit(rustcache::wrap(&argv));
    }
    // A closed pipe (`xt du | head`) is not an error worth a crash report.
    // The report itself must not fail: a panic here ends the process at once.
    std::panic::set_hook(Box::new(|info| {
        let text = info.to_string();
        if text.contains("failed printing to stdout") {
            std::process::exit(0);
        }
        say::last(format_args!("xt: internal error: {text}"));
    }));
    let started = std::time::Instant::now();
    // On a thread of its own with room to spare: Windows gives the main
    // thread 1 MB, and an unoptimised build's frames outgrow it at once.
    let outcome = std::thread::Builder::new()
        .name("xt".into())
        .stack_size(32 << 20)
        .spawn(run)
        .map_err(anyhow::Error::from)
        .and_then(|thread| thread.join().unwrap_or_else(|_| Err(anyhow::anyhow!("stopped on an internal error"))));
    trace::summary(started);
    match outcome {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("xt: {e:#}");
            std::process::exit(1);
        }
    }
}

/// The wire named, or else the one the current folder is in.
fn named_or_here(repo: &Repo, cwd: &Path, name: Option<String>) -> Result<String> {
    match name {
        Some(name) => Ok(name),
        None => Ok(here(repo, cwd).context("name the wire, or run this inside it")?.1),
    }
}

/// The wire the current folder is in, and its name.
fn here(repo: &Repo, cwd: &Path) -> Result<(PathBuf, String)> {
    let Some((root, _)) = wire::locate(repo, cwd) else {
        // A wire still being made has no record yet, but is a wire.
        if let Some(m) = wire::being_made_at(repo, cwd) {
            return Ok((m.path, m.name));
        }
        anyhow::bail!("this command runs inside a wire");
    };
    let name = repo
        .records()
        .into_iter()
        .find(|r| r.path == root)
        .map(|r| r.name)
        .context("this wire is not registered")?;
    Ok((root, name))
}

fn run() -> Result<i32> {
    // Run as administrator, what this makes stays usable by the same
    // person's ordinary sessions.
    owner::own_what_is_made();
    let cli = Cli::parse();
    let cwd = procs::long_name(&std::env::current_dir().context("no current folder")?).into_owned();
    ident::set(ident::Given {
        model: cli.model.clone(),
        session: cli.session.clone(),
        transcript: cli.transcript.clone(),
        fallback_model: None,
    });
    // Who writes from here: the wire this runs in, or the main folder.
    let author_here = |repo: &Repo| {
        let place = here(repo, &cwd).map(|(_, n)| n).unwrap_or_else(|_| "main".into());
        let a = ident::Author::here(Some(repo), &place);
        a.remind(Some(repo));
        a
    };
    if cli.interactive {
        let start = views_for(cli.cmd.as_ref())?;
        return tui::run(&cwd, start);
    }
    let Some(cmd) = cli.cmd else {
        <Cli as clap::CommandFactory>::command().print_help()?;
        return Ok(2);
    };
    match cmd {
        Cmd::Init {
            wires_root,
            xt_dir,
            link,
            link_all,
            link_auto,
            hardlink,
            real,
            check,
            check_when,
            add_check,
            add_check_when,
            remove_check,
            check_order,
            reuse_tree_check,
            own,
            add_own,
            remove_own,
            show,
            keep,
            build_slots,
            check_timeout,
            build_lease,
            volume_file,
            trunk_branch,
            cache_dir,
            playtest_project,
            drop_after_plug,
            keep_goldens,
            kept_days,
            keep_limit_gb,
            seed,
            seed_group,
            add_seed,
            remove_seed,
            min_free_gb,
            storage_limit_gb,
            slot_limit_gb,
            incremental,
            sccache,
            rust_cache,
            rust_cache_days,
            warm_builds,
            single_target,
            feedback,
            guard_main,
            trunk_check,
            trunk_check_every,
            trunk_check_timeout,
            trunk_check_max_age,
        } => {
            let mut repo = Repo::discover(&cwd)?;
            if show {
                if !repo.initialised {
                    bail!("Crosstalk is not set up in this repository yet: `xt init` sets it up");
                }
                print!("{}", show_setup(&repo));
                return Ok(0);
            }
            let _config = slots::acquire_quiet(&repo, "config.edit")?;
            repo = Repo::discover(&cwd)?;
            let first = !repo.initialised;
            let on_off = |value: &str, option: &str| -> Result<bool> {
                match value {
                    "on" => Ok(true),
                    "off" => Ok(false),
                    _ => bail!("--{option} is `on` or `off`"),
                }
            };
            let mut changed = false;
            if let Some(v) = &drop_after_plug {
                repo.cfg.drop_after_plug = on_off(v, "drop-after-plug")?;
                changed = true;
            }
            if let Some(v) = &sccache {
                repo.cfg.sccache = on_off(v, "sccache")?;
                changed = true;
            }
            if let Some(v) = &rust_cache {
                repo.cfg.rust_cache = Some(on_off(v, "rust-cache")?);
                changed = true;
            }
            if let Some(d) = rust_cache_days {
                repo.cfg.rust_cache_days = d;
                changed = true;
            }
            if let Some(v) = &single_target {
                repo.cfg.single_target = Some(on_off(v, "single-target")?);
                changed = true;
            }
            if let Some(v) = &warm_builds {
                repo.cfg.warm_builds = Some(on_off(v, "warm-builds")?);
                changed = true;
            }
            if let Some(v) = &feedback {
                repo.cfg.feedback = on_off(v, "feedback")?;
                changed = true;
            }
            if let Some(v) = &guard_main {
                repo.cfg.guard_main = on_off(v, "guard-main")?;
                changed = true;
            }
            if !reuse_tree_check.is_empty() {
                let declared = if reuse_tree_check.iter().any(|s| s == "none") { Vec::new() } else { reuse_tree_check };
                for c in &declared {
                    if !repo.cfg.checks.iter().any(|k| &k.run == c)
                        && !check.contains(c)
                        && !add_check.contains(c)
                        && !check_when
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .chain(add_check_when.as_chunks::<2>().0.iter())
                            .any(|p| &p[1] == c)
                    {
                        bail!("--reuse-tree-check must name a configured check")
                    }
                }
                repo.cfg.reuse_tree_checks = declared;
                changed = true;
            }
            if let Some(v) = &check_order {
                repo.cfg.checks_in_given_order = match v.as_str() {
                    "fastest" => false,
                    "given" => true,
                    _ => bail!("--check-order is `fastest` or `given`"),
                };
                changed = true;
            }
            if let Some(v) = &incremental {
                repo.cfg.cargo_incremental = match v.as_str() {
                    "default" => None,
                    other => Some(on_off(other, "incremental")?),
                };
                changed = true;
            }
            if let Some(n) = keep_goldens {
                repo.cfg.keep_goldens = n.max(1);
                changed = true;
            }
            if let Some(d) = kept_days {
                repo.cfg.kept_days = Some(d);
                changed = true;
            }
            if let Some(gb) = keep_limit_gb {
                repo.cfg.keep_limit_gb = Some(gb);
                changed = true;
            }
            if seed.iter().any(|p| p == "none") {
                repo.cfg.seed = Vec::new();
                changed = true;
            } else if !seed.is_empty() {
                repo.cfg.seed = seed.iter().map(|p| p.trim().replace('\\', "/").trim_matches('/').to_string()).collect();
                changed = true;
            }
            if !add_seed.is_empty() || !remove_seed.is_empty() {
                let tidy = |p: &str| p.trim().replace('\\', "/").trim_matches('/').to_string();
                let mut list = repo.cfg.seed.clone();
                for gone in remove_seed.iter().map(|p| tidy(p)) {
                    if !list.contains(&gone) {
                        bail!("`{gone}` is not among the seeded paths ({}): `xt init --show` lists them", list.join(", "));
                    }
                    list.retain(|p| *p != gone);
                }
                for added in add_seed.iter().map(|p| tidy(p)) {
                    if !added.is_empty() && !list.contains(&added) {
                        list.push(added);
                    }
                }
                repo.cfg.seed = list;
                changed = true;
            }
            for entry in seed_group {
                let (group, path) = entry.split_once('=').context("use --seed-group NAME=PATTERN")?;
                if !repo::valid_name(group) {
                    bail!("invalid seed group name")
                }
                if path == "none" {
                    repo.cfg.seed_groups.remove(group);
                } else {
                    let paths = seed::selection(&repo, &[], &[path.into()])?;
                    let list = repo.cfg.seed_groups.entry(group.to_string()).or_default();
                    list.extend(paths);
                    list.sort();
                    list.dedup();
                }
                changed = true;
            }
            repo.cfg.seed_groups.retain(|_, list| {
                list.retain(|p| repo.cfg.seed.contains(p));
                !list.is_empty()
            });
            if let Some(project) = playtest_project {
                repo.cfg.playtest_project = if project == "none" {
                    None
                } else {
                    Some(playtests::validate(&cwd.join(project))?)
                };
                changed = true;
            }
            if let Some(gb) = storage_limit_gb {
                repo.cfg.storage_limit_gb = gb;
                changed = true;
            }
            if let Some(gb) = slot_limit_gb {
                repo.cfg.slot_limit_gb = gb;
                changed = true;
            }
            if let Some(gb) = min_free_gb {
                repo.cfg.min_free_gb = Some(gb);
                changed = true;
            }
            if !trunk_check.is_empty() {
                repo.cfg.trunk_checks = match trunk_check.iter().any(|c| c == "none") {
                    true => Vec::new(),
                    false => trunk_check.iter().map(|c| checks::Check::always(c)).collect(),
                };
                changed = true;
            }
            if let Some(n) = trunk_check_every {
                repo.cfg.trunk_check_every = n;
                changed = true;
            }
            if let Some(t) = trunk_check_timeout {
                repo.cfg.trunk_check_timeout_secs = t;
                changed = true;
            }
            if let Some(h) = trunk_check_max_age {
                repo.cfg.trunk_check_max_hours = h;
                changed = true;
            }
            if changed {
                std::fs::create_dir_all(&repo.state)?;
                repo.save_config()?;
            }
            match cache_dir.as_deref() {
                Some("none") => repo.cfg.cache_dir = None,
                Some(d) => {
                    let p = PathBuf::from(d);
                    repo.cfg.cache_dir = Some(if p.is_absolute() { p } else { cwd.join(p) });
                }
                None => {}
            }
            match trunk_branch {
                Some(b) => {
                    if !git::git_ok(&repo.main, ["rev-parse", "--verify", "--quiet", &format!("refs/heads/{b}^{{commit}}")]) {
                        bail!("there is no branch `{b}` in this repository");
                    }
                    repo.cfg.trunk_branch = b;
                }
                None if repo.cfg.trunk_branch.is_empty() => {
                    // Recorded once, so that a later checkout in the main
                    // folder cannot change what trunk means.
                    if let Ok(b) = git::git(&repo.main, ["symbolic-ref", "--short", "-q", "HEAD"]) {
                        repo.cfg.trunk_branch = b;
                    }
                }
                None => {}
            }
            if repo.initialised {
                std::fs::create_dir_all(&repo.state)?;
                repo.save_config()?;
            }
            let trunk_branch = repo.cfg.trunk_branch.clone();
            if let Some(t) = check_timeout {
                repo.cfg.check_timeout_secs = t;
            }
            if let Some(lease) = &build_lease {
                repo.cfg.build_lease_secs = Some(match lease.trim() {
                    "off" | "none" | "0" => 0,
                    text => slots::parse_duration(text)?.as_secs(),
                });
                println!("Build lease: {}.", slots::describe_lease(&repo));
            }
            if let Some(v) = volume_file {
                repo.cfg.volume_file = Some(v);
            }
            if repo.initialised || check_timeout.is_some() || build_lease.is_some() || repo.cfg.volume_file.is_some() || cache_dir.is_some() {
                std::fs::create_dir_all(&repo.state)?;
                repo.save_config()?;
            }
            let default_cache = first && cache_dir.is_none();
            let mut checks: Vec<checks::Check> = check.iter().map(|c| checks::Check::always(c)).collect();
            for pair in check_when.as_chunks::<2>().0 {
                checks.push(checks::Check::limited(&pair[0], &pair[1])?);
            }
            // One check added or removed, the others kept. Stored here, since
            // `init` keeps the list as it is when given none.
            if !add_check.is_empty() || !add_check_when.is_empty() || !remove_check.is_empty() {
                let mut adds: Vec<checks::Check> = add_check.iter().map(|c| checks::Check::always(c)).collect();
                for pair in add_check_when.as_chunks::<2>().0 {
                    adds.push(checks::Check::limited(&pair[0], &pair[1])?);
                }
                let start = match checks.is_empty() {
                    true => repo.cfg.checks.clone(),
                    false => std::mem::take(&mut checks),
                };
                repo.cfg.checks = checks::edit(start, &remove_check, adds)?;
                std::fs::create_dir_all(&repo.state)?;
                repo.save_config()?;
            }
            let mut own = own;
            if !add_own.is_empty() || !remove_own.is_empty() {
                let tidy = |p: &str| p.trim().replace('\\', "/").trim_matches('/').to_string();
                let mut list: Vec<String> = match own.iter().any(|p| p == "none") {
                    true => Vec::new(),
                    false if own.is_empty() => repo.cfg.owned.clone(),
                    false => own.iter().map(|p| tidy(p)).collect(),
                };
                for gone in remove_own.iter().map(|p| tidy(p)) {
                    if !list.contains(&gone) {
                        bail!("`{gone}` is not among the owned paths ({}): `xt init --show` lists them", list.join(", "));
                    }
                    list.retain(|p| *p != gone);
                }
                for added in add_own.iter().map(|p| tidy(p)) {
                    if !list.contains(&added) {
                        list.push(added);
                    }
                }
                repo.cfg.owned = list;
                std::fs::create_dir_all(&repo.state)?;
                repo.save_config()?;
                own = Vec::new();
            }
            init(&cwd, wires_root, xt_dir, link, link_all, link_auto, hardlink, real, checks, own, keep, build_slots, trunk_branch, default_cache, first)?;
            if warm_builds.as_deref() == Some("off") {
                let repo = Repo::discover(&cwd)?;
                let removed = warm::remove_idle(&repo, 0);
                if removed > 0 {
                    println!("  warm builds  off: removed {removed} warm build folder(s)");
                }
            }
            {
                // On by default where the volume shares blocks: written now, so
                // that every `cargo` in a wire goes through it.
                let repo = Repo::discover(&cwd)?;
                let on = repo.rust_cache_on();
                if on || rust_cache.is_some() {
                    for line in rustcache::install(&repo, on)? {
                        println!("  rust cache   {line}");
                    }
                }
                if feedback.is_some() {
                    let stale = setup::instructions_are_stale(&repo);
                    println!(
                        "  feedback     {}{}",
                        match repo.cfg.feedback {
                            true => "on: agents are told at their next session start, and `xt feedback report` gathers what they write",
                            false => "off: agents can no longer write it; what they wrote stays (`xt feedback report`)",
                        },
                        if stale { ". Run `xt agents install` to bring AGENTS.md up to date" } else { "" }
                    );
                }
            }
        }
        Cmd::Search { query, what, exact, place, limit } => {
            let repo = Repo::open(&cwd)?;
            if !["all", "text", "symbols", "files"].contains(&what.as_str()) {
                bail!("--what is one of: all, text, symbols, files");
            }
            let text = query.join(" ");
            let found = index::search(&repo, &index::Query { text: &text, what: &what, place: &place, limit, exact })?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&found)?);
            } else {
                print!("{}", index::render(&found, "`xt index --skipped` lists them."));
            }
        }
        Cmd::Index { rebuild, skipped } => {
            let repo = Repo::open(&cwd)?;
            if rebuild {
                index::reset(&repo)?;
            }
            let done = index::update(&repo)?;
            let s = index::stats(&repo)?;
            let left_out = index::unsearched(&repo)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "updated": done, "index": s, "not_searched": left_out }))?
                );
            } else if skipped {
                if left_out.is_empty() {
                    println!("No text file is left out of the index for its size.");
                }
                for f in &left_out {
                    println!("  {:>10}  {}  ({})", human(f.bytes), f.path, f.place);
                }
                println!(
                    "Also not indexed: {} binary file(s) and {} Git LFS file(s).",
                    s.skipped_binary, s.skipped_lfs
                );
            } else {
                println!(
                    "Index up to date in {} ms: {} new file(s) indexed, {} new file(s) skipped.",
                    done.ms, done.indexed, done.skipped
                );
                println!(
                    "It holds {} text files and {} declared names, in {}.",
                    s.files_indexed,
                    s.symbols,
                    human(s.bytes_on_disk)
                );
                println!(
                    "Not indexed: {} binary, {} Git LFS, {} large text file(s) (`xt index --skipped` lists the last).",
                    s.skipped_binary, s.skipped_lfs, s.skipped_large
                );
                for (scope, files) in &s.scopes {
                    let what = if scope.starts_with("wire:") { "changed file(s)" } else { "file(s)" };
                    println!("  {:<34} {files} {what}", scope.replace("wire:", "wire "));
                }
            }
        }
        Cmd::Feedback { cmd } => {
            let repo = Repo::open(&cwd)?;
            let me = here(&repo, &cwd).map(|(_, n)| n).unwrap_or_else(|_| "main".into());
            match cmd {
                FeedbackCmd::Guide => {
                    feedback::mark_guide_read(&repo, &ident::Author::here(Some(&repo), &me));
                    print!("{}", feedback::guide());
                }
                FeedbackCmd::Add { text, kind, about, same_as } => {
                    if let Some(why) = feedback::refused(&repo) {
                        bail!(why);
                    }
                    let by = author_here(&repo);
                    let added = feedback::add(&repo, kind.as_deref(), about.as_deref(), &text, same_as.as_deref(), &by)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&added.entry)?);
                    } else {
                        println!("{}", feedback::added_message(&added));
                        if added.show_guide {
                            println!("\nFor the next one, the guide (`xt feedback guide`):\n\n{}", feedback::guide());
                        }
                    }
                }
                FeedbackCmd::List { all } => {
                    let entries = feedback::list(&repo);
                    match cli.json {
                        true => println!("{}", serde_json::to_string_pretty(&entries)?),
                        false => print!("{}", feedback::render_list(&entries, all, repo.cfg.feedback)),
                    }
                }
                FeedbackCmd::Show { id } => {
                    let entry = feedback::get(&repo, &id)?;
                    match cli.json {
                        true => println!("{}", serde_json::to_string_pretty(&entry)?),
                        false => print!("{}", feedback::render_one(&entry)),
                    }
                }
                FeedbackCmd::Report { all, out } => {
                    let text = feedback::report(&repo, &feedback::list(&repo), all);
                    match out {
                        Some(path) => {
                            let path = if path.is_absolute() { path } else { cwd.join(path) };
                            repo::atomic_write(&path, &text)?;
                            println!(
                                "Wrote {}. Once it is passed on, `xt feedback mark read all` marks these entries read, so \
                                 the next report holds only what is new.",
                                path.display()
                            );
                        }
                        None => print!("{text}"),
                    }
                }
                FeedbackCmd::Mark { .. } | FeedbackCmd::Done { .. } => {
                    let (state, ids, note, fixed_in) = match cmd {
                        FeedbackCmd::Mark { state, ids, note, fixed_in } => (feedback::State::parse(&state)?, ids, note, fixed_in),
                        FeedbackCmd::Done { ids, note } => (feedback::State::Read, ids, note, None),
                        _ => unreachable!(),
                    };
                    let by = author_here(&repo);
                    let marked =
                        feedback::mark(&repo, &ids, state, note.as_deref().unwrap_or(""), fixed_in.as_deref(), &by)?;
                    match cli.json {
                        true => println!("{}", serde_json::to_string_pretty(&marked.changed)?),
                        false => println!("{}", marked.describe()),
                    }
                }
            }
        }
        Cmd::Task { cmd } => {
            let repo = Repo::open(&cwd)?;
            let me = here(&repo, &cwd).map(|(_, n)| n).unwrap_or_else(|_| "main".into());
            let writes = !matches!(cmd, TaskCmd::List { .. } | TaskCmd::Show { .. });
            let author = match writes {
                true => author_here(&repo),
                false => ident::Author::here(Some(&repo), &me),
            };
            let none = tasks::Change { status: None, progress: None, note: None, owner: None, takeover: false };
            match cmd {
                TaskCmd::Add { title, note } => {
                    let t = tasks::add(&repo, &title, note.as_deref(), &author)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&t)?);
                    } else {
                        println!("Created {}: {}", t.id, t.title);
                    }
                }
                TaskCmd::List { all } => {
                    let mut list = tasks::list(&repo)?;
                    tasks::note_standing(&repo, &mut list);
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&list)?);
                    } else {
                        print!("{}", tasks::render(&list, all));
                    }
                }
                TaskCmd::Show { id } => {
                    let mut t = vec![tasks::get(&repo, &id)?];
                    tasks::note_standing(&repo, &mut t);
                    let t = t.remove(0);
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&t)?);
                    } else {
                        print!("{}", tasks::render_one(&t));
                    }
                }
                TaskCmd::Update { id, status, progress, note, owner, takeover } => {
                    let change = tasks::Change {
                        status: status.as_deref(),
                        progress,
                        note: note.as_deref(),
                        owner: owner.as_deref(),
                        takeover,
                    };
                    print!("{}", tasks::render_one(&tasks::update(&repo, &id, &change, &author)?));
                }
                TaskCmd::Claim { id, takeover } => {
                    let change = tasks::Change { status: Some("doing"), takeover, ..none };
                    print!("{}", tasks::render_one(&tasks::update(&repo, &id, &change, &author)?));
                }
                TaskCmd::Done { id, note } => {
                    let change = tasks::Change { status: Some("done"), note: note.as_deref(), ..none };
                    print!("{}", tasks::render_one(&tasks::update(&repo, &id, &change, &author)?));
                }
                TaskCmd::Import { file, dry_run } => {
                    let file = if file.is_absolute() { file } else { cwd.join(file) };
                    let titles = tasks::import(&repo, &file, &author, dry_run)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&titles)?);
                    } else if titles.is_empty() {
                        println!("Nothing to file: {} has no table rows or open checklist items that are not tasks already.", file.display());
                    } else {
                        println!("{} {} task(s):", if dry_run { "Would file" } else { "Filed" }, titles.len());
                        for t in &titles {
                            println!("  {t}");
                        }
                    }
                }
            }
        }
        Cmd::Volume { cmd } => {
            // The repository's own volume file, read without attaching anything.
            let configured = || Repo::discover(&cwd).ok().and_then(|r| r.cfg.volume_file);
            match cmd {
                VolumeCmd::Create { file, size_gb, letter, fixed, dry_run } => {
                    let plan = volume::CreatePlan { file: file.clone(), size_gb, letter, fixed };
                    println!("{}", volume::create(&plan, dry_run)?);
                    if !dry_run {
                        let l = letter.to_ascii_uppercase();
                        println!("Next, in your repository:");
                        println!(
                            "  xt init --wires-root {l}:\\<name>\\w --xt-dir {l}:\\<name>\\xt --volume-file \"{}\" --link-auto",
                            file.display()
                        );
                    }
                }
                VolumeCmd::Remove { file, letter, yes, dry_run } => {
                    let by_letter = letter.is_some();
                    let file = match letter {
                        Some(l) => volume::file_for_letter(l)?,
                        None => file
                            .or_else(configured)
                            .context("give --letter or --file: no volume file is configured here")?,
                    };
                    if by_letter {
                        println!("Drive {}: is the volume in {}", letter.unwrap().to_ascii_uppercase(), file.display());
                    }
                    // Wires are only known for the repository this runs in.
                    let same_volume = |repo: &Repo| repo.cfg.volume_file.as_deref() == Some(file.as_path());
                    if let Some(repo) = Repo::discover(&cwd).ok().filter(same_volume) {
                        let on_it: Vec<String> = repo
                            .records()
                            .into_iter()
                            .filter(|r| !r.adopted && r.path.starts_with(repo.cfg.wires_root.ancestors().last().unwrap()))
                            .map(|r| r.name)
                            .collect();
                        if !on_it.is_empty() {
                            println!("Wires of this repository on the volume: {}", on_it.join(", "));
                            println!("Their commits and checkpoints stay in the repository; anything else in them is lost.");
                        }
                    }
                    if !yes && !dry_run {
                        bail!(
                            "this deletes {} and everything on the volume. Add --yes to confirm, or --dry-run to see the steps.",
                            file.display()
                        );
                    }
                    println!("{}", volume::remove(&file, dry_run)?);
                }
                VolumeCmd::Grow { size_gb, dry_run, queue } => {
                    println!("{}", volume::grow(&Repo::open(&cwd)?, size_gb, dry_run, queue)?);
                }
                VolumeCmd::Compact { dry_run, when_idle, watch } => {
                    println!("{}", volume::compact(&Repo::open(&cwd)?, dry_run, when_idle, watch)?);
                }
                VolumeCmd::Status { file, letter } => {
                    if let Ok(repo) = Repo::discover(&cwd) {
                        if let Some(note) = admin::notice(&repo) { println!("{note}"); }
                    }
                    let file = match letter {
                        Some(l) => volume::file_for_letter(l)?,
                        None => file
                            .or_else(configured)
                            .context("give --letter or --file: no volume file is configured here")?,
                    };
                    if !file.is_file() {
                        println!("{} does not exist.", file.display());
                    } else {
                        let (on_host, capacity) = volume::sizes(&file)?;
                        println!("{}", file.display());
                        println!("  on the host disk  {}", human(on_host));
                        println!("  capacity          {}", human(capacity));
                        if let Some(bytes) = volume::allocated(&file) {
                            println!("  allocated on host {}", human(bytes));
                            if let Ok(repo) = Repo::discover(&cwd) {
                                if let Some(s) = volume::space(&repo).filter(|s| s.file.as_ref() == Some(&file)) {
                                    let used = s.total.saturating_sub(s.free);
                                    println!("  used inside       {}", human(used));
                                    println!("  allocation gap    {} (potential only)", human(bytes.saturating_sub(used)));
                                    if let Some(free) = s.host_free {
                                        println!("  host free         {}", human(free));
                                    }
                                }
                            }
                        }
                        if let Some(block) = volume::block_size(&file) {
                            println!("  block size        {}", human(block));
                            if block > volume::BLOCK_BYTES {
                                println!(
                                    "  Room freed inside goes back to the host only a whole block at a time, and ReFS frees room in pieces of about a megabyte, so `xt volume compact` can give back little. A volume made by `xt volume create` now uses {} blocks.",
                                    human(volume::BLOCK_BYTES)
                                );
                            }
                        }
                    }
                }
            }
        }
        Cmd::Unlock { path, force } => {
            let path = if path.is_absolute() { path } else { cwd.join(path) };
            if !path.is_dir() {
                bail!("{} is not a folder", path.display());
            }
            let bases = base::find(&path);
            if bases.is_empty() {
                println!("No Crosstalk base was found under {}. Nothing is protected there.", path.display());
                return Ok(0);
            }
            // A base that wires still link into must stay protected: unlocked,
            // those wires could change files every one of them shares.
            if let Ok(repo) = Repo::discover(&cwd) {
                if repo.initialised && !force {
                    let ours = repo.cfg.xt_dir.join("base");
                    for b in bases.iter().filter(|b| repo::same_path(b.parent().unwrap_or(b), &ours)) {
                        let commit = base::commit_of(b);
                        let users: Vec<String> = repo
                            .records()
                            .into_iter()
                            .filter(|r| r.base == commit && r.path.is_dir())
                            .map(|r| r.name)
                            .collect();
                        if !users.is_empty() {
                            bail!(
                                "wire(s) {} still link into the base {}. Remove them first with `xt wire drop`, or pass --force. Nothing was unlocked.",
                                users.join(", "),
                                b.display()
                            );
                        }
                    }
                }
            }
            let mut files = 0;
            for b in &bases {
                base::unlock(b)?;
                files += fsclone::measure(&b.join("tree")).0;
            }
            println!(
                "Unlocked {} base(s) under {}: {} file(s). They can now be deleted with ordinary tools.",
                bases.len(),
                path.display(),
                files
            );
            println!("Nothing was deleted. A base that xt uses again is protected again.");
        }
        Cmd::Purge { dry_run } => purge::run(&Repo::open(&cwd)?, dry_run, cli.json)?,
        Cmd::Gc { landed, dry_run, reclaim } => {
            let repo = Repo::open(&cwd)?;
            if dry_run || reclaim {
                storage::plan(&repo, dry_run, reclaim, landed)?.print(cli.json)?;
                return Ok(0);
            }
            let _maintenance =
                slots::maintenance(&repo)?.context("exclusive timing active or waiting. Retry gc later")?;
            let r = gc::run(&repo, landed)?;
            println!(
                "Removed {} stale gate lane(s), {} half-built base(s), {} unused base(s), {} old log(s), {} old build snapshot(s), {} dead record(s).",
                r.lanes, r.staging, r.bases, r.logs, r.goldens, r.records
            );
            if !r.branches.is_empty() {
                println!("Deleted branch(es) of removed wires, now that trunk has their commits: {}", r.branches.join(", "));
            }
            for w in &r.wires {
                println!("Removed landed wire {w}");
            }
            if r.surplus_slots > 0 {
                println!("Removed {} idle surplus warm build folder(s).", r.surplus_slots);
            }
            if r.kept > 0 {
                println!("Removed {} folder(s) of kept files older than {} days.", r.kept, repo.cfg.kept_days());
            }
            if r.cache_evicted > 0 {
                println!("Removed {} kept compile(s) nobody had used for {} days.", r.cache_evicted, r.cache_days);
            }
            if !r.trimmed.is_empty() {
                println!(
                    "Trimmed the build output of wires nobody has built in for 12 hours, {} in all: {}.",
                    human(r.trimmed_bytes),
                    r.trimmed.join(", ")
                );
            }
            if !r.build_data.is_empty() {
                println!("Build data no build will read again: {}.", r.build_data.describe());
            }
            if let Some(room) = &r.room {
                println!("{}", room.describe());
            }
            if r.bytes > 0 {
                println!("About {} of files removed.", human(r.bytes));
            }
        }
        Cmd::Update { check, tag, from, no_sync, check_background } => {
            if check_background {
                update::check_background();
                return Ok(0);
            }
            if check {
                let current = env!("CARGO_PKG_VERSION");
                let rel = update::latest_release()?;
                update::record_check(&rel);
                match update::compare_versions(current, &rel.version) {
                    Some(std::cmp::Ordering::Less) => {
                        println!("Crosstalk {current} -> {} available ({}).", rel.version, rel.url);
                        println!("Run `xt update` to download, verify SHA-256, and upgrade in place.");
                    }
                    _ => println!("Crosstalk {current} is up to date (latest on GitHub: {}).", rel.tag),
                }
                return Ok(0);
            }
            let (from_ver, to_ver, target, old_in_use, changed) = if let Some(src) = from {
                let src = if src.is_absolute() { src } else { cwd.join(src) };
                let current = env!("CARGO_PKG_VERSION").to_string();
                let new_ver = update::probe_version(&src)?;
                let target = std::env::current_exe().context("locating the current xt executable")?;
                let replaced = update::replace_exe(&target, &src)?;
                update::record_installed(&new_ver);
                (current, new_ver, target, replaced.old_in_use, true)
            } else {
                let done = update::install_release(tag.as_deref())?;
                (done.from, done.to, done.target, done.old_in_use, done.changed)
            };
            if !changed {
                println!("Crosstalk {from_ver} is already at {to_ver}.");
                return Ok(0);
            }
            println!("Updated {} from {from_ver} to {to_ver} in place.", target.display());
            if !no_sync {
                match update::refresh_repo_with(&target, &cwd) {
                    Some(Ok(files)) if !files.is_empty() => {
                        println!("Refreshed {} hook/config file(s) across the repository and existing wires:", files.len());
                        for f in &files {
                            println!("  {f}");
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        eprintln!("crosstalk: binary updated, but refreshing hooks in this repository failed: {e:#}");
                        eprintln!("crosstalk: run `xt agents install --refresh` to update hooks and existing wires.");
                    }
                    None => {}
                }
            }
            if old_in_use {
                println!(
                    "Running MCP servers keep working on the previous binary until restarted; CLI commands, hooks, and \
                     existing wires use {to_ver} immediately."
                );
            } else {
                println!("CLI commands, hooks, and existing wires use {to_ver} immediately; no work was modified.");
            }
        }
        Cmd::Metrics { replay } => {
            println!("{}", serde_json::to_string_pretty(&metrics::report(&Repo::open(&cwd)?, replay))?)
        }
        Cmd::Artifact { cmd } => {
            let repo = Repo::open(&cwd)?;
            let root = here(&repo, &cwd).map(|w| w.0).unwrap_or_else(|_| repo.main.clone());
            provenance::show(&repo, &root, &cwd, cmd, cli.json)?
        }
        Cmd::Doctor => doctor::run(&Repo::discover(&cwd)?)?,
        Cmd::Status { all, quick, verbose } => status(&Repo::open(&cwd)?, &cwd, cli.json, all, quick, verbose)?,
        Cmd::Wire { cmd } => {
            let repo = Repo::open(&cwd)?;
            match cmd {
                WireCmd::Wait { name } => println!("Wire {name} ready at {}", wire::wait(&repo, &name)?.display()),
                WireCmd::New {
                    name,
                    background,
                    description,
                    from,
                    verify,
                    full,
                    no_build_output,
                    light,
                    carry,
                    own,
                    no_seed,
                    seed_group,
                } => {
                    return wire::launch(&repo, &name, background, || {
                        let inputs = wire::Inputs::validate(&repo, from.as_deref(), &carry, &own)?;
                        // Landed wires that were waiting for their session to end.
                        for gone in landed::sweep(&repo) {
                            eprintln!("crosstalk: removed landed wire {gone}, which nothing uses any more");
                        }
                        let purpose = wire::Purpose {
                            description: description.clone(),
                            author: Some(author_here(&repo)),
                            no_build_output: no_build_output || light,
                            no_seed: light || no_seed,
                            selection: seed::selection(&repo, &seed_group, &[])?,
                        };
                        trace::progress_on();
                        let made = wire::create(&repo, &name, from.as_deref(), verify, full, purpose)?;
                        let (carried, owned) = inputs.apply(&made.record)?;
                        let owned_names: Vec<String> = owned.iter().map(|(p, _)| p.clone()).collect();
                        if description.is_none() {
                            eprintln!(
                                "crosstalk: wire {name} has no description. Say what it is for in 8 to 32 words: \
                             `xt wire describe \"<what this wire is for and what done looks like>\" --wire {name}`"
                        );
                    }
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&made.record)?);
                        return Ok(0);
                    }
                    let s = made.record.stats.clone().unwrap_or_default();
                    println!("Wire {} at {}", made.record.name, made.record.path.display());
                    println!(
                        "  {} files, {} in {} ms{}",
                        s.files,
                        human(s.bytes),
                        made.record.create_ms.unwrap_or(0),
                        if made.base_built { " (including a new base)" } else { "" }
                    );
                    for (rel, done) in &owned {
                        match (done.folders.len(), done.files) {
                            (0, 0) => println!("  owned `{rel}` (already editable)"),
                            (d, f) => println!("  owned `{rel}` (editable: {d} linked folder(s) split, {f} file(s) privatised)"),
                        }
                    }
                    let still_linked: Vec<String> = made
                        .record
                        .linked
                        .iter()
                        .filter(|d| links::is_link(&made.record.path.join(d)))
                        .cloned()
                        .collect();
                    if !still_linked.is_empty() {
                        println!("  linked to the base: {}", still_linked.join(", "));
                    }
                    // Files hard-linked to the base are read-only in place
                    // too: an editor that writes into a file is refused.
                    let hard = wire::hard_linked_dirs(&repo, &made.record.path, &still_linked, full, &owned_names);
                    if !hard.is_empty() {
                        println!("  files hard-linked to the base: those in {}", hard.join(", "));
                    }
                    if !still_linked.is_empty() || !hard.is_empty() {
                        println!(
                            "  These are read-only until made the wire's own: `xt own <path>` (`--deep` for a folder), \
                             or pass `--own <path>` on `xt wire new`. Claude Code's edits do it themselves; a tool that \
                             writes in place, a recursive copy without dereferencing links, or a test that rejects links \
                             needs `xt own --deep <folder>`."
                        );
                    }
                    if let Some(line) = seed::describe(&made.seeded) {
                        println!("  {line}");
                    }
                    for failed in &made.seeded.failed {
                        eprintln!("crosstalk: not seeded: {failed}");
                    }
                    for c in &carried {
                        println!(
                            "  carried `{}` from `{}` ({} file(s), {}{})",
                            c.path,
                            made.record.from.as_deref().unwrap_or(""),
                            c.files,
                            human(c.bytes),
                            if c.shared { ", block-shared" } else { "" }
                        );
                    }
                    // Help agents notice missing ignored dependencies right away.
                    if let Some(src_name) = made.record.from.as_deref() {
                        if let Some(src) = repo.record(src_name).filter(|r| r.path.is_dir()) {
                            let missing: Vec<String> = seed::ignored_inputs_in(&src.path)
                                .into_iter()
                                .filter(|rel| std::fs::symlink_metadata(made.record.path.join(rel)).is_err())
                                .collect();
                            if !missing.is_empty() {
                                println!(
                                    "  ignored path(s) in `{src_name}` not carried here: {} (pass `--carry <path>` on \
                                     `xt wire new --from`, install/build here, or ask the owner for `xt init --add-seed`)",
                                    checks::name_some(&missing, 4)
                                );
                            }
                        }
                    } else if repo.cfg.seed.is_empty() {
                        let deps = seed::unseeded_deps(&repo);
                        if !deps.is_empty() {
                            let flags: Vec<String> = deps.iter().take(4).map(|d| format!("--add-seed \"{d}\"")).collect();
                            println!(
                                "  not seeded (ignored in main): {}; ask the owner to add them (`xt init {}`)",
                                checks::name_some(&deps, 4),
                                flags.join(" ")
                            );
                        }
                    }
                    if let Some(line) = wire::describe_lfs(&made.lfs_pointers) {
                        eprintln!("crosstalk: {line}");
                    }
                    if let Some(c) = made.cargo {
                        let from = match &c.built_from {
                            Some(commit) => format!(" from commit {}", &commit[..commit.len().min(10)]),
                            None => String::new(),
                        };
                        println!(
                            "  build output restored: {} files, {}, saved {} ago{from}; {} workspace crates will rebuild",
                            c.stats.files,
                            human(c.stats.bytes),
                            checks::ago(repo::now_unix().saturating_sub(c.saved_unix)),
                            c.reset
                        );
                            for exe in cargo::restored_executables(&made.record.path) {
                                println!(
                                    "  restored executable {}{from}. Rebuild before running or benchmarking this wire.",
                                    exe.display()
                                );
                            }
                        }
                        Ok(0)
                    });
                }
                WireCmd::List => {
                    let all = wire::list(&repo)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&all)?);
                    } else {
                        let records = repo.records();
                        for w in all {
                            println!("{:<13} {:<34} {}", w.kind, w.name, w.branch);
                            if let Some(r) = records.iter().find(|r| r.name == w.name) {
                                println!("{:<13} {}", "", r.about());
                            }
                        }
                    }
                }
                WireCmd::Describe { text, wire: named } => {
                    let name = match named {
                        Some(n) => n,
                        None => here(&repo, &cwd).context("name the wire with --wire, or run this inside it")?.1,
                    };
                    let rec = wire::describe(&repo, &name, &text)?;
                    println!("Wire {}: {}", rec.name, rec.description);
                }
                WireCmd::Ready { note, clear, wire: named } => {
                    let name = match named {
                        Some(n) => n,
                        None => here(&repo, &cwd).context("name the wire with --wire, or run this inside it")?.1,
                    };
                    let rec = wire::set_ready(&repo, &name, note.as_deref().unwrap_or(""), clear)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&rec.ready)?);
                    } else {
                        print!("{}", wire::describe_ready(&rec));
                    }
                }
                WireCmd::Path { name } => {
                    let name = named_or_here(&repo, &cwd, name)?;
                    let rec = repo.record(&name).with_context(|| format!("there is no wire called `{name}`"))?;
                    println!("{}", rec.path.display());
                }
                WireCmd::Show { name } => {
                    let name = named_or_here(&repo, &cwd, name)?;
                    let report = status::gather(&repo, &cwd, false)?;
                    let w = report
                        .wires
                        .iter()
                        .find(|w| w.name == name)
                        .with_context(|| format!("there is no wire called `{name}`"))?;
                    match cli.json {
                        true => println!("{}", serde_json::to_string_pretty(w)?),
                        false => print!("{}", status::one(&report, w)),
                    }
                }
                WireCmd::Seed { list: true, .. } => match repo.cfg.seed.is_empty() {
                    true => println!("The seed list is empty. The owner adds to it with `xt init --add-seed \"<path>\"`."),
                    false => {
                        println!("Files Git ignores that every wire gets:");
                        for path in &repo.cfg.seed {
                            println!("  {path}");
                        }
                        for (group, paths) in &repo.cfg.seed_groups {
                            println!("Group {group}: {}", paths.join(", "));
                        }
                    }
                },
                WireCmd::Seed { wire: named, all, group, path, .. } => {
                    if all {
                        let done = wire::seed_all(&repo)?;
                        for failed in &done.failed {
                            eprintln!("crosstalk: not seeded: {failed}");
                        }
                        if cli.json {
                            println!("{}", serde_json::to_string_pretty(&done)?);
                        } else {
                            let mut targets = vec![format!("{} wire(s)", done.wires_seeded)];
                            if done.slots_seeded > 0 {
                                targets.push(format!("{} warm build slot(s)", done.slots_seeded));
                            }
                            if done.lane_seeded {
                                targets.push("the gate lane".to_string());
                            }
                            println!(
                                "Seeded {}: {} file(s), {}{}.",
                                targets.join(", "),
                                done.files,
                                human(done.bytes),
                                if done.refreshed_files > 0 {
                                    format!(" (refreshed {} file(s), {}, from the main folder)", done.refreshed_files, human(done.refreshed_bytes))
                                } else {
                                    String::new()
                                }
                            );
                            if !done.busy.is_empty() {
                                println!("  Skipped while busy: {} (run `xt wire seed --all` again once idle).", done.busy.join(", "));
                            }
                        }
                        if !done.failed.is_empty() {
                            return Ok(1);
                        }
                        return Ok(0);
                    }
                    let name = match named {
                        Some(n) => n,
                        None => here(&repo, &cwd).context("name the wire with --wire, pass --all, or run this inside a wire")?.1,
                    };
                    let (rec, seeded) = wire::seed(&repo, &name, &seed::selection(&repo, &group, &path)?)?;
                    for failed in &seeded.failed {
                        eprintln!("crosstalk: not seeded: {failed}");
                    }
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&seeded)?);
                    } else {
                        match seed::describe(&seeded) {
                            Some(line) => println!("Wire {}: {line}.", rec.name),
                            None => println!("Wire {}: the seed list ({}) names nothing in the main folder.", rec.name, repo.cfg.seed.join(", ")),
                        }
                    }
                    if !seeded.failed.is_empty() {
                        return Ok(1);
                    }
                }
                WireCmd::Checks { add, remove, wire: named } => {
                    let name = match named {
                        Some(n) => n,
                        None => here(&repo, &cwd).context("name the wire with --wire, or run this inside it")?.1,
                    };
                    let rec = match add.is_empty() && remove.is_empty() {
                        true => repo
                            .records()
                            .into_iter()
                            .find(|r| r.name == name)
                            .with_context(|| format!("there is no wire called `{name}`"))?,
                        false => wire::set_checks(&repo, &name, &add, &remove)?,
                    };
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&rec.checks)?);
                    } else if rec.checks.is_empty() {
                        println!("Wire {}'s plug runs the repository's checks only.", rec.name);
                    } else {
                        println!("Wire {}'s plug also runs:", rec.name);
                        for c in &rec.checks {
                            println!("  {c}");
                        }
                    }
                }
                WireCmd::Drop {
                    verbose,
                    names,
                    force,
                    keep,
                    stop_orphans,
                    dry_run,
                    when_free,
                    waiting,
                    allow_large_keep,
                    scratch,
                    group,
                } => {
                    if waiting {
                        // Waits, so it must not hold the wire itself.
                        let _ = std::env::set_current_dir(&repo.main);
                        let mut code = 0;
                        for name in &names {
                            code = code.max(landed::wait_and_remove(&repo, name));
                        }
                        return Ok(code);
                    }
                    let names = match group {
                        false => names,
                        true => {
                            let mut all = Vec::new();
                            for name in &names {
                                for member in wire::group_of(&repo, name) {
                                    if !all.contains(&member) {
                                        all.push(member);
                                    }
                                }
                            }
                            all
                        }
                    };
                    let scratch = match scratch.as_deref() {
                        None => None,
                        Some("keep") => Some(false),
                        Some("delete") => Some(true),
                        Some(other) => bail!("--scratch is `keep` or `delete`, not `{other}`"),
                    };
                    let options = wire::DropOptions {
                        force,
                        keep,
                        stop_orphans,
                        allow_large_keep,
                        scratch,
                        list_links: dry_run,
                        verbose,
                    };
                    if when_free && !dry_run {
                        let _ = std::env::set_current_dir(&repo.main);
                        let mut rows = Vec::new();
                        let mut refused = None;
                        for name in &names {
                            // Each on its own: one that is refused stops none of the others.
                            let (state, text) = match landed::remove_when_free(&repo, name, &options) {
                                Ok(asked) => (asked.state, asked.text),
                                Err(e) => {
                                    let text = format!("{e:#}");
                                    refused = Some(e);
                                    ("refused", format!("Not removed: {name}: {text}\n"))
                                }
                            };
                            if !cli.json && (state != "refused" || names.len() > 1) {
                                print!("{text}");
                            }
                            rows.push(serde_json::json!({ "wire": name, "state": state, "message": text.trim_end() }));
                        }
                        if cli.json {
                            println!("{}", serde_json::to_string_pretty(&rows)?);
                        }
                        return match refused {
                            Some(e) if names.len() == 1 && !cli.json => Err(e),
                            Some(_) => Ok(1),
                            None => Ok(0),
                        };
                    }
                    if dry_run {
                        let mut plans = Vec::new();
                        for name in &names {
                            plans.push(wire::drop_plan(&repo, name, &options)?);
                        }
                        let blocked = plans.iter().any(|p| p.blocked(force));
                        if cli.json {
                            let mut reports = Vec::new();
                            for plan in &plans {
                                let mut report = serde_json::to_value(plan)?;
                                report["blocked"] = serde_json::json!(plan.blocked(force));
                                reports.push(report);
                            }
                            // One wire keeps the shape it always had.
                            let shown = match reports.len() {
                                1 => reports.remove(0),
                                _ => serde_json::Value::Array(reports),
                            };
                            println!("{}", serde_json::to_string_pretty(&shown)?);
                        } else {
                            for plan in &plans {
                                print!("{}", wire::describe_plan(plan, &options));
                            }
                        }
                        if blocked {
                            // A preview of a removal that would be refused.
                            return Ok(4);
                        }
                    } else if names.len() == 1 {
                        print!("{}", wire::describe_drop(&wire::drop_wire_with(&repo, &names[0], &options)?));
                    } else {
                        // Each removal on its own: one that is refused stops none of the others.
                        let mut refused = Vec::new();
                        for name in &names {
                            match wire::drop_wire_with(&repo, name, &options) {
                                Ok(d) => print!("{}", wire::describe_drop(&d)),
                                Err(e) => {
                                    println!("Not removed: {name}: {e:#}");
                                    refused.push(name.clone());
                                }
                            }
                        }
                        if !refused.is_empty() {
                            eprintln!(
                                "xt: {} of {} wire(s) were not removed: {}",
                                refused.len(),
                                names.len(),
                                refused.join(", ")
                            );
                            return Ok(1);
                        }
                    }
                }
                WireCmd::Trim { names } => {
                    let targets: Vec<(String, PathBuf)> = match names.is_empty() {
                        true => {
                            let (root, name) = here(&repo, &cwd).context("name the wires to trim, or run this inside one")?;
                            vec![(name, root)]
                        }
                        false => {
                            let records = repo.records();
                            names
                                .iter()
                                .map(|n| {
                                    records
                                        .iter()
                                        .find(|r| &r.name == n)
                                        .map(|r| (r.name.clone(), r.path.clone()))
                                        .with_context(|| format!("there is no wire called `{n}`"))
                                })
                                .collect::<Result<_>>()?
                        }
                    };
                    for (name, root) in targets {
                        let t = landed::trim(&root);
                        println!("{name}: removed {} file(s), {}.", t.files, human(t.bytes));
                        if !t.busy.is_empty() {
                            println!("  Left alone, a build is running there: {}.", t.busy.join(", "));
                        }
                    }
                }
                WireCmd::Migrate { name, keep, dry_run } => {
                    let moved = wire::migrate(&repo, &name, &keep, dry_run)?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&moved)?);
                    } else {
                        print!("{}", wire::describe_migrated(&moved));
                    }
                }
            }
        }
        Cmd::Cache { clear, trim } => {
            let repo = Repo::open(&cwd)?;
            let _guard = if clear || trim {
                Some(slots::maintenance(&repo)?.context("exclusive timing active or waiting")?)
            } else {
                None
            };
            if clear {
                rustcache::clear(&repo)?;
                println!("Removed everything the Rust compile cache held.");
                return Ok(0);
            }
            if trim {
                let freed = housekeep::trim_cache(&repo);
                let room = housekeep::make_room(&repo, None, housekeep::Need::Now);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "freed": freed, "room": room }))?);
                } else {
                    match freed.describe().as_str() {
                        "" => println!("Every compile the cache keeps can still be used by a wire, a build slot or the gate lane."),
                        line => println!(
                            "Compiles no build will be given (kept for wires that are gone, programs, which are no longer kept, \
                             and older versions of an output beyond the newest two): {line}."
                        ),
                    }
                    match &room {
                        Some(room) => println!("{}", room.describe()),
                        None => println!("The volume has room, so nothing else was removed: the rest keeps builds fast."),
                    }
                }
                return Ok(0);
            }
            let r = rustcache::report(&repo);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print!("{}", rustcache::describe(&r));
                if !repo.rust_cache_on() {
                    println!("It is off for this repository: `xt init --rust-cache on` turns it on.");
                }
            }
        }
        Cmd::Whoami { env } => {
            let repo = Repo::discover(&cwd)?;
            let place = here(&repo, &cwd).map(|(_, n)| n).unwrap_or_else(|_| "main".into());
            let me = ident::Author::here(Some(&repo), &place);
            let told = cli.model.is_some() || cli.session.is_some() || cli.transcript.is_some();
            if told && repo.initialised {
                // The model given, but the session taken over from whoever
                // worked in this wire before: that one's record changes.
                let was = ident::Author::with(Some(&repo), &place, &ident::Given::default());
                if cli.model.is_some() && !ident::session_known() && !was.model.starts_with(ident::NOT_GIVEN) && was.model != me.model {
                    eprintln!(
                        "crosstalk: session {} was recorded as model {} and is now {}. If that session is not yours (this \
                         wire was somebody else's before), put it back with `xt whoami --model {}`, then give your own: \
                         `xt whoami --model {} --session <your conversation's id>`.",
                        me.session, was.model, me.model, was.model, me.model
                    );
                }
                let kept = me.save_with(&repo, cli.session.is_some())?;
                if env {
                    eprintln!("crosstalk: kept for {}.", kept.join(", for "));
                } else {
                    println!("Kept for {}.", kept.join(", for "));
                }
            }
            if env {
                for line in me.env_lines() {
                    println!("{line}");
                }
                return Ok(0);
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&me)?);
            } else {
                println!("Writing as {}", me.line());
            }
            let missing = me.missing();
            if !missing.is_empty() {
                println!(
                    "Not given: {}. `xt whoami --model <model id> --session <conversation id> --transcript <path>` keeps \
                     what you give for the program that runs your commands; give what you know.",
                    missing.join(", ")
                );
            }
        }
        Cmd::Check { if_due } => {
            let repo = Repo::open(&cwd)?;
            // Checks must not keep running if this process is killed.
            let tie = procs::Tie::new();
            let run = trunkcheck::run(&repo, if_due)?;
            tie.finished();
            match run {
                Ok(run) => {
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&run)?);
                    } else {
                        print!("{}", trunkcheck::describe(&run, repo::now_unix()));
                    }
                    return Ok(if run.passed { 0 } else { 3 });
                }
                Err(why) => println!("Nothing run: {why}."),
            }
        }
        Cmd::Plug {
            queue,
            cancel,
            group,
            keep_wire,
            checks,
            retries,
            evidence,
            evidence_note,
            dry_run,
            with,
            run_checks,
        } => {
            let repo = Repo::open(&cwd)?;
            if queue {
                metrics::emit(&repo, "look", serde_json::json!({"at": "plug"}));
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&plug::queue(&repo))?);
                } else {
                    let me = here(&repo, &cwd).ok().map(|(_, n)| n);
                    print!("{}", plug::describe_queue(&repo, true));
                    if let Some(note) = admin::notice(&repo) {
                        println!("{note}");
                    } else {
                        print!("{}", plug::outlook(&plug::queue(&repo), me.as_deref()));
                    }
                }
                return Ok(0);
            }
            let (root, name) = here(&repo, &cwd)?;
            if cancel {
                let running = plug::withdraw(&repo, &name, &ident::Author::here(Some(&repo), &name).session)?;
                println!("{}", plug::describe_withdrawn(&name, running));
                return Ok(0);
            }
            if dry_run {
                let mut preview =
                    plug::preview(&repo, &root, &name, &checks, if group.is_empty() { &with } else { &group })?;
                if run_checks {
                    // Checks must not keep running if this process is killed.
                    let tie = procs::Tie::new();
                    plug::try_checks(&repo, &mut preview, &name)?;
                    tie.finished();
                }
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&preview)?);
                } else {
                    print!("{}", plug::describe_preview(&preview));
                }
                return Ok(preview.verdict().1);
            }
            let evidence = evidence.into_iter().map(|p| if p.is_absolute() { p } else { cwd.join(p) }).collect();
            let options = plug::PlugOptions {
                group,
                author: ident::Author::here(Some(&repo), &name),
                keep_wire,
                checks,
                retries,
                evidence,
                evidence_notes: evidence_note,
            };
            // Checks must not keep running if this process is killed.
            let tie = procs::Tie::new();
            let outcome = plug::plug(&repo, &root, &name, &options)?;
            tie.finished();
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!("{}", plug::describe(&outcome));
            }
            return Ok(match outcome {
                plug::Outcome::Landed { .. } | plug::Outcome::UpToDate => 0,
                plug::Outcome::Conflict { .. } => 2,
                plug::Outcome::Failed { .. } => 3,
            });
        }
        Cmd::Evidence { cmd } => {
            let repo = Repo::open(&cwd)?;
            match cmd {
                EvidenceCmd::Add { files, note, landing, name: alias } => {
                    let files: Vec<PathBuf> =
                        files.into_iter().map(|p| if p.is_absolute() { p } else { cwd.join(p) }).collect();
                    // In a wire, its own coming landing: the last landing is
                    // someone else's.
                    let wire_here = here(&repo, &cwd).ok().map(|(_, name)| name);
                    let mut kept = Vec::new();
                    match (landing.as_deref(), wire_here) {
                        (None, Some(name)) => {
                            evidence::validate(&files)?;
                            kept.extend(evidence::add_waiting(&repo, &name, &files, alias.as_deref())?);
                            if let Some(text) = &note {
                                kept.push(evidence::add_note(&repo, evidence::Target::Waiting(&name), text)?);
                            }
                            println!(
                                "Kept with wire {name}; it goes with the wire's landing when it plugs, whoever plugs it \
                                 (`xt evidence list` shows what waits):"
                            );
                        }
                        (which, _) => {
                            let record = evidence::landing(&repo, which)?;
                            evidence::validate(&files)?;
                            kept.extend(evidence::add(&repo, &record.commit, &files, alias.as_deref())?);
                            if let Some(text) = &note {
                                kept.push(evidence::add_note(&repo, evidence::Target::Landing(&record.commit), text)?);
                            }
                            println!(
                                "Kept with the landing of wire {} ({}){}:",
                                record.wire,
                                &record.commit[..record.commit.len().min(10)],
                                if which.is_none() { ", the last landing (`--landing` names another)" } else { "" }
                            );
                        }
                    }
                    for k in kept {
                        println!("  {}", k.display());
                    }
                }
                EvidenceCmd::List { landing, all } => {
                    let wire_here = here(&repo, &cwd).ok().map(|(_, name)| name);
                    let found: Vec<(String, String, Vec<PathBuf>)> = match (all, landing.is_none(), wire_here) {
                        (true, _, _) => evidence::all(&repo),
                        (false, true, Some(name)) => {
                            let files = evidence::waiting(&repo, &name);
                            vec![(name, String::new(), files)]
                        }
                        _ => {
                            let r = evidence::landing(&repo, landing.as_deref())?;
                            let files = evidence::of(&repo, &r.commit);
                            vec![(r.wire, r.commit, files)]
                        }
                    };
                    if cli.json {
                        let shown: Vec<_> = found
                            .iter()
                            .map(|(wire, commit, files)| serde_json::json!({"wire": wire, "commit": commit, "files": files}))
                            .collect();
                        println!("{}", serde_json::to_string_pretty(&shown)?);
                    } else if found.iter().all(|(_, _, f)| f.is_empty()) {
                        println!("No evidence is kept with {}.", if all { "any landing" } else { "that landing" });
                    } else {
                        for (wire, commit, files) in found {
                            match commit.is_empty() {
                                true => println!("Wire {wire}, waiting to go with its landing:"),
                                false => println!("Wire {wire} ({}):", &commit[..commit.len().min(10)]),
                            }
                            for f in files {
                                println!("  {}", f.display());
                            }
                        }
                    }
                }
            }
        }
        Cmd::Scratch { cmd } => {
            let repo = Repo::open(&cwd)?;
            let wire_named = |named: Option<String>| -> Result<String> {
                match named {
                    Some(n) => Ok(n),
                    None => Ok(here(&repo, &cwd).context("name the wire with --wire, or run this inside it")?.1),
                }
            };
            match cmd {
                ScratchCmd::Add { path, wire: named } => {
                    let name = wire_named(named)?;
                    let path = if path.is_absolute() { path } else { cwd.join(path) };
                    let rec = wire::set_scratch(&repo, &name, Some(&path), None)?;
                    println!(
                        "Wire {} keeps output in {} folder(s) outside it; removing the wire asks what to do with them.",
                        rec.name,
                        rec.scratch.len()
                    );
                }
                ScratchCmd::Remove { path, wire: named, delete, dry_run } => {
                    let path = if path.is_absolute() { path } else { cwd.join(path) };
                    print!("{}", storage::release_scratch(&repo, &path, named.as_deref(), delete, dry_run)?);
                }
                ScratchCmd::List { wire: named } => {
                    let only = match named {
                        Some(n) => Some(n),
                        None => here(&repo, &cwd).ok().map(|(_, n)| n),
                    };
                    let mut any = false;
                    for rec in repo.records().into_iter().filter(|r| only.as_ref().is_none_or(|n| *n == r.name)) {
                        for path in &rec.scratch {
                            any = true;
                            let size = match path.exists() {
                                true => {
                                    let (files, bytes) = fsclone::measure(path);
                                    format!("{files} files, {}", human(bytes))
                                }
                                false => "gone".to_string(),
                            };
                            println!("{:<30} {}  ({size})", rec.name, path.display());
                        }
                    }
                    for (name, path) in storage::retained(&repo) {
                        if only.as_ref().is_none_or(|w| *w == name) {
                            any = true;
                            println!("{name} (retained) {}  ({})", path.display(), human(fsclone::measure(&path).1));
                        }
                    }
                    if !any {
                        println!("No scratch folders are recorded.");
                    }
                }
            }
        }
        Cmd::Sync { from } => {
            let repo = Repo::open(&cwd)?;
            // In the main folder: bring it up to trunk, which landings do
            // too, saying what stops it.
            if wire::locate(&repo, &cwd).is_none() && from.is_none() && crate::repo::is_inside(&cwd, &repo.main) {
                let (followed, note) = plug::follow_now(&repo)?;
                if cli.json {
                    println!("{}", serde_json::json!({ "followed": followed, "note": note }));
                } else if followed {
                    println!("Main folder: {note}.");
                } else {
                    println!("Main folder not updated: {note}.");
                }
                return Ok(if followed { 0 } else { 1 });
            }
            let (root, _) = here(&repo, &cwd)?;
            let s = wire::sync(&repo, &root, from.as_deref())?;
            println!("{}", s.describe());
            if !s.conflicts.is_empty() {
                return Ok(2);
            }
        }
        Cmd::Own { paths, for_ref, like, deep } => {
            let repo = Repo::open(&cwd)?;
            if let Some(m) = wire::being_made_at(&repo, &cwd) {
                bail!("wire still being made. Run xt wire wait {}", m.name)
            }
            let mut total = wire::Owned::default();
            if let Some(reference) = for_ref {
                let (root, _) = wire::locate(&repo, &cwd).context("run `xt own --for` inside a wire")?;
                let got = wire::own_for(&root, &reference)?;
                total.files += got.files;
                total.folders.extend(got.folders);
            }
            if let Some(what) = like {
                let (root, _) = wire::locate(&repo, &cwd).context("run `xt own --like` inside a wire")?;
                let got = wire::own_like(&repo, &root, &what)?;
                total.files += got.files;
                total.folders.extend(got.folders);
            }
            for p in paths {
                let abs = if p.is_absolute() { p.clone() } else { cwd.join(&p) };
                let (root, rel) = wire::locate(&repo, &abs)
                    .with_context(|| format!("{} is not inside a wire", p.display()))?;
                let got = wire::own(&root, &rel, deep)?;
                total.files += got.files;
                total.folders.extend(got.folders);
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&total)?);
            } else {
                println!(
                    "{} linked folder(s) are now editable ({} files cloned)",
                    total.folders.len(),
                    total.files
                );
            }
        }
        Cmd::Build {
            queue,
            exclusive,
            short,
            estimate,
            explain,
            gpu,
            quiet_before,
            require_input,
            with,
            heavy,
            low_contention,
            max_hold,
            here: in_place,
            warm: warm_asked,
            warm_up,
            trim,
            trim_all,
            repo: named_repo,
            take,
            scratch,
            replace,
            command,
        } => {
            let repo = match &named_repo {
                Some(folder) => Repo::open(folder)
                    .with_context(|| format!("--repo {}: not a repository Crosstalk is set up in", folder.display()))?,
                None => Repo::open(&cwd).map_err(|e| {
                    anyhow::anyhow!(
                        "{e:#}. `xt build` uses a repository's build slots: run it from a wire (`--here` builds \
                         in the wire itself), or from here with `--repo <the repository's folder>`"
                    )
                })?,
            };
            if queue {
                metrics::emit(&repo, "look", serde_json::json!({"at": "build"}));
                match slots::describe(&repo).as_str() {
                    "" => println!("Build slots: all {} free, nobody waiting.", repo.build_slots()),
                    line => print!("{line}"),
                }
                if explain {
                    print!("{}", slots::explain(&repo));
                    println!("{} {}", storage::brief(&repo), storage::SCRATCH_HELP);
                }
                print!("{}", plug::describe_queue(&repo, false));
                print!("{}", slots::describe_locks(&repo));
                let me = here(&repo, &cwd).ok().map(|(_, n)| n);
                print!("{}", slots::outlook(&repo, me.as_deref()));
                return Ok(0);
            }
            admin::admit(&repo)?;
            if trim || trim_all {
                let freed = housekeep::trim_slots(&repo, trim_all);
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&freed)?);
                } else {
                    match freed.describe().as_str() {
                        "" => println!("Nothing to trim in the build slots' warm folders."),
                        line => println!("Build slots' warm folders: {line}."),
                    }
                    if trim_all && freed.profiles > 0 {
                        println!("Profiles idle for a day were removed. Their next build recompiles from scratch.");
                    }
                    if !freed.busy.is_empty() {
                        println!("Left alone, because a build is running there: {}. Run this again when it ends.", freed.busy.join(", "));
                    }
                }
                return Ok(0);
            }
            // How long the build may hold its slots: what it asked for, or a
            // lease, so that a build that hangs does not hold one for ever.
            let cap = short.as_deref().map(slots::parse_duration).transpose()?;
            let quiet = quiet_before.as_deref().map(slots::parse_duration).transpose()?;
            let hint = estimate.as_deref().map(slots::parse_duration).transpose()?.map(|v| v.as_secs());
            if quiet.is_some_and(|v| v.as_secs() > 60) {
                bail!("quiet period cannot exceed 60s")
            }
            let limit = match max_hold.as_deref().map(str::trim) {
                Some("none" | "off") => None,
                Some(text) => Some(slots::parse_duration(text)?),
                None if cap.is_some() => cap,
                None => slots::lease_for(&repo, &command.join(" ")),
            };
            if cap.is_some_and(|d| d.as_secs() > 60 || limit.is_none_or(|l| l > d)) {
                bail!("--short permits at most 60s and requires --max-hold no longer than the short limit");
            }
            // If this process is killed, the build must not outlive its slot.
            let tie = procs::Tie::new();
            if warm_up {
                let done = warm::warm_up(&repo, &command, limit)?;
                tie.finished();
                for (index, code, secs) in &done {
                    println!("slot {index}: exit {code} in {secs} s");
                }
                return Ok(done.iter().map(|(_, c, _)| *c).find(|c| *c != 0).unwrap_or(0));
            }
            let wire_here = here(&repo, &cwd).ok();
            let who = wire_here.as_ref().map(|(_, n)| n.clone()).unwrap_or_else(|| "main".into());
            // Cargo from a wire builds in the slot's warm folder, when the repository says so.
            let warm = !in_place && wire_here.is_some() && (warm_asked || warm::wanted(&repo, &command));
            if let Some(m) = wire::being_made_at(&repo, &cwd) {
                bail!("wire still being made. Run xt wire wait {}", m.name)
            }
            seed::required(
                &repo,
                wire_here.as_ref().map(|w| w.0.as_path()).unwrap_or(&repo.main),
                &cwd,
                &require_input,
            )?;
            let with = match (with.is_empty(), warm, &wire_here) {
                (true, _, _) => Vec::new(),
                (false, true, Some((root, _))) => warm::extras(&repo, root, &cwd, &with)?,
                _ => bail!("--with copies into a build slot's folder, and this command does not run in one: add --warm, or run it where the files are"),
            };
            storage::check_output(&repo, &who, &command)?;
            if scratch.is_some() && wire_here.is_none() {
                bail!("--scratch needs a wire")
            }
            let plan = artifact::plan(&cwd, &take, replace, warm)?;
            let last = if warm { warm::last_slot(&repo, &who) } else { None };
            let asked = std::time::Instant::now();
            // Caller's `CARGO_TARGET_DIR`: kept when running in the wire itself
            // and pointing inside this wire; otherwise cleared with a note so
            // the caller is never surprised.
            let caller_target = std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty());
            let keep_target_dir = match (&caller_target, warm, &wire_here) {
                (Some(val), false, Some((root, _))) => {
                    let p = PathBuf::from(val);
                    let abs = if p.is_absolute() { p } else { cwd.join(p) };
                    wire::locate(&repo, &abs).is_some_and(|(r, _)| r == *root)
                }
                _ => false,
            };
            let compile = cargo::compiles(&command);
            let _target = if !warm && compile {
                let (name, path) = cargo::target_lock(&cwd, &command, keep_target_dir);
                let turn = slots::acquire_named(&repo, &name, &who, &command.join(" "))?;
                warm::settle_cmake(&path);
                Some((turn, path))
            } else {
                None
            };
            let mut job = slots::Job::new(&who, &command.join(" "));
            job.exclusive = exclusive;
            job.hint = hint;
            let _gpu = if gpu { Some(slots::acquire_named(&repo, "gpu", &who, &job.what)?) } else { None };
            if cap.is_some() {
                job.class = slots::Class::Short;
            } else if low_contention {
                job.class = slots::Class::LowContention;
            } else if !exclusive && (heavy || compile) {
                job.class = slots::Class::Heavy;
            }
            if warm && compile {
                job.affinity = wire_here.as_ref().and_then(|(root, _)| cargo::affinity(root, &cwd, &command));
            }
            let compatible = slots::compatible(&repo, &job);
            let prefer = if exclusive { None } else { compatible.first().copied().or(last) };
            job.reused = !compatible.is_empty();
            let held = slots::acquire_build(&repo, &mut job, prefer, limit)?;
            let waited = asked.elapsed().as_secs();
            if let Some(duration) = quiet {
                for attempt in 1..=3 {
                    let before = tie.sample();
                    std::thread::sleep(duration);
                    let load = procs::contamination(&before, &tie.sample());
                    if load.as_ref().is_some_and(|c| c.share < 0.05) {
                        break;
                    }
                    eprintln!("crosstalk: quiet sample {attempt}/3 above 5% external CPU or unavailable. Verify the final contamination report.");
                }
            }
            let began = std::time::Instant::now();
            eprintln!("crosstalk: acquired {} slot(s) after {} in the queue", held.len(), slots::span(waited));
            let index = held[0].index;
            job.reused = compatible.contains(&index);
            if job.reused {
                eprintln!("crosstalk: slot {index} has a history of compatible Cargo output. Cargo will verify it.");
            }
            let at = if warm { warm::folder(&repo, index) } else { cwd.clone() };
            let cold = warm && !at.join("target").is_dir();
            let whole = command.join(" ");
            let mut budget = budget::Budget::start(&repo, index, &at, &[&whole], cold)?;
            // Kept with the run, to see afterwards how good the estimate was.
            let (said, load_then) = {
                (slots::estimate_for(&repo, &job), slots::load_now(&repo))
            };
            // For `--exclusive`: monitor external CPU every second and tag the
            // child so escaped children of this run are not counted as
            // contamination. For normal builds: note busy-machine contention if
            // the build fails.
            let run_token = exclusive.then(|| {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                format!("{}-{nanos}", std::process::id())
            });
            let mut extra_env_owned: Vec<(&str, String)> =
                run_token.iter().map(|t| (procs::BUILD_RUN_VAR, t.clone())).collect();
            if let Some(name) = scratch {
                let path = storage::scratch(&repo, &who, &name)?;
                extra_env_owned.push(("XT_SCRATCH", path.to_string_lossy().into_owned()));
            }
            if compile
                && !exclusive
                && std::env::var_os("CARGO_BUILD_JOBS").is_none()
                && !command.iter().any(|a| a.starts_with("-j") || a.starts_with("--jobs"))
            {
                let cores = std::thread::available_parallelism().map_or(1, usize::from);
                let others = slots::running(&repo)
                    .into_iter()
                    .filter(|j| j.pid != job.pid && j.class == slots::Class::Heavy)
                    .count();
                if others > 0 {
                    let jobs = (cores / (others + 1)).max(1);
                    extra_env_owned.push(("CARGO_BUILD_JOBS", jobs.to_string()));
                    eprintln!("crosstalk: using {jobs} Cargo workers beside {others} other compiles");
                }
            }
            let extra_env: Vec<(&str, &str)> = extra_env_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let monitor = exclusive.then(|| tie.monitor(run_token.clone()));
            let before_normal = (!exclusive).then(|| {
                let me = std::process::id();
                let mut others: Vec<u32> =
                    slots::running(&repo).into_iter().filter(|j| j.pid != me).map(|j| j.pid).collect();
                others.sort_unstable();
                others.dedup();
                (others.len(), tie.sample())
            });
            if let Some(val) = &caller_target {
                if !keep_target_dir {
                    eprintln!(
                        "crosstalk: cleared CARGO_TARGET_DIR={} for this build ({}); other environment variables pass through.",
                        Path::new(val).display(),
                        match warm {
                            true => "warm slot uses its own target; use `--here` with a path inside this wire or set it inside the command if a script needs it",
                            false => "points outside this wire; set it to a path inside this wire or inside the command if a script needs it",
                        }
                    );
                }
            }
            // The limit is on holding the slots, so it starts once they are held.
            // Where the command ran, which is where `--take` reads from.
            let source_root = wire_here.as_ref().map(|w| w.0.as_path()).unwrap_or(&repo.main);
            let automatic = plan.is_empty()
                && !warm
                && compile
                && command.iter().take_while(|s| *s != "--").any(|s| s == "build" || s == "b");
            let mut capture = ((!plan.is_empty() || automatic) && cwd.starts_with(source_root))
                .then(|| provenance::Capture::begin(source_root, &command, warm));
            let mut local_outputs = warm::Outputs::new();
            let mut ran_in = cwd.clone();
            let mut outputs = None;
            let mut came_back = String::new();
            // Where a warm build left its output, for the last line.
            let mut clone_target = None;
            let mut output_in: Option<(usize, PathBuf)> = None;
            slots::watch_errors();
            let code = match (warm, &wire_here) {
                (true, Some((root, name))) => {
                    let index = held.iter().map(|s| s.index).min().unwrap_or(0);
                    eprintln!(
                        "crosstalk: building in slot {index}'s warm folder ({}) with this wire's files: those Git \
                         tracks, its uncommitted changes, and the seed list. Other files Git ignores (wire-local \
                         generated output, unseeded node_modules) are not carried. Use --take for output to keep. A single-target \
                         build releases its target when done: `--take <path>` copies a built file into this wire; `--here` builds in the wire.",
                        warm::folder(&repo, index).display()
                    );
                    match warm::run(
                        &repo,
                        root,
                        name,
                        index,
                        &command,
                        limit,
                        &extra_env,
                        !take.is_empty(),
                        &require_input,
                        &with,
                        &mut clone_target,
                    ) {
                        Ok((code, done)) => {
                            eprint!("{}", warm::describe(&done));
                            came_back = warm::summary(&done);
                            output_in = Some((index, done.folder.clone()));
                            ran_in = done.ran_in;
                            if let Some(c) = &mut capture {
                                c.warm(&done.snapshot);
                            }
                            outputs = Some(done.outputs);
                            code
                        }
                        // Nothing has run yet: the build is not lost to the slot.
                        Err(e) if e.is::<warm::SlotFault>() => {
                            job.affinity = None;
                            job.reused = false;
                            eprintln!("crosstalk: {e}");
                            came_back = format!(" (in this wire: slot {index} was at fault)");
                            slots::run_with(
                                &repo,
                                &command,
                                slots::RunOptions { limit, cwd: None, keep_target_dir, extra_env: &extra_env },
                            )?
                        }
                        Err(e) => return Err(e),
                    }
                }
                _ => {
                    // Only Cargo goes to a slot's warm folder; say so where a
                    // build from this wire otherwise might.
                    if !warm && !in_place && wire_here.is_some() && repo.warm_builds_on() {
                        eprintln!(
                            "crosstalk: running in this wire ({}): only a command that starts with `cargo` builds in a \
                             slot's warm folder. Pass `--warm` for a script that runs Cargo.",
                            cwd.display()
                        );
                    }
                    let opts = slots::RunOptions { limit, cwd: None, keep_target_dir, extra_env: &extra_env };
                    if (automatic || !plan.is_empty()) && compile {
                        local_outputs.build(&repo, &command, opts)?
                    } else {
                        slots::run_with(&repo, &command, opts)?
                    }
                }
            };
            // Taken while the slot is still held, so no other build has
            // written there since; never from a build that failed.
            let mut code = code;
            if cfg!(windows) && code != 0 {
                if let Some((_, path)) = &_target {
                    cargo::running_targets(path);
                }
            }
            if automatic && code == 0 {
                if let Some(c) = &capture {
                    if let Err(e) = c.programs(&repo, &who, &command, &local_outputs) {
                        eprintln!("crosstalk: could not record Cargo receipts: {e:#}");
                    }
                }
            }
            let mut take_failed = false;
            if !take.is_empty() {
                let _publishing = slots::acquire_quiet(&repo, &format!("publish-{}", repo::dir_name(&who)))?;
                match code {
                    0 => match artifact::publish(&repo, &ran_in, &plan, outputs.as_ref()) {
                        Ok(done) => {
                            if let Some(c) = capture {
                                if let Err(e) = c.record(
                                    &repo,
                                    &who,
                                    &command,
                                    &plan,
                                    &ran_in,
                                    Some(outputs.as_ref().unwrap_or(&local_outputs)),
                                ) {
                                    eprintln!("crosstalk: outputs installed but artifact receipts incomplete: {e:#}");
                                }
                            }
                            for item in done {
                                eprintln!("crosstalk: took {item}");
                            }
                        }
                        Err(e) => {
                            eprintln!("crosstalk: could not take outputs: {e:#}");
                            code = 1;
                            take_failed = true;
                        }
                    },
                    _ => eprintln!("crosstalk: nothing taken, because the command failed: what is there is from an earlier build"),
                }
            }
            let took = began.elapsed().as_secs();
            if let Some(b) = &mut budget {
                b.finished(&whole, code == 0);
            }
            drop(budget);
            if let Some(monitor) = monitor {
                let measured = monitor.finish(&tie.sample());
                metrics::emit(
                    &repo,
                    "exclusive",
                    serde_json::json!({"contaminated":measured.as_ref().map(|c|c.share>=0.05),"external_cpu":measured.as_ref().map(|c|c.share)}),
                );
                match measured {
                    Some(c) => {
                        eprintln!("crosstalk: {}", c.describe());
                        if !c.clean() && c.names_xt() {
                            eprintln!(
                                "crosstalk: part of that is Crosstalk itself, most likely an `xt --interactive` window. From 0.31.0 on \
                                 it pauses during timings: ask the owner to close and reopen one that is older."
                            );
                        }
                    },
                    None => eprintln!("crosstalk: the load from other processes could not be measured"),
                }
            } else if code != 0 && !slots::disk_full() {
                if let Some((others_start, before)) = before_normal {
                    let me = std::process::id();
                    let mut others_end: Vec<u32> =
                        slots::running(&repo).into_iter().filter(|j| j.pid != me).map(|j| j.pid).collect();
                    others_end.sort_unstable();
                    others_end.dedup();
                    let others = others_start.max(others_end.len());
                    let cpu = procs::contamination(&before, &tie.sample());
                    let high_cpu = cpu.as_ref().is_some_and(|c| c.share >= 0.25);
                    if others > 0 || high_cpu {
                        let mut parts = Vec::new();
                        if others > 0 {
                            parts.push(format!("{others} other build(s) were running"));
                        }
                        if let Some(c) = cpu.filter(|c| c.share >= 0.10) {
                            parts.push(format!("other processes used {:.0}% of total CPU", c.share * 100.0));
                        }
                        eprintln!(
                            "crosstalk: note: the machine was busy during this failed build ({}); timeout failures may \
                             pass on a rerun or with `--exclusive`.",
                            parts.join("; ")
                        );
                    }
                }
            }
            {
                (job.cpu_ms, job.peak_bytes, job.io_bytes) = tie.resources();
                let outcome = slots::Outcome {
                    seconds: took,
                    code,
                    load: Some(load_then),
                    said,
                    waited: Some(waited),
                    slot: held.iter().map(|s| s.index).min(),
                };
                slots::remember_with(&repo, &job, outcome);
            }
            // Trim only what this build left behind while still holding its
            // slot, then release the slot immediately before any periodic or
            // low-disk housekeeping so waiting agents do not stall behind it.
            let published = !take.is_empty() && code == 0;
            if published {
                eprintln!("crosstalk: --take succeeded. Requested outputs are ready. Finishing build cleanup.");
            }
            let index = held.iter().map(|s| s.index).min();
            drop(clone_target);
            let mut freed = housekeep::after_slot(&repo, index);
            if let (true, Some(slot)) = (warm, index) {
                storage::bound_slot(&repo, slot);
            }
            if !warm {
                if let Some((root, _)) = &wire_here {
                    let mine = housekeep::trim_target(&root.join("target"), None);
                    freed.sessions += mine.sessions;
                    freed.programs += mine.programs;
                    freed.bytes += mine.bytes;
                }
            }
            drop(held);
            let (global_freed, room) = if let Ok(Some(_guard)) = slots::maintenance(&repo) {
                housekeep::after_build_global(&repo, index, published)
            } else {
                Default::default()
            };
            freed.add(global_freed);
            if let Some(room) = &room {
                eprintln!("crosstalk: {}", room.describe());
            }
            if !freed.is_empty() && std::env::var_os("XT_TRACE").is_some() {
                eprintln!("crosstalk: build data: {}", freed.describe());
            }
            tie.finished();
            // The last line, so that output cut short still says how it ended.
            match take_failed {
                true => eprintln!(
                    "crosstalk: xt build: the command passed, but a --take FAILED (exit 1) after {}",
                    slots::span(took)
                ),
                false => {
                    // Said again at the end, where a log cut short or read
                    // from its tail still shows it.
                    let output = match (&output_in, take.is_empty()) {
                        (Some((index, folder)), true) => format!(
                            "; ran in slot {index}'s folder ({}), not in this wire: `--take <path>` copies a built file \
                             here, `--here` runs in this wire",
                            folder.display()
                        ),
                        _ => String::new(),
                    };
                    let disk = if code != 0 && slots::disk_full() {
                        let free = fsclone::volume_info(&ran_in)
                            .ok()
                            .map(|v| format!(" ({} free on {})", human(v.free), v.root.display()))
                            .unwrap_or_default();
                        format!("; command reported disk full{free}. Inspect `xt du` and trim finished wires with `xt wire trim`.")
                    } else {
                        String::new()
                    };
                    eprintln!("{}{came_back}{output}{disk}", slots::verdict(code, took, limit.is_some()))
                }
            }
            return Ok(code);
        }
        Cmd::Lock { name, command } => {
            let repo = Repo::open(&cwd)?;
            // If this process is killed, the command must not carry on
            // without the lock.
            let tie = procs::Tie::new();
            let who = here(&repo, &cwd).map(|(_, n)| n).unwrap_or_else(|_| "main".into());
            let _lock = slots::acquire_named(&repo, &name, &who, &command.join(" "))?;
            let code = slots::run(&repo, &command, None)?;
            tie.finished();
            return Ok(code);
        }
        Cmd::Web { open } => {
            let repo = Repo::open(&cwd)?;
            let page = web::write(&repo)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "page": page }))?);
            } else {
                println!("{}", page.display());
            }
            if open {
                web::open(&page)?;
            }
        }
        Cmd::Job { id, wait, run, launch } => {
            let repo = Repo::open(&cwd)?;
            let Some(id) = id else {
                let (text, data) = jobs::list(&repo);
                match cli.json {
                    true => println!("{}", serde_json::to_string_pretty(&data["jobs"])?),
                    false => println!("{text}"),
                }
                return Ok(0);
            };
            if run {
                return jobs::run(&repo, &id);
            }
            if launch {
                return jobs::launch(&repo, &id);
            }
            let wait = wait.as_deref().map(slots::parse_duration).transpose()?.unwrap_or_default();
            let (job, state) = jobs::poll(&repo, &id, wait)?;
            let (text, mut data) = jobs::describe(&repo, &job, state);
            let result = match state {
                jobs::State::Finished => Some(jobs::result(&repo, &job)?),
                _ => None,
            };
            if cli.json {
                data["result"] = serde_json::json!(result);
                println!("{}", serde_json::to_string_pretty(&data)?);
            } else {
                println!("{text}");
                if let Some(said) = result.as_ref().and_then(|r| r["content"][0]["text"].as_str()) {
                    println!("{said}");
                }
            }
            let failed = state == jobs::State::Lost || result.is_some_and(|r| r["isError"] == true);
            return Ok(i32::from(failed));
        }
        Cmd::Note { cmd } => {
            let repo = Repo::open(&cwd)?;
            match cmd {
                NoteCmd::Add { topic, text } => {
                    notes::add(&repo, &topic, &text, &author_here(&repo))?;
                    println!("Saved to note `{topic}`.");
                }
                NoteCmd::List => {
                    for n in notes::list(&repo)? {
                        println!("{:<28} {:>3} entries   {}", n.topic, n.entries, n.last_line);
                    }
                }
                NoteCmd::Show { topic } => println!("{}", notes::show(&repo, &topic)?),
                NoteCmd::Search { query } => {
                    for (topic, line) in notes::search(&repo, &query)? {
                        println!("{topic}: {line}");
                    }
                }
            }
        }
        Cmd::Checkpoint { restore, all } => {
            let repo = Repo::open(&cwd)?;
            if all {
                for rec in repo.records() {
                    if rec.path.is_dir() {
                        match checkpoint::save(&repo, &rec.path, &rec.name)? {
                            Some(c) => println!("{}: saved as {}", rec.name, &c[..10]),
                            None => println!("{}: nothing uncommitted", rec.name),
                        }
                    }
                }
                return Ok(0);
            }
            let (root, name) = here(&repo, &cwd)?;
            if restore {
                let c = checkpoint::restore(&repo, &root, &name)?;
                println!("Restored the files of checkpoint {}", &c[..10]);
            } else {
                match checkpoint::save(&repo, &root, &name)? {
                    Some(c) => println!("Saved as {} on {}", &c[..10], checkpoint::ref_for(&name)),
                    None => println!("Nothing uncommitted to save."),
                }
            }
        }
        Cmd::Golden { cmd: GoldenCmd::Save { from } } => {
            let repo = Repo::open(&cwd)?;
            let _guard = slots::maintenance(&repo)?.context("exclusive timing active or waiting")?;
            let saved = cargo::save(&repo, &from.unwrap_or(cwd), None, None)?;
            // Only the newest of each kind is used: older ones only cost room.
            for old in gc::old_goldens(&repo) {
                cargo::remove_saved(&repo, &old);
            }
            if saved.skipped {
                bail!("new wires have been copying the saved build output for ten minutes; nothing was saved");
            }
            println!(
                "Saved build output {}: {} files, {} ({} sharing blocks), {} unchanged since the last save, in {} ms",
                saved.key,
                saved.stats.files,
                human(saved.stats.bytes),
                human(saved.stats.shared_bytes),
                saved.unchanged,
                saved.ms
            );
            println!("New wires start from it. The gate lane keeps the output its own checks built.");
        }
        Cmd::Agents { cmd } => match cmd {
            AgentsCmd::Install { shared, mcp, antigravity, instructions, refresh } => {
                let repo = Repo::open(&cwd)?;
                let files = if refresh {
                    setup::refresh_installed(&repo)?
                } else {
                    setup::install_agents(&repo, shared, mcp, antigravity, instructions)?
                };
                for file in &files {
                    println!("wrote {file}");
                }
                if refresh {
                    println!("Refreshed existing agent integrations across the repository and existing wires.");
                } else {
                    println!("Agents are connected. Start Claude Code with `claude -w` to work in a wire.");
                }
            }
            AgentsCmd::Print => println!("{}", hook::settings_snippet()?),
            AgentsCmd::Instructions => print!("{}", hook::agents_md_for(Repo::open(&cwd).ok().as_ref())),
            AgentsCmd::Guide { topic } => print!("{}", guide::text(topic.as_deref())),
        },
        Cmd::Adopt { path } => {
            let repo = Repo::open(&cwd)?;
            let rec = wire::adopt(&repo, &path.unwrap_or(cwd))?;
            println!("Registered {} ({})", rec.name, rec.path.display());
            if let Some(tool) = wire::tool_owning(&repo, &rec.path) {
                println!(
                    "Warning: this folder is in {tool}'s own worktree folder, and {tool} may delete it, as Claude Code does when \
                     its session is archived. Commit and plug its work before then, or move it onto the wires' volume as a \
                     wire of its own with `xt wire migrate {}`.",
                    rec.name
                );
            }
            let sharing = fsclone::Cloner::for_paths(&repo.cfg.xt_dir, &rec.path).share;
            if !sharing && repo.tier() == Tier::Shared {
                println!(
                    "It is a full copy on a volume without block sharing. `xt wire migrate {}` moves it onto the wires' volume, \
                     where it shares space with the others.",
                    rec.name
                );
            }
        }
        Cmd::Du { wire } => du(&Repo::open(&cwd)?, wire.as_deref(), cli.json)?,
        Cmd::Mcp { repo, all_tools } => mcp::serve(repo.as_deref(), all_tools)?,
        Cmd::Hook { cmd } => match cmd {
            HookCmd::WorktreeCreate => hook::worktree_create()?,
            HookCmd::WorktreeRemove => hook::worktree_remove()?,
            HookCmd::SessionStart => hook::session_start()?,
            HookCmd::SessionEnd => hook::session_end()?,
            HookCmd::SubagentStart => hook::subagent_start()?,
            HookCmd::PreToolUse => hook::pre_tool_use()?,
            HookCmd::PostToolUse => hook::post_tool_use()?,
        },
        Cmd::Measure { paths } => {
            use rayon::prelude::*;
            let rows: Vec<(PathBuf, u64, u64)> = paths
                .into_par_iter()
                .map(|p| {
                    let (files, bytes) = fsclone::measure(&p);
                    (p, files, bytes)
                })
                .collect();
            for (p, files, bytes) in rows {
                println!("{bytes}\t{files}\t{}", p.display());
            }
        }
        Cmd::CloneTree { src, dst } => {
            let started = std::time::Instant::now();
            let cloner = fsclone::Cloner::for_paths(&src, &dst);
            let s = fsclone::clone_tree(&src, &dst, &cloner, &|_, _| true)?;
            println!(
                "{} files, {} shared, {} in {} ms (share={}, min_share={})",
                s.files,
                s.shared_files,
                human(s.bytes),
                started.elapsed().as_millis(),
                cloner.share,
                cloner.min_share
            );
        }
    }
    Ok(0)
}

fn tier_line(repo: &Repo) -> &'static str {
    match repo.tier() {
        Tier::Shared => "Storage: SHARED. Wires share blocks with their base.",
        Tier::Plain => "Storage: PLAIN. Every wire is a full copy; `xt doctor` explains why.",
    }
}

/// `xt init --show`: the lists `xt init` replaces as a whole, the checks
/// numbered for `--remove-check`, and all of them as one command to edit.
fn show_setup(repo: &Repo) -> String {
    let quote = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    let mut out = String::new();
    let mut command = vec!["xt init".to_string()];
    let target = if repo.single_target() { "on" } else { "off" };
    out.push_str(&format!("Storage policy --single-target {target}\n"));
    if repo.cfg.single_target.is_some() {
        command.push(format!("--single-target {target}"));
    }
    if let Some(project) = &repo.cfg.playtest_project {
        out.push_str(&format!("Storage policy --playtest-project {}\n", project.display()));
        command.push(format!("--playtest-project {}", quote(&project.to_string_lossy())));
    }
    for (flag, gb) in [
        ("storage-limit-gb", repo.cfg.storage_limit_gb),
        ("slot-limit-gb", repo.cfg.slot_limit_gb),
    ] {
        if gb > 0 {
            out.push_str(&format!("Storage policy --{flag} {gb}\n"));
            command.push(format!("--{flag} {gb}"));
        }
    }
    match repo.cfg.checks.is_empty() {
        true => out.push_str("Checks: none.\n"),
        false => {
            out.push_str(&format!(
                "Checks, in the order given (plugs run them {}):\n",
                match repo.cfg.checks_in_given_order {
                    true => "in this order: --check-order given",
                    false => "shortest first by their usual time: --check-order fastest",
                }
            ));
            for (i, c) in repo.cfg.checks.iter().enumerate() {
                out.push_str(&format!("  {}. {}\n", i + 1, c.describe()));
                command.push(match c.paths.is_empty() {
                    true => format!("--check {}", quote(&c.run)),
                    false => format!("--check-when {} {}", quote(&c.paths.join(",")), quote(&c.run)),
                });
            }
        }
    }
    for check in &repo.cfg.reuse_tree_checks {
        out.push_str(&format!("Reusable tree-only check: {check}\n"));
        command.push(format!("--reuse-tree-check {}", quote(check)));
    }
    for (group, patterns) in &repo.cfg.seed_groups {
        out.push_str(&format!("Seed group {group}: {}\n", patterns.join(", ")));
        for pat in patterns {
            command.push(format!("--seed-group {}", quote(&format!("{group}={pat}"))));
        }
    }
    let lists: [(&str, &str, &[String]); 4] = [
        ("Owned paths", "--own", &repo.cfg.owned),
        ("Seeded paths", "--seed", &repo.cfg.seed),
        ("Kept paths", "--keep", &repo.cfg.keep),
        ("Trunk checks", "--trunk-check", &[]),
    ];
    for (title, option, list) in lists {
        let list: Vec<String> = match option {
            "--trunk-check" => repo.cfg.trunk_checks.iter().map(|c| c.run.clone()).collect(),
            _ => list.to_vec(),
        };
        if list.is_empty() {
            continue;
        }
        out.push_str(&format!("{title}: {}\n", list.join(", ")));
        command.extend(list.iter().map(|item| format!("{option} {}", quote(item))));
    }
    if repo.cfg.guard_main {
        out.push_str("Main guard   on (edits to the main folder are refused even outside a wire)\n");
        command.push("--guard-main on".to_string());
    }
    if command.len() > 1 {
        out.push_str(&format!(
            "\nAs one command (Git Bash quoting; each option replaces its whole list):\n  {}\n",
            command.join(" \\\n    ")
        ));
    }
    out.push_str(
        "\nTo change one item and keep the rest: `xt init --add-check <command>`, `--add-check-when <paths> <command>`, \
         `--remove-check <number>`, `--add-own <path>`, `--remove-own <path>`, `--add-seed <path>`, `--remove-seed <path>`.\n",
    );
    out
}

#[allow(clippy::too_many_arguments)]
fn init(
    cwd: &Path,
    wires_root: Option<PathBuf>,
    xt_dir: Option<PathBuf>,
    link: Vec<String>,
    link_all: bool,
    link_auto: bool,
    hardlink: bool,
    real: Vec<String>,
    check: Vec<checks::Check>,
    own: Vec<String>,
    keep: Vec<String>,
    build_slots: Option<usize>,
    trunk_branch: String,
    default_cache: bool,
    first: bool,
) -> Result<()> {
    let mut repo = Repo::discover(cwd)?;
    repo.cfg.trunk_branch = trunk_branch;
    if first {
        repo.cfg.initial_trunk = git::ref_commit(&repo.main, &format!("refs/heads/{}", repo.cfg.trunk_branch));
    }
    if let Some(w) = wires_root {
        repo.cfg.wires_root = if w.is_absolute() { w } else { cwd.join(w) };
    }
    if let Some(x) = xt_dir {
        repo.cfg.xt_dir = if x.is_absolute() { x } else { cwd.join(x) };
    }
    // A repository first set up on a volume keeps its caches there too.
    if default_cache && repo.cfg.cache_dir.is_none() && repo.cfg.volume_file.is_some() {
        repo.cfg.cache_dir = Some(cache::default_dir(&repo.cfg.xt_dir));
    }
    if [link_all, link_auto, !link.is_empty()].iter().filter(|b| **b).count() > 1 {
        bail!("choose one of --link, --link-all and --link-auto");
    }
    if link_all {
        repo.cfg.linked = vec!["*".to_string()];
    } else if link_auto {
        let choices = setup::choose_links(&repo)?;
        println!("{:<22} {:>7}  {:>8}  decision", "folder", "files", "touched");
        for c in &choices {
            println!(
                "{:<22} {:>7}  {:>7.1}%  {}",
                c.folder,
                c.files,
                c.touched,
                match c.kind {
                    setup::Kind::FolderLink => "folder link",
                    setup::Kind::HardLinks => "hard links",
                    setup::Kind::Real => "real",
                }
            );
        }
        let pick = |k: setup::Kind| -> Vec<String> {
            choices.iter().filter(|c| c.kind == k).map(|c| c.folder.clone()).collect()
        };
        repo.cfg.linked = pick(setup::Kind::FolderLink);
        repo.cfg.real = pick(setup::Kind::Real);
        repo.cfg.hard = true;
    } else if !link.is_empty() {
        repo.cfg.linked = link;
    }
    if hardlink {
        repo.cfg.hard = true;
    }
    if !real.is_empty() {
        repo.cfg.real = real;
    }
    if !check.is_empty() {
        repo.cfg.checks = check;
    }
    let tidy = |paths: &[String]| -> Vec<String> {
        paths.iter().map(|p| p.trim().replace('\\', "/").trim_matches('/').to_string()).collect()
    };
    if own.iter().any(|p| p == "none") {
        repo.cfg.owned = Vec::new();
    } else if !own.is_empty() {
        repo.cfg.owned = tidy(&own);
    }
    if keep.iter().any(|p| p == "none") {
        repo.cfg.keep = Vec::new();
    } else if !keep.is_empty() {
        repo.cfg.keep = tidy(&keep);
    }
    if let Some(n) = build_slots {
        repo.cfg.build_slots = n;
    }
    std::fs::create_dir_all(&repo.cfg.xt_dir)
        .with_context(|| format!("creating {}", repo.cfg.xt_dir.display()))?;
    repo.save_config()?;
    repo.initialised = true;

    // Keep wires out of `git status` in the main folder, without touching tracked files.
    if let Ok(rel) = repo.cfg.wires_root.strip_prefix(&repo.main) {
        let rel = rel.to_string_lossy().replace('\\', "/");
        let probe = format!("{rel}/x");
        if !git::git_ok(&repo.main, ["check-ignore", "-q", "--", &probe]) {
            let exclude = repo.common.join("info").join("exclude");
            std::fs::create_dir_all(exclude.parent().unwrap())?;
            let mut text = std::fs::read_to_string(&exclude).unwrap_or_default();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("/{rel}/\n"));
            crate::repo::atomic_write(&exclude, text)?;
            println!("Added /{rel}/ to .git/info/exclude");
        }
    }
    println!("Crosstalk is set up in {}", repo.main.display());
    println!("  wires        {}", repo.cfg.wires_root.display());
    println!("  crosstalk    {}", repo.cfg.xt_dir.display());
    if let Some(p) = &repo.cfg.playtest_project {
        println!("  playtests    {} (keep run results, trim idle duplicates)", p.display());
    }
    match &repo.cfg.cache_dir {
        Some(d) => println!("  caches       {} (package caches and temporary files)", d.display()),
        None => println!("  caches       where the machine keeps them"),
    }
    if !repo.cfg.linked.is_empty() {
        println!("  folder links {}", repo.cfg.linked.join(", "));
    }
    if repo.cfg.hard {
        println!("  hard links   everything else, except: {}", if repo.cfg.real.is_empty() { "nothing".into() } else { repo.cfg.real.join(", ") });
    }
    if !repo.cfg.owned.is_empty() {
        println!("  owned        {} (real in every new wire and in the gate lane)", repo.cfg.owned.join(", "));
    }
    if !repo.cfg.keep.is_empty() {
        println!("  kept         {} (moved out of a wire before it is removed)", repo.cfg.keep.join(", "));
    }
    if repo.cfg.checks.is_empty() {
        println!("  checks       none: a plug lands when it merges cleanly, and proves nothing more.");
        println!("               Add some with --check \"<command>\".");
    } else {
        let all: Vec<String> = repo.cfg.checks.iter().map(checks::Check::describe).collect();
        println!("  checks       {}", all.join(" ; "));
    }
    if !repo.cfg.trunk_checks.is_empty() {
        let all: Vec<String> = repo.cfg.trunk_checks.iter().map(checks::Check::describe).collect();
        let when = match repo.cfg.trunk_check_every {
            0 => "when `xt check` is run".to_string(),
            n => format!("after every {n} landing(s), and when `xt check` is run"),
        };
        println!("  trunk checks {} ({when})", all.join(" ; "));
    }
    match repo.cfg.drop_after_plug {
        true => println!("  after a plug the wire is removed, or as soon as nothing uses it (`--drop-after-plug off` keeps it)"),
        false => println!("  after a plug the wire is kept (`--drop-after-plug on` removes it)"),
    }
    if repo.rust_cache_on() {
        println!("  rust cache   on: wires share what they compile, through {}", rustcache::folder(&repo).display());
    }
    if repo.warm_builds_on() && repo.single_target() {
        println!("  single target  on (private build clones released after --take)");
    } else if repo.warm_builds_on() {
        println!("  warm builds  on: `xt build -- cargo ...` from a wire builds in its slot's own folder, which stays warm");
    }
    match (repo.cfg.sccache && !repo.rust_cache_on(), repo.cfg.cargo_incremental) {
        (true, _) => println!(
            "  builds       through sccache when it is installed{}, without incremental state",
            if slots::on_path("sccache").is_some() { "" } else { " (it is not on PATH now)" }
        ),
        (false, Some(false)) => println!("  builds       without incremental state (CARGO_INCREMENTAL=0)"),
        (false, Some(true)) => println!("  builds       with incremental state (CARGO_INCREMENTAL=1)"),
        (false, None) => {}
    }
    for note in setup::written_in_links(&repo) {
        println!("  note         {note}");
    }
    println!("  build slots  {}", repo.build_slots());
    match repo.cfg.trunk_branch.as_str() {
        "" => println!("  trunk branch not recorded: the main folder is not on a branch. Set it with --trunk-branch"),
        b => println!("  trunk branch {b}: plugs land on it, whatever the main folder has checked out"),
    }
    println!("{}", tier_line(&repo));
    Ok(())
}

fn status(repo: &Repo, cwd: &Path, json: bool, all: bool, quick: bool, verbose: bool) -> Result<()> {
    // The short view, unless the whole of it is asked for.
    if !(json || all || verbose) {
        print!("{}", status::short(repo, cwd, quick)?);
        return Ok(());
    }
    let mut report = status::gather(repo, cwd, quick)?;
    if (verbose || json) && report.seed.is_some() {
        report.seed = Some(seed::describe_state(repo, seed::state(repo).as_ref()));
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", status::render(&report, all));
        print!("{}", slots::describe(repo));
        print!("{}", plug::describe_queue(repo, false));
        print!("{}", slots::describe_locks(repo));
    }
    Ok(())
}

fn du(repo: &Repo, only: Option<&str>, json: bool) -> Result<()> {
    let _guard =
        slots::maintenance(repo)?.context("exclusive timing active or waiting. Retry disk measurement later")?;
    let mut rows = wire::usage(repo, only)?;
    rows.sort_by(|a, b| b.owned.cmp(&a.owned).then(b.bytes.cmp(&a.bytes)));
    // Crosstalk's own folders, when every wire is measured.
    let xt = &repo.cfg.xt_dir;
    let mut own: Vec<(&str, std::path::PathBuf)> = match only {
        Some(_) => Vec::new(),
        None => vec![
            ("saved build output", xt.join("gold")),
            ("Rust compile cache", rustcache::folder(repo)),
            ("warm build folders", xt.join("slots")),
            ("bases", xt.join("base")),
            ("kept files", xt.join("kept")),
            ("seed copy", xt.join("seed")),
            ("trunk-check folder", xt.join("check")),
            ("gate lane", xt.join("gate")),
        ],
    };
    // Keep TEMP separate even when thousands of project mirrors sit beside
    // package downloads. Never descend into a junction to an external cache.
    let mut temporary = Vec::new();
    if let (None, Some(dir)) = (only, &repo.cfg.cache_dir) {
        if temporary::plain(dir) {
            let tmp = dir.join("tmp");
            if temporary::plain(&tmp) && tmp.is_dir() {
                for entry in std::fs::read_dir(&tmp)?.flatten() {
                    let path = entry.path();
                    if entry.file_type().is_ok_and(|t| t.is_dir()) && temporary::plain(&path) {
                        temporary.push((format!("TEMP {}", path.display()), path));
                    }
                }
            }
            own.push(("tool caches (excluding TEMP folders)", dir.clone()));
        }
    }
    own.extend(temporary.iter().map(|(label, path)| (label.as_str(), path.clone())));
    // Folders outside the wires that hold their output (`xt scratch add`).
    let mut scratch: Vec<std::path::PathBuf> = match only {
        Some(_) => Vec::new(),
        None => repo.records().into_iter().flat_map(|r| r.scratch).filter(|p| p.exists()).collect(),
    };
    // Two wires may name one folder.
    let mut seen = std::collections::HashSet::new();
    scratch.retain(|p| seen.insert(procs::fold(p)));
    use rayon::prelude::*;
    let others: Vec<(&str, fsclone::Footprint)> = own
        .clone()
        .into_par_iter()
        .filter(|(_, p)| p.exists())
        .map(|(what, p)| {
            let f = if what == "tool caches (excluding TEMP folders)" {
                fsclone::without_temp_dirs(&p)
            } else {
                fsclone::footprint(&p)
            };
            (what, f)
        })
        .collect();
    let scratch_print: Vec<fsclone::Footprint> = scratch.par_iter().map(|p| fsclone::footprint(p)).collect();
    let mut stored_folders: Vec<_> = others
        .iter()
        .filter(|(what, _)| !what.starts_with("TEMP "))
        .map(|(what, f)| (what.to_string(), f.owned))
        .collect();
    if !temporary.is_empty() {
        stored_folders.push((
            "temporary folders".to_string(),
            others
                .iter()
                .filter(|(what, _)| what.starts_with("TEMP "))
                .map(|(_, f)| f.owned)
                .sum(),
        ));
    }
    status::save_measured(
        repo,
        &rows.iter().filter(|r| r.kind != "unregistered").map(|r| (r.name.clone(), r.owned)).collect::<Vec<_>>(),
        &stored_folders,
        &scratch.iter().zip(&scratch_print).map(|(p, f)| (p.clone(), f.logical)).collect::<Vec<_>>(),
    );
    let space = volume::space(repo);
    // Never walk another project's files just because this checkout lives
    // on a secondary drive. Only a configured dedicated volume opts in.
    let account = match (only, &space) {
        (None, Some(s)) if s.dedicated() => {
            Some(account_volume(s, &rows, &own, &others, &scratch, &scratch_print))
        }
        _ => None,
    };
    if json {
        let folders: Vec<serde_json::Value> = others
            .iter()
            .map(|(what, f)| serde_json::json!({ "what": what, "files": f.files, "bytes": f.logical, "owned": f.owned }))
            .collect();
        let scratch_json: Vec<serde_json::Value> = scratch
            .iter()
            .zip(&scratch_print)
            .map(|(p, f)| serde_json::json!({ "path": p, "files": f.files, "bytes": f.logical, "owned": f.owned }))
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "wires": rows,
                "crosstalk": folders,
                "scratch": scratch_json,
                "volume": space,
                "accounting": account,
                "storage_limit_gb":repo.cfg.storage_limit_gb,
                "slot_limit_gb":repo.cfg.slot_limit_gb,
                "audit":if only.is_none(){storage::audit(repo)}else{Vec::new()},
            }))?
        );
        return Ok(());
    }
    let measured = rows.iter().any(|r| r.measured) || others.iter().any(|(_, f)| f.measured);
    println!("{:>10}  {:>10}  {:>8}", "owns", "file sizes", "files");
    for r in &rows {
        println!("{:>10}  {:>10}  {:>8}  {:<13} {}", human(r.owned), human(r.bytes), r.files, r.kind, r.name);
    }
    let (owned, logical): (u64, u64) = rows.iter().fold((0, 0), |(o, l), r| (o + r.owned, l + r.bytes));
    println!("{:>10}  {:>10}            in {} wire(s); linked folders not counted", human(owned), human(logical), rows.len());
    for (what, f) in &others {
        if !what.starts_with("TEMP ") {
            println!(
                "{:>10}  {:>10}  {:>8}  {what}",
                human(f.owned),
                human(f.logical),
                f.files
            );
        }
    }
    let mut temp: Vec<_> = others.iter().filter(|(what, _)| what.starts_with("TEMP ")).collect();
    if !temp.is_empty() {
        temp.sort_by_key(|(_, f)| std::cmp::Reverse(f.owned));
        println!(
            "{:>10}  {:>10}  {:>8}  temporary folders (largest below, review legacy paths manually)",
            human(temp.iter().map(|(_, f)| f.owned).sum()),
            human(temp.iter().map(|(_, f)| f.logical).sum()),
            temp.iter().map(|(_, f)| f.files).sum::<u64>()
        );
        for (what, f) in temp.into_iter().take(10).filter(|(_, f)| f.files > 0) {
            println!(
                "{:>10}  {:>10}  {:>8}    {what}",
                human(f.owned),
                human(f.logical),
                f.files
            );
        }
    }
    for (p, f) in scratch.iter().zip(&scratch_print) {
        println!("{:>10}  {:>10}  {:>8}  scratch {}", human(f.owned), human(f.logical), f.files, p.display());
    }
    if only.is_none() {
        println!("{}", storage::brief(repo));
        for line in storage::audit(repo) {
            println!("{line}");
        }
        println!("Inspect xt gc --dry-run and xt gc --dry-run --reclaim. {}", storage::SCRATCH_HELP);
        println!("Warm folders are caches (`--build-slots`). Kept files are saved wire output (`--kept-days`). The owner can run `xt gc` for idle surplus slots and expired keeps.");
    }
    match (repo.tier(), measured) {
        (Tier::Plain, _) => println!("Storage is PLAIN: each wire occupies what it holds."),
        (Tier::Shared, true) => println!(
            "`owns` is what no other wire, base or saved build shares: about what removing it frees. Hard links to a base count nothing."
        ),
        (Tier::Shared, false) => {
            println!("This volume does not say which blocks are shared, so `owns` counts every file a wire holds itself.")
        }
    }
    if let Some(a) = &account {
        print!("{}", describe_account(a));
    }
    if let Some(s) = &space {
        println!("Volume {}: {} free of {}.", s.root.display(), human(s.free), human(s.total));
        for line in volume::advice(s) {
            println!("  {line}");
        }
    }
    Ok(())
}

/// Whether `root` is the disk Windows (or the system) runs from.
fn is_system_volume(root: &Path) -> bool {
    let system = match std::env::var_os("SystemDrive") {
        Some(d) => PathBuf::from(format!("{}\\", d.to_string_lossy())),
        None => PathBuf::from("/"),
    };
    procs::fold(root) == procs::fold(&system)
}

/// Where a volume's used space goes, so that the parts add up to it.
#[derive(serde::Serialize)]
struct Account {
    root: PathBuf,
    used: u64,
    /// What the wires, Crosstalk's folders and scratch folders on this
    /// volume own alone.
    owned: u64,
    /// Blocks several files share (clones of one another, or one file with
    /// several names), counted once: nobody owns them.
    shared: u64,
    /// Other folders on the volume: (path, files, file sizes, owned).
    others: Vec<(PathBuf, u64, u64, u64)>,
    /// What is left: the volume's own records (its metadata), files deleted
    /// while a program still holds them open, room the volume has not given
    /// back yet, and what could not be read.
    rest: u64,
}

fn account_volume(
    s: &volume::Space,
    rows: &[wire::Usage],
    own: &[(&str, PathBuf)],
    measured: &[(&str, fsclone::Footprint)],
    scratch: &[PathBuf],
    scratch_print: &[fsclone::Footprint],
) -> Account {
    let root = procs::fold(&s.root);
    let on_volume = |p: &Path| procs::within(&procs::fold(p), &root);
    let mut listed: Vec<String> = Vec::new();
    let mut shared = fsclone::Shared::default();
    let mut owned = 0u64;
    for r in rows.iter().filter(|r| on_volume(&r.path)) {
        listed.push(procs::fold(&r.path));
        owned += r.owned;
        shared.add(&r.shared);
    }
    let paths: std::collections::HashMap<_, _> = own.iter().map(|(label, path)| (*label, path)).collect();
    for (what, f) in measured {
        let Some(&path) = paths.get(what) else { continue };
        if on_volume(path) {
            listed.push(procs::fold(path));
            owned += f.owned;
            shared.add(&f.shared);
        }
    }
    for (path, f) in scratch.iter().zip(scratch_print) {
        if on_volume(path) {
            listed.push(procs::fold(path));
            owned += f.owned;
            shared.add(&f.shared);
        }
    }
    use rayon::prelude::*;
    let prints: Vec<(PathBuf, fsclone::Footprint)> = beside(&s.root, &listed)
        .into_par_iter()
        .map(|p| {
            let f = fsclone::footprint(&p);
            (p, f)
        })
        .collect();
    let mut others = Vec::new();
    let mut other_owned = 0u64;
    for (path, f) in prints {
        other_owned += f.owned;
        shared.add(&f.shared);
        if f.files > 0 {
            others.push((path, f.files, f.logical, f.owned));
        }
    }
    others.sort_by(|a, b| b.3.cmp(&a.3).then(b.2.cmp(&a.2)));
    let used = s.total.saturating_sub(s.free);
    let shared = shared.bytes();
    // The volume's metadata is not counted apart: ReFS refuses its size to
    // anyone but an administrator, and NTFS reports reserved room, not records.
    let rest = used.saturating_sub(owned + shared + other_owned);
    Account { root: s.root.clone(), used, owned, shared, others, rest }
}

/// Everything under `root` beside the `listed` folders (folded), never inside
/// them: each top-level entry that holds none of them, and inside each that
/// does, the same again.
fn beside(root: &Path, listed: &[String]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if links::is_link(&path) {
                continue;
            }
            let folded = procs::fold(&path);
            if listed.iter().any(|l| procs::within(&folded, l)) {
                continue;
            }
            if listed.iter().any(|l| procs::within(l, &folded)) {
                if entry.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()) {
                    stack.push(path);
                }
                continue;
            }
            found.push(path);
        }
    }
    found.sort();
    found
}

fn describe_account(a: &Account) -> String {
    let mut out = format!("Where the {} used on {} goes:\n", human(a.used), a.root.display());
    out.push_str(&format!("{:>10}  owned by the wires and folders above that are on this volume\n", human(a.owned)));
    out.push_str(&format!(
        "{:>10}  shared by several of them, or with a base (clones, hard links): owned by none, so removing one frees none of it\n",
        human(a.shared)
    ));
    let other: u64 = a.others.iter().map(|o| o.3).sum();
    out.push_str(&format!("{:>10}  in {} other folder(s) on this volume, not Crosstalk's to manage:\n", human(other), a.others.len()));
    for (path, files, bytes, owned) in a.others.iter().take(8) {
        out.push_str(&format!("{:>10}  {:>10}  {:>8}    {}\n", human(*owned), human(*bytes), files, path.display()));
    }
    if a.others.len() > 8 {
        let rest: u64 = a.others[8..].iter().map(|o| o.3).sum();
        out.push_str(&format!("{:>10}                        and {} more\n", human(rest), a.others.len() - 8));
    }
    out.push_str(&format!(
        "{:>10}  the volume's own records, and what could not be read (such as System Volume Information)\n",
        human(a.rest)
    ));
    out.push_str(&format!("{:>10}  in all\n", human(a.used)));
    if a.others.iter().any(|o| o.3 > 0) {
        out.push_str(
            "A folder above that holds a wire's output can be recorded as its scratch (`xt scratch add <folder>` from the wire): \
             it is then counted with the wire and named when the wire is removed.\n",
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    /// Split a command line on spaces, keeping "quoted words" together.
    fn words(line: &str) -> Vec<String> {
        let (mut out, mut word, mut quoted) = (Vec::new(), String::new(), false);
        for c in line.chars() {
            match c {
                '"' => quoted = !quoted,
                ' ' if !quoted => {
                    if !word.is_empty() {
                        out.push(std::mem::take(&mut word));
                    }
                }
                _ => word.push(c),
            }
        }
        if !word.is_empty() {
            out.push(word);
        }
        out
    }

    #[test]
    fn the_folders_beside_the_listed_ones_are_found_without_entering_them() {
        let root = std::env::temp_dir().join(format!("xt-beside-{}", std::process::id()));
        for dir in ["app/w/one", "app/w/.cargo", "app/xt/base", "app/xt/staging", "builds/out", "cache/cargo"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("loose.txt"), "x").unwrap();
        links::make(&root.join("offload"), &root.join("cache")).unwrap();
        std::fs::write(root.join("cache/elsewhere.txt"), "off-volume").unwrap();
        let linked = fsclone::footprint(&root.join("offload")).files;
        let listed: Vec<String> =
            ["app/w/one", "app/xt/base", "cache"].iter().map(|p| procs::fold(&root.join(p))).collect();
        let found: Vec<String> = beside(&root, &listed)
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/"))
            .collect();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(linked, 0, "du followed the root junction");
        assert_eq!(found, ["app/w/.cargo", "app/xt/staging", "builds", "loose.txt"]);
    }

    /// Every `xt ...` command an agent is told about must be one that exists,
    /// with the options it is shown with.
    #[test]
    fn every_command_in_the_agent_instructions_exists() {
        let told = format!(
            "{}\n{}\n{}\n{}\n{}",
            hook::agents_md(),
            guide::text(None) + &guide::text(Some("all")),
            mcp::INSTRUCTIONS,
            hook::FEEDBACK_BULLET,
            feedback::guide()
        );
        let mut checked = 0;
        for snippet in told.split('`').skip(1).step_by(2) {
            let snippet = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
            if !snippet.starts_with("xt ") {
                continue;
            }
            match Cli::try_parse_from(words(&snippet)) {
                Ok(_) => {}
                // Named without its arguments, such as `xt volume` or `xt search`.
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::MissingSubcommand
                            | ErrorKind::MissingRequiredArgument
                            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                            | ErrorKind::DisplayVersion
                    ) => {}
                // A placeholder where only certain words will do.
                Err(e) if e.kind() == ErrorKind::InvalidValue && snippet.contains("<topic>") => {}
                Err(e) => panic!("the instructions name `{snippet}`, which xt does not accept: {e}"),
            }
            checked += 1;
        }
        assert!(checked >= 25, "only {checked} commands were found in the instructions");
    }
}
