//! The evidence bar per org and per team, end to end: a real server, a person who is an org's admin and in one
//! of its teams, and a fake model as the advice writer and router. A note learned from runs is a candidate until
//! judged sessions show it helped the bar's number of people, and a caller outside sessions (`POST /advice`, as a
//! review bot asks) is served no candidate. The bar is the team's `advice_evidence` setting, else its org's, else
//! the server's `MEMSTORE_ADVICE_EVIDENCE`: an org that sets 0 is served its candidates outside sessions, its
//! teams with it, and a team that sets its own bar keeps it. `GET /doctor` shows the bar each scope has.

use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Scope, Store};
use serde_json::{Value, json};
use sha2::Digest;

use crate::isolation::{
    ADMIN_KEY, CLIENT_ID, admin, id_token, mcp_call, post, start_idp, tool_text,
};

const SITUATION: &str = "refunds/refund-a-charge";
/// In a question, routes it to [`SITUATION`]; nowhere else in a prompt.
const ROUTED: &str = "ZREFUND";
const NOTE: &str = "# Advice: refund a charge\n\n## When\nA customer wants one charge refunded.\n\n## Steps\n\
1. Find the charge with get_charge.\n2. Refund it with refund_charge(charge_id, amount).\n\n## Pitfalls\n\
Refunding the whole order instead of the one charge.\n\n## Evidence\nThe wrong run refunded the order.";

/// An OpenAI-compatible `/v1/chat/completions` on a free port, as the advice writer (sorting runs into the map,
/// writing the note) and the router; anything else it is asked gets nothing.
async fn fake_model() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    |req: hyper::Request<hyper::body::Incoming>| async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        let prompt = v["messages"].to_string();
                        let content = if prompt.contains("You keep the map of the situations") {
                            let map = json!({"map": {"refunds": {"description": "Money back to customers",
                                "situations": {"refund-a-charge": {"when": "a customer wants a charge refunded"}}}},
                                "assign": {"T1": ["refunds", "refund-a-charge"], "T2": ["refunds", "refund-a-charge"]}});
                            format!("```json\n{map}\n```")
                        } else if prompt.contains("You write advice for an organization's agents") {
                            NOTE.to_string()
                        } else if prompt.contains(ROUTED) {
                            format!("`{SITUATION}`")
                        } else {
                            "```json\n{\"rows\": []}\n```".to_string()
                        };
                        let reply = json!({"choices": [{"message": {"role": "assistant", "content": content}}],
                                           "usage": {"prompt_tokens": 1000, "completion_tokens": 50}});
                        Ok::<_, hyper::Error>(
                            hyper::Response::builder()
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(reply.to_string())))
                                .unwrap(),
                        )
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    port
}

/// A tool call as `who` in the scope `sel` selects: its text, failing on an error.
async fn tool(s: &str, sel: &str, who: &str, name: &str, args: Value) -> String {
    let (status, raw) = mcp_call(s, sel, who, name, args).await;
    let (text, err) = tool_text(&raw);
    assert!(status == 200 && !err, "{name}: {status} {raw}");
    text
}

/// `GET /doctor` as `who` in the scope `sel` selects: its `advice` part.
async fn doctor(s: &str, sel: &str, who: &str) -> Value {
    let r = reqwest::Client::new()
        .get(format!("{s}/doctor{sel}"))
        .bearer_auth(who)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200, "doctor{sel}");
    r.json::<Value>().await.unwrap()["advice"].clone()
}

