//! What the other processes on this machine are doing, as far as Crosstalk
//! needs to know: which folder each one is working in, and which process
//! started it. Also ties the commands `xt` runs to `xt`'s own life.
//!
//! Windows only. Elsewhere the list is empty and the tie does nothing.

use std::path::Path;

pub struct Proc {
    pub pid: u32,
    pub parent: u32,
    /// The program's file name, such as `bash.exe`.
    pub name: String,
    /// Its working folder as the process itself names it, folded for
    /// comparison (see [`fold`]). `None` when it may not be read, as for
    /// system processes.
    pub cwd: Option<String>,
    /// The program file it is running, folded the same way.
    pub exe: Option<String>,
    /// The command line it was started with.
    pub command: Option<String>,
    /// When it started, in seconds since 1970.
    pub started: Option<u64>,
}

/// True when whatever started `proc` has ended: its parent is not among
/// `all`, or is a newer process that was given the same number, or is a
/// shell or launcher (`bash -c "tail -f log"`) that is itself left over in
/// the same way. A live program above the shells (an agent, a terminal, a
/// file browser) means it is not.
pub fn is_orphan(proc: &Proc, all: &[Proc]) -> bool {
    let mut at = proc;
    for _ in 0..16 {
        if at.parent == 0 {
            return false;
        }
        let Some(parent) = all.iter().find(|p| p.pid == at.parent && p.pid != at.pid) else { return true };
        if matches!((parent.started, at.started), (Some(p), Some(c)) if p > c + 1) {
            return true;
        }
        if !passes_on(&parent.name) {
            return false;
        }
        at = parent;
    }
    false
}

/// Whether `proc`'s own parent is still running (as opposed to a shell
/// further up having been left over).
pub fn parent_running(proc: &Proc, all: &[Proc]) -> bool {
    all.iter()
        .find(|p| p.pid == proc.parent && p.pid != proc.pid)
        .is_some_and(|parent| !matches!((parent.started, proc.started), (Some(p), Some(c)) if p > c + 1))
}

/// A path in the one spelling paths are compared in: long names, backslashes,
/// lower case, no `\\?\` prefix and no trailing separator.
pub fn fold(path: &Path) -> String {
    let path = long_name(path);
    let text = path.to_string_lossy().replace('/', "\\").to_lowercase();
    let text = text.strip_prefix("\\\\?\\").or_else(|| text.strip_prefix("\\??\\")).unwrap_or(&text);
    text.trim_end_matches('\\').to_string()
}

/// `path` with every 8.3 short name in it written out in full. Windows still
/// gives short names in places, as in `TEMP` for a user whose name is long
/// (`C:\Users\RUNNER~1\...`), while Git and a process's working folder use
/// the long ones, so two spellings of one folder would compare unequal. Only
/// a path with a `~` in it is looked at; the part of it that exists is
/// expanded and the rest kept as given.
pub fn long_name(path: &Path) -> std::borrow::Cow<'_, Path> {
    use std::borrow::Cow;
    if !path.as_os_str().to_string_lossy().contains('~') {
        return Cow::Borrowed(path);
    }
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Some(mut long) = imp::long_path(existing) {
            for part in rest.iter().rev() {
                long.push(part);
            }
            return Cow::Owned(long);
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return Cow::Borrowed(path),
        }
    }
}

/// True when the folded path `inner` is `outer` or lies inside it. Compared
/// as text: links are not followed, which is the point.
pub fn within(inner: &str, outer: &str) -> bool {
    !outer.is_empty()
        && inner.starts_with(outer)
        && (inner.len() == outer.len() || inner.as_bytes()[outer.len()] == b'\\')
}

/// Every process this user may look at.
pub fn list() -> Vec<Proc> {
    imp::list()
}

/// Check just the process on a receipt. A failed lookup due to permissions
/// or any other unknown error must never authorize deleting a live tree.
pub fn confirmed_gone(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
        // A launcher may retain a handle after exit. Only a signaled process
        // or absent PID proves termination. Access and wait errors defer cleanup.
        // SAFETY: the non-null handle is owned here and closed once after polling.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return GetLastError() == ERROR_INVALID_PARAMETER;
            }
            let exited = WaitForSingleObject(handle, 0) == WAIT_OBJECT_0;
            CloseHandle(handle);
            exited
        }
    }
    #[cfg(not(windows))]
    false
}

/// Windows PowerShell cannot load every PowerShell 7 module. Let it build
/// its own module search path even when xt was started by pwsh.
pub fn windows_powershell() -> std::process::Command {
    let mut cmd = command("powershell.exe");
    cmd.env_remove("PSModulePath");
    cmd
}

/// The program this `xt` was run by, past the shells in between: the agent
/// (Claude Code, an editor, a terminal) whose command it is. An agent that
/// runs every command in a new shell is the same process each time, so what
/// it said about itself once can be kept for it.
#[derive(Clone, Debug)]
pub struct Agent {
    pub pid: u32,
    /// Its program's file name, such as `claude.exe`.
    pub name: String,
    /// When it started, so that a later process given the same number is
    /// not taken for it.
    pub started: u64,
}

impl Agent {
    /// A name for it that no other process has had.
    pub fn key(&self) -> String {
        let stem: String = self
            .name
            .to_lowercase()
            .trim_end_matches(".exe")
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .take(40)
            .collect();
        format!("{stem}-{}-{}", self.pid, self.started)
    }

    /// `claude.exe (pid 8312)`.
    pub fn describe(&self) -> String {
        format!("{} (pid {})", self.name, self.pid)
    }
}

/// Programs that only pass a command on: shells, consoles and launchers.
/// The agent is the first program above `xt` that is not one of these.
const PASSERS_ON: [&str; 27] = [
    "bash", "sh", "dash", "zsh", "fish", "ksh", "nu", "busybox", "cmd", "powershell", "pwsh", "conhost", "openconsole",
    "wsl", "wslhost", "env", "timeout", "winpty", "winpty-agent", "xt", "git", "sudo", "nohup", "time", "stdbuf",
    "script", "start",
];

fn passes_on(name: &str) -> bool {
    let name = name.to_lowercase();
    PASSERS_ON.contains(&name.strip_suffix(".exe").unwrap_or(&name))
}

/// Programs that run scripts or tasks: an agent may run `xt` through one (a
/// helper script, a task runner), or be one itself (an agent written for
/// Node), so they count as the agent but do not end the search for what an
/// agent said about itself.
const RUNNERS: [&str; 18] = [
    "python", "python3", "pythonw", "py", "node", "bun", "deno", "ruby", "perl", "uv", "uvx", "npm", "npx", "pnpm",
    "cargo", "make", "just", "java",
];

/// Whether `name` is a program that runs scripts (see [`RUNNERS`]).
pub fn runs_scripts(name: &str) -> bool {
    let name = name.to_lowercase();
    RUNNERS.contains(&name.strip_suffix(".exe").unwrap_or(&name))
}

/// The agent this process was run by, found once per process. `None` when a
/// process on the way has ended, or where processes cannot be read.
pub fn agent() -> Option<Agent> {
    agents().first().cloned()
}

