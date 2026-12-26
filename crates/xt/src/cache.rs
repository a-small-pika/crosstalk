//! Package caches and temporary files on the volume. Wires already build on
//! the volume, but tools keep their downloads and scratch files under the
//! user's profile on the system drive unless told otherwise. When a cache
//! folder is set, every command Crosstalk runs (`xt build`, `xt lock`, plug
//! checks) and every Claude Code session it starts is told to use it, through
//! the variables each tool reads. Nothing machine-wide is changed, so the
//! system drive keeps working when the volume is not attached.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::repo::{human, Repo};

/// Each variable and the folder under the cache folder it points at.
const VARS: [(&str, &str); 9] = [
    ("CARGO_HOME", "cargo"),
    ("BUN_INSTALL_CACHE_DIR", "bun"),
    ("npm_config_cache", "npm"),
    ("PIP_CACHE_DIR", "pip"),
    ("UV_CACHE_DIR", "uv"),
    ("NUGET_PACKAGES", "nuget"),
    ("TEMP", "tmp"),
    ("TMP", "tmp"),
    ("TMPDIR", "tmp"),
];

/// Written into the new Cargo home once the old one's downloads are in it.
const SEEDED: &str = ".xt-seeded";

/// What Cargo needs to build offline: the registry index, the downloaded
/// crates, Git dependencies, and the user's own settings. Unpacked sources
/// (`registry/src`, `git/checkouts`) are made again from these when needed,
/// and installed programs (`bin`) stay where `PATH` finds them.
const CARGO_PARTS: [&str; 7] =
    ["registry/index", "registry/cache", "git/db", "config.toml", "config", "credentials.toml", "credentials"];

/// The cache folder for a repository whose Crosstalk folder is `xt_dir`: one
/// folder at the root of that volume, shared by every repository on it.
pub fn default_dir(xt_dir: &Path) -> PathBuf {
    let mut root = PathBuf::new();
    for part in xt_dir.components() {
        match part {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => root.push(part.as_os_str()),
            _ => break,
        }
    }
    root.join("cache")
}

/// The variables and the folders they point at, or nothing when no cache
/// folder is set. Reads nothing from disk.
pub fn vars(repo: &Repo) -> Vec<(&'static str, PathBuf)> {
    let Some(dir) = &repo.cfg.cache_dir else { return Vec::new() };
    VARS.iter().map(|(name, sub)| (*name, dir.join(sub))).collect()
}

