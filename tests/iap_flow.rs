//! Cloud Run behind Google's Identity-Aware Proxy: people sign in with Google Workspace at the proxy and
//! reach the service with IAP's signed assertion; services still come with an API key. The assertion is
//! checked against IAP's published keys and the audience IAP mints for this service, so one for another
//! service, an expired or future-dated one, one by an unpublished key, or a forged HS256 one is refused.

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http_body_util::Full;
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

/// IAP's key file, as a stand-in serves it.
async fn keys_server(published: &[&Key]) -> String {
    let body = Arc::new(
        json!({"keys": published.iter().map(|k| k.jwk.clone()).collect::<Vec<_>>()}).to_string(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/public_key-jwk", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let body = body.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |_req| {
                    let body = body.clone();
                    async move {
                        Ok::<_, hyper::Error>(hyper::Response::new(Full::new(Bytes::from(
                            body.as_str().to_owned(),
                        ))))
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

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// An assertion as IAP mints it, with room to vary what a forged or stale one would carry.
fn assertion(key: &Key, email: &str, aud: &str, iat: i64, exp: i64) -> String {
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    header.kid = Some(key.kid.clone());
    jsonwebtoken::encode(
        &header,
        &json!({"iss": auth::iap::ISSUER, "aud": aud, "email": email,
                "sub": format!("accounts.google.com:{}", email.len()), "hd": "acme.com", "iat": iat, "exp": exp}),
        &jsonwebtoken::EncodingKey::from_ec_pem(key.pem.as_bytes()).unwrap(),
    )
    .unwrap()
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

struct Server {
    port: u16,
    http: reqwest::Client,
}

#[derive(Clone, Copy)]
enum Cred<'a> {
    Iap(&'a str),
    Bearer(&'a str),
    Both(&'a str, &'a str),
    None,
}

impl Server {
    async fn readable(&self, cred: Cred<'_>, ids: &[&str]) -> Option<Vec<bool>> {
        let rows: Vec<Value> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| json!([i, id]))
            .collect();
        let mut req = self
            .http
            .post(format!("http://127.0.0.1:{}/episode", self.port))
            .body(json!({"data": rows}).to_string());
        req = match cred {
            Cred::Iap(a) => req.header(auth::iap::HEADER, a),
            Cred::Bearer(t) => req.bearer_auth(t),
            Cred::Both(a, t) => req.header(auth::iap::HEADER, a).bearer_auth(t),
            Cred::None => req,
        };
        let res = req.send().await.unwrap();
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

    async fn eventually(&self, cred: Cred<'_>, ids: &[&str], want: Option<&[bool]>) {
        let t = Instant::now();
        loop {
            let got = self.readable(cred, ids).await;
            if got.as_deref() == want {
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
    let ep = Episode::new("notes", text.as_bytes(), &[acl]);
    let fact = Fact::new("acme", "note", text).from_episodes(&[&ep]);
    store
        .commit(&Scope::Org, "writer", std::slice::from_ref(&ep), &[fact])
        .await
        .unwrap();
    ep.episode_id.to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn people_sign_in_at_the_proxy_and_services_with_a_key() {
    let dir = tempfile::tempdir().unwrap();
    let (iap_key, rogue) = (es256_key("iap-1"), es256_key("iap-1"));
    let keys_url = keys_server(&[&iap_key]).await;
    // The server's IAP settings (process-wide; this file holds one test).
    unsafe {
        std::env::set_var("MEMSTORE_IAP_AUDIENCE", AUDIENCE);
        std::env::set_var("MEMSTORE_IAP_JWKS_URL", &keys_url);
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
    let server = Server {
        port,
        http: reqwest::Client::new(),
    };
    let up = Instant::now();
    while server
        .http
        .get(format!("http://127.0.0.1:{port}/"))
        .send()
        .await
        .is_err()
    {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let alice_note = write(&store, "alice's note", "user:alice@acme.com").await;
    let public = write(&store, "all hands", "*").await;
    let bot_config = write(&store, "ingest config", "group:slack-ingest").await;
    let all = [alice_note.as_str(), public.as_str(), bot_config.as_str()];
    let t = now();
    let alice = assertion(&iap_key, "Alice@Acme.com", AUDIENCE, t, t + 600);

    // The bot's key works as before; Alice, through the proxy, reads her note (her email folded).
    server
        .eventually(Cred::Bearer(BOT_KEY), &all, Some(&[false, true, true]))
        .await;
    assert_eq!(
        server.readable(Cred::Iap(&alice), &all).await,
        Some(vec![true, true, false])
    );
    // With the proxy's assertion, a bearer beside it changes nothing: the proxy decides.
    assert_eq!(
        server.readable(Cred::Both(&alice, BOT_KEY), &all).await,
        Some(vec![true, true, false])
    );
    assert_eq!(
        server
            .readable(Cred::Both(&alice, "msk_made_up"), &all)
            .await,
        Some(vec![true, true, false])
    );

    // Refused: no credential; an assertion for another service; an expired one; one dated in the future;
    // one by a key IAP never published (same kid); one forged with HS256 naming IAP's kid.
    assert_eq!(server.readable(Cred::None, &all).await, None);
    let other = assertion(
        &iap_key,
        "alice@acme.com",
        "/projects/123/locations/us-central1/services/other",
        t,
        t + 600,
    );
    assert_eq!(server.readable(Cred::Iap(&other), &all).await, None);
    let expired = assertion(&iap_key, "alice@acme.com", AUDIENCE, t - 1200, t - 600);
    assert_eq!(server.readable(Cred::Iap(&expired), &all).await, None);
    let future = assertion(&iap_key, "alice@acme.com", AUDIENCE, t + 300, t + 900);
    assert_eq!(server.readable(Cred::Iap(&future), &all).await, None);
    let forged = assertion(&rogue, "alice@acme.com", AUDIENCE, t, t + 600);
    assert_eq!(server.readable(Cred::Iap(&forged), &all).await, None);
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    header.kid = Some("iap-1".into());
    let hs = jsonwebtoken::encode(
        &header,
        &json!({"iss": auth::iap::ISSUER, "aud": AUDIENCE, "email": "alice@acme.com", "sub": "x",
                "iat": t, "exp": t + 600}),
        &jsonwebtoken::EncodingKey::from_secret(iap_key.jwk["x"].as_str().unwrap().as_bytes()),
    )
    .unwrap();
    assert_eq!(server.readable(Cred::Iap(&hs), &all).await, None);

    // Disabling Alice refuses her proxy-signed requests at once.
    let res = server
        .http
        .post(format!("http://127.0.0.1:{port}/closure"))
        .bearer_auth(OPS_KEY)
        .body(json!({"user": "alice@acme.com", "disabled": true}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(server.readable(Cred::Iap(&alice), &all).await, None);

    // `identity check` reads IAP's keys; off Cloud Run, the IAM check fails and says so.
    let keys = dir.path().join("keys.json");
    std::fs::write(&keys, keys_json()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(["identity", "check"])
        .env("MEMSTORE_CALLER_IDENTITY", "google,token")
        .env("MEMSTORE_IAP_AUDIENCE", AUDIENCE)
        .env("MEMSTORE_IAP_JWKS_URL", &keys_url)
        .env("MEMSTORE_API_KEYS", &keys)
        .env("MEMSTORE_CONFIG_DIR", dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("ok   MEMSTORE_IAP_AUDIENCE: 1 IAP signing keys"),
        "{stdout}"
    );
    assert!(stdout.contains("FAIL Cloud Run IAM"), "{stdout}");
}
