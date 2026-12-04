# Changelog

Crosstalk is a preview. Versions before 1.0 may change commands and the layout of
`.git\crosstalk` between minor versions; the notes below say when one does.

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
