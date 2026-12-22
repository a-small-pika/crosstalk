//! Who wrote something: the wire it was written from, and the agent behind
//! it, by its model, its conversation's session id and where that
//! conversation's transcript is. Every note entry, task change and wire
//! carries one, so that whoever reads it can go back to the conversation
//! that wrote it.
//!
//! What a command is told (`--model`, `--session`, `--transcript`) comes
//! first, then the `XT_MODEL`, `XT_SESSION` and `XT_TRANSCRIPT` variables
//! (Claude Code's session-start hook sets the last two), then the session id
//! Claude Code gives every command it runs (`CLAUDE_CODE_SESSION_ID`), then
//! what `xt whoami` saved for the session. A command given no session at all
//! takes what was last saved for the agent process that ran it (the program
//! above the shells: Claude Code's own process, say), else what `xt whoami`
//! last saved in its wire, so an agent whose tool starts every command afresh,
//! with no hooks to set the variables, says who it is once. Whatever is still
//! missing is recorded as "not given", and the command says how to give it:
//! in full the first time for an agent, in one line after that.

use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

use crate::repo::Repo;

/// What is recorded for a part nobody gave.
pub const NOT_GIVEN: &str = "not given";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Author {
    /// The wire it was written from, or `main`.
    pub wire: String,
    /// The model's identifier, as the agent knows it.
    pub model: String,
    /// The conversation's session id.
    pub session: String,
    /// Where the conversation's transcript is, when known.
    #[serde(default)]
    pub transcript: String,
}

/// What this command was told on its command line or by its caller.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Given {
    pub model: Option<String>,
    pub session: Option<String>,
    pub transcript: Option<String>,
    /// A last resort for the model, such as the MCP client's name.
    pub fallback_model: Option<String>,
}

static GIVEN: OnceLock<Given> = OnceLock::new();
static REMINDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Record what the command line said, once, at start.
pub fn set(given: Given) {
    let _ = GIVEN.set(given);
}

fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|v| !v.is_empty() && v != NOT_GIVEN)
}

fn var(name: &str) -> Option<String> {
    clean(std::env::var(name).ok())
}

/// Whether this command knows its session itself, instead of taking the one
/// last saved for the wire or the program that ran it.
pub fn session_known() -> bool {
    GIVEN.get().is_some_and(|g| clean(g.session.clone()).is_some())
        || var("XT_SESSION").is_some()
        || var("CLAUDE_CODE_SESSION_ID").is_some()
}

/// What `xt whoami` saved for a session.
fn saved(repo: Option<&Repo>, session: &str) -> Option<Author> {
    let repo = repo?;
    let file = repo.state.join("sessions").join(format!("{}.json", safe(session)));
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// Where `xt whoami` keeps the last author it was told in a wire.
fn wire_file(repo: &Repo, wire: &str) -> std::path::PathBuf {
    repo.state.join("sessions").join("by-wire").join(format!("{}.json", safe(wire)))
}

/// What `xt whoami` last saved in `wire`. The main folder has none: many
/// agents share it.
fn saved_in_wire(repo: Option<&Repo>, wire: &str) -> Option<Author> {
    let repo = repo?;
    if wire == "main" || wire.is_empty() {
        return None;
    }
    serde_json::from_slice(&std::fs::read(wire_file(repo, wire)).ok()?).ok()
}

/// Forget what was saved in a wire, as when it is removed.
pub fn forget_wire(repo: &Repo, wire: &str) {
    let _ = std::fs::remove_file(wire_file(repo, wire));
}

/// Where `xt whoami` keeps what it was told by the agent process that ran it.
fn agent_file(repo: &Repo, agent: &crate::procs::Agent) -> std::path::PathBuf {
    repo.state.join("sessions").join("by-agent").join(format!("{}.json", agent.key()))
}

/// Whether the agent program of session `session` is still running, from
/// what its commands saved for it: `Some(true)` when one of its programs
/// runs, `Some(false)` when every program it was seen in has ended, `None`
/// when it was never seen (then nobody can say).
pub fn session_running(state: &std::path::Path, session: &str, procs: &[crate::procs::Proc]) -> Option<bool> {
    let dir = state.join("sessions").join("by-agent");
    let mut seen = false;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let Some(author) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Author>(&b).ok()) else { continue };
        if author.session != session {
            continue;
        }
        // The file is named `<program>-<pid>-<started>.json`.
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let mut parts = stem.rsplitn(3, '-');
        let (Some(started), Some(pid)) =
            (parts.next().and_then(|s| s.parse::<u64>().ok()), parts.next().and_then(|p| p.parse::<u32>().ok()))
        else {
            continue;
        };
        seen = true;
        if procs.iter().any(|p| p.pid == pid && p.started.is_some_and(|s| s.abs_diff(started) <= 1)) {
            return Some(true);
        }
    }
    seen.then_some(false)
}

