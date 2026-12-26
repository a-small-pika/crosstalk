# Crosstalk

Crosstalk (`xt`) is a Rust tool that lets many AI agents work on one Git repository at
once. Each agent works in a "wire" (a copy-on-write Git worktree) and "plugs" it back
through a merge queue that runs checks first.

## Read first

- `README.md` is the short description and quickstart; `docs/guide.md` describes
  everything that is built and how to use it. Keep both current with the code.
- `CHANGELOG.md` lists what changed in each version. Add to it with every change
  users would notice.

## Priorities, in order

1. Copy-on-write and low storage use.
2. Simple to install and use, and native with Claude Code.
3. Safe merging: nothing lands unchecked, no work is lost.

## Status

One crate, `crates/xt`. Build with `cargo build --release`; test with
`cargo test --release` (the end-to-end tests drive the real program on scratch
repositories).

Built:

- **Wires:** `xt init` (folder links, hard links or real copies per folder, chosen by
  hand or with `--link-auto`; `--own` lists paths made real in every wire, `--keep`
  ignored files to move out when a wire is removed, `--kept-days` how long they stay,
  `--keep-limit-gb` above which a removal is refused without `--allow-large-keep`,
  `--seed` ignored files cloned into every new wire, every warm build slot, the gate
  lane and the trunk-check folder, from a copy on the wires' volume kept level with the
  main folder when the main folder cannot share blocks with them: `seed.rs` (`look`
  asks Git for the paths at most every 30 minutes and always compares their files,
  updating the copy under the seed lock alone; `fill` clones the paths in parallel
  under that lock shared); `--add-seed`
  and `--remove-seed` edit one item at a time; `doctor`, `wire new` and MCP `wire_new`
  also surface unseeded `node_modules` and ignored paths in a `--from` source wire),
  `wire new|describe|list|drop|trim|migrate|checks|seed` (each wire has an 8-to-32-word
  description, accepted up to 48 with a note; `--from <wire> --carry <path>` block-clones
  ignored files or folders from the source wire; `--own <path>` makes read-only linked or
  hard-linked paths editable upfront, and both CLI and MCP `wire_new` list remaining
  read-only linked and hard-linked folders; `wire seed --all` seeds all existing
  wires, idle slots and gate lane; new fills in Git LFS pointer files where it can, as does each new base,
  prints each stage on stderr through `trace::progress`, leaves a note in
  `state/making/` while it works for `whoami` and `status` (`wire::making`), and
  `--light` skips build output and the seed list,
  and names any left; drop takes several names, `--group` for a wire and its lanes,
  names each process using a wire, found
  by working folder, program, open files from the handle table (`procs::open_under`)
  and command line, with its agent session read from its environment
  (`procs::session_of`), and can stop the orphaned ones; it unlinks links and never
  follows them, summarizing base links unless `--dry-run --verbose` is used (`links_in`), and asks about the wire's
  scratch folders, marks the record `removing` before it deletes so that a retry
  finishes the removal, and with `--when-free` removes the wire once nothing uses
  it (`landed::remove_when_free`); Crosstalk's own waits to remove a wire and what
  they run are not users of it (`wire::removals`); trim removes incremental state
  and replaced test programs; migrate moves an adopted worktree onto the volume),
  `scratch add|list|remove` (folders outside a wire that hold its output),
  `own`, `adopt` (warns about other tools' worktree folders), `status` (`--quick` for
  fast checks in large repos; lanes under the wire they came from, owned bytes as `xt du`
  last measured, `status::Measured`),
  `du` (owned bytes per wire from ReFS reference counts, `fsclone::footprint`; on a
  volume of its own, where all the used space goes, with shared blocks counted once
  by `fsclone::Shared` and other folders found by `beside`),
  `doctor` (shows installed version, cached GitHub update notice, and detects wires with
  stale `.claude/settings.local.json` hooks), `gc`, `update` (`--check`, `--tag <vX.Y.Z>`,
  `--from <file>`, `--no-sync`, highest-semver non-draft GitHub release detection,
  6-hour cached background update notice in `status`/`doctor`, SHA-256 verified Windows
  rename-and-replace, and automatic in-place `agents install --refresh` across the repo
  and every existing wire without touching work; `install.ps1` for fresh or in-place
  PowerShell installs).
