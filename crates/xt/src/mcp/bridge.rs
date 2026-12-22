//! The remaining MCP operations are generated from xt's own argument definitions.
//! Always parse the final argv with the CLI before starting the same executable.
use super::*;
use crate::{AgentsCmd, Cli, Cmd, VolumeCmd, WireCmd};
use anyhow::bail;
use clap::{ArgAction, CommandFactory, Parser};
use std::io::Read;
use std::process::Stdio;

struct Tool {
    path: Vec<String>,
    command: clap::Command,
    schema: Value,
}

fn catalog() -> &'static [Tool] {
    static TOOLS: std::sync::OnceLock<Vec<Tool>> = std::sync::OnceLock::new();
    TOOLS.get_or_init(|| {
        let mut root = Cli::command();
        root.build();
        let native = base_tools()
            .as_array()
            .unwrap()
            .iter()
            .cloned()
            .chain(feedback_tools())
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        let mut tools = Vec::new();
        visit(&root, vec![], &native, &mut tools);
        tools
    })
}

fn fields(cmd: &clap::Command) -> impl Iterator<Item = &clap::Arg> {
    cmd.get_arguments().filter(|a| {
        !a.is_hide_set() && !a.is_global_set() && !matches!(a.get_id().as_str(), "help" | "version" | "repo")
    })
}

fn visit(cmd: &clap::Command, path: Vec<String>, native: &[String], tools: &mut Vec<Tool>) {
    if cmd.has_subcommands() {
        for child in cmd.get_subcommands() {
            if child.is_hide_set() || matches!(child.get_name(), "help" | "mcp" | "purge") {
                continue;
            }
            let mut sub = path.clone();
            sub.push(child.get_name().to_owned());
            visit(child, sub, native, tools);
        }
        return;
    }
    let name = path.join("_").replace('-', "_");
    if native.contains(&name) || matches!(name.as_str(), "feedback_add" | "job") {
        return;
    }
    let mut props = signed(json!({
        "wire":{"type":"string","description":"Run in this registered wire. Defaults to the session folder."},
        "json":{"type":"boolean","description":"Request machine-readable output where supported."}
    }));
    let mut required = Vec::new();
    if path[0] == "hook" {
        props["input"] = json!({"type":"object","description":"Hook event on standard input."});
        required.push("input");
    }
    for a in fields(cmd) {
        let id = a.get_id().as_str();
        let mut field = match a.get_action() {
            ArgAction::SetTrue | ArgAction::SetFalse => json!({"type":"boolean"}),
            ArgAction::Append => json!({"type":"array","items":{"type":"string"}}),
            _ => json!({"type":"string"}),
        };
        if let Some(h) = a.get_help() {
            field["description"] = json!(h.to_string());
        }
        if a.is_required_set() {
            required.push(id);
        }
        props[id] = field;
    }
    let about = cmd.get_about().map(ToString::to_string).unwrap_or_default();
    let mut schema = json!({"name":name,"description":format!("Run xt {} in the session or named wire. {about}",path.join(" ")),
        "inputSchema":{"type":"object","properties":props,"additionalProperties":false}});
    if !required.is_empty() {
        schema["inputSchema"]["required"] = json!(required);
    }
    tools.push(Tool { path, command: cmd.clone(), schema });
}

pub(super) fn extend(list: &mut Vec<Value>, feedback: bool) {
    list.extend(catalog().iter().filter(|t| feedback || t.path[0] != "feedback").map(|t| t.schema.clone()));
    if !feedback && owner().is_err() {
        if let Some(init) = list.iter_mut().find(|t| t["name"] == "init") {
            init["inputSchema"]["properties"].as_object_mut().unwrap().remove("feedback");
        }
    }
    list.push(json!({"name":"plug_queue","description":"Show the active plug and ordered waiting tickets with stage, progress and estimates.",
        "inputSchema":{"type":"object","properties":{}}}));
    list.push(json!({"name":"xt_cli","description":"Run a noninteractive xt command with exact CLI arguments, including --help. Omit xt. Owner actions require XT_OWNER=1 on the server. Use wire to select the working folder.",
        "inputSchema":{"type":"object","properties":signed(json!({"args":{"type":"array","items":{"type":"string"}},"wire":{"type":"string"},"input":{"type":"object","description":"For hook events only"}})),"required":["args"],"additionalProperties":false}}));
}

