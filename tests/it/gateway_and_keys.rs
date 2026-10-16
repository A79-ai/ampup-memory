//! One server, two ways in: people come through the platform's gateway (here Snowflake's: SPCS proves the
//! user and the server asks Snowflake which roles they hold) and services come with an API key. The first
//! source whose credential a request carries decides; a credential that source refuses is refused, never
//! tried on the next; a request with none is refused; and an admin key still runs the change feed.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use memstore::auth::{self, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const BOT_KEY: &str = "msk_slack_ingest_bot_key";
const OPS_KEY: &str = "msk_ops_admin_key";
/// What SPCS puts in the service's token file; a request's user token is appended to it.
const SERVICE_TOKEN: &str = "spcs-service-token";

/// A stand-in for Snowflake's SQL API: `SELECT CURRENT_USER(), IS_ROLE_IN_SESSION('R')...` for the user
/// whose token follows the service token in the bearer. Knows two users; anyone else is refused.
async fn snowflake_api() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    |req: hyper::Request<hyper::body::Incoming>| async move {
                        let bearer = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| v.strip_prefix("Bearer "))
                            .unwrap_or_default()
                            .to_string();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let statement = serde_json::from_slice::<Value>(&body).unwrap_or_default()
                            ["statement"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        let (user, roles): (&str, &[&str]) = match bearer
                            .strip_prefix(&format!("{SERVICE_TOKEN}."))
                        {
                            Some("tok-alice") => ("ALICE", &["SALES"]),
                            Some("tok-bob") => ("BOB", &[]),
                            _ => {
                                let mut r = hyper::Response::new(Full::new(Bytes::from(
                                    json!({"message": "Invalid OAuth access token"}).to_string(),
                                )));
                                *r.status_mut() = hyper::StatusCode::UNAUTHORIZED;
                                return Ok::<_, hyper::Error>(r);
                            }
                        };
                        let mut row = vec![json!(user)];
                        for asked in statement.split("IS_ROLE_IN_SESSION('").skip(1) {
                            let role = asked.split('\'').next().unwrap_or_default();
                            row.push(json!(if roles.contains(&role) {
                                "true"
                            } else {
                                "false"
                            }));
                        }
                        Ok(hyper::Response::new(Full::new(Bytes::from(
                            json!({"data": [row]}).to_string(),
                        ))))
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    base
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

async fn start(catalog: Arc<dyn iceberg::Catalog>, identity: &str) -> Server {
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
            identity: Some(identity.into()),
            ..Default::default()
        },
    ));
    let http = reqwest::Client::new();
    let up = Instant::now();
    while http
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
    Server { port, http }
}