- **Merging:** `xt plug --queue` (ordered, locked tickets in `plug-line`, progress,
  advisory forecasts, estimated starts and Landings view, phase times in
  `checks::Phases`), `xt plug` (the queue, checks with a time limit, checks limited to
  paths with `--check-when`, a record of what each plug ran in `checks.rs`, trunk at
  `refs/crosstalk/trunk` standing for one recorded branch, which follows it, as
  does the plugged wire; then the wire is removed, or marked and removed by a
  detached `xt wire drop --waiting` once nothing uses it, in `landed.rs`, unless
  `--keep-wire` or `drop_after_plug` is off, as it is for configurations from before
  0.4), `xt sync`, and trunk checks (`xt check`, `--trunk-check`, every n landings,
  in `trunkcheck.rs`). A landing names the changed files no limited check covered;
  a wire's own checks (`xt wire checks`, `plug --check`) run beside the repository's;
  `plug --dry-run` merges in Git's object store (`wire::merge_in_store`), names ready
  wires changing the same files (`plug::ready_overlaps`, also in `status`), merges
  others first with `--with` (commits nothing refers to, `plug::commit_of`) and runs
  the checks in a build slot's folder with `--run-checks` (`warm::in_slot`);
  `--retries` tells a flaky check from a failing one, and every failure carries that
  check's history and what it suggests (`checks::history_line`, `failure_context`);
  checks run shortest first by their median passing time (`checks::order`,
  `--check-order given` keeps the order given), and `xt init --add-check`,
  `--remove-check`, `--add-own`, `--remove-own` change one item while `--show` prints
  the setup; `--evidence`, `--evidence-note` and `xt evidence` keep files and notes
  with a landing, and in a wire they wait with it until it lands (`evidence.rs`,
  `state/evidence/waiting/<wire>`).
- **Sharing the machine:** `xt build` (build slots, `--exclusive` for every slot,
  with the load of other processes meanwhile from the job's CPU accounting and a
  1-second background sampler catching mid-hold processes and escaped children via
  `XT_BUILD_RUN` (`procs::LoadMonitor`, `procs::contamination_across`), `--max-hold`,
  collapsed rate-limited wait lines with estimates in `slots.rs`, contention notes on
  failed non-exclusive builds, caller `CARGO_TARGET_DIR` kept when pointing inside the
  wire on non-warm builds and announced when cleared, `--repo` from outside the
  repository, build times kept for the queue's estimates in `slots::remember_with`:
  keyed by a fingerprint of the whole command (`Job::key`), with load, the estimate
  given, the wait and the slot; `slots::usual` takes the last five passing runs in any
  wire, a slowdown per extra build learned from history, or a guess by program and
  first two arguments that are not options; a lease from `slots::lease_for` when no
  `--max-hold` is given; the newest 3,000 runs are kept). `slots::dispatch`
  takes all slots together for a timing, with a barrier across slot count changes.
  `slots::waiting` gives an ordinary waiter a turn between timings and
  `slots::backfill` admits a bounded number of short jobs while a timing waits.
  `slots::Forecast` tracks typical durations and lease limits separately.
  `--short [TIME]` caps runtime at 10 seconds by default and 60 at most. `slots::admission` handles heavy Cargo
  builds, `--heavy` wrappers and `--low-contention` under CPU and memory pressure.
  `cargo::target_lock` serializes in-place compiles before slot acquisition.
  `xt lock` (named
  locks), `golden save` (Cargo build output for new
  wires). The gate lane is kept from plug to plug as a folder of real copies, like a
  build slot's (`warm::bring_lane`, `state/slots/held/lane.json`), so checks see what
  builds in a slot see and only files that differ are written; it keeps its own build
  output and puts file and folder times back so that Cargo rebuilds only what a plug
  changed (`cargo::settle_times`, `settle_folders`: build scripts that watch a folder
  see its newest time).