/// What was last saved for the agent process that ran this command. Past a
/// program that runs scripts (an agent's helper script between its shell and
/// `xt`), the programs above it are asked too, a few at most.
fn saved_by_agent(repo: Option<&Repo>) -> Option<Author> {
    let repo = repo?;
    for agent in crate::procs::agents().iter().take(4) {
        if let Some(author) = std::fs::read(agent_file(repo, agent)).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
            return Some(author);
        }
        if !crate::procs::runs_scripts(&agent.name) {
            break;
        }
    }
    None
}

/// The session id Claude Code gives the commands it runs, and the path of
/// that session's transcript, found among Claude Code's projects.
fn claude_code_session() -> Option<(String, Option<String>)> {
    let session = var("CLAUDE_CODE_SESSION_ID")?;
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|h| std::path::Path::new(&h).join(".claude")));
    let file = format!("{}.jsonl", safe(&session));
    let transcript = config.and_then(|c| std::fs::read_dir(c.join("projects")).ok()).and_then(|dirs| {
        dirs.flatten().map(|d| d.path().join(&file)).find(|p| p.is_file()).map(|p| p.display().to_string())
    });
    Some((session, transcript))
}

pub(crate) fn safe(session: &str) -> String {
    session.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(80).collect()
}

/// If `agent_id` is given and a subagent transcript exists beside a Claude
/// Code session transcript (`<dir>/<session>/subagents/agent-<id>.jsonl`),
/// return it.
fn subagent_transcript(parent_transcript: &str, agent_id: &str) -> Option<String> {
    let path = std::path::Path::new(parent_transcript);
    let stem = path.file_stem()?.to_string_lossy();
    let dir = path.parent()?.join(stem.as_ref()).join("subagents");
    let id = safe(agent_id);
    for candidate in [format!("{id}.jsonl"), format!("agent-{id}.jsonl")] {
        let file = dir.join(candidate);
        if file.is_file() {
            return Some(file.display().to_string());
        }
    }
    None
}

impl Given {
    /// As known here, for a process that will not be below the agent's: part
    /// of it is found through the programs above this one.
    pub fn settled(&self, repo: &Repo, wire: &str) -> Given {
        let author = Author::with(Some(repo), wire, self);
        Given {
            model: Some(author.model).filter(|m| !m.starts_with(NOT_GIVEN)),
            session: clean(Some(author.session)),
            transcript: clean(Some(author.transcript)),
            fallback_model: self.fallback_model.clone(),
        }
    }
}

impl Author {
    /// The author of what this command writes from `wire`.
    pub fn here(repo: Option<&Repo>, wire: &str) -> Author {
        Author::with(repo, wire, &GIVEN.get().cloned().unwrap_or_default())
    }

