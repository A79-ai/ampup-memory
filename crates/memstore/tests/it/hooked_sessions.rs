//! A client whose hooks open and close each session (the Claude Code and Cursor plugins) is never offered
//! start_session or end_session, nor told to call them, end to end: the plugin's own MCP entry (`.mcp.json`'s
//! command environment) running the real `ampup-memory mcp` bridge against a real `ampup-memory serve --local`.
//!
//! An agent told to close its own session spent its last turn on it, and its answer to the user was lost. A client
//! without hooks still gets both calls, and the hooks' own session calls (`/mcp/hook`) still open and close one.
//!
//! What only the hook client may say (what a session's model calls used, when it happened, its name, an event of its
//! run) is never taken from an agent's own call the bridge forwards: the bridge sent those as the hook client up to
//! v0.1.51, so an agent behind it could set its own session's cost, which the org's spend and savings figures read.

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

use crate::local_serve::{free_port, home_of, serve_local};

/// The environment a plugin's MCP entry gives its command.
fn plugin_env(file: &str) -> Vec<(String, String)> {
    let path = format!(
        "{}/../../clients/plugins/ampup-memory/{file}",
        env!("CARGO_MANIFEST_DIR")
    );
    let entry: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let entry = &entry["mcpServers"]["ampup-memory"];
    assert_eq!(
        entry["args"],
        json!(["mcp"]),
        "{path} runs the stdio bridge"
    );
    entry["env"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
        .collect()
}

/// What the bridge (`ampup-memory <args>`) answers `initialize` and then each of `msgs` with, by id.
fn bridge(
    dir: &std::path::Path,
    port: u16,
    env: &[(String, String)],
    args: &[&str],
    msgs: &[Value],
) -> Vec<Value> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ampup-memory"));
    // Only what the plugin's entry sets: none of this machine's own memory settings (its org, scope or token).
    for (k, _) in std::env::vars()
        .filter(|(k, _)| k.starts_with("AMPUP_MEMORY_") || k.starts_with("MEMSTORE_"))
    {
        cmd.env_remove(k);
    }
    let mut child = cmd
        .args(args)
        .env("HOME", home_of(dir))
        .env("AMPUP_MEMORY_URL", format!("http://127.0.0.1:{port}"))
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let opening = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18",
               "capabilities": {}, "clientInfo": {"name": "hooked_sessions", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    ];
    let mut stdin = child.stdin.take().unwrap();
    for m in opening.iter().chain(msgs) {
        writeln!(stdin, "{m}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// What the bridge answers `initialize` and `tools/list` with: the instructions and the tools' names.
fn connect(dir: &std::path::Path, port: u16, env: &[(String, String)]) -> (String, Vec<String>) {
    connect_with(dir, port, env, &["mcp"])
}

/// [`connect`], the bridge run as `ampup-memory <args>`.
fn connect_with(
    dir: &std::path::Path,
    port: u16,
    env: &[(String, String)],
    args: &[&str],
) -> (String, Vec<String>) {
    let answers = bridge(
        dir,
        port,
        env,
        args,
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    let by_id = |id: i64| {
        answers
            .iter()
            .find(|a| a["id"] == id)
            .unwrap_or_else(|| panic!("no answer {id}: {answers:?}"))
    };
    let instructions = by_id(1)["result"]["instructions"]
        .as_str()
        .unwrap_or_else(|| panic!("initialize: {}", by_id(1)))
        .to_string();
    let tools = by_id(2)["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list: {}", by_id(2)))
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    (instructions, tools)
}

/// Tool `name`'s answer to an agent's own call, through the bridge of a client without hooks (Codex, Cursor without
/// the plugin), which offers it every session tool.
fn bridged(dir: &std::path::Path, port: u16, name: &str, arguments: Value) -> Value {
    let call = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                      "params": {"name": name, "arguments": arguments}});
    bridge(dir, port, &[], &["mcp"], &[call])
        .into_iter()
        .find(|a| a["id"] == 3)
        .unwrap_or_else(|| panic!("the bridge didn't answer {name}"))
}

/// A tool call's text, and whether it is an error.
fn said(answer: &Value) -> (String, bool) {
    let r = &answer["result"];
    (
        r["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"))
            .to_string(),
        r["isError"] == json!(true),
    )
}

/// The session `id` among `harness`'s sessions, as its person's Sessions page lists it.
async fn listed(port: u16, harness: &str, id: &str) -> Value {
    listed_where(port, harness, |r| r["id"] == id).await
}

