# Changelog

Crosstalk is a preview. Versions before 1.0 may change commands and the layout of
`.git\crosstalk` between minor versions; the notes below say when one does.

## 0.33.3

- On Windows, the optional startup task checks for compaction before managed
  work resumes. It can restore a detached volume and optimize it in the same
  boot pass. Keep the host-side task installed for this feature.
- Wire removal checks parent start times before treating a process as part
  of the calling command, guarding against Windows process ID reuse.
- Volume compaction and growth accept `--queue`. Status, MCP and hooks ask
  agents to yield while existing work finishes. New work waits before taking
  slots. Abandoned requests release their locks automatically.
- Volume status reports actual host allocation on Windows. Both operations
  require an exclusive volume lock. Compaction uses a read-only mount for
  Full optimization and restores the normal mount afterwards.
- Periodic post-build cleanup retries finished, receipt-owned TEMP folders.

## 0.33.2

- Added `xt init --playtest-project <file.yyp>` to preserve named run results
  when disposable command or session TEMP is released. Save conflicts leave
  the original files in place for retry.
- With this policy, periodic maintenance and GC also check idle legacy runs
  for byte-identical project inputs. Run logs, screenshots, saves and changed
  inputs stay in place. Use `xt gc --dry-run` to preview.

## 0.33.1

- Fix excessive disk reservations that blocked landings after large standalone
  Cargo builds. The gate, dry-run checks and trunk checks each learn their
  own peaks. A sequence of checks reserves the space earlier steps retain
  plus the next step's peak.
- Prefer exact command history over package-wide estimates. New checks in
  the same Cargo family share one fallback premium. Storage refusals now
  separate the request, other active work and the safety margin.

## 0.33.0

- Sample peak disk growth during builds, including failures. Record overlaps
  separately and delay heavy builds when concurrent estimates crowd out landings.
- Reclaim toward a lower usage target when the combined storage limit is
  exceeded. Periodically retire verified obsolete slots while keeping unknown
  files, final programs and busy checkouts. Explicitly turning warm builds
  off still discards their generated output.
- Skip incremental writes by default in disposable Rust clones. In-place
  edit loops, the gate and explicit incremental settings keep their behavior.
- Recover temporary files after a Windows process exits even while a launcher
  still holds its handle. Unknown process states continue to defer cleanup.
- Added owner-only `xt volume compact --watch` for recurring idle compaction
  in an already elevated terminal. Use `--dry-run` to preview it.

## 0.32.1

- Fixed Windows updates started from PowerShell 7. The updater isolates the
  Windows PowerShell module path, extracts one executable from the verified
  archive and checks its version before replacing the current installation.
- `xt du` skips unrelated folders on shared secondary drives. Full-volume
  accounting remains available on a configured dedicated virtual disk.
- Temporary cleanup checks the recorded process directly on Windows and
  leaves the folder intact when the process status is unknown.

## 0.32.0

**Upgrading on ReFS**

Use `xt build --take <path> -- cargo build` for each output you want to keep.
Restart existing agent sessions after updating so they receive private temporary
folders. Keep lasting results in a wire or registered scratch.

### Changes

- Added single-target builds, on by default with block sharing. Warm builds and
  trunk checks release their private Cargo target after publication or failure.
  `xt init --single-target off` keeps per-slot targets.
- Commands and hooked sessions get private temporary directories under a configured
  cache. Finished directories expire automatically. `xt du` separates temporary
  output from downloads and lists the largest folders.
- Before rejecting work at the aggregate budget, Crosstalk tries to reclaim idle
  build data and measures again. Existing scratch and untracked temp stay intact.
- Added `xt volume compact --when-idle`, process details for busy volumes, and
  an exit for removal waiters left holding an empty, unregistered wire.

## 0.31.2

The v0.31.1 tag failed one of its tests before publication, so this version takes its place.

### Fixed

- In Claude Code, a PowerShell script that moves into a wire and then gives .NET a
  relative path no longer works on the wrong checkout without a word. `Set-Location` does
  not move .NET, so `[IO.File]::WriteAllText('docs/a.md', ...)` wrote to the main folder,
  and `ReadAllText` read the main folder's version. The hook now refuses such a command
  before it runs, names the file it would have used, and says how to correct it. It also
  follows paths held in variables and lists. A path it cannot work out, such as a
  function's parameter, is let through.
- The instructions that `xt agents install` writes no longer read as leave to stop other
  people's programs after a `contaminated` timing: whoever a program belongs to stops it.
  Run `xt agents install` again to update that section.

## 0.31.0

Fixes for builds with C++ in them, for timings that Crosstalk itself disturbed, and for
several dead ends that agents ran into. Close and reopen any `xt --interactive` window
and restart MCP servers after updating: the old ones keep their old behaviour.

### Fixed

- Crates that build C++ with CMake no longer fail in a new wire, a build slot or the
  gate lane with "The current CMakeCache.txt directory ... is different than the
  directory ... where CMakeCache.txt was created". Build output copied from another
  folder kept CMake caches that name that folder. They are now removed when output is
  copied and before each build, so existing folders are repaired too. Libraries that were
  built stay.
- `xt --interactive` loads the machine far less. It ran `git status` in every wire at
  once and again 15 seconds later. With 18 wires of 65,000 files, one window kept up to
  five processor cores busy for as long as it was open, and every `--exclusive` timing
  on that machine was reported as contaminated. It now reads the wires' files at most
  every 3 minutes, three at a time, leaves out landed wires at rest, reads less when
  nobody touches it, and pauses while a timing runs.
- A new wire is no longer shown as `IN USE` by something that cannot be named, such as a
  virus scanner reading its new files.

### Added

- `xt plug --dry-run` names files with uncommitted edits in the main folder that the
  landing also changes, and what that means: the main folder stays behind trunk until
  they are dealt with, or, when the content is the same, they are taken as they are.
- `xt sync`, `xt status` and `xt plug --dry-run` say when what a wire changes, uncommitted
  files included, is on trunk already, and which landing brought it.
- `xt sync` names ignored output (`dist`, `build`, `out`) that is older than the sources
  it merged.
- `xt own --like <wire or commit>` makes everything editable that an earlier wire, landed
  or not, or a commit changed. MCP `own` has `like`.
- `xt build --with <path>` lends the build folder an ignored file or folder for one build.
- `xt plug --cancel` also stops a running plug of the same session. Before, it could only
  withdraw one that waits.
- A plug check that writes nothing for 5 minutes, long after its usual time, is stopped
  and reported as hanging.
- `xt wire path`, `xt wire show` and `xt wire seed --list`.
- `xt metrics` counts looks at the queues (`queue_looks`).

### Changed

- The queue gives a range where a command's times differ widely (`usually 2 to 7 min`)
  in place of one figure that was often wrong.
- A contaminated timing names what started the programs that disturbed it, and how much
  came from programs too brief to name. The instructions for agents no longer say to
  repeat it at once.
- `xt whoami --model` without a session says so when it changes the model recorded for
  somebody else's session.

## 0.30.0

Landings save their build output faster, and agents read much less. Restart running
MCP servers after updating: servers of an earlier version do not know that saved build
output is now updated in place.

### Changed

- Saving build output after a landing, or with `xt golden save`, copies only the files
  that differ from the last save. With 57,600 files on a disk that cannot share
  blocks, a save with nothing to do went from 37 s to 1.4 s. `phases` has
  `saved_unchanged`, and `xt metrics` the median saving time (`median_save`).
- `xt status` is short and about where it is asked. In a wire: that wire, what needs
  action, and which other wires have commits to land. In the main folder: wires with
  work, and one line for those that have landed. In a repository of 65,000 files with
  eleven wires it went from 9,400 to 600 characters and from about 5 s to 1.5 s.
  `--all` gives the full view as before, and `--json` is unchanged. MCP `status`
  does the same.
- The MCP server lists 17 tools, and two for feedback where it is on, in place of 79.
  The definitions went from 104,000 to 13,000 characters. All tools and arguments still
  work by name and through `xt_cli`. `xt mcp --all-tools` lists everything, for a client
  that only calls what is listed.
