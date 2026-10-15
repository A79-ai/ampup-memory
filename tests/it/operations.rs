//! Running it in production, end to end: a real `memstore serve` over HTTP on a local catalog, a stand-in
//! identity provider, and the `memstore` binary.
//!
//! - `/metrics` is served only as configured (its own port, or the public port to the operator's admin key
//!   only), counts requests and refusals, and never names a user, a key, a raw path or an unknown org.
//! - A key (or a person) over its rate limit is answered 429 with `Retry-After`, and served again once its
//!   bucket refills; another key is not held back, a person's new token is the same bucket, and ingest keys
//!   have their own, higher limit. Each 429 is counted and audited.
//! - A directory change of a version newer than the server reads stops the fold before it: the server
//!   keeps serving the last good directory (never applying the change), raises the metric, and refuses
//!   directory writes, without crashing.
//! - `memstore audit --operator` shows the refusals of no org (outsiders, anonymous callers) to the
//!   operator's admin key, and refuses an org's admin.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::people::directory::{EVENT_VERSION, Event};
use memstore::server::{Options, serve_with};
use memstore::{Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const CLIENT_ID: &str = "memstore-cli";
const ADMIN_KEY: &str = "msk_platform_admin_for_operations";
const BOGUS_KEY: &str = "msk_bogus_xsecretbogus_never_shown";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn sha(k: &str) -> String {
    auth::hex(&sha2::Sha256::digest(k.as_bytes()))
}

/// A person's ID token from the stand-in identity provider, issued `ago` seconds back (so two tokens of
/// one person differ).
fn id_token(issuer: &str, user: &str, ago: u64) -> String {
    let now = now_secs() - ago;
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("k1".into());
    jsonwebtoken::encode(
        &header,
        &json!({"iss": issuer, "aud": CLIENT_ID, "sub": format!("sub-{user}"), "email": user,
                "email_verified": true, "iat": now, "exp": now + 3600}),
        &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("../fixtures/idp_key.pem"))
            .unwrap(),
    )
    .unwrap()
}

/// The identity provider's public side: OpenID discovery and its signing key.
async fn start_idp() -> String {
    // Bound here, not picked and then re-bound: a test running alongside could take a port in between.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let issuer = format!("http://127.0.0.1:{port}");
    let iss = issuer.clone();
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let iss = iss.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        let iss = iss.clone();
                        async move {
                            let body = match req.uri().path() {
                                "/.well-known/openid-configuration" => json!({
                                    "issuer": iss, "authorization_endpoint": format!("{iss}/authorize"),
                                    "token_endpoint": format!("{iss}/token"), "jwks_uri": format!("{iss}/jwks"),
                                }),
                                "/jwks" => {
                                    json!({"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256",
                                    "n": include_str!("../fixtures/idp_key.n").trim(), "e": "AQAB"}]})
                                }
                                _ => json!({"error": "unsupported"}),
                            };
                            Ok::<_, hyper::Error>(
                                hyper::Response::builder()
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(body.to_string())))
                                    .unwrap(),
                            )
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    issuer
}

struct Server {
    url: String,
    catalog: Arc<dyn iceberg::Catalog>,
    /// `/metrics` on its own port, when one was given.
    metrics: Option<String>,
}

/// What a test server is started with, beyond its catalog, the operator's admin key and the provider.
#[derive(Default)]
struct Config {
    metrics_port: bool,
    rate_limit: Option<&'static str>,
    ingest_rate_limit: Option<&'static str>,
}

