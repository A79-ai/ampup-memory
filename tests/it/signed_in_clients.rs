//! The Claude Code plugin with nothing set but a sign-in, end to end: a real `memstore serve` signing people
//! in through a stand-in Auth0 whose ID tokens last 30 seconds, and the `memstore` binary run as the plugin
//! runs it. After `memstore join <server> --org acme`, the hooks (`memstore hook …`) and the plugin's MCP
//! server (`memstore mcp`, stdio) find the server, the org and the sign-in in the CLI's context, with no
//! `MEMSTORE_URL` or `MEMSTORE_TOKEN`, and renew the token before each call. A session opened by the hooks is
//! the person's: the MCP bridge advises in it until the SessionEnd hook ends it. Refused: a teammate's or
//! another org's sign-in advising in that session, and a client nobody signed in to. Never sent: a
//! `MEMSTORE_TOKEN` given without `MEMSTORE_URL`, nor the sign-in and org to a `MEMSTORE_URL` elsewhere. Hooks
//! starting together and a long-lived bridge renew without trading a refresh token in twice, against a
//! provider that rotates them.

use std::io::Write;
use std::process::Stdio;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use crate::auth0_cli_login::{CLI_APP, CONSOLE_APP, Person, Serve, admin, serve, start_auth0};
use crate::fake_model::fake_model;
use crate::session_lifecycle::{helped, model};

/// `cmd` as the plugin runs it: told nothing of where the memory is or who is calling.
fn plain(mut c: std::process::Command) -> std::process::Command {
    c.env_remove("MEMSTORE_URL")
        .env_remove("MEMSTORE_TOKEN")
        .env_remove("MEMSTORE_SCOPE")
        .env_remove("MEMSTORE_CONTEXT");
    c
}

/// `memstore hook <event>` for Claude Code, run as `p` with `input` on stdin: its stdout, and its stderr.
async fn hook(p: &Person, event: &str, input: Value) -> (String, String) {
    hook_with(p, &[], event, input).await
}

/// [`hook`], with `env` set.
async fn hook_with(
    p: &Person,
    env: &[(&str, &str)],
    event: &str,
    input: Value,
) -> (String, String) {
    let mut c = plain(p.cmd(&["hook", event, "--harness", "claude-code"]));
    for (k, v) in env {
        c.env(k, v);
    }
    tokio::task::spawn_blocking(move || {
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "a hook never fails the session");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    })
    .await
    .unwrap()
}

/// `memstore mcp` run as `p` (`env` added), sent `messages` one per line: each line it answered.
async fn bridge(p: &Person, env: &[(&str, &str)], messages: &[Value]) -> Vec<Value> {
    let mut c = plain(p.cmd(&["mcp"]));
    for (k, v) in env {
        c.env(k, v);
    }
    let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
    tokio::task::spawn_blocking(move || {
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "memstore mcp exited with an error");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|_| panic!("not JSON-RPC: {l}")))
            .collect()
    })
    .await
    .unwrap()
}

/// One `memstore mcp` kept running, as a client keeps the plugin's MCP server: messages sent one at a time.
struct LiveBridge {
    child: std::process::Child,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

impl LiveBridge {
    fn start(p: &Person) -> Self {
        let mut child = plain(p.cmd(&["mcp"]))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        LiveBridge { child, stdout }
    }

