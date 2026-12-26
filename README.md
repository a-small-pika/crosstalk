# Crosstalk

**Run many AI coding agents on one Git repository at once, without them stepping on
each other, filling your disk, or landing untested work.**

[![CI](https://github.com/a-small-pika/crosstalk/actions/workflows/ci.yml/badge.svg)](https://github.com/a-small-pika/crosstalk/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platform: Windows](https://img.shields.io/badge/platform-Windows-lightgrey.svg)

Crosstalk (`xt`) gives each agent a **wire**: a real Git worktree that shares disk
blocks with every other wire, made in seconds. When an agent is done it **plugs** the
wire into trunk through a queue that merges, runs your checks on the merged result, and
moves trunk only if they pass. It works with Claude Code out of the box, and with any
agent that can run a shell.

> [!WARNING]
> **Preview, Windows only.** Crosstalk is used daily on a large repository and has an
> end-to-end test suite, but it is young. Read what a command will do before running
> it on work you care about (most destructive commands have `--dry-run`), and keep
> your work committed. Linux and macOS have not been tried.

## Why

Plain `git worktree` gets you separate folders, but each one is a full checkout, a
cold build, and a merge you do by hand. On a 63,000-file Rust repository with several
agents working at once, Crosstalk measured:

| | Plain worktrees | Crosstalk |
|---|---|---|
| New worktree | minutes, about 1.8 GB | about 10 s and 260 MB (3 s when trunk has not moved far) |
| A second agent's first full build | 210 s | 73 s, from a compile cache shared by every wire |
| First rebuild after an edit in a new worktree | 191 s | 53 s, in a build folder that stays warm |
| Landing work | merged by hand, tested afterwards if at all | merged, checked on the merged result, then landed |

## How it works

```mermaid
flowchart LR
    T[(trunk)] -- "xt wire new" --> W1[wire: fix-login]
    T -- "xt wire new" --> W2[wire: new-parser]
    W1 -- "xt plug" --> Q{{plug queue:<br/>merge, run checks}}
    W2 -- "xt plug" --> Q
    Q -- "all checks pass" --> T
    Q -- "conflict or failure" --> W1
```

- **Wires** are Git worktrees on their own branches, made from a write-protected
  **base** of trunk's files. On a ReFS Dev Drive their files are block clones and
  hard links of the base, so a wire costs almost nothing until it changes something.
  Very large folders can be linked whole.
- **The plug queue** lands one wire at a time. It merges inside Git's object store,
  brings a gate lane kept at a fixed path to the merged commit, writing only what
  differs, runs the checks there, quickest first, with warm build output, and moves
  trunk only if they all pass. A conflict or
  failure leaves trunk untouched and tells the agent what to do.
- **Shared state** lives in the repository's own `.git`: notes and tasks that every
  agent can read and write, checkpoints of uncommitted work, and a record of every
  landing.

## Features

- **Cheap, fast worktrees** on a ReFS Dev Drive, which `xt volume create` makes in a
  file. Without one, Crosstalk still works and each wire is a plain copy.
- **Checked landings:** checks with time limits, checks limited to the paths they
  cover, per-wire extra checks, retries to tell flaky checks from failing ones,
  evidence of what was verified by hand, and a report of what each landing did and
  did not test.
- **Build sharing for Rust:** a shared compile cache, one saved Cargo target
  for private build clones on ReFS, and build slots so
  agents take turns instead of all compiling at once. Short builds can use idle
  slots while a benchmark waits. Once it starts, it holds every slot.
- **Shared disk budget** for builds and checks. Crosstalk learns how much space
  commands use and tries to reclaim idle build data before concurrent work fills
  the wires' volume.
- **Coordination:** shared notes, tasks with owners and progress, named locks, and a
  search across trunk, every wire and the notes that answers in milliseconds.
- **Safety nets:** automatic checkpoints of uncommitted work, removal that never
  follows links and refuses while anything uses a wire, and a keep list for files
  worth saving.
- **Agent integration:** Claude Code hooks (worktrees, session-start instructions,
  automatic `xt own` before edits, checkpoints after them), an MCP server, and a
  section for `AGENTS.md`. An Antigravity plugin starts the MCP server there.

## Requirements

- **Windows 11.** A ReFS Dev Drive needs a Windows 11 build that has Dev Drive, and
  administrator rights once to create it.
- **Git** 2.38 or newer, on `PATH`.
- **An agent:** Claude Code for the full integration, or anything that can run a
  shell. Codex, Gemini CLI and opencode have not been tried.

## Install

Install (or upgrade in place) from the [latest GitHub release](https://github.com/a-small-pika/crosstalk/releases) with PowerShell:

```powershell
irm https://raw.githubusercontent.com/a-small-pika/crosstalk/main/install.ps1 | iex
```

It downloads the Windows release archive, verifies its SHA-256 checksum, installs `xt.exe` into `%USERPROFILE%\.local\bin` using rename-and-replace (safe while wires and MCP servers are running), and refreshes hooks in the current repository if present.

Or download `xt.exe` manually from [releases](https://github.com/a-small-pika/crosstalk/releases), or build from source with a recent stable Rust:

```powershell
cargo install --locked --git https://github.com/a-small-pika/crosstalk xt
```

Check that it is found:

```powershell
xt --version
```

`xt status` and `xt doctor` automatically check GitHub releases in the background (at most once every 6 hours, non-blocking, opt-out via `XT_NO_UPDATE_CHECK=1`) and report when a newer version is available. Upgrade any existing installation in place—updating `xt.exe`, installed integrations and unchanged copies in existing wires—with:

```powershell
xt update
```

Use `xt update --check` to check GitHub immediately without installing, or `xt update --tag v0.15.0` to install or roll back to a specific GitHub release tag.

## Quickstart

In a repository you want several agents to work in:

```powershell
xt volume create --file C:\Crosstalk-volume\crosstalk.vhdx --size-gb 100 --letter X
```

```powershell
xt init --wires-root X:\myrepo\w --xt-dir X:\myrepo\xt --link-auto --volume-file C:\Crosstalk-volume\crosstalk.vhdx --check "cargo test"
```

```powershell
xt agents install
```

```powershell
claude -w fix-login
```

1. The first command makes the shared volume, once per machine. It asks for
   administrator rights, creates one new virtual disk file, and touches no existing
   disk. `--dry-run` shows its steps first.
2. The second sets up the repository: where wires go, and the check every landing
   must pass. Run it again later to change only the options you give.
3. The third connects Claude Code through hooks in `.claude/settings.local.json`.
4. The last starts Claude Code in a new wire. The agent is told the rules, works and
   commits there, and runs `xt plug` to land.

Without Claude Code, make a wire by hand and work in the folder it prints:

```powershell
xt wire new fix-login --description "Fix the login form so a wrong password shows an error instead of a blank page"
```

## Everyday commands

| Command | What it does |
|---|---|
| `xt wire new <name>` | Makes a wire and prints its folder |
| `xt plug` | Lands the current wire: merge, check, move trunk, remove the wire. `--dry-run` says what it would check |
| `xt plug --queue` | Shows plugs in order, current checks and estimated starts. Add `-i` for live progress |
| `xt sync` | Merges the latest trunk into the current wire |
| `xt own <path>` | Makes a protected path in a wire writable. `--like <wire or commit>`: all that it changed |
| `xt status` | Shows where you are, what your wire needs and which wires have work. `--all` shows every wire in full |
| `xt build -- <command>` | Runs a heavy command in a build slot |
| `xt build --queue` | Shows running jobs, upcoming turns, estimated waits and when to come back |
| `xt build --short 30s -- <command>` | Gives a probe a hard timeout. Bare `--short` means 10 seconds, maximum 60 |
| `xt wire new <name> --no-seed --background` | Keeps saved builds, defers assets and returns immediately. Use `xt wire wait <name>` before editing |
| `xt wire seed --group editor` | Adds a group defined by the owner with `xt init --seed-group editor=PATH` |
| `xt plug --group <wire>` | Checks and lands a combined candidate. `--cancel` takes back your own plug, waiting or running |
| `xt build --queue --explain` | Explains admission and backfill. Use `--estimate` for a runtime hint or `--gpu` for a shared GPU |
| `xt metrics --replay` | Summarizes local waits, wire setup and gate timings with a FIFO simulation |
| `xt artifact verify <file> <file>` | Verifies related outputs taken from one build against their hashes and Git inputs |
| `xt build --heavy -- <command>` | Counts a script as a compiler job. Cargo compiles count automatically |
| `xt build --low-contention -- <command>` | Avoids other heavy jobs while allowing light work |
| `xt build --take <path> -- cargo build` | Stages requested artifacts together. Use `--replace` for disposable output folders |
| `xt wire drop <name> --dry-run --verbose` | Shows all links and checks for work to keep |
| `xt build --with <path> -- <command>` | Lends the build folder an ignored file or folder for one build |
| `xt build --exclusive -- <command>` | Holds every slot for a benchmark and reports outside CPU use. Add `--quiet-before 3s` to sample first |
| `xt note add <topic> "<text>"` | Leaves a note for other agents |
| `xt task list` | Shows the shared tasks |
| `xt task claim <id>` | Claims a task. Use `--takeover` only for an agreed handoff of an open assignment |
| `xt search <words>` | Searches trunk, every wire and the notes |
| `xt doctor` | Explains the set-up and anything limiting it |
| `xt -i` | Shows wires, tasks, notes, feedback, builds and landings as views for people, with the keys or the mouse |
| `xt gc --landed` | Cleans up landed wires and leftovers |

`xt plug` exits with 0 when the work landed, 2 on a merge conflict (run `xt sync`,
resolve, commit, plug again) and 3 when a check failed (fix, commit, plug again). The
[command reference](docs/guide.md#command-reference) lists every command and option.

MCP clients are shown a short list of the tools agents use most, such as `status`,
`build` and `plug`, and pass any other command to `xt_cli`. `xt mcp --all-tools` lists
a tool for every command. A slow
`wire_new` or `plug` can return a job ID with `background: true`. Read the job
with `job` on any connection, or with `xt job <id>`: it says whether it still
runs, finished or was interrupted, also after the connection is lost. For another interrupted write, reconnect and use `health` with
the original wire and clean `preview.head` to check whether trunk contains the
work before retrying.
The build queue groups cleanup slots and shows when `--take` succeeded. Connect
only trusted clients, since MCP can run programs as the server account.
Owner operations require an owner-enabled server.

For MCP clients, set `dry_run: true` when previewing a plug with `with` or
`run_checks`. Read `isError` and `structuredContent.state` before continuing.
Only `landed` means that the call advanced trunk. A wire creation that reports
`incomplete` returns the folder to inspect before retrying.
See the [MCP result reference](docs/guide.md#mcp-server).

## Keeping storage bounded

With block sharing, `xt init --single-target on` is the default. Each warm
build starts from the saved Cargo output when available and releases its
private target when done. Use `xt build --take target/debug/app.exe -- cargo build`
to keep a binary. `--single-target off` retains per-slot incremental builds.

With a cache folder configured, commands and hooked sessions get private
temporary folders. Store results you need outside TEMP. Refresh existing hooks
with `xt agents install --refresh` and start a new session. Untracked temp folders
stay intact by default. For GameMaker playtests an owner can set
`xt init --playtest-project C:\Games\Demo\Demo.yyp`. Crosstalk saves named
results to `playtest-results` under the cache before owned TEMP expires.
Periodic cleanup and `xt gc` can trim byte-identical inputs in idle legacy
mirrors. See [playtest retention](docs/guide.md#playtest-retention) for
the layout and safeguards. `xt du` lists large temp folders separately.

For repeated Rust checks use `xt build --here -- cargo check` in a short-lived
wire. Disposable clones normally turn off incremental writes. The persistent
gate and in-place builds keep the project's settings. Admission samples peak
growth and slows concurrent compiles under disk pressure. A landing reserves
space for the largest expected peak across its sequential checks, including
output left by earlier checks. The aggregate
limit covers managed TEMP, caches and build targets together. Idle cleanup
retires obsolete slots conservatively, preserving unrecognized files.

Windows owners can opt into [startup and idle compaction](https://github.com/a-small-pika/crosstalk/blob/main/docs/guide.md#windows-startup-compaction).
The release zip includes the PowerShell installer under `maintenance`.
It starts at boot and coordinates new work with Crosstalk. It never forces a dismount.

An owner can leave `xt volume compact --watch` running in an elevated
terminal outside the drive for recurring maintenance, or run
`xt volume compact --queue` to request a quiet window. The owner leaves
the command running outside the volume. Growth can wait in the same queue
with `xt volume grow --size-gb 300 --queue`. Agents see the request in
`xt status`. Existing work finishes while new work waits for up to ten
minutes per hourly window. `xt volume status` separates host allocation
from usage inside the volume.

Run `xt du` for unique usage and host space. Whole-drive scans are limited
to dedicated virtual disks configured with `--volume-file`. Inspect `xt gc --dry-run`
for ordinary cleanup or `xt gc --dry-run --reclaim` for idle Cargo caches.
Set `--storage-limit-gb` and `--slot-limit-gb` with `xt init`. For large
generated results, use `xt build --scratch NAME -- <command>` and write to
`XT_SCRATCH`. Review the folders with `xt scratch list`.

For a cold rebuild, a person can run `xt purge` from the main checkout.
Review `xt purge --dry-run` first. It preserves in-progress wires. Read
[cleanup and safeguards](docs/guide.md#clean-up) before using it.

## Documentation

The [guide](docs/guide.md) covers everything in detail:

- [Setting up, step by step](docs/guide.md#step-by-step)
- [Folder kinds](docs/guide.md#folder-kinds) and
  [making files editable](docs/guide.md#making-files-editable-xt-own)
- [The plug queue](docs/guide.md#the-plug-queue) and
  [trunk checks](docs/guide.md#trunk-checks)
- [Build slots and locks](docs/guide.md#build-slots-and-named-locks),
  [warm builds](docs/guide.md#warm-builds) and
  [the shared compile cache](docs/guide.md#the-shared-compile-cache)
- [Notes](docs/guide.md#shared-notes), [tasks](docs/guide.md#tasks) and
  [search](docs/guide.md#search-across-everything)
- [Claude Code integration](docs/guide.md#claude-code-integration) and
  [the MCP server](docs/guide.md#mcp-server)
- [The shared volume](docs/guide.md#the-shared-volume) and
  [clean-up](docs/guide.md#clean-up)
- [Where things live](docs/guide.md#where-things-live),
  [limits](docs/guide.md#limits) and
  [removing Crosstalk](docs/guide.md#removing-crosstalk-from-a-repository)

The [changelog](CHANGELOG.md) lists what changed in each version.

## Limitations

- Windows only so far, and block sharing needs a ReFS Dev Drive.
- Checks run agent-written code with your privileges. Crosstalk is not a sandbox.
- Plugs land one at a time; compatible plugs are not batched.
- A program that writes into a linked folder fails until `xt own` (or
  `xt init --own`) makes that path real.
- Nothing stops a direct commit in the main folder; such commits are merged and
  checked with the next plug.

The [full list](docs/guide.md#limits) is in the guide.

## Building from source

```powershell
cargo build --release
```

```powershell
cargo test --release
```

The tests build small repositories in the temporary folder and drive the real program
against them. They need Git on `PATH` and take a few minutes. Set `XT_TRACE=1` before
any command to see every Git call and step with its time.

## Contributing

Issues and pull requests are welcome. Crosstalk is early, so for anything larger than
a fix, open an issue first to talk it over. `AGENTS.md` describes the code for agents
(and people) working on Crosstalk itself, including which texts agents read and must
be kept in step with the commands.

## License

Crosstalk is licensed under the [MIT License](LICENSE). Unless you say otherwise, any
contribution you submit for inclusion in Crosstalk is licensed the same way.
