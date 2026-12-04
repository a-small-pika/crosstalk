//! Timing, for finding out where a command spends its time. Set `XT_TRACE=1`
//! and every Git call and every named step is printed to stderr with how long
//! it took, followed by totals. Costs nothing when off.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

static GIT_CALLS: AtomicU64 = AtomicU64::new(0);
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
