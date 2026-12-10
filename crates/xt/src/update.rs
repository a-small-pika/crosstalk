//! Safe self-updater (`xt update`): checks GitHub releases, verifies SHA-256,
//! and replaces the running `xt.exe` via rename-and-copy so active MCP servers
//! or agent hooks are never interrupted.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

const REPO: &str = "a-small-pika/crosstalk";

#[derive(Debug, Clone)]
pub struct Release {
    pub tag: String,
    pub version: String,
    pub url: String,
    pub zip_url: Option<String>,
    pub sha_url: Option<String>,
}

/// Parse `v0.14.0` or `0.14.0` into `(0, 14, 0)` for numeric comparison.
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

/// Fetch the newest release from GitHub (including prereleases, since Crosstalk
/// is pre-1.0).
pub fn latest_release() -> Result<Release> {
    let url = format!("https://api.github.com/repos/{REPO}/releases?per_page=1");
    let raw = fetch_text(&url).context("fetching latest Crosstalk release from GitHub")?;
    let list: serde_json::Value = serde_json::from_str(&raw).context("parsing GitHub release JSON")?;
    let rel = list.as_array().and_then(|a| a.first()).context("no releases found on GitHub")?;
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

fn fetch_text(url: &str) -> Result<String> {
    let out = if cfg!(windows) {
        crate::procs::command("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!(
                    "$ProgressPreference='SilentlyContinue'; \
                     (Invoke-WebRequest -UseBasicParsing -Headers @{{'User-Agent'='crosstalk-xt'}} -Uri '{}').Content",
                    url.replace('\'', "''")
                ),
            ])
            .output()
            .context("running PowerShell to fetch release metadata")?
    } else {
        crate::procs::command("curl")
            .args(["-fsSL", "-H", "User-Agent: crosstalk-xt", url])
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
        crate::procs::command("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!(
                    "$ProgressPreference='SilentlyContinue'; \
                     Invoke-WebRequest -UseBasicParsing -Headers @{{'User-Agent'='crosstalk-xt'}} -Uri '{}' -OutFile '{}'",
                    url.replace('\'', "''"),
                    dest.display().to_string().replace('\'', "''")
                ),
            ])
            .output()
            .context("downloading release archive")?
    } else {
        crate::procs::command("curl")
            .args(["-fsSL", "-H", "User-Agent: crosstalk-xt", "-o", &dest.to_string_lossy(), url])
            .output()
            .context("downloading release archive")?
    };
    if !out.status.success() {
        bail!("download failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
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
/// version string (e.g. `"0.14.0"`).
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
pub fn replace_exe(target: &Path, new_exe: &Path) -> Result<()> {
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
        let _ = fs::remove_file(&backup);
        Ok(())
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
        Ok(())
    }
}

/// Download, verify, extract, and install the latest Windows release from
/// GitHub into the currently running executable's path.
pub fn install_latest() -> Result<(String, String, PathBuf)> {
    if !cfg!(windows) {
        bail!("prebuilt release downloads are Windows x86_64 only; build from source with `cargo build --release` and run `xt update --from target/release/xt`");
    }
    let current = env!("CARGO_PKG_VERSION").to_string();
    let rel = latest_release()?;
    if compare_versions(&current, &rel.version) == Some(Ordering::Greater)
        || compare_versions(&current, &rel.version) == Some(Ordering::Equal)
    {
        return Ok((current, rel.version, std::env::current_exe()?));
    }
    let zip_url = rel.zip_url.as_deref().context("release has no Windows x86_64 zip asset")?;
    let sha_url = rel.sha_url.as_deref().context("release has no SHA-256 checksum asset")?;
    let tmp = std::env::temp_dir().join(format!("xt-update-{}-{}", rel.tag, std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let cleanup = || {
        let _ = fs::remove_dir_all(&tmp);
    };
    let res = (|| -> Result<(String, String, PathBuf)> {
        let zip_path = tmp.join("release.zip");
        download_file(zip_url, &zip_path)?;
        let sha_text = fetch_text(sha_url).context("downloading SHA-256 checksum")?;
        verify_sha256(&zip_path, &sha_text)?;
        let extract_dir = tmp.join("extracted");
        let out = crate::procs::command("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!(
                    "$ProgressPreference='SilentlyContinue'; Expand-Archive -Path '{}' -DestinationPath '{}' -Force",
                    zip_path.display().to_string().replace('\'', "''"),
                    extract_dir.display().to_string().replace('\'', "''")
                ),
            ])
            .output()
            .context("extracting release archive")?;
        if !out.status.success() {
            bail!("extracting archive failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let exe = walkdir::WalkDir::new(&extract_dir)
            .into_iter()
            .flatten()
            .find(|e| e.file_type().is_file() && e.file_name().to_string_lossy().eq_ignore_ascii_case("xt.exe"))
            .map(|e| e.into_path())
            .context("release archive did not contain xt.exe")?;
        let new_ver = probe_version(&exe)?;
        let target = std::env::current_exe().context("locating the current xt executable")?;
        replace_exe(&target, &exe)?;
        Ok((current, new_ver, target))
    })();
    cleanup();
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(compare_versions("0.9.2", "0.14.0"), Some(Ordering::Less));
        assert_eq!(compare_versions("v0.14.0", "0.14.0"), Some(Ordering::Equal));
        assert_eq!(compare_versions("0.14.1", "0.14.0"), Some(Ordering::Greater));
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
