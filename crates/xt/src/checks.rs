//! The checks a plug runs, which of them a merge calls for, and the record of
//! what each plug ran.
//!
//! A check may be limited to paths: it then runs only when the merge changes
//! a file under one of them. A heavy check costs nothing on a plug that cannot
//! affect what it tests, so it can afford to be thorough when it does run.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

use crate::repo::Repo;

/// A command a plug must pass, run in the merged tree.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(from = "Written", into = "Written")]
pub struct Check {
    pub run: String,
    /// Run only when the merge changes a file matching one of these. Empty
    /// means always.
    pub paths: Vec<String>,
}

/// How a check is written in `config.json`: plain text when it always runs,
/// as it was before checks could be limited.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Written {
    Always(String),
    Limited {
        run: String,
        #[serde(default)]
        paths: Vec<String>,
    },
}

impl From<Written> for Check {
    fn from(w: Written) -> Check {
        match w {
            Written::Always(run) => Check { run, paths: Vec::new() },
            Written::Limited { run, paths } => Check { run, paths },
        }
    }
}

impl From<Check> for Written {
    fn from(c: Check) -> Written {
        match c.paths.is_empty() {
            true => Written::Always(c.run),
            false => Written::Limited { run: c.run, paths: c.paths },
        }
    }
}

impl Check {
    pub fn always(run: &str) -> Check {
        Check { run: run.to_string(), paths: Vec::new() }
    }

    /// A check for `paths`, given as one comma-separated text.
    pub fn limited(paths: &str, run: &str) -> Result<Check> {
        let paths: Vec<String> = paths.split(',').map(tidy).filter(|p| !p.is_empty()).collect();
        if paths.is_empty() || run.trim().is_empty() {
            bail!("a limited check needs paths and a command, as in --check-when \"crates/**\" \"cargo test\"");
        }
        Ok(Check { run: run.to_string(), paths })
    }

    /// Whether a merge that changed `changed` calls for this check.
    pub fn applies(&self, changed: &[String]) -> bool {
        self.paths.is_empty() || changed.iter().any(|file| self.paths.iter().any(|p| matches(p, file)))
    }

    /// The check as people read it.
    pub fn describe(&self) -> String {
        match self.paths.is_empty() {
            true => format!("`{}`", self.run),
            false => format!("`{}` (when {} changes)", self.run, self.paths.join(", ")),
        }
    }
}

fn tidy(path: &str) -> String {
    let path = path.trim().replace('\\', "/");
    path.trim_start_matches("./").trim_matches('/').to_string()
}

/// One name against one pattern part: `*` stands for any run of characters
/// and `?` for one.
pub fn name_matches(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some(b'*'), _) => name_matches(&pattern[1..], name) || (!name.is_empty() && name_matches(pattern, &name[1..])),
        (Some(b'?'), Some(_)) => name_matches(&pattern[1..], &name[1..]),
        (Some(p), Some(n)) if p == n => name_matches(&pattern[1..], &name[1..]),
        _ => false,
    }
}

fn parts_match(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        // The pattern is used up: it named this file, or a folder above it.
        None => true,
        Some((&"**", rest)) => (0..=path.len()).any(|skip| parts_match(rest, &path[skip..])),
        Some((part, rest)) => match path.split_first() {
            Some((name, below)) => name_matches(part.as_bytes(), name.as_bytes()) && parts_match(rest, below),
            None => false,
        },
    }
}

/// Whether the repository path `file` is covered by `pattern`. A pattern
/// names a file or a folder with everything in it; `*` and `?` stand for
/// characters within one name, and `**` for any number of folders.
pub fn matches(pattern: &str, file: &str) -> bool {
    let (pattern, file) = (tidy(pattern), tidy(file));
    let pattern: Vec<&str> = pattern.split('/').filter(|p| !p.is_empty()).collect();
    let file: Vec<&str> = file.split('/').collect();
    !pattern.is_empty() && parts_match(&pattern, &file)
}

/// One check as a plug ran it.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CheckRun {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_from: Option<String>,
    pub command: String,
    pub seconds: u64,
    #[serde(default = "yes")]
    pub passed: bool,
    /// Everything the check printed.
    #[serde(default)]
    pub log: PathBuf,
    /// How many times it was run on the same merged result: more than once
    /// when it failed and the plug was asked to run it again (`--retries`).
    #[serde(default = "one")]
    pub runs: u32,
    /// How many of those runs failed.
    #[serde(default)]
    pub failures: u32,
    /// A check the wire asked for itself, not one of the repository's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub own: bool,
}