/// Every program above this `xt` that is not a shell or launcher, nearest
/// first: the agent, and what runs it. A script an agent runs (`python
/// helper.py`, which then runs `xt`) is nearest, and the agent further up,
/// so what the agent said about itself is looked for all the way up.
pub fn agents() -> &'static [Agent] {
    static AGENTS: std::sync::OnceLock<Vec<Agent>> = std::sync::OnceLock::new();
    AGENTS.get_or_init(|| {
        let _t = crate::trace::span("agent process");
        let chain = imp::ancestors();
        let mut out = Vec::new();
        // (pid, name, started), this process first.
        for pair in chain.windows(2) {
            let (child, parent) = (&pair[0], &pair[1]);
            // A newer process given the number of one that has ended.
            if parent.2 > child.2 + 1 {
                break;
            }
            if !passes_on(&parent.1) {
                out.push(Agent { pid: parent.0, name: parent.1.clone(), started: parent.2 });
            }
        }
        out
    })
}

/// The agent session a process belongs to: its `XT_SESSION` variable, which
/// Claude Code's session-start hook sets, else the `CLAUDE_CODE_SESSION_ID`
/// Claude Code gives every command it runs. Processes started from that
/// session, through xt or not, inherit both.
pub fn session_of(pid: u32) -> Option<String> {
    ["XT_SESSION", "CLAUDE_CODE_SESSION_ID"]
        .iter()
        .find_map(|name| imp::variable_of(pid, name).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
}

/// This process's own session, as [`session_of`] reads it for others.
pub fn my_session() -> Option<String> {
    ["XT_SESSION", "CLAUDE_CODE_SESSION_ID"]
        .iter()
        .find_map(|name| std::env::var(name).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
}

/// Environment variable set on exclusive builds so a child that breaks away
/// from Crosstalk's Windows job is still recognised as belonging to this run.
pub const BUILD_RUN_VAR: &str = "XT_BUILD_RUN";

/// One external process's cumulative CPU time at one sample.
#[derive(Clone, Debug)]
pub struct ProcCpu {
    pub pid: u32,
    /// The program, and what started it where that tells more ([`started_by`]).
    pub name: String,
    /// Process creation time in 100 ns ticks (Windows FILETIME), so a reused
    /// pid is never confused with the process before it.
    pub created: u64,
    /// Cumulative kernel + user CPU time in 100 ns ticks.
    pub cpu: u64,
}

fn is_xt(name: &str) -> bool {
    name == "xt" || name.eq_ignore_ascii_case("xt.exe")
}

/// `git.exe` alone says nothing about whose work it is: the program of `pid`
/// with the one that started it, over shells and copies of itself, as
/// `git.exe started by xt.exe (pid 4)`. Just the program when that is the
/// desktop, a service or no longer there. `all` maps each pid to its parent
/// and its program.
fn started_by(pid: u32, all: &std::collections::HashMap<u32, (u32, String)>) -> String {
    let Some((mut parent, name)) = all.get(&pid).cloned() else { return String::new() };
    for _ in 0..12 {
        let Some((above, by)) = all.get(&parent) else { break };
        let stem = by.to_lowercase();
        if matches!(stem.trim_end_matches(".exe"), "explorer" | "services" | "svchost" | "wininit" | "winlogon" | "system") {
            break;
        }
        // Another `xt` is a shell to whoever looks for an agent, not here.
        if !by.eq_ignore_ascii_case(&name) && (is_xt(by) || !passes_on(by)) {
            return format!("{name} started by {by} (pid {parent})");
        }
        if *above == parent {
            break;
        }
        parent = *above;
    }
    name
}

/// The machine's CPU time, and this run's, at one moment: two of these say
/// how much of the machine other processes used in between.
pub struct LoadSample {
    at: std::time::Instant,
    /// Wall clock in 100 ns ticks since 1601 (matching Windows FILETIME).
    wall_ticks: u64,
    /// Busy time of every CPU together, in 100 ns units.
    busy: u64,
    /// Busy and idle time of every CPU together.
    total: u64,
    /// The CPU time of this run's processes (the tie's job), if it can be told.
    ours: Option<u64>,
    /// Each other process outside our job.
    others: Vec<ProcCpu>,
}

/// What other processes used of the machine while a run held every slot.
pub struct Contamination {
    /// Their share of all the CPU time there was (whole machine), from 0 to 1.
    pub share: f64,
    /// The programs that used most, with their share of total CPU.
    pub top: Vec<(String, f64)>,
    /// Programs that started from this run but escaped its job, counted as ours.
    pub escaped: Vec<(String, f64)>,
    pub seconds: u64,
}

impl Contamination {
    /// Little enough beside the run to trust its timing.
    pub fn clean(&self) -> bool {
        self.share < 0.05
    }

    /// Another `xt` looking at wires, or a Git it started, is among the
    /// programs named.
    pub fn names_xt(&self) -> bool {
        self.top.iter().any(|(name, _)| {
            let (program, by) = name.split_once(" started by ").unwrap_or((name, ""));
            let git = program == "git" || program.eq_ignore_ascii_case("git.exe");
            is_xt(program) || git && is_xt(by.split(" (").next().unwrap_or(""))
        })
    }

    pub fn describe(&self) -> String {
        let pct = self.share * 100.0;
        let mut named: Vec<String> = self.top.iter().map(|(p, s)| format!("{p} {:.0}%", s * 100.0)).collect();
        // Programs that start and end between two samples are never seen,
        // yet a program that starts many of them can be the whole of it.
        let unnamed = self.share - self.top.iter().map(|(_, s)| s).sum::<f64>();
        if pct >= 5.0 && unnamed >= 0.02 {
            named.push(format!("programs too brief or too small to name {:.0}%", unnamed * 100.0));
        }
        let top = match named.is_empty() {
            true => String::new(),
            false => format!(" ({})", named.join(", ")),
        };
        let escaped = match self.escaped.is_empty() {
            true => String::new(),
            false => format!(
                "; {} belonged to this run outside its job and was not counted as contamination",
                self.escaped.iter().map(|(p, s)| format!("{p} {:.0}%", s * 100.0)).collect::<Vec<_>>().join(", ")
            ),
        };
        match pct < 5.0 {
            true => format!(
                "clean: other processes used {pct:.1}% of total CPU (whole machine) in the {} s it held every slot{top}{escaped}",
                self.seconds
            ),
            false => format!(
                "contaminated: other processes used {pct:.0}% of total CPU (whole machine) in the {} s it held every slot{top}{escaped}; a timing taken now is not comparable with a clean one",
                self.seconds
            ),
        }
    }
}

fn now_filetime_ticks() -> u64 {
    let unix_100ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_nanos() / 100) as u64)
        .unwrap_or(0);
    unix_100ns.saturating_add(116_444_736_000_000_000)
}

/// How much of the machine processes outside the run used between two
/// samples. `None` where it cannot be told, as when the run's own CPU time
/// is not known.
pub fn contamination(before: &LoadSample, after: &LoadSample) -> Option<Contamination> {
    contamination_across(before, &[], after, &std::collections::HashSet::new())
}