    /// The author from what a caller gave, then the variables, then what was
    /// saved for the wire (within the same session) or the session.
    pub fn with(repo: Option<&Repo>, wire: &str, given: &Given) -> Author {
        let mut session = clean(given.session.clone()).or_else(|| var("XT_SESSION"));
        let mut found_transcript = None;
        if session.is_none() {
            if let Some((s, t)) = claude_code_session() {
                session = Some(s);
                found_transcript = t;
            }
        }
        let (wire_kept, agent_kept, kept) = match session.as_deref() {
            Some(s) => {
                // A wire-scoped identity set by a subagent sharing this session
                // applies in its own wire without overwriting the session's.
                let wire_kept = saved_in_wire(repo, wire).filter(|w| w.session == s);
                (wire_kept, None, saved(repo, s))
            }
            // No session given at all (non-hook agents): wire-scoped identity
            // takes precedence inside its wire so a subagent's own model or
            // transcript is not shadowed by the parent process's saved identity,
            // while still inheriting any missing fields from the parent process
            // or session.
            None => {
                let wire_kept = saved_in_wire(repo, wire);
                let agent_kept = saved_by_agent(repo)
                    .filter(|k| !k.model.starts_with(NOT_GIVEN) || k.session != NOT_GIVEN);
                session = wire_kept
                    .as_ref()
                    .and_then(|k| clean(Some(k.session.clone())))
                    .or_else(|| agent_kept.as_ref().and_then(|k| clean(Some(k.session.clone()))));
                let session_kept = session.as_deref().and_then(|s| saved(repo, s));
                (wire_kept, agent_kept, session_kept)
            }
        };
        let model = clean(given.model.clone())
            .or_else(|| var("XT_MODEL"))
            .or_else(|| wire_kept.as_ref().and_then(|k| clean(Some(k.model.clone()))))
            .or_else(|| agent_kept.as_ref().and_then(|k| clean(Some(k.model.clone()))))
            .or_else(|| kept.as_ref().and_then(|k| clean(Some(k.model.clone()))))
            .or_else(|| clean(given.fallback_model.clone()).map(|f| format!("{NOT_GIVEN} ({f})")));
        let mut transcript = clean(given.transcript.clone())
            .or_else(|| wire_kept.as_ref().and_then(|k| clean(Some(k.transcript.clone()))))
            .or_else(|| var("XT_TRANSCRIPT"))
            .or_else(|| agent_kept.as_ref().and_then(|k| clean(Some(k.transcript.clone()))))
            .or_else(|| kept.as_ref().and_then(|k| clean(Some(k.transcript.clone()))))
            .or(found_transcript);
        if given.transcript.is_none() {
            if let (Some(base), Some(agent_id)) = (transcript.as_deref(), var("XT_AGENT_ID").or_else(|| var("CLAUDE_AGENT_ID"))) {
                if let Some(sub) = subagent_transcript(base, &agent_id) {
                    transcript = Some(sub);
                }
            }
        }
        Author {
            wire: wire.to_string(),
            model: model.unwrap_or_else(|| NOT_GIVEN.to_string()),
            session: session.unwrap_or_else(|| NOT_GIVEN.to_string()),
            transcript: transcript.unwrap_or_default(),
        }
    }

    /// Crosstalk itself, as when `xt check` writes a note.
    pub fn tool(name: &str) -> Author {
        Author { wire: name.to_string(), model: "none: written by xt".into(), session: "none".into(), transcript: String::new() }
    }

    /// Whether at least one real field (model, session, or transcript) is set.
    pub fn has_identity(&self) -> bool {
        !self.model.starts_with(NOT_GIVEN) || self.session != NOT_GIVEN || !self.transcript.is_empty()
    }

    /// Record this author as the default identity for `wire` so fresh shells
    /// started inside it inherit model, session, and transcript automatically.
    pub fn seed_wire(&self, repo: &Repo, wire: &str) {
        if wire == "main" || wire.is_empty() || !self.has_identity() {
            return;
        }
        let mut me = self.clone();
        me.wire = wire.to_string();
        if me.model.starts_with(NOT_GIVEN) {
            me.model = NOT_GIVEN.to_string();
        }
        let file = wire_file(repo, wire);
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(body) = serde_json::to_vec_pretty(&me) {
            let _ = crate::repo::atomic_write(&file, &body);
        }
    }