/// The situation `POST /advice` serves `who` for a refund, outside any session, in the scope `sel` selects.
async fn advised(s: &str, sel: &str, who: &str) -> Value {
    let (status, body) = post(
        &format!("{s}/advice{sel}"),
        who,
        &json!({"question": format!("{ROUTED}: refund charge ch_5 for Cy")}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    if v["situation"] == SITUATION {
        assert!(
            v["advice"].as_str().unwrap().contains("refund_charge"),
            "{v:#}"
        );
    }
    v["situation"].clone()
}

/// The evidence bar in `sel`'s scope, as `GET /doctor` shows it, and whether its one note is served outside a
/// session.
async fn bar_and_served(s: &str, sel: &str, who: &str) -> (Value, bool) {
    let d = doctor(s, sel, who).await;
    assert_eq!(d["notes"], 1, "{sel}: {d:#}");
    let served = advised(s, sel, who).await == SITUATION;
    // A note past the bar is one a caller outside sessions is served.
    assert_eq!(d["ratified"], if served { 1 } else { 0 }, "{sel}: {d:#}");
    (d["evidence_bar"].clone(), served)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_evidence_bar_is_the_teams_else_the_orgs_else_the_servers() {
    if !crate::own_process(
        "advice_evidence::the_evidence_bar_is_the_teams_else_the_orgs_else_the_servers",
    ) {
        return;
    }
    let model_port = fake_model().await;
    // Set before the server starts, in a process of its own: every model is the fake, the server's bar 2.
    unsafe {
        std::env::set_var("MEMSTORE_EXTRACT", "openai");
        std::env::set_var(
            "MEMSTORE_EXTRACT_URL",
            format!("http://127.0.0.1:{model_port}/v1"),
        );
        std::env::set_var("MEMSTORE_EXTRACT_MODEL", "fake-model");
        std::env::set_var("MEMSTORE_ADVICE_EVIDENCE", "2");
        for v in [
            "MEMSTORE_EXTRACT_KEY",
            "MEMSTORE_ADVICE",
            "MEMSTORE_COMPILE",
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
    Store::new(catalog.clone())
        .ensure_scope(&Scope::Org)
        .await
        .unwrap();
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
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "support"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "alice@acme.com", "teams": ["support"]}]}),
    ] {
        admin(s, change).await;
    }
    let alice = id_token(&issuer, "alice@acme.com");
    let (org, team) = ("?org=acme", "?org=acme&team=support");

    // Alice's runs, one wrong, teach a note in the org and in the team: as the org's admin, she starts learning.
    for (sel, team) in [(org, Value::Null), (team, json!("support"))] {
        for (task, reward) in [
            ("Refund charge ch_1 on order 7 for Ana", -1.0),
            ("Refund charge ch_9 on order 3 for Bo", 1.0),
        ] {
            let text = tool(
                s,
                sel,
                &alice,
                "record_run",
                json!({"task": task, "trace": "looked up the order, refunded it", "outcome": "refunded"}),
            )
            .await;
            let run: Value = serde_json::from_str(&text).unwrap();
            tool(
                s,
                sel,
                &alice,
                "reward_run",
                json!({"run_id": run["run_id"], "reward": reward, "reason": "only the one charge"}),
            )
            .await;
        }
        let (status, body) = post(
            &format!("{s}/admin"),
            &alice,
            &json!({"op": "learn_advice", "org": "acme", "team": team, "min_wrong": 1}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let start = Instant::now();
        while doctor(s, sel, &alice).await["notes"] != 1 {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "no note learned in {sel}"
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    // Neither the org nor the team sets a bar: the server's, 2, and no session has judged the note.
    assert_eq!(bar_and_served(s, org, &alice).await, (json!(2), false));
    assert_eq!(bar_and_served(s, team, &alice).await, (json!(2), false));

    // The org's admin sets 0: the candidate is served outside sessions, in the org and in its team.
    let set = |team: Option<&str>, n: usize| json!({"op": "set_settings", "org": "acme", "team": team, "settings": {"advice_evidence": n}});
    let (status, body) = post(&format!("{s}/admin"), &alice, &set(None, 0)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(bar_and_served(s, org, &alice).await, (json!(0), true));
    assert_eq!(bar_and_served(s, team, &alice).await, (json!(0), true));

    // The team sets its own bar: it wins over the org's there, and the org keeps 0.
    let (status, body) = post(&format!("{s}/admin"), &alice, &set(Some("support"), 4)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(bar_and_served(s, team, &alice).await, (json!(4), false));
    assert_eq!(bar_and_served(s, org, &alice).await, (json!(0), true));

    // As the directory keeps them.
    let (status, body) = post(
        &format!("{s}/admin"),
        ADMIN_KEY,
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let v = &serde_json::from_str::<Value>(&body).unwrap()["view"];
    assert_eq!(v["settings"]["advice_evidence"], 0, "{v:#}");
    assert_eq!(v["team_settings"]["support"]["advice_evidence"], 4, "{v:#}");
}