- The `AGENTS.md` section has a table with the command for each kind of work in place
  of a list of options. Run `xt agents install` to bring an installed section up to
  date.
- `xt agents guide` lists topics, and `xt agents guide <topic>` prints one, such as
  `builds` or `removal`. `xt agents guide all` prints everything, in about half the
  length it had.
- A wire made with `--light` or `--no-seed` is no longer told that it lacks seeded
  files, until `xt wire seed` brings some in.

### Added

- `xt build --queue`, `xt plug --queue` and their MCP tools end with one figure: when to
  come back. An empty queue says that there is nothing to wait for. `xt plug --queue
  --json` has `done_secs`.

## 0.29.1

### Fixed

- The MCP server no longer ends when its client stops reading standard error.
  A progress message then crashed the server and the plug it was running
  (exit 0xC0000409). `xt` commands with a closed error stream carry on too.
- A message that is not valid UTF-8 gets an error reply, and a tool that
  fails inside Crosstalk gives an error result. Neither ends the server.
- `xt wire drop --when-free` keeps `--scratch`, `--keep`, `--allow-large-keep`,
  `--stop-orphans` and `--force` for the removal that waits, and `--group` works
  with it. It ignored them before. A wire with scratch folders now needs
  `--scratch keep` or `--scratch delete` here too. MCP returns the state
  `removed`, `queued` or `kept`.
- `xt build --take` stages in Crosstalk's own folder. Replacing a program that
  is running no longer leaves an `.xt-take-*` folder beside it, where packaging
  could pick it up.
- Builds, plug checks and new wires are refused before they start when the disk
  that holds the volume's file is too full for the file to grow. `xt status`
  says so on its first line. Only the free space inside the volume was
  counted before.

### Added

- A `background: true` MCP call runs as a process of its own, and any later
  connection reads its result with `job`. Results are kept for seven days. The job
  goes on when the connection or the server is lost, unless the program that runs
  the server ends everything it started, as Codex does on Windows. It is then
  reported as `interrupted` with the stage it was in. The reply that starts a job
  and `health` say which applies.
- `job` reports the stage, path, elapsed time and usual time of a running job.
  Without `job_id` it lists the jobs of the last day. `xt job [<id>] [--wait <time>]`
  does the same in a shell.
- The MCP server keeps a log of its calls and of why it ended in
  `.git/crosstalk/mcp/`. `health` names it.
- `xt scratch remove <folder> --delete` deletes a scratch folder, also one kept
  from a wire that has gone. `--dry-run` shows its size first.

## 0.29.0

- Use `xt gc --dry-run` to inspect maintenance and `xt gc --dry-run --reclaim`
  to preview a separate cleanup of idle Cargo intermediates. Both support
  JSON. `xt gc --reclaim` checks ownership and locks again before cleanup.
- `xt purge` is a human-only cold reset. It previews the scope and requires
  typed confirmation from a local terminal in the main checkout. It leaves
  in-progress wires alone. Agents can inspect `xt purge --dry-run`.
- `xt gc --landed` now requires a recorded landing. A clean new wire at trunk
  stays put. Busy wires are skipped.
- Set `xt init --storage-limit-gb` for aggregate admission and
  `--slot-limit-gb` to bound uniquely held Cargo intermediates per warm slot.
  Use zero to turn either policy off.
- `xt build --scratch NAME` registers an external output folder and sets
  `XT_SCRATCH`. Retained output remains visible after a wire goes away.
  Inspect external links and abandoned scratch with `xt du`.
- Status, doctor, queue explanations, CLI help, MCP and generated agent
  instructions cover storage recovery and safe scratch use. Cleanup and
  cold resets respect exclusive benchmarks.

## 0.28.1

This Windows preview includes the changes planned for 0.28.0. The 0.28.0
tag failed release tests before publication.

- After an MCP disconnect, reconnect and call `health` with the wire and
  its original clean `preview.head`. Inspect trunk ancestry, active tickets
  and the latest recorded attempt before deciding whether to retry.
- Build queues group one cleanup holding multiple slots into a single row.
  After a successful `--take`, the outputs are ready while cleanup finishes.
- Preserve check history across retries of the same merged commit. Verify
  Windows wire paths by filesystem identity in the MCP integration test.

### MCP and reliability

- MCP exposes the public CLI operations through named tools and `xt_cli`.
  Builds and locks take command arrays and use the existing queue and
  exclusive timing barrier. Connect only trusted clients. Owner operations
  require a server started with `XT_OWNER=1`.
- Pass `background: true` for slow operations, including wire creation,
  builds and plugs. Poll `job` for the original result while the connection
  remains available. `seed_group` previews additive changes before applying.
- Returning a task to `todo` releases the owner's claim even when progress
  is supplied. Explicit assignments and takeover protection still apply.
- Plug previews warn about check order and stale gate output. Landings and
  failed checks include phase timings. Long saves report file and byte
  progress in the plug queue.
- Windows builds flag possible stale companion executables and identify
  programs running under the Cargo target after an in-place compile fails.

## 0.27.1

Windows Cargo receipts recognize short and long spellings of the same
checkout. The v0.27.0 tag failed this check before publication.

This Windows preview combines the planned changes from 0.24.1 through 0.27.

### Reliability and wire setup

- Name a single attachment with `xt evidence add <file> --name <alias>`.
  Read-only Git scans avoid optional locks and retry transient index locks.
- Define named sets of existing seeds with `xt init --seed-group NAME=PATTERN`.
  Keep restored build output with `xt wire new <name> --no-seed`, select
  `--seed-group NAME`, or hydrate later with `xt wire seed --group NAME` or
  `--path PATTERN`. Full seeding remains the default for builds and gates.
- `xt wire new --background` starts setup asynchronously. Follow progress
  in status and run `xt wire wait <name>` before editing. Use
  `xt build --require-input PATH` to catch missing inputs early.

### Scheduling and isolation

- `xt build --short 30s` enforces a probe timeout of up to 60 seconds.
  Bare `--short` keeps its ten-second limit. `--estimate` gives a separate
  runtime hint. `xt build --queue --explain` shows backfill decisions.
- `--gpu` serializes participating jobs. `--exclusive --quiet-before 3s`
  samples external CPU before launch. Every timing still holds the exclusive
  barrier and every slot throughout. Wire preparation and post-landing work
  defer to timings. Parallel Cargo compiles share the CPU budget.
- Windows build history includes CPU, peak job memory and I/O. `xt metrics`
  reports queue waits, runtime estimates, wire and gate phases, warm reuse
  estimates and benchmark contamination. `--replay` simulates FIFO locally.

### Checked landings

- `xt plug --group <wire>` merges related committed work for one gate,
  including each member's own checks. Additional wires remain available.
  `xt plug --cancel` withdraws a waiting ticket for the same session and wire.
- Gate progress includes recurring heartbeat, log activity and timeout,
  plus duration estimates based on selected checks and a bounded priority turn.
- Owners may explicitly declare deterministic tree-only checks with
  `xt init --reuse-tree-check COMMAND`. Reuse is disabled by default.
  Keep environment, benchmark, seeded and toolchain-dependent checks uncached.

### Artifact receipts

- `xt artifact list`, `inspect` and `verify` report SHA-256, Git inputs,
  origin and related files for published `--take` outputs and in-place
  Cargo executables. Verification rejects changed files, mixed runs and unverified restored executables.
- MCP adds `metrics` and `artifact` and extends queue, wire, plug and evidence
  tools. Refresh integrations and reconnect existing MCP servers.

## 0.24.0

This release includes the planned 0.21.2 through 0.24 changes in one Windows preview.

### Recovering wires

- Retry `xt wire drop <name> --when-free` after Git removed the worktree metadata.
  Only an empty managed directory with a recorded removal can be cleaned up this way.
  Surviving files and links stop recovery.