fn arguments(args: &Value, key: &str) -> Result<Vec<String>> {
    args[key]
        .as_array()
        .context("expected an argument array")?
        .iter()
        .map(|v| v.as_str().map(String::from).context("arguments must be strings"))
        .collect()
}

fn argv(name: &str, args: &Value) -> Result<Vec<String>> {
    if name == "xt_cli" {
        return arguments(args, "args");
    }
    if name == "plug_queue" {
        return Ok(vec!["plug".into(), "--queue".into(), "--json".into()]);
    }
    let tool = catalog().iter().find(|t| t.schema["name"] == name).with_context(|| format!("unknown tool {name}"))?;
    for key in args.as_object().context("expected arguments object")?.keys() {
        if key != "background" && tool.schema["inputSchema"]["properties"].get(key).is_none() {
            bail!("unknown argument {key} for {name}")
        }
    }
    let mut out = tool.path.clone();
    let mut pos = vec![];
    if flag(args, "json")? {
        out.push("--json".into());
    }
    for a in fields(&tool.command) {
        let id = a.get_id().as_str();
        let Some(value) = args.get(id) else { continue };
        let values = match a.get_action() {
            ArgAction::SetTrue | ArgAction::SetFalse => {
                if flag(args, id)? {
                    out.push(format!("--{}", a.get_long().unwrap()));
                }
                continue;
            }
            ArgAction::Append if id == "command" => arguments(args, id)?,
            ArgAction::Append => string_list(args, id)?,
            _ => vec![value.as_str().with_context(|| format!("{id} must be a string"))?.to_owned()],
        };
        if let Some(long) = a.get_long() {
            out.extend(values.into_iter().map(|v| format!("--{long}={v}")));
        } else {
            pos.extend(values);
        }
    }
    if !pos.is_empty() {
        out.push("--".into());
        out.extend(pos);
    }
    Ok(out)
}

pub(super) fn owner() -> Result<()> {
    if std::env::var("XT_OWNER").as_deref() != Ok("1") {
        bail!("owner action requires a server started with XT_OWNER=1")
    }
    Ok(())
}

fn authorize(cmd: &Cmd, cwd: &Path) -> Result<()> {
    match cmd {
        Cmd::Purge { dry_run: false } => bail!("purge is human-only. Use xt purge --dry-run for inspection"),
        Cmd::Mcp { .. }
        | Cmd::CloneTree { .. }
        | Cmd::Measure { .. }
        | Cmd::Wire { cmd: WireCmd::Drop { waiting: true, .. } }
        | Cmd::Job { run: true, .. }
        | Cmd::Job { launch: true, .. }
        | Cmd::Update { check_background: true, .. } => bail!("nested servers and internal commands are unavailable"),
        Cmd::Build { repo: Some(_), .. } => bail!("use wire to select a folder within the server repository"),
        Cmd::Feedback { .. } if !Repo::open(cwd)?.cfg.feedback => bail!("feedback is disabled"),
        Cmd::Volume {
            cmd:
                VolumeCmd::Status { .. }
                | VolumeCmd::Create { dry_run: true, .. }
                | VolumeCmd::Remove { dry_run: true, .. }
                | VolumeCmd::Grow { dry_run: true, .. }
                | VolumeCmd::Compact { dry_run: true, .. },
        } => Ok(()),
        Cmd::Init { show: false, .. }
        | Cmd::Gc { dry_run: false, .. }
        | Cmd::Golden { .. }
        | Cmd::Unlock { .. }
        | Cmd::Check { .. }
        | Cmd::Update { check: false, .. }
        | Cmd::Volume { .. }
        | Cmd::Agents { cmd: AgentsCmd::Install { .. } }
        | Cmd::Wire { cmd: WireCmd::Migrate { dry_run: false, .. } }
        | Cmd::Build { trim: true, .. }
        | Cmd::Build { trim_all: true, .. }
        | Cmd::Cache { trim: true, .. }
        | Cmd::Cache { clear: true, .. }
        | Cmd::Hook { .. } => owner(),
        _ => Ok(()),
    }
}