/// As [`contamination`], combining intermediate samples taken during the hold
/// (so processes that start and exit mid-hold are caught and named) and
/// excluding `(pid, created)` pairs that belonged to this run outside its job.
pub fn contamination_across(
    before: &LoadSample,
    middle: &[Vec<ProcCpu>],
    after: &LoadSample,
    escaped_ours: &std::collections::HashSet<(u32, u64)>,
) -> Option<Contamination> {
    use std::collections::HashMap;
    let total = after.total.checked_sub(before.total).filter(|t| *t > 0)?;
    let busy = after.busy.saturating_sub(before.busy);
    let ours = after.ours?.saturating_sub(before.ours?);

    // Baseline CPU at `before` for each `(pid, created)`.
    let mut start_cpu: HashMap<(u32, u64), u64> = HashMap::with_capacity(before.others.len());
    for p in &before.others {
        start_cpu.insert((p.pid, p.created), p.cpu);
    }

    // Track (name, first_cpu_if_preexisting, max_cpu) for every process seen
    // in any intermediate sample or in `after`.
    let mut seen: HashMap<(u32, u64), (String, u64, u64)> = HashMap::new();
    // Allow 2 s slack between `before.wall_ticks` and `GetProcessTimes` creation.
    let mid_cutoff = before.wall_ticks.saturating_sub(20_000_000);
    for snap in middle.iter().chain(std::iter::once(&after.others)) {
        for p in snap {
            let key = (p.pid, p.created);
            let entry = seen.entry(key).or_insert_with(|| {
                let base = match start_cpu.get(&key) {
                    Some(&was) => was,
                    None if p.created >= mid_cutoff => 0,
                    // Pre-existing process that could not be opened at `before`:
                    // count only CPU accumulated after it was first seen.
                    None => p.cpu,
                };
                (p.name.clone(), base, p.cpu)
            });
            if p.cpu > entry.2 {
                entry.2 = p.cpu;
            }
        }
    }

    let mut used: Vec<(String, u64)> = Vec::new();
    let mut escaped_used: Vec<(String, u64)> = Vec::new();
    let mut escaped_total_cpu: u64 = 0;
    for (key, (program, base, peak)) in seen {
        let delta = peak.saturating_sub(base);
        if delta == 0 {
            continue;
        }
        if escaped_ours.contains(&key) {
            escaped_total_cpu = escaped_total_cpu.saturating_add(delta);
            match escaped_used.iter_mut().find(|(p, _)| p == &program) {
                Some(entry) => entry.1 += delta,
                None => escaped_used.push((program, delta)),
            }
        } else {
            match used.iter_mut().find(|(p, _)| p == &program) {
                Some(entry) => entry.1 += delta,
                None => used.push((program, delta)),
            }
        }
    }

    let other_busy = busy.saturating_sub(ours.saturating_add(escaped_total_cpu));
    let share = (other_busy as f64 / total as f64).clamp(0.0, 1.0);
    used.sort_by_key(|e| std::cmp::Reverse(e.1));
    let top = used
        .into_iter()
        .map(|(p, d)| (p, d as f64 / total as f64))
        .filter(|(_, s)| *s >= 0.01)
        .take(3)
        .collect();
    escaped_used.sort_by_key(|e| std::cmp::Reverse(e.1));
    let escaped = escaped_used
        .into_iter()
        .map(|(p, d)| (p, d as f64 / total as f64))
        .filter(|(_, s)| *s >= 0.01)
        .take(3)
        .collect();
    Some(Contamination { share, top, escaped, seconds: after.at.duration_since(before.at).as_secs() })
}

type MonitorOutput = (Vec<Vec<ProcCpu>>, std::collections::HashSet<(u32, u64)>);

/// Samples other processes in the background during an `--exclusive` hold so
/// short-lived processes and escaped children of the run are caught and named.
pub struct LoadMonitor {
    before: LoadSample,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<MonitorOutput>>,
}

impl LoadMonitor {
    /// Stop sampling and compute contamination against `after`.
    pub fn finish(mut self, after: &LoadSample) -> Option<Contamination> {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let (middle, escaped) = self.handle.take().and_then(|h| h.join().ok()).unwrap_or_default();
        contamination_across(&self.before, &middle, after, &escaped)
    }
}

impl Drop for LoadMonitor {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// The files and folders under one of `roots` (folded, see [`fold`]) that a
/// process of this user holds open: `(pid, folded path)`. Found in the
/// machine's table of open handles. A working folder is an open handle too,
/// so a process found here may also be found by its working folder.
///
/// Asking a handle for its name can wait for as long as another program's
/// I/O on it is pending, so each name is asked for on a helper thread with a
/// time limit, and a handle that does not answer is passed over.
pub fn open_under(roots: &[String]) -> Vec<(u32, String)> {
    if roots.is_empty() {
        return Vec::new();
    }
    imp::open_under(roots)
}

/// True when the folded command line `command` names `root` (folded) or a
/// path inside it, in any of the spellings a Windows, Git Bash, Cygwin or WSL
/// program would use: `x:\a\b`, `x:/a/b`, `/x/a/b`, `/cygdrive/x/a/b`,
/// `/mnt/x/a/b`.
pub fn names_path(command: &str, root: &str) -> bool {
    let Some((drive, rest)) = root.split_once(":\\") else { return command.contains(root) };
    let spellings = [
        root.to_string(),
        format!("\\{drive}\\{rest}"),
        format!("\\cygdrive\\{drive}\\{rest}"),
        format!("\\mnt\\{drive}\\{rest}"),
    ];
    spellings.iter().any(|s| {
        command.match_indices(s.as_str()).any(|(at, _)| {
            // The whole name, not the start of a longer one; and for the
            // forms without a drive letter, not the tail of another path.
            let after = command[at + s.len()..].chars().next();
            let ends = matches!(after, None | Some('\\') | Some('"') | Some('\'') | Some(' ') | Some('\t') | Some(';'));
            let before = command[..at].chars().next_back();
            let starts = s.starts_with(drive) || matches!(before, None | Some(' ') | Some('"') | Some('\'') | Some('=') | Some('\t'));
            ends && starts
        })
    })
}

/// Programs that only read or wait: a watcher left behind by an agent that
/// has finished. Such a process holding a wire open is safe to stop once
/// whatever started it has ended.
pub fn only_reads(proc: &Proc) -> bool {
    const READERS: [&str; 13] =
        ["tail", "head", "cat", "less", "more", "grep", "egrep", "fgrep", "rg", "sleep", "watch", "timeout", "ping"];
    let name = proc.name.to_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    if READERS.contains(&stem) {
        return true;
    }
    // PowerShell's own `tail -f`.
    let command = proc.command.as_deref().unwrap_or("").to_lowercase();
    matches!(stem, "powershell" | "pwsh") && command.contains("get-content") && command.contains("-wait")
}

/// What kind of desktop program `proc` is, when it is one that a person keeps
/// open on a folder and that holds folders open only to watch or show them:
/// a file browser, an editor or IDE, or Windows' search indexer. Such a
/// program is never an agent's work, and is never stopped by xt.
pub fn desktop_kind(proc: &Proc) -> Option<&'static str> {
    const BROWSERS: [&str; 8] =
        ["explorer", "dopus", "totalcmd", "totalcmd64", "onecommander", "xyplorer", "files", "freecommander"];
    const EDITORS: [&str; 22] = [
        "code",
        "code - insiders",
        "codium",
        "cursor",
        "windsurf",
        "antigravity",
        "devenv",
        "rider64",
        "idea64",
        "clion64",
        "rustrover64",
        "pycharm64",
        "webstorm64",
        "goland64",
        "fleet",
        "sublime_text",
        "notepad++",
        "zed",
        "atom",
        "notepad",
        "vim",
        "gvim",
    ];
    const GIT_CLIENTS: [&str; 6] = ["githubdesktop", "fork", "sourcetree", "gitkraken", "tgitcache", "tortoisegitproc"];
    const INDEXERS: [&str; 2] = ["searchprotocolhost", "searchindexer"];
    let name = proc.name.to_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    if BROWSERS.contains(&stem) {
        Some("a file browser")
    } else if EDITORS.contains(&stem) {
        Some("an editor")
    } else if GIT_CLIENTS.contains(&stem) {
        Some("a Git window")
    } else if INDEXERS.contains(&stem) {
        Some("Windows' search indexer")
    } else {
        None
    }
}

