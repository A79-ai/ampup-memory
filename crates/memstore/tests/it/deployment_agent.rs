//! The deployment agent (`memstore agent`) against a stand-in control plane and a stand-in Kubernetes
//! API, both in this process: a new generation is rolled out and reported healthy; one that never
//! becomes available, or whose engine isn't healthy, is rolled back and reported so, once; a desired
//! state the control plane didn't sign changes nothing; an action delivered twice runs once. Before
//! those, the checks the agent rests on, on their own: the control plane's signature (kind, id, key,
//! freshness), generations only going forward, upgrade windows across midnight and the week's end, and
//! the action allowlist. Outside its windows a generation waits, unless the customer's admin installed it now.
//!
//! An image runs only with a cosign signature by the pinned key for exactly its digest, read from a
//! stand-in registry in this process too: on their own, a signature (DER or raw) for the digest
//! verifies, and another key's, a payload for another digest or of another type, a blob that isn't the
//! one its descriptor names, and no signature at all don't. Through the agent, a signed image is rolled
//! out, an unsigned or forged one is never patched in and is reported failed once, and with no key
//! pinned (and no opt-in) nothing is applied while actions still run.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use bytes::Bytes;
use chrono::{TimeZone, Utc};
use ed25519_dalek::{Signer, SigningKey};
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response};
use memstore::agent::{
    self, Action, Agent, Config, Desired, Kind, Signed, Window, in_window, parse_action,
    should_apply,
};
use memstore::cosign::{self, Refusal, Registry, RegistryAuth};
use memstore::telemetry::DeploymentId;
use serde_json::{Value, json};

pub(crate) const ID: &str = "dep-0123456789abcdef";
const REPO: &str = "us-docker.pkg.dev/acme/memstore/engine";
const OLD: &str = "us-docker.pkg.dev/acme/memstore/engine:1.0.0@sha256:1111111111111111111111111111111111111111111111111111111111111111";
const DIGEST: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

pub(crate) fn id() -> DeploymentId {
    DeploymentId::try_from(ID.to_string()).unwrap()
}

pub(crate) fn key() -> SigningKey {
    SigningKey::generate(&mut rand::rngs::OsRng)
}

/// What the control plane sends: `body` as a JSON string, signed as `kind` for `for_id`.
pub(crate) fn sign(k: &SigningKey, kind: &str, for_id: &str, body: &Value) -> Signed {
    let payload = body.to_string();
    let sig = k.sign(format!("memstore-{kind}\n{for_id}\n{payload}").as_bytes());
    Signed {
        payload,
        signature: B64.encode(sig.to_bytes()),
    }
}

fn desired(generation: u64, tag: &str) -> Value {
    json!({
        "deployment": ID,
        "issued_at": Utc::now().to_rfc3339(),
        "generation": generation,
        "image": {"tag": tag, "digest": DIGEST},
        "flags": {"new_ranker": true, "old_path": false},
        "policy": {"pinned": false, "windows": [], "actions_enabled": true},
    })
}

fn check(k: &SigningKey, kind: Kind, s: &Signed) -> anyhow::Result<Desired> {
    agent::verify(&k.verifying_key(), kind, &id(), s, Utc::now())
}

#[test]
fn a_desired_state_the_control_plane_signed_for_us_verifies() {
    let k = key();
    let d = check(
        &k,
        Kind::Desired,
        &sign(&k, "desired", ID, &desired(3, "1.2.0")),
    )
    .unwrap();
    assert_eq!(d.generation, 3);
    assert_eq!(d.image.unwrap().digest, DIGEST);
}

#[test]
fn a_tampered_payload_is_refused() {
    let k = key();
    let mut s = sign(&k, "desired", ID, &desired(3, "1.2.0"));
    s.payload = s.payload.replace("1.2.0", "6.6.6");
    assert!(check(&k, Kind::Desired, &s).is_err());
}

#[test]
fn a_payload_for_another_deployment_is_refused() {
    let k = key();
    // Signed for the other deployment: the signature doesn't hold for ours.
    let mut other = desired(3, "1.2.0");
    other["deployment"] = json!("dep-other");
    assert!(check(&k, Kind::Desired, &sign(&k, "desired", "dep-other", &other)).is_err());
    // Signed for ours but naming the other one.
    assert!(check(&k, Kind::Desired, &sign(&k, "desired", ID, &other)).is_err());
}

#[test]
fn a_payload_signed_as_the_other_kind_is_refused() {
    let k = key();
    let s = sign(&k, "actions", ID, &desired(3, "1.2.0"));
    assert!(check(&k, Kind::Desired, &s).is_err());
}

#[test]
fn a_payload_signed_by_another_key_is_refused() {
    let s = sign(&key(), "desired", ID, &desired(3, "1.2.0"));
    assert!(check(&key(), Kind::Desired, &s).is_err());
}

#[test]
fn a_stale_or_future_payload_is_refused() {
    let k = key();
    for minutes in [-11, 11] {
        let mut d = desired(3, "1.2.0");
        d["issued_at"] = json!((Utc::now() + chrono::Duration::minutes(minutes)).to_rfc3339());
        assert!(
            check(&k, Kind::Desired, &sign(&k, "desired", ID, &d)).is_err(),
            "{minutes} minutes"
        );
    }
    let mut d = desired(3, "1.2.0");
    d["issued_at"] = json!((Utc::now() - chrono::Duration::minutes(9)).to_rfc3339());
    assert!(check(&k, Kind::Desired, &sign(&k, "desired", ID, &d)).is_ok());
}

#[test]
fn generations_only_go_forward() {
    assert!(should_apply(0, 1));
    assert!(should_apply(4, 5));
    assert!(
        !should_apply(5, 5),
        "the generation acted on is never acted on again"
    );
    assert!(!should_apply(5, 4), "nor one older");
    assert!(!should_apply(5, 0));
}

fn window(days: &[u8], start: &str, hours: u32) -> Window {
    serde_json::from_value(json!({"days": days, "start": start, "hours": hours})).unwrap()
}

/// 2026-10-18 is a Sunday.
fn at(day: u32, h: u32, m: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, day, h, m, 0).unwrap()
}

#[test]
fn no_window_means_any_time() {
    assert!(in_window(&[], at(18, 3, 0)));
}

#[test]
fn a_window_holds_from_its_start_for_its_hours_on_its_days() {
    let w = [window(&[1, 3], "09:00", 4)]; // Monday and Wednesday, 09:00 to 13:00
    assert!(in_window(&w, at(19, 9, 0)));
    assert!(in_window(&w, at(21, 12, 59)));
    assert!(!in_window(&w, at(19, 13, 0)));
    assert!(!in_window(&w, at(19, 8, 59)));
    assert!(!in_window(&w, at(20, 10, 0)), "not Tuesday");
}

#[test]
fn a_window_runs_past_midnight_into_the_next_day() {
    let w = [window(&[1], "22:00", 4)]; // Monday 22:00 to Tuesday 02:00
    assert!(in_window(&w, at(19, 23, 30)));
    assert!(in_window(&w, at(20, 1, 59)));
    assert!(!in_window(&w, at(20, 2, 0)));
    assert!(!in_window(&w, at(18, 23, 0)), "not Sunday night");
}

#[test]
fn a_saturday_window_runs_on_into_sunday() {
    let w = [window(&[6], "23:00", 3)]; // Saturday 23:00 to Sunday 02:00
    assert!(in_window(&w, at(17, 23, 15)));
    assert!(in_window(&w, at(18, 1, 30)));
    assert!(!in_window(&w, at(18, 2, 0)));
    assert!(!in_window(&w, at(17, 22, 59)));
    // And a Sunday window doesn't hold late on Saturday.
    assert!(!in_window(&[window(&[0], "00:00", 2)], at(17, 23, 59)));
    assert!(in_window(&[window(&[0], "00:00", 24)], at(18, 23, 59)));
}

#[test]
fn only_the_allowlisted_actions_with_their_own_arguments_parse() {
    assert_eq!(parse_action("restart", &json!({})), Ok(Action::Restart));
    assert_eq!(parse_action("restart", &Value::Null), Ok(Action::Restart));
    assert_eq!(
        parse_action("drain_spool", &json!({})),
        Ok(Action::DrainSpool)
    );
    assert_eq!(
        parse_action("clear_spool", &json!({})),
        Ok(Action::ClearSpool)
    );
    assert_eq!(
        parse_action("rotate_key", &json!({})),
        Ok(Action::RotateKey)
    );
    assert_eq!(
        parse_action("diagnostics", &json!({})),
        Ok(Action::Diagnostics)
    );
    assert_eq!(
        parse_action("reindex", &json!({"scope": "team:acme/sales"})),
        Err("bad_args"),
        "a / isn't in a scope the control plane sends"
    );
    assert_eq!(
        parse_action("reindex", &json!({"scope": "org:acme"})),
        Ok(Action::Reindex {
            scope: "org:acme".into()
        })
    );
    assert_eq!(
        parse_action("shell", &json!({"cmd": "ls"})),
        Err("unknown_kind")
    );
    assert_eq!(parse_action("Restart", &json!({})), Err("unknown_kind"));
    assert_eq!(
        parse_action("restart", &json!({"force": true})),
        Err("bad_args")
    );
    assert_eq!(parse_action("diagnostics", &json!([])), Err("bad_args"));
    assert_eq!(parse_action("reindex", &json!({})), Err("bad_args"));
    assert_eq!(
        parse_action("reindex", &json!({"scope": "org:acme", "all": true})),
        Err("bad_args")
    );
    assert_eq!(
        parse_action("reindex", &json!({"scope": 7})),
        Err("bad_args")
    );
    assert_eq!(
        parse_action("reindex", &json!({"scope": "org:acme; rm -rf /"})),
        Err("bad_args")
    );
}

// The stand-ins.

pub(crate) type Handler =
    dyn Fn(&str, &str, &hyper::HeaderMap, &[u8]) -> (u16, Value) + Send + Sync;

