//! A person's preferences, kept from what they type, end to end: a real `ampup-memory serve` over HTTP on a local
//! catalog, called as memstore's hooks call it (`/mcp/hook`) and as an agent does (`/mcp`), its session sweep on a
//! one-second timer, and a stand-in for the chat models (judge, keep, extraction, sort, write) and for the decisions
//! model that grades requests.
//!
//! - Each message the person types is read for preferences once, as it reaches the server: the session's opening, a
//!   hook's question, the conversation a hook's Stop sends, the transcript at its end. The keep model sees each
//!   message with the end of the reply before it, and never an agent's own words, a recorder key's session, a hook's
//!   call with capture off, or a message it read before. What it keeps is filed under `keep:<category>:<topic>`
//!   after the person's signature, for them alone; a note they have already isn't kept again; their map and notes
//!   are what the model is shown next time. No caller writes under `keep`, and facts are never extracted from a
//!   kept note (a session's record, once it ends, is read). `/browse` files the notes and sessions for their owner only.
//! - What a session's work taught is advice's: each graded request is a run of the person's own advice
//!   (`<session>#<offset>`), and its `[preference]` items are handed at a session's start with their notes.
//! - Someone forgotten while the keep model ran gets nothing written after it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::isolation::{ADMIN_KEY, CLIENT_ID, id_token, start_idp};

/// How the keep prompt starts (`keep::find`).
const KEEP_PROMPT: &str = "Below, as JSON, are messages a user typed";

/// What the stand-in models were asked: every chat prompt, and every decisions request's state.
#[derive(Clone, Default)]
struct Seen {
    prompts: Arc<Mutex<Vec<String>>>,
    decided: Arc<Mutex<Vec<Value>>>,
    /// Keep prompts that reached the model.
    keep_asks: Arc<AtomicUsize>,
}

impl Seen {
    fn prompts(&self, start: &str) -> Vec<String> {
        self.prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.starts_with(start))
            .cloned()
            .collect()
    }
    /// Every message the keep model was shown, in order: what the user said and the reply before it.
    fn typed(&self) -> Vec<(String, String)> {
        self.prompts(KEEP_PROMPT)
            .iter()
            .flat_map(|p| {
                let said = p.rsplit("What the user said:").next().unwrap();
                let json = &said[said.find('[').unwrap()..=said.rfind(']').unwrap()];
                serde_json::from_str::<Vec<Value>>(json)
                    .unwrap_or_else(|e| panic!("the messages as JSON: {e}\n{said}"))
            })
            .map(|t| {
                (
                    t["user_said"].as_str().unwrap().to_string(),
                    t["assistant_before"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }
    /// The chat prompts that are none of the stand-in's known ones: extraction's.
    fn extraction_prompts(&self) -> Vec<String> {
        const KNOWN: [&str; 4] = [
            KEEP_PROMPT,
            "You judge how advice",
            "You keep the map",
            "You write advice",
        ];
        self.prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|p| !KNOWN.iter().any(|k| p.starts_with(k)))
            .cloned()
            .collect()
    }
    /// The requests each grading call was sent.
    fn graded(&self) -> Vec<Vec<String>> {
        self.decided
            .lock()
            .unwrap()
            .iter()
            .filter_map(|s| s["requests"].as_array())
            .map(|r| {
                r.iter()
                    .map(|r| r["request"].as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .collect()
    }
}

/// What the keep model keeps from a message whose words mention the first.
const NOTES: [(&str, &str, &str, &str); 6] = [
    (
        "tabs",
        "Indent with tabs, never spaces, in every repo.",
        "formatting",
        "indentation",
    ),
    (
        "pnpm",
        "Always use pnpm, never npm, for scripts in this repo.",
        "tooling",
        "package-manager",
    ),
    (
        "straight to main",
        "Never push straight to main: open a pull request and wait for review.",
        "version-control",
        "pushing-to-main",
    ),
    (
        "pin exact",
        "Pin exact dependency versions, never caret ranges.",
        "tooling",
        "versions",
    ),
    (
        "yarn",
        "Always use yarn for scripts in this repo.",
        "tooling",
        "package-manager",
    ),
    (
        "bun",
        "Always use bun for scripts in this repo.",
        "tooling",
        "package-manager",
    ),
];

/// The preference the writer puts in the person's own advice.
const LEARNED: &str = "Run the type check before pushing a CI change.";

/// A request's grade by the person's next message: "No…"/"Don't…" corrected it, "Thanks…"/"Great…" accepted it,
/// anything else showed nothing.
fn grade(next: &str) -> (&'static str, f64) {
    let n = next.trim_start();
    if n.starts_with("No") || n.starts_with("Don't") {
        ("corrected", 0.95)
    } else if n.starts_with("Thanks") || n.starts_with("Great") {
        ("accepted", 0.95)
    } else {
        ("neither", 0.9)
    }
}

/// The stand-in for every model the server calls: an OpenAI-compatible chat API, and the decisions API (OpenRouter's
/// shape) at `/decisions`. While `gate` is false, a keep prompt waits for it.
async fn models(seen: Seen, gate: Option<tokio::sync::watch::Receiver<bool>>) -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener.accept().await else {
                return;
            };
            let (seen, gate) = (seen.clone(), gate.clone());
            tokio::spawn(async move {
                let mut buf = vec![];
                let mut chunk = [0u8; 8192];
                let (start, len, path) = loop {
                    let n = conn.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let path = head
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_string();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse::<usize>().unwrap());
                        break (i + 4, len, path);
                    }
                };
                while buf.len() < start + len {
                    let n = conn.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let req: Value =
                    serde_json::from_slice(&buf[start..start + len]).unwrap_or_default();
                let body = match path.ends_with("/decisions") {
                    true => decide(&seen, &req),
                    false => chat(&seen, gate, &req).await,
                }
                .to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                conn.write_all(head.as_bytes()).await.ok();
                conn.write_all(body.as_bytes()).await.ok();
                conn.shutdown().await.ok();
            });
        }
    });
    url
}

/// The decisions model: grades each request by its next message ([`grade`]); answers no other question, so its
/// callers fall back as they do without one.
fn decide(seen: &Seen, req: &Value) -> Value {
    let state = &req["state"];
    seen.decided.lock().unwrap().push(state.clone());
    let mut answers = serde_json::Map::new();
    if let Some(requests) = state["requests"].as_array() {
        for name in req["questions"]
            .as_object()
            .into_iter()
            .flat_map(|q| q.keys())
        {
            let Some(n) = name.strip_prefix('r').and_then(|n| n.parse::<usize>().ok()) else {
                continue;
            };
            let (choice, confidence) =
                grade(requests[n - 1]["next message"].as_str().unwrap_or_default());
            answers.insert(
                name.clone(),
                json!({"type": "choice", "choice": choice, "confidence": confidence}),
            );
        }
    }
    json!({"answers": answers, "usage": {"cost": 0}})
}

