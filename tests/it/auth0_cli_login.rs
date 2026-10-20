//! Signing in from the CLI through the platform's Auth0 tenant, end to end: a real `memstore serve` with
//! `MEMSTORE_AUTH0_*` and no sign-in of its own (`MEMSTORE_OIDC_ISSUER` unset, as it must be when the
//! tenant is the platform's), a stand-in Auth0 (discovery, PKCE authorization codes, ID tokens carrying the
//! `org_id` of the Organization the sign-in went into), and the `memstore` binary run the way an invite
//! says to: `memstore join <server> --org acme`. The server names the tenant, the CLI's Auth0 application
//! and acme's Organization; the CLI sends `organization=` and the sign-in reads acme. Refused: a sign-in
//! with no Organization, one into another org's Organization, and a person acme doesn't have.

use std::collections::HashMap;
use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use memstore::auth;
use serde_json::{Value, json};
use sha2::Digest;

pub(crate) const ADMIN_KEY: &str = "msk_platform_admin_for_auth0_cli_login";
/// The console's Auth0 application.
pub(crate) const CONSOLE_APP: &str = "auth0-console-app";
/// The CLI's Auth0 application (native, loopback callback).
pub(crate) const CLI_APP: &str = "auth0-cli-app";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The stand-in Auth0: whoever `signs_in` is approves the next sign-in at once, into the Organization the
/// CLI asked for (`organization=`), if any. Each authorize request's query is kept. ID tokens last
/// `lifetime` seconds. A refresh token is traded once for a new ID token and a new refresh token (counted in
/// `refreshes`), as Auth0 rotates them; one used again is refused and counted in `reuses`, where Auth0 would
/// revoke the whole family.
pub(crate) struct Auth0 {
    /// Its issuer, with Auth0's trailing slash.
    pub(crate) issuer: String,
    signs_in: Arc<Mutex<String>>,
    asked: Arc<Mutex<Vec<HashMap<String, String>>>>,
    pub(crate) lifetime: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) refreshes: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) reuses: Arc<std::sync::atomic::AtomicUsize>,
}

/// The refresh tokens not yet traded in.
type Live = Arc<Mutex<std::collections::HashSet<String>>>;

/// code -> (user, PKCE challenge, Organization)
type Codes = Arc<Mutex<HashMap<String, (String, String, Option<String>)>>>;

fn url_pairs(s: &str) -> HashMap<String, String> {
    reqwest::Url::parse(&format!("http://x/?{s}"))
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

pub(crate) fn id_token(issuer: &str, user: &str, org_id: Option<&str>) -> String {
    id_token_for(issuer, user, org_id, 3600)
}

fn id_token_for(issuer: &str, user: &str, org_id: Option<&str>, lifetime: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = json!({"iss": issuer, "aud": CLI_APP, "sub": format!("auth0|{user}"), "email": user,
                            "email_verified": true, "iat": now, "exp": now + lifetime});
    if let Some(o) = org_id {
        claims["org_id"] = json!(o);
    }
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("k1".into());
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("../fixtures/idp_key.pem"))
            .unwrap(),
    )
    .unwrap()
}

