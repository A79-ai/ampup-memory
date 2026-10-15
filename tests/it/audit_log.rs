//! The audit log, end to end: a real `memstore serve` over HTTP on a local catalog, a stand-in identity
//! provider, and the `memstore` binary.
//!
//! An org admin makes changes, a person signs in, service keys (directory keys, an imported file key, a
//! file key) read, and callers are refused; then `memstore audit --org` shows each of those with its actor
//! and time, to the org's admins (and the operator) only. A member, a key, a file key acting as an admin
//! and another org's admin are refused it; another org's admin sees none of this org's events.
//!
//! An event is an org's only if its caller belongs to the org: an outsider probing the org, or an anonymous
//! caller naming it, leaves nothing in its audit (it is recorded under no org). Nothing a caller types is
//! stored (only route templates, known tools and reason codes), names are shown escaped, and nothing in
//! the audit is a token, a key, a key's hash or memory.
//!
//! Sign-ins, refusals and key use are buffered and written in batches: nothing is written per request,
//! an audit read writes at most every few seconds (and shows the buffer in between), what is buffered is
//! written on shutdown, and a write that fails never fails a request.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const CLIENT_ID: &str = "memstore-cli";
const ADMIN_KEY: &str = "msk_platform_admin_for_audit";
/// A bearer no one issued: refused, and never written down.
const BOGUS_KEY: &str = "msk_bogus_SECRETPLAINTEXT_never_logged";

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

/// A person's ID token from the stand-in identity provider, as if they had signed in.
fn id_token(issuer: &str, user: &str) -> String {
    let now = now_secs();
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
    store: Store,
    done: tokio::task::JoinHandle<anyhow::Result<()>>,
}

/// Two of the operator's keys file rows (non-admin, deprecated by the directory): Hal's CI key, which the
/// operator imports into acme, and a key acting as Ivy, an acme admin, that stays in the file.
const HAL_FILE_KEY: &str = "msk_hal_ci_file_key_for_audit_0001";
const IVY_FILE_KEY: &str = "msk_ivy_file_key_for_audit_0002";

fn sha(k: &str) -> String {
    auth::hex(&sha2::Sha256::digest(k.as_bytes()))
}