/// The chat models: the judge says every session succeeded; the keep model keeps [`NOTES`] by what the user said;
/// the sorter files every task under one situation; the writer writes one note with a preference in it.
async fn chat(seen: &Seen, gate: Option<tokio::sync::watch::Receiver<bool>>, req: &Value) -> Value {
    let prompt: String = req["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| match &m["content"] {
            Value::Array(p) => p.iter().filter_map(|p| p["text"].as_str()).collect(),
            c => c.as_str().unwrap_or_default().to_string(),
        })
        .collect::<Vec<String>>()
        .join("\n\n");
    seen.prompts.lock().unwrap().push(prompt.clone());
    let reply = if prompt.starts_with("You judge how advice") {
        json!({"outcome": "succeeded", "reason": "the user got what they asked", "notes": {}})
            .to_string()
    } else if prompt.starts_with(KEEP_PROMPT) {
        seen.keep_asks.fetch_add(1, Ordering::SeqCst);
        if let Some(mut g) = gate {
            let _ = g.wait_for(|open| *open).await;
        }
        // Only what the user said: never the reply before it.
        let said = prompt
            .rsplit("What the user said:")
            .next()
            .unwrap_or_default();
        let json = &said[said.find('[').unwrap_or(0)..=said.rfind(']').unwrap_or(0)];
        let users: Vec<String> = serde_json::from_str::<Vec<Value>>(json)
            .unwrap_or_default()
            .iter()
            .map(|t| t["user_said"].as_str().unwrap_or_default().to_string())
            .collect();
        let keep: Vec<Value> = NOTES
            .iter()
            .filter(|(w, ..)| users.iter().any(|u| u.contains(w)))
            .map(|(_, text, category, topic)| json!({"text": text, "category": category, "topic": topic}))
            .collect();
        json!({"keep": keep}).to_string()
    } else if prompt.starts_with("You keep the map") {
        let tasks: Vec<&str> = prompt
            .lines()
            .filter_map(|l| l.split_once(": ").map(|(h, _)| h))
            .filter(|h| {
                h.len() > 1 && h.starts_with('T') && h[1..].bytes().all(|b| b.is_ascii_digit())
            })
            .collect();
        json!({"map": {"work": {"description": "d", "situations": {"ci": {"when": "change the CI workflow"}}}},
               "assign": tasks.iter().map(|t| (t.to_string(), json!(["work", "ci"]))).collect::<serde_json::Map<_, _>>()})
        .to_string()
    } else if prompt.starts_with("You write advice") {
        // Every run shown cited: each lesson rests on all of them.
        let runs = (1..=40)
            .map(|n| format!("R{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "# Advice\n\n## When\nchange the CI workflow\n\n## Steps\n1. [how-to] lint with pnpm (runs: {runs})\n\
             2. [preference] {LEARNED} (runs: {runs})\n\n## Pitfalls\npushing before the type check\n"
        )
    } else {
        "{}".to_string()
    };
    json!({"choices": [{"message": {"content": reply}, "finish_reason": "stop"}],
           "usage": {"prompt_tokens": prompt.len() / 4, "completion_tokens": reply.len() / 4}})
}

/// A server on a local catalog with org `acme` (alice its admin, carol a member, advice on, each person's own advice
/// learned after one graded session), the sweep every second, and its models the stand-in at `models`.
struct Rig {
    _dir: tempfile::TempDir,
    store: Store,
    s: String,
    issuer: String,
    recorder: String,
    writer: String,
}

