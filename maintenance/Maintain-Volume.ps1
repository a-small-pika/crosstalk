# Windows PowerShell 5.1. Run only from the protected installation directory.
[CmdletBinding()]
param([switch]$CheckOnly)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$env:Path = "$env:SystemRoot\System32;$env:SystemRoot;$env:SystemRoot\System32\WindowsPowerShell\v1.0"
$env:PSModulePath = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules"
$root = $PSScriptRoot
$profileData = [IO.File]::ReadAllText((Join-Path $root 'volume.json')) | ConvertFrom-Json
$state = $profileData.state
$image = $profileData.image
$diskId = [Guid]$profileData.disk
$partId = [Guid]$profileData.partition
$drive = $profileData.drive
if ($drive -cnotmatch '^[A-Z]$') { throw 'Invalid volume letter' }
$drivePattern = '(?i)(?:\b' + $drive + ':[\\/]|/mnt/' + $drive + '/|/cygdrive/' + $drive + '/)'
$history = Join-Path $root 'maintenance.log'
$pending = Join-Path $root 'remount.pending'
$stamp = Join-Path $root 'last-success.utc'
$bootStamp = Join-Path $root 'boot.utc'
$locks = New-Object 'System.Collections.Generic.List[System.IO.FileStream]'
$preview = $CheckOnly
function Write-Status([string]$Message) {
    $line = [DateTime]::UtcNow.ToString('s') + 'Z ' + ($Message -replace '[\r\n]+',' ')
    if ($CheckOnly) { Write-Host $line; return }
    if ([IO.File]::Exists($history) -and (Get-Item -LiteralPath $history).Length -gt 1MB) {
        [IO.File]::Copy($history,$history+'.old',$true)
        [IO.File]::WriteAllText($history,'')
    }
    [IO.File]::AppendAllText($history,$line + [Environment]::NewLine)
}
function Assert-Plain([string]$FilePath) {
    while ($FilePath) {
        if (([IO.File]::GetAttributes($FilePath) -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Linked path. Refusing maintenance at $FilePath"
        }
        $FilePath = [IO.Path]::GetDirectoryName($FilePath)
    }
}
function Get-ManagedDisk {
    Assert-Plain $image
    Assert-Plain "$state\config.json"
    $cfg = [IO.File]::ReadAllText("$state\config.json") | ConvertFrom-Json
    if ($cfg.volume_file -ne $image -or $cfg.wires_root -ne $profileData.wires -or $cfg.xt_dir -ne $profileData.xt) {
        throw 'managed volume configuration has changed'
    }
    $disk = Get-VHD -Path $image
    if ($disk.VhdType -ne 'Dynamic' -or [Guid]$disk.DiskIdentifier -ne $diskId -or $disk.Path -ne $image) {
        throw 'Unexpected disk image or disk identifier'
    }
    return $disk
}
function Get-ManagedVolume {
    $disk = Get-ManagedDisk
    if (!$disk.Attached) { throw 'Disk is detached' }
    $partition = Get-Partition -DriveLetter $drive
    $vol = Get-Volume -DriveLetter $drive
    $parts = @(Get-Partition -DiskNumber $disk.DiskNumber | Where-Object Type -ne 'Reserved')
    if ($disk.DiskNumber -ne $partition.DiskNumber -or [Guid]$partition.Guid -ne $partId -or
        $parts.Count -ne 1 -or $partition.IsBoot -or $partition.IsSystem -or
        $vol.FileSystemType -ne 'ReFS' -or $vol.FileSystemLabel -ne 'Crosstalk' -or
        $vol.HealthStatus -ne 'Healthy' -or $vol.Size -le 0) { throw 'Volume identity or health check failed' }
    return $vol
}
function Restore-ManagedDisk {
    $disk = Get-ManagedDisk
    if ($disk.Attached -and [IO.File]::Exists($pending) -and (Get-Disk -Number $disk.DiskNumber).IsReadOnly) {
        Dismount-VHD -Path $image
        $disk = Get-ManagedDisk
    }
    if (!$disk.Attached) {
        if (Get-Volume | Where-Object DriveLetter -eq $drive) { throw 'Drive letter occupied by a different disk' }
        Mount-VHD -Path $image
    }
    for ($i=0; $i -lt 30 -and ![IO.Directory]::Exists($profileData.xt); $i++) { Start-Sleep -Seconds 1 }
    $null = Get-ManagedVolume
    if ((Get-Disk -Number (Get-ManagedDisk).DiskNumber).IsReadOnly) { throw 'X is not writable after maintenance' }
    if (![IO.Directory]::Exists($profileData.xt)) { throw 'Expected repository folder unavailable after mount' }
    [IO.File]::Delete($pending)
    Write-Status 'Attached and verified the managed volume on its assigned letter'
}
function Exit-WorkLocks {
    foreach ($f in $locks) { $f.Dispose() }
    $locks.Clear()
}
function Enter-WorkLocks {
    # Nonblocking byte locks overlap Rust File::try_lock and try_lock_shared.
    foreach ($name in @('locks\compact-watch.lock','slots\barrier.lock','locks\plug-queue.lock','locks\trunk-check.lock')) {
        $p = Join-Path $state $name
        Assert-Plain $p
        $file = [IO.File]::Open($p,[IO.FileMode]::Open,[IO.FileAccess]::ReadWrite,[IO.FileShare]::ReadWrite)
        $locks.Add($file)
        try { $file.Lock(0,1) } catch [IO.IOException] { Write-Status "Deferred. Lock busy $name"; return $false }
    }
    return $true
}
function Test-QueuedClient([uint32]$Id) {
    $p = Join-Path $state "maintenance-waiters\$Id.wait"
    if (![IO.File]::Exists($p)) { return $false }
    try {
        Assert-Plain $p
        $h = [IO.File]::Open($p,'Open','ReadWrite','ReadWrite')
        try {
            try { $h.Lock(0,1) } catch [IO.IOException] { return (($_.Exception.GetBaseException().HResult -band 65535) -eq 33) }
            return $false
        } finally { $h.Dispose() }
    } catch { return $false }
}
function Get-HostAllocation {
    if (!('HostAllocation' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class HostAllocation {
    [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
    static extern uint GetCompressedFileSizeW(string name, out uint high);
    public static long Size(string path) {
        uint high;
        uint low = GetCompressedFileSizeW(path, out high);
        if (low == uint.MaxValue) throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        return ((long)high << 32) | (long)low;
    }
}
'@
    }
    return [HostAllocation]::Size($image)
}
function Get-HostFree {
    return ([IO.DriveInfo]::new([IO.Path]::GetPathRoot($image))).AvailableFreeSpace
}
function Get-Window {
    param([switch]$Startup)
    if ($preview) { return }
    $window = Join-Path $root 'last-window.utc'
    if (!$Startup -and [IO.File]::Exists($window) -and [IO.File]::GetLastWriteTimeUtc($window) -gt [DateTime]::UtcNow.AddHours(-1)) { return }
    # A fixed zero-byte ticket. No job parameters or scripts are taken from Git.
    $p = Join-Path $state 'maintenance-queue\scheduled.compact'
    Assert-Plain $p
    $f = [IO.File]::Open($p,'Open','ReadWrite','ReadWrite')
    try {
        if ($f.Length -ne 0) { throw 'Unexpected maintenance ticket' }
        $f.Lock(0,1)
        [IO.File]::WriteAllText($window,[DateTime]::UtcNow.ToString('o'))
        Write-Status 'Queued compaction. New work waits while active work continues.'
        return $f
    } catch { $f.Dispose(); throw }
}
function Test-WorkQuiet {
    foreach ($sub in @('slots\line','plug-line','making')) {
        $dir = Join-Path $state $sub
        Assert-Plain $dir
        if ([IO.Directory]::GetFiles($dir).Length -gt 0) { Write-Status "Deferred. repository work pending in $sub"; return $false }
    }
    foreach ($p in Get-CimInstance Win32_Process) {
        if ($p.ProcessId -eq $PID) { continue }
        if ($p.Name -eq 'xt.exe' -and (Test-QueuedClient $p.ProcessId)) { continue }
        if ($p.ExecutablePath -like ($drive + ':\*') -or $p.CommandLine -match $drivePattern -or
            ($p.Name -eq 'xt.exe' -and $p.CommandLine -notmatch '(?:^|\s)mcp(?:\s|$)') -or
            $p.Name -in $profileData.busyPrograms) {
            Write-Status "Deferred. Active program $($p.Name) PID $($p.ProcessId)"
            return $false
        }
    }
    return $true
}
function Get-Activity {
    $stat = Get-CimInstance Win32_PerfRawData_PerfDisk_LogicalDisk -Filter "Name='$($drive):'"
    if (!$stat) { throw 'Cannot read the volume activity' }
    return [decimal]$stat.DiskReadBytesPerSec + [decimal]$stat.DiskWriteBytesPerSec
}
function Get-VolumeLock {
    # FSCTL_LOCK_VOLUME is atomic and refuses open files. Never force a dismount.
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class ManagedVolume {
    [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
    static extern SafeFileHandle CreateFile(string name, uint access, uint share, IntPtr flags, uint mode, uint attrs, IntPtr other);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool DeviceIoControl(SafeFileHandle h, uint code, IntPtr i, uint n, IntPtr o, uint m, out uint ret, IntPtr ptr);
    public static SafeFileHandle TryLock(string drive) {
        var h = CreateFile(@"\\.\" + drive + ":", 0xc0000000, 3, IntPtr.Zero, 3, 0, IntPtr.Zero);
        uint result;
        if (!h.IsInvalid && DeviceIoControl(h, 0x90018, IntPtr.Zero, 0, IntPtr.Zero, 0, out result, IntPtr.Zero)) return h;
        int error = Marshal.GetLastWin32Error();
        h.Dispose();
        if (error != 5 && error != 32 && error != 33) throw new System.ComponentModel.Win32Exception(error);
        return null;
    }
}
'@
    return [ManagedVolume]::TryLock($drive)
}
function Invoke-VolumeMaintenance {
    $bootTime = (Get-CimInstance Win32_OperatingSystem).LastBootUpTime.ToUniversalTime()
    $boot = $bootTime.ToString('o')
    $startup = !$preview -and (![IO.File]::Exists($bootStamp) -or [IO.File]::GetLastWriteTimeUtc($bootStamp) -lt $bootTime)
    $window = $null
    try {
        if ($startup) {
            # Lock on the host before mounting, even if the last hourly hold
            # happened just before a reboot. No callers need to touch the volume first.
            $window = Get-Window -Startup
            Write-Status 'Startup check started. Waiting clients remain on the host.'
        }
        $disk = Get-ManagedDisk
        if (!$disk.Attached -or [IO.File]::Exists($pending)) {
            if ($preview -or (!$startup -and ![IO.File]::Exists($pending))) {
                Write-Status 'Detached or recovery pending. No change requested.'
                return
            }
            Restore-ManagedDisk
        }
        $vol = Get-ManagedVolume
        $before = Get-HostAllocation
        $free = Get-HostFree
        $gap = [long]$before - ([long]$vol.Size - [long]$vol.SizeRemaining)
        if ($preview) {
            Write-Status "Validation only. Verified disk identity. Host allocation $before bytes. Host free $free bytes. Potential savings $gap bytes."
            Assert-Plain (Join-Path $state 'maintenance-queue\scheduled.compact')
        }
        if (!$startup -and !$preview -and [IO.File]::Exists($stamp) -and [IO.File]::GetLastWriteTimeUtc($stamp) -gt [DateTime]::UtcNow.AddDays(-1)) { return }
        if (!$preview -and $gap -lt 8GB) {
            Write-Status 'Deferred. Potential savings below 8 GiB.'
        } else {
            if (!$startup) { $window = Get-Window }
            $clock = [Diagnostics.Stopwatch]::StartNew()
            # Limit boot settling time. The optimization itself always runs
            # through verified remount. The periodic task retries busy disks.
            $budget = if ($startup) { 90 } else { 555 }
            do {
                $script:again = $false
                Invoke-QuietCheck
                if (!$window -or !$script:again -or $clock.Elapsed.TotalSeconds -ge ($budget - 45)) { break }
                Start-Sleep -Seconds 15
            } while ($clock.Elapsed.TotalSeconds -lt ($budget - 30))
        }
        if ($startup) {
            $null = Get-ManagedVolume
            if ([IO.File]::Exists($pending) -or (Get-Disk -Number (Get-ManagedDisk).DiskNumber).IsReadOnly -or
                ![IO.Directory]::Exists($profileData.xt)) { throw 'Startup mount not ready' }
            [IO.File]::WriteAllText($bootStamp,$boot)
            Write-Status 'Startup check complete. Writable volume verified. Resuming managed work.'
        }
    } finally {
        if ($window) {
            $window.Dispose()
            Write-Status 'Queue hold released.'
        }
    }
}
function Invoke-QuietCheck {
    # Retry only while safely mounted, and never sleep with build locks held.
    $script:again = $true
    try {
        if (!(Enter-WorkLocks)) { return }
        if ($preview) { Write-Status 'Build, plug, trunk check and watcher locks acquired.' }
        if (!(Test-WorkQuiet)) { return }
    } finally { Exit-WorkLocks }
    $start = Get-Activity
    Start-Sleep -Seconds 30
    $delta = (Get-Activity) - $start
    if ($delta -lt 0 -or $delta -gt 1MB) { Write-Status "Deferred. Volume activity $delta bytes."; return }
    try {
        if (!(Enter-WorkLocks) -or !(Test-WorkQuiet)) { return }
        $vol = Get-ManagedVolume
        if ($preview) { Write-Status 'Both idle checks passed. Validation stops before retrim and volume locking.'; return }
        $before = Get-HostAllocation
        $free = Get-HostFree
        if (($before - ([long]$vol.Size - [long]$vol.SizeRemaining)) -lt 8GB) { $script:again = $false; return }
        $script:again = $false
        Write-Status "Idle. ReTrim starting. Host allocation $before bytes. Free on host $free bytes."
        Optimize-Volume -DriveLetter $drive -ReTrim | Out-Null
        $null = Get-ManagedVolume
        if (!(Test-WorkQuiet)) { return }
        $handle = Get-VolumeLock
        if (!$handle) { Write-Status 'Deferred. Windows refused exclusive access. Close idle terminals or file viewers on X.'; return }
        try {
            try {
                [IO.File]::WriteAllText($pending,$boot)
                Dismount-VHD -Path $image -ErrorAction Stop
            } finally { $handle.Dispose() }
            $disk = Get-ManagedDisk
            if ($disk.Attached) { throw 'Volume still attached' }
            Mount-VHD -Path $image -ReadOnly -NoDriveLetter
            $disk = Get-ManagedDisk
            if (!$disk.Attached -or !(Get-Disk -Number $disk.DiskNumber).IsReadOnly) { throw 'Expected read-only maintenance mount' }
            Optimize-VHD -Path $image -Mode Full -ErrorAction Stop
        } finally { Restore-ManagedDisk }
        $after = Get-HostAllocation
        $hostAfter = Get-HostFree
        $saved = $before - $after
        $gain = $hostAfter - $free
        $report = [ordered]@{
            startup = $startup
            utc = [DateTime]::UtcNow.ToString('o')
            allocationBefore = $before
            allocationAfter = $after
            bytesReturned = $saved
            hostFreeBefore = $free
            hostFreeAfter = $hostAfter
            hostFreeDelta = $gain
            verifiedMount = $true
        }
        [IO.File]::WriteAllText((Join-Path $root 'last-compaction.json'),($report | ConvertTo-Json))
        [IO.File]::WriteAllText($stamp,[DateTime]::UtcNow.ToString('o'))
        Write-Status "Compaction completed. VHDX allocation reduction $saved bytes. Host free space change $gain bytes."
    } finally { Exit-WorkLocks }
}
try {
    Invoke-VolumeMaintenance
} catch {
    Write-Status ("ERROR " + $_.Exception.Message)
    exit 1
}
