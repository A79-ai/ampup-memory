//! Break-glass support sessions through the deployment agent (`memstore agent`), against the stand-in
//! control plane of `deployment_agent` and a stand-in engine that records every request it gets.
//!
//! The support payload is checked like the others: signed by the pinned key as the `support` kind, for
//! this deployment. A command runs once however often it is delivered, and its result is posted until
//! the control plane has it. Only the allowlisted diagnostics run, and only by reading the engine's
//! health, telemetry and metrics: an unknown name (`query`) is refused before the engine hears of it. A
//! command after the session's end is refused. An output never goes out over 64 KB. Against a real
//! `memstore serve`, the session's events land in the engine's own audit (the operator's view), which
//! nothing but the operator's admin key may write.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use memstore::agent::{self, Kind, support};
use memstore::server::{Options, serve_with};
use memstore::{Scope, Store, platform};
use serde_json::{Value, json};

use crate::deployment_agent::{ID, Rig, id, key, rig, serve_raw, sign};

const SESSION: &str = "sup-0123456789abcdef";

fn payload(session: Value) -> Value {
    json!({"deployment": ID, "issued_at": Utc::now().to_rfc3339(), "session": session})
}

fn session(commands: &[(&str, &str)], expires_in: chrono::Duration) -> Value {
    let commands: Vec<Value> = commands
        .iter()
        .map(|(id, d)| json!({"id": id, "diagnostic": d, "requested_by": "support@example.com"}))
        .collect();
    json!({"id": SESSION, "requested_by": "support@example.com", "approved_by": "ann@acme.com",
           "reason": "index looks stuck", "expires_at": (Utc::now() + expires_in).to_rfc3339(),
           "commands": commands})
}

fn check_support(
    k: &ed25519_dalek::SigningKey,
    s: &agent::Signed,
) -> anyhow::Result<support::Support> {
    agent::verify(&k.verifying_key(), Kind::Support, &id(), s, Utc::now())
}

#[test]
fn a_support_payload_the_control_plane_signed_for_us_verifies() {
    let k = key();
    let body = payload(session(
        &[("cmd-00000000000000a1", "health")],
        chrono::Duration::minutes(30),
    ));
    let s = check_support(&k, &sign(&k, "support", ID, &body)).unwrap();
    let sess = s.session.unwrap();
    assert_eq!(sess.id, SESSION);
    assert_eq!(sess.commands[0].diagnostic, "health");
}

#[test]
fn a_tampered_support_payload_is_refused() {
    let k = key();
    let body = payload(session(
        &[("cmd-00000000000000a1", "health")],
        chrono::Duration::minutes(30),
    ));
    let mut s = sign(&k, "support", ID, &body);
    s.payload = s.payload.replace("\"health\"", "\"metrics\"");
    assert!(check_support(&k, &s).is_err());
}

#[test]
fn an_actions_signature_replayed_as_support_is_refused() {
    let k = key();
    let body = payload(session(
        &[("cmd-00000000000000a1", "health")],
        chrono::Duration::minutes(30),
    ));
    assert!(check_support(&k, &sign(&k, "actions", ID, &body)).is_err());
    assert!(check_support(&k, &sign(&k, "desired", ID, &body)).is_err());
}

#[test]
fn a_support_payload_for_another_deployment_is_refused() {
    let k = key();
    let mut other = payload(Value::Null);
    other["deployment"] = json!("dep-other");
    // Signed for the other deployment: the signature doesn't hold for ours.
    assert!(check_support(&k, &sign(&k, "support", "dep-other", &other)).is_err());
    // Signed for ours but naming the other one.
    assert!(check_support(&k, &sign(&k, "support", ID, &other)).is_err());
    // And a stale one.
    let mut stale = payload(Value::Null);
    stale["issued_at"] = json!((Utc::now() - chrono::Duration::minutes(11)).to_rfc3339());
    assert!(check_support(&k, &sign(&k, "support", ID, &stale)).is_err());
}

