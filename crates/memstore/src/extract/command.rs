//! The model a person already signs in to with a coding agent's CLI, asked through it: `AMPUP_MEMORY_LLM=claude`
//! (Claude Code's `claude -p`), `codex` (`codex exec`), or `command` with `AMPUP_MEMORY_LLM_COMMAND` naming one of
//! them or any command line that reads a prompt on stdin and writes the reply on stdout. No key: the CLI is run as
//! the person runs it, with its own sign-in; memory never reads or copies its credentials.
//!
//! Each call is one run of the CLI, isolated from what the person set up for their own sessions: no tools, hooks,
//! plugins, MCP servers, skills or CLAUDE.md (`claude --safe-mode`, `--tools ""`, `--strict-mcp-config`); for
//! `codex exec`, its user config and rules ignored, its tools turned off and a read-only sandbox, with any reply
//! that ran a command refused. It runs in an empty directory, keeps no session, and its environment turns AmpUp
//! Memory's own hooks off, so a call never captures or recalls into memory itself.
//!
//! A run takes seconds to start, so at most `AMPUP_MEMORY_LLM_PARALLEL` (default 2) run at once, across every
//! role; each may take `AMPUP_MEMORY_MODEL_TIMEOUT_SECS` (600), then it is stopped. The prompt and anything sent
//! with it go on stdin, never on the command line, where other users of the machine could read them.
//!
//! The reply comes back shaped as an OpenAI-compatible chat completion, so the engine reads, caches and counts it
//! as any other. Where the engine asks for JSON, the prompt says so and the caller parses it, as with every
//! backend. A CLI that can't be run, isn't signed in, fails or runs out of time is the model being down: the
//! episodes wait for it, and cost no try. A reply `codex` wrote after running a tool is refused.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::Refused;

/// The CLI a call runs.
#[derive(Clone, Debug, PartialEq)]
pub enum Cli {
    /// Claude Code, at this path.
    Claude(PathBuf),
    /// Codex, at this path.
    Codex(PathBuf),
    /// A command line, run by the shell: the prompt on its stdin, the reply on its stdout.
    Shell(String),
}

/// What the model is told on every run of `claude`, over Claude Code's own system prompt (an agent's, for
/// writing code): the task is in the prompt.
const CLAUDE_SYSTEM: &str = "You do one text task for a memory service. Answer exactly as the request asks, in \
the form it asks for (JSON only, with no code fence, where it asks for JSON), with nothing before or after it. \
You have no tools.";

/// The `codex` features that give its model tools, turned off for each run. A name a version doesn't know is
/// ignored with a warning, so the list may run ahead of or behind the installed one.
const CODEX_OFF: &[&str] = &[
    "shell_tool",
    "unified_exec",
    "code_mode_host",
    "apps",
    "plugins",
    "hooks",
    "browser_use",
    "computer_use",
    "in_app_browser",
    "multi_agent",
    "image_generation",
    "skill_search",
    "tool_suggest",
];

impl Cli {
    /// `claude`, `codex` (a name on the PATH, or a path to either) or a command line.
    pub fn parse(line: &str) -> Cli {
        let line = line.trim();
        // A path saved for a preset may hold a space (a home directory's name): it is the preset where it exists.
        if !line.contains(char::is_whitespace) || Path::new(line).is_file() {
            let name = Path::new(line)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(line);
            let path = || find(line).unwrap_or_else(|| PathBuf::from(line));
            match name {
                "claude" => return Cli::Claude(path()),
                "codex" => return Cli::Codex(path()),
                _ => {}
            }
        }
        Cli::Shell(line.to_string())
    }

    /// The name the backend is known by in logs and errors: `claude`, `codex` or `command`.
    pub fn name(&self) -> &'static str {
        match self {
            Cli::Claude(_) => "claude",
            Cli::Codex(_) => "codex",
            Cli::Shell(_) => "command",
        }
    }

    /// The model a role gets where none is named: Claude Haiku for small work, Opus where the memory learns; for
    /// `codex` and a command, whatever the CLI is set to use (`default`: no model is passed).
    pub fn default_model(&self, strong: bool) -> &'static str {
        match (self, strong) {
            (Cli::Claude(_), false) => "haiku",
            (Cli::Claude(_), true) => "opus",
            _ => "default",
        }
    }

    /// What is run, in words.
    pub fn describe(&self) -> String {
        match self {
            Cli::Claude(p) | Cli::Codex(p) => p.display().to_string(),
            Cli::Shell(l) => format!("`{l}`"),
        }
    }
}