/// `handler` on a port of its own, bound before it is handed out.
pub(crate) async fn serve(handler: Arc<Handler>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((conn, _)) = listener.accept().await else {
                continue;
            };
            let h = handler.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                    let h = h.clone();
                    async move {
                        let (parts, b) = req.into_parts();
                        let body = b.collect().await?.to_bytes();
                        let method = parts.method.to_string();
                        let path = parts.uri.path().to_string();
                        let headers = parts.headers;
                        let (status, v) = h(&method, &path, &headers, &body);
                        Ok::<_, hyper::Error>(
                            Response::builder()
                                .status(status)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(v.to_string())))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    url
}

/// The control plane: what it signs and hands out, and what the agent told it.
pub(crate) struct Plane {
    pub(crate) signer: SigningKey,
    /// Signs desired states with this key instead (a forgery).
    pub(crate) forger: Option<SigningKey>,
    pub(crate) deployment_key: String,
    pub(crate) desired: Value,
    pub(crate) actions: Vec<Value>,
    pub(crate) statuses: Vec<Value>,
    pub(crate) results: Vec<(String, Value)>,
    /// Result posts to answer 500 before taking one.
    pub(crate) drop_results: usize,
    /// Requests whose signature didn't verify.
    pub(crate) unsigned: usize,
    /// `GET /v1/support`'s session (null: none open).
    pub(crate) support: Value,
    /// Signs the support payload with this key instead (a forgery).
    pub(crate) support_forger: Option<SigningKey>,
    /// Support results taken, by command id.
    pub(crate) support_results: Vec<(String, Value)>,
    /// Support result posts to answer 500 before taking one.
    pub(crate) drop_support_results: usize,
    /// Keys taken by `POST /v1/rotate`.
    pub(crate) rotations: usize,
    /// Rotations to take and then answer 500 (the answer lost on the way).
    pub(crate) lose_rotate_answers: usize,
    /// What the agent said it can do, each time.
    pub(crate) capabilities: Vec<Value>,
    /// Answer 503 to everything.
    pub(crate) down: bool,
}

fn plane_handler(p: Arc<Mutex<Plane>>) -> Arc<Handler> {
    Arc::new(move |method, path, h, body| {
        let mut p = p.lock().unwrap();
        if p.down {
            return (503, json!({"error": "down"}));
        }
        let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("");
        let ok = memstore::deployment::verify(
            &id(),
            &p.deployment_key,
            method,
            path,
            get("x-memstore-timestamp"),
            get("x-memstore-signature"),
            body,
            Utc::now().timestamp(),
        )
        .is_ok()
            && get("x-memstore-deployment") == ID;
        if !ok {
            p.unsigned += 1;
            return (401, json!({"error": "unauthorized"}));
        }
        let v: Value = serde_json::from_slice(body).unwrap_or_default();
        match (method, path) {
            ("GET", "/v1/whoami") => (
                200,
                json!({"deployment": ID, "org": "acme",
                       "control_plane_key": B64.encode(p.signer.verifying_key().to_bytes())}),
            ),
            ("GET", "/v1/desired") => {
                let mut d = p.desired.clone();
                d["issued_at"] = json!(Utc::now().to_rfc3339());
                let k = p.forger.as_ref().unwrap_or(&p.signer);
                (
                    200,
                    serde_json::to_value(sign(k, "desired", ID, &d)).unwrap(),
                )
            }
            ("POST", "/v1/rotate") => {
                let key = v["public_key"].as_str().unwrap().to_string();
                memstore::deployment::check_possession(
                    &key,
                    &memstore::deployment::possession_text("rotate", ID),
                    v["proof"].as_str().unwrap(),
                )
                .unwrap();
                p.deployment_key = key;
                p.rotations += 1;
                if p.lose_rotate_answers > 0 {
                    p.lose_rotate_answers -= 1;
                    return (500, json!({"error": "down"}));
                }
                (200, json!({"deployment": ID}))
            }
            ("POST", "/v1/capabilities") => {
                p.capabilities.push(v["capabilities"].clone());
                (200, json!({"deployment": ID}))
            }
            ("POST", "/v1/desired/status") => {
                p.statuses.push(v);
                (200, json!({"recorded": true}))
            }
            ("GET", "/v1/actions") => {
                let body = json!({"deployment": ID, "issued_at": Utc::now().to_rfc3339(),
                                  "actions": p.actions});
                (
                    200,
                    serde_json::to_value(sign(&p.signer, "actions", ID, &body)).unwrap(),
                )
            }
            ("POST", r) if r.starts_with("/v1/actions/") && r.ends_with("/result") => {
                if p.drop_results > 0 {
                    p.drop_results -= 1;
                    return (500, json!({"error": "down"}));
                }
                let aid = r
                    .trim_start_matches("/v1/actions/")
                    .trim_end_matches("/result")
                    .to_string();
                // An action stays handed out until its result is in.
                let before = p.actions.len();
                p.actions.retain(|a| a["id"] != aid.as_str());
                if p.actions.len() == before {
                    return (404, json!({"error": "no such unfinished action"}));
                }
                p.results.push((aid, v));
                (200, json!({"recorded": true}))
            }
            ("GET", "/v1/support") => {
                let body = json!({"deployment": ID, "issued_at": Utc::now().to_rfc3339(),
                                  "session": p.support});
                let k = p.support_forger.as_ref().unwrap_or(&p.signer);
                (
                    200,
                    serde_json::to_value(sign(k, "support", ID, &body)).unwrap(),
                )
            }
            ("POST", r) if r.starts_with("/v1/support/") && r.ends_with("/result") => {
                if p.drop_support_results > 0 {
                    p.drop_support_results -= 1;
                    return (500, json!({"error": "down"}));
                }
                let cid = r
                    .trim_start_matches("/v1/support/")
                    .trim_end_matches("/result")
                    .to_string();
                // A command stays handed out until its result is in.
                let Some(cmds) = p.support["commands"].as_array_mut() else {
                    return (404, json!({"error": "no such unanswered command"}));
                };
                let before = cmds.len();
                cmds.retain(|c| c["id"] != cid.as_str());
                if cmds.len() == before {
                    return (404, json!({"error": "no such unanswered command"}));
                }
                p.support_results.push((cid, v));
                (200, json!({"recorded": true}))
            }
            _ => (404, json!({"error": "not found"})),
        }
    })
}

/// The Kubernetes API, with one Deployment of two replicas and its health endpoint.
#[derive(Default)]
pub(crate) struct Kube {
    pub(crate) image: String,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) generation: i64,
    /// Images whose pods never become available.
    pub(crate) never_available: HashSet<String>,
    /// Images whose engine answers unhealthy.
    pub(crate) unhealthy: HashSet<String>,
    /// Every image a patch set, in order.
    pub(crate) images: Vec<String>,
    pub(crate) restarts: usize,
    pub(crate) wrong_content_type: usize,
    /// The Secret `memstore-deployment`'s data, base64 as the API keeps it.
    pub(crate) secret: BTreeMap<String, String>,
    /// Patches of the Secret that change something (not one that writes what it holds, to tell it may be written).
    pub(crate) secret_writes: usize,
    /// Patches that change something to answer 500 before taking one.
    pub(crate) fail_secret_writes: usize,
    /// The agent may not write the Secret (403).
    pub(crate) secret_forbidden: bool,
    /// The engine runs an image from before it read the key file (its `/healthz` doesn't say it does).
    pub(crate) old_engine: bool,
}

fn kube_handler(k: Arc<Mutex<Kube>>) -> Arc<Handler> {
    Arc::new(move |method, path, h, body| {
        let mut k = k.lock().unwrap();
        if path == "/healthz" {
            return if k.unhealthy.contains(&k.image) {
                (503, json!({"ok": false}))
            } else if k.old_engine {
                (200, json!({"ok": true}))
            } else {
                (200, json!({"ok": true, "deployment_key_file": true}))
            };
        }
        if path == "/api/v1/namespaces/engine/secrets/memstore-deployment" {
            if method != "PATCH"
                || h.get("content-type").and_then(|v| v.to_str().ok())
                    != Some("application/merge-patch+json")
            {
                return (405, json!({}));
            }
            if k.secret_forbidden {
                return (403, json!({"kind": "Status", "code": 403}));
            }
            let p: Value = serde_json::from_slice(body).unwrap();
            if let Some(data) = p["data"].as_object() {
                // As the stack's admission policy has it: only deployment.key, holding a key.
                for (n, v) in data {
                    let key = v
                        .as_str()
                        .and_then(|v| B64.decode(v).ok())
                        .and_then(|k| String::from_utf8(k).ok());
                    let is_key = key
                        .and_then(|k| B64.decode(k).ok())
                        .is_some_and(|b| b.len() == 32);
                    if n != "deployment.key" || !is_key {
                        return (422, json!({"kind": "Status", "code": 422}));
                    }
                }
                let changes = data
                    .iter()
                    .any(|(n, v)| k.secret.get(n).map(String::as_str) != v.as_str());
                if changes {
                    if k.fail_secret_writes > 0 {
                        k.fail_secret_writes -= 1;
                        return (500, json!({}));
                    }
                    k.secret_writes += 1;
                }
                for (n, v) in data {
                    k.secret.insert(n.clone(), v.as_str().unwrap().into());
                }
            }
            return (200, json!({"kind": "Secret"}));
        }
        if path != "/apis/apps/v1/namespaces/engine/deployments/memstore" {
            return (404, json!({"kind": "Status", "code": 404}));
        }
        if method == "PATCH" {
            if h.get("content-type").and_then(|v| v.to_str().ok())
                != Some("application/strategic-merge-patch+json")
            {
                k.wrong_content_type += 1;
                return (415, json!({}));
            }
            let p: Value = serde_json::from_slice(body).unwrap();
            if p["spec"]["template"]["metadata"]["annotations"]["kubectl.kubernetes.io/restartedAt"]
                .is_string()
            {
                k.restarts += 1;
            }
            for c in p["spec"]["template"]["spec"]["containers"]
                .as_array()
                .into_iter()
                .flatten()
            {
                assert_eq!(
                    c["name"], "memstore",
                    "only the engine's container is patched"
                );
                if let Some(i) = c["image"].as_str() {
                    k.image = i.into();
                    k.images.push(i.into());
                }
                for e in c["env"].as_array().into_iter().flatten() {
                    let n = e["name"].as_str().unwrap().to_string();
                    if e["$patch"] == "delete" {
                        k.env.remove(&n);
                    } else {
                        k.env.insert(n, e["value"].as_str().unwrap().into());
                    }
                }
            }
            k.generation += 1;
        }
        let up = !k.never_available.contains(&k.image);
        let env: Vec<Value> = k
            .env
            .iter()
            .map(|(n, v)| json!({"name": n, "value": v}))
            .collect();
        (
            200,
            json!({
                "metadata": {"name": "memstore", "namespace": "engine", "generation": k.generation},
                "spec": {"replicas": 2, "template": {"spec": {"containers": [
                    {"name": "memstore", "image": k.image, "env": env},
                    {"name": "proxy", "image": "envoy:1"}]}}},
                "status": {"observedGeneration": k.generation, "replicas": if up { 2 } else { 3 },
                           "updatedReplicas": if up { 2 } else { 1 },
                           "availableReplicas": if up { 2 } else { 0 }},
            }),
        )
    })
}

