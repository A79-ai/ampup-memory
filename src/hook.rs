//! `memstore hook <event>`: the Claude Code plugin's hooks (`plugins/claude-code`). Each reads the hook's
//! JSON on stdin and talks to a running `memstore serve` over HTTP, as any client would:
//!
//! - `session-end` (PreCompact, SessionEnd) and `stop` (Stop, every [`EVERY`] prompts): the session so far, condensed to what was asked, what Claude
//!   said and the files it changed, with secret-looking words redacted, is remembered with `POST /remember`
//!   under the source `claude-code:<repo>:<session id>`. With goal-blind extraction on, `serve` turns it into
//!   facts; a session remembered again as it grows adds only what is new (reconcile on write).
//! - `session-start` (SessionStart): what the memory holds about the repo is added to Claude's context.
//! - `prompt` (UserPromptSubmit): on a session's first prompt, the facts that best match it are added.
//! - `status`: where the memory is and whether it answers.
//!
//! A hook never gets in the session's way: whatever fails is said on stderr and the hook exits 0 with no
//! output. `MEMSTORE_URL` (default `http://127.0.0.1:8080`) and `MEMSTORE_TOKEN` (a bearer token, for a
//! server with token auth) say where the memory is, and `MEMSTORE_SCOPE=mine` keeps sessions in the caller's own
//! memory rather than their team's; `MEMSTORE_CAPTURE=off` stops sessions being remembered.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

/// Longest session body sent: its start (the ask) and its end (where it got to).
const MAX_BODY: usize = 60_000;
const HEAD: usize = 10_000;
/// Facts added to a session's context.
const RECALL: usize = 8;
/// The Stop hook remembers the session again once it has this many new prompts.
const EVERY: usize = 5;

/// A memstore server over HTTP.
pub struct Client {
    url: String,
    token: Option<String>,
    /// `MEMSTORE_SCOPE` (`mine`: the caller's own memory), sent as `?scope=`.
    scope: Option<String>,
    http: reqwest::Client,
}

impl Client {
    pub fn from_env(timeout: Duration) -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        Client {
            url: var("MEMSTORE_URL")
                .unwrap_or_else(|| "http://127.0.0.1:8080".into())
                .trim_end_matches('/')
                .to_string(),
            token: var("MEMSTORE_TOKEN"),
            scope: var("MEMSTORE_SCOPE"),
            http: reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .expect("http client"),
        }
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        let mut req = self
            .http
            .post(match &self.scope {
                Some(sc) => format!("{}{path}?scope={sc}", self.url),
                None => format!("{}{path}", self.url),
            })
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let res = req
            .send()
            .await
            .with_context(|| format!("no memstore at {}", self.url))?;
        let status = res.status();
        let text = res.text().await?;
        if !status.is_success() {
            bail!(
                "{}{path}: {status}: {}",
                self.url,
                text.chars().take(300).collect::<String>()
            );
        }
        serde_json::from_str(&text).with_context(|| format!("{}{path} answered no JSON", self.url))
    }

    /// An MCP tool's text answer.
    async fn tool(&self, name: &str, args: Value) -> Result<String> {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        let v = self.post("/mcp", &call).await?;
        if let Some(e) = v.get("error") {
            bail!("{name}: {e}");
        }
        let text = v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if v["result"]["isError"].as_bool() == Some(true) {
            bail!("{name}: {text}");
        }
        Ok(text)
    }
}

/// How recalled context begins.
const RECALL_LEAD: &str = "From the team memory (memstore)";

/// The coding agent a hook runs in: each names its hook input's fields and takes added context its own way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harness {
    ClaudeCode,
    Codex,
    Gemini,
    Cursor,
    Copilot,
}