pub(crate) async fn start_auth0() -> Auth0 {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let issuer = format!("{base}/");
    let signs_in = Arc::new(Mutex::new(String::new()));
    let asked: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::default();
    let codes: Codes = Arc::default();
    let lifetime = Arc::new(std::sync::atomic::AtomicU64::new(3600));
    let refreshes: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
    let reuses: Arc<std::sync::atomic::AtomicUsize> = Arc::default();
    let live: Live = Arc::default();
    let (iss, who, seen) = (issuer.clone(), signs_in.clone(), asked.clone());
    let (life, refreshed) = (lifetime.clone(), refreshes.clone());
    let (reused, live) = (reuses.clone(), live.clone());
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let (base, iss, who, seen, codes) = (
                base.clone(),
                iss.clone(),
                who.clone(),
                seen.clone(),
                codes.clone(),
            );
            let (life, refreshed) = (life.clone(), refreshed.clone());
            let (reused, live) = (reused.clone(), live.clone());
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        let (base, iss, who, seen, codes) = (
                            base.clone(),
                            iss.clone(),
                            who.clone(),
                            seen.clone(),
                            codes.clone(),
                        );
                        let (life, refreshed) = (life.clone(), refreshed.clone());
                        let (reused, live) = (reused.clone(), live.clone());
                        async move {
                            let mint = |user: &str, org: &str| {
                                let t = format!("refresh|{user}|{org}|{}", uuid::Uuid::new_v4());
                                live.lock().unwrap().insert(t.clone());
                                t
                            };
                            let lifetime = life.load(std::sync::atomic::Ordering::SeqCst);
                            let path = req.uri().path().to_string();
                            let query = url_pairs(req.uri().query().unwrap_or(""));
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let form = url_pairs(std::str::from_utf8(&body).unwrap());
                            let ok = |v: Value| {
                                hyper::Response::builder()
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(v.to_string())))
                                    .unwrap()
                            };
                            let refuse = |e: &str| {
                                hyper::Response::builder()
                                    .status(400)
                                    .body(Full::new(Bytes::from(json!({"error": e}).to_string())))
                                    .unwrap()
                            };
                            Ok::<_, hyper::Error>(match path.as_str() {
                                "/.well-known/openid-configuration" => ok(json!({
                                    "issuer": iss, "authorization_endpoint": format!("{base}/authorize"),
                                    "token_endpoint": format!("{base}/oauth/token"),
                                    "jwks_uri": format!("{base}/.well-known/jwks.json"),
                                })),
                                "/.well-known/jwks.json" => ok(
                                    json!({"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256",
                                    "n": include_str!("../fixtures/idp_key.n").trim(), "e": "AQAB"}]}),
                                ),
                                "/authorize" => {
                                    seen.lock().unwrap().push(query.clone());
                                    if query["client_id"] != CLI_APP
                                        || query["code_challenge_method"] != "S256"
                                    {
                                        return Ok(refuse("unauthorized_client"));
                                    }
                                    let code = uuid::Uuid::new_v4().to_string();
                                    let user = who.lock().unwrap().clone();
                                    codes.lock().unwrap().insert(
                                        code.clone(),
                                        (
                                            user,
                                            query["code_challenge"].clone(),
                                            query.get("organization").cloned(),
                                        ),
                                    );
                                    hyper::Response::builder()
                                        .status(302)
                                        .header(
                                            "location",
                                            format!(
                                                "{}?code={code}&state={}",
                                                query["redirect_uri"], query["state"]
                                            ),
                                        )
                                        .body(Full::new(Bytes::new()))
                                        .unwrap()
                                }
                                "/oauth/token" if form["grant_type"] == "authorization_code" => {
                                    let Some((user, challenge, org)) =
                                        codes.lock().unwrap().remove(&form["code"])
                                    else {
                                        return Ok(refuse("invalid_grant"));
                                    };
                                    let proof = base64::engine::general_purpose::URL_SAFE_NO_PAD
                                        .encode(sha2::Sha256::digest(
                                            form["code_verifier"].as_bytes(),
                                        ));
                                    if proof != challenge {
                                        return Ok(refuse("invalid_grant"));
                                    }
                                    let refresh = mint(&user, org.as_deref().unwrap_or_default());
                                    ok(json!({"access_token": "opaque", "token_type": "Bearer",
                                              "expires_in": lifetime, "refresh_token": refresh,
                                              "id_token": id_token_for(&iss, &user, org.as_deref(), lifetime)}))
                                }
                                // A refresh token names who it was issued to and the Organization: a new
                                // ID token for the same, as Auth0 renews one.
                                "/oauth/token" if form["grant_type"] == "refresh_token" => {
                                    let parts: Vec<&str> =
                                        form["refresh_token"].split('|').collect();
                                    let ["refresh", user, org, _] = parts[..] else {
                                        return Ok(refuse("invalid_grant"));
                                    };
                                    if !live.lock().unwrap().remove(&form["refresh_token"]) {
                                        reused.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                        return Ok(refuse("invalid_grant"));
                                    }
                                    refreshed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    let next = mint(user, org);
                                    let org = (!org.is_empty()).then_some(org);
                                    ok(json!({"access_token": "opaque", "token_type": "Bearer",
                                              "expires_in": lifetime, "refresh_token": next,
                                              "id_token": id_token_for(&iss, user, org, lifetime)}))
                                }
                                _ => refuse("unsupported"),
                            })
                        }
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    Auth0 {
        issuer,
        signs_in,
        asked,
        lifetime,
        refreshes,
        reuses,
    }
}

