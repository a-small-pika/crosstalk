<#
.SYNOPSIS
Install or upgrade Crosstalk (xt.exe) in place from GitHub releases.

.DESCRIPTION
Downloads the latest (or -Tag) Windows x86_64 release from GitHub, verifies its
SHA-256 checksum, installs or replaces xt.exe in place using rename-and-replace
so active wires and running MCP servers are never disrupted, ensures the install
folder is on the user's PATH, and refreshes hooks and existing wires when run
inside an initialized Crosstalk repository.

.EXAMPLE
irm https://raw.githubusercontent.com/a-small-pika/crosstalk/main/install.ps1 | iex

.EXAMPLE
.\install.ps1 -Tag v0.16.0
#>
[CmdletBinding()]
param(
    [string]$Tag = "",
    [string]$InstallDir = (Join-Path $env:USERPROFILE ".local\bin")
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$Repo = "a-small-pika/crosstalk"
$Headers = @{ "User-Agent" = "crosstalk-installer" }

function Parse-SemVer([string]$Value) {
    $clean = ($Value.Trim() -replace '^v', '').Split('-')[0].Split('+')[0]
    $parts = $clean.Split('.')
    if ($parts.Count -lt 2) { return $null }
    try {
        $maj = [int]$parts[0]
        $min = [int]$parts[1]
        $pat = if ($parts.Count -ge 3) { [int]$parts[2] } else { 0 }
        return [Version]::new($maj, $min, $pat)
    } catch {
        return $null
    }
}

if ([string]::IsNullOrWhiteSpace($Tag)) {
    $releases = Invoke-RestMethod -Headers $Headers -Uri "https://api.github.com/repos/$Repo/releases?per_page=10"
    $best = $null
    $bestVer = $null
    foreach ($r in $releases) {
        if ($r.draft) { continue }
        $v = Parse-SemVer $r.tag_name
        if ($null -ne $v -and ($null -eq $bestVer -or $v -gt $bestVer)) {
            $best = $r
            $bestVer = $v
        }
    }
    if ($null -eq $best) { throw "No published Crosstalk releases found on GitHub." }
    $release = $best
} else {
    $norm = if ($Tag.StartsWith("v")) { $Tag } else { "v$Tag" }
    $release = Invoke-RestMethod -Headers $Headers -Uri "https://api.github.com/repos/$Repo/releases/tags/$norm"
}

$tagName = $release.tag_name
$zipName = "xt-$tagName-x86_64-pc-windows-msvc.zip"
$shaName = "$zipName.sha256"
$zipAsset = $release.assets | Where-Object { $_.name -eq $zipName } | Select-Object -First 1
$shaAsset = $release.assets | Where-Object { $_.name -eq $shaName } | Select-Object -First 1
if (-not $zipAsset -or -not $shaAsset) {
    throw "Release $tagName does not have Windows x86_64 release assets yet."
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("xt-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmp -Force | Out-Null
try {
    $zipPath = Join-Path $tmp $zipName
    $shaPath = Join-Path $tmp $shaName
    Write-Host "Downloading Crosstalk $tagName..."
    Invoke-WebRequest -UseBasicParsing -Headers $Headers -Uri $zipAsset.browser_download_url -OutFile $zipPath
    Invoke-WebRequest -UseBasicParsing -Headers $Headers -Uri $shaAsset.browser_download_url -OutFile $shaPath

    $expected = ((Get-Content $shaPath -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
    $actual = (Get-FileHash $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for $zipName (expected $expected, got $actual)."
    }

    $extractDir = Join-Path $tmp "extracted"
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
    $newExe = Get-ChildItem -Path $extractDir -Filter "xt.exe" -Recurse | Select-Object -First 1
    if (-not $newExe) { throw "Archive $zipName did not contain xt.exe." }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $target = Join-Path $InstallDir "xt.exe"
    $staged = Join-Path $InstallDir (".xt.exe.$PID.new")
    Copy-Item -LiteralPath $newExe.FullName -Destination $staged -Force

    # Clean unlocked backups from earlier updates.
    Get-ChildItem -Path $InstallDir -Filter "xt.exe.old*" -ErrorAction SilentlyContinue | ForEach-Object {
        Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue
    }

    $oldInUse = $false
    if (Test-Path -LiteralPath $target) {
        $backup = $null
        for ($i = 0; $i -lt 16; $i++) {
            $suffix = if ($i -eq 0) { "old" } else { "old.$i" }
            $cand = Join-Path $InstallDir "xt.exe.$suffix"
            Remove-Item -LiteralPath $cand -Force -ErrorAction SilentlyContinue
            try {
                Move-Item -LiteralPath $target -Destination $cand -Force
                $backup = $cand
                break
            } catch {}
        }
        if (-not $backup) {
            Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
            throw "Could not move $target aside to install $tagName."
        }
        try {
            Move-Item -LiteralPath $staged -Destination $target -Force
        } catch {
            Move-Item -LiteralPath $backup -Destination $target -Force -ErrorAction SilentlyContinue
            Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
            throw
        }
        try {
            Remove-Item -LiteralPath $backup -Force -ErrorAction Stop
        } catch {
            $oldInUse = $true
        }
    } else {
        Move-Item -LiteralPath $staged -Destination $target -Force
    }

    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $entries = @()
    if ($userPath) { $entries = $userPath.Split(';') | Where-Object { $_ } }
    if (-not ($entries | Where-Object { $_.TrimEnd('\').Equals($InstallDir.TrimEnd('\'), [StringComparison]::OrdinalIgnoreCase) })) {
        $nextPath = if ($userPath) { "$userPath;$InstallDir" } else { $InstallDir }
        [Environment]::SetEnvironmentVariable("Path", $nextPath, "User")
        $env:Path = "$env:Path;$InstallDir"
        Write-Host "Added $InstallDir to your user PATH."
    }

    $ver = (& $target --version)
    Write-Host "Installed $ver at $target."
    if ($oldInUse) {
        Write-Host "Running MCP servers keep working on the previous binary until restarted; CLI calls and hooks use $ver immediately."
    }

    # If run inside an initialized Crosstalk repository, refresh hooks and existing wires in place.
    $prevOwner = $env:XT_OWNER
    try {
        $env:XT_OWNER = "1"
        & $target agents install --refresh 2>$null | Out-Host
    } catch {
        # Not inside an initialized Crosstalk repository; nothing to refresh.
    } finally {
        if ($null -eq $prevOwner) { Remove-Item Env:XT_OWNER -ErrorAction SilentlyContinue } else { $env:XT_OWNER = $prevOwner }
    }
} finally {
    Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
