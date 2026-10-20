//! The evidence gate on advice, end to end: a real server signing four people of one org in through a stand-in
//! identity provider, with a fake model as the advice writer, router and judge. A note learned from runs is a
//! candidate: served only in the trial arm (`MEMSTORE_ADVICE_TRIAL`), never in the advice arm or outside a
//! session, until judged sessions show it helped `MEMSTORE_ADVICE_EVIDENCE` (default 3) different people. Two
//! people's sessions aren't enough; once a third's is judged, everyone is served it, its evidence saying so.
//! The trial share is read as each session starts, so the test sets it per phase, in a process of its own.

use std::time::{Duration, Instant};

use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::qa_log::Logged;
use memstore::server::{Options, serve_with};
use memstore::{Scope, Store};
use serde_json::{Value, json};
use sha2::Digest;

use crate::fake_model::fake_model;
use crate::isolation::{
    ADMIN_KEY, CLIENT_ID, admin, id_token, mcp_call, post, start_idp, tool_text,
};
use crate::session_lifecycle::{ROUTED, SITUATION, helped, model};

const SEL: &str = "?org=acme";

/// A tool call as `who`: its text, failing on an error.
async fn tool(s: &str, who: &str, name: &str, args: Value) -> String {
    let (status, raw) = mcp_call(s, SEL, who, name, args).await;
    let (text, err) = tool_text(&raw);
    assert!(status == 200 && !err, "{name}: {status} {raw}");
    text
}

