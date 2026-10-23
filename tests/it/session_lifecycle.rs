//! Sessions (`start_session`, `get_advice` in a session, `end_session`; `crate::sessions`) against a real
//! `memstore serve --local`, with a fake model as the advice writer, router and judge: advice learned from
//! past runs is served once in a session, the session ends (or, never ended, is ended by the server once
//! idle), and the judge's verdict on whether the advice was applied and helped becomes the note's evidence,
//! shown with it the next time it is served. In the holdout arm the advice is routed but withheld, and the
//! session's outcome is kept for comparison. Only the person who started a session advises or ends it, and a
//! reader key ends none.

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memstore::Scope;
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::qa_log::Logged;
use memstore::server::{Options, serve_with};
use serde_json::{Value, json};
use sha2::Digest;

use crate::claude_code_plugin::{Server, free_port};
use crate::fake_model::{Model, fake_model};

pub(crate) const SITUATION: &str = "refunds/refund-a-charge";
/// In a question, routes it to [`SITUATION`]; nowhere else in a prompt.
pub(crate) const ROUTED: &str = "ZREFUND";
pub(crate) const NOTE: &str = "# Advice: refund a charge\n\n## When\nA customer wants one charge refunded.\n\n## Steps\n\
1. Find the charge with get_charge.\n2. Refund it with refund_charge(charge_id, amount).\n\n## Pitfalls\n\
Refunding the whole order instead of the one charge.\n\n## Triggers\n\
- tool: refund_charge — check amount is the one charge's, not the order's total\n\
- error: no such charge — look the charge up again by its order before retrying\n\n## Withhold when\n\
- The customer wants a whole order cancelled.\n\n## Freshness\n- refund_charge still takes an amount.\n\n\
## Verification\n- The refund's amount equals the one charge's.\n\n## Evidence\nThe wrong run refunded the order.";

/// What the op router says at a `refund_charge` call.
const OP_TEXT: &str = "Check the amount is the one charge's, not the order's total.";

/// The fake model as the advice writer (sorting runs, writing the note), the router and the judge.
pub(crate) fn model(judge: Value) -> Arc<Mutex<Model>> {
    Arc::new(Mutex::new(Model {
        replies: vec![
            (
                "You keep the map of the situations",
                json!({"map": {"refunds": {"description": "Money back to customers", "situations":
                          {"refund-a-charge": {"when": "a customer wants a charge refunded"}}}},
                       "assign": {"T1": ["refunds", "refund-a-charge"], "T2": ["refunds", "refund-a-charge"]}}),
            ),
            ("You judge how advice", judge),
            (
                "An AI agent is working through a task",
                json!({"op": "inform", "text": OP_TEXT}),
            ),
        ],
        raw: vec![
            ("You write advice for an organization's agents", NOTE.into()),
            (ROUTED, format!("`{SITUATION}`")),
        ],
        ..Default::default()
    }))
}

pub(crate) fn helped() -> Value {
    json!({"outcome": "succeeded", "notes": {SITUATION: {"applied": true, "helped": true,
           "why": "It refunded the one charge."}}})
}

