//! Who wrote something: the wire it was written from, and the agent behind
//! it, by its model, its conversation's session id and where that
//! conversation's transcript is. Every note entry, task change and wire
//! carries one, so that whoever reads it can go back to the conversation
//! that wrote it.
//!
//! What a command is told (`--model`, `--session`, `--transcript`) comes
//! first, then the `XT_MODEL`, `XT_SESSION` and `XT_TRANSCRIPT` variables
//! (Claude Code's session-start hook sets the last two), then what
//! `xt whoami` saved for the session. A command in a wire that is given no
//! session at all takes what `xt whoami` last saved in that wire, so an agent
//! whose tool starts every command afresh, with no hooks to set the
//! variables, says who it is once. Whatever is still missing is recorded as
//! "not given", and the command says how to give it.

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
#[derive(Default, Clone, Debug)]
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

fn safe(session: &str) -> String {
    session.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(80).collect()
}

impl Author {
    /// The author of what this command writes from `wire`.
    pub fn here(repo: Option<&Repo>, wire: &str) -> Author {
        Author::with(repo, wire, &GIVEN.get().cloned().unwrap_or_default())
    }

    /// The author from what a caller gave, then the variables, then what was
    /// saved for the session.
    pub fn with(repo: Option<&Repo>, wire: &str, given: &Given) -> Author {
        let mut session = clean(given.session.clone()).or_else(|| var("XT_SESSION"));
        let kept = match session.as_deref() {
            Some(s) => saved(repo, s),
            // No session given at all: whoever last said who they are in this wire.
            None => saved_in_wire(repo, wire).inspect(|k| session = clean(Some(k.session.clone()))),
        };
        let model = clean(given.model.clone())
            .or_else(|| var("XT_MODEL"))
            .or_else(|| kept.as_ref().map(|k| k.model.clone()).and_then(|m| clean(Some(m))))
            .or_else(|| clean(given.fallback_model.clone()).map(|f| format!("{NOT_GIVEN} ({f})")));
        let transcript = clean(given.transcript.clone())
            .or_else(|| var("XT_TRANSCRIPT"))
            .or_else(|| kept.as_ref().map(|k| k.transcript.clone()).and_then(|t| clean(Some(t))));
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

    /// Say, once per command, how to give what is missing.
    pub fn remind(&self) {
        let missing = self.missing();
        if missing.is_empty() || REMINDED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        eprintln!(
            "crosstalk: recorded as written by {}, with no {} given. Say who you are, so that readers can find the \
             conversation: `xt whoami --model <model id> --session <conversation id> --transcript <transcript path>` \
             once per session, or the same options on this command, or XT_MODEL, XT_SESSION and XT_TRANSCRIPT.",
            self.line(),
            missing.join(", ")
        );
    }

    /// Keep this author's model and transcript for its session, so that
    /// later commands of the session need only the session id; in a wire,
    /// keep all three for the wire too, so that later commands there need
    /// nothing.
    pub fn save(&self, repo: &Repo) -> anyhow::Result<std::path::PathBuf> {
        if self.session == NOT_GIVEN {
            anyhow::bail!("no session id: give --session <conversation id>, or set XT_SESSION");
        }
        let dir = repo.state.join("sessions");
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(format!("{}.json", safe(&self.session)));
        std::fs::write(&file, serde_json::to_vec_pretty(self)?)?;
        if self.wire != "main" && !self.wire.is_empty() {
            let by_wire = wire_file(repo, &self.wire);
            if let Some(dir) = by_wire.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&by_wire, serde_json::to_vec_pretty(self)?)?;
        }
        Ok(file)
    }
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
        if std::env::var_os("XT_MODEL").is_none() && std::env::var_os("XT_SESSION").is_none() {
            assert_eq!(b.model, "not given (claude-code 2.1)");
            assert_eq!(b.missing(), ["model", "session", "transcript"]);
        }
    }
}
