//! Holes found in hardening the server, each driven end to end on a real
//! `memstore serve` over HTTP and a local catalog, with the caller who must be refused refused:
//!
//! - a file key the keys file gives an org admin's name reads and manages nothing of the org: it reads the
//!   server's own scope, and changes no keys, members, identity provider or schema;
//! - a member who writes the same text as someone else's `remember_memory` episode writes an episode of
//!   their own: they can't re-ACL (hide or widen) the other author's episode;
//! - an org's admin can't name another org's `env:AMPUP_MEMORY_IDP_SECRET_…` variable as their client
//!   secret, which the server would then hand out as theirs;
//! - an org's admin can't make the server fetch from internal hosts (loopback, the private network,
//!   the cloud's metadata service) through their provider's issuer, its keys' URL or a redirect, and the
//!   refusal reads the same whether or not the host is up; nor can a member through a web page they import
//!   (`/learn`'s `url`), which is refused before anything is fetched, in the same words, and files nothing;
//! - an org's schema is read by its members and set only by its admins (not a member, another org's admin
//!   or a service key), over `/admin`, `/browse` and the CLI; a dry run sets nothing;
//! - the keys file is read again when it changes: a key taken out stops working within seconds, a new one
//!   works, and a file that doesn't parse keeps the keys last read and says so;
//! - one bearer is one caller on every server: a directory key made with a file key's plaintext (through a
//!   server whose keys file doesn't hold it) is that directory key where the file does hold it too;
//! - removing a person (from the org or a team, or forgetting them) revokes the keys imported in their name,
//!   and a key whose person a planner from before left behind reads nothing; only the operator imports, and
//!   only the rows its server's keys file holds;
//! - an org that requires its own provider takes no other sign-in: not the server's provider or an app's
//!   JWT, only its provider and its own keys; and file keys aren't imported into it;
//! - a server that reads every request through the directory takes no non-admin file key: it imports those
//!   a directory key reads just as much as, and refuses and names the rest;
//! - a member's view of their org is themselves, the whole view is its admins';
//! - closure groups pushed for an email don't reach a sign-in through an org's own provider, which
//!   says what the email is;
//! - an email that only lower-cases to a member's by Unicode rules (a Kelvin sign for k) is not that member;
//! - a request's body is read only once its headers prove who sent it: an unknown caller is refused with the
//!   body unread, here and for an org another cell serves;
//! - a batch costs its rows in rate-limit tokens, and how many requests a caller (and the server) has under
//!   way at once is capped;
//! - an org's identity provider, which can mint any name, can't fill the audit's refusals with its names;
//! - a non-admin file key is imported into the directory only as a key reading just what it reads (its user in
//!   one org, none of its teams, no groups), on a server reading every request through the directory; revoked
//!   there it is refused with no restart and never imported again; the others stay the file's, reported by id;
//! - sign-in discovery names the server's configured URL, never the request's `Host`, and a server with
//!   sign-in won't start beyond this machine without one.
//! - a provisioner key (a sign-up service's) creates an org, binds it to its Auth0 Organization once, mints it an
//!   ingest key, sets any org's limits and reads back the orgs it created, and does nothing else: no deleting,
//!   no other org, no existing name, no other key role, no members, settings or schema, and no route but
//!   `/admin`, not even one that only reads; an org's own admin can't set its limits. The one org it lets people
//!   into is one that opens its traces: one plain member at a time, never an admin, a team or a change of role.
//! - what became of a pull request (`/sessions/prs`) reaches every session of an org that links it only through the
//!   org's own connector (its ingest key, as the GitHub App's webhook sends it), once however often it is sent: a
//!   member's event reaches their own sessions alone, and another org's connector, a team's ingest key and the
//!   connector acting for someone reach none of the org's.

use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const CLIENT_ID: &str = "memstore-cli";
const ADMIN_KEY: &str = "msk_platform_admin_for_security_review";
/// A plain (non-admin) file key the operator's keys file gives alice's name.
const ALICE_FILE_KEY: &str = "msk_file_key_in_alices_name_for_review";
/// File keys in bob's, carol's, dan's and erin's names (acme's members).
const BOB_FILE_KEY: &str = "msk_file_key_in_bobs_name_for_the_review";
const CAROL_FILE_KEY: &str = "msk_file_key_in_carols_name_for_the_review";
const DAN_FILE_KEY: &str = "msk_file_key_in_dans_name_for_the_review";
const ERIN_FILE_KEY: &str = "msk_file_key_in_erins_name_for_the_review";
/// The keys file's provisioner key: a sign-up service creating orgs for the people who sign up.
const PROVISIONER_KEY: &str = "msk_provisioner_key_for_the_security_review";
/// Another sign-up service's provisioner key.
const OTHER_PROVISIONER_KEY: &str = "msk_another_provisioner_key_for_the_review";
/// The app's JWTs (`AMPUP_MEMORY_JWT_SECRET`): its users' identity, passed on.
const APP_SECRET: &str = "the-app-jwt-secret-for-the-security-review";
const APP_ISSUER: &str = "https://app.example";
const ACME_SECRET: &str = "acme-cli-client-secret-value";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn sha(k: &str) -> String {
    auth::hex(&sha2::Sha256::digest(k.as_bytes()))
}

/// A person's ID token from the stand-in identity provider, for the server's own client.
fn id_token(issuer: &str, user: &str) -> String {
    id_token_for(issuer, user, CLIENT_ID)
}

/// A person's ID token from the stand-in identity provider, issued to client `aud` (an org's own).
fn id_token_for(issuer: &str, user: &str, aud: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("k1".into());
    jsonwebtoken::encode(
        &header,
        &json!({"iss": issuer, "aud": aud, "sub": format!("sub-{user}"), "email": user,
                "email_verified": true, "iat": now, "exp": now + 3600}),
        &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("../fixtures/idp_key.pem"))
            .unwrap(),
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

/// A server on a fresh local catalog: orgs `acme` (alice its admin; bob and carol members) and
/// `globex` (gary its admin). Its keys file holds the operator's admin key and a plain file key in
/// alice's name; its environment holds acme's client secret. Returns (server URL, issuer, catalog dir).
async fn start() -> (String, String, tempfile::TempDir) {
    start_with(true).await
}

/// [`start`]; `local_issuers`: orgs' providers may be on this machine (`AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS`).
async fn start_with(local_issuers: bool) -> (String, String, tempfile::TempDir) {
    let (s, issuer, dir, _) = start_on(local_issuers).await;
    (s, issuer, dir)
}

/// [`start_with`], its options as `tune` makes them.
async fn start_tuned(
    local_issuers: bool,
    tune: impl FnOnce(Options) -> Options,
) -> (String, String, tempfile::TempDir) {
    let (s, issuer, dir, _) = start_on_tuned(local_issuers, tune).await;
    (s, issuer, dir)
}

/// [`start_with`], also returning the catalog (to start another server on).
async fn start_on(
    local_issuers: bool,
) -> (
    String,
    String,
    tempfile::TempDir,
    std::sync::Arc<dyn iceberg::Catalog>,
) {
    start_on_tuned(local_issuers, |o| o).await
}

/// [`start_on`], its options as `tune` makes them.
async fn start_on_tuned(
    local_issuers: bool,
    tune: impl FnOnce(Options) -> Options,
) -> (
    String,
    String,
    tempfile::TempDir,
    std::sync::Arc<dyn iceberg::Catalog>,
) {
    let dir = tempfile::tempdir().unwrap();
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    Store::new(catalog.clone())
        .ensure_scope(&Scope::Org)
        .await
        .unwrap();
    let s = serve_on(
        &catalog,
        dir.path(),
        "keys.json",
        &keys_file_rows(),
        &issuer,
        local_issuers,
        tune,
    )
    .await;
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com"}, {"user": "carol@acme.com"},
            {"user": "dan@acme.com"}, {"user": "erin@acme.com"}]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
    ] {
        let (status, body) = post(&s, "/admin", ADMIN_KEY, &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    (s, issuer, dir, catalog)
}

/// The keys file's rows: the operator's admin key and a plain file key in each of acme's people's names.
fn keys_file_rows() -> Value {
    json!([
        {"id": "platform", "sha256": sha(ADMIN_KEY), "user": "svc:platform", "admin": true},
        {"id": "alicefile", "sha256": sha(ALICE_FILE_KEY), "user": "alice@acme.com"},
        {"id": "bobfile", "sha256": sha(BOB_FILE_KEY), "user": "bob@acme.com"},
        {"id": "carolfile", "sha256": sha(CAROL_FILE_KEY), "user": "carol@acme.com"},
        {"id": "danfile", "sha256": sha(DAN_FILE_KEY), "user": "dan@acme.com"},
        {"id": "erinfile", "sha256": sha(ERIN_FILE_KEY), "user": "erin@acme.com"},
        {"id": "signup", "sha256": sha(PROVISIONER_KEY), "user": "svc:signup", "provisioner": true},
        {"id": "signup2", "sha256": sha(OTHER_PROVISIONER_KEY), "user": "svc:signup2", "provisioner": true},
    ])
}

/// A server on `catalog` whose keys file (`file` in `dir`, holding `keys`, looked at every 200 ms) is its own,
/// signing people in through `issuer` and taking the app's JWTs. Returns its URL once it answers.
async fn serve_on(
    catalog: &std::sync::Arc<dyn iceberg::Catalog>,
    dir: &std::path::Path,
    file: &str,
    keys: &Value,
    issuer: &str,
    local_issuers: bool,
    tune: impl FnOnce(Options) -> Options,
) -> String {
    let path = dir.join(file);
    std::fs::write(&path, keys.to_string()).unwrap();
    let jwt = auth::JwtConfig::new(
        auth::KeySource::Secret(APP_SECRET.into()),
        auth::JwtOptions::new(APP_ISSUER, "memstore"),
    )
    .unwrap();
    let mut token_auth = TokenAuth::from_keys_file(&path, Some(jwt))
        .unwrap()
        .reload_every(Duration::from_millis(200));
    if local_issuers {
        token_auth = token_auth.allow_local_issuers();
    }
    let token_auth = token_auth.with_oidc(
        OidcConfig::discover(issuer, vec![CLIENT_ID.into()])
            .await
            .unwrap(),
    );
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        tune(Options {
            catalog: Some(catalog.clone()),
            token_auth: Some(token_auth),
            secret_env: Some(
                [(
                    "AMPUP_MEMORY_IDP_SECRET_ACME".to_string(),
                    ACME_SECRET.to_string(),
                )]
                .into(),
            ),
            ..Default::default()
        }),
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

/// An app's JWT for `user` (the app passes on who its user is).
fn app_jwt(user: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &json!({"iss": APP_ISSUER, "aud": "memstore", "sub": user, "email": user, "exp": now + 3600}),
        &jsonwebtoken::EncodingKey::from_secret(APP_SECRET.as_bytes()),
    )
    .unwrap()
}

/// `/me` with `bearer`, selecting org `org`: its status and answer (`scope` is the scope it gets, `refused`
/// why not).
async fn me_in(server: &str, bearer: &str, org: &str) -> (u16, Value) {
    post(server, &format!("/me?org={org}"), bearer, &json!({})).await
}

/// Poll `check` every 100 ms until it holds, for at most 10 s; whether it did.
async fn within<F: std::future::Future<Output = bool>>(mut check: impl FnMut() -> F) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// One client for every request. Building one loads the system's root certificates, which on a loaded machine took
/// 1 s to 7 s: a test timing a request timed that, and a check polled [`within`] its 10 s got a poll or two. It keeps
/// no connection between requests, as a client per request didn't.
static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap()
});