- **Owners:** `owner.rs`. Git refuses a worktree another account owns; an `xt` run
  as administrator makes what it creates the account's own
  (`owner::own_what_is_made`, the token's default owner), and `git::git_env` gives a
  refused wire, slot or lane back and runs the command again (`owner::after_refusal`):
  only places the repository's Crosstalk manages, only from the Administrators group,
  remaking a record in `.git\worktrees` that cannot be taken. `status` shows any other
  as `GIT REFUSES IT`; `doctor` checks every worktree.
- **Safety nets:** `xt checkpoint` and `--restore`.
- **Shared knowledge:** `xt note` (an entry records the trunk commit and the paths it
  mentions; `show` marks it possibly stale once trunk changes them), `xt task` (a
  landing moves the wire's tasks to `landed`, and those of wires whose commits it
  holds, and closes those at 100%; the list says when a task's wire has landed, is
  gone or is idle; the session note shows the wire's own tasks and abandoned ones;
  `import` files a plan's tables and checklists), `xt web` (tasks, wires and notes tabs), `xt --interactive` (`tui.rs`: ratatui views of
  the same data read on a thread of its own; `views_for` in `main.rs` maps a listing
  command to its tab and refuses one that changes something),
  `xt search` and `xt index` (SQLite index of words, declared names, paths and
  compressed text across trunk, every wire and the notes). Every wire, note entry,
  task change and plug is signed with the wire, model, session id and transcript
  path (`ident.rs`, `xt whoami`, `--env`, `--model`/`--session`/`--transcript`, `XT_*`,
  Claude Code's `CLAUDE_CODE_SESSION_ID`; what `xt whoami` is told is kept for the
  program running the commands, found by `procs::agent`, wire creation seeds the wire's
  identity for fresh shells inside it, and a wire-scoped identity takes precedence over
  the parent process's saved identity in that wire while inheriting missing fields;
  hooks prefer `agent_transcript_path` and `XT_AGENT_ID`/`CLAUDE_AGENT_ID` resolves
  subagent transcripts; the MCP server keeps what a connection said once).
- **Agents:** `xt agents install|print|instructions|guide`, Claude Code hooks (`xt hook`;
  for Bash and PowerShell, one refuses what breaks other wires (`git stash`, deleting a
  wire by hand, owner commands, stopping another live session's process, undescribed
  wires, a `CARGO_TARGET_DIR` outside the wire), owns what a `git cherry-pick`,
  `merge`, `rebase` and the like will write before it runs in a wire with links
  (`hook::git_writes_in`, `wire::own_diff`), and one explains a write refused by a
  read-only link; for edits, one refuses an edit of the main folder from a wire (and
  even from main when `--guard-main on` is set);
  session start rewrites its block of Claude Code's environment file, `ENV_BEGIN`, and
  sends dynamic state only when `AGENTS.md` already holds Crosstalk's current section;
  `SubagentStart` sends concise subagent wire and identity context), the
  MCP server (`xt mcp`), and an Antigravity plugin
  that starts it (`xt agents install --antigravity`, in `.agents/plugins/crosstalk`).
  Where the owner turns it on (`xt init --feedback on`), agents write feedback on
  Crosstalk itself to `.git/crosstalk/feedback` following `xt feedback guide`, and
  `xt feedback report` gathers the new entries for the owner (`feedback.rs`; MCP
  `feedback`, `feedback_list` and `feedback_mark`, offered only then). Entries are
  never deleted: `xt feedback mark read|resolved|open` sets their state (`--in
  <version>` for the fix), and an addition with `--same-as` to a resolved entry from
  an xt at least as new as the fix opens it again.
- **Playtests:** `playtests.rs`. The opt-in `--playtest-project` policy rescues
  run data before receipt-owned TEMP expires and compares old mirror inputs
  with the source during GC. Never bulk-delete untracked directories.
- **Caches:** `xt init --cache-dir` points package caches and `TEMP` at a folder on the
  volume for every command xt runs and every Claude Code session, and `--incremental`
  and `--sccache` set how they build (`cache.rs`).
- **Shared Rust compile cache:** `xt init --rust-cache on` writes `.cargo/config.toml`
  with `build.rustc-wrapper = xt` above the wires and Crosstalk's folder; `xt` started
  as `xt <rustc> <args>` (`rustcache::is_wrapper_call`, checked first in `main`) keys
  each compile by compiler, wire-free arguments, dependency contents and the reads in
  its `.d`, restores hits as block clones, and keeps outputs that name their wire for
  that wire only. `xt cache [--clear]`; `xt gc` evicts unused entries. Anything it
  does not understand, and any fault of its own, goes straight to rustc.
- **Warm builds:** `cargo::affinity` and `slots::compatible` prefer compatible
  history. `artifact.rs` plans `--take` before queueing, stages verified outputs
  and rolls back failed replacements. Existing output folders need `--replace`.
  rustc keeps incremental state only in the folder that made it, so
  `xt init --warm-builds on` makes `xt build -- cargo ...` from a wire run in its build
  slot's fixed folder (`warm.rs`, `xt_dir/slots/<n>`), brought to a snapshot commit of
  the wire's files, with what the command changes in the wire's own files copied back
  (new and ignored files stay in the folder, named; ignored ones another wire's
  build made are removed first, `warm::clear_others`). A record of what each
  folder holds (`state/slots/held/<n>.json`) lets the next build rewrite only the paths
  that can differ, with `update-index --index-info` and `checkout-index`; without one,
  `git checkout --force` and `git clean` bring the whole folder. The
  gate lane keeps its incremental state with its saved output for the same reason.
  `xt build --warm-up` compiles once in every slot's folder. The compile cache and
  warm builds are on by default where the volume shares blocks (`Repo::rust_cache_on`,
  `Repo::warm_builds_on`); a configuration says `Some(false)` to turn one off.
- **Keeping build data in check:** `housekeep.rs`. After each build, a slot's warm
  folder loses rustc's older incremental sessions (on Windows rustc cannot delete the
  one it started from, so every crate folder held two), crate folders not written for a
  day while the same crate was compiled since in another, whole profile folders nothing
  has written to for three days (`housekeep::idle_profiles`), and replaced test programs;
  the plug does the same to the gate lane before saving it. The compile cache keeps
  libraries only: programs (binaries, tests, build scripts) are compiled and not kept
  (`rustcache::keeps_programs`, `XT_RUST_CACHE_PROGRAMS=1`), and ones kept earlier go
  at the next trim. Of each output (same crate and shape, so each edit of a workspace
  crate), the newest two versions are kept and older ones go once idle for an hour
  (`rustcache::orphans`, `VERSIONS`). A dropped wire's own kept
  compiles go with it (`rustcache::forget_owner`; owners in `meta.json` and the book's
  `owners` table). Below the volume's warning level (`min_free_gb`), `xt gc` and
  `xt cache --trim`, and below half of it (`volume::Space::act`) builds and plugs,
  remove kept compiles and slot crate folders least recently used first until 2 GB
  above it (`housekeep::make_room`), in batches judged by the room each really gave
  back (`housekeep::poor_batch`): kept compiles share blocks with slot output, so a
  pass stops when removing frees little, and builds and plugs back off for 30 minutes
  after a pass that ended short (`state/room.json`). When the disk
  holding the volume's file has under 20 GB free (`volume::Space::host_low`), the
  file cannot shrink by itself, so the same removes everything idle for a day. A check that stops
  on a full disk is reported as that (`volume_full`), and run once more after making
  room. `xt build --trim-all` also drops profiles idle for a day.
  `budget.rs` tracks concurrent estimates and isolated peaks with retained growth for sequential checks
  in `state/growth.json` for builds and checks. `xt gc` reclaims verified idle
  surplus and obsolete slots after count or mode changes (`warm::remove_idle`).