pub(crate) struct Rig {
    pub(crate) plane: Arc<Mutex<Plane>>,
    pub(crate) kube: Arc<Mutex<Kube>>,
    registry: Arc<Mutex<Reg>>,
    /// The image signing key; its public half is pinned in the agent's settings.
    cosign: p256::ecdsa::SigningKey,
    cosign_pem: std::path::PathBuf,
    registry_url: String,
    pub(crate) cfg: Config,
    kube_url: String,
    _dir: tempfile::TempDir,
}

/// An enrolled deployment (its credential pinning the control plane's key), the two stand-ins, and the
/// agent's settings with short waits.
pub(crate) async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let signer = key();
    let (secret, public) = memstore::deployment::new_key();
    let plane = Arc::new(Mutex::new(Plane {
        signer: signer.clone(),
        forger: None,
        deployment_key: public,
        desired: json!({"deployment": ID, "generation": 0, "image": null, "flags": {},
                        "policy": {"pinned": false, "windows": [], "actions_enabled": true}}),
        actions: vec![],
        statuses: vec![],
        results: vec![],
        drop_results: 0,
        unsigned: 0,
        support: Value::Null,
        support_forger: None,
        support_results: vec![],
        drop_support_results: 0,
        rotations: 0,
        lose_rotate_answers: 0,
        capabilities: vec![],
        down: false,
    }));
    let kube = Arc::new(Mutex::new(Kube {
        image: OLD.into(),
        env: BTreeMap::from([("MEMSTORE_FLAG_RETIRED".into(), "1".into())]),
        generation: 7,
        ..Default::default()
    }));
    let cp = serve(plane_handler(plane.clone())).await;
    let kube_url = serve(kube_handler(kube.clone())).await;
    // Every image the control plane names in these tests is signed, unless a test takes it away.
    let signing = cosign_key();
    let registry = Arc::new(Mutex::new(Reg::default()));
    publish(
        &registry,
        DIGEST,
        vec![signed_layer(&signing, DIGEST, Encoding::Der)],
    );
    let registry_url = serve_raw(registry_handler(registry.clone())).await;
    let cosign_pem = dir.path().join("cosign.pub");
    std::fs::write(&cosign_pem, pem_of(&signing)).unwrap();
    let credential = dir.path().join("deployment.json");
    write_credential(
        &credential,
        &cp,
        &secret,
        &B64.encode(signer.verifying_key().to_bytes()),
    );
    let cfg = Config {
        state: Config::default_state(&credential, None),
        credential,
        credential_secret: None,
        telemetry_mirror: None,
        control_plane_key: None,
        trust_on_first_use: false,
        image_repository: REPO.into(),
        embed_providers: vec!["openrouter".into(), "openai".into()],
        health_url: format!("{kube_url}/healthz"),
        health_token: None,
        poll: Duration::from_secs(30),
        rollout_timeout: Duration::from_millis(800),
        health_timeout: Duration::from_millis(300),
        check_every: Duration::from_millis(50),
        cosign_key: Some(cosign::PublicKey::from_pem(&pem_of(&signing)).unwrap()),
        allow_unsigned_images: false,
        drift_mode: memstore::agent::DriftMode::default(),
        registry_auth: Some(RegistryAuth::None),
        registry_api: Some(registry_url.clone()),
        metadata_host: None,
        signature_repository: None,
        engine_url: None,
        admin_key: None,
        support_poll: Duration::from_secs(5),
    };
    Rig {
        plane,
        kube,
        registry,
        cosign: signing,
        cosign_pem,
        registry_url,
        cfg,
        kube_url,
        _dir: dir,
    }
}

fn write_credential(path: &Path, cp: &str, secret: &str, cp_key: &str) {
    let mut c = json!({"control_plane": cp, "deployment": ID, "secret_key": secret});
    if !cp_key.is_empty() {
        c["control_plane_key"] = json!(cp_key);
    }
    std::fs::write(path, c.to_string()).unwrap();
}

