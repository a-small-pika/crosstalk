//! Every Git call goes through here, with the environment pinned so that a
//! stray `GIT_DIR` or a repository higher up the tree cannot redirect it.

use anyhow::{bail, Context, Result};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn base_command(cwd: &Path) -> Command {
    let mut c = crate::procs::command("git");
    // Deep trees exceed the classic 260-character limit on Windows.
    #[cfg(windows)]
    c.args(["-c", "core.longpaths=true"]);
    c.current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    c
}

/// A git command with the pinned environment, for callers that stream.
pub fn raw(cwd: &Path) -> Command {
    base_command(cwd)
}

/// Run git in `cwd`, returning trimmed stdout. Fails with git's own message.
pub fn git<I, S>(cwd: &Path, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    git_env(cwd, args, &[])
}

/// As [`git`], with extra environment variables.
pub fn git_env<I, S>(cwd: &Path, args: I, envs: &[(&str, &OsStr)]) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<std::ffi::OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
    let run = || {
        let mut c = base_command(cwd);
        c.args(&args);
        // A read-only scan must not take index.lock for an optional
        // stat refresh while the wire's owner is staging or committing.
        if args.first().is_some_and(|arg| matches!(arg.to_str(), Some("status" | "diff" | "diff-index" | "ls-files"))) {
            c.env("GIT_OPTIONAL_LOCKS", "0");
        }
        for (k, v) in envs {
            c.env(k, v);
        }
        let started = std::time::Instant::now();
        let out = c.output().with_context(|| "could not start git: is it installed and on PATH?");
        crate::trace::git_call(&args, started);
        out
    };
    let mut out = run()?;
    if args.first().is_some_and(|a| matches!(a.to_str(), Some("status" | "diff" | "diff-index" | "ls-files"))) {
        for ms in [100, 300, 900] {
            if out.status.success() || !String::from_utf8_lossy(&out.stderr).contains("index.lock") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(ms));
            out = run()?;
        }
    }
    if !out.status.success()
        && args.first().is_some_and(|a| a != "rev-parse")
        && String::from_utf8_lossy(&out.stderr).contains("index.lock")
    {
        let lock = crate::git::git(cwd, ["rev-parse", "--git-path", "index.lock"]).unwrap_or_default();
        if !lock.is_empty() {
            let path = crate::procs::fold(&cwd.join(&lock));
            for (pid, _) in crate::procs::open_under(&[path]) {
                eprintln!("crosstalk: index.lock is open in PID {pid}");
            }
            eprintln!(
                "crosstalk: Git index busy at {}. Wait for the writer before retrying. No lock was removed.",
                cwd.join(lock).display()
            );
        }
    }
    // Git refused a wire for its owner, before doing anything: given back,
    // the command runs again.
    if !out.status.success() && crate::owner::after_refusal(&String::from_utf8_lossy(&out.stderr)) {
        out = run()?;
    }
    if !out.status.success() {
        let shown: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        bail!(
            "git {} failed: {}",
            shown.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// True when the command succeeds; output is discarded.
pub fn git_ok<I, S>(cwd: &Path, args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut c = base_command(cwd);
    let args: Vec<std::ffi::OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
    c.args(&args).stdout(Stdio::null()).stderr(Stdio::null());
    let started = std::time::Instant::now();
    let ok = c.status().map(|s| s.success()).unwrap_or(false);
    crate::trace::git_call(&args, started);
    ok
}

/// One entry of `git worktree list --porcelain`.
#[derive(Debug, Clone)]
pub struct Worktree {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub locked: bool,
}

/// What reading a ref from Git's files found.
pub enum Stored {
    /// The ref exists and holds this commit.
    At(String),
    /// The ref does not exist.
    Absent,
    /// The files cannot say (another ref format, or something unexpected):
    /// ask Git.
    Unknown,
}

fn is_object_id(text: &str) -> bool {
    text.len() >= 40 && text.chars().all(|c| c.is_ascii_hexdigit())
}

/// Read a ref straight from the repository's shared Git folder: its own file
/// under `refs/`, or else its line in `packed-refs`. This is where Git keeps
/// refs unless the repository uses the newer table format, which is detected
/// and left to Git. Reading two small files takes microseconds; starting Git
/// to do it takes thirty to a hundred milliseconds, on nearly every command.
pub fn stored_ref(common: &Path, name: &str) -> Stored {
    if !common.is_dir() || common.join("reftable").exists() {
        return Stored::Unknown;
    }
    let packed = match std::fs::read_to_string(common.join("packed-refs")) {
        Ok(text) => Some(Ok(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Err(())),
        Err(_) => None,
    };
    stored_ref_with_packed(common, name, packed.as_ref().map(|r| r.as_deref().ok()))
}

fn stored_ref_with_packed(common: &Path, name: &str, packed: Option<Option<&str>>) -> Stored {
    let mut name = name.to_string();
    for _ in 0..5 {
        match std::fs::read_to_string(common.join(&name)) {
            Ok(text) => {
                let text = text.trim();
                if let Some(target) = text.strip_prefix("ref:") {
                    name = target.trim().to_string();
                    continue;
                }
                return if is_object_id(text) { Stored::At(text.to_string()) } else { Stored::Unknown };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Stored::Unknown,
        }
        return match packed {
            Some(Some(packed)) => packed
                .lines()
                .find_map(|line| {
                    let (oid, stored) = line.split_once(' ')?;
                    (stored == name && is_object_id(oid)).then(|| Stored::At(oid.to_string()))
                })
                .unwrap_or(Stored::Absent),
            Some(None) => Stored::Absent,
            None => Stored::Unknown,
        };
    }
    Stored::Unknown
}

/// The commit a ref holds, or `None` when it does not exist. From the files
/// when they can say, from Git otherwise. `cwd` is the main folder.
pub fn ref_commit(cwd: &Path, name: &str) -> Option<String> {
    match stored_ref(&cwd.join(".git"), name) {
        Stored::At(oid) => Some(oid),
        Stored::Absent => None,
        Stored::Unknown => resolve(cwd, name),
    }
}

/// Every worktree, read from the shared Git folder: the main folder, then
/// one entry per folder under `worktrees/`. `None` when the files are not in
/// the expected shape, so that Git can be asked instead.
fn worktrees_from_files(main: &Path) -> Option<Vec<Worktree>> {
    let common = main.join(".git");
    if !common.is_dir() || common.join("reftable").exists() {
        return None;
    }
    let packed = match std::fs::read_to_string(common.join("packed-refs")) {
        Ok(text) => Some(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    };
    let packed_ref = packed.as_ref().map(|o| o.as_deref());
    // `HEAD` names a branch, or holds a commit when detached.
    let head_of = |dir: &Path| -> Option<(String, Option<String>)> {
        let text = std::fs::read_to_string(dir.join("HEAD")).ok()?;
        let text = text.trim();
        match text.strip_prefix("ref:") {
            Some(target) => {
                let target = target.trim();
                let commit = match stored_ref_with_packed(&common, target, packed_ref) {
                    Stored::At(oid) => oid,
                    // A branch with no commit yet.
                    Stored::Absent => String::new(),
                    Stored::Unknown => return None,
                };
                Some((commit, Some(target.trim_start_matches("refs/heads/").to_string())))
            }
            None => is_object_id(text).then(|| (text.to_string(), None)),
        }
    };
    let (head, branch) = head_of(&common)?;
    let mut list = vec![Worktree { path: main.to_path_buf(), head, branch, locked: false }];
    let Ok(entries) = std::fs::read_dir(common.join("worktrees")) else { return Some(list) };
    let mut rest = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        // `gitdir` holds the path of the worktree's own `.git` file.
        let pointer = std::fs::read_to_string(dir.join("gitdir")).ok()?;
        let pointer = pointer.trim();
        let dot_git = if Path::new(pointer).is_absolute() {
            PathBuf::from(pointer)
        } else {
            let joined = dir.join(pointer);
            let mut clean = PathBuf::new();
            for part in joined.components() {
                match part {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        clean.pop();
                    }
                    other => clean.push(other.as_os_str()),
                }
            }
            clean
        };
        let path = dot_git.parent()?.to_path_buf();
        let (head, branch) = head_of(&dir)?;
        rest.push(Worktree { path, head, branch, locked: dir.join("locked").exists() });
    }
    rest.sort_by(|a, b| a.path.cmp(&b.path));
    list.extend(rest);
    Some(list)
}

pub fn worktrees(cwd: &Path) -> Result<Vec<Worktree>> {
    if let Some(list) = worktrees_from_files(cwd) {
        return Ok(list);
    }
    let out = git(cwd, ["worktree", "list", "--porcelain"])?;
    let mut list = Vec::new();
    let mut cur: Option<Worktree> = None;
    for line in out.lines().chain(std::iter::once("")) {
        if let Some(p) = line.strip_prefix("worktree ") {
            cur = Some(Worktree {
                path: p.into(),
                head: String::new(),
                branch: None,
                locked: false,
            });
        } else if let Some(h) = line.strip_prefix("HEAD ") {
            if let Some(w) = cur.as_mut() {
                w.head = h.to_string();
            }
        } else if let Some(b) = line.strip_prefix("branch ") {
            if let Some(w) = cur.as_mut() {
                w.branch = Some(b.trim_start_matches("refs/heads/").to_string());
            }
        } else if line.starts_with("locked") {
            if let Some(w) = cur.as_mut() {
                w.locked = true;
            }
        } else if line.is_empty() {
            if let Some(w) = cur.take() {
                list.push(w);
            }
        }
    }
    Ok(list)
}

/// Run git feeding `input` on stdin, returning trimmed stdout.
pub fn git_stdin<I, S>(cwd: &Path, args: I, input: &[u8], envs: &[(&str, &OsStr)]) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    use std::io::Write;
    let mut c = base_command(cwd);
    let args: Vec<std::ffi::OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
    c.args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in envs {
        c.env(k, v);
    }
    let started = std::time::Instant::now();
    let mut child = c.spawn().with_context(|| "could not start git")?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    // Write stdin on a worker thread while the main thread drains stdout and
    // stderr, so commands that write while reading (cat-file --batch-check,
    // update-index/checkout-index) cannot deadlock on full pipe buffers.
    let (write_res, out) = std::thread::scope(|s| {
        let writer = s.spawn(move || -> std::io::Result<()> {
            let res = stdin.write_all(input);
            drop(stdin);
            res
        });
        let out = child.wait_with_output();
        (writer.join().unwrap_or(Ok(())), out)
    });
    let out = out?;
    crate::trace::git_call(&args, started);
    if !out.status.success() {
        bail!("git failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    write_res.context("writing to git stdin")?;
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Resolve several names (refs, `HEAD`, `name^{commit}`) to object ids in one
/// Git call. A name that does not exist gives `None`. Starting Git costs far
/// more than what it then does, so asking once for everything matters.
pub fn resolve_many(cwd: &Path, names: &[&str]) -> Result<Vec<Option<String>>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let input = names.join("\n") + "\n";
    let out = git_stdin(cwd, ["cat-file", "--batch-check=%(objectname)"], input.as_bytes(), &[])?;
    let mut found: Vec<Option<String>> = out
        .lines()
        .map(|l| {
            let l = l.trim();
            (l.len() >= 40 && !l.contains(' ') && l.chars().all(|c| c.is_ascii_hexdigit())).then(|| l.to_string())
        })
        .collect();
    found.resize(names.len(), None);
    Ok(found)
}

/// Resolve one name, or `None` when it does not exist.
pub fn resolve(cwd: &Path, name: &str) -> Option<String> {
    resolve_many(cwd, &[name]).ok().and_then(|mut v| v.pop().flatten())
}

/// Read objects one after another from a single Git process: each id (or
/// name) written gets its type and content back before the next is asked
/// for, so what is asked can depend on what was read.
pub struct Reader {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    out: std::io::BufReader<std::process::ChildStdout>,
    started: std::time::Instant,
}

impl Reader {
    pub fn open(cwd: &Path) -> Result<Reader> {
        let started = std::time::Instant::now();
        let mut child = base_command(cwd)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("could not start git cat-file")?;
        let stdin = child.stdin.take();
        let out = std::io::BufReader::with_capacity(1 << 16, child.stdout.take().expect("piped stdout"));
        Ok(Reader { child, stdin, out, started })
    }

    /// The object's id, type (`blob`, `tree`, `commit`) and bytes, or `None`
    /// when there is no such object.
    pub fn get(&mut self, name: &str) -> Result<Option<(String, String, Vec<u8>)>> {
        use std::io::{BufRead, Read, Write};
        let stdin = self.stdin.as_mut().context("the reader is closed")?;
        stdin.write_all(name.as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        let mut header = String::new();
        self.out.read_line(&mut header)?;
        let mut parts = header.split_whitespace();
        let (oid, kind) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        if kind.is_empty() || kind == "missing" || header.trim_end().ends_with("missing") {
            return Ok(None);
        }
        let size: usize = parts.next().and_then(|s| s.parse().ok()).context("unexpected git cat-file output")?;
        let mut body = vec![0u8; size];
        self.out.read_exact(&mut body)?;
        let mut newline = [0u8; 1];
        self.out.read_exact(&mut newline)?;
        Ok(Some((oid.to_string(), kind.to_string(), body)))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
        crate::trace::git_call(&["cat-file".into(), "--batch".into(), "(reader)".into()], self.started);
    }
}

/// The entries of a tree object as Git stores it: `(name, object id, is a folder)`.
pub fn parse_tree(body: &[u8]) -> Vec<(String, String, bool)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < body.len() {
        let Some(space) = body[at..].iter().position(|&b| b == b' ') else { break };
        let mode = &body[at..at + space];
        let name_at = at + space + 1;
        let Some(nul) = body[name_at..].iter().position(|&b| b == 0) else { break };
        let name = String::from_utf8_lossy(&body[name_at..name_at + nul]).into_owned();
        let id_at = name_at + nul + 1;
        if id_at + 20 > body.len() {
            break;
        }
        let oid: String = body[id_at..id_at + 20].iter().map(|b| format!("{b:02x}")).collect();
        out.push((name, oid, mode.starts_with(b"4")));
        at = id_at + 20;
    }
    out
}

/// Identity used for commits Crosstalk makes on its own refs.
pub fn identity() -> Vec<(&'static str, &'static OsStr)> {
    vec![
        ("GIT_AUTHOR_NAME", OsStr::new("Crosstalk")),
        ("GIT_AUTHOR_EMAIL", OsStr::new("crosstalk@localhost")),
        ("GIT_COMMITTER_NAME", OsStr::new("Crosstalk")),
        ("GIT_COMMITTER_EMAIL", OsStr::new("crosstalk@localhost")),
    ]
}
