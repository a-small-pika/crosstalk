# Crosstalk guide

Everything Crosstalk does, in detail. The [README](../README.md) has the short
version and a quickstart.

## Contents

1. [Step by step](#step-by-step)
2. [Features](#features)
3. [Command reference](#command-reference)
4. [Where things live](#where-things-live)
5. [Limits](#limits)
6. [Removing Crosstalk from a repository](#removing-crosstalk-from-a-repository)

## Step by step

### 1. Install or upgrade `xt`

Install (or upgrade in place) from the latest GitHub release with PowerShell:

```powershell
irm https://raw.githubusercontent.com/a-small-pika/crosstalk/main/install.ps1 | iex
```

Or download `xt.exe` from the latest release into a folder on your `PATH` (such as
`%USERPROFILE%\.local\bin`), or build it from a clone with a recent stable Rust:

```powershell
cargo build --release
```

```powershell
Copy-Item target\release\xt.exe $HOME\.local\bin\xt.exe
```

`xt --version` checks it is found. `xt status` and `xt doctor` automatically check
GitHub releases in the background (cached for 6 hours, non-blocking, opt-out with
`XT_NO_UPDATE_CHECK=1`) and let you know when a newer release is available.

To upgrade in place without losing work or leaving existing wires on an older version:

```powershell
xt update
```

`xt update` downloads the newest GitHub release (or a specific release tag with
`--tag vX.Y.Z`, or a local build with `--from target\release\xt.exe`), verifies its
SHA-256 checksum, replaces `xt.exe` via rename-and-replace so running MCP servers are
never interrupted, and automatically refreshes hooks, MCP configs, `AGENTS.md`, the Rust
cache wrapper, and every existing wire's `.claude/settings.local.json` in place
(`--no-sync` skips the repository refresh). `xt update --check` checks GitHub without
installing. Windows updates use a clean Windows PowerShell module path even
when launched from PowerShell 7. The archive must contain exactly one `xt.exe`
whose reported version matches the release tag. Existing MCP hosts need to
reconnect to load the new binary.

### 2. Create the shared volume (Windows, once per machine)

```powershell
xt volume create --file C:\Crosstalk-volume\crosstalk.vhdx --size-gb 100 --letter X
```

`xt` asks Windows for administrator rights (approve the prompt), then creates one new
virtual disk file and formats only that as a ReFS Dev Drive. It refuses if the file or
the drive letter already exists, and touches no existing disk. Add `--dry-run` to see
the exact steps first, and `--fixed` to reserve the whole size at once instead of
growing as used.

### 3. Set up the repository (once per repository)

In the repository's main folder:

```powershell
xt init --wires-root X:\myrepo\w --xt-dir X:\myrepo\xt --link-auto --volume-file C:\Crosstalk-volume\crosstalk.vhdx --check "cargo test"
```

| Option | Meaning |
|---|---|
| `--wires-root`, `--xt-dir` | Where wires and Crosstalk's own folders go. Put both on the Dev Drive. Left out, wires go in `.claude/worktrees` and the rest beside the repository |
| `--link-auto` | Picks a kind for each top-level folder from its size and Git history (see [Folder kinds](#folder-kinds)) |
| `--volume-file` | The virtual disk file. `xt` re-attaches it when it is missing, as after a reboot |
| `--check` | A command every plug must pass. Repeat it for more. Giving it again replaces the list |
| `--check-when "<paths>" "<command>"` | A check that runs only when a plug changes files under the paths, which are separated by commas. Repeat it for more. See [The plug queue](#the-plug-queue) |
| `--own "<path>"` | A path programs write to inside a linked folder, made real in every new wire. Repeat it for more; `none` clears the list. See [Making files editable](#making-files-editable-xt-own) |
| `--check-timeout` | Seconds one check may run before it is stopped. Default 1800 |
| `--build-lease` | How long a build without `--max-hold` may hold a build slot when its command has no history, as `90m` or `2h` (the default); `off` turns leases off. A command with history gets three times its usual time and 10 minutes more, at least 30 minutes |
| `--build-slots` | How many heavy builds may run at once. Default: one per 16 CPU cores |
| `--trunk-branch` | The branch plugs land on. Default: the branch the main folder is on when you first run `xt init` |
| `--drop-after-plug on\|off` | Remove each wire once it has landed (default for new repositories), or keep it. See [The plug queue](#the-plug-queue) |
| `--trunk-check "<command>"` | A slower check run against trunk itself by `xt check`, such as a release build. `--trunk-check-every <n>` runs them after every n landings. See [Trunk checks](#trunk-checks) |
| `--rust-cache on\|off` | Compile Rust through a cache shared by every wire. On by default where the volume shares blocks. See [The shared compile cache](#the-shared-compile-cache) |
| `--warm-builds on\|off` | Run `xt build -- cargo ...` from a wire in its build slot's own folder, which stays warm. On by default where the volume shares blocks. See [Warm builds](#warm-builds) |
| `--incremental off\|on\|default`, `--sccache on\|off` | How wires build. See [Build sharing for Cargo](#build-sharing-for-cargo) |
| `--feedback on\|off` | Let agents write down what to improve in Crosstalk, for you to pass on. Off by default. See [Feedback from agents](#feedback-from-agents) |
| `--keep-goldens <n>`, `--kept-days <n>`, `--min-free-gb <n>` | Saved build outputs kept per kind (default 1), days kept files stay (default 14), and the free space below which `xt status` warns and builds give back room from build data |

Running `xt init` again changes only the options you give. `xt doctor` then tells you
whether wires share disk space, and why not if they do not.

### 4. Connect your agents (once per repository)

```powershell
xt agents install
```

This writes Claude Code hooks to `.claude/settings.local.json`. `xt agents print` shows
them without writing anything. Options:

- `--shared` writes to `.claude/settings.json`, which you can commit for a team.
- `--mcp` also adds an MCP server to `.mcp.json`, for agents whose shell is sandboxed.
- `--antigravity` also adds an Antigravity plugin, `.agents/plugins/crosstalk/`, that
  starts the same MCP server there. Antigravity reads `AGENTS.md`, so add
  `--instructions` too. Once the plugin exists, every later install updates it.
- `--instructions` also adds a section to `AGENTS.md`, for agents without hooks. Once
  that section exists, every later `xt agents install` brings it up to date and leaves
  the rest of the file alone. `xt doctor` says when it is out of date, and
  `xt agents instructions` prints the current text.

You do not have to commit `AGENTS.md`, `.mcp.json` or the Antigravity plugin for wires
to have them. When the main folder holds one and Git does not track it, every new wire
gets a copy,
and `xt agents install` (and `xt agents install --refresh`) brings the copies and
`.claude/settings.local.json` hooks in every existing wire up to date in place without
touching tracked or uncommitted work. Each wire keeps hashes of installed copies
in its private Git directory. Refresh preserves and reports a differing file if the
wire edited it or its previous contents are unknown. For older wires without hashes,
an exact match with the previous managed instructions also permits the upgrade.
Refresh skips wires being removed. An existing Claude settings file alone does
not enable Crosstalk hooks on refresh. New wires copy local settings only when
Git ignores that path in the wire. So that a copy
never shows up as uncommitted work, the file's name is added to the repository's
`.git/info/exclude`, which also hides it from `git status` in the main folder. To
commit one later, use `git add -f`; a tracked file is left to Git.

`xt update` replaces `xt.exe` in place and runs `xt agents install --refresh`
automatically when invoked inside a Crosstalk repository, so existing wires pick up new
hooks and instructions immediately; restart any long-running MCP servers so they pick up
the new binary too.

### 5. Work

With Claude Code, start a session in a worktree:

```powershell
claude -w fix-login
```

Claude Code asks Crosstalk for the worktree, gets a wire, and is told the rules at
session start. Asking Claude to "work in a worktree", and subagents that use worktree
isolation, go the same way.

With any other agent, or by hand:

```powershell
xt wire new fix-login --description "Fix the login form so a wrong password shows an error instead of a blank page"
```

It prints the folder to work in. Commit there as usual. The description, 8 to 32
words, says what the wire is for; a wire made without one (as Claude Code's are)
gets one later with `xt wire describe "<description>"` from inside it.

### 6. Land the work

Inside the wire, after committing:

```powershell
xt plug
```

| Result | What happened | What to do |
|---|---|---|
| Landed | Merged onto trunk, checks passed, main folder updated. The wire is removed, or, while a session is still in it, removed as soon as nothing uses it | Start the next piece of work in a new wire. `xt plug --keep-wire` keeps this one |
| Conflict (exit code 2) | The merge needs a decision; trunk is untouched | `xt sync`, resolve, commit, `xt plug` |
| Check failed (exit code 3) | A check failed or ran too long; trunk is untouched | Fix, commit, `xt plug`. The log path is printed |

### 7. Keep an eye on it, and clean up

```powershell
xt status
```

```powershell
xt gc --landed
```

`xt status` lists the wires, marks the ones that have landed, and names what holds a
wire that is in use. `xt gc --landed` removes wires whose work is on trunk, plus
anything a crashed process left behind.

## Features

### Wires

A wire is a real Git worktree on its own branch (`wire/<name>`), so Git, editors and
Claude Code treat it normally. It is made from a **base**: a write-protected copy of
trunk's files that Git itself wrote once, so line endings and Git LFS content are
right. `xt wire new <name> --from <branch>` starts from another commit.

Use `--from <wire> --carry <path>` to clone an ignored input from a source wire.
Crosstalk validates the source, the requested inputs and relative path syntax before
creating the new wire. If copying or making files editable fails later, the error
names the existing wire. Inspect it before continuing or dropping it to start over.
A corrected request can reuse the name after a validation failure.

Making a wire in a large repository takes a while: in one with 65,000 tracked files
and 35,000 seeded ones, about 45 to 55 s, most of it cloning the seed list's files.
`xt wire new` says where the wire goes at once, then each stage as it ends, with its
time, on stderr. Until it is done, `xt whoami` in the new folder names the wire, and
`xt status` says it is being made; a wire whose maker stopped half way is named there
too, with `xt wire drop <name>` to remove it. `xt wire new <name> --light` is the
quickest: it leaves out both the saved build output and the seed list's files.
`xt build` loses nothing by it, since build slots have the seed list's files of their
own, and `xt wire seed` brings them into the wire later if it needs them itself.

A wire is for one piece of work, and says what that is: `--description` with 8 to 32
words at `xt wire new`, or `xt wire describe "<description>"` later. A description
outside that length is refused. A wire made without one is recorded as not
described, and the session note asks its agent for one. `xt wire list` and the
[page of notes and tasks](#a-page-of-notes-tasks-and-wires) show them.

Where the repository uses Git LFS, each new base fills in the contents of its LFS
pointer files when Git LFS is installed, and a new wire fills in any it still has, so
files Git LFS tracks are real contents in a wire, cloned from the base like any other.
Pointer files that are left (Git LFS missing, or contents not fetched) are named by
`xt wire new` and `xt doctor`, with what to run.

#### Choosing inputs and waiting for a wire

```powershell
xt init --seed tools/manual/node_modules --seed-group manual=tools/manual/node_modules
xt wire new docs-build --no-seed --background
xt wire wait docs-build
xt wire seed --wire docs-build --group manual
```

The first line is for a new setup. In an existing repository, `--seed` replaces
the list, so use `--add-seed` to extend it or just `--seed-group NAME=PATTERN`
for a pattern already present. Repeated flags append members without replacing existing entries or adding duplicates.
`--seed-group NAME=none` removes the group. `xt init --show` lists definitions.
`xt wire new <name> --seed-group NAME` accepts multiple groups. `--no-seed`
retains saved build output. `--light` skips both. Full seeding is the default.
`xt wire seed --path PATTERN` selects an existing configured path or pattern.
Hydration preserves existing files. Warm slots, gate lanes and trunk checks
continue to receive the full set. Full status shows group coverage and changed
seed inputs. A present folder does not prove that every dependency exists.

`--background` starts a separate process. `xt status` shows setup stages.
`xt wire wait <name>` waits for creation, carry and ownership changes, and
reports a worker error instead of assuming a visible folder is ready.
`xt build --with PATH` copies an ignored file or folder into the build folder for one
build, from this wire or else from the main folder, and removes it afterwards. It is for
an input that one test needs and that does not belong on the seed list. What it copies is
plain files, also where the wire's own are links.

`xt build --require-input PATH` checks a relative path before queueing and again
in a warm folder when used. Repeat it for all required assets. It checks
existence only. Missing paths suggest matching configured groups.

#### Files Git ignores: the seed list

A wire holds what Git tracks, plus saved build output. Files Git ignores that a build
or test needs (licensed assets that may not be committed, a generated bundle, local
settings) come from the main folder into every new wire through the seed list: the
keep list in reverse.

```powershell
xt init --seed "samples/demo/datafiles" --seed "local.cfg"
```

Each `--seed` names a file or a folder, with `*` and `**` as for the keep list.
`--seed` replaces the list (`--seed none` clears it); `--add-seed "<path>"` and
`--remove-seed "<path>"` change one item while keeping the rest. Only files Git
ignores are brought, never tracked ones.

- **Clones, made once.** Where the main folder can share blocks with the wires, the
  files are cloned straight from it. Where it cannot (on Windows, the main folder on
  NTFS and the wires on a Dev Drive), one copy is kept on the wires' volume, beside the
  bases, and every wire gets clones of that copy: gigabytes of assets cross volumes
  once, not once per wire, and take no room in the wires.
- **Kept up to date.** Each use first compares the copy with the main folder by size
  and write time: a changed or new file is copied again, and one the main folder no
  longer has is dropped. `xt wire new` says what came and what the copy took.
- **Which paths, at most every half hour.** Asking Git which paths the list finds
  takes seconds in a large repository, so it is asked at most every 30 minutes, and
  the paths found are used in between. What is in them is still compared on every
  use. Only a folder that is new in the main folder can take that long to reach new
  wires; `xt wire seed` always asks again.
- **Side by side.** The paths are cloned in parallel, and any number of wires, slots
  and lanes can be filled from the copy at once; only bringing the copy up to date
  waits for them.
- **Everywhere a build runs.** Warm build slots, the gate lane and the trunk-check
  folder get the files too, so a build or check sees what a wire sees. A linked folder
  on the way is made the wire's own first, so the base is never written.
- **Older wires.** `xt status` names the list and says when a wire lacks part of it,
  such as one made before the path was added; `xt wire seed` (in the wire, or
  `--wire <name>`) brings what is missing and leaves what the wire has alone.
- **A wire's own changes.** Seeded files are the wire's own clones: editing one changes
  nothing anywhere else. What a wire adds or changes under the list's paths is its
  work, which Git does not carry. `xt plug --dry-run` and `xt plug` name those files;
  the plug lands the commits and keeps the wire; `xt wire drop` refuses without
  `--force`. Copy what should stay into the main folder, where new wires get it.
- **Finding what is missing.** `xt doctor`, `xt wire new` and `xt wire seed` name
  Git-ignored `node_modules` folders in the main folder that are not yet on the seed
  list, with the exact `xt init --add-seed` command. `xt doctor` also names other large
  ignored folders (leaving out caches with `CACHEDIR.TAG` and names starting with `.`).
- `xt du` counts the copy as `seed copy`; `xt gc` removes it once the list is empty.

### Wires made as administrator

Git refuses a worktree whose folder, `.git` file or record in `.git\worktrees` another
account owns ("detected dubious ownership"). On Windows, what a program run as
administrator makes belongs to the Administrators group rather than to you, so a wire
or build slot made from an agent session run as administrator would be refused by all
of your ordinary sessions: nobody could commit, sync or plug it.

- **It does not happen:** an `xt` run as administrator makes what it and the programs
  it starts create belong to you, the account itself.
- **What is found is given back:** when Git refuses one of Crosstalk's own wires, build
  slots or gate lane for this, and the owner is the Administrators group, `xt` makes you
  the owner of those three places and runs the command again, saying so. A record in
  `.git\worktrees` that you may not take is made again as a copy you own. `xt doctor`
  looks at every wire and slot and does the same.
- **Anything else is named:** a wire that another account owns is shown in `xt status`
  as `GIT REFUSES IT`, with the account and the `icacls` command that gives it back,
  run as that account or as administrator. Only places Crosstalk manages, and only from
  the Administrators group, are ever given back: Git's check is there to stop a
  repository another account planted from running its programs as you.

### Who wrote it

Every wire, note entry, task change and plug is signed with the wire it came from
and the agent behind it: its model, its conversation's session id and where that
conversation's transcript is, so that a reader can go back to the conversation.

- Give them once per session:
  `xt whoami --model <model-id> --session <session-id> --transcript <transcript-path>`,
  or any of them: a model alone is accepted. They are kept for that session id, so
  later commands need only the session id. They are also kept for the program that
  ran the command, past the shells in between (Claude Code's own process, an
  editor, a terminal): a later command it runs that is given no session at all is
  signed with them, in the main folder as in a wire, so a tool with no hooks, whose
  every command starts afresh, says who it is once. Told in a wire, they are kept for
  that wire too, for a command whose program cannot be told. A session that gives its
  own id is never taken for another's. Removing the wire forgets what was kept for it.
- Or give `--model`, `--session` and `--transcript` to any command, or set
  `XT_MODEL`, `XT_SESSION` and `XT_TRANSCRIPT`.
- Claude Code gives the commands it runs its session id (`CLAUDE_CODE_SESSION_ID`);
  xt takes that, and finds the session's transcript among Claude Code's projects.
  Its session-start hook also sets `XT_SESSION` and `XT_TRANSCRIPT` for the session's
  shell, `XT_MODEL` when Claude Code names the model, and keeps them for Claude
  Code's process.
- A subagent sharing its parent's session id does not overwrite the parent's model or
  transcript: when `xt whoami` is run inside a wire with a different model or
  transcript than the session already keeps (without passing `--session`), it keeps the
  override for that wire alone, and subsequent commands in that wire prefer its
  wire-scoped identity over the parent process's saved identity while still inheriting
  any missing fields. Creating a wire with a known identity also seeds that wire for
  fresh shells started inside it, and `xt whoami --env` prints `XT_MODEL=...`,
  `XT_SESSION=...`, and `XT_TRANSCRIPT=...` lines for spawning subshells or workers.
  Claude Code hooks prefer `agent_transcript_path` when
  present, and `XT_AGENT_ID` / `CLAUDE_AGENT_ID` resolves a subagent transcript under
  `<session>/subagents/` beside the parent transcript when present.
- MCP tools that write take `model`, `session` and `transcript`; the client's own
  name stands in for a model nobody gave.
- What is missing is recorded as `not given`, and the command says how to give it:
  in full the first time for a program, in one line after that. `xt whoami` shows
  what would be recorded.

### Folder kinds

Creating one entry per file is what makes a worktree slow, so a wire does not hold
everything itself. `xt init --link-auto` picks a kind per top-level folder:

| Kind | Chosen when | Behaviour |
|---|---|---|
| **Folder link** | Over 5,000 files | One link to the base. Fastest. Claude Code's Edit, Glob and `ls` do not look inside until `xt own` |
| **Real** | At least 10% of the last 400 commits touch it | Writable clones |
| **Hard links** | Everything else | Ordinary paths every tool reads and searches. A file becomes writable through `xt own`, or with no step when Claude edits it |

Files at the top level are always real, because tools rewrite lockfiles in place. To
choose yourself: `--link <folder>` (repeatable), `--link-all`, `--hardlink`,
`--real <folder>` (repeatable). `xt wire new` names the linked folders and the
folders whose files are hard links, and says that both are read-only until owned.

### Shared disk space

On a ReFS Dev Drive, files a wire does hold share disk blocks with the base until
they change. Hard links and folder links cost no data at all. Files under 4 KB are
copied, because sharing them costs more than it saves.

### Making files editable: `xt own`

`xt own <path>` turns a protected path into a private, writable one. `--deep` does a
whole folder. When you already know which read-only path a new wire will edit, pass
`--own <path>` (repeatable) on `xt wire new` (or `own` on MCP `wire_new`) to make it
editable upfront. `xt own --for <ref>` prepares everything a merge, cherry-pick, rebase or
checkout of `<ref>` would write. `xt own --like <wire or commit>` makes everything that
an earlier piece of work changed editable, also when its wire has landed and is gone: the
one step to take before running the same generator again. A refused edit, "Permission denied" or "Access is
denied" inside a wire means `xt own` is needed. In Claude Code, the hook does this
before a `git cherry-pick`, `merge`, `rebase`, `revert`, `checkout`, `switch`, `reset`
or `restore` runs in a wire with linked folders; when Git still stops half way on a
file it cannot unlink, the hook says how to abort and what to own.

Claude Code's Edit and Write tools do this by themselves. A program does not: a test
that writes its output beside its input in a linked folder is refused, and its error
does not say why. For paths like that, tell Crosstalk once:

```powershell
xt init --own "projects/*/.cache"
```

A program that follows links can also refuse to read a file it reaches through one,
because the file's real place is outside the wire: a loader that checks that a path
stays inside its folder, for one. `xt own --deep <folder>` makes that folder real in
the wire; `xt init --own "<folder>/**"` does it for every new wire.

Every new wire, and the scratch worktree a plug runs its checks in, then has those
paths as real folders. `*` stands for every folder at that place, so the line above
makes each project's folder real and leaves what is inside it linked. End a path with
`/**` to make everything below it real too. `xt init` and `xt doctor` point out
linked folders that programs write into: they look in the main folder for files that
Git ignores inside them.

### The plug queue

Use `xt plug --dry-run --group <wire> --run-checks` to preview a combined gate.
After agreement with the participating agents, `xt plug --group <wire>` merges
the named wires in order and the current wire last. Repeat `--group` for
additional wires. Members must have clean worktrees. The repository checks
selected by the combined diff and the member checks run on one candidate.
A conflict, changed member or failed check prevents advancement. The extra
wires stay available. The initiating wire follows the normal cleanup policy.
`--with` remains a preview option.

`xt plug --cancel` takes back the plug of the current wire that this session started. One
that waits leaves the line. One that runs stops with its check, and trunk is unchanged;
if its checks have passed already, it still lands. The session must be identified.
Running gates report the process, time limit and log activity every 30 seconds.
Ninety seconds without new log bytes flags a possible stall. A check is stopped when it
has written nothing for 5 minutes and has also run for five times its usual time, and at
least 10 minutes more than that time. It then counts as failed, and the message says that
it hung. An eligible gate can take one priority turn
ahead of ordinary builds without jumping an exclusive or its fair turn.

Check reuse is off by default. Owners may repeat
`xt init --reuse-tree-check COMMAND` for configured commands whose entire
result depends only on the committed Git tree. The option replaces the
declarations. Use `none` to clear them. Only an actual passing check on a
landed tree with its original log, identical tree, config, xt version and check
definition qualifies. Retries and explicit wire checks bypass reuse. The
landing record identifies the original commit. Never enable this for a
check that uses branch history, environment, dependencies outside the tree,
generated assets, clock time, hardware or external tools that can change.

`xt plug --queue` lists live tickets in order, elapsed time, the current check
and estimated starts. Add `--json` for a script or `-i` for the Landings view.
`xt status`, `xt build --queue` and MCP `build_queue` include active plugs.
A waiting plug reports position changes and updates at least every 30 seconds
while polling. Estimates use the median of up to 15 successful plugs, excluding
time in the plug queue. Older records supply check durations. Overdue work
can leave the next start unknown.

There is no need to watch the queue: `xt plug` waits its turn and returns when it is
done. The last line of the queue view gives one figure, when to come back. Asked from a
wire that has a plug in the line, it is when that plug should be done; otherwise it is
when a plug started now would have its turn. An empty queue says that there is nothing
to wait for. `xt build --queue` ends the same way.

When earlier tickets change, a waiting plug tries their merges in the object
store and warns about likely conflicts. If the wire changed while it waited,
review the change and plug again. Every plug checks its merge against the trunk
it actually gets. The Landings detail and `landings.jsonl` show milliseconds
spent queued, preparing, waiting for a slot, running checks and landing.

`xt plug` merges the wire onto trunk in a scratch worktree, the gate lane, runs every
check there, and moves trunk only if all pass. The gate lane holds real copies of
every file, like a build slot's folder, so a check that passes under `xt build`
sees the same files in the plug; a program that refuses files reached through a link
finds none there. One plug runs at a time; others wait, and are told
which wire is plugging and which check it is on. `xt status` shows a running plug
too. Each check has a time limit. A plug that passes its checks also saves its build
output for new wires.

When a plug lands, the wire itself is brought up to the commit that landed, so it is
level with trunk and has what other agents landed in the meantime. A wire that got
new commits while its checks ran is left as it is; `xt sync` brings it up.

Then, once the queue is free for the next plug, the wire is removed, because a wire
is for one piece of work and a landed one only holds build output:

- Nothing uses it: it is removed at once, with the keep list applied and its branch
  deleted.
- A session or another process is still in it: it is marked, its build output is
  trimmed (see [Build sharing for Cargo](#build-sharing-for-cargo)), and a process of
  its own removes it as soon as nothing uses it. If that process does not survive (a
  reboot), `xt wire new`, `xt gc` and the next plug do it.
- It gets new commits or edits first: the mark is dropped and it stays.
- `xt plug --keep-wire` keeps it. `xt init --drop-after-plug off` keeps every one;
  that is how repositories set up before 0.4 behave until it is turned on.

Work that is finished but has to wait before it is plugged, for a review or a
go-ahead, can be marked: `xt wire ready "<what it waits for>"`. `xt status` then shows
the wire as `READY`, and as `READY, CHANGED SINCE` once it has new commits or
uncommitted changes. A session that starts in a marked wire is told to put its next
piece of work in a new one (`xt wire new <name> --from <wire>` builds on the marked
one). `xt wire ready --clear` takes the mark off, and a landing does too.

Trunk stands for one branch, recorded when Crosstalk is set up (`xt doctor` shows it,
`xt init --trunk-branch <name>` changes it). What the main folder has checked out
plays no part:

- **The main folder is on the trunk branch:** when a plug lands, the folder is
  fast-forwarded if that cannot overwrite anything of yours. When it cannot be, the
  landing says why: Git's own reason, the files changed both there and by trunk, and
  any program holding open a file Git had to replace. A folder Git left partly
  updated (some files already at trunk's version, the branch and index not) is found
  and said so, and files already at trunk's version are taken as they are next time.
  Until it catches up, `xt status` and the session note in the main folder start with
  `MAIN FOLDER BEHIND`, since what runs from it is old. `xt sync` in the main folder
  tries again at once; the next landing does too.
- **The main folder is on another branch, or on none:** its files and that branch are
  left alone. The trunk branch itself is moved to trunk, and the result says so.
- **Commits made directly on the trunk branch** are not trusted either. They are
  merged with the wire and checked with it; trunk moves only if the checks pass. If
  they fail, the result reports direct commits since the previous landing.
  On the first plug, path-limited checks include changes since the trunk branch
  tip recorded at setup. Without a recorded baseline, all checks run.

A set-up made before the trunk branch was recorded records it at its next plug, from
the branch the main folder is on at that moment.

A landing names the checks that were run on the merged result and how long each took,
and says that nothing else was tested. With no checks configured it says so: the
landing then only shows that the merge was clean. A green plug is exactly as strong as
the checks you configured.

A thorough check is slow, and most plugs cannot affect what it tests. Limit it to the
paths it covers, and it runs only when a plug changes a file under one of them:

```powershell
xt init --check "cargo fmt --check" --check-when "crates/**,Cargo.lock" "cargo test --workspace"
```

A path names a file, or a folder with everything in it. `*` stands for part of a
name and `**` for any number of folders. What counts is every file the merge changes
on trunk. The landing names the checks it left out, and says so plainly when no
check covered the change. When some checks are limited to paths, it also names the
changed files that none of them covered: only the checks that run on every change
(often a format or type check) looked at those. `--check` and `--check-when` together
make up the list: giving either replaces it. To change one check and keep the rest,
use `--add-check "<command>"`, `--add-check-when "<paths>" "<command>"` and
`--remove-check <number or command>`. `xt init --show` lists the checks, numbered, with
the other lists (owned, seeded and kept paths, trunk checks), and prints the whole
setup as one `xt init` command to copy and edit; it changes nothing.

A check is one command line, given to the platform's shell exactly as typed (`cmd` on
Windows, `sh` elsewhere): quotes, `&&` and pipes work as they do when you type the
line yourself, as in `--check "python -c \"import sys; sys.exit(0)\""`. Name a script
in the repository with its folder, as in `.\tools\check.cmd` or `./tools/check.sh`:
where `NoDefaultCurrentDirectoryInExePath` is set, as some agent hosts do, `cmd` does
not look in the current folder for a bare name.

Plugs run the checks shortest first, by how long each took in its recent passing runs
(the median of up to nine), and ones with no passing run yet first of all, so a quick
check that fails does so before a long build has run. `xt plug --dry-run` lists them
in that order. `xt init --check-order given` runs them in the order given instead, and
`--check-order fastest` goes back.

Keep every check self-contained. An extra test can run before a project
build and find a stale executable in the gate folder. Chain its own build
and test in one check, or use a test command that builds its own inputs.
A plug preview shows the planned order. A landing or failed check returns
`phases` with `queue_ms`, `preparation_ms`, `slot_wait_ms`, `checks_ms`,
`save_ms`, `advance_ms`, `saved_files`, `saved_bytes` and `saved_unchanged` (the files
that were already saved as they are). `xt metrics` gives the median `save_ms`. The existing
`landing_ms` includes saving and advancing. Final evidence and worktree
updates can add to total elapsed time. During copying, `xt plug --queue`
shows progress at most once every two seconds.

A change can need a check the repository does not run, such as a soak test or a
benchmark. Add it for one plug, or for every plug of the wire:

```powershell
xt plug --check "cargo test -p game --test soak"
```

```powershell
xt wire checks --add "cargo test -p game --test soak"
```

Both run beside the repository's checks on the merged result, and the landing names
them as the wire's own. `xt wire checks` lists them, and `--remove <command>` or
`--remove all` takes them away.

`xt plug --dry-run` says what a plug would do, and changes nothing: whether the wire
merges or which files conflict, which checks would run and which would be left out,
the changed files that no check limited to paths covers, any seeded paths the existing
gate lane does not have yet (which `xt plug` clones automatically before checks run),
and any Git-ignored input paths present in the wire that are not on the seed list. For
uncovered files it also names checks that earlier plugs added for themselves when they
changed files in the same folders (the first two folders of each path), newest first. It
exits with 2 on a conflict and with 1 when the wire has changes that are not committed,
as the plug itself would refuse them. With such changes, the rest of the dry run
includes them, as if they were committed, so the checks to run by hand can be chosen
before the commit; `--run-checks` runs them on that. `--check` works with it, to see the list with that
check in.

```powershell
xt plug --dry-run
```

Two wires that wait to be plugged can each merge onto trunk and still not merge, or not
pass, together. The dry run names every other wire marked ready (`xt wire ready`) that
changes some of the same files, and so does `xt status`, under each of them.

- `--with <wire>` merges that wire onto trunk first, as if it had landed before this
  one, and then this wire onto the result (repeatable, in order). It says whether they
  all merge, and when this wire conflicts only with them, not with trunk alone. The
  other wire's committed work is taken; its uncommitted changes are left out, as a plug
  of it would.
- `--run-checks` also runs the checks a plug would run on the merged result, with or
  without `--with`, in a build slot's folder, where it waits for a slot like a build.
  Every check runs, and each says whether it passed, with its log. Nothing lands.

```powershell
xt plug --dry-run --with editor-polish --run-checks
```

It exits with 3 when a check failed.

A failed check can be run again on the same merged result to tell a flaky check from
a failing one: `xt plug --retries 2`. A check that failed once still fails the plug,
and the result says whether it failed every run or only some. Every failure also says
how often that check has failed in earlier plugs and in which wires, and what that
suggests: when it passed in the plug before, the failure most likely comes from the
wire's own changes; when other wires have failed it since it last passed, it is likely
failing on trunk too. `xt doctor` lists each check that has failed.

What was verified outside the checks (a long run's log, timings before and after,
picture diffs, or a few words on what was tried by hand) can be kept with the landing
as evidence. In a wire, `xt evidence add` keeps it with the wire, and it goes with the
wire's landing when it plugs, whoever plugs it, so a wire that waits for review can
carry it:

```powershell
xt evidence add soak.log --note "played the first level, no stalls"
```

At the plug, `--evidence <file>` and `--evidence-note "<text>"` do the same, and after
a landing `--landing` names it:

```powershell
xt plug --evidence timings.csv --evidence-note "checked the menus by hand"
```

```powershell
xt evidence add review.png --landing <wire or commit>
```

The files are copied into Crosstalk's state, one folder per landed commit, so they
outlive the wire (200 MB each at most); a note is kept as a file of its own. In the
main folder, `xt evidence add` with no `--landing` adds to the last landing. `xt status`,
`xt evidence list [--all]` and the notes page point to them; in a wire, `xt evidence
list` shows what waits for its landing. Dropping a wire that never landed drops what
waited with it.

Each plug that reaches its checks is put on record: the commit that was checked,
each check with its time, whether it passed and where its log is, the checks left
out, the wire's description and who plugged it. `xt status` shows the last one, `xt status --json` carries it as
`last_plug`, and `xt doctor` shows when each configured check last ran and for how
long. `xt doctor` also says when there are no checks, when the last landing ran none,
and when all of them together took under ten seconds.

### Trunk checks

A plug proves what its checks test. A check heavy enough to build what ships, such as
a release build, would hold up every plug, and breaks that only it sees reach trunk
unnoticed. Trunk checks run against trunk itself instead:

```powershell
xt init --trunk-check "cargo build --release -p game" --trunk-check-every 10
```

- `xt check` runs them now; `--if-due` runs them only when trunk has moved since the
  last run, for a scheduled task. With `--trunk-check-every <n>`, a plug starts them
  in the background after every n landings.
- They run in a worktree of their own in Crosstalk's folder, kept between runs and
  brought up to trunk each time, so their build output stays warm. Each check waits
  for a build slot and may run for `--trunk-check-timeout` seconds (default 7200).
- Each run is recorded. `xt status` shows the last; `xt doctor` shows each check's
  last run and warns when there are none, when the last failed, or when it is older
  than `--trunk-check-max-age` hours (default 24). Each run adds an entry to the
  note `trunk-checks`, so every agent hears of a failure.
- They change nothing on trunk: a failure says trunk does not build what ships, and
  is for someone to fix in a wire.

### Staying up to date: `xt sync`

Merges the latest trunk into the wire. Used after a conflict, or to pick up other
agents' landed work. In the main folder it brings the folder up to trunk, as a
landing does, and says what stops it.

A sync also says two things that are easy to miss:

- **Work that trunk has already.** Files the wire changes, uncommitted ones included, that
  are on trunk with the same content are named with the landing that brought them. This
  happens when somebody carried work over from an old wire by hand. When it is all of
  them, nothing is left to land. `xt status` in the wire and `xt plug --dry-run` say it
  too, and a sync that Git refuses because of uncommitted changes says which of them can
  be discarded without loss.
- **Output older than its sources.** Folders named `dist`, `build` or `out` that Git
  ignores, beside or above files the merge changed, still hold what was built before. A
  test that serves one runs the old program.

### Stacking a wire on unlanded work

A wire does not have to start from trunk:

```powershell
xt wire new render-ui --from render-core
```

`--from` takes another wire's name, a branch or a commit. `xt status` shows what a
wire was started from. When the wire it was stacked on moves on, bring that in with

```powershell
xt sync --from render-core
```

which merges that wire's latest commits the way `xt sync` merges trunk, including
making linked paths writable first. Land the stack bottom-up: plug the lower wire,
then the one stacked on it.

### Shared notes

Markdown notes that live outside every wire, with full Git history. Agents use them
to hand findings to each other, and each session is told which topics exist.

```powershell
xt note add build-tips "cargo test needs --offline here"
```

`xt note list`, `xt note show <topic>` and `xt note search <words>` read them. Any
number of agents can write at once: writers take turns, and no entry is lost.

An entry that names files or folders of the repository by path records the trunk
commit it was written against and the paths it mentions. `xt note show` (and the MCP
`note_search` with a topic) adds `Possibly stale: trunk has changed ... since this
was written` after each entry whose paths trunk has changed since.

### Search across everything

`xt search <words>` looks in one go through trunk, every other worktree's changes and
the shared notes and tasks. It finds declared names (functions, types, modules,
Markdown headings), file paths, and words in files, and shows the matching lines.

It is built for the query: a search starts no other program and answers in tens of
milliseconds on a repository of 60,000 files.

```powershell
xt search texture atlas
```

```powershell
xt search decode --what symbols --in wires
```

- **Where:** `--in all` (default), `trunk`, `wires`, `notes`, or one wire's name.
- **What:** `--what all` (default), `symbols`, `files` (paths) or `text`. Declared
  names come first, since a definition is usually what was wanted.
- **Exact text:** text with punctuation in it, such as `xt search "foo::bar("`, is
  looked for exactly as typed. `--exact` does the same for any text. Capital letters
  in it make the case matter.
- **Fragments of words:** when no whole word matches, every indexed file is read for
  the text as typed, on every core, so `Nothing found` means what it says. This is
  the slower path, at a tenth to a fifth of a second.
- **Joined words** work in either spelling: `load_atlas` and `LoadAtlas` both find
  `load_texture_atlas`-style names word by word.
- **Other agents' unfinished work** is included once it has been checkpointed, which
  happens automatically after Claude's edits.
- **Linked folders** are searched too, which an agent's own search tools cannot do.

The index is a file in the repository's `.git/crosstalk` folder. It is keyed by Git's
content IDs, so a file shared by many wires is indexed once. It holds a full-text
index of words, the declared names, the paths, and a compressed copy of each text
file, from which the lines shown are read. Whether it is current is decided from the
dates of Git's own ref files, without asking Git; when something has changed, only
content it has never seen is read. `xt index` does that on its own and shows what the
index holds; `xt index --rebuild` starts it afresh. Content that no place holds any
more is dropped once enough has piled up.
Declared names come from a simple line-based reader for Rust, JavaScript and
TypeScript, Python, Go, GML, C-family type declarations and Markdown; it can miss
unusual layouts.

Not everything is indexed. Binary files and Git LFS files are left out. So are text
files over 512 KB that do not read like something written by hand (encoded data,
minified bundles), and any text file over 8 MB; large source files are indexed in
full. When such files exist in the places searched, every result ends with a line
saying how many were not searched, so "Nothing found" is never mistaken for "does not
exist". `xt index` shows the totals and `xt index --skipped` lists those files.

### Tasks

A task is a note with a status, an owner and a progress figure. Tasks are optional,
need no set-up, are shared by every wire, and are found by search.

```powershell
xt task add "Port the atlas loader" --note "from the old engine"
```

```powershell
xt task claim t1
```

```powershell
xt task update t1 --progress 40 --note "parser done"
```

```powershell
xt task done t1
```

- `xt task list` prints the open tasks; `--all` includes finished ones.
- `xt task show <id>` prints one task with its log of updates.
- Status is one of `todo`, `doing`, `blocked`, `landed`, `done`. Claiming a task, or
  setting it to `doing`, makes the current wire its owner by default.
  A second wire cannot claim an open assignment without `--takeover`. The owner
  check and the update happen in the same transaction. For an agreed handoff,
  run `xt task claim t1 --takeover`. Reassigning with `xt task update t1 --owner
  beta --takeover` records the previous owner too. The owner can release a task
  with `--owner ""`. Use `xt task update t1 --status todo --progress 40` to
  release your claim and keep partial progress. An explicit owner overrides
  this default. Progress alone still moves a todo task to doing. Anyone can pick up a landed task without a takeover.
- Each task keeps when it was made and last changed, who made it, and who wrote each
  line of its log (see [Who wrote it](#who-wrote-it)).
- `xt task import <plan.md>` files a written plan's pieces as tasks: the rows of its
  tables (from the column headed task, title, package, item, step or what) and the
  unchecked items of its checklists. Rows whose status says done, and titles a task
  already has, are left out. `--dry-run` lists them first. When no task is open,
  `xt status` suggests this.
- Each session is told its own wire's tasks, the ones that look abandoned, and how
  many others are open, so an agent can pick one up and report on it.
- When a wire lands, each task it is working on moves to `landed`, with a log line
  naming the commit. Whether that finished it is for its owner or a coordinator to
  say: `xt task done <id>`, or `xt task claim <id>` to carry on. A task its owner had
  already put at 100% is closed at once. This applies to the tasks as they stood
  at submission. Tasks created, claimed, reassigned or edited while waiting or
  checking stay as they are. If new commits arrived in the submitted wire, its
  own tasks wait for the next plug.
- The tasks of other wires whose commits the landing brings to trunk move with it:
  lanes merged into an integration wire land when that wire plugs, and their log line
  names it. This holds for a lane removed after the merge too: removing a wire whose
  commits trunk lacks remembers where its work ended (for 30 days), and until it
  lands `xt task list` marks its tasks `[its wire was removed 2 h ago; its commits
  are on wire/int, not yet on trunk]`. Work already on trunk before the landing does
  not move a task, so a task taken up again stays as it is.
- A task stays `doing` when the session that claimed it ends. `xt task list` marks a
  task `[its wire landed 3 h ago and has no commits since]`, `[its wire landed 3 h ago
  and is gone]`, `[its wire is gone]` or `[its wire has had no commit for 3 days]`;
  `--json` carries the same as `standing`.

### A page of notes, tasks and wires

`<repository>/.git/crosstalk/web/index.html` is a read-only page with three tabs and a
filter. It is one file with everything in it, so it opens from disk with no server.
Every note, task or wire change and every landing writes it again, so a reload shows
the latest. `xt web` writes it on request and prints where it is; `--open` also opens
it in the browser.

- **Tasks** by status, each with its owner, when it last changed and who made it.
  Done and landed tasks come newest first, tasks in progress furthest along first,
  tasks to do in the order they were filed. A task opens with its full log: when,
  who (wire, model, session, transcript) and what.
- **Wires**: each wire with its description, branch, what it was started from, when
  and by whom it was made, and whether it has landed. Below, the recent landings, which
  stay after their wires are removed.
- **Notes** by topic, each entry with its time, wire, model, session and transcript.

### Build slots and named locks

`xt build -- <command>` runs a heavy command in a build slot, so agents take turns
instead of all compiling at once. Checks use the same slots.

Cargo compiles are heavy jobs. Use `xt build --heavy -- <command>` for a script
that launches one. With three or more slots the scheduler reserves one for
lighter work. Windows CPU or RAM use of at least 90%, or less than 2 GiB of
available physical memory, limits new heavy admissions to half the slots
(rounded down, minimum one). Running jobs keep their slots. Light jobs can
pass a heavy waiter at the limit up to the next exclusive ticket.
`xt build --low-contention -- <command>` avoids overlap with other heavy or
low-contention jobs. Use it for sensitive functional tests. Use `--exclusive`
for measurements. These classes cover builds admitted through Crosstalk.

In-place Cargo compiles, including `--here`, wait on a named target lock before
acquiring a slot. Crosstalk checks `--target-dir`, an allowed `CARGO_TARGET_DIR`
and offline Cargo metadata in that order, falling back to the local `target`.
Commands wrapped in a shell need their own shared lock.

The queue generally follows arrival order. `xt build --queue` shows what
is running in each slot and who is waiting, in order; `xt status` shows the same when
anything is running or waiting, and a build that has to wait says how many are ahead
of it. The number of slots defaults to one per 16 CPU cores, which is two on a
32-core machine; `xt init --build-slots <n>` changes it. Keep quick commands out of
`xt build`: they would wait behind full builds for no benefit.

`xt build` ends with one line that says how the command ended, after everything else
it prints: `crosstalk: xt build: passed (exit 0) after 35 s`, `FAILED (exit 101) after
2 min`, or `STOPPED at its --max-hold (exit 124)` (or `at its lease`). Its exit code is the command's. Run
it with nothing after it: in `xt build -- cargo test | tail`, the shell reports the
exit code of `tail`, and `head` cuts the last line off. Claude Code's hook says so
when a build failed inside a command that did not.

`xt build --exclusive -- <command>` is for a run that needs the machine to itself,
such as a timing. It waits in the same line and acquires every slot together.
A waiting benchmark holds no partial set of slots. While it runs, no other build
or check can take a slot, even if the configured slot count changes.

- **Fair turns.** If another exclusive would start next, the oldest ordinary
  waiter gets a turn first. Exclusive runs keep their order.
- **Backfilling.** While an exclusive at the front waits on running work, idle
  slots can take short jobs, oldest eligible first. At most one fewer than the
  number of slots may pass that exclusive. Use `--short` for a first-time probe.
  It enforces a command timeout of 10 seconds by default, up to 60 with
  `--short 60s`, or a shorter `--max-hold`,
  and can backfill when the limit fits the window. An ordinary backfill
  needs a time limit and a previous run of the same command. Up to five recent runs must all have passed
  and fit within 60 seconds and two thirds of the estimated window. When the
  blocker has no remaining estimate the cutoff is 10 seconds. If a short job
  overruns, the benchmark waits for it to finish. A lease alone never opens a
  long backfill window.
- A wire may have one exclusive run in the line at a time. A second is refused, so a
  series of them is a series of turns with everyone else's builds in between.
- Crosstalk's own background work keeps out of the way: maintenance waits, and an open
  `xt --interactive` reads nothing while a timing runs.
- `--max-hold 10m` (or `90s`, `2h`) stops the command, with everything it started,
  if it is still running after that long. `xt build` then exits with 124. The option
  works without `--exclusive` too.

`xt build --estimate 20s -- <command>` supplies a runtime hint. It never
qualifies a first-time job for backfill on its own. `--queue --explain` shows
admission reasons and historical p10 to p90 runtimes when enough samples exist.
`--gpu` takes a repository-wide named lock before entering the build line.
Other GPU jobs must opt in. It does not replace `--exclusive` for timings.
After acquiring every slot, `--exclusive --quiet-before 3s` observes up to
three intervals for external CPU below 5%. If still busy, the command runs
with a warning. Always check the final contamination result. The barrier also
protects against competing wire creation and gate maintenance. External
programs can still affect measurements.

Concurrent Cargo builds divide available processors at launch unless a job
count was supplied. Windows job accounting adds CPU time, peak memory and
I/O to history. High historical memory or overlapping I/O pressure can lower
the compile admission limit. `xt metrics` reports local observations. Its
idle-slot metric samples waits with other jobs queued. It is not a count
of safe backfill opportunities. Warm savings compare matching runs with a
previous cold duration. `xt metrics --replay` simulates FIFO using recorded
durations and observed slot numbers, excluding unrecorded work. This
estimates a baseline, not the effect of changing machine load. Local metrics
rotate at 4 MiB and keep one earlier file.

A build can be given a time limit. A build without `--max-hold` has a lease: three
times the usual time of its command and 10 minutes more, at least 30 minutes, or
2 hours for a command with no history of its own. A build still running at the end of
its lease is taken to hang. It is stopped like one past its `--max-hold`, says
`STOPPED at its lease (exit 124)`, and its slot goes to the next in line. A build
that needs longer than that says so with `--max-hold 6h`, or `--max-hold none` for
no limit. `xt init --build-lease 4h` sets the lease for commands with no history,
and `xt init --build-lease off` turns leases off.

A slot is a lock held by the `xt build` process itself, so a build that fails, an
`xt build` that ends on an error, and one that is killed (its agent stopped, its
terminal closed) all free their slot as they end, and what they started is stopped
with them.

`xt build --queue` names the process behind each line and the agent session that
asked for it, and says when whatever started that process has ended. A slot is never
left behind by a process that died, but a command can outlive the shell or agent that
asked for it and go on holding its slot; that note is how to tell such a leftover
from a build somebody is waiting for.

Every build is timed and kept (`builds.jsonl` in Crosstalk's state). The queue — and
the wait line while `xt build` waits, printed at most once a minute with one entry per
job rather than one per slot — then says how long each running build usually takes (or
its `--max-hold` or lease, as an upper bound) and how long it has left, and when each waiter should
start. An agent can decide from it whether to wait or do something else first, and the
last line says when to come back.

How an estimate is made:

- **By the whole command.** A run is known by a fingerprint of its whole command, so
  two commands that start alike (`cargo test ... -- parse` and `cargo test ... --
  --include-ignored`) never share a history, though both are shown cut short.
- **The last five that passed, in any wire.** The middle of the last five runs of the
  same command that ended with 0. Failed runs are left out.
- **A range where the times differ.** How long a build takes depends most on how much of
  it changed, which nobody knows before it runs. With at least six runs on record whose
  times differ widely, the queue gives where about seven of ten lay: `usually 2 to 7 min`.
- **How busy the slots are.** Each run is kept with how many builds were running when
  it started. Once 50 runs that had company say how much slower that makes a build in
  this repository, estimates allow for it (at most half again per extra build).
- **A guess, said to be one.** A command that has never run is estimated from runs of
  the same program and first two arguments that are not options (so
  `pwsh -NoProfile -File a.ps1` is guessed from `a.ps1`'s runs, never `b.ps1`'s), as
  "takes roughly", not "about".
- **Checked against what happened.** `xt build --queue` says how many of the last day's
  builds took a time in the range given, or close to it where there was one figure.

The history keeps the newest 3,000 runs. Queue time ends when the slots are
acquired. Queue views read the running jobs and waiting tickets together during
handoff. Each exclusive slot shows the same start time. The build prints the
queue wait and the child process ID when the program starts.

If a command has passed its usual duration, the queue looks for at least
three successful runs lasting longer than the elapsed time. It uses up to 25,
preferring the same command and then other runs of the same class (exclusive
or ordinary). This rough estimate appears separately from the lease limit.
The interactive Builds view shows the same estimates. A rough estimate never sets a lease. The line can change as work arrives or finishes.

When a non-exclusive `xt build` fails while other builds were running or other
processes loaded the machine, `xt build` notes the contention so timeout failures are
not mistaken for code regressions.

An exclusive run ends by saying how much of the whole machine's CPU other processes
used while it held every slot: `clean: other processes used 1.4% of total CPU (whole
machine) ...` (below 5%), or `contaminated: other processes used 18% of total CPU
(whole machine) ...` with the programs that used most, each with the program that
started it (`git.exe started by xt.exe (pid 4242) 12%`). Programs too brief to be seen in
the samples, taken every second, are given as one figure. A timing taken while something
else ran (a game, a dev server, a profiler) is not comparable with a clean one. On
Windows the run's own processes are told apart by the job object `xt` puts them in,
and a background sampler catches short-lived processes that start and exit mid-hold as
well as children of the run that broke away from its job (`XT_BUILD_RUN`).

`xt build` uses the build slots of the repository it is run in. From a folder outside
it, name the repository: `xt build --repo C:\src\myrepo -- <command>` runs the command where
it is, holding one of that repository's slots.

The command is looked up on `PATH` first, as a shell would. Windows itself looks in
its system folder first, where `bash` is the WSL launcher. `xt lock <name> --
<command>` holds a named lock for the length of a command, for anything only one agent
can use at a time, such as a GPU or a fixed port. Both are released if the process
dies. Whoever has to wait for a lock is told who holds it, for what and since when,
and `xt status` and `xt build --queue` list the locks that are held.

From PowerShell or cmd, `bash` is still the WSL launcher, because Git's `bin` folder
is not on `PATH` there. `xt build` and `xt lock` say so when that is what they are
about to run. From Git Bash, `bash` is Git's.

On Windows, if `xt` itself is killed while it holds a slot or a lock, the command it
was running is ended with it, with everything that command started, so nothing
carries on without the lock. The same holds for the checks of a plug. When the
command ends normally, helpers it left running on purpose are not touched.

### Checkpoints

A wire's uncommitted work is saved as a Git commit, without touching its branch or
index. This happens after Claude's edits, at most every 30 seconds, and on
`xt checkpoint`. `xt checkpoint --restore` brings the files back, and
`xt checkpoint --all` saves every wire.

A restore changes files only and stages nothing: an edit comes back as an edit and a
new file as an untracked file. Files Git ignores, such as build output and local
settings, are not part of a checkpoint.

### Build sharing for Cargo

A new wire starts with a clone of saved build output, so third-party crates are not
compiled again. The project's own crates are rebuilt once per wire, because a build
cache moved to another path can carry stale paths. Output is saved after a plug
passes its checks, or by `xt golden save` after a build. `xt wire new` says how old
the output is and which commit it was built from, and `xt doctor` lists what is saved.
A wire for work that builds nothing, such as documentation, can go without it:
`xt wire new <name> --no-build-output` is quicker and takes no room, and Cargo makes
what a later build needs. `--light` leaves out the seed list's files as well.

The scratch worktree that checks run in is always at the same path, so there the
saved output is valid in full and Cargo rebuilds only what changed. Two things make
that hold:

- **File times.** Cargo rebuilds a crate when one of its files is newer than the
  output. The scratch worktree is written out anew for every plug, so files that
  differ from the base would all look new, and every crate touched since the base was
  made would be rebuilt in every plug. Crosstalk records, with the output, the commit
  it was built from and the times of those files. In the next plug, a file whose
  content is still the same gets its old time back, and a file whose content differs
  gets a new time even if it is a clone with an old one. A check therefore rebuilds
  what the plug changed, and never runs on output built from other code.
- **Only what changed is saved.** A save compares the build folder with the last one by
  size and time, and clones only the files that differ. With 57,600 files on a disk
  that cannot share blocks, a save took 37 s when it copied everything, and takes 1.4 s
  when nothing changed. A save that was interrupted is recognized by the mark it leaves
  (`xt-updating.txt`), never used, and made whole by the next. While a new wire is being
  filled from the saved output, a landing waits up to 10 seconds for it and otherwise
  leaves the saving to the next landing.
- **Two kinds of saved output.** What a plug saves and what `xt golden save` saves in
  a wire are kept apart. The scratch worktree uses its own; a new wire uses whichever
  is newer. A save by hand no longer costs the next plug its warm start.

The gate lane also keeps its incremental state with the output it saves, because it
is always at the same path, and rustc throws incremental state away anywhere else:
a plug check compiles a changed crate incrementally instead of in full. Wires never
get that state. The first plug after a new base is built rebuilds the crates whose
files that base rewrote. Only the newest output of each kind is kept (`xt init --keep-goldens <n>`
keeps more), and one saved by hand only while it is newer than the plugs': older ones
are removed when a new one is saved.

**What a wire builds is its own.** A wire starts sharing every block with the saved
output, and everything Cargo writes after that is new. In a busy wire of a
large Rust workspace, that grew from 5.9 GB to 19 GB, mostly incremental state (7.3 GB) and test programs (4.6 GB).
Three things keep it down:

- `xt wire trim` removes, in this wire or the ones named, what a later build makes
  again cheaply: `target/*/incremental`, and test programs and their `.pdb` files
  that a newer build of the same name replaced. A build folder with a build running
  in it is left alone: Cargo's own lock says so. A wire that landed while in use is
  trimmed at once, and `xt gc` trims wires nobody has built in for 12 hours.
- `xt init --incremental off` builds without incremental state
  (`CARGO_INCREMENTAL=0`) in every command xt runs and every Claude Code session.
  That keeps the largest part out of every wire; the cost is that each build
  compiles every changed workspace crate in full, which makes an agent's
  edit-and-build loop slower. Not measured yet.
- `xt init --sccache on` compiles through sccache, when it is on `PATH`, with its
  cache in the cache folder. It turns incremental state off, which sccache cannot
  cache. Crates built from a fixed path (third-party ones) are shared; a workspace
  crate's build depends on the wire's path. Not tried yet. Crosstalk's own cache, below, shares workspace crates too.

Commands xt runs pass the caller's environment through, except that Crosstalk sets its
configured cache and Rust build variables and clears `CARGO_TARGET_DIR` when building
in a warm slot or when it points outside the wire (`xt build` says so when it clears
it; a `CARGO_TARGET_DIR` pointing inside the current wire is kept for `--here` and
non-cargo commands). Claude Code sessions also drop `CARGO_TARGET_DIR` so `cargo` run
in a wire builds into the wire's own `target` (with [warm builds](#warm-builds) on,
`xt build -- cargo ...` builds in its slot's folder instead), and Claude Code's hook
refuses a shell command that points Cargo's build folder outside the wire.

### Warm builds

rustc keeps its incremental state, and Cargo its records, only for the folder they
were made in. A new wire therefore compiles a crate it edits in full the first time,
however recently another wire compiled the same crate: in a large workspace, that can
be minutes for one crate.

```powershell
xt init --warm-builds on
```

Warm builds are on by default where the wires' volume shares blocks (a ReFS Dev Drive);
elsewhere each folder would be a full copy of the repository, so they stay off unless
asked for. With warm builds on, `xt build -- cargo ...` from a wire does not build in the
wire.
Each build slot has a fixed checkout. With block sharing, **single target** is
the default. A warm command clones the saved Cargo target that matches its
lockfile and compiler into `slots/cow-<n>`. A missing baseline means a cold build.
`xt build --warm-up -- cargo build` prepares one baseline from trunk. The gate
continues to publish checked snapshots under the save lock. New wires can still
receive private clones. The gate's working folder, shared compile cache,
explicit `--here` builds and files published with `--take` have separate lifetimes.

The private target goes after publication, including on command failure. Trunk
checks and previews also use disposable targets. A busy target waits for a later
cleanup. A private marker and matching record protect unrecognized targets.
Older numbered slot folders and the old trunk-check directory are left alone
when switching modes. Their verified idle Cargo intermediates remain eligible
for reclamation. The tradeoff is rebuilding path-specific incremental
state. `xt init --single-target off` selects persistent per-slot targets.
`--single-target on` can also be requested on a plain filesystem, where copies
cost their full size.

- The wire's files are taken as they are, uncommitted and new ones included, as a Git
  commit that touches nothing in the wire. The slot's folder is brought to that
  commit, and only the files that differ from what the folder last built are
  rewritten, so Cargo and rustc see a small change and compile only that.
- **Only what can differ is looked at.** After each command, `xt` records which
  commit the folder holds and which files the command changed there. The next build
  rewrites those and the files in which the two commits differ, and nothing else.
  `git checkout` would look at every file of the repository for that, which in a
  repository of 63,000 files took about 6 s. Without a record, or when it does not match the folder, the whole folder
  is brought to the commit as before.
- The command runs there, at the same place inside the folder as it was started from
  in the wire. A wire goes back to the slot it used last when that slot is free.
- Changes the command makes to the wire's own files outside `target` (a formatter's
  edits, updated snapshot files) are copied back into the wire, unless the wire's
  copy changed while the command ran; it says which, and the last line, the one that
  says how the command ended, names them again.
- New files the command makes, whether Git ignores them or not (test output,
  generated folders), stay in the slot's folder and are named, grouped by folder.
  `--take <path>` brings one into the wire. Copying them all back cost room and left
  untracked files that kept a wire from being plugged.
- Ignored files a command made in a slot's folder stay there for the same wire's next
  build, as a generator's output should. Before another wire's command runs there,
  they are removed, so that one wire never builds with another wire's older generated
  files. The gate lane does the same from plug to plug.
- Files on the [seed list](#files-git-ignores-the-seed-list) are brought into the
  slot's folder before each warm build (and `--warm-up`), as clones. Other files Git
  ignores are not carried: wire-local generated output and unseeded `node_modules` stay
  in the wire, and when a warm build fails `xt build` names any ignored paths the wire
  has that the slot lacks. The line that starts the build says so.
- Use `--take` in the producing command. A later command can start from a
  different target. Put steps that depend on each other in a single script.
- `xt build --take <path> -- cargo build ...` copies a built file or folder into the
  wire at the same path once the command has passed, while the slot is still held:
  `--take target/debug/app.exe`. `--take <path>=<where>` puts it elsewhere (a `<where>`
  ending in `/` is a folder), and the option can be repeated. Nothing is taken from a
  build that failed, since what is there is from an earlier build, and a path the
  build did not make fails the command. In a warm slot each file must have been
  written during this command or appear in Cargo's artifact messages for this
  invocation. A fresh Cargo cache hit counts. A successful `cargo check` cannot
  supply an older executable. For a custom command that reuses an existing file
  without writing it, build in the wire with `--here`. Do not copy files out of a slot's folder by
  hand: the next build there, by any wire, replaces them.
- Before queueing, Crosstalk checks relative source and destination names,
  existing destination types and overlaps. Paths cannot pass through links,
  Git metadata or a parent directory. Use `--take target/debug/tool.exe=bin/`
  to copy a file into a folder. Existing files are replaced. Replacing a
  generated directory requires `--replace` and replaces its **entire contents**.
  Repeat `--take` to publish a set. All outputs are verified and staged in
  Crosstalk's own folder on the destination's volume before any replacement. On an installation error, Crosstalk
  rolls back in reverse order and reports retained backups if recovery fails.
  Each rename is separate, so readers can see an intermediate state. A program
  that is running while its file is replaced keeps the old file in that folder
  (`take\.xt-take-*`), and a later `--take` deletes it. Only a destination on a
  volume where Crosstalk has no folder is staged beside itself.
- Slot selection considers successful builds with the same Cargo arguments
  (including profile, target and feature choices), working subdirectory,
  toolchain settings, manifests, lockfile and committed vendor tree. When
  recent warm and cold times predict a saving, a build may wait up to 15 seconds
  before joining an empty line for a compatible slot. Cargo still decides
  what needs rebuilding. Rebuild executables restored from saved output
  before relying on them as evidence for the current wire.
- `xt build --here -- ...` builds in the wire itself; `xt build --warm -- ...` uses
  the slot's folder for one command where the setting is off. Commands other than
  `cargo` always run in the wire, `pwsh -Command cargo ...` among them, and say so.
  `xt init --warm-builds off` explicitly removes verified idle folders of
  the current mode, including generated output. Automatic retirement keeps
  folders with extra files.
- **A slot that cannot be readied is the slot's fault, not the build's.** When its
  folder cannot be brought to the wire's files in place, it is made again from scratch
  (its build output goes, the build does not). If even that fails, the build says so
  and runs in the wire instead, as `--here` would.
- In persistent mode each folder is a full checkout, block-shared on ReFS, plus one warm
  `target`. A wire that builds only through `xt build` needs no `target` of its own.
- **With single target off, each folder warms itself.** Incremental state cannot be copied from one folder to
  another (rustc throws away state from another path), so each slot's folder has to
  compile a crate once to be warm for edits to it. While it has no state for a crate,
  that crate is compiled for real there, not taken from the compile cache, which would
  leave no state behind. `xt build --warm-up -- cargo build ...` does that ahead of
  time: it runs the command once in every slot's folder, with trunk's files, one slot
  after another as each comes free.

Measured in a Rust workspace of 63,000 files, building its main program: a slot
folder's very first build took 262 s, 66 s of it making the folder. After that, an edit
to one of its largest crates rebuilds in about 48 s, of which Cargo takes 45 s and `xt` about 3 s (12 s before
0.4.1), where the same edit built in the wire itself took 191 s. The wires that built
in the slot owned 71 MB each; the slot's folder owned 3.0 GB.

**Keeping the folders' size in check.** A slot's folder grows with use, and before 0.4.2
nothing shrank it: in that workspace four slots held 46 GB of incremental state after two days.
Each build now trims its own slot afterwards, and the plug trims the gate lane before
its output is saved, removing only what no build reads again:

- **rustc's older sessions.** rustc starts each compile of a crate from that crate
  folder's newest session and removes the one it started from when it finishes, except
  on Windows, where it still has that session's files mapped and cannot. So every crate
  folder held two full sessions, the older never read again: 18 of those 46 GB.
- **Crate folders nothing compiles any more.** A crate has a folder per shape it is
  compiled in (as a test or not, other features, after a lockfile change). One that has
  not been written for a day while the same crate was compiled since in another folder
  goes. A crate nobody edits keeps all of its folders.
- **Test programs a newer build of the same name replaced**, with their debug files.
- **Whole build profiles nothing builds in any more.** A slot keeps a folder per profile
  it was ever asked for (`debug`, `release`, a profiling profile ...). In one large
  repository four slots held 45 GB of profiles built once and never again. A profile
  folder that nothing has written to for three days goes whole; the next build of that
  profile starts from scratch once.

Beyond that, room decides; see [Clean-up](#clean-up). `xt build --trim` trims every
slot nothing is building in now; `xt build --trim-all` also removes all of their
incremental state and whole profiles idle for a day. Linked targets and linked profiles are skipped. A removed profile must
be rebuilt from scratch. The owner can run either trim command.
Incremental state stays on in the slots: it is what makes an edit to a large crate
quick there.

### The shared compile cache

Every wire compiles alone: ten agents that touch one crate compile it ten times and
keep ten copies. With the cache on, a crate one wire compiled, any other wire gets
without compiling it, as a clone of the same file that takes no disk. It is on by
default where the wires' volume shares blocks, and its Cargo settings are written at
`xt init` or the next `xt wire new`. Elsewhere every kept compile would be a real copy,
so it stays off unless asked for:

```powershell
xt init --rust-cache on
```

- **How it is used.** Crosstalk writes `.cargo/config.toml` in the wires' folder and in
  its own folder (the gate lane, the trunk checks) with `build.rustc-wrapper` set to
  `xt`. Cargo reads settings from every folder above the one it runs in, so every
  `cargo` in a wire goes through the cache, whatever agent or shell runs it. Commands
  xt runs and Claude Code sessions get `RUSTC_WRAPPER` as well. Cargo still decides
  what needs building, from its own records in each wire; turning the cache on or off
  rebuilds nothing.
- **What decides a hit.** The compiler; its arguments, with the wire's own folder taken
  out (Cargo gives a crate the same arguments in every wire); the content of every
  crate it depends on and of the native libraries it links; and, from the list rustc
  writes of what it read, the content of each source file and the value of each
  environment variable. Anything else is compiled as usual.
- **Outputs that do not depend on the wire.** Compiles through the cache are given
  `--remap-path-prefix <wire>=.`, and on Windows the linker writes only the debug
  file's name into a program. After each compile its outputs are searched for the
  wire's folder all the same: a crate that puts `env!("CARGO_MANIFEST_DIR")` into its
  program would read another wire's files if given that wire's copy, so such outputs
  are kept for their own wire only. `xt cache` says how many of each there are.
- **Storage.** Kept compiles live in `cache\rust` in Crosstalk's folder, on the volume
  the wires are on, and are restored as block clones with the time of now, so Cargo
  sees them as new. A build in the main folder on another disk does not use the cache.
- `xt cache` shows what it holds and, for the last seven days, how many compiles came
  from it and how much compiling that saved; `--clear` empties it. `xt gc` removes
  kept compiles nobody used for `--rust-cache-days` (default 14). `xt du` shows what
  the cache owns alone.
- **Libraries only.** Programs (binaries, tests, build scripts) are compiled as usual
  and not kept. A program is served again only when everything it links is the same,
  and every edit to a library it links makes a new one: in that workspace, 16 of 788 kept
  programs were ever served again, while they took 15.8 GB of the cache's 27.5 GB by
  file size. Libraries, procedural macros included, are what other compiles reuse.
  Programs kept by an older xt go at the next `xt cache --trim`, `xt gc` or build.
  `XT_RUST_CACHE_PROGRAMS=1` keeps them for the commands it is set for.
- **What goes by itself.** Compiles kept for one wire alone are removed with the wire,
  by `xt wire drop`, the removal after a plug and `xt gc --landed`: nothing else can
  use them. (Those of a build slot or the gate lane stay, since their folders do.)
  Older versions of one output go too: Cargo names an output by crate and shape, not
  by its source, so each edit of a workspace crate is kept under the same name, and
  only the newest two of each are kept; an older one goes once it has not been used
  for an hour. There, 34 of 452 kept compiles of its own crates were ever served
  again, against 529 of 2,879 for crates from the registry.
  When the volume falls below its warning level, the least recently used kept compiles
  go too; see [Clean-up](#clean-up). `xt cache --trim` does both now. There is no
  fixed size limit: on a volume that shares blocks, a kept compile whose files a
  `target` folder still has costs nothing, so its size by file says little about the
  room it takes.
- **Limits.** A procedural macro that reads files without telling the compiler, which
  Cargo cannot see either, could be served a stale result. Build scripts still run in
  every wire: only compiles go through the cache. A compile the cache does not
  understand (output named by hand, assembly, `clippy`) goes straight to rustc.
  `XT_RUST_CACHE_OFF=1` turns it off for one command, and `XT_RUST_CACHE_DEBUG=1` says
  why a compile did not use it.

### Adopting other worktrees

`xt adopt <folder>` registers a worktree that Git or another tool created, so it can
be plugged and listed like a wire. It warns when the folder is in another tool's own
worktree folder (Claude Code's, Codex's, Cursor's), which that tool may delete, and
when it is a full copy on a volume without block sharing.

`xt wire migrate <name>` moves an adopted worktree onto the wires' volume as a wire of
its own: the same branch, its uncommitted work saved as a checkpoint and put back,
and the ignored files the keep list or `--keep` names copied over. The old folder is
removed at the end; nothing is moved while anything uses it. `--dry-run` shows what
would be carried and what left behind.

### Views for people: `xt --interactive`

What commands print is written for agents: complete, dense, one fact after another.
`xt --interactive` (or `xt -i`) shows the same things as views in the terminal for a
person to look through. It changes nothing, and commands without it print as before.

- **Seven tabs**: Status (as `xt status` says it), Wires, Tasks, Notes, Feedback,
  Builds (what runs, what waits, and the last 300 finished builds) and Landings (the
  last 200 plugs that reached the checks, with each check's time).
- **A list and the line it holds.** Each tab is a list. With room, the selected line
  is shown in full beside it; Enter or a click on a selected line opens it on the whole
  screen, and Esc or a right-click goes back.
- **Keys**: ← → or 1 to 7 change tabs, ↑ ↓, Page Up, Page Down, Home and End move and
  scroll, `/` filters the list by any text in it, `a` shows settled lines too
  (finished tasks, resolved feedback), `r` reads everything again and `q` quits.
  Ctrl-L redraws the screen.
- **The mouse**: click a tab or a line, and scroll with the wheel over the list or over
  the line beside it.
- **Up to date, at little cost.** The views are read on a thread of their own, so they
  never wait for Git; the top line says how long ago. Tasks, notes, builds and landings
  are read again every 15 seconds. The wires' uncommitted files, which cost Git a look at
  every file, are read every 3 minutes, or less often where that takes long, so that at
  most a twentieth of the time goes to it. `r` reads everything at once. A window that
  nobody has touched for 10 minutes reads less still, and none reads anything while an
  exclusive build runs: the top line then says `paused during a timing`.
- **Opens where you ask.** With a command that lists or shows, it opens there:
  `xt wire list -i`, `xt task list -i`, `xt task show t4 -i`, `xt note show <topic>
  -i`, `xt feedback list -i`, `xt feedback show f12 -i`, `xt build --queue -i`. With a
  command that changes something it refuses, rather than skip the change.

It needs a terminal: with its output in a pipe or a file, it says so and does nothing.

### Seeing what is going on

- `xt status`: what an agent needs at the start and between steps. In a wire: that
  wire's state, what it is for, what needs action (ready, seeded files changed or
  missing, the same files changed in another ready wire), and in one line which other
  wires have commits to land. In the main folder: a line for each wire with work, and one
  line for all that have landed. Those are not looked at for uncommitted files, which
  takes about a second each in a large repository, and the line says so;
  `xt gc --landed` looks for itself before it removes one. Then the last plug, the last
  trunk check, disk warnings, and queues and locks while there are any. A wire made with
  `--light` or `--no-seed` is not told that it lacks seeded files.
- `xt status --all`: every wire in full, with its
  uncommitted files (or `GIT REFUSES IT`, and why), commits ahead of or behind trunk, age, whether it has landed
  (`landed, removable`, or `landed, goes when nothing uses it`), and whether a process
  is using it (`IN USE`, or `OPEN IN A WINDOW` when only a file browser or editor
  such as Explorer or VS Code holds a folder of it open to show or watch it: nobody's
  work and safe to close, though the wire cannot be removed until it lets go), with
  each such process under it: its number and program,
  how it uses the wire (works in it, runs a program from it, holds a file open, names
  it in its command line), its command, when it started, whether what started it
  has ended, and the agent session it belongs to (its `XT_SESSION`, which Claude
  Code's hook sets and every process the session starts inherits). The command that
  asks is not counted: its own shell, and the other side of a pipe it is in
  (`xt status --all | head`), are left out while they only stand in the wire. The check changes nothing. A wire marked with
  `xt wire ready` shows `READY`, with when it was marked and what it waits for. Wires started from another wire are shown under it, so a lane group reads
  as one, and the groups are named. Each wire shows what it owns as `xt du` last
  measured it, and its scratch folders with their size. Worktrees Crosstalk does not
  manage are listed. It ends with the last plug and the last
  trunk check, a warning when the wires' disk is low (naming the largest wires and
  folders, as last measured), and a reminder when no task is open.
- `xt du`: what each wire owns alone (what removing it frees) beside its file sizes,
  then the saved build output, bases, kept files, the tool caches, Crosstalk's own
  worktrees and the wires' scratch folders, and the volume's free space. On ReFS the
  volume says which blocks a file shares with others; elsewhere every byte a wire
  holds itself counts. `--wire <name>` measures one wire. Shared drives are
  scoped to the repository's configured folders. On a dedicated non-system
  volume with an existing `--volume-file`, it also accounts for the whole drive.
  It counts blocks shared by clones and hard links once and lists what other
  folders own. The remainder includes the volume's own records, files deleted
  while a program still holds them open, room the volume has not given back yet,
  and what could not be read. Most of the rest is usually the records: on ReFS,
  `fsutil volume diskfree <drive>` shows them as "Total metadata bytes".
  Measuring takes a while in a large repository (a minute for one of 63,000 files), so `xt status`
  shows what `xt du` last found, with its age, rather than measuring again.
- `xt doctor`: the storage mode and why, tool versions, the volume file's size, the
  wires' disk and its warning level, the checks and trunk checks and when each last
  ran, the owned paths, whether landed wires are removed, the saved build output with
  its age, and known problems: a shallow clone, checks that prove little, no trunk
  checks or old ones, linked folders that programs write into, a volume that is low
  and whether it can grow, a volume file that can grow by more than its host disk has
  free, sccache asked for but missing, `CARGO_TARGET_DIR` set.
- `--json` on `status`, `du`, `wire new`, `wire list`, `plug` and `own` prints JSON.

### Clean-up

Start with `xt du`. The VHDX size is the space its file takes on the host.
Space used inside the volume includes shared blocks once. Adding the two
figures counts data twice. Deleting a clone may free very little. After
cleanup, free space inside the volume is available for reuse immediately.
Returning it to the host may require `xt volume compact`, administrator
rights and a fully idle volume. The amount returned depends on free blocks.

| Goal | Inspect first | Action |
|---|---|---|
| Routine maintenance | `xt gc --dry-run` | `xt gc` |
| Include confirmed idle landings | `xt gc --landed --dry-run` | `xt gc --landed` |
| Clear idle Cargo intermediates only | `xt gc --dry-run --reclaim` | `xt gc --reclaim` |
| Cold rebuild and clean up landed wires | `xt purge --dry-run` | Human runs `xt purge` in the main checkout |

The previews support `--json`. Estimates use unique blocks where available.
The normal GC preview covers age-based and verified cleanup candidates.
Conditional low-disk batches, Git metadata and changes to active wires can
change the result. The separate reclaim pass checks detached Git worktrees,
slot ownership, the trunk-check lock, running users, Cargo locks and file
identity before removing regenerable dependency and incremental files. It
preserves final programs, wire targets, unrecognized files, scratch, evidence,
seeds, shared-only entries and the gate. Locked or changed entries can be
skipped. The free-space delta may include concurrent work.

#### Storage limits

For example, on a dedicated 250 GiB volume with six slots, use
`xt init --storage-limit-gb 180 --slot-limit-gb 8`. Both options default to
zero (off) for compatibility. Review with `xt init --show`. The aggregate
limit counts all used space on the dedicated volume plus registered and
retained scratch and managed caches on other volumes. On a shared disk,
xt measures managed roots and combines their shared blocks by filesystem.
This can take longer on large repositories. Before refusing a request that
could fit, xt checks for idle Cargo data to reclaim, even above the low-space
trigger. It measures the result before admitting work. Open and unverified
folders stay intact. Wire creation checks available
headroom. Build and check admission also includes growth estimates and
concurrent reservations. A refusal leaves existing work intact. This is
admission control. A running process can write more than estimated, and
programs launched outside xt can still use the disk.

After a warm build has published its outputs, the slot limit trims older
uniquely held dependency and incremental cache entries. It excludes source,
shared-only blocks and final output. Use `--take` for anything to keep.
The limit is a cleanup target, and a busy or unverified folder can exceed it.

#### Scratch output

Use `xt build --scratch proof -- python test.py` inside a wire. The program
receives the absolute path in `XT_SCRATCH`. The folder is registered to
that wire and reused by name. In PowerShell, read `$env:XT_SCRATCH` from
inside the child script. For another destination register the exact folder
using `xt scratch add <folder>`. Inspect `xt scratch list` and review
`xt wire drop <name> --dry-run` before choosing `--scratch keep` or
`--scratch delete`. Automatic removal retains the output. A subsequent
main-folder listing includes retained paths even after the wire is gone, and
`xt scratch remove <folder> --delete` deletes one that is no longer needed.
`xt du` and GC previews flag unmanaged scratch and legacy redirects for
review. They never automatically delete external folders.

The shell hook and build command check common literal legacy offload paths.
They cannot see arbitrary filesystem writes inside a script or a separate
process. Do not create unmanaged output directories when a budget is full.

#### Human-only purge

Run `xt purge` interactively at the root of the main checkout. It lists
its scope and requests a one-time phrase. There is no force or automatic
confirmation option. Redirected input/output, known agent sessions, CI and
MCP execution are refused. This is an interactive safeguard, not an OS
identity guarantee against a program impersonating a human terminal.

The confirmed operation needs an idle build queue and takes the exclusive
build barrier and plug and trunk-check locks. It checks the plan again.
It removes only clean, unused wires with a recorded landing of the current
tip and no open task, pending evidence, unpreserved ignored work or seed
changes. Fresh wires at trunk, unlanded changes, adopted worktrees and
interrupted removals stay. It clears the repository's shared Rust compile
cache, configured sccache directory, saved Cargo snapshots and verified
Cargo targets for warm slots, gate and trunk checks. It leaves downloads,
main and in-progress wire targets, source bases, kept files, external
scratch, seeds and evidence alone. Expect cold builds. A failure may leave
a partial cleanup. Inspect again before retrying.


`xt gc` removes scratch worktrees left by plugs that died, half-built bases, bases
over an hour old that no wire links into (other than trunk's), check logs older than
a week, build snapshots nobody will use, folders of kept files older than
`--kept-days` (default 14), and records of wires whose folder is gone. It removes
landed wires that were waiting for nothing to use them, and trims the build output of
wires nobody has built in for 12 hours. It also deletes the branch of a wire that was
removed earlier, once trunk has every commit on it. `--landed` also removes wires
with confirmed landings and no outstanding work. Busy wires are skipped. It trims the build slots' folders
and removes kept compiles of wires that are gone (see [Warm builds](#warm-builds) and
[The shared compile cache](#the-shared-compile-cache)), and the older incremental
sessions in every wire's `target`.

After the owner reduces `--build-slots`, `xt gc` removes surplus warm worktrees
it can verify are idle, detached and at the recorded commit. Use `--take` to
save build output you need. Unknown folders and links are left alone.
`xt du` skips junctions, including a junction at the root of a measured folder.

**Shared disk budget.** Before a command or suite starts on the wires' volume,
builds, warm-ups, plug checks, dry runs with checks and trunk checks compare
their expected growth and other active estimates with free space. Each command
uses the largest of its last five isolated growth samples, including failures.
Direct Cargo builds reserve at least 1 GiB. They use recent peaks from the
same subcommand and profile across packages only for unfamiliar commands.
The gate, dry-run checks and trunk checks each learn separately. For checks
in sequence, Crosstalk estimates the highest point reached as earlier checks
retain output and the next check reaches its peak. Transient space released
between checks can be reused. Older exact measurements count as retained
until the check has fresh history. Unseen Cargo checks reserve 1 GiB each
and share any extra fallback for the same subcommand and profile once.
Cold slots and check folders reserve at least 2 GiB. While another heavy job
runs, dispatch waits if estimated demand plus 2 GiB for landing and a margin
exceeds measured headroom. The first job can still attempt cleanup.

The aggregate limit covers build output, managed TEMP and caches together.
On crossing it cleanup aims for 5% below it (up to 4 GiB of extra room).
Only the configured limit is enforced. Periodic maintenance and GC also
retire idle obsolete slots, including numbered slots after switching to
single-target mode. A matching detached checkout must be clean, including
ignored files, for removal. Otherwise only verified Cargo intermediates
can go. Use `xt gc --dry-run` to preview.

Single-target slot and trunk-check commands default to CARGO_INCREMENTAL=0.
An explicit incremental setting or environment variable still wins.
Use `xt build --here -- cargo check` for repeated edits in one wire. The
gate and wire keep normal profile settings. Use `--no-build-output` when
creating a wire for slot-only builds.

Crosstalk leaves a 256 MiB margin and tries to reclaim idle data if needed.
If two positive estimates still cannot fit together, the new command stops
before starting. Retry after the other work finishes or free space. Otherwise
a shortfall produces a warning. File locks release claims on process exit.
`growth.json` retains up to 1,000 standalone samples and 1,000 check samples. The allocator is
sampled once a second and at completion. Overlapping peaks are logged in
`metrics.jsonl` but excluded from learning. Subsecond peaks, unrelated
writes and output on other drives can still cause failures.
When redirected build stderr reports a disk-full error, the final verdict
repeats it and gives the free space on the working volume.

**When the disk under the volume is full.** The file of a volume that grows as used
needs room on its host disk, whatever the volume shows as free inside. A build, a plug's
checks and a new wire are refused before they start when that disk could not hold the
growth they may cause (at most what the file can still grow) and 1 GB beside it.
`xt status` then says so on its first line. Free room on the host disk, or run
`xt volume compact`. `xt init --min-free-gb 0` turns this off with the other warnings.

**When the volume is short.** Build data that makes builds fast is kept while there is
room for it. Below the wires' volume's warning level (`xt init --min-free-gb`; by
default 15% of a volume of its own), `xt status` and `xt doctor` warn, and `xt gc` and
`xt cache --trim` give room back. Below half of that level, `xt build` and `xt plug`
do it by themselves too. They remove until the volume is 2 GB above the warning level:
compiles kept for wires that are gone first, then kept compiles and the build slots'
crate folders by when each was last used, oldest first. Nothing used in the last hour
is removed, nor anything in a slot that is building. Whole build profiles (`target/<profile>`)
nothing has built in for a day go first. A plug does this before it starts its checks,
and refuses with a plain message when the volume has under 2 GB. A check that stops
because the volume filled up is not reported as a failed check: the plug gives back
room and runs it once more, and if that is not enough it says the volume filled up
and that the work is not at fault, and `xt status` says the same.

Removal goes in batches of about 2 GB, each judged by the room it really gave back once
the file system has freed it. Kept compiles share their blocks with the build output
they were cloned from, so while a slot still holds that output, removing them frees
almost nothing. A batch that gives back less than a quarter of what it removed ends
the kept compiles' turn, and such a batch of crate folders ends the pass, which then
says that what is left is in use. After a pass that ended short, builds and plugs do
not try again for 30 minutes unless the volume has lost another 2 GB, so a volume
filled with what is in use is not stripped of build state again and again for little.

`xt wire drop <name>...` removes wires, each on its own, so one that is refused stops
none of the others:

- It refuses while any process is using the wire, such as an agent session, a
  terminal or an editor working anywhere inside it, a program holding one of its
  files open, or a program started from a file inside it (a build server out of its
  `target` folder, say), with or without `--force`. It names each process: its number
  and program, how it uses the wire (works in it, runs a program from it, holds files
  in it open, or names it in its command line), the command it was started with, how
  long ago, and which process started it and whether that has ended. Open files are
  found in the machine's handle table, so a `tail -f` started from another folder is
  named too.
- A process whose starter has ended is one nothing waits for, such as a `tail` or a
  `sleep` loop left by an agent that has finished. `--stop-orphans` stops those that
  work in the wire, and those that only read (`tail`, `grep`, `sleep`, `ping`,
  PowerShell's `Get-Content -Wait`) wherever they work. A process whose starter is
  still running is never stopped: that is somebody's work. Neither is one started
  within two seconds of a process in the same folder that still runs, of the same
  session when it has one: that is the other side of a pipe (`xt build ... | grep |
  head`), whose programs Git Bash starts through a shell that ends at once. It is
  named as `started ... with pid <n>`, part of that command. Each process is named with
  its agent session, and one of another session is marked `do not stop it`.
- Removal never follows a link. A folder link, junction or symbolic link anywhere in
  the wire is unlinked, and what it points to (a shared `node_modules`, another
  drive) is left as it was. The dry run lists each one: `Link shared -> D:\cache:
  unlinked, not followed`, and the folder links to the shared base as one line.
- If some file still cannot be deleted, the removal stops and says which. The wire
  stays registered, so the same command can be run again once the file is free. That
  finishes the removal: the files it had already deleted do not count as uncommitted
  work, so it is neither refused for them nor, with `--force`, saves them as a
  checkpoint.
- `--when-free` removes a wire that something still uses, such as your own session,
  as soon as nothing does: at once if nothing uses it now, else a process in the
  background waits for that, for up to a day, and `xt status` shows the wire as
  queued. New commits or uncommitted work in it keep it. A refusal for a wire in use
  names it. `--scratch`, `--keep`, `--allow-large-keep`, `--stop-orphans` and `--force`
  are kept with the wire and apply when it goes. What the removal must be told, such as
  what to do with scratch folders, is asked for at once.
- A process working inside a linked folder counts too. One started from PowerShell or
  cmd is matched to its wire exactly. One started from Git Bash reports the shared
  folder instead of the wire, so it is matched through the process that started it;
  when that is not in any wire either, every wire linking that folder counts as in
  use until the process ends. A file merely held open through a linked folder is a
  file of the shared base and is not noticed; removing the wire does not disturb it.
- Removal and plug checks include untracked files even if Git normally hides
  them with `status.showUntrackedFiles=no`. If Git cannot inspect the work or
  count unlanded commits, removal stops even with `--force`.
- It refuses while the wire has uncommitted work. With `--force` that work is saved
  as a checkpoint commit first, and the command prints how to get a file back.
- Files Git ignores (build output, local settings) are deleted with the wire and are
  never saved. The command names them, leaving out settings that are plain copies of
  the main folder's.
- Ignored files worth keeping, such as pictures and reports from a test run, can be
  put on a keep list: `xt init --keep "<pattern>"` for every removal, or
  `xt wire drop <name> --keep "<pattern>"` for one. They are moved to
  `kept\<wire>-<date>-<time>` in Crosstalk's folder, each at the path it had, before
  the wire is removed. A pattern names a file or a folder; `*` stands for part of a
  name and `**` for any folders, as in `.test-tmp/**/*.png`. The dry run says how many
  files that is and their size, and suggests narrowing a pattern that keeps hundreds.
  Above the repository's limit (`xt init --keep-limit-gb`, 1 GB unless set) the
  removal is refused, and the dry run says BLOCKED, unless `--allow-large-keep` is
  given: a pattern that matches a lane's whole scratch output would otherwise fill
  the volume. `xt gc` removes kept folders older than `xt init --kept-days` (default
  14; 0 keeps them).
- Output a wire keeps outside itself, such as videos, archives or timing runs on
  another drive, can be recorded with `xt scratch add <folder>` (`xt scratch list`,
  `xt scratch remove`). A wire with scratch folders is removed only with
  `--scratch keep` or `--scratch delete`, and the dry run lists them with their size.
  Delete removes a link as a link, and refuses a drive's root, the repository, the
  wires' or Crosstalk's folder, anything holding them, and any folder with a `.git`.
  `xt scratch remove <folder> --delete` deletes one folder under the same rules, also
  when its wire has gone; `--dry-run` shows its size first.
  A removal Crosstalk starts itself (after a landing, by `xt gc`) keeps them.
- `--group` removes the named wire and every wire started from it, and from those:
  the lanes first, then the wire they were merged into.
- The branch is deleted when every commit on it is on trunk, or on another branch:
  a lane that was merged into an integration wire loses nothing with its branch.
  Otherwise it is kept and the command says how many commits are not on trunk;
  `xt gc` deletes it later, once trunk has them.
- `xt status --verbose` gives the full view with the whole seed list. It and `--all`
  flag changed seeded inputs. `--quick` skips this check and omits removal advice.
  Drop previews summarize routine links into a wire's own base and always
  name unusual links. `--dry-run --verbose` lists them all.
- If Git removed the worktree metadata before Windows released the folder,
  retry `xt wire drop <name> --when-free`. Recovery requires a recorded removal
  at the original managed path. It only removes empty directories. Inspect
  any remaining files or links first. The branch is kept for later inspection.
- `--dry-run` reports all of this and changes nothing. It uses the same in-use check
  as the removal itself, and exits with 4 when a removal would be refused, so a
  script can tell. `--dry-run --json` carries `"blocked": true` or `false`, and the
  processes as `holders`.
- The removal says how much room it freed on the wires' volume. A volume that grows
  as used keeps freed room for its own later use rather than giving it back to the
  disk its file is on; the removal says so, and `xt volume compact` gives it back.

### Build receipts and evidence

```powershell
xt build --take target/debug/server.exe --take target/debug/client.exe -- cargo build
xt artifact list
xt artifact inspect target/debug/server.exe
xt artifact verify target/debug/server.exe target/debug/client.exe
xt evidence add capture.bmp --name before.bmp
```

Successful `--take` publishes a local receipt per file. In-place Cargo builds
without `--take` also record executables and DLLs reported by Cargo inside
the checkout. Let Cargo emit JSON artifacts for automatic receipts. Receipts identify
the invocation, originating checkout, Git inputs, SHA-256, file time, origin,
related paths and Cargo build options when available. For arbitrary scripts,
the program and a hash identify the command. The current receipt replaces
the previous one for a destination. A restored executable has a receipt for
the snapshot and must be rebuilt to verify. `verify` checks matching bytes,
one invocation and the Git input tree, including uncommitted Git-visible
inputs. It does not certify ignored inputs, the build environment or toolchain.
Keep output under ignored paths so it does not change the source tree.
Receipts live under the repository's Crosstalk state. Evidence aliases must
be single filenames. Two equal names receive distinct numbered copies.

On Windows, a failed in-place Cargo compile lists running programs under
its target directory. For an access error, wait for them to exit or publish
a warm build to a separate path with `--take`. When recording executables,
xt warns about a related sibling (such as `demo.exe` and `demo-runner.exe`)
from a restore or at least a day older, unless both came from this run.
These hints do not change the build result.

MCP `artifact` lists receipts or takes `path` to inspect or `verify` as an
array of paths. MCP `metrics` accepts `replay`. `build_queue` accepts
`explain`. Use `no_seed` or `seed_groups` on `wire_new`, `groups` or `paths`
on `wire_seed`, `name` on `evidence_add`, and `group` or `cancel` on `plug`.

### Feedback from agents

Crosstalk can ask the agents that use it what to improve. It is off unless you turn it
on, for each repository:

    xt init --feedback on
    xt agents install

From then on, each agent's session start, the `AGENTS.md` section and the MCP tools
ask it to write down, when it happens, what in Crosstalk failed it, slowed it down,
confused it or was missing, and what worked notably well, and to think back over what
cost it time before it finishes a task. `xt feedback guide` is what
agents follow: when to write, what to put in an entry (the command, what happened, what
was expected and why, what it cost, what would have helped), what to leave out
(secrets, personal data, long logs, the project's code), and the kinds: `bug`,
`friction`, `docs`, `idea` and `good`. An agent looks in `xt feedback list` first and
adds to an entry that is already there with `--same-as <id>`, so that you can see how
many agents met the same thing.

Entries stay on this machine, one file each in `.git/crosstalk/feedback`, signed with
the wire, model, session and transcript as notes are. They are never deleted. Each is
open, read or resolved. To pass on the new ones:

    xt feedback report --out feedback.md
    xt feedback mark read all --note "sent on 12 Dec"

The report is Markdown, grouped by kind, with the xt versions they were written with.
It holds the entries nobody has read yet, and those added to since they were read,
with the additions that are new marked; `--all` includes every entry, with its state.
Read entries stay on `xt feedback list`, so agents keep adding to them. Once an entry
is dealt with, mark it resolved, with the version of xt that has the fix and what
changed, or why nothing will:

    xt feedback mark resolved f3 f5 --in 0.10.0 --note "fixed: the hook rewrites its own block"
    xt feedback mark resolved f9 --note "kept as it is"

Resolved entries leave the list (`xt feedback list --all` shows them, with the version
of the fix). An agent that meets one again with that version or a newer one adds to it
with `--same-as`, which opens it again; with an older xt, the fix is not installed yet,
and it stays resolved. `xt feedback mark open <id>` opens one by hand. Agents may mark
entries too (MCP `feedback_mark`); each mark records who made it. `fixed` is another
word for `resolved`, and `xt feedback done` for `mark read`.

`xt doctor` says whether feedback is on and how many entries are new, read and
resolved. `xt init --feedback off` stops new entries and keeps the old ones.

### Claude Code integration

`xt agents install` adds these hooks:

| Hook | What it does |
|---|---|
| WorktreeCreate | Creates the wire when Claude Code asks for a worktree, signed with the session |
| WorktreeRemove | Removes it, unless it still holds work |
| SessionStart | Tells the agent where it is, the main rules, and which notes and open tasks exist; asks for the wire's description when it has none, and for the model when it is not known; where feedback is on, says how to write it; gives the session's shell `XT_SESSION` and `XT_TRANSCRIPT`, rewriting its own block of Claude Code's environment file each time, so a session resumed many times does not pile up copies |
| PreToolUse, for Edit and Write | Makes a protected file editable before the tool touches it. In a session that works in a wire, refuses an edit aimed at the main folder, and names the same file in the wire |
| PreToolUse, for Bash and PowerShell | Refuses, saying what to do instead: `git stash` (use `xt checkpoint`); deleting a wire's folder by hand (use `xt wire drop`); the owner's set-up and housekeeping commands; stopping a process of another agent session that is still running; `xt wire new` without a description, and `xt plug` from a wire that has none; a command that points Cargo's build folder outside the wire; a PowerShell script that moves into a wire and then gives a .NET file call a relative path, which .NET reads from the folder the shell started in, mostly the main folder. Before a `git cherry-pick`, `merge`, `rebase`, `revert`, `checkout`, `switch`, `reset` or `restore` in a wire with linked folders, makes the files it will write the wire's own |
| PostToolUse, for Edit and Write | Checkpoints the wire in the background |
| PostToolUse and PostToolUseFailure, for Bash and PowerShell | When a command failed and was refused a write, says whether a read-only link caused it and which `xt own` fixes it (for a Git command that stopped half way, also how to abort it and `xt own --for <commit>`); after a command that did not fail, only for an output line that reports a refusal and names a path that is read-only here. When a command failed saying that a path is outside its folder or behind a link, and names a path behind a read-only link, names the `xt own --deep` that makes the folder real. When `xt build` failed inside a command that did not (a pipe, `;` or `\|\| true` after it), says that the build failed and with which exit code. Once per session, after Cargo built or tested outside `xt build`, says to use it |

The owner's commands (`xt init`, `xt agents install`, `xt volume` other than `status`,
`xt gc`, `xt golden`, `xt unlock`, `xt check`, `xt wire migrate`, `xt build --trim`, `xt build --trim-all`,
`xt cache --trim`) run through the hook when `XT_OWNER=1` is set, in the environment or
in front of the command (`$env:XT_OWNER=1; xt gc` in PowerShell). `XT_ALLOW_MAIN=1` lets
a session in a wire edit the main folder.

The section `xt agents install --instructions` adds to `AGENTS.md` is short: a table with
the command for each kind of work (reading, compiled code, timings, landing, waiting) and
the rules every agent needs every time. `xt agents guide` lists the topics of the rest, and
`xt agents guide <topic>` prints one: `wires`, `files`, `plug`, `builds`, `search`,
`removal`, `mcp` or `feedback`. `xt agents guide all` prints everything.

### MCP server

`xt mcp` serves these tools over stdio. Add it with `xt agents install --mcp` for
Claude Code and `--antigravity` for Antigravity. `xt mcp --repo <folder>` serves that
repository when the server is started outside it; started inside, it uses the folder
it was started in. The Antigravity plugin passes `--repo`, because Antigravity does not
say which folder it starts servers in.

`tools/list` names the tools agents use most, with short descriptions, because a client
keeps that list in front of its model for the whole session: `status`, `wire_new`,
`wire_drop`, `wire_seed`, `own`, `build`, `plug`, `plug_queue`, `job`, `sync`,
`evidence_add`, `artifact`, `search`, `task_list`, `task_update`, `health` and `xt_cli`,
plus `feedback` and `feedback_list` where feedback is on. That is about 13,000
characters, where a tool for every command came to 104,000. Nothing else is lost: the
server still takes every tool and argument by name, `xt_cli` runs any command, and
`xt mcp --all-tools` lists everything, for a client that only calls what is listed.
In a `.mcp.json`, that is `"args": ["mcp", "--all-tools"]`.

Human-only purge is excluded. Use `xt_cli` with `["purge","--dry-run"]` to preview it.
The unlisted tools follow their CLI names, for example `wire_wait`, `task_import`,
`note_show`, `scratch_remove`, `agents_guide` and `volume_status`, and take the same
arguments. Use underscores for field names, strings for option values (including
durations and counts), booleans for switches and string arrays for repeated options.
Pass `json: true` to request machine-readable output where supported. The table below
covers the tools with specialized results.

Use `xt_cli` to supply any noninteractive CLI options exactly. Provide
`args` without the program name, for example `["wire","seed","--all"]` or
`["checkpoint","--all"]`. Use `["build","--help"]` for command help. The
server calls its own executable with an argument vector. It refuses nested
MCP servers, interactive terminal mode, internal workers and a build
`--repo` override. Use the listing tools for the terminal views. Use
`wire` to select an existing checkout. Hook calls take an event object in
`input`. Feedback operations require feedback to be enabled in the repository.

Only connect trusted clients. The server can run programs with its account's
permissions through builds, locks and plug checks. For setup changes, hook
events, installation, storage management and other owner operations, start a
separate server with `XT_OWNER=1` after the owner authorizes the action.
Ordinary installations leave this unset. `init` with `show: true`, volume
status and volume dry runs are available without it. Owner checks help
prevent accidental changes. They do not sandbox commands.

Use the following arguments with the named tools.

| Tool | Example arguments | Result |
|---|---|---|
| `wire_new` | `{"name":"loader","description":"Verify the new asset loader with packaged game tests","background":true}` | Poll `job` before editing. Use `verify: true` for an additional Git check. |
| `health` | `{"wire":"loader","head":"<full commit ID>"}` | Returns server version, repository, trunk ancestry, active plug tickets and the latest attempt for that wire. |
| `job` | `{"job_id":"j1","wait_ms":60000}` | Returns the original result with its error flag, or `running` with `stage`, `path`, `elapsed_s` and `usual_s`. Without `job_id`, lists the jobs of the last day. |
| `build` | `{"wire":"loader","command":["cargo","test"],"exclusive":true,"background":true}` | Uses the same queue, all-slot barrier and load monitor as the CLI. |
| `lock` | `{"name":"device","command":["python","test.py"]}` | Holds the named lock while running the program. |
| `plug_queue` | `{}` | Lists ordered tickets, including the progress of a long save. |
| `seed_group` | `{"group":"game","paths":["assets/maps","assets/music"]}` | Returns `before`, `after` and `added_to_seed_list`. The default is a preview. Set `dry_run: false` on an owner server to append and deduplicate. Use `wire_seed` to hydrate existing wires. |

Add `background: true` to a slow operation to get a `job_id` at once. The
work runs as a process of its own and keeps its result in the repository.
Read it with `job` on any connection to the repository, or with
`xt job <id>` in a shell (`--wait 10m` waits for it).
A poll waits zero milliseconds by default and up to 60000 on request.
Eight jobs can run at once per server. Results are kept for seven days, the
last 200 at most. For the CLI's detached `wire new --background` workflow
use `wire_wait` instead.

Whether a job goes on when the connection or the server is lost depends on the
program that runs the server. It goes on when that program only closes or
stops the server, with or without the processes below it. Codex 0.166 on
Windows holds each server in a job object that ends everything the server
started and lets nothing leave, so there the job ends too. The reply that starts a job says
which it is, and so does `jobs_outlive_connection` in `health`. A job that
was ended, or stopped by a reboot, is reported as `interrupted` with the
stage it was in. Trunk moves only when a plug lands, so an interrupted plug
that has not landed can be repeated.

The server does not end on a message it cannot read, on a tool's internal
error, or when its client stops reading its standard error. It keeps a log
in `.git/crosstalk/mcp/`, which `health` names: when it started, each call,
the progress of the work and why it ended. A log without an end belongs to a
server that was stopped from outside.

If a transport closes, the write may already have completed. Reconnect or
restart the server from the same checkout. Call `job` without `job_id` to
find a background job and its result. Use MCP `ping` to check transport
and `health` to confirm the repository and version. For an interrupted plug
that was not a job, pass `wire` and the full `head` from the original clean
preview to `health`.

1. Wait if the matching ticket is in `queue`. A missing ticket by itself
   does not establish whether the plug landed.
2. If `trunk_contains_head` is true, inspect the landing and evidence. The
   commit is already included. The latest `last_plug` record is by wire name
   and may belong to a different attempt.
3. A null ancestry result means unknown. Verify the original commit first.
   If ancestry is false, inspect the current wire tip, checks and a fresh
   preview before deciding to retry. Check other interrupted writes against
   current tasks, wires or artifacts first. No writes replay automatically.

If MCP is unavailable, inspect `xt plug --queue`, `xt status` and Git history
on the recorded trunk. The main worktree can lag behind a landing.

During maintenance the queue lists a single activity with its occupied slot
count. A successful `--take` message means publication finished and the
outputs are available while cleanup continues. Check the final exit status.

The CLI-backed tools return `exit_code`, `output`, `stderr` and `truncated`
in structured content. Each output stream retains its last 512 KiB. Complete
JSON output requested with `--json` is parsed. A nonzero exit sets `isError`.
Use the specialized `plug` tool for landing states and timing details.

| Tool | Same as | Arguments |
|---|---|---|
| `status` | `xt status` plus the session's rules, once per connection | `all`, `quick`, `verbose`, `model`, `session`, `transcript` |
| `wire_new` | `xt wire new` | `name`, `description`, `from`, `full`, `verify`, `light`, `no_seed`, `seed_groups`, `no_build_output`, `carry`, `own` |
| `wire_describe` | `xt wire describe` | `description`, `wire` |
| `wire_ready` | `xt wire ready` | `note`, `clear`, `wire` |
| `wire_seed` | `xt wire seed` | `wire`, `groups`, `paths` |
| `feedback` | `xt feedback add`, offered only where feedback is on | `text`, `kind`, `about`, `same_as`, `wire` |
| `feedback_list` | `xt feedback list` and `guide`, offered only where feedback is on | `guide`, `all`, `id` |
| `feedback_mark` | `xt feedback mark`, offered only where feedback is on | `ids`, `state`, `note`, `version`, `wire` |
| `plug` | `xt plug` | `wire`, `keep_wire`, `checks`, `retries`, `evidence`, `evidence_note`, `dry_run`, `with`, `run_checks`, `group`, `cancel` |
| `sync` | `xt sync` | `from`, `wire` |
| `own` | `xt own` | `paths`, `deep`, `for`, `like`, `wire` |
| `checkpoint` | `xt checkpoint` | `restore`, `wire` |
| `note_add` | `xt note add` | `topic`, `text`, `wire` |
| `note_search` | `xt note list`, `show` and `search` | `query`, `topic` |
| `search` | `xt search`, and `xt index --skipped` | `query`, `what`, `in`, `limit`, `skipped` |
| `task_list` | `xt task list` and `show` | `all`, `id` |
| `task_add` | `xt task add` | `title`, `note`, `wire` |
| `task_update` | `xt task update`, `claim` and `done` | `id`, `status`, `progress`, `note`, `owner`, `takeover`, `wire` |
| `wire_drop` | `xt wire drop` | `name`, `dry_run`, `force`, `verbose`, `stop_orphans`, `keep`, `allow_large_keep`, `scratch`, `group`, `when_free` |
| `wire_checks` | `xt wire checks` | `add`, `remove`, `wire` |
| `scratch_add` | `xt scratch add` | `path`, `wire` |
| `evidence_add` | `xt evidence add` | `files`, `name`, `note`, `wire`, `landing` |

A tool that acts on one wire uses the wire the server was started in. `wire` names
another, so the tools also work when the session started in the main folder. The
tools that write (`wire_new`, `wire_describe`, `note_add`, `task_add`,
`task_update`, `plug`) also take `model`, `session` and `transcript`, which are recorded with
what they write. Given once, they are kept for the rest of the connection, as
`xt whoami` keeps them for a shell.

Every tool returns readable text, `isError` and `structuredContent.state`.
The default states are `ok` and `error`. An explicit unknown wire is an error.
Omit `wire` to sign notes and task changes from the current folder.

| Tool | Reading the result |
|---|---|
| `plug` preview | Set `dry_run: true`. Both `with` and `run_checks: true` require it. `ready` means the merge is clean and no checks ran. `passed` means the requested checks ran successfully. `preview` holds file lists, planned checks and results. |
| `plug` landing | Only `landed` advanced trunk. The result includes the commit, checks and disposition of the wire. `up_to_date` means there was nothing new to land. The landing records the calling agent's identity. |
| `plug` failure | Conflicts and failed checks set `isError` with `conflict` or `failed`, including in previews. Preview also reports `uncommitted` or `unknown` if it cannot establish a clean merge. |
| `wire_new` | `created` includes the wire, branch and path. `incomplete` is an error with the same details. Inspect the existing wire before retrying. |
| `wire_drop` | A dry run reports `ready` or `blocked`. Check `blocked` and `errors` for the affected wires. An immediate successful removal reports `removed`. |
| `task_list`, `task_add`, `task_update` | Read `tasks` for a list or `task` for an individual task. Claim with `status: "doing"`. An ownership conflict returns `owned` with the current `owner` and task `id`. Pass `takeover: true` only for an agreed handoff. |

### The shared volume

- `xt volume create --file <path>` makes a ReFS Dev Drive in a new virtual disk file.
  `--size-gb` (default 100, minimum 50), `--letter` (default X), `--fixed`, `--dry-run`.
  A file that grows as used gets 1 MB blocks: room freed inside goes back to the host
  only a whole block at a time, and ReFS frees room in pieces of about a megabyte, so
  with Windows' default of 32 MB almost nothing ever comes back.
- `xt volume status` shows how much room the file takes on the host disk, and its block
  size, warning when it is too large for compacting to give room back. It takes
  `--letter` and `--file` too.
- `xt volume grow --size-gb <n>` makes the volume larger: it detaches it, enlarges its
  file, attaches it again and lets its partition fill the new room. `xt volume
  compact` gives the host disk back room freed inside a volume that grows as used: it
  retrims the live volume, so that ReFS tells the file which room it freed, then
  locks the volume exclusively, then mounts the image read-only without a
  drive letter for Full optimization. This prevents a fallback to Prezeroed
  mode. It restores the normal mount in a finally block. `xt volume status`
  shows allocated host bytes, space used inside and the gap. The gap is an
  estimate. Compare host allocation before and after a pass to measure recovery.
- From the main folder outside the volume, an owner can keep
  `xt volume compact --queue` (also `--when-idle`) or
  `xt volume grow --size-gb 300 --queue` running for up to a day. Use the
  intended new capacity for growth. Commands wait in arrival order. Each owns
  its own arguments and asks for administrator consent when ready. No queued
  command text is executed by a privileged service. Ctrl+C while waiting
  cancels that request. A stale file cannot hold the queue open.
  Two idle checks 30 seconds apart precede a queued operation. An open file
  blocks detachment. Existing jobs can finish. New builds, wire creation,
  plugs and checks wait for up to ten minutes per hourly request window.
  When the notice appears in status, MCP or the hooks, finish current work,
  save edits, and move shells off the volume. Editors and terminals can hold
  the disk open even when idle. Check `xt status` from main before resuming.
  For periodic operation, leave `xt volume compact --watch` running in an elevated owner terminal.
  It checks every 15 minutes for at least 8 GiB between the host file size
  and used space, requires the same two idle observations, then waits a
  day after success. Stop with Ctrl+C while waiting. It installs no task.
  Preview with `--dry-run`. A normal build never detaches the disk.
  Without a queue, a busy disk stops the request immediately. Removing a volume
  always requires a separate owner decision.
- `xt status` and `xt doctor` warn when the wires' volume has less than 15% free (or
  `xt init --min-free-gb <n>`; 10 GB when the wires are not on a volume of their own),
  and say whether the disk holding its file has room for it to grow. When that disk
  has less than 20 GB free, the volume counts as short whatever room it has inside:
  builds, plugs and `xt gc` give back all build data nobody has used for a day, so that
  the file stops growing, and `xt status` says to run `xt volume compact`.
- `xt volume remove --yes` detaches the volume and deletes its file, with everything
  on it. `--dry-run` shows the steps. Inside a repository it uses that repository's
  volume file. From anywhere, `--letter X` removes the volume mounted at that drive
  letter, and `--file <path>` names the file directly.
- `--letter` only accepts a volume that lives inside a virtual disk file. For a real
  disk or partition `xt` refuses and changes nothing.
- Given `--volume-file` at `xt init`, `xt` attaches the virtual disk whenever the
  volume is missing, asking for administrator rights only if Windows requires them.

### Package caches and temporary files on the volume

Wires build on the volume, but tools keep their downloads and scratch files on the
system drive unless told otherwise. With a cache folder set, every command Crosstalk
runs (`xt build`, `xt lock`, plug checks) and every Claude Code session it starts gets
these variables, each pointing at a folder inside it:

| Variable | Folder | Used by |
|---|---|---|
| `CARGO_HOME` | `cargo` | Cargo's registry, downloaded crates and Git dependencies |
| `BUN_INSTALL_CACHE_DIR` | `bun` | Bun's package cache |
| `npm_config_cache` | `npm` | npm's cache |
| `PIP_CACHE_DIR`, `UV_CACHE_DIR` | `pip`, `uv` | Python packages |
| `NUGET_PACKAGES` | `nuget` | .NET packages |
| `TEMP`, `TMP`, `TMPDIR` | `tmp/xt-<id>` | Disposable files for a command or session |

Keep durable results in the wire, registered scratch or landing evidence.
Choose a folder outside managed TEMP when registering scratch.
Commands release their private directory when they finish. SessionStart assigns
one to a Claude Code session with a session ID and SessionEnd cleans it up.
Refresh installed hooks and open a new session to pick up the change. On Windows
later builds, wire creation and GC retry abandoned directories. A matching
ownership record and marker are required. `xt du` lists the largest temporary
folders separately and `xt du --json` includes all measured temporary folders.
Untracked legacy folders require review unless an owner opts into the
narrow duplicate-input check described below.

#### Playtest retention

The owner can opt in with `xt init --playtest-project C:\Games\Demo\Demo.yyp`.
Use a real, unlinked source project outside TEMP with a name made of letters,
digits, underscores or hyphens. Check the setting with `xt init --show` and
turn it off for future runs with `xt init --playtest-project none`.

For a project named Demo, put named tests in `TEMP/demo-play/<run>` or another
top-level folder starting with `demo-`. Within an owned command or session,
Crosstalk moves results to `<cache>/playtest-results/<id>/<group>/<run>`
before releasing TEMP. It keeps saves, logs, screenshots and server data
beside a disposable `Demo/Demo.yyp` mirror. Embedded save and capture folders
are rescued too. GameMaker sprite frames stay disposable. Keep source edits
in a wire. If a move fails, cleanup leaves the receipt and remaining TEMP
for a retry. Retained results count against storage and do not expire.
Ordinary TEMP outside the configured groups remains disposable.

For older runs directly under `<cache>/tmp/demo-*/<run>`, results stay in
place. A run must have a log.txt, a local, shots or data folder, an air.toml
and a mirrored Demo.yyp identical to the configured source. After at least
24 hours of inactivity, maintenance checks one eligible run per periodic
pass. `xt gc --dry-run` previews and `xt gc` checks all eligible runs.
Only byte-identical files in project input directories can be removed.
Changed files, linked trees, evidence, unverified caches and busy runs are
skipped. The one-time cleanup of previously reviewed build output is separate.


```powershell
xt init --cache-dir X:\cache
```

- A repository first set up with `--volume-file` gets `cache` at the root of the
  volume, shared by every repository on it. `--cache-dir none` turns it off.
  `xt doctor` shows where caches go and suggests the folder when there is none.
- The first command that needs it copies Cargo's downloads (`registry/index`,
  `registry/cache`, `git/db` and the settings files) from the Cargo home in use, so
  `--offline` builds keep working. Unpacked sources are made again from them. A copy
  cut short carries on the next time.
- Claude Code sessions get the variables through the session-start hook, so a plain
  `cargo build` in an agent's shell uses them too. Cargo moves there only once the
  copy has been made.
- Nothing machine-wide changes. A terminal you open yourself, and agents without the
  hook, still use the system drive unless they go through `xt build`. Programs from
  `cargo install` stay where `PATH` finds them; new ones go to the new Cargo home.

### How it stays fast

- **One base, many trunk commits.** A base is every file of one commit written out,
  and building one is the slowest thing `xt` does. Trunk moves with every plug, so a
  new wire is made from the newest base that exists plus only the files that differ.
  A new base is built when there is none, or when more than 800 files differ
  (`XT_BASE_DELTA` changes that number; 0 always builds an exact base).
- **Plugs without a working tree.** The merge is worked out inside Git's object store.
  A conflict is reported at once. With no checks configured, the plug lands without
  any scratch worktree. With checks, the gate lane is brought straight to the merged
  commit, so the checks run on the very commit that lands.
- **Warm checks.** The gate lane always sits at the same path, so build output saved
  from one passing plug is fully valid for the next: Cargo rebuilds only what changed.
  The lane is kept from plug to plug, with a record of the commit it holds, so a plug
  rewrites only the files that differ from the last one, as a build slot does. Files
  Git ignores that a check left there stay, as in a slot. Where the lane is made
  anew (the first plug, a lane an older xt made with links, or when its record does
  not match), its file and folder times are put right first: files the saved output
  was built from get back the time they had then, changed ones get the time of now,
  every folder the lane made gets a time older
  than any build, and a folder that gained or lost a file gets the time of now. A
  build script that watches a folder (`rerun-if-changed=<folder>`) then runs again
  only when something in it changed: a plug that changes no Rust no longer rebuilds
  a program whose build script watches a folder (about 45 s of each such plug, where
  it was measured).
  `XT_COLD_CHECKS=1` makes a plug rebuild the workspace's own crates anyway.
- **Hooks that do not hold up the queue.** When a plug or `xt sync` updates files, the
  repository's `post-merge` hook is run afterwards in the background. Git LFS installs
  one, and it takes seconds in a large repository.
- **Few Git calls.** Starting Git costs far more than what it then does, so refs, the
  worktree list and the repository's location are read from Git's own files, and
  what must be asked of Git is asked once.
- **Status that skips what cannot change.** A folder that is still a link shows the
  protected base, so `xt` asks Git about the real top-level entries only.
- **Checkpoints of what changed.** Only the changed paths are added to a checkpoint,
  where `git add -A` used to look at every file again.

Set `XT_TRACE=1` before any command to see every Git call and step with its time.

### Deleting Crosstalk's folders by hand

Each base is write-protected against everyone, you included, so Explorer and
`Remove-Item` refuse to delete it. `xt unlock <folder>` lifts that protection from
every base at or under the folder, and deletes nothing itself:

```powershell
xt unlock X:\some-old-folder
```

After that the folder can be deleted with ordinary tools. It works from anywhere, on
any folder, for leftovers of a repository that no longer exists.

- It refuses to unlock a base that this repository's wires still link into, because
  those wires could then change files they share. Remove the wires first, or pass
  `--force`. It cannot know about the wires of another repository.
- A base that `xt` uses again is protected again.
- The protection cannot simply allow a delete from the top: wires reach a base through
  folder links, so a delete that was allowed would also work through a wire.

Removing a volume loses the wires on it. Commits, notes and checkpoints are in the
repository's own `.git` and are not affected. A volume created again at the same path
and letter works with the existing settings; bases are rebuilt when next needed.

## Command reference

| Command | What it does |
|---|---|
| `xt --interactive` (`-i`) | Shows the wires, tasks, notes, feedback, builds and landings as views to scroll, filter and open with the keys or the mouse. With `status`, `wire list`, `task list`/`show`, `note list`/`show`, `feedback list`/`show` `build --queue` or `plug --queue`, opens there |
| `xt init [options]` | Sets up a repository, or changes its settings. `--check`, `--check-when`, `--add-check`, `--add-check-when`, `--remove-check <n or command>`, `--check-order fastest\|given`, `--own`, `--add-own`, `--remove-own`, `--keep`, `--keep-limit-gb`, `--seed`, `--cache-dir <folder or none>`, `--feedback on\|off`; `--show` prints the setup as one command |
| `xt agents install` / `print` / `instructions` / `guide` | Connects agents, shows the hook settings, prints the `AGENTS.md` section, or prints the details for agents. `--mcp`, `--antigravity`, `--instructions`, `--shared`, `--refresh` (refreshes existing integrations and every existing wire in place) |
| `xt wire new <name>` | Creates a wire, saying each stage as it goes. `--description "<8 to 32 words>"`, `--from <wire, branch or commit>`, `--carry <path>`, `--own <path>`, `--verify`, `--full`, `--no-build-output`, `--light` (no build output and no seed list) |
| `xt wire describe "<words>"` | Says what a wire is for. `--wire <name>` |
| `xt wire seed` | Brings the seed list's files into a wire that lacks some; files it has stay. `--wire <name>`, `--all` (all wires, idle slots, and gate lane). `--list` prints the list |
| `xt wire path [<name>]`, `xt wire show [<name>]` | Prints a wire's folder; or the wire in full: folder, branch, purpose, state and what needs doing |
| `xt wire list` | Lists every worktree of the repository, with what each wire is for |
| `xt wire drop <name>...` | Removes wires. `--dry-run` shows what would happen; `--force` saves uncommitted work as a checkpoint, then removes it; `--keep <pattern>` moves ignored files out first; `--allow-large-keep`; `--scratch keep\|delete`; `--group` takes the lanes too; `--stop-orphans` stops processes nothing waits for; `--when-free` removes it now if nothing uses it, else once nothing does |
| `xt wire checks` | Lists, or with `--add <command>` and `--remove <command or all>` sets, the checks this wire's plug runs beside the repository's. `--wire <name>` |
| `xt scratch add` / `list` / `remove` | Records folders outside a wire that hold its output. `--wire <name>`; `remove --delete` also deletes the folder, `--dry-run` shows its size |
| `xt wire trim [<name>...]` | Removes build output that is cheap to make again |
| `xt wire migrate <name>` | Moves an adopted worktree onto the wires' volume. `--keep <pattern>`, `--dry-run` |
| `xt wire ready ["<what it waits for>"]` | Marks a wire as finished and waiting for a review or go-ahead; `xt status` shows it. `--clear`, `--wire <name>` |
| `xt plug` | `--queue` lists live plugs. Merges the wire onto trunk, runs the checks, lands it if they pass, then removes the wire. `--keep-wire`, `--check <command>`, `--retries <n>`, `--evidence <file>`, `--evidence-note "<text>"`; `--dry-run` says what would run, which changed files no check covers and which ready wires change the same files, with `--with <wire>` to merge others first and `--run-checks` to run the checks on the result |
| `xt evidence add <file>...` / `list` | Keeps files, or a note (`--note "<text>"`), with a landing as evidence, or lists them. In a wire they wait with it and go with its landing. `--landing <last, commit or wire>`, `--all` |
| `xt check` | Runs the trunk checks against trunk. `--if-due` |
| `xt cache` | What the shared Rust compile cache holds, and how often it saved a compile. `--trim` removes what no wire can use (and the least recently used when the volume is short); `--clear` |
| `xt whoami` | Shows, or with `--model`, `--session`, `--transcript` keeps, who is recorded as writing. `--env` prints `XT_*` lines |
| `xt sync` | Merges the latest trunk into the wire; in the main folder, brings the folder up to trunk. `--from <wire, branch or commit>` merges that instead |
| `xt own <path>...` | Makes protected paths editable. `--deep`, `--for <ref>`, `--like <wire or commit>` |
| `xt build -- <command>` | Options include `--heavy`, `--short`, `--low-contention` and `--replace` for output folders. Runs a command in a build slot with fair turns and short-job backfilling; with warm builds on, `cargo` from a wire runs in the slot's warm folder, and `--take <path>[=<where>]` copies a built file into the wire. Ends with a line saying how the command ended and naming the files copied back into the wire. `--queue` shows the line with time estimates; `--exclusive` takes every slot and reports other processes' load; `--max-hold <time>` stops a command that runs too long, and without it a lease from the command's usual time stops one that hangs (`--max-hold none`: no limit); `--here`, `--warm`, `--warm-up`; `--with <path>` lends the build folder an ignored file or folder for that build; `--trim` and `--trim-all` trim the slots' warm folders; `--repo <folder>` from outside the repository |
| `xt lock <name> -- <command>` | Runs a command while holding a named lock |
| `xt job [<id>]` | Shows an operation an MCP call started in the background, with its result, or lists those of the last day. `--wait <time>` waits for it; exits with 1 when it failed or was interrupted |
| `xt search <words>` | Finds words and declared names in trunk, every wire and the notes. `--what`, `--in`, `--limit` |
| `xt index` | Brings the search index up to date and shows what it holds. `--rebuild`, `--skipped` |
| `xt note add` / `list` / `show` / `search` | Shared notes |
| `xt task add` / `list` / `show` / `update` / `claim` / `done` / `import` | Tasks with status, owner, progress, times and authors. `claim` and `update` accept `--takeover` for handoffs |
| `xt feedback guide` / `add` / `list` / `show` / `report` / `mark` | Feedback on Crosstalk from agents, where the owner has turned it on: how to write it, writing it (`--kind`, `--about`, `--same-as <id>`), the entries (`--all` includes resolved ones), the owner's Markdown report of new entries (`--out <file>`, `--all`), and marking entries `read`, `resolved` (`--in <version>`, `--note`) or `open` |
| `xt web` | Writes the read-only page of tasks, wires and notes and prints its path. `--open` |
| `xt checkpoint` | Saves uncommitted work. `--restore`, `--all` |
| `xt golden save` | Saves build output for new wires, beside what plugs save. `--from <folder>` |
| `xt adopt [folder]` | Registers a worktree made by something else |
| `xt status` | Where you are, what your wire needs and which wires have work. `--all` shows every wire in full, seeds, storage, what the last plug ran and unmanaged worktrees. `--quick`, `--verbose` |
| `xt agents guide [<topic>]` | The details for agents by topic; without one, the list of topics |
| `xt du` | What each wire owns alone, and the rest of Crosstalk's room |
| `xt doctor` | Explains the storage mode, the checks, the saved build output, and anything limiting them |
| `xt purge [--dry-run]` | Human-only cold reset of managed caches and confirmed idle landings. |
| `xt gc [--dry-run] [--reclaim]` | Use `--reclaim` only for idle Cargo intermediates. By default removes leftovers, trims idle wires and the build slots, reclaims idle surplus slots, removes old kept files and kept compiles no wire can use. `--landed` also removes finished wires |
| `xt unlock <folder>` | Lifts the write protection of the bases under a folder so it can be deleted by hand. `--force` |
| `xt update` | Checks GitHub releases/tags (`--check`) or upgrades `xt` and existing wires in place (`--tag <vX.Y.Z>`, `--from <file>`, `--no-sync`) |
| `xt volume create` / `status` / `grow` / `compact` / `remove` | Makes, inspects, enlarges, compacts or deletes the shared volume |
| `xt mcp` | Runs the MCP server. `--repo <folder>`, `--all-tools` to list a tool for every command |

## Where things live

| What | Where |
|---|---|
| Settings and state | `<repository>/.git/crosstalk/` |
| Trunk | the Git ref `refs/crosstalk/trunk` |
| Notes and tasks | the Git ref `refs/crosstalk/notes` |
| Page of notes and tasks | `<repository>/.git/crosstalk/web/index.html`; safe to delete, it is written again |
| Package caches and temporary files | the folder given as `--cache-dir`, when set |
| Search index | `<repository>/.git/crosstalk/search-3.db`; safe to delete, it is rebuilt |
| Checkpoints | Git refs under `refs/crosstalk/keep/` |
| Wires | the folder given as `--wires-root` |
| Bases, saved build output, scratch worktrees | the folder given as `--xt-dir` |
| Check logs | `<repository>/.git/crosstalk/logs/` |
| Background jobs of MCP calls, with their results | `<repository>/.git/crosstalk/jobs/` |
| Logs of the last 50 MCP servers | `<repository>/.git/crosstalk/mcp/` |
| Record of the last 200 plugs | `<repository>/.git/crosstalk/landings.jsonl` |
| Record of the last 100 trunk-check runs | `<repository>/.git/crosstalk/trunk-checks.jsonl` |
| Evidence kept with landings | `<repository>/.git/crosstalk/evidence/<commit>/` |
| Disk growth samples and active estimates | `<repository>/.git/crosstalk/growth.json` |
| How long each build took, for the queue's estimates | `<repository>/.git/crosstalk/builds.jsonl` |
| Feedback from agents, one file per entry | `<repository>/.git/crosstalk/feedback/` |
| What `xt du` last measured, for `xt status` | `<repository>/.git/crosstalk/du.json` |
| Who each session is (`xt whoami`) | `<repository>/.git/crosstalk/sessions/`, the last one per wire in `sessions/by-wire/` and per program in `sessions/by-agent/` |
| Where removed wires' unlanded work ended, for their tasks | `<repository>/.git/crosstalk/dropped/` |
| Outputs being put in place by `--take` | `take\` in the folder given as `--xt-dir`, or `<repository>/.git/crosstalk/take/` for the main folder |
| Files kept from removed wires | `kept\` in the folder given as `--xt-dir` |
| The trunk checks' worktree | `check\trunk` in the folder given as `--xt-dir` |
| The shared Rust compile cache | `cache\rust` in the folder given as `--xt-dir`; safe to delete |
| Warm build folders, one per build slot | `slots\<n>` in the folder given as `--xt-dir` |
| Cargo settings that use it | `.cargo\config.toml` in the wires' folder and in the `--xt-dir` folder |

Commits, branches, notes and checkpoints are all in the repository's own `.git`. The
wires folder and the Crosstalk folder hold only files that can be made again, plus
whatever a wire has not yet committed or checkpointed.

## Limits

- A shell command that writes a protected file in place, such as a formatter, fails
  with "Permission denied" until `xt own` is run.
- Inside a folder link, Claude Code's Edit, Glob and `ls` do not work until `xt own`
  is run. The session note tells the agent so.
- A wire depends on its base. Deleting Crosstalk's folder breaks the wires that link
  into it. Committed work is always safe in the repository's own `.git`.
- Nothing blocks a direct commit in the main folder; such commits simply join trunk.
- `git stash` is shared between all worktrees. Agents are told not to use it in a
  wire, but nothing stops them.
- Checks run agent-written code with your privileges. Crosstalk is not a sandbox.
- The plug queue runs in the process that asked. If that process is killed mid-check,
  the plug is abandoned and its leftovers are cleaned up by the next plug.
- `xt du` measures what a wire owns on ReFS only; elsewhere it counts every byte a
  wire holds itself.
- The volume file grows faster than its contents and shrinks only with
  `xt volume compact`, which needs administrator rights and every wire idle, so it
  is not done by itself.
- `xt status` takes one to two seconds in a repository of 65,000 files, most of it in
  `git status`. `xt status --all` looks at every wire and takes several.
- Plugs land one at a time; compatible plugs are not batched.
- Block sharing is tested on Windows ReFS only. Linux and macOS are untested, as are
  Codex, Gemini CLI and opencode.
- Antigravity gets the MCP server and `AGENTS.md`, but not the hooks: it has no
  session note, its edits do not make protected files editable, and its shell does not
  get the cache folder.
- A wire cannot yet be created on an existing branch.
- The load an exclusive run reports, the agent session of each process, and the
  queue's time estimates are Windows only so far. Processes that leave the run's job
  on purpose (a compiler cache's server) count as other processes.
- A process is named with its agent session only when it has `XT_SESSION` in its
  environment: started from a Claude Code session with Crosstalk's hook, or from a
  shell where it was set.
- Notes record the paths they mention only when the path is written out from the
  repository's top (`src/lib.rs`, not `lib.rs`).

## Removing Crosstalk from a repository

There is no uninstall command yet. By hand:

1. Remove every wire: `xt wire list`, then `xt wire drop <name>` for each.
2. Delete the `hooks` entries that mention `xt` from `.claude/settings.local.json`.
3. Delete the folder `<repository>/.git/crosstalk`.
4. Run `xt unlock <the Crosstalk folder>`, then delete the wires folder and the
   Crosstalk folder; or delete the whole volume with `xt volume remove --yes`.
5. Optionally delete the refs: `git for-each-ref refs/crosstalk` lists them, and
   `git update-ref -d <ref>` removes one. Notes and checkpoints live there.

### Windows startup compaction

For a dedicated dynamic ReFS VHDX labelled `Crosstalk`, use 64-bit Windows
PowerShell with the Hyper-V and Storage cmdlets available. Use the current
release on the host drive. From the extracted, trusted release folder, run
the following as the repository owner, replacing the example values.

```powershell
.\maintenance\Install-VolumeMaintenance.ps1 -Name Demo -Repository C:\Demo -Image C:\Disks\Demo.vhdx -Drive X
```

Use `-ValidateOnly` to check the mounted disk without installing anything.
The optional `-BusyPrograms @('runner.exe','game.exe')` also protects programs
that do not name the drive on their command line. Keep the main repository,
worker and VHDX file outside the managed volume. Use a unique profile name
per repository. The installer requests Windows consent, checks the worker
hash, pins the image and partition identities, and runs a non-destructive
check before registering a fixed SYSTEM task. No arbitrary command can be
queued for that task. Rerun this installer to update the worker after an
upgrade. Updating the CLI alone does not change scheduled tasks.

At startup, managed clients wait on the host before accessing the volume.
The worker restores the disk if needed and checks for at least 8 GiB of
potential savings. It checks existing jobs, queues, processes and disk
activity, then requires exclusive Windows access before detaching. Startup
allows about 90 seconds for quiet, then yields if still busy. After a safe
skip or optimization, the worker verifies the writable mount and signals
clients. If the worker never starts, the startup wait expires ten minutes
after boot. The actual optimization can take longer. Existing processes
and applications launched independently of Crosstalk are never suspended.

A repeating trigger checks every 15 minutes. Outside startup it waits a
day after successful optimization and requests up to ten minutes of quiet
per hour. Task Scheduler can report success for a safe deferral. Inspect
`maintenance.log` and `last-compaction.json` in
`%ProgramFiles%\Crosstalk Demo Maintenance` for activity and the measured
change in allocated bytes. To disable automatic maintenance when idle,
disable the matching task in Task Scheduler and remove its `boot.profile`
marker in the repository's `.git\crosstalk\maintenance-queue` folder.