/// `memstore serve --local dir` on `port`, its models the fake on `model_port`, with `env` set.
pub(crate) async fn serve(
    dir: &std::path::Path,
    port: u16,
    model_port: u16,
    env: &[(&str, &str)],
) -> Server {
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
    c.args(["serve", "--local"])
        .arg(dir)
        .args(["org", &port.to_string()])
        .env("HOME", dir.with_extension("home"))
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        );
    model_env(&mut c, model_port);
    // These flows serve a note as soon as it is learned, in the advice arm: the evidence bar and the trial arm
    // are `advice_evidence`'s.
    c.env("MEMSTORE_SESSION_SWEEP_SECS", "1")
        .env("MEMSTORE_METRICS_PORT", free_port().to_string())
        .env("MEMSTORE_ADVICE_EVIDENCE", "0")
        .env("MEMSTORE_ADVICE_TRIAL", "0")
        .env_remove("MEMSTORE_ADVICE_HOLDOUT")
        .env_remove("MEMSTORE_SESSION_IDLE_SECS")
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_SERVE_BIND");
    for (k, v) in env {
        c.env(k, v);
    }
    let child = c
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let server = Server(child);
    let up = Instant::now();
    while reqwest::get(format!("http://127.0.0.1:{port}/"))
        .await
        .is_err()
    {
        assert!(
            up.elapsed() < Duration::from_secs(60),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    server
}

/// Every model (extraction, routing, advice, judging) is the fake.
pub(crate) fn model_env(c: &mut Command, model_port: u16) {
    c.env("MEMSTORE_EXTRACT", "openai")
        .env(
            "MEMSTORE_EXTRACT_URL",
            format!("http://127.0.0.1:{model_port}/v1"),
        )
        .env("MEMSTORE_EXTRACT_MODEL", "fake-model")
        .env_remove("MEMSTORE_EXTRACT_KEY")
        .env_remove("MEMSTORE_ADVICE")
        .env_remove("MEMSTORE_COMPILE")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("ANTHROPIC_API_KEY");
}

/// One MCP tool call: its text, and whether it is an error.
pub(crate) async fn call(port: u16, tool: &str, args: Value) -> (String, bool) {
    let v = rpc(
        port,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": tool, "arguments": args}}),
    )
    .await;
    let r = &v["result"];
    (
        r["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        r["isError"] == true,
    )
}

async fn rpc(port: u16, body: Value) -> Value {
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    serde_json::from_str(&res.text().await.unwrap()).unwrap()
}

/// A catalog in `dir` with advice for [`SITUATION`], learned the way an org's is: runs recorded and rewarded
/// over MCP (one went wrong), then `memstore advice`.
pub(crate) async fn advised(dir: &std::path::Path, model_port: u16) {
    let port = free_port();
    let server = serve(dir, port, model_port, &[]).await;
    for (task, reward) in [
        ("Refund charge ch_1 on order 7 for Ana", -1.0),
        ("Refund charge ch_9 on order 3 for Bo", 1.0),
    ] {
        let (text, err) = call(
            port,
            "record_run",
            json!({"task": task, "trace": "looked up the order, refunded it", "outcome": "refunded"}),
        )
        .await;
        assert!(!err, "{text}");
        let run: Value = serde_json::from_str(&text).unwrap();
        let (text, err) = call(
            port,
            "reward_run",
            json!({"run_id": run["run_id"], "reward": reward, "reason": "only the one charge"}),
        )
        .await;
        assert!(!err, "{text}");
    }
    drop(server);
    let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
    c.args(["advice", "org", "--min-wrong", "1", "--local"])
        .arg(dir)
        .env("HOME", dir.with_extension("home"));
    model_env(&mut c, model_port);
    // Off this runtime's thread: the fake model it asks runs on it.
    let out = tokio::task::spawn_blocking(move || c.output().unwrap())
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "memstore advice: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The scope's sessions as the answer log holds them, newest first.
async fn sessions(dir: &std::path::Path) -> Vec<Logged> {
    let store = crate::local_store(dir).await;
    memstore::qa_log::list(&store, &Scope::Org, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|l| l.kind.as_deref() == Some("session"))
        .collect()
}

/// Session `id` once `done` holds of it (the server sweeps every second), or fail after 30 s.
async fn session_until(dir: &std::path::Path, id: &str, done: impl Fn(&Logged) -> bool) -> Logged {
    let start = Instant::now();
    loop {
        if let Some(l) = sessions(dir)
            .await
            .into_iter()
            .find(|l| l.answer_id == id && done(l))
        {
            return l;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "session {id} never got there: {:#?}",
            sessions(dir).await
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

fn judged(l: &Logged) -> bool {
    l.session.as_ref().is_some_and(|s| s.verdicts.is_some())
}

fn verdicts(l: &Logged) -> Value {
    serde_json::from_str(l.session.as_ref().unwrap().verdicts.as_deref().unwrap()).unwrap()
}

#[tokio::test]
async fn advice_served_in_a_session_is_judged_into_the_notes_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let model = model(helped());
    let model_port = fake_model(model.clone()).await;
    advised(dir.path(), model_port).await;
    let port = free_port();
    let _server = serve(dir.path(), port, model_port, &[]).await;

    // The lifecycle is offered, and the instructions say it first.
    let listed = rpc(
        port,
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for t in ["start_session", "get_advice", "end_session"] {
        assert!(names.contains(&t), "{t}: {names:?}");
    }
    let init = rpc(
        port,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    )
    .await;
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.starts_with("Every conversation is a session: call start_session first"),
        "{instructions}"
    );
    assert!(
        instructions[..512.min(instructions.len())].contains("end_session"),
        "{instructions}"
    );

    // A session opens on a refund: the note comes with it, a candidate with no evidence yet.
    let (text, err) = call(
        port,
        "start_session",
        json!({"harness": "test", "context": format!("{ROUTED}: refund charge ch_4 for Cy")}),
    )
    .await;
    assert!(!err, "{text}");
    let opened: Value = serde_json::from_str(&text).unwrap();
    let id = opened["session_id"].as_str().unwrap().to_string();
    assert_eq!(opened["situation"], SITUATION, "{opened:#}");
    assert!(
        opened["advice"].as_str().unwrap().contains("refund_charge"),
        "{opened:#}"
    );
    assert_eq!(opened["evidence"]["served"], 0, "{opened:#}");

    // Asked again in the session, the note isn't served twice; a question no situation fits gets none.
    let again = json!({"session_id": id, "question": format!("{ROUTED}: and ch_5?")});
    let (text, err) = call(port, "get_advice", again).await;
    assert!(!err && text.starts_with("No new advice"), "{text}");
    let other = json!({"session_id": id, "question": "what's the weather"});
    let (text, err) = call(port, "get_advice", other).await;
    assert!(!err && text.starts_with("No new advice"), "{text}");

    // It ends with its transcript, once.
    let end = json!({"session_id": id, "transcript": "User asked to refund ch_4. Agent called get_charge, then refund_charge(ch_4, 20).",
                     "outcome": "refunded the one charge"});
    let (text, err) = call(port, "end_session", end.clone()).await;
    assert!(!err, "{text}");
    let ended: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(ended["served"], json!([SITUATION]), "{ended:#}");
    let (text, err) = call(port, "end_session", end).await;
    assert!(err && text.contains("has ended"), "{text}");
    let (text, err) = call(
        port,
        "get_advice",
        json!({"session_id": id, "question": "x"}),
    )
    .await;
    assert!(err && text.contains("has ended"), "{text}");

    // The judge reads the note and the transcript, and its verdict is kept on the session.
    let l = session_until(dir.path(), &id, judged).await;
    let s = l.session.as_ref().unwrap();
    assert_eq!(s.harness.as_deref(), Some("test"));
    assert_eq!(s.arm, "advice");
    assert_eq!(s.served, vec![SITUATION.to_string()]);
    assert!(s.ended_at.is_some());
    assert_eq!(l.answer.as_deref(), Some("refunded the one charge"));
    assert_eq!(verdicts(&l)["notes"][SITUATION]["helped"], true, "{l:#?}");
    {
        let m = model.lock().unwrap();
        let asked = m
            .prompts
            .iter()
            .find(|p| p.contains("You judge how advice"))
            .unwrap();
        assert!(
            asked.contains("refund_charge(charge_id, amount)")
                && asked.contains("refund_charge(ch_4, 20)"),
            "{asked}"
        );
    }
    // The transcript is the asker's own episode.
    assert_eq!(l.episodes.len(), 1, "{l:#?}");

    // The next session is served the note with its evidence.
    let (text, err) = call(
        port,
        "start_session",
        json!({"context": format!("{ROUTED}: refund ch_8")}),
    )
    .await;
    assert!(!err, "{text}");
    let next: Value = serde_json::from_str(&text).unwrap();
    let ev = &next["evidence"];
    assert_eq!(
        (
            &ev["served"],
            &ev["applied"],
            &ev["helped"],
            &ev["served_succeeded"]
        ),
        (&json!(1), &json!(1), &json!(1), &json!(1)),
        "{next:#}"
    );

    // The same person's next judged session doesn't count twice: a tally is of people, each by their latest.
    let next_id = next["session_id"].as_str().unwrap().to_string();
    let (text, err) = call(
        port,
        "end_session",
        json!({"session_id": next_id, "transcript": "refund_charge(ch_8, 3) again"}),
    )
    .await;
    assert!(!err, "{text}");
    session_until(dir.path(), &next_id, judged).await;
    let (text, _) = call(
        port,
        "start_session",
        json!({"context": format!("{ROUTED}: refund ch_9")}),
    )
    .await;
    let third: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(third["evidence"]["served"], 1, "{third:#}");
}

#[tokio::test]
async fn a_session_never_ended_is_ended_by_the_server_and_judged_from_its_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let model = model(helped());
    let model_port = fake_model(model.clone()).await;
    advised(dir.path(), model_port).await;
    let port = free_port();
    let _server = serve(
        dir.path(),
        port,
        model_port,
        &[("MEMSTORE_SESSION_IDLE_SECS", "3")],
    )
    .await;

    // An agent that never called start_session: get_advice opens the session, and says its id.
    let (text, err) = call(
        port,
        "get_advice",
        json!({"question": format!("{ROUTED}: refund ch_2, my key is {SECRET}"), "conversation_so_far": "CONV-MARK user wants ch_2 refunded"}),
    )
    .await;
    assert!(!err && text.contains("refund_charge"), "{text}");
    let id = text
        .split("session_id: ")
        .nth(1)
        .and_then(|t| t.split_whitespace().next())
        .unwrap_or_else(|| panic!("{text}"))
        .to_string();
    // It keeps the conversation as the agent tells it.
    let (text, err) = call(
        port,
        "get_advice",
        json!({"session_id": id, "question": "next step?", "conversation_so_far": format!("CONV-MARK user wants ch_2 refunded with key {SECRET}; agent called refund_charge(ch_2, 5)")}),
    )
    .await;
    assert!(!err, "{text}");
    // The log holds neither the conversation (an episode of the asker's own holds it) nor the secret.
    let open = sessions(dir.path())
        .await
        .into_iter()
        .find(|l| l.answer_id == id)
        .unwrap();
    let kept = open.session.as_ref().unwrap().conversation.clone();
    assert!(
        kept.as_deref().is_some_and(|e| !e.contains("CONV-MARK")),
        "{open:#?}"
    );
    assert!(
        !open.question.contains(SECRET) && open.question.contains("[redacted]"),
        "{open:#?}"
    );

    // Left idle, it is ended and judged from the conversation it last had.
    let l = session_until(dir.path(), &id, judged).await;
    assert!(l.session.as_ref().unwrap().ended_at.is_some());
    assert_eq!(l.session.as_ref().unwrap().harness.as_deref(), Some("mcp"));
    let m = model.lock().unwrap();
    let asked = m
        .prompts
        .iter()
        .find(|p| p.contains("You judge how advice"))
        .unwrap();
    assert!(
        asked.contains("agent called refund_charge(ch_2, 5)") && !asked.contains(SECRET),
        "{asked}"
    );
}

/// A secret-looking word, as `memstore hook` redacts them.
const SECRET: &str = "sk-live-4f9Qa7Zx2Lm8Np3Rt6Vw1Yb5Cd0Ef";

#[tokio::test]
async fn the_holdout_arm_is_told_nothing_and_its_outcome_kept_for_comparison() {
    let dir = tempfile::tempdir().unwrap();
    let model = model(json!({"outcome": "failed", "notes": {}}));
    let model_port = fake_model(model.clone()).await;
    advised(dir.path(), model_port).await;
    let port = free_port();
    let _server = serve(
        dir.path(),
        port,
        model_port,
        &[("MEMSTORE_ADVICE_HOLDOUT", "1")],
    )
    .await;

    let (text, err) = call(
        port,
        "start_session",
        json!({"context": format!("{ROUTED}: refund ch_6")}),
    )
    .await;
    assert!(!err, "{text}");
    let opened: Value = serde_json::from_str(&text).unwrap();
    // Told exactly what a session no situation fits is told.
    assert_eq!(opened["advice"], Value::Null, "{opened:#}");
    assert_eq!(opened["situation"], Value::Null, "{opened:#}");
    assert!(opened.get("arm").is_none(), "{opened:#}");
    let id = opened["session_id"].as_str().unwrap().to_string();
    let (text, err) = call(
        port,
        "get_advice",
        json!({"session_id": id, "question": format!("{ROUTED}: ch_6")}),
    )
    .await;
    assert!(!err && text.starts_with("No new advice"), "{text}");
    let (text, err) = call(
        port,
        "end_session",
        json!({"session_id": id, "transcript": "refunded the whole order", "outcome": "wrong refund"}),
    )
    .await;
    assert!(!err, "{text}");

    let l = session_until(dir.path(), &id, judged).await;
    let s = l.session.as_ref().unwrap();
    assert_eq!(s.arm, "holdout");
    assert!(s.served.is_empty());
    assert_eq!(s.withheld, vec![SITUATION.to_string()]);
    assert_eq!(verdicts(&l)["outcome"], "failed");
    let m = model.lock().unwrap();
    let asked = m
        .prompts
        .iter()
        .find(|p| p.contains("You judge how advice"))
        .unwrap();
    assert!(
        asked.contains("(no notes)") && !asked.contains("refund_charge(charge_id"),
        "{asked}"
    );
}

#[tokio::test]
async fn a_judge_that_fails_leaves_the_session_unscored_and_no_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let model = model(helped());
    let model_port = fake_model(model.clone()).await;
    advised(dir.path(), model_port).await;
    model.lock().unwrap().fails = vec![("You judge how advice", 500)];
    let port = free_port();
    let _server = serve(dir.path(), port, model_port, &[]).await;

    let (text, _) = call(
        port,
        "start_session",
        json!({"context": format!("{ROUTED}: refund ch_3")}),
    )
    .await;
    let id = serde_json::from_str::<Value>(&text).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (text, err) = call(
        port,
        "end_session",
        json!({"session_id": id, "transcript": "refunded ch_3"}),
    )
    .await;
    assert!(!err, "{text}");
    let l = session_until(dir.path(), &id, judged).await;
    assert!(verdicts(&l).get("unscored").is_some(), "{l:#?}");

    // An unscored session is no evidence.
    let (text, _) = call(
        port,
        "start_session",
        json!({"context": format!("{ROUTED}: refund ch_4")}),
    )
    .await;
    let next: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(next["evidence"]["served"], 0, "{next:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_its_starter_advises_or_ends_a_session_and_a_reader_key_ends_none() {
    use crate::isolation::{
        ADMIN_KEY, CLIENT_ID, admin, id_token, mcp_call, post, start_idp, tool_text,
    };
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = memstore::platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = memstore::Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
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
            catalog: Some(catalog),
            token_auth: Some(auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::get(s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    admin(
        s,
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
    )
    .await;
    let reader = format!("msk_{}dash", uuid::Uuid::new_v4().simple());
    admin(
        s,
        json!({"op": "create_key", "org": "acme", "name": "dash", "role": "reader", "key": reader}),
    )
    .await;
    let (alice, bob) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "bob@acme.com"),
    );
    let sel = "?org=acme";

    // Alice opens a session, over MCP and over HTTP.
    let (status, raw) = mcp_call(
        s,
        sel,
        &alice,
        "start_session",
        json!({"context": "a task"}),
    )
    .await;
    let (text, err) = tool_text(&raw);
    assert!(status == 200 && !err, "{raw}");
    let id = serde_json::from_str::<Value>(&text).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, body) = post(
        &format!("{s}/sessions{sel}"),
        &alice,
        &json!({"context": "another"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    // Bob can't advise in it, send it an event or end it, and isn't told whether it exists.
    for (tool, args) in [
        ("get_advice", json!({"session_id": id, "question": "q"})),
        (
            "get_advice",
            json!({"session_id": id, "question": "-",
                   "event": {"kind": "pre_tool", "tool": "refund_charge", "args": {"amount": 5}}}),
        ),
        (
            "end_session",
            json!({"session_id": id, "transcript": "bob's"}),
        ),
    ] {
        let (_, raw) = mcp_call(s, sel, &bob, tool, args).await;
        let (text, err) = tool_text(&raw);
        assert!(err && text.contains("no session"), "{tool}: {raw}");
    }
    let (status, body) = post(
        &format!("{s}/sessions/end{sel}"),
        &bob,
        &json!({"session_id": id}),
    )
    .await;
    assert_eq!(status, 404, "{body}");

    // A reader key keeps no session, takes no step in one and ends none.
    let step = json!({"session_id": id, "question": "q", "conversation_so_far": "reader's"});
    let (_, raw) = mcp_call(s, sel, &reader, "get_advice", step.clone()).await;
    let (text, err) = tool_text(&raw);
    assert!(err && text.contains("reader key"), "{raw}");
    let (status, body) = post(&format!("{s}/advice{sel}"), &reader, &step).await;
    assert!(status == 403 || status == 400, "{status} {body}");
    let event = json!({"session_id": id, "question": "-",
                       "event": {"kind": "post_tool", "tool": "refund_charge", "error": "refund failed"}});
    let (_, raw) = mcp_call(s, sel, &reader, "get_advice", event).await;
    let (text, err) = tool_text(&raw);
    assert!(err && text.contains("reader key"), "{raw}");
    let (_, raw) = mcp_call(s, sel, &reader, "end_session", json!({"session_id": id})).await;
    let (text, err) = tool_text(&raw);
    assert!(err, "{raw}");
    assert!(
        text.contains("reader key") || text.contains("unknown tool"),
        "{raw}"
    );
    let (status, body) = post(
        &format!("{s}/sessions/end{sel}"),
        &reader,
        &json!({"session_id": id}),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    let (status, body) = post(&format!("{s}/sessions{sel}"), &reader, &json!({})).await;
    assert_eq!(status, 403, "{body}");

    // Alice ends hers.
    let (_, raw) = mcp_call(
        s,
        sel,
        &alice,
        "end_session",
        json!({"session_id": id, "transcript": "done"}),
    )
    .await;
    let (text, err) = tool_text(&raw);
    assert!(!err && text.contains("\"ended\":true"), "{raw}");
    let acme = Scope::org("acme").unwrap();
    let mine: Vec<Logged> = memstore::qa_log::list(&store, &acme, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|l| l.answer_id == id)
        .collect();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].asker, "alice@acme.com");
    assert!(mine[0].session.as_ref().unwrap().ended_at.is_some());
}

/// `memstore hook <event>` as Claude Code runs it (`claude_code_plugin::hook`), off this runtime's thread: the
/// fake model the server asks runs on it.
async fn hook(event: &str, input: &Value, url: &str, tmp: &std::path::Path) -> String {
    let (event, input) = (event.to_string(), input.clone());
    let (url, tmp) = (url.to_string(), tmp.to_path_buf());
    tokio::task::spawn_blocking(move || crate::claude_code_plugin::hook(&event, &input, &url, &tmp))
        .await
        .unwrap()
}

#[tokio::test]
async fn the_claude_code_hooks_open_a_session_put_its_advice_in_context_and_end_it() {
    use crate::claude_code_plugin::context;
    let dir = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let model = model(helped());
    let model_port = fake_model(model.clone()).await;
    advised(dir.path(), model_port).await;
    let port = free_port();
    let server = serve(dir.path(), port, model_port, &[]).await;
    let url = format!("http://127.0.0.1:{port}");
    let cwd = tmp.path().to_str().unwrap();
    let path = tmp.path().join("s1.jsonl");

    // The session starts: a memstore session opens with it (nothing to advise on yet).
    let start = json!({"hook_event_name": "SessionStart", "session_id": "s1", "cwd": cwd, "source": "startup"});
    let out = hook("session-start", &start, &url, tmp.path()).await;
    assert!(!out.contains("Advice from"), "{out}");
    let said = context(&out);
    let open = sessions(dir.path()).await;
    assert_eq!(open.len(), 1, "{open:#?}");
    let id = open[0].answer_id.clone();
    assert!(said.contains(&format!("memstore session: {id}")), "{said}");
    assert_eq!(
        open[0].session.as_ref().unwrap().harness.as_deref(),
        Some("claude-code")
    );

    // The first prompt: its advice is in Claude's context, served in that session.
    let ask = format!("{ROUTED}: refund charge ch_7 for Di");
    let prompt = json!({"hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": cwd, "prompt": ask});
    let ctx = context(&hook("prompt", &prompt, &url, tmp.path()).await);
    assert!(
        ctx.contains("Advice from the team memory")
            && ctx.contains("refund_charge(charge_id, amount)"),
        "{ctx}"
    );
    let l = sessions(dir.path())
        .await
        .into_iter()
        .find(|l| l.answer_id == id)
        .unwrap();
    assert_eq!(
        l.session.as_ref().unwrap().served,
        vec![SITUATION.to_string()]
    );

    // A compaction doesn't end it; the session's end does, with the transcript, and it is judged.
    let lines = [
        json!({"type": "user", "message": {"role": "user", "content": ask}}),
        json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "Refunded ch_7 with refund_charge."}]}}),
    ];
    let lines: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(&path, lines).unwrap();
    let compact = json!({"hook_event_name": "PreCompact", "session_id": "s1", "cwd": cwd, "transcript_path": path});
    assert_eq!(hook("session-end", &compact, &url, tmp.path()).await, "");
    let l = sessions(dir.path())
        .await
        .into_iter()
        .find(|l| l.answer_id == id)
        .unwrap();
    assert!(l.session.as_ref().unwrap().ended_at.is_none());
    let end = json!({"hook_event_name": "SessionEnd", "session_id": "s1", "cwd": cwd, "transcript_path": path, "reason": "exit"});
    assert_eq!(hook("end", &end, &url, tmp.path()).await, "");
    let l = session_until(dir.path(), &id, judged).await;
    assert_eq!(verdicts(&l)["notes"][SITUATION]["applied"], true, "{l:#?}");
    let asked: Vec<String> = model.lock().unwrap().prompts.clone();
    assert!(
        asked.iter().any(|p| p.contains("You judge how advice")
            && p.contains("Refunded ch_7 with refund_charge.")),
        "{asked:#?}"
    );

    // With the server gone, the hooks still exit at once, saying nothing.
    drop(server);
    let at = Instant::now();
    let next = json!({"hook_event_name": "UserPromptSubmit", "session_id": "s2", "cwd": cwd, "prompt": ask});
    assert_eq!(hook("prompt", &next, &url, tmp.path()).await, "");
    assert_eq!(hook("end", &end, &url, tmp.path()).await, "");
    assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
}