/// The engine: every request it got, and what it answers on its health, telemetry and metrics endpoints
/// (and on anything else, so a request that should never be made would succeed if it were).
#[derive(Default)]
struct Engine {
    /// Every path asked for, in order.
    seen: Vec<String>,
    metrics: String,
}

fn telemetry_body() -> Value {
    use memstore::telemetry::*;
    let env = |payload| Envelope {
        contract: CONTRACT,
        deployment: DeploymentId::try_from("unenrolled".to_string()).unwrap(),
        sent_at: Utc::now(),
        payload,
    };
    let inventory = Inventory {
        scopes: Scopes {
            orgs: 2,
            teams: 3,
            users: 0,
        },
        episodes: 120,
        facts: 340,
        ..Default::default()
    };
    json!({"would_send": [
        env(Payload::State(State {
            engine_version: EngineVersion::this(),
            directory_event_version: 1,
            platform: Platform::Local,
            uptime_seconds: 60,
            health: Health::Ok,
            conditions: vec![],
            index_lag_seconds: 42,
            index_failures: 3,
        })),
        env(Payload::Inventory(inventory)),
    ]})
}

async fn engine() -> (Arc<Mutex<Engine>>, String) {
    let e = Arc::new(Mutex::new(Engine {
        metrics: "# HELP memstore_key_uses_total Service key uses\n\
                  # TYPE memstore_key_uses_total counter\n\
                  memstore_key_uses_total{org=\"acme\",role=\"read\"} 3\n\
                  memstore_key_uses_total{org=\"globex\",role=\"write\"} 4\n\
                  memstore_index_freshness_lag_seconds 42.5\n\
                  memstore_http_request_seconds_bucket{route=\"/search\",le=\"0.1\"} 9\n\
                  memstore_http_request_seconds_count{route=\"/search\"} 10\n"
            .into(),
        ..Default::default()
    }));
    let state = e.clone();
    let url = serve_raw(Arc::new(move |path, _query, h| {
        let mut e = state.lock().unwrap();
        e.seen.push(path.to_string());
        let admin =
            h.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer msk_engine_admin");
        let json = |status, v: Value| {
            (
                status,
                vec![("content-type".to_string(), "application/json".to_string())],
                v.to_string().into_bytes(),
            )
        };
        match path {
            "/healthz" => json(200, json!({"ok": true})),
            "/telemetry" | "/metrics" if !admin => json(401, json!({"error": "unauthorized"})),
            "/telemetry" => json(200, telemetry_body()),
            "/metrics" => (200, vec![], e.metrics.clone().into_bytes()),
            // Anything else would be answered: only the agent's own allowlist keeps it from asking.
            _ => json(200, json!({"facts": ["a customer's memory"]})),
        }
    }))
    .await;
    (e, url)
}

/// The rig with the stand-in engine and its admin key.
async fn support_rig() -> (Rig, Arc<Mutex<Engine>>, agent::Agent) {
    let mut r = rig().await;
    let (e, url) = engine().await;
    r.cfg.engine_url = Some(url);
    r.cfg.admin_key = Some("msk_engine_admin".into());
    let a = r.agent().await;
    (r, e, a)
}

fn results(r: &Rig) -> Vec<(String, Value)> {
    r.plane.lock().unwrap().support_results.clone()
}

/// The paths the engine was asked for, but for `/admin` (the agent writing the session's events to the
/// engine's audit, which [`a_sessions_events_are_written_to_the_engines_own_audit`] reads).
fn seen(e: &Arc<Mutex<Engine>>) -> Vec<String> {
    e.lock()
        .unwrap()
        .seen
        .iter()
        .filter(|p| *p != "/admin")
        .cloned()
        .collect()
}