/// A command that runs `program`; every program xt starts is made here.
/// On Windows, a console program (Git, Cargo, a shell) started by a process
/// that has no console at all gets a console window of its own, which
/// flashes up and takes the focus: two windows with Windows Terminal. xt has
/// no console when it runs detached (`wire drop --when-free`, the background
/// trunk check), so the program is then started without a window. With a
/// console, even a hidden one (as under Claude Code), the program shares it
/// as usual.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        static NO_CONSOLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // Asking a console for its code page fails when there is none.
        let no_console = *NO_CONSOLE.get_or_init(|| unsafe { windows_sys::Win32::System::Console::GetConsoleCP() } == 0);
        if no_console {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
    }
    cmd
}

/// Start `cmd` so that it carries on after this process, and after the shell
/// or agent that started this one, has ended: in no console, in a process
/// group of its own, and outside this process's jobs where Windows allows.
pub fn spawn_detached(cmd: &mut std::process::Command) -> std::io::Result<()> {
    use std::process::Stdio;
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::Foundation::{GetHandleInformation, SetHandleInformation, HANDLE_FLAG_INHERIT};
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        // This process's own output was handed to it as handles its children
        // may inherit. A process that outlives this one must not hold them,
        // or whoever reads this one's output (an agent's shell) waits for it.
        let ours = [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ];
        let mut before = [0u32; 3];
        for (h, was) in ours.iter().zip(before.iter_mut()) {
            unsafe {
                if !h.is_null() && GetHandleInformation(*h as _, was) != 0 {
                    SetHandleInformation(*h as _, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        // A job that does not let its processes leave refuses the whole start.
        let mut started = cmd.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB).spawn().map(|_| ());
        if started.is_err() {
            started = cmd.creation_flags(flags).spawn().map(|_| ());
        }
        for (h, was) in ours.iter().zip(before) {
            unsafe {
                if !h.is_null() {
                    SetHandleInformation(*h as _, HANDLE_FLAG_INHERIT, was & HANDLE_FLAG_INHERIT);
                }
            }
        }
        started
    }
    #[cfg(not(windows))]
    cmd.spawn().map(|_| ())
}

/// Make every process this one starts end when this one does, however it
/// ends: if `xt` is killed while it holds a lock or a build slot, the command
/// it was running must not carry on without the lock. Call `finished` when
/// the command has ended normally, so that helpers it left running on
/// purpose (a compiler cache, a build daemon) are not stopped.
pub struct Tie(#[allow(dead_code)] imp::Job);

/// Whether the program that started this one ends everything below it with it,
/// `spawn_detached` or not. Ask before a `Tie` is made: it answers for the
/// innermost job. Some agents hold their MCP servers like this.
pub fn held_by_host() -> bool {
    imp::Job::holds_this_process()
}

impl Tie {
    pub fn new() -> Tie {
        Tie(imp::Job::around_this_process())
    }

    pub fn finished(self) {
        self.0.let_go();
    }

    /// The machine's CPU time and this run's, now.
    pub fn resources(&self) -> (u64, u64, u64) {
        let (peak, io) = self.0.resources();
        (self.0.cpu().unwrap_or(0) / 10_000, peak, io)
    }
    pub fn sample(&self) -> LoadSample {
        let wall_ticks = now_filetime_ticks();
        let (busy, total, others) = imp::system_times();
        LoadSample { at: std::time::Instant::now(), wall_ticks, busy, total, ours: self.0.cpu(), others }
    }

    /// Start monitoring external processes every second until [`LoadMonitor::finish`].
    /// `run_token` is the unique value passed in `XT_BUILD_RUN` so any child
    /// that broke away from this job is recognised as belonging to this run.
    pub fn monitor(&self, run_token: Option<String>) -> LoadMonitor {
        let before = self.sample();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop.clone();
        let mid_cutoff = before.wall_ticks.saturating_sub(20_000_000);
        let handle = std::thread::spawn(move || {
            use std::collections::HashSet;
            let mut snaps: Vec<Vec<ProcCpu>> = Vec::new();
            let mut checked: HashSet<(u32, u64)> = HashSet::new();
            let mut escaped: HashSet<(u32, u64)> = HashSet::new();
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                for _ in 0..10 {
                    if stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                        return (snaps, escaped);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                let (_, _, others) = imp::system_times();
                if let Some(ref token) = run_token {
                    for p in &others {
                        // Only inspect processes that started during this hold
                        // and used noticeable CPU (> 50 ms).
                        if p.created >= mid_cutoff
                            && p.cpu >= 500_000
                            && checked.insert((p.pid, p.created))
                            && imp::variable_of(p.pid, BUILD_RUN_VAR).as_deref() == Some(token.as_str())
                        {
                            escaped.insert((p.pid, p.created));
                        }
                    }
                }
                snaps.push(others);
            }
            (snaps, escaped)
        });
        LoadMonitor { before, stop, handle: Some(handle) }
    }
}

#[cfg(all(windows, target_pointer_width = "64"))]
mod imp {
    use super::{fold, Proc};
    use std::ffi::c_void;
    use std::path::PathBuf;

    /// The long form of an existing path, from `GetLongPathNameW`.
    pub fn long_path(path: &std::path::Path) -> Option<PathBuf> {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut buffer = vec![0u16; 512];
        loop {
            // SAFETY: `wide` ends with a zero, and `buffer` holds as many
            // characters as it is said to.
            let len = unsafe { GetLongPathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
            if len == 0 {
                return None;
            }
            if len < buffer.len() {
                return Some(PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len])));
            }
            buffer.resize(len + 1, 0);
        }
    }
    use windows_sys::Wdk::System::Threading::NtQueryInformationProcess;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JobObjectBasicAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    };
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, GetSystemTimes, OpenProcess, QueryFullProcessImageNameW,
        PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };

    fn ticks(t: &FILETIME) -> u64 {
        ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64
    }

    pub fn machine() -> (u64, u64) {
        unsafe {
            let (mut idle, mut kernel, mut user): (FILETIME, FILETIME, FILETIME) = std::mem::zeroed();
            if GetSystemTimes(&mut idle, &mut kernel, &mut user) == 0 {
                return (0, 0);
            }
            let total = ticks(&kernel) + ticks(&user);
            (total.saturating_sub(ticks(&idle)), total)
        }
    }

    /// Busy and total CPU time, plus each process outside this job.
    pub fn system_times() -> (u64, u64, Vec<super::ProcCpu>) {
        let mut others = Vec::new();
        let (busy, total) = machine();
        unsafe {
            let mut all: std::collections::HashMap<u32, (u32, String)> = std::collections::HashMap::new();
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot != INVALID_HANDLE_VALUE {
                let mut entry: PROCESSENTRY32W = std::mem::zeroed();
                entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
                let mut more = Process32FirstW(snapshot, &mut entry);
                while more != 0 {
                    let pid = entry.th32ProcessID;
                    let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                    all.insert(pid, (entry.th32ParentProcessID, name));
                    let process = if pid == 0 { std::ptr::null_mut() } else { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
                    if !process.is_null() {
                        let ours = in_same_job(process);
                        let mut times: [FILETIME; 4] = std::mem::zeroed();
                        let (created, rest) = times.split_at_mut(1);
                        let (exited, rest) = rest.split_at_mut(1);
                        let (in_kernel, in_user) = rest.split_at_mut(1);
                        if !ours && GetProcessTimes(process, &mut created[0], &mut exited[0], &mut in_kernel[0], &mut in_user[0]) != 0 {
                            others.push(super::ProcCpu {
                                pid,
                                name: String::new(),
                                created: ticks(&created[0]),
                                cpu: ticks(&in_kernel[0]) + ticks(&in_user[0]),
                            });
                        }
                        CloseHandle(process);
                    }
                    more = Process32NextW(snapshot, &mut entry);
                }
                CloseHandle(snapshot);
            }
            for other in &mut others {
                other.name = super::started_by(other.pid, &all);
            }
            (busy, total, others)
        }
    }

    /// The job [`Job::around_this_process`] made, for telling its processes
    /// from others.
    static JOB: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    unsafe fn in_same_job(process: HANDLE) -> bool {
        let job = JOB.load(std::sync::atomic::Ordering::Relaxed);
        let mut inside = 0;
        job != 0 && IsProcessInJob(process, job as HANDLE, &mut inside) != 0 && inside != 0
    }

    /// The value of one environment variable of another process, read from
    /// its start-up parameters.
    pub fn variable_of(pid: u32, name: &str) -> Option<String> {
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
            if process.is_null() {
                return None;
            }
            let found = environment_of(process).and_then(|block| {
                let wanted = format!("{}=", name.to_lowercase());
                block
                    .split(|&c| c == 0)
                    .map(String::from_utf16_lossy)
                    .find(|entry| entry.to_lowercase().starts_with(&wanted))
                    .map(|entry| entry[wanted.len()..].to_string())
            });
            CloseHandle(process);
            found
        }
    }

    const ENVIRONMENT_IN_PARAMETERS: usize = 0x80;
    const ENVIRONMENT_SIZE_IN_PARAMETERS: usize = 0x3F0;

    unsafe fn environment_of(process: HANDLE) -> Option<Vec<u16>> {
        let parameters = parameters_at(process)?;
        let at: usize = read(process, parameters + ENVIRONMENT_IN_PARAMETERS)?;
        let size: usize = read(process, parameters + ENVIRONMENT_SIZE_IN_PARAMETERS)?;
        if at == 0 || size < 4 {
            return None;
        }
        let size = size.min(512 << 10) & !1;
        let mut block = vec![0u16; size / 2];
        let mut got = 0usize;
        let ok = ReadProcessMemory(process, at as *const c_void, block.as_mut_ptr() as *mut c_void, size, &mut got);
        (ok != 0 && got > 0).then(|| {
            block.truncate(got / 2);
            block
        })
    }

    /// Where an open process's start-up parameters are in its memory.
    unsafe fn parameters_at(process: HANDLE) -> Option<usize> {
        // ProcessBasicInformation: six pointer-sized fields; the second is
        // the address of the environment block.
        let mut basic = [0usize; 6];
        let mut len = 0u32;
        let status = NtQueryInformationProcess(
            process,
            0,
            basic.as_mut_ptr() as *mut c_void,
            std::mem::size_of_val(&basic) as u32,
            &mut len,
        );
        if status < 0 || basic[1] == 0 {
            return None;
        }
        let parameters: usize = read(process, basic[1] + PARAMETERS_IN_PEB)?;
        (parameters != 0).then_some(parameters)
    }

    /// When an open process started, in seconds since 1970.
    unsafe fn started_of(process: HANDLE) -> Option<u64> {
        let mut times: [FILETIME; 4] = std::mem::zeroed();
        let (created, rest) = times.split_at_mut(1);
        if GetProcessTimes(process, &mut created[0], &mut rest[0], &mut rest[1], &mut rest[2]) == 0 {
            return None;
        }
        // Counted in tenths of a microsecond since 1601.
        let ticks = ((created[0].dwHighDateTime as u64) << 32) | created[0].dwLowDateTime as u64;
        (ticks / 10_000_000).checked_sub(11_644_473_600)
    }

    /// The program file an open process is running.
    unsafe fn exe_of(process: HANDLE) -> Option<String> {
        let mut buffer = vec![0u16; 2048];
        let mut len = buffer.len() as u32;
        if QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut len) == 0 || len == 0 {
            return None;
        }
        Some(fold(&PathBuf::from(String::from_utf16_lossy(&buffer[..len as usize]))))
    }

    /// Where 64-bit Windows keeps a process's start-up parameters in its
    /// environment block, and the working folder's name within them. These
    /// are not documented, but have not moved since 64-bit Windows began and
    /// are what process viewers read.
    const PARAMETERS_IN_PEB: usize = 0x20;
    const CWD_IN_PARAMETERS: usize = 0x38;
    const COMMAND_IN_PARAMETERS: usize = 0x70;

    unsafe fn read<T: Copy>(process: HANDLE, at: usize) -> Option<T> {
        let mut value = std::mem::MaybeUninit::<T>::uninit();
        let mut got = 0usize;
        let ok = ReadProcessMemory(
            process,
            at as *const c_void,
            value.as_mut_ptr() as *mut c_void,
            std::mem::size_of::<T>(),
            &mut got,
        );
        (ok != 0 && got == std::mem::size_of::<T>()).then(|| value.assume_init())
    }

    /// One text among an open process's start-up parameters, given the already-read
    /// `RTL_USER_PROCESS_PARAMETERS` address.
    unsafe fn parameter_from(process: HANDLE, parameters: usize, at: usize) -> Option<String> {
        // A counted string: its length in bytes, then (after padding) where
        // the characters are.
        let bytes: u16 = read(process, parameters + at)?;
        let text_at: usize = read(process, parameters + at + 8)?;
        let units = bytes as usize / 2;
        if units == 0 || units > 32_768 || text_at == 0 {
            return None;
        }
        let mut text = vec![0u16; units];
        let mut got = 0usize;
        let ok = ReadProcessMemory(
            process,
            text_at as *const c_void,
            text.as_mut_ptr() as *mut c_void,
            units * 2,
            &mut got,
        );
        (ok != 0 && got == units * 2).then(|| String::from_utf16_lossy(&text))
    }

    /// This process and the ones that started it, up to the first that has
    /// ended: (pid, program, started).
    pub fn ancestors() -> Vec<(u32, String, u64)> {
        let mut parents: Vec<(u32, u32, String)> = Vec::new();
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Vec::new();
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry);
            while more != 0 {
                let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                parents.push((
                    entry.th32ProcessID,
                    entry.th32ParentProcessID,
                    String::from_utf16_lossy(&entry.szExeFile[..end]),
                ));
                more = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        let started = |pid: u32| unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return None;
            }
            let when = started_of(process);
            CloseHandle(process);
            when
        };
        let mut out = Vec::new();
        let mut at = std::process::id();
        for _ in 0..32 {
            let Some((pid, parent, name)) = parents.iter().find(|p| p.0 == at) else { break };
            let Some(when) = started(*pid) else { break };
            out.push((*pid, name.clone(), when));
            if *parent == 0 || *parent == *pid {
                break;
            }
            at = *parent;
        }
        out
    }

    pub fn list() -> Vec<Proc> {
        let mut out = Vec::new();
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return out;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry);
            while more != 0 {
                let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let mut proc = Proc {
                    pid: entry.th32ProcessID,
                    parent: entry.th32ParentProcessID,
                    name: String::from_utf16_lossy(&entry.szExeFile[..end]),
                    cwd: None,
                    exe: None,
                    command: None,
                    started: None,
                };
                let process = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, proc.pid);
                if !process.is_null() {
                    if let Some(params) = parameters_at(process) {
                        proc.cwd = parameter_from(process, params, CWD_IN_PARAMETERS).map(|text| fold(&PathBuf::from(text)));
                        proc.command = parameter_from(process, params, COMMAND_IN_PARAMETERS);
                    }
                    proc.exe = exe_of(process);
                    proc.started = started_of(process);
                    CloseHandle(process);
                } else {
                    // Fewer rights are enough to learn which program it is.
                    let limited = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, proc.pid);
                    if !limited.is_null() {
                        proc.exe = exe_of(limited);
                        proc.started = started_of(limited);
                        CloseHandle(limited);
                    }
                }
                out.push(proc);
                more = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        out
    }

    /// One row of the machine's handle table, as Windows lays it out for
    /// `SystemExtendedHandleInformation`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct HandleRow {
        object: usize,
        pid: usize,
        handle: usize,
        access: u32,
        backtrace: u16,
        kind: u16,
        attributes: u32,
        reserved: u32,
    }

    /// Every open handle on the machine.
    fn handle_table() -> Option<Vec<HandleRow>> {
        use windows_sys::Wdk::System::SystemInformation::NtQuerySystemInformation;
        const EXTENDED_HANDLES: i32 = 64;
        const TOO_SMALL: i32 = 0xC000_0004_u32 as i32;
        let mut size: usize = 8 << 20;
        loop {
            // Whole words, so the rows are aligned.
            let mut buffer: Vec<u64> = vec![0; size / 8];
            let mut needed = 0u32;
            let status = unsafe {
                NtQuerySystemInformation(EXTENDED_HANDLES, buffer.as_mut_ptr() as *mut c_void, (buffer.len() * 8) as u32, &mut needed)
            };
            if status == TOO_SMALL {
                size = (needed as usize).max(size * 2) + (1 << 20);
                if size > 1 << 30 {
                    return None;
                }
                continue;
            }
            if status < 0 {
                return None;
            }
            let count = buffer[0] as usize;
            let room = (buffer.len() * 8).saturating_sub(16) / std::mem::size_of::<HandleRow>();
            // SAFETY: the rows start after two words and `count` is capped by
            // what the buffer holds.
            let rows = unsafe { std::slice::from_raw_parts(buffer.as_ptr().add(2) as *const HandleRow, count.min(room)) };
            return Some(rows.to_vec());
        }
    }

    /// The name of a file handle in this process, when it is a file on a disk.
    unsafe fn disk_file_name(handle: HANDLE, buffer: &mut [u16]) -> Option<String> {
        use windows_sys::Win32::Storage::FileSystem::{GetFileType, GetFinalPathNameByHandleW, FILE_TYPE_DISK};
        // Answered from the device alone, so it cannot wait on a pipe.
        if GetFileType(handle) != FILE_TYPE_DISK {
            return None;
        }
        let len = GetFinalPathNameByHandleW(handle, buffer.as_mut_ptr(), buffer.len() as u32, 0) as usize;
        if len == 0 || len >= buffer.len() {
            return None;
        }
        let name = String::from_utf16_lossy(&buffer[..len]);
        Some(name.strip_prefix(r"\\?\").map(String::from).unwrap_or(name))
    }

    /// One handle to look at: the process that has it, and its value there.
    #[derive(Clone, Copy)]
    struct Wanted {
        process: usize,
        handle: usize,
        pid: u32,
    }

    /// Look at `wanted` on a helper thread, and report the ones under `roots`,
    /// together with any process handles still referenced by abandoned threads
    /// so the caller can safely close all other handles.
    fn names_under(wanted: Vec<Wanted>, roots: &[String]) -> (Vec<(u32, String)>, Vec<usize>) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS};
        let wanted = Arc::new(wanted);
        let roots = Arc::new(roots.to_vec());
        let found: Arc<Mutex<Vec<(u32, String)>>> = Arc::default();
        let mut start = 0usize;
        let mut abandoned = 0;
        let mut leaked_procs: Vec<usize> = Vec::new();
        let began = Instant::now();
        while start < wanted.len() && abandoned < 4 && began.elapsed() < Duration::from_secs(10) {
            let next = Arc::new(AtomicUsize::new(start));
            let finished = Arc::new(AtomicUsize::new(0));
            let cancel = Arc::new(AtomicBool::new(false));
            {
                let (wanted, roots, found, next, finished, cancel) =
                    (wanted.clone(), roots.clone(), found.clone(), next.clone(), finished.clone(), cancel.clone());
                std::thread::spawn(move || {
                    let mut buffer = vec![0u16; 1024];
                    for i in next.load(Ordering::SeqCst)..wanted.len() {
                        if cancel.load(Ordering::Acquire) {
                            break;
                        }
                        next.store(i, Ordering::SeqCst);
                        let w = wanted[i];
                        let mut copy: HANDLE = std::ptr::null_mut();
                        // SAFETY: a failed duplication leaves `copy` null.
                        let ok = unsafe {
                            DuplicateHandle(
                                w.process as HANDLE,
                                w.handle as HANDLE,
                                GetCurrentProcess(),
                                &mut copy,
                                0,
                                0,
                                DUPLICATE_SAME_ACCESS,
                            )
                        };
                        if ok == 0 || copy.is_null() {
                            continue;
                        }
                        let name = unsafe { disk_file_name(copy, &mut buffer) };
                        unsafe { CloseHandle(copy) };
                        if let Some(name) = name {
                            if roots.iter().any(|r| super::within(&fold(&PathBuf::from(&name)), r)) {
                                found.lock().unwrap_or_else(|p| p.into_inner()).push((w.pid, name));
                            }
                        }
                    }
                    finished.store(1, Ordering::SeqCst);
                });
            }
            let mut seen = start;
            let mut since = Instant::now();
            loop {
                std::thread::sleep(Duration::from_millis(5));
                if finished.load(Ordering::SeqCst) == 1 {
                    start = wanted.len();
                    break;
                }
                let now_at = next.load(Ordering::SeqCst);
                if now_at != seen {
                    seen = now_at;
                    since = Instant::now();
                } else if since.elapsed() > Duration::from_millis(250) {
                    // Stuck on one handle: tell the helper to stop if it
                    // unblocks later, keep its process handle open, and move on.
                    cancel.store(true, Ordering::Release);
                    if let Some(stuck) = wanted.get(now_at) {
                        leaked_procs.push(stuck.process);
                    }
                    abandoned += 1;
                    start = now_at + 1;
                    break;
                }
            }
        }
        let mut out = found.lock().unwrap_or_else(|p| p.into_inner()).clone();
        out.sort();
        out.dedup();
        (out, leaked_procs)
    }

    pub fn open_under(roots: &[String]) -> Vec<(u32, String)> {
        use std::collections::HashMap;
        use windows_sys::Win32::System::Threading::PROCESS_DUP_HANDLE;
        let say = |what: &str| {
            if crate::trace::on() {
                eprintln!("xt-trace: open files: {what}");
            }
        };
        let me = std::process::id() as usize;
        // Which kind number files have on this machine: ask about one of ours,
        // opened before the table is read.
        let Ok(probe) = std::fs::File::open(std::env::current_exe().unwrap_or_default()) else { return Vec::new() };
        let probe_handle = {
            use std::os::windows::io::AsRawHandle;
            probe.as_raw_handle() as usize
        };
        let Some(table) = handle_table() else {
            say("the handle table could not be read");
            return Vec::new();
        };
        let Some(file_kind) = table.iter().find(|r| r.pid == me && r.handle == probe_handle).map(|r| r.kind) else {
            say(&format!("this process's own file handle {probe_handle:#x} is not in the table of {} rows", table.len()));
            return Vec::new();
        };
        drop(probe);
        let mut processes: HashMap<usize, HANDLE> = HashMap::new();
        let mut wanted = Vec::new();
        for row in table.iter().filter(|r| r.kind == file_kind && r.pid != me && r.pid > 4) {
            let process = *processes.entry(row.pid).or_insert_with(|| {
                // Null for processes of other users and protected ones.
                unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, row.pid as u32) }
            });
            if !process.is_null() {
                wanted.push(Wanted { process: process as usize, handle: row.handle, pid: row.pid as u32 });
            }
        }
        let asked = wanted.len();
        let (found, leaked) = names_under(wanted, roots);
        if crate::trace::on() {
            eprintln!(
                "xt-trace: handle table {} rows, file kind {file_kind}, {asked} file handles of {} processes asked, {} under the wires",
                table.len(),
                processes.values().filter(|h| !h.is_null()).count(),
                found.len()
            );
        }
        // Close every process handle except the rare one an abandoned thread
        // may still be blocked inside DuplicateHandle on.
        for h in processes.into_values() {
            if !h.is_null() && !leaked.contains(&(h as usize)) {
                unsafe { CloseHandle(h) };
            }
        }
        found
    }

    /// A Windows job that holds this process and everything it starts, set to
    /// end them all when its last handle closes. This process holds the only
    /// handle, so that is when this process ends.
    pub struct Job(HANDLE);

    impl Job {
        fn limit(&self, flags: u32) -> bool {
            unsafe {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = flags;
                SetInformationJobObject(
                    self.0,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) != 0
            }
        }

        /// Whether this process is in a job that ends everything in it when it
        /// is closed, and lets nothing leave.
        pub fn holds_this_process() -> bool {
            unsafe {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                let found = QueryInformationJobObject(
                    std::ptr::null_mut(),
                    JobObjectExtendedLimitInformation,
                    &mut info as *mut _ as *mut c_void,
                    std::mem::size_of_val(&info) as u32,
                    std::ptr::null_mut(),
                ) != 0;
                let flags = info.BasicLimitInformation.LimitFlags;
                found
                    && flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0
                    && flags & (JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK) == 0
            }
        }

        pub fn around_this_process() -> Job {
            unsafe {
                let job = Job(CreateJobObjectW(std::ptr::null(), std::ptr::null()));
                // A process started to outlive this one on purpose (see
                // `spawn_detached`) may leave the job; nothing else does.
                if !job.0.is_null() && job.limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK) {
                    // Refused only where jobs cannot be nested; the command
                    // then runs as it did before, untied.
                    if AssignProcessToJobObject(job.0, GetCurrentProcess()) != 0 {
                        JOB.store(job.0 as usize, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                job
            }
        }

        /// The CPU time of every process that has been in the job, in
        /// 100 ns units. `None` when this process is not in it.
        pub fn resources(&self) -> (u64, u64) {
            if self.0.is_null() {
                return (0, 0);
            }
            unsafe {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                if QueryInformationJobObject(
                    self.0,
                    JobObjectExtendedLimitInformation,
                    &mut info as *mut _ as *mut c_void,
                    std::mem::size_of_val(&info) as u32,
                    std::ptr::null_mut(),
                ) == 0
                {
                    return (0, 0);
                }
                (
                    info.PeakJobMemoryUsed as u64,
                    info.IoInfo.ReadTransferCount.saturating_add(info.IoInfo.WriteTransferCount),
                )
            }
        }
        pub fn cpu(&self) -> Option<u64> {
            if self.0.is_null() || JOB.load(std::sync::atomic::Ordering::Relaxed) != self.0 as usize {
                return None;
            }
            unsafe {
                let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                let ok = QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    &mut info as *mut _ as *mut c_void,
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                ) != 0;
                (ok && info.TotalProcesses > 0).then(|| (info.TotalUserTime + info.TotalKernelTime) as u64)
            }
        }

        /// Stop ending the processes when the handle closes.
        pub fn let_go(&self) {
            if !self.0.is_null() {
                self.limit(0);
            }
        }
    }
}