/// Mid-run, the Claude Code tool hooks send each event to `get_advice` in the session, which answers from the
/// note the session was served: a tool call one of its Triggers names gets an inform in context (a block is
/// served as an inform, as `MEMSTORE_ADVICE_BLOCK` is off), a tool no trigger names gets nothing and costs no
/// model call, a healthy result is never sent, a failed result matching an `error:` trigger gets an inform, and
/// every fire is on the session. A session served no note gets nothing.
#[tokio::test]
async fn the_tool_hooks_fire_the_served_notes_triggers_mid_run() {
    use crate::claude_code_plugin::context;
    let dir = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let model = model(helped());
    let model_port = fake_model(model.clone()).await;
    advised(dir.path(), model_port).await;
    let port = free_port();
    let _server = serve(dir.path(), port, model_port, &[]).await;
    let url = format!("http://127.0.0.1:{port}");
    let cwd = tmp.path().to_str().unwrap();
    let op_key = "An AI agent is working through a task";

    // A session served no note yet: a tool call fires nothing.
    let start = json!({"hook_event_name": "SessionStart", "session_id": "s1", "cwd": cwd, "source": "startup"});
    hook("session-start", &start, &url, tmp.path()).await;
    let pre = |tool: &str, args: Value| {
        json!({"hook_event_name": "PreToolUse", "session_id": "s1", "cwd": cwd, "tool_name": tool,
               "tool_input": args})
    };
    assert_eq!(
        hook(
            "pre-tool",
            &pre("refund_charge", json!({"amount": 5})),
            &url,
            tmp.path()
        )
        .await,
        ""
    );
    assert_eq!(Model::asked(&model, op_key), 0);

    // The note is served at the first prompt.
    let ask = format!("{ROUTED}: refund charge ch_7 for Di");
    let prompt = json!({"hook_event_name": "UserPromptSubmit", "session_id": "s1", "cwd": cwd, "prompt": ask});
    let ctx = context(&hook("prompt", &prompt, &url, tmp.path()).await);
    assert!(ctx.contains("refund_charge(charge_id, amount)"), "{ctx}");

    // A tool no trigger names: nothing, and the router isn't asked.
    assert_eq!(
        hook(
            "pre-tool",
            &pre("get_charge", json!({"id": "ch_7"})),
            &url,
            tmp.path()
        )
        .await,
        ""
    );
    assert_eq!(Model::asked(&model, op_key), 0);

    // The tool the trigger names: the router's inform is in context, led as advice.
    let out = hook(
        "pre-tool",
        &pre(
            "mcp__shop__refund_charge",
            json!({"charge_id": "ch_7", "amount": 90}),
        ),
        &url,
        tmp.path(),
    )
    .await;
    let v: Value = serde_json::from_str(&out).unwrap_or_else(|_| panic!("not JSON: {out:?}"));
    assert_eq!(
        v["hookSpecificOutput"]["hookEventName"], "PreToolUse",
        "{out}"
    );
    let said = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        said.contains("Advice from the team memory") && said.contains(OP_TEXT),
        "{said}"
    );
    assert_eq!(Model::asked(&model, op_key), 1);
    let asked = model.lock().unwrap().prompts.clone();
    assert!(
        asked.iter().any(|p| p.contains(op_key)
            && p.contains("\"amount\":90")
            && p.contains("refund_charge")),
        "{asked:#?}"
    );

    // A healthy result is never sent; a failed one matching an `error:` trigger is, and gets an inform.
    let post = |tool: &str, response: Value| {
        json!({"hook_event_name": "PostToolUse", "session_id": "s1", "cwd": cwd, "tool_name": tool,
               "tool_input": {"charge_id": "ch_7"}, "tool_response": response})
    };
    assert_eq!(
        hook(
            "post-tool",
            &post("refund_charge", json!({"refunded": true})),
            &url,
            tmp.path()
        )
        .await,
        ""
    );
    assert_eq!(Model::asked(&model, op_key), 1);
    let out = hook(
        "post-tool",
        &post("refund_charge", json!("Error: no such charge ch_7")),
        &url,
        tmp.path(),
    )
    .await;
    let v: Value = serde_json::from_str(&out).unwrap_or_else(|_| panic!("not JSON: {out:?}"));
    assert_eq!(
        v["hookSpecificOutput"]["hookEventName"], "PostToolUse",
        "{out}"
    );
    assert_eq!(Model::asked(&model, op_key), 2);

    // Every fire is on the session, matching or not.
    let l = sessions(dir.path())
        .await
        .into_iter()
        .find(|l| !l.session.as_ref().unwrap().served.is_empty())
        .unwrap();
    let fires = &l.session.as_ref().unwrap().fires;
    assert_eq!(
        fires,
        &[
            format!("pre_tool:mcp__shop__refund_charge:{SITUATION}:inform"),
            format!("post_tool:refund_charge:{SITUATION}:inform"),
        ],
        "{l:#?}"
    );

    // Over MCP, a bad event kind is refused, and an event needs its session.
    let (text, err) = call(
        port,
        "get_advice",
        json!({"session_id": l.answer_id, "question": "-",
                                                      "event": {"kind": "mid_tool"}}),
    )
    .await;
    assert!(err && text.contains("event.kind"), "{text}");
    let (text, err) = call(
        port,
        "get_advice",
        json!({"question": "q", "event": {"kind": "stop"}}),
    )
    .await;
    assert!(err && text.contains("session_id"), "{text}");
}

