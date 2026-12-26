//! The copy-on-write volume, when it lives in a virtual disk file: creating
//! it, removing it, and re-attaching it. Windows does not re-attach such a
//! file after a reboot, so Crosstalk does it the first time it is needed.
//!
//! Creating and removing need administrator rights. `xt` asks Windows for
//! them with the usual consent prompt and runs only the script it prints.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use crate::procs::windows_powershell;

fn powershell(script: &str) -> Result<String> {
    let out = windows_powershell()
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::null())
        .output()
        .context("could not start powershell.exe")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A path inside a single-quoted PowerShell string.
fn quoted(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

fn is_elevated() -> bool {
    powershell(
        "([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent())\
         .IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)",
    )
    .map(|s| s.trim() == "True")
    .unwrap_or(false)
}

/// Run `script` with administrator rights and return what it printed.
/// Windows shows its consent prompt unless this process is already elevated.
fn run_as_admin(script: &str) -> Result<String> {
    let log = std::env::temp_dir().join(format!("xt-volume-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    // Everything the script prints, and any error, goes to the log: an
    // elevated window is separate from this one.
    let wrapped = format!(
        "$ErrorActionPreference = 'Stop'\n& {{\ntry {{\n{script}\n'XT-OK'\n}} catch {{ 'XT-ERROR: ' + $_.Exception.Message }}\n}} *> '{}'\n",
        quoted(&log)
    );
    let utf16: Vec<u8> = wrapped.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let encoded = base64(&utf16);
    let status = if is_elevated() {
        windows_powershell()
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
            .stdin(Stdio::null())
            .status()
    } else {
        eprintln!("crosstalk: asking Windows for administrator rights (approve the prompt to continue)");
        let launcher = format!(
            "Start-Process powershell.exe -Verb RunAs -Wait -WindowStyle Hidden \
             -ArgumentList '-NoProfile','-NonInteractive','-EncodedCommand','{encoded}'"
        );
        windows_powershell()
            .args(["-NoProfile", "-NonInteractive", "-Command", &launcher])
            .stdin(Stdio::null())
            .status()
    }
    .context("could not start powershell.exe")?;
    let text = std::fs::read_to_string(&log)
        .or_else(|_| {
            // PowerShell 5 writes redirected output as UTF-16.
            std::fs::read(&log).map(|b| {
                let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&units)
            })
        })
        .unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    let text = text.trim_start_matches('\u{feff}').trim().to_string();
    if !status.success() || text.is_empty() {
        bail!("administrator rights were not granted, so nothing was changed");
    }
    if let Some(at) = text.find("XT-ERROR: ") {
        bail!("{}", text[at + 10..].trim());
    }
    if !text.contains("XT-OK") {
        bail!("the step did not finish:\n{text}");
    }
    Ok(text.replace("XT-OK", "").trim().to_string())
}

pub struct CreatePlan {
    pub file: PathBuf,
    pub size_gb: u64,
    pub letter: char,
    /// Reserve the whole size at once instead of growing as used.
    pub fixed: bool,
}

/// The exact script `create` runs with administrator rights.
pub fn create_script(plan: &CreatePlan) -> String {
    let user = format!(
        "{}\\{}",
        std::env::var("USERDOMAIN").unwrap_or_default(),
        std::env::var("USERNAME").unwrap_or_default()
    );
    let file = quoted(&plan.file);
    let letter = plan.letter.to_ascii_uppercase();
    let kind = match plan.fixed {
        true => "-Fixed".to_string(),
        // Small blocks, so that compacting can give freed room back.
        false => format!("-Dynamic -BlockSizeBytes {BLOCK_BYTES}"),
    };
    format!(
        "if (Test-Path -LiteralPath '{file}') {{ throw 'Refusing: {file} already exists.' }}
if (Test-Path -LiteralPath '{letter}:\\') {{ throw 'Refusing: drive {letter}: is already in use.' }}
New-Item -ItemType Directory -Force -Path (Split-Path -Parent '{file}') | Out-Null
New-VHD -Path '{file}' -SizeBytes {bytes} {kind} | Out-Null
$disk = Mount-VHD -Path '{file}' -Passthru | Get-Disk
if ($disk.PartitionStyle -ne 'RAW' -or $disk.Location -ne '{file}') {{
    Dismount-VHD -Path '{file}'
    throw 'Unexpected disk state; nothing was formatted.'
}}
Initialize-Disk -Number $disk.Number -PartitionStyle GPT
New-Partition -DiskNumber $disk.Number -UseMaximumSize -DriveLetter {letter} | Out-Null
Format-Volume -DriveLetter {letter} -DevDrive -AllocationUnitSize 4096 -NewFileSystemLabel 'Crosstalk' | Out-Null
$acl = Get-Acl '{letter}:\\'
$rule = New-Object Security.AccessControl.FileSystemAccessRule('{user}', 'FullControl', 'ContainerInherit,ObjectInherit', 'None', 'Allow')
$acl.AddAccessRule($rule)
Set-Acl '{letter}:\\' $acl
'Created {letter}: as a Dev Drive in {file}'",
        bytes = plan.size_gb * 1024 * 1024 * 1024,
        user = user.replace('\'', "''"),
    )
}

fn must_be_disk_file(file: &Path) -> Result<()> {
    let ext = file.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if ext != "vhdx" && ext != "vhd" {
        bail!("{} is not a .vhdx or .vhd file", file.display());
    }
    if !file.is_absolute() {
        bail!("give the full path of the volume file");
    }
    Ok(())
}

/// Create a ReFS Dev Drive inside a new virtual disk file. It touches no
/// existing disk: it refuses if the file or the drive letter already exists.
pub fn create(plan: &CreatePlan, dry_run: bool) -> Result<String> {
    must_be_disk_file(&plan.file)?;
    if !plan.letter.is_ascii_alphabetic() {
        bail!("the drive letter must be a letter");
    }
    if plan.size_gb < 50 {
        bail!("Windows needs at least 50 GB for a Dev Drive");
    }
    if plan.file.exists() {
        bail!("{} already exists", plan.file.display());
    }
    let script = create_script(plan);
    if dry_run {
        return Ok(format!("Would run, with administrator rights:\n\n{script}"));
    }
    run_as_admin(&script)
}

/// The virtual disk file behind a drive letter. Refuses any drive that is
/// not a volume inside a virtual disk file, so a real disk is never touched.
pub fn file_for_letter(letter: char) -> Result<PathBuf> {
    if !letter.is_ascii_alphabetic() {
        bail!("the drive letter must be a letter");
    }
    let letter = letter.to_ascii_uppercase();
    let text = powershell(&format!(
        "$p = Get-Partition -DriveLetter {letter} -ErrorAction SilentlyContinue; \
         if (-not $p) {{ 'NONE' }} else {{ $d = $p | Get-Disk; \"$($d.BusType)|$($d.Location)\" }}"
    ))?;
    if text == "NONE" || text.is_empty() {
        bail!("there is no drive {letter}:");
    }
    let (bus, location) = text.split_once('|').unwrap_or((text.as_str(), ""));
    let file = PathBuf::from(location.trim());
    let is_disk_file = file
        .extension()
        .map(|e| matches!(e.to_string_lossy().to_lowercase().as_str(), "vhdx" | "vhd"))
        .unwrap_or(false);
    if bus.trim() != "File Backed Virtual" || !is_disk_file || !file.is_file() {
        bail!(
            "{letter}: is not a volume inside a virtual disk file (it is a {} disk), so xt will not remove it",
            if bus.trim().is_empty() { "physical" } else { bus.trim() }
        );
    }
    Ok(file)
}

/// The exact script `remove` runs with administrator rights.
pub fn remove_script(file: &Path) -> String {
    let file = quoted(file);
    format!(
        "$v = Get-VHD -Path '{file}'
if ($v.Attached) {{ Dismount-VHD -Path '{file}' }}
Remove-Item -LiteralPath '{file}' -Force
'Removed {file}'"
    )
}

/// Detach the volume and delete its file, with everything on it.
pub fn remove(file: &Path, dry_run: bool) -> Result<String> {
    must_be_disk_file(file)?;
    if !file.is_file() {
        bail!("{} does not exist", file.display());
    }
    let script = remove_script(file);
    if dry_run {
        return Ok(format!("Would run, with administrator rights:\n\n{script}"));
    }
    run_as_admin(&script)
}

/// Attach the volume file if `needed` (a folder on the volume) is missing.
/// Returns true when it had to attach.
pub fn ensure(file: &Path, needed: &Path) -> Result<bool> {
    let root = needed.ancestors().last().unwrap_or(needed);
    if root.exists() {
        return Ok(false);
    }
    if !file.is_file() {
        bail!(
            "the volume file {} is missing. Create it again with `xt volume create --file \"{}\"`.",
            file.display(),
            file.display()
        );
    }
    eprintln!("crosstalk: attaching {}", file.display());
    let attach = format!("Mount-VHD -Path '{}' -ErrorAction Stop", quoted(file));
    if powershell(&attach).is_err() {
        // Not allowed without administrator rights on this machine: ask for them.
        run_as_admin(&format!("Mount-VHD -Path '{}'\n'attached'", quoted(file)))
            .with_context(|| format!("could not attach {}", file.display()))?;
    }
    let started = Instant::now();
    while !root.exists() {
        if started.elapsed() > Duration::from_secs(20) {
            bail!("{} was attached but {} did not appear", file.display(), root.display());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(true)
}

/// Room on the volume the wires are on, read without starting PowerShell.
#[derive(serde::Serialize, Clone, Debug)]
pub struct Space {
    /// The volume's root, such as `X:\`.
    pub root: PathBuf,
    pub free: u64,
    pub total: u64,
    /// The repository's warning level.
    pub minimum: u64,
    pub low: bool,
    /// Below this (half the warning level) builds and plugs give back build
    /// data by themselves. Between the two levels they only warn: what they
    /// would remove is what keeps builds fast.
    #[serde(default)]
    pub act: u64,
    /// The virtual disk file the volume lives in, its size on the host disk,
    /// and how much that disk has free.
    pub file: Option<PathBuf>,
    pub file_bytes: Option<u64>,
    pub host_free: Option<u64>,
    /// The disk holding the volume's file is below `HOST_MINIMUM`. The file
    /// grows as the volume is used and never shrinks by itself, so this
    /// counts as short however much room the volume has inside.
    #[serde(default)]
    pub host_low: bool,
}

impl Space {
    /// A second drive letter alone does not make a disk ours. Match the
    /// scope used for budget accounting when measuring the rest of a disk.
    pub fn dedicated(&self) -> bool {
        self.file.is_some() && !crate::is_system_volume(&self.root)
    }

    /// Whether builds should give back room: the volume or the disk holding
    /// its file is short.
    pub fn short(&self) -> bool {
        self.low || self.host_low
    }

    /// Whether builds and plugs should give back room in passing: the volume
    /// is below the level where they act, or the disk holding its file is short.
    pub fn needs_room(&self) -> bool {
        self.free < self.act || self.host_low
    }

    /// Why nothing that writes `wanted` bytes more may start: the volume has
    /// room inside, but its file would have to grow on a disk that is full.
    /// A write that finds no room there fails, whatever the volume says it
    /// has free. The owner turns this off with `--min-free-gb 0`.
    pub fn host_refusal(&self, wanted: u64) -> Option<String> {
        use crate::repo::human;
        let (file, bytes, free) = (self.file.as_ref()?, self.file_bytes?, self.host_free?);
        let growth = self.total.saturating_sub(bytes).min(wanted);
        if self.minimum == 0 || growth == 0 || free >= growth + HOST_FLOOR {
            return None;
        }
        Some(format!(
            "The disk that holds the wires' volume is almost full: {} free, and {} on it may have to grow by {}. Writes in \
             wires can then fail, although {} shows {} free. Free room on that disk, or ask the owner to run `xt volume \
             compact`, then try again.",
            human(free),
            file.display(),
            human(growth),
            self.root.display(),
            human(self.free),
        ))
    }
}

const GB: u64 = 1 << 30;
/// The disk holding the volume's file is short below this.
pub const HOST_MINIMUM: u64 = 20 * GB;
/// What that disk must have left after the file has grown for new work.
const HOST_FLOOR: u64 = GB;
/// The block size of a volume file that grows as used. Room freed inside the
/// volume goes back to the host only a whole block at a time, and ReFS frees
/// room in pieces of about a megabyte: with Windows' default of 32 MB almost
/// no block is ever wholly free, so compacting gives back nothing.
pub const BLOCK_BYTES: u64 = 1 << 20;

/// Physical allocation (which can differ from file length on a sparse host).
#[cfg(windows)]
pub fn allocated(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let path = path.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let mut high = 0;
    // SAFETY: terminated UTF-16 path and valid output pointer.
    let low = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW(path.as_ptr(), &mut high)
    };
    (low != u32::MAX).then_some((u64::from(high) << 32) | u64::from(low))
}

#[cfg(not(windows))]
pub fn allocated(_path: &Path) -> Option<u64> {
    None
}

pub fn space(repo: &crate::repo::Repo) -> Option<Space> {
    let mut v = crate::fsclone::volume_info(&repo.cfg.wires_root).ok()?;
    if let Some(plain) = v.root.to_string_lossy().strip_prefix(r"\\?\").map(PathBuf::from) {
        v.root = plain;
    }
    // A volume of the wires' own is planned to be filled; a shared system
    // disk is only warned about when it is nearly full.
    let minimum = match (repo.cfg.min_free_gb, &repo.cfg.volume_file) {
        (Some(gb), _) => gb * GB,
        (None, Some(_)) => v.total / 100 * 15,
        (None, None) => (10 * GB).min(v.total / 10),
    };
    let file = repo.cfg.volume_file.clone().filter(|f| f.is_file());
    let file_bytes = file.as_ref().and_then(|f| std::fs::metadata(f).ok()).map(|m| m.len());
    let host_free = file
        .as_ref()
        .and_then(|f| f.parent().map(Path::to_path_buf))
        .and_then(|dir| crate::fsclone::volume_info(&dir).ok())
        .map(|h| h.free);
    let host_low = host_free.is_some_and(|h| h < HOST_MINIMUM);
    Some(Space {
        low: v.free < minimum,
        act: minimum / 2,
        root: v.root,
        free: v.free,
        total: v.total,
        minimum,
        file,
        file_bytes,
        host_free,
        host_low,
    })
}

/// What to say about the volume's room, if anything: nothing while it has
/// enough. Says which disk will stop work, and what can be done.
pub fn advice(s: &Space) -> Vec<String> {
    use crate::repo::human;
    let mut out = Vec::new();
    if s.host_low {
        let host = s.file.as_ref().and_then(|f| f.parent()).and_then(|p| crate::fsclone::volume_info(p).ok());
        let host = host.map(|v| v.root.display().to_string()).unwrap_or_else(|| "the disk holding it".into());
        out.push(format!(
            "The volume's file {} takes {} of {host}, which has only {} free. The file grows as the volume is used and never shrinks by itself: builds and plugs now give back build data nothing has used for a day, and `xt volume compact` (administrator rights, every wire idle) returns the room freed inside to {host}.",
            s.file.as_ref().map(|f| f.display().to_string()).unwrap_or_default(),
            human(s.file_bytes.unwrap_or(0)),
            human(s.host_free.unwrap_or(0)),
        ));
    }
    if s.short() {
        out.push("Inspect xt gc --dry-run --reclaim for idle Cargo caches. Use xt build --scratch NAME for external output. Never create unmanaged offloads.".into());
    }
    if !s.low {
        return out;
    }
    out.push(format!(
        "The wires' volume {} has {} free of {}, below the {} this repository warns at. Builds in wires fail when it is full, whatever the other disks have.",
        s.root.display(),
        human(s.free),
        human(s.total),
        human(s.minimum)
    ));
    out.push("`xt du` shows what each wire owns; use `xt wire trim` in your finished wire. The owner can run `xt gc --landed` to remove landed wires and idle surplus slots.".into());
    out.push(
        format!(
            "Builds and plugs give back room by themselves below {}: compiles the cache keeps and the build slots' incremental state, least recently used first, \
             stopping when removing more would free little. Ask the owner to run `xt cache --trim` and `xt build --trim` for shared cleanup.",
            human(s.act)
        ),
    );
    if let (Some(file), Some(host_free)) = (&s.file, s.host_free) {
        let host = file.parent().and_then(|p| crate::fsclone::volume_info(p).ok()).map(|v| v.root.display().to_string());
        let host = host.unwrap_or_else(|| "its host disk".into());
        // Room to grow while leaving the host a margin of its own.
        let spare = host_free.saturating_sub(20 * GB);
        if spare >= 10 * GB {
            let to = (s.total + spare.min(s.total)) / GB / 10 * 10;
            out.push(format!(
                "The volume can grow: {host} has {} free. `xt volume grow --size-gb {to}` makes it larger; it asks for administrator rights and needs every wire idle for a minute.",
                human(host_free)
            ));
        } else {
            out.push(format!("The volume cannot grow much: {host}, which holds its file, has only {} free.", human(host_free)));
        }
    }
    out
}

/// Concise disk advice for `xt status`: a single line when the volume is
/// merely below the soft warning threshold (above `act` and host disk fine),
/// and the full urgent advice once auto-trimming or host-disk limits apply.
pub fn status_advice(s: &Space) -> Vec<String> {
    if !s.short() {
        return Vec::new();
    }
    if s.needs_room() {
        return advice(s);
    }
    use crate::repo::human;
    vec![format!(
        "{} has {} free of {} (warns below {}; auto-trims below {}). Run `xt du` or `xt doctor` for breakdown and growth options.",
        s.root.display(),
        human(s.free),
        human(s.total),
        human(s.minimum),
        human(s.act),
    )]
}

/// Refuse while anything uses the volume: it is detached for a moment.
fn must_be_idle(root: &Path) -> Result<()> {
    let mut busy = Vec::new();
    {
        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if name == "$recycle.bin" || name == "system volume information" || !entry.path().is_dir() {
                continue;
            }
            if crate::wire::is_in_use(&entry.path()) {
                busy.push(entry.path().display().to_string());
            }
        }
    }
    let folded = crate::procs::fold(root);
    let mut holders: Vec<_> = crate::procs::open_under(std::slice::from_ref(&folded))
        .into_iter()
        .map(|(pid, p)| format!("pid {pid} {p}"))
        .collect();
    for p in crate::procs::list() {
        if [p.cwd.as_ref(), p.exe.as_ref()]
            .into_iter()
            .flatten()
            .any(|path| crate::procs::within(path, &folded))
        {
            holders.push(format!("{} (pid {})", p.name, p.pid));
        }
    }
    holders.sort();
    holders.dedup();
    busy.extend(holders.into_iter().take(8));
    if !busy.is_empty() {
        bail!(
            "these folders on the volume are in use: {}. The volume is detached for a moment, so stop the agents, builds and terminals working there first. Nothing was changed.",
            busy.join(", ")
        );
    }
    Ok(())
}

fn letter_of(root: &Path) -> Result<char> {
    root.to_string_lossy()
        .chars()
        .next()
        .filter(|c| c.is_ascii_alphabetic() && root.to_string_lossy().get(1..2) == Some(":"))
        .map(|c| c.to_ascii_uppercase())
        .context("the volume has no drive letter")
}

// No force-dismount. Even after checking jobs and open handles, the last
// decision must be an atomic Windows check on the volume itself.
fn detach(file: &str, letter: char) -> String {
    let lock = include_str!("volume_lock.ps1").replace("__DRIVE__", &letter.to_string());
    format!(r#"{lock}
$handle = Get-VolumeLock
if (!$handle) {{ throw 'XT-BUSY: Windows still reports open files. Nothing detached.' }}
try {{ Dismount-VHD -Path '{file}' }} finally {{ $handle.Dispose() }}"#)
}

fn identity(file: &str, letter: char) -> String {
    format!(r#"$v = Get-VHD -Path '{file}'
if (!$v.Attached -or $v.DiskNumber -ne (Get-Partition -DriveLetter {letter}).DiskNumber) {{
    throw 'The configured drive no longer matches the attached virtual disk.'
}}"#)
}

pub fn grow_script(file: &Path, letter: char, size_gb: u64) -> String {
    let file = quoted(file);
    format!(r#"{identity}
if ($v.Size -ge {bytes}) {{ throw 'Refusing: the volume is already {size_gb} GB or larger.' }}
{detach}
try {{ Resize-VHD -Path '{file}' -SizeBytes {bytes} }} finally {{ Mount-VHD -Path '{file}' }}
$deadline = (Get-Date).AddSeconds(30)
while (-not (Test-Path '{letter}:\') -and (Get-Date) -lt $deadline) {{ Start-Sleep -Milliseconds 250 }}
{identity}
$max = (Get-PartitionSupportedSize -DriveLetter {letter}).SizeMax
Resize-Partition -DriveLetter {letter} -Size $max
'Grew {letter}: to {size_gb} GB'"#,
        identity = identity(&file, letter),
        detach = detach(&file, letter),
        bytes = size_gb * GB,
    )
}

pub fn grow(repo: &crate::repo::Repo, size_gb: u64, dry_run: bool, queue: bool) -> Result<String> {
    let file = repo.cfg.volume_file.clone().context("this repository's wires are not on a volume in a file")?;
    must_be_disk_file(&file)?;
    let s = space(repo).context("the wires' volume cannot be read")?;
    let letter = letter_of(&s.root)?;
    if size_gb.checked_mul(GB).context("size too large")? <= s.total {
        bail!("the volume is already {} GB; give a larger --size-gb", s.total / GB);
    }
    let script = grow_script(&file, letter, size_gb);
    if dry_run {
        return Ok(format!("Would run, with administrator rights:\n\n{script}"));
    }
    operate(repo, &s, &file, &script, "grow", queue, false)
}

/// Full silently falls back to Prezeroed on a detached VHDX. Mount
/// read-only without a drive letter for the scan, then restore in finally.
pub fn compact_script(file: &Path, letter: char) -> String {
    let file = quoted(file);
    format!(r#"$before = (Get-Item -LiteralPath '{file}').Length
{identity}
Optimize-Volume -DriveLetter {letter} -ReTrim | Out-Null
{identity}
{detach}
try {{
    Mount-VHD -Path '{file}' -ReadOnly -NoDriveLetter
    Optimize-VHD -Path '{file}' -Mode Full
}} finally {{
    if ((Get-VHD -Path '{file}').Attached) {{ Dismount-VHD -Path '{file}' }}
    Mount-VHD -Path '{file}'
}}
{identity}
$after = (Get-Item -LiteralPath '{file}').Length
'Compacted {file}: ' + [math]::Round(($before - $after) / 1GB, 1) + ' GiB given back'"#,
        identity = identity(&file, letter),
        detach = detach(&file, letter),
    )
}

/// Give the host disk back the room that was freed inside the volume: a
/// volume that grows as used never shrinks by itself.
pub fn compact(repo: &crate::repo::Repo, dry_run: bool, when_idle: bool, watch: bool) -> Result<String> {
    let file = repo.cfg.volume_file.clone().context("this repository's wires are not on a volume in a file")?;
    must_be_disk_file(&file)?;
    let s = space(repo).context("the wires' volume cannot be read")?;
    let script = compact_script(&file, letter_of(&s.root)?);
    if dry_run {
        let policy = if watch { "Watch every 15 minutes. Require 8 GiB potential savings and two idle checks. Wait a day after success.\n" } else { "" };
        return Ok(format!("{policy}Would run, with administrator rights:\n\n{script}"));
    }
    operate(repo, &s, &file, &script, "compact", when_idle, watch)
}

fn operate(repo: &crate::repo::Repo, s: &Space, file: &Path, script: &str, action: &str, queue: bool, watch: bool) -> Result<String> {
    if crate::repo::is_inside(&std::env::current_dir()?, &s.root) {
        bail!("run volume maintenance from {} outside the volume", repo.main.display());
    }
    let ticket = if queue { Some(crate::admin::Ticket::take(repo, action)?) } else { None };
    if watch && !is_elevated() {
        bail!("start xt volume compact --watch in an administrator terminal outside the volume");
    }
    let _watcher = if watch {
        Some(crate::slots::try_named(repo, "compact-watch")?.context("already watching this repository")?)
    } else { None };
    let when_idle = queue || watch;
    let idle = || -> Result<_> {
        if let Some(ticket) = &ticket {
            if !ticket.first()? {
                bail!("an earlier volume request has priority")
            }
        }
        let guard = crate::slots::cold_reset(repo)?;
        let plug = crate::slots::try_named(repo, "plug-queue")?.context("plug active")?;
        let check = crate::slots::try_named(repo, "trunk-check")?.context("trunk check active")?;
        must_be_idle(&s.root)?;
        Ok((guard, plug, check))
    };
    let start = Instant::now();
    let mut quiet = false;
    let mut last = String::new();
    loop {
        if watch && crate::admin::notice(repo).is_some() {
            quiet = false;
            std::thread::sleep(Duration::from_secs(30));
            continue;
        }
        if watch {
            let current = space(repo).context("cannot recheck the wires' volume")?;
            if current.root != s.root || current.file.as_deref() != Some(file) {
                bail!("volume changed while watching. Nothing detached");
            }
            if !worth_compacting(current.file_bytes, current.total, current.free) {
                quiet = false;
                std::thread::sleep(Duration::from_secs(900));
                continue;
            }
        }
        match idle() {
            Ok(locks) if !when_idle || quiet => {
                let result = run_as_admin(script);
                drop(locks);
                if when_idle && result.as_ref().is_err_and(|e| e.to_string().starts_with("XT-BUSY:")) {
                    quiet = false;
                    if start.elapsed() >= Duration::from_secs(86400) && !watch {
                        bail!("volume still open after one day")
                    }
                    std::thread::sleep(Duration::from_secs(30));
                    continue;
                }
                let result = result?;
                if !watch { return Ok(result); }
                eprintln!("crosstalk: {result}");
                quiet = false;
                std::thread::sleep(Duration::from_secs(86400));
                continue;
            }
            Ok(_) => quiet = true,
            Err(e) if !when_idle => return Err(e),
            Err(e) => {
                quiet = false;
                if e.to_string() != last {
                    last = e.to_string();
                    eprintln!("crosstalk: waiting for volume {action}: {last}");
                }
            }
        }
        if !watch && start.elapsed() >= Duration::from_secs(86400) {
            bail!("still busy after a day. Nothing detached. {last}");
        }
        std::thread::sleep(Duration::from_secs(if watch && !quiet { 900 } else { 30 }));
    }
}

fn worth_compacting(file: Option<u64>, total: u64, free: u64) -> bool {
    file.unwrap_or(0).saturating_sub(total.saturating_sub(free)) >= 8 << 30
}

/// The block size of a volume file that grows as used, in bytes: `None` for
/// one of fixed size, or when it cannot be read.
pub fn block_size(file: &Path) -> Option<u64> {
    let text = powershell(&format!(
        "$v = Get-VHD -Path '{}' -ErrorAction Stop; if ($v.VhdType -eq 'Dynamic') {{ $v.BlockSize }}",
        quoted(file)
    ))
    .ok()?;
    text.trim().parse().ok()
}

/// Size of the file on the host disk and its capacity, in bytes.
pub fn sizes(file: &Path) -> Result<(u64, u64)> {
    let text = powershell(&format!(
        "$v = Get-VHD -Path '{}' -ErrorAction Stop; \"$($v.FileSize) $($v.Size)\"",
        quoted(file)
    ))?;
    let mut parts = text.split_whitespace().filter_map(|p| p.parse::<u64>().ok());
    Ok((parts.next().unwrap_or(0), parts.next().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn create_refuses_small_or_odd_requests() {
        let plan = |file: &str, size_gb, letter| CreatePlan { file: file.into(), size_gb, letter, fixed: false };
        assert!(create(&plan("C:\\nowhere\\xt-test.vhdx", 10, 'Q'), true).is_err());
        assert!(create(&plan("C:\\nowhere\\xt-test.txt", 100, 'Q'), true).is_err());
        assert!(create(&plan("relative.vhdx", 100, 'Q'), true).is_err());
        let shown = create(&plan("C:\\nowhere\\xt-test.vhdx", 100, 'q'), true).unwrap();
        assert!(shown.contains("-DriveLetter Q -DevDrive") && shown.contains("107374182400"));
        // A file that grows as used gets small blocks, so that compacting can give room back.
        assert!(shown.contains("-Dynamic -BlockSizeBytes 1048576"), "{shown}");
    }

    #[test]
    fn watch_requires_meaningful_savings() {
        assert!(!worth_compacting(None, 64 << 30, 32 << 30));
        assert!(!worth_compacting(Some(39 << 30), 64 << 30, 32 << 30));
        assert!(worth_compacting(Some(40 << 30), 64 << 30, 32 << 30));
    }

    #[test]
    fn compacting_retrims_the_live_volume_then_compacts_in_full() {
        let script = compact_script(Path::new("C:\\Crosstalk\\volume.vhdx"), 'X');
        let retrim = script.find("Optimize-Volume -DriveLetter X -ReTrim").unwrap();
        let detach = script.find("Dismount-VHD").unwrap();
        let full = script.find("Optimize-VHD -Path 'C:\\Crosstalk\\volume.vhdx' -Mode Full").unwrap();
        let readonly = script.find("-ReadOnly -NoDriveLetter").unwrap();
        let lock = script.find("$handle = Get-VolumeLock").unwrap();
        assert!(retrim < lock && lock < detach && detach < readonly && readonly < full, "{script}");
        assert!(script[full..].contains("finally"));
        let growth = grow_script(Path::new("C:/demo.vhdx"), 'Y', 300);
        assert!(growth.contains(r"\\.\Y:") && growth.contains("finally { Mount-VHD"));
        assert!(!script.contains("-Mode Quick"));
    }

    #[test]
    fn a_full_host_disk_refuses_only_work_that_makes_the_file_grow() {
        let space = |file: u64, host: u64| Space {
            root: PathBuf::from("X:\\"),
            free: 114 * GB,
            total: 250 * GB,
            minimum: 37 * GB,
            low: false,
            act: 18 * GB,
            file: Some(PathBuf::from("volume.vhdx")),
            file_bytes: Some(file),
            host_free: Some(host),
            host_low: host < HOST_MINIMUM,
        };
        // Room inside the volume does not help a file that cannot grow.
        let why = space(245 * GB, GB / 2).host_refusal(2 * GB).unwrap();
        assert!(why.contains("0.5 GB free") || why.contains("512"), "{why}");
        assert!(space(245 * GB, 5 * GB / 2).host_refusal(2 * GB).is_some());
        assert!(space(245 * GB, 3 * GB).host_refusal(2 * GB).is_none());
        assert!(space(245 * GB, 60 * GB).host_refusal(100 * GB).is_none(), "it grows by 5 GB at most");
        assert!(space(250 * GB, GB / 2).host_refusal(2 * GB).is_none(), "it has all the room it will take");
        assert!(Space { minimum: 0, ..space(245 * GB, 0) }.host_refusal(2 * GB).is_none(), "turned off by the owner");
        assert!(Space { host_free: None, ..space(245 * GB, 0) }.host_refusal(2 * GB).is_none());
    }

    #[test]
    fn status_advice_is_one_line_for_soft_warning_and_full_when_urgent() {
        let base = Space {
            root: PathBuf::from(r"X:\"),
            free: 20 * GB,
            total: 150 * GB,
            minimum: 22 * GB,
            low: true,
            act: 11 * GB,
            file: None,
            file_bytes: None,
            host_free: None,
            host_low: false,
        };
        let soft = status_advice(&base);
        assert_eq!(soft.len(), 1, "{soft:?}");
        assert!(soft[0].contains("auto-trims below"), "{soft:?}");

        let urgent = status_advice(&Space { free: 9 * GB, ..base.clone() });
        assert!(urgent.len() >= 3, "{urgent:?}");

        let healthy = status_advice(&Space { free: 50 * GB, low: false, ..base });
        assert!(healthy.is_empty(), "{healthy:?}");
    }
}