#[cfg(not(all(windows, target_pointer_width = "64")))]
mod imp {
    use super::Proc;

    pub fn long_path(_path: &std::path::Path) -> Option<std::path::PathBuf> {
        None
    }

    pub fn list() -> Vec<Proc> {
        Vec::new()
    }

    /// This process and the ones that started it, from `/proc` where there
    /// is one: (pid, program, start time in the system's clock ticks).
    pub fn ancestors() -> Vec<(u32, String, u64)> {
        let mut out = Vec::new();
        let mut at = std::process::id();
        for _ in 0..32 {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{at}/stat")) else { break };
            // `pid (name) state ppid ...`; the name may hold spaces and brackets.
            let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else { break };
            let name = stat[open + 1..close].to_string();
            let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
            let (Some(parent), Some(started)) =
                (rest.get(1).and_then(|p| p.parse::<u32>().ok()), rest.get(19).and_then(|s| s.parse::<u64>().ok()))
            else {
                break;
            };
            out.push((at, name, started));
            if parent == 0 || parent == at {
                break;
            }
            at = parent;
        }
        out
    }

    pub fn open_under(_roots: &[String]) -> Vec<(u32, String)> {
        Vec::new()
    }

    pub struct Job;

    impl Job {
        pub fn holds_this_process() -> bool {
            false
        }

