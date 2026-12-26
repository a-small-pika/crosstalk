# Windows PowerShell test. Extract only the orchestration functions. Never
# invoke a storage provider or the scheduled entry point in this fixture.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    (Join-Path $PSScriptRoot 'Maintain-Volume.ps1'),[ref]$null,[ref]$null)
foreach ($fn in $ast.EndBlock.Statements) {
    if ($fn -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $fn.Name -in @('Invoke-VolumeMaintenance','Invoke-QuietCheck','Restore-ManagedDisk','Get-Window')) {
        . ($fn.Extent | ForEach-Object { [scriptblock]::Create($_.Text) })
    }
}
function Assert-True($value,$why) { if (!$value) { throw $why } }
function Write-Status($Message) { $trace.Add($Message) }
function Get-CimInstance($Name) { return [pscustomobject]@{LastBootUpTime=[DateTime]::Now.AddMinutes(-1)} }
function Assert-Plain($p) { Assert-True ([IO.File]::Exists($p)) 'Missing ticket' }
function Test-WorkQuiet { return $true }
function Get-ManagedDisk { return [pscustomobject]@{Attached=$script:attached;DiskNumber=42} }
function Get-ManagedVolume { return [pscustomobject]@{Size=160GB;SizeRemaining=120GB} }
function Get-HostAllocation { if ($script:done) {return 40GB}; return 120GB }
function Get-HostFree { if ($script:done) {return 140GB}; return 60GB }
function Get-Volume {}
function Get-Disk {param($Number) return [pscustomobject]@{IsReadOnly=$script:ro} }
function Enter-WorkLocks { $script:checks++; return !$script:busy }
function Exit-WorkLocks {}
function Get-Activity {return 0}
function Start-Sleep {param($Seconds) if ($Seconds -eq 15) { $script:busy=$false } }
function Get-VolumeLock { if ($script:grant) {return [IO.MemoryStream]::new()} }
function Optimize-Volume {param($DriveLetter,[switch]$ReTrim)
    Assert-True (!$script:busy -and $script:attached -and !$script:ro -and $ReTrim) 'Unsafe trim'
    $trace.Add('trim')
}
function Dismount-VHD {param($Path,$ErrorAction)
    Assert-True ($script:grant -and $Path -eq $image) 'Unsafe dismount'
    $trace.Add('detach')
    $script:attached=$false
}
function Mount-VHD {param($Path,[switch]$ReadOnly,[switch]$NoDriveLetter)
    Assert-True ($Path -eq $image -and ($ReadOnly.IsPresent -eq $NoDriveLetter.IsPresent)) 'Incorrect mount'
    $script:ro=$ReadOnly.IsPresent
    $script:attached=$true
    $trace.Add("mount $ReadOnly")
}
function Optimize-VHD {param($Path,$Mode,$ErrorAction)
    Assert-True ($script:ro -and $Mode -eq 'Full' -and $Path -eq $image) 'Incorrect optimizer mode'
    Assert-True (![IO.File]::Exists($bootStamp)) 'Released startup before optimization'
    $trace.Add('full')
    if ($script:fail) {throw 'simulated failure'}
    $script:done=$true
}
$root=Join-Path ([IO.Path]::GetTempPath()) ('xt-startup-'+[Guid]::NewGuid().ToString('N'))
$state=$root
$profileData=[pscustomobject]@{xt=$root}
$drive='Y'
$stamp=Join-Path $root 'last-success.utc'
$pending=Join-Path $root 'remount.pending'
$bootStamp=Join-Path $root 'boot.utc'
$image=Join-Path $root 'mock.vhdx'
$ticket=Join-Path $root 'maintenance-queue\scheduled.compact'
$null=[IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($ticket))
[IO.File]::WriteAllText($ticket,'')
$trace=New-Object 'Collections.Generic.List[string]'
$preview=$false
$script:checks=0
$script:fail=$false
$script:grant=$true
$script:attached=$false
$script:ro=$false
$script:done=$false
$script:busy=$true
try {
    Invoke-VolumeMaintenance
    Assert-True ($script:checks -eq 3 -and $script:done -and $trace.Contains('full')) 'Boot did not retry after initial contention'
    Assert-True ($script:attached -and !$script:ro -and [IO.File]::Exists($bootStamp)) 'No writable remount'
    $report=Get-Content -Raw (Join-Path $root 'last-compaction.json')|ConvertFrom-Json
    Assert-True ($report.startup -and $report.bytesReturned -eq 80GB -and $report.verifiedMount) 'Wrong receipt'
    Invoke-VolumeMaintenance
    Assert-True ($script:checks -eq 3) 'Repeated boot pass'
    [IO.File]::Delete($bootStamp)
    $script:done=$false
    $script:grant=$false
    $trace.Clear()
    Invoke-VolumeMaintenance
    Assert-True (!$trace.Contains('detach') -and [IO.File]::Exists($bootStamp)) 'Lock refusal did not release safe mount'
    [IO.File]::Delete($bootStamp)
    $script:grant=$true
    $script:fail=$true
    try { Invoke-VolumeMaintenance; throw 'Expected optimizer failure' } catch { if ($_.Exception.Message -ne 'simulated failure') { throw } }
    Assert-True ($script:attached -and !$script:ro -and ![IO.File]::Exists($pending)) 'Failed recovery'
    $script:fail=$false
    $script:done=$true
    $trace.Clear()
    Invoke-VolumeMaintenance
    Assert-True (!$trace.Contains('trim') -and [IO.File]::Exists($bootStamp)) 'Small gap should release immediately'
    Write-Output 'Startup, contention, remount, lock refusal, optimizer failure and size threshold passed.'
} finally {
    [IO.File]::Delete($ticket)
    [IO.Directory]::Delete([IO.Path]::GetDirectoryName($ticket))
    foreach ($file in @('last-compaction.json','last-window.utc','last-success.utc','boot.utc','remount.pending')) {
        [IO.File]::Delete((Join-Path $root $file))
    }
    [IO.Directory]::Delete($root)
}