async fn start(dir: &Path, issuer: &str, config: Config) -> Server {
    let catalog = platform::local(&format!("file://{}", dir.display()))
        .await
        .unwrap();
    Store::new(catalog.clone())
        .ensure_scope(&Scope::Org)
        .await
        .unwrap();
    let keys = json!([
        {"id": "platform", "sha256": sha(ADMIN_KEY), "user": "svc:platform", "admin": true},
    ]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let port = free_port();
    let metrics_port = config.metrics_port.then(free_port);
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog.clone()),
            token_auth: Some(auth),
            audit_flush: Some(Duration::from_secs(3600)),
            metrics_port,
            // Off unless the test turns it on (never from this process's environment).
            rate_limit: Some(config.rate_limit.unwrap_or("off").into()),
            ingest_rate_limit: config.ingest_rate_limit.map(String::from),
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
    Server {
        url,
        catalog,
        metrics: metrics_port.map(|p| format!("http://127.0.0.1:{p}/metrics")),
    }
}

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

/// A POST with `bearer` (none: no credential): the status, the Retry-After header and the answer.
async fn post_full(url: &str, bearer: Option<&str>, body: &Value) -> (u16, Option<String>, String) {
    let mut r = CLIENT.post(url).body(body.to_string());
    if let Some(b) = bearer {
        r = r.bearer_auth(b);
    }
    let r = r.send().await.unwrap();
    let retry = r
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_string());
    (r.status().as_u16(), retry, r.text().await.unwrap())
}

async fn post(url: &str, bearer: Option<&str>, body: &Value) -> (u16, String) {
    let (s, _, b) = post_full(url, bearer, body).await;
    (s, b)
}

async fn admin(server: &str, bearer: &str, change: Value) -> Value {
    let (status, body) = post(&format!("{server}/admin"), Some(bearer), &change).await;
    assert_eq!(status, 200, "{change}: {body}");
    serde_json::from_str(&body).unwrap()
}

/// A key for `org` and the change that creates it (the server hashes the key it is sent).
fn new_key(org: &str, name: &str, role: &str) -> (String, Value) {
    let k = format!("msk_{}{}", uuid::Uuid::new_v4().simple(), name);
    let change = json!({"op": "create_key", "org": org, "name": name, "role": role, "key": k});
    (k, change)
}

async fn search(server: &str, sel: &str, bearer: Option<&str>) -> (u16, Option<String>, String) {
    post_full(
        &format!("{server}/search{sel}"),
        bearer,
        &json!({"data": [[0, "xsecretquery", 5]]}),
    )
    .await
}

