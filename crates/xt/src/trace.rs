//! Timing, for finding out where a command spends its time. Set `XT_TRACE=1`
//! and every Git call and every named step is printed to stderr with how long
//! it took, followed by totals. Costs nothing when off.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

static GIT_CALLS: AtomicU64 = AtomicU64::new(0);
static PROGRESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Say on stderr how long each stage a person waits for took, as it ends:
/// for `xt wire new`, which otherwise says nothing for a minute.
pub fn progress_on() {
    PROGRESS.store(true, Ordering::Relaxed);
}

/// A line of progress, when that is on.
pub fn progress(line: &str) {
    if PROGRESS.load(Ordering::Relaxed) {
        eprintln!("crosstalk: {line}");
    }
}

/// The stages worth a progress line, by their span's name.
fn stage(name: &str) -> Option<&'static str> {
    Some(match name {
        "files: hard links and real folders" => "files in place",
        "changes since the base" => "brought to its commit",
        "build output" => "build output restored",
        "owned paths" => "listed paths made editable",
        "seed" => "seed list's files cloned",
        "lfs pointers" => "large-file pointers filled",
        _ => return None,
    })
}
static GIT_MICROS: AtomicU64 = AtomicU64::new(0);

pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("XT_TRACE").is_some_and(|v| !v.is_empty() && v != "0"))
}

/// Record one Git process that has just finished.
pub fn git_call(args: &[std::ffi::OsString], started: Instant) {
    let took = started.elapsed();
    GIT_CALLS.fetch_add(1, Ordering::Relaxed);
    GIT_MICROS.fetch_add(took.as_micros() as u64, Ordering::Relaxed);
    if on() {
        let shown: Vec<String> = args.iter().take(8).map(|a| a.to_string_lossy().chars().take(60).collect()).collect();
        eprintln!("[trace] {:>8.1} ms  git {}", took.as_secs_f64() * 1000.0, shown.join(" "));
    }
}

/// A named step; prints how long it took when it ends.
pub struct Span {
    name: &'static str,
    started: Instant,
}

pub fn span(name: &'static str) -> Span {
    Span { name, started: Instant::now() }
}

impl Drop for Span {
    fn drop(&mut self) {
        if on() {
            eprintln!("[trace] {:>8.1} ms  {}", self.started.elapsed().as_secs_f64() * 1000.0, self.name);
        }
        // A stage that took no time had nothing to do: nothing to say.
        let took = self.started.elapsed().as_secs_f64();
        if let Some(label) = stage(self.name).filter(|_| took >= 0.05) {
            progress(&format!("  {label} ({took:.1} s)"));
        }
    }
}

/// Totals for the whole command.
pub fn summary(started: Instant) {
    if on() {
        eprintln!(
            "[trace] {:>8.1} ms  total, of which {:.1} ms in {} git call(s)",
            started.elapsed().as_secs_f64() * 1000.0,
            GIT_MICROS.load(Ordering::Relaxed) as f64 / 1000.0,
            GIT_CALLS.load(Ordering::Relaxed)
        );
    }
}