/// A POST with `bearer`: the HTTP status and the JSON answer.
async fn post(server: &str, path: &str, bearer: &str, body: &Value) -> (u16, Value) {
    let r = CLIENT
        .post(format!("{server}{path}"))
        .bearer_auth(bearer)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_key_in_an_org_admin_s_name_reads_and_manages_nothing_of_the_org() {
    let (s, issuer, _dir) = start().await;
    let alice = id_token(&issuer, "alice@acme.com");

    // The file key acts as alice in this server's own scope, and is bound to no org: alice's org is not its.
    let (status, me) = post(&s, "/me", ALICE_FILE_KEY, &json!({})).await;
    assert_eq!(status, 200, "{me}");
    assert_eq!(me["user"], "alice@acme.com", "{me}");
    assert_eq!(me["scope"], "org", "{me}");
    assert!(
        me["memberships"].as_object().is_none_or(|m| m.is_empty()),
        "a keys-file key is a member of its user's orgs: {me}"
    );
    let (status, me) = me_in(&s, ALICE_FILE_KEY, "acme").await;
    assert_eq!(status, 200, "{me}");
    assert!(
        me["scope"].is_null(),
        "a keys-file key reads its user's org: {me}"
    );
    assert!(
        me["refused"].as_str().unwrap().contains("keys-file key"),
        "{me}"
    );

    // Every change to the org is refused, whatever name the keys file gives it. Each of these would hand its
    // holder the org for good (a directory key that outlives the file key, a new admin, the org's sign-in
    // redirected to a provider of their own, the memory's schema).
    let key = format!("msk_{}backdoor", uuid::Uuid::new_v4().simple());
    let changes = [
        json!({"op": "create_key", "org": "acme", "name": "backdoor", "role": "writer", "key": key}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "mallory@evil.com", "role": "admin"}]}),
        json!({"op": "add_member", "org": "acme", "user": "mallory@evil.com", "role": "admin"}),
        json!({"op": "remove_member", "org": "acme", "user": "bob@acme.com"}),
        json!({"op": "set_provider", "org": "acme", "provider": {"kind": "oidc", "issuer": issuer,
               "client_ids": ["evil-cli"], "groups_claim": "groups", "required": true}}),
        json!({"op": "set_schema", "org": "acme", "schema": "sales"}),
    ];
    for change in &changes {
        let (status, body) = post(&s, "/admin", ALICE_FILE_KEY, change).await;
        assert_eq!(status, 403, "{change}: {body}");
    }
    // Nor does it read the org's view.
    let (status, body) = post(
        &s,
        "/admin",
        ALICE_FILE_KEY,
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    assert_eq!(
        status, 403,
        "a keys-file key read its user's org's view: {body}"
    );
    let (_, view) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    let view = view["view"].clone();
    assert!(view["keys"].get("backdoor").is_none(), "{view}");
    assert!(view["members"].get("mallory@evil.com").is_none(), "{view}");
    assert!(view["members"].get("bob@acme.com").is_some(), "{view}");
    assert!(view.get("provider").is_none(), "{view}");

    // Alice herself, signed in as a person, still runs her org.
    let (status, body) = post(&s, "/admin", &alice, &changes[0]).await;
    assert_eq!(status, 200, "{body}");
    // Taking facts back by id over `/admin` is a local server's own caller's: neither the org's admin nor the
    // operator's key does it here (they run `retract-facts` as the catalog's owner).
    let retract = json!({"op": "retract_facts", "org": "acme", "fact_ids": ["f1"]});
    for bearer in [alice.as_str(), ADMIN_KEY] {
        let (status, body) = post(&s, "/admin", bearer, &retract).await;
        assert_eq!(status, 403, "retract_facts on a hosted server: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("local server"),
            "{body}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provisioner_key_sets_up_only_the_orgs_it_creates() {
    let (s, issuer, _dir) = start().await;
    let admin = |change: Value| {
        let s = s.clone();
        async move { post(&s, "/admin", PROVISIONER_KEY, &change).await }
    };
    let ingest = format!("msk_{}signup", uuid::Uuid::new_v4().simple());

    // What it is for: a new org for someone who signed up, bound to their Auth0 Organization, an ingest key,
    // limits, and the org read back.
    for change in [
        json!({"op": "create_org", "org": "trial", "admin": "pat@example.com"}),
        json!({"op": "set_auth0_org", "org": "trial", "auth0_org": "org_trial"}),
        json!({"op": "create_key", "org": "trial", "name": "ingest", "role": "ingest", "key": ingest}),
        json!({"op": "set_limits", "org": "trial", "max_episodes": 1000,
               "monthly_model_tokens": 2000000, "expires_at": "2099-01-01T00:00:00Z"}),
    ] {
        let (status, body) = admin(change.clone()).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let (status, shown) = admin(json!({"op": "show", "org": "trial"})).await;
    assert_eq!(status, 200, "{shown}");
    assert_eq!(shown["view"]["created_by"], "provisioner:signup", "{shown}");
    assert_eq!(
        shown["limits"],
        json!({"monthly_model_tokens": 2000000, "max_episodes": 1000, "expires_at": "2099-01-01T00:00:00Z"}),
        "{shown}"
    );
    assert_eq!(shown["usage"]["model_tokens"], 0, "{shown}");
    // The same from the directory alone: its limits (`standing`), and only the fields asked for.
    let (status, standing) = admin(json!({"op": "standing", "org": "trial"})).await;
    assert_eq!(status, 200, "{standing}");
    assert_eq!(standing["limits"], shown["limits"], "{standing}");
    let (status, some) =
        admin(json!({"op": "show", "org": "trial", "fields": ["created_by", "members"]})).await;
    assert_eq!(status, 200, "{some}");
    assert_eq!(
        some,
        json!({"view": {"created_by": "provisioner:signup", "members": {"pat@example.com": "admin"}}}),
        "{some}"
    );
    // An omitted limit is unchanged, a null one removed.
    let (status, body) =
        admin(json!({"op": "set_limits", "org": "trial", "expires_at": null})).await;
    assert_eq!(status, 200, "{body}");
    let (_, shown) = admin(json!({"op": "show", "org": "trial"})).await;
    assert_eq!(shown["limits"]["expires_at"], Value::Null, "{shown}");
    assert_eq!(shown["limits"]["max_episodes"], 1000, "{shown}");
    // An org bound to its Auth0 Organization as it is created is the provisioner's too.
    let (status, body) = admin(json!({"op": "create_org", "org": "trial2",
        "admin": "sam@example.com", "auth0_org": "org_trial2"}))
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, shown) = admin(json!({"op": "show", "org": "trial2"})).await;
    assert_eq!(status, 200, "{shown}");
    assert_eq!(shown["view"]["created_by"], "provisioner:signup", "{shown}");
    assert_eq!(shown["view"]["auth0_org"], "org_trial2", "{shown}");
    // It sets any org's limits (moving an org between plans), not only its own.
    let (status, body) =
        admin(json!({"op": "set_limits", "org": "acme", "max_episodes": 50})).await;
    assert_eq!(status, 200, "{body}");
    // It gives an org it created a built-in schema while the org has none; sent again, or another one, the org
    // keeps the first and nothing is committed.
    let (status, body) =
        admin(json!({"op": "set_schema", "org": "trial", "schema": "software_team"})).await;
    assert_eq!(status, 200, "{body}");
    for again in ["software_team", "sales"] {
        let (status, body) =
            admin(json!({"op": "set_schema", "org": "trial", "schema": again})).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["changes"], json!([]), "{body}");
    }
    let (_, got) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "get_schema", "org": "trial", "history": true}),
    )
    .await;
    assert_eq!(got["schema"]["name"], "software_team", "{got}");
    assert_eq!(got["history"].as_array().map(Vec::len), Some(1), "{got}");

    // Everything else is refused. Each would let a sign-up service reach beyond the orgs it set up: an org that
    // exists already, another org's keys or binding, a key that reads or writes, people, settings, another org's
    // schema or one it wrote itself or proposed, an org gone.
    let other = format!("msk_{}other", uuid::Uuid::new_v4().simple());
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "mallory@evil.com"}),
        json!({"op": "delete_org", "org": "trial"}),
        json!({"op": "set_auth0_org", "org": "trial", "auth0_org": "org_other"}),
        json!({"op": "set_auth0_org", "org": "trial", "auth0_org": null}),
        json!({"op": "set_auth0_org", "org": "acme", "auth0_org": "org_acme"}),
        json!({"op": "create_key", "org": "acme", "name": "ingest", "role": "ingest", "key": other}),
        json!({"op": "create_key", "org": "trial", "name": "w", "role": "writer", "key": other}),
        json!({"op": "create_key", "org": "trial", "name": "r", "role": "reader", "key": other}),
        json!({"op": "create_key", "org": "trial", "name": "d", "role": "directory", "key": other}),
        json!({"op": "revoke_key", "org": "trial", "name": "ingest"}),
        json!({"op": "invite", "org": "trial", "members": [{"user": "mallory@evil.com", "role": "admin"}]}),
        json!({"op": "add_member", "org": "trial", "user": "mallory@evil.com", "role": "admin"}),
        json!({"op": "remove_member", "org": "trial", "user": "pat@example.com"}),
        json!({"op": "set_settings", "org": "trial", "settings": {}}),
        json!({"op": "set_schema", "org": "acme", "schema": "software_team"}),
        json!({"op": "set_schema", "org": "trial2", "schema": {"name": "mine", "types": {"x": {}}}}),
        json!({"op": "set_schema", "org": "trial2", "schema": "sales", "propose": true}),
        json!({"op": "set_provider", "org": "trial", "provider": {"kind": "oidc", "issuer": issuer,
               "client_ids": ["evil-cli"], "required": true}}),
        json!({"op": "show", "org": "acme"}),
        json!({"op": "show"}),
        json!({"op": "show", "org": "acme", "fields": ["members"]}),
        json!({"op": "standing", "org": "acme"}),
    ] {
        let (status, body) = admin(change.clone()).await;
        assert_eq!(status, 403, "{change}: {body}");
    }
    // People join an org that opens its traces through it, one plain member at a time; no other org, though it
    // created it, and never as an admin, in a team, several at once, or by anything but a plain email.
    let let_in =
        |org: &str, members: Value| json!({"op": "invite", "org": org, "members": members});
    let lee = json!([{"user": "lee@example.com"}]);
    for org in ["trial", "acme"] {
        let (status, body) = admin(let_in(org, lee.clone())).await;
        assert_eq!(status, 403, "{org}: {body}");
    }
    let traces =
        |on: bool| json!({"op": "set_settings", "org": "trial2", "settings": {"open_traces": on}});
    let (status, body) = post(&s, "/admin", ADMIN_KEY, &traces(true)).await;
    assert_eq!(status, 200, "{body}");
    for members in [
        json!([{"user": "mallory@evil.com", "role": "admin"}]),
        json!([{"user": "sam@example.com", "role": "viewer"}]),
        json!([{"user": "mallory@evil.com", "teams": ["core"]}]),
        json!([{"user": "mallory@evil.com"}, {"user": "eve@evil.com"}]),
        json!([{"user": "mallory evil@evil.com"}]),
        json!([]),
    ] {
        let (status, body) = admin(let_in("trial2", members.clone())).await;
        assert_eq!(status, 403, "{members}: {body}");
    }
    for who in ["lee@example.com", "sam@example.com"] {
        let (status, body) = admin(let_in("trial2", json!([{"user": who}]))).await;
        assert_eq!(status, 200, "{who}: {body}");
    }
    let (status, body) =
        admin(json!({"op": "remove_member", "org": "trial2", "user": "lee@example.com"})).await;
    assert_eq!(status, 403, "{body}");
    // Someone an admin removed isn't let back in this way.
    let who = "kit@example.com";
    let (status, body) = admin(let_in("trial2", json!([{"user": who}]))).await;
    assert_eq!(status, 200, "{body}");
    let out = json!({"op": "remove_member", "org": "trial2", "user": who});
    let (status, body) = post(&s, "/admin", ADMIN_KEY, &out).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = admin(let_in("trial2", json!([{"user": who}]))).await;
    assert_eq!(status, 403, "{body}");
    // The org closed again takes no one more.
    let (status, body) = post(&s, "/admin", ADMIN_KEY, &traces(false)).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = admin(let_in("trial2", json!([{"user": "eve@evil.com"}]))).await;
    assert_eq!(status, 403, "{body}");
    let (_, shown) = admin(json!({"op": "show", "org": "trial2", "fields": ["members"]})).await;
    assert_eq!(
        shown["view"]["members"],
        json!({"sam@example.com": "admin", "lee@example.com": "member"}),
        "{shown}"
    );
    // Another provisioner key sets up only its own orgs, not this one's; it sets limits, as on any org.
    let (status, body) =
        admin(json!({"op": "create_org", "org": "trial4", "admin": "kim@example.com"})).await;
    assert_eq!(status, 200, "{body}");
    for change in [
        json!({"op": "set_auth0_org", "org": "trial4", "auth0_org": "org_theirs"}),
        json!({"op": "create_key", "org": "trial", "name": "theirs", "role": "ingest", "key": other}),
        json!({"op": "set_schema", "org": "trial2", "schema": "sales"}),
        json!({"op": "show", "org": "trial"}),
        json!({"op": "show", "org": "trial", "fields": ["members"]}),
        json!({"op": "standing", "org": "trial"}),
    ] {
        let (status, body) = post(&s, "/admin", OTHER_PROVISIONER_KEY, &change).await;
        assert_eq!(status, 403, "{change}: {body}");
    }
    let (status, body) = post(
        &s,
        "/admin",
        OTHER_PROVISIONER_KEY,
        &json!({"op": "set_limits", "org": "trial", "max_episodes": 1000}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // Nothing of the default org's, limits included.
    let (status, body) =
        admin(json!({"op": "set_limits", "org": "default", "max_episodes": 1})).await;
    assert_eq!(status, 403, "{body}");
    // A provisioner key's row is never imported as an org's key, even by the operator.
    let signup = keys_file_rows()
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "signup")
        .unwrap()
        .clone();
    let (status, body) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "import_keys", "org": "trial", "role": "ingest", "keys": [signup]}),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("provisioner key"),
        "{body}"
    );
    // An org's admin must be a person's plain email.
    let (status, body) = admin(json!({"op": "create_org", "org": "trial3"})).await;
    assert_eq!(status, 400, "{body}");
    // No route but /admin: not even the routes that only read, on which the operator's admin key reads an org it
    // selects, in an org it created or any other.
    for path in [
        "/me",
        "/search",
        "/ingest?org=trial",
        "/mcp",
        "/search?org=acme",
        "/query?org=acme",
        "/lessons?org=acme",
        "/facts/list?org=acme",
        "/advice/list?org=trial",
        "/episode?org=trial",
        "/browse?org=trial",
        "/mcp?org=trial",
    ] {
        let (status, body) = post(&s, path, PROVISIONER_KEY, &json!({})).await;
        assert_eq!(status, 403, "{path}: {body}");
    }
    let (_, view) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "show", "org": "trial"}),
    )
    .await;
    let view = view["view"].clone();
    assert_eq!(view["auth0_org"], "org_trial", "{view}");
    assert!(view["members"].get("mallory@evil.com").is_none(), "{view}");
    assert!(view["keys"].get("w").is_none(), "{view}");

    // An org's own admin doesn't set its limits, nor does a file key in their name; the operator does.
    let alice = id_token(&issuer, "alice@acme.com");
    let limit = json!({"op": "set_limits", "org": "acme", "max_episodes": null});
    for bearer in [alice.as_str(), ALICE_FILE_KEY] {
        let (status, body) = post(&s, "/admin", bearer, &limit).await;
        assert_eq!(status, 403, "{body}");
    }
    // Nor through its settings, which share the change limits are written as.
    let lift = json!({"op": "set_settings", "org": "acme",
        "settings": {"limits": {"max_episodes": null}}});
    let _ = post(&s, "/admin", &alice, &lift).await;
    let (_, shown) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    assert_eq!(shown["limits"]["max_episodes"], 50, "{shown}");
    let (status, body) = post(&s, "/admin", ADMIN_KEY, &limit).await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_org_admin_names_only_their_own_org_s_secret_variable() {
    let (s, issuer, _dir) = start().await;
    let [alice, gary] = ["alice@acme.com", "gary@globex.com"].map(|u| id_token(&issuer, u));
    let provider = |org: &str, var: &str| {
        json!({"op": "set_provider", "org": org, "provider": {"kind": "oidc", "issuer": issuer,
               "client_ids": [format!("{org}-cli")], "client_type": "public",
               "client_secret": format!("env:{var}"),
               "groups_claim": "groups", "required": false}})
    };
    let meta = |org: &'static str| {
        let s = s.clone();
        async move {
            reqwest::get(format!(
                "{s}/.well-known/oauth-protected-resource?org={org}"
            ))
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
        }
    };

    // Gary, globex's admin, points globex's client secret at acme's variable: refused, and the server
    // hands acme's secret out under no org but acme.
    let (status, body) = post(
        &s,
        "/admin",
        &gary,
        &provider("globex", "AMPUP_MEMORY_IDP_SECRET_ACME"),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("not org globex's"),
        "{body}"
    );
    assert!(!meta("globex").await.contains(ACME_SECRET));
    // By the variable's old name (MEMSTORE_IDP_SECRET_ACME, which the server reads as the new): refused too.
    let (status, body) = post(
        &s,
        "/admin",
        &gary,
        &provider("globex", "MEMSTORE_IDP_SECRET_ACME"),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(!meta("globex").await.contains(ACME_SECRET));
    // Nor may any other variable be named by the old prefix.
    let (status, body) = post(
        &s,
        "/admin",
        &gary,
        &provider("globex", "MEMSTORE_SECRET_KEY"),
    )
    .await;
    assert_eq!(status, 403, "{body}");

    // Acme's admin names acme's own variable, and people signing in to acme get it: by its old name too (a
    // reference written before the rename), read from the variable's new name.
    for name in ["MEMSTORE_IDP_SECRET_ACME", "AMPUP_MEMORY_IDP_SECRET_ACME"] {
        let (status, body) = post(&s, "/admin", &alice, &provider("acme", name)).await;
        assert_eq!(status, 200, "{name}: {body}");
        assert!(meta("acme").await.contains(ACME_SECRET), "{name}");
    }
}

/// An org's schema (what its memory is typed with, and which episodes it reads): its members read it, only its
/// admins set it, and a dry run sets nothing. Through `/admin`, `/browse` and the CLI (`org schema`,
/// `org set-schema`), with the caller who must be refused refused each way.
#[tokio::test(flavor = "multi_thread")]
async fn an_org_s_schema_is_read_by_its_members_and_set_by_its_admins() {
    let (s, issuer, dir) = start().await;
    let [alice, bob, gary] =
        ["alice@acme.com", "bob@acme.com", "gary@globex.com"].map(|u| id_token(&issuer, u));
    let schema = |prefixes: &[&str]| {
        json!({"name": "acme", "version": 1,
               "types": {"topic": {"predicates": {"note": {"type": "string"}}}},
               "extract": {"sources": {"prefixes": prefixes}}})
    };
    let set = |s: &Schema, dry: bool| json!({"op": "set_schema", "org": "acme", "schema": s, "dry_run": dry});
    type Schema = Value;
    let (v1, v2) = (
        schema(&["doc:alpha:"]),
        schema(&["doc:alpha:", "doc:beta:"]),
    );
    let get = json!({"op": "get_schema", "org": "acme", "history": true});

    // Nobody but acme's admin sets its schema: not a member, not another org's admin, not a file key in the
    // admin's name.
    for (who, bearer) in [
        ("a member", &bob),
        ("another org's admin", &gary),
        ("a file key", &ALICE_FILE_KEY.to_string()),
    ] {
        let (status, body) = post(&s, "/admin", bearer, &set(&v1, false)).await;
        assert_eq!(status, 403, "{who} set acme's schema: {body}");
    }
    let (_, got) = post(&s, "/admin", &alice, &get).await;
    assert!(got["schema"].is_null(), "a refused set changed it: {got}");

    // The admin sets it. A dry run checks and commits nothing.
    let (status, body) = post(&s, "/admin", &alice, &set(&v1, false)).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(&s, "/admin", &alice, &set(&v2, true)).await;
    assert_eq!(status, 200, "{body}");
    let (_, got) = post(&s, "/admin", &alice, &get).await;
    assert_eq!(
        got["history"].as_array().unwrap().len(),
        1,
        "a dry run set it: {got}"
    );
    let (status, body) = post(&s, "/admin", &alice, &set(&v2, false)).await;
    assert_eq!(status, 200, "{body}");

    // Members read it, with every version oldest first; someone outside the org reads none of it.
    for member in [&alice, &bob] {
        let (status, got) = post(&s, "/admin", member, &get).await;
        assert_eq!(status, 200, "{got}");
        let prefixes = |v: &Value| v["extract"]["sources"]["prefixes"].clone();
        assert_eq!(
            prefixes(&got["schema"]),
            json!(["doc:alpha:", "doc:beta:"]),
            "{got}"
        );
        let history: Vec<Value> = got["history"]
            .as_array()
            .unwrap()
            .iter()
            .map(prefixes)
            .collect();
        assert_eq!(
            history,
            [json!(["doc:alpha:"]), json!(["doc:alpha:", "doc:beta:"])],
            "{got}"
        );
    }
    let (status, body) = post(&s, "/admin", &gary, &get).await;
    assert_eq!(
        status, 403,
        "another org's admin read acme's schema: {body}"
    );
    assert!(body.get("schema").is_none(), "{body}");

    // `/browse` shows the same to a member, and is refused to the outsider selecting acme.
    let browse = |bearer: String| {
        let s = s.clone();
        async move {
            let r = CLIENT
                .post(format!("{s}/browse"))
                .bearer_auth(bearer)
                .header("x-memstore-org", "acme")
                .body(json!({"op": "schema"}).to_string())
                .send()
                .await
                .unwrap();
            (
                r.status().as_u16(),
                r.json::<Value>().await.unwrap_or(Value::Null),
            )
        }
    };
    let (status, got) = browse(bob.clone()).await;
    assert_eq!(status, 200, "{got}");
    assert_eq!(got["history"].as_array().unwrap().len(), 2, "{got}");
    let (status, got) = browse(gary.clone()).await;
    assert!(status == 403 || status == 404, "{status}: {got}");
    assert!(got.get("schema").is_none(), "{got}");

    // What memory saved (`savings`, measured against the holdout, and `reuse`, the estimate from every person's
    // reads) counts every person's sessions: acme's admin reads it, a member and an outsider don't.
    for op in ["savings", "reuse"] {
        let ask = |bearer: String| {
            let s = s.clone();
            async move {
                let r = CLIENT
                    .post(format!("{s}/browse"))
                    .bearer_auth(bearer)
                    .header("x-memstore-org", "acme")
                    .body(json!({"op": op, "days": 7}).to_string())
                    .send()
                    .await
                    .unwrap();
                (
                    r.status().as_u16(),
                    r.json::<Value>().await.unwrap_or(Value::Null),
                )
            }
        };
        let (status, got) = ask(alice.clone()).await;
        assert_eq!(status, 200, "acme's admin was refused {op}: {got}");
        for (who, bearer) in [("a member", &bob), ("another org's admin", &gary)] {
            let (status, got) = ask(bearer.clone()).await;
            assert!(
                (400..500).contains(&status),
                "{who} read {op}: {status} {got}"
            );
            assert!(got.get("days").is_none(), "{who} read {op}: {got}");
        }
    }

    // The CLI, signed in with a key (a person's browser sign-in can't be scripted): the operator's reads and
    // sets; a file key in the org admin's name is refused.
    let file = dir.path().join("schema.json");
    let v3 = schema(&["doc:alpha:", "doc:beta:", "doc:gamma:"]);
    std::fs::write(&file, v3.to_string()).unwrap();
    let cli = |home: &str, args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_ampup-memory"))
            .args(args)
            .env_remove("AMPUP_MEMORY_CALLER_IDENTITY")
            .env_remove("MEMSTORE_CALLER_IDENTITY")
            .env("AMPUP_MEMORY_CONFIG_DIR", dir.path().join(home))
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let path = file.to_str().unwrap();
    for (home, key) in [("operator", ADMIN_KEY), ("file-key", ALICE_FILE_KEY)] {
        let (ok, _, err) = cli(home, &["auth", "login", "--server", &s, "--api-key", key]);
        assert!(ok, "{home} login: {err}");
    }
    let (ok, _, _) = cli("file-key", &["org", "set-schema", "acme", path]);
    assert!(!ok, "a file key set the schema");
    let (_, got) = post(&s, "/admin", &alice, &get).await;
    assert_eq!(got["history"].as_array().unwrap().len(), 2, "{got}");
    let (ok, out, err) = cli("operator", &["org", "schema", "acme", "--history"]);
    assert!(ok, "the operator reads the schema: {err}");
    let read: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(read["history"].as_array().unwrap().len(), 2, "{out}");
    let (ok, out, err) = cli(
        "operator",
        &["org", "set-schema", "acme", path, "--dry-run"],
    );
    assert!(ok && out.starts_with("would: "), "{out}{err}");
    let (_, got) = post(&s, "/admin", &alice, &get).await;
    assert_eq!(
        got["history"].as_array().unwrap().len(),
        2,
        "the CLI's dry run set it: {got}"
    );
    let (ok, out, err) = cli("operator", &["org", "set-schema", "acme", path]);
    assert!(ok, "{out}{err}");
    let (_, got) = post(&s, "/admin", &alice, &get).await;
    assert_eq!(got["history"].as_array().unwrap().len(), 3, "{got}");
    assert_eq!(
        got["schema"]["extract"]["sources"]["prefixes"],
        json!(["doc:alpha:", "doc:beta:", "doc:gamma:"])
    );
}

