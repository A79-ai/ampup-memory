//! The audit log, end to end: a real `memstore serve` over HTTP on a local catalog, a stand-in identity
//! provider, and the `memstore` binary.
//!
//! An org admin makes changes, a person signs in, a service key reads, and outsiders are refused; then
//! `memstore audit --org` shows each of those with its actor and time, to the org's admins (and the
//! operator) only. A member, a key and another org's admin are refused it, another org's admin sees none
//! of this org's events in their own, and nothing in the audit is a token, a key, a key's hash or memory.
//!
//! Sign-ins, refusals and key use are buffered and written in batches: nothing is written per request,
//! what is buffered is written on shutdown, and a write that fails never fails a request.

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
        &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("fixtures/idp_key.pem")).unwrap(),
    )
    .unwrap()
}

/// The identity provider's public side: OpenID discovery and its signing key.
async fn start_idp() -> String {
    let port = free_port();
    let issuer = format!("http://127.0.0.1:{port}");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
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
                                    "n": include_str!("fixtures/idp_key.n").trim(), "e": "AQAB"}]})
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

/// A server on a fresh local catalog: the operator's admin key, people from `issuer`, audit events
/// written every `flush`, and stopped by `shutdown`.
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

/// A key for `org`, and the change that creates it.
fn new_key(org: &str, name: &str, role: &str) -> (String, String, Value) {
    let k = format!("msk_{}{}", uuid::Uuid::new_v4().simple(), name);
    let sha = auth::hex(&sha2::Sha256::digest(k.as_bytes()));
    let change =
        json!({"op": "create_key", "org": org, "name": name, "role": role, "sha256": sha.clone()});
    (k, sha, change)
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

    // The operator creates two orgs; acme's admin invites a member and creates a key.
    admin(
        url,
        ADMIN_KEY,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    admin(
        url,
        ADMIN_KEY,
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
    )
    .await;
    admin(
        url,
        &alice,
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
    )
    .await;
    let (dash, dash_sha, create) = new_key("acme", "dash", "reader");
    admin(url, &alice, create).await;
    // A memory in acme, which the audit must never repeat.
    let ep = Episode::new("note", b"xsecretmemo owner note", &["*"]);
    let f = Fact::new("deal:xsecretmemo", "owner", "xsecretmemo").from_episodes(&[&ep]);
    let acme = Scope::org("acme").unwrap();
    s.store.ensure_scope(&acme).await.unwrap();
    s.store.commit(&acme, "test", &[ep], &[f]).await.unwrap();

    // Bob signs in (twice in the hour: one sign-in), the key reads, outsiders are refused.
    for _ in 0..2 {
        let (status, body) = search(url, "?org=acme", Some(&bob), "xsecretmemo").await;
        assert_eq!(status, 200, "{body}");
    }
    for _ in 0..2 {
        let (status, body) = search(url, "", Some(&dash), "xsecretquery").await;
        assert_eq!(status, 200, "{body}");
    }
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "search_memory", "arguments": {"query": "xsecretquery"}}});
    let (status, body) = post(&format!("{url}/mcp"), Some(&dash), &call).await;
    assert_eq!(status, 200, "{body}");
    let (status, _) = search(url, "?org=acme", Some(&gary), "xsecretquery").await;
    assert_eq!(status, 403, "gary is not in acme");
    let (status, _) = search(url, "?org=acme", Some(BOGUS_KEY), "xsecretquery").await;
    assert_eq!(status, 401);
    let (status, _) = search(url, "?org=acme", None, "xsecretquery").await;
    assert_eq!(status, 401);

    // Nothing was written per request: the events wait in the server's buffer.
    let fresh = Store::new(s.catalog.clone());
    assert!(
        fresh.audit_rows().await.unwrap().is_empty(),
        "audit events were written per request"
    );

    // Alice reads acme's audit with the CLI, signed in as herself.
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
    let creds = json!({url: {"user": "alice@acme.com", "issuer": issuer, "id_token": alice,
                             "expires_at": now_secs() + 3600}});
    std::fs::write(home.path().join("credentials.json"), creds.to_string()).unwrap();
    let (ok, as_json, err) = memstore(home.path(), &["audit", "--org", "acme", "--json"]);
    assert!(ok, "{err}");
    let events: Vec<Value> = as_json
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let hour_ago = chrono::Utc::now() - chrono::Duration::hours(1);
    for e in &events {
        assert_eq!(e["org"], "acme", "{e}");
        assert!(!e["actor"].as_str().unwrap().is_empty(), "{e}");
        let at = chrono::DateTime::parse_from_rfc3339(e["at"].as_str().unwrap()).unwrap();
        assert!(at > hour_ago - chrono::Duration::hours(1), "{e}");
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
        !changes
            .iter()
            .any(|e| e["detail"].as_str().unwrap().contains("globex")),
        "another org's changes: {changes:?}"
    );
    // Sign-ins: once per person per hour.
    assert_eq!(
        of(&events, "signin", Some("bob@acme.com")).len(),
        1,
        "{events:?}"
    );
    assert_eq!(
        of(&events, "signin", Some("bob@acme.com"))[0]["detail"],
        "through the server's identity provider"
    );
    assert_eq!(
        of(&events, "signin", Some("alice@acme.com")).len(),
        1,
        "{events:?}"
    );
    // Key use: counts per path in the hour.
    let uses = of(&events, "key", Some("key:acme/dash"));
    let reads = |path: &str| {
        uses.iter()
            .find(|e| e["path"] == path)
            .map(|e| (e["reads"].as_i64().unwrap(), e["writes"].as_i64().unwrap()))
    };
    assert_eq!(reads("/search"), Some((2, 0)), "{uses:?}");
    assert_eq!(reads("/mcp search_memory"), Some((1, 0)), "{uses:?}");
    assert!(uses.iter().all(|e| e["scope"] == "org:acme"), "{uses:?}");
    // Refusals: the outsider who selected acme, and the callers no credential proved.
    let refusals = of(&events, "refusal", None);
    let gary_refused = of(&events, "refusal", Some("gary@globex.com"));
    assert_eq!(gary_refused.len(), 1, "{refusals:?}");
    assert_eq!(gary_refused[0]["status"], 403);
    assert_eq!(gary_refused[0]["path"], "/search");
    assert!(
        gary_refused[0]["detail"]
            .as_str()
            .unwrap()
            .contains("not a member of org acme"),
        "{refusals:?}"
    );
    let anonymous = of(&events, "refusal", Some("-"));
    assert!(
        anonymous
            .iter()
            .any(|e| e["status"] == 401 && e["detail"] == "unknown api key"),
        "{refusals:?}"
    );
    assert!(
        anonymous
            .iter()
            .any(|e| e["status"] == 401 && e["detail"] == "no caller credential"),
        "{refusals:?}"
    );

    // The same, as text, and one kind at a time.
    let (ok, text, err) = memstore(home.path(), &["audit", "--org", "acme"]);
    assert!(ok, "{err}");
    for want in [
        "change   alice@acme.com  create reader key dash for acme",
        "signin   bob@acme.com  through the server's identity provider",
        "key      key:acme/dash  /search on org:acme: 2 reads, 0 writes in the hour",
        "refusal  gary@globex.com  403 /search: gary@globex.com is not a member of org acme",
    ] {
        assert!(text.contains(want), "{want:?} not in:\n{text}");
    }
    let (ok, only, err) = memstore(
        home.path(),
        &["audit", "--org", "acme", "--kind", "refusal", "--json"],
    );
    assert!(ok, "{err}");
    assert!(!only.trim().is_empty());
    for l in only.lines() {
        assert_eq!(
            serde_json::from_str::<Value>(l).unwrap()["kind"],
            "refusal",
            "{l}"
        );
    }
    // `--since` bounds it: nothing but this hour's key use happened in the last 0 seconds.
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

    // Refused callers: a member, the org's own key, and another org's admin.
    let ask = json!({"op": "audit", "org": "acme"});
    let (status, body) = audit_http(url, &bob, ask.clone()).await;
    assert_eq!(status, 403, "a member read the audit: {body}");
    let (status, body) = audit_http(url, &dash, ask.clone()).await;
    assert_eq!(status, 403, "a key read the audit: {body}");
    let (status, body) = audit_http(url, &gary, ask.clone()).await;
    assert_eq!(status, 403, "another org's admin read the audit: {body}");
    let (status, _) = audit_http(url, BOGUS_KEY, ask.clone()).await;
    assert_eq!(status, 401);
    // The CLI says so too, as bob.
    let creds = json!({url: {"user": "bob@acme.com", "issuer": issuer, "id_token": bob,
                             "expires_at": now_secs() + 3600}});
    let bob_home = tempfile::tempdir().unwrap();
    let (ok, _, _) = memstore(
        bob_home.path(),
        &["config", "set-context", "acme", "--server", url, "--use"],
    );
    assert!(ok);
    std::fs::write(bob_home.path().join("credentials.json"), creds.to_string()).unwrap();
    let (ok, out, err) = memstore(bob_home.path(), &["audit", "--org", "acme"]);
    assert!(!ok, "bob read the audit: {out}");
    assert!(err.contains("403"), "{err}");

    // Gary's own org's audit holds none of acme's events, not even his refusal there.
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

    // Acme's audit now shows each refused audit read, attributed to acme; the operator may read it.
    let (status, now) = audit_http(url, ADMIN_KEY, ask.clone()).await;
    assert_eq!(status, 200, "{now}");
    let events = now["events"].as_array().unwrap().clone();
    let refused_read = |actor: &str| {
        of(&events, "refusal", Some(actor))
            .iter()
            .any(|e| e["path"] == "/admin" && e["status"] == 403)
    };
    assert!(refused_read("bob@acme.com"), "{now}");
    assert!(refused_read("key:acme/dash"), "{now}");
    assert!(refused_read("gary@globex.com"), "{now}");

    // No token, key, key hash or memory anywhere in what the audit shows.
    let shown = format!("{as_json}{text}{only}{now}{recent}{theirs}{out}{err}");
    for secret in [
        dash.as_str(),
        dash_sha.as_str(),
        alice.as_str(),
        bob.as_str(),
        gary.as_str(),
        ADMIN_KEY,
        BOGUS_KEY,
        "SECRETPLAINTEXT",
        "xsecretmemo",
        "xsecretquery",
    ] {
        assert!(!shown.contains(secret), "{secret} in the audit");
    }
    // Nor in what is stored.
    let rows = format!(
        "{:?}",
        Store::new(s.catalog.clone()).audit_rows().await.unwrap()
    );
    for secret in [
        dash.as_str(),
        dash_sha.as_str(),
        bob.as_str(),
        BOGUS_KEY,
        "xsecretquery",
    ] {
        assert!(!rows.contains(secret), "{secret} stored in the audit table");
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
        assert_eq!(search(&s.url, "?org=acme", None, "x").await.0, 401);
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
        (refusal.org.as_deref(), refusal.count),
        (Some("acme"), 3),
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
    // The audit still answers, with the changes, and says what isn't written yet.
    let (status, v) = audit_http(&s.url, &alice, json!({"op": "audit", "org": "acme"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(
        v["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "change" && e["detail"] == "create org acme"),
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