/// A session opened by `who` with no context: its id.
async fn open(s: &str, who: &str) -> String {
    let text = tool(s, who, "start_session", json!({"harness": "test"})).await;
    serde_json::from_str::<Value>(&text).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A refund asked in session `id`: what `get_advice` says.
async fn ask(s: &str, who: &str, id: &str) -> String {
    tool(
        s,
        who,
        "get_advice",
        json!({"session_id": id, "question": format!("{ROUTED}: refund charge ch_4 for Cy")}),
    )
    .await
}

/// Ends session `id` with a transcript in which the note was followed.
async fn end(s: &str, who: &str, id: &str) {
    tool(
        s,
        who,
        "end_session",
        json!({"session_id": id, "transcript": "Agent called get_charge, then refund_charge(ch_4, 20).",
               "outcome": "refunded the one charge"}),
    )
    .await;
}

/// Session `id` as kept, once `done` holds of it, or fail after 30 s (the server sweeps every second).
async fn session(store: &Store, id: &str, done: impl Fn(&Logged) -> bool) -> Logged {
    let start = Instant::now();
    loop {
        let found = memstore::qa_log::list(store, &Scope::org("acme").unwrap(), None)
            .await
            .unwrap()
            .into_iter()
            .find(|l| l.answer_id == id && done(l));
        if let Some(l) = found {
            return l;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "session {id} never got there"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

fn judged(l: &Logged) -> bool {
    l.session.as_ref().is_some_and(|s| s.verdicts.is_some())
}

/// `who` asks in a session of their own, is served the note in the trial arm as a candidate, and the judge
/// finds it helped.
async fn tried(s: &str, store: &Store, who: &str) {
    let id = open(s, who).await;
    let text = ask(s, who, &id).await;
    assert!(
        text.contains("refund_charge(charge_id, amount)")
            && text.contains("(a candidate, still being tried)"),
        "a trial session is served the candidate, as one: {text}"
    );
    end(s, who, &id).await;
    let s = session(store, &id, judged).await.session.unwrap();
    assert_eq!(s.arm, "trial");
    assert_eq!(s.served, vec![SITUATION.to_string()]);
}

/// `who` is served no note: in a session of the advice arm, or outside a session (`POST /advice`).
async fn withheld(s: &str, store: &Store, who: &str) {
    let id = open(s, who).await;
    let text = ask(s, who, &id).await;
    assert!(
        text.starts_with("No new advice") && !text.contains("refund_charge"),
        "{text}"
    );
    let kept = session(store, &id, |_| true).await.session.unwrap();
    assert_eq!(kept.arm, "advice");
    assert!(kept.served.is_empty(), "{:?}", kept.served);
    let (status, body) = post(
        &format!("{s}/advice{SEL}"),
        who,
        &json!({"question": format!("{ROUTED}: refund ch_5")}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["situation"], Value::Null, "{v:#}");
}

fn trial(share: &str) {
    // In a process of its own (below): no other test reads it.
    unsafe { std::env::set_var("MEMSTORE_ADVICE_TRIAL", share) };
}

#[tokio::test(flavor = "multi_thread")]
async fn a_note_is_served_outside_the_trial_arm_only_once_three_people_found_it_helped() {
    if !crate::own_process(
        "advice_evidence::a_note_is_served_outside_the_trial_arm_only_once_three_people_found_it_helped",
    ) {
        return;
    }
    let model_port = fake_model(model(helped())).await;
    // Set before the server starts, in a process of its own: every model is the fake, the bar its default.
    unsafe {
        std::env::set_var("MEMSTORE_EXTRACT", "openai");
        std::env::set_var(
            "MEMSTORE_EXTRACT_URL",
            format!("http://127.0.0.1:{model_port}/v1"),
        );
        std::env::set_var("MEMSTORE_EXTRACT_MODEL", "fake-model");
        std::env::set_var("MEMSTORE_SESSION_SWEEP_SECS", "1");
        for v in [
            "MEMSTORE_EXTRACT_KEY",
            "MEMSTORE_ADVICE",
            "MEMSTORE_COMPILE",
            "MEMSTORE_ADVICE_EVIDENCE",
            "MEMSTORE_ADVICE_HOLDOUT",
            "OPENAI_API_KEY",
            "OPENROUTER_API_KEY",
            "ANTHROPIC_API_KEY",
        ] {
            std::env::remove_var(v);
        }
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = memstore::platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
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
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"},
               {"user": "carol@acme.com"}, {"user": "dave@acme.com"}]}),
    )
    .await;
    let [alice, bob, carol, dave] =
        ["alice", "bob", "carol", "dave"].map(|p| id_token(&issuer, &format!("{p}@acme.com")));

    // Alice's runs, one wrong, teach a note: as the org's admin, she starts learning.
    for (task, reward) in [
        ("Refund charge ch_1 on order 7 for Ana", -1.0),
        ("Refund charge ch_9 on order 3 for Bo", 1.0),
    ] {
        let text = tool(
            s,
            &alice,
            "record_run",
            json!({"task": task, "trace": "looked up the order, refunded it", "outcome": "refunded"}),
        )
        .await;
        let run: Value = serde_json::from_str(&text).unwrap();
        tool(
            s,
            &alice,
            "reward_run",
            json!({"run_id": run["run_id"], "reward": reward, "reason": "only the one charge"}),
        )
        .await;
    }
    let (status, body) = post(
        &format!("{s}/admin"),
        &alice,
        &json!({"op": "learn_advice", "org": "acme", "min_wrong": 1}),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    // Every session a trial: alice's asks until the note is learned, served as a candidate with no evidence.
    trial("1");
    let id = open(s, &alice).await;
    let start = Instant::now();
    loop {
        let text = ask(s, &alice, &id).await;
        if text.contains("refund_charge") {
            assert!(text.contains("Evidence: none yet"), "{text}");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "no note learned: {text}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    end(s, &alice, &id).await;
    session(&store, &id, judged).await;
    tried(s, &store, &bob).await;

    // No trials: two people found it helped, short of three, so carol is served nothing, in a session or out.
    trial("0");
    withheld(s, &store, &carol).await;

    // A third person finds it helped in a trial.
    trial("1");
    tried(s, &store, &dave).await;

    // Ratified: carol is served it in the advice arm with its evidence, and outside a session too.
    trial("0");
    let opened = tool(
        s,
        &carol,
        "start_session",
        json!({"context": format!("{ROUTED}: refund charge ch_8")}),
    )
    .await;
    let v: Value = serde_json::from_str(&opened).unwrap();
    assert_eq!(v["situation"], SITUATION, "{v:#}");
    assert!(
        v["advice"].as_str().unwrap().contains("refund_charge"),
        "{v:#}"
    );
    assert_eq!(v["evidence"]["helped"], 3, "{v:#}");
    let id = open(s, &carol).await;
    let text = ask(s, &carol, &id).await;
    assert!(text.contains("Evidence (ratified)"), "{text}");
    let kept = session(&store, &id, |_| true).await.session.unwrap();
    assert_eq!(kept.arm, "advice");
    let (status, body) = post(
        &format!("{s}/advice{SEL}"),
        &carol,
        &json!({"question": format!("{ROUTED}: refund ch_5")}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["situation"], SITUATION, "{v:#}");
}
