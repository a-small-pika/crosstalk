//! End-to-end tests: each one builds a small Git repository in a temporary
//! folder and drives the real `xt` program against it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Lab {
    root: PathBuf,
    repo: PathBuf,
    /// Set for every `xt` this lab runs.
    env: Vec<(&'static str, &'static str)>,
}

impl Lab {
    /// A repository with `src/`, `docs/` and a top-level file, one commit.
    fn new(name: &str) -> Lab {
        let root = std::env::temp_dir().join(format!(
            "xt-test-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let repo = root.join("repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(repo.join("docs").join("guide")).unwrap();
        fs::write(repo.join("README.md"), "readme\n").unwrap();
        fs::write(repo.join("src").join("lib.txt"), "one\n").unwrap();
        fs::write(repo.join("src").join("other.txt"), "other\n").unwrap();
        for i in 0..5 {
            fs::write(repo.join("docs").join(format!("d{i}.md")), format!("doc {i}\n")).unwrap();
            fs::write(repo.join("docs").join("guide").join(format!("g{i}.md")), format!("guide {i}\n")).unwrap();
        }
        let lab = Lab { root, repo, env: Vec::new() };
        lab.git(&lab.repo, &["init", "-q", "-b", "main"]);
        for (k, v) in [("user.name", "Tester"), ("user.email", "t@example.com"), ("core.autocrlf", "false")] {
            lab.git(&lab.repo, &["config", k, v]);
        }
        lab.git(&lab.repo, &["add", "-A"]);
        lab.git(&lab.repo, &["commit", "-q", "-m", "base"]);
        lab
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let mut out = Command::new("git").current_dir(cwd).args(args).output().unwrap();
        // A virus scanner can hold a file Git has just written for a moment
        // (on hosted Windows runners): try again before calling it a failure.
        for _ in 0..5 {
            if out.status.success() || !String::from_utf8_lossy(&out.stderr).contains("Permission denied") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            out = Command::new("git").current_dir(cwd).args(args).output().unwrap();
        }
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn xt(&self, cwd: &Path, args: &[&str]) -> Output {
        // Cargo as on a developer's machine: plain output, so that tests can
        // look for words in what it prints, and incremental builds on. CI
        // changes both, and Cargo 1.100 turns incremental off when `CI` is set.
        Command::new(env!("CARGO_BIN_EXE_xt"))
            .current_dir(cwd)
            .env("CARGO_TERM_COLOR", "never")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CI")
            // Run from Claude Code, the tests would be signed with its session.
            .env_remove("CLAUDE_CODE_SESSION_ID")
            // Keep tests network-free and isolated from the user's update cache.
            .env("XT_NO_UPDATE_CHECK", "1")
            .env("XT_UPDATE_CACHE", self.root.join("update-check.json"))
            .envs(self.env.iter().copied())
            .args(args)
            .output()
            .unwrap()
    }

    /// Run `xt` and require success; returns stdout.
    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.xt(cwd, args);
        assert!(
            out.status.success(),
            "xt {args:?} failed: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn wire(&self, name: &str) -> PathBuf {
        self.ok(&self.repo, &["wire", "new", name, "--verify"]);
        self.repo.join(".claude").join("worktrees").join(name)
    }

    fn base_tree(&self) -> PathBuf {
        let bases = self.root.join("repo.xt").join("base");
        let newest = fs::read_dir(bases)
            .unwrap()
            .flatten()
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).unwrap())
            .unwrap();
        newest.path().join("tree")
    }

    fn commit_all(&self, cwd: &Path, message: &str) {
        self.git(cwd, &["add", "-A"]);
        self.git(cwd, &["commit", "-q", "-m", message]);
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        // Bases are write-protected; lift that before deleting the folder.
        if cfg!(windows) {
            let _ = Command::new("icacls")
                .arg(&self.root)
                .args(["/remove:d", "*S-1-1-0", "/T", "/C", "/Q"])
                .output();
        } else {
            let _ = Command::new("chmod").args(["-R", "u+w"]).arg(&self.root).output();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn append(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    fs::OpenOptions::new().append(true).open(path)?.write_all(text.as_bytes())
}

#[test]
fn wire_is_a_clean_worktree_and_can_be_dropped() {
    let lab = Lab::new("basic");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    assert_eq!(lab.git(&wire, &["status", "--porcelain"]), "");
    assert_eq!(lab.git(&wire, &["branch", "--show-current"]), "wire/alpha");
    assert!(lab.ok(&lab.repo, &["wire", "list"]).contains("alpha"));

    // Uncommitted work blocks removal.
    append(&wire.join("src").join("lib.txt"), "edit\n").unwrap();
    assert!(!lab.xt(&lab.repo, &["wire", "drop", "alpha"]).status.success());
    lab.git(&wire, &["checkout", "--", "."]);
    lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!wire.exists());
}

#[test]
fn folder_link_protects_the_base_until_owned() {
    let lab = Lab::new("link");
    lab.ok(&lab.repo, &["init", "--link", "docs"]);
    let wire = lab.wire("alpha");
    let doc = wire.join("docs").join("guide").join("g1.md");
    assert_eq!(fs::read_to_string(&doc).unwrap(), "guide 1\n");
    assert_eq!(lab.git(&wire, &["status", "--porcelain"]), "");

    assert!(append(&doc, "nope\n").is_err(), "a write through a folder link must fail");
    assert!(fs::remove_file(&doc).is_err(), "a delete through a folder link must fail");

    lab.ok(&wire, &["own", "docs/guide/g1.md"]);
    append(&doc, "mine\n").unwrap();
    assert_eq!(lab.git(&wire, &["status", "--porcelain"]), "M docs/guide/g1.md");
    let base_copy = lab.base_tree().join("docs").join("guide").join("g1.md");
    assert_eq!(fs::read_to_string(base_copy).unwrap(), "guide 1\n");

    // Removal never follows a link into the base.
    lab.git(&wire, &["checkout", "--", "."]);
    lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(lab.base_tree().join("docs").join("d0.md").is_file());
}

#[test]
fn hard_links_are_visible_protected_and_ownable() {
    let lab = Lab::new("hard");
    lab.ok(&lab.repo, &["init", "--hardlink", "--real", "src"]);
    let wire = lab.wire("alpha");
    let doc = wire.join("docs").join("d2.md");
    assert!(doc.is_file() && !fs::symlink_metadata(wire.join("docs")).unwrap().file_type().is_symlink());

    assert!(append(&doc, "nope\n").is_err(), "a hard-linked file must refuse in-place writes");
    append(&wire.join("src").join("lib.txt"), "fine\n").expect("a real folder is writable");
    append(&wire.join("README.md"), "fine\n").expect("top-level files are writable");

    lab.ok(&wire, &["own", "docs/d2.md"]);
    append(&doc, "mine\n").unwrap();
    assert!(append(&wire.join("docs").join("d3.md"), "nope\n").is_err(), "neighbours stay protected");

    fs::remove_file(wire.join("docs").join("d4.md")).expect("deleting a hard link is allowed");
    let base = lab.base_tree().join("docs");
    assert_eq!(fs::read_to_string(base.join("d2.md")).unwrap(), "doc 2\n");
    assert!(base.join("d4.md").is_file());

    lab.ok(&wire, &["own", "--deep", "docs/guide"]);
    append(&wire.join("docs").join("guide").join("g0.md"), "mine\n").unwrap();
}

#[test]
fn plug_lands_and_the_main_folder_follows() {
    let lab = Lab::new("plug");
    lab.ok(&lab.repo, &["init", "--check", "git --version"]);
    let wire = lab.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "add two");

    let out = lab.ok(&wire, &["plug", "--keep-wire"]);
    assert!(out.contains("Landed"), "{out}");
    // A landing says exactly what was run, and that nothing else was.
    assert!(out.contains("`git --version`") && out.contains("Nothing else was tested"), "{out}");
    assert_eq!(fs::read_to_string(lab.repo.join("src").join("lib.txt")).unwrap(), "one\ntwo\n");
    assert_eq!(lab.git(&lab.repo, &["rev-parse", "HEAD"]), lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]));
    assert!(lab.ok(&wire, &["plug", "--keep-wire"]).contains("Nothing to plug"));
}

#[test]
fn checks_reach_the_shell_exactly_as_typed() {
    let lab = Lab::new("quoting");
    // Quotes around the program, around an argument with a space, and `&&`:
    // the configured value must have its space, or `findstr` finds nothing.
    let check = "\"git\" -c \"xt.probe=a b\" config xt.probe | findstr /C:\"a b\" && git --version";
    let check = if cfg!(windows) { check.to_string() } else { check.replace("findstr /C:", "grep -F ") };
    lab.ok(&lab.repo, &["init", "--check", &check, "--trunk-check", &check, "--trunk-check-every", "1"]);
    let checked = lab.ok(&lab.repo, &["check"]);
    assert!(checked.contains("Trunk checks passed"), "{checked}");
    let wire = lab.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "add two");

    let tried = lab.xt(&wire, &["plug", "--dry-run", "--run-checks"]);
    assert_eq!(tried.status.code(), Some(0), "{}", text(&tried));
    let out = lab.ok(&wire, &["plug", "--keep-wire"]);
    assert!(out.contains("Landed"), "{out}");
    // The landing starts the trunk checks again, in the background.
    let runs = || fs::read_to_string(lab.repo.join(".git").join("crosstalk").join("trunk-checks.jsonl")).unwrap_or_default();
    assert!(wait_for(60, || runs().lines().count() == 2), "{}", runs());
    assert!(wait_for(30, || !lab.ok(&lab.repo, &["status"]).contains("Lock `trunk-check`")));
    assert!(lab.ok(&lab.repo, &["status"]).contains("Trunk checks passed"), "{}", runs());
}

#[test]
fn the_main_folder_says_what_keeps_it_behind_and_finishes_a_partial_update() {
    let lab = Lab::new("main-follow");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    fs::write(wire.join("src").join("lib.txt"), "lib from trunk\n").unwrap();
    fs::write(wire.join("src").join("other.txt"), "other from trunk\n").unwrap();
    lab.commit_all(&wire, "change both");
    // A change of the main folder's own to a file trunk changes.
    fs::write(lab.repo.join("src").join("lib.txt"), "my own edit\n").unwrap();

    let out = lab.ok(&wire, &["plug", "--keep-wire"]);
    assert!(out.contains("Landed"), "{out}");
    assert!(out.contains("not updated") && out.contains("Changed here and by trunk: `src/lib.txt`"), "{out}");
    assert!(!out.contains("(Aborting)"), "Git's whole reason, not its last line: {out}");
    let status = lab.ok(&lab.repo, &["status"]);
    assert!(status.contains("MAIN FOLDER BEHIND: 2 commit(s)") && status.contains("src/lib.txt"), "{status}");
    assert_eq!(fs::read_to_string(lab.repo.join("src").join("lib.txt")).unwrap(), "my own edit\n", "never overwritten");

    // As Git leaves it when a file it has to replace is held open: some files
    // written, the branch and index not moved.
    fs::write(lab.repo.join("src").join("lib.txt"), "one\n").unwrap();
    fs::write(lab.repo.join("src").join("other.txt"), "other from trunk\n").unwrap();
    let synced = lab.ok(&lab.repo, &["sync"]);
    assert!(synced.contains("fast-forwarded") && synced.contains("1 file(s)"), "{synced}");
    assert_eq!(lab.git(&lab.repo, &["rev-parse", "HEAD"]), lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]));
    assert_eq!(lab.git(&lab.repo, &["status", "--porcelain"]), "", "nothing left looking like a local change");
    assert_eq!(fs::read_to_string(lab.repo.join("src").join("lib.txt")).unwrap(), "lib from trunk\n");
    assert!(!lab.ok(&lab.repo, &["status"]).contains("MAIN FOLDER BEHIND"));
}

#[test]
fn a_dry_run_tries_ready_wires_together() {
    let lab = Lab::new("together");
    // One file that two wires can change far apart.
    let lines: Vec<String> = (1..=12).map(|i| format!("line {i}")).collect();
    fs::write(lab.repo.join("src").join("long.txt"), lines.join("\n") + "\n").unwrap();
    lab.git(&lab.repo, &["add", "-A"]);
    lab.git(&lab.repo, &["commit", "-q", "-m", "long"]);
    lab.ok(&lab.repo, &["init"]);
    let (a, b, c) = (lab.wire("a"), lab.wire("b"), lab.wire("c"));
    let change = |wire: &Path, line: usize, to: &str| {
        let mut now = lines.clone();
        now[line] = to.to_string();
        fs::write(wire.join("src").join("long.txt"), now.join("\n") + "\n").unwrap();
        lab.commit_all(wire, to);
    };
    change(&a, 0, "A-LINE");
    change(&b, 11, "B-LINE");
    change(&c, 0, "C-LINE");
    lab.ok(&a, &["wire", "ready", "waiting for review"]);
    lab.ok(&b, &["wire", "ready", "waiting for review"]);

    // Two ready wires that change one file are named, in the status and the dry run.
    let status = lab.ok(&lab.repo, &["status"]);
    assert!(status.contains("same files as ready wire b: `src/long.txt`"), "{status}");
    let alone = lab.ok(&b, &["plug", "--dry-run"]);
    assert!(alone.contains("Wire `a`, marked ready, changes some of the same files: `src/long.txt`"), "{alone}");

    // Together they merge, and the checks run on both: here one needs both lines.
    lab.ok(&lab.repo, &["init", "--check", "git grep -q A-LINE -- src/long.txt && git grep -q B-LINE -- src/long.txt"]);
    let trunk = lab.git(&lab.repo, &["rev-parse", "main"]);
    let together = lab.xt(&b, &["plug", "--dry-run", "--with", "a", "--run-checks"]);
    let said = text(&together);
    assert_eq!(together.status.code(), Some(0), "{said}");
    assert!(said.contains("after `a`") && said.contains("all PASSED"), "{said}");
    let without = lab.xt(&b, &["plug", "--dry-run", "--run-checks"]);
    assert_eq!(without.status.code(), Some(3), "the check needs a's line too: {}", text(&without));
    assert!(text(&without).contains("FAILED"), "{}", text(&without));

    // c merges onto trunk alone, but not after a.
    let clash = lab.xt(&c, &["plug", "--dry-run", "--with", "a"]);
    assert_eq!(clash.status.code(), Some(2), "{}", text(&clash));
    assert!(text(&clash).contains("not with trunk alone"), "{}", text(&clash));
    assert_eq!(lab.xt(&c, &["plug", "--dry-run"]).status.code(), Some(0));
    assert_eq!(lab.git(&lab.repo, &["rev-parse", "main"]), trunk, "a dry run lands nothing");
}

#[test]
fn plug_refuses_conflicts_and_failing_checks() {
    let lab = Lab::new("refuse");
    lab.ok(&lab.repo, &["init"]);
    let (a, b) = (lab.wire("a"), lab.wire("b"));
    fs::write(a.join("src").join("lib.txt"), "from a\n").unwrap();
    lab.commit_all(&a, "a");
    fs::write(b.join("src").join("lib.txt"), "from b\n").unwrap();
    lab.commit_all(&b, "b");
    lab.ok(&a, &["plug", "--keep-wire"]);

    let conflict = lab.xt(&b, &["plug", "--keep-wire"]);
    assert_eq!(conflict.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&conflict.stdout).contains("src/lib.txt"));
    assert_eq!(lab.xt(&b, &["sync"]).status.code(), Some(2));
    fs::write(b.join("src").join("lib.txt"), "from a and b\n").unwrap();
    lab.commit_all(&b, "resolve");

    // A failing check leaves trunk where it was.
    lab.ok(&lab.repo, &["init", "--check", "exit 1"]);
    let trunk = lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]);
    assert_eq!(lab.xt(&b, &["plug", "--keep-wire"]).status.code(), Some(3));
    assert_eq!(lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]), trunk);

    // A check stopped by a full disk is said to be that, not a failure of the work.
    lab.ok(&lab.repo, &["init", "--check", "echo No space left on device && exit 1"]);
    let full = lab.xt(&b, &["plug", "--keep-wire"]);
    assert_eq!(full.status.code(), Some(3));
    let said = String::from_utf8_lossy(&full.stdout).to_string();
    assert!(said.contains("volume filled up") && said.contains("not at fault") && !said.starts_with("Check failed"), "{said}");
    assert_eq!(lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]), trunk);
    let status = lab.ok(&b, &["status"]);
    assert!(status.contains("Not a failed check"), "{status}");

    lab.ok(&lab.repo, &["init", "--check", "git --version"]);
    assert!(lab.ok(&b, &["plug", "--keep-wire"]).contains("Landed"));
}

#[test]
fn a_check_that_runs_too_long_is_stopped() {
    let lab = Lab::new("timeout");
    let slow = if cfg!(windows) { "ping -n 30 127.0.0.1" } else { "sleep 30" };
    lab.ok(&lab.repo, &["init", "--check", slow, "--check-timeout", "1"]);
    let wire = lab.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "add two");

    let started = std::time::Instant::now();
    let out = lab.xt(&wire, &["plug", "--keep-wire"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stdout).contains("ran longer than"));
    assert!(started.elapsed().as_secs() < 20, "the check was not stopped promptly");
}

#[test]
fn notes_keep_every_entry_from_concurrent_writers() {
    let lab = Lab::new("notes");
    lab.ok(&lab.repo, &["init"]);
    // More writers than the old retry limit could cope with.
    let writers: Vec<_> = (0..12)
        .map(|i| {
            Command::new(env!("CARGO_BIN_EXE_xt"))
                .current_dir(&lab.repo)
                .args(["note", "add", "race", &format!("writer {i}")])
                .spawn()
                .unwrap()
        })
        .collect();
    for mut w in writers {
        assert!(w.wait().unwrap().success());
    }
    let text = lab.ok(&lab.repo, &["note", "show", "race"]);
    for i in 0..12 {
        assert!(text.contains(&format!("writer {i}")), "{text}");
    }
    assert!(lab.ok(&lab.repo, &["note", "search", "WRITER 2"]).contains("race"));
    assert!(!lab.repo.join("race.md").exists(), "notes live outside the checkout");
}

#[test]
fn checkpoint_brings_back_discarded_work() {
    let lab = Lab::new("checkpoint");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "unsaved\n").unwrap();
    fs::write(wire.join("new.txt"), "scratch\n").unwrap();
    let head = lab.git(&wire, &["rev-parse", "HEAD"]);

    lab.ok(&wire, &["checkpoint"]);
    lab.git(&wire, &["checkout", "--", "."]);
    fs::remove_file(wire.join("new.txt")).unwrap();
    lab.ok(&wire, &["checkpoint", "--restore"]);

    assert_eq!(fs::read_to_string(wire.join("src").join("lib.txt")).unwrap(), "one\nunsaved\n");
    assert!(wire.join("new.txt").is_file());
    assert_eq!(lab.git(&wire, &["rev-parse", "HEAD"]), head, "a checkpoint never moves the branch");
    // The work comes back as it was: an edit is an edit, a new file is untracked.
    assert_eq!(lab.git(&wire, &["diff", "--cached", "--name-only"]), "", "restoring stages nothing");
    let status = lab.git(&wire, &["status", "--porcelain"]);
    assert!(status.contains("M src/lib.txt") && status.contains("?? new.txt"), "{status}");
}

#[test]
fn gc_removes_debris_and_landed_wires() {
    let lab = Lab::new("gc");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "add two");
    lab.ok(&wire, &["plug", "--keep-wire"]);

    let debris = lab.root.join("repo.xt").join("gate").join("left-behind");
    fs::create_dir_all(&debris).unwrap();
    let out = lab.ok(&lab.repo, &["gc", "--landed"]);
    assert!(!debris.exists(), "{out}");
    assert!(!wire.exists(), "a landed, clean wire is removed: {out}");
}

#[test]
fn build_slots_make_jobs_take_turns() {
    let lab = Lab::new("slots");
    lab.ok(&lab.repo, &["init", "--build-slots", "1"]);
    let job: &[&str] = if cfg!(windows) { &["ping", "-n", "3", "127.0.0.1"] } else { &["sleep", "2"] };
    let started = std::time::Instant::now();
    let jobs: Vec<_> = (0..2)
        .map(|_| {
            Command::new(env!("CARGO_BIN_EXE_xt"))
                .current_dir(&lab.repo)
                .args(["build", "--"])
                .args(job)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut j in jobs {
        assert!(j.wait().unwrap().success());
    }
    assert!(started.elapsed().as_millis() >= 3500, "two 2-second jobs with one slot finished too fast");
}

#[test]
fn search_finds_words_and_names_in_trunk_other_wires_and_notes() {
    let lab = Lab::new("search");
    fs::write(lab.repo.join("src").join("atlas.rs"), "pub fn load_texture_atlas() {}\nstruct AtlasPage;\n").unwrap();
    lab.commit_all(&lab.repo, "atlas");
    lab.ok(&lab.repo, &["init"]);

    // One wire commits; another only has uncommitted work, checkpointed.
    let alpha = lab.wire("alpha");
    fs::write(alpha.join("src").join("packer.rs"), "fn pack_rects() {\n    // the quokka heuristic\n}\n").unwrap();
    lab.commit_all(&alpha, "packer");
    let beta = lab.wire("beta");
    append(&beta.join("src").join("lib.txt"), "zebrafish pending\n").unwrap();
    lab.ok(&beta, &["checkpoint"]);
    lab.ok(&lab.repo, &["note", "add", "glossary", "the wombat module owns paging"]);

    let find = |args: &[&str]| lab.ok(&lab.repo, &[&["search"], args].concat());
    let trunk = find(&["atlas"]);
    assert!(trunk.contains("trunk") && trunk.contains("src/atlas.rs:1"), "{trunk}");
    let other = find(&["quokka"]);
    assert!(other.contains("wire alpha") && other.contains("src/packer.rs:2"), "{other}");
    let pending = find(&["zebrafish"]);
    assert!(pending.contains("wire beta") && pending.contains("src/lib.txt"), "{pending}");
    let note = find(&["wombat"]);
    assert!(note.contains("notes") && note.contains("glossary.md"), "{note}");

    // Declared names, and joined words in either spelling.
    let symbol = find(&["pack_rects", "--what", "symbols"]);
    assert!(symbol.contains("[fn] pack_rects") && symbol.contains("wire alpha"), "{symbol}");
    assert!(find(&["Atlas", "--what", "symbols"]).contains("[struct] AtlasPage"));
    assert!(find(&["LoadTextureAtlas", "--what", "text"]).contains("src/atlas.rs"));
    assert!(find(&["texture", "--what", "text"]).contains("src/atlas.rs"));

    // Narrowing by place, and nothing found.
    assert!(find(&["quokka", "--in", "trunk"]).contains("Nothing found"));
    assert!(find(&["quokka", "--in", "alpha"]).contains("src/packer.rs"));
    assert!(find(&["nosuchwordanywhere"]).contains("Nothing found"));
    assert!(find(&["quokka", "--json"]).contains("\"place\": \"wire alpha\""));

    // A later commit is found without rebuilding anything by hand.
    fs::write(alpha.join("src").join("late.txt"), "the narwhal arrived\n").unwrap();
    lab.commit_all(&alpha, "late");
    assert!(lab.ok(&beta, &["search", "narwhal"]).contains("wire alpha"));

    let rebuilt = lab.ok(&lab.repo, &["index", "--rebuild"]);
    assert!(rebuilt.contains("declared names") && rebuilt.contains("wire alpha"), "{rebuilt}");
    assert!(find(&["quokka"]).contains("src/packer.rs:2"));
}

#[test]
fn search_reads_large_source_files_and_says_what_it_left_out() {
    let lab = Lab::new("bigsearch");
    // Over a megabyte of ordinary source, with one name at the very end.
    let mut big = "    let total = left + right; // filler\n".repeat(30_000);
    big.push_str("pub fn far_down_the_file() {}\n");
    assert!(big.len() > 1_000_000);
    fs::write(lab.repo.join("src").join("big.rs"), &big).unwrap();
    // Over a megabyte of encoded data, which is not worth indexing.
    let encoded = format!("{}\n", "QUJD".repeat(19)).repeat(20_000);
    fs::write(lab.repo.join("src").join("blob.b64"), encoded).unwrap();
    lab.commit_all(&lab.repo, "big files");
    lab.ok(&lab.repo, &["init"]);

    let found = lab.ok(&lab.repo, &["search", "far_down_the_file"]);
    assert!(found.contains("src/big.rs:30001") && found.contains("[fn] far_down_the_file"), "{found}");
    assert!(found.contains("Not searched: 1 large"), "{found}");
    let none = lab.ok(&lab.repo, &["search", "nosuchwordanywhere"]);
    assert!(none.contains("Nothing found") && none.contains("Not searched: 1 large"), "{none}");
    assert!(!lab.ok(&lab.repo, &["search", "nosuchwordanywhere", "--in", "notes"]).contains("Not searched"));

    let listed = lab.ok(&lab.repo, &["index", "--skipped"]);
    assert!(listed.contains("src/blob.b64") && !listed.contains("big.rs"), "{listed}");
    let totals = lab.ok(&lab.repo, &["index"]);
    assert!(totals.contains("1 large text file"), "{totals}");
}

#[test]
fn tasks_track_status_owner_and_progress() {
    let lab = Lab::new("tasks");
    lab.ok(&lab.repo, &["init"]);
    assert!(lab.ok(&lab.repo, &["task", "list"]).contains("No tasks yet"));
    assert!(lab.ok(&lab.repo, &["task", "add", "Port the loader", "--note", "from the old engine"]).contains("Created t1"));
    assert!(lab.ok(&lab.repo, &["task", "add", "Write docs"]).contains("Created t2"));

    let wire = lab.wire("alpha");
    let claimed = lab.ok(&wire, &["task", "claim", "t1"]);
    assert!(claimed.contains("status doing") && claimed.contains("owner alpha"), "{claimed}");
    lab.ok(&wire, &["task", "update", "t1", "--progress", "40", "--note", "parser done"]);
    let list = lab.ok(&lab.repo, &["task", "list"]);
    assert!(list.contains("t1") && list.contains("doing") && list.contains("40%") && list.contains("alpha"), "{list}");
    assert!(list.contains("t2") && list.contains("todo"), "{list}");

    assert!(!lab.xt(&wire, &["task", "update", "t1", "--status", "nearly"]).status.success());
    assert!(!lab.xt(&wire, &["task", "update", "t9", "--progress", "5"]).status.success());

    let done = lab.ok(&wire, &["task", "done", "t1", "--note", "merged"]);
    assert!(done.contains("status done") && done.contains("progress 100%"), "{done}");
    let open = lab.ok(&lab.repo, &["task", "list"]);
    assert!(!open.contains("Port the loader") && open.contains("1 finished"), "{open}");
    assert!(lab.ok(&lab.repo, &["task", "list", "--all"]).contains("Port the loader"));
    let shown = lab.ok(&lab.repo, &["task", "show", "t1"]);
    assert!(shown.contains("alpha [model not given · session not given]: 40%; parser done"), "{shown}");
    assert!(shown.contains("main [model not given · session not given]: created"), "{shown}");

    // Tasks are not notes, but search finds both.
    assert!(!lab.ok(&lab.repo, &["note", "list"]).contains("task-"));
    assert!(lab.ok(&lab.repo, &["search", "loader", "--in", "notes"]).contains("task-t1.md"));

    // Several agents adding at once each get their own number.
    let adders: Vec<_> = (0..4)
        .map(|i| {
            Command::new(env!("CARGO_BIN_EXE_xt"))
                .current_dir(&lab.repo)
                .args(["task", "add", &format!("parallel {i}")])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut a in adders {
        assert!(a.wait().unwrap().success());
    }
    let all = lab.ok(&lab.repo, &["task", "list", "--all"]);
    for id in ["t3", "t4", "t5", "t6"] {
        assert!(all.contains(id), "{all}");
    }
    for i in 0..4 {
        assert!(all.contains(&format!("parallel {i}")), "{all}");
    }
}

#[test]
fn the_notes_page_follows_every_note_and_task_change() {
    let lab = Lab::new("web");
    lab.ok(&lab.repo, &["init"]);
    let page = lab.repo.join(".git").join("crosstalk").join("web").join("index.html");
    let read = || fs::read_to_string(&page).unwrap();

    // On request, even with nothing stored yet.
    let printed = lab.ok(&lab.repo, &["web"]);
    // The same file, however its folders are spelled (short 8.3 names or long).
    assert_eq!(fs::canonicalize(printed.trim()).unwrap(), fs::canonicalize(&page).unwrap());
    assert!(read().contains("\"notes\":[]"));

    // Changes made from a wire write the page by themselves.
    let wire = lab.wire("pager");
    lab.ok(&wire, &["task", "add", "Port the loader"]);
    assert!(read().contains("Port the loader"));
    lab.ok(&wire, &["task", "claim", "t1"]);
    assert!(read().contains("\"owner\":\"pager\""), "{}", read());
    lab.ok(&wire, &["note", "add", "glossary", "wombats own </script> paging"]);
    let html = read();
    assert!(html.contains("wombats own \\u003c/script> paging"));
    assert!(html.contains("Port the loader"), "a note write keeps the tasks");
    assert_eq!(html.matches("</script>").count(), 2, "only the page's own script blocks end");

    // Nothing is left behind from writing it.
    let left: Vec<_> = fs::read_dir(page.parent().unwrap()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(left, vec![std::ffi::OsString::from("index.html")]);
}

/// `xt` with extra environment variables and optional stdin.
fn xt_env(cwd: &Path, args: &[&str], env: &[(&str, &Path)], stdin: &str) -> Output {
    use std::io::Write;
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xt"));
    cmd.current_dir(cwd).args(args).stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn commands_xt_runs_keep_caches_and_temporary_files_in_the_cache_folder() {
    let lab = Lab::new("cache");
    let cache = lab.root.join("cache");
    lab.ok(&lab.repo, &["init", "--cache-dir", cache.to_str().unwrap()]);

    // The Cargo home in use until now, with downloads and unpacked sources.
    let old = lab.root.join("old-cargo");
    for (rel, text) in [
        ("registry/index/x/config.json", "index"),
        ("registry/cache/x/a-1.0.crate", "crate"),
        ("registry/src/x/a-1.0/lib.rs", "unpacked"),
        ("git/db/dep/HEAD", "ref"),
        ("config.toml", "[net]\n"),
    ] {
        fs::create_dir_all(old.join(rel).parent().unwrap()).unwrap();
        fs::write(old.join(rel), text).unwrap();
    }
    let show_env: &[&str] = if cfg!(windows) { &["build", "--", "cmd", "/c", "set"] } else { &["build", "--", "env"] };
    let env = [("CARGO_HOME", old.as_path())];
    let out = xt_env(&lab.repo, show_env, &env, "");
    assert!(out.status.success(), "{}", text(&out));
    let printed = String::from_utf8_lossy(&out.stdout).to_string();
    let home = cache.join("cargo");
    assert!(printed
        .lines()
        .any(|l| l.eq_ignore_ascii_case(&format!("CARGO_HOME={}", home.display()))));
    let temp = printed.lines().find_map(|l| l.strip_prefix("TEMP=")).unwrap();
    assert!(Path::new(temp).starts_with(cache.join("tmp")) && !Path::new(temp).exists());
    assert!(printed.lines().any(|l| l == format!("TMP={temp}")));
    assert!(printed.lines().any(|l| l == format!("TMPDIR={temp}")));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("copying Cargo's downloads"),
        "{}",
        text(&out)
    );
    for rel in [
        "registry/index/x/config.json",
        "registry/cache/x/a-1.0.crate",
        "git/db/dep/HEAD",
        "config.toml",
    ] {
        assert!(home.join(rel).is_file(), "{rel} was not copied");
    }
    assert!(!home.join("registry/src").exists(), "unpacked sources are made again, not copied");

    // Copied once only.
    let again = xt_env(&lab.repo, show_env, &env, "");
    assert!(!String::from_utf8_lossy(&again.stderr).contains("copying"), "{}", text(&again));

    // A Claude Code session gets the same folders for its own shell commands.
    let env_file = lab.root.join("session-env.sh");
    let input = serde_json::json!({ "cwd": lab.repo, "session_id": "temp-life" }).to_string();
    let hook = xt_env(&lab.repo, &["hook", "session-start"], &[("CLAUDE_ENV_FILE", env_file.as_path())], &input);
    assert!(hook.status.success(), "{}", text(&hook));
    let lines = fs::read_to_string(&env_file).unwrap();
    assert!(
        lines.contains(&format!("export CARGO_HOME='{}'", home.display())),
        "{lines}"
    );
    let folder = lines
        .lines()
        .find_map(|s| s.strip_prefix("export TMP='"))
        .unwrap()
        .trim_end_matches('\'');
    let folder = Path::new(folder);
    assert!(folder.starts_with(cache.join("tmp")) && folder.is_dir(), "{lines}");
    fs::write(folder.join("generated"), "scratch").unwrap();
    let legacy = cache.join("tmp/old-unowned");
    fs::write(&legacy, "keep").unwrap();
    assert!(xt_env(&lab.repo, &["hook", "session-end"], &[], &input)
        .status
        .success());
    assert!(!folder.exists() && legacy.is_file());

    // Turned off, commands get the machine's own settings back.
    lab.ok(&lab.repo, &["init", "--cache-dir", "none"]);
    let off = String::from_utf8_lossy(&xt_env(&lab.repo, show_env, &env, "").stdout).to_string();
    assert!(off.lines().any(|l| l.eq_ignore_ascii_case(&format!("CARGO_HOME={}", old.display()))), "{off}");
}

#[test]
fn antigravity_gets_a_plugin_that_starts_the_mcp_server() {
    use serde_json::json;
    let lab = Lab::new("agy");
    lab.ok(&lab.repo, &["init"]);
    lab.ok(&lab.repo, &["agents", "install", "--antigravity"]);
    let plugin = lab.repo.join(".agents").join("plugins").join("crosstalk");
    let config: serde_json::Value = serde_json::from_str(&fs::read_to_string(plugin.join("mcp_config.json")).unwrap()).unwrap();
    let args = config["mcpServers"]["crosstalk"]["args"].as_array().unwrap();
    assert_eq!((args[0].as_str(), args[1].as_str()), (Some("mcp"), Some("--repo")), "{config}");
    assert!(plugin.join("plugin.json").is_file());
    assert_eq!(lab.git(&lab.repo, &["status", "--porcelain"]), "", "the plugin is not work to commit");

    // Wires get it, still without anything to commit.
    let wire = lab.wire("agy");
    assert!(wire.join(".agents/plugins/crosstalk/mcp_config.json").is_file());
    assert_eq!(lab.git(&wire, &["status", "--porcelain"]), "");

    // Started outside the repository, the server serves the one it was told.
    let replies = mcp_session_with(
        &lab.root,
        &["mcp", "--repo", lab.repo.to_str().unwrap()],
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "status", "arguments": {} } }),
        ],
    );
    let status = &replies[1]["result"];
    assert_eq!(status["isError"], json!(false), "{status}");
    assert!(status["content"][0]["text"].as_str().unwrap().contains("agy"), "{status}");

    // A later install without the flag keeps it current.
    fs::write(plugin.join("mcp_config.json"), "{}").unwrap();
    lab.ok(&lab.repo, &["agents", "install"]);
    assert!(fs::read_to_string(plugin.join("mcp_config.json")).unwrap().contains("--repo"));
}

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

#[cfg(windows)]
#[test]
fn drop_refuses_a_wire_that_a_process_is_using() {
    let lab = Lab::new("inuse");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    // Something working inside the wire, as an agent session or a terminal would be.
    let mut busy = Command::new("ping")
        .args(["-n", "30", "127.0.0.1"])
        .current_dir(&wire)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let plan = lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert_eq!(plan.status.code(), Some(4), "a preview of a refused removal says so in its exit code");
    assert!(text(&plan).contains("BLOCKED") && text(&plan).contains("using the wire"), "{}", text(&plan));
    let refused = lab.xt(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!refused.status.success() && text(&refused).contains("in use"), "{}", text(&refused));
    let forced = lab.xt(&lab.repo, &["wire", "drop", "alpha", "--force"]);
    assert!(!forced.status.success(), "force must not remove a wire that is in use");
    assert!(wire.join("src").join("lib.txt").is_file(), "nothing may be removed");
    assert_eq!(lab.git(&wire, &["status", "--porcelain"]), "");

    busy.kill().unwrap();
    busy.wait().unwrap();
    lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!wire.exists());
}

#[test]
fn a_forced_drop_saves_the_uncommitted_work_first() {
    let lab = Lab::new("force");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "unsaved idea\n").unwrap();
    fs::write(wire.join("new.txt"), "scratch\n").unwrap();

    let plan = lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert_eq!(plan.status.code(), Some(4));
    assert!(text(&plan).contains("BLOCKED") && text(&plan).contains("2 uncommitted"), "{}", text(&plan));
    let as_json = lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run", "--json"]);
    assert_eq!(as_json.status.code(), Some(4));
    assert!(text(&as_json).contains("\"blocked\": true"), "{}", text(&as_json));
    // With force the same removal would go ahead, so the preview succeeds.
    let forced = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--dry-run", "--force"]);
    assert!(!forced.contains("BLOCKED") && forced.contains("saved as a checkpoint first"), "{forced}");
    assert!(wire.join("new.txt").is_file(), "a dry run changes nothing");
    assert!(!lab.xt(&lab.repo, &["wire", "drop", "alpha"]).status.success());

    let out = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--force"]);
    assert!(out.contains("saved first"), "{out}");
    assert!(!wire.exists());
    let saved = lab.git(&lab.repo, &["show", "refs/crosstalk/keep/alpha:src/lib.txt"]);
    assert!(saved.contains("unsaved idea"), "{saved}");
    assert_eq!(lab.git(&lab.repo, &["show", "refs/crosstalk/keep/alpha:new.txt"]), "scratch");
}

#[test]
fn retry_after_git_removed_the_registration_keeps_new_files_and_the_branch() {
    let lab = Lab::new("drop-unregistered");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    let record = lab.repo.join(".git/crosstalk/wires/alpha.json");
    let mut rec: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    rec["removing"] = lab.git(&wire, &["rev-parse", "HEAD"]).into();
    fs::write(&record, serde_json::to_vec(&rec).unwrap()).unwrap();
    lab.git(&lab.repo, &["worktree", "remove", "--force", "--force", wire.to_str().unwrap()]);
    fs::create_dir_all(wire.join("empty")).unwrap();
    let keep = wire.join("new.txt");
    fs::write(&keep, "keep").unwrap();
    assert!(!lab.xt(&lab.repo, &["wire", "drop", "alpha", "--force"]).status.success());
    assert!(keep.exists() && record.exists());
    fs::remove_file(keep).unwrap();
    lab.ok(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert!(wire.exists());
    lab.ok(&lab.repo, &["wire", "drop", "alpha", "--when-free"]);
    assert!(!wire.exists() && !record.exists());
    lab.git(&lab.repo, &["rev-parse", "--verify", "wire/alpha"]);
}

#[test]
fn a_removal_that_stopped_part_way_is_finished_by_the_next() {
    let lab = Lab::new("resume");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    // As a first removal leaves a wire when a file in it is held open: on
    // record as being removed, and some of its files gone.
    let record = lab.repo.join(".git").join("crosstalk").join("wires").join("alpha.json");
    let mut rec: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    rec["removing"] = lab.git(&wire, &["rev-parse", "HEAD"]).trim().into();
    fs::write(&record, serde_json::to_vec_pretty(&rec).unwrap()).unwrap();
    fs::remove_file(wire.join("README.md")).unwrap();
    fs::remove_file(wire.join("src").join("other.txt")).unwrap();

    let plan = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert!(!plan.contains("BLOCKED"), "{plan}");
    let out = lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!out.contains("checkpoint") && !out.contains("saved first"), "{out}");
    assert!(!wire.exists());
    assert!(!lab.git(&lab.repo, &["show-ref"]).contains("refs/crosstalk/keep/alpha"), "nothing was saved");

    // Without that record, the same deletions are work to keep.
    let wire = lab.wire("beta");
    fs::remove_file(wire.join("README.md")).unwrap();
    let refused = lab.xt(&lab.repo, &["wire", "drop", "beta"]);
    assert!(!refused.status.success() && text(&refused).contains("1 uncommitted"), "{}", text(&refused));
}

#[test]
fn drop_when_free_removes_a_free_wire_at_once_and_keeps_one_with_work() {
    let lab = Lab::new("whenfree");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    let out = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--when-free"]);
    assert!(out.contains("alpha"), "{out}");
    assert!(!wire.exists(), "nothing used it, so it went at once");

    let wire = lab.wire("beta");
    append(&wire.join("src").join("lib.txt"), "unsaved\n").unwrap();
    let out = lab.ok(&lab.repo, &["wire", "drop", "beta", "--when-free"]);
    assert!(out.contains("not removed") && out.contains("uncommitted"), "{out}");
    assert!(wire.join("src").join("lib.txt").is_file());
}

#[test]
fn drop_keeps_a_branch_until_its_commits_are_on_trunk() {
    let lab = Lab::new("branch");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "add two");

    let plan = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert!(plan.contains("kept, because 1 commit"), "{plan}");
    let out = lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(out.contains("is kept: 1 commit"), "{out}");
    assert_eq!(lab.git(&lab.repo, &["branch", "--list", "wire/alpha"]).trim(), "wire/alpha");

    // Once the work is on trunk, the branch goes with the wire.
    let wire = lab.wire("beta");
    append(&wire.join("src").join("other.txt"), "more\n").unwrap();
    lab.commit_all(&wire, "more");
    lab.ok(&wire, &["plug", "--keep-wire"]);
    let out = lab.ok(&lab.repo, &["wire", "drop", "beta"]);
    assert!(out.contains("was deleted"), "{out}");
    assert_eq!(lab.git(&lab.repo, &["branch", "--list", "wire/beta"]), "");
}

#[test]
fn status_compacts_seeds_and_flags_changed_inputs() {
    let lab = Lab::new("compact");
    let r = &lab.repo;
    fs::write(r.join(".gitignore"), "seed*/\n").unwrap();
    lab.commit_all(r, "ignore seeds");
    let mut args = vec!["init".to_string()];
    for i in 0..15 {
        let name = format!("seed{i}");
        fs::create_dir(r.join(&name)).unwrap();
        fs::write(r.join(&name).join("asset"), "initial").unwrap();
        args.extend(["--seed".into(), name]);
    }
    lab.ok(r, &args.iter().map(String::as_str).collect::<Vec<_>>());
    let wire = lab.wire("alpha");
    fs::write(wire.join("seed0/asset"), "my changed asset").unwrap();
    let status = lab.ok(r, &["status", "--all"]);
    assert!(
        !status.contains("seed14") && status.contains("changed seeded") && status.contains("--verbose"),
        "{status}"
    );
    assert!(lab.ok(r, &["status", "--verbose"]).contains("seed14"));
}

#[test]
fn status_does_not_refresh_the_index_under_another_agent() {
    let lab = Lab::new("optional-lock");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    let index = PathBuf::from(lab.git(&wire, &["rev-parse", "--absolute-git-dir"])).join("index");
    let before = fs::read(&index).unwrap();
    let file = fs::OpenOptions::new().write(true).open(wire.join("src/lib.txt")).unwrap();
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(20)).unwrap();
    drop(file);
    lab.ok(&lab.repo, &["status"]);
    assert!(fs::read(&index).unwrap() == before, "status wrote a wire's index");
}

#[test]
fn status_says_where_you_are_and_how_each_wire_stands() {
    let lab = Lab::new("status");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "add two");
    append(&wire.join("src").join("other.txt"), "pending\n").unwrap();
    let plain = lab.root.join("plain-worktree");
    lab.git(&lab.repo, &["worktree", "add", "-q", "-b", "side", plain.to_str().unwrap()]);

    let from_main = lab.ok(&lab.repo, &["status"]);
    assert!(from_main.contains("You are in: main folder"), "{from_main}");
    assert!(from_main.contains("1 uncommitted") && from_main.contains("1 ahead of trunk"), "{from_main}");
    let more = lab.ok(&lab.repo, &["status", "--verbose"]);
    assert!(more.contains("1 other worktree(s)") && !from_main.contains("other worktree"), "{more}");
    assert!(lab.ok(&lab.repo, &["status", "--all"]).contains("plain-worktree"));
    assert!(lab.ok(&wire, &["status"]).contains("You are in: wire alpha"));

    let json = lab.ok(&lab.repo, &["status", "--json"]);
    for field in ["\"here\"", "\"uncommitted\": 1", "\"ahead\": 1", "\"behind\": 0", "\"in_use\"", "\"others\""] {
        assert!(json.contains(field), "missing {field} in {json}");
    }
}

#[test]
fn status_is_short_and_about_the_wire_it_is_asked_from() {
    let lab = Lab::new("status-short");
    fs::write(lab.repo.join(".gitignore"), "assets/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore assets");
    fs::create_dir_all(lab.repo.join("assets")).unwrap();
    fs::write(lab.repo.join("assets").join("level.bin"), "level").unwrap();
    lab.ok(&lab.repo, &["init", "--seed", "assets", "--check", "git --version"]);
    let light = |name: &str| {
        lab.ok(&lab.repo, &["wire", "new", name, "--light", "--description", "Try the short status with a light wire until the test ends"]);
        lab.repo.join(".claude").join("worktrees").join(name)
    };
    let (alpha, beta, gone) = (light("alpha"), light("beta"), light("gone"));

    // Its own state, what it is for, and no word on seeds it was made without.
    let status = lab.ok(&alpha, &["status"]);
    assert!(status.starts_with("You are in: wire alpha (clean, level with trunk, today)\n  For: Try the short status"), "{status}");
    assert!(!status.contains("seed list") && !status.contains("beta") && status.len() < 600, "{status}");
    // `--all` has the rest, and a wire that wants its seeds is told.
    assert!(lab.ok(&alpha, &["status", "--all"]).contains("Seed list"));
    lab.ok(&alpha, &["wire", "seed"]);
    fs::remove_dir_all(alpha.join("assets")).unwrap();
    assert!(lab.ok(&alpha, &["status"]).contains("Lacks 1 path(s) of the seed list"));

    // Another wire's work is one line; what waits for the owner says so.
    append(&beta.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&beta, "two");
    lab.ok(&beta, &["wire", "ready", "the owner's review"]);
    let status = lab.ok(&alpha, &["status"]);
    assert!(status.contains("Other wires with commits to land: beta (1 ahead, READY)."), "{status}");
    assert!(lab.ok(&beta, &["status"]).contains("Marked ready (the owner's review): new work goes in a new wire"));
    assert!(lab.ok(&lab.repo, &["status"]).contains("READY (the owner's review)"));

    // From the main folder, landed wires are one line, which does not claim
    // to have looked for uncommitted files. One with new work is listed.
    append(&gone.join("src").join("other.txt"), "more\n").unwrap();
    lab.commit_all(&gone, "more");
    lab.ok(&gone, &["plug", "--keep-wire"]);
    let status = lab.ok(&lab.repo, &["status"]);
    assert!(status.contains("Landed (1): gone (not looked at for uncommitted files;"), "{status}");
    assert!(status.contains("Last plug: wire gone landed as") && status.contains("Wires with work (1):"), "{status}");
    append(&gone.join("src").join("other.txt"), "again\n").unwrap();
    lab.commit_all(&gone, "again");
    assert!(lab.ok(&lab.repo, &["status"]).contains("Wires with work (2):"));
}

#[test]
fn a_look_at_an_empty_queue_says_that_there_is_nothing_to_wait_for() {
    use serde_json::json;
    let lab = Lab::new("outlook");
    lab.ok(&lab.repo, &["init", "--build-slots", "1"]);
    let alpha = lab.wire("alpha");
    let builds = lab.ok(&lab.repo, &["build", "--queue"]);
    assert!(builds.contains("nobody waiting") && builds.contains("Nothing to wait for"), "{builds}");
    assert!(lab.ok(&lab.repo, &["plug", "--queue"]).contains("nothing to wait for"));
    let replies = mcp_calls(&lab.repo, &[("plug_queue", json!({})), ("build_queue", json!({}))]);
    assert!(replies.iter().all(|(text, failed)| !failed && text.to_lowercase().contains("nothing to wait for")), "{replies:?}");

    // Its own build, with a history to go by: one figure, and when to come back.
    let wait = |n: u32| match cfg!(windows) {
        true => vec!["build", "--here", "--", "ping", "-n", if n == 0 { "2" } else { "30" }, "127.0.0.1"],
        false => vec!["build", "--here", "--", "sleep", if n == 0 { "1" } else { "29" }],
    };
    lab.ok(&alpha, &wait(0));
    let mut busy = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&alpha)
        .args(wait(1))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_for(20, || lab.ok(&lab.repo, &["build", "--queue"]).contains("1 of 1 in use")));
    let mine = lab.ok(&alpha, &["build", "--queue"]);
    assert!(mine.contains("Yours should be done in about") || mine.contains("No telling when yours will be done"), "{mine}");
    let other = lab.ok(&lab.repo, &["build", "--queue"]);
    assert!(other.contains("A build started now") && !other.contains("Yours"), "{other}");
    let _ = busy.kill();
    let _ = busy.wait();
}

/// Run one MCP session in `cwd`: send each message, return the replies in order.
fn mcp_session(cwd: &Path, messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    mcp_session_with(cwd, &["mcp"], messages)
}

fn mcp_session_with(cwd: &Path, args: &[&str], messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(cwd)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for m in messages {
        writeln!(stdin, "{m}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// Call tools one after another; returns each one's text and whether it failed.
fn mcp_calls(cwd: &Path, calls: &[(&str, serde_json::Value)]) -> Vec<(String, bool)> {
    let messages: Vec<serde_json::Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| {
            serde_json::json!({ "jsonrpc": "2.0", "id": i, "method": "tools/call", "params": { "name": name, "arguments": args } })
        })
        .collect();
    mcp_session(cwd, &messages)
        .iter()
        .map(|r| {
            let result = &r["result"];
            (result["content"][0]["text"].as_str().unwrap_or("").to_string(), result["isError"].as_bool().unwrap_or(true))
        })
        .collect()
}

#[test]
fn mcp_offers_every_tool_and_acts_on_a_named_wire_from_the_main_folder() {
    use serde_json::json;
    let lab = Lab::new("mcp");
    lab.ok(&lab.repo, &["init"]);

    let hello = mcp_session(
        &lab.repo,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        ],
    );
    let told = hello[0]["result"]["instructions"].as_str().unwrap();
    for word in ["status", "plug", "sync", "search", "task", "checkpoint", "xt build", "xt lock"] {
        assert!(told.contains(word), "the server's instructions do not mention {word}");
    }
    // A client keeps the list in front of the model all session: only what
    // agents use is on it, in few words.
    let tools = hello[1]["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "status", "wire_new", "wire_drop", "wire_seed", "own", "build", "plug", "plug_queue", "job", "sync",
            "evidence_add", "artifact", "search", "task_list", "task_update", "health", "xt_cli"
        ]
    );
    assert!(hello[1]["result"]["tools"].to_string().len() < 16_000 && told.len() < 2_500);
    for t in tools {
        let schema = &t["inputSchema"];
        assert!(t["description"].as_str().unwrap().len() > 40 && schema["type"] == "object", "{t}");
        // Each argument named is one the tool has, and each needed one is named.
        let properties = schema["properties"].as_object().unwrap();
        assert!(properties.values().all(|p| !p["type"].is_null()), "{t}");
        assert!(schema["required"].as_array().is_none_or(|r| r.iter().all(|n| properties.contains_key(n.as_str().unwrap()))), "{t}");
    }

    // `--all-tools` lists one for every command.
    let all = mcp_session_with(
        &lab.repo,
        &["mcp", "--all-tools"],
        &[json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })],
    );
    let tools = all[0]["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "status",
            "wire_new",
            "plug",
            "sync",
            "own",
            "checkpoint",
            "note_add",
            "note_search",
            "search",
            "task_list",
            "task_add",
            "task_update",
            "wire_drop",
            "wire_checks",
            "scratch_add",
            "evidence_add",
            "wire_describe",
            "wire_ready",
            "wire_seed",
            "build_queue",
            "metrics",
            "artifact", "seed_group", "health", "init", "doctor", "artifact_list", "artifact_inspect", "artifact_verify",
            "wire_wait", "wire_list", "wire_path", "wire_show", "wire_trim", "wire_migrate", "evidence_list", "scratch_list", "scratch_remove",
            "cache", "whoami", "check", "build", "lock", "note_list", "note_show", "golden_save", "agents_install",
            "agents_print", "agents_instructions", "agents_guide", "adopt", "du", "hook_worktree_create",
            "hook_worktree_remove", "hook_session_start", "hook_session_end", "hook_subagent_start", "hook_pre_tool_use",
            "hook_post_tool_use", "index", "task_show", "task_claim", "task_done", "task_import", "web",
            "volume_create", "volume_remove", "volume_grow", "volume_compact", "volume_status", "unlock",
            "gc", "update", "plug_queue", "xt_cli", "job"
        ]
    );
    for t in tools {
        assert!(t["description"].as_str().unwrap().len() > 40 && t["inputSchema"]["type"] == "object", "{t}");
    }

    // The server runs in the main folder, as it does when a session starts there.
    let first = mcp_calls(
        &lab.repo,
        &[
            ("wire_new", json!({ "name": "viamcp", "description": "a wire made through the MCP server to test every tool it offers", "model": "m-mcp", "session": "s-mcp" })),
            ("status", json!({ "all": true })),
            ("task_add", json!({ "title": "Port the loader", "wire": "viamcp" })),
            ("task_update", json!({ "id": "t1", "status": "doing", "progress": 30, "wire": "viamcp" })),
            ("task_list", json!({})),
            ("note_add", json!({ "topic": "glossary", "text": "the wombat module owns paging", "wire": "viamcp" })),
            ("note_search", json!({ "query": "wombat" })),
            ("search", json!({ "query": "wombat" })),
            ("search", json!({ "skipped": true })),
            ("metrics", json!({"replay":true})),
            ("artifact", json!({"wire":"viamcp"})),
            ("build_queue", json!({"explain":true})),
        ],
    );
    for (i, (text, failed)) in first.iter().enumerate() {
        assert!(!failed, "call {i} failed: {text}");
    }
    assert!(first[1].0.contains("viamcp"), "{}", first[1].0);
    assert!(first[3].0.contains("viamcp") && first[3].0.contains("30"), "{}", first[3].0);
    assert!(first[4].0.contains("Port the loader"), "{}", first[4].0);
    assert!(first[7].0.contains("glossary.md"), "{}", first[7].0);

    let wire = lab.repo.join(".claude").join("worktrees").join("viamcp");
    fs::write(wire.join("src").join("fresh.txt"), "made through mcp\n").unwrap();
    let saved = mcp_calls(&lab.repo, &[("checkpoint", json!({ "wire": "viamcp" })), ("plug", json!({}))]);
    assert!(!saved[0].1 && saved[0].0.contains("Saved the uncommitted work"), "{}", saved[0].0);
    assert!(saved[1].1 && saved[1].0.contains("`wire`"), "without a wire, plug says how to name one: {}", saved[1].0);

    lab.commit_all(&wire, "fresh");
    let landed = mcp_calls(
        &lab.repo,
        &[
            ("plug", json!({ "wire": "viamcp", "keep_wire": true })),
            ("sync", json!({ "wire": "viamcp" })),
            ("own", json!({ "wire": "viamcp", "paths": ["src"] })),
            ("own", json!({})),
            ("checkpoint", json!({ "wire": "nosuchwire" })),
            ("wire_drop", json!({ "name": "viamcp", "dry_run": true })),
            ("no_such_tool", json!({})),
            ("wire_checks", json!({ "wire": "viamcp", "add": ["git --version"] })),
            ("scratch_add", json!({ "wire": "viamcp", "path": lab.root.join("viamcp-runs").to_str().unwrap() })),
            ("evidence_add", json!({ "files": [lab.repo.join("README.md").to_str().unwrap()] })),
        ],
    );
    for (i, (said, failed)) in landed.iter().enumerate().skip(7) {
        assert!(!failed, "call {i} failed: {said}");
    }
    assert!(landed[7].0.contains("git --version") && landed[9].0.contains("README.md"), "{:?}", &landed[7..]);
    assert!(!landed[0].1 && landed[0].0.contains("Landed on trunk"), "{}", landed[0].0);
    // The plug made a merge commit on trunk, which the wire now picks up.
    assert!(!landed[1].1 && landed[1].0.contains("trunk"), "{}", landed[1].0);
    assert!(!landed[2].1, "{}", landed[2].0);
    assert!(landed[3].1 && landed[4].1 && landed[4].0.contains("nosuchwire"), "{:?}", &landed[3..5]);
    assert!(!landed[5].1 && wire.is_dir(), "a dry run removes nothing: {}", landed[5].0);
    assert!(landed[6].1 && landed[6].0.contains("unknown tool"));
    assert!(lab.repo.join("src").join("fresh.txt").is_file(), "the main folder followed the plug");
}

#[test]
fn agents_install_keeps_the_written_instructions_current() {
    let lab = Lab::new("agents");
    lab.ok(&lab.repo, &["init"]);
    let agents = lab.repo.join("AGENTS.md");
    let section = lab.ok(&lab.repo, &["agents", "instructions"]);
    for word in ["xt plug", "xt sync", "xt own", "xt search", "xt task", "xt checkpoint", "xt wire drop", "xt lock", "xt agents guide"] {
        assert!(section.contains(word), "the instructions do not mention {word}");
    }
    // The details are a command away, not always loaded.
    let topics = lab.ok(&lab.repo, &["agents", "guide"]);
    assert!(topics.contains("xt agents guide builds") && topics.len() < 1500, "{topics}");
    let guide = lab.ok(&lab.repo, &["agents", "guide", "all"]);
    assert!(guide.contains("xt task claim") && guide.contains("--stop-orphans"), "{guide}");
    let removal = lab.ok(&lab.repo, &["agents", "guide", "removal"]);
    assert!(removal.contains("--stop-orphans") && !removal.contains("xt task claim") && guide.contains(&removal), "{removal}");
    let unknown = lab.xt(&lab.repo, &["agents", "guide", "nonsense"]);
    assert!(!unknown.status.success() && text(&unknown).contains("builds"), "the topics are named: {}", text(&unknown));

    // Not written unless asked for.
    lab.ok(&lab.repo, &["agents", "install"]);
    assert!(!agents.exists());
    lab.ok(&lab.repo, &["agents", "install", "--instructions"]);
    assert_eq!(fs::read_to_string(&agents).unwrap(), section);

    // A section written by an earlier xt is noticed and replaced where it stands.
    let old = "# Project\n\nHouse rules.\n\n## Working in this repository (Crosstalk)\n\n- an old rule\n\n## Style\n\nTabs.\n";
    fs::write(&agents, old).unwrap();
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("xt agents install"));
    lab.ok(&lab.repo, &["agents", "install"]);
    let now = fs::read_to_string(&agents).unwrap();
    assert!(now.starts_with("# Project\n\nHouse rules.\n\n## Working in this repository (Crosstalk)\n"), "{now}");
    assert!(now.ends_with("\n\n## Style\n\nTabs.\n") && !now.contains("an old rule") && now.contains("xt search"), "{now}");
    assert!(!lab.ok(&lab.repo, &["doctor"]).contains("earlier xt"));
}

/// The line of `xt status` about one wire.
fn status_line(lab: &Lab, name: &str) -> String {
    let status = lab.ok(&lab.repo, &["status", "--all"]);
    status.lines().find(|l| l.trim_start().starts_with(name)).unwrap_or_default().to_string()
}

#[cfg(windows)]
#[test]
fn status_and_dry_run_see_use_anywhere_inside_a_wire() {
    use std::os::windows::fs::OpenOptionsExt;
    let lab = Lab::new("inuse-deep");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    lab.wire("beta");
    let dry_run = || lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert!(!status_line(&lab, "alpha").contains("IN USE"));
    assert_eq!(dry_run().status.code(), Some(0));

    // A process working in a subfolder of the wire, not in its top folder.
    let mut busy = Command::new("ping")
        .args(["-n", "30", "127.0.0.1"])
        .current_dir(wire.join("src"))
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(status_line(&lab, "alpha").contains("IN USE"), "{}", status_line(&lab, "alpha"));
    assert!(!status_line(&lab, "beta").contains("IN USE"), "only the wire in use is marked");
    let plan = dry_run();
    assert_eq!(plan.status.code(), Some(4));
    assert!(text(&plan).contains("BLOCKED: a process is using the wire"), "{}", text(&plan));
    busy.kill().unwrap();
    busy.wait().unwrap();

    // No process works in the wire, but one holds a file in it open: this
    // test. The holder is named, with the file.
    let held = fs::OpenOptions::new().read(true).share_mode(1).open(wire.join("README.md")).unwrap();
    assert!(status_line(&lab, "alpha").contains("IN USE"), "{}", status_line(&lab, "alpha"));
    let plan = dry_run();
    assert_eq!(plan.status.code(), Some(4));
    let me = format!("pid {} ", std::process::id());
    assert!(text(&plan).contains(&me) && text(&plan).contains("holds README.md open"), "{}", text(&plan));
    assert!(lab.ok(&lab.repo, &["status", "--all"]).contains("holds README.md open"), "status names it too");
    assert!(!lab.xt(&lab.repo, &["wire", "drop", "alpha"]).status.success(), "the real removal agrees");
    drop(held);

    // Looking changed nothing, and a free wire is free again.
    assert!(!status_line(&lab, "alpha").contains("IN USE"));
    assert_eq!(dry_run().status.code(), Some(0));
    assert_eq!(lab.git(&wire, &["status", "--porcelain"]), "");
    lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!wire.exists());
}

/// `xt status | head` from a shell in a wire used to list that shell and the
/// other side of the pipe as users of the wire.
#[cfg(windows)]
#[test]
fn status_does_not_count_the_command_that_asks() {
    use std::os::windows::process::CommandExt;
    let lab = Lab::new("inuse-own");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    // Somebody else's work in the wire, started well before.
    let other = idle_in(&wire);
    std::thread::sleep(std::time::Duration::from_millis(3500));
    // The other side of the pipe has no session that can be read, as a
    // program of Git Bash has none, while xt itself has one.
    let piped = |args: &str| {
        let out = Command::new("cmd")
            .raw_arg(format!("/C {} {args} | cmd /C \"set XT_SESSION=& findstr /V zzzz\"", env!("CARGO_BIN_EXE_xt")))
            .current_dir(&wire)
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env("XT_SESSION", "s-asking")
            .output()
            .unwrap();
        text(&out)
    };
    let status = piped("status --all");
    assert!(status.contains("IN USE") && status.contains("-n 40 127.0.0.1"), "the other process is named: {status}");
    assert!(!status.contains("findstr") && !status.contains("cmd.exe"), "its own shell and pipe are not: {status}");
    stop(other);
    let status = piped("status --all");
    assert!(!status.contains("IN USE") && !status.contains("--stop-orphans"), "{status}");
    // The wire still cannot be removed from a shell that stands in it, and
    // the answer says that the shell is the asker's own.
    let plan = piped("wire drop alpha --dry-run");
    assert!(plan.contains("part of the command that is asking") && plan.contains("run the command from another folder"), "{plan}");
    assert!(!plan.contains("--stop-orphans"), "{plan}");
}

/// Not a test: a stand-in for a file browser or editor window, which holds
/// the folder `XT_TEST_HOLD` names open, as Explorer and VS Code do, until it
/// is stopped. Does nothing unless it was started for that.
#[cfg(windows)]
#[test]
fn hold_a_folder_open_for_another_test() {
    use std::os::windows::fs::OpenOptionsExt;
    let Ok(folder) = std::env::var("XT_TEST_HOLD") else { return };
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let _held = fs::OpenOptions::new()
        .read(true)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&folder)
        .unwrap();
    println!("holding");
    std::thread::sleep(std::time::Duration::from_secs(120));
}

#[cfg(windows)]
#[test]
fn a_window_that_only_shows_a_folder_is_named_as_harmless() {
    use std::io::BufRead;
    let lab = Lab::new("window");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    // This test program, named as VS Code is, holding a folder of the wire.
    let editor = lab.root.join("Code.exe");
    fs::copy(std::env::current_exe().unwrap(), &editor).unwrap();
    let mut window = Command::new(&editor)
        .args(["hold_a_folder_open_for_another_test", "--exact", "--nocapture"])
        .env("XT_TEST_HOLD", wire.join("src"))
        .current_dir(&lab.root)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = std::io::BufReader::new(window.stdout.take().unwrap()).lines();
    assert!(lines.any(|l| l.is_ok_and(|l| l.contains("holding"))), "the window holds the folder");

    let line = status_line(&lab, "alpha");
    assert!(line.contains("OPEN IN A WINDOW") && !line.contains("IN USE"), "{line}");
    let status = lab.ok(&lab.repo, &["status", "--all"]);
    assert!(status.contains("Code.exe (an editor): holds src/ open") && status.contains("closing it is safe"), "{status}");
    assert!(!status.contains("which has ended") && !status.contains("--stop-orphans"), "{status}");
    let json = lab.ok(&lab.repo, &["status", "--json"]);
    assert!(json.contains("\"in_use_harmless\": true") && json.contains("\"harmless\": true"), "{json}");
    let refused = lab.xt(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!refused.status.success(), "the folder cannot go while it is held");
    assert!(text(&refused).contains("held open by a file browser or editor window") && text(&refused).contains("safe to close"));

    let _ = window.kill();
    let _ = window.wait();
    assert!(wait_for(10, || !status_line(&lab, "alpha").contains("OPEN")));
    lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
}

#[test]
fn drop_names_the_ignored_files_it_deletes() {
    let lab = Lab::new("ignored");
    fs::write(lab.repo.join(".gitignore"), "target/\n*.local\n").unwrap();
    lab.commit_all(&lab.repo, "ignore build output");
    lab.ok(&lab.repo, &["init"]);
    // Settings the wire is given from the main folder are not worth a mention.
    lab.ok(&lab.repo, &["agents", "install"]);
    let wire = lab.wire("alpha");
    assert!(wire.join(".claude").join("settings.local.json").is_file());
    let plan = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert!(!plan.contains("Ignored by Git"), "{plan}");

    fs::create_dir_all(wire.join("target")).unwrap();
    fs::write(wire.join("target").join("out.bin"), "built\n").unwrap();
    fs::write(wire.join("env.local"), "secret=1\n").unwrap();
    append(&wire.join(".claude").join("settings.local.json"), "\n").unwrap();

    let plan = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert!(plan.contains("Uncommitted work: none"), "ignored files do not block: {plan}");
    for name in ["target/", "env.local", ".claude/settings.local.json"] {
        assert!(plan.contains(name), "the preview does not name {name}: {plan}");
    }
    assert!(plan.contains("NOT saved"), "{plan}");

    let out = lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(out.contains("not saved") && out.contains("target/") && out.contains("env.local"), "{out}");
    assert!(!wire.exists());
}

/// Something that just sits in a folder for a while, as a shell would.
#[cfg(windows)]
fn idle_in(folder: &Path) -> std::process::Child {
    Command::new("ping")
        .args(["-n", "40", "127.0.0.1"])
        .current_dir(folder)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

#[cfg(windows)]
fn stop(mut child: std::process::Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

#[cfg(windows)]
#[test]
fn a_process_inside_a_linked_folder_keeps_the_wire() {
    let lab = Lab::new("inuse-link");
    lab.ok(&lab.repo, &["init", "--link", "docs"]);
    let alpha = lab.wire("alpha");
    let beta = lab.wire("beta");
    let dry_run = |name: &str| lab.xt(&lab.repo, &["wire", "drop", name, "--dry-run"]);
    assert_eq!(dry_run("alpha").status.code(), Some(0));

    // Started the way PowerShell or cmd would: the process names the wire's own path.
    let busy = idle_in(&alpha.join("docs").join("guide"));
    assert!(status_line(&lab, "alpha").contains("IN USE"), "{}", status_line(&lab, "alpha"));
    assert!(!status_line(&lab, "beta").contains("IN USE"), "the other wire links the same folder but is free");
    let plan = dry_run("alpha");
    assert_eq!(plan.status.code(), Some(4));
    let said = text(&plan).to_lowercase();
    assert!(said.contains("ping.exe") && said.contains("linked folders"), "{}", text(&plan));
    let refused = lab.xt(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!refused.status.success() && text(&refused).contains("in use"), "{}", text(&refused));
    assert!(alpha.join("src").join("lib.txt").is_file(), "nothing may be removed");
    stop(busy);
    assert!(!status_line(&lab, "alpha").contains("IN USE"));

    // Started the way Git Bash does: the process names the folder in the
    // shared base, so it could be in either wire.
    let shared = lab.base_tree().join("docs").join("guide");
    let busy = idle_in(&shared);
    for name in ["alpha", "beta"] {
        let plan = dry_run(name);
        assert_eq!(plan.status.code(), Some(4), "{}", text(&plan));
        assert!(text(&plan).contains("shared folder `docs`"), "{}", text(&plan));
    }
    assert!(!lab.xt(&lab.repo, &["wire", "drop", "alpha"]).status.success());
    assert!(alpha.is_dir());
    stop(busy);

    // The same, but started by a process that is working in beta: it is
    // beta's, so alpha is free.
    let busy = Command::new("cmd")
        .args(["/C", "start", "/B", "/WAIT", "/D"])
        .arg(&shared)
        .args(["ping", "-n", "40", "127.0.0.1"])
        .current_dir(&beta)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(status_line(&lab, "beta").contains("IN USE"));
    assert_eq!(dry_run("alpha").status.code(), Some(0), "{}", text(&dry_run("alpha")));
    lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!alpha.exists());
    let _ = Command::new("taskkill").args(["/PID", &busy.id().to_string(), "/T", "/F"]).output();
    stop(busy);
    assert!(lab.base_tree().join("docs").join("d0.md").is_file(), "the base is never touched");
}

#[cfg(windows)]
#[test]
fn killing_a_lock_holder_ends_its_command_too() {
    let lab = Lab::new("tie");
    lab.ok(&lab.repo, &["init"]);
    let pid_file = lab.root.join("pid.txt");
    let script = format!("$PID | Out-File -Encoding ascii '{}'; Start-Sleep 60", pid_file.display());
    let alive = |pid: &str| {
        let out = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains(pid)
    };
    let wait_for = |what: &dyn Fn() -> bool| {
        for _ in 0..100 {
            if what() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    };

    let mut holder = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&lab.repo)
        .args(["lock", "bench", "--", "powershell", "-NoProfile", "-Command", &script])
        .spawn()
        .unwrap();
    assert!(wait_for(&|| pid_file.is_file() && !fs::read_to_string(&pid_file).unwrap().trim().is_empty()));
    let pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
    assert!(alive(&pid));

    // Kill only xt, not its children, as `taskkill /F` without `/T` does.
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(wait_for(&|| !alive(&pid)), "the command outlived the lock holder");
    // And the lock is free for the next one.
    let next = lab.xt(&lab.repo, &["lock", "bench", "--", "cmd", "/C", "exit", "7"]);
    assert_eq!(next.status.code(), Some(7), "the command's own exit code still comes through");
}

#[test]
fn untracked_agent_files_travel_into_wires() {
    let lab = Lab::new("carry");
    lab.ok(&lab.repo, &["init"]);
    lab.ok(&lab.repo, &["agents", "install", "--mcp", "--instructions"]);
    assert!(lab.repo.join("AGENTS.md").is_file() && lab.repo.join(".mcp.json").is_file());

    // Nothing was committed, yet a new wire has both, and Git sees no change.
    let wire = lab.wire("alpha");
    for name in ["AGENTS.md", ".mcp.json"] {
        assert_eq!(fs::read(wire.join(name)).unwrap(), fs::read(lab.repo.join(name)).unwrap(), "{name}");
    }
    assert_eq!(lab.git(&wire, &["status", "--porcelain"]), "");
    assert_eq!(lab.git(&lab.repo, &["status", "--porcelain"]), "");
    let plan = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert!(!plan.contains("Ignored by Git"), "plain copies are not worth a mention: {plan}");

    // When the main folder's copy changes, installing again updates the wire's.
    append(&lab.repo.join("AGENTS.md"), "\n## House rules\n\nTabs.\n").unwrap();
    let out = lab.ok(&lab.repo, &["agents", "install"]);
    assert!(out.contains("alpha"), "{out}");
    assert!(fs::read_to_string(wire.join("AGENTS.md")).unwrap().contains("House rules"));

    // A file the repository tracks is left to Git.
    let other = Lab::new("carry-tracked");
    fs::write(other.repo.join("AGENTS.md"), "# Tracked rules\n").unwrap();
    other.commit_all(&other.repo, "rules");
    other.ok(&other.repo, &["init"]);
    let wire = other.wire("alpha");
    assert_eq!(fs::read_to_string(wire.join("AGENTS.md")).unwrap(), "# Tracked rules\n");
    let exclude = fs::read_to_string(other.repo.join(".git").join("info").join("exclude")).unwrap_or_default();
    assert!(!exclude.contains("AGENTS.md"), "{exclude}");
}

#[test]
fn plugs_land_on_the_trunk_branch_whatever_the_main_folder_has_checked_out() {
    let lab = Lab::new("trunk-branch");
    let init = lab.ok(&lab.repo, &["init"]);
    assert!(init.contains("trunk branch main"), "{init}");
    let trunk = || lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]);
    let tip = |branch: &str| lab.git(&lab.repo, &["rev-parse", branch]);

    // The main folder moves to a feature branch, as a person at work would.
    lab.git(&lab.repo, &["checkout", "-q", "-b", "feature"]);
    let feature_before = tip("feature");
    let alpha = lab.wire("alpha");
    append(&alpha.join("src").join("lib.txt"), "from alpha
").unwrap();
    lab.commit_all(&alpha, "alpha");
    let out = lab.ok(&alpha, &["plug", "--keep-wire"]);
    assert!(out.contains("Landed") && out.contains("on branch `feature`"), "{out}");
    assert!(out.contains("branch `main` was moved to trunk"), "{out}");
    assert_eq!(tip("main"), trunk(), "main follows trunk");
    assert_eq!(tip("feature"), feature_before, "the feature branch is not trunk's to move");
    assert_eq!(fs::read_to_string(lab.repo.join("src").join("lib.txt")).unwrap(), "one
", "nor are its files");

    // Work committed on the feature branch stays out of trunk.
    fs::write(lab.repo.join("src").join("wip.txt"), "unfinished
").unwrap();
    lab.commit_all(&lab.repo, "work in progress");
    let beta = lab.wire("beta");
    append(&beta.join("src").join("other.txt"), "from beta
").unwrap();
    lab.commit_all(&beta, "beta");
    assert!(lab.ok(&beta, &["plug", "--keep-wire"]).contains("Landed"));
    assert!(lab.xt(&lab.repo, &["wire", "list"]).status.success());
    let in_trunk = lab.git(&lab.repo, &["ls-tree", "-r", "--name-only", "refs/crosstalk/trunk"]);
    assert!(in_trunk.contains("src/other.txt") && !in_trunk.contains("src/wip.txt"), "{in_trunk}");
    assert_eq!(tip("main"), trunk());

    // Back on main, the folder is brought up to trunk by the next plug.
    lab.git(&lab.repo, &["checkout", "-q", "main"]);
    let gamma = lab.wire("gamma");
    fs::write(gamma.join("src").join("gamma.txt"), "g
").unwrap();
    lab.commit_all(&gamma, "gamma");
    assert!(lab.ok(&gamma, &["plug", "--keep-wire"]).contains("fast-forwarded"));
    assert!(lab.repo.join("src").join("gamma.txt").is_file());

    // A set-up from before the branch was recorded learns it at the next plug.
    let old = Lab::new("trunk-legacy");
    old.ok(&old.repo, &["init"]);
    let config = old.repo.join(".git").join("crosstalk").join("config.json");
    let text = fs::read_to_string(&config).unwrap();
    assert!(text.contains("\"trunk_branch\": \"main\""), "{text}");
    fs::write(&config, text.replace("\"trunk_branch\": \"main\"", "\"trunk_branch\": \"\"")).unwrap();
    let wire = old.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "two
").unwrap();
    old.commit_all(&wire, "two");
    let out = old.xt(&wire, &["plug", "--keep-wire"]);
    assert!(out.status.success() && text_of(&out).contains("recorded `main` as the trunk branch"), "{}", text_of(&out));
    assert!(fs::read_to_string(&config).unwrap().contains("\"trunk_branch\": \"main\""));
}

fn text_of(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

#[test]
fn a_failed_check_never_moves_trunk_even_with_commits_made_on_main() {
    let lab = Lab::new("trunk-safe");
    // The check fails when src/other.txt is missing from what is being landed.
    lab.ok(&lab.repo, &["init", "--check", "git cat-file -e HEAD:src/other.txt"]);
    let alpha = lab.wire("alpha");
    append(&alpha.join("src").join("lib.txt"), "from alpha
").unwrap();
    lab.commit_all(&alpha, "alpha");
    assert!(lab.ok(&alpha, &["plug", "--keep-wire"]).contains("Landed"));
    let good = lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]);

    // Someone commits a breaking change straight onto main.
    lab.git(&lab.repo, &["rm", "-q", "src/other.txt"]);
    lab.git(&lab.repo, &["commit", "-q", "-m", "break it"]);
    let beta = lab.wire("beta");
    fs::write(beta.join("src").join("beta.txt"), "b
").unwrap();
    lab.commit_all(&beta, "beta");
    let out = lab.xt(&beta, &["plug", "--keep-wire"]);
    assert_eq!(out.status.code(), Some(3), "{}", text_of(&out));
    let said = text_of(&out);
    assert!(said.contains("Trunk was not changed") && said.contains("1 commit(s) made directly on branch `main`"), "{said}");
    assert_eq!(lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]), good, "trunk still holds the last good commit");

    // Once main is mended, the same wire lands and trunk takes main's commits with it.
    lab.git(&lab.repo, &["revert", "--no-edit", "HEAD"]);
    assert!(lab.ok(&beta, &["plug", "--keep-wire"]).contains("Landed"));
    let trunk = lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]);
    assert_eq!(lab.git(&lab.repo, &["rev-parse", "main"]), trunk);
    assert!(lab.repo.join("src").join("beta.txt").is_file() && lab.repo.join("src").join("other.txt").is_file());
}

#[test]
fn wire_names_cannot_look_like_options() {
    let lab = Lab::new("names");
    lab.ok(&lab.repo, &["init"]);
    for name in ["-x", "ok/-x", "--force"] {
        let out = lab.xt(&lab.repo, &["wire", "new", "--", name]);
        assert!(!out.status.success(), "a wire named {name} was made");
    }
    assert!(lab.ok(&lab.repo, &["wire", "new", "has-a-dash"]).contains("has-a-dash"));
}

#[test]
fn unlock_lets_ordinary_tools_delete_a_base() {
    let lab = Lab::new("unlock");
    lab.ok(&lab.repo, &["init", "--link", "docs", "--hardlink"]);
    let wire = lab.wire("alpha");
    let xt_dir = lab.root.join("repo.xt");
    let base = lab.base_tree();
    let doc = base.join("docs").join("d0.md");
    assert!(append(&doc, "nope\n").is_err(), "the base is protected");

    // Not while a wire still links into it.
    let refused = lab.xt(&lab.repo, &["unlock", xt_dir.to_str().unwrap()]);
    assert!(!refused.status.success() && text(&refused).contains("alpha"), "{}", text(&refused));
    assert!(append(&doc, "nope\n").is_err(), "a refused unlock changes nothing");

    lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!wire.exists());
    let out = lab.ok(&lab.repo, &["unlock", xt_dir.to_str().unwrap()]);
    assert!(out.contains("Unlocked 1 base(s)") && out.contains("Nothing was deleted"), "{out}");
    assert!(base.join("src").join("lib.txt").is_file(), "unlocking deletes nothing");

    // If xt uses the base again, it is protected again, linked folders included.
    let again = lab.wire("beta");
    assert!(append(&doc, "nope\n").is_err(), "a base in use is protected");
    assert!(fs::remove_file(again.join("docs").join("d0.md")).is_err(), "and so is a linked folder");
    assert!(append(&again.join("src").join("lib.txt"), "nope\n").is_err(), "and a hard-linked file");
    lab.ok(&lab.repo, &["wire", "drop", "beta"]);

    // Unlocked, the whole folder goes with an ordinary delete.
    lab.ok(&lab.repo, &["unlock", xt_dir.to_str().unwrap()]);
    fs::remove_dir_all(&xt_dir).expect("an unlocked folder can be deleted");
    assert!(lab.ok(&lab.root, &["unlock", "repo"]).contains("No Crosstalk base was found"));
}

#[test]
fn search_finds_paths_exact_text_and_fragments_of_words() {
    let lab = Lab::new("search-kinds");
    fs::write(lab.repo.join("src").join("packer.rs"), "fn pack_rects(list: &[Rect]) {\n    // the quokka heuristic\n    list.iter().map(|r| r->area);\n}\n").unwrap();
    lab.commit_all(&lab.repo, "packer");
    lab.ok(&lab.repo, &["init"]);
    let find = |args: &[&str]| lab.ok(&lab.repo, &[&["search"], args].concat());

    // Paths: every word somewhere in the path; the file's own name first.
    let files = find(&["packer", "--what", "files"]);
    assert!(files.contains("src/packer.rs  [file]"), "{files}");
    assert!(find(&["guide", "g1", "--what", "files"]).contains("docs/guide/g1.md  [file]"));
    assert!(find(&["packer"]).contains("[file]"), "a plain search names matching files too");

    // Text with punctuation is looked for exactly as typed.
    let exact = find(&["fn pack_rects(list"]);
    assert!(exact.contains("src/packer.rs:1"), "{exact}");
    assert!(find(&["r->area"]).contains("src/packer.rs:3"));
    assert!(find(&["r->volume"]).contains("Nothing found"));

    // A fragment of a word matches no whole word, so every file is read for it.
    let part = find(&["uokk"]);
    assert!(part.contains("src/packer.rs:2") && part.contains("No whole word matched"), "{part}");
    assert!(find(&["ck_rec", "--exact"]).contains("src/packer.rs:1"));
    // Words ignore case. Exact text does too, unless it has a capital letter.
    assert!(find(&["QUOKKA"]).contains("src/packer.rs:2"));
    assert!(find(&["quokka", "--exact"]).contains("src/packer.rs:2"));
    assert!(find(&["QUOKKA", "--exact"]).contains("Nothing found"));
}

#[test]
fn a_wire_made_after_trunk_moved_needs_no_new_base() {
    let lab = Lab::new("delta");
    lab.ok(&lab.repo, &["init", "--link", "docs", "--hardlink"]);
    let alpha = lab.wire("alpha");
    let bases = || fs::read_dir(lab.root.join("repo.xt").join("base")).unwrap().flatten().count();
    assert_eq!(bases(), 1);

    // Trunk moves: a change, a new file, a deletion, and a change inside the linked folder.
    lab.ok(&alpha, &["own", "docs/d0.md", "src/lib.txt"]);
    append(&alpha.join("src").join("lib.txt"), "two\n").unwrap();
    fs::write(alpha.join("src").join("added.txt"), "new\n").unwrap();
    fs::remove_file(alpha.join("src").join("other.txt")).unwrap();
    append(&alpha.join("docs").join("d0.md"), "edited\n").unwrap();
    lab.commit_all(&alpha, "move trunk");
    assert!(lab.ok(&alpha, &["plug", "--keep-wire"]).contains("Landed"));

    // The next wire is made from the same base plus those four files.
    let beta = lab.wire("beta");
    assert_eq!(bases(), 1, "no second base was built");
    assert_eq!(fs::read_to_string(beta.join("src").join("lib.txt")).unwrap(), "one\ntwo\n");
    assert_eq!(fs::read_to_string(beta.join("src").join("added.txt")).unwrap(), "new\n");
    assert!(!beta.join("src").join("other.txt").exists());
    assert_eq!(fs::read_to_string(beta.join("docs").join("d0.md")).unwrap(), "doc 0\nedited\n");
    assert_eq!(fs::read_to_string(beta.join("docs").join("guide").join("g1.md")).unwrap(), "guide 1\n");
    assert_eq!(lab.git(&beta, &["status", "--porcelain"]), "", "the wire matches trunk exactly");
    assert_eq!(lab.git(&beta, &["rev-parse", "HEAD"]), lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]));
    // The base itself still holds the old content, untouched.
    assert_eq!(fs::read_to_string(lab.base_tree().join("src").join("lib.txt")).unwrap(), "one\n");
    assert_eq!(fs::read_to_string(lab.base_tree().join("docs").join("d0.md")).unwrap(), "doc 0\n");

    // Work in such a wire lands like any other.
    lab.ok(&beta, &["own", "src/lib.txt"]);
    append(&beta.join("src").join("lib.txt"), "three\n").unwrap();
    lab.commit_all(&beta, "three");
    assert!(lab.ok(&beta, &["plug", "--keep-wire"]).contains("Landed"));
    assert_eq!(fs::read_to_string(lab.repo.join("src").join("lib.txt")).unwrap(), "one\ntwo\nthree\n");

    // Asked to, an exact base is built instead.
    let out = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&lab.repo)
        .env("XT_BASE_DELTA", "0")
        .args(["wire", "new", "gamma", "--verify"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(bases(), 2);
}

#[test]
fn sync_merges_trunk_and_keeps_local_work() {
    let lab = Lab::new("sync-fast");
    lab.ok(&lab.repo, &["init"]);
    let alpha = lab.wire("alpha");
    let beta = lab.wire("beta");
    append(&alpha.join("src").join("lib.txt"), "from alpha\n").unwrap();
    lab.commit_all(&alpha, "alpha");
    assert!(lab.ok(&alpha, &["plug", "--keep-wire"]).contains("Landed"));

    // Beta has a commit of its own and an uncommitted edit elsewhere.
    fs::write(beta.join("src").join("beta.txt"), "b\n").unwrap();
    lab.commit_all(&beta, "beta");
    append(&beta.join("src").join("other.txt"), "not committed\n").unwrap();
    assert!(lab.ok(&beta, &["sync"]).contains("Merged trunk"));
    assert_eq!(fs::read_to_string(beta.join("src").join("lib.txt")).unwrap(), "one\nfrom alpha\n");
    assert_eq!(lab.git(&beta, &["status", "--porcelain"]), "M src/other.txt", "the uncommitted edit is kept");
    assert_eq!(lab.git(&beta, &["rev-list", "--count", "--merges", "-1", "HEAD"]), "1", "a merge commit was made");
    assert!(lab.ok(&beta, &["sync"]).contains("up to date"));

    // A wire with nothing of its own simply moves up to trunk.
    let gamma = lab.wire("gamma");
    lab.git(&beta, &["checkout", "-q", "--", "."]);
    assert!(lab.ok(&beta, &["plug", "--keep-wire"]).contains("Landed"));
    assert!(lab.ok(&gamma, &["sync"]).contains("Merged trunk"));
    assert_eq!(lab.git(&gamma, &["rev-parse", "HEAD"]), lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]));
    assert!(gamma.join("src").join("beta.txt").is_file());
}

#[test]
fn status_in_a_linked_wire_still_sees_every_kind_of_change() {
    let lab = Lab::new("fast-status");
    lab.ok(&lab.repo, &["init", "--link", "docs"]);
    let wire = lab.wire("alpha");
    assert!(status_line(&lab, "alpha").contains("clean"));
    // A deleted top-level file is no longer in the folder to be named.
    fs::remove_file(wire.join("README.md")).unwrap();
    fs::write(wire.join("new-top.txt"), "x\n").unwrap();
    append(&wire.join("src").join("lib.txt"), "edit\n").unwrap();
    assert!(status_line(&lab, "alpha").contains("3 uncommitted"), "{}", status_line(&lab, "alpha"));
    let refused = lab.xt(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!refused.status.success() && text(&refused).contains("3 uncommitted"), "{}", text(&refused));
    // A checkpoint holds all three, deletion included.
    lab.ok(&wire, &["checkpoint"]);
    let kept = lab.git(&lab.repo, &["ls-tree", "-r", "--name-only", "refs/crosstalk/keep/alpha"]);
    assert!(kept.contains("new-top.txt") && !kept.contains("README.md"), "{kept}");
    assert!(lab.git(&lab.repo, &["show", "refs/crosstalk/keep/alpha:src/lib.txt"]).contains("edit"));
}

#[test]
fn a_landing_with_no_checks_says_that_nothing_was_tested() {
    let lab = Lab::new("plug-plain");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "two");
    let out = lab.ok(&wire, &["plug", "--keep-wire"]);
    assert!(out.contains("Landed") && out.contains("No checks are configured"), "{out}");
    assert!(lab.ok(&wire, &["plug", "--json", "--keep-wire"]).contains("up_to_date"));
}

#[test]
fn a_wire_can_be_stacked_on_another_and_follow_it() {
    let lab = Lab::new("stack");
    lab.ok(&lab.repo, &["init"]);
    let alpha = lab.wire("alpha");
    fs::write(alpha.join("src").join("a1.txt"), "first\n").unwrap();
    lab.commit_all(&alpha, "a1");

    // Started from alpha's unlanded work, by the wire's name.
    lab.ok(&lab.repo, &["wire", "new", "beta", "--from", "alpha", "--verify"]);
    let beta = lab.repo.join(".claude").join("worktrees").join("beta");
    assert!(beta.join("src").join("a1.txt").is_file(), "beta starts with what alpha has");
    assert!(status_line(&lab, "beta").contains("(from alpha)"), "{}", status_line(&lab, "beta"));

    // Alpha goes on; beta picks that up without a merge by hand.
    fs::write(alpha.join("src").join("a2.txt"), "second\n").unwrap();
    lab.commit_all(&alpha, "a2");
    fs::write(beta.join("src").join("b1.txt"), "beta\n").unwrap();
    lab.commit_all(&beta, "b1");
    let out = lab.ok(&beta, &["sync", "--from", "alpha"]);
    assert!(out.contains("Merged alpha into this wire"), "{out}");
    assert!(beta.join("src").join("a2.txt").is_file() && beta.join("src").join("b1.txt").is_file());
    assert_eq!(lab.git(&beta, &["status", "--porcelain"]), "");
    assert!(lab.ok(&beta, &["sync", "--from", "alpha"]).contains("up to date with alpha"));
    assert!(lab.ok(&beta, &["sync"]).contains("up to date with trunk"));

    // A branch works as well as a wire; nonsense is refused.
    lab.ok(&lab.repo, &["wire", "new", "gamma", "--from", "wire/alpha", "--verify"]);
    assert!(lab.repo.join(".claude").join("worktrees").join("gamma").join("src").join("a2.txt").is_file());
    let bad = lab.xt(&beta, &["sync", "--from", "no-such-wire"]);
    assert!(!bad.status.success() && text(&bad).contains("neither a wire nor a branch"), "{}", text(&bad));

    // Landing the stack: alpha first, then beta, which already holds alpha.
    assert!(lab.ok(&alpha, &["plug", "--keep-wire"]).contains("Landed"));
    assert!(lab.ok(&beta, &["plug", "--keep-wire"]).contains("Landed"));
    assert!(lab.repo.join("src").join("b1.txt").is_file() && lab.repo.join("src").join("a2.txt").is_file());
}

#[cfg(windows)]
#[test]
fn builds_are_served_in_the_order_they_asked() {
    let lab = Lab::new("line");
    lab.ok(&lab.repo, &["init", "--build-slots", "1"]);
    let start = |label: &str, then: &str| {
        Command::new(env!("CARGO_BIN_EXE_xt"))
            .current_dir(&lab.repo)
            .args(["build", "--", "cmd", "/C", &format!("echo {label}>>order.txt{then}")])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    // Wait for the line to look a certain way: the machine may be busy.
    let until = |wanted: &str| -> String {
        let mut line = String::new();
        let mut seen: Vec<String> = Vec::new();
        let began = std::time::Instant::now();
        for _ in 0..150 {
            line = lab.ok(&lab.repo, &["build", "--queue"]);
            if seen.last() != Some(&line) {
                eprintln!("[{} ms] {}", began.elapsed().as_millis(), line.lines().collect::<Vec<_>>().join(" | "));
                seen.push(line.clone());
            }
            if line.contains(wanted) {
                return line;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        panic!("the build line never showed `{wanted}`: {line}");
    };
    assert!(lab.ok(&lab.repo, &["build", "--queue"]).contains("all 1 free"));

    // One build holds the only slot until it is told to go on; three more
    // arrive one after another.
    let hold = "Add-Content order.txt first; while (-not (Test-Path go.txt)) { Start-Sleep -Milliseconds 100 }";
    let mut jobs = vec![Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&lab.repo)
        .args(["build", "--", "powershell", "-NoProfile", "-Command", hold])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()];
    until("1 of 1 in use, 0 waiting");
    for (n, label) in ["second", "third", "fourth"].into_iter().enumerate() {
        jobs.push(start(label, ""));
        until(&format!("{} waiting", n + 1));
    }
    let line = until("1 of 1 in use, 3 waiting");
    let at = |what: &str| line.find(what).unwrap_or_else(|| panic!("{what} is not in the line: {line}"));
    assert!(at("running") < at("waiting 1") && at("echo second") < at("echo third") && at("echo third") < at("echo fourth"), "{line}");
    assert!(lab.ok(&lab.repo, &["status"]).contains("Build slots: 1 of 1 in use"));
    fs::write(lab.repo.join("go.txt"), "go\n").unwrap();

    for mut job in jobs {
        assert!(job.wait().unwrap().success());
    }
    let order: Vec<String> = fs::read_to_string(lab.repo.join("order.txt")).unwrap().lines().map(|l| l.trim().to_string()).collect();
    assert_eq!(order, ["first", "second", "third", "fourth"], "served in the order of asking");
    assert!(lab.ok(&lab.repo, &["build", "--queue"]).contains("all 1 free"));
}

#[cfg(windows)]
#[test]
fn a_program_running_from_inside_a_wire_keeps_it() {
    let lab = Lab::new("inuse-exe");
    fs::write(lab.repo.join(".gitignore"), "target/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore build output");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    // A build server, say: a program in the wire's build folder, started
    // from somewhere else.
    fs::create_dir_all(wire.join("target")).unwrap();
    let tool = wire.join("target").join("tool.exe");
    fs::copy(std::env::var("SystemRoot").map(|r| format!("{r}\\System32\\PING.EXE")).unwrap(), &tool).unwrap();
    let mut server = Command::new(&tool)
        .args(["-n", "40", "127.0.0.1"])
        .current_dir(&lab.root)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));

    assert!(status_line(&lab, "alpha").contains("IN USE"), "{}", status_line(&lab, "alpha"));
    let plan = lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert_eq!(plan.status.code(), Some(4));
    assert!(text(&plan).contains("running from a program inside it"), "{}", text(&plan));
    let refused = lab.xt(&lab.repo, &["wire", "drop", "alpha", "--force"]);
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(wire.join("src").join("lib.txt").is_file(), "nothing was removed");
    assert!(lab.ok(&lab.repo, &["wire", "list"]).contains("alpha"), "and the wire is still registered");

    server.kill().unwrap();
    server.wait().unwrap();
    lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!wire.exists());
}

#[test]
fn a_check_limited_to_paths_runs_only_when_they_change() {
    let lab = Lab::new("limited");
    lab.ok(&lab.repo, &["init", "--check", "git --version", "--check-when", "src/**,README.md", "git status --short"]);
    let config = fs::read_to_string(lab.repo.join(".git").join("crosstalk").join("config.json")).unwrap();
    assert!(config.contains("\"git --version\"") && config.contains("\"paths\""), "{config}");

    // A change to the documents: the check for `src` has nothing to say.
    let docs = lab.wire("docs");
    append(&docs.join("docs").join("d0.md"), "more\n").unwrap();
    lab.commit_all(&docs, "docs");
    let out = lab.ok(&docs, &["plug", "--keep-wire"]);
    assert!(out.contains("Passed on the merged result: `git --version`"), "{out}");
    assert!(
        out.contains("Not run, because the merge changes nothing they cover: `git status --short` (when src/**, README.md changes)"),
        "{out}"
    );

    // A change under `src`: both run.
    let code = lab.wire("code");
    append(&code.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&code, "code");
    let out = lab.ok(&code, &["plug", "--keep-wire"]);
    assert!(out.contains("`git --version` (") && out.contains("`git status --short` (") && !out.contains("Not run"), "{out}");

    // The record says what the last plug ran, to people and to programs.
    let status = lab.ok(&lab.repo, &["status", "--all"]);
    // In either order: a plug runs the quicker first, and both take about no time.
    let passed = status.lines().find(|l| l.starts_with("Last plug: wire code landed as")).unwrap_or_default();
    assert!(passed.contains("Passed: `") && passed.contains("`git --version` (") && passed.contains("`git status --short` ("), "{status}");
    let doctor = lab.ok(&lab.repo, &["doctor"]);
    assert!(doctor.contains("`git status --short` (when src/**, README.md changes)  [last run"), "{doctor}");
    assert!(doctor.contains("passed in") && doctor.contains("A landing proves only what they test"), "{doctor}");

    // Only a limited check, and a merge it does not cover: it lands, and says
    // that nothing was run.
    lab.ok(&lab.repo, &["init", "--check-when", "src", "exit 1"]);
    let more = lab.wire("more-docs");
    append(&more.join("docs").join("d1.md"), "more\n").unwrap();
    lab.commit_all(&more, "docs again");
    let out = lab.ok(&more, &["plug", "--keep-wire"]);
    assert!(out.contains("No check covers what this merge changes") && out.contains("`exit 1` (when src changes)"), "{out}");
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("ran no check"));

    // The same check stops a merge it does cover, and that is on record too.
    let bad = lab.wire("bad");
    append(&bad.join("src").join("other.txt"), "x\n").unwrap();
    lab.commit_all(&bad, "code again");
    assert_eq!(lab.xt(&bad, &["plug", "--keep-wire"]).status.code(), Some(3));
    let status = lab.ok(&lab.repo, &["status", "--all"]);
    assert!(status.contains("Last plug: wire bad did not land") && status.contains("Failed: `exit 1`"), "{status}");
    let json: serde_json::Value = serde_json::from_str(&lab.ok(&lab.repo, &["status", "--json"])).unwrap();
    assert_eq!(json["last_plug"]["state"], "failed", "{json}");
    assert_eq!(json["last_plug"]["checks"][0]["passed"], false, "{json}");
    assert!(Path::new(json["last_plug"]["checks"][0]["log"].as_str().unwrap()).is_file(), "the log is where the record says");
}

#[test]
fn paths_the_repository_owns_are_writable_in_every_wire_and_in_the_gate_lane() {
    let lab = Lab::new("owned");
    // A program's output beside its input: ignored by Git, inside a folder
    // that is about to be linked.
    fs::write(lab.repo.join(".gitignore"), "out/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore output");
    let out_in = |root: &Path| root.join("docs").join("guide").join("out");
    fs::create_dir_all(out_in(&lab.repo)).unwrap();
    fs::write(out_in(&lab.repo).join("result.txt"), "made by a test\n").unwrap();

    // Setting up says that this will be refused in a wire, and how to fix it.
    let said = lab.ok(&lab.repo, &["init", "--link", "docs"]);
    assert!(said.contains("programs write inside the linked folder `docs`"), "{said}");
    assert!(said.contains("docs/guide/out") && said.contains("--own \"docs/*/out\""), "{said}");
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("programs write inside the linked folder `docs`"));
    let before = lab.wire("before");
    assert!(fs::create_dir(out_in(&before)).is_err(), "a linked folder refuses the write");

    // Owned: real in every new wire, with the base as it was.
    let said = lab.ok(&lab.repo, &["init", "--own", "docs/*/out"]);
    assert!(said.contains("owned        docs/*/out") && !said.contains("programs write inside"), "{said}");
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("Owned paths  docs/*/out"));
    let after = lab.wire("after");
    fs::create_dir(out_in(&after)).unwrap();
    fs::write(out_in(&after).join("result.txt"), "made in a wire\n").unwrap();
    assert!(!out_in(&lab.base_tree()).exists(), "nothing reached the base");
    assert_eq!(lab.git(&after, &["status", "--porcelain"]), "", "and the wire is still clean");

    // The gate lane holds real copies, as a build slot does: a check that
    // writes inside the linked folder passes there, owned paths or not.
    lab.ok(&lab.repo, &["init", "--own", "none"]);
    let write = if cfg!(windows) { "mkdir docs\\guide\\out\\x" } else { "mkdir docs/guide/out docs/guide/out/x" };
    lab.ok(&lab.repo, &["init", "--check", write]);
    append(&after.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&after, "add two");
    let out = lab.ok(&after, &["plug", "--keep-wire"]);
    assert!(out.contains("Landed"), "{out}");
    let lane = lab.root.join("repo.xt").join("gate").join("lane");
    assert!(lane.join("docs").join("guide").join("out").join("x").is_dir(), "the lane is kept");
    assert!(!out_in(&lab.base_tree()).exists(), "nothing reached the base");

    // The next plug finds what the last one's checks left that Git ignores,
    // as a build in a slot does.
    append(&after.join("src").join("lib.txt"), "three\n").unwrap();
    lab.commit_all(&after, "add three");
    assert_eq!(lab.xt(&after, &["plug", "--keep-wire"]).status.code(), Some(3), "mkdir of a folder that is there fails");
    assert_eq!(fs::read_to_string(lane.join("src").join("lib.txt")).unwrap().replace("\r\n", "\n"), "one\ntwo\nthree\n");
}

/// The times recorded with the gate lane's saved build output, by file.
fn saved_file_times(lab: &Lab) -> std::collections::BTreeMap<String, String> {
    let gold = lab.root.join("repo.xt").join("gold").join("cargo");
    let lanes: Vec<PathBuf> = fs::read_dir(&gold)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_none_or(|e| e != "wire"))
        .collect();
    assert_eq!(lanes.len(), 1, "one saved output from the lane: {lanes:?}");
    fs::read_to_string(lanes[0].join("xt-file-times.txt"))
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(when, file)| (file.to_string(), when.to_string()))
        .collect()
}

#[test]
fn the_gate_lane_rebuilds_only_what_changed_since_its_build_output_was_saved() {
    let lab = Lab::new("warm");
    fs::write(lab.repo.join("Cargo.lock"), "version = 3\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n").unwrap();
    fs::write(lab.repo.join(".gitignore"), "target/\n").unwrap();
    fs::create_dir_all(lab.repo.join("lib")).unwrap();
    fs::write(lab.repo.join("lib").join("a.txt"), "a\n").unwrap();
    lab.commit_all(&lab.repo, "a workspace");
    // The check stands in for a build: it leaves a `target` folder. It only
    // covers `src`.
    let build = if cfg!(windows) { "if not exist target mkdir target" } else { "mkdir -p target" };
    lab.ok(&lab.repo, &["init", "--check-when", "src", build]);
    let plug = |wire: &Path| -> serde_json::Value { serde_json::from_str(&lab.ok(wire, &["plug", "--json", "--keep-wire"])).unwrap() };

    // 1. The first lane has no saved output; what it built is saved.
    let one = lab.wire("one");
    append(&one.join("src").join("lib.txt"), "two\n").unwrap();
    fs::write(one.join("lib").join("a.txt"), "changed\n").unwrap();
    lab.commit_all(&one, "one");
    assert_eq!(plug(&one)["build_output"], "");
    let first = saved_file_times(&lab);
    assert_eq!(first.keys().collect::<Vec<_>>(), ["lib/a.txt", "src/lib.txt"], "the files the lane wrote itself");

    // Output saved by hand from a wire goes beside the lane's, not over it.
    let two = lab.wire("two");
    fs::create_dir_all(two.join("target")).unwrap();
    fs::write(two.join("target").join("by-hand.txt"), "x\n").unwrap();
    lab.ok(&two, &["golden", "save"]);
    let doctor = lab.ok(&lab.repo, &["doctor"]);
    assert!(doctor.contains("by a plug, from the gate lane") && doctor.contains("by hand, from"), "{doctor}");
    // A wire for work that builds nothing goes without it.
    lab.ok(&lab.repo, &["wire", "new", "light", "--no-build-output"]);
    assert!(!lab.repo.join(".claude").join("worktrees").join("light").join("target").exists(), "no build output");
    assert!(lab.wire("full-output").join("target").exists(), "saved build output is restored by default");

    // 2. The lane is kept: the next plug writes only what differs from the
    //    last, so the files it does not touch keep the times the output was
    //    built with, and nothing that depends on them is rebuilt.
    append(&two.join("src").join("other.txt"), "more\n").unwrap();
    lab.commit_all(&two, "two");
    let landed = plug(&two);
    let note = landed["build_output"].as_str().unwrap();
    assert!(note.contains("kept in the gate lane from the last plug"), "{note}");
    let second = saved_file_times(&lab);
    for file in ["lib/a.txt", "src/lib.txt"] {
        assert_eq!(second[file], first[file], "{file} has the time it had when the output was built");
    }
    assert!(second["src/other.txt"] > first["src/lib.txt"], "what the plug changed is new");

    // The lane goes, as with a volume made again: the next plug makes it
    // whole from the saved output, and puts its files' times right.
    let lane = lab.root.join("repo.xt").join("gate").join("lane");
    fs::remove_dir_all(&lane).unwrap();

    // 3. A file goes back to what the base has, in a plug no check covers:
    //    nothing is built or saved.
    let three = lab.wire("three");
    fs::write(three.join("lib").join("a.txt"), "a\n").unwrap();
    lab.commit_all(&three, "back to the first text");
    assert_eq!(plug(&three)["checks_run"], 0);

    // 4. In the next lane that file is a clone of the base, with an old
    //    time, but the saved output was built from other content: it must
    //    count as changed, or a check would pass on code that is not there.
    let four = lab.wire("four");
    append(&four.join("src").join("lib.txt"), "three\n").unwrap();
    lab.commit_all(&four, "four");
    let landed = plug(&four);
    let note = landed["build_output"].as_str().unwrap();
    assert!(note.contains("1 unchanged file(s) kept their build time, 1 changed file(s) were marked new"), "{note}");
    assert!(lab.ok(&lab.repo, &["status"]).contains("Last plug: wire four landed"));
}

#[test]
fn a_build_can_be_given_a_limit_on_how_long_it_holds_its_slot() {
    let lab = Lab::new("max-hold");
    lab.ok(&lab.repo, &["init", "--build-slots", "1"]);
    let slow: &[&str] = if cfg!(windows) { &["ping", "-n", "30", "127.0.0.1"] } else { &["sleep", "30"] };
    let started = std::time::Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&lab.repo)
        .args(["build", "--max-hold", "1s", "--"])
        .args(slow)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", text(&out));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--max-hold"), "{}", text(&out));
    // The last line says how it ended, for output that is cut short.
    let last = |out: &Output| String::from_utf8_lossy(&out.stderr).trim_end().lines().last().unwrap_or_default().to_string();
    assert!(last(&out).contains("xt build: STOPPED at its --max-hold (exit 124) after "), "{}", text(&out));
    let fine = lab.xt(&lab.repo, &["build", "--", "git", "--version"]);
    assert!(last(&fine).starts_with("crosstalk: xt build: passed (exit 0) after "), "{}", text(&fine));
    let failed = lab.xt(&lab.repo, &["build", "--", "git", "no-such-command"]);
    assert!(!failed.status.success() && last(&failed).contains("xt build: FAILED (exit "), "{}", text(&failed));
    assert!(started.elapsed().as_secs() < 20, "the command was not stopped promptly");
    assert!(lab.ok(&lab.repo, &["build", "--queue"]).contains("all 1 free"), "and its slot is free again");
    let bad = lab.xt(&lab.repo, &["build", "--max-hold", "soon", "--", "git", "--version"]);
    assert!(!bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("not a length of time"));
}

#[cfg(windows)]
#[test]
fn build_preserves_disk_errors_and_names_them_in_the_verdict() {
    let lab = Lab::new("disk-error");
    lab.ok(&lab.repo, &["init"]);
    let out = lab.xt(&lab.repo, &["build", "--", "cmd", "/C", "echo write failed (os error 112) 1>&2 & exit /b 9"]);
    assert_eq!(out.status.code(), Some(9), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("os error 112") && err.contains("started cmd"), "{err}");
    let last = err.lines().last().unwrap();
    assert!(last.contains("FAILED (exit 9)") && last.contains("disk full"), "{err}");
}

#[cfg(windows)]
#[test]
fn ordinary_build_gets_a_turn_between_exclusives() {
    let lab = Lab::new("fair");
    lab.ok(&lab.repo, &["init", "--build-slots", "2"]);
    let wire = lab.wire("other");
    let run = |at: &Path, opts: &[&str], script: &str| {
        Command::new(env!("CARGO_BIN_EXE_xt"))
            .current_dir(at)
            .arg("build")
            .args(opts)
            .args(["--", "powershell", "-NoProfile", "-Command", script])
            .env("ORDER", lab.root.join("order.txt"))
            .env("GO", lab.root.join("go"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let until = |needle: &str| {
        for _ in 0..100 {
            if lab.ok(&lab.repo, &["build", "--queue"]).contains(needle) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("missing {needle}");
    };
    let mut first = run(&lab.repo, &["--exclusive", "--max-hold", "90s"],
        "Add-Content $env:ORDER first; while (!(Test-Path $env:GO)) { Start-Sleep -Milliseconds 100 }");
    until("  exclusive ");
    // The new slot must also wait, even though it did not exist when
    // the benchmark took the exclusive lock.
    lab.ok(&lab.repo, &["init", "--build-slots", "3"]);
    until("3 of 3 in use");
    let mut next = run(&wire, &["--exclusive"], "Add-Content $env:ORDER second");
    until("1 waiting");
    let mut ordinary = run(&lab.repo, &[], "Add-Content $env:ORDER ordinary");
    until("2 waiting");
    fs::write(lab.root.join("go"), "").unwrap();
    for child in [&mut first, &mut next, &mut ordinary] {
        assert!(child.wait().unwrap().success());
    }
    let order = fs::read_to_string(lab.root.join("order.txt")).unwrap();
    assert_eq!(order.lines().collect::<Vec<_>>(), ["first", "ordinary", "second"]);
}

#[cfg(windows)]
#[test]
fn an_exclusive_build_takes_every_slot_when_its_turn_comes() {
    let lab = Lab::new("exclusive");
    lab.ok(&lab.repo, &["init", "--build-slots", "2"]);
    let build = |options: &[&str], command: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xt"))
            .current_dir(&lab.repo)
            .arg("build")
            .args(options)
            .arg("--")
            .args(command)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    // A command that says it started, then waits to be told to go on.
    let hold = |label: &str, go: &str| {
        format!("Add-Content order.txt {label}; while (-not (Test-Path {go})) {{ Start-Sleep -Milliseconds 100 }}")
    };
    let until = |wanted: &str| -> String {
        let mut line = String::new();
        for _ in 0..150 {
            line = lab.ok(&lab.repo, &["build", "--queue"]);
            if line.contains(wanted) {
                return line;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        panic!("the build line never showed `{wanted}`: {line}");
    };
    let order = || -> Vec<String> {
        fs::read_to_string(lab.repo.join("order.txt")).unwrap_or_default().lines().map(|l| l.trim().to_string()).collect()
    };

    // An ordinary build is running in one of the two slots.
    let mut jobs = vec![build(&["--max-hold", "120s"], &["powershell", "-NoProfile", "-Command", &hold("first", "go1.txt")])];
    let line = until("1 of 2 in use, 0 waiting");
    assert!(line.contains("(pid "), "the line names each process: {line}");
    // Holding the slot comes before PowerShell has started and said so.
    for _ in 0..150 {
        if !order().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    // A known short job may use the idle slot while the benchmark waits.
    let quick = ["cmd", "/C", "echo quick>>quick.txt"];
    assert!(build(&[], &quick).wait().unwrap().success());
    jobs.push(build(&["--exclusive", "--max-hold", "120s"], &["powershell", "-NoProfile", "-Command", &hold("alone", "go2.txt")]));
    until("[exclusive: waits for all 2 slots]");
    let mut backfill = build(&[], &quick);
    for _ in 0..100 {
        if backfill.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(backfill.try_wait().unwrap().is_some_and(|s| s.success()));
    assert_eq!(fs::read_to_string(lab.repo.join("quick.txt")).unwrap().lines().count(), 2);
    // A second short job and an unknown duration must wait for the
    // benchmark. One idle slot grants just one exception per ticket.
    jobs.push(build(&[], &quick));
    jobs.push(build(&[], &["cmd", "/C", "echo late>>order.txt"]));
    let line = until("3 waiting");
    assert!(line.contains("1 of 2 in use") && line.find("waiting 1").unwrap() < line.find("echo late").unwrap(), "{line}");
    assert_eq!(order(), ["first"], "nothing else has started");

    // One exclusive run at a time from one place.
    let again = lab.xt(&lab.repo, &["build", "--exclusive", "--", "cmd", "/C", "echo no"]);
    assert!(!again.status.success(), "{}", text(&again));
    assert!(String::from_utf8_lossy(&again.stderr).contains("already has an exclusive run"), "{}", text(&again));

    // The first build ends: the exclusive run has every slot and starts.
    fs::write(lab.repo.join("go1.txt"), "go\n").unwrap();
    let line = until("  exclusive ");
    assert!(line.contains("2 of 2 in use, 2 waiting"), "{line}");
    for _ in 0..100 {
        if order().len() == 2 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(order(), ["first", "alone"], "the late build is still waiting");
    assert_eq!(fs::read_to_string(lab.repo.join("quick.txt")).unwrap().lines().count(), 2);

    fs::write(lab.repo.join("go2.txt"), "go\n").unwrap();
    for mut job in jobs {
        assert!(job.wait().unwrap().success());
    }
    assert_eq!(order(), ["first", "alone", "late"]);
    assert_eq!(fs::read_to_string(lab.repo.join("quick.txt")).unwrap().lines().count(), 3);
    assert!(lab.ok(&lab.repo, &["build", "--queue"]).contains("all 2 free"));
}

#[test]
fn in_place_compiles_wait_outside_the_slots_for_the_same_target() {
    let lab = Lab::new("cargo-target");
    let r = &lab.repo;
    lab.ok(r, &["init", "--build-slots", "2"]);
    fs::write(r.join("Cargo.toml"), "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n").unwrap();
    fs::write(
        r.join("src/main.rs"),
        r#"fn main() {
        std::fs::write("started", "").unwrap();
        for _ in 0..600 {
            if std::path::Path::new("release").exists(){return}
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }"#,
    )
    .unwrap();
    let mut first = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(r)
        .args(["build", "--here", "--", "cargo", "run", "--offline", "--target-dir", "shared"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..300 {
        if r.join("started").is_file() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(r.join("started").is_file());
    let log = lab.root.join("wait.txt");
    let mut second = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(r)
        .args(["build", "--here", "--", "cargo", "build", "--offline", "--target-dir=./shared"])
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if fs::read_to_string(&log).unwrap_or_default().contains("waiting") || second.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let queue = lab.ok(r, &["build", "--queue"]);
    fs::write(r.join("release"), "").unwrap();
    assert!(first.wait().unwrap().success() && second.wait().unwrap().success());
    assert!(queue.contains("1 of 2 in use, 0 waiting") && queue.contains("cargo-target-"), "{queue}");
    let log = fs::read_to_string(log).unwrap();
    assert!(log.contains("is held by"), "{log}");
}

#[test]
fn take_preflights_folders_and_rolls_back_a_failed_pair() {
    let lab = Lab::new("take-pair");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    for dir in ["made", "existing"] {
        fs::create_dir(r.join(dir)).unwrap();
    }
    fs::write(r.join("made/new"), "fresh").unwrap();
    fs::write(r.join("existing/old"), "old").unwrap();
    let denied = lab.xt(r, &["build", "--here", "--take", "made=existing", "--", "git", "--version"]);
    assert!(
        !denied.status.success() && !text(&denied).contains("acquired ") && text(&denied).contains("--replace"),
        "{}",
        text(&denied)
    );
    lab.ok(r, &["build", "--here", "--replace", "--take", "made=existing", "--", "git", "--version"]);
    assert!(!r.join("existing/old").exists() && r.join("existing/new").is_file());
    assert!(!lab.xt(r, &["build", "--take", "made=../outside", "--", "git", "--version"]).status.success());
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        for name in ["one", "two"] {
            fs::write(r.join(name), "before").unwrap();
        }
        let _busy = fs::OpenOptions::new().read(true).share_mode(1).open(r.join("two")).unwrap();
        let failed = lab
            .xt(r, &["build", "--here", "--take", "made/new=one", "--take", "made/new=two", "--", "git", "--version"]);
        assert!(!failed.status.success() && text(&failed).contains("cannot replace"), "{}", text(&failed));
        for name in ["one", "two"] {
            assert_eq!(fs::read_to_string(r.join(name)).unwrap(), "before");
        }
    }
}

#[test]
fn short_builds_have_a_hard_limit() {
    let lab = Lab::new("short-build");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let cmd = if cfg!(windows) { vec!["ping", "-n", "8", "127.0.0.1"] } else { vec!["sleep", "7"] };
    let mut args = vec!["build", "--short", "--max-hold", "1s", "--"];
    args.extend(cmd);
    assert_eq!(lab.xt(r, &args).status.code(), Some(124));
    assert!(!lab.xt(r, &["build", "--short", "--max-hold", "none", "--", "git", "--version"]).status.success());
    assert!(!lab.xt(r, &["build", "--short", "--exclusive", "--", "git", "--version"]).status.success());
}

#[test]
fn plug_queue_is_visible_and_never_lands_a_forecast() {
    let lab = Lab::new("plug-queue");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let empty = lab.ok(r, &["plug", "--queue"]);
    assert!(empty.contains("Plug queue"));
    let _: serde_json::Value = serde_json::from_str(&lab.ok(r, &["plug", "--queue", "--json"])).unwrap();
    let (a, b) = (lab.wire("first"), lab.wire("second"));
    for (w, text) in [(&a, "first"), (&b, "second")] {
        fs::write(w.join("src/lib.txt"), text).unwrap();
        lab.commit_all(w, text);
    }
    let spawn = |w: &Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xt"))
            .current_dir(w)
            .args(["plug", "--keep-wire"])
            .args(args)
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let until = |needle: &str| {
        for _ in 0..120 {
            let q = lab.ok(r, &["plug", "--queue"]);
            if q.contains(needle) {
                return q;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("queue never showed {needle}");
    };
    let script = if cfg!(windows) { "ping -n 8 127.0.0.1 >nul" } else { "sleep 7" };
    let first = spawn(&a, &["--check", script]);
    until("check 1 of 1");
    let second = spawn(&b, &[]);
    let q = until("second");
    assert!(q.find("first").unwrap() < q.find("second").unwrap(), "{q}");
    let done = first.wait_with_output().unwrap();
    assert!(done.status.success() && text(&done).contains("check 1 of 1"), "{}", text(&done));
    let blocked = second.wait_with_output().unwrap();
    assert_eq!(blocked.status.code(), Some(2), "{}", text(&blocked));
    assert!(text(&blocked).contains("forecast conflict"), "{}", text(&blocked));
    assert_eq!(lab.git(r, &["show", "HEAD:src/lib.txt"]), "first");
    let record: serde_json::Value = serde_json::from_str(
        fs::read_to_string(r.join(".git/crosstalk/landings.jsonl")).unwrap().lines().last().unwrap(),
    )
    .unwrap();
    assert!(record["phases"]["checks_ms"].as_u64().unwrap() >= 5000);
}

#[test]
fn a_plugged_wire_ends_level_with_trunk_and_its_tasks_say_that_it_landed() {
    let lab = Lab::new("follow");
    lab.ok(&lab.repo, &["init", "--check", "git --version"]);
    let (alpha, beta) = (lab.wire("alpha"), lab.wire("beta"));
    lab.ok(&alpha, &["task", "add", "Add a second line"]);
    lab.ok(&alpha, &["task", "claim", "t1"]);
    assert!(!lab.ok(&lab.repo, &["task", "list"]).contains('['), "nothing to remark on yet");

    // Another wire lands first, so trunk is ahead of alpha when it plugs.
    append(&beta.join("src").join("other.txt"), "more\n").unwrap();
    lab.commit_all(&beta, "more");
    lab.ok(&beta, &["plug", "--keep-wire"]);
    append(&alpha.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&alpha, "add two");
    let out = lab.ok(&alpha, &["plug", "--keep-wire"]);
    assert!(out.contains("This wire is level with trunk."), "{out}");

    // The wire holds the commit that landed, the other wire's work included.
    let trunk = lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]);
    assert_eq!(lab.git(&alpha, &["rev-parse", "HEAD"]), trunk);
    assert_eq!(fs::read_to_string(alpha.join("src").join("other.txt")).unwrap(), "other\nmore\n");
    assert_eq!(lab.git(&alpha, &["status", "--porcelain"]), "");
    assert!(status_line(&lab, "alpha").contains("level with trunk"), "{}", status_line(&lab, "alpha"));

    assert!(status_line(&lab, "alpha").contains("landed"), "{}", status_line(&lab, "alpha"));

    // Its task moved to landed, with a line saying where.
    let shown = lab.ok(&lab.repo, &["task", "show", "t1"]);
    assert!(shown.contains("wire landed on trunk as") && shown.contains("status landed"), "{shown}");
    assert!(lab.ok(&lab.repo, &["task", "list"]).contains("landed"));
    // Taken up again, the list says the wire has landed with nothing since.
    lab.ok(&alpha, &["task", "claim", "t1"]);
    let listed = lab.ok(&lab.repo, &["task", "list"]);
    assert!(listed.contains("[its wire landed") && listed.contains("has no commits since]"), "{listed}");
    assert!(lab.ok(&lab.repo, &["task", "list", "--json"]).contains("\"standing\""));

    // New work in the wire: the task is plainly being worked on again.
    append(&alpha.join("src").join("lib.txt"), "three\n").unwrap();
    lab.commit_all(&alpha, "add three");
    assert!(!lab.ok(&lab.repo, &["task", "list"]).contains("[its wire"), "{}", lab.ok(&lab.repo, &["task", "list"]));

    // The wire goes, the task stays "doing": the list says why to doubt it,
    // and where the commit made after the landing is.
    lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    let listed = lab.ok(&lab.repo, &["task", "list"]);
    assert!(listed.contains("[its wire landed") && listed.contains("ago and is gone; commits it made after that are on its branch"), "{listed}");
}

#[test]
fn tasks_of_lanes_land_with_the_wire_they_were_merged_into_even_once_removed() {
    let lab = Lab::new("lanetasks");
    lab.ok(&lab.repo, &["init"]);
    let (int, one, two, idle) = (lab.wire("int"), lab.wire("one"), lab.wire("two"), lab.wire("idle"));
    for (wire, title) in [(&one, "Lane one"), (&two, "Lane two"), (&idle, "Idle lane")] {
        lab.ok(wire, &["task", "add", title]);
    }
    for (wire, id) in [(&one, "t1"), (&two, "t2"), (&idle, "t3")] {
        lab.ok(wire, &["task", "claim", id]);
    }
    append(&one.join("src").join("lib.txt"), "one\n").unwrap();
    lab.commit_all(&one, "lane one");
    append(&two.join("src").join("other.txt"), "two\n").unwrap();
    lab.commit_all(&two, "lane two");
    lab.ok(&lab.repo, &["task", "update", "t1", "--progress", "100"]);

    // Lane one is merged and removed; lane two is merged and kept.
    lab.ok(&int, &["sync", "--from", "one"]);
    lab.ok(&int, &["sync", "--from", "two"]);
    lab.ok(&lab.repo, &["wire", "drop", "one"]);
    let listed = lab.ok(&lab.repo, &["task", "list"]);
    assert!(listed.contains("its commits are on wire/int, not yet on trunk"), "{listed}");

    // One plug of the integration wire lands both lanes' tasks; the lane
    // with no commits of its own keeps its task as it was.
    lab.ok(&int, &["plug", "--keep-wire"]);
    let t1 = lab.ok(&lab.repo, &["task", "show", "t1"]);
    assert!(t1.contains("status done") && t1.contains("(wire one was removed earlier)"), "{t1}");
    let t2 = lab.ok(&lab.repo, &["task", "show", "t2"]);
    assert!(t2.contains("status landed") && t2.contains("with wire int, which holds its wire's commits"), "{t2}");
    assert!(lab.ok(&lab.repo, &["task", "show", "t3"]).contains("status doing"));
    assert!(!lab.repo.join(".git").join("crosstalk").join("dropped").join("one.json").exists(), "nothing left to remember");

    // Taken up again, lane two's task is not moved by someone else's landing
    // of work that was already on trunk.
    lab.ok(&two, &["task", "claim", "t2"]);
    let three = lab.wire("three");
    append(&three.join("README.md"), "three\n").unwrap();
    lab.commit_all(&three, "three");
    lab.ok(&three, &["plug", "--keep-wire"]);
    assert!(lab.ok(&lab.repo, &["task", "show", "t2"]).contains("status doing"));
}

#[test]
fn a_branch_whose_commits_are_in_another_wire_goes_with_its_wire() {
    let lab = Lab::new("lanes");
    lab.ok(&lab.repo, &["init"]);
    let (int, one, two) = (lab.wire("int"), lab.wire("one"), lab.wire("two"));
    append(&one.join("src").join("lib.txt"), "one\n").unwrap();
    lab.commit_all(&one, "lane one");
    append(&two.join("src").join("other.txt"), "two\n").unwrap();
    lab.commit_all(&two, "lane two");

    // Lane one is merged into the integration wire, then removed: nothing of
    // it is on trunk, but all of it is in `int`, so its branch is not needed.
    lab.ok(&int, &["sync", "--from", "one"]);
    let plan = lab.ok(&lab.repo, &["wire", "drop", "one", "--dry-run"]);
    assert!(plan.contains("deleted. Its 1 commit(s) that are not on trunk are all on branch wire/int"), "{plan}");
    let out = lab.ok(&lab.repo, &["wire", "drop", "one"]);
    assert!(out.contains("was deleted: its 1 commit(s) that are not on trunk are all on branch wire/int"), "{out}");
    assert_eq!(lab.git(&lab.repo, &["branch", "--list", "wire/one"]), "");

    // Lane two is removed before anything holds its commit: its branch stays.
    let out = lab.ok(&lab.repo, &["wire", "drop", "two"]);
    assert!(out.contains("is kept: 1 commit"), "{out}");
    assert!(!lab.ok(&lab.repo, &["gc"]).contains("wire/two"), "not while trunk lacks its commit");

    // It reaches trunk by way of the integration wire; clean-up then deletes it.
    lab.ok(&int, &["sync", "--from", "wire/two"]);
    lab.ok(&int, &["plug", "--keep-wire"]);
    let out = lab.ok(&lab.repo, &["gc"]);
    assert!(out.contains("Deleted branch(es) of removed wires") && out.contains("wire/two"), "{out}");
    assert_eq!(lab.git(&lab.repo, &["branch", "--list", "wire/two"]), "");
    assert_eq!(lab.git(&lab.repo, &["branch", "--list", "wire/int"]).trim_start_matches(['+', '*', ' ']), "wire/int");
}

#[test]
fn ignored_files_on_the_keep_list_are_moved_out_before_a_wire_is_removed() {
    let lab = Lab::new("keep");
    fs::write(lab.repo.join(".gitignore"), "target/\nshots/\n*.log\n").unwrap();
    lab.commit_all(&lab.repo, "ignore output");
    let said = lab.ok(&lab.repo, &["init", "--keep", "shots"]);
    assert!(said.contains("kept         shots"), "{said}");
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("Kept paths   shots"));

    let wire = lab.wire("alpha");
    for (file, text) in [
        ("shots/a.png", "picture"),
        ("target/report-1.txt", "report"),
        ("target/deep/report-2.txt", "report"),
        ("target/deep/big.bin", "build output"),
        ("run.log", "log"),
    ] {
        fs::create_dir_all(wire.join(file).parent().unwrap()).unwrap();
        fs::write(wire.join(file), text).unwrap();
    }

    // The repository's list keeps the folder; this removal also keeps the reports.
    let keep = ["--keep", "target/**/report*.txt"];
    let plan = lab.ok(&lab.repo, &[&["wire", "drop", "alpha", "--dry-run"], &keep[..]].concat());
    assert!(plan.contains("Kept, moved to") && plan.contains("shots/") && plan.contains("target/report-1.txt"), "{plan}");
    assert!(plan.contains("NOT saved") && plan.contains("target/") && plan.contains("run.log"), "{plan}");
    assert!(wire.join("shots").join("a.png").is_file(), "a preview moves nothing");

    let out = lab.ok(&lab.repo, &[&["wire", "drop", "alpha"], &keep[..]].concat());
    assert!(out.contains("Kept, moved to"), "{out}");
    assert!(!wire.exists());
    let kept = lab.root.join("repo.xt").join("kept");
    let folder = fs::read_dir(&kept).unwrap().flatten().next().unwrap().path();
    assert!(folder.file_name().unwrap().to_string_lossy().starts_with("alpha-"), "{}", folder.display());
    assert_eq!(fs::read_to_string(folder.join("shots").join("a.png")).unwrap(), "picture");
    assert!(folder.join("target").join("report-1.txt").is_file());
    assert!(folder.join("target").join("deep").join("report-2.txt").is_file());
    assert!(!folder.join("target").join("deep").join("big.bin").exists(), "only what the list names");
    assert!(!folder.join("run.log").exists());
}

#[test]
fn whoever_waits_for_a_lock_is_told_who_holds_it() {
    let lab = Lab::new("lock-holder");
    lab.ok(&lab.repo, &["init"]);
    // The holder keeps the lock until it is told to go on, however busy the
    // machine is.
    let hold: &[&str] = if cfg!(windows) {
        &["powershell", "-NoProfile", "-Command", "while (-not (Test-Path go.txt)) { Start-Sleep -Milliseconds 100 }"]
    } else {
        &["sh", "-c", "while [ ! -f go.txt ]; do sleep 0.1; done"]
    };
    let mut holder = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&lab.repo)
        .args(["lock", "gpu", "--"])
        .args(hold)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut status = String::new();
    for _ in 0..300 {
        status = lab.ok(&lab.repo, &["status"]);
        if status.contains("Lock `gpu`:") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(status.contains("Lock `gpu`: main (") && status.contains(hold[0]), "{status}");

    // Someone else asks for it, and is told who is ahead.
    let mut waiter = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&lab.repo)
        .args(["lock", "gpu", "--", "git", "--version"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let (tell, told) = std::sync::mpsc::channel();
    let stderr = waiter.stderr.take().unwrap();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tell.send(line);
        }
    });
    let said = told.recv_timeout(std::time::Duration::from_secs(60)).expect("the waiter says why it waits");
    assert!(said.contains("lock `gpu` is held by main (") && said.contains("pid "), "{said}");

    fs::write(lab.repo.join("go.txt"), "go\n").unwrap();
    assert!(holder.wait().unwrap().success());
    assert!(waiter.wait().unwrap().success());
    assert!(!lab.ok(&lab.repo, &["status"]).contains("Lock `gpu`"), "and it is free again");
}

#[cfg(windows)]
#[test]
fn processes_nobody_waits_for_are_named_and_can_be_stopped_with_the_wire() {
    let lab = Lab::new("orphans");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    // A watcher left behind: started by a shell that has ended since, and of
    // no session that still runs (run from Claude Code, it would inherit one).
    let started = Command::new("cmd")
        .args(["/C", "start", "/B", "ping", "-n", "60", "127.0.0.1"])
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("XT_SESSION")
        .current_dir(&wire)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(started.success());
    // And somebody's live work: its starter, this test, is still here. Started
    // later, as a separate command: one started with it would be its partner.
    std::thread::sleep(std::time::Duration::from_millis(3500));
    let live = idle_in(&wire);
    std::thread::sleep(std::time::Duration::from_millis(500));

    let plan = lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert_eq!(plan.status.code(), Some(4));
    let plan = text(&plan);
    assert!(plan.contains("-n 60 127.0.0.1") && plan.contains("started "), "each process with its command: {plan}");
    assert!(plan.contains("1 process(es) inside it were started by something that has ended"), "{plan}");
    assert!(plan.contains("`--stop-orphans` stops them first"), "{plan}");

    let refused = lab.xt(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!refused.status.success() && text(&refused).contains("`--stop-orphans` stops those"), "{}", text(&refused));

    // Stopping the orphan is not enough while the live process is there, and
    // the live one is left alone.
    let refused = lab.xt(&lab.repo, &["wire", "drop", "alpha", "--stop-orphans"]);
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(text(&refused).contains("-n 40 127.0.0.1") && !text(&refused).contains("-n 60"), "{}", text(&refused));
    assert!(wire.join("src").join("lib.txt").is_file(), "nothing was removed");

    stop(live);
    let out = lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(out.contains("Removed"), "{out}");
    assert!(!wire.exists());
}

/// Another agent's `xt build ... | grep ... | head` from Git Bash: the pipe's
/// programs are started through a shell that ends at once, and their session
/// cannot be read, so they look left over while the build still runs.
#[cfg(windows)]
#[test]
fn the_other_side_of_a_live_commands_pipe_is_not_stopped() {
    let lab = Lab::new("pipe-partner");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    // The pipe's reader (whose starter ends at once, with no session) and the
    // live command it was started with launch together, just as a pipeline does.
    let mut launcher = Command::new("cmd")
        .args(["/C", "start", "/B", "ping", "-n", "60", "127.0.0.1"])
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("XT_SESSION")
        .current_dir(&wire)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let live = idle_in(&wire);
    assert!(launcher.wait().unwrap().success());
    std::thread::sleep(std::time::Duration::from_millis(500));

    let status = lab.ok(&lab.repo, &["status", "--all"]);
    assert!(status.contains("IN USE") && !status.contains("--stop-orphans"), "{status}");
    let plan = text(&lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]));
    let partner = format!("with pid {} (", live.id());
    assert!(plan.contains("-n 60 127.0.0.1") && plan.contains(&partner), "{plan}");
    assert!(plan.contains("part of the same command") && !plan.contains("started by something that has ended"), "{plan}");
    let refused = text(&lab.xt(&lab.repo, &["wire", "drop", "alpha", "--stop-orphans"]));
    assert!(!refused.contains("Stopped first") && wire.is_dir(), "{refused}");

    // Once the command has ended, nothing waits for what it left.
    stop(live);
    let plan = text(&lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]));
    assert!(plan.contains("started by something that has ended") && plan.contains("-n 60"), "{plan}");
    let out = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--stop-orphans"]);
    assert!(out.contains("Stopped first") && !wire.exists(), "{out}");
}

/// Wait up to `seconds` for `done` to hold.
fn wait_for(seconds: u64, done: impl Fn() -> bool) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    while std::time::Instant::now() < until {
        if done() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    done()
}

#[cfg(windows)]
#[test]
fn a_landed_wire_is_removed_at_once_or_as_soon_as_nothing_uses_it() {
    let lab = Lab::new("ephemeral");
    let said = lab.ok(&lab.repo, &["init"]);
    assert!(said.contains("after a plug the wire is removed"), "new repositories remove landed wires: {said}");

    // Nothing uses it: it goes with the plug, branch and all.
    let alpha = lab.wire("alpha");
    append(&alpha.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&alpha, "two");
    let out = lab.ok(&alpha, &["plug"]);
    assert!(out.contains("Landed") && out.contains("This wire was removed"), "{out}");
    assert!(!alpha.exists());
    assert_eq!(lab.git(&lab.repo, &["branch", "--list", "wire/alpha"]), "");

    // A session is still in it: it goes once that ends.
    let beta = lab.wire("beta");
    append(&beta.join("src").join("other.txt"), "more\n").unwrap();
    lab.commit_all(&beta, "more");
    let session = idle_in(&beta);
    let out = lab.ok(&beta, &["plug"]);
    assert!(out.contains("removed as soon as nothing uses it"), "{out}");
    assert!(beta.is_dir(), "{out}");
    assert!(status_line(&lab, "beta").contains("goes when nothing uses it"), "{}", status_line(&lab, "beta"));
    stop(session);
    assert!(wait_for(30, || !beta.exists()), "the wire is removed once nothing uses it");

    // New work after the landing keeps it.
    let gamma = lab.wire("gamma");
    append(&gamma.join("README.md"), "g\n").unwrap();
    lab.commit_all(&gamma, "g");
    let session = idle_in(&gamma);
    assert!(lab.ok(&gamma, &["plug"]).contains("removed as soon as nothing uses it"));
    append(&gamma.join("README.md"), "more work\n").unwrap();
    lab.commit_all(&gamma, "more work");
    stop(session);
    assert!(wait_for(30, || !status_line(&lab, "gamma").contains("goes when")), "{}", status_line(&lab, "gamma"));
    assert!(gamma.join("README.md").is_file(), "work after the landing is never removed");

    // Kept on request, and listed as landed and removable.
    let delta = lab.wire("delta");
    append(&delta.join("src").join("lib.txt"), "d\n").unwrap();
    lab.commit_all(&delta, "d");
    assert!(lab.ok(&delta, &["plug", "--keep-wire"]).contains("It was kept: --keep-wire"));
    assert!(status_line(&lab, "delta").contains("landed, removable"), "{}", status_line(&lab, "delta"));
    assert!(lab.ok(&lab.repo, &["status", "--all"]).contains("`xt gc --landed` removes them"));

    // A repository can keep them all.
    lab.ok(&lab.repo, &["init", "--drop-after-plug", "off"]);
    append(&delta.join("src").join("lib.txt"), "e\n").unwrap();
    lab.commit_all(&delta, "e");
    assert!(lab.ok(&delta, &["plug"]).contains("this repository keeps landed wires"));
    assert!(delta.is_dir());
}

#[test]
fn several_wires_are_dropped_in_one_call() {
    let lab = Lab::new("drop-many");
    lab.ok(&lab.repo, &["init"]);
    let (a, b, c) = (lab.wire("a"), lab.wire("b"), lab.wire("c"));
    append(&c.join("README.md"), "unsaved\n").unwrap();
    let plan = lab.xt(&lab.repo, &["wire", "drop", "a", "b", "c", "--dry-run"]);
    assert_eq!(plan.status.code(), Some(4), "one of them would be refused");
    assert_eq!(text(&plan).matches("Would remove the folder").count(), 3, "{}", text(&plan));
    let json: serde_json::Value =
        serde_json::from_slice(&lab.xt(&lab.repo, &["wire", "drop", "a", "b", "--dry-run", "--json"]).stdout).unwrap();
    assert_eq!(json.as_array().map(|a| a.len()), Some(2));

    let out = lab.xt(&lab.repo, &["wire", "drop", "a", "b", "c"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("Not removed: c") && text(&out).matches("Removed ").count() == 2, "{}", text(&out));
    assert!(!a.exists() && !b.exists() && c.is_dir());
}

#[test]
fn trimming_removes_incremental_state_and_replaced_test_programs() {
    let lab = Lab::new("trim");
    fs::write(lab.repo.join(".gitignore"), "target/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore target");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    let profile = wire.join("target").join("debug");
    fs::create_dir_all(profile.join("incremental").join("flow-abc")).unwrap();
    fs::write(profile.join("incremental").join("flow-abc").join("query-cache.bin"), vec![7u8; 50_000]).unwrap();
    fs::create_dir_all(profile.join("deps")).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for (name, when) in [("flow-1cc49f716b509d94", old), ("flow-f773edb879ccd715", std::time::SystemTime::now())] {
        for ext in ["exe", "pdb"] {
            let f = fs::File::create(profile.join("deps").join(format!("{name}.{ext}"))).unwrap();
            f.set_len(10_000).unwrap();
            f.set_modified(when).unwrap();
        }
    }
    fs::write(profile.join("deps").join("libcore-1111111111111111.rlib"), "lib").unwrap();

    let out = lab.ok(&wire, &["wire", "trim"]);
    assert!(out.contains("alpha: removed 3 file(s)"), "{out}");
    assert!(!profile.join("incremental").exists());
    assert!(!profile.join("deps").join("flow-1cc49f716b509d94.exe").exists());
    assert!(!profile.join("deps").join("flow-1cc49f716b509d94.pdb").exists());
    assert!(profile.join("deps").join("flow-f773edb879ccd715.exe").is_file(), "the newest build stays");
    assert!(profile.join("deps").join("libcore-1111111111111111.rlib").is_file(), "libraries stay");

    // A build running there holds Cargo's lock: the folder is left alone.
    fs::create_dir_all(profile.join("incremental")).unwrap();
    let lock = fs::File::create(profile.join(".cargo-lock")).unwrap();
    lock.lock().unwrap();
    let out = lab.ok(&lab.repo, &["wire", "trim", "alpha"]);
    assert!(out.contains("a build is running there") && profile.join("incremental").exists(), "{out}");
}

#[test]
fn a_written_plan_becomes_tasks_and_status_says_when_none_are_open() {
    let lab = Lab::new("plan");
    lab.ok(&lab.repo, &["init"]);
    assert!(lab.ok(&lab.repo, &["status", "--all"]).contains("No open tasks"), "a reminder while nothing is filed");
    let plan = lab.root.join("plan.md");
    fs::write(
        &plan,
        "# Plan\n\n| # | Package | Status |\n|---|---|---|\n| 1 | Vehicle physics | done |\n| 2 | Net replication | |\n\n- [ ] Release notes\n",
    )
    .unwrap();
    let preview = lab.ok(&lab.repo, &["task", "import", plan.to_str().unwrap(), "--dry-run"]);
    assert!(preview.contains("Would file 2 task(s)") && preview.contains("Net replication"), "{preview}");
    assert!(!lab.ok(&lab.repo, &["task", "list"]).contains("Net replication"), "a preview files nothing");
    lab.ok(&lab.repo, &["task", "import", plan.to_str().unwrap()]);
    let listed = lab.ok(&lab.repo, &["task", "list"]);
    assert!(listed.contains("Net replication") && listed.contains("Release notes") && !listed.contains("Vehicle"), "{listed}");
    assert!(lab.ok(&lab.repo, &["task", "import", plan.to_str().unwrap()]).contains("Nothing to file"), "no task twice");
    assert!(!lab.ok(&lab.repo, &["status", "--all"]).contains("No open tasks"));
}

#[test]
fn trunk_checks_run_against_trunk_and_are_reported() {
    let lab = Lab::new("trunk-check");
    lab.ok(&lab.repo, &["init"]);
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("No trunk checks"), "doctor says nothing builds what ships");
    let refused = lab.xt(&lab.repo, &["check"]);
    assert!(!refused.status.success() && text(&refused).contains("--trunk-check"), "{}", text(&refused));

    lab.ok(&lab.repo, &["init", "--trunk-check", "git --version", "--trunk-check-every", "1"]);
    let out = lab.ok(&lab.repo, &["check"]);
    assert!(out.contains("Trunk checks passed") && out.contains("`git --version`"), "{out}");
    assert!(lab.ok(&lab.repo, &["status"]).contains("Trunk checks passed"));
    assert!(lab.ok(&lab.repo, &["check", "--if-due"]).contains("Nothing run"), "trunk has not moved");
    assert!(lab.ok(&lab.repo, &["note", "show", "trunk-checks"]).contains("passed"));
    assert!(!lab.ok(&lab.repo, &["status"]).contains("other worktree"), "its folder is Crosstalk's own");
    let doctor = lab.ok(&lab.repo, &["doctor"]);
    assert!(doctor.contains("Trunk checks (after every 1 landing(s))") && doctor.contains("passed in"), "{doctor}");

    // After a landing it runs by itself, in the background.
    let wire = lab.wire("alpha");
    append(&wire.join("README.md"), "x\n").unwrap();
    lab.commit_all(&wire, "x");
    let out = lab.ok(&wire, &["plug"]);
    assert!(out.contains("trunk checks are due and were started"), "{out}");
    let runs = || fs::read_to_string(lab.repo.join(".git").join("crosstalk").join("trunk-checks.jsonl")).unwrap_or_default();
    assert!(wait_for(60, || runs().lines().count() == 2), "{}", runs());
    // It holds its lock until it has written its note.
    assert!(wait_for(30, || !lab.ok(&lab.repo, &["status"]).contains("Lock `trunk-check`")));

    // A failure is news for every agent.
    lab.ok(&lab.repo, &["init", "--trunk-check", "git no-such-command"]);
    let failed = lab.xt(&lab.repo, &["check"]);
    assert_eq!(failed.status.code(), Some(3), "{}", text(&failed));
    assert!(lab.ok(&lab.repo, &["note", "show", "trunk-checks"]).contains("FAILED"));
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("The last trunk check FAILED"));
}

#[test]
fn an_adopted_worktree_moves_onto_the_wires_volume_with_its_work() {
    let lab = Lab::new("migrate");
    fs::write(lab.repo.join(".gitignore"), "shots/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore shots");
    lab.ok(&lab.repo, &["init", "--keep", "shots"]);
    // A worktree another tool made, in that tool's own folder.
    let old = lab.root.join(".codex").join("worktrees").join("side");
    lab.git(&lab.repo, &["worktree", "add", "-q", "-b", "side", old.to_str().unwrap()]);
    append(&old.join("src").join("lib.txt"), "work in progress\n").unwrap();
    fs::create_dir_all(old.join("shots")).unwrap();
    fs::write(old.join("shots").join("a.png"), "picture").unwrap();
    let said = lab.ok(&lab.repo, &["adopt", old.to_str().unwrap()]);
    assert!(said.contains("Warning") && said.contains("Codex") && said.contains("xt wire migrate side"), "{said}");

    let preview = lab.ok(&lab.repo, &["wire", "migrate", "side", "--dry-run"]);
    assert!(preview.contains("Would move") && preview.contains("1 uncommitted file(s) would be carried"), "{preview}");
    assert!(old.join("src").join("lib.txt").is_file(), "a preview moves nothing");

    let out = lab.ok(&lab.repo, &["wire", "migrate", "side"]);
    assert!(out.contains("The old folder was removed"), "{out}");
    let new = lab.repo.join(".claude").join("worktrees").join("side");
    assert!(!old.exists());
    assert_eq!(lab.git(&new, &["branch", "--show-current"]), "side");
    assert!(fs::read_to_string(new.join("src").join("lib.txt")).unwrap().contains("work in progress"));
    assert_eq!(lab.git(&new, &["status", "--porcelain"]), "M src/lib.txt");
    assert_eq!(fs::read_to_string(new.join("shots").join("a.png")).unwrap(), "picture");
    let listed = lab.ok(&lab.repo, &["wire", "list"]);
    assert!(listed.lines().any(|l| l.starts_with("wire") && l.contains("side")), "{listed}");
}

/// Run a Claude Code hook with `input` on stdin; returns what it printed.
fn hook(lab: &Lab, name: &str, input: serde_json::Value) -> String {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&lab.repo)
        .args(["hook", name])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
    String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).to_string()
}

#[test]
fn shell_hooks_keep_builds_in_the_wire_and_explain_a_refused_write() {
    use serde_json::json;
    let lab = Lab::new("shell-hooks");
    lab.ok(&lab.repo, &["init", "--link", "docs"]);
    let wire = lab.wire("alpha");
    let cwd = wire.to_str().unwrap();
    let shell = |command: &str| json!({ "tool_name": "Bash", "cwd": cwd, "tool_input": { "command": command } });

    let outside = format!("CARGO_TARGET_DIR={} cargo build", lab.root.join("shared-target").display());
    let said = hook(&lab, "pre-tool-use", shell(&outside));
    assert!(said.contains("\"deny\"") && said.contains("own `target`"), "{said}");
    assert!(hook(&lab, "pre-tool-use", shell("cargo build --target-dir target/other")).is_empty(), "inside the wire is fine");
    assert!(hook(&lab, "pre-tool-use", shell("cargo build")).is_empty());

    let mut refused = shell("echo x > docs/guide/new.md");
    refused["tool_response"] = json!({ "stdout": "", "stderr": "bash: docs/guide/new.md: Permission denied" });
    let said = hook(&lab, "post-tool-use", refused);
    assert!(said.contains("additionalContext") && said.contains("xt own --deep docs/guide"), "{said}");
    let mut fine = shell("ls");
    fine["tool_response"] = json!({ "stdout": "README.md", "stderr": "" });
    assert!(hook(&lab, "post-tool-use", fine.clone()).is_empty());

    // A command that failed comes as `PostToolUseFailure`, its output in
    // `error`; Python doubles the backslashes of the path it names.
    let python = wire.join("docs").join("guide").join("g1.md").display().to_string().replace('\\', "\\\\");
    let mut failed = shell("python gen.py");
    failed["hook_event_name"] = json!("PostToolUseFailure");
    failed["error"] = json!(format!("Exit code 1\nPermissionError: [Errno 13] Permission denied: '{python}'"));
    let said = hook(&lab, "post-tool-use", failed);
    assert!(said.contains("\"PostToolUseFailure\"") && said.contains("xt own --deep docs/guide"), "{said}");

    // A command that did not fail and only printed the words (a guide, a log)
    // was refused nothing. The same words from a failed command still get the
    // general advice.
    let mut printed = shell("xt agents guide");
    printed["tool_response"] = json!({ "stdout": "A refused edit, `Permission denied` or `Access is denied` inside docs/ means...", "stderr": "" });
    assert!(hook(&lab, "post-tool-use", printed.clone()).is_empty(), "{}", hook(&lab, "post-tool-use", printed.clone()));
    let mut found = shell("grep -rn denied docs");
    found["tool_response"] = json!({ "stdout": "docs/guide/g1.md:3: open failed: Permission denied", "stderr": "" });
    assert!(hook(&lab, "post-tool-use", found.clone()).is_empty(), "{}", hook(&lab, "post-tool-use", found.clone()));
    printed["tool_response"] = json!({ "stdout": "", "stderr": "write failed: Permission denied" });
    assert!(hook(&lab, "post-tool-use", printed.clone()).is_empty(), "nothing names what was refused");
    printed["hook_event_name"] = json!("PostToolUseFailure");
    assert!(hook(&lab, "post-tool-use", printed).contains("xt own <path>"));

    // A program that would not read a file it reached through a link: the
    // hook names the folder to make real. Only for a command that failed.
    let mut loader = shell("app --load docs/guide/g1.md");
    loader["hook_event_name"] = json!("PostToolUseFailure");
    loader["error"] = json!("Exit code 2\nerror: docs/guide/g1.md escapes the project folder");
    let said = hook(&lab, "post-tool-use", loader.clone());
    assert!(said.contains("behind a read-only link") && said.contains("`xt own --deep docs/guide`"), "{said}");
    loader["hook_event_name"] = json!("PostToolUse");
    assert!(hook(&lab, "post-tool-use", loader).is_empty());

    // A build that failed behind a pipe: the command as a whole succeeded,
    // so the hook says what the build's own exit code was.
    let build = lab.xt(&wire, &["build", "--", "git", "no-such-command"]);
    assert!(!build.status.success());
    let mut piped = shell("xt build -- git no-such-command 2>&1 | tail -5");
    piped["tool_response"] = json!({ "stdout": "", "stderr": "" });
    let said = hook(&lab, "post-tool-use", piped.clone());
    assert!(said.contains("the build FAILED") && said.contains("git no-such-command"), "{said}");
    let mut another = piped.clone();
    another["tool_input"]["command"] = json!("xt build -- git --version | tail -5");
    assert!(hook(&lab, "post-tool-use", another).is_empty(), "another build than the one that failed");
    piped["hook_event_name"] = json!("PostToolUseFailure");
    assert!(hook(&lab, "post-tool-use", piped.clone()).is_empty(), "a command that failed says so by itself");
    piped["hook_event_name"] = json!("PostToolUse");
    lab.ok(&wire, &["build", "--", "git", "--version"]);
    assert!(hook(&lab, "post-tool-use", piped).is_empty(), "the newest build passed");

    // Cargo outside `xt build`: said once per session, not for `xt build` itself.
    let built = |command: &str, session: &str| {
        let mut b = fine.clone();
        b["tool_input"]["command"] = json!(command);
        b["session_id"] = json!(session);
        hook(&lab, "post-tool-use", b)
    };
    assert!(built("cargo test --release", "s1").contains("xt build -- cargo"));
    assert!(built("cargo test --release", "s1").is_empty(), "once per session");
    assert!(built("xt build -- cargo test --release", "s2").is_empty());
    assert!(built("cargo fmt", "s2").is_empty());
}

#[test]
fn a_powershell_script_whose_dotnet_paths_miss_the_wire_is_refused() {
    use serde_json::json;
    let lab = Lab::new("dotnet-paths");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    let other = lab.wire("beta");
    // The shell starts in `from`, as Claude Code's does in the session's folder.
    let run = |tool: &str, from: &Path, script: &str| {
        let input = json!({ "tool_name": tool, "cwd": from.to_str().unwrap(), "tool_input": { "command": script } });
        let said = hook(&lab, "pre-tool-use", input);
        serde_json::from_str::<serde_json::Value>(said.trim())
            .map(|out| {
                assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny", "{out}");
                out["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().to_string()
            })
            .unwrap_or_default()
    };
    let script = format!("Set-Location '{}'; $f='src/lib.txt'; [IO.File]::WriteAllText($f, 'x')", wire.display());

    let refused = run("PowerShell", &lab.repo, &script);
    assert!(refused.contains("in the main folder") && refused.contains("[Environment]::CurrentDirectory = $PWD"), "{refused}");
    // Not compared in full: the lab's folder may be given by its short name.
    let used = Path::new("repo").join("src").join("lib.txt");
    assert!(refused.contains(&*used.to_string_lossy()), "names the file it would use: {refused}");
    let refused = run("PowerShell", &other, &script);
    assert!(refused.contains("in the wire at") && refused.contains("beta"), "{refused}");

    // The same script as the refusal says to write it, and scripts that never missed.
    let moved = script.replace("; $f", "; [Environment]::CurrentDirectory = $PWD; $f");
    let full = script.replace("'src/lib.txt'", "\"$PWD\\src\\lib.txt\"");
    for fine in [moved.as_str(), full.as_str(), "[IO.File]::ReadAllText('src/lib.txt')"] {
        assert_eq!(run("PowerShell", &lab.repo, fine), "", "{fine}");
    }
    assert_eq!(run("PowerShell", &wire, &script), "", "the shell started in the wire");
    let main = format!("cd '{}'; cd '{}'; [IO.File]::ReadAllText('src/lib.txt')", wire.display(), lab.repo.display());
    assert_eq!(run("PowerShell", &lab.repo, &main), "", "back in the main folder");
    assert_eq!(run("Bash", &lab.repo, &script), "", "not a PowerShell script");
}

#[test]
fn hooks_refuse_what_harms_other_wires_and_say_what_to_do_instead() {
    use serde_json::json;
    let lab = Lab::new("guards");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    let other = lab.wire("beta");
    fs::create_dir_all(wire.join("target")).unwrap();
    let cwd = wire.to_str().unwrap();
    let shell = |command: &str| json!({ "tool_name": "PowerShell", "cwd": cwd, "tool_input": { "command": command } });
    let reason = |said: String| -> String {
        let out: serde_json::Value = serde_json::from_str(said.trim()).unwrap_or_else(|_| panic!("not refused: {said}"));
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny", "{out}");
        out["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().to_string()
    };

    assert!(reason(hook(&lab, "pre-tool-use", shell("git stash push -m wip"))).contains("xt checkpoint"));
    assert!(hook(&lab, "pre-tool-use", shell("git stash list")).is_empty());
    assert!(hook(&lab, "pre-tool-use", shell("git commit -m \"drop the git stash advice\"")).is_empty());

    let refused = reason(hook(&lab, "pre-tool-use", shell("xt gc --landed")));
    assert!(refused.contains("`$env:XT_OWNER=1; xt gc") && refused.contains("hand the owner"), "{refused}");
    assert!(hook(&lab, "pre-tool-use", shell("$env:XT_OWNER=1; xt gc --landed")).is_empty(), "the owner asked");
    assert!(hook(&lab, "pre-tool-use", shell("xt volume compact --dry-run")).is_empty(), "a dry run changes nothing");
    // In auto mode nobody approves a command, and Claude Code refuses one
    // that sets XT_OWNER: the owner is handed the command instead.
    let mut auto = shell("xt gc --landed");
    auto["permission_mode"] = "auto".into();
    let refused = reason(hook(&lab, "pre-tool-use", auto));
    assert!(!refused.contains("XT_OWNER") && refused.contains("`xt gc --landed`"), "{refused}");
    assert!(hook(&lab, "pre-tool-use", shell("xt status")).is_empty());

    // Every wire says what it is for: when it is made, and before it lands.
    assert!(reason(hook(&lab, "pre-tool-use", shell("xt wire new gamma"))).contains("xt wire new gamma --description"));
    assert!(hook(&lab, "pre-tool-use", shell("xt wire new gamma --description \"eight words or more about what it is for\"")).is_empty());
    // Slightly over 32 words (33..=48) is allowed through without forcing a retry;
    // past the 48-word hard limit is refused before anything chained after it runs.
    let soft = format!("xt wire new gamma --description \"{}\"; cd gamma", ["word"; 35].join(" "));
    assert!(hook(&lab, "pre-tool-use", shell(&soft)).is_empty(), "35 words should not be hard-denied");
    let long = format!("xt wire new gamma --description \"{}\"; cd gamma", ["word"; 50].join(" "));
    let refused = reason(hook(&lab, "pre-tool-use", shell(&long)));
    assert!(refused.contains("this one has 50") && refused.contains("Nothing was run"), "{refused}");
    assert!(reason(hook(&lab, "pre-tool-use", shell("xt plug"))).contains("xt wire describe"));
    lab.ok(&wire, &["wire", "describe", "Keep the hook tests honest about what each guard refuses and allows"]);
    assert!(hook(&lab, "pre-tool-use", shell("xt plug")).is_empty(), "described now");

    for removal in [
        format!("rm -rf {}", other.display()),
        format!("git worktree remove --force {}", other.display()),
        "Remove-Item -Recurse -Force ../beta".to_string(),
    ] {
        assert!(reason(hook(&lab, "pre-tool-use", shell(&removal))).contains("xt wire drop beta"), "{removal}");
    }
    let holder = json!({ "tool_name": "Bash", "cwd": lab.repo, "tool_input": { "command": "rm -rf .claude/worktrees" } });
    assert!(reason(hook(&lab, "pre-tool-use", holder)).contains("xt wire drop"), "a folder holding wires");
    assert!(hook(&lab, "pre-tool-use", shell("rm -rf target")).is_empty(), "a folder inside the wire is not the wire");

    // An edit aimed at the main folder from a session in a wire goes to the wire instead.
    let edit = |cwd: &Path, file: PathBuf| json!({ "tool_name": "Edit", "cwd": cwd, "tool_input": { "file_path": file } });
    let said = reason(hook(&lab, "pre-tool-use", edit(&wire, lab.repo.join("src").join("lib.txt"))));
    // Compared from the repository down: the temporary folder above it may be
    // named in its 8.3 short form here and in full in the message.
    let in_wire = Path::new(".claude").join("worktrees").join("alpha").join("src").join("lib.txt");
    assert!(said.contains("instead: ") && said.contains(&in_wire.display().to_string()), "{said}");
    assert!(hook(&lab, "pre-tool-use", edit(&wire, wire.join("src").join("lib.txt"))).is_empty());
    assert!(hook(&lab, "pre-tool-use", edit(&wire, other.join("src").join("lib.txt"))).is_empty(), "another wire is not main");
    assert!(hook(&lab, "pre-tool-use", edit(&lab.repo, lab.repo.join("README.md"))).is_empty(), "a session in main is left alone");
}

#[cfg(windows)]
#[test]
fn a_process_of_another_live_session_is_not_stopped() {
    use serde_json::json;
    let lab = Lab::new("stops");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    // Started by this test, which still runs: not an orphan.
    let mut other = Command::new("ping")
        .args(["-n", "60", "127.0.0.1"])
        .env("XT_SESSION", "other-session")
        .env("CLAUDE_CODE_SESSION_ID", "other-session")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = other.id();
    let shell = |tool: &str, command: &str, session: &str| {
        hook(&lab, "pre-tool-use", json!({ "tool_name": tool, "cwd": wire, "session_id": session, "tool_input": { "command": command } }))
    };
    let refused = [
        shell("PowerShell", &format!("Stop-Process -Id {pid} -Force"), "mine"),
        shell("Bash", &format!("taskkill //F //PID {pid}"), "mine"),
        shell("PowerShell", &format!("taskkill /F /PID {pid}"), "mine"),
    ];
    // By name it may be a ping of another test that runs beside this one.
    let by_name = shell("PowerShell", "taskkill /IM PING.EXE /F", "mine");
    let allowed = [
        shell("PowerShell", &format!("Stop-Process -Id {pid}"), "other-session"),
        shell("PowerShell", &format!("$env:XT_OWNER=1; Stop-Process -Id {pid}"), "mine"),
        shell("PowerShell", "Stop-Process -Name notepad", "mine"),
    ];
    let _ = other.kill();
    let _ = other.wait();
    for said in refused {
        assert!(said.contains("\"deny\"") && said.contains("other-session"), "{said}");
    }
    assert!(by_name.contains("\"deny\"") && by_name.contains("belongs to another agent session"), "{by_name}");
    for said in allowed {
        assert!(said.is_empty(), "{said}");
    }
}

#[cfg(windows)]
#[test]
fn a_tail_left_by_an_agent_that_ended_is_named_and_stopped() {
    // Git's own `tail`, as agents run it from Git Bash. Git may be on PATH as
    // `Git\cmd\git.exe` or `Git\mingw64\bin\git.exe`.
    let git = Command::new("where").arg("git").output().unwrap();
    let tail = String::from_utf8_lossy(&git.stdout)
        .lines()
        .flat_map(|g| Path::new(g.trim()).ancestors().skip(2).take(2).map(|a| a.join("usr").join("bin").join("tail.exe")).collect::<Vec<_>>())
        .find(|t| t.is_file());
    let Some(tail) = tail else { return };
    let lab = Lab::new("tail");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    // A log the build writes and Git ignores: not work, so the drop may delete it.
    let exclude = lab.repo.join(".git").join("info").join("exclude");
    let mut ignored = fs::read_to_string(&exclude).unwrap_or_default();
    ignored.push_str("\nrun.log\n");
    fs::write(&exclude, ignored).unwrap();
    let log = wire.join("run.log");
    fs::write(&log, "started\n").unwrap();
    // Started elsewhere, by a shell that has ended since: only the open file
    // and the command line lead to the wire.
    let msys = format!("/{}", log.display().to_string().replacen(':', "", 1).replace('\\', "/"));
    // `start` takes its first quoted argument as a window title, and a path
    // with a space (C:\Program Files) is quoted: give it an empty title.
    // Not of a session either: run from Claude Code, it would inherit that
    // live session, and a process of a live session is never an orphan's.
    let started = Command::new("cmd")
        .args(["/C", "start", "", "/B", tail.to_str().unwrap(), "-f", &msys])
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("XT_SESSION")
        .current_dir(&lab.root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(started.success());
    let plan = || text(&lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]));
    assert!(wait_for(10, || plan().contains("tail.exe")), "{}", plan());
    let shown = plan();
    assert!(shown.contains("holds run.log open") || shown.contains("names the wire"), "{shown}");
    assert!(shown.contains("which has ended") && shown.contains("`--stop-orphans` stops them first"), "{shown}");
    let out = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--stop-orphans"]);
    assert!(out.contains("Stopped first") && out.contains("tail.exe"), "{out}");
    assert!(!wire.exists());
}

/// Run `xt` with extra environment variables; returns its output.
fn xt_with(cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_xt"));
    cmd.current_dir(cwd).args(args);
    for k in ["XT_MODEL", "XT_SESSION", "XT_TRANSCRIPT", "CLAUDE_CODE_SESSION_ID"] {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

/// Run `xt` commands one after another as another agent would: from a
/// process of their own (this test program, started again), not from the
/// one running the test. Returns everything they printed.
fn as_another_agent(cwd: &Path, commands: &[&[&str]]) -> String {
    let lines: Vec<String> = commands.iter().map(|c| c.join("\u{1f}")).collect();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["relay_commands_for_another_agent", "--exact", "--nocapture", "--test-threads=1"])
        .env("XT_TEST_RELAY", lines.join("\n"))
        .env("XT_TEST_RELAY_CWD", cwd)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    text(&out)
}

/// Not a test: the other agent of [`as_another_agent`]. Does nothing unless
/// it was started for that.
#[test]
fn relay_commands_for_another_agent() {
    let (Ok(commands), Ok(cwd)) = (std::env::var("XT_TEST_RELAY"), std::env::var("XT_TEST_RELAY_CWD")) else { return };
    for line in commands.lines() {
        let args: Vec<&str> = line.split('\u{1f}').collect();
        let out = xt_with(Path::new(&cwd), &args, &[]);
        println!("{}", text(&out));
        assert!(out.status.success(), "xt {args:?}: {}", text(&out));
    }
}

#[test]
fn wires_say_what_they_are_for_and_every_writer_says_who_it_is() {
    let lab = Lab::new("ident");
    lab.ok(&lab.repo, &["init"]);
    let about = "Port the atlas loader to the new texture format and keep the old one working";

    // A description is 8 to 32 words, or none at all.
    let short = xt_with(&lab.repo, &["wire", "new", "alpha", "--description", "too short"], &[]);
    assert!(!short.status.success() && text(&short).contains("8 to 32 words"), "{}", text(&short));
    let made = xt_with(
        &lab.repo,
        &["wire", "new", "alpha", "--description", about, "--model", "m-1", "--session", "s-1", "--transcript", "T-1"],
        &[],
    );
    assert!(made.status.success(), "{}", text(&made));
    assert!(!text(&made).contains("not given"), "nothing to remind about: {}", text(&made));
    let record = fs::read_to_string(lab.repo.join(".git").join("crosstalk").join("wires").join("alpha.json")).unwrap();
    assert!(record.contains(about) && record.contains("\"model\": \"m-1\"") && record.contains("\"transcript\": \"T-1\""), "{record}");
    assert!(lab.ok(&lab.repo, &["wire", "list"]).contains(about));

    // None: a stand-in is recorded, and the maker is asked for one.
    let bare = xt_with(&lab.repo, &["wire", "new", "beta"], &[]);
    assert!(bare.status.success() && text(&bare).contains("has no description"), "{}", text(&bare));
    assert!(text(&bare).contains("not given") && text(&bare).contains("xt whoami"), "who is missing is said: {}", text(&bare));
    assert!(lab.ok(&lab.repo, &["wire", "list"]).contains("Not described yet"));
    let beta = lab.repo.join(".claude").join("worktrees").join("beta");
    lab.ok(&beta, &["wire", "describe", "Measure how long a cold build of the editor takes on this machine"]);
    assert!(lab.ok(&lab.repo, &["wire", "list"]).contains("Measure how long a cold build"));

    // Notes and tasks carry the model, session and transcript, from the
    // variables or from what `xt whoami` kept for the session.
    let env = [("XT_MODEL", "m-2"), ("XT_SESSION", "s-2"), ("XT_TRANSCRIPT", "T-2")];
    assert!(xt_with(&beta, &["note", "add", "glossary", "atlas means texture sheet"], &env).status.success());
    let note = lab.ok(&lab.repo, &["note", "show", "glossary"]);
    assert!(note.contains(" UTC by beta") && note.contains("*model m-2 · session s-2 · transcript T-2*"), "{note}");
    let kept = xt_with(&beta, &["whoami", "--model", "m-3", "--session", "s-3", "--transcript", "T-3"], &[]);
    assert!(text(&kept).contains("Kept for session s-3") && text(&kept).contains("for wire beta"), "{}", text(&kept));
    let added = xt_with(&beta, &["task", "add", "Time the cold build"], &[("XT_SESSION", "s-3")]);
    assert!(added.status.success() && !text(&added).contains("not given"), "{}", text(&added));
    let shown = lab.ok(&lab.repo, &["task", "show", "t1"]);
    assert!(shown.contains("made by beta · model m-3 · session s-3 · transcript T-3"), "{shown}");
    assert!(shown.contains("UTC beta [model m-3 · session s-3 · transcript T-3]: created"), "{shown}");
    // In the wire where `xt whoami` was told, a command given nothing at all,
    // as from a tool that starts every command afresh, is still signed.
    let bare = xt_with(&beta, &["task", "update", "t1", "--progress", "10"], &[]);
    assert!(bare.status.success() && !text(&bare).contains("not given"), "{}", text(&bare));
    assert!(lab.ok(&lab.repo, &["task", "show", "t1"]).contains("beta [model m-3 · session s-3 · transcript T-3]: 10%"));
    // A session that says who it is is not taken for the wire's last one.
    let other = xt_with(&beta, &["task", "update", "t1", "--progress", "15"], &[("XT_SESSION", "s-9")]);
    assert!(text(&other).contains("not given"), "{}", text(&other));
    // The agent that said who it is is known in the main folder too.
    let same = xt_with(&lab.repo, &["task", "update", "t1", "--progress", "17"], &[]);
    // (Its output lists the task's log, which has a line from s-9.)
    assert!(same.status.success() && !String::from_utf8_lossy(&same.stderr).contains("not given"), "{}", text(&same));
    assert!(lab.ok(&lab.repo, &["task", "show", "t1"]).contains("main [model m-3 · session s-3 · transcript T-3]: 17%"));
    // The main folder is shared, so another agent there takes nothing from a
    // wire. It is told in full once, then in one line.
    let nobody = as_another_agent(
        &lab.repo,
        &[&["task", "update", "t1", "--progress", "20"], &["task", "update", "t1", "--progress", "21"]],
    );
    assert_eq!(nobody.matches("Say who you are once").count(), 1, "{nobody}");
    assert!(nobody.contains("recorded with model, session, transcript not given (`xt whoami`"), "{nobody}");
    assert!(lab.ok(&lab.repo, &["task", "show", "t1"]).contains("main [model not given · session not given]: 20%"));
    // A model alone is kept for the agent that gave it, wherever it works.
    let alone = as_another_agent(
        &lab.repo,
        &[&["whoami", "--model", "m-4"], &["task", "update", "t1", "--progress", "22"]],
    );
    assert!(alone.contains("Kept for the program running your commands"), "{alone}");
    assert!(lab.ok(&lab.repo, &["task", "show", "t1"]).contains("main [model m-4 · session not given]: 22%"));

    // The page has the wires, with what they are for and who made them.
    let page = fs::read_to_string(lab.ok(&lab.repo, &["web"]).trim()).unwrap();
    assert!(page.contains("\"wires\":[") && page.contains(about) && page.contains("\"m-1\""), "the page lists the wires");
    assert!(page.contains("tab-wires") && page.contains("\"created_unix\""));
}

/// The names of every file below `dir`.
fn walk_names(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            out.extend(walk_names(&entry.path()));
        } else {
            out.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    out
}

/// Run Cargo in `cwd` the way an agent's shell would, with nothing of xt's in
/// its environment: the settings Crosstalk wrote above the wires are what
/// send it through the cache.
fn cargo(cwd: &Path, args: &[&str]) -> Output {
    let out = Command::new("cargo")
        .current_dir(cwd)
        .args(args)
        .env_remove("RUSTC_WRAPPER")
        .env_remove("XT_RUST_CACHE")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .output()
        .unwrap();
    assert!(out.status.success(), "cargo {args:?}: {}", text(&out));
    out
}

#[test]
fn wires_share_what_they_compile_through_the_rust_cache() {
    let lab = Lab::new("rust-cache");
    let r = &lab.repo;
    fs::write(r.join("Cargo.toml"), "[workspace]\nmembers = [\"core\", \"paths\", \"app\"]\nresolver = \"2\"\n").unwrap();
    fs::create_dir_all(r.join("core").join("src")).unwrap();
    fs::create_dir_all(r.join("paths").join("src")).unwrap();
    fs::create_dir_all(r.join("app").join("src")).unwrap();
    fs::write(r.join("core").join("Cargo.toml"), "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(r.join("core").join("src").join("lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    // A library that puts its own folder into what it makes: a wire must
    // never be given another wire's copy of it.
    fs::write(r.join("paths").join("Cargo.toml"), "[package]\nname = \"paths\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(r.join("paths").join("src").join("lib.rs"), "pub fn here() -> &'static str { env!(\"CARGO_MANIFEST_DIR\") }\n").unwrap();
    fs::write(
        r.join("app").join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncore-lib = { path = \"../core\" }\npaths = { path = \"../paths\" }\n",
    )
    .unwrap();
    fs::write(r.join("app").join("src").join("main.rs"), "fn main() { println!(\"{} {}\", core_lib::answer(), paths::here()); }\n").unwrap();
    fs::write(r.join(".gitignore"), "target/\n").unwrap();
    lab.commit_all(r, "a workspace");
    let said = lab.ok(r, &["init", "--rust-cache", "on", "--check", "cargo build --offline"]);
    assert!(said.contains("rust cache   wrote") && said.contains(".cargo"), "{said}");
    assert!(lab.ok(r, &["doctor"]).contains("Rust cache   on"));

    // The first wire compiles everything and keeps it.
    let alpha = lab.wire("alpha");
    cargo(&alpha, &["build", "--offline"]);
    let first = lab.ok(r, &["cache", "--json"]);
    let report: serde_json::Value = serde_json::from_str(&first).unwrap();
    assert!(report["entries"].as_u64().unwrap() >= 2 && report["hits"] == 0, "{first}");

    // The second gets the library from the cache, and its own program.
    let beta = lab.wire("beta");
    cargo(&beta, &["build", "--offline"]);
    let after: serde_json::Value = serde_json::from_str(&lab.ok(r, &["cache", "--json"])).unwrap();
    assert!(after["hits"].as_u64().unwrap() >= 1, "{after}");
    assert!(after["own"].as_u64().unwrap() >= 1, "the library names its wire, so it is kept for that wire: {after}");
    let exe = |w: &Path| w.join("target").join("debug").join(if cfg!(windows) { "app.exe" } else { "app" });
    let ran = Command::new(exe(&beta)).output().unwrap();
    let printed = String::from_utf8_lossy(&ran.stdout).to_string();
    assert!(printed.starts_with("42 ") && printed.trim_end().ends_with(&format!("beta{}paths", std::path::MAIN_SEPARATOR)), "{printed}");
    assert!(lab.ok(r, &["cache"]).contains("came from the cache"));
    // Programs are compiled, never kept: one is served again only when
    // everything it links is the same.
    let kept_files = walk_names(&lab.root.join("repo.xt").join("cache").join("rust").join("o"));
    assert!(kept_files.iter().any(|n| n.ends_with(".rlib")), "{kept_files:?}");
    assert!(!kept_files.iter().any(|n| n.ends_with(".exe") || n == "app"), "{kept_files:?}");

    // Cargo finds everything fresh afterwards, and an edit is compiled.
    let again = cargo(&beta, &["build", "--offline", "-v"]);
    assert!(!text(&again).contains("Compiling"), "{}", text(&again));
    fs::write(beta.join("core").join("src").join("lib.rs"), "pub fn answer() -> u32 { 43 }\n").unwrap();
    cargo(&beta, &["build", "--offline"]);
    assert!(String::from_utf8_lossy(&Command::new(exe(&beta)).output().unwrap().stdout).starts_with("43 "));

    // The gate lane compiles for real while it has no incremental state of
    // its own, and keeps that state with what it saves for the next plug.
    append(&alpha.join("README.md"), "more\n").unwrap();
    lab.commit_all(&alpha, "more");
    let misses = |v: &serde_json::Value| v["misses"].as_u64().unwrap();
    let before = misses(&serde_json::from_str(&lab.ok(r, &["cache", "--json"])).unwrap());
    let out = lab.ok(&alpha, &["plug", "--keep-wire"]);
    assert!(out.contains("Landed"), "{out}");
    let lane: serde_json::Value = serde_json::from_str(&lab.ok(r, &["cache", "--json"])).unwrap();
    assert!(misses(&lane) > before, "the lane compiled for its own incremental state: {lane}");
    let gold = lab.root.join("repo.xt").join("gold").join("cargo");
    let kept_state = walkdir_has(&gold, "incremental");
    assert!(kept_state, "the lane's saved output keeps its incremental state");

    // Compiles kept for one wire alone go when that wire is removed.
    let kept_for = |name: &str| -> usize {
        let o = lab.root.join("repo.xt").join("cache").join("rust").join("o");
        fs::read_dir(o)
            .unwrap()
            .flatten()
            .filter_map(|e| fs::read_to_string(e.path().join("meta.json")).ok())
            .filter_map(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .filter(|m| m["owner"].as_str().is_some_and(|o| o.ends_with(name)))
            .count()
    };
    assert!(kept_for("beta") >= 1 && kept_for("alpha") >= 1);
    lab.commit_all(&beta, "an edit");
    lab.ok(r, &["wire", "drop", "beta"]);
    assert_eq!(kept_for("beta"), 0, "beta's own compiles went with it");
    assert!(kept_for("alpha") >= 1, "alpha's stay while alpha is there");
    let trim = lab.ok(r, &["cache", "--trim"]);
    assert!(trim.contains("can still be used"), "{trim}");
    // A program an older xt kept goes at the next trim.
    let old = lab.root.join("repo.xt").join("cache").join("rust").join("o").join("0123456789abcdef0123456789abcdef");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("app-1.exe"), b"MZ").unwrap();
    fs::write(
        old.join("meta.json"),
        r#"{"outputs":[{"name":"app-1.exe","hash":"x"}],"stdout":"","stderr":"","compile_ms":5,"crate_name":"app"}"#,
    )
    .unwrap();
    let trim = lab.ok(r, &["cache", "--trim"]);
    assert!(trim.contains("removed 1 kept compile(s)") && !old.exists(), "{trim}");

    // Older versions of one output: the newest two stay, and so does one used
    // in the last hour; an older one idle for longer goes.
    let o = lab.root.join("repo.xt").join("cache").join("rust").join("o");
    let now = std::time::SystemTime::now();
    let minutes = |m: u64| now - std::time::Duration::from_secs(m * 60);
    let versions: Vec<PathBuf> = [0u64, 5, 10, 180]
        .iter()
        .enumerate()
        .map(|(i, &age)| {
            let entry = o.join(format!("fedcba98765432100123456789abcde{i}"));
            fs::create_dir_all(&entry).unwrap();
            fs::write(entry.join("libdemo-0011223344556677.rlib"), b"!<arch>").unwrap();
            let meta = entry.join("meta.json");
            fs::write(
                &meta,
                r#"{"outputs":[{"name":"libdemo-0011223344556677.rlib","hash":"x"},{"name":"demo-0011223344556677.d","hash":""}],"stdout":"","stderr":"","compile_ms":5,"crate_name":"demo"}"#,
            )
            .unwrap();
            fs::OpenOptions::new().write(true).open(&meta).unwrap().set_modified(minutes(age)).unwrap();
            entry
        })
        .collect();
    let trim = lab.ok(r, &["cache", "--trim"]);
    assert!(trim.contains("1 older kept compile(s) that newer ones replaced"), "{trim}");
    assert!(versions[..3].iter().all(|v| v.exists()) && !versions[3].exists(), "{trim}");

    lab.ok(r, &["cache", "--clear"]);
    assert!(lab.ok(r, &["cache"]).contains("0 compile(s) kept"));
    let off = lab.ok(r, &["init", "--rust-cache", "off"]);
    assert!(off.contains("removed"), "{off}");
}

#[test]
fn trim_all_removes_a_day_old_profile_but_keeps_recent_output() {
    let lab = Lab::new("profile-age");
    lab.ok(&lab.repo, &["init", "--build-slots", "1"]);
    let target = lab.root.join("repo.xt/slots/0/target");
    for name in ["release", "debug"] {
        let profile = target.join(name);
        fs::create_dir_all(profile.join("deps")).unwrap();
        fs::write(profile.join(".cargo-lock"), "").unwrap();
        fs::write(profile.join("deps/sample.rlib"), "cache").unwrap();
        if name == "release" {
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(36 * 3600);
            for p in ["deps/sample.rlib", ".cargo-lock", "deps", ""] {
                let mut opts = fs::OpenOptions::new();
                opts.write(true);
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt;
                    opts.access_mode(0x100).custom_flags(0x02000000);
                }
                #[cfg(not(windows))]
                if profile.join(p).is_dir() {
                    opts.write(false).read(true);
                }
                opts.open(profile.join(p)).unwrap().set_modified(old).unwrap();
            }
        }
    }
    lab.ok(&lab.repo, &["build", "--trim-all"]);
    assert!(!target.join("release").exists());
    assert!(target.join("debug/deps/sample.rlib").is_file());
}

#[test]
fn gc_reclaims_only_idle_managed_surplus_slots() {
    let lab = Lab::new("surplus");
    let r = &lab.repo;
    lab.ok(r, &["init", "--warm-builds", "on", "--build-slots", "2"]);
    lab.ok(r, &["build", "--warm-up", "--", "git", "--version"]);
    let slots = lab.root.join("repo.xt/slots");
    assert!(slots.join("1/.git").is_file());
    fs::create_dir_all(slots.join("2")).unwrap();
    fs::write(slots.join("2/keep"), "unknown").unwrap();
    lab.ok(r, &["init", "--build-slots", "1"]);
    let lock = fs::OpenOptions::new().write(true).open(r.join(".git/crosstalk/slots/1.lock")).unwrap();
    lock.lock().unwrap();
    lab.ok(r, &["gc"]);
    assert!(slots.join("1/.git").is_file());
    drop(lock);
    let report = lab.ok(r, &["gc"]);
    assert!(!slots.join("1").exists(), "{report}");
    assert!(slots.join("0/.git").is_file());
    assert!(slots.join("2/keep").is_file());
    assert!(!r.join(".git/crosstalk/slots/held/1.json").exists());
}

#[test]
fn cargo_through_xt_build_runs_in_a_warm_folder_per_slot() {
    let lab = Lab::new("warm");
    let r = &lab.repo;
    fs::write(r.join("Cargo.toml"), "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::create_dir_all(r.join("src")).unwrap();
    // A program that writes beside its sources, as tests and generators do.
    fs::write(
        r.join("src").join("main.rs"),
        "fn main() { std::fs::write(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/made.txt\"), \"made\").unwrap(); }\n",
    )
    .unwrap();
    fs::write(r.join(".gitignore"), "target/\n").unwrap();
    lab.commit_all(r, "a crate");
    assert!(lab.ok(r, &["init", "--warm-builds", "on"]).contains("warm builds  on"));
    let (alpha, beta) = (lab.wire("alpha"), lab.wire("beta"));
    let slot = lab.root.join("repo.xt").join("slots").join("0");

    // Built in slot 0's folder, not in the wire.
    let out = lab.xt(&alpha, &["build", "--", "cargo", "build", "--offline"]);
    assert!(out.status.success() && text(&out).contains("warm folder"), "{}", text(&out));
    assert!(slot.join("target").is_dir() && !alpha.join("target").exists());

    // A successful check in another wire does not produce alpha's executable.
    let stale = if cfg!(windows) { "target/debug/tool.exe" } else { "target/debug/tool" };
    let rejected = lab.xt(&beta, &["build", "--take", stale, "--", "cargo", "check", "--offline"]);
    assert_eq!(rejected.status.code(), Some(1), "{}", text(&rejected));
    assert!(text(&rejected).contains("was not built by this command") && !beta.join(stale).exists());
    // Another wire with the same files: Cargo finds it all built already.
    let out = lab.xt(&beta, &["build", "--", "cargo", "build", "--offline"]);
    assert!(out.status.success() && !text(&out).contains("Compiling tool"), "{}", text(&out));
    assert!(text(&out).contains("compatible Cargo output"), "{}", text(&out));
    // Its own edit is built there too.
    append(&beta.join("src").join("main.rs"), "fn unused() {}\n").unwrap();
    let out = lab.xt(&beta, &["build", "--", "cargo", "build", "--offline"]);
    assert!(out.status.success() && text(&out).contains("Compiling tool"), "{}", text(&out));
    assert!(fs::read_to_string(slot.join("src").join("main.rs")).unwrap().contains("fn unused"), "the folder has beta's files");

    // A new file the command makes stays in the build folder, named, until
    // `--take` asks for it.
    let out = lab.xt(&beta, &["build", "--", "cargo", "run", "--offline"]);
    assert!(out.status.success() && text(&out).contains("left in the build folder") && text(&out).contains("made.txt"), "{}", text(&out));
    assert!(!beta.join("made.txt").exists() && slot.join("made.txt").exists());
    let out = lab.xt(&beta, &["build", "--take", "made.txt", "--", "cargo", "run", "--offline"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(fs::read_to_string(beta.join("made.txt")).unwrap(), "made");
    assert!(!alpha.join("made.txt").exists());

    // The last line says how the build ended, and `--take` brings what it
    // made into the wire while the slot is still held.
    let last = |out: &Output| String::from_utf8_lossy(&out.stderr).trim_end().lines().last().unwrap_or_default().to_string();
    let exe = if cfg!(windows) { "target/debug/tool.exe" } else { "target/debug/tool" };
    let into = format!("{exe}=bin/");
    let out = lab.xt(&beta, &["build", "--take", exe, "--take", &into, "--", "cargo", "build", "--offline"]);
    assert!(out.status.success() && text(&out).contains("crosstalk: took "), "{}", text(&out));
    assert!(last(&out).starts_with("crosstalk: xt build: passed (exit 0) after "), "{}", text(&out));
    let name = Path::new(exe).file_name().unwrap();
    assert!(beta.join(exe).is_file() && beta.join("bin").join(name).is_file(), "{}", text(&out));
    let multi = lab.xt(
        &beta,
        &[
            "build",
            "--take",
            &format!("{exe}=never-installed"),
            "--take",
            "missing",
            "--",
            "cargo",
            "build",
            "--offline",
        ],
    );
    assert!(!multi.status.success() && !beta.join("never-installed").exists(), "{}", text(&multi));
    let preflight =
        lab.xt(&beta, &["build", "--take", "a=output", "--take", "b=output", "--", "cargo", "run", "--offline"]);
    assert!(
        !preflight.status.success() && text(&preflight).contains("overlap") && !text(&preflight).contains("acquired "),
        "{}",
        text(&preflight)
    );
    let replaced = lab.xt(&beta, &["build", "--replace", "--take", exe, "--", "cargo", "build", "--offline"]);
    assert!(replaced.status.success() && text(&replaced).contains("Cargo"), "{}", text(&replaced));
    // A failed build takes nothing, and its last line says that it failed.
    let out = lab.xt(&beta, &["build", "--take", exe, "--", "cargo", "build", "--offline", "--bin", "absent"]);
    assert!(!out.status.success() && text(&out).contains("nothing taken"), "{}", text(&out));
    assert!(last(&out).contains("xt build: FAILED (exit 101)"), "{}", text(&out));
    // Asking for what the build did not make fails by itself.
    let out = lab.xt(&beta, &["build", "--take", "target/debug/absent", "--", "cargo", "build", "--offline"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("was not built") && last(&out).contains("a --take FAILED"), "{}", text(&out));
    fs::remove_dir_all(beta.join("bin")).unwrap();

    // A warm-up compiles once in every slot's folder, keeping the state.
    let warmed = lab.ok(r, &["build", "--warm-up", "--", "cargo", "build", "--offline"]);
    assert!(warmed.contains("slot 0: exit 0"), "{warmed}");
    for entry in fs::read_dir(slot.parent().unwrap()).unwrap().flatten() {
        assert!(entry.path().join("target").join("debug").join("incremental").is_dir(), "{}", entry.path().display());
    }

    // Trimming takes what rustc never reads again: a session older than the
    // newest in a crate folder, and a folder of a shape nothing compiles now.
    // The state the next build starts from stays.
    let incremental = slot.join("target").join("debug").join("incremental");
    let live = fs::read_dir(&incremental).unwrap().flatten().map(|e| e.path()).find(|p| p.is_dir()).unwrap();
    let newest: Vec<PathBuf> = fs::read_dir(&live).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    assert_eq!(newest.len(), 1, "each build trims its own slot: {newest:?}");
    // `1000000000` in base 36 is a moment in 1973.
    let older = live.join("s-1000000000-abc-0old");
    let dormant = incremental.join("tool-0dormant").join("s-1000000000-abc-0old");
    for dir in [&older, &dormant] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("dep-graph.bin"), vec![0u8; 4096]).unwrap();
    }
    let trimmed = lab.ok(r, &["build", "--trim"]);
    assert!(trimmed.contains("older incremental session(s)") && trimmed.contains("crate folder(s)"), "{trimmed}");
    assert!(!older.exists() && !dormant.parent().unwrap().exists() && newest[0].exists());
    let all = lab.ok(r, &["build", "--trim-all"]);
    assert!(all.contains("crate folder(s)") && !incremental.exists(), "{all}");
    let out = lab.xt(&beta, &["build", "--", "cargo", "build", "--offline"]);
    assert!(out.status.success(), "a slot builds again without its state: {}", text(&out));

    // `--here` builds in the wire itself; turning the setting off removes the folders.
    lab.ok(&alpha, &["build", "--here", "--", "cargo", "build", "--offline"]);
    assert!(alpha.join("target").is_dir());
    assert!(lab.ok(r, &["init", "--warm-builds", "off"]).contains("warm build folder(s)"));
    assert!(!slot.exists());
}

#[test]
fn a_warm_folder_rewrites_only_what_differs_and_still_matches_the_wire() {
    let lab = Lab::new("warm-quick");
    let r = &lab.repo;
    fs::write(r.join("Cargo.toml"), "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::create_dir_all(r.join("src")).unwrap();
    fs::create_dir_all(r.join("data")).unwrap();
    // A program that makes a new file, an ignored one, and changes a tracked
    // one, as generators and snapshot tests do.
    fs::write(
        r.join("src").join("main.rs"),
        "fn main() {\n    let d = env!(\"CARGO_MANIFEST_DIR\");\n    std::fs::write(format!(\"{d}/made.txt\"), \"made\").unwrap();\n    std::fs::create_dir_all(format!(\"{d}/gen/deep\")).unwrap();\n    std::fs::write(format!(\"{d}/gen/deep/out.txt\"), \"generated\").unwrap();\n    std::fs::write(format!(\"{d}/data/stamp.txt\"), \"run\").unwrap();\n    let _ = std::fs::remove_file(format!(\"{d}/data/gone.txt\"));\n}\n",
    )
    .unwrap();
    fs::write(r.join("data").join("stamp.txt"), "fresh").unwrap();
    fs::write(r.join("data").join("gone.txt"), "kept").unwrap();
    fs::write(r.join("data").join("old.txt"), "old").unwrap();
    fs::write(r.join(".gitignore"), "target/\ngen/\n").unwrap();
    lab.commit_all(r, "a crate");
    lab.ok(r, &["init", "--warm-builds", "on"]);
    let slot = lab.root.join("repo.xt").join("slots").join("0");
    let traced = |w: &Path, args: &[&str]| -> String {
        let out = xt_with(w, args, &[("XT_TRACE", "1")]);
        assert!(out.status.success(), "{}", text(&out));
        text(&out)
    };
    let slot_status = || lab.git(&slot, &["status", "--porcelain", "--untracked-files=all"]);

    // The first build makes the folder; the command changes two files there.
    let alpha = lab.wire("alpha");
    let said = traced(&alpha, &["build", "--take", "made.txt", "--", "cargo", "run", "--offline"]);
    assert!(said.contains("every file"), "{said}");
    assert_eq!(fs::read_to_string(alpha.join("made.txt")).unwrap(), "made");
    assert_eq!(fs::read_to_string(alpha.join("data").join("stamp.txt")).unwrap(), "run");
    // What it generated where Git ignores it stays in the folder, for this
    // wire's next build, and is not copied into the wire.
    let generated = slot.join("gen").join("deep").join("out.txt");
    assert!(generated.exists() && !alpha.join("gen").exists(), "{said}");
    traced(&alpha, &["build", "--", "cargo", "--version"]);
    assert!(generated.exists(), "kept for the same wire");

    // Another wire with a commit of its own, a deleted file, a new one and a
    // renamed one: only those paths, and what the command changed, are
    // rewritten, and the folder then holds exactly that wire's files.
    let beta = lab.wire("beta");
    fs::write(beta.join("data").join("committed.txt"), "committed").unwrap();
    lab.commit_all(&beta, "a file");
    fs::remove_file(beta.join("data").join("old.txt")).unwrap();
    fs::write(beta.join("data").join("new.txt"), "new").unwrap();
    fs::rename(beta.join("Cargo.toml"), beta.join("Cargo.toml.bak")).unwrap();
    fs::copy(beta.join("Cargo.toml.bak"), beta.join("Cargo.toml")).unwrap();
    let said = traced(&beta, &["build", "--", "cargo", "--version"]);
    assert!(said.contains("changed paths only") && !said.contains("every file"), "{said}");
    assert_eq!(slot_status(), "", "the folder matches its commit");
    assert!(!slot.join("gen").exists(), "another wire's generated files are gone before its build: {said}");
    assert!(!slot.join("made.txt").exists() && !slot.join("data").join("old.txt").exists());
    assert_eq!(fs::read_to_string(slot.join("data").join("stamp.txt")).unwrap(), "fresh");
    assert!(alpha.join("data").join("gone.txt").exists(), "a deletion is not copied back");
    for (rel, body) in [("data/new.txt", "new"), ("data/committed.txt", "committed"), ("Cargo.toml.bak", "[package]"), ("data/gone.txt", "kept")] {
        assert!(fs::read_to_string(slot.join(rel)).unwrap().starts_with(body), "{rel}");
    }

    // Back to the first wire, whose uncommitted files include what its own
    // command made: the folder follows it again.
    let said = traced(&alpha, &["build", "--", "cargo", "--version"]);
    assert!(said.contains("changed paths only"), "{said}");
    assert_eq!(slot_status(), "");
    assert_eq!(fs::read_to_string(slot.join("made.txt")).unwrap(), "made");
    assert!(slot.join("data").join("old.txt").exists() && !slot.join("data").join("new.txt").exists());

    // A record that does not match the folder is not trusted.
    let record = lab.repo.join(".git").join("crosstalk").join("slots").join("held").join("0.json");
    let mut held: serde_json::Value = serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
    held["head"] = serde_json::json!("0000000000000000000000000000000000000000");
    fs::write(&record, held.to_string()).unwrap();
    let said = traced(&beta, &["build", "--", "cargo", "--version"]);
    assert!(said.contains("every file"), "{said}");
    assert_eq!(slot_status(), "");

    // New attributes change how files are written: the whole folder then.
    fs::write(beta.join(".gitattributes"), "*.txt text eol=lf\n").unwrap();
    let said = traced(&beta, &["build", "--", "cargo", "--version"]);
    assert!(said.contains("the attributes changed") && said.contains("every file"), "{said}");
    assert_eq!(slot_status(), "");
}

/// Whether a folder named `name` is anywhere under `root`.
fn walkdir_has(root: &Path, name: &str) -> bool {
    let Ok(list) = fs::read_dir(root) else { return false };
    list.flatten().any(|e| {
        let p = e.path();
        p.is_dir() && (e.file_name() == name || walkdir_has(&p, name))
    })
}

#[test]
fn a_landing_names_what_no_limited_check_covered_runs_wire_checks_and_keeps_evidence() {
    let lab = Lab::new("evidence");
    lab.ok(&lab.repo, &["init", "--check", "git --version", "--check-when", "src/**", "git status --short"]);
    let wire = lab.wire("ev");
    append(&wire.join("docs").join("d0.md"), "more\n").unwrap();
    lab.commit_all(&wire, "docs");

    // A check for every plug of this wire, one for this plug, and a log kept as evidence.
    let checks = lab.ok(&wire, &["wire", "checks", "--add", "git rev-parse HEAD"]);
    assert!(checks.contains("git rev-parse HEAD"), "{checks}");
    let log = lab.root.join("soak.log");
    fs::write(&log, "ran for an hour, no stalls\n").unwrap();
    let out = lab.ok(&wire, &["plug", "--keep-wire", "--check", "git log -1 --format=%H", "--evidence", log.to_str().unwrap()]);
    assert!(out.contains("`git rev-parse HEAD` (") && out.contains("this wire's own check"), "{out}");
    assert!(out.contains("`git log -1 --format=%H` ("), "{out}");
    assert!(out.contains("No check limited to paths covers `docs/d0.md`"), "{out}");
    assert!(out.contains("Kept with the landing as evidence") && out.contains("soak.log"), "{out}");

    // Status and the evidence list point to it; more can be added afterwards.
    let status = lab.ok(&lab.repo, &["status", "--all"]);
    assert!(status.contains("soak.log"), "{status}");
    fs::write(lab.root.join("timings.csv"), "before,after\n10,8\n").unwrap();
    lab.ok(&lab.repo, &["evidence", "add", lab.root.join("timings.csv").to_str().unwrap(), "--landing", "ev"]);
    let listed = lab.ok(&lab.repo, &["evidence", "list"]);
    assert!(listed.contains("soak.log") && listed.contains("timings.csv") && listed.contains("Wire ev"), "{listed}");
    assert!(!lab.xt(&lab.repo, &["evidence", "add", "no-such-file.txt"]).status.success());

    // Removed again, the wire's plug runs the repository's checks only.
    let checks = lab.ok(&wire, &["wire", "checks", "--remove", "all"]);
    assert!(checks.contains("repository's checks only"), "{checks}");
}

#[test]
fn a_dry_run_of_a_plug_names_its_checks_what_they_miss_and_what_others_ran() {
    let lab = Lab::new("plug-preview");
    lab.ok(&lab.repo, &["init", "--check", "git --version", "--check-when", "src/**", "git status --short"]);
    // An earlier plug that changed the guide ran a check of its own.
    let first = lab.wire("first");
    append(&first.join("docs").join("guide").join("g0.md"), "more\n").unwrap();
    lab.commit_all(&first, "guide");
    lab.ok(&first, &["plug", "--check", "git log -1 --format=%H"]);

    let wire = lab.wire("second");
    append(&wire.join("docs").join("guide").join("g1.md"), "more\n").unwrap();
    lab.commit_all(&wire, "guide again");
    let trunk = lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]);
    let out = lab.ok(&wire, &["plug", "--dry-run"]);
    assert!(out.contains("nothing was merged, run or changed"), "{out}");
    assert!(out.contains("Brings 1 commit(s) that change 1 file(s); it merges cleanly"), "{out}");
    assert!(out.contains("Would run: `git --version`."), "{out}");
    assert!(out.contains("Would not run") && out.contains("`git status --short` (when src/** changes)"), "{out}");
    assert!(out.contains("covers 1 of the changed file(s): `docs/guide/g1.md`"), "{out}");
    assert!(out.contains("`git log -1 --format=%H` (wire first, ") && out.contains("docs/guide)"), "{out}");
    // Given to this plug, that check would run and is no longer offered.
    let out = lab.ok(&wire, &["plug", "--dry-run", "--check", "git log -1 --format=%H"]);
    assert!(out.contains("Would run: `git --version`; `git log -1 --format=%H`.") && !out.contains("Earlier plugs"), "{out}");
    let json: serde_json::Value = serde_json::from_str(&lab.ok(&wire, &["--json", "plug", "--dry-run"])).unwrap();
    assert_eq!(json["uncovered"][0], "docs/guide/g1.md", "{json}");
    assert_eq!(json["suggested"][0]["command"], "git log -1 --format=%H", "{json}");
    // Looking changed nothing.
    assert_eq!(lab.git(&lab.repo, &["rev-parse", "refs/crosstalk/trunk"]), trunk);
    assert!(wire.is_dir() && lab.ok(&lab.repo, &["build", "--queue"]).contains("nobody waiting"));

    // Uncommitted changes and a conflict are said as the plug would say them.
    fs::write(wire.join("README.md"), "second's readme\n").unwrap();
    let out = lab.xt(&wire, &["plug", "--dry-run"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("NOT READY: 1 uncommitted change(s)"), "{}", text(&out));
    // It still says what a plug would run, with the uncommitted change in.
    assert!(text(&out).contains("change 2 file(s)") && text(&out).contains("Would run: `git --version`."), "{}", text(&out));
    // Before anything is committed at all, too.
    let fresh = lab.wire("fresh");
    append(&fresh.join("src").join("lib.txt"), "uncommitted\n").unwrap();
    let out = lab.xt(&fresh, &["plug", "--dry-run"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!text(&out).contains("Nothing to plug") && text(&out).contains("`git status --short`"), "{}", text(&out));
    lab.git(&fresh, &["checkout", "--", "src/lib.txt"]);
    lab.commit_all(&wire, "readme");
    let third = lab.wire("third");
    fs::write(third.join("README.md"), "third's readme\n").unwrap();
    lab.commit_all(&third, "readme");
    lab.ok(&third, &["plug"]);
    let out = lab.xt(&wire, &["plug", "--dry-run"]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("CONFLICT with trunk in: README.md"), "{}", text(&out));
    // The MCP tool says the same.
    let said = mcp_calls(&lab.repo, &[("plug", serde_json::json!({ "wire": "second", "dry_run": true }))]);
    assert!(said[0].1 && said[0].0.contains("CONFLICT with trunk in: README.md"), "{}", said[0].0);
}

#[test]
fn a_wire_marked_ready_says_so_until_it_changes_or_lands() {
    use serde_json::json;
    let lab = Lab::new("ready");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    append(&wire.join("README.md"), "more\n").unwrap();
    lab.commit_all(&wire, "readme");
    let said = lab.ok(&wire, &["wire", "ready", "waiting for the owner's review"]);
    assert!(said.contains("marked ready at ") && said.contains("xt wire new <name> --from alpha"), "{said}");
    let status = lab.ok(&lab.repo, &["status", "--all"]);
    assert!(status_line(&lab, "alpha").ends_with("READY"), "{status}");
    assert!(status.contains("waiting for the owner's review. New work goes in a new wire"), "{status}");
    // A session that starts in it is told to put new work elsewhere.
    let told = hook(&lab, "session-start", json!({ "cwd": wire.to_str().unwrap() }));
    assert!(told.contains("marked ready (waiting for the owner's review)") && told.contains("--from alpha"), "{told}");

    // Work added afterwards shows, and the mark can be taken off.
    append(&wire.join("README.md"), "and more\n").unwrap();
    let status = lab.ok(&lab.repo, &["status", "--all"]);
    assert!(status_line(&lab, "alpha").ends_with("READY, CHANGED SINCE") && status.contains("xt wire ready --clear"), "{status}");
    lab.commit_all(&wire, "more");
    assert!(status_line(&lab, "alpha").ends_with("READY, CHANGED SINCE"));
    let cleared = lab.ok(&lab.repo, &["wire", "ready", "--clear", "--wire", "alpha"]);
    assert!(cleared.contains("no longer marked ready") && !status_line(&lab, "alpha").contains("READY"), "{cleared}");

    // Through the MCP server, and gone once the wire has landed.
    let said = mcp_calls(&lab.repo, &[("wire_ready", json!({ "wire": "alpha", "note": "soak test passed" }))]);
    assert!(!said[0].1 && said[0].0.contains("marked ready at ") && said[0].0.contains("soak test passed"), "{}", said[0].0);
    assert!(status_line(&lab, "alpha").ends_with("READY"));
    lab.ok(&wire, &["plug", "--keep-wire"]);
    assert!(!status_line(&lab, "alpha").contains("READY"), "{}", status_line(&lab, "alpha"));
}

#[test]
fn a_flaky_check_is_told_from_a_failing_one_and_still_does_not_land() {
    let lab = Lab::new("flaky");
    let flag = lab.root.join("flag");
    let flaky = if cfg!(windows) {
        format!("if exist {0} (exit 0) else (type nul > {0} & exit 1)", flag.display())
    } else {
        format!("if [ -f {0} ]; then exit 0; else touch {0}; exit 1; fi", flag.display())
    };
    lab.ok(&lab.repo, &["init", "--check", &flaky]);
    let wire = lab.wire("racy");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "two");
    let out = lab.xt(&wire, &["plug", "--keep-wire", "--retries", "2"]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out));
    let said = text(&out);
    assert!(said.contains("Flaky: it failed 1 of 3 runs"), "{said}");

    // Without retries a second failure says how often the check failed
    // before, leaving out this plug, and that only this wire failed it.
    let _ = fs::remove_file(&flag);
    let again = text(&lab.xt(&wire, &["plug", "--keep-wire"]));
    assert!(again.contains("it also failed in this wire's last plug that ran it"), "{again}");
    assert!(!again.contains("likely on trunk"), "{again}");
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("failed in 2 of the last 2 plugs"));
}

#[test]
fn interactive_views_need_a_terminal_and_only_open_for_what_lists_or_shows() {
    let lab = Lab::new("views");
    lab.ok(&lab.repo, &["init"]);
    // The tests' output is a pipe: the views say so rather than draw.
    for args in [&["-i"][..], &["task", "list", "--interactive"], &["feedback", "show", "f1", "-i"], &["build", "--queue", "-i"]] {
        let out = lab.xt(&lab.repo, args);
        assert!(!out.status.success(), "{args:?}: {}", text(&out));
        assert!(text(&out).contains("shows views in a terminal, and this is not one"), "{args:?}: {}", text(&out));
    }
    // A command that changes something is never quietly skipped for views.
    let out = lab.xt(&lab.repo, &["task", "add", "Write the guide for views", "-i"]);
    assert!(!out.status.success() && text(&out).contains("this command does something"), "{}", text(&out));
    assert!(lab.ok(&lab.repo, &["task", "list"]).contains("No tasks yet"), "nothing was added");
    // Without a command or `-i`, xt says how it is used, as before.
    let bare = lab.xt(&lab.repo, &[]);
    assert!(!bare.status.success() && text(&bare).contains("Usage:"), "{}", text(&bare));
}

#[test]
fn a_build_that_says_nothing_has_a_lease_and_a_killed_one_frees_its_slot() {
    let lab = Lab::new("lease");
    let set = lab.ok(&lab.repo, &["init", "--build-slots", "1", "--build-lease", "2s"]);
    assert!(set.contains("Build lease: a build without `--max-hold` is stopped after"), "{set}");
    let slow: &[&str] = if cfg!(windows) { &["ping", "-n", "30", "127.0.0.1"] } else { &["sleep", "30"] };
    let last = |out: &Output| String::from_utf8_lossy(&out.stderr).trim_end().lines().last().unwrap_or_default().to_string();

    // A command with no history gets the repository's lease, and is stopped
    // at it with a word on how to give it longer.
    let started = std::time::Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_xt")).current_dir(&lab.repo).arg("build").arg("--").args(slow).output().unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", text(&out));
    assert!(last(&out).contains("xt build: STOPPED at its lease (exit 124)"), "{}", text(&out));
    assert!(last(&out).contains("`--max-hold <time>`"), "{}", text(&out));
    assert!(started.elapsed().as_secs() < 20, "the command was not stopped at its lease");
    assert!(lab.ok(&lab.repo, &["build", "--queue"]).contains("all 1 free"));

    // `--max-hold none` opts out.
    let pause: &[&str] = if cfg!(windows) { &["ping", "-n", "4", "127.0.0.1"] } else { &["sleep", "3"] };
    let out = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&lab.repo)
        .args(["build", "--max-hold", "none", "--"])
        .args(pause)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));

    // A build whose `xt build` is killed (its agent stopped, its terminal
    // closed) frees the slot at once, and its command does not run on.
    let mut held = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&lab.repo)
        .args(["build", "--max-hold", "none", "--"])
        .args(slow)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let busy = (0..50).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(200));
        lab.ok(&lab.repo, &["build", "--queue"]).contains("1 of 1 in use")
    });
    assert!(busy, "the build never took its slot");
    held.kill().unwrap();
    let _ = held.wait();
    let free = (0..25).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(200));
        lab.ok(&lab.repo, &["build", "--queue"]).contains("all 1 free")
    });
    assert!(free, "{}", lab.ok(&lab.repo, &["build", "--queue"]));
    let quick = lab.xt(&lab.repo, &["build", "--", "git", "--version"]);
    assert!(quick.status.success(), "{}", text(&quick));
}

#[cfg(windows)]
#[test]
fn removing_a_wire_unlinks_a_junction_and_never_follows_it() {
    let lab = Lab::new("junction");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    let precious = lab.root.join("precious");
    fs::create_dir_all(precious.join("node_modules")).unwrap();
    fs::write(precious.join("node_modules").join("lib.js"), "keep me\n").unwrap();
    let link = wire.join("shared");
    let made = Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&precious).output().unwrap();
    assert!(made.status.success(), "{}", text(&made));
    fs::write(lab.repo.join(".git").join("info").join("exclude"), "shared\n").unwrap();

    let plan = lab.ok(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert!(plan.contains("shared") && plan.contains("unlinked, not followed"), "{plan}");
    lab.ok(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!wire.exists());
    assert_eq!(fs::read_to_string(precious.join("node_modules").join("lib.js")).unwrap(), "keep me\n");
}

#[test]
fn a_keep_list_that_would_move_too_much_is_refused_until_allowed() {
    let lab = Lab::new("keep-limit");
    fs::write(lab.repo.join(".gitignore"), "shots/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore shots");
    lab.ok(&lab.repo, &["init", "--keep", "shots", "--keep-limit-gb", "0"]);
    let wire = lab.wire("alpha");
    fs::create_dir_all(wire.join("shots")).unwrap();
    fs::write(wire.join("shots").join("a.png"), "picture").unwrap();

    let plan = lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert_eq!(plan.status.code(), Some(4), "{}", text(&plan));
    assert!(text(&plan).contains("BLOCKED") && text(&plan).contains("--allow-large-keep"), "{}", text(&plan));
    assert!(!lab.xt(&lab.repo, &["wire", "drop", "alpha"]).status.success());
    assert!(wire.join("shots").join("a.png").is_file(), "a refused removal moves nothing");
    lab.ok(&lab.repo, &["wire", "drop", "alpha", "--allow-large-keep"]);
    assert!(!wire.exists());
}

#[test]
fn scratch_folders_are_counted_with_their_wire_and_decided_on_removal() {
    let lab = Lab::new("scratch");
    lab.ok(&lab.repo, &["init"]);
    let (alpha, beta) = (lab.wire("alpha"), lab.wire("beta"));
    let (runs_a, runs_b) = (lab.root.join("runs-a"), lab.root.join("runs-b"));
    for dir in [&runs_a, &runs_b] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("video.bin"), vec![7u8; 4096]).unwrap();
    }
    lab.ok(&alpha, &["scratch", "add", runs_a.to_str().unwrap()]);
    lab.ok(&beta, &["scratch", "add", runs_b.to_str().unwrap()]);
    // Never the repository itself, nor a folder holding it.
    assert!(!lab.xt(&alpha, &["scratch", "add", lab.root.to_str().unwrap()]).status.success());
    assert!(lab.ok(&lab.repo, &["status", "--all"]).contains("scratch"), "status counts it");
    assert!(lab.ok(&lab.repo, &["scratch", "list"]).contains("runs-a"));

    // Removal waits for a decision.
    let plan = lab.xt(&lab.repo, &["wire", "drop", "alpha", "--dry-run"]);
    assert_eq!(plan.status.code(), Some(4), "{}", text(&plan));
    assert!(text(&plan).contains("runs-a") && text(&plan).contains("--scratch"), "{}", text(&plan));
    assert!(!lab.xt(&lab.repo, &["wire", "drop", "alpha"]).status.success());
    lab.ok(&lab.repo, &["wire", "drop", "alpha", "--scratch", "keep"]);
    assert!(runs_a.join("video.bin").is_file(), "kept");
    lab.ok(&lab.repo, &["wire", "drop", "beta", "--scratch", "delete"]);
    assert!(!runs_b.exists(), "deleted");
}

#[test]
fn lanes_land_with_their_integration_wire_and_go_as_a_group() {
    let lab = Lab::new("group");
    lab.ok(&lab.repo, &["init"]);
    let int = lab.wire("int");
    lab.ok(&lab.repo, &["wire", "new", "lane-a", "--from", "int"]);
    lab.ok(&lab.repo, &["wire", "new", "lane-b", "--from", "int"]);
    let worktrees = lab.repo.join(".claude").join("worktrees");
    let (a, b) = (worktrees.join("lane-a"), worktrees.join("lane-b"));
    lab.ok(&a, &["task", "add", "Lane a's half"]);
    lab.ok(&a, &["task", "claim", "t1"]);
    lab.ok(&a, &["task", "update", "t1", "--progress", "100"]);
    lab.ok(&b, &["task", "add", "Lane b's half"]);
    lab.ok(&b, &["task", "claim", "t2"]);
    lab.ok(&b, &["task", "update", "t2", "--progress", "60"]);
    append(&a.join("src").join("lib.txt"), "a\n").unwrap();
    lab.commit_all(&a, "lane a");
    append(&b.join("src").join("other.txt"), "b\n").unwrap();
    lab.commit_all(&b, "lane b");

    // Status shows the lanes under the wire they came from.
    let status = lab.ok(&lab.repo, &["status", "--all"]);
    assert!(status.contains("
    lane-a ") && status.contains("Lane groups: int"), "{status}");
    assert!(status_line(&lab, "lane-b").contains("(from int)"), "{status}");

    lab.ok(&int, &["sync", "--from", "lane-a"]);
    lab.ok(&int, &["sync", "--from", "lane-b"]);
    lab.ok(&int, &["plug", "--keep-wire"]);
    let one = lab.ok(&lab.repo, &["task", "show", "t1"]);
    assert!(one.contains("status done") && one.contains("with wire int"), "{one}");
    let two = lab.ok(&lab.repo, &["task", "show", "t2"]);
    assert!(two.contains("status landed"), "{two}");

    let out = lab.ok(&lab.repo, &["wire", "drop", "int", "--group"]);
    assert!(out.contains("lane-a") && out.contains("lane-b"), "{out}");
    assert!(!int.exists() && !a.exists() && !b.exists());
}

#[test]
fn seeded_files_come_into_every_new_wire() {
    let lab = Lab::new("seed");
    fs::write(lab.repo.join(".gitignore"), "assets/\nlocal.cfg\n").unwrap();
    // A folder that holds only a folder ignored further down: Git names both.
    fs::create_dir_all(lab.repo.join("art")).unwrap();
    fs::write(lab.repo.join("art").join(".gitignore"), "/raw/3d\n").unwrap();
    lab.commit_all(&lab.repo, "ignore assets");
    let raw3d = lab.repo.join("art").join("raw").join("3d");
    fs::create_dir_all(&raw3d).unwrap();
    fs::write(raw3d.join("rock.fbx"), "rock").unwrap();
    fs::create_dir_all(lab.repo.join("assets").join("sounds")).unwrap();
    fs::write(lab.repo.join("assets").join("sounds").join("shot.wav"), "licensed").unwrap();
    fs::write(lab.repo.join("local.cfg"), "port=1\n").unwrap();
    lab.ok(&lab.repo, &["init", "--seed", "assets/**", "--seed", "local.cfg", "--seed", "art/raw"]);
    let out = lab.ok(&lab.repo, &["wire", "new", "alpha"]);
    assert!(out.contains("seeded: 3 file(s)"), "each file once: {out}");
    let wire = lab.repo.join(".claude").join("worktrees").join("alpha");
    assert_eq!(fs::read_to_string(wire.join("assets").join("sounds").join("shot.wav")).unwrap(), "licensed");
    assert_eq!(fs::read_to_string(wire.join("local.cfg")).unwrap(), "port=1\n");
    assert_eq!(fs::read_to_string(wire.join("art").join("raw").join("3d").join("rock.fbx")).unwrap(), "rock");
    assert_eq!(lab.git(&wire, &["status", "--porcelain"]), "", "seeded files stay ignored");
    assert!(!lab.root.join("repo.xt").join("seed").exists(), "no copy where the main folder can be used");
    lab.ok(&lab.repo, &["init", "--seed", "none"]);
    assert!(!lab.ok(&lab.repo, &["wire", "new", "beta"]).contains("seeded"));

    // Large ignored folders that no wire gets are named by the doctor, as
    // likely inputs; caches are not.
    fs::write(lab.repo.join(".gitignore"), "assets/\nlocal.cfg\nrenders/\n.cache/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore renders");
    for dir in ["renders", ".cache", "art/raw/3d"] {
        fs::create_dir_all(lab.repo.join(dir)).unwrap();
        for i in 0..1000 {
            fs::write(lab.repo.join(dir).join(format!("{i}.png")), "x").unwrap();
        }
    }
    let doctor = lab.ok(&lab.repo, &["doctor"]);
    assert!(doctor.contains("renders/ (1000 files") && !doctor.contains(".cache/"), "{doctor}");
    assert!(doctor.contains("art/raw/ (1001 files") && !doctor.contains("art/raw/3d/"), "{doctor}");
    lab.ok(&lab.repo, &["init", "--seed", "renders"]);
    let doctor = lab.ok(&lab.repo, &["doctor"]);
    assert!(!doctor.contains("renders/ (") && doctor.contains("Seed list    renders"), "{doctor}");
}

#[test]
fn a_new_wire_says_what_it_is_doing_and_a_light_one_skips_the_seed_list() {
    let mut lab = Lab::new("seed-light");
    lab.env.push(("XT_SEED_COPY", "1"));
    fs::write(lab.repo.join(".gitignore"), "assets/\nextra/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore assets");
    fs::create_dir_all(lab.repo.join("assets")).unwrap();
    fs::write(lab.repo.join("assets").join("level.bin"), "level").unwrap();
    lab.ok(&lab.repo, &["init", "--seed", "assets", "--seed", "extra"]);

    // Progress as it goes, on stderr: where, then each stage with its time.
    let out = lab.xt(&lab.repo, &["wire", "new", "alpha"]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{}", text(&out));
    assert!(said.contains("making wire alpha at") && !said.contains("(0.0 s)"), "{said}");
    // A stage that takes no time is not timed, so on a quick machine only
    // its start may show.
    assert!(said.contains("cloning the seed list's files"), "{said}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("making wire"), "the summary stays on stdout");

    // A light wire gets neither the seed list's files nor build output;
    // `xt wire seed` brings them, and finds a path that is new since.
    let out = lab.ok(&lab.repo, &["wire", "new", "beta", "--light"]);
    assert!(!out.contains("seeded"), "{out}");
    let beta = lab.repo.join(".claude").join("worktrees").join("beta");
    assert!(!beta.join("assets").exists());
    fs::create_dir_all(lab.repo.join("extra")).unwrap();
    fs::write(lab.repo.join("extra").join("tool.cfg"), "tool").unwrap();
    let out = lab.ok(&beta, &["wire", "seed"]);
    assert!(out.contains("seeded: 2 file(s)"), "asks Git again, so the new path comes too: {out}");
    assert_eq!(fs::read_to_string(beta.join("extra").join("tool.cfg")).unwrap(), "tool");

    // Between such looks, the paths found are used again, but what is in
    // them is always compared: a changed file still comes.
    fs::write(lab.repo.join("assets").join("level.bin"), "level, second cut").unwrap();
    let out = lab.ok(&lab.repo, &["wire", "new", "gamma"]);
    assert!(out.contains("the paths as found") && out.contains("copy first took 1 changed file(s)"), "{out}");
    let gamma = lab.repo.join(".claude").join("worktrees").join("gamma");
    assert_eq!(fs::read_to_string(gamma.join("assets").join("level.bin")).unwrap(), "level, second cut");

    // A wire whose maker stopped half way is named, with how to remove it;
    // inside it, `whoami` knows which wire it is.
    let making = lab.repo.join(".git").join("crosstalk").join("making");
    fs::create_dir_all(&making).unwrap();
    let note = serde_json::json!({ "name": "gamma", "path": gamma, "pid": 4_000_000_000u32, "started_unix": 1 });
    fs::write(making.join("gamma.json"), note.to_string()).unwrap();
    let status = lab.ok(&lab.repo, &["status"]);
    assert!(status.contains("Wire gamma was left half made") && status.contains("`xt wire drop gamma`"), "{status}");
    fs::remove_file(making.join("gamma.json")).unwrap();
    // A worktree that has no record yet, as while a wire is being made.
    let ghost = lab.root.join("half-made");
    lab.git(&lab.repo, &["worktree", "add", "--detach", ghost.to_str().unwrap()]);
    let note = serde_json::json!({ "name": "ghost", "path": ghost, "pid": std::process::id(), "started_unix": 1 });
    fs::write(making.join("ghost.json"), note.to_string()).unwrap();
    let who = lab.ok(&ghost, &["whoami"]);
    assert!(who.contains("ghost"), "{who}");
    assert!(lab.ok(&lab.repo, &["status"]).contains("Wire ghost is being made"));
    lab.git(&lab.repo, &["worktree", "remove", "--force", ghost.to_str().unwrap()]);
    fs::remove_file(making.join("ghost.json")).unwrap();
    // A note whose maker has ended and whose folder is gone is cleared.
    let note = serde_json::json!({ "name": "gone", "path": lab.root.join("gone"), "pid": 4_000_000_000u32, "started_unix": 1 });
    fs::write(making.join("gone.json"), note.to_string()).unwrap();
    assert!(!lab.ok(&lab.repo, &["status"]).contains("gone"));
    assert!(!making.join("gone.json").exists());
}

#[test]
fn seeded_files_come_from_one_copy_that_follows_the_main_folder() {
    let mut lab = Lab::new("seed-copy");
    // As where the main folder is on another volume than the wires.
    lab.env.push(("XT_SEED_COPY", "1"));
    fs::write(lab.repo.join(".gitignore"), "assets/\nlocal.cfg\n").unwrap();
    // A folder that holds only a folder ignored further down: Git names both,
    // and the copy must take what is in them once.
    fs::create_dir_all(lab.repo.join("art")).unwrap();
    fs::write(lab.repo.join("art").join(".gitignore"), "/raw/3d\n").unwrap();
    lab.commit_all(&lab.repo, "ignore assets");
    let raw3d = lab.repo.join("art").join("raw").join("3d");
    fs::create_dir_all(&raw3d).unwrap();
    fs::write(raw3d.join("rock.fbx"), "rock").unwrap();
    let assets = lab.repo.join("assets");
    fs::create_dir_all(assets.join("sounds")).unwrap();
    fs::write(assets.join("sounds").join("shot.wav"), "licensed").unwrap();
    fs::write(assets.join("level.bin"), "level one").unwrap();
    fs::write(lab.repo.join("local.cfg"), "port=1\n").unwrap();
    let read = if cfg!(windows) { "type assets\\sounds\\shot.wav" } else { "cat assets/sounds/shot.wav" };
    lab.ok(&lab.repo, &["init", "--seed", "assets", "--seed", "local.cfg", "--seed", "art/raw", "--check", read]);
    let copy = lab.root.join("repo.xt").join("seed");

    let out = lab.ok(&lab.repo, &["wire", "new", "alpha"]);
    assert!(out.contains("seeded: 4 file(s)") && out.contains("copy first took 4 changed file(s)"), "{out}");
    assert_eq!(fs::read_to_string(copy.join("assets").join("level.bin")).unwrap(), "level one");
    let alpha = lab.repo.join(".claude").join("worktrees").join("alpha");
    assert_eq!(fs::read_to_string(alpha.join("assets").join("level.bin")).unwrap(), "level one");
    assert_eq!(fs::read_to_string(alpha.join("art").join("raw").join("3d").join("rock.fbx")).unwrap(), "rock");
    let status = lab.ok(&lab.repo, &["status", "--all"]);
    assert!(status.contains(": 4 file(s)") && status.contains("in 3 path(s)"), "each file counted once: {status}");

    // The copy follows the main folder: changed and new files come, gone ones go.
    fs::write(assets.join("level.bin"), "level one, second cut").unwrap();
    fs::write(assets.join("sounds").join("step.wav"), "step").unwrap();
    fs::remove_file(lab.repo.join("local.cfg")).unwrap();
    let out = lab.ok(&lab.repo, &["wire", "new", "beta"]);
    assert!(out.contains("copy first took 2 changed file(s)") && out.contains("dropped 1"), "{out}");
    assert!(!copy.join("local.cfg").exists());
    let beta = lab.repo.join(".claude").join("worktrees").join("beta");
    assert_eq!(fs::read_to_string(beta.join("assets").join("level.bin")).unwrap(), "level one, second cut");
    assert_eq!(fs::read_to_string(alpha.join("assets").join("level.bin")).unwrap(), "level one", "a wire keeps its own");

    let status = lab.ok(&lab.repo, &["status", "--all"]);
    assert!(status.contains("Seed list") && status.contains("a copy on the wires' volume"), "{status}");
    assert!(!status.contains("lacks files the seed list"), "{status}");

    // A wire that lacks them says so, and gets them back; what it has stays.
    fs::remove_dir_all(beta.join("assets")).unwrap();
    let status = lab.ok(&lab.repo, &["status", "--all"]);
    assert!(status.contains("lacks files the seed list") && status.contains("xt wire seed --wire beta"), "{status}");
    fs::create_dir_all(beta.join("assets")).unwrap();
    fs::write(beta.join("assets").join("level.bin"), "beta's own level").unwrap();
    let out = lab.ok(&beta, &["wire", "seed"]);
    assert!(out.contains("seeded: 2 file(s)"), "{out}");
    assert_eq!(fs::read_to_string(beta.join("assets").join("sounds").join("step.wav")).unwrap(), "step");
    assert_eq!(fs::read_to_string(beta.join("assets").join("level.bin")).unwrap(), "beta's own level");
    fs::remove_file(beta.join("assets").join("level.bin")).unwrap();

    // What a wire writes there is its own work: a plug names it, lands the
    // commits through a gate lane that has the files too, and keeps the wire.
    fs::write(alpha.join("assets").join("made.wav"), "made here").unwrap();
    let dry = lab.xt(&alpha, &["wire", "drop", "alpha", "--dry-run"]);
    let said = String::from_utf8_lossy(&dry.stdout);
    assert_eq!(dry.status.code(), Some(4), "{said}");
    assert!(said.contains("BLOCKED") && said.contains("assets/made.wav"), "{said}");
    fs::write(alpha.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&alpha, "change lib");
    let preview = lab.ok(&alpha, &["plug", "--dry-run"]);
    assert!(preview.contains("NOT LANDED BY A PLUG") && preview.contains("assets/made.wav"), "{preview}");
    let plugged = lab.xt(&alpha, &["plug"]);
    let (out, err) = (String::from_utf8_lossy(&plugged.stdout), String::from_utf8_lossy(&plugged.stderr));
    assert!(plugged.status.success() && out.contains("Landed"), "{out}{err}");
    assert!(err.contains("assets/made.wav") && out.contains("It was kept") && out.contains("seed list"), "{out}{err}");
    assert!(alpha.join("assets").join("made.wav").is_file());

    // Removing it needs force.
    let refused = lab.xt(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains("seed list"));
    lab.ok(&lab.repo, &["wire", "drop", "alpha", "--force"]);
    assert!(!alpha.exists());
    // An unchanged wire goes without asking.
    let out = lab.ok(&lab.repo, &["wire", "drop", "beta"]);
    assert!(!out.contains("assets"), "seeded files the wire did not write are not named: {out}");

    // Without a list, the copy goes with `xt gc`.
    lab.ok(&lab.repo, &["init", "--seed", "none"]);
    lab.ok(&lab.repo, &["gc"]);
    assert!(!copy.exists());
}

#[test]
fn a_note_says_when_the_files_it_mentions_have_changed() {
    let lab = Lab::new("stale-note");
    lab.ok(&lab.repo, &["init"]);
    lab.ok(&lab.repo, &["note", "add", "loader", "src/lib.txt reads one line; docs/guide holds the how-to."]);
    let shown = lab.ok(&lab.repo, &["note", "show", "loader"]);
    assert!(shown.contains("Written against trunk") && shown.contains("`src/lib.txt`") && shown.contains("`docs/guide`"), "{shown}");
    assert!(!shown.contains("Possibly stale"), "{shown}");

    let wire = lab.wire("alpha");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "two lines");
    lab.ok(&wire, &["plug"]);
    let shown = lab.ok(&lab.repo, &["note", "show", "loader"]);
    assert!(shown.contains("Possibly stale: trunk has changed `src/lib.txt`"), "{shown}");
    assert!(!shown.contains("`docs/guide` since"), "{shown}");
}

#[test]
fn build_from_outside_a_repository_names_the_fix_and_exclusive_runs_report_load() {
    let lab = Lab::new("build-outside");
    lab.ok(&lab.repo, &["init"]);
    let outside = lab.root.join("elsewhere");
    fs::create_dir_all(&outside).unwrap();
    let refused = lab.xt(&outside, &["build", "--", "git", "--version"]);
    assert!(!refused.status.success() && text(&refused).contains("--repo"), "{}", text(&refused));
    let ran = lab.xt(&outside, &["build", "--repo", lab.repo.to_str().unwrap(), "--", "git", "--version"]);
    assert!(ran.status.success(), "{}", text(&ran));

    let timed = lab.xt(&lab.repo, &["build", "--exclusive", "--", "git", "--version"]);
    let said = text(&timed);
    assert!(said.contains("clean:") || said.contains("contaminated:"), "{said}");
    // The queue learns how long a build takes.
    let history = fs::read_to_string(lab.repo.join(".git").join("crosstalk").join("builds.jsonl")).unwrap();
    assert!(history.lines().count() >= 2 && history.contains("git --version"), "{history}");
}

#[test]
fn feedback_is_written_only_where_the_owner_turned_it_on() {
    use serde_json::json;
    let mut lab = Lab::new("feedback");
    lab.env.push(("XT_SESSION", "s-feedback"));
    lab.env.push(("XT_MODEL", "m-feedback"));
    lab.ok(&lab.repo, &["init"]);
    let story = "xt build waited fourteen minutes for a slot and the queue gave no estimate of how long it would be";
    let tools = |lab: &Lab| mcp_session(&lab.repo, &[json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })])[0].to_string();

    // Off by default: nothing is written, and agents are not told of it.
    let refused = lab.xt(&lab.repo, &["feedback", "add", "--kind", "friction", story]);
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success() && err.contains("xt init --feedback on") && !err.contains("whoami"), "{err}");
    assert!(!lab.ok(&lab.repo, &["agents", "instructions"]).contains("xt feedback"));
    assert!(!hook(&lab, "session-start", json!({ "cwd": lab.repo.to_str().unwrap() })).contains("xt feedback"));
    assert!(!tools(&lab).contains("feedback"));
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("Feedback     off"));

    // On: the instructions, the session start and the MCP tools say how.
    let on = lab.ok(&lab.repo, &["init", "--feedback", "on"]);
    assert!(on.contains("feedback     on"), "{on}");
    let instructions = lab.ok(&lab.repo, &["agents", "instructions"]);
    assert!(instructions.contains("xt feedback guide") && instructions.trim_end().ends_with("the MCP tools."), "{instructions}");
    assert!(hook(&lab, "session-start", json!({ "cwd": lab.repo.to_str().unwrap() })).contains("xt feedback guide"));
    assert!(tools(&lab).contains("\"feedback_list\""));

    // An entry needs a kind and enough words to act on; the first one a
    // session writes comes back with the guide.
    let short = lab.xt(&lab.repo, &["feedback", "add", "--kind", "friction", "too slow"]);
    assert!(!short.status.success() && String::from_utf8_lossy(&short.stderr).contains("Too short"));
    let unknown = lab.xt(&lab.repo, &["feedback", "add", "--kind", "rant", story]);
    assert!(!unknown.status.success() && String::from_utf8_lossy(&unknown.stderr).contains("bug, friction, docs, idea, good"));
    let first = lab.ok(&lab.repo, &["feedback", "add", "--kind", "friction", "--about", "xt build", story]);
    assert!(first.contains("Recorded feedback f1") && first.contains("### What to put in it"), "{first}");
    let second = lab.ok(
        &lab.repo,
        &["feedback", "add", "--kind", "docs", "--about", "xt plug", "the plug said nothing about which checks it left out, so I read the whole log to find out"],
    );
    assert!(second.contains("Recorded feedback f2") && !second.contains("### What to put in it"), "{second}");

    // Another agent meets the same thing, through the MCP tools.
    let calls = mcp_calls(
        &lab.repo,
        &[
            ("feedback_list", json!({ "guide": true, "session": "s-other" })),
            ("feedback", json!({ "same_as": "f1", "text": "nine more minutes on a change to documentation only", "model": "m-other", "session": "s-other" })),
            ("feedback", json!({ "kind": "good", "text": "short" })),
        ],
    );
    assert!(!calls[0].1 && calls[0].0.contains("f1") && calls[0].0.contains("### The kinds"), "{}", calls[0].0);
    assert!(!calls[1].1 && calls[1].0.contains("2 agents") && !calls[1].0.contains("### The kinds"), "{}", calls[1].0);
    assert!(calls[2].1 && calls[2].0.contains("Too short"), "{}", calls[2].0);
    let list = lab.ok(&lab.repo, &["feedback", "list"]);
    assert!(list.contains("f1   friction  [xt build]  +1") && list.contains("f2   docs"), "{list}");
    let shown = lab.ok(&lab.repo, &["feedback", "show", "f1"]);
    assert!(shown.contains("model m-feedback") && shown.contains("model m-other") && shown.contains("nine more minutes"), "{shown}");

    // The owner's report, then marking it read: it stays on the list, and
    // leaves the next report.
    let report = lab.root.join("feedback.md");
    lab.ok(&lab.repo, &["feedback", "report", "--out", report.to_str().unwrap()]);
    let text = fs::read_to_string(&report).unwrap();
    assert!(text.contains("# Crosstalk feedback") && text.contains("friction 1, docs 1"), "{text}");
    assert!(text.find("## friction").unwrap() < text.find("## docs").unwrap() && text.contains("met by 2 agents"), "{text}");
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("on, 2 new, 0 read, 0 resolved"));
    let done = lab.ok(&lab.repo, &["feedback", "done", "all", "--note", "sent with the 0.9 notes"]);
    assert!(done.contains("Marked read: f1, f2"), "{done}");
    let list = lab.ok(&lab.repo, &["feedback", "list"]);
    assert!(list.contains("+1  (read)") && list.contains("f2   docs") && !list.contains("not shown"), "{list}");
    assert!(lab.ok(&lab.repo, &["feedback", "report"]).contains("No feedback to report"));

    // Resolved, with the version that has the fix: it leaves the list and
    // stays on this machine. An agent may mark it, through the hook too.
    let refused = lab.xt(&lab.repo, &["feedback", "mark", "resolved", "f1", "--in", "latest"]);
    assert!(!refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains("not a version of xt"));
    let line = "xt feedback mark resolved f1 --in 0.10.0";
    assert!(!hook(&lab, "pre-tool-use", json!({ "cwd": lab.repo.to_str().unwrap(), "tool_name": "Bash", "tool_input": { "command": line } }))
        .contains("deny"));
    let fixed = lab.ok(&lab.repo, &["feedback", "mark", "resolved", "f1", "--in", "v0.10.0", "--note", "the queue shows each holder's usual time"]);
    assert!(fixed.contains("Marked resolved in xt 0.10.0: f1"), "{fixed}");
    let again = lab.ok(&lab.repo, &["feedback", "mark", "resolved", "f1"]);
    assert!(again.contains("Already resolved: f1"), "{again}");
    let list = lab.ok(&lab.repo, &["feedback", "list"]);
    assert!(!list.contains("f1 ") && list.contains("(read)") && list.contains("1 resolved entry(ies) not shown"), "{list}");
    assert!(lab.ok(&lab.repo, &["feedback", "list", "--all"]).contains("(resolved in 0.10.0)"));
    let shown = lab.ok(&lab.repo, &["feedback", "show", "f1"]);
    assert!(shown.contains("State: resolved in 0.10.0") && shown.contains("in xt 0.10.0 by main") && shown.contains("usual time"), "{shown}");
    let calls = mcp_calls(
        &lab.repo,
        &[
            ("feedback_mark", json!({ "ids": ["f2"], "state": "resolved", "note": "decided against: the log names them" })),
            ("feedback_mark", json!({ "ids": "f2", "state": "read" })),
        ],
    );
    assert!(!calls[0].1 && calls[0].0.contains("Marked resolved: f2"), "{}", calls[0].0);
    assert!(!calls[1].1 && calls[1].0.contains("Left as resolved: f2"), "{}", calls[1].0);
    assert!(!tools(&lab).contains("\"feedback_mark\""), "it works, but only the owner's agents need it");
    assert!(lab.ok(&lab.repo, &["feedback", "list"]).contains("No open feedback: 2 resolved"));
    assert!(lab.ok(&lab.repo, &["doctor"]).contains("on, 0 new, 0 read, 2 resolved"));

    // Met again with the fix in hand, it opens again; met with an xt older
    // than the fix, it stays resolved.
    let met = lab.ok(&lab.repo, &["feedback", "add", "--same-as", "f1", "still no estimate in the queue listing"]);
    assert!(met.contains("Added to feedback f1") && met.contains("opens it again"), "{met}");
    let list = lab.ok(&lab.repo, &["feedback", "list"]);
    assert!(list.contains("+2  (open again)"), "{list}");
    let report = lab.ok(&lab.repo, &["feedback", "report"]);
    assert!(report.contains("### f1") && report.contains("· open again") && report.contains("still no estimate"), "{report}");
    assert!(report.contains("in xt 0.10.0") && report.contains("opened again") && !report.contains("### f2"), "{report}");
    lab.ok(&lab.repo, &["feedback", "mark", "fixed", "f1", "--in", "99.0"]);
    let early = lab.ok(&lab.repo, &["feedback", "add", "--same-as", "f1", "and once more on the next build"]);
    assert!(early.contains("not installed here yet") && early.contains("stays resolved"), "{early}");
    let reopened = lab.ok(&lab.repo, &["feedback", "mark", "open", "f2", "--note", "came up again in review"]);
    assert!(reopened.contains("Open again: f2"), "{reopened}");
    assert!(lab.ok(&lab.repo, &["feedback", "show", "f2"]).contains("opened again"));
    assert!(lab.ok(&lab.repo, &["feedback", "report", "--all"]).contains("resolved in 99.0"));

    // Turned off again: nothing more is written, and what was written stays.
    lab.ok(&lab.repo, &["init", "--feedback", "off"]);
    assert!(!lab.xt(&lab.repo, &["feedback", "add", "--kind", "idea", story]).status.success());
    assert!(lab.ok(&lab.repo, &["feedback", "list", "--all"]).contains("f2"));
}

#[test]
fn a_registration_left_by_a_gone_folder_does_not_stop_a_new_wire() {
    let lab = Lab::new("stale-registration");
    lab.ok(&lab.repo, &["init"]);
    // As after the wires' volume was made again: Git still holds a locked
    // registration whose folder is gone, which `worktree add` refuses.
    let path = lab.repo.join(".claude").join("worktrees").join("again");
    lab.git(&lab.repo, &["worktree", "add", "--lock", "--detach", &path.to_string_lossy(), "HEAD"]);
    fs::remove_dir_all(&path).unwrap();
    let wire = lab.wire("again");
    assert_eq!(lab.git(&wire, &["branch", "--show-current"]), "wire/again");
    assert_eq!(lab.git(&wire, &["status", "--porcelain"]), "");
}

#[test]
fn named_evidence_stays_inside_the_wire_record() {
    let lab = Lab::new("evidence-alias");
    lab.ok(&lab.repo, &["init"]);
    let a = lab.wire("a");
    fs::write(a.join("shot.bmp"), "image").unwrap();
    lab.ok(&a, &["evidence", "add", "shot.bmp", "--name", "before.bmp"]);
    assert!(lab.ok(&a, &["evidence", "list"]).contains("before.bmp"));
    assert!(!lab.xt(&a, &["evidence", "add", "shot.bmp", "--name", "../outside"]).status.success());
}

#[test]
fn evidence_given_in_a_wire_goes_with_its_landing() {
    let lab = Lab::new("evidence-waits");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("ew");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "two");

    // Kept in the wire before it plugs: a file and a note.
    let log = lab.root.join("bench.log");
    fs::write(&log, "frame time 8 ms, was 11 ms\n").unwrap();
    let added = lab.ok(&wire, &["evidence", "add", log.to_str().unwrap(), "--note", "played the level by hand"]);
    assert!(added.contains("Kept with wire ew") && added.contains("bench.log"), "{added}");
    let waiting = lab.ok(&wire, &["evidence", "list"]);
    assert!(waiting.contains("waiting to go with its landing") && waiting.contains("bench.log"), "{waiting}");
    assert!(!lab.xt(&wire, &["evidence", "add"]).status.success(), "files or a note are needed");

    // The plug takes it along, with a note of its own.
    let out = lab.ok(&wire, &["plug", "--evidence-note", "no new warnings"]);
    assert!(out.contains("Kept with the landing as evidence") && out.contains("bench.log"), "{out}");
    let listed = lab.ok(&lab.repo, &["evidence", "list"]);
    assert!(listed.contains("Wire ew") && listed.contains("bench.log"), "{listed}");
    let notes: Vec<String> = listed
        .lines()
        .map(str::trim)
        .filter(|l| l.ends_with(".md"))
        .map(|l| fs::read_to_string(l).unwrap())
        .collect();
    let notes = notes.join("\n");
    assert!(notes.contains("played the level by hand") && notes.contains("no new warnings"), "{notes}");
}

#[test]
fn init_changes_one_check_or_owned_path_and_shows_the_whole_setup() {
    let lab = Lab::new("init-edit");
    assert!(!lab.xt(&lab.repo, &["init", "--show"]).status.success(), "nothing to show before init");
    lab.ok(&lab.repo, &["init", "--check", "git --version", "--check-when", "src/**", "git status --short"]);
    lab.ok(&lab.repo, &["init", "--add-check", "git rev-parse HEAD", "--add-own", "docs/guide"]);
    let shown = lab.ok(&lab.repo, &["init", "--show"]);
    assert!(shown.contains("1. ") && shown.contains("3. ") && shown.contains("git rev-parse HEAD"), "{shown}");
    assert!(shown.contains("Owned paths: docs/guide"), "{shown}");
    assert!(shown.contains("--check-when 'src/**' 'git status --short'"), "{shown}");

    // By number or by command; one that is not there is refused.
    lab.ok(&lab.repo, &["init", "--remove-check", "1", "--remove-check", "git rev-parse HEAD", "--remove-own", "docs/guide"]);
    let shown = lab.ok(&lab.repo, &["init", "--show"]);
    assert!(!shown.contains("git --version") && !shown.contains("rev-parse") && !shown.contains("Owned paths"), "{shown}");
    assert!(shown.contains("1. ") && shown.contains("git status --short"), "{shown}");
    assert!(!lab.xt(&lab.repo, &["init", "--remove-check", "7"]).status.success());
    assert!(!lab.xt(&lab.repo, &["init", "--remove-own", "nowhere"]).status.success());
    assert!(!lab.xt(&lab.repo, &["init", "--show", "--check", "true"]).status.success(), "--show is given alone");

    lab.ok(&lab.repo, &["init", "--check-order", "given"]);
    assert!(lab.ok(&lab.repo, &["init", "--show"]).contains("--check-order given"));
}

#[test]
fn plugs_run_the_quickest_checks_first_once_they_know_how_long_each_takes() {
    let lab = Lab::new("check-order");
    let slow = if cfg!(windows) { "ping -n 3 127.0.0.1" } else { "sleep 2" };
    lab.ok(&lab.repo, &["init", "--check", slow, "--check", "git --version"]);
    let wire = lab.wire("first");
    append(&wire.join("src").join("lib.txt"), "two\n").unwrap();
    lab.commit_all(&wire, "two");
    lab.ok(&wire, &["plug"]);

    let wire = lab.wire("second");
    append(&wire.join("src").join("lib.txt"), "three\n").unwrap();
    lab.commit_all(&wire, "three");
    let preview = lab.ok(&wire, &["plug", "--dry-run"]);
    let (quick, long) = (preview.find("git --version").unwrap(), preview.find(slow).unwrap());
    assert!(quick < long, "{preview}");

    // In the order given, when asked.
    lab.ok(&lab.repo, &["init", "--check-order", "given"]);
    let preview = lab.ok(&wire, &["plug", "--dry-run"]);
    let (quick, long) = (preview.find("git --version").unwrap(), preview.find(slow).unwrap());
    assert!(long < quick, "{preview}");
}

#[test]
fn subagent_whoami_in_a_wire_does_not_overwrite_parent_session_model() {
    let lab = Lab::new("subagent-whoami");
    lab.ok(&lab.repo, &["init"]);
    let parent_env = [("XT_SESSION", "parent-sess-1")];
    let set_parent = xt_with(&lab.repo, &["whoami", "--model", "model-parent", "--transcript", "T-parent"], &parent_env);
    assert!(set_parent.status.success(), "{}", text(&set_parent));

    // Subagent sharing the parent's session works in its own wire and sets its own model.
    let sub_wire = lab.wire("sub-lane");
    let set_sub = xt_with(&sub_wire, &["whoami", "--model", "model-sub", "--transcript", "T-sub"], &parent_env);
    let set_sub_out = text(&set_sub);
    assert!(set_sub.status.success() && set_sub_out.contains("wire sub-lane only"), "{set_sub_out}");

    // Inside the subagent's wire, notes carry the subagent's model and transcript.
    let sub_note = xt_with(&sub_wire, &["note", "add", "findings", "subagent finding"], &parent_env);
    assert!(sub_note.status.success(), "{}", text(&sub_note));

    // Back in main (or another wire), the parent still has its own model and transcript.
    let main_note = xt_with(&lab.repo, &["note", "add", "findings", "parent finding"], &parent_env);
    assert!(main_note.status.success(), "{}", text(&main_note));
    let shown = lab.ok(&lab.repo, &["note", "show", "findings"]);
    assert!(shown.contains("by sub-lane") && shown.contains("model model-sub") && shown.contains("transcript T-sub"), "{shown}");
    assert!(shown.contains("by main") && shown.contains("model model-parent") && shown.contains("transcript T-parent"), "{shown}");
}

#[test]
fn build_keeps_in_wire_target_dir_and_announces_when_clearing_outside_one() {
    let lab = Lab::new("build-env-target");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("env-test");
    let inside_target = wire.join("custom-target");
    let outside_target = lab.root.join("outside-target");
    let print_env = if cfg!(windows) {
        vec!["build", "--here", "--", "cmd", "/c", "echo TARGET=%CARGO_TARGET_DIR%"]
    } else {
        vec!["build", "--here", "--", "sh", "-c", "echo TARGET=$CARGO_TARGET_DIR"]
    };

    let kept = xt_with(&wire, &print_env, &[("CARGO_TARGET_DIR", inside_target.to_str().unwrap())]);
    let kept_out = text(&kept);
    assert!(kept.status.success(), "{kept_out}");
    assert!(kept_out.contains(&format!("TARGET={}", inside_target.display())), "in-wire CARGO_TARGET_DIR should pass through: {kept_out}");
    assert!(!kept_out.contains("cleared CARGO_TARGET_DIR"), "{kept_out}");

    let cleared = xt_with(&wire, &print_env, &[("CARGO_TARGET_DIR", outside_target.to_str().unwrap())]);
    let cleared_out = text(&cleared);
    assert!(cleared.status.success(), "{cleared_out}");
    assert!(cleared_out.contains("cleared CARGO_TARGET_DIR="), "clearing outside CARGO_TARGET_DIR should be announced: {cleared_out}");
    assert!(!cleared_out.contains(&format!("TARGET={}", outside_target.display())), "{cleared_out}");
}

#[test]
fn doctor_and_wire_new_surface_unseeded_dependencies_and_source_wire_ignored_folders() {
    let lab = Lab::new("unseeded-hints");
    fs::write(lab.repo.join(".gitignore"), "web/node_modules/\nweb/dist/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore web deps and dist");
    fs::create_dir_all(lab.repo.join("web").join("node_modules").join("pkg")).unwrap();
    fs::write(lab.repo.join("web").join("node_modules").join("pkg").join("index.js"), "module.exports = 1;\n").unwrap();
    lab.ok(&lab.repo, &["init"]);

    let doc = lab.ok(&lab.repo, &["doctor"]);
    assert!(doc.contains("web/node_modules") && doc.contains("--add-seed \"web/node_modules\""), "{doc}");

    let made = lab.ok(&lab.repo, &["wire", "new", "parent-w", "--description", "Create a parent wire to test unseeded dependency hints"]);
    assert!(made.contains("not seeded (ignored in main):") && made.contains("web/node_modules"), "{made}");

    // Populate an ignored generated bundle inside parent-w, then branch a child wire from it.
    let parent = lab.repo.join(".claude").join("worktrees").join("parent-w");
    fs::create_dir_all(parent.join("web").join("dist")).unwrap();
    fs::write(parent.join("web").join("dist").join("bundle.js"), "console.log(1);\n").unwrap();
    let child = lab.ok(
        &lab.repo,
        &["wire", "new", "child-w", "--from", "parent-w", "--description", "Create a child wire from parent wire to test ignored hints"],
    );
    assert!(child.contains("ignored path(s) in `parent-w` not carried here") && child.contains("web/dist"), "{child}");
}

#[test]
fn warm_build_slot_receives_seeded_files_and_names_missing_wire_ignored_paths_on_failure() {
    let lab = Lab::new("warm-slot-seed");
    fs::write(lab.repo.join(".gitignore"), "seeded/\nlocal-gen/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore seeded and local-gen");
    fs::create_dir_all(lab.repo.join("seeded")).unwrap();
    fs::write(lab.repo.join("seeded").join("receipt.txt"), "ok\n").unwrap();
    lab.ok(&lab.repo, &["init", "--warm-builds", "on", "--seed", "seeded"]);

    let wire = lab.wire("warm-w");
    // The warm slot should have `seeded/receipt.txt` when running `--warm`.
    let check_seed = if cfg!(windows) {
        vec!["build", "--warm", "--", "cmd", "/c", "if exist seeded\\receipt.txt (exit 0) else (exit 1)"]
    } else {
        vec!["build", "--warm", "--", "test", "-f", "seeded/receipt.txt"]
    };
    let seeded_ok = lab.xt(&wire, &check_seed);
    assert!(seeded_ok.status.success(), "warm slot should receive seeded files: {}", text(&seeded_ok));

    // Create an unseeded generated file in the wire only, then fail a warm build:
    // xt build should name `local-gen` as an ignored path the slot lacks.
    fs::create_dir_all(wire.join("local-gen")).unwrap();
    fs::write(wire.join("local-gen").join("artifact.bin"), "data\n").unwrap();
    let fail_cmd = if cfg!(windows) {
        vec!["build", "--warm", "--", "cmd", "/c", "exit 2"]
    } else {
        vec!["build", "--warm", "--", "sh", "-c", "exit 2"]
    };
    let failed = lab.xt(&wire, &fail_cmd);
    let failed_out = text(&failed);
    assert!(!failed.status.success(), "{failed_out}");
    assert!(
        failed_out.contains("Git-ignored path(s) that this slot's folder lacks") && failed_out.contains("local-gen"),
        "{failed_out}"
    );
}

#[test]
fn init_edits_seed_list_one_item_at_a_time() {
    let lab = Lab::new("init-seed-edit");
    lab.ok(&lab.repo, &["init", "--add-seed", "web/node_modules", "--add-seed", "dist/assets"]);
    let shown = lab.ok(&lab.repo, &["init", "--show"]);
    assert!(shown.contains("Seeded paths: web/node_modules, dist/assets") && shown.contains("--add-seed"), "{shown}");

    lab.ok(&lab.repo, &["init", "--remove-seed", "web/node_modules"]);
    let shown = lab.ok(&lab.repo, &["init", "--show"]);
    assert!(!shown.contains("web/node_modules") && shown.contains("Seeded paths: dist/assets"), "{shown}");
    assert!(!lab.xt(&lab.repo, &["init", "--remove-seed", "missing/dir"]).status.success());
}

#[test]
fn session_start_is_compact_with_agents_md_and_subagent_start_sends_wire_identity_context() {
    use serde_json::json;
    let lab = Lab::new("compact-and-subagent-hooks");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");

    // Without AGENTS.md, SessionStart sends the full self-contained rules.
    let full = hook(&lab, "session-start", json!({ "cwd": wire.to_str().unwrap() }));
    assert!(full.contains("Uncommitted work: `xt checkpoint`"), "{full}");

    // Once AGENTS.md carries Crosstalk's current section, SessionStart trims
    // the repeated static rules and sends dynamic state only.
    lab.ok(&lab.repo, &["agents", "install", "--instructions"]);
    let compact = hook(&lab, "session-start", json!({ "cwd": wire.to_str().unwrap() }));
    assert!(compact.contains("in wire `alpha`") && !compact.contains("Uncommitted work: `xt checkpoint`"), "{compact}");
    assert!(compact.len() < full.len(), "compact ({}) should be shorter than full ({})", compact.len(), full.len());

    // SubagentStart gives concise wire + subagent identity guidance and names
    // the subagent's own transcript when supplied.
    let sub = hook(
        &lab,
        "subagent-start",
        json!({
            "cwd": wire.to_str().unwrap(),
            "session_id": "s-parent",
            "agent_id": "a-123",
            "agent_transcript_path": "C:/tmp/s-parent/subagents/agent-a-123.jsonl"
        }),
    );
    assert!(
        sub.contains("\"hookEventName\":\"SubagentStart\"")
            && sub.contains("in wire `alpha`")
            && sub.contains("agent-a-123.jsonl")
            && sub.contains("without overwriting the parent session"),
        "{sub}"
    );
}

#[test]
fn wire_seed_all_seeds_existing_wires_and_carry_clones_from_source_wire() {
    let lab = Lab::new("seed-all-and-carry");
    fs::write(lab.repo.join(".gitignore"), "deps/\nlocal-bin/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore deps and local-bin");
    fs::create_dir_all(lab.repo.join("deps")).unwrap();
    fs::write(lab.repo.join("deps").join("lib.js"), "module.exports = 42;\n").unwrap();
    lab.ok(&lab.repo, &["init"]);

    // Make two wires before adding the seed path.
    let w1 = lab.wire("one");
    let w2 = lab.wire("two");
    assert!(!w1.join("deps").join("lib.js").exists());

    lab.ok(&lab.repo, &["init", "--add-seed", "deps"]);
    let all = lab.ok(&lab.repo, &["wire", "seed", "--all"]);
    assert!(all.contains("2 wire(s)"), "{all}");
    assert!(w1.join("deps").join("lib.js").is_file() && w2.join("deps").join("lib.js").is_file());

    // Build an ignored output in wire `one`, then stack wire `three` with `--carry`.
    fs::create_dir_all(w1.join("local-bin")).unwrap();
    fs::write(w1.join("local-bin").join("tool.txt"), "built-in-one\n").unwrap();
    let made = lab.ok(
        &lab.repo,
        &[
            "wire", "new", "three", "--from", "one", "--carry", "local-bin",
            "--description", "Stack wire three on wire one carrying its built output folder",
        ],
    );
    assert!(made.contains("carried `local-bin` from `one`"), "{made}");
    let w3 = lab.repo.join(".claude").join("worktrees").join("three");
    assert_eq!(fs::read_to_string(w3.join("local-bin").join("tool.txt")).unwrap(), "built-in-one\n");

    // Path traversal in `--carry` is refused.
    let bad = lab.xt(
        &lab.repo,
        &[
            "wire", "new", "four", "--from", "one", "--carry", "../outside",
            "--description", "Verify path traversal in carry option is rejected by wire new",
        ],
    );
    assert!(!bad.status.success() && text(&bad).contains("relative path inside the wire"), "{}", text(&bad));
}

#[test]
fn guard_main_blocks_edits_from_main_but_allows_agent_config_and_wires() {
    use serde_json::json;
    let lab = Lab::new("guard-main");
    lab.ok(&lab.repo, &["init", "--guard-main", "on"]);
    let wire = lab.wire("alpha");

    let edit = |cwd: &Path, file: PathBuf| json!({ "tool_name": "Edit", "cwd": cwd, "tool_input": { "file_path": file } });
    // Coordinator in main editing a tracked source file is refused.
    let denied = hook(&lab, "pre-tool-use", edit(&lab.repo, lab.repo.join("src").join("lib.txt")));
    assert!(denied.contains("guards the main folder against direct edits"), "{denied}");

    // Agent config files in main (AGENTS.md, .claude/...) are still editable.
    assert!(hook(&lab, "pre-tool-use", edit(&lab.repo, lab.repo.join("AGENTS.md"))).is_empty());
    assert!(hook(&lab, "pre-tool-use", edit(&lab.repo, lab.repo.join(".claude").join("settings.local.json"))).is_empty());

    // Edits inside a wire are allowed as usual.
    assert!(hook(&lab, "pre-tool-use", edit(&wire, wire.join("src").join("lib.txt"))).is_empty());
}

#[test]
fn status_quick_build_queue_mcp_and_local_update_work() {
    use serde_json::json;
    let lab = Lab::new("quick-and-update");
    lab.ok(&lab.repo, &["init"]);
    let _wire = lab.wire("alpha");

    let quick = lab.ok(&lab.repo, &["status", "--quick"]);
    assert!(quick.contains("alpha"), "{quick}");

    // MCP `build_queue` answers cleanly with slot info.
    let reply = mcp_session(
        &lab.repo,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "build_queue", "arguments": {} } }),
        ],
    );
    let queue_text = reply[1]["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(queue_text.contains("Build slots:"), "{queue_text}");

    // `xt update --from` safely replaces a running copy of `xt` with another binary.
    let bin_name = if cfg!(windows) { "xt-copy.exe" } else { "xt-copy" };
    let copy_a = lab.root.join(bin_name);
    let copy_b = lab.root.join(if cfg!(windows) { "xt-src.exe" } else { "xt-src" });
    let src_exe = env!("CARGO_BIN_EXE_xt");
    fs::copy(src_exe, &copy_a).unwrap();
    fs::copy(src_exe, &copy_b).unwrap();
    let updated = Command::new(&copy_a).args(["update", "--from", copy_b.to_str().unwrap()]).output().unwrap();
    let out = text(&updated);
    assert!(updated.status.success() && out.contains("Updated "), "{out}");
    assert!(Command::new(&copy_a).arg("--version").output().unwrap().status.success());
}

#[test]
fn wire_new_own_makes_linked_and_hardlinked_paths_editable_and_mcp_lists_hardlinked_dirs() {
    use serde_json::json;
    let lab = Lab::new("wire-new-own");
    fs::create_dir_all(lab.repo.join("docs")).unwrap();
    fs::write(lab.repo.join("docs").join("guide.txt"), "v1\n").unwrap();
    fs::create_dir_all(lab.repo.join("runtime").join("js")).unwrap();
    fs::write(lab.repo.join("runtime").join("js").join("app.js"), "console.log(1);\n").unwrap();
    lab.commit_all(&lab.repo, "add docs and runtime");

    lab.ok(&lab.repo, &["init", "--link", "docs", "--hardlink", "--real", "src"]);

    // CLI `--own` makes both a linked folder (`docs`) and a hard-linked subfolder (`runtime/js`) writable upfront.
    let created = lab.ok(
        &lab.repo,
        &[
            "wire", "new", "edit-upfront",
            "--description", "Verify upfront ownership makes linked and hardlinked folders writable immediately",
            "--own", "docs",
            "--own", "runtime/js",
        ],
    );
    assert!(created.contains("owned `docs`"), "{created}");
    assert!(created.contains("owned `runtime/js`"), "{created}");
    assert!(!created.contains("linked to the base: docs"), "{created}");

    let wire_path = lab.repo.join(".claude").join("worktrees").join("edit-upfront");
    fs::write(wire_path.join("docs").join("guide.txt"), "v2\n").unwrap();
    fs::write(wire_path.join("runtime").join("js").join("app.js"), "console.log(2);\n").unwrap();

    // Path traversal or missing top-level path in `--own` is refused.
    let bad = lab.xt(
        &lab.repo,
        &[
            "wire", "new", "bad-own",
            "--description", "Verify traversal in wire new own flag is rejected cleanly",
            "--own", "../escape",
        ],
    );
    assert!(!bad.status.success() && text(&bad).contains("relative path inside the wire"), "{}", text(&bad));

    // MCP `wire_new` lists hard-linked folders alongside linked folders and supports `own`.
    let reply = mcp_session(
        &lab.repo,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "wire_new",
                    "arguments": {
                        "name": "via-mcp-own",
                        "description": "Verify MCP wire_new lists hardlinked folders and supports upfront own",
                        "own": ["docs"]
                    }
                }
            }),
        ],
    );
    let msg = reply[1]["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(msg.contains("Owned `docs`"), "{msg}");
    assert!(msg.contains("Read-only hard-linked folders:") && msg.contains("runtime"), "{msg}");
    fs::write(lab.repo.join(".claude").join("worktrees").join("via-mcp-own").join("docs").join("guide.txt"), "v3\n").unwrap();
}

#[test]
fn plug_dry_run_and_failed_check_report_gate_lane_seed_and_unseeded_wire_paths() {
    let lab = Lab::new("plug-gate-seed");
    fs::write(lab.repo.join(".gitignore"), "deps/\nlocal_out/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore deps and local_out");
    fs::create_dir_all(lab.repo.join("deps")).unwrap();
    fs::write(lab.repo.join("deps").join("lib.txt"), "seeded-lib\n").unwrap();

    lab.ok(&lab.repo, &["init", "--add-seed", "deps"]);

    let wire = lab.wire("check-seed");
    assert!(wire.join("deps").join("lib.txt").is_file(), "wire should receive seeded deps");
    // Add an unseeded ignored input in the wire.
    fs::create_dir_all(wire.join("local_out")).unwrap();
    fs::write(wire.join("local_out").join("bundle.js"), "export default 1;\n").unwrap();
    fs::write(wire.join("src").join("lib.txt"), "changed\n").unwrap();
    lab.commit_all(&wire, "change lib");

    // `plug --dry-run --check` warns about the unseeded ignored input in the wire.
    let dry = lab.ok(&wire, &["plug", "--dry-run", "--check", "exit 0"]);
    assert!(dry.contains("local_out") && dry.contains("not on the seed list"), "{dry}");

    // A failing `--check` that looks for `local_out` gets the missing-ignored-input note.
    let fail_cmd = if cfg!(windows) {
        "if exist local_out\\bundle.js (exit 0) else (exit 1)"
    } else {
        "test -f local_out/bundle.js"
    };
    let failed = lab.xt(&wire, &["plug", "--check", fail_cmd]);
    let fail_out = text(&failed);
    assert!(!failed.status.success(), "{fail_out}");
    assert!(fail_out.contains("local_out") && fail_out.contains("xt init --add-seed"), "{fail_out}");

    // Meanwhile, a check needing the seeded `deps/lib.txt` passes in the gate lane and lands cleanly!
    let pass_cmd = if cfg!(windows) {
        "if exist deps\\lib.txt (exit 0) else (exit 1)"
    } else {
        "test -f deps/lib.txt"
    };
    let landed = lab.ok(&wire, &["plug", "--check", pass_cmd]);
    assert!(landed.contains("Landed on trunk"), "{landed}");
}

#[test]
fn wire_creation_seeds_identity_and_whoami_env_and_wire_scope_precedence_work() {
    let lab = Lab::new("subagent-identity-env");
    lab.ok(&lab.repo, &["init"]);

    // Set parent identity in main without passing XT_SESSION to later commands (simulating non-hook IDE).
    let set_parent = xt_with(
        &lab.repo,
        &["whoami", "--model", "parent-model", "--session", "sess-parent", "--transcript", "T-parent.jsonl"],
        &[],
    );
    assert!(set_parent.status.success(), "{}", text(&set_parent));

    // `xt whoami --env` outputs clean XT_* lines for spawning subshells/workers.
    let env_out = xt_with(&lab.repo, &["whoami", "--env"], &[]);
    let env_txt = text(&env_out);
    assert!(env_out.status.success(), "{env_txt}");
    assert!(env_txt.contains("XT_MODEL=parent-model"), "{env_txt}");
    assert!(env_txt.contains("XT_SESSION=sess-parent"), "{env_txt}");
    assert!(env_txt.contains("XT_TRANSCRIPT=T-parent.jsonl"), "{env_txt}");

    // Creating a wire with explicit identity seeds that wire's by-wire identity.
    let mk = xt_with(
        &lab.repo,
        &[
            "wire", "new", "worker-a",
            "--description", "Verify wire creation seeds wire-scoped identity for fresh non-hook shells",
            "--model", "worker-model",
            "--session", "sess-worker",
            "--transcript", "T-worker.jsonl",
        ],
        &[],
    );
    assert!(mk.status.success(), "{}", text(&mk));
    let worker_a = lab.repo.join(".claude").join("worktrees").join("worker-a");

    // A fresh shell in `worker-a` with NO env vars reads `worker-a`'s seeded identity,
    // NOT the parent process's `by-agent` identity!
    let who_a = xt_with(&worker_a, &["whoami"], &[]);
    let who_a_txt = text(&who_a);
    assert!(who_a_txt.contains("model worker-model"), "{who_a_txt}");
    assert!(who_a_txt.contains("session sess-worker"), "{who_a_txt}");
    assert!(who_a_txt.contains("transcript T-worker.jsonl"), "{who_a_txt}");

    // Meanwhile, main still keeps the parent identity untouched!
    let who_main = xt_with(&lab.repo, &["whoami"], &[]);
    let who_main_txt = text(&who_main);
    assert!(who_main_txt.contains("model parent-model") && who_main_txt.contains("session sess-parent"), "{who_main_txt}");
}

#[test]
fn update_notice_and_in_place_wire_hook_refresh_preserve_work() {
    let lab = Lab::new("inplace-update-and-notice");
    lab.ok(&lab.repo, &["init"]);
    lab.ok(&lab.repo, &["agents", "install", "--instructions"]);
    let wire = lab.wire("active-work");

    // Leave uncommitted work in the wire to prove in-place upgrade never touches it.
    let work_file = wire.join("src").join("lib.txt");
    fs::write(&work_file, "uncommitted-wire-edit\n").unwrap();

    // Simulate an older wire stuck with an old xt path, missing SubagentStart,
    // plus a custom user hook that must be preserved.
    let wire_settings = wire.join(".claude").join("settings.local.json");
    fs::create_dir_all(wire_settings.parent().unwrap()).unwrap();
    fs::write(
        &wire_settings,
        serde_json::to_string_pretty(&serde_json::json!({
            "hooks": {
                "SessionStart": [
                    { "matcher": "*", "hooks": [{ "type": "command", "command": "\"C:/old/xt.exe\" hook session-start" }] },
                    { "matcher": "*", "hooks": [{ "type": "command", "command": "echo keep-my-custom-hook" }] }
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Seed the isolated update cache with a newer release and verify both
    // `xt status` and `xt doctor` surface the notice AND `xt doctor` flags the stale wire.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let cache = lab.root.join("update-check.json");
    fs::write(
        &cache,
        serde_json::to_string_pretty(&serde_json::json!({
            "checked_unix": now,
            "latest_tag": "v9.9.9",
            "latest_version": "9.9.9",
            "url": "https://github.com/a-small-pika/crosstalk/releases/tag/v9.9.9"
        }))
        .unwrap(),
    )
    .unwrap();

    let st = lab.ok(&lab.repo, &["status"]);
    assert!(st.contains("Update: Crosstalk 9.9.9 is available") && st.contains("xt update"), "{st}");

    let doc = lab.ok(&lab.repo, &["doctor"]);
    assert!(doc.contains("9.9.9 available"), "{doc}");
    assert!(doc.contains("active-work") && doc.contains("settings.local.json"), "{doc}");

    // Run `xt update --from` using a copied binary inside the repo: replaces in place
    // and refreshes hooks in main and in every existing wire without touching wire work.
    let bin_a = lab.root.join(if cfg!(windows) { "xt-live.exe" } else { "xt-live" });
    let bin_b = lab.root.join(if cfg!(windows) { "xt-new.exe" } else { "xt-new" });
    fs::copy(env!("CARGO_BIN_EXE_xt"), &bin_a).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_xt"), &bin_b).unwrap();
    let upd = Command::new(&bin_a)
        .current_dir(&lab.repo)
        .env("XT_NO_UPDATE_CHECK", "1")
        .env("XT_UPDATE_CACHE", &cache)
        .args(["update", "--from", bin_b.to_str().unwrap()])
        .output()
        .unwrap();
    let upd_out = text(&upd);
    assert!(upd.status.success() && upd_out.contains("in place"), "{upd_out}");
    assert!(upd_out.contains("Refreshed"), "{upd_out}");

    // Existing wire now has SubagentStart, points to the updated binary, kept its custom hook,
    // AND still holds its uncommitted work untouched!
    let refreshed = fs::read_to_string(&wire_settings).unwrap();
    assert!(refreshed.contains("subagent-start"), "{refreshed}");
    assert!(refreshed.contains("keep-my-custom-hook"), "{refreshed}");
    assert!(!refreshed.contains("C:/old/xt.exe"), "{refreshed}");
    assert_eq!(fs::read_to_string(&work_file).unwrap(), "uncommitted-wire-edit\n");

    // `xt agents install --refresh` with the main test binary also clears doctor's stale-wire note.
    lab.ok(&lab.repo, &["agents", "install", "--refresh"]);
    let doc_after = lab.ok(&lab.repo, &["doctor"]);
    assert!(!doc_after.contains("have out-of-date `.claude/settings.local.json` hooks"), "{doc_after}");
}

#[test]
fn safety_drop_inspects_untracked_files_and_stops_on_git_errors() {
    let lab = Lab::new("drop-inspection");
    lab.ok(&lab.repo, &["init"]);
    let a = lab.wire("alpha");
    lab.git(&a, &["config", "status.showUntrackedFiles", "no"]);
    fs::write(a.join("new.txt"), "work").unwrap();
    let drop = || lab.xt(&lab.repo, &["wire", "drop", "alpha"]);
    assert!(!lab.xt(&a, &["plug"]).status.success());
    assert!(!drop().status.success());
    assert!(a.join("new.txt").is_file());
    fs::remove_file(a.join("new.txt")).unwrap();
    fs::write(a.join("README.md"), "edited").unwrap();
    assert!(!drop().status.success());
    assert_eq!(fs::read_to_string(a.join("README.md")).unwrap(), "edited");
    let index = PathBuf::from(lab.git(&a, &["rev-parse", "--absolute-git-dir"])).join("index");
    fs::write(index, "invalid git index").unwrap();
    for flag in ["--dry-run", "--force"] {
        let out = lab.xt(&lab.repo, &["wire", "drop", "alpha", flag]);
        assert!(!out.status.success() && text(&out).contains("could not verify"), "{}", text(&out));
        assert!(a.join("README.md").is_file());
    }
}

#[test]
fn safety_first_plug_checks_direct_edits_even_after_reconfiguration() {
    let lab = Lab::new("first-direct");
    lab.ok(&lab.repo, &["init", "--check-when", "README.md", "exit 1"]);
    let a = lab.wire("alpha");
    append(&lab.repo.join("README.md"), "direct\n").unwrap();
    lab.commit_all(&lab.repo, "direct");
    let tip = lab.git(&lab.repo, &["rev-parse", "HEAD"]);
    lab.ok(&lab.repo, &["init", "--build-slots", "1"]);
    append(&a.join("src/lib.txt"), "wire\n").unwrap();
    lab.commit_all(&a, "wire");
    for args in [&["plug", "--dry-run", "--run-checks"][..], &["plug"]] {
        let out = lab.xt(&a, args);
        assert_eq!(out.status.code(), Some(3), "{}", text(&out));
        assert_eq!(lab.git(&lab.repo, &["rev-parse", "HEAD"]), tip);
        assert!(lab.git(&lab.repo, &["for-each-ref", "refs/crosstalk/trunk"]).is_empty());
    }
    // A repository from before the initial baseline was recorded must still check.
    let config = lab.repo.join(".git/crosstalk/config.json");
    let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("initial_trunk");
    fs::write(config, old.to_string()).unwrap();
    let preview = lab.xt(&a, &["plug", "--dry-run", "--run-checks"]);
    assert_eq!(preview.status.code(), Some(3), "{}", text(&preview));
}

fn tool_request(name: &str, arguments: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":name, "arguments":arguments}})
}

#[test]
fn safety_mcp_plug_requires_explicit_preview_and_reports_the_caller() {
    use serde_json::json;
    let lab = Lab::new("mcp-verdict");
    lab.ok(&lab.repo, &["init"]);
    let a = lab.wire("alpha");
    append(&a.join("README.md"), "alpha\n").unwrap();
    lab.commit_all(&a, "alpha");
    let replies = mcp_session(&lab.repo, &[
        tool_request("plug", json!({"wire":"alpha","with":["beta"]})),
        tool_request("plug", json!({"wire":"alpha","run_checks":true,"dry_run":false})),
        tool_request("plug", json!({"wire":"alpha","dry_run":"true"})),
        tool_request("plug", json!({"wire":"alpha","dry_run":true})),
        tool_request("plug", json!({"wire":"alpha","dry_run":true,"run_checks":true,"checks":["exit 1"]})),
        tool_request("plug", json!({"wire":"alpha","dry_run":true,"run_checks":true,"checks":["git --version"]})),
    ]);
    assert_eq!(replies.len(), 6);
    for (reply, state) in replies.iter().zip(["error","error","error","ready","failed","passed"]) {
        assert_eq!(reply["result"]["structuredContent"]["state"], state, "{reply}");
        assert_eq!(reply["result"]["isError"], matches!(state, "error" | "failed"), "{reply}");
    }
    assert!(lab.git(&lab.repo, &["for-each-ref", "refs/crosstalk/trunk"]).is_empty());
    assert!(a.is_dir());
    let reply = mcp_session(&lab.repo, &[
        tool_request("plug", json!({"wire":"alpha","model":"Reviewer","session":"s2","transcript":"review.jsonl","keep_wire":true})),
        tool_request("plug", json!({"wire":"alpha"})),
    ]);
    assert_eq!(reply[0]["result"]["structuredContent"]["state"], "landed");
    assert_eq!(reply[1]["result"]["structuredContent"]["state"], "up_to_date");
    let record: serde_json::Value = serde_json::from_slice(&fs::read(lab.repo.join(".git/crosstalk/landings.jsonl")).unwrap()).unwrap();
    assert_eq!(record["author"]["model"], "Reviewer");
    assert_eq!(record["author"]["session"], "s2");
    assert_eq!(record["author"]["transcript"], "review.jsonl");
}

#[test]
fn safety_wire_creation_validates_before_reserving_and_claims_require_handoff() {
    use serde_json::json;
    let lab = Lab::new("claim-retry");
    lab.ok(&lab.repo, &["init"]);
    let a = lab.wire("alpha");
    let desc = "Confirm a failed wire creation allows a corrected retry";
    for bad in [json!({"carry":["missing"]}), json!({"from":"alpha","carry":["missing"]}), json!({"own":["../outside"]})] {
        let mut request = bad;
        request["name"] = json!("beta");
        request["description"] = json!(desc);
        assert!(mcp_calls(&lab.repo, &[("wire_new", request)])[0].1);
        assert!(!a.with_file_name("beta").exists());
        assert!(lab.git(&lab.repo, &["for-each-ref", "refs/heads/wire/beta"]).is_empty());
    }
    let b = lab.wire("beta");
    let partial = mcp_session(&lab.repo, &[
        tool_request("wire_new", json!({"name":"partial","description":desc,"own":["absent/path"]})),
    ]);
    assert_eq!(partial[0]["result"]["structuredContent"]["state"], "incomplete");
    assert!(partial[0]["result"]["isError"].as_bool().unwrap());
    assert!(a.with_file_name("partial").is_dir());
    // Both processes read and write the shared notes ref. Exactly one gets the task.
    lab.ok(&lab.repo, &["task","add","Ownership"]);
    lab.ok(&lab.repo, &["task","add","Concurrent claim"]);
    let gate = std::sync::Barrier::new(2);
    let claim = |wire: &Path| {
        gate.wait();
        lab.xt(wire, &["task", "claim", "t2"])
    };
    let (first, second) = std::thread::scope(|scope| {
        let contender = scope.spawn(|| claim(&a));
        (claim(&b), contender.join().unwrap())
    });
    assert_ne!(first.status.success(), second.status.success(), "{} {}", text(&first), text(&second));
    let denied = if first.status.success() { second } else { first };
    assert!(text(&denied).contains("--takeover"), "{}", text(&denied));
    lab.ok(&a, &["task","claim","t1"]);
    let denied = lab.xt(&b, &["task","claim","t1"]);
    assert!(!denied.status.success() && text(&denied).contains("--takeover"), "{}", text(&denied));
    let conflict = mcp_session(&lab.repo, &[
        tool_request("task_update",json!({"wire":"beta","id":"t1","status":"doing"})),
    ]);
    assert_eq!(conflict[0]["result"]["structuredContent"], json!({"state":"owned","id":"t1","owner":"alpha"}));
    let replies = mcp_calls(&lab.repo, &[
        ("task_update",json!({"wire":"betta","id":"t1","note":"wrong wire"})),
        ("task_update",json!({"wire":"beta","id":"t1","status":"doing"})),
        ("task_update",json!({"wire":"beta","id":"t1","status":"doing","takeover":true})),
    ]);
    assert!(replies[0].1 && replies[1].1 && !replies[2].1, "{replies:?}");
    assert!(replies[2].0.contains("owner beta") && !replies[2].0.contains("wrong wire"));
    let taken = lab.ok(&a, &["task","claim","t1","--takeover"]);
    assert!(taken.contains("owner alpha") && taken.contains("taken over from beta"), "{taken}");
}

#[test]
fn safety_refresh_preserves_divergent_and_unmanaged_files() {
    let lab = Lab::new("safe-refresh");
    // No global Claude settings exclusions, as on a clean Windows runner.
    let excludes = lab.root.join("empty-excludes");
    fs::write(&excludes, "").unwrap();
    lab.git(&lab.repo, &["config", "core.excludesFile", excludes.to_str().unwrap()]);
    lab.ok(&lab.repo, &["init"]);
    fs::create_dir_all(lab.repo.join(".claude")).unwrap();
    let local = lab.repo.join(".claude/settings.local.json");
    let settings = r#"{"permissions":{"allow":[]}}"#;
    fs::write(&local, settings).unwrap();
    lab.ok(&lab.repo, &["agents","install","--refresh"]);
    assert_eq!(fs::read_to_string(&local).unwrap(), settings);
    let a = lab.wire("alpha");
    assert!(!a.join(".claude/settings.local.json").exists());
    fs::write(a.join("AGENTS.md"), "wire draft").unwrap();
    lab.ok(&lab.repo, &["agents","install","--instructions","--mcp"]);
    assert_eq!(fs::read_to_string(a.join("AGENTS.md")).unwrap(), "wire draft");
    let b = lab.wire("beta");
    for file in ["AGENTS.md", ".mcp.json"] {
        fs::write(b.join(file), "my customization").unwrap();
    }
    lab.ok(&lab.repo, &["agents","install","--refresh"]);
    for file in ["AGENTS.md", ".mcp.json"] {
        assert_eq!(fs::read_to_string(b.join(file)).unwrap(), "my customization");
    }
}

#[test]
fn safety_tasks_follow_the_checked_work_only() {
    let lab = Lab::new("task-inflight");
    lab.ok(&lab.repo, &["init"]);
    let a = lab.wire("alpha");
    lab.ok(&a, &["task","add","Already assigned"]);
    lab.ok(&a, &["task","claim","t1"]);
    lab.ok(&a, &["task","add","Future work"]);
    // Put the quoted paths in a script, so cmd /C does not re-quote them.
    let cd = if cfg!(windows) { "cd /d" } else { "cd" };
    let xt = env!("CARGO_BIN_EXE_xt");
    // Named with its folder: a session can set NoDefaultCurrentDirectoryInExePath,
    // and then `cmd` looks for a bare name on PATH only.
    let check = if cfg!(windows) { ".\\during.cmd" } else { "sh during.cmd" };
    let script = a.join("during.cmd");
    fs::write(&script, format!(r#"{cd} "{}" && "{xt}" task update t1 --progress 100 && "{xt}" task claim t2"#, a.display())).unwrap();
    lab.commit_all(&a, "first");
    lab.ok(&a, &["plug","--keep-wire","--check",check]);
    for id in ["t1","t2"] {
        let status = lab.ok(&a, &["task","show",id]);
        assert!(status.contains("status doing"), "{status}");
    }
    fs::write(&script, format!(r#"{cd} "{}" && git commit --allow-empty -qm third"#, a.display())).unwrap();
    lab.commit_all(&a, "second");
    lab.ok(&a, &["plug","--keep-wire","--check",check]);
    assert!(lab.ok(&a, &["task","show","t1"]).contains("status doing"));
    lab.ok(&a, &["plug","--keep-wire"]);
    assert!(lab.ok(&a, &["task","show","t1"]).contains("status done"));
}

#[test]
fn refresh_migrates_exact_legacy_instructions_past_an_interrupted_removal() {
    let lab = Lab::new("legacy-refresh");
    lab.ok(&lab.repo, &["init"]);
    let old = "## Working in this repository (Crosstalk)\n\nOld instructions.\n";
    fs::write(lab.repo.join("AGENTS.md"), old).unwrap();
    let a = lab.wire("alpha");
    let b = lab.wire("beta");
    for w in [&a, &b] {
        let git_dir = PathBuf::from(lab.git(w, &["rev-parse", "--absolute-git-dir"]));
        fs::remove_file(git_dir.join("xt-agent-files.json")).unwrap();
    }
    append(&b.join("AGENTS.md"), "additional wire rules\n").unwrap();
    let state = lab.repo.join(".git/crosstalk/wires");
    let mut gone: serde_json::Value = serde_json::from_slice(&fs::read(state.join("alpha.json")).unwrap()).unwrap();
    let leftover = lab.root.join("abandoned");
    fs::create_dir(&leftover).unwrap();
    gone["name"] = "abandoned".into();
    gone["path"] = serde_json::json!(leftover);
    gone["removing"] = lab.git(&a, &["rev-parse", "HEAD"]).into();
    fs::write(state.join("abandoned.json"), gone.to_string()).unwrap();
    lab.ok(&lab.repo, &["agents", "install", "--refresh"]);
    assert_eq!(fs::read(a.join("AGENTS.md")).unwrap(), fs::read(lab.repo.join("AGENTS.md")).unwrap());
    assert!(fs::read_to_string(a.join("AGENTS.md")).unwrap().contains("--takeover"));
    assert!(fs::read_to_string(b.join("AGENTS.md")).unwrap().contains("additional wire rules"));
    assert_eq!(fs::read_dir(leftover).unwrap().count(), 0);
}

#[test]
fn wire_can_defer_named_seed_inputs() {
    let lab = Lab::new("group-seeds");
    let r = &lab.repo;
    fs::write(r.join(".gitignore"), "media/\nweb/\n").unwrap();
    lab.commit_all(r, "ignored inputs");
    for name in ["media", "web"] {
        fs::create_dir(r.join(name)).unwrap();
        fs::write(r.join(name).join("x"), name).unwrap();
    }
    lab.ok(r, &["init", "--seed", "web", "--seed", "media", "--seed-group", "ui=web"]);
    lab.ok(
        r,
        &[
            "wire",
            "new",
            "front",
            "--seed-group",
            "ui",
            "--description",
            "Check selective web dependencies without installing all media assets",
        ],
    );
    let a = r.join(".claude/worktrees/front");
    assert!(a.join("web/x").is_file() && !a.join("media").exists());
    lab.ok(r, &["wire", "seed", "--wire", "front", "--path", "media"]);
    assert!(a.join("media/x").is_file());
    lab.ok(
        r,
        &["wire", "new", "skip", "--no-seed", "--description", "Skip the large media packages for this compiler fix"],
    );
    let b = r.join(".claude/worktrees/skip");
    assert!(!b.join("media").exists() && !b.join("web").exists());
    lab.ok(r, &["wire", "seed", "--wire", "skip", "--group", "ui"]);
    assert!(b.join("web/x").is_file() && !b.join("media").exists());
    assert!(!lab.xt(r, &["wire", "seed", "--wire", "skip", "--path", "../outside"]).status.success());
    let c = lab.wire("default");
    assert!(c.join("web/x").is_file() && c.join("media/x").is_file());
}

#[test]
fn wire_wait_observes_finished_inputs() {
    let lab = Lab::new("wait-wire");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    lab.ok(
        r,
        &[
            "wire",
            "new",
            "bg",
            "--background",
            "--light",
            "--description",
            "Inspect this checkout asynchronously and report once all inputs are ready",
        ],
    );
    let out = lab.ok(r, &["wire", "wait", "bg"]);
    assert!(out.contains("ready") && r.join(".claude/worktrees/bg/src/lib.txt").is_file(), "{out}");
    assert!(!lab.xt(r, &["wire", "wait", "nonexistent"]).status.success());
}

#[test]
fn queue_explains_bounded_probes_and_quiet_timings() {
    let lab = Lab::new("quiet");
    let r = &lab.repo;
    lab.ok(r, &["init", "--build-slots", "3"]);
    lab.ok(r, &["build", "--short", "30s", "--estimate", "8s", "--", "git", "--version"]);
    let out = lab.ok(r, &["build", "--queue", "--explain"]);
    assert!(out.contains("backfill"), "{out}");
    assert!(!lab.xt(r, &["build", "--short", "61s", "--", "git", "--version"]).status.success());
    let t = std::time::Instant::now();
    lab.ok(r, &["build", "--exclusive", "--quiet-before", "1s", "--", "git", "--version"]);
    assert!(t.elapsed().as_secs() >= 1);
    let report = lab.ok(r, &["metrics", "--json"]);
    let metrics: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(metrics["builds"], 2);
    assert_eq!(metrics["exclusive"], 1);
}

#[test]
fn group_plug_checks_the_combined_tree_once() {
    let lab = Lab::new("group-gate");
    let r = &lab.repo;
    lab.ok(r, &["init", "--check", "git --version"]);
    let a = lab.wire("first");
    let b = lab.wire("second");
    for (w, name) in [(&a, "one"), (&b, "two")] {
        fs::write(w.join(name), name).unwrap();
        lab.commit_all(w, name);
    }
    lab.ok(&b, &["wire", "checks", "--add", "git show HEAD:absent"]);
    let denied = lab.xt(&a, &["plug", "--group", "second", "--keep-wire"]);
    assert_eq!(denied.status.code(), Some(3), "{}", text(&denied));
    assert!(!r.join("one").exists() && !r.join("two").exists() && b.join("two").exists());
    lab.ok(&b, &["wire", "checks", "--remove", "all"]);
    lab.ok(&b, &["wire", "checks", "--add", "git show HEAD:one"]);
    lab.ok(&a, &["plug", "--group", "second", "--keep-wire", "--check", "git show HEAD:two"]);
    assert!(r.join("one").exists() && r.join("two").exists() && b.join("two").exists());
}

#[test]
fn waiting_plug_can_only_be_withdrawn_by_its_session() {
    let lab = Lab::new("cancel-own");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let a = lab.wire("a");
    fs::write(a.join("data"), "new").unwrap();
    lab.commit_all(&a, "new change");
    let lock = fs::File::create(r.join(".git/crosstalk/locks/plug-queue.lock")).unwrap();
    lock.lock().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&a)
        .args(["--session", "mine", "plug", "--keep-wire"])
        .spawn()
        .unwrap();
    for _ in 0..100 {
        if lab.ok(r, &["plug", "--queue"]).contains("waiting") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let other = lab.xt(&a, &["--session", "other", "plug", "--cancel"]);
    let mine = lab.xt(&a, &["--session", "mine", "plug", "--cancel"]);
    drop(lock);
    assert!(!child.wait().unwrap().success());
    assert!(!other.status.success() && mine.status.success(), "{}", text(&mine));
    assert!(!r.join("data").exists() && a.join("data").is_file());
}

#[test]
fn artifact_verification_detects_source_and_binary_drift() {
    let lab = Lab::new("artifact-info");
    let r = &lab.repo;
    fs::write(r.join(".gitignore"), "*.bin\n").unwrap();
    lab.commit_all(r, "ignore build outputs");
    lab.ok(r, &["init"]);
    let a = lab.wire("from-source");
    let mut cmd = vec!["build", "--here", "--take", "a.bin", "--take", "b.bin", "--"];
    if cfg!(windows) {
        cmd.extend(["cmd", "/C", "echo one>a.bin && echo two>b.bin"])
    } else {
        cmd.extend(["sh", "-c", "echo one>a.bin && echo two>b.bin"])
    }
    lab.ok(&a, &cmd);
    let out = lab.ok(&a, &["artifact", "inspect", "a.bin", "--json"]);
    let info: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(info["wire"], "from-source");
    assert_eq!(info["sha256"].as_str().unwrap().len(), 64);
    lab.ok(&a, &["artifact", "verify", "a.bin", "b.bin"]);
    fs::write(a.join("b.bin"), "stale").unwrap();
    assert!(!lab.xt(&a, &["artifact", "verify", "b.bin"]).status.success());
    fs::write(a.join("src/lib.txt"), "new inputs").unwrap();
    assert!(!lab.xt(&a, &["artifact", "verify", "a.bin"]).status.success());
    assert!(lab.ok(&a, &["artifact", "list"]).contains("b.bin"));
}

#[test]
fn required_inputs_are_checked_before_acquisition() {
    let lab = Lab::new("input-list");
    let r = &lab.repo;
    fs::write(r.join(".gitignore"), "assets/\n").unwrap();
    lab.commit_all(r, "ignore assets");
    fs::create_dir(r.join("assets")).unwrap();
    fs::write(r.join("assets/required"), "data").unwrap();
    lab.ok(r, &["init", "--seed", "assets", "--seed-group", "audio=assets"]);
    lab.ok(
        r,
        &[
            "wire",
            "new",
            "audio",
            "--no-seed",
            "--description",
            "Test ignored input diagnostics before performing expensive benchmark work",
        ],
    );
    let a = r.join(".claude/worktrees/audio");
    let args = ["build", "--require-input", "assets/required", "--", "git", "--version"];
    let denied = lab.xt(&a, &args);
    assert!(
        !denied.status.success() && text(&denied).contains("--group audio") && !text(&denied).contains("acquired "),
        "{}",
        text(&denied)
    );
    lab.ok(&a, &["wire", "seed", "--group", "audio"]);
    lab.ok(&a, &args);
}

#[test]
fn reusable_gate_requires_the_identical_tree_and_policy() {
    let lab = Lab::new("reuse-gate");
    let r = &lab.repo;
    let check = "git show HEAD:src/lib.txt";
    lab.ok(r, &["init", "--check", check, "--reuse-tree-check", check]);
    for n in 0..3 {
        let a = lab.wire(&format!("revision-{n}"));
        if n == 2 {
            fs::write(a.join("src/lib.txt"), "other").unwrap();
            lab.commit_all(&a, "different");
        } else {
            lab.git(&a, &["commit", "--allow-empty", "-m", "empty"]);
        }
        let output = lab.xt(&a, &["plug", "--keep-wire"]);
        assert!(output.status.success(), "{}", text(&output));
        assert_eq!(text(&output).contains("reusing gate result"), n == 1, "{}", text(&output));
    }
}

#[test]
fn in_place_cargo_executable_has_fresh_receipts() {
    let lab = Lab::new("cargo-stamp");
    let r = &lab.repo;
    fs::write(r.join("Cargo.toml"), "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n").unwrap();
    fs::write(r.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(r.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    lab.commit_all(r, "a program");
    lab.ok(r, &["init"]);
    let a = lab.wire("probe");
    // Windows hosted runners often start tools below an 8.3 TEMP alias.
    // Also exercise an alias locally on volumes that generate short names.
    #[cfg(windows)]
    let build_from = {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let input: Vec<u16> = a.as_os_str().encode_wide().chain([0]).collect();
        let mut buf = vec![0u16; 32768];
        let n = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(input.as_ptr(), buf.as_mut_ptr(), buf.len() as u32)
        } as usize;
        if n > 0 && n < buf.len() { PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])) } else { a.clone() }
    };
    #[cfg(not(windows))]
    let build_from = a.clone();
    let path = if cfg!(windows) { "target/debug/probe.exe" } else { "target/debug/probe" };
    for state in ["cargo-built", "cargo-fresh"] {
        lab.ok(&build_from, &["build", "--here", "--", "cargo", "build", "--offline"]);
        let info = lab.ok(&a, &["artifact", "inspect", path]);
        assert!(info.contains(state), "{info}");
        lab.ok(&a, &["artifact", "verify", path]);
    }
}

#[test]
fn explicit_todo_releases_partial_work_for_the_next_wire() {
    use serde_json::json;
    let lab = Lab::new("todo-handoff");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let a = lab.wire("first");
    let b = lab.wire("next");
    lab.ok(r, &["task", "add", "Check the handoff"]);
    lab.ok(&a, &["task", "claim", "t1"]);
    assert!(!lab.xt(&b, &["task", "update", "t1", "--status", "todo"]).status.success());
    lab.ok(&a, &["task", "update", "t1", "--status", "todo", "--progress", "30", "--note", "continue later"]);
    let show = lab.ok(r, &["task", "show", "t1", "--json"]);
    let task: serde_json::Value = serde_json::from_str(&show).unwrap();
    assert_eq!(task["status"], "todo");
    assert_eq!(task["progress"], 30);
    assert_eq!(task["owner"], "");
    lab.ok(&b, &["task", "claim", "t1"]);
    let reply = mcp_calls(r, &[("task_update", json!({"id":"t1","wire":"next","status":"todo","progress":40}))]);
    assert!(!reply[0].1, "{:?}", reply);
    lab.ok(&a, &["task", "claim", "t1"]);
}

#[test]
fn mcp_plug_reports_order_warning_and_save_phases() {
    use serde_json::json;
    let lab = Lab::new("plug-timing");
    let r = &lab.repo;
    lab.ok(r, &["init", "--check", "git --version"]);
    let a = lab.wire("phase");
    fs::write(a.join("src/new"), "new").unwrap();
    lab.commit_all(&a, "addition");
    let replies = mcp_session(
        r,
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"plug","arguments":{"wire":"phase","checks":["python test.py"],"dry_run":true}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"plug","arguments":{"wire":"phase","keep_wire":true}}}),
        ],
    );
    let preview = &replies[0]["result"];
    assert!(preview.to_string().contains("self-contained") && preview.to_string().contains("stale"), "{preview}");
    let landed = &replies[1]["result"]["structuredContent"];
    assert_eq!(landed["state"], "landed", "{landed}");
    for key in ["queue_ms", "slot_wait_ms", "preparation_ms", "checks_ms", "save_ms", "advance_ms"] {
        assert!(landed["phases"][key].is_u64(), "{key} {landed}");
    }
}

#[test]
fn mcp_background_wire_keeps_reads_live_and_returns_original_result() {
    use serde_json::json;
    let lab = Lab::new("mcpjobs");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let call = |id, name: &str, args| json!({"jsonrpc":"2.0","method":"tools/call","id":id,"params":{"name":name,"arguments":args}});
    let results = mcp_session(
        r,
        &[
            call(
                1,
                "wire_new",
                json!({"name":"future","description":"Run the wire creation asynchronously and preserve session identity","background":true,"session":"earlier"}),
            ),
            call(2, "task_list", json!({})),
            call(3, "job", json!({"job_id":"j1","wait_ms":30000})),
            call(4, "job", json!({"job_id":"j1"})),
        ],
    );
    let start = &results[0]["result"]["structuredContent"];
    assert_eq!(start["state"], "running", "{start}");
    assert_eq!(start["job_id"], "j1");
    assert_eq!(results[1]["result"]["isError"], false);
    let done = &results[2]["result"];
    assert_eq!(done["isError"], false, "{done}");
    assert!(done["structuredContent"]["path"].is_string(), "{done}");
    assert_eq!(done, &results[3]["result"]);
}

#[test]
fn mcp_cli_parity_runs_queued_commands_and_guards_scope() {
    use serde_json::json;
    let lab = Lab::new("mcpcli");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let a = lab.wire("chosen");
    let replies = mcp_calls(
        r,
        &[
            (
                "build",
                json!({"wire":"chosen","exclusive":true,"here":true,"command":["git","rev-parse","--show-toplevel"]}),
            ),
            ("lock", json!({"name":"test","command":["git","--version"]})),
            ("xt_cli", json!({"args":["init","--show"]})),
            ("wire_list", json!({"json":true})),
            ("plug_queue", json!({})),
            ("xt_cli", json!({"args":["build","--repo","somewhere","--","git","--version"]})),
            ("xt_cli", json!({"args":["feedback","list"]})),
            ("xt_cli", json!({"args":["mcp"]})),
            ("xt_cli", json!({"args":["init","--feedback","on"]})),
            ("build", json!({"command":["git","nonsense"]})),
            ("task_show", json!({"id":"t1","unknown":true})),
        ],
    );
    for (i, (text, failed)) in replies.iter().enumerate() {
        assert_eq!(*failed, i >= 5, "{i} {text}");
    }
    // Git expands Windows 8.3 names in the runner's TEMP path.
    let printed = replies[0].0.lines().next().unwrap();
    assert_eq!(fs::canonicalize(printed).unwrap(), fs::canonicalize(&a).unwrap());
    assert!(replies[1].0.contains("git version"));
    assert!(replies[3].0.contains("chosen"));
}

#[test]
fn mcp_seed_group_previews_and_appends_only_with_owner() {
    use serde_json::json;
    let lab = Lab::new("seed-edit");
    let r = &lab.repo;
    lab.ok(r, &["init", "--add-seed", "old", "--seed-group", "fps=old"]);
    let event = |dry| json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"seed_group","arguments":{"group":"fps","paths":["two","one","two"],"dry_run":dry}}});
    let results = mcp_session(r, &[event(true), event(false)]);
    let preview = &results[0]["result"]["structuredContent"];
    assert_eq!(preview["before"], json!(["old"]), "{results:?}");
    assert_eq!(preview["after"], json!(["old", "one", "two"]));
    assert_eq!(results[1]["result"]["isError"], true);
    let config = r.join(".git/crosstalk/config.json");
    assert!(!fs::read_to_string(&config).unwrap().contains("\"two\""));
    let mut child = Command::new(env!("CARGO_BIN_EXE_xt"))
        .arg("mcp")
        .env("XT_OWNER", "1")
        .current_dir(r)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    writeln!(child.stdin.take().unwrap(), "{}", event(false)).unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let cfg: serde_json::Value = serde_json::from_slice(&fs::read(config).unwrap()).unwrap();
    assert_eq!(cfg["seed_groups"]["fps"], preview["after"]);
    assert_eq!(cfg["seed"].as_array().unwrap().len(), 3);
}

#[test]
fn windows_build_hints_name_stale_siblings_and_live_target_processes() {
    if !cfg!(windows) {
        return;
    }
    let lab = Lab::new("exe-hints");
    let r = &lab.repo;
    fs::write(r.join(".gitignore"), "target/\n").unwrap();
    lab.commit_all(r, "ignore outputs");
    lab.ok(r, &["init"]);
    let a = lab.wire("programs");
    let dir = a.join("target/fast");
    fs::create_dir_all(&dir).unwrap();
    let old = fs::File::create(dir.join("demo-runner.exe")).unwrap();
    old.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(172800)).unwrap();
    drop(old);
    let built = lab.xt(
        &a,
        &["build", "--here", "--take", "target/fast/demo.exe", "--", "cmd", "/C", "echo new>target\\fast\\demo.exe"],
    );
    assert!(
        built.status.success() && text(&built).contains("demo-runner.exe") && text(&built).contains("stale sibling"),
        "{}",
        text(&built)
    );
    assert!(text(&built).contains("--take succeeded"), "{}", text(&built));
    let busy = dir.join("busy.exe");
    fs::copy(PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/ping.exe"), &busy).unwrap();
    let mut running =
        Command::new(&busy).args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
    let failed = lab.xt(&a, &["build", "--here", "--", "cargo", "build", "--offline", "--target-dir", "target"]);
    let _ = running.kill();
    let _ = running.wait();
    assert!(
        !failed.status.success()
            && text(&failed).contains("busy.exe")
            && text(&failed).contains(&running.id().to_string())
            && text(&failed).contains("--take"),
        "{}",
        text(&failed)
    );
}

#[cfg(windows)]
#[test]
fn mcp_can_read_tasks_while_a_slow_command_runs_and_retrieve_failure() {
    use serde_json::json;
    let lab = Lab::new("job-failure");
    lab.ok(&lab.repo, &["init"]);
    let calls = mcp_calls(
        &lab.repo,
        &[
            (
                "lock",
                json!({"name":"slow","command":["cmd","/C","ping -n 5 127.0.0.1 >nul & exit /b 7"],"background":true}),
            ),
            ("task_list", json!({})),
            ("job", json!({"job_id":"j1"})),
            ("job", json!({"job_id":"j1","wait_ms":30000})),
        ],
    );
    assert!(!calls[0].1 && !calls[1].1 && calls[2].0.contains("Poll job") && calls[3].1, "{calls:?}");
}

#[test]
fn mcp_reconnect_reports_original_commit_even_after_wire_removal() {
    use serde_json::json;
    let lab = Lab::new("mcp-health");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let a = lab.wire("submitted");
    fs::write(a.join("change"), "stuff").unwrap();
    lab.commit_all(&a, "new");
    let head = lab.git(&a, &["rev-parse", "HEAD"]);
    let probe = || {
        mcp_session(
            r,
            &[
                json!({"jsonrpc":"2.0","method":"ping","id":1}),
                json!({"jsonrpc":"2.0","method":"tools/call","id":2,"params":{"name":"health","arguments":{"wire":"submitted","head":head}}}),
            ],
        )
    };
    let before = probe();
    assert_eq!(before[0]["result"], json!({}));
    assert_eq!(before[1]["result"]["structuredContent"]["trunk_contains_head"], false);
    lab.ok(&a, &["plug", "--keep-wire"]);
    lab.ok(r, &["wire", "drop", "submitted"]);
    let after = probe();
    let info = &after[1]["result"]["structuredContent"];
    assert_eq!(info["trunk_contains_head"], true, "{info}");
    assert_eq!(info["wire_present"], false);
    assert_eq!(info["last_plug"]["state"], "landed");
    assert!(info["queue"].as_array().unwrap().is_empty());
    assert!(info["recovery"].as_str().unwrap().contains("retry"));
}

#[test]
fn storage_gc_previews_idle_cargo_without_touching_unknown_files() {
    let lab = Lab::new("storage-plan");
    let r = &lab.repo;
    lab.ok(r, &["init", "--build-slots", "1"]);
    let a = lab.wire("use-cache");
    lab.ok(&a, &["build", "--warm", "--", "git", "--version"]);
    let xt = lab.root.join("repo/.git/crosstalk");
    let config: serde_json::Value = serde_json::from_slice(&fs::read(xt.join("config.json")).unwrap()).unwrap();
    let slots = PathBuf::from(config["xt_dir"].as_str().unwrap()).join("slots");
    let profile = slots.join("0/target/debug");
    for d in ["deps", "incremental", ".fingerprint"] {
        fs::create_dir_all(profile.join(d)).unwrap();
    }
    let cache = profile.join("deps/libtest-0123456789abcdef.rlib");
    fs::write(&cache, vec![9; 8192]).unwrap();
    fs::File::options().write(true).open(&cache).unwrap().sync_all().unwrap();
    let precious = profile.join("deps/notes.txt");
    fs::write(&precious, "mine").unwrap();
    fs::create_dir_all(slots.join("9/target/debug/deps")).unwrap();
    let unknown = slots.join("9/target/debug/deps/libabc-0123456789abcdef.rlib");
    fs::write(&unknown, "unmanaged").unwrap();
    lab.ok(r, &["init", "--single-target", "on"]);
    assert!(lab.ok(r, &["init", "--show"]).contains("--single-target on"));
    let plan = lab.ok(r, &["gc", "--dry-run", "--reclaim", "--json"]);
    let value: serde_json::Value = serde_json::from_str(&plan).unwrap();
    assert!(value["estimated_bytes"].as_u64().unwrap() >= 8192, "{plan}");
    assert!(cache.exists());
    let lock = fs::OpenOptions::new().write(true).open(xt.join("slots/0.lock")).unwrap();
    lock.lock().unwrap();
    lab.ok(r, &["gc", "--reclaim"]);
    assert!(cache.exists());
    drop(lock);
    lab.ok(r, &["gc", "--reclaim"]);
    assert!(!cache.exists());
    assert!(precious.exists() && unknown.exists());
    fs::write(&cache, vec![9; 8192]).unwrap();
    fs::File::options().write(true).open(&cache).unwrap().sync_all().unwrap();
    lab.ok(r, &["gc", "--dry-run"]);
    assert!(cache.exists());
    lab.ok(r, &["gc"]);
    assert!(!cache.exists());
    assert!(precious.exists() && unknown.exists());
}

#[test]
fn standalone_cargo_peaks_do_not_block_independent_checks_in_a_single_gate() {
    use sha2::{Digest, Sha256};
    let lab = Lab::new("gate-growth");
    let r = &lab.repo;
    lab.ok(r, &["init", "--check", "cargo test --profile fast --help",
        "--check", "cargo test --profile fast --offline --help", "--storage-limit-gb", "6"]);
    let a = lab.wire("gate-growth");
    fs::write(a.join("edit.txt"), "checked").unwrap();
    lab.commit_all(&a, "edit");
    let ledger = r.join(".git/crosstalk/growth.json");
    let family = format!("{:x}", Sha256::digest(b"family/test/fast"));
    let prior = serde_json::json!({"samples": [[&family[..16], 14u64 << 30]], "active": []});
    fs::write(&ledger, serde_json::to_vec(&prior).unwrap()).unwrap();
    lab.ok(&a, &["plug", "--keep-wire"]);
    let after: serde_json::Value = serde_json::from_slice(&fs::read(ledger).unwrap()).unwrap();
    assert_eq!(after["samples"], prior["samples"]);
    let samples = after["checks"].as_array().unwrap();
    assert_eq!(samples.len(), 2);
    assert!(samples.iter().all(|s| s["suite"] == "Gate" && s["retained"].as_u64() <= s["peak"].as_u64()));
}

#[test]
fn storage_admission_reserves_capacity_and_explains_recovery() {
    let lab = Lab::new("storage-limit");
    let r = &lab.repo;
    lab.ok(r, &["init", "--storage-limit-gb", "1", "--slot-limit-gb", "3"]);
    let setup = lab.ok(r, &["init", "--show"]);
    assert!(setup.contains("--storage-limit-gb 1") && setup.contains("--slot-limit-gb 3"), "{setup}");
    let a = lab.wire("test-limit");
    let out = lab.xt(&a, &["build", "--warm", "--", "git", "--version"]);
    assert!(
        !out.status.success() && text(&out).contains("storage limit") && text(&out).contains("gc --dry-run"),
        "{}",
        text(&out)
    );
    lab.ok(r, &["init", "--storage-limit-gb", "0"]);
    lab.ok(&a, &["build", "--warm", "--", "git", "--version"]);
}

#[test]
fn purge_demands_a_person_preserves_open_wires_and_reports_cache_scope() {
    let lab = Lab::new("purge");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let a = lab.wire("landed");
    fs::write(a.join("new"), "written").unwrap();
    lab.commit_all(&a, "work");
    lab.ok(&a, &["plug", "--keep-wire"]);
    let b = lab.wire("in-progress");
    fs::write(b.join("edited"), "unfinished").unwrap();
    let fresh = lab.wire("fresh");
    let cache = lab.root.join("repo.xt/cache/rust");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("cache"), "kept").unwrap();
    let plan = lab.ok(r, &["purge", "--dry-run", "--json"]);
    let info: serde_json::Value = serde_json::from_str(&plan).unwrap();
    assert_eq!(info["landed"], serde_json::json!(["landed"]), "{plan}");
    assert!(plan.contains("Rust compile cache") && plan.contains("in-progress") && plan.contains("fresh"));
    let locked = lab.xt(r, &["purge"]);
    assert!(!locked.status.success() && text(&locked).contains("terminal"), "{}", text(&locked));
    let mcp = mcp_calls(r, &[("xt_cli", serde_json::json!({"args":["purge"]}))]);
    assert!(mcp[0].1 && mcp[0].0.contains("human"), "{mcp:?}");
    assert!(cache.join("cache").exists() && a.exists() && b.join("edited").exists() && fresh.exists());
    fs::write(a.join("later"), "new edits").unwrap();
    assert!(serde_json::from_str::<serde_json::Value>(&lab.ok(r, &["purge", "--dry-run", "--json"])).unwrap()
        ["landed"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn managed_build_scratch_registers_preserves_and_reports_disconnected_output() {
    let lab = Lab::new("scratch-out");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let a = lab.wire("jobs");
    let mut cmd = vec!["build", "--here", "--scratch", "proof", "--"];
    if cfg!(windows) {
        cmd.extend(["cmd", "/C", "echo ok>%XT_SCRATCH%\\report.txt"])
    } else {
        cmd.extend(["sh", "-c", "echo ok >$XT_SCRATCH/report.txt"])
    }
    lab.ok(&a, &cmd);
    let scratch = lab.ok(&a, &["scratch", "list"]);
    assert!(scratch.contains("proof"), "{scratch}");
    let plan = lab.ok(r, &["gc", "--dry-run", "--json"]);
    assert!(plan.contains("proof"), "{plan}");
    assert!(!lab.xt(&a, &["build", "--scratch", "../bad", "--", "git", "--version"]).status.success());
    assert!(!lab.xt(&a, &["build", "--here", "--", "git", "--version", "C:/xt-offload/temp"]).status.success());
    lab.ok(r, &["wire", "drop", "jobs", "--scratch", "keep"]);
    let list = lab.ok(r, &["scratch", "list"]);
    assert!(list.contains("proof") && list.contains("retained"), "{list}");
}

#[test]
fn storage_protects_fresh_wires_and_exclusive_timings() {
    let lab = Lab::new("storage-exclusive");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let a = lab.wire("untouched");
    let barrier = r.join(".git/crosstalk/slots/barrier.lock");
    let lock = fs::File::options().read(true).write(true).open(&barrier).unwrap();
    lock.lock().unwrap();
    for args in [vec!["gc", "--dry-run"], vec!["gc", "--reclaim"], vec!["purge", "--dry-run"]] {
        let out = lab.xt(r, &args);
        assert!(!out.status.success() && text(&out).contains("exclusive"), "{}", text(&out));
    }
    drop(lock);
    lab.ok(r, &["gc", "--landed"]);
    assert!(a.join(".git").exists(), "a clean wire at trunk has no landing");
    let instructions = lab.ok(r, &["agents", "instructions"]);
    assert!(
        instructions.contains("XT_SCRATCH")
            && instructions.contains("human-only")
            && instructions.contains("gc --dry-run")
    );
}

/// An MCP server that a test talks to message by message, so that it can
/// close a stream or stop the server in between.
struct Server {
    child: std::process::Child,
    input: Option<std::process::ChildStdin>,
    output: std::io::BufReader<std::process::ChildStdout>,
    next: u64,
}

impl Server {
    fn start(cwd: &Path) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_xt"))
            .current_dir(cwd)
            .arg("mcp")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The host is not reading what the server says beside its replies.
        drop(child.stderr.take());
        let output = std::io::BufReader::new(child.stdout.take().unwrap());
        Server { input: child.stdin.take(), child, output, next: 0 }
    }

    fn raw(&mut self, line: &[u8]) {
        use std::io::Write;
        let input = self.input.as_mut().unwrap();
        input.write_all(line).unwrap();
        input.write_all(b"\n").unwrap();
    }

    fn reply(&mut self) -> serde_json::Value {
        use std::io::BufRead;
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        assert!(!line.is_empty(), "the server closed the connection: {:?}", self.child.try_wait());
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, name: &str, args: serde_json::Value) -> serde_json::Value {
        self.next += 1;
        let message = serde_json::json!({"jsonrpc":"2.0","id":self.next,"method":"tools/call","params":{"name":name,"arguments":args}});
        self.raw(message.to_string().as_bytes());
        self.reply()["result"].clone()
    }

    fn close(mut self) {
        drop(self.input.take());
        assert!(self.child.wait().unwrap().success());
    }

    /// As some hosts end a server: with every process below it.
    #[cfg(windows)]
    fn kill(mut self) {
        let killed = Command::new("taskkill").args(["/F", "/T", "/PID", &self.child.id().to_string()]).output().unwrap();
        assert!(killed.status.success(), "{}", text(&killed));
        self.child.wait().unwrap();
    }
}

fn server_logs(repo: &Path) -> Vec<String> {
    let mut paths: Vec<PathBuf> =
        fs::read_dir(repo.join(".git/crosstalk/mcp")).unwrap().flatten().map(|e| e.path()).collect();
    paths.sort();
    paths.iter().map(|p| fs::read_to_string(p).unwrap()).collect()
}

#[test]
fn mcp_survives_a_closed_error_stream_and_a_broken_message() {
    use serde_json::json;
    let lab = Lab::new("mcp-survives");
    let r = &lab.repo;
    lab.ok(r, &["init", "--check", "git --version"]);
    let a = lab.wire("steady");
    fs::write(a.join("src/new"), "new").unwrap();
    lab.commit_all(&a, "addition");

    let mut server = Server::start(r);
    // A plug says each of its stages, and there is nobody to hear them.
    let landed = server.call("plug", json!({"wire":"steady","keep_wire":true}));
    assert_eq!(landed["structuredContent"]["state"], "landed", "{landed}");
    server.raw(b"{\"jsonrpc\":\"2.0\",\"id\":70,\"method\":\"tools/call\",\"params\":{\"name\":\"\xff\"}}");
    let broken = server.reply();
    assert!(broken["id"] == 70 && broken["error"]["code"] == -32700, "{broken}");
    server.raw(b"\xff\xfe not a message");
    let health = server.call("health", json!({}));
    let log = health["structuredContent"]["server"]["log"].as_str().unwrap().to_string();
    server.close();

    let said = fs::read_to_string(log).unwrap();
    for part in ["started: xt ", "call: plug", "plug steady: ", "done: plug ok", "not JSON", "ended: the client closed"] {
        assert!(said.contains(part), "{part}: {said}");
    }

    // The command itself, with its error stream closed.
    fs::write(a.join("src/newer"), "newer").unwrap();
    lab.commit_all(&a, "more");
    let mut plug = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&a)
        .args(["plug", "--keep-wire"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(plug.stderr.take());
    assert_eq!(plug.wait().unwrap().code(), Some(0));
    assert!(r.join("src/newer").exists() || lab.git(r, &["ls-tree", "main", "src/newer"]).contains("newer"));
}

#[cfg(windows)]
#[test]
fn a_background_plug_outlives_its_server_and_any_connection_reads_its_result() {
    use serde_json::json;
    let lab = Lab::new("job-outlives");
    let r = &lab.repo;
    lab.ok(r, &["init", "--check", "ping -n 6 127.0.0.1"]);
    let a = lab.wire("lasting");
    fs::write(a.join("src/new"), "new").unwrap();
    lab.commit_all(&a, "addition");

    let mut server = Server::start(r);
    let started = server.call("plug", json!({"wire":"lasting","keep_wire":true,"background":true}));
    let started = &started["structuredContent"];
    assert!(started["state"] == "running" && started["job_id"] == "j1" && started["wire"] == "lasting", "{started}");
    // Cargo holds what it runs in a job of its own, so the answer depends on what runs this test.
    assert!(server.call("health", json!({}))["structuredContent"]["server"]["jobs_outlive_connection"].is_boolean());
    // Until its checks run, so that stopping the server would have cost the plug.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let now = server.call("job", json!({"job_id":"j1","wait_ms":200}));
        let now = &now["structuredContent"];
        assert_eq!(now["state"], "running", "{now}");
        if now["stage"].as_str().unwrap().contains("check") {
            assert!(now["elapsed_s"].is_u64() && now["path"].as_str().unwrap().contains("lasting"), "{now}");
            assert_eq!(now["queue_position"], 1, "{now}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{now}");
    }
    server.kill();
    assert!(!server_logs(r)[0].contains("ended"), "a server that was stopped says no reason");

    let mut again = Server::start(r);
    let jobs = again.call("job", json!({}));
    assert_eq!(jobs["structuredContent"]["jobs"][0]["job_id"], "j1", "{jobs}");
    let done = again.call("job", json!({"job_id":"j1","wait_ms":60000}));
    assert_eq!(done["structuredContent"]["state"], "landed", "{done}");
    let gone = again.call("job", json!({"job_id":"../wires/lasting"}));
    assert_eq!(gone["isError"], true, "{gone}");
    again.close();
    assert!(lab.git(r, &["ls-tree", "main", "src/new"]).contains("new"));
    let shown = lab.ok(r, &["job", "j1"]);
    assert!(shown.contains("j1 plug of wire lasting: finished"), "{shown}");
    assert!(lab.ok(r, &["job"]).contains("j1 plug"));
}

#[cfg(windows)]
#[test]
fn a_job_whose_process_was_stopped_says_so() {
    use serde_json::json;
    let lab = Lab::new("job-lost");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let mut server = Server::start(r);
    server.call("lock", json!({"name":"slow","command":["ping","-n","60","127.0.0.1"],"background":true}));
    let record = r.join(".git/crosstalk/jobs/j1.json");
    let mut pid = None;
    for _ in 0..200 {
        let job: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap_or_default()).unwrap_or_default();
        pid = job["pid"].as_u64();
        if pid.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let killed = Command::new("taskkill").args(["/F", "/PID", &pid.unwrap().to_string()]).output().unwrap();
    assert!(killed.status.success(), "{}", text(&killed));
    let lost = server.call("job", json!({"job_id":"j1","wait_ms":20000}));
    assert!(lost["isError"] == true && lost["structuredContent"]["state"] == "interrupted", "{lost}");
    assert!(lost["structuredContent"]["recovery"].is_string(), "{lost}");
    server.close();
    assert_eq!(lab.xt(r, &["job", "j1"]).status.code(), Some(1));
}

#[cfg(windows)]
#[test]
fn a_removal_that_waits_keeps_the_choices_it_was_given() {
    use serde_json::json;
    let lab = Lab::new("whenfree-choices");
    let r = &lab.repo;
    lab.ok(r, &["init"]);
    let with_scratch = |name: &str| {
        let wire = lab.wire(name);
        let runs = lab.root.join(format!("{name}-runs"));
        fs::create_dir_all(&runs).unwrap();
        fs::write(runs.join("shot.png"), "pixels").unwrap();
        lab.ok(r, &["scratch", "add", runs.to_str().unwrap(), "--wire", name]);
        (wire, runs)
    };
    let (wire, runs) = with_scratch("alpha");
    let mut holder =
        Command::new("ping").args(["-n", "120", "127.0.0.1"]).current_dir(&wire).stdout(Stdio::null()).spawn().unwrap();
    // Nobody can be asked later, so it asks now.
    let refused = lab.xt(r, &["wire", "drop", "alpha", "--when-free"]);
    assert!(!refused.status.success() && text(&refused).contains("--scratch delete"), "{}", text(&refused));
    let record = r.join(".git/crosstalk/wires/alpha.json");
    assert!(!fs::read_to_string(&record).unwrap().contains("remove_when_free"));
    let reply = {
        let mut server = Server::start(r);
        let reply = server.call("wire_drop", json!({"name":"alpha","when_free":true,"scratch":"delete"}));
        server.close();
        reply
    };
    assert_eq!(reply["structuredContent"]["state"], "queued", "{reply}");
    assert!(reply["content"][0]["text"].as_str().unwrap().contains("scratch folders are deleted"), "{reply}");
    assert!(wire.exists() && runs.exists());
    holder.kill().unwrap();
    holder.wait().unwrap();
    for _ in 0..240 {
        if !record.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert!(!record.exists() && !wire.exists() && !runs.exists(), "the wire and its scratch are gone");

    // Kept with a wire that has gone, then deleted by name.
    let (wire, runs) = with_scratch("beta");
    let said = lab.ok(r, &["--json", "wire", "drop", "beta", "--when-free", "--scratch", "keep"]);
    let said: serde_json::Value = serde_json::from_str(&said).unwrap();
    assert_eq!(said[0]["state"], "removed", "{said}");
    assert!(!wire.exists() && runs.join("shot.png").exists());
    let path = runs.to_str().unwrap();
    assert!(lab.ok(r, &["scratch", "list"]).contains("beta (retained)"));
    let plan = lab.ok(r, &["scratch", "remove", path, "--delete", "--dry-run"]);
    assert!(plan.contains("Would delete") && runs.exists(), "{plan}");
    let other = lab.root.join("unrelated");
    fs::create_dir_all(&other).unwrap();
    let stranger = lab.xt(r, &["scratch", "remove", other.to_str().unwrap(), "--delete"]);
    assert!(!stranger.status.success() && other.exists(), "{}", text(&stranger));
    let done = lab.ok(r, &["scratch", "remove", path, "--delete"]);
    assert!(done.contains("Deleted") && !runs.exists(), "{done}");
    assert!(!lab.ok(r, &["scratch", "list"]).contains("beta"));
}

#[cfg(windows)]
#[test]
fn a_take_over_a_running_program_leaves_nothing_beside_it() {
    let lab = Lab::new("take-running");
    let r = &lab.repo;
    fs::write(r.join(".gitignore"), "out/\nbuilt/\n").unwrap();
    lab.commit_all(r, "ignore outputs");
    lab.ok(r, &["init"]);
    let a = lab.wire("shipping");
    let ping = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/ping.exe");
    fs::create_dir_all(a.join("out")).unwrap();
    fs::create_dir_all(a.join("built")).unwrap();
    fs::copy(&ping, a.join("out/demo.exe")).unwrap();
    let mut running =
        Command::new(a.join("out/demo.exe")).args(["-n", "120", "127.0.0.1"]).stdout(Stdio::null()).spawn().unwrap();
    let take = |word: &str| {
        let write = format!("echo {word}>built\\demo.exe");
        lab.ok(&a, &["build", "--here", "--take", "built/demo.exe=out/demo.exe", "--", "cmd", "/C", &write]);
        let names: Vec<_> = fs::read_dir(a.join("out")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, ["demo.exe"], "only the program is in the folder that is shipped");
        assert!(fs::read_to_string(a.join("out/demo.exe")).unwrap().starts_with(word));
    };
    take("first");
    let staging = lab.root.join("repo.xt/take");
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 1, "the program that runs keeps its file, out of the way");
    running.kill().unwrap();
    running.wait().unwrap();
    take("second");
    assert_eq!(fs::read_dir(&staging).unwrap().count(), 0, "and a later build clears it");
}

/// The saved output of the gate lane.
fn lane_gold(lab: &Lab) -> PathBuf {
    let gold = lab.root.join("repo.xt").join("gold").join("cargo");
    let mut all: Vec<PathBuf> = fs::read_dir(&gold).unwrap().flatten().map(|e| e.path()).collect();
    assert_eq!(all.len(), 1, "one saved output and nothing beside it: {all:?}");
    all.pop().unwrap()
}

#[test]
fn a_landing_saves_only_the_build_output_that_changed() {
    let lab = Lab::new("save-changes");
    fs::write(lab.repo.join("Cargo.lock"), "version = 3\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n").unwrap();
    fs::write(lab.repo.join(".gitignore"), "target/\n").unwrap();
    // Stands in for a build: a large part that stays, a file for each run.
    fs::write(
        lab.repo.join("build.py"),
        "import os,time\nos.makedirs('target/debug/deps',exist_ok=True)\n\
         for i in range(60):\n p=f'target/debug/deps/lib{i}'\n if not os.path.exists(p): open(p,'w').write('same')\n\
         old=[f for f in os.listdir('target/debug') if f.startswith('run')]\n\
         [os.remove('target/debug/'+f) for f in old]\nopen(f'target/debug/run{time.time_ns()}','w').write('x')\n",
    )
    .unwrap();
    lab.commit_all(&lab.repo, "a workspace");
    lab.ok(&lab.repo, &["init", "--check", "python build.py"]);
    let wire = lab.wire("one");
    let plug = |text: &str| -> serde_json::Value {
        append(&wire.join("src").join("lib.txt"), text).unwrap();
        lab.commit_all(&wire, text.trim());
        serde_json::from_str(&lab.ok(&wire, &["plug", "--json", "--keep-wire"])).unwrap()
    };
    let runs = |dir: &Path| fs::read_dir(dir.join("debug")).unwrap().flatten().filter(|e| e.file_type().unwrap().is_file()).count();

    let first = plug("two\n");
    assert_eq!((&first["phases"]["saved_files"], &first["phases"]["saved_unchanged"]), (&61.into(), &0.into()), "{first}");
    let second = plug("three\n");
    assert_eq!((&second["phases"]["saved_files"], &second["phases"]["saved_unchanged"]), (&1.into(), &60.into()), "{second}");
    let gold = lane_gold(&lab);
    assert_eq!(runs(&gold), 1, "the file of the run before is gone from the saved output");
    assert_eq!(fs::read_to_string(gold.join("xt-built-from.txt")).unwrap(), second["commit"].as_str().unwrap());

    // Left half done, as when the machine stops: no wire takes it, and the
    // next landing saves it whole.
    fs::write(gold.join("xt-updating.txt"), "").unwrap();
    fs::remove_file(gold.join("debug").join("deps").join("lib7")).unwrap();
    assert!(!lab.wire("cold").join("target").exists(), "half a build output is not given to a wire");
    let third = plug("four\n");
    assert_eq!(third["phases"]["saved_files"], 61, "{third}");
    let gold = lane_gold(&lab);
    assert!(!gold.join("xt-updating.txt").exists() && gold.join("debug/deps/lib7").is_file());
    let warm = lab.wire("warm").join("target");
    assert!(warm.join("debug/deps/lib7").is_file() && !warm.join("xt-built-at.txt").exists());

    // While a new wire copies it, a landing neither waits long nor saves.
    let locks = lab.repo.join(".git/crosstalk/locks");
    let lock = locks.join(format!("gold-{}.lock", gold.file_name().unwrap().to_str().unwrap()));
    let copying = fs::OpenOptions::new().write(true).open(lock).unwrap();
    copying.lock_shared().unwrap();
    let fourth = plug("five\n");
    assert_eq!((&fourth["state"], &fourth["phases"]["saved_files"]), (&"landed".into(), &0.into()), "{fourth}");
    assert_eq!(fs::read_to_string(gold.join("xt-built-from.txt")).unwrap(), third["commit"].as_str().unwrap());
    drop(copying);
    assert_eq!(plug("six\n")["phases"]["saved_unchanged"], 60);
}

#[test]
fn a_dry_run_says_what_the_main_folders_own_edits_mean() {
    let lab = Lab::new("dry-main");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    fs::write(wire.join("src/lib.txt"), "lib from the wire\n").unwrap();
    fs::write(wire.join("src/other.txt"), "other from the wire\n").unwrap();
    lab.commit_all(&wire, "change both");
    let clean = lab.ok(&wire, &["plug", "--dry-run"]);
    assert!(!clean.to_lowercase().contains("main folder"), "nothing to say, nothing said: {clean}");

    fs::write(lab.repo.join("src/lib.txt"), "somebody's own edit\n").unwrap();
    fs::write(lab.repo.join("src/other.txt"), "other from the wire\n").unwrap();
    fs::write(lab.repo.join("README.md"), "an edit no landing touches\n").unwrap();
    let out = lab.ok(&wire, &["plug", "--dry-run"]);
    assert!(out.contains("MAIN FOLDER: 1 file(s)") && out.contains("uncommitted edits there: `src/lib.txt`"), "{out}");
    assert!(out.contains("taken as they are: `src/other.txt`") && !out.contains("README.md"), "{out}");
    // And the landing does what was said.
    let landed = lab.ok(&wire, &["plug", "--keep-wire"]);
    assert!(landed.contains("Landed") && landed.contains("not updated"), "{landed}");
}

#[test]
fn work_that_trunk_already_has_is_named() {
    let lab = Lab::new("already");
    lab.ok(&lab.repo, &["init"]);
    let (old, carrier) = (lab.wire("old"), lab.wire("carrier"));
    // Left uncommitted in one wire, carried over by hand and landed from another.
    for wire in [&old, &carrier] {
        fs::write(wire.join("src/lib.txt"), "finished work\n").unwrap();
        fs::write(wire.join("src/new.txt"), "a new file\n").unwrap();
    }
    fs::write(old.join("src/other.txt"), "still only here\n").unwrap();
    lab.commit_all(&carrier, "carry it over");
    lab.ok(&carrier, &["plug", "--keep-wire"]);

    let refused = lab.xt(&old, &["sync"]);
    let said = text(&refused);
    assert!(!refused.status.success() && said.contains("the merge was refused"), "{said}");
    assert!(said.contains("Already on trunk just as they are here: 2 of the 3 file(s)"), "{said}");
    assert!(said.contains("(Plug wire carrier)") && said.contains("still this wire's: `src/other.txt`"), "{said}");

    // All of it: nothing is left to land.
    lab.git(&old, &["checkout", "--", "src/other.txt"]);
    lab.commit_all(&old, "the same work, committed late");
    let dry = lab.ok(&old, &["plug", "--dry-run"]);
    assert!(dry.contains("ALREADY ON TRUNK"), "{dry}");
    let synced = lab.ok(&old, &["sync"]);
    assert!(synced.contains("Merged trunk") && synced.contains("ALREADY ON TRUNK: all 2 file(s)"), "{synced}");
    assert!(!lab.ok(&old, &["sync"]).contains("ALREADY"), "said once");
}

#[test]
fn sync_names_ignored_output_older_than_what_it_merged() {
    let lab = Lab::new("stale-dist");
    fs::write(lab.repo.join(".gitignore"), "dist/\n").unwrap();
    fs::create_dir_all(lab.repo.join("web/client")).unwrap();
    fs::write(lab.repo.join("web/client/app.ts"), "one\n").unwrap();
    lab.commit_all(&lab.repo, "a client");
    lab.ok(&lab.repo, &["init"]);
    let (user, author) = (lab.wire("user"), lab.wire("author"));
    lab.ok(&user, &["own", "web", "docs"]);
    for dir in ["web/dist", "docs/dist"] {
        fs::create_dir_all(user.join(dir)).unwrap();
        fs::write(user.join(dir).join("bundle.js"), "built from one\n").unwrap();
    }
    fs::write(author.join("web/client/app.ts"), "two\n").unwrap();
    lab.commit_all(&author, "a newer client");
    lab.ok(&author, &["plug", "--keep-wire"]);
    let out = lab.ok(&user, &["sync"]);
    assert!(out.contains("still the old ones: `web/dist`"), "{out}");
    assert!(!out.contains("docs/dist"), "nothing beside that one changed: {out}");
}

#[test]
fn own_like_makes_what_a_landing_changed_writable_again() {
    let lab = Lab::new("own-like");
    lab.ok(&lab.repo, &["init"]);
    let first = lab.wire("generator");
    fs::write(first.join("docs/d0.md"), "generated 1\n").unwrap();
    fs::write(first.join("docs/guide/g0.md"), "generated 1\n").unwrap();
    lab.commit_all(&first, "generated pages");
    lab.ok(&first, &["plug"]);
    let commit = lab.git(&lab.repo, &["rev-parse", "HEAD"]);
    for (name, like) in [("by-wire", "generator"), ("by-commit", commit.as_str())] {
        let wire = lab.wire(name);
        lab.ok(&wire, &["own", "--like", like]);
        fs::write(wire.join("docs/d0.md"), "generated 2\n").unwrap();
        fs::write(wire.join("docs/guide/g0.md"), "generated 2\n").unwrap();
        assert_eq!(lab.git(&wire, &["diff", "--name-only"]), "docs/d0.md\ndocs/guide/g0.md");
    }
    let wrong = lab.xt(&lab.repo.join(".claude/worktrees/by-wire"), &["own", "--like", "nobody"]);
    assert!(!wrong.status.success() && text(&wrong).contains("no landing on record"), "{}", text(&wrong));
}

#[test]
fn a_build_can_be_lent_ignored_files_for_one_run() {
    let lab = Lab::new("build-with");
    fs::write(lab.repo.join(".gitignore"), "oracle/\nonly-main.bin\n").unwrap();
    lab.commit_all(&lab.repo, "ignore the references");
    lab.ok(&lab.repo, &["init", "--warm-builds", "on"]);
    fs::write(lab.repo.join("only-main.bin"), "from main\n").unwrap();
    let wire = lab.wire("alpha");
    fs::create_dir_all(wire.join("oracle/deep")).unwrap();
    fs::write(wire.join("oracle/deep/a.txt"), "reference\n").unwrap();
    let there = if cfg!(windows) {
        ["cmd", "/c", "if exist oracle\\deep\\a.txt (if exist only-main.bin (exit 0) else (exit 3)) else (exit 2)"]
    } else {
        ["sh", "-c", "test -f oracle/deep/a.txt || exit 2; test -f only-main.bin || exit 3"]
    };
    let run = |with: &[&str]| {
        let mut args = vec!["build", "--warm"];
        args.extend(with.iter().flat_map(|w| ["--with", *w]));
        args.push("--");
        args.extend(there);
        lab.xt(&wire, &args)
    };
    let lent = run(&["oracle", "only-main.bin"]);
    assert!(lent.status.success(), "{}", text(&lent));
    assert!(text(&lent).contains("for this build only"), "{}", text(&lent));
    // Gone again: the next build does not find them by luck.
    assert_eq!(run(&[]).status.code(), Some(2));
    assert!(wire.join("oracle/deep/a.txt").is_file() && lab.repo.join("only-main.bin").is_file(), "the originals stay");
    for (wrong, why) in [("src/lib.txt", "Git tracks"), ("nowhere", "neither in this wire"), ("../../..", "--with")] {
        let refused = run(&[wrong]);
        assert!(!refused.status.success() && text(&refused).contains(why), "{wrong}: {}", text(&refused));
    }
}

#[test]
fn a_running_plug_stops_when_its_session_cancels_it() {
    let lab = Lab::new("cancel-running");
    let r = &lab.repo;
    let check = if cfg!(windows) { "ping -n 90 127.0.0.1" } else { "sleep 90" };
    lab.ok(r, &["init", "--check", check]);
    let a = lab.wire("a");
    fs::write(a.join("src/lib.txt"), "new\n").unwrap();
    lab.commit_all(&a, "new change");
    let before = lab.git(r, &["rev-parse", "HEAD"]);
    let began = std::time::Instant::now();
    let child = Command::new(env!("CARGO_BIN_EXE_xt"))
        .current_dir(&a)
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .args(["--session", "mine", "plug", "--keep-wire"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(wait_for(60, || lab.ok(r, &["plug", "--queue"]).contains("check 1 of 1")));
    assert!(!lab.xt(&a, &["--session", "other", "plug", "--cancel"]).status.success());
    let mine = lab.ok(&a, &["--session", "mine", "plug", "--cancel"]);
    assert!(mine.contains("Asked the running plug of a to stop"), "{mine}");
    let ended = child.wait_with_output().unwrap();
    assert!(!ended.status.success() && text(&ended).contains("plug cancelled"), "{}", text(&ended));
    assert!(began.elapsed().as_secs() < 80, "it did not wait for the check");
    assert_eq!(lab.git(r, &["rev-parse", "HEAD"]), before, "nothing landed");
    // Nothing is left that would stop the next plug.
    assert!(wait_for(20, || lab.ok(r, &["plug", "--queue"]).contains("Plug queue empty")));
    let left = fs::read_dir(r.join(".git/crosstalk/plug-line")).unwrap().flatten().count();
    assert_eq!(left, 0, "no ticket or request left behind");
}

#[test]
fn a_wire_and_the_seed_list_can_be_looked_up() {
    let lab = Lab::new("look-up");
    fs::write(lab.repo.join(".gitignore"), "assets/\n").unwrap();
    lab.commit_all(&lab.repo, "ignore assets");
    lab.ok(&lab.repo, &["init", "--seed", "assets", "--seed-group", "audio=assets"]);
    let wire = lab.wire("alpha");
    let path = lab.ok(&lab.repo, &["wire", "path", "alpha"]);
    assert!(Path::new(path.trim()).join("src/lib.txt").is_file(), "{path}");
    assert_eq!(lab.ok(&wire, &["wire", "path"]), path, "this wire's by default");
    let shown = lab.ok(&lab.repo, &["wire", "show", "alpha"]);
    assert!(shown.starts_with("Wire alpha (clean, level with trunk") && shown.contains("wire/alpha"), "{shown}");
    assert!(!shown.contains("In use"), "a new wire is not in use by nobody: {shown}");
    assert!(!lab.xt(&lab.repo, &["wire", "show", "nobody"]).status.success());
    let seeds = lab.ok(&wire, &["wire", "seed", "--list"]);
    assert!(seeds.contains("  assets\n") && seeds.contains("Group audio: assets"), "{seeds}");
}

#[test]
fn giving_a_model_for_an_inherited_session_is_pointed_out() {
    let lab = Lab::new("whoami-inherited");
    lab.ok(&lab.repo, &["init"]);
    let wire = lab.wire("alpha");
    lab.ok(&wire, &["--model", "first-model", "--session", "first", "whoami"]);
    let again = lab.xt(&wire, &["--model", "second-model", "whoami"]);
    let said = text(&again);
    assert!(said.contains("session first was recorded as model first-model and is now second-model"), "{said}");
    let own = lab.xt(&wire, &["--model", "third-model", "--session", "third", "whoami"]);
    assert!(!text(&own).contains("was recorded as"), "{}", text(&own));
}

#[test]
fn single_target_preserves_the_baseline_and_releases_failed_and_successful_clones() {
    let lab = Lab::new("one-target");
    let r = &lab.repo;
    fs::write(r.join(".gitignore"), "target/\n").unwrap();
    fs::write(
        r.join("Cargo.toml"),
        "[package]\nname='small'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(r.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(r.join("Cargo.lock"), "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"small\"\nversion = \"0.1.0\"\n").unwrap();
    lab.git(r, &["add", "-A"]);
    lab.git(r, &["commit", "-qm", "crate"]);
    lab.ok(
        r,
        &[
            "init",
            "--single-target",
            "on",
            "--warm-builds",
            "on",
            "--build-slots",
            "2",
        ],
    );
    lab.ok(r, &["build", "--warm-up", "--", "cargo", "build", "--offline"]);
    let slot = lab.root.join("repo.xt/slots/cow-0");
    assert!(!slot.join("target").exists());
    let wire = lab.wire("change");
    let exe = if cfg!(windows) {
        "target/debug/small.exe"
    } else {
        "target/debug/small"
    };
    assert!(wire.join(exe).is_file(), "the wire must receive the warmed binary");
    let dest = format!("{exe}=kept-program");
    lab.ok(&wire, &["build", "--take", &dest, "--", "cargo", "build", "--offline"]);
    assert!(wire.join("kept-program").is_file());
    fs::write(wire.join("src/main.rs"), "this is invalid Rust").unwrap();
    assert!(!lab
        .xt(&wire, &["build", "--", "cargo", "build", "--offline"])
        .status
        .success());
    for i in 0..2 {
        assert!(!lab.root.join(format!("repo.xt/slots/cow-{i}/target")).exists());
    }
    assert!(lab.wire("unchanged").join(exe).is_file());
}

#[test]
fn temp_owners_only_reap_their_own_output_and_du_splits_legacy_files() {
    let lab = Lab::new("owned-temp");
    let cache = lab.root.join("cache");
    lab.ok(&lab.repo, &["init", "--cache-dir", cache.to_str().unwrap()]);
    let old = cache.join("tmp/old-playtest");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("keep.txt"), "keep").unwrap();
    let env_file = lab.root.join("session-env.sh");
    let start = |id: &str| {
        let input = serde_json::json!({"cwd":lab.repo,"session_id":id}).to_string();
        let out = xt_env(
            &lab.repo,
            &["hook", "session-start"],
            &[("CLAUDE_ENV_FILE", env_file.as_path())],
            &input,
        );
        assert!(out.status.success(), "{}", text(&out));
        let lines = fs::read_to_string(&env_file).unwrap();
        PathBuf::from(
            lines
                .lines()
                .find_map(|l| l.strip_prefix("export TMP='"))
                .unwrap()
                .trim_end_matches('\''),
        )
    };
    let a = start("session-a");
    assert_eq!(a, start("session-a"));
    let b = start("session-b");
    assert_ne!(a, b);
    fs::write(b.join(".xt-owner"), "invalid").unwrap();
    for id in ["session-a", "session-b"] {
        let input = serde_json::json!({"cwd":lab.repo,"session_id":id}).to_string();
        assert!(xt_env(&lab.repo, &["hook", "session-end"], &[], &input)
            .status
            .success());
    }
    assert!(!a.exists() && b.exists() && old.join("keep.txt").exists());
    let du = lab.ok(&lab.repo, &["du", "--json"]);
    let data: serde_json::Value = serde_json::from_str(&du).unwrap();
    assert!(data["accounting"].is_null(), "a shared test drive must not be scanned");
    assert!(data["crosstalk"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["what"].as_str().unwrap().contains("old-playtest") && r["bytes"] == 4));
}

#[test]
fn named_playtest_results_outlive_the_owned_session_without_the_mirror() {
    let lab = Lab::new("playtest");
    let cache = lab.root.join("cache");
    let project = lab.root.join("Demo.yyp");
    fs::write(&project, "source").unwrap();
    lab.ok(&lab.repo, &["init", "--cache-dir", cache.to_str().unwrap(), "--playtest-project", project.to_str().unwrap()]);
    assert!(lab.ok(&lab.repo, &["init", "--show"]).contains("--playtest-project"));
    let env = lab.root.join("session.txt");
    let input = serde_json::json!({"cwd":lab.repo,"session_id":"play-id"}).to_string();
    assert!(xt_env(&lab.repo, &["hook", "session-start"], &[("CLAUDE_ENV_FILE",env.as_path())], &input).status.success());
    let text = fs::read_to_string(&env).unwrap();
    let temp = PathBuf::from(text.lines().find_map(|s| s.strip_prefix("export TMP='")).unwrap().trim_end_matches('\''));
    let token = fs::read_to_string(temp.join(".xt-owner")).unwrap();
    let run = "demo-play/alder";
    let keep = ["local/Air/game.sav","shots/first.png","log.txt","data/world.db","Demo/saves/a.dat","Demo/logs/a.txt","Demo/capture.png"];
    for path in keep.iter().copied().chain(["Demo/Demo.yyp","Demo/.air/Default/data.win","Demo/tools/music/a.ogg"]) {
        let p = temp.join(run).join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, path).unwrap();
    }
    let unrelated = cache.join("tmp/demo-play/unrelated");
    fs::create_dir_all(&unrelated).unwrap();
    fs::write(unrelated.join("mine"), b"mine").unwrap();
    assert!(xt_env(&lab.repo, &["hook","session-end"], &[], &input).status.success());
    let saved = cache.join("playtest-results").join(token).join(run);
    for path in keep {
        assert_eq!(fs::read_to_string(saved.join(path)).unwrap(), path);
    }
    assert!(!temp.exists());
    assert!(!saved.join("Demo/Demo.yyp").exists() && !saved.join("Demo/.air").exists());
    assert!(unrelated.join("mine").is_file());
    lab.ok(&lab.repo, &["init","--playtest-project","none"]);
    assert!(!lab.ok(&lab.repo, &["init","--show"]).contains("--playtest-project"));
}

#[cfg(windows)]
#[test]
fn volume_queue_reports_live_requests_and_ignores_abandoned_tickets() {
    let lab = Lab::new("volume-queue");
    lab.ok(&lab.repo, &["init"]);
    let state = lab.repo.join(".git/crosstalk");
    let cfg = state.join("config.json");
    let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
    let virtual_disk = lab.root.join("mock.vhdx");
    fs::write(&virtual_disk, b"").unwrap();
    config["volume_file"] = serde_json::json!(virtual_disk);
    fs::write(cfg, serde_json::to_vec(&config).unwrap()).unwrap();
    for command in [
        vec!["volume", "compact", "--queue", "--dry-run"],
        vec!["volume", "grow", "--queue", "--size-gb", "9000000", "--dry-run"],
    ] {
        let preview = lab.ok(&lab.repo, &command);
        assert!(preview.contains("Get-VolumeLock"));
        assert!(!state.join("maintenance-queue").exists());
    }
    let dir = state.join("maintenance-queue");
    fs::create_dir(&dir).unwrap();
    let ticket = fs::File::create(dir.join("scheduled.compact")).unwrap();
    ticket.lock().unwrap();
    let notice = "Volume compaction queued";
    assert!(lab.ok(&lab.repo, &["status", "--quick"]).contains(notice));
    for action in ["build", "plug"] {
        let queue = lab.ok(&lab.repo, &[action, "--queue"]);
        assert!(queue.contains(notice) && !queue.contains("at once"), "{queue}");
    }
    drop(ticket);
    assert!(!lab.ok(&lab.repo, &["status", "--quick"]).contains(notice));
}
