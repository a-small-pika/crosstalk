//! Safe in-place self-updater (`xt update`) and automatic GitHub release
//! detection: checks GitHub releases/tags (including pre-1.0 prereleases),
//! verifies SHA-256 checksums, replaces the running `xt.exe` via rename-and-copy
//! so active MCP servers or agent hooks are never interrupted, and refreshes
//! hooks and agent configs across the repository and every existing wire without
//! disturbing uncommitted work.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

const REPO: &str = "a-small-pika/crosstalk";
/// How often `xt status` / `xt doctor` refreshes the cached GitHub release
/// check in the background (6 hours).
const CHECK_INTERVAL_SECS: u64 = 6 * 3600;

#[derive(Debug, Clone)]
pub struct Release {
    pub tag: String,
    pub version: String,
    pub url: String,
    pub zip_url: Option<String>,
    pub sha_url: Option<String>,
}

/// Persisted result of the most recent GitHub release check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedCheck {
    pub checked_unix: u64,
    pub latest_tag: String,
    pub latest_version: String,
    pub url: String,
}

/// Shown by `xt status` and `xt doctor` when a newer GitHub release is cached.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateNotice {
    pub current: String,
    pub latest: String,
    pub tag: String,
    pub url: String,
}

/// Outcome of replacing the running executable on disk.
#[derive(Debug, Clone, Copy)]
pub struct ReplaceOutcome {
    /// True on Windows when another running process (such as an active MCP
    /// server) still holds the renamed previous executable open.
    pub old_in_use: bool,
}

/// Outcome of downloading and installing a GitHub release.
#[derive(Debug, Clone)]
pub struct Installed {
    pub from: String,
    pub to: String,
    pub target: PathBuf,
    pub old_in_use: bool,
    pub changed: bool,
}

/// Parse `v0.16.0` or `0.16.0` into `(0, 16, 0)` for numeric comparison.
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let clean = text.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = clean.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    Some(parse_version(a)?.cmp(&parse_version(b)?))
}

/// Normalize a user-supplied tag such as `"0.15.0"` or `"v0.15.0"` to `"v0.15.0"`.
pub fn normalize_tag(tag: &str) -> String {
    let t = tag.trim();
    if t.starts_with('v') {
        t.to_string()
    } else {
        format!("v{t}")
    }
}

fn parse_release_value(rel: &serde_json::Value) -> Result<Release> {
    let tag = rel["tag_name"].as_str().context("release has no tag_name")?.to_string();
    let version = tag.trim_start_matches('v').to_string();
    let html_url = rel["html_url"].as_str().unwrap_or("").to_string();
    let want_zip = format!("xt-{tag}-x86_64-pc-windows-msvc.zip");
    let want_sha = format!("{want_zip}.sha256");
    let assets = rel["assets"].as_array();
    let find_asset = |name: &str| {
        assets.and_then(|list| {
            list.iter()
                .find(|a| a["name"].as_str() == Some(name))
                .and_then(|a| a["browser_download_url"].as_str())
                .map(String::from)
        })
    };
    Ok(Release { tag, version, url: html_url, zip_url: find_asset(&want_zip), sha_url: find_asset(&want_sha) })
}

/// Pick the highest semver non-draft release from a GitHub `/releases` JSON array.
fn pick_latest_release(list: &[serde_json::Value]) -> Result<Release> {
    let best = list
        .iter()
        .filter(|r| !r["draft"].as_bool().unwrap_or(false))
        .filter_map(|r| {
            let tag = r["tag_name"].as_str()?;
            let ver = parse_version(tag)?;
            Some((ver, r))
        })
        .max_by_key(|(ver, _)| *ver)
        .map(|(_, r)| r)
        .or_else(|| list.iter().find(|r| !r["draft"].as_bool().unwrap_or(false)))
        .context("no published releases found on GitHub")?;
    parse_release_value(best)
}

/// Fetch the newest non-draft release from GitHub (including prereleases,
/// since Crosstalk is pre-1.0), selecting the highest semantic version tag.
pub fn latest_release() -> Result<Release> {
    latest_release_with_timeout(15)
}

fn latest_release_with_timeout(timeout_secs: u64) -> Result<Release> {
    let url = format!("https://api.github.com/repos/{REPO}/releases?per_page=10");
    let raw = fetch_text(&url, timeout_secs).context("fetching latest Crosstalk release from GitHub")?;
    let list: serde_json::Value = serde_json::from_str(&raw).context("parsing GitHub release JSON")?;
    let arr = list.as_array().context("unexpected GitHub releases response")?;
    pick_latest_release(arr)
}