/// `name` on the PATH, else where its installers put it (a background service's PATH is short); a path given is
/// taken as it is where it exists.
pub fn find(name: &str) -> Option<PathBuf> {
    if name.contains(std::path::MAIN_SEPARATOR) {
        let p = PathBuf::from(name);
        return p.is_file().then_some(p);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    dirs.extend(
        ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"]
            .iter()
            .map(PathBuf::from),
    );
    if let Some(h) = &home {
        dirs.extend([
            h.join(".local/bin"),
            h.join(".claude/local"),
            h.join(".npm-global/bin"),
            h.join(".bun/bin"),
        ]);
    }
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// How many runs at once, across every role (`AMPUP_MEMORY_LLM_PARALLEL`, default 2).
pub fn parallel() -> usize {
    std::env::var("AMPUP_MEMORY_LLM_PARALLEL")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(2)
}

static SLOTS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(parallel()));

/// How long one run may take.
fn timeout() -> Duration {
    Duration::from_secs(
        std::env::var("AMPUP_MEMORY_MODEL_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(600),
    )
}

/// An empty directory each run works in, so no project's files or instructions are near it.
fn workdir() -> Result<PathBuf> {
    let d = std::env::temp_dir().join(format!("ampup-memory-llm-{}", std::process::id()));
    std::fs::create_dir_all(&d).with_context(|| format!("{}", d.display()))?;
    Ok(d)
}

/// One run of `cli` with `prompt` on its stdin (`model` passed where it isn't `default`; `quick`: a short answer,
/// asked of `codex` at low reasoning effort): the reply as an OpenAI-compatible chat completion.
pub async fn ask(cli: &Cli, model: &str, prompt: &str, quick: bool) -> Result<Value> {
    let _slot = SLOTS.acquire().await.expect("never closed");
    let model = (model != "default").then_some(model);
    let mut cmd = match cli {
        Cli::Claude(path) => {
            let mut c = tokio::process::Command::new(path);
            c.args(["-p", "--safe-mode", "--output-format", "json"])
                .args([
                    "--tools",
                    "",
                    "--strict-mcp-config",
                    "--setting-sources",
                    "",
                ])
                .args(["--no-session-persistence", "--disable-slash-commands"])
                .args(["--system-prompt", CLAUDE_SYSTEM]);
            if let Some(m) = model {
                c.args(["--model", m]);
            }
            c
        }
        Cli::Codex(path) => {
            let mut c = tokio::process::Command::new(path);
            c.args([
                "exec",
                "--ephemeral",
                "--skip-git-repo-check",
                "--ignore-user-config",
            ])
            .args([
                "--ignore-rules",
                "--sandbox",
                "read-only",
                "--color",
                "never",
                "--json",
            ])
            .args(["-c", "web_search=disabled"]);
            for f in CODEX_OFF {
                c.args(["-c", &format!("features.{f}=false")]);
            }
            if quick {
                c.args(["-c", "model_reasoning_effort=low"]);
            }
            if let Some(m) = model {
                c.args(["--model", m]);
            }
            c.arg("-");
            c
        }
        Cli::Shell(line) => {
            let mut c = if cfg!(windows) {
                let mut c = tokio::process::Command::new("cmd");
                c.args(["/C", line]);
                c
            } else {
                let mut c = tokio::process::Command::new("sh");
                c.args(["-c", line]);
                c
            };
            if let Some(m) = model {
                c.env("AMPUP_MEMORY_LLM_MODEL", m);
            }
            c
        }
    };
    // A CLI installed by npm is a script for the `node` beside it, which a background service's short PATH may not
    // reach: its own directory goes first.
    if let Cli::Claude(p) | Cli::Codex(p) = cli
        && let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty())
    {
        let mut path = vec![dir.to_path_buf()];
        path.extend(
            std::env::var_os("PATH")
                .map_or_else(Vec::new, |p| std::env::split_paths(&p).collect::<Vec<_>>()),
        );
        if let Ok(p) = std::env::join_paths(path) {
            cmd.env("PATH", p);
        }
    }
    cmd.current_dir(workdir()?)
        // AmpUp Memory's own hooks, which the CLI runs even under --safe-mode where managed settings turn the plugin
        // on, do nothing (HOOKS=off; the rest for clients older than that).
        .env("AMPUP_MEMORY_CAPTURE", "off")
        .env("AMPUP_MEMORY_STARTER", "off")
        .env("AMPUP_MEMORY_HOOKS", "off")
        .env("AMPUP_MEMORY_AUTOSTART", "0")
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        // Claude Code refuses to start inside a session of its own; this server may have been started from one.
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Its own process group, so a run that times out is stopped with whatever it started (a CLI that is a
    // script for `node`, a command line's pipeline), not only the process spawned.
    #[cfg(unix)]
    cmd.process_group(0);
    let what = cli.describe();
    let mut child = cmd.spawn().map_err(|e| {
        anyhow!(
            "can't run {what} ({e}): install it and sign in, or choose another model ({})",
            super::llm::HOW
        )
    })?;
    let group = child.id();
    let mut stdin = child.stdin.take().context("stdin")?;
    let mut stdout = child.stdout.take().context("stdout")?;
    let mut stderr = child.stderr.take().context("stderr")?;
    let prompt = prompt.to_string();
    let run = async move {
        // Written while the output is read, so a full pipe stalls neither side.
        let write = async move {
            let r = stdin.write_all(prompt.as_bytes()).await;
            drop(stdin);
            r
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (w, o, e) = tokio::join!(
            write,
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err)
        );
        o?;
        e?;
        let status = child.wait().await?;
        // A CLI that exits without reading all of its prompt fails below with what it said.
        let _ = w;
        anyhow::Ok((status, out, err))
    };
    let (status, out, err) = match tokio::time::timeout(timeout(), run).await {
        Ok(r) => r?,
        // The child is dropped with the future, and killed.
        Err(_) => {
            #[cfg(unix)]
            if let Some(g) = group.and_then(|g| i32::try_from(g).ok()) {
                // SAFETY: a plain signal to the group this run's child leads; nothing is read or written.
                unsafe { libc::killpg(g, libc::SIGKILL) };
            }
            #[cfg(not(unix))]
            let _ = group;
            return Err(anyhow!(
                "{what} gave no answer within {} s (AMPUP_MEMORY_MODEL_TIMEOUT_SECS)",
                timeout().as_secs()
            ));
        }
    };
    let out = String::from_utf8_lossy(&out);
    let err = String::from_utf8_lossy(&err);
    let clip = |s: &str| s.trim().chars().take(400).collect::<String>();
    let mut list_cost: Option<f64> = None;
    let (text, read, wrote) = match cli {
        Cli::Claude(_) => {
            let v: Value = serde_json::from_str(out.trim()).map_err(|_| {
                anyhow!(
                    "{what} failed ({status}): {}{}",
                    clip(&err),
                    if err.contains("safe-mode") {
                        " (Claude Code too old for --safe-mode: update it)"
                    } else {
                        ""
                    }
                )
            })?;
            // Not signed in, out of usage, the API failing: down, and the episodes wait.
            if v["is_error"] == true || !status.success() {
                return Err(anyhow!(
                    "{what} failed: {}",
                    clip(v["result"].as_str().unwrap_or(&err))
                ));
            }
            let u = &v["usage"];
            let n = |k: &str| u[k].as_u64().unwrap_or(0);
            // What Claude Code says the run cost at list price (on a subscription, nothing is billed per call).
            list_cost = v["total_cost_usd"].as_f64();
            (
                v["result"].as_str().unwrap_or_default().to_string(),
                n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens"),
                n("output_tokens"),
            )
        }
        Cli::Codex(_) => {
            let (mut text, mut read, mut wrote, mut failed) = (None, 0, 0, None);
            for line in out.lines() {
                let Ok(e) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                match e["type"].as_str() {
                    Some("item.completed") => match e["item"]["type"].as_str() {
                        Some("agent_message") => {
                            text = e["item"]["text"].as_str().map(String::from)
                        }
                        Some(
                            t @ ("command_execution" | "file_change" | "mcp_tool_call"
                            | "web_search"),
                        ) => {
                            return Err(Refused(format!(
                                "{what} used a tool ({t}) where it was asked only for text"
                            ))
                            .into());
                        }
                        _ => {}
                    },
                    Some("turn.completed") => {
                        read = e["usage"]["input_tokens"].as_u64().unwrap_or(0);
                        wrote = e["usage"]["output_tokens"].as_u64().unwrap_or(0);
                    }
                    Some("turn.failed") => {
                        failed = e["error"]["message"].as_str().map(String::from)
                    }
                    Some("error") if failed.is_none() => {
                        failed = e["message"].as_str().map(String::from)
                    }
                    _ => {}
                }
            }
            match (text, failed) {
                (Some(t), _) if status.success() => (t, read, wrote),
                (_, Some(f)) => return Err(anyhow!("{what} failed: {}", clip(&f))),
                _ => {
                    return Err(anyhow!("{what} failed ({status}): {}", clip(&err)));
                }
            }
        }
        Cli::Shell(_) => {
            if !status.success() {
                return Err(anyhow!("{what} failed ({status}): {}", clip(&err)));
            }
            (out.trim().to_string(), 0, 0)
        }
    };
    // An empty answer is one where the prompt allows it ("or nothing"), and no answer elsewhere, as the caller reads
    // an OpenAI-compatible reply.
    Ok(json!({
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": text}}],
        "usage": {"prompt_tokens": read, "completion_tokens": wrote, "list_cost": list_cost},
    }))
}