- **Storage:** `xt volume create|remove|status|grow|compact` (a ReFS Dev Drive in a
  file with 1 MB blocks, `volume::BLOCK_BYTES`; compact (--watch for recurring idle checks by an elevated owner) retrims the live volume and then
  compacts the detached file in Full mode; low-space warnings for the volume and the
  disk holding its file in `status` and `doctor`), and `xt unlock` (lifts the
  write protection of bases so a folder can be deleted by hand).

- **Wire setup and queue diagnostics (0.27):** `seed::selection` restricts groups
  and paths to configured patterns. `wire::launch`, `step` and `wait` track
  background creation. `--require-input` checks the working folder and warm
  build folder. `slots::maintenance` shares the timing barrier. `--quiet-before`
  samples after acquisition. `--gpu` takes a named lock before dispatch.
  `metrics.rs` tracks wire times, pressure, decisions and contamination.
  `xt metrics --replay` uses `slots::replay`. MCP exposes metrics and artifact.
- **Combined plugs:** `plug::members` validates additional wires before and
  after waiting and before landing. Their checks run against one combined
  candidate. Only owner-declared deterministic tree checks are eligible for
  reuse. `plug::withdraw` is for a waiting ticket with a matching session.
- **Provenance:** `provenance.rs` records successful `--take` outputs and
  restored executables. Verification covers Git inputs, file hashes and the
  shared run identifier. It cannot attest ignored inputs or external tools.

- **Faster landings, less text (0.30)**. `cargo::save` brings the saved build output up
  to date in place with `fsclone::mirror`, which compares size and time. It holds the
  `gold-<name>` lock and leaves `xt-updating.txt` while it works, so read saved output
  only through `cargo::usable` and under that lock shared, and delete it with
  `cargo::remove_saved`. `status::brief` is what agents see and `status::render` the full
  view behind `--all`. `gather_brief` must not run `git status` in every wire.
  `slots::outlook` and `plug::outlook` say when to come back.