    /// `KEY=VALUE` environment assignments for the known fields, for passing
    /// identity into spawned subshells or worker processes (`xt whoami --env`).
    pub fn env_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.model.starts_with(NOT_GIVEN) && !self.model.is_empty() {
            out.push(format!("XT_MODEL={}", self.model));
        }
        if self.session != NOT_GIVEN && !self.session.is_empty() {
            out.push(format!("XT_SESSION={}", self.session));
        }
        if !self.transcript.is_empty() {
            out.push(format!("XT_TRANSCRIPT={}", self.transcript));
        }
        out
    }

    /// The parts nobody gave.
    pub fn missing(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.model.starts_with(NOT_GIVEN) {
            out.push("model");
        }
        if self.session == NOT_GIVEN {
            out.push("session");
        }
        if self.transcript.is_empty() && self.session != "none" {
            out.push("transcript");
        }
        out
    }

    /// One line: `fix-login · model claude-opus-5-5 · session 2f1c · transcript C:\...`.
    pub fn line(&self) -> String {
        let mut out = format!("{} · model {} · session {}", self.wire, self.model, self.session);
        if !self.transcript.is_empty() {
            out.push_str(&format!(" · transcript {}", self.transcript));
        }
        out
    }

    /// The parts after the wire, for a log line: `[model ... · session ...]`.
    pub fn bracket(&self) -> String {
        let line = self.line();
        format!("[{}]", line.split_once(" · ").map(|(_, rest)| rest).unwrap_or(&line))
    }

    /// Read back a [`Author::line`].
    pub fn parse(line: &str) -> Author {
        let mut parts = line.split(" · ");
        let mut out = Author { wire: parts.next().unwrap_or("").trim().to_string(), ..Author::default() };
        for part in parts {
            let part = part.trim();
            if let Some(v) = part.strip_prefix("model ") {
                out.model = v.to_string();
            } else if let Some(v) = part.strip_prefix("session ") {
                out.session = v.to_string();
            } else if let Some(v) = part.strip_prefix("transcript ") {
                out.transcript = v.to_string();
            }
        }
        out
    }

    /// Say, once per command, how to give what is missing: in full the first
    /// time for the agent that ran it (or, where that agent cannot be told,
    /// once an hour in its place), in one line after that.
    pub fn remind(&self, repo: Option<&Repo>) {
        let missing = self.missing();
        if missing.is_empty() || REMINDED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        if repo.is_some_and(|r| told_before(r, &self.wire)) {
            eprintln!(
                "crosstalk: recorded with {} not given (`xt whoami` gives them once).",
                missing.join(", ")
            );
            return;
        }
        eprintln!(
            "crosstalk: recorded as written by {}, with no {} given. Say who you are once, so that readers can find \
             the conversation: `xt whoami --model <model id> --session <conversation id> --transcript <transcript path>`, \
             giving what you know; it is kept for the program that runs your commands (and in a wire, for the wire), \
             so later commands need nothing. Or give the same options to a command, or set XT_MODEL, XT_SESSION and \
             XT_TRANSCRIPT. Later commands say this in one line.",
            self.line(),
            missing.join(", ")
        );
    }

    /// Keep this author for its session, so that later commands of the
    /// session need only the session id; for the agent process that ran
    /// this, so that its later commands need nothing (a model alone is worth
    /// keeping there); and in a wire, for the wire too. Says where it was kept.
    pub fn save(&self, repo: &Repo) -> anyhow::Result<Vec<String>> {
        self.save_with(repo, true)
    }

    /// As [`save`], scoping a different model or transcript to the current wire
    /// when `explicit_session` is false and the inherited session already has
    /// another model or transcript saved (so a subagent in its own wire does
    /// not overwrite the parent session's identity).
    pub fn save_with(&self, repo: &Repo, explicit_session: bool) -> anyhow::Result<Vec<String>> {
        let mut me = self.clone();
        // A stand-in such as "not given (Claude Code)" is not worth keeping.
        if me.model.starts_with(NOT_GIVEN) {
            me.model = NOT_GIVEN.to_string();
        }
        let agent = crate::procs::agent();
        let in_wire = me.wire != "main" && !me.wire.is_empty();
        if me.session == NOT_GIVEN && agent.is_none() && !in_wire {
            anyhow::bail!(
                "no session id, and the program running this command could not be told: give --session <conversation id>, \
                 or set XT_SESSION"
            );
        }
        let body = serde_json::to_vec_pretty(&me)?;
        let write = |file: std::path::PathBuf| -> anyhow::Result<()> {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            crate::repo::atomic_write(&file, &body)?;
            Ok(())
        };
        if in_wire && !explicit_session && me.session != NOT_GIVEN {
            if let Some(existing) = saved(Some(repo), &me.session) {
                let model_differs = !existing.model.starts_with(NOT_GIVEN)
                    && !me.model.starts_with(NOT_GIVEN)
                    && existing.model != me.model;
                let transcript_differs = !existing.transcript.is_empty()
                    && !me.transcript.is_empty()
                    && existing.transcript != me.transcript;
                if model_differs || transcript_differs {
                    write(wire_file(repo, &me.wire))?;
                    let kept_what = match model_differs {
                        true => format!("model {}", existing.model),
                        false => format!("transcript {}", existing.transcript),
                    };
                    return Ok(vec![format!(
                        "wire {} only (session {} keeps {kept_what}; pass --session {} to change it for the whole session)",
                        me.wire, me.session, me.session
                    )]);
                }
            }
        }
        let mut kept = Vec::new();
        if me.session != NOT_GIVEN {
            write(repo.state.join("sessions").join(format!("{}.json", safe(&me.session))))?;
            kept.push(format!("session {}", me.session));
        }
        if let Some(agent) = &agent {
            prune(&repo.state.join("sessions").join("by-agent"));
            write(agent_file(repo, agent))?;
            kept.push(format!("the program running your commands, {}", agent.describe()));
        }
        if in_wire {
            write(wire_file(repo, &me.wire))?;
            kept.push(format!("wire {}", me.wire));
        }
        Ok(kept)
    }
}

