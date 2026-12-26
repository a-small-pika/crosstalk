//! Opt-in playtest cleanup. Only receipt-owned TEMP may discard an entire
//! mirror. A legacy run can only lose selected, byte-identical project inputs.
use crate::{procs, repo::Repo, slots, temporary::plain, wire};
use anyhow::{ensure, Context, Result};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

fn valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn validate(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_file()
            && plain(path)
            && path.extension().is_some_and(|s| s == "yyp")
            && path.file_stem().and_then(|s| s.to_str()).is_some_and(valid),
        "--playtest-project needs an unlinked .yyp file named with letters, digits, - or _"
    );
    Ok(path.to_owned())
}

pub fn name(repo: &Repo) -> Option<String> {
    repo.cfg
        .playtest_project
        .as_ref()?
        .file_stem()?
        .to_str()
        .map(str::to_owned)
}

fn group(path: &Path, project: &str) -> bool {
    path.file_name().and_then(|p| p.to_str()).is_some_and(|n| {
        n.to_ascii_lowercase()
            .starts_with(&format!("{}-", project.to_ascii_lowercase()))
    })
}

fn save(from: &Path, to: &Path) -> Result<()> {
    ensure!(
        plain(from) && plain(to) && !to.try_exists()?,
        "linked or conflicting result {}",
        to.display()
    );
    fs::create_dir_all(to.parent().unwrap())?;
    fs::rename(from, to).with_context(|| format!("saving {}", from.display()))
}

fn evidence_dir(name: &str) -> bool {
    matches!(
        name,
        "local"
            | "save"
            | "saves"
            | "logs"
            | "log"
            | "shots"
            | "screenshots"
            | "captures"
            | "players"
            | "backups"
            | "evidence"
            | "user-data"
            | "userdata"
    )
}

fn evidence_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "log"
            | "sav"
            | "save"
            | "db"
            | "sqlite"
            | "sqlite3"
            | "jsonl"
            | "txt"
            | "land"
            | "mp4"
            | "webm"
            | "mov"
            | "gif"
            | "bmp"
            | "jpg"
            | "jpeg"
            | "png"
            | "webp"
    )
}

// The launcher keeps run data beside its project. Also rescue embedded
// output from older launchers. GameMaker sprite frames are project assets.
fn rescue_nested(root: &Path, dest: &Path, source: Option<&Path>) -> Result<()> {
    let mut walk = walkdir::WalkDir::new(root)
        .follow_root_links(false)
        .min_depth(1)
        .into_iter();
    while let Some(item) = walk.next() {
        let item = item?;
        let path = item.path();
        ensure!(!crate::links::is_link(path), "linked playtest entry {}", path.display());
        let rel = path.strip_prefix(root)?;
        if item.file_type().is_dir() {
            if !evidence_dir(&item.file_name().to_string_lossy().to_ascii_lowercase()) {
                continue;
            }
            walk.skip_current_dir();
        } else {
            if !evidence_file(path) {
                continue;
            }
            let frame = rel.starts_with("sprites")
                && path.extension().is_some_and(|e| e == "png")
                && path.file_stem().and_then(|f| f.to_str()).is_some_and(|s| {
                    s.len() == 36
                        && s.bytes().enumerate().all(|(i, c)| {
                            if matches!(i, 8 | 13 | 18 | 23) {
                                c == b'-'
                            } else {
                                c.is_ascii_hexdigit()
                            }
                        })
                });
            if frame {
                continue;
            }
            // A packaged resource such as a world template is not a new save.
            if rel.starts_with("datafiles") && source.is_some_and(|s| duplicate(path, &s.join(rel)).unwrap_or(false)) {
                continue;
            }
        }
        save(path, &dest.join(rel))?;
    }
    Ok(())
}

/// Called only after checking both ownership tokens and whether the tree
/// is in use. Never overwrite results, even after an interrupted move.
pub fn preserve(temp: &Path, token: &str, project: &str, source: Option<&Path>) -> Result<()> {
    ensure!(
        valid(project) && valid(token) && plain(temp),
        "invalid playtest receipt"
    );
    let out = temp
        .parent()
        .and_then(Path::parent)
        .context("missing cache root")?
        .join("playtest-results")
        .join(token);
    for entry in fs::read_dir(temp)? {
        let entry = entry?;
        let dir = entry.path();
        if !group(&dir, project) {
            continue;
        }
        ensure!(plain(&dir), "linked playtest group");
        let dest = out.join(entry.file_name());
        if !dir.is_dir() {
            save(&dir, &dest)?;
            continue;
        }
        for run in fs::read_dir(&dir)? {
            let run = run?;
            let path = run.path();
            let target = dest.join(run.file_name());
            let mirror = path.join(project);
            if !path.is_dir() || !plain(&mirror) || !mirror.join(format!("{project}.yyp")).is_file() {
                if !path.is_file() || !run.file_name().to_string_lossy().ends_with(".lock") {
                    save(&path, &target)?;
                }
                continue;
            }
            for part in fs::read_dir(&path)? {
                let part = part?;
                if part.file_name() == project {
                    rescue_nested(&part.path(), &target.join(project), source)?;
                } else if part.file_name() != ".play-worker" {
                    save(&part.path(), &target.join(part.file_name()))?;
                }
            }
        }
    }
    if out.exists() {
        eprintln!("crosstalk: saved playtest results in {}", out.display());
    }
    Ok(())
}