    /// Send a request and read its answer.
    async fn ask(&mut self, msg: Value) -> Value {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        tokio::task::block_in_place(|| std::io::BufRead::read_line(&mut self.stdout, &mut line))
            .unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON-RPC: {line}"))
    }
}

impl Drop for LiveBridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A server that answers any MCP request with an empty result and keeps the headers each request came with.
async fn listener() -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<hyper::HeaderMap>>>,
) {
    use http_body_util::Full;
    use hyper::body::Bytes;
    let l = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    let seen: std::sync::Arc<std::sync::Mutex<Vec<hyper::HeaderMap>>> = Default::default();
    let keep = seen.clone();
    tokio::spawn(async move {
        loop {
            let (conn, _) = l.accept().await.unwrap();
            let keep = keep.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req: hyper::Request<_>| {
                    keep.lock().unwrap().push(req.headers().clone());
                    async {
                        Ok::<_, hyper::Error>(hyper::Response::new(Full::new(Bytes::from(
                            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
                        ))))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    (url, seen)
}

fn call(id: u64, tool: &str, args: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": args}})
}

/// A tool call's text, and whether it is an error.
fn text(answer: &Value) -> (String, bool) {
    let r = &answer["result"];
    (
        r["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        r["isError"].as_bool() == Some(true),
    )
}

/// Ask for advice in session `id` over the bridge, as `p`.
async fn advise_in(p: &Person, id: &str) -> (String, bool) {
    let a = bridge(
        p,
        &[],
        &[call(
            1,
            "get_advice",
            json!({"session_id": id, "question": "How do I refund one charge?"}),
        )],
    )
    .await;
    text(&a[0])
}

#[tokio::test(flavor = "multi_thread")]
async fn after_join_the_plugin_needs_nothing_set_and_renews_its_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let auth0 = start_auth0().await;
    let model_port = fake_model(model(helped())).await;
    let ids = format!("{CONSOLE_APP},{CLI_APP}");
    let callback = crate::claude_code_plugin::free_port().to_string();
    let model_url = format!("http://127.0.0.1:{model_port}/v1");
    let models = std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(format!(
        "{}/.cache/memstore/models",
        std::env::var("HOME").unwrap()
    ));
    let s: &Serve = &serve(
        dir.path(),
        &[
            ("MEMSTORE_AUTH0_ISSUER", auth0.issuer.as_str()),
            ("MEMSTORE_AUTH0_CLIENT_IDS", ids.as_str()),
            ("MEMSTORE_AUTH0_CLI_CLIENT_ID", CLI_APP),
            ("MEMSTORE_AUTH0_CLI_CALLBACK_PORT", callback.as_str()),
            ("MEMSTORE_EXTRACT", "openai"),
            ("MEMSTORE_EXTRACT_URL", model_url.as_str()),
            ("MEMSTORE_EXTRACT_MODEL", "fake-model"),
            ("MEMSTORE_MODEL_DIR", models.as_str()),
        ],
    )
    .await;
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com", "auth0_org": "org_A"}),
    )
    .await;
    admin(
        s,
        json!({"op": "create_org", "org": "beta", "admin": "bob@beta.com", "auth0_org": "org_B"}),
    )
    .await;
    admin(
        s,
        json!({"op": "add_member", "org": "acme", "user": "carol@acme.com", "role": "member"}),
    )
    .await;

    // Tokens last 30 seconds from here, so every call renews first (the CLI renews within a minute of expiry).
    auth0.lifetime.store(30, Ordering::SeqCst);
    let alice = Person::new();
    alice
        .sign_in(
            &auth0,
            "alice@acme.com",
            &["join", &s.url, "--org", "acme", "--no-browser"],
        )
        .await;

    // Status says where, who and which org: all from the context.
    let (out, err) = hook(&alice, "status", json!({})).await;
    assert!(
        out.contains(&format!("memstore at {}: up", s.url)),
        "{out}{err}"
    );
    assert!(
        out.contains("calling as alice@acme.com (signed in"),
        "{out}"
    );
    assert!(out.contains("org acme"), "{out}");
    assert!(out.contains("start_session"), "{out}");

    // The SessionStart hook opens a session as alice, renewing her token first.
    let renewed = auth0.refreshes.load(Ordering::SeqCst);
    let transcript = dir.path().join("transcript.jsonl");
    std::fs::write(
        &transcript,
        [
            json!({"type": "user", "message": {"role": "user", "content": "Refund charge ch_1 for Ana"}}),
            json!({"type": "assistant", "message": {"role": "assistant",
                   "content": [{"type": "text", "text": "Refunded ch_1 once."}]}}),
        ]
        .map(|l| l.to_string())
        .join("\n"),
    )
    .unwrap();
    let input = |event: &str| {
        json!({"session_id": "cc-signed-in-1", "cwd": dir.path(), "hook_event_name": event,
               "transcript_path": transcript})
    };
    let (out, err) = hook(&alice, "session-start", input("SessionStart")).await;
    let id = out
        .split("memstore session: ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or_else(|| panic!("no session opened: {out}{err}"))
        .to_string();
    assert!(
        auth0.refreshes.load(Ordering::SeqCst) > renewed,
        "the hook renewed the 30-second token"
    );

    // The plugin's MCP server: the bridge relays every message, answers none for a notification, and is
    // signed in as alice in acme.
    let answers = bridge(
        &alice,
        &[],
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        ],
    )
    .await;
    assert_eq!(
        answers.len(),
        2,
        "the notification is answered by nothing: {answers:?}"
    );
    assert_eq!(answers[0]["id"], 1, "{answers:?}");
    assert!(
        answers[0]["result"]["serverInfo"].is_object(),
        "{answers:?}"
    );
    let tools: Vec<&str> = answers[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    // remember_memory: the token reads as alice's, who may write to acme (get_advice is listed once acme has advice).
    for t in [
        "start_session",
        "end_session",
        "search_memory",
        "remember_memory",
    ] {
        assert!(tools.contains(&t), "{t} missing from {tools:?}");
    }
    let (advice, err) = advise_in(&alice, &id).await;
    assert!(!err, "alice advises in her own session: {advice}");

    // The SessionEnd hook ends it (through a copy of itself that runs on past the hook's time); asked again,
    // the session has ended.
    let (_, err) = hook(&alice, "end", input("SessionEnd")).await;
    assert!(!err.contains("wasn't ended"), "{err}");
    let up = std::time::Instant::now();
    loop {
        let (after, err) = advise_in(&alice, &id).await;
        if err && after.contains("has ended") {
            break;
        }
        assert!(
            up.elapsed() < std::time::Duration::from_secs(30),
            "the session never ended: {after}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    // Refused: carol, alice's teammate in acme, can't advise in alice's session.
    let carol = Person::new();
    carol
        .sign_in(
            &auth0,
            "carol@acme.com",
            &["join", &s.url, "--org", "acme", "--no-browser"],
        )
        .await;
    let (hers, err) = advise_in(&carol, &id).await;
    assert!(err && hers.contains("no session"), "{hers}");

    // Refused: bob, signed in to beta, can't advise in alice's session.
    let bob = Person::new();
    bob.sign_in(
        &auth0,
        "bob@beta.com",
        &["join", &s.url, "--org", "beta", "--no-browser"],
    )
    .await;
    let (theirs, err) = advise_in(&bob, &id).await;
    assert!(err && theirs.contains("no session"), "{theirs}");

    // Refused: a client nobody signed in to gets the server's 401 back as a JSON-RPC error, not silence.
    let nobody = Person::new();
    let a = bridge(
        &nobody,
        &[("MEMSTORE_URL", s.url.as_str())],
        &[json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"})],
    )
    .await;
    assert_eq!(a[0]["id"], 7, "{a:?}");
    let msg = a[0]["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("401"), "{a:?}");

    // A MEMSTORE_TOKEN given without MEMSTORE_URL is not sent to the context's server: alice's own sign-in is.
    let (out, err) = hook_with(
        &alice,
        &[("MEMSTORE_TOKEN", "msk_meant_for_another_server")],
        "status",
        json!({}),
    )
    .await;
    assert!(out.contains("calling as alice@acme.com"), "{out}{err}");
    assert!(err.contains("MEMSTORE_TOKEN is ignored"), "{err}");

    // MEMSTORE_URL naming another server: neither alice's sign-in nor her org goes there.
    let (elsewhere, seen) = listener().await;
    bridge(
        &alice,
        &[("MEMSTORE_URL", elsewhere.as_str())],
        &[json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})],
    )
    .await;
    let headers = seen.lock().unwrap().clone();
    assert_eq!(headers.len(), 1);
    assert!(headers[0].get("authorization").is_none(), "{headers:?}");
    assert!(headers[0].get("x-memstore-org").is_none(), "{headers:?}");

    // Renewing together: hooks starting at once, and a long-lived `memstore mcp` whose copy of the sign-in
    // the hooks have since renewed, each trade in a refresh token only once (the provider rotates them).
    let reused = auth0.reuses.load(Ordering::SeqCst);
    let mut live = LiveBridge::start(&alice);
    let a = live
        .ask(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .await;
    assert!(a["result"]["tools"].is_array(), "{a}");
    let together =
        futures::future::join_all((0..6).map(|_| hook(&alice, "status", json!({})))).await;
    for (out, err) in &together {
        assert!(out.contains("calling as alice@acme.com"), "{out}{err}");
    }
    // The 30-second token the bridge holds has to be renewed again by now; its refresh token is stale.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let renewed = auth0.refreshes.load(Ordering::SeqCst);
    let a = live
        .ask(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .await;
    assert!(
        a["result"]["tools"].is_array(),
        "the bridge still signs in: {a}"
    );
    assert!(auth0.refreshes.load(Ordering::SeqCst) > renewed);
    assert_eq!(
        auth0.reuses.load(Ordering::SeqCst),
        reused,
        "no refresh token was traded in twice"
    );
}