/// The variables for a command Crosstalk is about to run. Makes the folders,
/// and the first time, copies Cargo's downloads into the new Cargo home so
/// that offline builds keep working. If that cannot be done, Cargo is left
/// where it was and the rest still moves.
pub fn prepare(repo: &Repo) -> Result<(Vec<(&'static str, PathBuf)>, crate::temporary::CommandTemp)> {
    let mut out = vars(repo);
    for (_, dir) in &out {
        let _ = fs::create_dir_all(dir);
    }
    if let Some(i) = out.iter().position(|(n, _)| *n == "CARGO_HOME") {
        if let Err(e) = seed_cargo(&out[i].1) {
            eprintln!("xt: Cargo stays in its usual place: {e:#}");
            out.remove(i);
        }
    }
    out.extend(build_settings(repo));
    let temp = crate::temporary::assign(repo, &mut out, None)?;
    Ok((out, temp))
}

/// How builds in wires are run, beside where their caches go: without
/// incremental state when the repository says so, and through sccache when
/// it is asked for and installed. sccache does not cache incremental builds,
/// so it turns incremental state off too.
pub fn build_settings(repo: &Repo) -> Vec<(&'static str, PathBuf)> {
    let mut out = Vec::new();
    // xt's own compile cache comes first; sccache is for repositories without it.
    if repo.rust_cache_on() {
        if let Ok(me) = std::env::current_exe() {
            out.push(("RUSTC_WRAPPER", me));
            out.push(("XT_RUST_CACHE", crate::rustcache::folder(repo)));
        }
        match repo.cfg.cargo_incremental {
            Some(false) => out.push(("CARGO_INCREMENTAL", PathBuf::from("0"))),
            Some(true) => out.push(("CARGO_INCREMENTAL", PathBuf::from("1"))),
            None => {}
        }
        return out;
    }
    let sccache = if repo.cfg.sccache { crate::slots::on_path("sccache") } else { None };
    match (repo.cfg.cargo_incremental, &sccache) {
        (_, Some(_)) | (Some(false), None) => out.push(("CARGO_INCREMENTAL", PathBuf::from("0"))),
        (Some(true), None) => out.push(("CARGO_INCREMENTAL", PathBuf::from("1"))),
        (None, None) => {}
    }
    if let Some(program) = sccache {
        out.push(("RUSTC_WRAPPER", program));
        if let Some(dir) = &repo.cfg.cache_dir {
            out.push(("SCCACHE_DIR", dir.join("sccache")));
        }
    }
    out
}

/// The variables for an agent session, which must start at once: the Cargo
/// home only once it has been filled by a command that ran through Crosstalk.
pub fn for_session(repo: &Repo) -> Vec<(&'static str, PathBuf)> {
    let mut out: Vec<(&'static str, PathBuf)> = vars(repo)
        .into_iter()
        .filter(|(name, dir)| {
            let _ = fs::create_dir_all(dir);
            *name != "CARGO_HOME" || dir.join(SEEDED).is_file()
        })
        .collect();
    out.extend(build_settings(repo));
    out
}

pub fn disposable(repo: &Repo, cmd: &mut Command, cwd: &std::path::Path) {
    // Do not disturb an owner's policy, a developer override or the persistent gate.
    if repo.single_target() && repo.cfg.cargo_incremental.is_none()
        && std::env::var_os("CARGO_INCREMENTAL").is_none()
        && (cwd.starts_with(repo.cfg.xt_dir.join("slots")) || cwd == crate::trunkcheck::folder(repo))
    {
        cmd.env("CARGO_INCREMENTAL", "0");
    }
}

/// Give a command the variables. Each wire builds into its own `target`, and
/// what a plug saves for new wires is the gate lane's own, so a build folder
/// set for the whole machine is not passed on.
pub fn apply(cmd: &mut Command, vars: &[(&'static str, PathBuf)]) {
    apply_with(cmd, vars, false);
}

/// As [`apply`], optionally keeping the caller's `CARGO_TARGET_DIR` (when it
/// points inside this wire and the command runs in the wire itself).
pub fn apply_with(cmd: &mut Command, vars: &[(&'static str, PathBuf)], keep_target_dir: bool) {
    if !keep_target_dir {
        cmd.env_remove("CARGO_TARGET_DIR");
    }
    for (name, dir) in vars {
        cmd.env(name, dir);
    }
}

/// The session line that keeps a machine-wide `CARGO_TARGET_DIR` out of the
/// wires: each builds into its own `target`.
pub const UNSET_TARGET_DIR: &str = "unset CARGO_TARGET_DIR\n";

/// Lines for Claude Code's `CLAUDE_ENV_FILE`, which its shell reads before
/// every command of the session.
pub fn shell_lines(vars: &[(&'static str, PathBuf)]) -> String {
    vars.iter()
        .map(|(name, dir)| format!("export {name}='{}'\n", dir.display().to_string().replace('\'', r"'\''")))
        .collect()
}

/// The Cargo home in use before Crosstalk moved it.
fn old_cargo_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CARGO_HOME") {
        return Some(PathBuf::from(home));
    }
    let profile = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(profile).join(".cargo"))
}

fn seed_cargo(new_home: &Path) -> Result<()> {
    if new_home.join(SEEDED).is_file() {
        return Ok(());
    }
    // Several commands may start at once, from several repositories.
    let lock_path = new_home.join(".xt-seeding.lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("cannot open {}", lock_path.display()))?;
    lock.lock().context("waiting for another copy of Cargo's downloads")?;
    if new_home.join(SEEDED).is_file() {
        return Ok(());
    }
    let mut copied = 0u64;
    if let Some(old) = old_cargo_home().filter(|old| old.is_dir() && !same_place(old, new_home)) {
        eprintln!(
            "xt: copying Cargo's downloads from {} to {}, once. Builds run through xt use it from now on.",
            old.display(),
            new_home.display()
        );
        for part in CARGO_PARTS {
            copied += copy_tree(&old.join(part), &new_home.join(part))?;
        }
        eprintln!("xt: copied {}.", human(copied));
    }
    fs::write(new_home.join(SEEDED), format!("copied {copied} bytes\n"))?;
    Ok(())
}

fn same_place(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Copy a file or a folder tree, files in parallel. Returns the bytes copied.
/// A file already there with the same size is left alone, so an interrupted
/// copy picks up where it stopped.
fn copy_tree(from: &Path, to: &Path) -> Result<u64> {
    if from.is_file() {
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        return fs::copy(from, to).with_context(|| format!("copying {}", from.display()));
    }
    if !from.is_dir() {
        return Ok(0);
    }
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(from)?.to_path_buf();
        if entry.file_type().is_dir() {
            fs::create_dir_all(to.join(&rel))?;
        } else if entry.file_type().is_file() {
            files.push((rel, entry.metadata().map(|m| m.len()).unwrap_or(0)));
        }
    }
    files
        .par_iter()
        .map(|(rel, len)| {
            let dest = to.join(rel);
            if fs::metadata(&dest).map(|m| m.len() == *len).unwrap_or(false) {
                return Ok(0);
            }
            fs::copy(from.join(rel), &dest).with_context(|| format!("copying {}", from.join(rel).display()))
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn the_default_folder_is_at_the_root_of_the_volume() {
        assert_eq!(default_dir(Path::new(r"X:\repo\xt")), PathBuf::from(r"X:\cache"));
    }

    #[test]
    fn shell_lines_quote_every_path() {
        let lines = shell_lines(&[("TEMP", PathBuf::from("X:/it's/tmp"))]);
        assert_eq!(lines, "export TEMP='X:/it'\\''s/tmp'\n");
    }
}