/// A server on `store`'s catalog, signing people in with `issuer`: its url.
async fn serve(store: &Store, issuer: &str) -> String {
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(store.catalog()),
            index_base: Some(store.index_base().to_string()),
            token_auth: Some(auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let up = Instant::now();
    while reqwest::get(&s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    s
}

impl Rig {
    async fn start(models: &str) -> Rig {
        // SAFETY: each test here runs alone in its process (`own_process`).
        unsafe {
            for (k, v) in [
                ("AMPUP_MEMORY_MODEL_CACHE", "off"),
                // Every episode is offered to extraction, so the one it is never offered is a choice.
                ("AMPUP_MEMORY_EXTRACT_GOAL_BLIND", "1"),
                ("AMPUP_MEMORY_LLM", "openai"),
                ("AMPUP_MEMORY_LLM_URL", models),
                ("AMPUP_MEMORY_LLM_MODEL", "stand-in"),
                ("AMPUP_MEMORY_LLM_KEY", "stand-in"),
                // Requests are graded by the stand-in decisions model.
                ("AMPUP_MEMORY_GRADE", "off"),
                ("AMPUP_MEMORY_DECIDE", "openrouter"),
                ("AMPUP_MEMORY_DECIDE_URL", &format!("{models}/decisions")),
                ("AMPUP_MEMORY_DECIDE_KEY", "stand-in"),
                ("AMPUP_MEMORY_SESSION_SWEEP_SECS", "1"),
                ("AMPUP_MEMORY_SESSION_JUDGE_WAIT_SECS", "0"),
                ("AMPUP_MEMORY_SESSION_FLUSH_SECS", "1"),
                // The team's timer doesn't learn during a test.
                ("AMPUP_MEMORY_ADVICE_SECS", "3600"),
            ] {
                std::env::set_var(k, v);
            }
        }
        let issuer = start_idp().await;
        let dir = tempfile::tempdir().unwrap();
        let catalog = platform::local(&format!("file://{}", dir.path().display()))
            .await
            .unwrap();
        let store =
            Store::new(catalog).with_index_base(dir.path().join("index").display().to_string());
        let s = serve(&store, &issuer).await;
        let mut rig = Rig {
            _dir: dir,
            store,
            s,
            issuer,
            recorder: String::new(),
            writer: String::new(),
        };
        for change in [
            json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
            json!({"op": "invite", "org": "acme", "members": [{"user": "carol@acme.com"}]}),
            json!({"op": "set_settings", "org": "acme", "settings": {"advice": true,
                   "advice_evidence": 0, "advice_learn_people": 1, "advice_personal_runs": 1}}),
        ] {
            rig.admin(change).await;
        }
        for (name, role) in [("rec", "recorder"), ("bot", "writer")] {
            let key = format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
            rig.admin(
                json!({"op": "create_key", "org": "acme", "name": name, "role": role, "key": key}),
            )
            .await;
            match role {
                "recorder" => rig.recorder = key,
                _ => rig.writer = key,
            }
        }
        rig.store.ensure_scope(&acme()).await.unwrap();
        rig
    }

    async fn admin(&self, change: Value) -> Value {
        let (status, body) = post(&format!("{}/admin", self.s), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
        body
    }

    fn token(&self, user: &str) -> String {
        id_token(&self.issuer, user)
    }

    /// An MCP tool's text, and whether it is an error, called with `bearer` in org `acme` at `path` (`/mcp` as an
    /// agent calls it, `/mcp/hook` as the hooks do), as `user` when given (a recorder key's `x-memstore-as`).
    async fn tool_at(
        &self,
        path: &str,
        bearer: &str,
        user: Option<&str>,
        name: &str,
        args: Value,
    ) -> (String, bool) {
        let mut headers = vec![("x-memstore-org", "acme")];
        if let Some(u) = user {
            headers.push(("x-memstore-as", u));
        }
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        let (status, body) = post(&format!("{}{path}", self.s), bearer, &headers, &call).await;
        assert_eq!(status, 200, "{name}: {body}");
        let r = &body["result"];
        let text = match body["error"]["message"].as_str() {
            Some(e) => e.to_string(),
            None => r["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        };
        (text, r["isError"] == true || body.get("error").is_some())
    }

    async fn tool(
        &self,
        bearer: &str,
        user: Option<&str>,
        name: &str,
        args: Value,
    ) -> (String, bool) {
        self.tool_at("/mcp", bearer, user, name, args).await
    }

    async fn hook(&self, bearer: &str, name: &str, args: Value) -> (String, bool) {
        let (text, failed) = self.tool_at("/mcp/hook", bearer, None, name, args).await;
        assert!(!failed, "{name}: {text}");
        (text, failed)
    }

    /// A session as memstore's hooks run it for `bearer`: opened, its first prompt asked, the conversation sent at
    /// each of `stops` (a prefix of `transcript`'s turns), and ended with the whole of `transcript`. Its id.
    async fn hooked(&self, bearer: &str, transcript: &str, stops: &[usize]) -> String {
        let (text, _) = self
            .hook(
                bearer,
                "start_session",
                json!({"harness": "claude-code", "max_chars": 4000}),
            )
            .await;
        let id = session_id(&text);
        let turns: Vec<&str> = transcript.split_inclusive('\n').collect();
        let first = turns[0].strip_prefix("User: ").unwrap().trim();
        self.hook(
            bearer,
            "get_advice",
            json!({"session_id": id, "harness": "claude-code", "question": first,
                                               "max_chars": 4000, "remembered": true}),
        )
        .await;
        for &n in stops {
            let so_far: String = turns[..n].concat();
            self.hook(bearer, "get_advice", json!({"session_id": id, "harness": "claude-code", "question": "-",
                                                   "event": {"kind": "stop"}, "conversation_so_far": so_far}))
                .await;
        }
        self.hook(
            bearer,
            "end_session",
            json!({"session_id": id, "harness": "claude-code",
                                                "transcript": transcript, "outcome": "done"}),
        )
        .await;
        id
    }

    async fn episodes(&self) -> Vec<(String, Episode)> {
        self.store
            .current_episodes(&acme())
            .await
            .unwrap()
            .into_iter()
            .collect()
    }

    /// Carol's kept notes now, by source: each one's source, ACL and text.
    async fn kept(&self) -> Vec<(String, Vec<String>, String)> {
        let kept: Vec<(String, Episode)> = self
            .episodes()
            .await
            .into_iter()
            .filter(|(_, e)| e.source.contains(":carol@acme.com:keep"))
            .collect();
        let bodies = self
            .store
            .episode_bodies(&acme(), kept.iter().map(|(id, _)| id.clone()).collect())
            .await
            .unwrap();
        let mut out: Vec<_> = kept
            .into_iter()
            .map(|(id, e)| {
                let b = bodies
                    .get(&id)
                    .map(|b| String::from_utf8_lossy(b).into_owned());
                (e.source, e.acl, b.unwrap_or_default())
            })
            .collect();
        out.sort();
        out
    }

    async fn browse(&self, bearer: &str, path: Value) -> Value {
        let (status, body) = post(
            &format!("{}/browse", self.s),
            bearer,
            &[("x-memstore-org", "acme")],
            &json!({"op": "ls", "path": path}),
        )
        .await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    /// Opening one episode in the Explorer as `bearer`: the status and the answer.
    async fn read(&self, bearer: &str, id: &str) -> (u16, Value) {
        post(
            &format!("{}/browse", self.s),
            bearer,
            &[("x-memstore-org", "acme")],
            &json!({"op": "episode", "id": id}),
        )
        .await
    }
}

fn acme() -> Scope {
    Scope::org("acme").unwrap()
}

async fn post(url: &str, bearer: &str, headers: &[(&str, &str)], body: &Value) -> (u16, Value) {
    let mut r = reqwest::Client::new()
        .post(url)
        .bearer_auth(bearer)
        .body(body.to_string());
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let r = r.send().await.unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap_or_default();
    (
        status,
        serde_json::from_str(&text).unwrap_or(json!({"raw": text})),
    )
}

fn session_id(text: &str) -> String {
    text.split("session_id: ")
        .nth(1)
        .and_then(|t| t.split_whitespace().next())
        .map(String::from)
        .or_else(|| {
            serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| v["session_id"].as_str().map(String::from))
        })
        .unwrap_or_else(|| panic!("no session id: {text}"))
}

/// Waits up to a minute for `done`.
async fn until<T>(what: &str, mut done: impl AsyncFnMut() -> Option<T>) -> T {
    let t = Instant::now();
    loop {
        if let Some(v) = done().await {
            return v;
        }
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "{what}: not within a minute"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Carol's first session: five requests. Her first message holds a preference with the task; she corrects the
/// first request, interrupts the second, accepts the third, and the fourth's next message shows nothing.
const TRANSCRIPT: &str = "User: Add a lint step to CI for the web app. I always want tabs, never spaces, in every repo.\n\
Claude: I added `npm run lint` to the CI workflow.\n\
User: No, this repo uses pnpm, never npm. Always use pnpm for every script here. Now also run the type check.\n\
Claude: Switched the lint step to `pnpm lint` and added `pnpm typecheck`. Pushing to main now.\n\
User: [Request interrupted by user] Don't push to main. We never push straight to main here: always open a pull request and wait for review.\n\
Claude: Understood. I opened a pull request with both steps instead.\n\
User: Thanks, that looks right. Separately, what time is the standup tomorrow?\n\
Claude: The standup is at 10am.\n\
User: Also add a changelog entry for the lint step, under Unreleased.\n\
Claude: Added the changelog entry.\n";

#[tokio::test(flavor = "multi_thread")]
async fn preferences_are_kept_from_what_people_type() {
    if !crate::own_process("kept_notes::preferences_are_kept_from_what_people_type") {
        return;
    }
    let seen = Seen::default();
    let rig = Rig::start(&models(seen.clone(), None).await).await;
    let carol = rig.token("carol@acme.com");
    let as_carol = Some("carol@acme.com");

    // A recorder key may not write to a session carol opened herself; its own session for her, where "she" says to
    // use yarn, keeps nothing as hers.
    let (text, _) = rig
        .tool(
            &carol,
            None,
            "start_session",
            json!({"context": "Tidy the changelog.", "harness": "claude-code"}),
        )
        .await;
    let hers = session_id(&text);
    for (name, args) in [
        (
            "end_session",
            json!({"session_id": hers, "outcome": "done",
            "transcript": "User: Tidy the changelog.\nClaude: Done.\nUser: No, always use bun here.\n"}),
        ),
        (
            "get_advice",
            json!({"session_id": hers, "moment": "next", "question": "next step",
            "conversation_so_far": "User: always use bun"}),
        ),
    ] {
        let (text, failed) = rig.tool(&rig.recorder, as_carol, name, args).await;
        assert!(
            failed && text.contains("writes only to the sessions it opened"),
            "{name}: {text}"
        );
    }
    let (text, failed) = rig
        .tool(&rig.recorder, as_carol, "start_session",
              json!({"context": "Set up the docs build. Always use yarn here.", "harness": "claude-code"}))
        .await;
    assert!(!failed, "{text}");
    let recorded = session_id(&text);
    rig.tool(
        &rig.recorder,
        as_carol,
        "end_session",
        json!({"session_id": recorded, "outcome": "done",
        "transcript": "User: Set up the docs build.\nClaude: I added an npm script.\n\
                       User: No, always use yarn here, never npm.\nClaude: Switched to yarn.\n"}),
    )
    .await;

    // An agent's own question and account of a session are its words, not hers.
    let (text, _) = rig
        .tool(
            &carol,
            None,
            "get_advice",
            json!({"session_id": hers, "moment": "next",
              "question": "The user wants bun for scripts; how do I set that up?"}),
        )
        .await;
    assert!(!text.is_empty());
    rig.tool(&carol, None, "end_session", json!({"session_id": hers, "outcome": "done",
        "transcript": "The user asked to tidy the changelog and said to use bun for scripts. I tidied it."}))
        .await;

    // With capture off, a hook's call keeps nothing.
    let (text, _) = rig
        .hook(
            &carol,
            "start_session",
            json!({"harness": "claude-code", "max_chars": 4000}),
        )
        .await;
    let off = session_id(&text);
    rig.hook(
        &carol,
        "get_advice",
        json!({"session_id": off, "harness": "claude-code", "max_chars": 4000,
        "question": "Always use bun for scripts in this repo.", "keep": false}),
    )
    .await;

    // Carol's own session, as the hooks run it: her first prompt, two Stops, then its end.
    let first = rig.hooked(&carol, TRANSCRIPT, &[4, 6]).await;
    let kept = until("carol's notes kept", async || {
        let k = rig.kept().await;
        (k.len() >= 3).then_some(k)
    })
    .await;

    // Every message she typed in it was read once, with the reply before it; nothing else was. Read in the
    // background, the end's messages may still be with the model when the Stops' notes land: waited for, then a
    // moment more, so a message read twice would show.
    let hers = || {
        let mut typed = seen.typed();
        typed.retain(|(said, _)| !said.starts_with("Tidy the changelog"));
        typed
    };
    until("all five of her messages read", async || {
        (hers().len() >= 5).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let typed = hers();
    let users: Vec<&str> = typed.iter().map(|(u, _)| u.as_str()).collect();
    assert_eq!(users.len(), 5, "each of her five messages once: {users:#?}");
    for (i, start) in [
        "Add a lint step",
        "No, this repo uses pnpm",
        "Don't push to main",
        "Thanks, that looks right",
        "Also add a changelog entry",
    ]
    .iter()
    .enumerate()
    {
        assert!(users[i].starts_with(start), "message {i}: {users:#?}");
    }
    assert_eq!(typed[0].1, "", "her first message has no reply before it");
    assert!(
        typed[1].1.starts_with("I added `npm run lint`"),
        "{:?}",
        typed[1]
    );
    assert!(typed[2].1.contains("Pushing to main now"), "{:?}", typed[2]);
    for (u, _) in &typed {
        assert!(
            !u.contains("yarn") && !u.contains("bun"),
            "the keep model read {u:?}"
        );
    }

    // Filed in her map, for her alone, in the model's words.
    let signed = "mcp:remember_memory:carol@acme.com:";
    let sources: Vec<&str> = kept.iter().map(|(s, ..)| s.as_str()).collect();
    assert_eq!(
        sources,
        [
            format!("{signed}keep:formatting:indentation"),
            format!("{signed}keep:tooling:package-manager"),
            format!("{signed}keep:version-control:pushing-to-main"),
        ],
        "{kept:#?}"
    );
    for (_, acl, text) in &kept {
        assert_eq!(acl, &["user:carol@acme.com".to_string()]);
        assert!(!text.contains("yarn") && !text.contains("bun"), "{text}");
    }
    // Her session's record is a session record.
    assert!(
        rig.episodes()
            .await
            .iter()
            .any(|(_, e)| e.source == format!("{signed}memstore:session:{first}")),
        "no session record for {first}"
    );

    // No caller writes under `keep`.
    let (text, failed) = rig
        .tool(
            &rig.writer,
            None,
            "remember_memory",
            json!({"source": "keep:deploys:main", "body": "push to main"}),
        )
        .await;
    assert!(
        failed && text.contains("AmpUp Memory files what it keeps"),
        "{text}"
    );

    // A second session: pnpm again (not kept twice) and a new preference, filed in her map.
    rig.hooked(
        &carol,
        "User: Bump the web app's dependencies.\nClaude: I ran `npm update` and committed the lockfile.\n\
         User: No, use pnpm here, not npm. Also pin exact versions from now on, never caret ranges.\n\
         Claude: Redone with `pnpm update` and exact versions pinned.\n",
        &[],
    )
    .await;
    let kept = until("the second session's note", async || {
        let k = rig.kept().await;
        (k.len() > 3).then_some(k)
    })
    .await;
    let last = seen.prompts(KEEP_PROMPT).pop().unwrap();
    assert!(
        last.contains("- tooling / package-manager"),
        "her map shown: {last}"
    );
    assert!(
        last.contains("- Always use pnpm, never npm"),
        "her notes shown: {last}"
    );
    assert_eq!(
        kept.iter()
            .filter(|(s, ..)| s.ends_with("keep:tooling:package-manager"))
            .count(),
        1,
        "the repeat was kept again: {kept:#?}"
    );
    assert!(
        kept.iter()
            .any(|(s, ..)| s.ends_with("keep:tooling:versions")),
        "{kept:#?}"
    );

    // Facts: a note she remembers is read, and her sessions' records once they end; her kept notes never are (an
    // extraction may be shown one as what memory already holds, never handed it to read).
    rig.tool(
        &carol,
        None,
        "remember_memory",
        json!({"source": "orrery", "body": "The Orrery service is owned by the Lattice team."}),
    )
    .await;
    until("her remembered note extracted", async || {
        seen.extraction_prompts()
            .iter()
            .any(|p| p.contains("Orrery service"))
            .then_some(())
    })
    .await;
    until("her second session's record extracted", async || {
        seen.extraction_prompts()
            .iter()
            .any(|p| p.contains("Bump the web app"))
            .then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    for p in seen.extraction_prompts() {
        // What memory already holds, offered so it isn't recorded again, is not what the extraction reads.
        let p = match p.split_once("Facts already recorded") {
            Some((head, rest)) => {
                format!("{head}{}", rest.split_once("\n\n").map_or("", |(_, t)| t))
            }
            None => p.clone(),
        };
        for (.., note) in &kept {
            assert!(
                !p.contains(note.as_str()),
                "a kept note was read for facts: {note}"
            );
        }
    }

    // Her Explorer lists her notes as the entities their facts are kept on (`entities/note/<key>`), titled by
    // their first line, with no folder of their own; her sessions by day.
    let names = |v: &Value| -> Vec<String> {
        v["children"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["name"].as_str().map(String::from))
            .collect()
    };
    let notes = rig.browse(&carol, json!(["entities", "note"])).await;
    let pinned = notes["children"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["title"] == "Pin exact dependency versions, never caret ranges.")
        .unwrap_or_else(|| panic!("her kept note isn't listed: {notes}"))
        .clone();
    assert_eq!(pinned["kind"], "entity", "{pinned}");
    let (status, _) = post(
        &format!("{}/browse", rig.s),
        &carol,
        &[("x-memstore-org", "acme")],
        &json!({"op": "ls", "path": ["notes"]}),
    )
    .await;
    assert_eq!(status, 404, "notes have a folder of their own again");
    let root = rig.browse(&carol, json!([])).await;
    assert!(!names(&root).contains(&"notes".to_string()), "{root}");
    // Opening the entity shows the note's one fact, citing the note.
    let held = rig.browse(&carol, pinned["path"].clone()).await;
    let fact = held["facts"]
        .as_array()
        .and_then(|f| f.iter().find(|f| f["predicate"] == "note"))
        .unwrap_or_else(|| panic!("her note's entity holds no note fact: {held}"))
        .clone();
    let note = fact["source_episodes"][0].as_str().unwrap().to_string();
    // Clicking through opens the note, filed under its entity, with its fact.
    let (status, read) = rig.read(&carol, &note).await;
    assert_eq!(status, 200, "{read}");
    assert!(
        read["body"]
            .as_str()
            .is_some_and(|b| b.contains("Pin exact")),
        "{read}"
    );
    assert_eq!(read["path"], pinned["path"], "{read}");
    assert!(
        read["facts"]
            .as_array()
            .is_some_and(|f| f.iter().any(|f| f["predicate"] == "note")),
        "{read}"
    );
    let ended = rig.browse(&carol, json!(["sessions", "ended"])).await;
    assert!(
        ended["children"].as_array().is_some_and(|d| !d.is_empty()),
        "{ended}"
    );

    // Her notes are hers alone: Alice, the org's admin, with the org showing its people's activity, finds none
    // of them, can't open one, and finds none of their facts; nor her sessions.
    let alice = rig.token("alice@acme.com");
    rig.admin(json!({"op": "set_settings", "org": "acme", "settings": {"activity": true}}))
        .await;
    // The notes `bearer` may list: none is a 404, as an entity type with nothing to read is.
    let notes_of = async |bearer: &str| -> Value {
        let (status, body) = post(
            &format!("{}/browse", rig.s),
            bearer,
            &[("x-memstore-org", "acme")],
            &json!({"op": "ls", "path": ["entities", "note"]}),
        )
        .await;
        assert!(status == 200 || status == 404, "{status}: {body}");
        body
    };
    let theirs = notes_of(&alice).await;
    assert!(
        !names(&theirs).contains(&pinned["name"].as_str().unwrap().to_string()),
        "alice lists carol's note: {theirs}"
    );
    let (status, read) = rig.read(&alice, &note).await;
    assert_eq!(status, 404, "alice opens carol's note: {read}");
    let (status, facts) = post(
        &format!("{}/browse", rig.s),
        &alice,
        &[("x-memstore-org", "acme")],
        &json!({"op": "facts", "limit": 500}),
    )
    .await;
    assert_eq!(status, 200, "{facts}");
    assert!(
        !facts.to_string().contains("Pin exact"),
        "alice reads carol's note's fact: {facts}"
    );
    let sessions = rig.browse(&alice, json!(["sessions"])).await;
    assert!(
        names(&sessions).is_empty(),
        "alice reads carol's sessions: {sessions}"
    );

    // Nor Dave, a member who isn't an admin, nor a service key.
    rig.admin(json!({"op": "invite", "org": "acme", "members": [{"user": "dave@acme.com"}]}))
        .await;
    let dave = rig.token("dave@acme.com");
    let his = notes_of(&dave).await;
    assert!(
        !names(&his).contains(&pinned["name"].as_str().unwrap().to_string()),
        "dave reads carol's notes: {his}"
    );
    let (status, read) = rig.read(&dave, &note).await;
    assert_eq!(status, 404, "dave opens carol's note: {read}");
    let (status, read) = post(
        &format!("{}/browse", rig.s),
        &rig.writer,
        &[("x-memstore-org", "acme")],
        &json!({"op": "episode", "id": note}),
    )
    .await;
    assert_ne!(status, 200, "a writer key opens carol's note: {read}");

    // Her search finds the note (a search answers with the note itself, not the fact drawn from it), and a query of
    // her facts its fact, each asked twice (the second answered from what was kept: the same ask of the same memory);
    // asked again right after she forgets the note, neither does.
    let fact_id = fact["fact_id"].as_str().unwrap().to_string();
    let ask = json!({"query": "Pin exact dependency versions", "format": "json", "k": 10});
    let facts_alone = async || -> String {
        let (status, body) = post(
            &format!("{}/query?org=acme", rig.s),
            &carol,
            &[],
            &json!({"data": [[0, {"find": "facts", "time": "now", "limit": 500}]]}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        body.to_string()
    };
    for _ in 0..2 {
        let (said, failed) = rig.tool(&carol, None, "search_memory", ask.clone()).await;
        assert!(!failed, "{said}");
        assert!(
            said.contains(&note)
                && said.contains("Pin exact dependency versions, never caret ranges."),
            "carol's search misses her note: {said}"
        );
        let facts = facts_alone().await;
        assert!(
            facts.contains(&fact_id),
            "carol's query of the facts misses her note's fact: {facts}"
        );
    }

    // A note carol forgets is gone from her notes, its fact with it.
    let (said, failed) = rig
        .tool(&carol, None, "forget_memory", json!({"episode_id": note}))
        .await;
    assert!(!failed, "{said}");
    let (said, failed) = rig.tool(&carol, None, "search_memory", ask).await;
    assert!(!failed, "{said}");
    assert!(
        !said.contains(&fact_id)
            && !said.contains("Pin exact dependency versions, never caret ranges."),
        "carol's search right after she forgot her note finds it: {said}"
    );
    let facts = facts_alone().await;
    assert!(
        !facts.contains(&fact_id)
            && !facts.contains("Pin exact dependency versions, never caret ranges."),
        "carol's query of the facts right after she forgot her note finds its fact: {facts}"
    );
    let mine = notes_of(&carol).await;
    assert!(
        !names(&mine).contains(&pinned["name"].as_str().unwrap().to_string()),
        "carol lists her forgotten note: {mine}"
    );
    let (status, read) = rig.read(&carol, &note).await;
    assert_eq!(status, 404, "carol opens her forgotten note: {read}");

    // Her sessions listed (each folder twice, the second from what was kept): a session she forgets is gone from
    // every listing she reads right after.
    async fn listed(rig: &Rig, bearer: &str) -> (Vec<Value>, Vec<String>) {
        let (mut paths, mut ids, mut at) = (vec![], vec![], vec![json!(["sessions"])]);
        while let Some(path) = at.pop() {
            for _ in 0..2 {
                let (status, body) = post(
                    &format!("{}/browse", rig.s),
                    bearer,
                    &[("x-memstore-org", "acme")],
                    &json!({"op": "ls", "path": path}),
                )
                .await;
                assert!(status == 200 || status == 404, "{path}: {body}");
                if status == 404 {
                    continue;
                }
                for c in body["children"].as_array().into_iter().flatten() {
                    if let Some(id) = c["episode_id"].as_str() {
                        ids.push(id.to_string());
                    } else if c["kind"] == "folder" && !paths.contains(&c["path"]) {
                        paths.push(c["path"].clone());
                        at.push(c["path"].clone());
                    }
                }
            }
        }
        ids.sort();
        ids.dedup();
        (paths, ids)
    }
    let (paths, sessions) = listed(&rig, &carol).await;
    // One folder per agent, with no folder under it for the repo a session ran in.
    assert!(
        paths
            .iter()
            .all(|p| p[1] == "ended" || p.as_array().is_some_and(|p| p.len() == 2)),
        "carol's sessions are filed below an agent's folder: {paths:?}"
    );
    assert!(!sessions.is_empty(), "carol lists no session");
    // What her sessions taught as they landed (Get started's `landing`), asked twice (the second from what was kept):
    // once she forgets a session's record, her next read is the one worked out afresh (asked for one fewer, which
    // was never kept), not what was kept before.
    async fn landing(rig: &Rig, bearer: &str, limit: u64) -> Value {
        let (status, mut body) = post(
            &format!("{}/browse", rig.s),
            bearer,
            &[("x-memstore-org", "acme")],
            &json!({"op": "landing", "limit": limit}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        body.as_object_mut().unwrap().remove("now");
        body
    }
    let before = landing(&rig, &carol, 200).await;
    assert_eq!(before, landing(&rig, &carol, 200).await);
    assert!(
        before["received"].as_u64().is_some_and(|n| n > 0),
        "carol's landing lists none of her sessions: {before}"
    );
    // An ended session's record: what `landing` lists a session by.
    let mut ended = vec![];
    for day in paths
        .iter()
        .filter(|p| p[1] == "ended" && p.as_array().unwrap().len() == 3)
    {
        let listed = rig.browse(&carol, day.clone()).await;
        ended.extend(
            listed["children"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["episode_id"].as_str().map(String::from)),
        );
    }
    let gone = ended
        .first()
        .unwrap_or_else(|| panic!("carol lists no ended session: {paths:?}"))
        .clone();
    let (said, failed) = rig
        .tool(&carol, None, "forget_memory", json!({"episode_id": gone}))
        .await;
    assert!(!failed, "{said}");
    let (_, after) = listed(&rig, &carol).await;
    assert!(
        !after.contains(&gone),
        "carol lists her forgotten session {gone} right after: {after:?}"
    );
    let landed = landing(&rig, &carol, 200).await;
    assert_eq!(
        landed,
        landing(&rig, &carol, 199).await,
        "carol's landing right after she forgot {gone} isn't the one worked out afresh"
    );
    assert_ne!(
        landed, before,
        "carol's landing right after she forgot {gone} is what was kept before it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn advice_learns_from_each_graded_request_and_hands_its_preferences() {
    if !crate::own_process(
        "kept_notes::advice_learns_from_each_graded_request_and_hands_its_preferences",
    ) {
        return;
    }
    let seen = Seen::default();
    let rig = Rig::start(&models(seen.clone(), None).await).await;
    let carol = rig.token("carol@acme.com");
    let id = rig.hooked(&carol, TRANSCRIPT, &[]).await;

    // Graded request by request (the last has no next message), then learned as her own advice.
    let space = memstore::advice::Space::mine("carol@acme.com");
    let map = until(
        "her own advice learned from the graded requests",
        async || {
            let pinned = rig.store.pin(&acme(), memstore::MAIN).await.unwrap();
            let map = pinned
                .engine_document(&rig.store, &space.map())
                .await
                .unwrap()?;
            let map = serde_json::from_slice::<Value>(&map).ok()?;
            map["assign"]
                .as_object()?
                .keys()
                .any(|k| k.starts_with(&format!("{id}#")))
                .then_some(map)
        },
    )
    .await;
    let graded = seen.graded();
    let hers = graded
        .iter()
        .find(|r| r[0].starts_with("Add a lint step"))
        .expect("graded");
    assert_eq!(hers.len(), 4, "{hers:?}");

    // Each graded request is a run of its own; the one whose next message showed nothing isn't, nor is the last.
    let runs = map["assign"]
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| k.starts_with(&format!("{id}#")))
        .count();
    assert_eq!(runs, 3, "{map:#}");
    let sorted = seen.prompts("You keep the map").pop().unwrap();
    let tasks: Vec<&str> = sorted.lines().filter(|l| l.starts_with('T')).collect();
    // A request that steers work is sorted with the work it steers.
    assert!(
        tasks
            .iter()
            .any(|t| t.contains("Add a lint step") && t.contains("Then: No, this repo uses pnpm")),
        "{tasks:#?}"
    );
    assert!(
        !tasks
            .iter()
            .any(|t| t.contains("Then: Also add a changelog entry")),
        "{tasks:#?}"
    );

    // Her next session's start hands the preference her own advice learned, with her notes.
    until("her own advice written", async || {
        let pinned = rig.store.pin(&acme(), memstore::MAIN).await.unwrap();
        pinned
            .engine_document(&rig.store, &space.note("work/ci"))
            .await
            .unwrap()
            .map(|_| ())
    })
    .await;
    let (text, failed) = rig
        .tool(&carol, None, "start_session",
              json!({"context": "Fix the type check in the CI change before pushing.", "harness": "claude-code"}))
        .await;
    assert!(!failed, "{text}");
    assert!(
        text.contains(LEARNED),
        "her own advice's preference not handed: {text}"
    );
    // Alice's start hands none of it.
    let (text, _) = rig
        .tool(&rig.token("alice@acme.com"), None, "start_session",
              json!({"context": "Fix the type check in the CI change before pushing.", "harness": "claude-code"}))
        .await;
    assert!(
        !text.contains(LEARNED),
        "carol's advice handed to alice: {text}"
    );

    // What it learned (`/lessons`): carol reads her own lesson with the session it came from; alice, the org's
    // admin, reads it too; dave, a member, neither finds it nor may ask for it.
    let lessons = |bearer: String, req: Value| {
        let url = format!("{}/lessons", rig.s);
        async move { post(&url, &bearer, &[("x-memstore-org", "acme")], &req).await }
    };
    let from_her_session = |v: &Value| {
        v["lessons"].as_array().into_iter().flatten().any(|l| {
            l["owner"] == "carol@acme.com"
                && l["learned_from"]["trail"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|e| e["id"] == id.as_str() && e["question"].as_str().is_some())
        })
    };
    let (status, hers) = lessons(carol.clone(), json!({})).await;
    assert_eq!(status, 200, "{hers}");
    assert!(from_her_session(&hers), "carol's own lesson: {hers}");
    let (status, admin) = lessons(rig.token("alice@acme.com"), json!({})).await;
    assert_eq!(status, 200, "{admin}");
    assert!(
        from_her_session(&admin),
        "alice reads carol's lesson: {admin}"
    );
    rig.admin(json!({"op": "invite", "org": "acme", "members": [{"user": "dave@acme.com"}]}))
        .await;
    let dave = rig.token("dave@acme.com");
    let (status, his) = lessons(dave.clone(), json!({})).await;
    assert_eq!(status, 200, "{his}");
    assert!(
        !his["lessons"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|l| l["owner"] == "carol@acme.com"),
        "dave reads carol's lesson: {his}"
    );
    let (status, his) = lessons(dave.clone(), json!({"person": "carol@acme.com"})).await;
    assert_eq!(status, 400, "dave asks for carol's lessons: {his}");
    // A page of them is answered from what was kept for each reader: dave's pages never hold what alice's did, nor
    // may he ask for a page of carol's.
    let (status, his) = lessons(dave.clone(), json!({"page": 1})).await;
    assert_eq!(status, 200, "{his}");
    assert!(
        !his.to_string().contains("carol@acme.com"),
        "a page of dave's holds carol's: {his}"
    );
    let (status, his) = lessons(dave, json!({"page": 1, "show": "carol@acme.com"})).await;
    assert_eq!(
        status, 400,
        "dave asks for a page of carol's lessons: {his}"
    );
    let (status, page) = lessons(
        rig.token("alice@acme.com"),
        json!({"page": 1, "show": "carol@acme.com"}),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    assert!(from_her_session(&page), "alice's page of carol's: {page}");

    // A team note on the advice page alice reads (twice: the second from what was kept for her), retracted: the next
    // read of the page never holds it.
    let note = crate::advice_versions::doc(
        "advice/team/ship",
        "# Advice: ship\n\n## When\nxqteamnote ship the CI change\n\n## Steps\n1. [how-to] run the type check first\n",
    );
    let note_id = note.episode_id.clone();
    let map = json!({"categories": {"team": {"description": "d", "situations": {
            "ship": {"when": "xqteamnote ship the CI change", "skills": []}}}},
        "assign": {}, "notes": {"team/ship": "h"}, "acl": ["*"], "linked": "",
        "written": {"team/ship": {"runs": 2, "wrong": 0, "context": "", "format": "kinds-4-general"}}});
    rig.store
        .commit(
            &acme(),
            "test",
            &[
                crate::advice_versions::doc("advice/map", &map.to_string()),
                note,
            ],
            &[],
        )
        .await
        .unwrap();
    let alice = rig.token("alice@acme.com");
    let usage = async || {
        let (status, page) = post(
            &format!("{}/browse", rig.s),
            &alice,
            &[("x-memstore-org", "acme")],
            &json!({"op": "advice_usage", "days": 30}),
        )
        .await;
        assert_eq!(status, 200, "{page}");
        page.to_string()
    };
    until("the team note on alice's advice page", async || {
        usage().await.contains("xqteamnote").then_some(())
    })
    .await;
    assert!(usage().await.contains("xqteamnote"), "kept for alice");
    // Retracted by alice, the org's admin.
    let (status, said) = post(
        &format!("{}/retract", rig.s),
        &alice,
        &[("x-memstore-org", "acme")],
        &json!({"episode_id": note_id}),
    )
    .await;
    assert_eq!((status, &said["retracted"]), (200, &json!(1)), "{said}");
    let page = usage().await;
    assert!(
        !page.contains("xqteamnote"),
        "alice's advice page holds the note retracted just before: {page}"
    );
    // Carol forgotten: what was kept for alice is never answered again, and her session is gone from it.
    rig.admin(json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}))
        .await;
    let (status, admin) = lessons(rig.token("alice@acme.com"), json!({})).await;
    assert_eq!(status, 200, "{admin}");
    assert!(
        !from_her_session(&admin),
        "alice reads carol's session after carol was forgotten: {admin}"
    );
}

/// What the keep model answers is kept only where its person, and all of the session it was said in, are still there.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_kept_for_someone_forgotten_while_the_model_ran() {
    if !crate::own_process("kept_notes::nothing_is_kept_for_someone_forgotten_while_the_model_ran")
    {
        return;
    }
    let seen = Seen::default();
    let (open, gate) = tokio::sync::watch::channel(false);
    let rig = Rig::start(&models(seen.clone(), Some(gate)).await).await;
    let carol = rig.token("carol@acme.com");
    // Forgotten while the model reads what she said: a session's record, all that is kept of one sent as it ended, and
    // the conversation so far of one still open, which waits its turn.
    let said = "User: Always pin exact versions\nClaude: ok\n";
    let ended = rig.hooked(&carol, said, &[]).await;
    until("the keep model asked", async || {
        (seen.keep_asks.load(Ordering::SeqCst) > 0).then_some(())
    })
    .await;
    let claude = json!({"harness": "claude-code", "max_chars": 4000});
    let going = session_id(&rig.hook(&carol, "start_session", claude).await.0);
    for more in [
        json!({"question": "Always pin exact versions"}),
        json!({"question": "-", "event": {"kind": "stop"}, "conversation_so_far": said}),
    ] {
        let mut args = json!({"session_id": going, "harness": "claude-code", "max_chars": 4000});
        let more = more.as_object().unwrap().clone();
        args.as_object_mut().unwrap().extend(more);
        rig.hook(&carol, "get_advice", args).await;
    }
    for of in [ended, format!("{going}:conversation")] {
        let id = until("it is kept", async || {
            let mut all = rig.episodes().await.into_iter();
            let kept = all.find(|(_, e)| e.source.ends_with(&of));
            kept.map(|(id, _)| id)
        })
        .await;
        let (status, said) = post(
            &format!("{}/forget", rig.s),
            &carol,
            &[("x-memstore-org", "acme")],
            &json!({"episode_id": id}),
        )
        .await;
        assert_eq!(status, 200, "{said}");
    }
    open.send(true).unwrap();
    // One said after it, read after it: a scope's sessions take turns.
    rig.hooked(&carol, "User: Always use bun\nClaude: ok\n", &[])
        .await;
    until("the next is kept", async || {
        let kept = rig.kept().await;
        kept.iter().any(|(_, _, t)| t.contains("bun")).then_some(())
    })
    .await;
    let kept = rig.kept().await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    // What was forgotten before is told from what is since by the state held: one made from a state that was asked for
    // it already says what was forgotten between the two.
    let note = "mcp:remember_memory:carol@acme.com:xforgotten";
    let note = Episode::sourced(note, b"xforgotten", &["user:carol@acme.com"]);
    let (scope, store) = (acme(), &rig.store);
    let added = store.commit(&scope, "test", std::slice::from_ref(&note), &[]);
    added.await.unwrap();
    for forgotten in [false, true] {
        if forgotten {
            let forget = store.forget(&scope, "carol@acme.com", &note.episode_id, |_: &str| true);
            forget.await.unwrap();
        }
        let vis = store.visibility(&scope, memstore::MAIN).await.unwrap();
        let hers = vis.episode_sayer(&note.episode_id).unwrap();
        let said = vis.forgotten_by(hers).any(|e| e == note.episode_id);
        assert_eq!(said, forgotten);
    }

    // Its whole conversation forgotten while the model reads a message of it, on this server or on another: nothing
    // but the message was ever sent.
    let other = serve(&rig.store, &rig.issuer).await;
    for (n, s) in [&rig.s, &other].into_iter().enumerate() {
        open.send(false).unwrap();
        let asked = seen.keep_asks.load(Ordering::SeqCst);
        let thread = format!("t-whole{n}");
        let of = json!({"harness": "claude-code", "thread": thread, "max_chars": 4000});
        let id = session_id(&rig.hook(&carol, "start_session", of).await.0);
        let said = json!({"session_id": id, "harness": "claude-code", "max_chars": 4000,
                          "question": "Always pin exact versions", "remembered": true});
        rig.hook(&carol, "get_advice", said).await;
        until("the keep model asked", async || {
            (seen.keep_asks.load(Ordering::SeqCst) > asked).then_some(())
        })
        .await;
        // A note of it forgotten by itself first: the state held says so, then says only what one built fresh does.
        let of = format!("transcripts/claude-code/{thread}");
        let note = format!("mcp:remember_memory:carol@acme.com:claude-code:shop:{thread}");
        let note = Episode::sourced(&note, b"xalone", &["user:carol@acme.com"])
            .in_conversation(Some(of.clone()));
        let added = rig
            .store
            .commit(&scope, "test", std::slice::from_ref(&note), &[]);
        added.await.unwrap();
        let forgotten = async |store: &Store| -> std::collections::BTreeSet<String> {
            let vis = store.visibility(&scope, memstore::MAIN).await.unwrap();
            let her = memstore::origin::sayer_id("mcp:remember_memory:carol@acme.com:");
            vis.forgotten_by(her).map(String::from).collect()
        };
        let fresh = || Store::new(rig.store.catalog());
        let alone = rig
            .store
            .forget(&scope, "carol@acme.com", &note.episode_id, |_: &str| true);
        alone.await.unwrap();
        let held = forgotten(&rig.store).await;
        assert!(held.contains(&note.episode_id), "{held:?}");
        assert_eq!(held, forgotten(&fresh()).await);
        let (status, said) = post(
            &format!("{s}/turns/forget"),
            &carol,
            &[("x-memstore-org", "acme")],
            &json!({"app": "claude-code", "session_id": thread}),
        )
        .await;
        assert_eq!(status, 200, "{said}");
        assert_eq!(said["forgotten"], true, "{said}");
        // The server's store took the forget: this one is made from its last state as it next reads the ledger.
        until("the forget is seen", async || {
            let vis = rig.store.visibility(&scope, memstore::MAIN).await.unwrap();
            vis.forgot_conversation(&of, "carol@acme.com").then_some(())
        })
        .await;
        let held = forgotten(&rig.store).await;
        assert!(!held.contains(&note.episode_id), "{held:?}");
        assert_eq!(held, forgotten(&fresh()).await);
        open.send(true).unwrap();
        let next = format!("User: Always use xnext{n}\nClaude: ok\n");
        rig.hooked(&carol, &next, &[]).await;
        until("the next is read", async || {
            (seen.keep_asks.load(Ordering::SeqCst) > asked + 1).then_some(())
        })
        .await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let kept = rig.kept().await;
        assert!(
            kept.iter()
                .all(|(_, _, t)| !t.contains("exact dependency versions")),
            "{kept:?}"
        );
    }

    open.send(false).unwrap();
    let asked = seen.keep_asks.load(Ordering::SeqCst);
    rig.hooked(&carol, TRANSCRIPT, &[]).await;
    until("the keep model asked", async || {
        (seen.keep_asks.load(Ordering::SeqCst) > asked).then_some(())
    })
    .await;

    // Forgotten while the model runs, then the model answers.
    rig.admin(json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}))
        .await;
    open.send(true).unwrap();
    // The model's answer is in hand at once: anything it would write is written within a sweep or two.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let left: Vec<String> = rig
        .episodes()
        .await
        .into_iter()
        .map(|(_, e)| e.source)
        .filter(|s| s.contains("carol@acme.com"))
        .collect();
    assert!(
        left.is_empty(),
        "written for carol after she was forgotten: {left:?}"
    );
}

/// Messages a stopped server left unread are read once their session has ended, from the conversation it kept: none of
/// a session some of which its person forgot, or a call of which asked that nothing they said be kept, before it is read
/// or while a model reads it.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_left_unread_is_never_read_once_forgotten() {
    if !crate::own_process("kept_notes::what_was_left_unread_is_never_read_once_forgotten") {
        return;
    }
    let hold = tempfile::tempdir().unwrap();
    let held = format!("train_log_hold={};read_again_ms=0", hold.path().display());
    // SAFETY: this test runs in a process of its own (`own_process`), before any store or server.
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", &held) };
    let at = |p: &str| hold.path().join(p);
    // Every reading ends as a server's stop ends it, and the sweep's own waits.
    std::fs::write(at("reading"), "stop").unwrap();
    std::fs::write(at("unread"), "").unwrap();
    let seen = Seen::default();
    let (answers, gate) = tokio::sync::watch::channel(true);
    let mut rig = Rig::start(&models(seen.clone(), Some(gate)).await).await;
    let carol = rig.token("carol@acme.com");
    let other = serve(&rig.store, &rig.issuer).await;
    let ended = async |rig: &Rig, said: &str| -> String {
        let t = format!("User: {said}\nClaude: done\nUser: thanks\nClaude: ok\n");
        rig.hooked(&carol, &t, &[]).await
    };
    let forget = async |rig: &Rig, id: &str| {
        let part = until("its conversation is kept", async || {
            let mut all = rig.episodes().await.into_iter();
            all.find(|(_, e)| e.source.contains(id))
                .map(|(part, _)| part)
        })
        .await;
        let (status, said) = post(
            &format!("{}/forget", rig.s),
            &carol,
            &[("x-memstore-org", "acme")],
            &json!({"episode_id": part}),
        )
        .await;
        assert_eq!(status, 200, "{said}");
    };
    let during = ended(&rig, "I always want tabs in every repo").await;
    until("it is read again", async || {
        at("unread.at").exists().then_some(())
    })
    .await;
    // It has the scope's turn: this one waits for its own.
    let before = ended(&rig, "Always use pnpm for every script").await;
    forget(&rig, &during).await;
    forget(&rig, &before).await;
    let pinned = ended(&rig, "Always pin exact versions").await;
    // Marked and its conversation kept, before its end says nothing of it is to be. The newest, so a sweep comes to
    // it before the one it keeps.
    let (text, _) = rig
        .hook(&carol, "start_session", json!({"harness": "claude-code"}))
        .await;
    let (off, said) = (session_id(&text), "Always use bun for every script");
    let talk = format!("User: {said}\nClaude: done\n");
    let asked = json!({"session_id": off, "harness": "claude-code", "question": said,
                       "max_chars": 4000, "remembered": true});
    rig.hook(&carol, "get_advice", asked).await;
    let stop = json!({"session_id": off, "harness": "claude-code", "question": "-",
                      "event": {"kind": "stop"}, "conversation_so_far": talk});
    rig.hook(&carol, "get_advice", stop).await;
    let end = json!({"session_id": off, "keep": false, "outcome": "done", "transcript": talk});
    rig.hook(&carol, "end_session", end).await;
    // Said to one server, the session's row then written by another, which read it before.
    let (text, _) = rig
        .hook(&carol, "start_session", json!({"harness": "claude-code"}))
        .await;
    let (id, said) = (session_id(&text), "Always use yarn for every script");
    let talk = format!("User: {said}\nClaude: done\n");
    let stop = |talk: &str, keep: bool| {
        json!({"session_id": id, "harness": "claude-code", "question": "-", "keep": keep,
               "event": {"kind": "stop"}, "conversation_so_far": talk})
    };
    rig.hook(&carol, "get_advice", stop(&talk, true)).await;
    // Whether session `id`'s row, as committed, says it is unread.
    let unread = async |rig: &Rig, id: &str| {
        let all = memstore::sessions::list(&rig.store, &acme()).await.unwrap();
        let row = all.into_iter().find(|l| l.answer_id == id)?;
        let verdicts = row.session.as_ref()?.verdicts.as_deref();
        Some(verdicts.is_some_and(|v| v.contains("unread")))
    };
    until("its row says it is unread", async || {
        unread(&rig, &id).await.filter(|u| *u)
    })
    .await;
    let first = std::mem::replace(&mut rig.s, other.clone());
    rig.hook(&carol, "get_advice", stop(&talk, true)).await;
    rig.s = first;
    let more = format!("{talk}User: thanks\nClaude: ok\n");
    rig.hook(&carol, "get_advice", stop(&more, false)).await;
    let first = std::mem::replace(&mut rig.s, other);
    let end = json!({"session_id": id, "outcome": "done"});
    rig.hook(&carol, "end_session", end).await;
    rig.s = first;
    assert_eq!(rig.kept().await, vec![], "none is read yet");
    std::fs::remove_file(at("unread")).unwrap();
    until("the last is kept", async || {
        let kept = rig.kept().await;
        kept.iter()
            .any(|(_, _, t)| t.contains("Pin exact"))
            .then_some(())
    })
    .await;
    for id in [&off, &id, &pinned] {
        until("a sweep came to it", async || {
            unread(&rig, id).await.filter(|u| !*u)
        })
        .await;
    }
    let kept = rig.kept().await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    let typed = seen.typed();
    let shown = |w: &str| typed.iter().any(|(said, _)| said.contains(w));
    assert!(shown("pin exact"), "{typed:?}");
    for w in ["pnpm", "bun", "yarn"] {
        assert!(!shown(w), "{w}: {typed:?}");
    }

    // One that went idle is read by the model, then resumed by a call that says nothing of it is to be kept.
    answers.send(false).unwrap();
    let (text, _) = rig
        .hook(&carol, "start_session", json!({"harness": "claude-code"}))
        .await;
    let late = session_id(&text);
    let stop = |keep: bool| {
        json!({"session_id": late, "harness": "claude-code", "question": "-", "keep": keep,
               "event": {"kind": "stop"},
               "conversation_so_far": "User: Never push straight to main\nClaude: ok\n"})
    };
    rig.hook(&carol, "get_advice", stop(true)).await;
    memstore::sessions::flush().await.unwrap();
    let signed = |a: &str| format!("mcp:remember_memory:{a}:");
    until("the model is shown it", async || {
        memstore::sessions::sweep(&rig.store, &acme(), None, true, Duration::ZERO, signed)
            .await
            .unwrap();
        memstore::sessions::flush().await.unwrap();
        let typed = seen.typed();
        let shown = |(said, _): &(String, String)| said.contains("straight to main");
        typed.iter().any(shown).then_some(())
    })
    .await;
    rig.hook(&carol, "get_advice", stop(false)).await;
    let says = format!("{late}:none-kept");
    until("that is on record", async || {
        let found = memstore::qa_log::list_ids(&rig.store, &acme(), &[&says]).await;
        (!found.unwrap().is_empty()).then_some(())
    })
    .await;
    answers.send(true).unwrap();
    // Swept until then: its server's row of it may be written over the one the first reading left.
    until("a sweep is done with it", async || {
        memstore::sessions::sweep(&rig.store, &acme(), None, true, Duration::ZERO, signed)
            .await
            .unwrap();
        memstore::sessions::flush().await.unwrap();
        unread(&rig, &late).await.filter(|u| !*u)
    })
    .await;
    let kept = rig.kept().await;
    assert_eq!(kept.len(), 1, "{kept:?}");
}