/// Fetch a specific GitHub release by tag (e.g. `v0.15.0` or `0.15.0`).
pub fn release_by_tag(tag: &str) -> Result<Release> {
    let tag = normalize_tag(tag);
    let url = format!("https://api.github.com/repos/{REPO}/releases/tags/{tag}");
    let raw = fetch_text(&url, 15).with_context(|| format!("fetching Crosstalk release `{tag}` from GitHub"))?;
    let rel: serde_json::Value = serde_json::from_str(&raw).context("parsing GitHub release JSON")?;
    parse_release_value(&rel)
}

fn fetch_text(url: &str, timeout_secs: u64) -> Result<String> {
    let out = if cfg!(windows) {
        crate::procs::windows_powershell()
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!(
                    "$ProgressPreference='SilentlyContinue'; \
                     $r = Invoke-WebRequest -UseBasicParsing -TimeoutSec {timeout_secs} -Headers @{{'User-Agent'='crosstalk-xt'}} -Uri '{}'; \
                     if ($r.Content -is [byte[]]) {{ [System.Text.Encoding]::UTF8.GetString($r.Content) }} else {{ $r.Content }}",
                    url.replace('\'', "''")
                ),
            ])
            .output()
            .context("running PowerShell to fetch release metadata")?
    } else {
        crate::procs::command("curl")
            .args(["-fsSL", "--max-time", &timeout_secs.to_string(), "-H", "User-Agent: crosstalk-xt", url])
            .output()
            .context("running curl to fetch release metadata")?
    };
    if !out.status.success() {
        bail!("HTTP request failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn download_file(url: &str, dest: &Path) -> Result<()> {
    let out = if cfg!(windows) {
        crate::procs::windows_powershell()
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!(
                    "$ProgressPreference='SilentlyContinue'; \
                     Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -Headers @{{'User-Agent'='crosstalk-xt'}} -Uri '{}' -OutFile '{}'",
                    url.replace('\'', "''"),
                    dest.display().to_string().replace('\'', "''")
                ),
            ])
            .output()
            .context("downloading release archive")?
    } else {
        crate::procs::command("curl")
            .args(["-fsSL", "--max-time", "120", "-H", "User-Agent: crosstalk-xt", "-o", &dest.to_string_lossy(), url])
            .output()
            .context("downloading release archive")?
    };
    if !out.status.success() {
        bail!("download failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Where the cached GitHub update check lives (per-user, outside any repo).
pub fn cache_path() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("XT_UPDATE_CACHE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(custom));
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("USERPROFILE").map(|h| Path::new(&h).join(".cache").into_os_string()))
            .map(|base| PathBuf::from(base).join("crosstalk").join("update-check.json"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .map(|base| base.join("crosstalk").join("update-check.json"))
    }
}

pub fn read_cache() -> Option<CachedCheck> {
    let path = cache_path()?;
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn record_check(rel: &Release) {
    let Some(path) = cache_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let entry = CachedCheck {
        checked_unix: crate::repo::now_unix(),
        latest_tag: rel.tag.clone(),
        latest_version: rel.version.clone(),
        url: rel.url.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&entry) {
        let _ = crate::repo::atomic_write(&path, &bytes);
    }
}

/// Update the cache after installing `version` so a stale update banner clears
/// right away.
pub fn record_installed(version: &str) {
    let Some(mut cached) = read_cache() else { return };
    if compare_versions(version, &cached.latest_version) != Some(Ordering::Less) {
        cached.latest_version = version.trim_start_matches('v').to_string();
        cached.latest_tag = normalize_tag(version);
        cached.checked_unix = crate::repo::now_unix();
        if let Some(path) = cache_path() {
            if let Ok(bytes) = serde_json::to_vec_pretty(&cached) {
                let _ = crate::repo::atomic_write(&path, &bytes);
            }
        }
    }
}

fn checks_disabled() -> bool {
    std::env::var("XT_NO_UPDATE_CHECK")
        .ok()
        .is_some_and(|v| !v.trim().is_empty() && v.trim() != "0" && !v.eq_ignore_ascii_case("false"))
}

/// Spawn a silent, detached background check (`xt update --check-background`)
/// so `xt status` and `xt doctor` never block on network I/O.
fn spawn_background_check() {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["update", "--check-background"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }
    let _ = cmd.spawn();
}

/// Return an update notice immediately from the local cache if a newer GitHub
/// release is known, and trigger a non-blocking background refresh when the
/// cache is missing or older than 6 hours. Never blocks or fails offline.
pub fn available() -> Option<UpdateNotice> {
    let cached = read_cache();
    let now = crate::repo::now_unix();
    let stale = cached.as_ref().is_none_or(|c| now.saturating_sub(c.checked_unix) >= CHECK_INTERVAL_SECS);
    if stale && !checks_disabled() {
        spawn_background_check();
    }
    let c = cached?;
    let current = env!("CARGO_PKG_VERSION").to_string();
    if compare_versions(&current, &c.latest_version) == Some(Ordering::Less) {
        Some(UpdateNotice { current, latest: c.latest_version, tag: c.latest_tag, url: c.url })
    } else {
        None
    }
}

/// Silent background GitHub release check (`xt update --check-background`).
pub fn check_background() {
    if checks_disabled() {
        return;
    }
    if let Ok(rel) = latest_release_with_timeout(5) {
        record_check(&rel);
    }
}

/// Verify `file` matches the first hex digest in `sha256_text`.
pub fn verify_sha256(file: &Path, sha256_text: &str) -> Result<()> {
    let expected = sha256_text
        .split_whitespace()
        .next()
        .context("empty SHA-256 file")?
        .to_ascii_lowercase();
    let bytes = fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let actual: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if actual != expected {
        bail!("SHA-256 mismatch for {}: expected {expected}, got {actual}", file.display());
    }
    Ok(())
}

/// Check that `candidate` is a real `xt` executable and return its reported
/// version string (e.g. `"0.16.0"`).
pub fn probe_version(candidate: &Path) -> Result<String> {
    if !candidate.is_file() {
        bail!("{} does not exist or is not a file", candidate.display());
    }
    let out = crate::procs::command(candidate)
        .arg("--version")
        .output()
        .with_context(|| format!("running {} --version", candidate.display()))?;
    if !out.status.success() {
        bail!("{} --version failed", candidate.display());
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let ver = text
        .strip_prefix("xt ")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .with_context(|| format!("{} does not look like an xt executable (printed `{text}`)", candidate.display()))?;
    Ok(ver.to_string())
}

/// Replace `target` (typically the currently running `xt.exe`) with `new_exe`,
/// using rename-then-move on Windows so running `xt` processes (such as active
/// MCP servers) keep working uninterrupted.
pub fn replace_exe(target: &Path, new_exe: &Path) -> Result<ReplaceOutcome> {
    if crate::repo::same_path(target, new_exe) {
        bail!("{} is already the running executable", new_exe.display());
    }
    let dir = target.parent().context("executable has no parent folder")?;
    let name = target.file_name().context("executable has no file name")?.to_string_lossy();
    let staged = dir.join(format!(".{name}.{}.new", std::process::id()));
    fs::copy(new_exe, &staged)
        .with_context(|| format!("staging {} next to {}", new_exe.display(), target.display()))?;

    // Best-effort cleanup of unlocked backups from earlier updates.
    for suffix in ["old", "old.1", "old.2", "old.3", "old.4"] {
        let _ = fs::remove_file(dir.join(format!("{name}.{suffix}")));
    }

    #[cfg(windows)]
    {
        let mut backup: Option<PathBuf> = None;
        for i in 0..16u32 {
            let candidate = match i {
                0 => dir.join(format!("{name}.old")),
                n => dir.join(format!("{name}.old.{n}")),
            };
            let _ = fs::remove_file(&candidate);
            if fs::rename(target, &candidate).is_ok() {
                backup = Some(candidate);
                break;
            }
        }
        let Some(backup) = backup else {
            let _ = fs::remove_file(&staged);
            bail!("could not move {} aside to install the new version", target.display());
        };
        if let Err(e) = fs::rename(&staged, target) {
            let _ = fs::rename(&backup, target);
            let _ = fs::remove_file(&staged);
            return Err(e).with_context(|| format!("installing new binary at {}", target.display()));
        }
        // Remove the old copy immediately if no other process holds it open.
        let old_in_use = fs::remove_file(&backup).is_err();
        Ok(ReplaceOutcome { old_in_use })
    }

    #[cfg(not(windows))]
    {
        if let Ok(meta) = fs::metadata(target) {
            let _ = fs::set_permissions(&staged, meta.permissions());
        }
        if let Err(e) = fs::rename(&staged, target) {
            let _ = fs::remove_file(&staged);
            return Err(e).with_context(|| format!("installing new binary at {}", target.display()));
        }
        Ok(ReplaceOutcome { old_in_use: false })
    }
}

/// Extract one executable to a fixed destination. Release ZIPs contain a
/// versioned top-level directory. No archive path is used as an output path.
fn extract_binary(archive: &Path, exe: &Path) -> Result<()> {
    let script = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [IO.Compression.ZipFile]::OpenRead($env:XT_UPDATE_ZIP)
try {
    $entries = @($zip.Entries | Where-Object { $_.Name -eq 'xt.exe' })
    if ($entries.Count -ne 1) { throw "expected one xt.exe, found $($entries.Count)" }
    [IO.Compression.ZipFileExtensions]::ExtractToFile($entries[0], $env:XT_UPDATE_EXE)
} finally {
    $zip.Dispose()
}
"#;
    let out = crate::procs::windows_powershell()
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("XT_UPDATE_ZIP", archive)
        .env("XT_UPDATE_EXE", exe)
        .output()
        .context("extracting release executable")?;
    if !out.status.success() || !exe.is_file() {
        bail!("extracting release executable failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Download, verify, extract, and install the latest (or a specific `--tag`)
/// Windows release from GitHub into the currently running executable's path.
pub fn install_release(tag: Option<&str>) -> Result<Installed> {
    if !cfg!(windows) {
        bail!("prebuilt release downloads are Windows x86_64 only; build from source with `cargo build --release` and run `xt update --from target/release/xt`");
    }
    let current = env!("CARGO_PKG_VERSION").to_string();
    let rel = match tag {
        Some(t) => release_by_tag(t)?,
        None => {
            let r = latest_release()?;
            record_check(&r);
            r
        }
    };
    let target = std::env::current_exe().context("locating the current xt executable")?;
    let already_there = match tag {
        Some(_) => compare_versions(&current, &rel.version) == Some(Ordering::Equal),
        None => matches!(compare_versions(&current, &rel.version), Some(Ordering::Greater | Ordering::Equal)),
    };
    if already_there {
        return Ok(Installed {
            from: current,
            to: rel.version,
            target,
            old_in_use: false,
            changed: false,
        });
    }
    let zip_url = rel.zip_url.as_deref().with_context(|| {
        format!("release {} has no Windows x86_64 zip asset yet (CI may still be publishing it)", rel.tag)
    })?;
    let sha_url = rel.sha_url.as_deref().with_context(|| format!("release {} has no SHA-256 checksum asset", rel.tag))?;
    let tmp = std::env::temp_dir().join(format!("xt-update-{}-{}", std::process::id(), crate::repo::now_unix()));
    fs::create_dir(&tmp)?;
    let cleanup = || {
        let _ = fs::remove_dir_all(&tmp);
    };
    let res = (|| -> Result<Installed> {
        let zip_path = tmp.join("release.zip");
        download_file(zip_url, &zip_path)?;
        let sha_text = fetch_text(sha_url, 30).context("downloading SHA-256 checksum")?;
        verify_sha256(&zip_path, &sha_text)?;
        let exe = tmp.join("xt.exe");
        extract_binary(&zip_path, &exe)?;
        let new_ver = probe_version(&exe)?;
        if new_ver != rel.version {
            bail!("release {} contained xt {new_ver}. The installed executable was left unchanged.", rel.tag);
        }
        let replaced = replace_exe(&target, &exe)?;
        record_installed(&new_ver);
        Ok(Installed {
            from: current,
            to: new_ver,
            target,
            old_in_use: replaced.old_in_use,
            changed: true,
        })
    })();
    cleanup();
    res
}

/// Run the newly installed `exe` to refresh hooks, MCP configs, `AGENTS.md`,
/// rust-cache wrapper, and existing wires in `cwd`'s repository (when inside an
/// initialized Crosstalk repo), without touching tracked or uncommitted work.
pub fn refresh_repo_with(exe: &Path, cwd: &Path) -> Option<Result<Vec<String>>> {
    let repo = crate::repo::Repo::discover(cwd).ok()?;
    if !repo.initialised {
        return None;
    }
    let out = crate::procs::command(exe)
        .args(["agents", "install", "--refresh"])
        .current_dir(&repo.main)
        .env("XT_OWNER", "1")
        .output();
    Some(match out {
        Ok(o) if o.status.success() => {
            let lines: Vec<String> = String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.strip_prefix("wrote ").map(str::to_string))
                .collect();
            Ok(lines)
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let msg = if err.is_empty() { String::from_utf8_lossy(&o.stdout).trim().to_string() } else { err };
            Err(anyhow::anyhow!("{msg}"))
        }
        Err(e) => Err(anyhow::anyhow!(e)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn nested_release_extracts_one_executable_and_reports_invalid_archives() {
        let dir = std::env::temp_dir().join(format!("xt-zip-'[{}]'-{}", std::process::id(), crate::repo::now_unix()));
        fs::create_dir(&dir).unwrap();
        let zip = dir.join("release.zip");
        let exe = dir.join("xt.exe");
        let source = dir.join("source");
        let package = source.join("xt-v0.32.0-x86_64-pc-windows-msvc");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("README.md"), "readme").unwrap();
        fs::write(package.join("xt.exe"), b"test binary").unwrap();
        let pack = || {
            let output = crate::procs::windows_powershell()
                .args(["-NoProfile", "-NonInteractive", "-Command",
                    "$ErrorActionPreference='Stop'; Add-Type -AssemblyName System.IO.Compression.FileSystem; \
                     [IO.Compression.ZipFile]::CreateFromDirectory($env:XT_TEST_SRC,$env:XT_TEST_ZIP)"])
                .env("XT_TEST_SRC", &source)
                .env("XT_TEST_ZIP", &zip)
                .output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        };
        pack();
        extract_binary(&zip, &exe).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"test binary");
        assert!(!dir.join("xt-v0.32.0-x86_64-pc-windows-msvc").exists());
        fs::remove_file(&exe).unwrap();
        fs::remove_file(&zip).unwrap();
        fs::write(source.join("xt.exe"), b"ambiguous").unwrap();
        pack();
        assert!(extract_binary(&zip, &exe).is_err());
        fs::write(&zip, b"invalid").unwrap();
        assert!(extract_binary(&zip, &exe).is_err());
        assert!(!exe.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(compare_versions("0.9.2", "0.16.0"), Some(Ordering::Less));
        assert_eq!(compare_versions("v0.16.0", "0.16.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("0.16.1", "0.16.0"), Some(Ordering::Greater));
        assert_eq!(normalize_tag("0.15.0"), "v0.15.0");
        assert_eq!(normalize_tag("v0.15.0"), "v0.15.0");
    }

    #[test]
    fn latest_release_picks_highest_non_draft_semver_including_prereleases() {
        let json = serde_json::json!([
            { "tag_name": "v0.99.0", "draft": true, "prerelease": true, "html_url": "https://example/draft", "assets": [] },
            { "tag_name": "v0.14.1", "draft": false, "prerelease": true, "html_url": "https://example/14", "assets": [] },
            {
                "tag_name": "v0.16.0",
                "draft": false,
                "prerelease": true,
                "html_url": "https://example/16",
                "assets": [
                    { "name": "xt-v0.16.0-x86_64-pc-windows-msvc.zip", "browser_download_url": "https://example/16.zip" },
                    { "name": "xt-v0.16.0-x86_64-pc-windows-msvc.zip.sha256", "browser_download_url": "https://example/16.sha" }
                ]
            },
            { "tag_name": "v0.15.0", "draft": false, "prerelease": true, "html_url": "https://example/15", "assets": [] }
        ]);
        let rel = pick_latest_release(json.as_array().unwrap()).unwrap();
        assert_eq!(rel.tag, "v0.16.0");
        assert_eq!(rel.version, "0.16.0");
        assert_eq!(rel.zip_url.as_deref(), Some("https://example/16.zip"));
        assert_eq!(rel.sha_url.as_deref(), Some("https://example/16.sha"));
    }

    #[test]
    fn sha256_verification_accepts_matching_digest_and_rejects_mismatch() {
        let path = std::env::temp_dir().join(format!("xt-sha-test-{}.bin", std::process::id()));
        fs::write(&path, b"hello crosstalk\n").unwrap();
        let mut hasher = Sha256::new();
        hasher.update(b"hello crosstalk\n");
        let digest: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        assert!(verify_sha256(&path, &format!("{digest}  release.zip\n")).is_ok());
        assert!(verify_sha256(&path, "0000000000000000000000000000000000000000000000000000000000000000  release.zip\n").is_err());
        let _ = fs::remove_file(&path);
    }
}