fn idle(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| {
        m.modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= Duration::from_secs(86400))
    })
}

fn duplicate(a: &Path, b: &Path) -> Result<bool> {
    if !b.is_file() || !plain(b) || fs::metadata(a)?.len() != fs::metadata(b)?.len() {
        return Ok(false);
    }
    let (mut left, mut right) = (fs::File::open(a)?, fs::File::open(b)?);
    let (mut x, mut y) = ([0u8; 16384], [0u8; 16384]);
    loop {
        let n = left.read(&mut x)?;
        if n == 0 {
            return Ok(right.read(&mut y)? == 0);
        }
        right.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

fn legacy(run: &Path, project: &str, source: &Path, preview: bool) -> Result<u64> {
    let mirror = run.join(project);
    let manifest = mirror.join(format!("{project}.yyp"));
    let log = run.join("log.txt");
    if !plain(&manifest)
        || !manifest.is_file()
        || !plain(&log)
        || !log.is_file()
        || !idle(&log)
        || !idle(run)
        || !idle(&mirror)
        || !idle(&manifest)
        || !["local", "shots", "data"].iter().any(|n| run.join(n).is_dir())
        || !duplicate(&manifest, &source.join(format!("{project}.yyp")))?
        || !plain(&mirror.join("air.toml"))
        || !mirror.join("air.toml").is_file()
        || wire::is_in_use(run)
    {
        return Ok(0);
    }
    let git = mirror.join(".git");
    if git.try_exists()? {
        // A copied worktree pointer is common. Only accept one whose actual
        // worktree outside TEMP still has the identical pointer.
        if !plain(&git) || !git.is_file() || fs::metadata(&git)?.len() > 1024 {
            return Ok(0);
        }
        let text = fs::read_to_string(&git)?;
        let Some(dir) = text.trim().strip_prefix("gitdir: ").map(Path::new) else {
            return Ok(0);
        };
        if !dir.is_absolute() || dir.parent() != Some(source.join(".git/worktrees").as_path()) || !plain(dir) {
            return Ok(0);
        }
        let back = PathBuf::from(fs::read_to_string(dir.join("gitdir"))?.trim());
        if !back.is_absolute()
            || crate::repo::is_inside(&back, run)
            || crate::repo::same_path(&back, &git)
            || !duplicate(&git, &back)?
        {
            return Ok(0);
        }
    }
    let mut bytes = 0u64;
    for tree in [
        "tools",
        "sounds",
        "sprites",
        "objects",
        "rooms",
        "scripts",
        "shaders",
        "options",
        "docs",
        "datafiles",
    ] {
        let root = mirror.join(tree);
        if !root.is_dir() || !plain(&root) {
            continue;
        }
        for item in walkdir::WalkDir::new(&root)
            .follow_root_links(false)
            .into_iter()
            .filter_entry(|e| {
                !crate::links::is_link(e.path()) && !evidence_dir(&e.file_name().to_string_lossy().to_ascii_lowercase())
            })
        {
            let entry = item?;
            let file = entry.path();
            if !entry.file_type().is_file() || evidence_file(file) || !idle(file) {
                continue;
            }
            let original = source.join(file.strip_prefix(&mirror)?);
            let before = fs::metadata(file)?;
            if !duplicate(file, &original)? {
                continue;
            }
            if !preview {
                let after = fs::symlink_metadata(file)?;
                if !plain(file) || before.len() != after.len() || before.modified()? != after.modified()? || !idle(&log)
                {
                    continue;
                }
                fs::remove_file(file)?;
            }
            bytes = bytes.saturating_add(before.len());
        }
    }
    Ok(bytes)
}

pub fn sweep(repo: &Repo, mut plan: Option<&mut crate::storage::Plan>, automatic: bool) {
    let (Some(cache), Some(path), Some(project)) = (&repo.cfg.cache_dir, &repo.cfg.playtest_project, name(repo)) else {
        return;
    };
    let tmp = cache.join("tmp");
    if !plain(&tmp) || !tmp.is_dir() || validate(path).is_err() || crate::repo::is_inside(path, &tmp) {
        return;
    }
    let Ok(Some(_lock)) = slots::try_quiet(repo, "playtest-cleanup") else {
        return;
    };
    let dirs = |p: &Path| {
        fs::read_dir(p)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect::<Vec<_>>()
    };
    let mut runs: Vec<_> = dirs(&tmp)
        .into_iter()
        .filter(|p| group(p, &project) && plain(p))
        .flat_map(|p| dirs(&p))
        .filter(|p| {
            plain(p)
                && idle(p)
                && p.join("log.txt").is_file()
                && p.join(&project).join(format!("{project}.yyp")).is_file()
        })
        .collect();
    if runs.is_empty() {
        return;
    }
    if automatic {
        runs.sort();
        let cursor = repo.state.join("playtest-cursor");
        let index = fs::read_to_string(&cursor)
            .ok()
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(0)
            % runs.len();
        let _ = crate::repo::atomic_write(cursor, (index + 1).to_string());
        runs = vec![runs.swap_remove(index)];
    }
    let processes = procs::list();
    let roots = runs.iter().map(|p| procs::fold(p)).collect::<Vec<_>>();
    let open = procs::open_under(&roots);
    for run in runs {
        let root = procs::fold(&run);
        if open.iter().any(|(_, file)| procs::within(file, &root)) {
            continue;
        }
        if processes.iter().any(|p| {
            p.command
                .as_ref()
                .is_some_and(|cmd| procs::names_path(&cmd.to_lowercase(), &root))
                || p.cwd.as_ref().is_some_and(|cwd| procs::within(cwd, &root))
        }) {
            continue;
        }
        let Ok(bytes) = legacy(&run, &project, path.parent().unwrap(), plan.is_some()) else {
            continue;
        };
        if bytes > 0 {
            let note = format!(
                "{} of duplicate playtest inputs in {}. Run data stays in place.",
                crate::repo::human(bytes),
                run.display()
            );
            if let Some(ref mut report) = plan {
                report.notes.push(note);
            } else {
                eprintln!("crosstalk: {note}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn a_result_collision_never_overwrites_a_save() {
        let cache = std::env::temp_dir().join(format!("xt-result-{}", std::process::id()));
        fs::create_dir(&cache).unwrap();
        let temp = cache.join("tmp/xt-test");
        let file = "game-play/first/local/save.bin";
        write(&temp.join(file), b"new");
        write(&cache.join("playtest-results/test").join(file), b"old");
        assert!(preserve(&temp, "test", "Game", None).is_err());
        assert_eq!(fs::read(temp.join(file)).unwrap(), b"new");
        assert_eq!(
            fs::read(cache.join("playtest-results/test").join(file)).unwrap(),
            b"old"
        );
        fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn legacy_preserves_edits_logs_saves_and_real_worktrees() {
        let cache = std::env::temp_dir().join(format!("xt-legacy-{}", std::process::id()));
        fs::create_dir(&cache).unwrap();
        let source = cache.join("source");
        let run = cache.join("tmp/game-play/first");
        let mirror = run.join("Game");
        let old = SystemTime::now() - Duration::from_secs(90000);
        let age = |file: PathBuf| {
            fs::File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(old)
                .unwrap()
        };
        for root in [&source, &mirror] {
            for name in [
                "Game.yyp",
                "air.toml",
                "tools/music/loop.ogg",
                "tools/local/player.bin",
                "scripts/edit.gml",
                "tools/screenshot.png",
            ] {
                write(&root.join(name), b"same");
                age(root.join(name));
            }
        }
        write(&run.join("log.txt"), b"log");
        write(&run.join("local/save"), b"save");
        write(&mirror.join("scripts/edit.gml"), b"edit");
        age(mirror.join("scripts/edit.gml"));
        let file = mirror.join("tools/music/loop.ogg");
        assert_eq!(legacy(&run, "Game", &source, false).unwrap(), 0);
        age(run.join("log.txt"));
        // Exercise time and identity checks with real directory modification times.
        for path in [&run, &mirror] {
            let mut options = fs::OpenOptions::new();
            options.write(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.custom_flags(0x02000000).access_mode(0x100);
            }
            #[cfg(windows)]
            options.open(path).unwrap().set_modified(old).unwrap();
            #[cfg(not(windows))]
            fs::File::open(path).unwrap().set_modified(old).unwrap();
        }
        assert_eq!(legacy(&run, "Game", &source, true).unwrap(), 4);
        assert!(file.is_file());
        assert_eq!(legacy(&run, "Game", &source, false).unwrap(), 4);
        assert!(!file.exists());
        for path in [
            "local/save",
            "log.txt",
            "Game/tools/local/player.bin",
            "Game/tools/screenshot.png",
            "Game/scripts/edit.gml",
        ] {
            assert!(run.join(path).is_file(), "{path}");
        }
        fs::remove_dir_all(cache).unwrap();
    }
}