/// The first of `harness`'s sessions, as its person's Sessions page lists them, that `is` it.
async fn listed_where(port: u16, harness: &str, is: impl Fn(&Value) -> bool) -> Value {
    let v: Value = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/browse"))
        .json(&json!({"op": "agent_sessions", "harness": harness}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    v["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| is(r))
        .cloned()
        .unwrap_or_else(|| panic!("{harness}'s sessions don't list it: {v}"))
}

/// What a session's model calls used, as the hook client sends it at its end.
fn usage() -> Value {
    json!({"models": {"claude-opus-4-1": {"input": 1200, "cache_write": 0, "cache_read": 0, "output": 300,
                                          "calls": 1}},
           "tool_calls": 0, "tool_errors": 0})
}

/// Tool `name`'s answer on `/mcp`, sent as a client up to v0.1.51 sent it (`memstore-hook/0.1.0`, the `User-Agent`
/// of its hooks and its bridge alike), with `x-memstore-hooks` as a plugin's bridge sends it, or without as its
/// hooks do.
async fn old_client_call(port: u16, plugin_bridge: bool, name: &str, arguments: Value) -> Value {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": name, "arguments": arguments}});
    let mut req = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("user-agent", "memstore-hook/0.1.0");
    if plugin_bridge {
        req = req.header("x-memstore-hooks", "sessions");
    }
    req.json(&call).send().await.unwrap().json().await.unwrap()
}

async fn hook_call(port: u16, name: &str, arguments: Value) -> Value {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": name, "arguments": arguments}});
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp/hook"))
        .header("x-memstore-hooks", "sessions")
        .json(&call)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// `ampup-memory hooks install --harness <harness> [--url <server>]`, into `dir`'s home.
fn hooks_install(dir: &std::path::Path, harness: &str, url: Option<&str>) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ampup-memory"));
    for (k, _) in std::env::vars().filter(|(k, _)| {
        k.starts_with("AMPUP_MEMORY_") || k.starts_with("MEMSTORE_") || k.starts_with("CLINE_")
    }) {
        cmd.env_remove(k);
    }
    cmd.args(["hooks", "install", "--harness", harness])
        .env("HOME", home_of(dir));
    if let Some(u) = url {
        cmd.args(["--url", u]);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "hooks install: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Codex's MCP server, as `ampup-memory hooks install --harness codex [--url <server>]` wrote it.
fn codex_install(dir: &std::path::Path, url: Option<&str>) -> toml_edit::Table {
    hooks_install(dir, "codex", url);
    let home = home_of(dir);
    let config: toml_edit::DocumentMut = std::fs::read_to_string(home.join(".codex/config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    config["mcp_servers"]["ampup-memory"]
        .as_table()
        .unwrap()
        .clone()
}

/// An agent `hooks install` sets up (Codex here) has hooks that open and close its sessions, so its MCP entry tells
/// the server so, by its stdio command and by its URL alike: the agent is never offered start_session or end_session.
#[tokio::test(flavor = "multi_thread")]
async fn hooks_install_marks_the_agent_hooked() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let port = free_port();
    let _server = serve_local(&store, port, &[]).await;
    let offered = |how: &str, tools: &[String]| {
        assert!(
            tools.iter().any(|t| t == "remember_memory"),
            "{how}: {tools:?}"
        );
        for call in ["start_session", "end_session"] {
            assert!(
                !tools.iter().any(|t| t == call),
                "{how} is offered {call}: {tools:?}"
            );
        }
    };

    let entry = codex_install(&store, None);
    let args: Vec<&str> = entry["args"]
        .as_array()
        .unwrap_or_else(|| panic!("no stdio args: {entry}"))
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    let (_, tools) = connect_with(&store, port, &[], &args);
    offered("the stdio entry", &tools);

    let entry = codex_install(&store, Some(&format!("http://127.0.0.1:{port}")));
    let url = entry["url"]
        .as_str()
        .unwrap_or_else(|| panic!("no url: {entry}"));
    let list: Value = reqwest::Client::new()
        .post(url)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tools: Vec<String> = list["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list at {url}: {list}"))
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    offered(url, &tools);

    // Cline runs one file a hook: where the user's own TaskStart is kept, ours never opens its sessions, so its
    // agent is still offered start_session and end_session.
    let hooks = home_of(&store).join("Documents/Cline/Hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(hooks.join("TaskStart"), "#!/bin/sh\necho mine\n").unwrap();
    hooks_install(&store, "cline", None);
    let path = ".cline/data/settings/cline_mcp_settings.json";
    let text = std::fs::read_to_string(home_of(&store).join(path)).unwrap();
    let settings: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        settings["mcpServers"]["ampup-memory"]["args"],
        json!(["mcp"]),
        "{settings}"
    );
}

/// ChatGPT (`openai-mcp`) shows its users a "Suspicious Instruction" warning before the first call to a tool whose
/// description prescribes a procedure, so it is served the purpose-only wording; other clients keep the default.
#[tokio::test(flavor = "multi_thread")]
async fn chatgpt_is_told_what_memory_is_for_not_what_to_call_first() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let _server = serve_local(&dir.path().join("store"), port, &[]).await;
    let ask = |ua: &'static str, id: i64, method: &'static str| async move {
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": {"protocolVersion": "2025-06-18",
                         "capabilities": {}, "clientInfo": {"name": ua, "version": "0"}}});
        let answer: Value = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/mcp"))
            .header("user-agent", format!("{ua}/1.0"))
            .json(&msg)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        answer
    };
    let start_description = |tools: &Value| {
        tools["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("{tools}"))
            .iter()
            .find(|t| t["name"] == "start_session")
            .unwrap_or_else(|| panic!("no start_session: {tools}"))["description"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let init = ask("openai-mcp", 1, "initialize").await;
    let instructions = init["result"]["instructions"]
        .as_str()
        .unwrap_or_else(|| panic!("{init}"));
    assert!(
        instructions.contains("yours to judge")
            && !instructions.contains("call start_session first"),
        "ChatGPT is told what to call: {instructions}"
    );
    let start = start_description(&ask("openai-mcp", 2, "tools/list").await);
    assert!(!start.contains("Call first"), "{start}");

    let init = ask("claude-desktop", 1, "initialize").await;
    let instructions = init["result"]["instructions"]
        .as_str()
        .unwrap_or_else(|| panic!("{init}"));
    assert!(
        instructions.contains("call start_session first"),
        "another client lost the default wording: {instructions}"
    );
    let start = start_description(&ask("claude-desktop", 2, "tools/list").await);
    assert!(start.contains("Call first"), "{start}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hooked_client_is_never_asked_to_open_or_close_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let port = free_port();
    let _server = serve_local(&store, port, &[]).await;

    for file in [".mcp.json", "cursor/mcp.json"] {
        let env = plugin_env(file);
        let (instructions, tools) = connect(&store, port, &env);
        for call in ["start_session", "end_session"] {
            assert!(
                !tools.iter().any(|t| t == call),
                "{file} is offered {call}: {tools:?}"
            );
            assert!(
                !instructions.contains(call),
                "{file} is told to call {call}: {instructions}"
            );
        }
        assert!(
            tools.iter().any(|t| t == "remember_memory"),
            "{file}: {tools:?}"
        );
        assert!(
            instructions.contains("your last message is always your answer"),
            "{instructions}"
        );
        assert!(
            !instructions.contains("Before each answer"),
            "{file} is given the hookless per-turn check: {instructions}"
        );
    }

    // Without hooks (Claude Desktop, ChatGPT, an IDE without memstore's hooks), the agent runs the session itself.
    let (instructions, tools) = connect(&store, port, &[]);
    for call in ["start_session", "end_session"] {
        assert!(
            tools.iter().any(|t| t == call),
            "a hookless client isn't offered {call}: {tools:?}"
        );
        assert!(
            instructions.contains(call),
            "a hookless client isn't told to call {call}"
        );
    }
    // With no hook to fall back on, it is told to check for remember_memory before every answer.
    assert!(
        instructions.contains("Before each answer, check:")
            && instructions.contains("remember_memory first"),
        "a hookless client isn't given the per-turn check: {instructions}"
    );

    // The hooks' own calls still open and close the session, and say what it used.
    let started = hook_call(
        port,
        "start_session",
        json!({"context": "why is checkout slow?", "harness": "claude-code"}),
    )
    .await;
    let text = started["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert_ne!(started["result"]["isError"], json!(true), "{started}");
    let session = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .find(|w| uuid::Uuid::parse_str(w).is_ok())
        .unwrap_or_else(|| panic!("no session id in {text}"));
    let event = hook_call(
        port,
        "get_advice",
        json!({"session_id": session, "event": {"kind": "stop"}}),
    )
    .await;
    let (text, failed) = said(&event);
    assert!(!failed, "the hook's event was refused: {text}");
    assert!(
        text.contains("\"op\""),
        "the hook's event fired nothing: {text}"
    );
    let ended = hook_call(port, "end_session", json!({"session_id": session,
        "transcript": "User: why is checkout slow?\nAssistant: the order-db index was dropped", "outcome": "answered",
        "usage": usage()})).await;
    assert_ne!(ended["result"]["isError"], json!(true), "{ended}");
    assert!(ended.get("error").is_none(), "{ended}");
    let row = listed(port, "claude-code", session).await;
    assert_eq!(row["tokens"], 1500, "the hook's usage wasn't kept: {row}");

    // An agent's own calls through the bridge say none of it, though the bridge is the hook client's own binary.
    let (text, failed) = said(&bridged(
        &store,
        port,
        "start_session",
        json!({"context": "rename the nightly billing job", "harness": "codex"}),
    ));
    assert!(!failed, "{text}");
    let theirs: Value = serde_json::from_str(&text).unwrap();
    let theirs = theirs["session_id"].as_str().unwrap().to_string();
    // A run's event is the hook's to send: the agent's is an ask with no question.
    let (text, failed) = said(&bridged(
        &store,
        port,
        "get_advice",
        json!({"session_id": theirs, "event": {"kind": "stop"}, "max_chars": 4000}),
    ));
    assert!(
        failed && text.contains("question is required"),
        "an agent's call through the bridge sent a hook's event: {text}"
    );
    // Its end claims what it used, a name and that it ran years ago: the end lands, its claims don't.
    let (text, failed) = said(&bridged(
        &store,
        port,
        "end_session",
        json!({"session_id": theirs, "transcript": "User: rename the nightly billing job\nAssistant: renamed it",
               "outcome": "renamed", "usage": usage(), "occurred_at": "2021-01-01T00:00:00Z",
               "name": "a name the agent chose"}),
    ));
    assert!(!failed, "{text}");
    let row = listed(port, "codex", &theirs).await;
    assert!(row["ended_at"].is_i64(), "{row}");
    assert!(
        row["tokens"].is_null() && row["models"].is_null(),
        "an agent's call through the bridge said what its session used: {row}"
    );
    assert_eq!(
        row["title"], "rename the nightly billing job",
        "an agent's call through the bridge named its session: {row}"
    );
    // A session first heard of at its end, dated over an hour ago, is a past one sent late: backfilled, it would count
    // toward no day's most and stay out of the savings comparison. An agent's own end of one is today's.
    let (text, failed) = said(&bridged(
        &store,
        port,
        "end_session",
        json!({"session_id": "an-agents-past-session", "harness": "codex", "task": "a session it dated years ago",
               "transcript": "User: tidy the readme\nAssistant: tidied", "outcome": "tidied",
               "occurred_at": "2021-01-01T00:00:00Z"}),
    ));
    assert!(!failed, "{text}");
    let row = listed_where(port, "codex", |r| {
        r["title"] == "a session it dated years ago"
    })
    .await;
    assert_eq!(
        row["backfilled"], false,
        "an agent's call through the bridge dated its session in the past: {row}"
    );
    // The hook client's own (`ampup-memory-client index` sending a machine's past sessions) is, listed on the day it
    // ran, not the day it was sent.
    let ran = chrono::Utc::now() - chrono::Duration::days(3);
    let ended = hook_call(port, "end_session", json!({"session_id": "a-hooks-past-session", "harness": "codex",
        "task": "a session its hook sent late", "transcript": "User: tidy the readme\nAssistant: tidied",
        "outcome": "tidied", "occurred_at": ran.to_rfc3339()})).await;
    assert_ne!(ended["result"]["isError"], json!(true), "{ended}");
    let row = listed_where(port, "codex", |r| {
        r["title"] == "a session its hook sent late"
    })
    .await;
    assert_eq!(row["backfilled"], true, "{row}");
    assert_eq!(row["asked_at"], ran.timestamp_micros(), "{row}");

    // A client up to v0.1.51 sent its hooks' calls and its bridge's alike as `memstore-hook`, all to `/mcp`. A plugin's
    // bridge (Claude Code's, Cursor's) also sends `x-memstore-hooks`, which no hook does: its agent's get_advice and
    // end say nothing only the hook may. Its hooks' ends still say what their sessions used until they update; so,
    // until then, does an agent behind the bridge `hook install` wired into Codex and the others, which sends no
    // such header.
    for (plugin_bridge, kept) in [(true, false), (false, true)] {
        let (text, _) = said(
            &old_client_call(
                port,
                plugin_bridge,
                "start_session",
                json!({"context": "bump the api timeout", "harness": "cursor"}),
            )
            .await,
        );
        let id: Value = serde_json::from_str(&text).unwrap();
        let id = id["session_id"].as_str().unwrap().to_string();
        let (text, failed) = said(
            &old_client_call(
                port,
                plugin_bridge,
                "get_advice",
                json!({"session_id": id, "event": {"kind": "stop"}}),
            )
            .await,
        );
        assert!(
            failed && text.contains("question is required"),
            "an event on /mcp (plugin bridge: {plugin_bridge}): {text}"
        );
        let (text, failed) = said(
            &old_client_call(
                port,
                plugin_bridge,
                "end_session",
                json!({"session_id": id, "transcript": "User: bump the api timeout\nAssistant: bumped it",
                       "outcome": "bumped", "usage": usage(), "name": "Api timeout"}),
            )
            .await,
        );
        assert!(!failed, "{text}");
        let row = listed(port, "cursor", &id).await;
        assert_eq!(
            (row["tokens"].is_i64(), row["title"] == "Api timeout"),
            (kept, kept),
            "an old client's end (plugin bridge: {plugin_bridge}): {row}"
        );
    }
}