fn yes() -> bool {
    true
}

fn one() -> u32 {
    1
}

/// The changed files that no limited check among `run` covers: only checks
/// that run on every change were run on them.
pub fn uncovered(run: &[Check], changed: &[String]) -> Vec<String> {
    let limited: Vec<&Check> = run.iter().filter(|c| !c.paths.is_empty()).collect();
    changed
        .iter()
        .filter(|file| !limited.iter().any(|c| c.paths.iter().any(|p| matches(p, file))))
        .take(200)
        .cloned()
        .collect()
}

/// The check list with some removed and some added, the rest kept in their
/// order. `remove` names checks by their number in the list as it was (from
/// 1, as `xt init --show` lists them) or by their command; a check added that
/// is there already is not added twice.
pub fn edit(list: Vec<Check>, remove: &[String], add: Vec<Check>) -> Result<Vec<Check>> {
    let mut gone = vec![false; list.len()];
    for which in remove {
        let which = which.trim();
        let at = match which.parse::<usize>() {
            Ok(n) if (1..=list.len()).contains(&n) => Some(n - 1),
            Ok(n) => anyhow::bail!("there is no check {n}: there are {} (`xt init --show` numbers them)", list.len()),
            Err(_) => list.iter().position(|c| c.run == which),
        };
        match at {
            Some(i) => gone[i] = true,
            None => anyhow::bail!("no check runs `{which}`: give its number as `xt init --show` lists them, or its command exactly"),
        }
    }
    let mut out: Vec<Check> = list.into_iter().zip(gone).filter(|(_, g)| !g).map(|(c, _)| c).collect();
    for c in add {
        if !out.iter().any(|o| o.run == c.run && o.paths == c.paths) {
            out.push(c);
        }
    }
    Ok(out)
}

/// The usual time of each check, by command: the middle of its runs that
/// passed in the last plugs on record.
pub fn usual_seconds(repo: &Repo) -> std::collections::HashMap<String, u64> {
    let mut times: std::collections::HashMap<String, Vec<u64>> = std::collections::HashMap::new();
    for record in records(repo).iter().rev() {
        for c in record.checks.iter().filter(|c| c.passed && c.failures == 0) {
            let seen = times.entry(c.command.clone()).or_default();
            if seen.len() < 9 {
                seen.push(c.seconds);
            }
        }
    }
    times
        .into_iter()
        .map(|(command, mut s)| {
            s.sort_unstable();
            (command, s[s.len() / 2])
        })
        .collect()
}

/// Put checks in the order a plug runs them: shortest first by their usual
/// time, so that a quick check that fails does so before a long build runs
/// (a plug stops at the first failure). A check with no time on record is
/// new, and goes first; equal times keep the order given. The repository
/// can keep the order given (`xt init --check-order given`).
pub fn order(repo: &Repo, run: &mut [Check]) {
    if repo.cfg.checks_in_given_order || run.len() < 2 {
        return;
    }
    let usual = usual_seconds(repo);
    run.sort_by_key(|c| usual.get(&c.run).copied().unwrap_or(0));
}

/// A short list for people: the first few names, then how many more.
pub fn name_some(names: &[String], first: usize) -> String {
    let mut out = names.iter().take(first).map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
    if names.len() > first {
        out.push_str(&format!(" and {} more", names.len() - first));
    }
    out
}

/// How one check has done across the plugs on record.
#[derive(Serialize, Default, Clone, Debug)]
pub struct History {
    pub command: String,
    /// Plugs that ran it.
    pub plugs: u32,
    /// Plugs in which it failed at least once (not counting a full disk).
    pub failed: u32,
    /// Plugs in which it both failed and passed on the same merged result.
    pub flaky: u32,
    /// The wires whose plugs it failed in.
    pub failed_wires: Vec<String>,
}