/// GET `url` with `bearer`: the status and the answer.
async fn get(url: &str, bearer: Option<&str>) -> (u16, String) {
    let mut r = CLIENT.get(url);
    if let Some(b) = bearer {
        r = r.bearer_auth(b);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

/// A sample's value in Prometheus text: the line that starts with `series` (name and labels, exactly).
fn sample(text: &str, series: &str) -> Option<f64> {
    text.lines()
        .find_map(|l| l.strip_prefix(series)?.strip_prefix(' ')?.parse().ok())
}

/// The operator's view of acme's audit, over HTTP.
async fn acme_audit(server: &str) -> Vec<Value> {
    let v = admin(server, ADMIN_KEY, json!({"op": "audit", "org": "acme"})).await;
    v["events"].as_array().unwrap().clone()
}

/// Runs the binary with its own config dir (sign-ins live there).
fn memstore(home: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(args)
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_API_KEY")
        .env("MEMSTORE_CONFIG_DIR", home)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The operator creates acme (Alice its admin, Bob a member) and globex (Gary its admin).
async fn two_orgs(url: &str) {
    for (org, a) in [("acme", "alice@acme.com"), ("globex", "gary@globex.com")] {
        admin(
            url,
            ADMIN_KEY,
            json!({"op": "create_org", "org": org, "admin": a}),
        )
        .await;
    }
    admin(
        url,
        ADMIN_KEY,
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn metrics_are_the_operators_count_requests_and_refusals_and_name_no_one() {
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let s = start(
        dir.path(),
        &issuer,
        Config {
            metrics_port: true,
            ..Default::default()
        },
    )
    .await;
    let url = s.url.as_str();
    let (alice, bob, gary) = (
        id_token(&issuer, "alice@acme.com", 0),
        id_token(&issuer, "bob@acme.com", 0),
        id_token(&issuer, "gary@globex.com", 0),
    );
    two_orgs(url).await;
    let (xkeyname, create) = new_key("acme", "xkeyname", "reader");
    admin(url, &alice, create).await;

    // Traffic: reads by a person and a key, refusals of every kind, a path nobody serves.
    let (status, _, body) = search(url, "?org=acme", Some(&bob)).await;
    assert_eq!(status, 200, "{body}");
    let (status, _, body) = search(url, "", Some(&xkeyname)).await;
    assert_eq!(status, 200, "{body}");
    let (status, _, _) = search(url, "?org=acme", Some(&gary)).await;
    assert_eq!(status, 403, "gary is not in acme");
    let (status, _, _) = search(url, "?org=acme", None).await;
    assert_eq!(status, 401);
    let (status, _, _) = search(url, "?org=xnosuchorg", Some(BOGUS_KEY)).await;
    assert_eq!(status, 401);
    let (status, _) = post(
        &format!("{url}/xinjectpath?org=xnosuchorg"),
        None,
        &json!({}),
    )
    .await;
    assert_eq!(status, 200, "the health answer");

    // On the public port, /metrics is the operator's admin key's alone: nobody else, signed in or not.
    for (who, bearer) in [
        ("anonymous", None),
        ("an org admin", Some(alice.as_str())),
        ("a key", Some(xkeyname.as_str())),
        ("a key nobody issued", Some(BOGUS_KEY)),
    ] {
        let (status, body) = get(&format!("{url}/metrics"), bearer).await;
        assert_eq!(status, 401, "{who} read /metrics: {body}");
        assert!(!body.contains("memstore_"), "{who}: {body}");
    }
    let (status, public) = get(&format!("{url}/metrics"), Some(ADMIN_KEY)).await;
    assert_eq!(status, 200, "{public}");
    // On its own port (MEMSTORE_METRICS_PORT), to whoever reaches it, and nothing else there.
    let port = s.metrics.as_deref().unwrap();
    let (status, text) = get(port, None).await;
    assert_eq!(status, 200, "{text}");
    let (status, _) = get(&port.replace("/metrics", "/search"), None).await;
    assert_eq!(status, 404, "the metrics port serves /metrics only");

    for t in [&public, &text] {
        // Requests by route template and status; refusals by reason code; key use by org and role.
        assert!(
            sample(
                t,
                r#"memstore_http_requests_total{route="/search",status="200"}"#
            )
            .is_some_and(|n| n >= 2.0),
            "{t}"
        );
        assert!(
            sample(
                t,
                r#"memstore_http_requests_total{route="/search",status="403"}"#
            )
            .is_some_and(|n| n >= 1.0),
            "{t}"
        );
        for reason in ["not_member", "no_credential", "unauthenticated"] {
            assert!(
                sample(
                    t,
                    &format!(r#"memstore_auth_refusals_total{{reason="{reason}"}}"#)
                )
                .is_some_and(|n| n >= 1.0),
                "{reason}: {t}"
            );
        }
        assert_eq!(
            sample(t, r#"memstore_key_uses_total{org="acme",role="reader"}"#),
            Some(1.0),
            "{t}"
        );
        assert!(
            sample(t, "memstore_directory_refresh_seconds_count").is_some_and(|n| n >= 1.0),
            "{t}"
        );
        for series in [
            "memstore_directory_commit_retries_total",
            "memstore_directory_blocked",
            "memstore_audit_flush_failures_total",
        ] {
            assert_eq!(sample(t, series), Some(0.0), "{series}: {t}");
        }
        assert!(
            sample(t, "memstore_index_freshness_lag_seconds").is_some(),
            "{t}"
        );
        // No user, no key (nor its name or hash), no raw path, no org the directory doesn't hold.
        for secret in [
            "alice",
            "bob",
            "gary",
            "acme.com",
            "svc:platform",
            "xkeyname",
            &xkeyname,
            &sha(&xkeyname),
            "msk_",
            "xsecret",
            "xinjectpath",
            "xnosuchorg",
        ] {
            assert!(!t.contains(secret), "{secret:?} in /metrics:\n{t}");
        }
    }
    // A raw path is the route `other`.
    assert!(
        text.contains(r#"memstore_http_requests_total{route="other",status="200"}"#),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caller_over_its_rate_limit_waits_and_others_are_not_held_back() {
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    // Two at once, then one every 5 seconds; ingest keys: six at once.
    let s = start(
        dir.path(),
        &issuer,
        Config {
            metrics_port: true,
            rate_limit: Some("12/min:2"),
            ingest_rate_limit: Some("12/min:6"),
        },
    )
    .await;
    let url = s.url.as_str();
    two_orgs(url).await;
    let (k1, create) = new_key("acme", "first", "reader");
    admin(url, ADMIN_KEY, create).await;
    let (k2, create) = new_key("acme", "second", "reader");
    admin(url, ADMIN_KEY, create).await;
    let (feed, create) = new_key("acme", "feed", "ingest");
    admin(url, ADMIN_KEY, create).await;

    // The first key spends its two, then is refused with when to come back.
    for _ in 0..2 {
        let (status, _, body) = search(url, "", Some(&k1)).await;
        assert_eq!(status, 200, "{body}");
    }
    let (status, retry, body) = search(url, "", Some(&k1)).await;
    assert_eq!(status, 429, "{body}");
    let wait: u64 = retry.expect("Retry-After").parse().unwrap();
    assert!((1..=5).contains(&wait), "Retry-After {wait}");
    // Every route that authenticates is held to it: the same bucket, whatever the request.
    let (status, _) = get(&format!("{url}/me"), Some(&k1)).await;
    assert_eq!(status, 429);
    // The second key is its own bucket: not held back.
    for _ in 0..2 {
        let (status, _, body) = search(url, "", Some(&k2)).await;
        assert_eq!(status, 200, "another key: {body}");
    }
    // A person is a bucket of their own, whichever of their tokens they send: a new token is no new
    // bucket.
    let (bob1, bob2) = (
        id_token(&issuer, "bob@acme.com", 0),
        id_token(&issuer, "bob@acme.com", 30),
    );
    assert_ne!(bob1, bob2);
    for _ in 0..2 {
        let (status, _, body) = search(url, "?org=acme", Some(&bob1)).await;
        assert_eq!(status, 200, "{body}");
    }
    let (status, retry, _) = search(url, "?org=acme", Some(&bob2)).await;
    assert_eq!(status, 429, "bob's second token is still bob");
    assert!(retry.is_some());
    // An org's own identity provider vouches for its org only: a token it mints in Carol's name is a
    // bucket apart from Carol's, so it can't drain hers.
    let globex_idp = start_idp().await;
    admin(
        url,
        ADMIN_KEY,
        json!({"op": "set_provider", "org": "globex",
               "provider": {"kind": "oidc", "issuer": globex_idp, "client_ids": [CLIENT_ID]}}),
    )
    .await;
    let forged = id_token(&globex_idp, "carol@acme.com", 0);
    let mut drained = false;
    for _ in 0..4 {
        let (status, _, _) = search(url, "?org=acme", Some(&forged)).await;
        drained |= status == 429;
    }
    assert!(drained, "globex's provider's tokens have a bucket");
    admin(
        url,
        ADMIN_KEY,
        json!({"op": "invite", "org": "acme", "members": [{"user": "carol@acme.com"}]}),
    )
    .await;
    let carol = id_token(&issuer, "carol@acme.com", 0);
    let (status, _, body) = search(url, "?org=acme", Some(&carol)).await;
    assert_eq!(status, 200, "carol's own bucket: {body}");
    // An ingest key has its own, higher limit: more than a reader's two at once.
    let mut ok = 0;
    let mut limited = false;
    for _ in 0..12 {
        let (status, _) = get(&format!("{url}/me"), Some(&feed)).await;
        match status {
            200 => ok += 1,
            429 => {
                limited = true;
                break;
            }
            s => panic!("ingest key: {s}"),
        }
    }
    assert!(ok > 2 && limited, "ingest key: {ok} before a 429");

    // Once its bucket refills, the first key is served again.
    tokio::time::sleep(Duration::from_secs(wait) + Duration::from_millis(200)).await;
    let (status, _, body) = search(url, "", Some(&k1)).await;
    assert_eq!(status, 200, "after Retry-After: {body}");

    // Each 429 is counted, and audited as a refusal of its own reason, in the caller's org.
    let (_, text) = get(s.metrics.as_deref().unwrap(), None).await;
    assert!(
        sample(
            &text,
            r#"memstore_http_requests_total{route="/search",status="429"}"#
        )
        .is_some_and(|n| n >= 2.0),
        "{text}"
    );
    assert!(
        sample(
            &text,
            r#"memstore_auth_refusals_total{reason="rate_limited"}"#
        )
        .is_some_and(|n| n >= 4.0),
        "{text}"
    );
    assert_eq!(
        sample(&text, r#"memstore_rate_limited_total{limit="ingest"}"#),
        Some(1.0),
        "{text}"
    );
    let events = acme_audit(url).await;
    let limited: Vec<&Value> = events
        .iter()
        .filter(|e| e["kind"] == "refusal" && e["reason"] == "rate_limited")
        .collect();
    for (actor, path, n) in [
        ("key:acme/first", "/search", 1),
        ("key:acme/first", "/me", 1),
        ("bob@acme.com", "/search", 1),
        ("key:acme/feed", "/me", 1),
    ] {
        assert!(
            limited.iter().any(|e| e["actor"] == actor
                && e["path"] == path
                && e["status"] == 429
                && e["count"] == n),
            "{actor} {path}: {limited:?}"
        );
    }
    assert!(
        !limited.iter().any(|e| e["actor"] == "key:acme/second"),
        "{limited:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_directory_change_newer_than_the_server_reads_keeps_it_at_the_last_good_directory() {
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let s = start(
        dir.path(),
        &issuer,
        Config {
            metrics_port: true,
            ..Default::default()
        },
    )
    .await;
    let url = s.url.as_str();
    let metrics = s.metrics.clone().unwrap();
    two_orgs(url).await;
    let (dash, create) = new_key("acme", "dash", "reader");
    admin(url, ADMIN_KEY, create).await;
    let (status, _, body) = search(url, "", Some(&dash)).await;
    assert_eq!(status, 200, "{body}");
    let (_, text) = get(&metrics, None).await;
    assert_eq!(sample(&text, "memstore_directory_blocked"), Some(0.0));

    // A newer engine writes a change this server can't read: in this engine's terms it revokes dash,
    // but what it means is the newer engine's to say. (Written straight to the catalog, as a newer
    // server would.)
    let newer = Store::new(s.catalog.clone());
    newer
        .append_directory(&[Event {
            at: 0,
            actor: "newer-engine".into(),
            op: "key.revoke".into(),
            org: "acme".into(),
            team: None,
            user: None,
            role: None,
            detail: Some("dash".into()),
            version: EVENT_VERSION + 1,
        }])
        .await
        .unwrap();
    // This engine, holding a directory that stops short of the log, makes no change after it.
    let err = newer
        .append_directory(&[Event {
            at: 0,
            actor: "owner".into(),
            op: "org.create".into(),
            org: "initech".into(),
            team: None,
            user: None,
            role: None,
            detail: None,
            version: EVENT_VERSION,
        }])
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("newer than this engine reads"),
        "{err:#}"
    );

    // The server notices (it re-reads the directory every few seconds), raises the metric, and keeps
    // serving the directory as it was: dash, never applied as revoked, still reads.
    let t = Instant::now();
    loop {
        let (status, _, body) = search(url, "", Some(&dash)).await;
        assert_eq!(status, 200, "the change was applied: {body}");
        let (_, text) = get(&metrics, None).await;
        if sample(&text, "memstore_directory_blocked") == Some(1.0) {
            assert_eq!(
                sample(&text, "memstore_directory_blocked_event_version"),
                Some((EVENT_VERSION + 1) as f64),
                "{text}"
            );
            assert!(
                sample(&text, "memstore_directory_unsupported_events_total")
                    .is_some_and(|n| n >= 1.0),
                "{text}"
            );
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "the server never noticed:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let (status, _, body) = search(url, "", Some(&dash)).await;
    assert_eq!(status, 200, "{body}");
    let (status, _, body) = search(
        url,
        "?org=acme",
        Some(&id_token(&issuer, "bob@acme.com", 0)),
    )
    .await;
    assert_eq!(status, 200, "members still read: {body}");
    // Directory writes are refused (fail closed), and the server is still up.
    let (status, body) = post(
        &format!("{url}/admin"),
        Some(ADMIN_KEY),
        &json!({"op": "create_org", "org": "initech"}),
    )
    .await;
    assert_ne!(
        status, 200,
        "a write planned against a stale directory: {body}"
    );
    let view = admin(url, ADMIN_KEY, json!({"op": "show"})).await;
    let orgs = view["view"].as_array().unwrap();
    assert!(orgs.iter().all(|o| o != "initech"), "{view}");
    assert!(orgs.iter().any(|o| o == "acme"), "{view}");
    let view = admin(url, ADMIN_KEY, json!({"op": "show", "org": "acme"})).await;
    assert!(view["view"]["keys"].get("dash").is_some(), "{view}");
    // The check says why.
    let check = admin(url, ADMIN_KEY, json!({"op": "check_directory"})).await;
    assert!(
        check["check"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p.as_str().unwrap().contains("newer than this engine reads")),
        "{check}"
    );
    let (status, _) = get(url, None).await;
    assert_eq!(status, 200, "the server is up");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_operator_sees_outsiders_refusals_and_an_org_admin_is_refused_them() {
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let s = start(dir.path(), &issuer, Config::default()).await;
    let url = s.url.as_str();
    two_orgs(url).await;
    let (alice, bob, gary) = (
        id_token(&issuer, "alice@acme.com", 0),
        id_token(&issuer, "bob@acme.com", 0),
        id_token(&issuer, "gary@globex.com", 0),
    );
    // An outsider whose name carries a forged line.
    let eve = id_token(
        &issuer,
        "xeve@evil.example\n2001-01-01T00:00:00Z  refusal  svc:platform  xforged",
        0,
    );
    let (reader, create) = new_key("acme", "dash", "reader");
    admin(url, &alice, create).await;

    // Refusals of no org: an outsider probing acme, anonymous callers, a key nobody issued.
    let (status, _, _) = search(url, "?org=acme", Some(&gary)).await;
    assert_eq!(status, 403);
    let (status, _, _) = search(url, "?org=acme", Some(&eve)).await;
    assert!(status == 403 || status == 401, "{status}");
    let (status, _, _) = search(url, "?org=acme", None).await;
    assert_eq!(status, 401);
    let (status, _, _) = search(url, "?org=acme", Some(BOGUS_KEY)).await;
    assert_eq!(status, 401);
    // And one of acme's: a member selecting a team she isn't in.
    let (status, _, _) = search(url, "?org=acme&team=sales", Some(&bob)).await;
    assert_eq!(status, 403);

    // The refused callers: an org's admin, over HTTP and with the CLI; a member; a key.
    let ask = json!({"op": "audit", "operator": true});
    for (who, bearer) in [("alice", &alice), ("bob", &bob), ("a key", &reader)] {
        let (status, body) = post(&format!("{url}/admin"), Some(bearer), &ask).await;
        assert_eq!(status, 403, "{who} read the operator's audit: {body}");
        assert!(!body.contains("gary"), "{body}");
    }
    let alice_home = tempfile::tempdir().unwrap();
    let (ok, _, err) = memstore(
        alice_home.path(),
        &[
            "config",
            "set-context",
            "acme",
            "--server",
            url,
            "--org",
            "acme",
            "--use",
        ],
    );
    assert!(ok, "{err}");
    let creds = json!({url: {"user": "alice@acme.com", "issuer": issuer, "id_token": alice,
                             "expires_at": now_secs() + 3600}});
    std::fs::write(
        alice_home.path().join("credentials.json"),
        creds.to_string(),
    )
    .unwrap();
    let (ok, out, err) = memstore(alice_home.path(), &["audit", "--operator", "--json"]);
    assert!(!ok, "alice read the operator's audit:\n{out}");
    assert!(!out.contains("gary"), "{out}");
    assert!(err.contains("operator"), "{err}");
    // Her refusals name no org: they are no row of acme's, and the operator sees them.
    let events = acme_audit(url).await;
    assert!(
        !events.iter().any(|e| e["reason"] == "operator_only"),
        "{events:?}"
    );

    // The operator, signed in with the admin key, reads the rows of no org.
    let ops = tempfile::tempdir().unwrap();
    let (ok, out, err) = memstore(
        ops.path(),
        &["auth", "login", "--server", url, "--api-key", ADMIN_KEY],
    );
    assert!(ok, "{out}\n{err}");
    let (ok, as_json, err) = memstore(ops.path(), &["audit", "--operator", "--json"]);
    assert!(ok, "{err}");
    let rows: Vec<Value> = as_json
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(rows.iter().all(|e| e["org"].is_null()), "{rows:?}");
    let has = |actor: &str, status: i64, reason: &str| {
        rows.iter().any(|e| {
            e["kind"] == "refusal"
                && e["actor"] == actor
                && e["status"] == status
                && e["reason"] == reason
                && e["path"] == "/search"
        })
    };
    assert!(has("gary@globex.com", 403, "not_member"), "{rows:?}");
    assert!(has("-", 401, "no_credential"), "{rows:?}");
    assert!(has("-", 401, "unauthenticated"), "{rows:?}");
    assert!(
        rows.iter().any(|e| e["actor"] == "alice@acme.com"
            && e["reason"] == "operator_only"
            && e["status"] == 403
            && e["path"] == "/admin"
            && e["count"] == 2),
        "the org admin's refusals (HTTP and CLI): {rows:?}"
    );
    // acme's own rows are acme's: not here.
    assert!(
        !rows
            .iter()
            .any(|e| e["actor"] == "bob@acme.com" && e["reason"] == "not_member"),
        "{rows:?}"
    );
    assert!(
        !rows.iter().any(|e| e["actor"] == "key:acme/dash"),
        "{rows:?}"
    );
    // As text: one line per event, every field escaped; no key, no forged line.
    let (ok, text, err) = memstore(ops.path(), &["audit", "--operator"]);
    assert!(ok, "{err}");
    assert!(
        text.contains(
            "refusal  gary@globex.com  403 /search: not a member of the org or team selected"
        ),
        "{text}"
    );
    assert!(
        text.contains("refusal  -  401 /search: no credential"),
        "{text}"
    );
    assert!(
        text.lines().all(|l| !l.starts_with("2001-01-01")),
        "a forged line:\n{text}"
    );
    for secret in [BOGUS_KEY, "xsecretbogus", "\t"] {
        assert!(
            !text.contains(secret) && !as_json.contains(secret),
            "{secret:?}:\n{text}"
        );
    }
    // An org filter makes no sense here.
    let (ok, _, err) = memstore(ops.path(), &["audit", "--operator", "--org", "acme"]);
    assert!(!ok, "{err}");
}