- **MCP that survives (0.29.1)**. `say.rs` replaces `eprintln!` in the whole crate: a
  message that cannot be written never stops the work, and in the MCP server and in a
  job it goes to a log instead. Never print with `std::eprintln!`. `mcp::execute` turns
  a panic into an error result. `jobs.rs` runs a `background: true` call as its own
  `xt job <id> --run` process with its record, log and lock in `state/jobs/`; the lock
  tells a running job from one whose process was stopped. A host may hold its servers
  in a Windows job that nothing may leave (Codex does). Never work around that: say so
  (`procs::held_by_host`).
- **Removal, disk and `--take` (0.29.1)**. `WireRecord::remove_options` keeps the
  choices of `--when-free`. `Space::host_refusal` stops work that would make the
  volume's file grow on a full disk. `artifact.rs` stages outside the destination and
  deletes only folders marked `installed`.
- **MCP and diagnostics (0.28)**. `mcp/bridge.rs` derives additional tools from Clap,
  checks owner-only actions and invokes the same CLI for queued builds,
  locks and exact noninteractive options. Keep check commands self-contained.
  Plug phase records split save and advance. An explicit todo releases a
  partial task. `seed_group` previews additive changes by default.
  `health` reconciles a clean preview head against trunk after disconnect.
  `slots::collapse_running` groups maintenance for display only. Record the
  current check failure after computing history so same-commit retries count.

- **Single-target builds and temporary files.** `xt init --single-target on`
  defaults on with block sharing. `warm::BuildTarget` leases a private clone in
  a disposable slot or trunk-check target through publication. Retain output
  with `--take`. `temporary.rs` owns command and hooked session TEMP under the
  configured cache. Keep the marker and private receipt checks. `xt du` reports
  temporary folders separately. `storage::enforce` retries after reclaiming
  idle intermediates. `xt volume compact --when-idle` is owner-initiated.
  `Space::dedicated` controls whether `xt du` also walks unrelated folders.
  `procs::confirmed_gone` checks temporary owners without inspecting every
  process. Use `procs::windows_powershell` for Windows updates and volume
  commands so a PowerShell 7 module path cannot break Windows PowerShell.
- **Storage policy (0.29)**. `storage.rs` accounts for physical usage and
  external scratch. `budget::Budget` reserves concurrent growth. Warm slots
  evict older unique Cargo intermediates under slot and Cargo locks. Keep
  `gc --dry-run` and `--reclaim` separate from the human-only cold reset in
  `purge.rs`. Never execute purge as an agent. Use `xt purge --dry-run`.
  Use `xt build --scratch NAME -- <command>` for generated output and
  `XT_SCRATCH` inside the command. Never create unmanaged offload folders.

Not built or not verified: packaging;
Codex, Gemini CLI and opencode; Antigravity's hooks, and its MCP server in a real
Antigravity session; re-attaching the volume after a real reboot; `xt volume grow`
and `compact` on a real volume; sccache; `xt wire migrate` and trunk checks on a real
repository; automatic batching of independent plugs; Linux and macOS.

### Text that agents read

Three places tell agents how to use Crosstalk. When a command, option or MCP tool
changes, change all three in the same piece of work, and the guide (and the README,
where it names it) with them:

- `hook::agents_md` in `crates/xt/src/hook.rs`: the short section written into a
  repository's `AGENTS.md`, and `guide.rs`: the details that `xt agents guide <topic>`
  prints, one topic at a time.
- `hook::context_for` in the same file: the note given at session start and by the
  MCP `status` tool.
- `SHORT`, `tools` and `INSTRUCTIONS` in `crates/xt/src/mcp.rs`: the MCP tools a client
  is shown, all there are, and what it is told. Every character of `SHORT` is in front
  of a model all session: add a tool or an argument there only when agents need it often.

Tests check that every command named in the instructions exists, that the MCP tool
list is the expected one, and that each tool answers.

### Speed

`XT_TRACE=1` prints every Git call and step of a command with its time. Starting Git
costs 30 to 100 ms, so read refs and the worktree list from files (`git::ref_commit`,
`git::worktrees`) and ask Git once for what only it can answer. "How it stays fast"
in `docs/guide.md` has the design.