/// How each check has done across the plugs on record, by command.
pub fn history(repo: &Repo) -> Vec<History> {
    let mut out: Vec<History> = Vec::new();
    for record in records(repo) {
        for c in &record.checks {
            if c.reused_from.is_some() {
                continue;
            }
            let h = match out.iter_mut().position(|h| h.command == c.command) {
                Some(i) => &mut out[i],
                None => {
                    out.push(History { command: c.command.clone(), ..History::default() });
                    out.last_mut().unwrap()
                }
            };
            h.plugs += 1;
            let failed = record.state != "volume_full" && (!c.passed || c.failures > 0);
            if failed {
                h.failed += 1;
                if !h.failed_wires.contains(&record.wire) {
                    h.failed_wires.push(record.wire.clone());
                }
            }
            if c.failures > 0 && c.failures < c.runs {
                h.flaky += 1;
            }
        }
    }
    out
}

impl History {
    /// One line for people, or nothing when it never failed.
    pub fn describe(&self) -> String {
        if self.failed == 0 {
            return String::new();
        }
        let mut out = format!("failed in {} of the last {} plugs that ran it", self.failed, self.plugs);
        if self.flaky > 0 {
            out.push_str(&format!(", {} of them flaky (failed and passed on the same merge)", self.flaky));
        }
        if !self.failed_wires.is_empty() {
            out.push_str(&format!(
                ", in {} wire(s) ({})",
                self.failed_wires.len(),
                self.failed_wires.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        out
    }
}

/// What the record says about a check that just failed in the plug of
/// `wire`, whose merged commit is `commit` (that plug's own record is left
/// out). Only the runs since the check last passed tell where a failure
/// comes from: when it passed last time, the failure most likely comes from
/// this wire; when other wires have failed it since, trunk is likely at
/// fault. A rate over months says neither.
pub fn history_line(repo: &Repo, command: &str, wire: &str, commit: &str) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let all = records(repo);
    let mut earlier: Vec<(&Record, &CheckRun)> = Vec::new();
    for r in all.iter().rev().filter(|r| r.commit != commit && r.state != "volume_full") {
        if let Some(c) = r.checks.iter().find(|c| c.command == command) {
            earlier.push((r, c));
        }
    }
    failure_context(&earlier, wire, now)
}

/// [`history_line`] on the earlier runs of one check, newest first.
pub fn failure_context(earlier: &[(&Record, &CheckRun)], wire: &str, now: u64) -> String {
    let passed = |c: &CheckRun| c.passed && c.failures == 0;
    let Some((last, last_run)) = earlier.first() else { return String::new() };
    if passed(last_run) {
        return format!(
            "\nIts record: it passed in the last plug that ran it ({}, {} ago), so this failure most likely comes from \
             this wire's changes.",
            match last.wire == wire {
                true => "this wire's own earlier plug".to_string(),
                false => format!("wire {}", last.wire),
            },
            ago(now.saturating_sub(last.when_unix))
        );
    }
    // The failures since it last passed.
    let streak: Vec<&(&Record, &CheckRun)> = earlier.iter().take_while(|(_, c)| !passed(c)).collect();
    let mut others: Vec<&str> = Vec::new();
    for (r, _) in &streak {
        if r.wire != wire && !others.contains(&r.wire.as_str()) {
            others.push(&r.wire);
        }
    }
    let since = match earlier.iter().find(|(_, c)| passed(c)) {
        Some((r, _)) => format!("since it last passed {} ago", ago(now.saturating_sub(r.when_unix))),
        None => "and it has not passed in any plug on record".to_string(),
    };
    let plugs = |n: usize| match n {
        1 => "plug".to_string(),
        n => format!("{n} plugs"),
    };
    match others.is_empty() {
        true => format!("\nIts record: it also failed in this wire's last {} that ran it, {since}.", plugs(streak.len())),
        false => format!(
            "\nIts record: it has failed in {} earlier {} {since}, in other wires too ({}): a failure that follows \
             no one wire is likely on trunk.",
            streak.len(),
            if streak.len() == 1 { "plug" } else { "plugs" },
            others.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
        ),
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default)]
#[serde(default)]
pub struct Phases {
    pub queue_ms: u64,
    pub preparation_ms: u64,
    pub slot_wait_ms: u64,
    pub checks_ms: u64,
    pub save_ms: u64,
    pub advance_ms: u64,
    pub saved_files: u64,
    pub saved_bytes: u64,
    pub landing_ms: u64,
}

/// What one plug did: which commit it checked, with what, and how it ended.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Record {
    pub when_unix: u64,
    pub wire: String,
    /// `landed` or `failed`.
    pub state: String,
    /// The merged commit the checks ran on. Trunk holds it if the plug landed.
    pub commit: String,
    /// What the wire was merged onto.
    pub onto: String,
    pub checks: Vec<CheckRun>,
    /// Checks left out because the merge changed nothing they cover.
    #[serde(default)]
    pub skipped: Vec<String>,
    /// Changed files no limited check covered (see [`uncovered`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uncovered: Vec<String>,
    /// What was done about saved build output, in words. Empty when the
    /// checks started without any.
    #[serde(default)]
    pub build_output: String,
    pub ms: u64,
    #[serde(default)]
    pub phases: Option<Phases>,
    /// What the wire was for, as its maker described it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Who plugged it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<crate::ident::Author>,
}

/// How many plugs the record keeps.
const KEPT: usize = 200;

fn file(repo: &Repo) -> PathBuf {
    repo.state.join("landings.jsonl")
}

/// Add a plug to the record. Called while the plug queue is held, so one
/// writer at a time. A record that cannot be written never fails a plug.
pub fn remember(repo: &Repo, record: &Record) {
    let mut lines: Vec<String> =
        fs::read_to_string(file(repo)).unwrap_or_default().lines().map(String::from).collect();
    let Ok(line) = serde_json::to_string(record) else { return };
    lines.push(line);
    let from = lines.len().saturating_sub(KEPT);
    let _ = crate::repo::atomic_write(file(repo), (lines[from..].join("\n") + "\n").as_bytes());
}

/// The plugs on record, oldest first.
pub fn records(repo: &Repo) -> Vec<Record> {
    fs::read_to_string(file(repo))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// A length of time as people say it: `40 s`, `12 min`, `3 h`, `2 days`.
pub fn ago(seconds: u64) -> String {
    match seconds {
        s if s < 90 => format!("{s} s"),
        s if s < 5400 => format!("{} min", s / 60),
        s if s < 2 * 86_400 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

/// The last plug in one or two lines, for `xt status`.
pub fn describe_last(record: &Record, evidence: &[PathBuf], now: u64) -> String {
    let short = &record.commit[..record.commit.len().min(10)];
    let when = ago(now.saturating_sub(record.when_unix));
    let ran = |runs: &[CheckRun]| {
        runs.iter()
            .map(|c| match (c.runs > 1, c.own) {
                _ if c.reused_from.is_some() => format!("{} (reused tree check)", c.command),
                (true, _) => format!("`{}` ({} s, failed {} of {} runs)", c.command, c.seconds, c.failures, c.runs),
                (false, true) => format!("`{}` ({} s, the wire's own)", c.command, c.seconds),
                (false, false) => format!("`{}` ({} s)", c.command, c.seconds),
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    let mut out = match record.state.as_str() {
        "landed" => format!("Last plug: wire {} landed as {short}, {when} ago.", record.wire),
        _ => format!("Last plug: wire {} did not land, {when} ago.", record.wire),
    };
    let (passed, failed): (Vec<CheckRun>, Vec<CheckRun>) = record.checks.iter().cloned().partition(|c| c.passed);
    if !passed.is_empty() {
        out.push_str(&format!(" Passed: {}.", ran(&passed)));
    }
    for c in &failed {
        match record.state.as_str() {
            "volume_full" => out.push_str(&format!(
                " Not a failed check: the wires' volume filled up while `{}` ran, after {} s; log: {}.",
                c.command,
                c.seconds,
                c.log.display()
            )),
            _ if c.runs > 1 && c.failures < c.runs => out.push_str(&format!(
                " Flaky: `{}` failed {} of {} runs on the same merge; log: {}.",
                c.command,
                c.failures,
                c.runs,
                c.log.display()
            )),
            _ => out.push_str(&format!(" Failed: `{}` after {} s; log: {}.", c.command, c.seconds, c.log.display())),
        }
    }
    if record.checks.is_empty() {
        out.push_str(" No check was run.");
    }
    if !record.skipped.is_empty() {
        if record.skipped.len() <= 2 {
            out.push_str(&format!(" Skipped, nothing they cover changed: {}.", record.skipped.join("; ")));
        } else {
            out.push_str(&format!(" Skipped {} check(s) (nothing they cover changed).", record.skipped.len()));
        }
    }
    if !record.uncovered.is_empty() && record.state == "landed" {
        out.push_str(&format!(
            " No check limited to paths covered {}.",
            name_some(&record.uncovered, 4)
        ));
    }
    if !evidence.is_empty() {
        out.push_str(&format!(
            " Evidence: {}.",
            evidence.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
        ));
    }
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plug(wire: &str, when_unix: u64, passed: bool) -> Record {
        serde_json::from_value(serde_json::json!({
            "when_unix": when_unix, "wire": wire, "state": if passed { "landed" } else { "failed" },
            "commit": format!("{wire}{when_unix}"), "onto": "t", "ms": 1,
            "checks": [{ "command": "cargo test", "seconds": 5, "passed": passed, "runs": 1, "failures": u32::from(!passed) }],
        }))
        .unwrap()
    }

    fn context(records: &[Record], wire: &str) -> String {
        let earlier: Vec<(&Record, &CheckRun)> = records.iter().rev().map(|r| (r, &r.checks[0])).collect();
        failure_context(&earlier, wire, 10_000)
    }

    #[test]
    fn a_failure_is_put_on_trunk_only_when_other_wires_failed_since_it_passed() {
        // One agent's report: an old failure in another wire, then many passes.
        let mut records = vec![plug("parser-fix", 100, false)];
        records.extend((0..80).map(|i| plug("other", 200 + i, true)));
        let said = context(&records, "menu-rework");
        assert!(said.contains("passed in the last plug") && said.contains("this wire's changes"), "{said}");
        assert!(!said.contains("trunk"), "{said}");
        // Another wire failed since the last pass: likely trunk.
        records.push(plug("b", 9_000, false));
        let said = context(&records, "menu-rework");
        assert!(said.contains("likely on trunk") && said.contains("(b)"), "{said}");
        // Only this wire failed since: not trunk.
        records.push(plug("c", 9_100, true));
        records.push(plug("menu-rework", 9_200, false));
        let said = context(&records, "menu-rework");
        assert!(said.contains("this wire's last plug that ran it") && !said.contains("trunk"), "{said}");
        assert_eq!(context(&[], "x"), "");
    }

    #[test]
    fn a_pattern_covers_a_file_a_folder_or_names_with_stars() {
        assert!(matches("crates", "crates/xt/src/main.rs"));
        assert!(matches("crates/", "crates/xt/src/main.rs"));
        assert!(matches("crates/**", "crates/xt/src/main.rs"));
        assert!(matches("crates/*/src", "crates/xt/src/main.rs"));
        assert!(matches("**/*.rs", "crates/xt/src/main.rs"));
        assert!(matches("**/*.rs", "build.rs"));
        assert!(matches("samples\\demo\\**", "samples/demo/demo.project"));
        assert!(matches("Cargo.lock", "Cargo.lock"));
        assert!(matches("docs/**/*.md", "docs/a/b/c.md"));
        assert!(!matches("crates", "crates.md"));
        assert!(!matches("crates/xt", "crates/xtra/lib.rs"));
        assert!(!matches("*.rs", "crates/xt/src/main.rs"), "a star stays within one name");
        assert!(!matches("docs/**/*.md", "docs/a/b/c.txt"));
        assert!(!matches("", "anything"));
    }

    #[test]
    fn a_check_without_paths_always_applies() {
        let changed = vec!["docs/readme.md".to_string()];
        assert!(Check::always("cargo test").applies(&changed));
        assert!(Check::always("cargo test").applies(&[]));
        let limited = Check::limited("crates/**, samples/demo", "cargo run").unwrap();
        assert_eq!(limited.paths, ["crates/**", "samples/demo"]);
        assert!(!limited.applies(&changed));
        assert!(limited.applies(&["samples/demo/a.cfg".to_string()]));
        assert!(Check::limited(" , ", "cargo run").is_err());
    }

    #[test]
    fn checks_are_written_as_text_until_they_are_limited() {
        let checks = vec![Check::always("cargo test"), Check::limited("crates", "cargo build").unwrap()];
        let text = serde_json::to_string(&checks).unwrap();
        assert_eq!(text, r#"["cargo test",{"run":"cargo build","paths":["crates"]}]"#);
        assert_eq!(serde_json::from_str::<Vec<Check>>(&text).unwrap(), checks);
    }
}