fn asked_for(e: &Arc<Mutex<Engine>>, path: &str) -> bool {
    e.lock().unwrap().seen.iter().any(|p| p == path)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_status_delivered_twice_runs_once_and_its_result_is_posted() {
    let (r, e, mut a) = support_rig().await;
    {
        let mut p = r.plane.lock().unwrap();
        p.support = session(
            &[("cmd-00000000000000a1", "index_status")],
            chrono::Duration::minutes(30),
        );
        // The first result is lost on the way: the control plane hands the command out again.
        p.drop_support_results = 1;
    }
    a.tick().await.unwrap();
    assert_eq!(seen(&e), vec!["/telemetry"], "read once");
    assert!(results(&r).is_empty());

    a.tick().await.unwrap();
    // And by an agent that restarted in between.
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert_eq!(seen(&e), vec!["/telemetry"], "run once");
    let got = results(&r);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, "cmd-00000000000000a1");
    assert_eq!(
        got[0].1,
        json!({"outcome": "ok", "output": {
            "index_lag_seconds": 42, "index_failures": 3,
            "scopes": {"orgs": 2, "teams": 3, "users": 0},
            "episodes": 120, "facts": 340,
        }}),
        "counts only"
    );
    assert_eq!(r.plane.lock().unwrap().unsigned, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forged_support_payload_runs_nothing() {
    let (r, e, mut a) = support_rig().await;
    {
        let mut p = r.plane.lock().unwrap();
        p.support = session(
            &[
                ("cmd-00000000000000a1", "health"),
                ("cmd-00000000000000a2", "metrics"),
            ],
            chrono::Duration::minutes(30),
        );
        p.support_forger = Some(key());
    }
    a.tick().await.unwrap();
    a.support_round().await.unwrap_err();
    assert!(e.lock().unwrap().seen.is_empty(), "not even an audit event");
    assert!(results(&r).is_empty());
    assert!(a.state().support.session.is_none());
    assert!(a.state().support.commands.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_diagnostic_is_refused_before_the_engine_hears_of_it() {
    let (r, e, mut a) = support_rig().await;
    r.plane.lock().unwrap().support = session(
        &[
            ("cmd-00000000000000a1", "query"),
            ("cmd-00000000000000a2", "/search"),
            ("cmd-00000000000000a3", "logs"),
            ("cmd-00000000000000a4", "catalog_status"),
        ],
        chrono::Duration::minutes(30),
    );
    a.tick().await.unwrap();
    assert!(seen(&e).is_empty(), "{:?}", seen(&e));
    assert!(!asked_for(&e, "/query") && !asked_for(&e, "/search"));
    let got: std::collections::BTreeMap<String, Value> = results(&r).into_iter().collect();
    assert_eq!(
        got["cmd-00000000000000a1"],
        json!({"outcome": "refused", "code": "unknown_diagnostic"})
    );
    assert_eq!(
        got["cmd-00000000000000a2"],
        json!({"outcome": "refused", "code": "unknown_diagnostic"})
    );
    assert_eq!(
        got["cmd-00000000000000a3"],
        json!({"outcome": "refused", "code": "unsupported"}),
        "no contract-filtered log to ship"
    );
    assert_eq!(
        got["cmd-00000000000000a4"],
        json!({"outcome": "refused", "code": "unsupported"})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_after_the_session_expired_is_refused() {
    let (r, e, mut a) = support_rig().await;
    r.plane.lock().unwrap().support = session(
        &[("cmd-00000000000000a1", "health")],
        chrono::Duration::seconds(-5),
    );
    a.tick().await.unwrap();
    assert!(seen(&e).is_empty(), "{:?}", seen(&e));
    assert_eq!(
        results(&r),
        vec![(
            "cmd-00000000000000a1".to_string(),
            json!({"outcome": "refused", "code": "expired"})
        )]
    );
    assert!(a.state().support.session.as_ref().unwrap().expired);
}

#[tokio::test(flavor = "multi_thread")]
async fn health_telemetry_metrics_and_config_read_only_what_they_may() {
    let (r, e, mut a) = support_rig().await;
    r.kube
        .lock()
        .unwrap()
        .env
        .insert("OPENAI_API_KEY".into(), "sk-the-customers-secret".into());
    r.kube
        .lock()
        .unwrap()
        .env
        .insert("MEMSTORE_EMBED".into(), "openai".into());
    r.plane.lock().unwrap().support = session(
        &[
            ("cmd-00000000000000b1", "health"),
            ("cmd-00000000000000b2", "telemetry"),
            ("cmd-00000000000000b3", "metrics"),
            ("cmd-00000000000000b4", "config"),
        ],
        chrono::Duration::minutes(30),
    );
    a.tick().await.unwrap();
    for p in seen(&e) {
        assert!(support::ENGINE_READS.contains(&p.as_str()), "{p}");
    }
    assert!(
        asked_for(&e, "/admin"),
        "the session's events, to the engine's audit"
    );
    let got: std::collections::BTreeMap<String, Value> = results(&r).into_iter().collect();
    let all = serde_json::to_string(&got).unwrap();
    assert!(!all.contains("sk-the-customers-secret"));
    assert!(
        !all.contains("acme") && !all.contains("globex"),
        "no labels"
    );
    assert!(!all.contains("a customer's memory"));

    let health = &got["cmd-00000000000000b1"];
    assert_eq!(health["outcome"], "ok");
    assert_eq!(
        health["output"]["healthz"],
        json!({"status": 200, "ok": true})
    );
    assert_eq!(health["output"]["state"]["health"], "ok");

    let t = &got["cmd-00000000000000b2"]["output"];
    assert_eq!(t["state"]["index_failures"], 3);
    assert_eq!(t["inventory"]["facts"], 340);

    let m = &got["cmd-00000000000000b3"]["output"]["families"];
    assert_eq!(m["memstore_key_uses_total"], 7.0, "summed over labels");
    assert_eq!(m["memstore_index_freshness_lag_seconds"], 42.5);
    assert_eq!(m["memstore_http_request_seconds_count"], 10.0);
    assert!(m.get("memstore_http_request_seconds_bucket").is_none());

    let c = &got["cmd-00000000000000b4"]["output"];
    assert_eq!(c["platform"], "local");
    let vars = &c["env"]["variables"];
    assert_eq!(vars["OPENAI_API_KEY"], "set");
    assert_eq!(vars["ANTHROPIC_API_KEY"], "unset");
    assert_eq!(vars["MEMSTORE_EMBED"], "openai");
    assert_eq!(vars["MEMSTORE_FLAG_RETIRED"], "1");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_output_over_64kb_is_cut_down_never_posted_whole() {
    let (r, e, mut a) = support_rig().await;
    e.lock().unwrap().metrics = (0..5000)
        .map(|i| format!("memstore_family_with_a_rather_long_name_number_{i:05} {i}\n"))
        .collect();
    r.plane.lock().unwrap().support = session(
        &[("cmd-00000000000000c1", "metrics")],
        chrono::Duration::minutes(30),
    );
    a.tick().await.unwrap();
    let got = results(&r);
    assert_eq!(got.len(), 1);
    let out = &got[0].1["output"];
    assert_eq!(got[0].1["outcome"], "ok");
    assert_eq!(out["truncated"], true);
    let size = serde_json::to_string(out).unwrap().len();
    assert!(size <= support::MAX_OUTPUT, "{size}");
    assert!(out["families"].as_object().unwrap().len() > 100);
    // On its own: a value with no map to cut is not sent at all.
    assert!(support::bound(json!({"blob": "x".repeat(70_000)})).is_none());
    assert!(support::bound(json!({"small": 1})).is_some());
}

// Against a real engine: the session's events in its own audit.

const ADMIN_KEY: &str = "msk_platform_admin_for_support";

fn sha(k: &str) -> String {
    use sha2::Digest;
    memstore::auth::hex(&sha2::Sha256::digest(k.as_bytes()))
}

async fn real_engine(dir: &std::path::Path) -> String {
    let catalog = platform::local(&format!("file://{}", dir.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": sha(ADMIN_KEY), "user": "svc:platform", "admin": true}]);
    let auth = memstore::auth::TokenAuth::new(Some(&keys.to_string()), None).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog),
            token_auth: Some(auth),
            audit_flush: Some(Duration::from_secs(3600)),
            ..Default::default()
        },
    ));
    let url = format!("http://127.0.0.1:{port}");
    let up = Instant::now();
    while reqwest::get(&url).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    url
}

async fn admin(url: &str, bearer: Option<&str>, body: Value) -> (u16, Value) {
    let mut r = reqwest::Client::new()
        .post(format!("{url}/admin"))
        .json(&body);
    if let Some(b) = bearer {
        r = r.bearer_auth(b);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sessions_events_are_written_to_the_engines_own_audit() {
    let dir = tempfile::tempdir().unwrap();
    let url = real_engine(dir.path()).await;
    let mut r = rig().await;
    r.cfg.engine_url = Some(url.clone());
    r.cfg.admin_key = Some(ADMIN_KEY.into());
    let mut a = r.agent().await;
    r.plane.lock().unwrap().support = session(
        &[
            ("cmd-00000000000000d1", "health"),
            ("cmd-00000000000000d2", "query"),
        ],
        chrono::Duration::minutes(30),
    );
    a.tick().await.unwrap();
    let got: std::collections::BTreeMap<String, Value> = results(&r).into_iter().collect();
    assert_eq!(got["cmd-00000000000000d1"]["outcome"], "ok", "{got:?}");
    assert_eq!(
        got["cmd-00000000000000d1"]["output"]["state"]["health"],
        "ok"
    );
    // The control plane closes the session.
    r.plane.lock().unwrap().support = Value::Null;
    a.support_round().await.unwrap();

    let (status, v) = admin(
        &url,
        Some(ADMIN_KEY),
        json!({"op": "audit", "operator": true, "kind": "support"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let events: Vec<Value> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].clone())
        .collect();
    assert_eq!(
        events,
        vec![
            json!({"kind": "support_session", "session": SESSION, "outcome": "open", "by": "support@example.com"}),
            json!({"kind": "support_command", "session": SESSION, "command": "cmd-00000000000000d1",
                   "diagnostic": "health", "outcome": "ok", "by": "support@example.com"}),
            json!({"kind": "support_command", "session": SESSION, "command": "cmd-00000000000000d2",
                   "diagnostic": "other", "outcome": "refused", "code": "unknown_diagnostic",
                   "by": "support@example.com"}),
            json!({"kind": "support_session", "session": SESSION, "outcome": "closed", "by": "support@example.com"}),
        ]
    );
    assert!(
        v["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["org"].is_null())
    );

    // Only the operator's admin key writes them: nobody else, and nothing outside the closed shape.
    let event =
        json!({"kind": "support_session", "session": SESSION, "outcome": "open", "by": "x"});
    let (status, _) = admin(&url, None, json!({"op": "support_event", "event": event})).await;
    assert_eq!(status, 401);
    let (status, _) = admin(
        &url,
        Some("msk_not_a_key"),
        json!({"op": "support_event", "event": event}),
    )
    .await;
    assert_eq!(status, 401);
    let mut extra = event.clone();
    extra["note"] = json!("free text");
    let (status, _) = admin(
        &url,
        Some(ADMIN_KEY),
        json!({"op": "support_event", "event": extra}),
    )
    .await;
    assert_eq!(status, 400);
    let mut bad = event.clone();
    bad["session"] = json!("sup-../../etc");
    let (status, _) = admin(
        &url,
        Some(ADMIN_KEY),
        json!({"op": "support_event", "event": bad}),
    )
    .await;
    assert_eq!(status, 400);
    let (_, v) = admin(
        &url,
        Some(ADMIN_KEY),
        json!({"op": "audit", "operator": true, "kind": "support"}),
    )
    .await;
    assert_eq!(
        v["events"].as_array().unwrap().len(),
        4,
        "none of those written"
    );
}