- Full status warns about changed seed files before calling a wire removable.
  Use `xt status --verbose` for long seed lists and `xt wire drop <name> --dry-run --verbose`
  for every routine link. Unusual links stay visible.

### Plug queue

- `xt plug --queue` shows ordered wires, current checks and estimated starts.
  Use `--json` for automation or `-i` for the Landings view. Status, the build
  queue and MCP report queued plugs too.
- Waiting plugs report position and forecast conflicts. Each still merges against
  the actual trunk and runs its checks. Landing records separate time in the queue,
  preparation, slot wait, checks and landing.

### Sharing the machine

- Cargo compiles and `--heavy` scripts leave space for lighter work. Windows CPU
  and memory pressure lower the limit. `--low-contention` avoids other heavy jobs.
- `xt build --short` enforces a ten-second command limit and may fill an idle
  slot even on its first run. Timings still acquire every slot together.
- In-place Cargo compiles targeting the same directory wait before taking a slot.
  Lease estimates can change as the queue moves.

### Warm builds and artifacts

- Warm builds prefer slots with compatible Cargo history. A short wait is possible
  when prior warm and cold durations predict an earlier finish. Cargo verifies reuse.
- `--take` checks paths before queueing, accepts Cargo-confirmed fresh outputs
  and stages the full set before publishing. A failed installation attempts to
  restore prior outputs. Use a trailing slash to copy into an existing directory
  and `--replace` to replace a generated directory. Paths must be relative and
  cannot traverse links. Existing files are still replaced by default.
- New wires identify restored executables so agents can rebuild before measuring.

## 0.21.1

This release combines the 0.20 build queue improvements with disk budgeting
and safer cleanup.

### Build queue

- Exclusive benchmarks acquire every slot together. While a benchmark waits,
  a bounded number of proven short builds can use idle slots. The oldest
  ordinary waiter gets a turn between consecutive exclusives.
- `xt build --queue` separates time waiting from time holding slots and gives
  a rough estimate from longer runs alongside lease limits. Build output now
  names the wait, program start and PID, and suggests `--warm` for scripts.
- Build history rotation and writes are serialized. A shared lock protects
  benchmark isolation even when the slot count changes.
- The interactive Builds view shows expected starts and distinguishes
  waiting for an exclusive run from holding every slot.
- Queue readers take a consistent snapshot during handoff so a benchmark
  that just started no longer appears a second time among the waiters.

### Disk space and recovery

- Builds and checks estimate growth together, reclaim idle cache data when
  needed and refuse concurrent work that still exceeds the shared budget.
  A failed build that reported disk exhaustion on redirected stderr repeats
  that diagnosis on its final line and preserves the exit code.
- `xt status` avoids optional Git index writes during read-only scans.
- Cargo cleanup skips linked targets and profile paths.
- `xt du` skips root junctions. After reducing the slot count, `xt gc`
  reclaims idle surplus warm worktrees. Disabling warm builds also checks
  ownership and active use before removing folders.
- `xt build --trim-all` now removes whole profiles idle for a day alongside
  incremental state. Claude Code treats it as owner housekeeping. Low-space
  advice distinguishes wire-local cleanup from owner commands.

## 0.19.1

- **A wait behind a lease is an upper bound, and says so.** A build with no history
  holds its slot for at most its lease (2 hours), but may end any time before it. The
  queue counted the lease as the build's length, so a build waiting behind one was
  told it "starts in about 119 min". It now says "starts within about" whenever the
  time comes from a lease or `--max-hold`, here or anywhere ahead in the line.

## 0.19.0

Views for people.

- **`xt --interactive` (`xt -i`)** shows the wires, tasks, notes, feedback, builds and
  landings as views in the terminal: a list per tab, the selected line in full beside
  it, Enter or a click to open one on the whole screen, `/` to filter, `a` to show
  finished tasks and resolved feedback, mouse clicks and the wheel. It reads everything
  again every 15 seconds without making the screen wait. With a command that lists or
  shows (`xt task list -i`, `xt feedback show f12 -i`, `xt build --queue -i`) it opens
  there; with one that changes something it refuses. Commands without it print as
  before, for agents.
- **Build time guesses leave options out.** A command with no history of its own was
  guessed from commands with the same first three words, so every `pwsh -NoProfile
  -File <script>` looked alike and a 15-minute script was shown as taking 6 s. Guesses
  now go by the program and its first two arguments that are not options.

## 0.18.1

No build holds a build slot for ever.

- **A lease for every build.** A build without `--max-hold` may hold its slot for
  three times its command's usual time and 10 minutes more (at least 30 minutes), or
  2 hours for a command with no history of its own. One still running then is taken
  to hang: it is stopped with everything it started, says `STOPPED at its lease (exit
  124)` with how to give it longer, and its slot goes to the next in line.
  `--max-hold <time>` sets its own limit as before, and `--max-hold none` asks for
  none. `xt init --build-lease <time|off>` sets the lease for commands with no
  history, or turns leases off.
- `xt build --queue` and the wait lines name a lease as one, beside `--max-hold`.
- A build that fails, ends on an error or is killed frees its slot as it ends, as
  before; this is now tested, with the killed build's command stopped too.

## 0.18.0

Quicker wires that say what they are doing, and build time estimates that hold up.
Measured in a repository with 65,000 tracked files and 35,000 seeded ones: a new wire
took 90 s and now takes 46 to 52 s.

- **Seeding is quicker.** The seed list's paths are cloned in parallel, not one after
  another. Git is asked which paths the list finds at most every 30 minutes (4 s and
  more each time in a large repository); the files in them are still compared on
  every use, so nothing is stale. Wires, build slots and the gate lane are filled from
  the seed copy at the same time instead of in turn. Warm builds and plugs, which seed
  their folders before each use, gain the same.
- **`xt wire new` says what it is doing.** It prints where the wire goes at once, then
  each stage with its time, on stderr. While it works, `xt whoami` in the new folder
  names the wire (it said `main`), and `xt status` says the wire is being made. A wire
  left half made by a process that stopped is named there, with how to remove it.
- **`xt wire new --light`** leaves out both build output and the seed list's files:
  the quickest wire, for work that builds through `xt build`, which has the seed list's
  files in its slots. `xt wire seed` brings them into the wire later. MCP `wire_new`
  takes `light` too.
- **Folders on the owned list are made editable in parallel.**
- **Build time estimates by the whole command.** The queue kept a build's history by
  its first 70 characters, so commands that started alike (test filters, scripts in
  one folder) shared one, and a test run of 1 s and one of 8 minutes were averaged
  together. History is now kept by a fingerprint of the whole command.
- **Estimates allow for how busy the slots are.** Each run is kept with how many
  builds were running beside it. Once 50 runs say how much slower company makes a
  build in the repository, estimates use it.
- **A guess for a command that has never run,** from runs of the same program and
  first two arguments, said as "takes roughly". The last five passing runs are taken
  from any wire, which measured closer than preferring the same wire's.
- **The queue says how good its estimates are.** Each run is kept with what the queue
  would have said, its wait and its slot; `xt build --queue` ends with how close the
  last day's estimates came. The history keeps the newest 3,000 runs, not half a
  file at a time.
- Lines in the build history written by earlier versions are still read.

## 0.17.2

Fixes from agents' day-to-day use. One change of behaviour: a warm build no longer
copies new files into the wire (see below).

- **The main folder says why it stays behind trunk:** when a landing could not bring
  the main folder up to trunk, the result said only "Aborting" or showed a progress
  line. It now gives Git's own reason, names the files changed both in the main folder
  and by trunk, and names any program holding open a file Git had to replace. A
  folder Git left partly updated (most files already at trunk's version, the branch
  and index not) is recognised: files already at trunk's version are taken as they
  are, so the update finishes once the rest can be written, instead of every later
  landing stopping on them as local changes. `xt status` and the session note in the
  main folder start with `MAIN FOLDER BEHIND` until it catches up, and `xt sync` in
  the main folder tries again at once.