impl Harness {
    pub const ALL: [Harness; 5] = [
        Harness::ClaudeCode,
        Harness::Codex,
        Harness::Gemini,
        Harness::Cursor,
        Harness::Copilot,
    ];

    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "claude-code" | "claude" => Harness::ClaudeCode,
            "codex" => Harness::Codex,
            "gemini" => Harness::Gemini,
            "cursor" => Harness::Cursor,
            "copilot" => Harness::Copilot,
            other => bail!("no harness {other:?}: claude-code, codex, gemini, cursor or copilot"),
        })
    }

    /// Its name on the command line and in sources (`<name>:<repo>:<session>`).
    pub fn name(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "claude-code",
            Harness::Codex => "codex",
            Harness::Gemini => "gemini",
            Harness::Cursor => "cursor",
            Harness::Copilot => "copilot",
        }
    }

    /// How a condensed session names it.
    fn label(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "Claude Code",
            Harness::Codex => "Codex",
            Harness::Gemini => "Gemini CLI",
            Harness::Cursor => "Cursor",
            Harness::Copilot => "Copilot",
        }
    }

    /// Context added to the session, as this harness takes it from a hook's stdout.
    fn context(self, event: &str, context: &str) -> Value {
        match self {
            Harness::Cursor => json!({"additional_context": context}),
            Harness::Copilot => json!({"additionalContext": context}),
            Harness::ClaudeCode | Harness::Codex | Harness::Gemini => {
                json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": context}})
            }
        }
    }

    /// The hook event name a recall answers to.
    fn event(self, start: bool) -> &'static str {
        match (self, start) {
            (_, true) => "SessionStart",
            (Harness::Gemini, false) => "BeforeAgent",
            (_, false) => "UserPromptSubmit",
        }
    }
}

/// The first of `keys` the hook input carries as text: each harness names its fields its own way.
fn field<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| input[*k].as_str().filter(|v| !v.is_empty()))
}

fn session_of(input: &Value) -> &str {
    field(
        input,
        &[
            "session_id",
            "sessionId",
            "conversation_id",
            "trajectory_id",
        ],
    )
    .unwrap_or_default()
}

fn transcript_of(input: &Value) -> Option<&str> {
    field(input, &["transcript_path", "transcriptPath"])
}

fn cwd_of(input: &Value) -> &str {
    field(input, &["cwd"])
        .or_else(|| input["workspace_roots"][0].as_str())
        .unwrap_or(".")
}

fn prompt_of(input: &Value) -> &str {
    field(input, &["prompt", "user_prompt", "message"]).unwrap_or_default()
}

/// Run one hook. Failures are the caller's to report; `main` reports them and exits 0.
pub async fn run(event: &str) -> Result<()> {
    run_in(event, Harness::ClaudeCode).await
}