/// Routing models often shorten a key to its last part (a situation's without its category, a skill's slug without
/// `skill:`), or write the key after a line of prose. `POST /advice` serves the one line such a name means;
/// a name that is no line's last part is still served nothing.
#[tokio::test]
async fn a_key_the_router_shortens_is_still_served() {
    let dir = tempfile::tempdir().unwrap();
    let model = model(helped());
    {
        let mut m = model.lock().unwrap();
        m.raw.push(("ZSHORT", "`refund-a-charge`".into()));
        m.raw.push((
            "ZPROSE",
            format!("The customer wants one charge back, which is this line:\n\n{SITUATION}"),
        ));
        m.raw.push(("ZOTHER", "`refund-an-order`".into()));
    }
    let model_port = fake_model(model.clone()).await;
    advised(dir.path(), model_port).await;
    let port = free_port();
    let _server = serve(dir.path(), port, model_port, &[]).await;
    for (marker, served) in [("ZSHORT", true), ("ZPROSE", true), ("ZOTHER", false)] {
        let res = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/advice"))
            .header("content-type", "application/json")
            .body(json!({"question": format!("{marker}: refund charge ch_4 for Cy")}).to_string())
            .send()
            .await
            .unwrap();
        let v: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
        if served {
            assert_eq!(v["situation"], SITUATION, "{marker}: {v:#}");
            assert!(
                v["advice"].as_str().unwrap().contains("refund_charge"),
                "{marker}: {v:#}"
            );
        } else {
            assert_eq!(v["situation"], Value::Null, "{marker}: {v:#}");
        }
    }
}
