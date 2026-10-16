//! Cloud Run behind Google's Identity-Aware Proxy: people sign in with Google Workspace at the proxy and
//! reach the service with IAP's signed assertion; services still come with an API key or a Google ID token.
//! Google's side is a stand-in: IAP's key file, Cloud Identity's group lookup and tokeninfo.

use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use memstore::auth::{self, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use p256::pkcs8::EncodePrivateKey;
use serde_json::{Value, json};
use sha2::Digest;

const BOT_KEY: &str = "msk_slack_ingest_bot_key";
const OPS_KEY: &str = "msk_ops_admin_key";
const AUDIENCE: &str = "/projects/123/locations/us-central1/services/memstore";
const RUN_URL: &str = "https://memstore-abc-uc.a.run.app";
/// The service account's token the stand-in Google APIs expect.
const GCP_TOKEN: &str = "ya29.stand-in";
/// A Google ID token tokeninfo vouches for (a service account calling the service directly).
const GSA_TOKEN: &str = "gsa.id.token";
const GSA: &str = "ingest@proj.iam.gserviceaccount.com";

struct Key {
    kid: String,
    pem: String,
    jwk: Value,
}

fn es256_key(kid: &str) -> Key {
    let secret = p256::SecretKey::random(&mut rand::rngs::OsRng);
    let pem = secret
        .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
        .unwrap()
        .to_string();
    let mut jwk: Value = serde_json::from_str(&secret.public_key().to_jwk_string()).unwrap();
    jwk["kid"] = json!(kid);
    jwk["alg"] = json!("ES256");
    jwk["use"] = json!("sig");
    Key {
        kid: kid.into(),
        pem,
        jwk,
    }
}

/// Google, as far as the server sees it: IAP's keys at `/iap/keys`, Cloud Identity's transitive group lookup
/// (Alice is in ENG@acme.com, Bob's lookup fails, anyone else is in no group), and tokeninfo (one service
/// account's token is valid, nothing else).
struct Google {
    url: String,
    keys: Arc<Mutex<Vec<Value>>>,
    key_reads: Arc<AtomicUsize>,
}

async fn google(published: Vec<Value>) -> Google {
    let keys = Arc::new(Mutex::new(published));
    let key_reads = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (k, n) = (keys.clone(), key_reads.clone());
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let (k, n) = (k.clone(), n.clone());
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        let (k, n) = (k.clone(), n.clone());
                        async move {
                            let path = req.uri().path().to_string();
                            let query = req.uri().query().unwrap_or_default().to_string();
                            let bearer = req
                                .headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or_default()
                                .to_string();
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let (status, out) = match path.as_str() {
                                "/iap/keys" => {
                                    n.fetch_add(1, Ordering::SeqCst);
                                    (200, json!({"keys": *k.lock().unwrap()}))
                                }
                                "/v1/groups/-/memberships:searchTransitiveGroups" => {
                                    let who = |e: &str| query.contains(&e.replace('@', "%40"));
                                    if bearer != format!("Bearer {GCP_TOKEN}") {
                                        (401, json!({"error": {"message": "no credentials"}}))
                                    } else if who("alice@acme.com") {
                                        (
                                            200,
                                            json!({"memberships": [{"groupKey": {"id": "ENG@acme.com"}}]}),
                                        )
                                    } else if who("bob@acme.com") {
                                        (500, json!({"error": {"message": "backend error"}}))
                                    } else {
                                        (200, json!({}))
                                    }
                                }
                                "/tokeninfo" if body == format!("id_token={GSA_TOKEN}") => (
                                    200,
                                    json!({"aud": RUN_URL, "email": GSA, "email_verified": "true",
                                       "sub": "1234567890", "iss": "https://accounts.google.com"}),
                                ),
                                "/tokeninfo" => (400, json!({"error": "invalid_token"})),
                                _ => (404, json!({})),
                            };
                            let mut res =
                                hyper::Response::new(Full::new(Bytes::from(out.to_string())));
                            *res.status_mut() = hyper::StatusCode::from_u16(status).unwrap();
                            Ok::<_, hyper::Error>(res)
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    Google {
        url,
        keys,
        key_reads,
    }
}

/// An RSA key as a JWK, and its private half (PEM).
fn rsa_key(kid: &str) -> (Value, String) {
    use base64::Engine;
    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    use rsa::traits::PublicKeyParts;
    let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let b64 = |b: Vec<u8>| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    (
        json!({"kty": "RSA", "use": "sig", "alg": "RS256", "kid": kid,
               "n": b64(key.n().to_bytes_be()), "e": b64(key.e().to_bytes_be())}),
        key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string(),
    )
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// An assertion as IAP mints it: `claims` are laid over a valid set for `email`.
fn assertion_with(key: &Key, email: &str, claims: Value) -> String {
    let t = now();
    let mut c = json!({"iss": auth::iap::ISSUER, "aud": AUDIENCE, "email": email,
                       "sub": format!("accounts.google.com:{}", email.len()), "hd": "acme.com",
                       "iat": t, "exp": t + 600});
    for (k, v) in claims.as_object().unwrap() {
        if v.is_null() {
            c.as_object_mut().unwrap().remove(k);
        } else {
            c[k] = v.clone();
        }
    }
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    header.kid = Some(key.kid.clone());
    jsonwebtoken::encode(
        &header,
        &c,
        &jsonwebtoken::EncodingKey::from_ec_pem(key.pem.as_bytes()).unwrap(),
    )
    .unwrap()
}

fn assertion(key: &Key, email: &str) -> String {
    assertion_with(key, email, json!({}))
}

fn keys_json() -> String {
    let row = |id: &str, key: &str, groups: &[&str], admin: bool| {
        json!({"id": id, "sha256": auth::hex(&sha2::Sha256::digest(key.as_bytes())),
               "user": format!("svc:{id}"), "groups": groups, "admin": admin})
    };
    json!([
        row("bot", BOT_KEY, &["slack-ingest"], false),
        row("ops", OPS_KEY, &[], true)
    ])
    .to_string()
}

#[derive(Clone, Copy)]
enum Cred<'a> {
    Iap(&'a str),
    Bearer(&'a str),
    Both(&'a str, &'a str),
    None,
}

fn with(req: reqwest::RequestBuilder, cred: Cred<'_>) -> reqwest::RequestBuilder {
    match cred {
        Cred::Iap(a) => req.header(auth::iap::HEADER, a),
        Cred::Bearer(t) => req.bearer_auth(t),
        Cred::Both(a, t) => req.header(auth::iap::HEADER, a).bearer_auth(t),
        Cred::None => req,
    }
}

struct Server {
    url: String,
    http: reqwest::Client,
}

impl Server {
    /// Which of `ids` the caller reads; `None` when refused.
    async fn readable(&self, cred: Cred<'_>, ids: &[&str]) -> Option<Vec<bool>> {
        let rows: Vec<Value> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| json!([i, id]))
            .collect();
        let res = with(self.http.post(format!("{}/episode", self.url)), cred)
            .body(json!({"data": rows}).to_string())
            .send()
            .await
            .unwrap();
        if res.status() == 401 {
            return None;
        }
        assert_eq!(res.status(), 200);
        let body: Value = res.json().await.unwrap();
        Some(
            body["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| !r[1].is_null())
                .collect(),
        )
    }

    async fn status(&self, cred: Cred<'_>) -> u16 {
        with(self.http.post(format!("{}/episode", self.url)), cred)
            .body(json!({"data": []}).to_string())
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn me(&self, cred: Cred<'_>) -> Value {
        let res = with(self.http.get(format!("{}/me", self.url)), cred)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        res.json().await.unwrap()
    }

    /// Waits out the server's snapshot catching up with what the test just wrote.
    async fn eventually(&self, cred: Cred<'_>, ids: &[&str], want: &[bool]) {
        let t = Instant::now();
        loop {
            let got = self.readable(cred, ids).await;
            if got.as_deref() == Some(want) {
                return;
            }
            assert!(
                t.elapsed() < Duration::from_secs(15),
                "got {got:?}, want {want:?}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

async fn write(store: &Store, text: &str, acl: &str) -> String {
    let ep = Episode::new("note:notes", text.as_bytes(), &[acl]);
    let fact = Fact::new("acme", "note", text).from_episodes(&[&ep]);
    store
        .commit(&Scope::Org, "writer", std::slice::from_ref(&ep), &[fact])
        .await
        .unwrap();
    ep.episode_id.to_string()
}

/// The `memstore` binary with nothing from the developer's environment but `env`.
fn memstore(dir: &std::path::Path, env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_memstore"));
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", dir)
        .env("MEMSTORE_CONFIG_DIR", dir)
        .env("MEMSTORE_PLATFORM", "local")
        .env("MEMSTORE_WAREHOUSE", format!("file://{}/wh", dir.display()));
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

/// `memstore serve` as a process of its own; killed when dropped.
struct Proc {
    child: Child,
    server: Server,
    log: std::path::PathBuf,
}

impl Proc {
    /// What the server logged, for a failing assertion's message.
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn spawn_serve(dir: &std::path::Path, env: &[(&str, &str)]) -> Proc {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let log = dir.join(format!("serve-{port}.log"));
    let child = memstore(dir, env)
        .args(["serve", "org", &port.to_string()])
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let mut p = Proc {
        child,
        server: Server {
            url: format!("http://127.0.0.1:{port}"),
            http: reqwest::Client::new(),
        },
        log,
    };
    let t = Instant::now();
    while p
        .server
        .http
        .get(format!("{}/", p.server.url))
        .send()
        .await
        .is_err()
    {
        assert!(
            p.child.try_wait().unwrap().is_none(),
            "memstore serve exited: {}",
            p.log()
        );
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "memstore serve never came up"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    p
}

/// `memstore serve` refusing to start: its error.
fn serve_refuses(dir: &std::path::Path, env: &[(&str, &str)]) -> String {
    let mut child = memstore(dir, env)
        .args(["serve", "org", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let t = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if t.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            panic!("memstore serve started with {env:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// `memstore identity check`: whether it passed, and what it printed.
fn identity_check(dir: &std::path::Path, env: &[(&str, &str)]) -> (bool, String) {
    let out = memstore(dir, env)
        .args(["identity", "check"])
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn people_sign_in_at_the_proxy_and_services_with_a_key() {
    // It serves in-process with IAP's settings in the environment (below), which no other test may see.
    if !crate::own_process("iap_flow::people_sign_in_at_the_proxy_and_services_with_a_key") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (iap1, iap2, rogue) = (es256_key("iap-1"), es256_key("iap-2"), es256_key("iap-1"));
    // IAP's key file also lists an RSA key (it never would): only ES256 keys are trusted.
    let (rsa_jwk, rsa_pem) = rsa_key("iap-rsa");
    let g = google(vec![iap1.jwk.clone(), rsa_jwk]).await;
    // The server's settings, process-wide (this is the one test here that serves in-process, in a process of
    // its own; the others run `memstore` with an environment of its own).
    unsafe {
        std::env::set_var("MEMSTORE_IAP_AUDIENCE", AUDIENCE);
        std::env::set_var("MEMSTORE_IAP_JWKS_URL", format!("{}/iap/keys", g.url));
        // IAP's keys are trusted for 2 s here (an hour by default), so rotation shows quickly.
        std::env::set_var("MEMSTORE_IAP_KEYS_TTL_SECS", "2");
        std::env::set_var("MEMSTORE_GOOGLE_API", &g.url);
        std::env::set_var("GCP_ACCESS_TOKEN", GCP_TOKEN);
        std::env::set_var("MEMSTORE_ID_AUDIENCE", RUN_URL);
    }
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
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
            token_auth: Some(TokenAuth::new(Some(&keys_json()), None).unwrap()),
            identity: Some("google,token".into()),
            disabled_file: Some(dir.path().join("disabled.json")),
            ..Default::default()
        },
    ));
    let url = format!("http://127.0.0.1:{port}");
    let server = Server {
        url: url.clone(),
        http: reqwest::Client::new(),
    };
    let up = Instant::now();
    while server.http.get(format!("{url}/")).send().await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let alice_note = write(&store, "alice's note", "user:alice@acme.com").await;
    let public = write(&store, "all hands", "*").await;
    let bot_config = write(&store, "ingest config", "group:slack-ingest").await;
    let eng = write(&store, "eng roadmap", "group:eng@acme.com").await;
    let gsa_note = write(&store, "ingest cursor", &format!("user:{GSA}")).await;
    let all = [&alice_note, &public, &bot_config, &eng, &gsa_note].map(String::as_str);
    let alice = assertion(&iap1, "Alice@Acme.com");

    // Services: the bot's key, and a service account's Google ID token (tokeninfo vouches for it).
    server
        .eventually(
            Cred::Bearer(BOT_KEY),
            &all,
            &[false, true, true, false, false],
        )
        .await;
    assert_eq!(
        server.readable(Cred::Bearer(GSA_TOKEN), &all).await,
        Some(vec![false, true, false, false, true])
    );
    // A bearer that is neither a key nor a token Google vouches for.
    assert_eq!(
        server.readable(Cred::Bearer("msk_made_up"), &all).await,
        None
    );
    assert_eq!(
        server.readable(Cred::Bearer("not-a-token"), &all).await,
        None
    );

    // Alice through the proxy: her note, the public one, and her Google group's (looked up in Cloud
    // Identity, its email folded). Her email is folded too.
    assert_eq!(
        server.readable(Cred::Iap(&alice), &all).await,
        Some(vec![true, true, false, true, false])
    );
    let me = server.me(Cred::Iap(&alice)).await;
    assert_eq!(me["user"], "alice@acme.com");
    assert_eq!(me["groups"], json!(["eng@acme.com"]));
    assert_eq!(me["admin"], false);
    // A bearer beside the assertion changes nothing: the proxy decides.
    for bearer in [BOT_KEY, OPS_KEY, "msk_made_up", GSA_TOKEN] {
        assert_eq!(
            server.readable(Cred::Both(&alice, bearer), &all).await,
            Some(vec![true, true, false, true, false]),
            "{bearer}"
        );
    }
    // Bob's group lookup fails: he gets in with no groups (fewer rights, never more). Carol is in none.
    assert_eq!(
        server
            .readable(Cred::Iap(&assertion(&iap1, "bob@acme.com")), &all)
            .await,
        Some(vec![false, true, false, false, false])
    );
    let carol = server
        .me(Cred::Iap(&assertion(&iap1, "carol@acme.com")))
        .await;
    assert_eq!(
        (carol["user"].clone(), carol["groups"].clone()),
        (json!("carol@acme.com"), json!([]))
    );
    // Within IAP's 30 s of clock skew, an assertion dated a little ahead is fine.
    let ahead = assertion_with(&iap1, "alice@acme.com", json!({"iat": now() + 10}));
    assert_eq!(server.status(Cred::Iap(&ahead)).await, 200);

    // Refused: no credential, and assertions IAP wouldn't have sent this service.
    assert_eq!(server.status(Cred::None).await, 401);
    let t = now();
    let refused = [
        (
            "another service",
            assertion_with(
                &iap1,
                "alice@acme.com",
                json!({"aud": "/projects/123/locations/us-central1/services/other"}),
            ),
        ),
        (
            "expired",
            assertion_with(
                &iap1,
                "alice@acme.com",
                json!({"iat": t - 1200, "exp": t - 600}),
            ),
        ),
        (
            "dated in the future",
            assertion_with(
                &iap1,
                "alice@acme.com",
                json!({"iat": t + 300, "exp": t + 900}),
            ),
        ),
        (
            "no iat",
            assertion_with(&iap1, "alice@acme.com", json!({"iat": null})),
        ),
        (
            "another issuer",
            assertion_with(
                &iap1,
                "alice@acme.com",
                json!({"iss": "https://accounts.google.com"}),
            ),
        ),
        (
            "no email",
            assertion_with(&iap1, "alice@acme.com", json!({"email": null})),
        ),
        (
            "a key IAP never published, same kid",
            assertion(&rogue, "alice@acme.com"),
        ),
        ("not a JWT", "garbage".to_string()),
    ];
    for (why, a) in &refused {
        assert_eq!(server.status(Cred::Iap(a)).await, 401, "{why}");
        // Nor does a valid bearer beside a bad assertion rescue it.
        assert_eq!(
            server.status(Cred::Both(a, BOT_KEY)).await,
            401,
            "{why}, with a key beside it"
        );
    }
    // Forged with HS256, IAP's public key as the secret: the algorithm is pinned to ES256.
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    header.kid = Some("iap-1".into());
    let hs = jsonwebtoken::encode(
        &header,
        &json!({"iss": auth::iap::ISSUER, "aud": AUDIENCE, "email": "alice@acme.com", "sub": "x",
                "iat": t, "exp": t + 600}),
        &jsonwebtoken::EncodingKey::from_secret(iap1.jwk["x"].as_str().unwrap().as_bytes()),
    )
    .unwrap();
    assert_eq!(server.status(Cred::Iap(&hs)).await, 401, "HS256");
    // Signed by the RSA key in IAP's file: IAP signs with ES256 only, so nothing else is trusted.
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("iap-rsa".into());
    let rs = jsonwebtoken::encode(
        &header,
        &json!({"iss": auth::iap::ISSUER, "aud": AUDIENCE, "email": "alice@acme.com", "sub": "x",
                "iat": t, "exp": t + 600}),
        &jsonwebtoken::EncodingKey::from_rsa_pem(rsa_pem.as_bytes()).unwrap(),
    )
    .unwrap();
    assert_eq!(server.status(Cred::Iap(&rs)).await, 401, "RS256");

    // Unknown keys don't hammer IAP's key file: at most one read per refetch interval (2 s here).
    let before = g.key_reads.load(Ordering::SeqCst);
    let flood = Instant::now();
    for _ in 0..20 {
        assert_eq!(
            server
                .status(Cred::Iap(&assertion(&es256_key("nobody"), "x@acme.com")))
                .await,
            401
        );
    }
    let intervals = (flood.elapsed().as_secs_f64() / 2.0).ceil() as usize;
    let reads = g.key_reads.load(Ordering::SeqCst) - before;
    assert!(
        reads <= intervals.max(1) + 1,
        "{reads} key reads for 20 unknown keys over {intervals} intervals"
    );

    // Disabling Alice from the CLI refuses her proxy-signed requests at once; enabling lets her back.
    let cli = |verb: &str| {
        let out = memstore(dir.path(), &[])
            .args(["users", verb, &url, "alice@acme.com", "--key", OPS_KEY])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "users {verb}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    cli("disable");
    assert_eq!(server.readable(Cred::Iap(&alice), &all).await, None);
    assert_eq!(
        server.status(Cred::Bearer(BOT_KEY)).await,
        200,
        "others are unaffected"
    );
    cli("enable");
    assert_eq!(
        server.readable(Cred::Iap(&alice), &all).await,
        Some(vec![true, true, false, true, false])
    );

    // IAP rotates its keys: now it publishes only iap-2. Once the keys are 2 s old they are re-read: an
    // assertion by the retired iap-1 (whose kid the server still holds) stops verifying, iap-2's verifies.
    *g.keys.lock().unwrap() = vec![iap2.jwk.clone()];
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert_eq!(
        server.status(Cred::Iap(&alice)).await,
        401,
        "the retired key still verifies"
    );
    assert_eq!(
        server
            .status(Cred::Iap(&assertion(&iap2, "alice@acme.com")))
            .await,
        200
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn without_iap_configured_the_header_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let iap1 = es256_key("iap-1");
    let g = google(vec![iap1.jwk.clone()]).await;
    let keys = dir.path().join("keys.json");
    std::fs::write(&keys, keys_json()).unwrap();
    let keys = keys.to_str().unwrap();
    let alice = assertion(&iap1, "alice@acme.com");
    let common = [
        ("MEMSTORE_API_KEYS", keys),
        ("MEMSTORE_GOOGLE_API", g.url.as_str()),
        ("GCP_ACCESS_TOKEN", GCP_TOKEN),
        ("MEMSTORE_ID_AUDIENCE", RUN_URL),
    ];

    // `google,token` without MEMSTORE_IAP_AUDIENCE: a valid assertion proves nothing (anyone can set the
    // header on a server IAP isn't in front of), while keys and Google ID tokens work as before. (The admin
    // key: a fresh catalog has no directory yet, which other keys are checked against.)
    let off = spawn_serve(
        dir.path(),
        &[&common[..], &[("MEMSTORE_CALLER_IDENTITY", "google,token")]].concat(),
    )
    .await;
    assert_eq!(
        off.server.status(Cred::Iap(&alice)).await,
        401,
        "{}",
        off.log()
    );
    assert_eq!(
        off.server.status(Cred::Bearer(OPS_KEY)).await,
        200,
        "{}",
        off.log()
    );
    assert_eq!(
        off.server.status(Cred::Bearer(GSA_TOKEN)).await,
        200,
        "{}",
        off.log()
    );
    drop(off);

    // `token,google` with IAP: the order doesn't matter to who gets in.
    let jwks = format!("{}/iap/keys", g.url);
    let iap = [
        ("MEMSTORE_IAP_AUDIENCE", AUDIENCE),
        ("MEMSTORE_IAP_JWKS_URL", jwks.as_str()),
    ];
    let on = spawn_serve(
        dir.path(),
        &[
            &common[..],
            &iap[..],
            &[("MEMSTORE_CALLER_IDENTITY", "token,google")],
        ]
        .concat(),
    )
    .await;
    assert_eq!(
        on.server.status(Cred::Iap(&alice)).await,
        200,
        "{}",
        on.log()
    );
    assert_eq!(
        on.server.status(Cred::Both(&alice, "msk_made_up")).await,
        401,
        "token comes first here: {}",
        on.log()
    );
    assert_eq!(
        on.server.status(Cred::Bearer(OPS_KEY)).await,
        200,
        "{}",
        on.log()
    );
    assert_eq!(
        on.server.status(Cred::Bearer(GSA_TOKEN)).await,
        200,
        "{}",
        on.log()
    );
    assert_eq!(
        on.server.status(Cred::Bearer("not-a-token")).await,
        401,
        "{}",
        on.log()
    );
    assert_eq!(on.server.status(Cred::None).await, 401, "{}", on.log());
}

#[tokio::test(flavor = "multi_thread")]
async fn iap_misconfiguration_is_refused_at_start_and_by_identity_check() {
    let dir = tempfile::tempdir().unwrap();
    let iap1 = es256_key("iap-1");
    let g = google(vec![iap1.jwk.clone()]).await;
    let keys = dir.path().join("keys.json");
    std::fs::write(&keys, keys_json()).unwrap();
    let keys = keys.to_str().unwrap();
    let jwks = format!("{}/iap/keys", g.url);
    let disabled = dir.path().join("disabled.json");
    let base: HashMap<&str, &str> = HashMap::from([
        ("MEMSTORE_API_KEYS", keys),
        ("MEMSTORE_CALLER_IDENTITY", "google,token"),
        ("MEMSTORE_IAP_AUDIENCE", AUDIENCE),
        ("MEMSTORE_IAP_JWKS_URL", jwks.as_str()),
        ("MEMSTORE_DISABLED_FILE", disabled.to_str().unwrap()),
    ]);
    let env = |over: &[(&'static str, &'static str)]| -> Vec<(&str, &str)> {
        let mut e = base.clone();
        e.extend(over.iter().copied());
        e.into_iter().filter(|(_, v)| !v.is_empty()).collect()
    };

    // A good setup: `identity check` reads IAP's keys. Off Cloud Run its IAM check fails, and says so.
    let (ok, out) = identity_check(dir.path(), &env(&[]));
    assert!(
        out.contains(&format!(
            "ok   MEMSTORE_IAP_AUDIENCE: 1 IAP signing keys; audience {AUDIENCE}"
        )),
        "{out}"
    );
    assert!(out.contains("FAIL Cloud Run IAM"), "{out}");
    assert!(!ok);
    // What fails without IAP's part (a fresh catalog has no directory either).
    let fails = |out: &str| -> std::collections::BTreeSet<String> {
        out.lines()
            .filter_map(|l| l.strip_prefix("FAIL ")?.split(':').next().map(String::from))
            .collect()
    };
    let baseline = fails(&out);
    assert!(!baseline.contains("MEMSTORE_IAP_AUDIENCE"), "{out}");

    // Each mistake: `serve` won't start, and `identity check` fails on that line.
    type Env<'a> = &'a [(&'a str, &'a str)];
    let bad: [(&str, Env, &str); 4] = [
        (
            "an audience that isn't IAP's",
            &[("MEMSTORE_IAP_AUDIENCE", "memstore")],
            "the audience IAP mints",
        ),
        (
            "IAP without `google`",
            &[("MEMSTORE_CALLER_IDENTITY", "token")],
            "has no `google`",
        ),
        (
            "a TTL that isn't a number",
            &[("MEMSTORE_IAP_KEYS_TTL_SECS", "soon")],
            "number of seconds",
        ),
        (
            "IAP without `google`, snowflake",
            &[("MEMSTORE_CALLER_IDENTITY", "snowflake,token")],
            "has no `google`",
        ),
    ];
    for (why, over, msg) in bad {
        let err = serve_refuses(dir.path(), &env(over));
        assert!(err.contains(msg), "{why}: {err}");
        let (ok, out) = identity_check(dir.path(), &env(over));
        assert!(!ok, "{why}");
        assert!(
            out.lines()
                .any(|l| l.starts_with("FAIL MEMSTORE_IAP_AUDIENCE") && l.contains(msg)),
            "{why}: {out}"
        );
    }

    // IAP's key file unreachable: `identity check` fails on it (serve starts: keys are read on first use).
    let (ok, out) = identity_check(
        dir.path(),
        &env(&[("MEMSTORE_IAP_JWKS_URL", "http://127.0.0.1:9/keys")]),
    );
    assert!(!ok);
    let mut want = baseline.clone();
    want.insert("MEMSTORE_IAP_AUDIENCE".into());
    assert_eq!(fails(&out), want, "{out}");
}