/// `memstore serve` as a process of its own, on a local catalog in `dir`; killed when dropped.
pub(crate) struct Serve {
    child: Child,
    pub(crate) url: String,
    log: std::path::PathBuf,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) async fn serve(dir: &std::path::Path, env: &[(&str, &str)]) -> Serve {
    let keys = json!([{"id": "platform", "user": "svc:platform", "admin": true,
                       "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes()))}]);
    let keys_file = dir.join("keys.json");
    std::fs::write(&keys_file, keys.to_string()).unwrap();
    let port = free_port();
    let log = dir.join("serve.log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_memstore"));
    cmd.env_clear()
        .env("PATH", std::env::var("PATH").unwrap())
        .env("HOME", dir)
        .env("MEMSTORE_CONFIG_DIR", dir)
        .env("MEMSTORE_PLATFORM", "local")
        .env("MEMSTORE_WAREHOUSE", format!("file://{}/wh", dir.display()))
        .env("MEMSTORE_CALLER_IDENTITY", "token")
        .env("MEMSTORE_API_KEYS", &keys_file)
        .env("MEMSTORE_ALLOW_LOCAL_ISSUERS", "1");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = cmd
        .args(["serve", "org", &port.to_string()])
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let mut s = Serve {
        child,
        url: format!("http://127.0.0.1:{port}"),
        log,
    };
    let t = Instant::now();
    while reqwest::get(&s.url).await.is_err() {
        assert!(
            s.child.try_wait().unwrap().is_none(),
            "memstore serve exited: {}",
            std::fs::read_to_string(&s.log).unwrap_or_default()
        );
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "memstore serve never came up"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    s
}

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

pub(crate) async fn admin(s: &Serve, req: Value) -> Value {
    let r = CLIENT
        .post(format!("{}/admin", s.url))
        .bearer_auth(ADMIN_KEY)
        .body(req.to_string())
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let body: Value = r.json().await.unwrap();
    assert_eq!(status, 200, "{req}: {body}");
    body
}

/// What the server tells a client signing in, for `org`.
async fn metadata(s: &Serve, org: Option<&str>) -> Value {
    let q = org.map(|o| format!("?org={o}")).unwrap_or_default();
    let r = reqwest::get(format!("{}/.well-known/oauth-protected-resource{q}", s.url))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    r.json().await.unwrap()
}

/// The status of a read of `org`'s memory as `bearer`.
async fn reads(s: &Serve, bearer: &str, org: &str) -> u16 {
    let q = json!({"data": [[0, {"find": "facts", "time": "all", "limit": 5}]]});
    CLIENT
        .post(format!("{}/query?org={org}", s.url))
        .bearer_auth(bearer)
        .body(q.to_string())
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// Someone running the CLI, with a config directory of their own.
pub(crate) struct Person {
    pub(crate) home: tempfile::TempDir,
}

impl Person {
    pub(crate) fn new() -> Self {
        Person {
            home: tempfile::tempdir().unwrap(),
        }
    }

    pub(crate) fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
        // Their own home too: what a command writes for a coding agent (`memstore setup`) lands there, never in
        // the developer's.
        c.args(args)
            .env("MEMSTORE_CONFIG_DIR", self.home.path())
            .env("HOME", self.home.path())
            .env_remove("MEMSTORE_PLATFORM")
            .env_remove("MEMSTORE_LOGIN_PORT");
        c
    }

    /// Run `memstore <args>`: (succeeded, stdout + stderr).
    pub(crate) async fn run(&self, args: &[&str]) -> (bool, String) {
        let mut c = self.cmd(args);
        let out = tokio::task::spawn_blocking(move || c.output().unwrap())
            .await
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    /// Run a command that signs in through the browser, approving at `auth0` as `email`: its stdout, and
    /// the authorize request the browser made.
    pub(crate) async fn sign_in(
        &self,
        auth0: &Auth0,
        email: &str,
        args: &[&str],
    ) -> (String, HashMap<String, String>) {
        *auth0.signs_in.lock().unwrap() = email.into();
        let mut child = self
            .cmd(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let url = tokio::task::spawn_blocking(move || {
            std::io::BufReader::new(stderr)
                .lines()
                .map(|l| l.unwrap())
                .find(|l| l.starts_with("http"))
                .expect("a sign-in URL")
        })
        .await
        .unwrap();
        // The browser: Auth0 approves and redirects to the CLI's loopback listener.
        let page = reqwest::get(&url).await.unwrap().text().await.unwrap();
        assert!(page.contains("Signed in to memstore"), "{page}");
        let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "sign-in failed: {stdout}");
        assert!(
            stdout.contains(&format!("Signed in as {email}")),
            "{stdout}"
        );
        let asked = auth0.asked.lock().unwrap().last().cloned().unwrap();
        (stdout, asked)
    }

    /// `memstore config set <key> <value>`.
    async fn set(&self, key: &str, value: &str) {
        let (ok, out) = self.run(&["config", "set", key, value]).await;
        assert!(ok, "{out}");
    }

    /// The bearer the CLI holds for its context.
    pub(crate) async fn token(&self) -> String {
        let (ok, out) = self.run(&["auth", "print-token"]).await;
        assert!(ok, "{out}");
        out.trim().to_string()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cli_signs_in_through_auth0_into_the_orgs_organization() {
    let dir = tempfile::tempdir().unwrap();
    let auth0 = start_auth0().await;
    let ids = format!("{CONSOLE_APP},{CLI_APP}");
    // The loopback port the CLI's application has registered.
    let port = free_port().to_string();
    let s = &serve(
        dir.path(),
        &[
            ("MEMSTORE_AUTH0_ISSUER", auth0.issuer.as_str()),
            ("MEMSTORE_AUTH0_CLIENT_IDS", ids.as_str()),
            ("MEMSTORE_AUTH0_CLI_CLIENT_ID", CLI_APP),
            ("MEMSTORE_AUTH0_CLI_CALLBACK_PORT", port.as_str()),
        ],
    )
    .await;
    // acme is Auth0 Organization org_A (alice its admin), beta org_B (bob a member).
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com", "auth0_org": "org_A"}),
    )
    .await;
    admin(
        s,
        json!({"op": "create_org", "org": "beta", "admin": "bob@beta.com", "auth0_org": "org_B"}),
    )
    .await;
    admin(s, json!({"op": "create_org", "org": "gamma"})).await;

    // The server names the tenant and the CLI's application; for acme, acme's Organization too.
    let m = metadata(s, Some("acme")).await;
    assert_eq!(
        m["authorization_servers"],
        json!([auth0.issuer.trim_end_matches('/')]),
        "{m}"
    );
    assert_eq!(m["memstore_cli_client_id"], CLI_APP, "{m}");
    assert_eq!(m["memstore_auth0_organization"], "org_A", "{m}");
    assert_eq!(m["memstore_org"], "acme", "{m}");
    assert!(m["memstore_cli_client_secret"].is_null(), "{m}");
    assert_eq!(m["memstore_cli_callback_port"].to_string(), port, "{m}");
    // With no org, or one bound to no Organization: the tenant, which asks which Organization.
    for org in [None, Some("gamma"), Some("nobody")] {
        let m = metadata(s, org).await;
        assert_eq!(
            m["authorization_servers"],
            json!([auth0.issuer.trim_end_matches('/')]),
            "{m}"
        );
        assert_eq!(m["memstore_cli_client_id"], CLI_APP, "{m}");
        assert!(m["memstore_auth0_organization"].is_null(), "{org:?}: {m}");
        assert!(m["memstore_org"].is_null(), "{org:?}: {m}");
    }

    // Alice joins acme the way her invite says: the CLI asks Auth0 for acme's Organization, and her
    // sign-in reads acme.
    let alice = Person::new();
    let (out, asked) = alice
        .sign_in(
            &auth0,
            "alice@acme.com",
            &["join", &s.url, "--org", "acme", "--no-browser"],
        )
        .await;
    assert!(out.contains("Switched to context"), "{out}");
    assert_eq!(asked["client_id"], CLI_APP);
    assert_eq!(asked["organization"], "org_A");
    assert_eq!(
        asked["redirect_uri"],
        format!("http://127.0.0.1:{port}/callback")
    );
    let (ok, me) = alice.run(&["remote", "me"]).await;
    assert!(ok, "{me}");
    assert!(me.contains("alice@acme.com") && me.contains("acme"), "{me}");
    let t = alice.token().await;
    assert_eq!(reads(s, &t, "acme").await, 200);
    assert_eq!(reads(s, &t, "beta").await, 403);

    // Bob signs in for acme: his sign-in is into acme's Organization, which reads nothing of acme (he
    // isn't its member) nor of beta (it isn't beta's Organization).
    let bob = Person::new();
    bob.set("server", &s.url).await;
    bob.set("org", "acme").await;
    let (_, asked) = bob
        .sign_in(&auth0, "bob@beta.com", &["auth", "login", "--no-browser"])
        .await;
    assert_eq!(asked["organization"], "org_A");
    let t = bob.token().await;
    assert_eq!(reads(s, &t, "acme").await, 403);
    assert_eq!(reads(s, &t, "beta").await, 403);
    // Into beta's, he reads beta.
    bob.set("org", "beta").await;
    let (_, asked) = bob
        .sign_in(&auth0, "bob@beta.com", &["auth", "login", "--no-browser"])
        .await;
    assert_eq!(asked["organization"], "org_B");
    let t = bob.token().await;
    assert_eq!(reads(s, &t, "beta").await, 200);

    // Alice with no org named: no Organization asked for, and the sign-in reads none of her org.
    let elsewhere = Person::new();
    let (_, asked) = elsewhere
        .sign_in(
            &auth0,
            "alice@acme.com",
            &["auth", "login", "--server", &s.url, "--no-browser"],
        )
        .await;
    assert!(!asked.contains_key("organization"), "{asked:?}");
    let t = elsewhere.token().await;
    assert_eq!(reads(s, &t, "acme").await, 403);

    // A token from the tenant for the CLI's application, into acme's Organization, for someone acme doesn't
    // have: refused.
    let carol = id_token(&auth0.issuer, "carol@acme.com", Some("org_A"));
    assert_eq!(reads(s, &carol, "acme").await, 403);
}