/// A server on a fresh local catalog: the operator's admin key and two file keys, people from `issuer`,
/// audit events written every `flush`, and stopped by `shutdown`.
async fn start(
    dir: &Path,
    issuer: &str,
    flush: Duration,
    shutdown: Option<Arc<tokio::sync::Notify>>,
) -> Server {
    let catalog = platform::local(&format!("file://{}", dir.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    serve_on(catalog, store, issuer, flush, shutdown).await
}

async fn serve_on(
    catalog: Arc<dyn iceberg::Catalog>,
    store: Store,
    issuer: &str,
    flush: Duration,
    shutdown: Option<Arc<tokio::sync::Notify>>,
) -> Server {
    let keys = json!([
        {"id": "platform", "sha256": sha(ADMIN_KEY), "user": "svc:platform", "admin": true},
        {"id": "Hal-CI", "sha256": sha(HAL_FILE_KEY), "user": "hal@acme.com"},
        {"id": "Ivy-CI", "sha256": sha(IVY_FILE_KEY), "user": "ivy@acme.com"},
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
    let done = tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog.clone()),
            token_auth: Some(auth),
            audit_flush: Some(flush),
            shutdown,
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
        store,
        done,
    }
}

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

/// A POST with `bearer` (none: no credential): the HTTP status and the raw answer.
async fn post(url: &str, bearer: Option<&str>, body: &Value) -> (u16, String) {
    let mut r = CLIENT.post(url).body(body.to_string());
    if let Some(b) = bearer {
        r = r.bearer_auth(b);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

async fn admin(server: &str, bearer: &str, change: Value) {
    let (status, body) = post(&format!("{server}/admin"), Some(bearer), &change).await;
    assert_eq!(status, 200, "{change}: {body}");
}

/// A key for `org`, its sha256, and the change that creates it (the server hashes the key it is sent).
fn new_key(org: &str, name: &str, role: &str) -> (String, String, Value) {
    let k = format!("msk_{}{}", uuid::Uuid::new_v4().simple(), name);
    let change = json!({"op": "create_key", "org": org, "name": name, "role": role, "key": k});
    (k.clone(), sha(&k), change)
}

/// `/search` for `text` as `bearer`, selecting `sel` (`?org=acme`).
async fn search(server: &str, sel: &str, bearer: Option<&str>, text: &str) -> (u16, String) {
    post(
        &format!("{server}/search{sel}"),
        bearer,
        &json!({"data": [[0, text, 5]]}),
    )
    .await
}

/// The `audit` op through `/admin`: the HTTP status and the answer.
async fn audit_http(server: &str, bearer: &str, req: Value) -> (u16, Value) {
    let (status, body) = post(&format!("{server}/admin"), Some(bearer), &req).await;
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

/// acme's audit as its operator sees it, over HTTP.
async fn acme_events(server: &str) -> Vec<Value> {
    let (status, v) = audit_http(server, ADMIN_KEY, json!({"op": "audit", "org": "acme"})).await;
    assert_eq!(status, 200, "{v}");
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

/// A config dir signed in to `url` as `user` with their ID token, pointed at org acme.
fn signed_in(url: &str, issuer: &str, user: &str, token: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let (ok, _, err) = memstore(
        home.path(),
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
    let creds = json!({url: {"user": user, "issuer": issuer, "id_token": token,
                             "expires_at": now_secs() + 3600}});
    std::fs::write(home.path().join("credentials.json"), creds.to_string()).unwrap();
    home
}

/// The events of one kind (by actor, when given).
fn of<'a>(events: &'a [Value], kind: &str, actor: Option<&str>) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|e| e["kind"] == kind && actor.is_none_or(|a| e["actor"] == a))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn org_admins_see_who_changed_access_signed_in_was_refused_and_used_keys() {
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    // Written only when an audit is read (or on shutdown): never per request.
    let s = start(dir.path(), &issuer, Duration::from_secs(3600), None).await;
    let url = s.url.as_str();
    let (alice, bob, gary) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "bob@acme.com"),
        id_token(&issuer, "gary@globex.com"),
    );

    // The operator creates two orgs; acme's admin invites people and creates a key; the operator imports
    // Hal's file key into acme.
    for (org, admin_user) in [("acme", "alice@acme.com"), ("globex", "gary@globex.com")] {
        admin(
            url,
            ADMIN_KEY,
            json!({"op": "create_org", "org": org, "admin": admin_user}),
        )
        .await;
    }
    admin(
        url,
        &alice,
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com"}, {"user": "hal@acme.com"}, {"user": "ivy@acme.com", "role": "admin"}]}),
    )
    .await;
    // A name with a newline and a forged line in it, from an admin: shown escaped, never as a line.
    admin(
        url,
        &alice,
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "xmallory@acme.com\n2001-01-01T00:00:00Z  change   svc:platform  xforged"}]}),
    )
    .await;
    let (dash, dash_sha, create) = new_key("acme", "dash", "reader");
    admin(url, &alice, create).await;
    admin(
        url,
        ADMIN_KEY,
        json!({"op": "import_keys", "org": "acme", "role": "reader",
               "keys": [{"id": "Hal-CI", "sha256": sha(HAL_FILE_KEY), "user": "hal@acme.com"}]}),
    )
    .await;
    // The operator snapshots the directory: the audit still shows every change, from the whole log.
    admin(url, ADMIN_KEY, json!({"op": "snapshot"})).await;
    // A memory in acme, which the audit must never repeat.
    let ep = Episode::new("note", b"xsecretmemo owner note", &["*"]);
    let f = Fact::new("deal:xsecretmemo", "owner", "xsecretmemo").from_episodes(&[&ep]);
    let acme = Scope::org("acme").unwrap();
    s.store.ensure_scope(&acme).await.unwrap();
    s.store.commit(&acme, "test", &[ep], &[f]).await.unwrap();

    // Bob signs in (twice in the hour: one sign-in), the keys read.
    for _ in 0..2 {
        let (status, body) = search(url, "?org=acme", Some(&bob), "xsecretmemo").await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = search(url, "", Some(&dash), "xsecretquery").await;
        assert_eq!(status, 200, "{body}");
    }
    let (status, body) = search(url, "", Some(HAL_FILE_KEY), "xsecretquery").await;
    assert_eq!(status, 200, "the imported file key: {body}");
    let (status, body) = search(url, "?org=acme", Some(IVY_FILE_KEY), "xsecretquery").await;
    assert_eq!(status, 200, "the file key: {body}");
    let call = |tool: &str| {
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": tool, "arguments": {"query": "xsecretquery"}}})
    };
    let (status, body) = post(&format!("{url}/mcp"), Some(&dash), &call("search_memory")).await;
    assert_eq!(status, 200, "{body}");
    // A tool name with a newline in it: recorded as `/mcp other`.
    let (status, _) = post(
        &format!("{url}/mcp"),
        Some(&dash),
        &call("xinjecttool\n2001-01-01 forged"),
    )
    .await;
    assert_eq!(status, 200);

    // Refusals. A member who selects a team she isn't in: acme's. Outsiders and anonymous callers, whatever
    // org they name: no org's.
    let (status, _) = search(url, "?org=acme&team=xinjectteam", Some(&bob), "x").await;
    assert_eq!(status, 403);
    let (status, _) = search(url, "?org=acme", Some(&gary), "xsecretquery").await;
    assert_eq!(status, 403, "gary is not in acme");
    let (status, _) = post(
        &format!("{url}/admin"),
        Some(&gary),
        &json!({"op": "create_team", "org": "acme", "team": "xinjectteam"}),
    )
    .await;
    assert_eq!(status, 403, "gary may not change acme");
    let (status, _) = search(url, "?org=acme", Some(BOGUS_KEY), "xsecretquery").await;
    assert_eq!(status, 401);
    let (status, _) = search(url, "?org=acme", None, "xsecretquery").await;
    assert_eq!(status, 401);
    let (status, _) = search(url, "?org=xinjectorg%0Aforged", None, "x").await;
    assert_eq!(status, 401);
    let r = CLIENT
        .post(format!("{url}/xinjectpath?org=acme"))
        .header("origin", "https://xinjectorigin.example")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "an origin not allowed");

    // Nothing was written per request: the events wait in the server's buffer.
    assert!(
        Store::new(s.catalog.clone())
            .audit_rows()
            .await
            .unwrap()
            .is_empty(),
        "audit events were written per request"
    );

    // Alice reads acme's audit with the CLI, signed in as herself.
    let home = signed_in(url, &issuer, "alice@acme.com", &alice);
    let (ok, as_json, err) = memstore(home.path(), &["audit", "--org", "acme", "--json"]);
    assert!(ok, "{err}");
    let events: Vec<Value> = as_json
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let two_hours_ago = chrono::Utc::now() - chrono::Duration::hours(2);
    for e in &events {
        assert_eq!(e["org"], "acme", "{e}");
        assert!(!e["actor"].as_str().unwrap().is_empty(), "{e}");
        let at = chrono::DateTime::parse_from_rfc3339(e["at"].as_str().unwrap()).unwrap();
        assert!(at > two_hours_ago, "{e}");
    }
    // Changes: who made them, from the directory's own log.
    let changes = of(&events, "change", None);
    let said = |actor: &str, what: &str| {
        changes
            .iter()
            .any(|e| e["actor"] == actor && e["detail"].as_str().unwrap().contains(what))
    };
    assert!(said("svc:platform", "create org acme"), "{changes:?}");
    assert!(
        said("alice@acme.com", "bob@acme.com is member of acme"),
        "{changes:?}"
    );
    assert!(
        said("alice@acme.com", "create reader key dash for acme"),
        "{changes:?}"
    );
    assert!(
        said(
            "svc:platform",
            "import file key Hal-CI (hal@acme.com) as reader key hal_ci"
        ),
        "{changes:?}"
    );
    // Sign-ins: once per person per hour.
    let bob_in = of(&events, "signin", Some("bob@acme.com"));
    assert_eq!(bob_in.len(), 1, "{events:?}");
    assert_eq!(
        bob_in[0]["detail"],
        "through the server's identity provider"
    );
    assert_eq!(
        of(&events, "signin", Some("alice@acme.com")).len(),
        1,
        "{events:?}"
    );
    // Key use: counts per route in the hour, for directory keys, imported file keys and file keys.
    let reads = |actor: &str, path: &str| {
        of(&events, "key", Some(actor))
            .iter()
            .find(|e| e["path"] == path)
            .map(|e| (e["reads"].as_i64().unwrap(), e["writes"].as_i64().unwrap()))
    };
    assert_eq!(
        reads("key:acme/dash", "/search"),
        Some((2, 0)),
        "{events:?}"
    );
    assert_eq!(
        reads("key:acme/dash", "/mcp search_memory"),
        Some((1, 0)),
        "{events:?}"
    );
    assert_eq!(
        reads("key:acme/dash", "/mcp other"),
        Some((1, 0)),
        "{events:?}"
    );
    assert_eq!(
        reads("key:acme/hal_ci", "/search"),
        Some((1, 0)),
        "{events:?}"
    );
    assert_eq!(reads("file:Ivy-CI", "/search"), Some((1, 0)), "{events:?}");
    // Refusals: only the member's. The outsider's probes and the anonymous ones are no row of acme's.
    let refusals = of(&events, "refusal", None);
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    let r = refusals[0];
    assert_eq!(
        (&r["actor"], &r["status"], &r["path"], &r["reason"]),
        (
            &json!("bob@acme.com"),
            &json!(403),
            &json!("/search"),
            &json!("not_member")
        ),
        "{r}"
    );

    // As text: one line per event, every field escaped.
    let (ok, text, err) = memstore(home.path(), &["audit", "--org", "acme"]);
    assert!(ok, "{err}");
    for want in [
        "change   alice@acme.com  create reader key dash for acme",
        "signin   bob@acme.com  through the server's identity provider",
        "key      key:acme/dash  /search on org:acme: 2 reads, 0 writes in the hour",
        "refusal  bob@acme.com  403 /search: not a member of the org or team selected",
    ] {
        assert!(text.contains(want), "{want:?} not in:\n{text}");
    }
    assert!(
        text.lines().all(|l| !l.starts_with("2001-01-01")),
        "a forged line:\n{text}"
    );
    assert!(!text.contains('\t') && !as_json.contains('\t'));
    let (ok, only, err) = memstore(
        home.path(),
        &["audit", "--org", "acme", "--kind", "refusal", "--json"],
    );
    assert!(ok, "{err}");
    for l in only.lines() {
        assert_eq!(
            serde_json::from_str::<Value>(l).unwrap()["kind"],
            "refusal",
            "{l}"
        );
    }
    // `since_secs` bounds it: nothing but this hour's key use happened in the last 0 seconds.
    let (status, recent) = audit_http(
        url,
        &alice,
        json!({"op": "audit", "org": "acme", "since_secs": 0}),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        recent["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["kind"] == "key"),
        "{recent}"
    );

    // Reads within a few seconds don't make the server write again: a new event shows from the buffer,
    // and isn't in the table yet.
    tokio::time::sleep(memstore::audit::FORCED_GAP).await;
    acme_events(url).await; // writes
    let (status, _) = search(url, "?org=acme&team=xother", Some(&bob), "x").await;
    assert_eq!(status, 403);
    let events = acme_events(url).await; // doesn't
    let bobs: i64 = of(&events, "refusal", Some("bob@acme.com"))
        .iter()
        .map(|e| e["count"].as_i64().unwrap())
        .sum();
    assert_eq!(bobs, 2, "the buffered refusal shows: {events:?}");
    let written = Store::new(s.catalog.clone()).audit_rows().await.unwrap();
    assert_eq!(
        written
            .iter()
            .filter(|e| e.kind == memstore::audit::Kind::Refusal && e.actor == "bob@acme.com")
            .map(|e| e.count)
            .sum::<i64>(),
        1,
        "a forced write within 5 seconds of the last"
    );

    // Refused callers: a member, the org's own key, a file key acting as an acme admin, another org's admin.
    let ask = json!({"op": "audit", "org": "acme"});
    for (who, bearer) in [
        ("a member", bob.as_str()),
        ("a key", dash.as_str()),
        ("an imported file key", HAL_FILE_KEY),
        ("a file key acting as an admin", IVY_FILE_KEY),
        ("another org's admin", gary.as_str()),
    ] {
        let (status, body) = audit_http(url, bearer, ask.clone()).await;
        assert_eq!(status, 403, "{who} read the audit: {body}");
    }
    let (status, _) = audit_http(url, BOGUS_KEY, ask.clone()).await;
    assert_eq!(status, 401);
    // The whole directory's snapshot and check are the operator's: never an org admin's or a key's.
    for op in ["snapshot", "check_directory"] {
        for (who, bearer) in [
            ("an org admin", alice.as_str()),
            ("a key", dash.as_str()),
            ("a file key acting as an admin", IVY_FILE_KEY),
        ] {
            let (status, body) =
                post(&format!("{url}/admin"), Some(bearer), &json!({"op": op})).await;
            assert_eq!(status, 403, "{who} ran {op}: {body}");
        }
        let (status, body) =
            post(&format!("{url}/admin"), Some(ADMIN_KEY), &json!({"op": op})).await;
        assert_eq!(status, 200, "{op}: {body}");
    }
    let bob_home = signed_in(url, &issuer, "bob@acme.com", &bob);
    let (ok, out, err) = memstore(bob_home.path(), &["audit", "--org", "acme"]);
    assert!(!ok, "bob read the audit: {out}");
    assert!(err.contains("403"), "{err}");

    // Gary's own org's audit holds none of acme's events, and acme's none of his.
    let (status, theirs) = audit_http(url, &gary, json!({"op": "audit", "org": "globex"})).await;
    assert_eq!(status, 200, "{theirs}");
    let theirs_events = theirs["events"].as_array().unwrap();
    assert!(!theirs_events.is_empty());
    assert!(
        theirs_events.iter().all(|e| e["org"] == "globex"),
        "{theirs}"
    );
    for leak in ["acme", "bob@", "alice@", "dash"] {
        assert!(
            !theirs.to_string().contains(leak),
            "{leak} in globex's audit: {theirs}"
        );
    }
    tokio::time::sleep(memstore::audit::FORCED_GAP).await;
    let events = acme_events(url).await;
    let refused_read = |actor: &str, reason: &str| {
        of(&events, "refusal", Some(actor))
            .iter()
            .any(|e| e["path"] == "/admin" && e["status"] == 403 && e["reason"] == reason)
    };
    assert!(refused_read("bob@acme.com", "audit_denied"), "{events:?}");
    assert!(
        refused_read("key:acme/dash", "service_key_admin"),
        "{events:?}"
    );
    assert!(
        refused_read("key:acme/hal_ci", "service_key_admin"),
        "{events:?}"
    );
    assert!(
        refused_read("ivy@acme.com", "service_key_admin"),
        "{events:?}"
    );
    assert!(
        of(&events, "refusal", None)
            .iter()
            .all(|e| e["actor"] != "gary@globex.com" && e["actor"] != "-"),
        "an outsider's or anonymous refusal in acme's audit: {events:?}"
    );
    // They are recorded, under no org.
    let rows = Store::new(s.catalog.clone()).audit_rows().await.unwrap();
    let unowned: Vec<_> = rows
        .iter()
        .filter(|e| e.kind == memstore::audit::Kind::Refusal && e.org.is_none())
        .collect();
    for actor in ["gary@globex.com", "-"] {
        assert!(
            unowned.iter().any(|e| e.actor == actor),
            "{actor}'s refusals: {rows:?}"
        );
    }
    assert!(
        rows.iter()
            .filter(|e| e.kind == memstore::audit::Kind::Refusal)
            .filter(|e| e.actor == "gary@globex.com" || e.actor == "-")
            .all(|e| e.org.is_none()),
        "{rows:?}"
    );

    // No token, key, key hash, memory or caller-typed string anywhere in what is shown or stored.
    let stored = format!("{rows:?}");
    let shown = format!(
        "{as_json}{text}{only}{recent}{theirs}{out}{err}{}",
        json!(events)
    );
    for secret in [
        dash.as_str(),
        dash_sha.as_str(),
        alice.as_str(),
        bob.as_str(),
        gary.as_str(),
        ADMIN_KEY,
        BOGUS_KEY,
        HAL_FILE_KEY,
        IVY_FILE_KEY,
        "SECRETPLAINTEXT",
        "xsecretmemo",
        "xsecretquery",
    ] {
        assert!(!shown.contains(secret), "{secret} in the audit");
        assert!(
            !stored.contains(secret),
            "{secret} stored in the audit table"
        );
    }
    for injected in [
        "xinjecttool",
        "xinjectteam",
        "xinjectorg",
        "xinjectpath",
        "xinjectorigin",
        "forged",
    ] {
        assert!(
            !stored.contains(injected),
            "{injected} stored in the audit table"
        );
        // ("forged" is in a member's name, a directory change acme's admin made: shown, escaped.)
        assert!(
            injected == "forged" || !shown.contains(injected),
            "{injected} in the audit"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn audit_events_are_written_on_shutdown_and_a_failing_write_fails_no_request() {
    let issuer = start_idp().await;

    // A server that writes only on shutdown: what it buffered lands then, refusals counted, not repeated.
    let dir = tempfile::tempdir().unwrap();
    let stop = Arc::new(tokio::sync::Notify::new());
    let s = start(
        dir.path(),
        &issuer,
        Duration::from_secs(3600),
        Some(stop.clone()),
    )
    .await;
    admin(
        &s.url,
        ADMIN_KEY,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    let (key, _, create) = new_key("acme", "ci", "reader");
    admin(&s.url, ADMIN_KEY, create).await;
    for _ in 0..3 {
        assert_eq!(
            search(&s.url, "?org=acme&team=nope", Some(&key), "x")
                .await
                .0,
            403
        );
        assert_eq!(search(&s.url, "", Some(&key), "x").await.0, 200);
    }
    assert!(
        Store::new(s.catalog.clone())
            .audit_rows()
            .await
            .unwrap()
            .is_empty()
    );
    stop.notify_one();
    tokio::time::timeout(Duration::from_secs(30), s.done)
        .await
        .expect("server stopped")
        .unwrap()
        .unwrap();
    let rows = Store::new(s.catalog.clone()).audit_rows().await.unwrap();
    let refusal = rows
        .iter()
        .find(|e| e.kind == memstore::audit::Kind::Refusal)
        .expect("refusals written on shutdown");
    assert_eq!(
        (
            refusal.org.as_deref(),
            refusal.actor.as_str(),
            refusal.count
        ),
        (Some("acme"), "key:acme/ci", 3),
        "{rows:?}"
    );
    let used = rows
        .iter()
        .find(|e| e.kind == memstore::audit::Kind::Key)
        .expect("key use written on shutdown");
    assert_eq!((used.actor.as_str(), used.reads), ("key:acme/ci", 3));

    // A catalog that won't take the audit table's rows (one with a column the server never writes):
    // every write fails, and every request is answered as if nothing happened.
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let blocker = iceberg::spec::Schema::builder()
        .with_fields(vec![Arc::new(iceberg::spec::NestedField::required(
            1,
            "blocker",
            iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::String),
        ))])
        .build()
        .unwrap();
    catalog
        .create_table(
            &iceberg::NamespaceIdent::new("memory_system".into()),
            iceberg::TableCreation::builder()
                .name("audit".into())
                .schema(blocker)
                .build(),
        )
        .await
        .unwrap();
    let s = serve_on(catalog, store, &issuer, Duration::from_millis(200), None).await;
    admin(
        &s.url,
        ADMIN_KEY,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    let (key, _, create) = new_key("acme", "ci", "reader");
    admin(&s.url, ADMIN_KEY, create).await;
    let alice = id_token(&issuer, "alice@acme.com");
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(2) {
        assert_eq!(search(&s.url, "?org=acme", None, "x").await.0, 401);
        let (status, body) = search(&s.url, "", Some(&key), "x").await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = search(&s.url, "?org=acme", Some(&alice), "x").await;
        assert_eq!(status, 200, "{body}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // The audit still answers, with the changes and the events kept in the buffer, and says what isn't
    // written yet.
    let (status, v) = audit_http(&s.url, &alice, json!({"op": "audit", "org": "acme"})).await;
    assert_eq!(status, 200, "{v}");
    let events = v["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "change" && e["detail"] == "create org acme"),
        "{v}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "key" && e["actor"] == "key:acme/ci"),
        "{v}"
    );
    assert!(
        v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("aren't written yet")),
        "{v}"
    );
}