/// What the command says of its own progress, passed on as this process's:
/// to a job's log, where a poll finds the stage it is at.
#[derive(Default)]
struct Progress(Vec<u8>);

impl Progress {
    fn see(&mut self, bytes: &[u8]) {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            if self.0.len() < 4096 {
                self.0.extend(part);
            }
            if part.ends_with(b"\n") {
                if self.0.starts_with(b"crosstalk: ") {
                    eprintln!("{}", String::from_utf8_lossy(&self.0).trim_end());
                }
                self.0.clear();
            }
        }
    }
}

// Drain both pipes to EOF, retaining bounded tails even for noisy builds.
fn tail(mut pipe: impl Read, mut progress: Option<Progress>) -> std::io::Result<(String, bool)> {
    const LIMIT: usize = 512 * 1024;
    let mut bytes = std::collections::VecDeque::with_capacity(LIMIT);
    let mut buf = [0; 16384];
    let mut truncated = false;
    loop {
        let n = pipe.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if let Some(progress) = &mut progress {
            progress.see(&buf[..n]);
        }
        if bytes.len() + n > LIMIT {
            bytes.drain(..bytes.len() + n - LIMIT);
            truncated = true;
        }
        bytes.extend(&buf[..n]);
    }
    Ok((String::from_utf8_lossy(bytes.make_contiguous()).into_owned(), truncated))
}

pub(super) fn run(
    name: &str,
    args: &Value,
    cwd: &Path,
    data: &mut Value,
    given: &crate::ident::Given,
) -> Result<String> {
    let mut av = argv(name, args)?;
    let folder = if args.get("wire").is_some() { target(&Repo::open(cwd)?, cwd, args)?.0 } else { cwd.to_owned() };
    let cli = match Cli::try_parse_from(std::iter::once("xt").chain(av.iter().map(String::as_str))) {
        Ok(cli) => cli,
        Err(e) if matches!(e.kind(), clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion) => {
            return Ok(e.to_string())
        }
        Err(e) => return Err(e.into()),
    };
    if cli.interactive {
        bail!("use the listing tools for interactive views")
    }
    let cmd = cli.cmd.as_ref().context("pass an xt subcommand")?;
    authorize(cmd, &folder)?;
    let hook = matches!(cmd, Cmd::Hook { .. });
    if hook != args.get("input").is_some_and(Value::is_object) {
        bail!("input is required for hook events only")
    }
    for (flag, v, supplied) in [
        ("--session", &given.session, &cli.session),
        ("--model", &given.model, &cli.model),
        ("--transcript", &given.transcript, &cli.transcript),
    ] {
        if let Some(v) = v.as_ref().filter(|_| supplied.is_none()) {
            av.insert(0, format!("{flag}={v}"));
        }
    }
    let mut child = crate::procs::command(std::env::current_exe()?)
        .current_dir(folder)
        .args(av)
        .stdin(if hook { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let err = std::thread::spawn(move || tail(stderr, Some(Progress::default())));
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{}", args["input"]);
    }
    let output = tail(stdout, None);
    let status = child.wait()?;
    let (out, a) = output?;
    let (err, b) = err.join().map_err(|_| anyhow::anyhow!("stderr reader failed"))??;
    let mut text = out.clone();
    if !err.is_empty() {
        text.push('\n');
        text.push_str(&err);
    }
    if a || b {
        text.insert_str(0, "[earlier output truncated]\n");
    }
    if text.trim().is_empty() {
        text = format!("xt exited with {status}");
    }
    *data = json!({"state":if status.success(){"ok"}else{"failed"},"exit_code":status.code(),"truncated":a||b,"stderr":err});
    data["output"] =
        if cli.json && !a { serde_json::from_str(&out).unwrap_or(Value::String(out)) } else { Value::String(out) };
    if !status.success() {
        bail!("{text}")
    }
    Ok(text)
}
