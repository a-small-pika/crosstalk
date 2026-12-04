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
/// `all`, or is a newer process that was given the same number.
pub fn is_orphan(proc: &Proc, all: &[Proc]) -> bool {
    if proc.parent == 0 {
        return false;
    }
    match all.iter().find(|p| p.pid == proc.parent && p.pid != proc.pid) {
        None => true,
        Some(parent) => matches!((parent.started, proc.started), (Some(p), Some(c)) if p > c + 1),
    }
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

/// The agent session a process belongs to: its `XT_SESSION` variable, which
/// Claude Code's session-start hook sets and every process started from
/// that session, through xt or not, inherits.
pub fn session_of(pid: u32) -> Option<String> {
    imp::variable_of(pid, "XT_SESSION").map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// The machine's CPU time, and this run's, at one moment: two of these say
/// how much of the machine other processes used in between.
pub struct LoadSample {
    at: std::time::Instant,
    /// Busy time of every CPU together, in 100 ns units.
    busy: u64,
    /// Busy and idle time of every CPU together.
    total: u64,
    /// The CPU time of this run's processes (the tie's job), if it can be told.
    ours: Option<u64>,
    /// Each other process: (pid, program, CPU time).
    others: Vec<(u32, String, u64)>,
}

/// What other processes used of the machine while a run held every slot.
pub struct Contamination {
    /// Their share of all the CPU time there was, from 0 to 1.
    pub share: f64,
    /// The programs that used most, with their share.
    pub top: Vec<(String, f64)>,
    pub seconds: u64,
}

impl Contamination {
    pub fn describe(&self) -> String {
        let pct = self.share * 100.0;
        let top = match self.top.is_empty() {
            true => String::new(),
            false => format!(
                " ({})",
                self.top.iter().map(|(p, s)| format!("{p} {:.0}%", s * 100.0)).collect::<Vec<_>>().join(", ")
            ),
        };
        match pct < 2.0 {
            true => format!("clean: other processes used {pct:.1}% of the CPU in the {} s it held every slot", self.seconds),
            false => format!(
                "contaminated: {pct:.0}% CPU from other processes in the {} s it held every slot{top}; a timing taken now is not comparable with a clean one",
                self.seconds
            ),
        }
    }
}

/// How much of the machine processes outside the run used between two
/// samples. `None` where it cannot be told, as when the run's own CPU time
/// is not known.
pub fn contamination(before: &LoadSample, after: &LoadSample) -> Option<Contamination> {
    let total = after.total.checked_sub(before.total).filter(|t| *t > 0)?;
    let busy = after.busy.saturating_sub(before.busy);
    let ours = after.ours?.saturating_sub(before.ours?);
    let share = (busy.saturating_sub(ours) as f64 / total as f64).clamp(0.0, 1.0);
    let mut used: Vec<(String, u64)> = Vec::new();
    for (pid, program, cpu) in &after.others {
        let Some((_, _, was)) = before.others.iter().find(|(p, n, _)| p == pid && n == program) else { continue };
        let delta = cpu.saturating_sub(*was);
        match used.iter_mut().find(|(p, _)| p == program) {
            Some(entry) => entry.1 += delta,
            None => used.push((program.clone(), delta)),
        }
    }
    used.sort_by(|a, b| b.1.cmp(&a.1));
    let top = used
        .into_iter()
        .map(|(p, d)| (p, d as f64 / total as f64))
        .filter(|(_, s)| *s >= 0.01)
        .take(3)
        .collect();
    Some(Contamination { share, top, seconds: after.at.duration_since(before.at).as_secs() })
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
    const READERS: [&str; 14] =
        ["tail", "head", "cat", "less", "more", "grep", "egrep", "fgrep", "rg", "sleep", "watch", "timeout", "ping", "tee"];
    let name = proc.name.to_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    if READERS.contains(&stem) {
        return true;
    }
    // PowerShell's own `tail -f`.
    let command = proc.command.as_deref().unwrap_or("").to_lowercase();
    matches!(stem, "powershell" | "pwsh") && command.contains("get-content") && command.contains("-wait")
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

impl Tie {
    pub fn new() -> Tie {
        Tie(imp::Job::around_this_process())
    }

    pub fn finished(self) {
        self.0.let_go();
    }

    /// The machine's CPU time and this run's, now.
    pub fn sample(&self) -> LoadSample {
        let (busy, total, others) = imp::system_times();
        LoadSample { at: std::time::Instant::now(), busy, total, ours: self.0.cpu(), others }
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
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, GetSystemTimes, OpenProcess, QueryFullProcessImageNameW,
        PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
    };

    fn ticks(t: &FILETIME) -> u64 {
        ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64
    }

    /// The machine's busy and total CPU time, and each process's CPU time
    /// but those in this process's job.
    pub fn system_times() -> (u64, u64, Vec<(u32, String, u64)>) {
        let mut others = Vec::new();
        unsafe {
            let (mut idle, mut kernel, mut user): (FILETIME, FILETIME, FILETIME) = std::mem::zeroed();
            if GetSystemTimes(&mut idle, &mut kernel, &mut user) == 0 {
                return (0, 0, others);
            }
            // Kernel time includes idle time.
            let total = ticks(&kernel) + ticks(&user);
            let busy = total.saturating_sub(ticks(&idle));
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot != INVALID_HANDLE_VALUE {
                let mut entry: PROCESSENTRY32W = std::mem::zeroed();
                entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
                let mut more = Process32FirstW(snapshot, &mut entry);
                while more != 0 {
                    let pid = entry.th32ProcessID;
                    let process = if pid == 0 { std::ptr::null_mut() } else { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
                    if !process.is_null() {
                        let ours = in_same_job(process);
                        let mut times: [FILETIME; 4] = std::mem::zeroed();
                        let (created, rest) = times.split_at_mut(1);
                        let (exited, rest) = rest.split_at_mut(1);
                        let (in_kernel, in_user) = rest.split_at_mut(1);
                        if !ours && GetProcessTimes(process, &mut created[0], &mut exited[0], &mut in_kernel[0], &mut in_user[0]) != 0 {
                            let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                            others.push((pid, name, ticks(&in_kernel[0]) + ticks(&in_user[0])));
                        }
                        CloseHandle(process);
                    }
                    more = Process32NextW(snapshot, &mut entry);
                }
                CloseHandle(snapshot);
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

    /// The working folder of an open process, as that process spells it.
    unsafe fn cwd_of(process: HANDLE) -> Option<String> {
        parameter_of(process, CWD_IN_PARAMETERS).map(|text| fold(&PathBuf::from(text)))
    }

    /// One text among an open process's start-up parameters.
    unsafe fn parameter_of(process: HANDLE, at: usize) -> Option<String> {
        let parameters = parameters_at(process)?;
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
                    proc.cwd = cwd_of(process);
                    proc.exe = exe_of(process);
                    proc.command = parameter_of(process, COMMAND_IN_PARAMETERS);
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
    unsafe fn disk_file_name(handle: HANDLE) -> Option<String> {
        use windows_sys::Win32::Storage::FileSystem::{GetFileType, GetFinalPathNameByHandleW, FILE_TYPE_DISK};
        // Answered from the device alone, so it cannot wait on a pipe.
        if GetFileType(handle) != FILE_TYPE_DISK {
            return None;
        }
        let mut buffer = vec![0u16; 1024];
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

    /// Look at `wanted` on a helper thread, and report the ones under `roots`.
    /// The thread says how far it has got; if it stops moving, it is waiting
    /// on a handle that will not answer, and is left behind while a new
    /// helper carries on after that handle.
    fn names_under(wanted: Vec<Wanted>, roots: &[String]) -> Vec<(u32, String)> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS};
        let wanted = Arc::new(wanted);
        let roots = Arc::new(roots.to_vec());
        let found: Arc<Mutex<Vec<(u32, String)>>> = Arc::default();
        let mut start = 0usize;
        let mut abandoned = 0;
        let began = Instant::now();
        while start < wanted.len() && abandoned < 4 && began.elapsed() < Duration::from_secs(10) {
            let next = Arc::new(AtomicUsize::new(start));
            let finished = Arc::new(AtomicUsize::new(0));
            {
                let (wanted, roots, found, next, finished) =
                    (wanted.clone(), roots.clone(), found.clone(), next.clone(), finished.clone());
                std::thread::spawn(move || {
                    for i in next.load(Ordering::SeqCst)..wanted.len() {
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
                        let name = unsafe { disk_file_name(copy) };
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
                    // Stuck on one handle: leave the helper and go on after it.
                    abandoned += 1;
                    start = now_at + 1;
                    break;
                }
            }
        }
        let mut out = found.lock().unwrap_or_else(|p| p.into_inner()).clone();
        out.sort();
        out.dedup();
        out
    }

    pub fn open_under(roots: &[String]) -> Vec<(u32, String)> {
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
        let mut processes: Vec<(usize, HANDLE)> = Vec::new();
        let mut wanted = Vec::new();
        for row in table.iter().filter(|r| r.kind == file_kind && r.pid != me && r.pid > 4) {
            let process = match processes.iter().find(|(pid, _)| *pid == row.pid) {
                Some((_, h)) => *h,
                None => {
                    // Null for processes of other users and protected ones.
                    let h = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, row.pid as u32) };
                    processes.push((row.pid, h));
                    h
                }
            };
            if !process.is_null() {
                wanted.push(Wanted { process: process as usize, handle: row.handle, pid: row.pid as u32 });
            }
        }
        let asked = wanted.len();
        let found = names_under(wanted, roots);
        if crate::trace::on() {
            eprintln!(
                "xt-trace: handle table {} rows, file kind {file_kind}, {asked} file handles of {} processes asked, {} under the wires",
                table.len(),
                processes.iter().filter(|(_, h)| !h.is_null()).count(),
                found.len()
            );
        }
        // A helper left waiting may still use its process handle: those few
        // stay open until this process ends.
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

    pub fn open_under(_roots: &[String]) -> Vec<(u32, String)> {
        Vec::new()
    }

    pub struct Job;

    impl Job {
        pub fn around_this_process() -> Job {
            Job
        }

        pub fn let_go(&self) {}

        pub fn cpu(&self) -> Option<u64> {
            None
        }
    }

    pub fn variable_of(_pid: u32, _name: &str) -> Option<String> {
        None
    }

    pub fn system_times() -> (u64, u64, Vec<(u32, String, u64)>) {
        (0, 0, Vec::new())
    }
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