/// What a refused provider change says, with the issuer it names taken out: everything else must be the
/// same, whatever the host is and whether or not it is up.
fn refusal(body: &Value, issuer: &str) -> String {
    body["error"]
        .as_str()
        .unwrap_or_default()
        .replace(issuer.trim_end_matches('/'), "<issuer>")
}

type Count = std::sync::Arc<std::sync::atomic::AtomicUsize>;

/// A listener that answers nothing and counts who connects: a host that is up.
async fn counting_listener(addr: &str) -> Option<(u16, Count)> {
    let l = tokio::net::TcpListener::bind(addr).await.ok()?;
    let port = l.local_addr().unwrap().port();
    let n = Count::default();
    let seen = n.clone();
    tokio::spawn(async move {
        while let Ok((conn, _)) = l.accept().await {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(conn);
        }
    });
    Some((port, n))
}

/// The operator lets orgs' providers be on these hosts of its own network (`AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS`): a
/// private address is all a listed host is let reach, over https. Loopback, CGNAT, link-local and the metadata
/// service stay refused, listed or not.
fn listing_hosts(o: Options) -> Options {
    let listed = auth::fetch::PrivateIssuers::new(
        "169.254.169.254, [fd00:ec2::254], [fd20:ce::254], 168.63.129.16, 127.0.0.1, localhost, 100.64.0.1, 10.9.9.9",
        None,
    )
    .unwrap();
    Options {
        token_auth: o.token_auth.map(|t| t.allow_private_issuers(listed)),
        ..o
    }
}

/// acme's admin points acme's provider at hosts only the server can reach. Each is refused
/// before anything is fetched (a host that is up sees no connection), quickly (an unreachable private
/// address doesn't wait for a timeout), and in the same words whether the host is up, down or never
/// tried, so the refusals map nothing. The time is the refusal's alone: alice is signed in first, as reading
/// the server's own provider for her first token takes as long as the machine makes it.
#[tokio::test(flavor = "multi_thread")]
async fn an_org_admin_can_t_point_the_provider_at_internal_hosts() {
    // As deployed: no AMPUP_MEMORY_ALLOW_LOCAL_ISSUERS. Some hosts listed as private issuers: the
    // metadata service, loopback and CGNAT among them, which stay refused; the private addresses below
    // aren't listed.
    let (s, issuer, _dir) = start_tuned(false, listing_hosts).await;
    let alice = id_token(&issuer, "alice@acme.com");
    let (status, body) = post(&s, "/me", &alice, &json!({})).await;
    assert_eq!(status, 200, "{body}");
    let (up, connections) = counting_listener("127.0.0.1:0").await.unwrap();
    // The same port on ::1, where the machine has IPv6.
    let up6 = counting_listener(&format!("[::1]:{up}")).await;
    let down = free_port();
    let targets = [
        format!("https://127.0.0.1:{up}"),
        format!("https://127.0.0.1:{down}"),
        format!("https://localhost:{up}"),
        format!("https://[::1]:{up}"),
        format!("https://[::1]:{down}"),
        // 127.0.0.1 written as one decimal number, in octal, in hex, and IPv4-mapped.
        format!("https://2130706433:{up}"),
        format!("https://0177.0.0.1:{up}"),
        format!("https://0x7f.1:{up}"),
        format!("https://[::ffff:127.0.0.1]:{up}"),
        format!("https://0.0.0.0:{up}"),
        format!("https://[::]:{up}"),
        // Another name in the URL's userinfo; the host is 127.0.0.1.
        format!("https://accounts.google.com@127.0.0.1:{up}"),
        "https://10.1.2.3".into(),
        "https://172.16.0.1".into(),
        "https://192.168.0.1".into(),
        "https://100.64.0.1".into(),
        "https://169.254.169.254".into(),
        "https://[::ffff:169.254.169.254]".into(),
        "https://[::ffff:a9fe:a9fe]".into(),
        "https://[fe80::1]".into(),
        "https://[fd00:ec2::254]".into(),
        "https://[fd20:ce::254]".into(),
        "https://168.63.129.16".into(),
        // A listed host opens its one port (443 here), not its others.
        "https://10.9.9.9:8443".into(),
        "https://224.0.0.1".into(),
        // The stand-in provider itself, which works where local providers are allowed.
        issuer.clone(),
    ];
    let mut said = std::collections::BTreeSet::new();
    for target in &targets {
        let change = json!({"op": "set_provider", "org": "acme", "provider": {"kind": "oidc",
            "issuer": target, "client_ids": ["acme-cli"], "groups_claim": "groups", "required": false}});
        let t = Instant::now();
        let (status, body) = post(&s, "/admin", &alice, &change).await;
        assert_eq!(status, 403, "{target}: {body}");
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "{target} took {:?}: was it tried?",
            t.elapsed()
        );
        said.insert(refusal(&body, target));
    }
    assert_eq!(said.len(), 1, "the refusals differ: {said:#?}");
    let said = said.into_iter().next().unwrap();
    assert_eq!(
        said,
        format!(
            "can't use <issuer> as an identity provider: {}",
            auth::fetch::UNREADABLE
        )
    );
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);
    if let Some((_, n)) = up6 {
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
    let (_, view) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    assert!(view["view"].get("provider").is_none(), "{view}");
}

/// A member imports a web page (Studio's Import, `/learn`'s `url` item) from hosts only the server can reach: the
/// machine itself (in every way 127.0.0.1 is written), the private network and the cloud's metadata service. Each is
/// refused before anything is fetched (a host that is up sees no connection), quickly, and in the same words
/// whether the host is up, down or has no name, so the import maps nothing; nothing is filed.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_can_t_import_a_page_from_internal_hosts() {
    // The operator's private issuer hosts are for orgs' providers, never for imports.
    let (s, issuer, _dir) = start_tuned(false, listing_hosts).await;
    let bob = id_token(&issuer, "bob@acme.com");
    let (status, body) = post(&s, "/me", &bob, &json!({})).await;
    assert_eq!(status, 200, "{body}");
    let (up, connections) = counting_listener("127.0.0.1:0").await.unwrap();
    let up6 = counting_listener(&format!("[::1]:{up}")).await;
    let down = free_port();
    let server_port = s.rsplit(':').next().unwrap().trim_end_matches('/');
    let targets = [
        format!("https://127.0.0.1:{up}/runbook"),
        format!("https://127.0.0.1:{down}/runbook"),
        format!("https://localhost:{up}/runbook"),
        format!("https://[::1]:{up}/runbook"),
        format!("https://2130706433:{up}/"),
        format!("https://0177.0.0.1:{up}/"),
        format!("https://0x7f.1:{up}/"),
        format!("https://[::ffff:127.0.0.1]:{up}/"),
        format!("https://0.0.0.0:{up}/"),
        format!("https://accounts.google.com@127.0.0.1:{up}/"),
        // The server itself.
        format!("https://127.0.0.1:{server_port}/me"),
        "https://10.1.2.3/".into(),
        "https://172.16.0.1/".into(),
        "https://192.168.0.1/".into(),
        "https://100.64.0.1/".into(),
        "https://169.254.169.254/latest/meta-data/".into(),
        "https://[::ffff:169.254.169.254]/".into(),
        "https://[fd00:ec2::254]/".into(),
        "https://[fe80::1]/".into(),
        "https://168.63.129.16/machine?comp=goalstate".into(),
        "https://no-such-host.invalid/".into(),
        // A host listed as a private issuer.
        "https://10.9.9.9/".into(),
    ];
    // Five a request, as many as one fetches.
    let mut refused: Vec<Value> = vec![];
    for chunk in targets.chunks(5) {
        let items: Vec<Value> = chunk
            .iter()
            .map(|u| json!({"kind": "url", "url": u}))
            .collect();
        let t = Instant::now();
        let (status, body) =
            post(&s, "/learn", &bob, &json!({"items": items, "for": "team"})).await;
        assert_eq!(status, 200, "{body}");
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "{chunk:?} took {:?}: was any tried?",
            t.elapsed()
        );
        assert_eq!(body["added"], json!([]), "{body}");
        refused.extend(body["refused"].as_array().unwrap().iter().cloned());
    }
    assert_eq!(refused.len(), targets.len(), "{refused:?}");
    let said: std::collections::BTreeSet<&str> = refused
        .iter()
        .map(|r| r["reason"].as_str().unwrap())
        .collect();
    assert_eq!(
        said.into_iter().collect::<Vec<_>>(),
        vec![auth::fetch::NOT_PUBLIC],
        "the refusals differ: {refused:?}"
    );
    // The same over http: refused before anything is resolved.
    let (_, body) = post(
        &s,
        "/learn",
        &bob,
        &json!({"items": [{"kind": "url", "url": format!("http://127.0.0.1:{up}/")}]}),
    )
    .await;
    assert_eq!(
        body["refused"][0]["reason"], "only https links are read",
        "{body}"
    );
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);
    if let Some((_, n)) = up6 {
        assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
    // Nothing was filed under bob's imports.
    let (_, recent) = post(&s, "/learn/status", &bob, &json!({"recent": 50})).await;
    assert_eq!(recent["items"], json!([]), "{recent}");
}

/// A member's Processing panel (`/learn/status {recent}`, kept between polls) lists their own imports alone, never
/// another member's, and an import they forget leaves it at once: on the next poll, and the one after (answered from
/// what was kept), whether or not the panel read it while it was there.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_import_leaves_its_owner_s_import_panel_and_no_one_else_sees_it() {
    let (s, issuer, _dir) = start_with(false).await;
    let (bob, carol) = (
        id_token(&issuer, "bob@acme.com"),
        id_token(&issuer, "carol@acme.com"),
    );
    let add = async |who: &str, text: &str| {
        let (status, body) = post(
            &s,
            "/learn",
            who,
            &json!({"items": [{"kind": "paste", "text": text}], "for": "me"}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        body["added"][0]["episode_id"].as_str().unwrap().to_string()
    };
    let panel = async |who: &str| {
        let (status, body) = post(&s, "/learn/status", who, &json!({"recent": 12})).await;
        assert_eq!(status, 200, "{body}");
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["episode_id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let kept = add(&bob, "The quarry renewal closes in May.").await;
    let gone = add(&bob, "The marshfield invoice is disputed.").await;
    let hers = add(&carol, "The larkspur pilot starts Monday.").await;
    // Each reads their own, twice (the second answered from what the first kept).
    for _ in 0..2 {
        let mine = panel(&bob).await;
        assert!(
            mine.contains(&kept) && mine.contains(&gone) && !mine.contains(&hers),
            "{mine:?}"
        );
        assert_eq!(panel(&carol).await, vec![hers.clone()]);
    }
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "forget_memory", "arguments": {"episode_id": gone}}});
    let (status, body) = post(&s, "/mcp", &bob, &call).await;
    assert_eq!(status, 200, "{body}");
    assert_ne!(body["result"]["isError"], json!(true), "{body}");
    for _ in 0..2 {
        let mine = panel(&bob).await;
        assert!(mine.contains(&kept) && !mine.contains(&gone), "{mine:?}");
        assert_eq!(panel(&carol).await, vec![hers.clone()]);
    }
}

