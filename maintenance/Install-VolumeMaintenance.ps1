# Run from a trusted Windows release, as the normal repository owner.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^[A-Za-z0-9-]{1,48}$')][string]$Name,
    [Parameter(Mandatory)][string]$Repository,
    [Parameter(Mandatory)][string]$Image,
    [Parameter(Mandatory)][ValidatePattern('^[A-Za-z]$')][string]$Drive,
    [string[]]$BusyPrograms = @(),
    [switch]$ValidateOnly
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if (![Environment]::Is64BitProcess) { throw 'Run in 64-bit Windows PowerShell.' }
$letter = $Drive.ToUpperInvariant()
$state = Join-Path (Get-Item -LiteralPath $Repository -Force).FullName '.git\crosstalk'
$image = (Get-Item -LiteralPath $Image -Force).FullName
$cfg = Get-Content -LiteralPath (Join-Path $state 'config.json') -Raw -Encoding UTF8 | ConvertFrom-Json
if ($image -notmatch '^[A-Za-z]:\\.+\.vhdx$' -or $state -notmatch '^[A-Za-z]:\\' -or
    $image[0] -eq $letter -or $state[0] -eq $letter -or $env:ProgramFiles[0] -eq $letter -or
    $cfg.volume_file -ne $image -or !$cfg.xt_dir.StartsWith($letter + ':\','OrdinalIgnoreCase') -or
    !$cfg.wires_root.StartsWith($letter + ':\','OrdinalIgnoreCase')) { throw 'Expected a separate, configured local volume.' }
$disk = Get-VHD -Path $image
$part = Get-Partition -DriveLetter $letter
$vol = Get-Volume -DriveLetter $letter
if (!$disk.Attached -or $disk.VhdType -ne 'Dynamic' -or $part.DiskNumber -ne $disk.DiskNumber -or
    $part.IsBoot -or $part.IsSystem -or $vol.FileSystemType -ne 'ReFS' -or $vol.FileSystemLabel -ne 'Crosstalk' -or
    $vol.HealthStatus -ne 'Healthy' -or ![IO.Directory]::Exists($cfg.xt_dir)) { throw 'Check the mounted Crosstalk ReFS disk.' }
$source = Join-Path $PSScriptRoot 'Maintain-Volume.ps1'
$spec = @{
    state=$state; image=$image; drive=$letter; disk=[string]$disk.DiskIdentifier; partition=[string]$part.Guid
    xt=$cfg.xt_dir; wires=$cfg.wires_root; busyPrograms=@($BusyPrograms)
}
$queue = Join-Path $state 'maintenance-queue'
$marker = Join-Path $queue 'boot.profile'
if ([IO.File]::Exists($marker) -and [IO.File]::ReadAllText($marker).Trim() -ne $Name) { throw 'Another boot profile is configured for this repository.' }
$job = @{
    profile=$Name; spec=$spec; worker=$source; hash=(Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
    sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
}
if ($ValidateOnly) {
    Write-Output "Verified $Name, $image and $letter. No installation requested."
    return
}
# Only the normal user prepares repository files. Never write into a repository as SYSTEM.
foreach ($sub in @('locks','slots\line','making','plug-line','maintenance-queue')) {
    $null = [IO.Directory]::CreateDirectory((Join-Path $state $sub))
}
foreach ($sub in @('slots\barrier.lock','locks\compact-watch.lock','locks\trunk-check.lock','locks\plug-queue.lock','maintenance-queue\scheduled.compact')) {
    $path = Join-Path $state $sub
    if (![IO.File]::Exists($path)) { [IO.File]::Open($path,'CreateNew','Write','ReadWrite').Dispose() }
}

# Pin both the worker bytes and the selected drive identity before elevation.
$install = {
    param($job)
    $ErrorActionPreference='Stop'
    Set-StrictMode -Version Latest
    $env:Path = "$env:SystemRoot\System32;$env:SystemRoot;$env:SystemRoot\System32\WindowsPowerShell\v1.0"
    $env:PSModulePath = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\Modules"
    $profileName = $job.profile
    $root = Join-Path $env:ProgramFiles "Crosstalk $profileName Maintenance"
    $name = "Crosstalk $profileName - Idle Volume Compaction"
    $target = Join-Path $root 'Maintain-Volume.ps1'
    $payload = [IO.File]::ReadAllBytes($job.worker)
    $digest = [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($payload)).Replace('-','')
    if ($digest -ne $job.hash) { throw 'Worker changed while awaiting consent' }
    $svc = New-Object -ComObject 'Schedule.Service'
    $svc.Connect()
    $folder = $svc.GetFolder('\')
    $existing = @($folder.GetTasks(1) | Where-Object Name -eq $name)
    if ($existing.Count -and $existing[0].State -ne 3) { throw 'Existing task is busy or disabled' }
    if (![IO.Directory]::Exists($root)) {
        $acl = New-Object Security.AccessControl.DirectorySecurity
        $acl.SetSecurityDescriptorSddlForm('O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)')
        $null = [IO.Directory]::CreateDirectory($root,$acl)
    }
    if ([IO.File]::GetAttributes($root) -band [IO.FileAttributes]::ReparsePoint) { throw 'Linked destination' }
    $acl = [IO.Directory]::GetAccessControl($root)
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne 'S-1-5-32-544' -or !$acl.AreAccessRulesProtected) {throw 'Unexpected owner'}
    foreach ($rule in $acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
        if ($rule.IdentityReference.Value -notin @('S-1-5-18','S-1-5-32-544') -and ([long]$rule.FileSystemRights -band 0xD0156)) { throw 'Unsafe permissions' }
    }
    $log = Join-Path $root 'installation.log'
    try {
        $settings = Join-Path $root 'volume.json'
        if ([IO.File]::Exists($settings)) {
            $old = [IO.File]::ReadAllText($settings) | ConvertFrom-Json
            if ($old.disk -ne $job.spec.disk -or $old.state -ne $job.spec.state -or $old.partition -ne $job.spec.partition) { throw 'Profile already belongs to another volume' }
        }
        $stage = Join-Path $root ([Guid]::NewGuid().ToString('N'))
        $null = [IO.Directory]::CreateDirectory($stage)
        $worker = Join-Path $stage 'Maintain-Volume.ps1'
        $config = Join-Path $stage 'volume.json'
        [IO.File]::WriteAllBytes($worker,$payload)
        [IO.File]::WriteAllText($config,($job.spec | ConvertTo-Json))
        $ps = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
        $validation = & $ps -NoProfile -NonInteractive -File $worker -CheckOnly 2>&1
        if ($LASTEXITCODE) { throw "Validation failed $validation" }
        foreach ($pair in @(@($worker,$target),@($config,$settings))) {
            if ([IO.File]::Exists($pair[1])) {
                [IO.File]::Replace($pair[0],$pair[1],($pair[1]+'.bak'))
            } else { [IO.File]::Move($pair[0],$pair[1]) }
        }
        [IO.Directory]::Delete($stage)
        # Installation verifies a live disk. First actual optimization is at
        # the next scheduled opportunity, not a simulated reboot.
        [IO.File]::WriteAllText((Join-Path $root 'boot.utc'),(Get-CimInstance Win32_OperatingSystem).LastBootUpTime.ToUniversalTime().ToString('o'))
        $task = $svc.NewTask(0)
        $task.RegistrationInfo.Description = "Crosstalk $profileName. Check at startup before new work and every 15 minutes. Never force a dismount."
        $task.Principal.UserId = 'SYSTEM'
        $task.Principal.LogonType = 5
        $task.Principal.RunLevel = 1
        $task.Settings.MultipleInstances = 2
        $task.Settings.StartWhenAvailable = $true
        $task.Settings.DisallowStartIfOnBatteries = $false
        $task.Settings.StopIfGoingOnBatteries = $false
        $task.Settings.AllowHardTerminate = $false
        $task.Settings.ExecutionTimeLimit = 'PT0S'
        $task.Settings.RestartInterval = 'PT1M'
        $task.Settings.RestartCount = 3
        $boot = $task.Triggers.Create(8)
        $boot.Enabled = $true
        $timer = $task.Triggers.Create(1)
        $timer.Enabled = $true
        $timer.StartBoundary = [DateTime]::Now.AddMinutes(15).ToString('s')
        $timer.Repetition.Interval = 'PT15M'
        $timer.Repetition.StopAtDurationEnd = $false
        $action = $task.Actions.Create(0)
        $action.Path = $ps
        $action.WorkingDirectory = $root
        $action.Arguments = '-NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -File "' + $target + '"'
        $security = 'D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;' + $job.sid + ')'
        $registered = $folder.RegisterTaskDefinition($name,$task,6,'SYSTEM',$null,5,$security)
        [IO.File]::WriteAllText((Join-Path $root 'registered.xml'),$registered.Xml,[Text.Encoding]::Unicode)
        [IO.File]::WriteAllText($log,($validation -join [Environment]::NewLine))
    } catch {
        [IO.File]::WriteAllText($log,($_.Exception.Message+" "+$_.InvocationInfo.PositionMessage))
        exit 1
    }
}
$inputBytes = [Text.Encoding]::UTF8.GetBytes(($job | ConvertTo-Json -Depth 5 -Compress))
$command = "& { $install } ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('" + [Convert]::ToBase64String($inputBytes) + "')) | ConvertFrom-Json)"
$encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($command))
$ps = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
$p = Start-Process $ps -ArgumentList @('-NoProfile','-NonInteractive','-EncodedCommand',$encoded) -Verb RunAs -WindowStyle Hidden -PassThru -Wait
if ($p.ExitCode) { throw "Installation failed. See $env:ProgramFiles\Crosstalk $Name Maintenance\installation.log" }
[IO.File]::WriteAllText($marker,$Name)
Write-Output "Installed startup and periodic maintenance for $Name."