- **Checks reach the shell exactly as typed:** on Windows a check with double quotes,
  such as `python -c "..."`, arrived broken, because its quotes were escaped in a way
  `cmd` does not read. Plug checks, dry-run checks and trunk checks now get the line
  as written.
- **Warm builds copy back only changes to the wire's own files:** new files a command
  makes in a slot's folder, and files Git ignores, stay there and are named, grouped
  by folder; `--take <path>` brings one into the wire. Before, every new file came
  back: thousands of generated files after a failed build, or a test's output file
  that then blocked the wire's plug.
- **No build sees another wire's generated files:** files Git ignores that a command
  made in a slot's folder are kept for the same wire's next build and removed before
  another wire's command runs there. The gate lane does the same between plugs. A
  build could fail on an older generated folder left by another wire.
- **Honest queue estimates:** a build that has run past its usual time, or has no
  history, no longer counts as a slot about to come free, which made `xt build
  --queue` say "starts in about 0 s" for minutes. Such a wait is now "start unknown",
  or "starts within" when another slot gives an upper bound. An exclusive waiter
  says how long it has held the slots it has.
- **A dry run before committing:** `xt plug --dry-run` with uncommitted changes
  answered only "commit them first". It still exits with 1 and says so, and now also
  names the checks that would run, those left out and the files none covers, for the
  wire's files as they stand; `--run-checks` runs them on that.

## 0.17.1

- New wires skip local Claude settings that Git would report as untracked. Refresh skips wires being removed and upgrades older instruction copies only when they match the previous managed file exactly.

- Wire removal stops when Git cannot verify work or count outstanding commits. Plugs and removal include untracked work even when Git hides it by default.
- The first plug checks direct changes since setup. Without a baseline it runs all configured checks.
- Refresh preserves locally edited agent files and only refreshes previously installed Claude hooks.
- Warm `xt build --take` verifies every file against this invocation's writes or Cargo artifacts, including fresh cache hits.
- `xt task claim` and `xt task update` require `--takeover` to replace another wire's open assignment. MCP uses `takeover: true`. Plugs leave later task changes and tasks on an advancing wire alone.
- MCP results include `structuredContent.state`. Plug previews require explicit `dry_run: true` for `with` or `run_checks: true`. Failed previews now set `isError`. Landings record the caller's identity and unknown wire names no longer fall back to main.
- Wire creation validates carry inputs and relative paths before reserving a name. Errors during subsequent setup identify the existing wire for recovery.

## 0.17.0

This tag failed Windows release tests before publication. Its changes shipped in 0.17.1.

## 0.16.1

- **Fix SHA-256 download decoding on Windows PowerShell 5.1:** decode `application/octet-stream` `.sha256` response bodies from UTF-8 bytes in `xt update` so GitHub release downloads verify cleanly on Windows.

## 0.16.0

Automatic GitHub release detection, in-place upgrades that keep every existing wire current without touching work, version-tag pinning/rollback, and a one-line PowerShell installer.