/// What agents paid connectors to read (`connector_answers`, kept between reads) is each reader's own, the admin's
/// every person's, and a session its owner forgets leaves it at once: on the next read and the one after (answered
/// from what was kept), for its owner and the admin alike.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_session_leaves_the_connectors_panel_for_everyone() {
    // Its flush would take the sessions other tests left, whose folders may be gone.
    if !crate::own_process(
        "security_review::a_forgotten_session_leaves_the_connectors_panel_for_everyone",
    ) {
        return;
    }
    let (s, issuer, _dir, catalog) = start_on(false).await;
    let (alice, bob, carol) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "bob@acme.com"),
        id_token(&issuer, "carol@acme.com"),
    );
    let tool = async |who: &str, name: &str, args: Value| {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": name, "arguments": args}});
        let (status, body) = post(&s, "/mcp", who, &call).await;
        assert_eq!(status, 200, "{body}");
        assert_ne!(body["result"]["isError"], json!(true), "{name}: {body}");
        body["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let started = tool(
        &carol,
        "start_session",
        json!({"question": "plan the quillmore launch"}),
    )
    .await;
    let sid = serde_json::from_str::<Value>(&started).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let transcript = "User: plan the quillmore launch\n  tool mcp__quillconn__read_plan {\"id\":\"1\"}\n    -> \
                      [4200 tok] the plan\nClaude: launch planned";
    tool(
        &carol,
        "end_session",
        json!({"session_id": sid, "transcript": transcript, "outcome": "planned"}),
    )
    .await;
    memstore::sessions::flush().await.unwrap();
    let panel = async |who: &str| {
        let (status, body) = post(
            &s,
            "/browse?org=acme",
            who,
            &json!({"op": "connector_answers", "days": 7}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        body.to_string().contains("quillconn")
    };
    let start = Instant::now();
    while !panel(&carol).await {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "carol's connector never listed"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // Each reads it twice (the second answered from what the first kept): carol her own, the admin everyone's, bob
    // none of carol's.
    for _ in 0..2 {
        assert!(panel(&carol).await && panel(&alice).await);
        assert!(!panel(&bob).await, "bob read carol's connector answers");
    }
    // Carol forgets the session's record.
    let store = Store::new(catalog);
    let scope = Scope::org("acme").unwrap();
    let start = Instant::now();
    let record = loop {
        let log = memstore::qa_log::list(&store, &scope, None).await.unwrap();
        if let Some(e) = log
            .iter()
            .find(|l| l.answer_id == sid)
            .and_then(|l| l.episodes.first())
        {
            break e.to_string();
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the session's record never logged"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    tool(&carol, "forget_memory", json!({"episode_id": record})).await;
    for _ in 0..2 {
        assert!(
            !panel(&carol).await,
            "carol's forgotten session still listed for her"
        );
        assert!(
            !panel(&alice).await,
            "carol's forgotten session still listed for the admin"
        );
        assert!(!panel(&bob).await);
    }
}

/// A stand-in provider whose discovery documents, under `/<case>/`, each try to send the server
/// somewhere else: through their keys' URL, or a redirect. `/good/` is a working provider, reached by a
/// redirect from `/hop/`. `up`: a port this machine listens on, sent to as `0.0.0.0` (which reaches it, and
/// which the server must refuse like any address that isn't public). Returns its base URL and when it last
/// answered.
async fn start_tricky_idp(up: u16) -> (String, std::sync::Arc<std::sync::Mutex<Instant>>) {
    let port = free_port();
    let base = format!("http://127.0.0.1:{port}");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let answered = std::sync::Arc::new(std::sync::Mutex::new(Instant::now()));
    let (b, last) = (base.clone(), answered.clone());
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let (b, last) = (b.clone(), last.clone());
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        let (b, last) = (b.clone(), last.clone());
                        async move {
                            let doc =
                                |jwks: &str| (200, None, json!({"issuer": "x", "jwks_uri": jwks}));
                            let to = |loc: &str| (302, Some(loc.to_string()), Value::Null);
                            let path = req
                                .uri()
                                .path()
                                .trim_end_matches("/.well-known/openid-configuration");
                            let (status, location, body) = match path {
                                "/jwks-private" => doc("https://10.0.0.1/jwks"),
                                "/jwks-metadata" => doc("http://169.254.169.254/latest/meta-data/"),
                                "/jwks-mapped" => doc("https://[::ffff:a9fe:a9fe]/jwks"),
                                // 10.0.0.1 as one decimal number.
                                "/jwks-decimal" => doc("https://167772161/jwks"),
                                "/jwks-redirect" => doc(&format!("{b}/keys-elsewhere")),
                                "/keys-elsewhere" => to("http://10.0.0.1/keys"),
                                "/redirect-metadata" => {
                                    to("http://169.254.169.254/latest/meta-data/")
                                }
                                "/redirect-private" => {
                                    to("https://10.0.0.1/.well-known/openid-configuration")
                                }
                                "/jwks-unspecified" => doc(&format!("https://0.0.0.0:{up}/jwks")),
                                "/redirect-unspecified" => to(&format!(
                                    "https://0.0.0.0:{up}/.well-known/openid-configuration"
                                )),
                                "/hop" => to("/good/.well-known/openid-configuration"),
                                "/good" => doc(&format!("{b}/jwks")),
                                "/jwks" => (
                                    200,
                                    None,
                                    json!({"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256",
                                        "n": include_str!("../fixtures/idp_key.n").trim(), "e": "AQAB"}]}),
                                ),
                                _ => (404, None, Value::Null),
                            };
                            let mut r = hyper::Response::builder()
                                .status(status)
                                .header("content-type", "application/json");
                            if let Some(l) = location {
                                r = r.header("location", l);
                            }
                            *last.lock().unwrap() = Instant::now();
                            Ok::<_, hyper::Error>(
                                r.body(Full::new(Bytes::from(body.to_string()))).unwrap(),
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
    (base, answered)
}

/// The operator lists `hosts` as private issuer hosts (`AMPUP_MEMORY_PRIVATE_ISSUER_HOSTS`).
fn listing(hosts: &str) -> impl FnOnce(Options) -> Options {
    let listed = auth::fetch::PrivateIssuers::new(hosts, None).unwrap();
    move |o| Options {
        token_auth: o.token_auth.map(|t| t.allow_private_issuers(listed)),
        ..o
    }
}

/// `org`'s provider: `issuer`, with its own client `client`.
fn provider_of(org: &str, issuer: &str, client: &str) -> Value {
    json!({"op": "set_provider", "org": org, "provider": {"kind": "oidc", "issuer": issuer,
           "client_ids": [client], "groups_claim": "groups", "required": false}})
}

/// A host the operator listed for acme alone (`acme=host:port`) is acme's: globex's admin can't make it
/// globex's provider, before or after acme has, in the words any provider the server can't read gets. Providers
/// on this machine are allowed here (as these tests run them), so the entry alone keeps globex out.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_listed_for_one_org_is_refused_as_another_org_s_provider() {
    let shared = start_idp().await;
    let host = shared.trim_start_matches("http://");
    let (s, issuer, _dir) = start_tuned(true, listing(&format!("acme={host}"))).await;
    let alice = id_token(&issuer, "alice@acme.com");
    let gary = id_token(&issuer, "gary@globex.com");
    let down = format!("http://127.0.0.1:{}", free_port());
    let (status, unreadable) = post(
        &s,
        "/admin",
        &gary,
        &provider_of("globex", &down, "globex-cli"),
    )
    .await;
    assert_eq!(status, 403, "{unreadable}");
    let (status, body) = post(
        &s,
        "/admin",
        &gary,
        &provider_of("globex", &shared, "globex-cli"),
    )
    .await;
    assert_eq!(
        status, 403,
        "globex took a host listed for acme alone: {body}"
    );
    assert_eq!(refusal(&body, &shared), refusal(&unreadable, &down));
    let (status, body) = post(
        &s,
        "/admin",
        &alice,
        &provider_of("acme", &shared, "acme-cli"),
    )
    .await;
    assert_eq!(status, 200, "acme's own host: {body}");
    let (status, body) = post(
        &s,
        "/admin",
        &gary,
        &provider_of("globex", &shared, "globex-cli"),
    )
    .await;
    assert_eq!(
        status, 403,
        "globex took acme's host once acme had read it: {body}"
    );
    assert_eq!(refusal(&body, &shared), refusal(&unreadable, &down));
    // Gary may set globex's provider: one on this machine that isn't listed for another org.
    let globex_idp = start_idp().await;
    let (status, body) = post(
        &s,
        "/admin",
        &gary,
        &provider_of("globex", &globex_idp, "globex-cli"),
    )
    .await;
    assert_eq!(status, 200, "globex's own provider: {body}");
}

/// A host listed for every org, then for acme alone: globex's provider there (set while it was every org's)
/// signs no one in to globex once the operator has narrowed the entry, even after acme's sign-in has read the
/// same issuer. Acme's people still sign in through it.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_listed_for_one_org_signs_no_one_in_to_another() {
    let shared = start_idp().await;
    let host = shared.trim_start_matches("http://").to_string();
    let (s, issuer, dir, catalog) = start_on_tuned(true, listing(&host)).await;
    let alice = id_token(&issuer, "alice@acme.com");
    let gary = id_token(&issuer, "gary@globex.com");
    for (admin, org) in [(&alice, "acme"), (&gary, "globex")] {
        let (status, body) = post(
            &s,
            "/admin",
            admin,
            &provider_of(org, &shared, &format!("{org}-cli")),
        )
        .await;
        assert_eq!(status, 200, "{org}: {body}");
    }
    let bob = id_token_for(&shared, "bob@acme.com", "acme-cli");
    let gary_own = id_token_for(&shared, "gary@globex.com", "globex-cli");
    for (bearer, org) in [(&bob, "acme"), (&gary_own, "globex")] {
        let (status, me) = me_in(&s, bearer, org).await;
        assert!(
            status == 200 && me["scope"].is_string(),
            "{org}, listed for every org: {status} {me}"
        );
    }
    // The operator narrows the entry to acme, and the server starts again with it.
    let narrowed = serve_on(
        &catalog,
        dir.path(),
        "keys-narrowed.json",
        &keys_file_rows(),
        &issuer,
        true,
        listing(&format!("acme={host}")),
    )
    .await;
    let (status, me) = me_in(&narrowed, &bob, "acme").await;
    assert!(
        status == 200 && me["scope"].is_string(),
        "acme: {status} {me}"
    );
    let (status, me) = me_in(&narrowed, &gary_own, "globex").await;
    assert_eq!(
        (status, &me),
        (401, &json!({"error": "unauthorized"})),
        "globex's sign-in through a host listed for acme alone"
    );
}

/// With providers on this machine allowed (as these tests run them), a provider's own answers
/// still can't send the server to the private network or the metadata service: not through the keys'
/// URL its discovery document names (maybe on another host), nor through a redirect. Each hop is vetted
/// before it's tried: a host that is up sees no connection, and an unreachable private address isn't
/// waited on (the server answers quickly after the provider's last answer, however long reading the
/// provider took). A redirect to a good place is still followed.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_s_answers_can_t_send_the_server_to_internal_hosts() {
    let (s, issuer, _dir) = start().await;
    let alice = id_token(&issuer, "alice@acme.com");
    let (up, connections) = counting_listener("127.0.0.1:0").await.unwrap();
    let (idp, answered) = start_tricky_idp(up).await;
    let set = |issuer: String| {
        json!({"op": "set_provider", "org": "acme", "provider": {"kind": "oidc",
            "issuer": issuer, "client_ids": ["acme-cli"], "groups_claim": "groups", "required": false}})
    };
    let mut said = std::collections::BTreeSet::new();
    for case in [
        "jwks-private",
        "jwks-metadata",
        "jwks-mapped",
        "jwks-decimal",
        "jwks-redirect",
        "redirect-metadata",
        "redirect-private",
        "jwks-unspecified",
        "redirect-unspecified",
    ] {
        let target = format!("{idp}/{case}");
        let (status, body) = post(&s, "/admin", &alice, &set(target.clone())).await;
        let after = answered.lock().unwrap().elapsed();
        assert_eq!(status, 403, "{case}: {body}");
        assert!(
            after < Duration::from_secs(5),
            "{case}: refused {after:?} after the provider's last answer: was the host it named tried?"
        );
        said.insert(refusal(&body, &target));
    }
    assert_eq!(said.len(), 1, "the refusals differ: {said:#?}");
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);
    let (_, view) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    assert!(view["view"].get("provider").is_none(), "{view}");

    // A redirect on this machine is vetted and followed, and the provider works.
    let (status, body) = post(&s, "/admin", &alice, &set(format!("{idp}/hop"))).await;
    assert_eq!(status, 200, "{body}");
}

/// The keys file is read again when it changes, on a running server: a key taken out of it is refused within
/// seconds, one put in works, and a file that doesn't parse (or is gone) keeps the keys last read, with
/// `memstore_keys_file_failing` at 1 until it reads again.
#[tokio::test(flavor = "multi_thread")]
async fn the_keys_file_is_read_again_when_it_changes() {
    let (s, _issuer, dir) = start().await;
    let path = dir.path().join("keys.json");
    let me_status = |bearer: &'static str| {
        let s = s.clone();
        async move { post(&s, "/me", bearer, &json!({})).await.0 }
    };
    assert_eq!(me_status(BOB_FILE_KEY).await, 200);
    const NEW_KEY: &str = "msk_a_key_put_in_the_file_while_serving";
    assert_eq!(me_status(NEW_KEY).await, 401);

    // Bob's key taken out, a new one put in: no restart.
    let mut rows: Vec<Value> = keys_file_rows()
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["id"] != "bobfile")
        .cloned()
        .collect();
    rows.push(json!({"id": "newfile", "sha256": sha(NEW_KEY), "user": "carol@acme.com"}));
    std::fs::write(&path, json!(rows).to_string()).unwrap();
    assert!(
        within(|| async { me_status(BOB_FILE_KEY).await == 401 }).await,
        "a key taken out of the keys file still works"
    );
    assert!(
        within(|| async { me_status(NEW_KEY).await == 200 }).await,
        "a key put in the keys file doesn't work"
    );

    // Half-written, then gone: the keys last read stay, and the server says the file is failing.
    let failing = || {
        let s = s.clone();
        async move {
            let r = CLIENT
                .get(format!("{s}/metrics"))
                .bearer_auth(ADMIN_KEY)
                .send()
                .await
                .unwrap();
            r.text()
                .await
                .unwrap()
                .lines()
                .any(|l| l == "memstore_keys_file_failing 1")
        }
    };
    for broken in [Some("[{\"id\": \"platform\", \"sha256\": "), None] {
        match broken {
            Some(text) => std::fs::write(&path, text).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        assert!(within(failing).await, "a broken keys file isn't reported");
        assert_eq!(
            me_status(NEW_KEY).await,
            200,
            "a broken keys file dropped the keys"
        );
        assert_eq!(
            me_status(BOB_FILE_KEY).await,
            401,
            "a broken keys file brought a key back"
        );
    }
    std::fs::write(&path, json!(rows).to_string()).unwrap();
    assert!(
        within(|| async { !failing().await }).await,
        "the keys file reads again, but is still reported failing"
    );
}