/// Files older than a week in `dir`: kept for agents that have long ended.
pub(crate) fn prune(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() > 7 * 86_400);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Whether the full reminder was shown already to the agent that ran this
/// command: for as long as that agent runs, or, where it cannot be told, in
/// the last hour from this wire. Notes that it has been, if not.
fn told_before(repo: &Repo, wire: &str) -> bool {
    let dir = repo.state.join("sessions").join("reminded");
    let (file, lasts) = match crate::procs::agent() {
        Some(agent) => (dir.join(agent.key()), 7 * 86_400),
        None => (dir.join(format!("wire-{}", safe(wire))), 3_600),
    };
    let recent = std::fs::metadata(&file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs() < lasts);
    if !recent {
        prune(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&file, b"");
    }
    recent
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_author_line_reads_back() {
        let a = Author {
            wire: "fix-login".into(),
            model: "claude-opus-5-5".into(),
            session: "2f1c-77".into(),
            transcript: r"C:\Users\me\.claude\projects\x\2f1c-77.jsonl".into(),
        };
        assert_eq!(Author::parse(&a.line()), a);
        assert_eq!(a.bracket(), r"[model claude-opus-5-5 · session 2f1c-77 · transcript C:\Users\me\.claude\projects\x\2f1c-77.jsonl]");
        let given = Given { fallback_model: Some("claude-code 2.1".into()), ..Given::default() };
        let b = Author::with(None, "main", &given);
        let told = ["XT_MODEL", "XT_SESSION", "CLAUDE_CODE_SESSION_ID"].iter().any(|v| std::env::var_os(v).is_some());
        if !told {
            assert_eq!(b.model, "not given (claude-code 2.1)");
            assert_eq!(b.missing(), ["model", "session", "transcript"]);
        }
    }

    #[test]
    fn subagent_transcript_is_found_beside_parent_session() {
        let root = std::env::temp_dir().join(format!("xt-subagent-{}", std::process::id()));
        let sub = root.join("sess-1").join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let parent = root.join("sess-1.jsonl");
        let child = sub.join("agent-abc123.jsonl");
        std::fs::write(&parent, "{}\n").unwrap();
        std::fs::write(&child, "{}\n").unwrap();
        assert_eq!(subagent_transcript(&parent.to_string_lossy(), "abc123"), Some(child.display().to_string()));
        assert_eq!(subagent_transcript(&parent.to_string_lossy(), "agent-abc123"), Some(child.display().to_string()));
        assert_eq!(subagent_transcript(&parent.to_string_lossy(), "missing"), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