        pub fn around_this_process() -> Job {
            Job
        }

        pub fn let_go(&self) {}

        pub fn resources(&self) -> (u64, u64) {
            (0, 0)
        }
        pub fn cpu(&self) -> Option<u64> {
            None
        }
    }

    pub fn variable_of(_pid: u32, _name: &str) -> Option<String> {
        None
    }

    pub fn system_times() -> (u64, u64, Vec<super::ProcCpu>) {
        (0, 0, Vec::new())
    }
}

/// Read only system counters. Never enumerate processes under the scheduler lock.
#[cfg(windows)]
pub fn pressure(prev: &mut Option<(u64, u64)>) -> bool {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let (busy, total) = imp::machine();
    let cpu =
        prev.replace((busy, total)).is_some_and(|(b, t)| total > t && busy.saturating_sub(b) >= (total - t) * 9 / 10);
    let memory = unsafe {
        let mut m: MEMORYSTATUSEX = std::mem::zeroed();
        m.dwLength = std::mem::size_of_val(&m) as u32;
        GlobalMemoryStatusEx(&mut m) != 0 && (m.dwMemoryLoad >= 90 || m.ullAvailPhys < 2 << 30)
    };
    cpu || memory
}
#[cfg(not(windows))]
pub fn pressure(_: &mut Option<(u64, u64)>) -> bool {
    false
}