/// The SHA-256 of a base64 key's bytes, hex: what the agent logs for an operator to compare.
fn fingerprint(b64: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(B64.decode(b64).unwrap())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Rig {
    /// A credential beside the rig's, for the same deployment, pinning `cp_key` (none: empty).
    fn credential(&self, name: &str, cp_key: &str) -> std::path::PathBuf {
        let cred: Value =
            serde_json::from_str(&std::fs::read_to_string(&self.cfg.credential).unwrap()).unwrap();
        let path = self._dir.path().join(name);
        write_credential(
            &path,
            cred["control_plane"].as_str().unwrap(),
            cred["secret_key"].as_str().unwrap(),
            cp_key,
        );
        path
    }

    fn signer_key(&self) -> String {
        B64.encode(self.plane.lock().unwrap().signer.verifying_key().to_bytes())
    }

    /// One round of the real `memstore agent`, with `credential`, its own state, and `env`: whether it
    /// succeeded, and what it said on stderr.
    async fn agent_bin(
        &self,
        credential: &Path,
        state: &str,
        env: &[(&str, &str)],
    ) -> (bool, String) {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_ampup-memory"));
        cmd.args(["agent", "--once", "--credential"])
            .arg(credential)
            .arg("--state")
            .arg(self._dir.path().join(state))
            .args([
                "--image-repository",
                REPO,
                "--namespace",
                "engine",
                "--health-url",
                &self.cfg.health_url,
            ])
            .env("MEMSTORE_AGENT_KUBE_API", &self.kube_url)
            .env("MEMSTORE_AGENT_REGISTRY_URL", &self.registry_url)
            .env("MEMSTORE_AGENT_REGISTRY_AUTH", "none");
        for k in [
            "MEMSTORE_AGENT_COSIGN_KEY",
            "MEMSTORE_AGENT_ALLOW_UNSIGNED",
            "MEMSTORE_AGENT_SIGNATURE_REPOSITORY",
            "GCE_METADATA_HOST",
            "MEMSTORE_CONTROL_PLANE_KEY",
            "MEMSTORE_AGENT_TOFU",
            "MEMSTORE_DEPLOYMENT_CREDENTIAL",
            "MEMSTORE_TELEMETRY_MIRROR",
            "MEMSTORE_AGENT_STATE",
        ] {
            cmd.env_remove(k);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    pub(crate) async fn agent(&self) -> Agent {
        let target = agent::Kubernetes::at(
            &self.kube_url,
            None,
            None,
            "engine".into(),
            "memstore".into(),
            "memstore".into(),
        )
        .unwrap();
        Agent::start(self.cfg.clone(), Box::new(target))
            .await
            .unwrap()
    }

    fn phases(&self) -> Vec<(u64, String, Option<String>)> {
        self.plane
            .lock()
            .unwrap()
            .statuses
            .iter()
            .map(|s| {
                (
                    s["generation"].as_u64().unwrap(),
                    s["phase"].as_str().unwrap().to_string(),
                    s["code"].as_str().map(String::from),
                )
            })
            .collect()
    }
}

fn phase(g: u64, p: &str, code: Option<&str>) -> (u64, String, Option<String>) {
    (g, p.into(), code.map(String::from))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_generation_is_rolled_out_and_reported_healthy() {
    let r = rig().await;
    r.plane.lock().unwrap().desired = desired(1, "1.2.0");
    let mut a = r.agent().await;
    a.tick().await.unwrap();

    let want = format!("{REPO}:1.2.0@{DIGEST}");
    {
        let k = r.kube.lock().unwrap();
        assert_eq!(
            k.images,
            vec![want.clone()],
            "one patch, to repo:tag@digest"
        );
        assert_eq!(k.image, want);
        assert_eq!(
            k.env,
            BTreeMap::from([
                ("MEMSTORE_FLAG_NEW_RANKER".into(), "1".into()),
                ("MEMSTORE_FLAG_OLD_PATH".into(), "0".into()),
            ]),
            "the flags in the same patch, and a flag no longer named removed"
        );
        assert_eq!(k.wrong_content_type, 0);
    }
    assert_eq!(
        r.phases(),
        vec![phase(1, "applying", None), phase(1, "healthy", None)]
    );
    assert_eq!(r.plane.lock().unwrap().statuses[1]["version"], "1.2.0");
    assert_eq!(a.state().generation, 1);

    // The next round says healthy again and changes nothing.
    a.tick().await.unwrap();
    assert_eq!(r.kube.lock().unwrap().images.len(), 1);
    assert_eq!(r.phases().last(), Some(&phase(1, "healthy", None)));

    // A restarted agent remembers it applied generation 1, and never goes back to an older one.
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert_eq!(r.kube.lock().unwrap().images.len(), 1);
    r.plane.lock().unwrap().desired = desired(2, "1.3.0");
    a.tick().await.unwrap();
    assert_eq!(r.kube.lock().unwrap().images.len(), 2);
    let n = r.phases().len();
    r.plane.lock().unwrap().desired = desired(1, "1.2.0");
    a.tick().await.unwrap();
    assert_eq!(
        r.kube.lock().unwrap().image,
        format!("{REPO}:1.3.0@{DIGEST}"),
        "an older generation isn't applied"
    );
    assert_eq!(r.phases().len(), n, "nor reported");
    assert_eq!(r.plane.lock().unwrap().unsigned, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_embeddings_the_control_plane_names_are_set_kept_and_rolled_back_with_the_image() {
    let r = rig().await;
    let embed = |vars: &[(&str, &str)]| -> BTreeMap<String, String> {
        vars.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .chain([
                ("MEMSTORE_FLAG_NEW_RANKER".into(), "1".into()),
                ("MEMSTORE_FLAG_OLD_PATH".into(), "0".into()),
            ])
            .collect()
    };
    let mut d = desired(1, "1.2.0");
    d["embedding"] =
        json!({"provider": "openrouter", "model": "openai/text-embedding-3-small", "dims": 512});
    r.plane.lock().unwrap().desired = d;
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert_eq!(
        r.kube.lock().unwrap().env,
        embed(&[
            ("MEMSTORE_EMBED", "openrouter"),
            ("MEMSTORE_EMBED_MODEL", "openai/text-embedding-3-small"),
            ("MEMSTORE_EMBED_DIMS", "512"),
        ]),
        "set in the same patch as the image and flags"
    );

    // A generation that doesn't name them leaves them as they are.
    r.plane.lock().unwrap().desired = desired(2, "1.3.0");
    a.tick().await.unwrap();
    assert_eq!(
        r.kube.lock().unwrap().env["MEMSTORE_EMBED_MODEL"],
        "openai/text-embedding-3-small"
    );

    // A backend alone: the model and width go back to its defaults.
    let mut d = desired(3, "1.4.0");
    d["embedding"] = json!({"provider": "openai"});
    r.plane.lock().unwrap().desired = d;
    a.tick().await.unwrap();
    assert_eq!(
        r.kube.lock().unwrap().env,
        embed(&[("MEMSTORE_EMBED", "openai")])
    );

    // One the engine has no use for changes nothing and says why.
    for (g, bad) in [
        (4, json!({"provider": "cohere"})),
        (5, json!({"provider": "openai", "model": "a b"})),
        (6, json!({"provider": "openai", "dims": 0})),
        (7, json!({"provider": "openai", "url": "https://elsewhere"})),
    ] {
        let mut d = desired(g, "1.5.0");
        d["embedding"] = bad;
        r.plane.lock().unwrap().desired = d;
        a.tick().await.unwrap();
        assert_eq!(
            r.phases().last(),
            Some(&phase(g, "failed", Some("bad_embedding")))
        );
        assert_eq!(r.kube.lock().unwrap().images.len(), 3);
    }

    // Nor does a backend the operator didn't allow the control plane to choose.
    let mut d = desired(8, "1.5.0");
    d["embedding"] = json!({"provider": "local"});
    r.plane.lock().unwrap().desired = d;
    a.tick().await.unwrap();
    assert_eq!(
        r.phases().last(),
        Some(&phase(8, "failed", Some("embedding_not_allowed")))
    );
    assert_eq!(r.kube.lock().unwrap().images.len(), 3);

    // A rollout that fails takes the embeddings back with the image.
    let want = format!("{REPO}:2.0.0@{DIGEST}");
    r.kube.lock().unwrap().never_available.insert(want.clone());
    let mut d = desired(9, "2.0.0");
    d["embedding"] = json!({"provider": "openrouter"});
    r.plane.lock().unwrap().desired = d;
    a.tick().await.unwrap();
    assert_eq!(
        r.phases().last(),
        Some(&phase(9, "rolled_back", Some("rollout_timeout")))
    );
    assert_eq!(
        r.kube.lock().unwrap().env,
        embed(&[("MEMSTORE_EMBED", "openai")])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollout_that_never_becomes_available_is_rolled_back_once() {
    let r = rig().await;
    let want = format!("{REPO}:2.0.0@{DIGEST}");
    r.kube.lock().unwrap().never_available.insert(want.clone());
    r.plane.lock().unwrap().desired = desired(4, "2.0.0");
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    {
        let k = r.kube.lock().unwrap();
        assert_eq!(k.images, vec![want.clone(), OLD.to_string()], "rolled back");
        assert_eq!(
            k.env,
            BTreeMap::from([("MEMSTORE_FLAG_RETIRED".into(), "1".into())]),
            "with the flags it had"
        );
    }
    assert_eq!(
        r.phases(),
        vec![
            phase(4, "applying", None),
            phase(4, "applying", Some("rollback_in_progress")),
            phase(4, "rolled_back", Some("rollout_timeout"))
        ]
    );
    // Not tried again: the next round only says so again.
    a.tick().await.unwrap();
    assert_eq!(r.kube.lock().unwrap().images.len(), 2);
    assert_eq!(
        r.phases().last(),
        Some(&phase(4, "rolled_back", Some("rollout_timeout")))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unhealthy_engine_after_a_rollout_is_rolled_back() {
    let r = rig().await;
    let want = format!("{REPO}:2.1.0@{DIGEST}");
    r.kube.lock().unwrap().unhealthy.insert(want.clone());
    r.plane.lock().unwrap().desired = desired(5, "2.1.0");
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert_eq!(r.kube.lock().unwrap().images, vec![want, OLD.to_string()]);
    assert_eq!(
        r.phases(),
        vec![
            phase(5, "applying", None),
            phase(5, "applying", Some("rollback_in_progress")),
            phase(5, "rolled_back", Some("health_failed"))
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_desired_state_the_control_plane_did_not_sign_changes_nothing() {
    let r = rig().await;
    {
        let mut p = r.plane.lock().unwrap();
        p.desired = desired(9, "6.6.6");
        p.forger = Some(key());
    }
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert!(r.kube.lock().unwrap().images.is_empty(), "no patch");
    assert!(r.phases().is_empty(), "nothing reported for it");
    assert_eq!(a.state().generation, 0);

    // A control plane whose key isn't the pinned one isn't worked with at all.
    let other = key();
    let cred: Value =
        serde_json::from_str(&std::fs::read_to_string(&r.cfg.credential).unwrap()).unwrap();
    let mut cfg = r.cfg.clone();
    cfg.credential = r._dir.path().join("other.json");
    write_credential(
        &cfg.credential,
        cred["control_plane"].as_str().unwrap(),
        cred["secret_key"].as_str().unwrap(),
        &B64.encode(other.verifying_key().to_bytes()),
    );
    let target = agent::Kubernetes::at(
        &r.kube_url,
        None,
        None,
        "engine".into(),
        "memstore".into(),
        "memstore".into(),
    )
    .unwrap();
    assert!(Agent::start(cfg, Box::new(target)).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_action_delivered_twice_runs_once_and_its_result_is_posted() {
    let r = rig().await;
    let expires = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();
    {
        let mut p = r.plane.lock().unwrap();
        p.actions = vec![
            json!({"id": "act-00000000000000aa", "kind": "restart", "args": {}, "expires_at": expires}),
            json!({"id": "act-00000000000000bb", "kind": "shell", "args": {"cmd": "id"}, "expires_at": expires}),
            json!({"id": "act-00000000000000cc", "kind": "drain_spool", "args": {}, "expires_at": expires}),
        ];
        // The first result is lost on the way: the control plane hands the action out again.
        p.drop_results = 1;
    }
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert_eq!(r.kube.lock().unwrap().restarts, 1);
    assert_eq!(
        r.plane.lock().unwrap().actions.len(),
        1,
        "the restart is redelivered"
    );

    a.tick().await.unwrap();
    // And by an agent that restarted in between.
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert_eq!(r.kube.lock().unwrap().restarts, 1, "run once");
    let p = r.plane.lock().unwrap();
    assert!(p.actions.is_empty());
    let results: BTreeMap<&str, &Value> = p.results.iter().map(|(k, v)| (k.as_str(), v)).collect();
    assert_eq!(results.len(), 3);
    assert_eq!(results["act-00000000000000aa"], &json!({"outcome": "ok"}));
    assert_eq!(
        results["act-00000000000000bb"],
        &json!({"outcome": "refused", "code": "unknown_kind"})
    );
    assert_eq!(
        results["act-00000000000000cc"],
        &json!({"outcome": "refused", "code": "unsupported"}),
        "no spool shared with the agent"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_actions_turned_off_none_runs() {
    let r = rig().await;
    let expires = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();
    {
        let mut p = r.plane.lock().unwrap();
        p.desired["policy"]["actions_enabled"] = json!(false);
        p.actions = vec![
            json!({"id": "act-00000000000000aa", "kind": "restart", "args": {}, "expires_at": expires}),
        ];
    }
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert_eq!(r.kube.lock().unwrap().restarts, 0);
    assert!(r.plane.lock().unwrap().results.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn outside_its_windows_a_generation_waits_unless_an_admin_installed_it_now() {
    use chrono::Datelike;
    let r = rig().await;
    // A window that isn't now, however long the test runs: two days on (UTC), its first hour.
    let later = ((Utc::now().weekday().num_days_from_sunday() + 2) % 7) as u8;
    let windows = json!([{"days": [later], "start": "00:00", "hours": 1}]);
    {
        let mut p = r.plane.lock().unwrap();
        p.desired = desired(1, "1.2.0");
        p.desired["policy"]["windows"] = windows.clone();
    }
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert!(r.kube.lock().unwrap().images.is_empty());
    assert_eq!(r.phases(), vec![phase(1, "waiting_window", None)]);

    // Installed from the console: it goes ahead now, signature check and health gate as ever.
    {
        let mut p = r.plane.lock().unwrap();
        p.desired = desired(2, "1.3.0");
        p.desired["policy"]["windows"] = windows;
        p.desired["apply_now"] = json!(true);
    }
    a.tick().await.unwrap();
    assert_eq!(
        r.kube.lock().unwrap().images,
        vec![format!("{REPO}:1.3.0@{DIGEST}")]
    );
    assert_eq!(r.phases().last(), Some(&phase(2, "healthy", None)));
    assert!(sig_requests(&r) > 0, "its signature was checked");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_pinned_key_the_agent_refuses_to_start() {
    let r = rig().await;
    r.plane.lock().unwrap().desired = desired(1, "1.2.0");
    let unpinned = r.credential("unpinned.json", "");
    let (ok, err) = r.agent_bin(&unpinned, "unpinned.state.json", &[]).await;
    assert!(!ok, "{err}");
    assert!(err.contains("no control plane key"), "{err}");
    assert!(r.kube.lock().unwrap().images.is_empty());
    assert!(r.phases().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_key_whoami_contradicts_stops_the_agent_and_names_both() {
    let r = rig().await;
    r.plane.lock().unwrap().desired = desired(1, "1.2.0");
    let other = B64.encode(key().verifying_key().to_bytes());
    let pinned = r.credential("pinned-other.json", &other);
    let (ok, err) = r.agent_bin(&pinned, "pinned-other.state.json", &[]).await;
    assert!(!ok, "{err}");
    assert!(err.contains(&fingerprint(&other)), "{err}");
    assert!(err.contains(&fingerprint(&r.signer_key())), "{err}");
    assert!(r.kube.lock().unwrap().images.is_empty());
    // The same from MEMSTORE_CONTROL_PLANE_KEY, with a credential that pins nothing.
    let unpinned = r.credential("unpinned.json", "");
    let (ok, _) = r
        .agent_bin(
            &unpinned,
            "unpinned.state.json",
            &[("MEMSTORE_CONTROL_PLANE_KEY", &other)],
        )
        .await;
    assert!(!ok);
    assert!(r.kube.lock().unwrap().images.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn trusting_the_key_on_first_use_is_opted_into_pins_it_and_warns() {
    let r = rig().await;
    r.plane.lock().unwrap().desired = desired(1, "1.2.0");
    let unpinned = r.credential("unpinned.json", "");
    let (ok, err) = r
        .agent_bin(
            &unpinned,
            "tofu.state.json",
            &[
                ("MEMSTORE_AGENT_TOFU", "1"),
                ("MEMSTORE_AGENT_COSIGN_KEY", r.cosign_pem.to_str().unwrap()),
            ],
        )
        .await;
    assert!(ok, "{err}");
    let signer = r.signer_key();
    assert!(err.contains("WARNING"), "{err}");
    assert!(err.contains(&fingerprint(&signer)), "{err}");
    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(r._dir.path().join("tofu.state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(state["control_plane_key"], signer.as_str(), "pinned");
    assert_eq!(
        r.kube.lock().unwrap().images,
        vec![format!("{REPO}:1.2.0@{DIGEST}")],
        "and acted on what that key signs"
    );
    // The kept key counts only while the opt-in stands.
    let (ok, err) = r.agent_bin(&unpinned, "tofu.state.json", &[]).await;
    assert!(!ok && err.contains("no control plane key"), "{err}");
}

// Image signatures: a stand-in registry, and signatures made here with a key made here.

const REPO_PATH: &str = "acme/memstore/engine";
const OTHER_DIGEST: &str =
    "sha256:3333333333333333333333333333333333333333333333333333333333333333";

fn cosign_key() -> p256::ecdsa::SigningKey {
    p256::ecdsa::SigningKey::random(&mut rand::rngs::OsRng)
}

fn pem_of(k: &p256::ecdsa::SigningKey) -> String {
    use p256::pkcs8::EncodePublicKey;
    k.verifying_key()
        .to_public_key_pem(p256::pkcs8::LineEnding::LF)
        .unwrap()
}

fn sha256(b: &[u8]) -> String {
    use sha2::Digest;
    let h: String = sha2::Sha256::digest(b)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sha256:{h}")
}

/// The simple signing payload cosign signs for `digest`.
fn payload(digest: &str, kind: &str) -> Vec<u8> {
    payload_for(REPO, digest, kind)
}

/// The payload cosign v2 writes for `repository@digest`: the repository alone as the reference.
fn payload_for(repository: &str, digest: &str, kind: &str) -> Vec<u8> {
    json!({
        "critical": {
            "identity": {"docker-reference": repository},
            "image": {"docker-manifest-digest": digest},
            "type": kind,
        },
        "optional": null,
    })
    .to_string()
    .into_bytes()
}

#[derive(Clone, Copy)]
enum Encoding {
    /// ASN.1 DER, as Cloud KMS and cosign write it.
    Der,
    /// The raw 64 bytes `r || s`.
    Raw,
}

fn sign_blob(k: &p256::ecdsa::SigningKey, blob: &[u8], enc: Encoding) -> String {
    let sig: p256::ecdsa::Signature = k.sign(blob);
    match enc {
        Encoding::Der => B64.encode(sig.to_der().as_bytes()),
        Encoding::Raw => B64.encode(sig.to_bytes()),
    }
}

/// One signature layer: the descriptor's digest, the blob the registry serves under it, the signature.
struct Layer {
    digest: String,
    blob: Vec<u8>,
    signature: String,
}

/// `key`'s signature of a container image signature payload for `digest`.
fn signed_layer(key: &p256::ecdsa::SigningKey, digest: &str, enc: Encoding) -> Layer {
    let blob = payload(digest, cosign::SIGNATURE_TYPE);
    Layer {
        digest: sha256(&blob),
        signature: sign_blob(key, &blob, enc),
        blob,
    }
}

/// The registry: manifests by tag, blobs by digest, and what it was asked for.
#[derive(Default)]
struct Reg {
    manifests: HashMap<String, Vec<u8>>,
    blobs: HashMap<String, Vec<u8>>,
    /// Requests to /v2/ must carry `Bearer <this>`; without it they get a challenge to /token, which
    /// gives this token (to `Basic` with `token_password` as the password, when that is set).
    token: Option<String>,
    token_password: Option<String>,
    /// What /computeMetadata/… gives as the access token.
    metadata_token: Option<String>,
    /// Paths asked for, in order.
    asked: Vec<String>,
    /// The repository it serves (default [`REPO_PATH`]).
    path: Option<String>,
}

/// The `sha256-<hex>.sig` manifest for `image`, with these layers, in `reg`.
fn publish(reg: &Arc<Mutex<Reg>>, image: &str, layers: Vec<Layer>) {
    let mut r = reg.lock().unwrap();
    let descriptors: Vec<Value> = layers
        .iter()
        .map(|l| {
            json!({
                "mediaType": "application/vnd.dev.cosign.simplesigning.v1+json",
                "size": l.blob.len(),
                "digest": l.digest,
                "annotations": {cosign::SIGNATURE_ANNOTATION: l.signature},
            })
        })
        .collect();
    for l in layers {
        r.blobs.insert(l.digest, l.blob);
    }
    let manifest = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "size": 2,
                   "digest": sha256(b"{}")},
        "layers": descriptors,
    });
    let tag = format!("sha256-{}.sig", image.trim_start_matches("sha256:"));
    r.manifests.insert(tag, manifest.to_string().into_bytes());
}

pub(crate) type RawHandler =
    dyn Fn(&str, &str, &hyper::HeaderMap) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync;

/// Like [`serve`], with the handler's own headers and bytes: path, query and headers in.
pub(crate) async fn serve_raw(handler: Arc<RawHandler>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((conn, _)) = listener.accept().await else {
                continue;
            };
            let h = handler.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                    let h = h.clone();
                    async move {
                        let (status, headers, body) = h(
                            req.uri().path(),
                            req.uri().query().unwrap_or(""),
                            req.headers(),
                        );
                        let mut b = Response::builder().status(status);
                        for (k, v) in headers {
                            b = b.header(k, v);
                        }
                        Ok::<_, hyper::Error>(b.body(Full::new(Bytes::from(body))).unwrap())
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    url
}

fn registry_handler(reg: Arc<Mutex<Reg>>) -> Arc<RawHandler> {
    Arc::new(move |path, query, h| {
        let mut r = reg.lock().unwrap();
        r.asked.push(path.to_string());
        let auth = h
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let host = h.get("host").and_then(|v| v.to_str().ok()).unwrap_or("");
        let json_ct = vec![("content-type".to_string(), "application/json".to_string())];
        if path == "/computeMetadata/v1/instance/service-accounts/default/token" {
            let flavored = h.get("metadata-flavor").and_then(|v| v.to_str().ok()) == Some("Google");
            return match (&r.metadata_token, flavored) {
                (Some(t), true) => (
                    200,
                    json_ct,
                    json!({"access_token": t, "expires_in": 3599, "token_type": "Bearer"})
                        .to_string()
                        .into_bytes(),
                ),
                _ => (403, vec![], vec![]),
            };
        }
        let repo = r.path.clone().unwrap_or_else(|| REPO_PATH.into());
        if path == "/token" {
            let want_scope = format!("scope=repository%3A{}%3Apull", repo.replace('/', "%2F"));
            let basic_ok = match &r.token_password {
                Some(p) => {
                    auth == format!("Basic {}", B64.encode(format!("oauth2accesstoken:{p}")))
                }
                None => auth.is_empty(),
            };
            return match &r.token {
                Some(t) if basic_ok && query.contains(&want_scope) => {
                    (200, json_ct, json!({"token": t}).to_string().into_bytes())
                }
                _ => (401, vec![], vec![]),
            };
        }
        if let Some(t) = &r.token
            && auth != format!("Bearer {t}")
        {
            let challenge = format!(
                "Bearer realm=\"http://{host}/token\",service=\"registry.test\",scope=\"repository:{repo}:pull\""
            );
            return (
                401,
                vec![("www-authenticate".into(), challenge)],
                br#"{"errors":[{"code":"UNAUTHORIZED"}]}"#.to_vec(),
            );
        }
        let Some(rest) = path.strip_prefix(&format!("/v2/{repo}/")) else {
            return (404, vec![], vec![]);
        };
        let found = if let Some(tag) = rest.strip_prefix("manifests/") {
            let accept = h.get("accept").and_then(|v| v.to_str().ok()).unwrap_or("");
            if !accept.contains("application/vnd.oci.image.manifest.v1+json") {
                return (406, vec![], vec![]);
            }
            r.manifests.get(tag).map(|m| {
                (
                    "application/vnd.oci.image.manifest.v1+json".to_string(),
                    m.clone(),
                )
            })
        } else if let Some(d) = rest.strip_prefix("blobs/") {
            r.blobs
                .get(d)
                .map(|b| ("application/octet-stream".to_string(), b.clone()))
        } else {
            None
        };
        match found {
            Some((ct, body)) => (200, vec![("content-type".into(), ct)], body),
            None => (
                404,
                json_ct,
                br#"{"errors":[{"code":"MANIFEST_UNKNOWN"}]}"#.to_vec(),
            ),
        }
    })
}

/// A registry holding `layers` as the signatures of [`DIGEST`], and the verifier for it.
async fn registry_with(layers: Vec<Layer>) -> (Arc<Mutex<Reg>>, Registry) {
    let reg = Arc::new(Mutex::new(Reg::default()));
    if !layers.is_empty() {
        publish(&reg, DIGEST, layers);
    }
    let url = serve_raw(registry_handler(reg.clone())).await;
    let r = Registry::new(REPO, Some(&url), Some(RegistryAuth::None), None).unwrap();
    (reg, r)
}

fn public(k: &p256::ecdsa::SigningKey) -> cosign::PublicKey {
    cosign::PublicKey::from_pem(&pem_of(k)).unwrap()
}

fn code(r: Result<(), Refusal>) -> &'static str {
    match r {
        Ok(()) => "verified",
        Err(e) => e.code(),
    }
}

#[tokio::test]
async fn a_signature_by_the_pinned_key_for_the_digest_verifies_der_or_raw() {
    let k = cosign_key();
    for enc in [Encoding::Der, Encoding::Raw] {
        let (reg, r) = registry_with(vec![signed_layer(&k, DIGEST, enc)]).await;
        assert_eq!(code(r.verify(REPO, DIGEST, &public(&k)).await), "verified");
        let asked = reg.lock().unwrap().asked.clone();
        assert_eq!(
            asked,
            vec![
                format!("/v2/{REPO_PATH}/manifests/sha256-{}.sig", &DIGEST[7..]),
                format!(
                    "/v2/{REPO_PATH}/blobs/{}",
                    sha256(&payload(DIGEST, cosign::SIGNATURE_TYPE))
                ),
            ]
        );
    }
}

#[tokio::test]
async fn a_signature_by_another_key_is_invalid() {
    let (_, r) = registry_with(vec![signed_layer(&cosign_key(), DIGEST, Encoding::Der)]).await;
    assert_eq!(
        code(r.verify(REPO, DIGEST, &public(&cosign_key())).await),
        "signature_invalid"
    );
}

#[tokio::test]
async fn a_signed_payload_for_another_digest_is_invalid() {
    let k = cosign_key();
    // A genuine signature of another image, put up as this one's.
    let (_, r) = registry_with(vec![signed_layer(&k, OTHER_DIGEST, Encoding::Der)]).await;
    assert_eq!(
        code(r.verify(REPO, DIGEST, &public(&k)).await),
        "signature_invalid"
    );
}

#[tokio::test]
async fn a_signed_payload_of_another_type_is_invalid() {
    let k = cosign_key();
    let blob = payload(DIGEST, "cosign attestation");
    let layer = Layer {
        digest: sha256(&blob),
        signature: sign_blob(&k, &blob, Encoding::Der),
        blob,
    };
    let (_, r) = registry_with(vec![layer]).await;
    assert_eq!(
        code(r.verify(REPO, DIGEST, &public(&k)).await),
        "signature_invalid"
    );
}

#[tokio::test]
async fn a_blob_that_isnt_the_one_its_descriptor_names_is_invalid() {
    let k = cosign_key();
    // The registry serves, under the signed layer's digest, another payload that is itself signed by
    // the key: only the blob's digest gives it away.
    let mut layer = signed_layer(&k, DIGEST, Encoding::Der);
    let mut swapped = payload(DIGEST, cosign::SIGNATURE_TYPE);
    swapped.extend_from_slice(b" ");
    layer.signature = sign_blob(&k, &swapped, Encoding::Der);
    layer.blob = swapped;
    let (_, r) = registry_with(vec![layer]).await;
    assert_eq!(
        code(r.verify(REPO, DIGEST, &public(&k)).await),
        "signature_invalid"
    );
}

#[tokio::test]
async fn no_signature_tag_is_missing_and_one_good_layer_among_bad_is_enough() {
    let k = cosign_key();
    let (_, r) = registry_with(vec![]).await;
    assert_eq!(
        code(r.verify(REPO, DIGEST, &public(&k)).await),
        "signature_missing"
    );
    let (_, r) = registry_with(vec![
        signed_layer(&cosign_key(), DIGEST, Encoding::Der),
        signed_layer(&k, OTHER_DIGEST, Encoding::Raw),
        signed_layer(&k, DIGEST, Encoding::Raw),
    ])
    .await;
    assert_eq!(code(r.verify(REPO, DIGEST, &public(&k)).await), "verified");
}

#[tokio::test]
async fn the_registry_is_read_with_a_metadata_token_or_the_anonymous_handshake() {
    let k = cosign_key();
    let (reg, _) = registry_with(vec![signed_layer(&k, DIGEST, Encoding::Der)]).await;
    let url = serve_raw(registry_handler(reg.clone())).await;
    let host = url.trim_start_matches("http://").to_string();
    // A public registry: a pull token for the repository, asked for with no credentials.
    reg.lock().unwrap().token = Some("registry-token-1".into());
    let anon = Registry::new(REPO, Some(&url), Some(RegistryAuth::Anonymous), None).unwrap();
    assert_eq!(
        code(anon.verify(REPO, DIGEST, &public(&k)).await),
        "verified"
    );
    // With no authorization the registry's refusal is the registry's, not the image's.
    let none = Registry::new(REPO, Some(&url), Some(RegistryAuth::None), None).unwrap();
    assert_eq!(
        code(none.verify(REPO, DIGEST, &public(&k)).await),
        "registry_unreachable"
    );
    // Artifact Registry: the metadata server's access token, as the handshake's password.
    {
        let mut r = reg.lock().unwrap();
        r.metadata_token = Some("ya29.access".into());
        r.token_password = Some("ya29.access".into());
    }
    let gcp = Registry::new(REPO, Some(&url), None, Some(host.clone())).unwrap();
    assert_eq!(
        gcp.auth(),
        RegistryAuth::GcpMetadata,
        "the default for *-docker.pkg.dev"
    );
    assert_eq!(
        code(gcp.verify(REPO, DIGEST, &public(&k)).await),
        "verified"
    );
    // Or as the bearer token itself, when the registry takes it.
    reg.lock().unwrap().token = Some("ya29.access".into());
    assert_eq!(
        code(gcp.verify(REPO, DIGEST, &public(&k)).await),
        "verified"
    );
    // No metadata server answering: unreachable, not invalid.
    reg.lock().unwrap().metadata_token = None;
    assert_eq!(
        code(gcp.verify(REPO, DIGEST, &public(&k)).await),
        "registry_unreachable"
    );
}

#[test]
fn the_registry_auth_defaults_by_host_and_a_key_must_be_a_p256_pem() {
    assert_eq!(
        RegistryAuth::default_for("us-docker.pkg.dev"),
        RegistryAuth::GcpMetadata
    );
    assert_eq!(
        RegistryAuth::default_for("gcr.io"),
        RegistryAuth::GcpMetadata
    );
    assert_eq!(
        RegistryAuth::default_for("ghcr.io"),
        RegistryAuth::Anonymous
    );
    assert!(cosign::PublicKey::from_pem("not a key").is_err());
    use rsa::Generate;
    let rsa = rsa::PrivateKey::generate();
    use rsa::pkcs8::EncodePublicKey;
    let rsa_pem = rsa
        .to_public_key()
        .to_public_key_pem(rsa::pkcs8::LineEnding::LF)
        .unwrap();
    assert!(cosign::PublicKey::from_pem(&rsa_pem).is_err());
}

fn sig_requests(r: &Rig) -> usize {
    r.registry
        .lock()
        .unwrap()
        .asked
        .iter()
        .filter(|p| p.ends_with(".sig"))
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_signed_by_the_pinned_key_is_rolled_out() {
    let r = rig().await;
    r.plane.lock().unwrap().desired = desired(1, "1.2.0");
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert_eq!(
        r.kube.lock().unwrap().images,
        vec![format!("{REPO}:1.2.0@{DIGEST}")]
    );
    assert_eq!(sig_requests(&r), 1, "its signature was checked first");
    assert_eq!(
        r.phases(),
        vec![phase(1, "applying", None), phase(1, "healthy", None)]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unsigned_image_is_never_patched_in_and_is_reported_missing_once() {
    let r = rig().await;
    r.registry.lock().unwrap().manifests.clear();
    r.plane.lock().unwrap().desired = desired(3, "1.4.0");
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert!(r.kube.lock().unwrap().images.is_empty(), "no patch");
    assert_eq!(
        r.phases(),
        vec![phase(3, "failed", Some("signature_missing"))]
    );
    assert_eq!(a.state().generation, 3, "kept like a rollback");
    // Not tried again: the next round only says so again.
    a.tick().await.unwrap();
    assert_eq!(sig_requests(&r), 1);
    assert!(r.kube.lock().unwrap().images.is_empty());
    assert_eq!(
        r.phases().last(),
        Some(&phase(3, "failed", Some("signature_missing")))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forged_signature_is_never_patched_in_and_is_reported_invalid() {
    let r = rig().await;
    // Signed, but by a key that isn't the pinned one; and a genuine signature of another image.
    publish(
        &r.registry,
        DIGEST,
        vec![
            signed_layer(&cosign_key(), DIGEST, Encoding::Der),
            signed_layer(&r.cosign, OTHER_DIGEST, Encoding::Der),
        ],
    );
    r.plane.lock().unwrap().desired = desired(6, "6.6.6");
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert!(r.kube.lock().unwrap().images.is_empty(), "no patch");
    assert_eq!(
        r.phases(),
        vec![phase(6, "failed", Some("signature_invalid"))]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_no_cosign_key_and_no_opt_in_nothing_is_applied_but_actions_run() {
    let mut r = rig().await;
    r.cfg.cosign_key = None;
    let expires = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();
    {
        let mut p = r.plane.lock().unwrap();
        p.desired = desired(2, "1.3.0");
        p.actions = vec![
            json!({"id": "act-00000000000000aa", "kind": "restart", "args": {}, "expires_at": expires}),
        ];
    }
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    a.tick().await.unwrap();
    assert!(r.kube.lock().unwrap().images.is_empty(), "no patch");
    assert_eq!(
        r.phases(),
        vec![
            phase(2, "failed", Some("signature_unverifiable")),
            phase(2, "failed", Some("signature_unverifiable")),
        ],
        "said each round"
    );
    assert_eq!(
        a.state().generation,
        0,
        "not kept: a key pinned later applies it"
    );
    assert_eq!(r.kube.lock().unwrap().restarts, 1, "actions still run");

    // The real binary, without a key: the same, and it says why at start.
    let cred = r.credential("nokey.json", &r.signer_key());
    let (ok, err) = r.agent_bin(&cred, "nokey.state.json", &[]).await;
    assert!(ok, "{err}");
    assert!(err.contains("no cosign key pinned"), "{err}");
    assert!(r.kube.lock().unwrap().images.is_empty());

    // Opted in to unsigned images: applied, with a warning at start and on the upgrade.
    let (ok, err) = r
        .agent_bin(
            &cred,
            "unsigned.state.json",
            &[("MEMSTORE_AGENT_ALLOW_UNSIGNED", "1")],
        )
        .await;
    assert!(ok, "{err}");
    assert!(err.contains("WARNING: --allow-unsigned-images"), "{err}");
    assert!(
        err.contains("WARNING: applying us-docker.pkg.dev/acme/memstore/engine:1.3.0@"),
        "{err}"
    );
    assert_eq!(
        r.kube.lock().unwrap().images,
        vec![format!("{REPO}:1.3.0@{DIGEST}")]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn signatures_kept_in_another_repository_are_read_from_there() {
    let mut r = rig().await;
    // Signed with COSIGN_REPOSITORY: the registry has the signatures under another path only.
    r.registry.lock().unwrap().path = Some("acme/memstore-signatures/engine".into());
    r.plane.lock().unwrap().desired = desired(1, "1.2.0");
    // Looked for beside the image, they aren't there.
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert!(r.kube.lock().unwrap().images.is_empty());
    assert_eq!(
        r.phases(),
        vec![phase(1, "failed", Some("signature_missing"))]
    );
    // With the signature repository named, from a fresh state: found there and rolled out.
    r.cfg.signature_repository = Some("us-docker.pkg.dev/acme/memstore-signatures/engine".into());
    r.cfg.state = r._dir.path().join("sigrepo.state.json");
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert_eq!(
        r.kube.lock().unwrap().images,
        vec![format!("{REPO}:1.2.0@{DIGEST}")]
    );
    assert!(
        r.registry
            .lock()
            .unwrap()
            .asked
            .iter()
            .any(|p| p.starts_with("/v2/acme/memstore-signatures/engine/manifests/sha256-")),
        "the .sig was read from the signature repository"
    );
}

#[tokio::test]
async fn a_signature_for_the_same_digest_in_another_repository_is_invalid() {
    let k = cosign_key();
    // Signed by the pinned key for this very digest, but as another repository's image (the same
    // key signing several repositories, or a reference with a tag or digest of its own).
    for other in [
        "us-docker.pkg.dev/acme/other/engine",
        "us-docker.pkg.dev/acme/memstore/engine:1.2.0",
        "us-docker.pkg.dev/acme/memstore/engine-debug",
        "us-docker.pkg.dev/acme/memstore",
    ] {
        let blob = payload_for(other, DIGEST, cosign::SIGNATURE_TYPE);
        let layer = Layer {
            digest: sha256(&blob),
            signature: sign_blob(&k, &blob, Encoding::Der),
            blob,
        };
        let (_, r) = registry_with(vec![layer]).await;
        assert_eq!(
            code(r.verify(REPO, DIGEST, &public(&k)).await),
            "signature_invalid",
            "{other}"
        );
    }
}

// Where the engine is reached (`AMPUP_MEMORY_PUBLIC_URL`), reported once at startup with a signed request.

/// A control plane answering `/v1/endpoint` with `status`, keeping each body it was sent and whether it was signed.
async fn endpoint_plane(status: u16) -> (String, Arc<Mutex<Vec<(Value, bool)>>>) {
    let seen: Arc<Mutex<Vec<(Value, bool)>>> = Arc::default();
    let s = seen.clone();
    let url = serve(Arc::new(move |method, path, headers, body| {
        if method == "POST" && path == "/v1/endpoint" {
            let signed = headers.get("x-memstore-signature").is_some()
                && headers
                    .get("x-memstore-deployment")
                    .and_then(|v| v.to_str().ok())
                    == Some(ID);
            s.lock()
                .unwrap()
                .push((serde_json::from_slice(body).unwrap(), signed));
            return (status, json!({"deployment": ID}));
        }
        (404, json!({"error": "no route"}))
    }))
    .await;
    (url, seen)
}

#[tokio::test]
async fn the_engine_reports_its_address_once_signed_without_a_trailing_slash() {
    let (url, seen) = endpoint_plane(200).await;
    let dir = tempfile::tempdir().unwrap();
    let cred = dir.path().join("deployment.json");
    write_credential(&cred, &url, &memstore::deployment::new_key().0, "");
    tokio::time::timeout(
        Duration::from_secs(10),
        memstore::deployment::report_endpoint(cred, "https://memory.example.com/".into()),
    )
    .await
    .expect("returns once the control plane kept it");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, json!({"url": "https://memory.example.com"}));
    assert!(seen[0].1, "signed as the deployment");
}

#[tokio::test]
async fn a_control_plane_that_refuses_the_address_is_not_asked_again() {
    // An older control plane (no route) or one that won't keep the URL: 4xx ends it, without retrying.
    let (url, seen) = endpoint_plane(400).await;
    let dir = tempfile::tempdir().unwrap();
    let cred = dir.path().join("deployment.json");
    write_credential(&cred, &url, &memstore::deployment::new_key().0, "");
    tokio::time::timeout(
        Duration::from_secs(10),
        memstore::deployment::report_endpoint(cred, "https://memory.example.com".into()),
    )
    .await
    .expect("gives up at once on a 4xx");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

// rotate_key on an AWS stack: the credential is the Secret memstore-deployment, mounted read-only (here: a file the
// agent never writes, standing in for the mount), and the agent keeps its rotation on its own volume.

const ROTATE: &str = "act-00000000000000ee";

impl Rig {
    /// The rig as an AWS stack's agent runs: the credential mounted from the Secret, the state on a volume of its own.
    fn on_aws(mut self) -> Self {
        self.cfg.credential_secret = Some("memstore-deployment".into());
        self.cfg.state = self._dir.path().join("state").join("agent.state.json");
        // What enrollment put there, byte for byte what the mount shows.
        let mounted = std::fs::read(&self.cfg.credential).unwrap();
        self.kube
            .lock()
            .unwrap()
            .secret
            .insert("deployment.json".into(), B64.encode(mounted));
        self
    }

    fn ask_rotation(&self) {
        let expires = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();
        self.plane.lock().unwrap().actions =
            vec![json!({"id": ROTATE, "kind": "rotate_key", "args": {}, "expires_at": expires})];
    }

    fn state_file(&self, name: &str) -> std::path::PathBuf {
        self.cfg.state.with_file_name(name)
    }

    /// The private key the Secret's deployment.key holds, if it was written.
    fn secret_private(&self) -> Option<String> {
        let k = self.kube.lock().unwrap();
        let b = k.secret.get("deployment.key")?;
        Some(String::from_utf8(B64.decode(b).unwrap()).unwrap())
    }

    /// The public half of the key the Secret's deployment.key holds.
    fn secret_key(&self) -> Option<String> {
        self.secret_private()
            .map(|k| public_of(&json!({"secret_key": k})))
    }

    /// The deployment.json the Secret holds.
    fn secret_json(&self) -> Vec<u8> {
        B64.decode(&self.kube.lock().unwrap().secret["deployment.json"])
            .unwrap()
    }

    /// The kubelet bringing the mount up to date with the Secret: its deployment.key beside deployment.json.
    fn mount_catches_up(&self) {
        let key = self.secret_private().expect("the Secret was written");
        std::fs::write(self.cfg.credential.with_extension("key"), key).unwrap();
    }

    fn mounted(&self) -> String {
        std::fs::read_to_string(&self.cfg.credential).unwrap()
    }

    fn result(&self, id: &str) -> Option<Value> {
        let p = self.plane.lock().unwrap();
        p.results
            .iter()
            .find(|(k, _)| k == id)
            .map(|(_, v)| v.clone())
    }
}

/// The public half of a credential's key, as the control plane holds it.
fn public_of(c: &Value) -> String {
    let secret: [u8; 32] = B64
        .decode(c["secret_key"].as_str().unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    B64.encode(SigningKey::from_bytes(&secret).verifying_key().to_bytes())
}

#[tokio::test(flavor = "multi_thread")]
async fn on_an_aws_stack_a_rotation_goes_through_the_secret_and_nothing_is_signed_with_a_refused_key()
 {
    let r = rig().await.on_aws();
    let before = r.mounted();
    r.ask_rotation();
    let mut a = r.agent().await;
    a.tick().await.unwrap();

    // The agent says it can rotate (it may write the Secret).
    assert_eq!(
        r.plane.lock().unwrap().capabilities,
        vec![json!(["rotate_key"])]
    );
    // The control plane took one new key, the Secret holds it, and the result went with it.
    {
        let p = r.plane.lock().unwrap();
        assert_eq!(p.rotations, 1);
        assert_eq!(r.secret_key(), Some(p.deployment_key.clone()));
        assert_eq!(p.unsigned, 0, "nothing signed with the old key after it");
    }
    assert_eq!(r.result(ROTATE), Some(json!({"outcome": "ok"})));
    // deployment.json (the control plane, the id, the pinned key) is as enrollment wrote it.
    assert_eq!(r.secret_json(), before.as_bytes());
    // The mount isn't written by the agent, and lags: the agent signs with the key it kept meanwhile.
    assert_eq!(r.mounted(), before);
    assert!(r.state_file("deployment.accepted.json").exists());
    assert!(!r.state_file("deployment.rotating.json").exists());
    assert!(!r.cfg.credential.with_extension("rotating").exists());
    a.tick().await.unwrap();
    assert_eq!(r.plane.lock().unwrap().unsigned, 0);

    // Once the mount carries the new key, the kept copy goes, and the mount is used again.
    r.mount_catches_up();
    a.tick().await.unwrap();
    assert!(!r.state_file("deployment.accepted.json").exists());
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    let p = r.plane.lock().unwrap();
    assert_eq!(p.unsigned, 0);
    assert_eq!(p.rotations, 1, "rotated once");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_write_that_fails_after_the_control_plane_took_the_key_is_tried_again() {
    let r = rig().await.on_aws();
    let old = r.plane.lock().unwrap().deployment_key.clone();
    let mut a = r.agent().await;
    // A first round writes the key the Secret holds to deployment.key (to tell it may be written).
    a.tick().await.unwrap();
    assert_eq!(r.secret_key(), Some(old.clone()));
    r.kube.lock().unwrap().fail_secret_writes = 2;
    r.ask_rotation();
    a.tick().await.unwrap();
    assert_eq!(r.plane.lock().unwrap().rotations, 1);
    assert_eq!(r.secret_key(), Some(old.clone()));
    assert_eq!(
        r.result(ROTATE),
        Some(json!({"outcome": "failed", "code": "secret_not_written"}))
    );
    // The agent isn't locked out meanwhile: it signs with the new key it kept.
    assert_eq!(r.plane.lock().unwrap().unsigned, 0);

    // Failed once more, then written; an agent that restarted in between carries on the same.
    a.tick().await.unwrap();
    assert_eq!(r.secret_key(), Some(old.clone()));
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    let p = r.plane.lock().unwrap();
    assert_eq!(r.secret_key(), Some(p.deployment_key.clone()));
    assert_eq!(p.rotations, 1);
    assert_eq!(p.unsigned, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_whose_answer_was_lost_is_settled_next_round_without_rotating_again() {
    let r = rig().await.on_aws();
    r.plane.lock().unwrap().lose_rotate_answers = 1;
    let old = r.plane.lock().unwrap().deployment_key.clone();
    r.ask_rotation();
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    // The control plane took the key, the agent doesn't know it: the key waits on the agent's volume, unwritten.
    assert_eq!(r.plane.lock().unwrap().rotations, 1);
    assert!(r.state_file("deployment.rotating.json").exists());
    assert_eq!(r.secret_key(), Some(old.clone()));

    // An agent started after (as after a crash): whoami answers to the new key, so it is kept and written.
    let unsigned = r.plane.lock().unwrap().unsigned;
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert!(!r.state_file("deployment.rotating.json").exists());
    let p = r.plane.lock().unwrap();
    assert_eq!(r.secret_key(), Some(p.deployment_key.clone()));
    assert_eq!(p.rotations, 1, "not rotated again");
    // Only the restarted agent's start-up whoami, before the round settles the rotation, went with the old key.
    assert_eq!(p.unsigned, unsigned + 1);
    // Its result, refused with the old key the first time, is reported as what it turned out to be.
    assert_eq!(
        p.results,
        vec![(ROTATE.to_string(), json!({"outcome": "ok"}))]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_kept_before_the_control_plane_heard_of_it_is_dropped_and_the_old_one_kept() {
    let r = rig().await.on_aws();
    // As if the agent stopped right after keeping a new key, before asking for it.
    let cred: Value = serde_json::from_str(&r.mounted()).unwrap();
    let (secret, _) = memstore::deployment::new_key();
    let mut pending = cred.clone();
    pending["secret_key"] = json!(secret);
    std::fs::create_dir_all(r.cfg.state.parent().unwrap()).unwrap();
    std::fs::write(
        r.state_file("deployment.rotating.json"),
        pending.to_string(),
    )
    .unwrap();
    let key_before = r.plane.lock().unwrap().deployment_key.clone();

    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert!(!r.state_file("deployment.rotating.json").exists());
    assert!(!r.state_file("deployment.accepted.json").exists());
    assert_eq!(
        r.secret_key(),
        Some(key_before.clone()),
        "the Secret keeps the old key"
    );
    let p = r.plane.lock().unwrap();
    assert_eq!(p.rotations, 0);
    assert_eq!(p.deployment_key, key_before);
    assert_eq!(public_of(&cred), key_before);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_the_control_plane_down_a_rotation_left_part_way_is_kept_as_it_is() {
    let r = rig().await.on_aws();
    let cred: Value = serde_json::from_str(&r.mounted()).unwrap();
    let (secret, _) = memstore::deployment::new_key();
    let mut pending = cred.clone();
    pending["secret_key"] = json!(secret);
    std::fs::create_dir_all(r.cfg.state.parent().unwrap()).unwrap();
    let rotating = r.state_file("deployment.rotating.json");
    std::fs::write(&rotating, pending.to_string()).unwrap();

    let mut a = r.agent().await;
    r.plane.lock().unwrap().down = true;
    let _ = a.tick().await;
    assert!(
        rotating.exists(),
        "neither key is known to be the one that works"
    );
    assert_eq!(r.secret_key(), Some(public_of(&cred)));

    r.plane.lock().unwrap().down = false;
    a.tick().await.unwrap();
    assert!(!rotating.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_may_not_write_the_secret_never_asks_for_a_new_key_and_says_it_cannot_rotate()
{
    let r = rig().await.on_aws();
    r.kube.lock().unwrap().secret_forbidden = true;
    r.ask_rotation();
    let key_before = r.plane.lock().unwrap().deployment_key.clone();
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    let p = r.plane.lock().unwrap();
    assert_eq!(p.capabilities, vec![json!([])]);
    assert_eq!(p.rotations, 0);
    assert_eq!(p.deployment_key, key_before);
    assert_eq!(p.unsigned, 0);
    assert_eq!(
        p.results,
        vec![(
            ROTATE.to_string(),
            json!({"outcome": "failed", "code": "rotate_failed"})
        )]
    );
    assert!(!r.state_file("deployment.rotating.json").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn elsewhere_the_credential_file_is_rotated_in_place_and_the_result_goes_with_the_new_key() {
    let r = rig().await;
    r.ask_rotation();
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    let mounted: Value = serde_json::from_str(&r.mounted()).unwrap();
    let p = r.plane.lock().unwrap();
    assert_eq!(p.capabilities, vec![json!(["rotate_key"])]);
    assert_eq!(p.rotations, 1);
    assert_eq!(public_of(&mounted), p.deployment_key);
    assert_eq!(p.unsigned, 0);
    assert_eq!(
        p.results,
        vec![(ROTATE.to_string(), json!({"outcome": "ok"}))]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_that_could_not_be_written_at_start_is_looked_at_again_and_rotation_offered_then()
{
    let r = rig().await.on_aws();
    r.kube.lock().unwrap().secret_forbidden = true;
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    assert_eq!(r.plane.lock().unwrap().capabilities, vec![json!([])]);
    r.kube.lock().unwrap().secret_forbidden = false;
    for _ in 1..20 {
        a.tick().await.unwrap();
    }
    // Told once more, when it changed; not again while it stays the same.
    assert_eq!(
        r.plane.lock().unwrap().capabilities,
        vec![json!([]), json!(["rotate_key"])]
    );
    for _ in 0..20 {
        a.tick().await.unwrap();
    }
    assert_eq!(r.plane.lock().unwrap().capabilities.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn beside_an_engine_that_does_not_read_the_key_file_rotation_is_neither_offered_nor_done() {
    let r = rig().await.on_aws();
    r.kube.lock().unwrap().old_engine = true;
    r.ask_rotation();
    let key_before = r.plane.lock().unwrap().deployment_key.clone();
    let mut a = r.agent().await;
    a.tick().await.unwrap();
    let p = r.plane.lock().unwrap();
    assert_eq!(p.capabilities, vec![json!([])]);
    assert_eq!(p.rotations, 0);
    assert_eq!(p.deployment_key, key_before);
    assert_eq!(
        p.results,
        vec![(
            ROTATE.to_string(),
            json!({"outcome": "failed", "code": "rotate_failed"})
        )]
    );
    drop(p);
    assert_eq!(r.secret_key(), None, "nothing written");
}

#[test]
fn a_key_file_beside_the_credential_holds_its_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deployment.json");
    let (a, _) = memstore::deployment::new_key();
    let (b, b_public) = memstore::deployment::new_key();
    write_credential(&path, "https://cp.example.com", &a, "");
    let c = memstore::deployment::Credential::load(&path).unwrap();
    assert_eq!(c.secret_key_base64(), a);
    std::fs::write(path.with_extension("key"), format!("{b}\n")).unwrap();
    let c = memstore::deployment::Credential::load(&path).unwrap();
    assert_eq!(c.secret_key_base64(), b);
    assert_eq!(public_of(&json!({"secret_key": b})), b_public);
    // A key file that isn't a key fails the load rather than signing with the other.
    std::fs::write(path.with_extension("key"), "nonsense").unwrap();
    assert!(memstore::deployment::Credential::load(&path).is_err());
}