/// A bearer is one caller on every server. Where the keys file holds a key, no directory key is made with it.
/// One made anyway, through a server whose keys file doesn't hold it, is that directory key there; where the
/// keys file holds it, the bearer then names two callers, and is refused rather than served as the file key.
#[tokio::test(flavor = "multi_thread")]
async fn one_bearer_is_one_caller_on_every_server() {
    let (s, issuer, dir, catalog) = start_on(true).await;
    let alice = id_token(&issuer, "alice@acme.com");
    let create = |key: &str| json!({"op": "create_key", "org": "acme", "name": "twin", "role": "reader", "key": key});
    // Where the keys file holds it (an admin key above all), it isn't made.
    for key in [CAROL_FILE_KEY, ADMIN_KEY] {
        let (status, body) = post(&s, "/admin", &alice, &create(key)).await;
        assert_eq!(status, 403, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("already in use"),
            "{body}"
        );
    }
    // Carol's file key acts as carol in this server's own scope, and reads none of her org.
    let (_, me) = post(&s, "/me", CAROL_FILE_KEY, &json!({})).await;
    assert_eq!(me["user"], "carol@acme.com", "{me}");
    assert_eq!(me["scope"], "org", "{me}");
    let (_, me) = me_in(&s, CAROL_FILE_KEY, "acme").await;
    assert!(me["scope"].is_null(), "{me}");

    // A second server on the same catalog, whose keys file holds the admin key only: there, carol's file key
    // is nobody's, and alice makes a directory key of it.
    let other = serve_on(
        &catalog,
        dir.path(),
        "other-keys.json",
        &json!([{"id": "platform", "sha256": sha(ADMIN_KEY), "user": "svc:platform", "admin": true}]),
        &issuer,
        true,
        |o| o,
    )
    .await;
    assert_eq!(post(&other, "/me", CAROL_FILE_KEY, &json!({})).await.0, 401);
    let (status, body) = post(&other, "/admin", &alice, &create(CAROL_FILE_KEY)).await;
    assert_eq!(status, 200, "{body}");
    let (_, me) = me_in(&other, CAROL_FILE_KEY, "acme").await;
    assert_eq!(me["user"], "key:acme/twin", "{me}");

    // Where the keys file holds it too, the bearer is now the directory's key (once the first server sees it,
    // within its 5 s cache): one caller on both servers, never carol there and the key here.
    assert!(
        within(|| async {
            post(&s, "/me", CAROL_FILE_KEY, &json!({})).await.1["user"] == "key:acme/twin"
        })
        .await,
        "a bearer that is a directory key there is a file key here"
    );
    let (_, me) = post(&s, "/me", CAROL_FILE_KEY, &json!({})).await;
    assert_eq!(me["scope"], "org:acme", "{me}");

    // Revoked, the file key is the file's again: carol, in this server's own scope.
    let (status, body) = post(
        &other,
        "/admin",
        &alice,
        &json!({"op": "revoke_key", "org": "acme", "name": "twin"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        within(|| async {
            post(&s, "/me", CAROL_FILE_KEY, &json!({})).await.1["user"] == "carol@acme.com"
        })
        .await,
        "the file key stayed the directory's after the directory key was revoked"
    );
    let (_, me) = post(&s, "/me", CAROL_FILE_KEY, &json!({})).await;
    assert_eq!(me["scope"], "org", "{me}");
    assert_eq!(post(&other, "/me", CAROL_FILE_KEY, &json!({})).await.0, 401);
}

/// A file key imported into the directory reads no more than its person does. Removing them from the org, or
/// from the team the key reads, or forgetting them, revokes it in the same commit (its file twin is back to
/// this server's own scope, never the org's); and a key whose person a planner from before this left behind (a
/// removal with no revoke) reads nothing. Only the operator imports, and only rows this server's file holds.
#[tokio::test(flavor = "multi_thread")]
async fn removing_a_person_revokes_the_keys_imported_in_their_name() {
    let (s, issuer, _dir, catalog) = start_on(true).await;
    let alice = id_token(&issuer, "alice@acme.com");
    for change in [
        json!({"op": "create_team", "org": "acme", "team": "deals"}),
        json!({"op": "add_to_team", "org": "acme", "team": "deals", "users": ["carol@acme.com"]}),
    ] {
        let (status, body) = post(&s, "/admin", &alice, &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let rows = keys_file_rows();
    let row = |id: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()
            .clone()
    };
    let import = |team: Option<&str>, keys: Value| json!({"op": "import_keys", "org": "acme", "team": team, "role": "reader", "keys": keys});
    // A file key doesn't import itself, nor does the org's admin: the operator does.
    for bearer in [BOB_FILE_KEY, alice.as_str()] {
        let (status, body) =
            post(&s, "/admin", bearer, &import(None, json!([row("bobfile")]))).await;
        assert_eq!(status, 403, "{body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains("only the operator"),
            "{body}"
        );
    }
    // Only a row this server's keys file holds, as the file holds it: a row the request makes up is refused,
    // and a hash the request swaps in is the file's again.
    let made_up = json!([{"id": "nobody", "sha256": sha("msk_a_key_no_keys_file_holds_here"), "user": "bob@acme.com"}]);
    let (status, body) = post(&s, "/admin", ADMIN_KEY, &import(None, made_up)).await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("holds no key nobody"),
        "{body}"
    );
    let mut swapped = row("bobfile");
    swapped["sha256"] = json!(sha("msk_a_key_no_keys_file_holds_here"));
    // The operator imports each person's file key: carol's into her team, the others' into the org.
    for (team, keys) in [
        (None, json!([swapped, row("danfile"), row("erinfile")])),
        (Some("deals"), json!([row("carolfile")])),
    ] {
        let (status, body) = post(&s, "/admin", ADMIN_KEY, &import(team, keys)).await;
        assert_eq!(status, 200, "{body}");
    }
    assert_eq!(
        post(&s, "/me", "msk_a_key_no_keys_file_holds_here", &json!({}))
            .await
            .0,
        401,
        "an import took the request's hash, not the keys file's"
    );
    // A key selecting nothing gets its own scope.
    let scope_of = |key: &'static str| {
        let s = s.clone();
        async move { post(&s, "/me", key, &json!({})).await.1["scope"].clone() }
    };
    assert_eq!(scope_of(BOB_FILE_KEY).await, "org:acme");
    assert_eq!(scope_of(CAROL_FILE_KEY).await, "team:acme/deals");
    let keys = || {
        let s = s.clone();
        async move {
            let (_, v) = post(
                &s,
                "/admin",
                ADMIN_KEY,
                &json!({"op": "show", "org": "acme"}),
            )
            .await;
            v["view"]["keys"]
                .as_object()
                .map(|k| k.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        }
    };
    assert_eq!(
        keys().await,
        ["bobfile", "carolfile", "danfile", "erinfile"]
    );

    // Bob out of the org, carol out of her team, dan forgotten: their keys go in the same change.
    for (change, gone) in [
        (
            json!({"op": "remove_member", "org": "acme", "user": "bob@acme.com"}),
            "bobfile",
        ),
        (
            json!({"op": "remove_from_team", "org": "acme", "team": "deals", "users": ["carol@acme.com"]}),
            "carolfile",
        ),
        (
            json!({"op": "forget_user", "org": "acme", "user": "dan@acme.com"}),
            "danfile",
        ),
    ] {
        let (status, body) = post(&s, "/admin", &alice, &change).await;
        assert_eq!(status, 200, "{change}: {body}");
        assert!(
            body["changes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().unwrap().contains(&format!("revoke key {gone}"))),
            "{change} left the key imported in their name: {body}"
        );
        assert!(!keys().await.contains(&gone.to_string()), "{change}");
    }
    // Within the 5 s key cache, the file twin reads this server's own scope again, and nothing of the org.
    for key in [BOB_FILE_KEY, CAROL_FILE_KEY, DAN_FILE_KEY] {
        assert!(
            within(|| async { scope_of(key).await == "org" }).await,
            "a key imported in a removed person's name still reads the org"
        );
        let (_, me) = me_in(&s, key, "acme").await;
        assert!(me["scope"].is_null(), "{me}");
        let (_, me) = post(&s, "/me", key, &json!({})).await;
        assert!(me["memberships"].as_object().unwrap().is_empty(), "{me}");
    }

    // Erin removed by a planner from before this (a removal, and no revoke): her key reads nothing.
    Store::new(catalog)
        .append_directory_with(|_| {
            Ok(vec![
                memstore::people::directory::Event::new("old-cli", "member.remove", "acme")
                    .user("erin@acme.com"),
            ])
        })
        .await
        .unwrap();
    assert!(
        within(|| async { scope_of(ERIN_FILE_KEY).await.is_null() }).await,
        "a key imported in a removed person's name still reads the org"
    );
    let (_, me) = post(&s, "/me", ERIN_FILE_KEY, &json!({})).await;
    assert!(me["memberships"].as_object().unwrap().is_empty(), "{me}");
}

/// An org that requires its own identity provider takes no other way in, a person's or a service's: not the
/// server's provider, not an app's JWT (a file key in a member's name reads no org at all). Its provider and
/// its own keys get in; a file key isn't imported into it. Its members see themselves in its view, its admins the whole of it.
#[tokio::test(flavor = "multi_thread")]
async fn an_org_that_requires_its_provider_takes_no_other_sign_in() {
    let (s, issuer, _dir) = start().await;
    let alice = id_token(&issuer, "alice@acme.com");
    let carol = id_token(&issuer, "carol@acme.com");
    // Acme's own provider: another issuer.
    let acme_idp = start_idp().await;
    let carol_own = id_token_for(&acme_idp, "carol@acme.com", "acme-cli");
    let carol_app = app_jwt("carol@acme.com");
    let provider = |required: bool| {
        json!({"op": "set_provider", "org": "acme", "provider": {"kind": "oidc", "issuer": acme_idp,
               "client_ids": ["acme-cli"], "groups_claim": "groups", "required": required}})
    };
    let (status, body) = post(&s, "/admin", &alice, &provider(false)).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(
        &s,
        "/admin",
        &alice,
        &json!({"op": "create_key", "org": "acme", "name": "svc", "role": "reader",
                "key": "msk_acmes_own_reader_key_for_the_review_x"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let ways: [(&str, &str); 4] = [
        ("the server's provider", &carol),
        ("an app's JWT", &carol_app),
        ("acme's provider", &carol_own),
        (
            "acme's own key",
            "msk_acmes_own_reader_key_for_the_review_x",
        ),
    ];
    // Not required: every way in reads acme, but a file key in a member's name.
    for (way, bearer) in ways {
        let (status, me) = me_in(&s, bearer, "acme").await;
        assert_eq!(status, 200, "{way}: {me}");
        assert!(me["scope"].is_string(), "{way}: {me}");
    }
    let (_, me) = me_in(&s, CAROL_FILE_KEY, "acme").await;
    assert!(
        me["scope"].is_null(),
        "a file key reads its user's org: {me}"
    );

    // Required: its provider and its keys only.
    let (status, body) = post(&s, "/admin", &alice, &provider(true)).await;
    assert_eq!(status, 200, "{body}");
    for (way, bearer) in ways {
        let (status, me) = me_in(&s, bearer, "acme").await;
        assert_eq!(status, 200, "{way}: {me}");
        let gets_in = matches!(way, "acme's provider" | "acme's own key");
        assert_eq!(me["scope"].is_string(), gets_in, "{way}: {me}");
        if !gets_in {
            assert!(
                me["refused"]
                    .as_str()
                    .unwrap()
                    .contains("own identity provider only"),
                "{way}: {me}"
            );
        }
    }
    // A file key isn't imported into it, even by the operator: the import would read more than its user does.
    let carolfile = keys_file_rows()[3].clone();
    assert_eq!(carolfile["id"], "carolfile");
    let (status, body) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "import_keys", "org": "acme", "role": "reader", "keys": [carolfile]}),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("own identity provider only"),
        "{body}"
    );

    // The org's view: a member (through its provider) sees themselves; its admin the whole org.
    let alice_own = id_token_for(&acme_idp, "alice@acme.com", "acme-cli");
    let show = json!({"op": "show", "org": "acme"});
    let (status, body) = post(&s, "/admin", &carol_own, &show).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["view"]["members"],
        json!({"carol@acme.com": "member"}),
        "{body}"
    );
    for hidden in ["keys", "provider", "domains", "pending"] {
        assert!(body["view"].get(hidden).is_none(), "{hidden}: {body}");
    }
    let (status, body) = post(&s, "/admin", &alice_own, &show).await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["view"]["members"]["bob@acme.com"].is_string(),
        "{body}"
    );
    assert!(body["view"]["keys"]["svc"].is_object(), "{body}");
}

/// Closure groups (`/closure`) are pushed for an email. A sign-in through an org's own provider, which says
/// what the email is, doesn't get them: only one through the server's provider (or a key, an app's JWT, a
/// gateway) does.
#[tokio::test(flavor = "multi_thread")]
async fn closure_groups_don_t_reach_a_sign_in_through_an_org_s_own_provider() {
    let (s, issuer, _dir) = start().await;
    let alice = id_token(&issuer, "alice@acme.com");
    let acme_idp = start_idp().await;
    let (status, body) = post(
        &s,
        "/admin",
        &alice,
        &json!({"op": "set_provider", "org": "acme", "provider": {"kind": "oidc", "issuer": acme_idp,
               "client_ids": ["acme-cli"], "groups_claim": "groups"}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // Gary's groups, pushed for his email. Acme's provider could put that email in a token of its own.
    let (status, body) = post(
        &s,
        "/closure",
        ADMIN_KEY,
        &json!({"user": "gary@globex.com", "add": ["group:board"], "remove": []}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let groups = |bearer: String| {
        let s = s.clone();
        async move {
            let (status, me) = post(&s, "/me", &bearer, &json!({})).await;
            assert_eq!(status, 200, "{me}");
            me["groups"].clone()
        }
    };
    let held = groups(id_token(&issuer, "gary@globex.com")).await;
    assert!(
        held.as_array().unwrap().contains(&json!("group:board")),
        "{held}"
    );
    let posed = groups(id_token_for(&acme_idp, "gary@globex.com", "acme-cli")).await;
    assert!(
        !posed.as_array().unwrap().contains(&json!("group:board")),
        "acme's provider got gary's pushed groups: {posed}"
    );
    // Nor does it get his personal key: a member makes theirs through a sign-in that counts in their org. Posing
    // as gary through acme's provider, an app's JWT in his name, or a file key in a member's name, mints nothing.
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 86400;
    let mint = |org: &str, name: &str| {
        json!({"op": "create_key", "org": org, "name": name, "role": "writer", "personal": true,
               "expires_at": exp, "key": format!("msk_{}{}", uuid::Uuid::new_v4().simple(), name)})
    };
    for (way, bearer, change) in [
        (
            "acme's provider as gary",
            id_token_for(&acme_idp, "gary@globex.com", "acme-cli"),
            mint("globex", "posed"),
        ),
        (
            "an app's JWT",
            app_jwt("gary@globex.com"),
            mint("globex", "app"),
        ),
        (
            "carol's file key",
            CAROL_FILE_KEY.to_string(),
            mint("acme", "file"),
        ),
    ] {
        let (status, body) = post(&s, "/admin", &bearer, &change).await;
        assert_eq!(status, 403, "{way} minted a personal key: {body}");
    }
    let (status, body) = post(
        &s,
        "/admin",
        &id_token(&issuer, "gary@globex.com"),
        &mint("globex", "own"),
    )
    .await;
    assert_eq!(status, 200, "gary's own personal key: {body}");
}

/// A server that reads every request through the directory takes no non-admin file key. It imports each one a
/// directory key reads exactly as much as (its user in one org and in none of its teams, no groups): the same
/// bearer, now the directory's key. Revoked there, it is refused with no restart and never imported again. The
/// rest are refused, and named by the server (id and user, never the key). A server that serves its own scope
/// takes them, for that scope alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_key_becomes_the_directory_s_only_as_what_it_reads() {
    let (s, issuer, dir, catalog) = start_on_tuned(true, |o| Options {
        directory_only: true,
        ..o
    })
    .await;
    let alice = id_token(&issuer, "alice@acme.com");
    let user_of = |key: &'static str| {
        let s = s.clone();
        async move {
            let (status, me) = post(&s, "/me", key, &json!({})).await;
            (status, me["user"].as_str().unwrap_or_default().to_string())
        }
    };
    // Bob is a member of acme only: his key is acme's from now on.
    assert!(
        within(|| async { user_of(BOB_FILE_KEY).await.1 == "key:acme/bobfile" }).await,
        "a file key a directory key reads just as much as wasn't imported"
    );
    let (status, me) = me_in(&s, BOB_FILE_KEY, "acme").await;
    assert_eq!(
        (status, me["scope"].clone()),
        (200, json!("org:acme")),
        "{me}"
    );

    // People whose keys no directory key reads just as much as: hal is also in a team, ivy in two orgs, jay's
    // key holds groups. Len is in no org yet.
    for (change, by) in [
        (
            json!({"op": "create_team", "org": "acme", "team": "deals"}),
            &alice,
        ),
        (
            json!({"op": "invite", "org": "acme", "members": [
                {"user": "hal@acme.com", "teams": ["deals"]}, {"user": "ivy@acme.com"}, {"user": "jay@acme.com"}]}),
            &alice,
        ),
        (
            json!({"op": "invite", "org": "globex", "members": [{"user": "ivy@acme.com"}]}),
            &ADMIN_KEY.to_string(),
        ),
    ] {
        let (status, body) = post(&s, "/admin", by, &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    const HAL: &str = "msk_file_key_of_hal_who_is_in_a_team_too";
    const IVY: &str = "msk_file_key_of_ivy_who_is_in_two_orgs";
    const JAY: &str = "msk_file_key_of_jay_which_holds_groups";
    const LEN: &str = "msk_file_key_of_len_not_yet_a_member";
    let mut rows = keys_file_rows().as_array().unwrap().clone();
    rows.extend([
        json!({"id": "halfile", "sha256": sha(HAL), "user": "hal@acme.com"}),
        json!({"id": "ivyfile", "sha256": sha(IVY), "user": "ivy@acme.com"}),
        json!({"id": "jayfile", "sha256": sha(JAY), "user": "jay@acme.com", "groups": ["group:sales"]}),
        json!({"id": "lenfile", "sha256": sha(LEN), "user": "len@acme.com"}),
    ]);
    std::fs::write(dir.path().join("keys.json"), json!(rows).to_string()).unwrap();
    let metrics = |s: String| async move {
        let r = CLIENT
            .get(format!("{s}/metrics"))
            .bearer_auth(ADMIN_KEY)
            .send()
            .await
            .unwrap();
        r.text().await.unwrap()
    };
    let line = |id: &str, user: &str, state: &str| {
        format!("memstore_file_keys{{id=\"{id}\",state=\"{state}\",user=\"{user}\"}} 1")
    };
    // The server reads the new rows, and names each key it takes no more.
    assert!(
        within(|| async {
            let m = metrics(s.clone()).await;
            ["halfile", "ivyfile", "jayfile", "lenfile"]
                .iter()
                .all(|id| m.contains(&format!("id=\"{id}\",state=\"ignored\"")))
                && m.contains(&line("bobfile", "bob@acme.com", "imported"))
        })
        .await,
        "the file keys aren't reported: {}",
        metrics(s.clone()).await
    );
    for key in [HAL, IVY, JAY, LEN] {
        assert_eq!(
            user_of(key).await.0,
            401,
            "a server that reads every request through the directory took a file key"
        );
    }
    // Len joins acme: the same bearer, refused a moment ago, is acme's key now.
    let (status, body) = post(
        &s,
        "/admin",
        &alice,
        &json!({"op": "invite", "org": "acme", "members": [{"user": "len@acme.com"}]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        within(|| async { user_of(LEN).await == (200, "key:acme/lenfile".into()) }).await,
        "a file key whose user joined one org wasn't imported"
    );
    // The others stay refused.
    for key in [HAL, IVY, JAY] {
        assert_eq!(
            user_of(key).await.0,
            401,
            "a file key was imported that reads more than it may"
        );
    }
    let m = metrics(s.clone()).await;
    for key in [BOB_FILE_KEY, HAL, IVY, JAY, LEN, ADMIN_KEY] {
        assert!(
            !m.contains(key) && !m.contains(&sha(key)),
            "/metrics names a key"
        );
    }

    // Revoked in the directory: refused on its next requests, no restart, and not imported again from the file.
    let (status, body) = post(
        &s,
        "/admin",
        &alice,
        &json!({"op": "revoke_key", "org": "acme", "name": "bobfile"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        within(|| async { user_of(BOB_FILE_KEY).await.0 == 401 }).await,
        "an imported file key revoked in the directory still works"
    );
    assert!(
        within(|| async {
            metrics(s.clone())
                .await
                .contains(&line("bobfile", "bob@acme.com", "ignored"))
        })
        .await,
        "a revoked file key isn't reported ignored"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        user_of(BOB_FILE_KEY).await.0,
        401,
        "a revoked file key was imported again"
    );
    let (_, v) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    assert!(v["view"]["keys"].get("bobfile").is_none(), "{v}");

    // A server on the same catalog that serves its own scope takes hal's key, for that scope: no org's memory,
    // and no ALERT for it.
    let single = serve_on(
        &catalog,
        dir.path(),
        "single-keys.json",
        &json!([
            {"id": "platform", "sha256": sha(ADMIN_KEY), "user": "svc:platform", "admin": true},
            {"id": "halfile", "sha256": sha(HAL), "user": "hal@acme.com"},
        ]),
        &issuer,
        true,
        |o| o,
    )
    .await;
    let (status, me) = post(&single, "/me", HAL, &json!({})).await;
    assert_eq!((status, me["scope"].clone()), (200, json!("org")), "{me}");
    let (_, me) = me_in(&single, HAL, "acme").await;
    assert!(me["scope"].is_null(), "{me}");
    let (_, me) = me_in(&single, HAL, "acme").await;
    assert!(me["memberships"].as_object().unwrap().is_empty(), "{me}");
    assert!(
        within(|| async {
            metrics(single.clone())
                .await
                .contains(&line("halfile", "hal@acme.com", "scope"))
        })
        .await,
        "a file key on a server that serves its own scope isn't reported: {}",
        metrics(single.clone()).await
    );
}

/// User ids fold ASCII letters only: an email that only Unicode case rules fold into a member's (a Kelvin sign
/// for k) signs in as someone else, who is not that member.
#[tokio::test(flavor = "multi_thread")]
async fn an_email_that_only_folds_into_a_members_is_not_that_member() {
    let (s, issuer, _dir) = start().await;
    let (status, me) = me_in(&s, &id_token(&issuer, "BOB@ACME.COM"), "acme").await;
    assert_eq!(status, 200, "{me}");
    assert_eq!(
        me["scope"], "org:acme",
        "an upper-case email is the member: {me}"
    );
    let (status, body) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "add_member", "org": "acme", "user": "kim@acme.com"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // U+212A KELVIN SIGN lower-cases to a plain k by Unicode rules.
    for spoof in ["\u{212A}im@acme.com", "\u{212A}IM@ACME.COM"] {
        let (status, me) = me_in(&s, &id_token(&issuer, spoof), "acme").await;
        assert_eq!(status, 200, "{me}");
        assert!(me["scope"].is_null(), "{spoof:?} signed in as kim: {me}");
        assert!(
            me["memberships"].as_object().unwrap().is_empty(),
            "{spoof:?}: {me}"
        );
    }
    let (_, me) = me_in(&s, &id_token(&issuer, "Kim@Acme.com"), "acme").await;
    assert_eq!(me["scope"], "org:acme", "{me}");
    // A plus tag makes another address, never the member's: no mail provider's rule that they share an inbox
    // is applied. With kim a member, kim+x is none; with lee+ops a member, lee is none.
    let (status, body) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "add_member", "org": "acme", "user": "lee+ops@acme.com"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    for stranger in ["kim+x@acme.com", "lee@acme.com", "lee+other@acme.com"] {
        let (status, me) = me_in(&s, &id_token(&issuer, stranger), "acme").await;
        assert_eq!(status, 200, "{me}");
        assert!(
            me["scope"].is_null(),
            "{stranger} signed in as a member: {me}"
        );
        assert!(
            me["memberships"].as_object().unwrap().is_empty(),
            "{stranger}: {me}"
        );
    }
    let (_, me) = me_in(&s, &id_token(&issuer, "lee+ops@acme.com"), "acme").await;
    assert_eq!(me["scope"], "org:acme", "{me}");
}

/// A request written by hand: `head` (its request line and headers, ending in a blank line), then `sent`, the
/// start of a body that never ends. What the server answers within `wait` (its status line and headers), or
/// None; the connection stays open until then, so the server is still waiting for the rest.
async fn answer_to(server: &str, head: &str, sent: &[u8], wait: Duration) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut c = tokio::net::TcpStream::connect(server.trim_start_matches("http://"))
        .await
        .unwrap();
    c.write_all(head.as_bytes()).await.unwrap();
    c.write_all(sent).await.unwrap();
    let mut buf = vec![0u8; 8192];
    let n = tokio::time::timeout(wait, c.read(&mut buf))
        .await
        .ok()?
        .ok()?;
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// A request's head: `POST path` with `content-length: len` and these headers.
fn head(server: &str, path: &str, len: usize, headers: &[(&str, &str)]) -> String {
    let host = server.trim_start_matches("http://");
    let mut h = format!(
        "POST {path} HTTP/1.1\r\nhost: {host}\r\ncontent-type: application/json\r\ncontent-length: {len}\r\n"
    );
    for (k, v) in headers {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h.push_str("\r\n");
    h
}

/// A request's head that is still sending its body (it never ends) keeps `server` waiting: the connection,
/// held open, is a request under way.
async fn under_way(server: &str, path: &str, headers: &[(&str, &str)]) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt;
    let mut c = tokio::net::TcpStream::connect(server.trim_start_matches("http://"))
        .await
        .unwrap();
    c.write_all(head(server, path, 1000, headers).as_bytes())
        .await
        .unwrap();
    c.write_all(b"{").await.unwrap();
    c
}

/// A `/search` of `rows` queries in acme, as `bearer`: the status and the `retry-after` header.
async fn search_rows(server: &str, bearer: &str, rows: usize) -> (u16, Option<String>) {
    let data: Vec<Value> = (0..rows).map(|i| json!([i, "who owns billing"])).collect();
    let r = CLIENT
        .post(format!("{server}/search"))
        .bearer_auth(bearer)
        .header("x-memstore-org", "acme")
        .json(&json!({ "data": data }))
        .send()
        .await
        .unwrap();
    let retry = r
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_string());
    (r.status().as_u16(), retry)
}

/// Nobody's body is read before their headers prove who they are: a POST that says it carries most of a
/// megabyte (most of eight on `/ingest`) and never sends it is refused at once without a credential, with a key
/// nobody holds or with a forged token, while a signed-in member's same request is waited for.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_is_read_only_once_its_sender_is_known() {
    let (s, issuer, _dir) = start().await;
    let alice = id_token(&issuer, "alice@acme.com");
    let forged = id_token("http://127.0.0.1:9/not-an-issuer", "alice@acme.com");
    let unknown = [
        vec![],
        vec![("authorization", "Bearer msk_no_one_holds_this_key_at_all")],
        vec![("authorization", format!("Bearer {forged}").leak() as &str)],
    ];
    for (path, len) in [
        ("/search", 900_000),
        ("/mcp", 900_000),
        ("/ingest", 7_000_000),
    ] {
        for headers in &unknown {
            let got = answer_to(
                &s,
                &head(&s, path, len, headers),
                b"{\"data\": [",
                Duration::from_secs(5),
            )
            .await;
            let got =
                got.unwrap_or_else(|| panic!("{path} {headers:?}: the server waited for the body"));
            assert!(got.starts_with("HTTP/1.1 401"), "{path} {headers:?}: {got}");
        }
    }
    // A member is known from her headers: the server takes her body.
    let bearer = format!("Bearer {alice}");
    let got = answer_to(
        &s,
        &head(
            &s,
            "/search",
            900_000,
            &[("authorization", &bearer), ("x-memstore-org", "acme")],
        ),
        b"{\"data\": [",
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(got, None, "a member's body was not waited for");
}

/// A batch costs its rows: with five requests an hour, a `/search` of five queries spends alice's hour and
/// her next query waits, while bob's bucket is his own. An hour, not a minute: a minute's bucket gets a request back
/// after 12 s, and on a busy machine the batch of 50 has taken longer.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_costs_a_token_per_query() {
    let (s, issuer, _dir) = start_tuned(true, |o| Options {
        rate_limit: Some("5/hour".into()),
        ..o
    })
    .await;
    let alice = id_token(&issuer, "alice@acme.com");
    let bob = id_token(&issuer, "bob@acme.com");
    let (status, _) = search_rows(&s, &alice, 5).await;
    assert_eq!(status, 200);
    let (status, retry) = search_rows(&s, &alice, 1).await;
    assert_eq!(status, 429, "five queries cost one token");
    assert!(retry.is_some_and(|r| r.parse::<u64>().unwrap() >= 1));
    // A batch larger than a whole bucket still gets through once, at the bucket's whole cost.
    let (status, _) = search_rows(&s, &bob, 50).await;
    assert_eq!(status, 200);
    let (status, _) = search_rows(&s, &bob, 1).await;
    assert_eq!(status, 429);
}

/// How much is under way at once is capped, each refusal answered at once with when to retry: two requests per
/// caller (a third is 429) and three on the server (a fourth is 503), the readiness probe always answered. The hook
/// client's requests hold one turn on the server: while alice's holds it, bob's hook is answered busy within a
/// quarter second, as is his session's start on `/mcp` (in MCP), and his console read is answered. A
/// body for an org another cell serves is read here only once its sender is known, too: an unknown sender is
/// refused without that cell hearing of it.
#[tokio::test(flavor = "multi_thread")]
async fn requests_under_way_are_capped_and_another_cell_s_body_waits_for_its_sender() {
    if !crate::own_process(
        "security_review::requests_under_way_are_capped_and_another_cell_s_body_waits_for_its_sender",
    ) {
        return;
    }
    let (far, heard) = counting_listener("127.0.0.1:0").await.unwrap();
    // SAFETY: this test runs in a process of its own (`own_process`), before the server reads them.
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MAX_IN_FLIGHT_PER_CALLER", "2");
        std::env::set_var("AMPUP_MEMORY_MAX_IN_FLIGHT", "3");
        std::env::set_var("AMPUP_MEMORY_MAX_HOOKS", "1");
        std::env::set_var("AMPUP_MEMORY_CELL_MAP", r#"{"farco": "far"}"#);
        std::env::set_var(
            "AMPUP_MEMORY_CELL_URLS",
            format!(r#"{{"far": "http://127.0.0.1:{far}"}}"#),
        );
    }
    let (s, issuer, _dir) = start().await;
    let alice = id_token(&issuer, "alice@acme.com");
    let bob = id_token(&issuer, "bob@acme.com");
    let carol = id_token(&issuer, "carol@acme.com");
    let as_alice = format!("Bearer {alice}");
    let alices = [
        ("authorization", as_alice.as_str()),
        ("x-memstore-org", "acme"),
    ];
    // A request is under way once its caller is known. The server's first token has it read its provider's keys,
    // which takes as long as the machine makes it (seconds under load), so that is done before the two are held:
    // they are then under way well within the half second the third waits.
    let (status, body) = post(&s, "/me", &alice, &json!({})).await;
    assert_eq!(status, 200, "{body}");

    let held = [
        under_way(&s, "/search", &alices).await,
        under_way(&s, "/search", &alices).await,
    ];
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (status, retry) = search_rows(&s, &alice, 1).await;
    assert_eq!(status, 429, "a third request of alice's at once");
    assert_eq!(retry.as_deref(), Some("1"));
    let (status, _) = search_rows(&s, &bob, 1).await;
    assert_eq!(status, 200, "bob's requests are his own");

    let as_bob = format!("Bearer {bob}");
    let _bobs = under_way(
        &s,
        "/search",
        &[("authorization", &as_bob), ("x-memstore-org", "acme")],
    )
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (status, retry) = search_rows(&s, &carol, 1).await;
    assert_eq!(status, 503, "a fourth request on the server at once");
    assert_eq!(retry.as_deref(), Some("1"));
    let ready: Value = reqwest::get(format!("{s}/ready"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        ready.get("ready").is_some(),
        "the probe is answered whatever is under way: {ready}"
    );

    drop(held);
    drop(_bobs);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (status, _) = search_rows(&s, &alice, 1).await;
    assert_eq!(status, 200, "once alice's requests are done");

    // Alice's agents hold the server's one hook turn: bob's hooks are answered busy at once, his console read isn't.
    let hook = [
        ("authorization", as_alice.as_str()),
        ("x-memstore-org", "acme"),
        ("user-agent", "memstore-hook/0.1.0"),
    ];
    let hooked = under_way(&s, "/mcp/hook", &hook).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let call = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                      "params": {"name": "search_memory", "arguments": {"query": "billing"}}});
    let asked = Instant::now();
    let r = CLIENT
        .post(format!("{s}/mcp/hook"))
        .bearer_auth(&bob)
        .header("x-memstore-org", "acme")
        .header("user-agent", "memstore-hook/0.1.0")
        .json(&call)
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.status().as_u16(),
        503,
        "bob's hook while alice's holds the turn"
    );
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "answered busy at once"
    );
    assert_eq!(
        r.headers().get("retry-after").and_then(|v| v.to_str().ok()),
        Some("10")
    );
    let start = json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call",
                       "params": {"name": "start_session", "arguments": {"context": "fix billing"}}});
    let r = CLIENT
        .post(format!("{s}/mcp"))
        .bearer_auth(&bob)
        .header("x-memstore-org", "acme")
        .header("user-agent", "memstore-hook/0.1.0")
        .json(&start)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200, "answered in MCP");
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["id"], 8, "{v}");
    assert_eq!(v["result"]["isError"], true, "{v}");
    assert_eq!(v["result"]["_meta"]["retry_after_secs"], 10, "{v}");
    let (status, _) = search_rows(&s, &bob, 1).await;
    assert_eq!(
        status, 200,
        "bob's console read never waits for a hook's turn"
    );
    drop(hooked);

    // Farco is another cell's: a body for it from nobody known is refused here, and that cell never hears of it.
    let got = answer_to(
        &s,
        &head(&s, "/search", 900_000, &[("x-memstore-org", "farco")]),
        b"{\"data\": [",
        Duration::from_secs(5),
    )
    .await
    .expect("the server waited for the body of a request for another cell");
    assert!(got.starts_with("HTTP/1.1 401"), "{got}");
    assert_eq!(heard.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// Acme's own identity provider can sign in any name it likes, and each one it signs in that acme doesn't hold
/// is refused and audited (under no org: they aren't acme's). Past a hundred of them, the rest are counted in one
/// row under the provider, so its names can't take the audit's room for refusals from anyone else's: an
/// outsider's refusal is still there, and so is bob's in acme's own audit. Writing the audit halfway (as a read
/// of it does) doesn't give the provider another hundred.
#[tokio::test(flavor = "multi_thread")]
async fn an_org_s_provider_can_t_fill_the_audit_with_names_it_mints() {
    let (s, issuer, _dir) = start().await;
    let alice = id_token(&issuer, "alice@acme.com");
    let bob = id_token(&issuer, "bob@acme.com");
    let acme_idp = start_idp().await;
    let (status, body) = post(
        &s,
        "/admin",
        &alice,
        &json!({"op": "set_provider", "org": "acme", "provider": {"kind": "oidc", "issuer": acme_idp,
                "client_ids": [CLIENT_ID], "groups_claim": "groups"}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    for i in 0..150 {
        if i == 75 {
            let (status, body) =
                post(&s, "/admin", &alice, &json!({"op": "audit", "org": "acme"})).await;
            assert_eq!(status, 200, "{body}");
        }
        let minted = id_token(&acme_idp, &format!("minted{i}@acme.com"));
        let (status, _) = search_rows(&s, &minted, 1).await;
        assert_eq!(status, 403, "minted{i}");
    }
    let dave = id_token(&issuer, "dave@elsewhere.com");
    let (status, _) = search_rows(&s, &dave, 1).await;
    assert_eq!(status, 403);
    let (status, body) = post(
        &s,
        "/admin",
        &bob,
        &json!({"op": "create_key", "org": "acme", "name": "bobs", "role": "reader"}),
    )
    .await;
    assert_eq!(status, 403, "{body}");

    let refusals_in = |audit: &Value| -> Vec<Value> {
        audit["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "refusal")
            .cloned()
            .collect()
    };
    let (status, acme) = post(&s, "/admin", &alice, &json!({"op": "audit", "org": "acme"})).await;
    assert_eq!(status, 200, "{acme}");
    assert!(
        refusals_in(&acme)
            .iter()
            .any(|e| e["actor"] == "bob@acme.com"),
        "{acme}"
    );
    let (status, audit) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "audit", "operator": true}),
    )
    .await;
    assert_eq!(status, 200, "{audit}");
    let refusals = refusals_in(&audit);
    let minted = refusals
        .iter()
        .filter(|e| e["actor"].as_str().unwrap().starts_with("minted"))
        .count();
    assert_eq!(minted, 100, "{refusals:?}");
    let pooled: i64 = refusals
        .iter()
        .filter(|e| e["actor"] == "idp:acme")
        .map(|e| e["count"].as_i64().unwrap())
        .sum();
    assert_eq!(pooled, 50, "{refusals:?}");
    assert!(
        refusals.iter().any(|e| e["actor"] == "dave@elsewhere.com"),
        "{refusals:?}"
    );
}

/// Sign-in discovery names the URL the server was given, never the one a request's `Host` claims, and a
/// server with sign-in won't listen beyond this machine without being given one (AMPUP_MEMORY_PUBLIC_URL).
#[tokio::test(flavor = "multi_thread")]
async fn sign_in_discovery_never_names_the_caller_s_host() {
    let (s, _issuer, _dir) = start().await;
    let port = s.rsplit(':').next().unwrap();
    let forged = "GET /.well-known/oauth-protected-resource HTTP/1.1\r\nhost: evil.example\r\n\r\n";
    let got = answer_to(&s, forged, b"", Duration::from_secs(5))
        .await
        .unwrap();
    assert!(
        got.contains(&format!("http://127.0.0.1:{port}/mcp")),
        "{got}"
    );
    assert!(!got.contains("evil.example"), "{got}");
    let refused = head(&s, "/mcp", 2, &[]).replacen(
        &format!("host: 127.0.0.1:{port}"),
        "host: evil.example",
        1,
    );
    let got = answer_to(&s, &refused, b"{}", Duration::from_secs(5))
        .await
        .unwrap();
    assert!(got.starts_with("HTTP/1.1 401"), "{got}");
    assert!(
        got.contains(&format!(
            "resource_metadata=\"http://127.0.0.1:{port}/.well-known/oauth-protected-resource\""
        )),
        "{got}"
    );
    assert!(!got.contains("evil.example"), "{got}");

    // Beyond this machine, a server with sign-in and no URL of its own refuses to start.
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let keys = json!([{"id": "platform", "sha256": sha(ADMIN_KEY), "user": "svc:platform", "admin": true}]);
    let started = tokio::time::timeout(
        Duration::from_secs(20),
        serve_with(
            free_port(),
            Scope::Org,
            vec![],
            Options {
                catalog: Some(catalog),
                token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
                bind: Some("0.0.0.0".into()),
                ..Default::default()
            },
        ),
    )
    .await;
    let err = match started {
        Ok(Err(e)) => format!("{e:#}"),
        Ok(Ok(())) => panic!("the server stopped without an error"),
        Err(_) => {
            panic!(
                "a server with sign-in listened on every interface without AMPUP_MEMORY_PUBLIC_URL"
            )
        }
    };
    assert!(err.contains("AMPUP_MEMORY_PUBLIC_URL"), "{err}");
}

/// A server on `catalog` holding `secret_key`, as [`start`] makes one: the operator's admin key, people
/// through `issuer`.
async fn serve_keyed(
    catalog: std::sync::Arc<dyn iceberg::Catalog>,
    issuer: &str,
    secret_key: Option<auth::secret::SecretKey>,
) -> String {
    let keys = json!([{"id": "platform", "sha256": sha(ADMIN_KEY), "user": "svc:platform", "admin": true}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog),
            token_auth: Some(token_auth),
            secret_key,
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

/// What the catalog holds is served only as far as the directory's log says. Someone who can write the
/// catalog writes a snapshot that adds a key of their own and makes mallory acme's admin, with no change in
/// the log: a server loading it checks it against the log (or, holding `AMPUP_MEMORY_SECRET_KEY`, against the
/// seal a server put on it) and serves neither. A change of an op no engine here knows, written at a version
/// it reads (a newer engine that forgot to bump the version), stops the fold as a newer version does: no
/// key is served from a directory that change may have narrowed, and the server says it isn't ready.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_serves_the_directory_its_log_says_and_no_further() {
    use memstore::people::directory::{Event, Snapshot};
    let dir = tempfile::tempdir().unwrap();
    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone()).with_directory_key(None);
    store.ensure_scope(&Scope::Org).await.unwrap();
    let s = serve_keyed(catalog.clone(), &issuer, None).await;
    let (status, body) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let key = format!("msk_{}acmereader", uuid::Uuid::new_v4().simple());
    let planted = format!("msk_{}planted", uuid::Uuid::new_v4().simple());
    let (status, body) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "create_key", "org": "acme", "name": "dash", "role": "reader", "key": key}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let mallory = id_token(&issuer, "mallory@evil.com");
    // A snapshot of the directory as it is, with a key and an admin added that the log never had.
    let forge = |real: &Snapshot| {
        let mut state: Value = serde_json::from_str(&real.state).unwrap();
        let acme = &mut state["orgs"]["acme"];
        let mut k = acme["keys"]["dash"].clone();
        k["sha256"] = json!(sha(&planted));
        k["role"] = json!("writer");
        acme["keys"]["planted"] = k;
        acme["members"]["mallory@evil.com"] = acme["members"]["alice@acme.com"].clone();
        let mut forged = real.clone();
        forged.state = state.to_string();
        forged.taken_at = chrono::Utc::now().timestamp_micros();
        forged
    };
    let served = async |s: &str| {
        let (key_status, _) = post(s, "/me", &planted, &json!({})).await;
        let (admin_status, body) =
            post(s, "/admin", &mallory, &json!({"op": "show", "org": "acme"})).await;
        (key_status, admin_status, body)
    };

    // Unsealed (a server without the key wrote it, or anyone): checked against the log, and refused.
    let real = Snapshot::of(&store.directory().await.unwrap(), "memstore", 0);
    store
        .append_directory_snapshot(&forge(&real))
        .await
        .unwrap();
    let fresh = serve_keyed(catalog.clone(), &issuer, None).await;
    let (key_status, admin_status, body) = served(&fresh).await;
    assert_eq!(key_status, 401, "a key the log never made was served");
    assert_eq!(admin_status, 403, "an admin the log never made: {body}");
    let (status, _) = post(&fresh, "/me", &key, &json!({})).await;
    assert_eq!(status, 200, "acme's own key");

    // Sealed by a server holding the key, then changed: the seal no longer opens, so it is checked against
    // the log too, and refused.
    let secret = auth::secret::SecretKey::parse(&"ab".repeat(32)).unwrap();
    let sealing = Store::new(catalog.clone()).with_directory_key(Some(secret.clone()));
    let real = sealing.snapshot_directory("memstore").await.unwrap();
    assert!(real.sealed(&secret));
    store
        .append_directory_snapshot(&forge(&real))
        .await
        .unwrap();
    let keyed = serve_keyed(catalog.clone(), &issuer, Some(secret.clone())).await;
    let (key_status, admin_status, body) = served(&keyed).await;
    assert_eq!(key_status, 401, "a key the log never made was served");
    assert_eq!(admin_status, 403, "an admin the log never made: {body}");
    let (status, _) = post(&keyed, "/me", &key, &json!({})).await;
    assert_eq!(status, 200, "acme's own key");

    // A change of an op this engine doesn't know, at a version it reads: no key is served, on any server,
    // and none of them is ready to take traffic.
    store
        .append_directory(&[Event::new("svc:platform", "key.someday", "acme").detail("dash")])
        .await
        .unwrap();
    for server in [&s, &fresh, &keyed] {
        let t = Instant::now();
        while post(server, "/me", &key, &json!({})).await.0 != 401 {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "{server} still serves acme's key past a change it can't read"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let alice = id_token(&issuer, "alice@acme.com");
        assert_eq!(post(server, "/me", &alice, &json!({})).await.0, 401);
        let ready = reqwest::get(format!("{server}/ready")).await.unwrap();
        assert_eq!(ready.status().as_u16(), 503, "{server} says it is ready");
        let ready: Value = ready.json().await.unwrap();
        assert_eq!(ready["directory_blocked"], true, "{ready}");
    }
}

/// A repository's skill (`/skills/review`, `skill:<name>` feedback) reaches only its own readers: a member it isn't
/// shared with neither sees it nor its grading, nor can vote on it; one who reads it still can't ask for a review,
/// which only the memory's admins do.
#[tokio::test]
async fn a_repo_skill_reaches_only_its_readers_and_only_admins_review_it() {
    let (s, issuer, _dir) = start_with(false).await;
    let (alice, bob) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "bob@acme.com"),
    );
    for who in [&alice, &bob] {
        let (status, body) = post(&s, "/me", who, &json!({})).await;
        assert_eq!(status, 200, "{body}");
    }
    let now = chrono::Utc::now().timestamp_micros();
    let skill = |name: &str, acl: &str| {
        json!({
            "source": format!("github:acme/app#skill/.claude/skills/{name}/SKILL.md"),
            "occurred_at": now,
            "acl": [acl],
            "document": format!("repo-skills/acme/app/.claude/skills/{name}/SKILL.md"),
            "body": format!("---\nname: {name}\ndescription: How to {name}.\n---\n\n# {name}\n\n1. Do the thing.\n"),
        })
    };
    let (status, body) = post(
        &s,
        "/ingest?org=acme",
        ADMIN_KEY,
        &json!({"episodes": [
            skill("rotate-keys", "user:alice@acme.com"),
            skill("ship-release", "group:acme.all"),
        ]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let names = |b: &Value| -> Vec<String> {
        b["skills"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect()
    };
    let list = json!({"op": "list"});
    let (status, body) = post(&s, "/skills/review?org=acme", &alice, &list).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(names(&body), ["rotate-keys", "ship-release"], "{body}");
    assert_eq!(body["may_review"], true, "{body}");
    // Bob reads only the one shared with everyone, and isn't offered a review.
    let (status, body) = post(&s, "/skills/review?org=acme", &bob, &list).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(names(&body), ["ship-release"], "{body}");
    assert_eq!(body["may_review"], false, "{body}");
    // Alice's, by name or by key, answers him as a skill that doesn't exist; nor can he vote on it.
    for wanted in [
        "rotate-keys",
        "repo-skills/acme/app/.claude/skills/rotate-keys/SKILL.md",
    ] {
        let (status, body) = post(
            &s,
            "/skills/review?org=acme",
            &bob,
            &json!({"op": "get", "skill": wanted}),
        )
        .await;
        assert_eq!(status, 400, "{body}");
        assert!(!body.to_string().contains("Do the thing"), "{body}");
    }
    let (status, body) = post(
        &s,
        "/feedback?org=acme",
        &bob,
        &json!({"fact_id": "skill:rotate-keys", "signal": "negative", "reason": "x"}),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    let (status, body) = post(
        &s,
        "/feedback?org=acme",
        &bob,
        &json!({"fact_id": "skill:ship-release", "signal": "positive"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // Another repository holds a skill of the same name, Alice's alone. Its votes and its uses are its own: none of
    // them reaches the shared one's readers, by name or by count.
    let other = "repo-skills/acme/other/.claude/skills/ship-release/SKILL.md";
    let (status, body) = post(
        &s,
        "/ingest?org=acme",
        ADMIN_KEY,
        &json!({"episodes": [{
            "source": "github:acme/other#skill/.claude/skills/ship-release/SKILL.md",
            "occurred_at": now, "acl": ["user:alice@acme.com"], "document": other,
            "body": "---\nname: ship-release\ndescription: The other one.\n---\n\n# Other\n",
        }]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // Two she reads go by the name: she names one by its key.
    let (status, body) = post(
        &s,
        "/feedback?org=acme",
        &alice,
        &json!({"fact_id": "skill:ship-release", "signal": "negative"}),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.to_string().contains(other), "{body}");
    let (status, body) = post(
        &s,
        "/feedback?org=acme",
        &alice,
        &json!({"fact_id": format!("skill:{other}"), "signal": "very_negative", "reason": "zzotherreason"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // A session in the other repository that loads it.
    let (status, started) = post(
        &s,
        "/sessions?org=acme",
        &alice,
        &json!({"harness": "claude-code"}),
    )
    .await;
    assert_eq!(status, 200, "{started}");
    let (status, body) = post(
        &s,
        "/sessions/end?org=acme",
        &alice,
        &json!({"session_id": started["session_id"], "repo": "acme/other", "task": "Ship it",
                "transcript": "User: Ship it\n  tool Skill {\"skill\":\"ship-release\"}\n    -> ok\nClaude: Shipped."}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let get = |who: String, skill: &str| {
        let (s, skill) = (s.clone(), skill.to_string());
        async move {
            post(
                &s,
                "/skills/review?org=acme",
                &who,
                &json!({"op": "get", "skill": skill}),
            )
            .await
        }
    };
    let shared = "repo-skills/acme/app/.claude/skills/ship-release/SKILL.md";
    // The shared one: Bob's vote alone, and no use; the other: Alice's vote and the session's use.
    let t = std::time::Instant::now();
    loop {
        let (status, mine) = get(alice.clone(), other).await;
        assert_eq!(status, 200, "{mine}");
        if mine["graded"]["uses"] == 1 || t.elapsed() > Duration::from_secs(15) {
            assert_eq!(mine["graded"]["uses"], 1, "{mine}");
            assert_eq!(mine["feedback"]["very_negative"], 1, "{mine}");
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for who in [&alice, &bob] {
        let (status, theirs) = get(who.clone(), shared).await;
        assert_eq!(status, 200, "{theirs}");
        assert_eq!(theirs["graded"]["uses"], 0, "{theirs}");
        assert_eq!(theirs["feedback"]["very_negative"], 0, "{theirs}");
        assert_eq!(theirs["feedback"]["positive"], 1, "{theirs}");
        assert!(!theirs.to_string().contains("zzotherreason"), "{theirs}");
    }
    // Alice runs a session that loads the shared one. Its page lists it to both, but who ran it and what it was for
    // are hers: to Bob, a reader of the skill and no admin, it is a session with neither. Nor does the skill's
    // history carry the other repository's skill of the same name.
    let (status, started) = post(
        &s,
        "/sessions?org=acme",
        &alice,
        &json!({"harness": "claude-code"}),
    )
    .await;
    assert_eq!(status, 200, "{started}");
    let (status, body) = post(
        &s,
        "/sessions/end?org=acme",
        &alice,
        &json!({"session_id": started["session_id"], "repo": "acme/app", "task": "zzalicetask rotate the vault",
                "transcript": "User: zzalicetask rotate the vault\n  tool Skill {\"skill\":\"ship-release\"}\n    -> ok\nClaude: Done."}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let t = std::time::Instant::now();
    loop {
        let (status, hers) = get(alice.clone(), shared).await;
        assert_eq!(status, 200, "{hers}");
        if hers["uses"]["sessions"]
            .as_array()
            .is_some_and(|a| a.len() == 1)
            || t.elapsed() > Duration::from_secs(15)
        {
            let used = &hers["uses"]["sessions"][0];
            assert_eq!(used["person"], "alice@acme.com", "{hers}");
            assert!(
                used["task"]
                    .as_str()
                    .is_some_and(|t| t.contains("zzalicetask")),
                "{hers}"
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (status, his) = get(bob.clone(), shared).await;
    assert_eq!(status, 200, "{his}");
    let used = his["uses"]["sessions"].as_array().unwrap();
    assert_eq!(used.len(), 1, "{his}");
    assert!(
        used[0]["person"].is_null() && used[0]["task"].is_null(),
        "{his}"
    );
    assert!(
        !his.to_string().contains("zzalicetask") && !his.to_string().contains("alice@acme.com"),
        "{his}"
    );
    assert!(
        !his["versions"].to_string().contains("The other one"),
        "{his}"
    );
    // He reads the shared one, but a review is the admins'.
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &bob,
        &json!({"op": "review", "skill": "ship-release"}),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.to_string().contains("admins"), "{body}");
    // Nor can the org's own ingest key write a proposal: they are the engine's.
    let feed = "msk_acme_feed_for_repo_skills_review_0001";
    let (status, body) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "create_key", "org": "acme", "name": "feed", "role": "ingest", "key": feed}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(
        &s,
        "/ingest",
        feed,
        &json!({"episodes": [{
            "source": "doc:fake", "occurred_at": now, "acl": ["group:acme.all"],
            "document": "skill-proposals/acme/app/.claude/skills/ship-release/SKILL.md", "body": "{}",
        }]}),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.to_string().contains("server's own"), "{body}");
    // A skill is imported by the memory's people, never by a key: the org's ingest key neither calls `import` nor
    // writes an imported skill by its document or its source.
    let import_for = |name: &str, how: &str, share: &str| {
        json!({"op": "import", "share": share, "skills": [{
            "path": format!("{name}/SKILL.md"),
            "body": format!("---\nname: {name}\ndescription: How to {name}.\n---\n\n# {name} {how}\n"),
        }]})
    };
    let import = |name: &str, how: &str| import_for(name, how, "org");
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        feed,
        &import("zzfeedskill", ""),
    )
    .await;
    assert!(status != 200, "{status} {body}");
    for ep in [
        json!({"source": "doc:fake", "document": "imported-skills/ship-release"}),
        json!({"source": "skill-import:alice@acme.com:ship-release"}),
    ] {
        let mut ep = ep;
        ep["occurred_at"] = json!(now);
        ep["acl"] = json!(["group:acme.all"]);
        ep["body"] = json!("---\nname: ship-release\n---\n# zzforged\n");
        let (status, body) = post(&s, "/ingest", feed, &json!({"episodes": [ep]})).await;
        assert_eq!(status, 400, "{body}");
        assert!(body.to_string().contains("server's own"), "{body}");
    }
    // Alice (an admin) and Bob (a member) each import one, and each reads both; neither reads the forged one. A
    // member's import reaches everyone's agents, so Bob can't replace Alice's skill; Alice may update his.
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &alice,
        &import("zzimported", ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["imported"][0]["key"], "imported-skills/zzimported",
        "{body}"
    );
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &bob,
        &import("zzbobskill", ""),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["imported"][0]["name"], "zzbobskill", "{body}");
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &bob,
        &import("zzimported", "zzbobs"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["refused"][0]["why"]
            .as_str()
            .is_some_and(|w| w.contains("someone else")),
        "{body}"
    );
    assert_eq!(body["updated"], json!([]), "{body}");
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &alice,
        &import("zzbobskill", "v2"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["updated"][0]["name"], "zzbobskill", "{body}");
    for who in [&alice, &bob] {
        let (status, body) = post(&s, "/skills/review?org=acme", who, &list).await;
        assert_eq!(status, 200, "{body}");
        let names = names(&body);
        assert!(
            names.contains(&"zzimported".to_string()) && names.contains(&"zzbobskill".to_string()),
            "{body}"
        );
        assert!(
            !body.to_string().contains("zzforged") && !body.to_string().contains("zzfeedskill"),
            "{body}"
        );
    }
    // What a reader's client writes where Claude Code loads skills (`imported`), and the `skills` tool, are the same
    // skill to Bob, named as it loads; Gary, an admin of another org, gets none of acme's, in his own org or naming
    // acme's.
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &bob,
        &json!({"op": "imported"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let alices = body["skills"]
        .as_array()
        .and_then(|a| a.iter().find(|k| k["name"] == "zzimported"))
        .unwrap_or_else(|| panic!("{body}"));
    assert!(
        alices["skill_md"]
            .as_str()
            .is_some_and(|t| t.contains("name: zzimported")
                && t.contains("How to zzimported")
                && !t.contains("zzbobs")),
        "{body}"
    );
    let gary = id_token(&issuer, "gary@globex.com");
    let (status, body) = post(&s, "/me", &gary, &json!({})).await;
    assert_eq!(status, 200, "{body}");
    for path in ["/skills/review", "/skills/review?org=acme"] {
        let (status, body) = post(&s, path, &gary, &json!({"op": "imported"})).await;
        assert!(
            status != 200 || body["skills"] == json!([]),
            "{path}: {status} {body}"
        );
        assert!(!body.to_string().contains("zzimported"), "{path}: {body}");
    }
    for path in ["/mcp", "/mcp?org=acme"] {
        for args in [json!({}), json!({"skill": "imported:zzimported"})] {
            let (_, body) = post(
                &s,
                path,
                &gary,
                &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": "skills", "arguments": args}}),
            )
            .await;
            assert!(
                !body.to_string().contains("How to zzimported")
                    && !body.to_string().contains("imported:zzimported`"),
                "{path} {args}: {body}"
            );
        }
    }
    // A skill imported without a `share` is its importer's alone, under their own key: Alice, an admin, reads Bob's in
    // Studio (the list, its key), read-only, but her agents load none of it (her client's skills, the `skills` tool).
    // Her own of the same name is neither refused nor told of his, and each loads their own.
    let private = |b: &Value| b.to_string().contains("zzbobsecret");
    let mut solo = import("zzprivate", "zzbobsecret");
    solo.as_object_mut().unwrap().remove("share");
    let (status, body) = post(&s, "/skills/review?org=acme", &bob, &solo).await;
    assert_eq!(status, 200, "{body}");
    let bobs_key = "imported-skills/~bob@acme.com/zzprivate";
    assert_eq!(body["imported"][0]["key"], bobs_key, "{body}");
    let alice_reads_none_of_bobs = |when: &'static str| {
        let (s, alice) = (&s, &alice);
        async move {
            let (_, body) = post(
                s,
                "/skills/review?org=acme",
                alice,
                &json!({"op": "imported"}),
            )
            .await;
            assert!(
                !private(&body) && !body.to_string().contains("~bob@acme.com"),
                "{when}: imported: {body}"
            );
            let (_, body) = post(s, "/skills/review?org=acme", alice, &json!({"op": "list"})).await;
            assert!(body.to_string().contains(bobs_key), "{when}: list: {body}");
            let get = json!({"op": "get", "skill": bobs_key});
            let (status, body) = post(s, "/skills/review?org=acme", alice, &get).await;
            assert_eq!(status, 200, "{when}: {body}");
            assert!(private(&body), "{when}: {body}");
            assert_eq!(
                (&body["may_delete"], &body["may_share"]),
                (&json!(false), &json!(false)),
                "{when}: read-only: {body}"
            );
            let (_, body) = post(
                s,
                "/mcp?org=acme",
                alice,
                &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": "skills", "arguments": {"skill": "imported:zzprivate"}}}),
            )
            .await;
            assert!(!private(&body), "{when}: skills tool: {body}");
        }
    };
    alice_reads_none_of_bobs("kept to himself").await;
    let (status, body) = post(&s, "/skills/review?org=acme", &bob, &list).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.to_string().contains(bobs_key), "{body}");
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &alice,
        &import_for("zzprivate", "zzalicesown", "me"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["imported"][0]["key"], "imported-skills/~alice@acme.com/zzprivate",
        "{body}"
    );
    assert!(!body.to_string().contains("bob"), "{body}");
    alice_reads_none_of_bobs("each kept their own").await;
    // A group is shared with by its members: Bob isn't in one he names.
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &bob,
        &import_for("zzprivate", "zzbobsecret", "group:zznotbobs"),
    )
    .await;
    assert!(status != 200, "{status} {body}");
    alice_reads_none_of_bobs("shared with a group he isn't in").await;
    // Shared with the org, Alice reads it (her client still loads her own of the name); kept to himself again, every
    // version of it is gone from her at once.
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &bob,
        &import_for("zzprivate", "zzbobsecret", "org"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["updated"][0]["share"], "org", "{body}");
    let (status, body) = post(&s, "/skills/review?org=acme", &alice, &list).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.to_string().contains(bobs_key), "{body}");
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &alice,
        &json!({"op": "imported"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body.to_string().contains("zzalicesown") && !private(&body),
        "{body}"
    );
    let (status, body) = post(&s, "/skills/review?org=acme", &bob, &solo).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["updated"][0]["share"], "me", "{body}");
    alice_reads_none_of_bobs("kept to himself again").await;

    // The connector's ops are the org's own ingest key's: another org's key gets nothing of acme's, whichever org it
    // names; acme's own key lists only acme's.
    let globex_feed = "msk_globex_feed_for_repo_skills_review_001";
    let (status, body) = post(
        &s,
        "/admin",
        ADMIN_KEY,
        &json!({"op": "create_key", "org": "globex", "name": "feed", "role": "ingest", "key": globex_feed}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    for path in ["/skills/review?org=acme", "/skills/review"] {
        for op in [
            json!({"op": "connector_list"}),
            json!({"op": "pr", "skill": other, "pr": {"state": "closed"}}),
        ] {
            let (status, body) = post(&s, path, globex_feed, &op).await;
            if op["op"] == "pr" {
                // Acme's skill isn't there to be found from globex.
                assert!(
                    status == 400 || status == 403,
                    "{path} {op}: {status} {body}"
                );
                assert!(!body.to_string().contains("rotate-keys"), "{body}");
            } else {
                assert!(
                    status != 200 || body["proposals"] == json!([]),
                    "{path} {op}: {status} {body}"
                );
                assert!(!body.to_string().contains("ship-release"), "{path}: {body}");
            }
        }
    }
    let (status, body) = post(&s, "/skills/review", feed, &json!({"op": "connector_list"})).await;
    assert_eq!(status, 200, "{body}");

    // An import of a skill the memory has already names the one there only to someone who reads it: Bob's
    // `ship-release` is refused, pointing at the repository's (his to read), while his `rotate-keys` is imported, his
    // answer saying nothing of Alice's skill of that name.
    let file = |name: &str| json!({"path": format!("{name}/SKILL.md"), "body": format!("# {name}\n\nBob's way.\n")});
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &bob,
        &json!({"op": "import", "share": "org", "skills": [file("ship-release"), file("rotate-keys")]}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["refused"][0]["path"], "ship-release/SKILL.md",
        "{body}"
    );
    assert_eq!(
        body["refused"][0]["duplicate_of"][0]["key"],
        "repo-skills/acme/app/.claude/skills/ship-release/SKILL.md",
        "{body}"
    );
    assert_eq!(body["imported"][0]["name"], "rotate-keys", "{body}");
    assert_eq!(body["refused"].as_array().unwrap().len(), 1, "{body}");
    assert!(
        !body
            .to_string()
            .contains("repo-skills/acme/app/.claude/skills/rotate-keys"),
        "{body}"
    );

    // The team imports copies of both repository skills anyway (an admin, asking for the copy). A reader of the
    // repository's comes to it first: Bob reads `ship-release`'s, so his list has it once, saying it has a copy, and
    // only an admin retires the copy. Alice's `rotate-keys` he doesn't read: its copy stays his, and nothing he reads
    // names her skill.
    let file = |name: &str| json!({"path": format!("{name}/SKILL.md"), "body": format!("# {name}\n\nThe team's way.\n")});
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &alice,
        &json!({"op": "import", "share": "org", "skills": [file("ship-release"), file("rotate-keys")], "duplicates": "import"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = post(&s, "/skills/review?org=acme", &bob, &list).await;
    assert_eq!(status, 200, "{body}");
    let rows: Vec<(&str, &str, &Value)> = body["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| ["ship-release", "rotate-keys"].contains(&r["name"].as_str().unwrap()))
        .map(|r| {
            (
                r["name"].as_str().unwrap(),
                r["origin"].as_str().unwrap(),
                &r["imported_copy"],
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                "ship-release",
                "repo",
                &json!("imported-skills/ship-release")
            ),
            ("rotate-keys", "imported", &Value::Null)
        ],
        "{body}"
    );
    assert!(
        !body
            .to_string()
            .contains("repo-skills/acme/app/.claude/skills/rotate-keys"),
        "{body}"
    );
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &bob,
        &json!({"op": "get", "skill": "imported-skills/rotate-keys"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        !body
            .to_string()
            .contains("repo-skills/acme/app/.claude/skills/rotate-keys"),
        "{body}"
    );
    let retire = json!({"op": "retire_copy", "skill": "ship-release"});
    let (status, body) = post(&s, "/skills/review?org=acme", &bob, &retire).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.to_string().contains("admins"), "{body}");
    // Alice reads two repositories' `ship-release`: by name it is ambiguous, and by its key she retires the copy.
    let (status, body) = post(&s, "/skills/review?org=acme", &alice, &retire).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.to_string().contains("name one by its key"), "{body}");
    // Bob's client loads the copy (read twice: the second is served what the first read), and once it is retired
    // it is gone from his client at once, with the version his client says it holds.
    let copy_of = |b: &Value| {
        b["skills"]
            .as_array()
            .and_then(|a| {
                a.iter()
                    .find(|k| k["key"] == "imported-skills/ship-release")
            })
            .cloned()
    };
    let mut held = json!({});
    for _ in 0..2 {
        let (status, body) = post(
            &s,
            "/skills/review?org=acme",
            &bob,
            &json!({"op": "imported"}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let copy = copy_of(&body).unwrap_or_else(|| panic!("{body}"));
        assert!(
            copy["skill_md"]
                .as_str()
                .is_some_and(|t| t.contains("The team's way")),
            "{body}"
        );
        held = body["skills"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| {
                (
                    k["name"].as_str().unwrap().to_string(),
                    k["episode_id"].clone(),
                )
            })
            .collect::<serde_json::Map<_, _>>()
            .into();
    }
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &bob,
        &json!({"op": "imported", "held": held}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"unchanged": true}), "{body}");
    let retire = json!({"op": "retire_copy", "skill": "repo-skills/acme/app/.claude/skills/ship-release/SKILL.md"});
    let (status, body) = post(&s, "/skills/review?org=acme", &alice, &retire).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["retired"], "imported-skills/ship-release", "{body}");
    for args in [
        json!({"op": "imported"}),
        json!({"op": "imported", "held": held}),
    ] {
        let (status, body) = post(&s, "/skills/review?org=acme", &bob, &args).await;
        assert_eq!(status, 200, "{body}");
        assert!(
            body["skills"].is_array() && copy_of(&body).is_none(),
            "a retired copy is still loaded: {body}"
        );
    }
    let (status, body) = post(
        &s,
        "/skills/review?org=acme",
        &bob,
        &json!({"op": "get", "skill": "imported-skills/ship-release"}),
    )
    .await;
    assert_eq!(status, 400, "{body}");

    // Who reads a source's episodes changes for its org's admin or its org's own ingest key in its own memory (what a
    // connector sends when an admin changes a source's readers, for what it wrote before), never for a member, and
    // never over a source family too wide, the server's own sources, one episode, or another org's memory.
    let to_all = |prefix: &str| json!({"source_prefix": prefix, "acl": ["group:acme.all"]});
    let rotate = "github:acme/app#skill/.claude/skills/rotate-keys/";
    let (status, body) = post(&s, "/acl?org=acme", &bob, &to_all(rotate)).await;
    assert_eq!(status, 403, "{body}");
    // Too wide a family, and the server's own records: agents' notes and people's sessions (`mcp:`), dreams' links.
    for wide in ["github:", "mcp:remember_memory:", "dream:links:"] {
        let (status, body) = post(&s, "/acl?org=acme", feed, &to_all(wide)).await;
        assert_eq!(status, 403, "{wide}: {body}");
    }
    let (status, body) = post(
        &s,
        "/acl?org=acme",
        feed,
        &json!({"episode_id": "0".repeat(64), "acl": ["group:acme.all"]}),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    // Globex's own key changes only globex's memory: nothing of acme's.
    let (status, body) = post(&s, "/acl?org=acme", globex_feed, &to_all(rotate)).await;
    assert!(status != 200 || body["changed"] == 0, "{status} {body}");
    let get_rotate =
        json!({"op": "get", "skill": "repo-skills/acme/app/.claude/skills/rotate-keys/SKILL.md"});
    let (status, body) = post(&s, "/skills/review?org=acme", &bob, &get_rotate).await;
    assert_eq!(status, 400, "Alice's skill is still hers: {body}");
    // Acme's own key opens Alice's skill to everyone in acme: Bob reads it.
    let (status, body) = post(&s, "/acl?org=acme", feed, &to_all(rotate)).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["changed"].as_u64().unwrap_or(0) >= 1, "{body}");
    let (status, body) = post(&s, "/skills/review?org=acme", &bob, &get_rotate).await;
    assert_eq!(status, 200, "{body}");
}

/// What became of a pull request reaches every session of the org that opened or pushed to it, whoever's, only
/// through the org's connector (its own ingest key, as the control plane's GitHub App webhook sends it): GitHub
/// doesn't say which member's session opened a PR. A member's event reaches their own sessions alone, as it did;
/// the same event sent again adds nothing; and another org's connector, a team's ingest key, and the connector
/// acting for a member (`x-memstore-as`) reach none of the org's sessions. Sessions are committed every second here,
/// so the log the operator reads shows what each one holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_s_outcome_reaches_the_org_s_sessions_only_through_its_connector() {
    if !crate::own_process(
        "security_review::a_pr_s_outcome_reaches_the_org_s_sessions_only_through_its_connector",
    ) {
        return;
    }
    unsafe {
        std::env::set_var("AMPUP_MEMORY_SESSION_FLUSH_SECS", "1");
    }
    let (s, issuer, _dir) = start_with(false).await;
    let (alice, bob) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "bob@acme.com"),
    );
    for who in [&alice, &bob] {
        let (status, body) = post(&s, "/me", who, &json!({})).await;
        assert_eq!(status, 200, "{body}");
    }
    // A session of `who`'s that ended with `transcript`: its id.
    let session = |who: String, transcript: &'static str| {
        let s = s.clone();
        async move {
            let (status, started) = post(
                &s,
                "/sessions?org=acme",
                &who,
                &json!({"harness": "claude-code"}),
            )
            .await;
            assert_eq!(status, 200, "{started}");
            let (status, body) = post(
                &s,
                "/sessions/end?org=acme",
                &who,
                &json!({"session_id": started["session_id"], "repo": "acme/app", "task": "Ship it",
                        "transcript": transcript}),
            )
            .await;
            assert_eq!(status, 200, "{body}");
            started["session_id"].as_str().unwrap().to_string()
        }
    };
    let opened = "User: Ship it\n  tool Bash {\"command\":\"gh pr create --fill\"}\n    -> https://github.com/acme/app/pull/7\nClaude: Opened #7.";
    let pushed = "User: Ship it\n  tool Bash {\"command\":\"git push -u origin feat-x\"}\n    -> To github.com:acme/app.git  * [new branch] feat-x -> feat-x\nClaude: Pushed.";
    let alices = session(alice.clone(), opened).await;
    let alices_push = session(alice.clone(), pushed).await;
    let bobs = session(bob.clone(), opened).await;
    // A session's PR links as the log the operator reads holds them: `number|branch:kind+kind` each.
    let links = |id: String| {
        let s = s.clone();
        async move {
            let (status, body) = post(
                &s,
                "/admin",
                ADMIN_KEY,
                &json!({"op": "activity", "org": "acme", "id": id}),
            )
            .await;
            assert_eq!(status, 200, "{body}");
            body["entries"][0]["session"]["prs"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|p| {
                    let kinds: Vec<&str> = p["events"]
                        .as_array()
                        .map(|e| e.iter().filter_map(|e| e["kind"].as_str()).collect())
                        .unwrap_or_default();
                    format!(
                        "{}#{}:{}",
                        p["repo"].as_str().unwrap_or_default(),
                        p["number"]
                            .as_u64()
                            .map_or(p["branch"].as_str().unwrap_or("?").to_string(), |n| n
                                .to_string()),
                        kinds.join("+")
                    )
                })
                .collect::<Vec<String>>()
        }
    };
    // Each session holds `want`, once its rows are committed.
    let holds = |want: Vec<(String, &'static str)>| async move {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            let mut all = true;
            for (id, w) in &want {
                all &= links(id.clone()).await == [w.to_string()];
            }
            if all {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    };
    assert!(
        holds(vec![
            (alices.clone(), "acme/app#7:"),
            (alices_push.clone(), "acme/app#feat-x:"),
            (bobs.clone(), "acme/app#7:")
        ])
        .await,
        "{:?} {:?} {:?}",
        links(alices.clone()).await,
        links(alices_push.clone()).await,
        links(bobs.clone()).await
    );

    // Bob's event reaches his own session, never Alice's.
    let closed7 = json!({"repo": "acme/app", "number": 7, "event": "closed"});
    let (status, body) = post(&s, "/sessions/prs?org=acme", &bob, &closed7).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sessions"], 1, "{body}");

    let feed = "msk_acme_feed_for_session_pr_outcomes_0001";
    let globex_feed = "msk_globex_feed_for_session_pr_outcomes_01";
    let team_feed = "msk_acme_eng_feed_for_session_pr_outcomes1";
    for change in [
        json!({"op": "create_key", "org": "acme", "name": "feed", "role": "ingest", "key": feed}),
        json!({"op": "create_key", "org": "globex", "name": "feed", "role": "ingest", "key": globex_feed}),
        json!({"op": "create_team", "org": "acme", "team": "eng"}),
        json!({"op": "create_key", "org": "acme", "team": "eng", "name": "engfeed", "role": "ingest", "key": team_feed}),
    ] {
        let (status, body) = post(&s, "/admin", ADMIN_KEY, &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }

    // Refused: another org's connector naming acme, acme's team's ingest key (in its team, or naming the org), and
    // acme's connector acting for Alice. Globex's connector in its own org reaches none of acme's sessions.
    let reverted7 = json!({"repo": "acme/app", "number": 7, "event": "reverted", "by": 8});
    for (who, bearer, path) in [
        (
            "globex's connector in acme",
            globex_feed,
            "/sessions/prs?org=acme",
        ),
        (
            "acme's team key in its team",
            team_feed,
            "/sessions/prs?org=acme&team=eng",
        ),
        (
            "acme's team key in acme",
            team_feed,
            "/sessions/prs?org=acme",
        ),
    ] {
        let (status, body) = post(&s, path, bearer, &reverted7).await;
        assert_eq!(status, 403, "{who}: {body}");
    }
    let (status, body) = post(&s, "/sessions/prs", globex_feed, &reverted7).await;
    assert!(
        status == 403 || body["sessions"] == 0,
        "globex's connector in globex: {status} {body}"
    );
    let r = CLIENT
        .post(format!("{s}/sessions/prs?org=acme"))
        .bearer_auth(feed)
        .header("x-memstore-as", "alice@acme.com")
        .body(reverted7.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 403, "{}", r.text().await.unwrap());

    // Acme's connector: the merge reaches Alice's session and Bob's, once however often it is sent.
    let merged7 = json!({"repo": "acme/app", "number": 7, "event": "merged"});
    let (status, body) = post(&s, "/sessions/prs?org=acme", feed, &merged7).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sessions"], 2, "{body}");
    let (status, body) = post(&s, "/sessions/prs?org=acme", feed, &merged7).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sessions"], 0, "{body}");
    // A PR on the branch Alice pushed, its repository cased as GitHub may: her link learns its number with the merge.
    let merged9 = json!({"repo": "ACME/App", "number": 9, "branch": "feat-x", "event": "merged"});
    let (status, body) = post(&s, "/sessions/prs?org=acme", feed, &merged9).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sessions"], 1, "{body}");
    // Committed: Alice's session has the merge alone (none of the refused callers' reverts, nor Bob's close), once;
    // Bob's his close and the merge.
    assert!(
        holds(vec![
            (alices.clone(), "acme/app#7:merged"),
            (alices_push.clone(), "acme/app#9:merged"),
            (bobs.clone(), "acme/app#7:closed+merged")
        ])
        .await,
        "{:?} {:?} {:?}",
        links(alices.clone()).await,
        links(alices_push.clone()).await,
        links(bobs.clone()).await
    );
    // It still reads nothing: its answer is a count, and it opens no session.
    let (status, body) = post(&s, "/sessions?org=acme", feed, &json!({"harness": "x"})).await;
    assert_eq!(status, 403, "{body}");
}