pub fn available_ram() -> u64 {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut m: MEMORYSTATUSEX = std::mem::zeroed();
        m.dwLength = std::mem::size_of_val(&m) as u32;
        if GlobalMemoryStatusEx(&mut m) != 0 {
            return m.ullAvailPhys;
        }
    }
    u64::MAX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_fold_and_nest_as_text() {
        let wire = fold(Path::new("X:/Repo/w/Alpha/"));
        assert_eq!(wire, "x:\\repo\\w\\alpha");
        assert!(within(&fold(Path::new(r"\\?\X:\repo\w\alpha\docs\sub")), &wire));
        assert!(within(&wire, &wire));
        assert!(!within(&fold(Path::new(r"X:\repo\w\alphabet")), &wire), "a longer name is another folder");
        assert!(!within(&wire, ""));
    }

    #[test]
    fn a_program_is_named_with_what_started_it() {
        let all: std::collections::HashMap<u32, (u32, String)> = [
            (1, (0, "explorer.exe")),
            (2, (1, "cmd.exe")),
            (3, (2, "xt.exe")),
            (4, (3, "git.exe")),
            (5, (4, "git.exe")),
            (6, (1, "game.exe")),
            (7, (99, "left.exe")),
        ]
        .into_iter()
        .map(|(pid, (parent, name))| (pid, (parent, name.to_string())))
        .collect();
        assert_eq!(started_by(5, &all), "git.exe started by xt.exe (pid 3)");
        assert_eq!(started_by(3, &all), "xt.exe", "a shell on the desktop is not what matters");
        assert_eq!(started_by(6, &all), "game.exe");
        assert_eq!(started_by(7, &all), "left.exe", "what started it has ended");
        let of = |name: &str| Contamination { share: 0.2, top: vec![(name.to_string(), 0.2)], escaped: Vec::new(), seconds: 1 };
        assert!(of(&started_by(5, &all)).names_xt() && of("xt.exe").names_xt() && !of("game.exe").names_xt());
    }

    #[test]
    fn contamination_names_mid_hold_processes_and_excludes_escaped_children() {
        let t0 = std::time::Instant::now();
        let wall0 = 1_000_000_000u64;
        let before = LoadSample {
            at: t0,
            wall_ticks: wall0,
            busy: 1_000,
            total: 10_000,
            ours: Some(100),
            others: vec![ProcCpu { pid: 10, name: "idle.exe".into(), created: wall0 - 500_000_000, cpu: 500 }],
        };
        // Short-lived culprit started mid-hold and exited before `after`, plus
        // an escaped child of this run that used 40% of total CPU.
        let mid_snap = vec![
            ProcCpu { pid: 10, name: "idle.exe".into(), created: wall0 - 500_000_000, cpu: 520 },
            ProcCpu { pid: 20, name: "short.exe".into(), created: wall0 + 10, cpu: 1_500 },
            ProcCpu { pid: 30, name: "child.exe".into(), created: wall0 + 20, cpu: 4_000 },
        ];
        let after = LoadSample {
            at: t0 + std::time::Duration::from_secs(10),
            wall_ticks: wall0 + 100_000_000,
            // Total delta = 10_000; busy delta = 6_000; ours = 500; escaped = 4_000 -> external = 1_500 (15%).
            busy: 7_000,
            total: 20_000,
            ours: Some(600),
            others: vec![ProcCpu { pid: 10, name: "idle.exe".into(), created: wall0 - 500_000_000, cpu: 520 }],
        };
        let mut escaped = std::collections::HashSet::new();
        escaped.insert((30, wall0 + 20));
        let c = contamination_across(&before, &[mid_snap], &after, &escaped).unwrap();
        assert!((c.share - 0.15).abs() < 0.001, "share={}", c.share);
        assert_eq!(c.top.len(), 1);
        assert_eq!(c.top[0].0, "short.exe");
        let text = c.describe();
        assert!(text.starts_with("contaminated:") && text.contains("short.exe 15%") && text.contains("whole machine"), "{text}");
        assert!(text.contains("child.exe 40%") && text.contains("belonged to this run"), "{text}");

        // Under 5% total CPU is reported as clean, even at the 3% idle floor.
        let quiet_after = LoadSample {
            at: t0 + std::time::Duration::from_secs(10),
            wall_ticks: wall0 + 100_000_000,
            busy: 1_800,
            total: 20_000,
            ours: Some(600),
            others: vec![ProcCpu { pid: 10, name: "idle.exe".into(), created: wall0 - 500_000_000, cpu: 800 }],
        };
        let q = contamination(&before, &quiet_after).unwrap();
        assert!(q.describe().starts_with("clean:") && q.describe().contains("3.0%"), "{}", q.describe());
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn this_process_is_listed_with_its_working_folder() {
        let me = std::process::id();
        let all = list();
        let mine = all.iter().find(|p| p.pid == me).expect("this process is in the list");
        let here = fold(&std::env::current_dir().unwrap());
        assert_eq!(mine.cwd.as_deref(), Some(here.as_str()));
        let this_program = fold(&std::env::current_exe().unwrap());
        assert_eq!(mine.exe.as_deref(), Some(this_program.as_str()));
        assert!(mine.name.to_lowercase().ends_with(".exe") && mine.parent != 0);
    }
}
