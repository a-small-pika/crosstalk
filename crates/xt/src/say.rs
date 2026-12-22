//! What `xt` says beside its output. A standard-error stream that nobody
//! reads must never stop the work it reports on: the standard `eprintln!`
//! panics when the reader has gone, and waits for ever when it is only slow.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// The standard macro's name on purpose: every message of the program goes
/// through here, and none can end it.
macro_rules! eprintln {
    () => { $crate::say::line(format_args!("")) };
    ($($arg:tt)*) => { $crate::say::line(format_args!($($arg)*)) };
}

macro_rules! eprint {
    ($($arg:tt)*) => { $crate::say::part(format_args!($($arg)*)) };
}

struct Log {
    file: File,
    left: usize,
}

/// Where messages go in a process without a reader of its own: the MCP
/// server, and an operation it started in the background.
static LOG: Mutex<Option<Log>> = Mutex::new(None);

/// The most a log takes, beside its closing lines.
const LIMIT: usize = 1 << 20;

/// Write messages to `path` from here on, instead of to standard error.
pub fn to_file(path: &Path) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new().create(true).append(true).open(path)?;
    *LOG.lock().unwrap_or_else(PoisonError::into_inner) = Some(Log { file, left: LIMIT });
    Ok(())
}

pub fn line(text: std::fmt::Arguments) {
    if !log(text, false) {
        let _ = writeln!(std::io::stderr(), "{text}");
    }
}

pub fn part(text: std::fmt::Arguments) {
    if !log(text, false) {
        let _ = write!(std::io::stderr(), "{text}");
    }
}

/// A line a full log still takes: why the process ended.
pub fn last(text: std::fmt::Arguments) {
    if !log(text, true) {
        let _ = writeln!(std::io::stderr(), "{text}");
    }
}

/// Add to the log, if there is one: each line with the time it was said.
fn log(text: std::fmt::Arguments, always: bool) -> bool {
    // Put into words before the log is taken: a value may say something, or
    // panic, while it is being written out.
    let now = crate::repo::now_unix();
    let mut out = String::new();
    for line in text.to_string().lines() {
        out.push_str(&format!("{now} {line}\n"));
    }
    let mut log = LOG.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(log) = log.as_mut() else { return false };
    if always || log.left > 0 {
        log.left = log.left.saturating_sub(out.len());
        let _ = log.file.write_all(out.as_bytes());
    }
    true
}

/// The last thing a log says, without its time.
pub fn last_line(path: &Path) -> Option<String> {
    let text = String::from_utf8_lossy(&tail(path, 16 << 10)?).into_owned();
    let line = text.lines().rev().find(|l| l.split_once(' ').is_some_and(|(_, said)| !said.trim().is_empty()))?;
    let said = line.split_once(' ')?.1.trim();
    Some(said.strip_prefix("crosstalk:").unwrap_or(said).trim().chars().take(200).collect())
}

fn tail(path: &Path, bytes: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(bytes))).ok()?;
    let mut out = Vec::new();
    file.read_to_end(&mut out).ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_last_line_of_a_log_is_what_was_said_last() {
        let path = std::env::temp_dir().join(format!("xt-say-{}.log", std::process::id()));
        std::fs::write(&path, "10 crosstalk: plug a: merging\n12 crosstalk: plug a: running 2 checks\n13 \n").unwrap();
        assert_eq!(super::last_line(&path).as_deref(), Some("plug a: running 2 checks"));
        std::fs::write(&path, "").unwrap();
        assert_eq!(super::last_line(&path), None);
        std::fs::remove_file(path).unwrap();
    }
}