/// Run one hook for `harness`.
pub async fn run_in(event: &str, harness: Harness) -> Result<()> {
    if event == "status" {
        return status(&Client::from_env(Duration::from_secs(5))).await;
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let input: Value = serde_json::from_str(&input).context("hook input is not JSON")?;
    // Claude Code gives all SessionEnd hooks 1.5 s together and Codex 1 to 3 s, then cancels them.
    let ending = ["SessionEnd", "sessionEnd"]
        .iter()
        .any(|e| field(&input, &["hook_event_name", "hookEventName"]) == Some(*e));
    let timeout = match ending {
        true => Duration::from_millis(900),
        false => Duration::from_secs(10),
    };
    let client = Client::from_env(timeout);
    match event {
        "session-end" => remember_session(&client, &input, 0, harness).await,
        "stop" => remember_session(&client, &input, EVERY, harness).await,
        "session-start" => {
            let repo = repo_name(&input);
            recall(&client, harness, true, &repo, &format!("about {repo}")).await
        }
        "prompt" => {
            let prompt = prompt_of(&input);
            let session = session_of(&input);
            // The first prompt of a session by default; every prompt with MEMSTORE_RECALL=every.
            let every = std::env::var("MEMSTORE_RECALL").is_ok_and(|v| v == "every");
            if prompt.trim().is_empty() || !(every || first_prompt(session)) {
                return Ok(());
            }
            recall(&client, harness, false, prompt, "that may bear on this").await
        }
        other => bail!("no hook {other:?}: session-start, prompt, stop, session-end or status"),
    }
}

async fn status(client: &Client) -> Result<()> {
    let v = client
        .post(
            "/mcp",
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await?;
    let tools: Vec<&str> = v["result"]["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["name"].as_str())
        .collect();
    println!("memstore at {}: up", client.url);
    println!("tools: {}", tools.join(", "));
    let capture = std::env::var("MEMSTORE_CAPTURE").unwrap_or_default() != "off";
    println!(
        "sessions are {}",
        match (capture, tools.contains(&"remember_memory")) {
            (false, _) => "not remembered (MEMSTORE_CAPTURE=off)",
            (true, true) => "remembered when they end or compact",
            (true, false) => "not remembered: this server takes no writes from you",
        }
    );
    Ok(())
}

/// The repo the session runs in: the git top level's name, else the working directory's.
fn repo_name(input: &Value) -> String {
    let cwd = cwd_of(input);
    let top = std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let dir = top.unwrap_or_else(|| cwd.to_string());
    Path::new(&dir)
        .file_name()
        .map_or_else(|| "repo".into(), |n| n.to_string_lossy().into_owned())
}

/// The hooks' per-session markers, in a directory of the user's own under the temp directory: owner-only, so on
/// a shared `/tmp` nobody else can plant a marker (or a link) in it. None when it isn't safe to use.
fn marker(kind: &str, session: &str) -> Option<std::path::PathBuf> {
    if session.is_empty() || session.contains(['/', '\\']) || session.starts_with('.') {
        return None;
    }
    let dir = std::env::temp_dir().join("memstore-hooks");
    let mut b = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    let _ = b.create(&dir);
    let m = std::fs::symlink_metadata(&dir).ok()?;
    // Ours alone: owned by the user (as their home is) and closed to everyone else.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let me = std::fs::metadata(std::env::var_os("HOME")?).ok()?.uid();
        if m.uid() != me || m.permissions().mode() & 0o077 != 0 {
            return None;
        }
    }
    m.is_dir().then(|| dir.join(format!("{kind}-{session}")))
}

/// Whether this is the session's first prompt: a marker file per session.
fn first_prompt(session: &str) -> bool {
    let Some(marker) = marker("recalled", session) else {
        return false;
    };
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
        .is_ok()
}

/// Add the facts best matching `query` to the session's context, as the harness takes a hook's output.
async fn recall(
    client: &Client,
    harness: Harness,
    start: bool,
    query: &str,
    what: &str,
) -> Result<()> {
    let text = client
        .tool("search_memory", json!({"query": query, "k": RECALL}))
        .await?;
    let facts: Vec<Value> = serde_json::from_str(&text).unwrap_or_default();
    if facts.is_empty() {
        return Ok(());
    }
    let mut context = format!(
        "{RECALL_LEAD}, facts {what}. Each cites its source episodes; \
         read one with the memstore get_episode tool, search more with search_memory.\n"
    );
    for f in facts {
        let s = |k: &str| f[k].as_str().unwrap_or_default().to_string();
        context.push_str(&format!(
            "- {} · {}: {}\n",
            s("entity"),
            s("predicate"),
            s("value")
        ));
    }
    println!("{}", harness.context(harness.event(start), &context));
    Ok(())
}

/// Remember the session, when it has at least `new` prompts it hadn't when it was last remembered.
async fn remember_session(
    client: &Client,
    input: &Value,
    new: usize,
    harness: Harness,
) -> Result<()> {
    if std::env::var("MEMSTORE_CAPTURE").unwrap_or_default() == "off" {
        return Ok(());
    }
    let session = session_of(input);
    let path = transcript_of(input).context("no transcript path in the hook input")?;
    let transcript = std::fs::read_to_string(path).with_context(|| format!("read {path}"))?;
    let repo = repo_name(input);
    let Some((body, prompts)) = condense_in(&transcript, &repo, session, harness) else {
        return Ok(()); // nothing was asked
    };
    let marker = marker("remembered", session);
    let before: usize = marker
        .as_ref()
        .and_then(|m| std::fs::read_to_string(m).ok())
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0);
    if prompts < before + new.max(1) {
        return Ok(()); // nothing new enough since the last time
    }
    client
        .post(
            "/remember",
            &json!({"source": format!("{}:{repo}:{session}", harness.name()), "body": body}),
        )
        .await?;
    if let Some(m) = marker {
        let _ = std::fs::write(m, prompts.to_string());
    }
    Ok(())
}

/// A session's transcript as a note: what was asked, what Claude said, the files it changed. Tool calls,
/// their results and thinking are left out; secret-looking words are redacted. With the number of prompts;
/// None when nothing was asked.
///
/// The transcript's format is Claude Code's own and may change between releases: lines that don't parse
/// as expected are skipped, so a change loses detail rather than failing the hook.
pub fn condense(transcript: &str, repo: &str, session: &str) -> Option<(String, usize)> {
    condense_in(transcript, repo, session, Harness::ClaudeCode)
}

/// A message's role and text from one transcript line of any harness: the line itself, or its `message`,
/// `payload` or `item`, holding `role` and `content` (text, or blocks of `text` / `input_text` /
/// `output_text`). Tool calls, their results and reasoning carry no such text and are skipped.
fn message_of(v: &Value) -> Option<(&str, String)> {
    for m in [v, &v["message"], &v["payload"], &v["item"]] {
        let Some(role) = m["role"].as_str() else {
            continue;
        };
        // Cursor keeps the role on the line and the content under `message`.
        let content = match &m["content"] {
            Value::Null => &m["message"]["content"],
            c => c,
        };
        let text = match content {
            Value::String(s) => s.clone(),
            Value::Array(blocks) => blocks
                .iter()
                .filter(|b| {
                    matches!(
                        b["type"].as_str(),
                        Some("text" | "input_text" | "output_text") | None
                    )
                })
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            _ => continue,
        };
        return Some((role, text));
    }
    None
}

/// Text in a user turn the person didn't write: command echoes, reminders, an agent's injected instructions or
/// environment, and what these hooks recalled (kept out, so a recall never comes back as something said).
fn injected(text: &str) -> bool {
    text.is_empty()
        || text.starts_with('<')
        || text.starts_with("# AGENTS.md")
        || text.starts_with(">>> ")
        || text.starts_with("The following is the Codex agent history")
        || text.starts_with(RECALL_LEAD)
}

/// Another harness's line in the shape [`message_of`] reads: Copilot's `{type: "user.message", data: {content}}`,
/// Gemini CLI's `{type: "user" | "gemini", content}`, and the person's own words unwrapped from Cursor's
/// `<user_query>` and Codex's IDE context.
fn normalized(mut v: Value) -> Value {
    let role = match v["type"].as_str() {
        Some("user.message") => Some("user"),
        Some("assistant.message") => Some("assistant"),
        Some("user") if v.get("message").is_none() => Some("user"),
        Some("gemini" | "model") if v.get("message").is_none() => Some("model"),
        _ => None,
    };
    if let Some(role) = role {
        let content = match v["data"]["content"].clone() {
            Value::Null => v["content"].clone(),
            c => c,
        };
        v = json!({"role": role, "content": content});
    }
    if let Some((role, text)) = message_of(&v)
        && role == "user"
        && let Some(t) = typed_in(&text)
    {
        return json!({"role": "user", "content": t});
    }
    v
}

/// What the person typed, out of what the agent wrapped around it, only where the agent puts the wrapper: Cursor's
/// `<user_query>` as the whole turn, or right after a leading `<attached_files>` block; Codex's `## My request:` as
/// a heading under the IDE context it starts a turn with. A wrapper's words anywhere else (in recalled memory, a
/// transcript delta) are never unwrapped, so they stay injected text and are never remembered as typed.
fn typed_in(text: &str) -> Option<&str> {
    let t = text.trim();
    let after_files = match t.strip_prefix("<attached_files>") {
        Some(r) => r
            .split_once("</attached_files>")
            .map(|(_, r)| r.trim_start())?,
        None => t,
    };
    if let Some(q) = after_files
        .strip_prefix("<user_query>")
        .and_then(|r| r.strip_suffix("</user_query>"))
    {
        return Some(q.trim());
    }
    const IDE: [&str; 6] = [
        "<in-app-browser-context",
        "# Files mentioned by the user",
        "# Files pasted by the user",
        "# Diff comments",
        "# Browser comments",
        "# In app browser",
    ];
    if !IDE.iter().any(|h| t.starts_with(h)) {
        return None;
    }
    // `## My request:` (or `## My request for Codex:`) as a heading of its own line; the words after its colon.
    let (_, rest) = t.split_once("\n## My request")?;
    let heading = rest.split('\n').next().unwrap_or_default();
    if !heading.contains(':') {
        return None;
    }
    rest.split_once(':').map(|(_, typed)| typed.trim())
}

/// [`condense`] for a transcript written by `harness`.
pub fn condense_in(
    transcript: &str,
    repo: &str,
    session: &str,
    harness: Harness,
) -> Option<(String, usize)> {
    let (mut turns, mut files) = (vec![], Vec::<String>::new());
    let mut asked = 0;
    // A transcript is JSON lines, or (Gemini CLI's saved chats) one JSON document holding its messages.
    let whole = (harness != Harness::ClaudeCode)
        .then(|| serde_json::from_str::<Value>(transcript).ok())
        .flatten()
        .and_then(|d| d["messages"].as_array().cloned());
    let lines: Vec<Value> = match whole {
        Some(messages) => messages,
        None => transcript
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect(),
    };
    for v in lines {
        // A Codex session another agent started (its approval reviewer, a spawned thread): nobody typed it.
        if v["type"] == "session_meta" && v["payload"]["source"].get("subagent").is_some() {
            return None;
        }
        let v = match harness {
            Harness::ClaudeCode => v,
            _ => normalized(v),
        };
        if v["isMeta"].as_bool() == Some(true) || v["isSidechain"].as_bool() == Some(true) {
            continue;
        }
        // Another harness's line: its user and assistant text, wherever its format keeps them.
        if v["type"].as_str() != Some("user") && v["type"].as_str() != Some("assistant") {
            if let Some((role, text)) = message_of(&v) {
                let text = text.trim();
                match role {
                    "user" if !injected(text) => {
                        asked += 1;
                        turns.push(format!("User: {text}"));
                    }
                    "assistant" | "model" if !text.is_empty() => {
                        turns.push(format!("{}: {text}", harness.label()));
                    }
                    _ => {}
                }
            }
            continue;
        }
        let content = &v["message"]["content"];
        match v["type"].as_str() {
            Some("user") => {
                let text = match content {
                    Value::String(s) => s.clone(),
                    Value::Array(blocks) => blocks
                        .iter()
                        .filter(|b| b["type"] == "text")
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                let text = text.trim();
                // Command echoes, reminders and other injected text, not the person.
                if injected(text) {
                    continue;
                }
                asked += 1;
                turns.push(format!("User: {text}"));
            }
            Some("assistant") => {
                for b in content.as_array().into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("text") => {
                            let t = b["text"].as_str().unwrap_or_default().trim();
                            if !t.is_empty() {
                                turns.push(format!(
                                    "{}: {t}",
                                    match harness {
                                        Harness::ClaudeCode => "Claude",
                                        h => h.label(),
                                    }
                                ));
                            }
                        }
                        Some("tool_use") => {
                            let edits = ["Edit", "Write", "MultiEdit", "NotebookEdit"];
                            if edits.contains(&b["name"].as_str().unwrap_or_default())
                                && let Some(p) = b["input"]["file_path"]
                                    .as_str()
                                    .or(b["input"]["notebook_path"].as_str())
                            {
                                let p = p.to_string();
                                if !files.contains(&p) {
                                    files.push(p);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if asked == 0 {
        return None;
    }
    let mut body = format!("{} session {session} in {repo}.\n", harness.label());
    if !files.is_empty() {
        body.push_str(&format!("Files changed: {}\n", files.join(", ")));
    }
    body.push('\n');
    body.push_str(&turns.join("\n\n"));
    Some((shorten(&redact(&body)), asked))
}

/// The start and the end of a long body.
fn shorten(body: &str) -> String {
    let n = body.chars().count();
    if n <= MAX_BODY {
        return body.to_string();
    }
    let head: String = body.chars().take(HEAD).collect();
    let tail: String = body.chars().skip(n - (MAX_BODY - HEAD)).collect();
    format!("{head}\n\n[…]\n\n{tail}")
}

/// Words that look like credentials, replaced by `[redacted]`: known key prefixes, JWTs, long random-looking
/// strings (hex digests such as commit ids stay), and the value of `password=`, `token:` and the like.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    for c in text.chars().chain(std::iter::once(' ')) {
        if c.is_whitespace() {
            if !word.is_empty() {
                out.push_str(&redact_word(&word));
                word.clear();
            }
            out.push(c);
        } else {
            word.push(c);
        }
    }
    out.pop();
    out
}

fn redact_word(w: &str) -> String {
    const SECRET_KEYS: [&str; 6] = ["password", "passwd", "secret", "token", "apikey", "api_key"];
    if let Some(i) = w.find(['=', ':']) {
        let key = w[..i].to_ascii_lowercase();
        let value = &w[i + 1..];
        if value.len() >= 4 && SECRET_KEYS.iter().any(|k| key.contains(k)) {
            return format!("{}[redacted]", &w[..=i]);
        }
    }
    let core = w.trim_matches(|c: char| !c.is_ascii_alphanumeric() && !"-_+/=.".contains(c));
    let prefixes = [
        "sk-",
        "sk_",
        "pk_live_",
        "rk_live_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "AKIA",
        "ASIA",
        "AIza",
        "glpat-",
        "eyJ",
    ];
    let keyish = core.len() >= 20 && prefixes.iter().any(|p| core.starts_with(p));
    let random = core.len() >= 32
        && core
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_+/=".contains(c))
        && !core.chars().all(|c| c.is_ascii_hexdigit())
        && core.chars().any(|c| c.is_ascii_digit())
        && core.chars().any(|c| c.is_ascii_uppercase())
        && core.chars().any(|c| c.is_ascii_lowercase());
    if keyish || random {
        w.replace(core, "[redacted]")
    } else {
        w.to_string()
    }
}