- **Automatic GitHub release/tag update detection:** `xt status` and `xt doctor` now check a per-user cache (`update-check.json`, refreshed silently in the background at most once every 6 hours, zero added latency, offline-safe, opt-out via `XT_NO_UPDATE_CHECK=1`) against GitHub releases (picking the highest non-draft semver release, including pre-1.0 prereleases) and display a one-line update notice when a newer version is available.
- **In-place upgrades across the repository and every existing wire (`xt update`):** after replacing `xt.exe` safely via rename-and-replace, `xt update` automatically runs the newly installed binary's `xt agents install --refresh` when invoked inside a Crosstalk repository (`--no-sync` to skip). It also supports `--tag <vX.Y.Z>` to install, pin, or roll back to any specific GitHub release tag, and reports clearly when a running MCP server still holds the previous binary until restart.
- **Existing wires no longer stick to old hooks or old `xt` paths:** `xt agents install` (and `--refresh`) now updates `.claude/settings.local.json` in place across every existing wire (merging Crosstalk's hook entries while preserving user-defined hooks and never touching Git-tracked or uncommitted files) alongside `AGENTS.md`, `.mcp.json`, the Antigravity plugin, and the Rust compile-cache `RUSTC_WRAPPER` config (`rustcache::ensure`). `xt doctor` detects and reports any existing wire whose hooks are out of date.
- **In-place PowerShell installer (`install.ps1`):** downloads the latest (or `-Tag`) GitHub release, verifies SHA-256, installs or upgrades `xt.exe` in `%USERPROFILE%\.local\bin` via rename-and-replace without interrupting active wires or MCP servers, adds it to the user `PATH`, and refreshes existing wires when run inside a Crosstalk repository.

## 0.15.0

Upfront editable paths on wire creation, gate-lane seed visibility and failure diagnostics, quieter soft disk warnings in `xt status`, and seamless identity propagation for non-hook subagents.

- **Claim read-only paths upfront on wire creation (`xt wire new --own <path>`):** repeatable `--own <path>` (and `own` on MCP `wire_new`) makes relative files or folders editable during wire creation (deeply for folders, or shallowly for a new file in an existing parent folder), eliminating permission-error retry turns for agents without pre-write hooks. MCP `wire_new` now also lists remaining read-only hard-linked top-level folders alongside directory links, matching the CLI.
- **Gate-lane seed visibility and missing-input diagnostics:** `xt plug --dry-run` now notes when the existing gate lane does not yet hold seeded paths (reassuring that `xt plug` clones the seed list into it before running checks) and warns when the wire holds Git-ignored input paths not on the seed list. When a check fails in the gate lane and the wire holds Git-ignored paths the gate lane lacks, `xt plug` appends a note naming them with `xt init --add-seed` guidance.
- **Quieter `xt status` disk warnings and snapshot age:** when free space is below the soft warning threshold (`min_free_gb`) but above the auto-trim threshold (`act`) with healthy host disk space, `xt status` now prints one concise line instead of a 6-line warning block and omits stale (>24 h) `xt du` breakdowns; urgent warnings still show full advice and include the measurement age (e.g. `measured 3d ago; xt du refreshes`). `xt doctor` and `xt du` continue to show full disk details and growth commands.
- **Better subagent identity propagation without hooks:** creating a wire with a known identity now seeds that wire's saved identity (`by-wire`) so fresh shells inside it inherit model, session, and transcript automatically. Fixed a precedence bug where a parent process's `by-agent` identity shadowed a subagent's wire-scoped `xt whoami` in non-hook shells; wire-scoped identity now takes precedence inside its wire while inheriting any missing fields from the parent process or session. Added `xt whoami --env` to print `XT_MODEL`, `XT_SESSION`, and `XT_TRANSCRIPT` assignments for spawning subshells or workers.

## 0.14.0

Faster diagnostics on large repositories, bulk-seeding, carrying build outputs across stacked wires, opt-in main-folder edit protection, MCP build queue inspection, and safe in-place self-updates.

- **Bulk-seed all wires, slots, and the gate lane (`xt wire seed --all`):** refreshes the volume seed copy once and clones seeded files into every existing wire, every idle warm build slot, and the idle gate lane (reporting any busy slot to retry later).
- **Block-clone ignored outputs into stacked wires (`xt wire new --from <wire> --carry <path>`):** repeatable `--carry <path>` (and `carry` on MCP `wire_new`) block-clones an ignored file or folder (such as a built binary or generated bundle) from the source wire into the new wire at zero extra disk cost on ReFS/COW volumes.
- **Opt-in main-folder edit guard (`xt init --guard-main on|off`):** refuses Claude Code file edits aimed at the main folder even when a session starts in the main folder (leaving `.git/`, `.claude/`, `.agents/`, `AGENTS.md`, `CLAUDE.md`, `.mcp.json`, and `XT_ALLOW_MAIN=1` untouched). Shown in `xt doctor` and `xt init --show`.
- **Faster `xt doctor`, faster `xt status --quick`, and leaner `Last plug:` output:** `xt doctor` caps per-folder file walks when scanning large unseeded directories (`5,000` files) for a major speedup on large repositories; `xt status --quick` (and MCP `status` with `quick: true`) skips untracked-file walks, global handle-table probes, and cross-wire overlap diffs; and `Last plug:` collapses lists of more than two skipped checks into a single count instead of repeating every skipped command and path pattern.
- **`build_queue` MCP tool:** read-only MCP tool returning active build slots, waiting jobs with time estimates and `--max-hold` bounds, and held named locks.
- **Safe self-updater (`xt update`):** `xt update --check` checks GitHub for a newer release; `xt update` downloads the Windows release archive, verifies its SHA-256 checksum, and replaces `xt.exe` via rename-and-copy so running MCP servers are never disrupted (`xt update --from <file>` installs from a local build).

## 0.13.0

Run `xt agents install` again after upgrading to add the new Claude Code `SubagentStart` hook.

- **One-at-a-time seed list edits (`--add-seed`, `--remove-seed`):** `xt init --add-seed "<path>"` and `--remove-seed "<path>"` add or remove a single seeded path while keeping the rest, matching `--add-own` and `--add-check`. `xt doctor`, `xt wire new`, `xt wire seed`, and MCP `wire_new` now suggest `--add-seed` and surface unseeded dependencies or ignored folders in a `--from` source wire.
- **Leaner `SessionStart` context when `AGENTS.md` is installed:** when a repository's `AGENTS.md` already carries Crosstalk's current section, Claude Code's `SessionStart` hook omits the static workflow rules that `AGENTS.md` already loads and sends only dynamic state (this wire, linked folders, ready status, active tasks, open notes, and missing identity), saving context tokens on every start, resume, and compaction.
- **First-class Claude Code `SubagentStart` hook:** `xt agents install` now registers `SubagentStart` (`xt hook subagent-start`), which gives each subagent concise wire and linked-folder context plus subagent identity guidance (including its own `agent_transcript_path` when supplied) without repeating `AGENTS.md`.
- **No more retry loops on slightly long wire descriptions:** descriptions of 8 to 32 words remain the recommendation, while 33 to 48 words are now accepted with a one-line stderr note instead of being hard-denied by `xt` or the `PreToolUse` hook; only descriptions under 8 words or over 48 words are refused.

## 0.12.0

Improvements from agents' day-to-day usage: cleaner build wait lines and contention notes, accurate CPU contamination attribution on exclusive runs, seeded warm build slots, transparent `CARGO_TARGET_DIR` handling, clearer wire description limits, and subagent identity isolation.

- **Build queue wait lines and estimates:** while `xt build` waits for a slot, an exclusive hold across multiple slots now collapses into one entry (`<wire> (exclusive, N slots, <cmd>, <elapsed>, max-hold <limit>)`) instead of repeating once per slot. Wait lines include the start estimate (from build history or `--max-hold` when no history exists) and are rate-limited to at most once a minute so logs stay readable without filters. `xt build --queue` also shows `--max-hold` and its remaining upper bound.
- **Accurate CPU contamination on `--exclusive` holds:** a background sampler tracks processes outside the job once a second so programs that start during a hold—including short-lived processes that start and exit mid-hold—are caught and named instead of leaving unattributed contamination percentages. Children of the run that break away from its Windows job carry `XT_BUILD_RUN`, so they are recognised as part of the run rather than counted as external contamination. Contamination lines now state the unit (`of total CPU (whole machine)`) and treat background idle noise below 5% as clean while still naming any notable program.
- **Warm build slots receive seeded files and diagnose missing ignored inputs:** `xt build` warm slots and `--warm-up` now bring the repository's seed list into the slot's folder before running, matching the gate lane and trunk checks. When a warm build fails, `xt build` checks for Git-ignored paths present in the wire that the slot lacks (such as locally generated bundles or unseeded dependencies) and names them with `--here` / `xt init --seed` advice. The closing line of a warm build always notes that it ran in slot N's folder rather than the wire.
- **Unseeded dependency and `--from` hints:** `xt doctor`, `xt wire new`, and `xt wire seed` now surface Git-ignored `node_modules` folders in the main checkout that are not yet on the seed list, with the exact `xt init --seed` command for the owner. `xt wire new --from <wire>` also names Git-ignored dependency or generated folders present in the source wire that the new wire lacks.
- **Busy-machine contention note on failed builds:** when a non-exclusive `xt build` fails while other build slots were active or other processes used heavy CPU, `xt build` prints a note so timeout failures are not mistaken for code regressions.
- **Transparent `CARGO_TARGET_DIR` handling in `xt build`:** `xt build` passes the caller's environment through, keeping a caller-set `CARGO_TARGET_DIR` when running in the wire (`--here` or non-cargo) and pointing inside that wire. When `xt build` clears `CARGO_TARGET_DIR` (in a warm slot or when pointing outside the wire), it says so explicitly on stderr, and `xt build --help` and `xt agents guide` document this behavior.
- **Subagent identity and transcripts:** when `xt whoami` is run inside a wire with a different model or transcript than an inherited session already keeps (without passing `--session`), the override is kept for that wire alone instead of overwriting the parent session's model or transcript. Claude Code hooks prefer `agent_transcript_path` when supplied, and `XT_AGENT_ID` / `CLAUDE_AGENT_ID` resolves a subagent's transcript under `<session>/subagents/` when present.
- **Actionable wire description word-count errors:** `xt wire new --description` and `xt wire describe` now explain that words are space-separated and, when over 32 words, report how many words over the limit it is along with word 32 and the trailing excess words so one retry is always enough.
- **Read-only link guidance:** `xt wire new` and `xt agents guide` now note that recursive copies without dereferencing (such as Node's `fs.cp` without `dereference: true`) and test suites rejecting filesystem links or reparse points need `xt own --deep <folder>`.

## 0.11.1

Where an `AGENTS.md` section is installed, run `xt agents install` again after upgrading:
it now states the description's word limit.

- **Wires made as administrator work for everyone:** what an `xt` run as administrator
  made (a wire, a build slot, their records in `.git\worktrees`) belonged to the
  Administrators group, so Git refused it in every ordinary session ("detected dubious
  ownership"): nobody could commit, sync or plug the wire, and a build that got the slot
  failed. Such an `xt` now makes what it creates the account's own. When Git refuses one
  of Crosstalk's own wires, slots or gate lane because the Administrators group owns it,
  `xt` gives it back to the account and runs the command again; a record the account
  may not take is made again as a copy it owns. `xt doctor` does the same for every wire
  and slot. Any other wire Git refuses shows as `GIT REFUSES IT` in `xt status`, with the
  owner and the command that gives it back, where it used to show as clean.
- **A slot that cannot be readied no longer fails the build:** when a build slot's folder
  cannot be brought to the wire's files, it is made again from scratch; if that fails
  too, the build says it is the slot's fault and runs in the wire instead.
- **A removal that stopped part way is finished by the next:** when `xt wire drop` could
  not delete some file, running it again saw the files it had already deleted as
  uncommitted work, refused, and with `--force` saved tens of thousands of deletions as
  a checkpoint. The wire's record now says that a removal began, and the next one
  finishes it.
- **`xt wire drop --when-free`** removes a wire that something still uses, such as the
  session asking, as soon as nothing does: at once if nothing uses it, else a process
  in the background waits for that, for up to a day. New commits or uncommitted work
  keep the wire. A refusal for a wire in use names it, and the MCP `wire_drop` tool
  takes `when_free`.
- **Clearer build lines:** the line that starts a warm build says that files Git
  ignores are not carried into the slot; the last line says again where the output is
  and how `--take` brings it into the wire; a command other than `cargo` from a wire
  says that it runs in the wire.
- **Owner's commands:** Claude Code's hook lets `--dry-run` of an owner's command
  through, since it changes nothing, and tells the agent to hand the owner the exact
  command. In auto mode, where Claude Code refuses a command that sets `XT_OWNER`, it
  no longer suggests that.
- **Descriptions:** the `AGENTS.md` section says that a wire's description is 8 to 32
  words, and the hook refuses `xt wire new` with one outside that before anything
  chained after it runs.
- **Ready wires tried together:** two wires waiting to be plugged could each merge onto
  trunk and still clash with each other, which took a hand merge in one of them to
  find. `xt plug --dry-run` and `xt status` now name ready wires that change the same
  files. `xt plug --dry-run --with <wire>` merges other wires first, as if they had
  landed before, and says whether all merge; `--run-checks` runs the plug's checks on
  the merged result in a build slot's folder, landing nothing. The MCP `plug` tool
  takes `with` and `run_checks`.
- **Crosstalk's own removal is not a user of the wire:** right after a plug, `xt status`
  could show the landed wire as in use by a `git status` the agent had not run, with
  advice to stop orphans. It was Crosstalk's own wait to remove the wire, looking at it
  before removing it. Those waits, and what they run, no longer count as using a wire.

## 0.11.0

Where feedback is on, run `xt agents install` again after upgrading: the `AGENTS.md`
section's feedback bullet changed. Entries marked done before keep their mark, as read.

- **Feedback is marked read or resolved, and stays:** `xt feedback mark read|resolved|open
  <ids or all>` sets an entry's state, with `--note` for what became of it and, for a
  resolution, `--in <version>` for the version of xt that has the fix (`fixed` is
  another word for `resolved`). Nothing is deleted. Read entries stay on
  `xt feedback list`, so agents keep adding to them; resolved ones leave it, and
  `--all` shows them with the version of the fix. `xt feedback report` holds the
  entries not yet read and those added to since, with the new additions marked. An
  agent that meets a resolved entry again with that version or a newer one adds to it
  with `--same-as`, which opens it again; with an older xt it stays resolved, since the
  fix is not installed there yet. Agents may mark entries too (MCP `feedback_mark`),
  and each mark records who made it; `xt feedback done` is now `mark read` and no
  longer an owner's command. `xt doctor` counts new, read and resolved entries.
- **Agents are asked for feedback more plainly:** where feedback is on, the
  `AGENTS.md` bullet and the session start ask the agent to write it, and to think back
  over what cost it time before it finishes a task.
- **A refused plug names what is not committed:** `xt plug` refused a wire with
  uncommitted changes without saying which, so a file a test had written into the
  wire took minutes to find. It now lists the files, new ones apart, and says that a
  file a build or a test wrote is not part of the work.

## 0.10.0

After upgrading, run `xt agents install` again in each repository: the `AGENTS.md`
section changed. The first plug after the upgrade makes the gate lane anew as a folder
of real copies (clones where the volume shares blocks), so it takes longer than the
plugs after it.

- **The gate lane is laid out like a build slot:** checks ran in a lane made anew for
  each plug, with large folders linked to the base, so a program that refuses files
  reached through a link failed a check in the plug that had passed under `xt build`.
  The lane now holds real copies of every file and is kept from plug to plug, with a
  record of the commit it holds, so each plug writes only the files that differ from
  the last one. Files Git ignores that a check leaves there stay, as in a slot.
- **Quick checks first:** a plug runs its checks shortest first, by the median of each
  check's recent passing runs, and checks with no passing run first of all, so a
  five-second lint that fails no longer waits behind a three-minute build.
  `xt plug --dry-run` lists them in that order. `xt init --check-order given` keeps
  the order given.
- **One check or owned path at a time:** `xt init --add-check`, `--add-check-when`,
  `--remove-check <number or command>`, `--add-own` and `--remove-own` change one item
  and keep the rest, where `--check` and `--own` replace the whole list. `xt init
  --show` lists the checks, numbered, and the other lists, and prints the whole setup
  as one `xt init` command to edit; it changes nothing, and agents may run it.
- **Evidence waits with the wire:** in a wire, `xt evidence add` filed the files under
  the last landing, another wire's. It now keeps them with the wire, and they go with
  its landing when it plugs, whoever plugs it, so a wire that waits for review can
  carry what was verified. `xt evidence list` in a wire shows what waits; dropping a
  wire that never landed drops it. `--landing` still names a landing that happened.
- **Evidence as a note:** `xt evidence add --note "<text>"` and `xt plug
  --evidence-note "<text>"` keep a few words of what was verified by hand, where
  `--evidence` takes only files. A file that cannot be read says so and names the
  note options. MCP: `evidence_note` on `plug`, `note` and `wire` on `evidence_add`.
- **Git commands that write through links:** a `git cherry-pick` in a wire stopped
  half way when it reached a read-only file linked to the base. Claude Code's hook now
  makes the files a `git cherry-pick`, `merge`, `rebase`, `revert`, `checkout`,
  `switch`, `reset` or `restore` will write the wire's own before the command runs,
  and when one still stops on a file it cannot unlink, says how to abort it and to run
  `xt own --for <commit>`. The `AGENTS.md` section says the same for other agents.
- **`xt wire new` names hard-linked files:** it named the linked folders only, so an
  edit to a hard-linked file elsewhere was refused unexpectedly. It now names the
  folders whose files are hard links too, and says that both are read-only until
  owned.

## 0.9.2

- **The session's environment file stays one block:** Claude Code reuses one
  environment file across a session's resumes and compactions, and the session-start
  hook added its lines to it each time. In a long session it grew past what the shell
  on Windows accepts, and every Bash command was refused. The hook now rewrites its
  own block, marked with a begin and an end line, and drops copies of its lines that
  older versions left.
- **Giving back room no longer strips build state for nothing:** kept compiles share
  their blocks with the slots' build output, so removing them freed little, and below
  the warning level every build and plug removed more: thousands of compiles and
  hundreds of crate folders of incremental state went for a few gigabytes, and builds
  became minutes slower. Builds and plugs now act by themselves only below half the
  warning level (`xt gc` and `xt cache --trim` still act below it); they remove in
  batches, each judged by the room it really gave back once the file system freed it,
  and stop when a batch gives back less than a quarter of what it removed. After a
  pass that ended short they leave it for 30 minutes, unless the volume loses another
  2 GB. A plug still refuses to start with under 2 GB free.
- **A registration left by a gone folder no longer stops a wire or a build:** after
  the wires' volume was made again, Git still held registrations of folders that were
  gone, and refused to add one at the same path ("missing but locked worktree"). The
  first build in a slot failed this way, and `xt wire new` would too. Build slots and
  the trunk-check folder now always clear the registration first, and `xt wire new`
  clears one whose folder is gone and tries again.
- **A failed check's record points the right way:** a check that failed because of the
  wire's own change was reported as "likely on trunk too" when one other wire had
  failed it days before. The record now says the failure most likely comes from the
  wire's changes when the check passed in the plug before, and points to trunk only
  when other wires have failed it since it last passed.
- **`xt build` repeats what it copied back:** the line that says how the command ended
  now names the files copied back into the wire, and which of them are new and not
  tracked by Git, which `xt wire drop` would refuse the wire for. The same note in the
  middle of a long test run was easy to miss.
- **Who you are is found through script runners:** a command run through a script
  (`agent -> shell -> python -> xt`) did not find what `xt whoami` had kept for the
  agent, so feedback and notes went unsigned. The lookup now walks past Python, Node,
  Cargo and other runners to the agent.
- **Debug builds of xt run:** `xt init` overflowed the main thread's 1 MB stack on
  Windows in an unoptimised build, so the end-to-end tests failed unless run with
  `--release`. xt now runs on a thread with a 32 MB stack.

## 0.9.1

- **The disk holding the volume's file counts:** a volume that grows as used never
  shrinks by itself, so it could fill the host disk while it had room inside and
  nothing reacted. When that disk has under 20 GB free, builds, plugs and `xt gc` now
  give back all build data nobody has used for a day, whatever room the volume has,
  and `xt status` and `xt doctor` say so and point to `xt volume compact`.
- **Build profiles nothing builds in go whole:** a build slot kept a folder per profile
  it was ever asked for (`debug`, `release`, a profiling profile), each several
  gigabytes in a large workspace, for good. One nothing has written to for three days
  is now removed with the slot's other trimming, and one idle for a day when room is
  short.
- **`xt volume compact` gives room back on ReFS:** it compacted in Quick mode, which
  finds freed room by reading an NTFS file system and so gave back nothing. It now
  retrims the live volume first and compacts the detached file in Full mode.
- **New volumes use 1 MB blocks:** room goes back to the host only a whole block at a
  time, and ReFS frees room in pieces of about a megabyte, so with Windows' default of
  32 MB blocks almost nothing could come back. `xt volume create` now makes files with
  1 MB blocks; `xt volume status` shows a volume's block size and says when it is too
  large. An older volume keeps its blocks until it is removed and created again.
- **Volume steps work from PowerShell 7:** xt runs its volume steps in Windows
  PowerShell, which inherited PowerShell 7's module path when started from it, loaded
  7's security module and could not run it, so `xt volume create` stopped at `Get-Acl`
  with the volume made but its permissions not set. It now starts Windows PowerShell
  without the inherited path.

## 0.9.0

- **Feedback from agents, for the owner to pass on:** `xt init --feedback on` lets the
  agents that use Crosstalk write down what in it failed them, slowed them down,
  confused them or was missing, and what worked well. It is off unless turned on.
  Agents write with `xt feedback add --kind <bug|friction|docs|idea|good> --about
  <part> "<text>"` (MCP: `feedback`), following `xt feedback guide`: what they did,
  what happened, what they expected, what it cost and what would have helped, one issue
  per entry, no secrets or long logs. An entry needs at least 12 words; the first one
  a session writes comes back with the guide. `xt feedback list` (MCP: `feedback_list`)
  shows what is there, and `--same-as <id>` adds to an entry instead of repeating it,
  so the report says how many agents met each thing. Entries are signed like notes and
  stay on this machine, one file each under `.git/crosstalk/feedback`.
- **The owner's side:** `xt feedback report` gathers the entries not yet passed on as
  Markdown, grouped by kind (`--out <file>`, `--all`); `xt feedback done <ids|all>`
  takes them off the list once passed on (Claude Code's hook keeps it for the owner).
  `xt doctor` says whether feedback is on and how much waits.
- **Where agents learn of it:** only where it is on, the session start, the `AGENTS.md`
  section (run `xt agents install` after turning it on or off) and the MCP tools say
  how to write it; `xt agents guide` explains it for every repository.

## 0.8.1

- **A folder Git names twice is seeded once:** Git lists a folder that holds nothing
  but a folder ignored by a `.gitignore` further down, and then that folder again.
  With the outer folder on the seed list, 0.8.0 took what was in it twice: the copy on
  the wires' volume could not be made ("The file exists"), so every wire got a full
  copy from the main folder instead, and `xt status` counted those files twice. Such
  listings are now cut to the outermost folder, for the seed list and for the folders
  `xt doctor` names, which named both.

## 0.8.0

From an agent's report: wires lacked the ignored files a build needs (licensed assets,
generated bundles), so an agent copied 5.4 GB into its wire by hand. After upgrading,
run `xt agents install` again in each repository: the `AGENTS.md` section changed.

- **The seed list is cloned from one copy:** `xt init --seed` already brought files Git
  ignores into new wires, but straight from the main folder, so where the main folder
  is on another volume than the wires each wire got a full copy. One copy is now kept
  on the wires' volume, compared with the main folder by size and write time at each
  use (changed and new files copied, gone ones dropped), and wires get clones of it.
  Where the main folder can share blocks with the wires, files still come straight
  from it. `xt wire new` says what came and what the copy took; `xt du` counts the copy
  and `xt gc` removes it once the list is empty.
- **Seeded where checks run:** the gate lane and the trunk-check folder get the seed
  list's files too, so a check sees what a wire sees.
- **`xt wire seed`:** brings the list's files into a wire that lacks some, such as one
  made before a path was added. Files the wire has are left alone, and a file the
  wire's commit tracks is never replaced. The MCP tool is `wire_seed`.
- **Said where it is looked for:** `xt status` and `xt doctor` name the list, how much
  it holds and how the copy stands, and `xt status` says when a wire lacks part of it.
  `xt doctor` names the largest folders Git ignores in the main folder that no wire
  gets, caches left out: likely missing inputs.
- **A wire's own assets are not lost:** files a wire adds or changes under the list's
  paths are its work, and Git does not carry them. `xt plug --dry-run` and `xt plug`
  name them, a plug that lands keeps the wire instead of removing it, and
  `xt wire drop` refuses without `--force`. Unchanged seeded files are no longer listed
  as ignored files a removal deletes.
- **`--help` of the owner's commands** (`xt golden --help`, `xt init -h`) is no longer
  refused by Claude Code's hook.
- The agent text in `AGENTS.md` and `xt agents guide` says how ignored inputs reach
  wires, and to ask the owner instead of copying them by hand.

## 0.7.1

- **Another agent's pipe is not offered for stopping:** an agent's
  `xt build ... | grep ... | head` from Git Bash, waiting in the build queue, showed in
  `xt status` and `xt wire drop --dry-run` as `grep.exe` and `head.exe` started by
  something that has ended, with `--stop-orphans` offered for them. Git Bash starts a
  pipeline's programs through a shell that ends at once, and their session cannot be
  read, so they looked left over; stopping them would have broken that agent's build.
  A process started within two seconds of a live process in the same folder (of the
  same session, when it has one) is now part of that command: it is named as
  `started ... with pid <n>`, and `--stop-orphans` leaves it alone. 0.7.0 did this
  only for the pipe of the command that asks.

## 0.7.0

From an agent's report of a working session with 0.6.1, and a review of the same
parts. After upgrading, run `xt agents install` again in each repository: the
`AGENTS.md` section changed.

- **`xt build` says how it ended:** its last line is now
  `crosstalk: xt build: passed (exit 0) after 35 s`, `FAILED (exit 101) after 2 min` or
  `STOPPED at its --max-hold (exit 124)`, so output that was cut short still says. In
  Claude Code, when a build failed inside a command that did not (a pipe such as
  `xt build ... | tail`, a `;` or `|| true` after it), the hook says that the build
  failed, and with which exit code.
- **`xt build --take <path>`:** with warm builds, what a build makes stays in its slot's
  folder, where the next build replaces it. `--take target/debug/app.exe` copies the
  built file into the wire once the command has passed, while the slot is still held;
  `--take <path>=<where>` puts it elsewhere. Nothing is taken from a build that failed.
  The line a warm build starts with now says where the output is and names `--take`.
- **`xt plug --dry-run`:** says what a plug would do and changes nothing: whether the
  wire merges, which checks would run and which would be left out, and which changed
  files no check limited to paths covers. For those it names the checks that earlier
  plugs added for themselves when they changed files in the same folders. Before, the
  uncovered files were named only once the work had landed. The MCP `plug` tool takes
  `dry_run`.
- **`xt wire ready`:** marks a wire whose work is finished and waits for a review or a
  go-ahead. `xt status` shows `READY`, and `READY, CHANGED SINCE` once the wire has new
  commits or edits; a session that starts in it is told to put the next piece of work
  in a new wire (`xt wire new <name> --from <wire>`). `--clear` takes the mark off, and
  a landing does too. The MCP tool is `wire_ready`.
- **`xt status` no longer counts itself:** run as `xt status | head` from a shell in a
  wire, it listed that shell and `head` as using the wire, called `head` a leftover
  and offered `--stop-orphans` for it. The command that asks, the shell that ran it and
  the other side of its pipe are now left out while they only stand in the wire, and
  are never offered for stopping. One of them that holds a file of the wire open, or
  runs a program from it, is still listed.
  `xt wire drop` still refuses while that shell stands in the wire, and says that the
  process is part of the command that is asking.
- **The hint about a refused write needs a refused write:** in Claude Code, a command
  that did not fail and only printed the words `Permission denied` (the guide, a log,
  a search result) no longer gets advice to run `xt own`. After such a command the hook
  speaks only for an output line that reports a refusal and names a path that is
  read-only in the wire. It also no longer suggests an `xt own --deep` with no path.
- **A read refused through a link gets a hint too:** a program that follows a link can
  refuse the file because its real place is outside the wire. When a command fails
  saying so (`escapes`, `symlink`, `outside of` and the like) and names a path behind
  a read-only link, the hook names the `xt own --deep <folder>` that makes the folder
  real. The session-start message says the same in a clause.
- **Text for agents:** the guide no longer says both that Cargo builds into the wire's
  own `target` and that warm builds keep their output in the slot: it says which
  applies when, and how to get a built file out. It says that a program which refuses
  a file it reaches through a link needs `xt own --deep <folder>`, not a command that
  writes into the linked folder, and that `xt build` is run with nothing piped after it.
- **Smaller:** `xt wire new --from wire/<name>` records the wire by its name, so
  `xt status` shows the new wire under it as it does for `--from <name>`. The
  `.sha256` file of a release ends with a line feed alone, so `sha256sum -c` accepts it.

## 0.6.1

- **No more flashing windows:** on Windows, xt running with no console (the
  `wire drop --when-free` watcher, the background trunk check) started Git and other
  console programs in windows of their own, which flashed up and took the focus. They
  now start without one.

## 0.6.0

Claude Code's hooks now hold the rules agents used to be asked to keep, the
instructions agents load every time are much shorter, and many fixes come from running
several agents at once. After upgrading, run `xt agents install` again in each
repository: the hooks and the `AGENTS.md` section changed. The search index is built
again once, on the first search.

- **Rules the hook holds, not only states:** in Claude Code, the hook refuses `git stash`,
  deleting a wire's folder by hand, the owner's set-up and housekeeping commands (unless
  `XT_OWNER=1`), stopping a process of another agent session that is still running, an
  edit aimed at the main folder from a session that works in a wire, `xt wire new`
  without a description, and `xt plug` from a wire that has none. Each refusal says what
  to do instead. The hooks now cover the PowerShell tool as well as Bash, explain a write
  refused by a read-only link also when the command failed, and say once per session to
  run Cargo's builds through `xt build`. Run `xt agents install` again to get them.
- **Shorter instructions for agents:** the section in AGENTS.md is about 2 KB and the
  session-start message a few lines; `xt agents guide` prints the details (plug's exit
  codes, builds, read-only links, removal, the MCP tools). The session-start message
  asks for the model only when it is not known.
- **Light wires:** `xt wire new --no-build-output` (`no_build_output` for the MCP tool)
  leaves out the saved build output, for work that builds nothing.
- **Removal and housekeeping:** removing a wire takes a lock of its own, so a landing's
  clean-up and `xt wire drop` no longer race; state files are written whole or not at
  all; `xt agents install` replaces the hooks of an xt that has moved since.
  `--stop-orphans` also stops a process of a session that has ended. `xt status` shows
  scratch folder sizes from the last `xt du` instead of measuring them each time.
- **Search:** a word ending in capitals (`HTTPS`, `HTTPServer`) finds what it names. The
  index is built again once, on the first search after upgrading.
- **Tasks of removed lanes land:** a lane merged into an integration wire and then
  removed used to keep its tasks at `doing` when the integration wire landed. Removal
  now remembers where a wire's unlanded work ended, so the landing that brings it
  moves those tasks, and `xt task list` says where the work is meanwhile. A landing
  no longer moves the task of a wire whose work was already on trunk.
- **Who you are, once:** xt takes Claude Code's session id and finds its transcript
  without being told. `xt whoami` accepts a model alone, and what it is told is kept
  for the program that runs the commands (Claude Code's process, say), in the main
  folder too. The reminder of what is missing is said in full once per program, then
  in one line.
- **Windows that only show a folder:** a file browser or editor (Explorer, VS Code and
  the like) that holds a folder of a wire open is shown as `OPEN IN A WINDOW`, named
  as harmless and safe to close, and never offered to `--stop-orphans`.
- **`xt du` adds up:** it lists the tool caches and scratch folders, and on a volume of
  its own says where all its used space goes: owned by the folders listed, shared by
  several and owned by none, other folders on the volume, and the rest (mostly the
  volume's own records).
- **Reliability and speed across multi-agent runs:** fixed a pipe-buffer deadlock in
  `git_stdin`; fixed Windows `\n`-prefixed path unescaping and relative path keying in
  the shared Rust compile cache, batched its SQLite updates and guarded DDL behind
  `user_version`; closed `OpenProcess` handles in the open-file scan, added cancellation
  for abandoned helper threads, and prevented `--stop-orphans` from stopping other
  sessions or interactive terminals; switched bases to OS file locks, protected them
  before publishing, and fixed LFS pointer checkout during base creation; fixed search
  index wire diffs (`merge-base..head`), post-ingest scope commits, acronym splitting,
  and indexed symbol lookups; kept one build slot per plug/trunk-check run (recording
  timings for queue ETAs), released build slots before global housekeeping, batched
  `xt task import` into one commit, and fixed MCP identity/path handling and
  per-connection status rule repetition.

## 0.5.0

The first public preview, for Windows.

- **What a landing proved:** a landing names the changed files that no limited check
  covered. A wire can carry its own checks (`xt wire checks`, `xt plug --check`),
  which run beside the repository's. `--retries` tells a flaky check from a failing
  one, and every failure shows that check's history. `--evidence` and `xt evidence`
  keep files such as screenshots and reports with a landing.
- **Safer removal:** the keep list has a size limit (`xt init --keep-limit-gb`, and
  `--allow-large-keep` to pass it). The dry run of `xt wire drop` lists every link it
  will unlink without following. `xt scratch` records folders outside a wire that hold
  its output, and `wire drop` asks about them (`--scratch keep|delete`).
- **Lanes:** `xt status` shows lanes under the wire they came from, and
  `xt wire drop --group` removes a wire with its lanes. A landing moves the tasks of
  the lanes it holds to `landed`, and closes tasks at 100%.
- **New wires:** `xt init --seed` clones ignored files such as `.env` from the main
  folder into every new wire. New wires and bases fill in Git LFS pointer files where
  Git LFS is installed, and name any left.
- **Builds:** `xt build --repo` runs from outside the repository. `--exclusive` reports
  how busy the rest of the machine was meanwhile. Build times are kept and used for
  the queue's estimates.
- **Who is using a wire:** `wire drop` names the agent session of each process that
  uses the wire.
- **Notes** record the trunk commit and the paths they mention, and `xt note show`
  marks an entry possibly stale once trunk changes those paths.
- **MCP:** the server remembers the model, session and transcript a connection gave
  once. New tools: `wire_checks`, `scratch_add`, `evidence_add`.
- `xt status` shows owned bytes from the last `xt du` instead of measuring, and names
  the largest wires when the volume is low.
- **Short path names:** a folder named by its 8.3 short name (as `TEMP` is for a user
  whose name is long, `C:\Users\RUNNER~1\...`) is now matched to its long name, so
  wires under it are seen as in use, landed wires are removed, and Crosstalk's own
  worktrees are not mistaken for other ones.
- **Rust 1.100's build folders:** Cargo 1.100 lays out `target` without a `deps`
  folder, and trimming build data found nothing to trim there. It now finds them.
  Test programs replaced by newer builds are not yet removed in that layout.
- The README is now a short introduction; everything else is in
  [the guide](docs/guide.md).

Run `xt agents install` again in each repository after upgrading.

## 0.4.x

Shared Rust compile cache (`xt init --rust-cache`), warm builds in fixed build-slot
folders (`--warm-builds`), housekeeping of build data, authorship on every wire, note,
task and plug (`xt whoami`).

## 0.3.x

Faster commands, package caches on the volume, Antigravity support, the `xt web` page,
checks limited to paths (`--check-when`), and plugs that rebuild only what changed.

## 0.2.0

Plugs land on a fixed trunk branch; `xt unlock`.

## 0.1.0

Copy-on-write wires, the plug queue with checks, build slots, locks, checkpoints,
notes, tasks, search, Claude Code hooks and the MCP server.