/// How a request proves who it is.
#[derive(Clone, Copy)]
enum Cred<'a> {
    Snowflake(&'a str),
    Bearer(&'a str),
    Both(&'a str, &'a str),
    None,
}

impl Server {
    /// The caller's view of `ids`: None when refused, else which they may read.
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
            Cred::Snowflake(t) => req.header("sf-context-current-user-token", t),
            Cred::Bearer(t) => req.bearer_auth(t),
            Cred::Both(sf, b) => req
                .header("sf-context-current-user-token", sf)
                .bearer_auth(b),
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
    let ep = Episode::new("note:notes", text.as_bytes(), &[acl]);
    let fact = Fact::new("acme", "note", text).from_episodes(&[&ep]);
    store
        .commit(&Scope::Org, "writer", std::slice::from_ref(&ep), &[fact])
        .await
        .unwrap();
    ep.episode_id.to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn people_come_through_the_platform_gateway_and_services_with_a_key() {
    // Its server's Snowflake stand-in is set in the environment (below), which no other test may see.
    if !crate::own_process(
        "gateway_and_keys::people_come_through_the_platform_gateway_and_services_with_a_key",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let token_file = dir.path().join("spcs-token");
    std::fs::write(&token_file, SERVICE_TOKEN).unwrap();
    let api = snowflake_api().await;
    // The server's Snowflake calls go to the stand-in (process-wide: this process is this test's alone).
    unsafe {
        std::env::set_var("MEMSTORE_SNOWFLAKE_API", &api);
        std::env::set_var("MEMSTORE_SPCS_TOKEN_FILE", &token_file);
    }
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let server = start(catalog.clone(), "snowflake,token").await;

    let forecast = write(&store, "sales forecast", "role:SALES").await;
    let alice_note = write(&store, "alice's note", "user:ALICE").await;
    let bot_config = write(&store, "ingest config", "group:slack-ingest").await;
    let public = write(&store, "all hands", "*").await;
    let all = [
        forecast.as_str(),
        alice_note.as_str(),
        bot_config.as_str(),
        public.as_str(),
    ];
    let (alice, bob, bot) = (
        Cred::Snowflake("tok-alice"),
        Cred::Snowflake("tok-bob"),
        Cred::Bearer(BOT_KEY),
    );

    // The bot holds its group (checked first: a key is verified on every request, so this also waits for
    // the server's view to hold the episodes; a gateway caller's roles are cached from their first request).
    server
        .eventually(bot, &all, Some(&[false, false, true, true]))
        .await;
    // Alice, through Snowflake, holds SALES; Bob holds nothing.
    assert_eq!(
        server.readable(alice, &all).await,
        Some(vec![true, true, false, true])
    );
    assert_eq!(
        server.readable(bob, &all).await,
        Some(vec![false, false, false, true])
    );

    // Refused: no credential; a user token Snowflake rejects (the key source is never tried for it); a
    // made-up key (the gateway is never tried for it).
    assert_eq!(server.readable(Cred::None, &all).await, None);
    assert_eq!(
        server.readable(Cred::Snowflake("tok-eve"), &all).await,
        None
    );
    assert_eq!(
        server.readable(Cred::Bearer("msk_not_issued"), &all).await,
        None
    );
    // Both credentials: the gateway comes first and decides; the key adds nothing to Bob.
    assert_eq!(
        server.readable(Cred::Both("tok-bob", BOT_KEY), &all).await,
        Some(vec![false, false, false, true])
    );
    // A Snowflake token that fails isn't rescued by a good key beside it.
    assert_eq!(
        server.readable(Cred::Both("tok-eve", BOT_KEY), &all).await,
        None
    );

    // The admin key still runs the change feed: the all-hands note becomes the bot's alone.
    let res = server
        .http
        .post(format!("http://127.0.0.1:{}/acl", server.port))
        .bearer_auth(OPS_KEY)
        .body(json!({"episode_id": public, "acl": ["group:slack-ingest"]}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        200,
        "{}",
        res.text().await.unwrap_or_default()
    );
    server
        .eventually(alice, &all, Some(&[true, true, false, false]))
        .await;
    server
        .eventually(bot, &all, Some(&[false, false, true, true]))
        .await;

    // Gateway callers get the same closure edits and disabling as token callers: Bob is given the bot's group
    // and sees its config on his next request; disabling Alice refuses her at once, enabling lets her back.
    let closure = |body: Value| {
        server
            .http
            .post(format!("http://127.0.0.1:{}/closure", server.port))
            .bearer_auth(OPS_KEY)
            .body(body.to_string())
            .send()
    };
    assert_eq!(
        closure(json!({"user": "BOB", "add": ["slack-ingest"]}))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        server.readable(bob, &all).await,
        Some(vec![false, false, true, true])
    );
    assert_eq!(
        closure(json!({"user": "ALICE", "disabled": true}))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(server.readable(alice, &all).await, None);
    assert_eq!(
        closure(json!({"user": "ALICE", "disabled": false}))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        server.readable(alice, &all).await,
        Some(vec![true, true, false, false])
    );

    // A token-only server takes no gateway header: Alice's SPCS proof means nothing there.
    let token_only = start(catalog.clone(), "token").await;
    assert_eq!(token_only.readable(alice, &all).await, None);
    token_only
        .eventually(bot, &all, Some(&[false, false, true, true]))
        .await;

    // `MEMSTORE_CALLER_IDENTITY` set to nothing is a mistake, not a server that serves everyone as one caller.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let started = tokio::time::timeout(
        Duration::from_secs(10),
        serve_with(
            port,
            Scope::Org,
            vec![],
            Options {
                catalog: Some(catalog),
                identity: Some(" ".into()),
                ..Default::default()
            },
        ),
    )
    .await;
    assert!(
        matches!(started, Ok(Err(_))),
        "a server came up identifying nobody: {started:?}"
    );

    // `identity check` shows the order and tries each source's parts.
    let keys = dir.path().join("keys.json");
    std::fs::write(&keys, keys_json()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(["identity", "check"])
        .env("MEMSTORE_CALLER_IDENTITY", "snowflake,token")
        .env("MEMSTORE_API_KEYS", &keys)
        .env("MEMSTORE_DISABLED_FILE", dir.path().join("disabled.json"))
        .env("MEMSTORE_CONFIG_DIR", dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(
        stdout.contains("ok   order: snowflake, then token"),
        "{stdout}"
    );
    assert!(
        stdout.contains("ok   identity: snowflake") && stdout.contains("2 keys, 1 admin"),
        "{stdout}"
    );
    let _ = Path::new("");
}
