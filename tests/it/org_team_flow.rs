//! Orgs, teams and signing in, end to end: a real `memstore serve` that accepts an identity provider's ID
//! tokens, a stand-in identity provider (OpenID discovery, PKCE authorization codes, RS256 ID tokens), and
//! the `memstore` binary run the way people run it: `auth login`, `config set org|team`, `team …`,
//! `org sync`, `remote search`.

use std::collections::HashMap;
use std::io::BufRead;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::people::directory::{self, Actor, Change};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const CLIENT_ID: &str = "memstore-cli";
const ADMIN_KEY: &str = "msk_platform_admin_for_tests";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The identity provider: whoever `signs_in` is approves the next sign-in at once, in `groups`.
struct Idp {
    url: String,
    signs_in: Arc<Mutex<String>>,
    groups: Arc<Mutex<Vec<String>>>,
    /// The client secrets code exchanges came with.
    secrets: Arc<Mutex<Vec<String>>>,
}

/// code -> (user, PKCE challenge)
type Codes = Arc<Mutex<HashMap<String, (String, String)>>>;

fn id_token(issuer: &str, user: &str, pem: &[u8]) -> String {
    id_token_for(issuer, user, CLIENT_ID, &[], pem)
}

fn id_token_for(issuer: &str, user: &str, aud: &str, groups: &[String], pem: &[u8]) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("k1".into());
    jsonwebtoken::encode(
        &header,
        &json!({"iss": issuer, "aud": aud, "sub": format!("sub-{user}"), "email": user,
                "email_verified": true, "groups": groups, "iat": now, "exp": now + 3600}),
        &jsonwebtoken::EncodingKey::from_rsa_pem(pem).unwrap(),
    )
    .unwrap()
}

async fn start_idp() -> Idp {
    start_idp_for(CLIENT_ID).await
}

/// An identity provider whose one client is `client_id`.
async fn start_idp_for(client_id: &'static str) -> Idp {
    // Bound here, not picked and then re-bound: a test running alongside could take a port in between.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}");
    let signs_in = Arc::new(Mutex::new(String::new()));
    let groups: Arc<Mutex<Vec<String>>> = Arc::default();
    let codes: Codes = Arc::default();
    let secrets: Arc<Mutex<Vec<String>>> = Arc::default();
    let (issuer, who, in_groups, seen) = (
        url.clone(),
        signs_in.clone(),
        groups.clone(),
        secrets.clone(),
    );
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let (issuer, who, codes, in_groups, seen) = (
                issuer.clone(),
                who.clone(),
                codes.clone(),
                in_groups.clone(),
                seen.clone(),
            );
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(
                    move |req: hyper::Request<hyper::body::Incoming>| {
                        let (issuer, who, codes, in_groups, seen) = (
                            issuer.clone(),
                            who.clone(),
                            codes.clone(),
                            in_groups.clone(),
                            seen.clone(),
                        );
                        async move {
                            let path = req.uri().path().to_string();
                            let query: HashMap<String, String> =
                                url_pairs(req.uri().query().unwrap_or(""));
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let form: HashMap<String, String> =
                                url_pairs(std::str::from_utf8(&body).unwrap());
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
                                    "issuer": issuer, "authorization_endpoint": format!("{issuer}/authorize"),
                                    "token_endpoint": format!("{issuer}/token"), "jwks_uri": format!("{issuer}/jwks"),
                                })),
                                "/jwks" => ok(
                                    json!({"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256",
                                "n": include_str!("../fixtures/idp_key.n").trim(), "e": "AQAB"}]}),
                                ),
                                "/authorize" => {
                                    assert_eq!(query["client_id"], client_id);
                                    assert_eq!(query["code_challenge_method"], "S256");
                                    let code = uuid::Uuid::new_v4().to_string();
                                    let user = who.lock().unwrap().clone();
                                    codes.lock().unwrap().insert(
                                        code.clone(),
                                        (user, query["code_challenge"].clone()),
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
                                "/token" if form["grant_type"] == "authorization_code" => {
                                    if let Some(s) = form.get("client_secret") {
                                        seen.lock().unwrap().push(s.clone());
                                    }
                                    let Some((user, challenge)) =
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
                                    let groups = in_groups.lock().unwrap().clone();
                                    let id = id_token_for(
                                        &issuer,
                                        &user,
                                        client_id,
                                        &groups,
                                        include_bytes!("../fixtures/idp_key.pem"),
                                    );
                                    ok(
                                        json!({"access_token": "opaque", "token_type": "Bearer", "expires_in": 3600,
                                    "refresh_token": format!("refresh-{user}"), "id_token": id}),
                                    )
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
    Idp {
        url,
        signs_in,
        groups,
        secrets,
    }
}

fn url_pairs(s: &str) -> HashMap<String, String> {
    reqwest::Url::parse(&format!("http://x/?{s}"))
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

struct Env {
    server: String,
    idp: Idp,
    store: Store,
    catalog: Arc<dyn iceberg::Catalog>,
    dir: tempfile::TempDir,
}

/// A store on a local catalog with org `acme` (alice its admin), served with sign-in through `idp`.
/// `directory_only`: every caller must select an org or team they belong to.
async fn start(directory_only: bool) -> Env {
    start_with(directory_only, None, &[]).await
}

/// [`start`], the server sealing orgs' client secrets with `secret_key`, its environment (as `env:`
/// client secrets see it) `secret_env`.
async fn start_with(
    directory_only: bool,
    secret_key: Option<&str>,
    secret_env: &[(&str, &str)],
) -> Env {
    let idp = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let owner = Actor {
        user: "owner".into(),
        superuser: true,
        ..Default::default()
    };
    let create = Change::CreateOrg {
        org: "acme".into(),
        admin: Some("Alice@acme.com".into()),
    };
    directory::apply(&store, &owner, &create).await.unwrap();
    let server = serve_catalog(&catalog, &idp, directory_only, secret_key, secret_env).await;
    Env {
        server,
        idp,
        store,
        catalog,
        dir,
    }
}

/// Serve `catalog` with sign-in through `idp` (and the platform admin's key); the server's URL.
async fn serve_catalog(
    catalog: &Arc<dyn iceberg::Catalog>,
    idp: &Idp,
    directory_only: bool,
    secret_key: Option<&str>,
    secret_env: &[(&str, &str)],
) -> String {
    serve_with_file_keys(catalog, idp, directory_only, secret_key, secret_env, vec![]).await
}

/// [`serve_catalog`], the server also holding `file_keys` (rows of a keys file, `MEMSTORE_API_KEYS`).
async fn serve_with_file_keys(
    catalog: &Arc<dyn iceberg::Catalog>,
    idp: &Idp,
    directory_only: bool,
    secret_key: Option<&str>,
    secret_env: &[(&str, &str)],
    file_keys: Vec<Value>,
) -> String {
    let mut keys = vec![
        json!({"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
               "user": "svc:platform", "admin": true}),
    ];
    keys.extend(file_keys);
    let auth = TokenAuth::new(Some(&Value::from(keys).to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&idp.url, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog.clone()),
            token_auth: Some(auth),
            directory_only,
            secret_key: secret_key.map(|k| auth::secret::SecretKey::parse(k).unwrap()),
            secret_env: (!secret_env.is_empty()).then(|| {
                secret_env
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            }),
            ..Default::default()
        },
    ));
    let server = format!("http://127.0.0.1:{port}");
    let up = Instant::now();
    while reqwest::get(&server).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    server
}

/// One person at a terminal: their own config directory.
struct Person {
    home: tempfile::TempDir,
}

impl Person {
    fn new() -> Self {
        Person {
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
        c.args(args)
            .env("MEMSTORE_CONFIG_DIR", self.home.path())
            .env_remove("MEMSTORE_PLATFORM");
        c
    }

    /// Run `memstore <args>`: (succeeded, stdout + stderr).
    async fn run(&self, args: &[&str]) -> (bool, String) {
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

    async fn ok(&self, args: &[&str]) -> String {
        let (ok, out) = self.run(args).await;
        assert!(ok, "memstore {} failed: {out}", args.join(" "));
        out
    }

    async fn refused(&self, args: &[&str]) -> String {
        let (ok, out) = self.run(args).await;
        assert!(
            !ok,
            "memstore {} should have been refused: {out}",
            args.join(" ")
        );
        out
    }

    /// `memstore auth login --no-browser`, with this person approving in "their browser".
    async fn login(&self, env: &Env, email: &str) {
        self.sign_in(
            env,
            email,
            &["auth", "login", "--server", &env.server, "--no-browser"],
        )
        .await;
    }

    /// Run a command that signs in through the browser (`auth login`, `join`), approving as `email`.
    async fn sign_in(&self, env: &Env, email: &str, args: &[&str]) -> String {
        self.sign_in_at(&env.idp, email, args).await
    }

    /// [`Self::sign_in`] at `idp`.
    async fn sign_in_at(&self, idp: &Idp, email: &str, args: &[&str]) -> String {
        *idp.signs_in.lock().unwrap() = email.into();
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
        // The browser: the provider approves and redirects to the CLI's loopback listener.
        let page = reqwest::get(&url).await.unwrap().text().await.unwrap();
        assert!(page.contains("Signed in to memstore"), "{page}");
        let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "login failed: {stdout}");
        assert!(
            stdout.contains(&format!("Signed in as {email}")),
            "{stdout}"
        );
        stdout.into_owned()
    }

    /// Run `memstore <args>` answering its questions with `answers` on stdin.
    async fn answer(&self, args: &[&str], answers: &str) -> String {
        let mut c = self.cmd(args);
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let answers = answers.to_string();
        let out = tokio::task::spawn_blocking(move || {
            let mut child = c.spawn().unwrap();
            std::io::Write::write_all(&mut child.stdin.take().unwrap(), answers.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        })
        .await
        .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success(),
            "memstore {} failed: {text}",
            args.join(" ")
        );
        text
    }

    /// The facts `remote search` returns, as `entity value` lines; retried until `want` shows up or 15 s
    /// pass (the server reads a snapshot up to ~1 s old).
    async fn search_until(&self, text: &str, want: &str) -> String {
        let t = Instant::now();
        loop {
            let out = self.ok(&["remote", "search", text]).await;
            if out.contains(want) || t.elapsed() > Duration::from_secs(15) {
                return out;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

async fn remember(store: &Store, scope: &Scope, entity: &str, value: &str) {
    store.ensure_scope(scope).await.unwrap();
    let ep = Episode::new("note", format!("{entity} owner {value}").as_bytes(), &["*"]);
    let f = Fact::new(entity, "owner", value).from_episodes(&[&ep]);
    store.commit(scope, "test", &[ep], &[f]).await.unwrap();
}

#[tokio::test]
async fn an_org_admin_builds_teams_and_each_member_reads_only_the_team_they_select() {
    let env = start(true).await;
    let (alice, bob) = (Person::new(), Person::new());

    // Alice signs in the way an MCP client would and manages her org through the server.
    alice.login(&env, "alice@acme.com").await;
    let status = alice.ok(&["auth", "status"]).await;
    assert!(
        status.contains("\"admin\""),
        "alice is acme's admin: {status}"
    );
    alice.ok(&["config", "set", "org", "acme"]).await;
    alice.ok(&["team", "create", "sales"]).await;
    alice.ok(&["team", "add", "sales", "bob@acme.com"]).await;

    // An IdP export: a dry run shows the plan, then the sync makes it so.
    let export = alice.home.path().join("acme.csv");
    std::fs::write(
        &export,
        "user,role,teams\nalice@acme.com,admin,\nbob@acme.com,member,sales\ncarol@acme.com,member,eng\n",
    )
    .unwrap();
    let plan = alice
        .ok(&["org", "sync", export.to_str().unwrap(), "--dry-run"])
        .await;
    assert!(plan.contains("would: create team acme/eng"), "{plan}");
    assert!(
        plan.contains("would: add carol@acme.com to acme/eng"),
        "{plan}"
    );
    assert!(
        !plan.contains("bob"),
        "bob is already as the export says: {plan}"
    );
    alice.ok(&["org", "sync", export.to_str().unwrap()]).await;
    let teams = alice.ok(&["team", "list"]).await;
    assert!(teams.contains("eng\tcarol@acme.com"), "{teams}");
    assert!(teams.contains("sales\tbob@acme.com"), "{teams}");

    // Each team's memory is its own.
    remember(
        &env.store,
        &Scope::team("acme", "sales").unwrap(),
        "deal:1",
        "priya",
    )
    .await;
    remember(
        &env.store,
        &Scope::team("acme", "eng").unwrap(),
        "deal:2",
        "marco",
    )
    .await;
    remember(&env.store, &Scope::org("acme").unwrap(), "deal:3", "lena").await;

    // Bob signs in and selects his team: he reads its memory and nothing of eng's.
    bob.login(&env, "bob@acme.com").await;
    bob.ok(&["config", "set", "org", "acme"]).await;
    bob.ok(&["config", "set", "team", "sales"]).await;
    let me = bob.ok(&["remote", "me"]).await;
    assert!(me.contains("\"scope\": \"team:acme/sales\""), "{me}");
    let found = bob.search_until("deal owner", "priya").await;
    assert!(found.contains("priya"), "{found}");
    assert!(
        !found.contains("marco") && !found.contains("lena"),
        "{found}"
    );

    // Selecting the org instead gives him the org's own memory.
    bob.ok(&["config", "unset", "team"]).await;
    let found = bob.search_until("deal owner", "lena").await;
    assert!(
        found.contains("lena") && !found.contains("priya"),
        "{found}"
    );

    // Refused: a team he isn't in, an org he isn't in, and managing the org.
    bob.ok(&["config", "set", "team", "eng"]).await;
    let out = bob.refused(&["remote", "search", "deal"]).await;
    assert!(out.contains("not a member of team acme/eng"), "{out}");
    bob.ok(&["config", "set", "org", "default"]).await;
    let out = bob.refused(&["remote", "search", "deal"]).await;
    assert!(out.contains("not a member of org default"), "{out}");
    bob.ok(&["config", "set", "org", "acme"]).await;
    let out = bob.refused(&["team", "create", "bobs_team"]).await;
    assert!(out.contains("may not change org acme"), "{out}");
    let out = bob.refused(&["org", "create", "bobcorp"]).await;
    assert!(out.contains("may not change org bobcorp"), "{out}");

    // Alice can't sync herself out of her own org.
    std::fs::write(&export, "bob@acme.com,member,sales\n").unwrap();
    let out = alice
        .refused(&["org", "sync", export.to_str().unwrap()])
        .await;
    assert!(out.contains("can't remove their own admin role"), "{out}");

    // Removing Bob from sales takes the team's memory away from him on his next request.
    alice.ok(&["team", "remove", "sales", "bob@acme.com"]).await;
    bob.ok(&["config", "set", "team", "sales"]).await;
    let out = bob.refused(&["remote", "search", "deal"]).await;
    assert!(out.contains("not a member of team acme/sales"), "{out}");

    // Signing out forgets the credentials.
    bob.ok(&["auth", "logout"]).await;
    let out = bob.refused(&["remote", "me"]).await;
    assert!(out.contains("not signed in"), "{out}");
}

#[tokio::test]
async fn the_server_names_its_identity_provider_and_refuses_tokens_it_did_not_issue() {
    // Callers may select nothing here, falling back to the served scope; people still may not.
    let env = start(false).await;
    remember(&env.store, &Scope::Org, "deal:9", "default-org-secret").await;
    let http = reqwest::Client::new();

    // An MCP client without a token learns where to sign in.
    let r = http
        .post(format!("{}/mcp", env.server))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let challenge = r.headers()["www-authenticate"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        challenge.contains(&format!(
            "resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
            env.server
        )),
        "{challenge}"
    );
    let meta: Value = http
        .get(format!(
            "{}/.well-known/oauth-protected-resource",
            env.server
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(meta["authorization_servers"][0], env.idp.url);
    assert_eq!(meta["memstore_cli_client_id"], CLIENT_ID);

    // The provider's token is accepted; the same claims signed by another key are not.
    let me = |token: String| {
        let http = http.clone();
        let url = format!("{}/me", env.server);
        async move {
            http.get(url)
                .bearer_auth(token)
                .header("x-memstore-org", "acme")
                .send()
                .await
                .unwrap()
        }
    };
    let good = id_token(
        &env.idp.url,
        "alice@acme.com",
        include_bytes!("../fixtures/idp_key.pem"),
    );
    let r = me(good).await;
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["scope"], "org:acme");
    let forged = id_token(
        &env.idp.url,
        "alice@acme.com",
        include_bytes!("../fixtures/forged_key.pem"),
    );
    assert_eq!(me(forged).await.status(), 401);

    // A provider token with no email can't pose as a member through a subject id that looks like one.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("k1".into());
    let no_email = jsonwebtoken::encode(
        &header,
        &json!({"iss": env.idp.url, "aud": CLIENT_ID, "sub": "alice@acme.com", "iat": now, "exp": now + 3600}),
        &jsonwebtoken::EncodingKey::from_rsa_pem(include_bytes!("../fixtures/idp_key.pem")).unwrap(),
    )
    .unwrap();
    assert_eq!(me(no_email).await.status(), 401);

    // A token from the provider for a user outside the org reads nothing of it.
    let mallory = id_token(
        &env.idp.url,
        "mallory@evil.com",
        include_bytes!("../fixtures/idp_key.pem"),
    );
    let r = http
        .post(format!("{}/search", env.server))
        .bearer_auth(mallory)
        .header("x-memstore-org", "acme")
        .body(json!({"data": [[0, "deal", 10]]}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);

    // Selecting nothing doesn't hand a person the served scope: they're in no org, so nothing. Alice,
    // in one org, gets that org's memory, not the served one.
    let unselected = |token: String| {
        let http = http.clone();
        let url = format!("{}/search", env.server);
        async move {
            http.post(url)
                .bearer_auth(token)
                .body(json!({"data": [[0, "deal owner", 10]]}).to_string())
                .send()
                .await
                .unwrap()
        }
    };
    let r = unselected(id_token(
        &env.idp.url,
        "mallory@evil.com",
        include_bytes!("../fixtures/idp_key.pem"),
    ))
    .await;
    assert_eq!(r.status(), 403);
    let alice = id_token(
        &env.idp.url,
        "alice@acme.com",
        include_bytes!("../fixtures/idp_key.pem"),
    );
    let r = unselected(alice).await;
    assert_eq!(r.status(), 200);
    let body = r.text().await.unwrap();
    assert!(!body.contains("default-org-secret"), "{body}");

    // Only the platform's admin key creates orgs over HTTP.
    let r = http
        .post(format!("{}/admin", env.server))
        .bearer_auth(ADMIN_KEY)
        .body(json!({"op": "create_org", "org": "globex", "admin": "gina@globex.com"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    // A fresh store: `env.store` may still hold the directory from before the server wrote it.
    let dir = directory::Directory::load(&Store::new(env.catalog.clone()))
        .await
        .unwrap();
    assert!(dir.is_admin("gina@globex.com", &Default::default(), "globex"));
}

#[tokio::test]
async fn a_new_org_is_created_set_up_and_joined_from_the_cli() {
    let env = start(true).await;
    let (ops, gina, hal, ivy) = (Person::new(), Person::new(), Person::new(), Person::new());
    let s = env.server.as_str();

    // The platform's operator creates the org with an admin key; it becomes their current context.
    let out = ops
        .ok(&["auth", "login", "--server", s, "--api-key", ADMIN_KEY])
        .await;
    assert!(out.contains("svc:platform"), "{out}");
    let out = ops
        .ok(&["create-org", "globex", "--admin", "gina@globex.com"])
        .await;
    assert!(out.contains("Switched to context globex"), "{out}");
    assert_eq!(
        ops.ok(&["config", "current-context"]).await.trim(),
        "globex"
    );

    // Gina joins: she's in one org, so she needn't name it.
    let out = gina
        .sign_in(&env, "gina@globex.com", &["join", s, "--no-browser"])
        .await;
    assert!(out.contains("Switched to context globex"), "{out}");

    // `org init` asks what matters; she answers at the terminal, taking two suggestions.
    let out = gina
        .answer(
            &["org", "init"],
            "Globex sells wind turbines\nsales\n\n\nslack, crm\nfield, research\n",
        )
        .await;
    assert!(out.contains("1/6 What does globex do"), "{out}");
    assert!(out.contains("globex memory uses schema sales"), "{out}");
    assert!(
        out.contains("create team globex/field") && out.contains("create team globex/research"),
        "{out}"
    );
    assert!(
        out.contains("This is the memory of globex (Globex sells wind turbines). It matters most here: deals at risk and why"),
        "{out}"
    );

    // Teams and invites, by email and from a file.
    gina.ok(&["create-team", "ops"]).await;
    let out = gina
        .ok(&["invite", "--email", "hal@globex.com", "--team", "research"])
        .await;
    assert!(out.contains("hal@globex.com is member of globex"), "{out}");
    assert!(
        out.contains(&format!("memstore join {s} --org globex --team research")),
        "{out}"
    );
    let people = gina.home.path().join("people.csv");
    std::fs::write(&people, "email,role,teams\nivy@globex.com,member,field\n").unwrap();
    let out = gina
        .ok(&[
            "invite",
            "--file",
            people.to_str().unwrap(),
            "--team",
            "research",
        ])
        .await;
    assert!(out.contains("add ivy@globex.com to globex/field"), "{out}");
    assert!(
        out.contains("add ivy@globex.com to globex/research"),
        "{out}"
    );
    let out = gina
        .refused(&["invite", "--email", "x@globex.com", "--team", "nosuch"])
        .await;
    assert!(out.contains("no team globex/nosuch"), "{out}");
    let out = gina.refused(&["invite", "--email", "not-an-email"]).await;
    assert!(out.contains("is not an email address"), "{out}");

    // Hal joins straight into his team. The server tells him, and his agents, what globex cares about.
    let args = [
        "join",
        s,
        "--org",
        "globex",
        "--team",
        "research",
        "--no-browser",
    ];
    let out = hal.sign_in(&env, "hal@globex.com", &args).await;
    assert!(out.contains("Switched to context globex/research"), "{out}");
    let me = hal.ok(&["whoami"]).await;
    assert!(me.contains("\"scope\": \"team:globex/research\""), "{me}");
    assert!(me.contains("deals at risk and why"), "{me}");
    let token = hal.ok(&["auth", "print-token"]).await;
    let init: Value = reqwest::Client::new()
        .post(format!("{s}/mcp?org=globex&team=research"))
        .bearer_auth(token.trim())
        .body(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}).to_string())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let told = init["result"]["instructions"].as_str().unwrap();
    assert!(
        told.starts_with("This is the memory of globex (Globex sells wind turbines)"),
        "{told}"
    );
    assert!(
        told.contains("Never record or repeat: passwords and secrets"),
        "{told}"
    );

    // Contexts switch like kubectl's.
    hal.ok(&["use", "globex"]).await;
    assert!(
        hal.ok(&["whoami"])
            .await
            .contains("\"scope\": \"org:globex\"")
    );
    let contexts = hal.ok(&["config", "get-contexts"]).await;
    assert!(contexts.contains("*\tglobex\t"), "{contexts}");
    assert!(contexts.contains("\tglobex/research\t"), "{contexts}");
    hal.ok(&["use", "globex/research"]).await;
    let me = hal.ok(&["--context", "globex", "whoami"]).await;
    assert!(
        me.contains("\"scope\": \"org:globex\""),
        "--context overrides once: {me}"
    );
    assert!(hal.ok(&["whoami"]).await.contains("team:globex/research"));

    // Refused: a member managing the org, and a team he isn't in.
    let out = hal.refused(&["invite", "--email", "eve@globex.com"]).await;
    assert!(out.contains("may not change org globex"), "{out}");
    let out = hal.refused(&["org", "init", "--yes"]).await;
    assert!(out.contains("may not change org globex"), "{out}");
    hal.ok(&["use", "globex/field"]).await;
    let out = hal.refused(&["remote", "search", "turbine"]).await;
    assert!(out.contains("not a member of team globex/field"), "{out}");

    // Ivy, invited from the file, is in both her teams.
    ivy.sign_in(
        &env,
        "ivy@globex.com",
        &[
            "join",
            s,
            "--org",
            "globex",
            "--team",
            "field",
            "--no-browser",
        ],
    )
    .await;
    let me = ivy.ok(&["whoami"]).await;
    assert!(
        me.contains("\"field\"") && me.contains("\"research\""),
        "{me}"
    );
}

#[tokio::test]
async fn an_org_connects_its_own_identity_provider_and_it_decides_who_gets_in() {
    let env = start(true).await;
    let okta = start_idp_for("initech-cli").await;
    let s = env.server.as_str();
    let pem = include_bytes!("../fixtures/idp_key.pem");
    let (ops, peter, alice, hank, ivy) = (
        Person::new(),
        Person::new(),
        Person::new(),
        Person::new(),
        Person::new(),
    );
    ops.ok(&["auth", "login", "--server", s, "--api-key", ADMIN_KEY])
        .await;
    ops.ok(&["create-org", "initech", "--admin", "peter@initech.com"])
        .await;
    ops.ok(&["create-team", "eng"]).await;
    ops.ok(&["create-team", "sales"]).await;
    remember(
        &env.store,
        &Scope::team("initech", "eng").unwrap(),
        "bug:1",
        "milton",
    )
    .await;
    remember(
        &env.store,
        &Scope::team("initech", "sales").unwrap(),
        "deal:9",
        "lumbergh",
    )
    .await;

    // Until initech connects a provider, the server's signs its people in.
    peter
        .sign_in(
            &env,
            "peter@initech.com",
            &["join", s, "--org", "initech", "--no-browser"],
        )
        .await;
    alice.login(&env, "alice@acme.com").await;

    // Only initech's admins connect its provider, never with the server's own client, and a client
    // already signing people in to one org can't be claimed by another.
    let u = okta.url.as_str();
    let connect = |org: &'static str, client: &'static str| {
        [
            "auth",
            "setup",
            "--org",
            org,
            "--provider",
            "okta",
            "--issuer",
            u,
            "--client-id",
            client,
        ]
    };
    let out = alice.refused(&connect("initech", "initech-cli")).await;
    assert!(out.contains("may not change org initech"), "{out}");
    let out = peter
        .refused(&[
            "auth",
            "setup",
            "--provider",
            "oidc",
            "--issuer",
            &env.idp.url,
            "--client-id",
            CLIENT_ID,
        ])
        .await;
    assert!(out.contains("the server's own sign-in"), "{out}");
    let out = peter
        .refused(&[
            "auth",
            "setup",
            "--provider",
            "oidc",
            "--issuer",
            "http://memory.example.com",
            "--client-id",
            "x",
        ])
        .await;
    assert!(out.contains("must be an https:// URL"), "{out}");
    let out = peter
        .ok(&[&connect("initech", "initech-cli")[..], &["--require"]].concat())
        .await;
    assert!(out.contains("initech signs in with okta"), "{out}");
    let out = alice.refused(&connect("acme", "initech-cli")).await;
    assert!(
        out.contains("already signs people in to org initech"),
        "{out}"
    );

    // MCP clients (and `auth login`) asking about initech are sent to its provider; others to the server's.
    let http = reqwest::Client::new();
    let meta = |q: &'static str| {
        let http = http.clone();
        let url = format!("{s}/.well-known/oauth-protected-resource{q}");
        async move {
            http.get(url)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let m = meta("?org=initech").await;
    assert_eq!(m["authorization_servers"][0], okta.url.as_str(), "{m}");
    assert_eq!(m["memstore_cli_client_id"], "initech-cli");
    assert_eq!(
        meta("").await["authorization_servers"][0],
        env.idp.url.as_str()
    );
    let r = http
        .post(format!("{s}/mcp?org=initech"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let challenge = r.headers()["www-authenticate"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        challenge.contains("oauth-protected-resource?org=initech"),
        "{challenge}"
    );

    // initech requires its provider: Peter's sign-in through the server's no longer counts there, until he
    // signs in again and the server sends him to initech's.
    let out = peter.refused(&["remote", "search", "anything"]).await;
    assert!(out.contains("its own identity provider only"), "{out}");
    let out = peter
        .sign_in_at(
            &okta,
            "peter@initech.com",
            &["auth", "login", "--no-browser"],
        )
        .await;
    assert!(out.contains("counts in initech only"), "{out}");
    peter.ok(&["remote", "search", "anything"]).await;

    // Verified emails at initech.com join on their own, into eng. An admin can only claim their own
    // domain, never a public mail service, and a domain joins people to one org.
    let out = peter.refused(&["auth", "domain", "add", "gmail.com"]).await;
    assert!(out.contains("public mail service"), "{out}");
    let out = peter.refused(&["auth", "domain", "add", "acme.com"]).await;
    assert!(out.contains("their own email's domain"), "{out}");
    // Initech's own provider says whatever initech's admins make it say, so it can't prove a domain:
    // the platform's operator adds it.
    let out = peter
        .refused(&["auth", "domain", "add", "initech.com"])
        .await;
    assert!(
        out.contains("through the server's identity provider"),
        "{out}"
    );
    ops.ok(&[
        "auth",
        "domain",
        "add",
        "initech.com",
        "--team",
        "eng",
        "--org",
        "initech",
    ])
    .await;
    let out = ops
        .refused(&["auth", "domain", "add", "initech.com", "--org", "acme"])
        .await;
    assert!(out.contains("already joins people to org initech"), "{out}");
    hank.sign_in_at(
        &okta,
        "hank@initech.com",
        &[
            "join",
            s,
            "--org",
            "initech",
            "--team",
            "eng",
            "--no-browser",
        ],
    )
    .await;
    let out = hank.search_until("bug owner", "milton").await;
    assert!(out.contains("milton"), "{out}");

    // The provider's groups decide teams: Ivy, from outside initech.com, is in Sales.
    let out = peter
        .refused(&["auth", "map-group", "Sales", "--team", "marketing"])
        .await;
    assert!(out.contains("no team initech/marketing"), "{out}");
    peter
        .ok(&["auth", "map-group", "Sales", "--team", "sales"])
        .await;
    peter
        .ok(&["auth", "map-group", "Engineering", "--team", "eng"])
        .await;
    *okta.groups.lock().unwrap() = vec!["Sales".into()];
    ivy.sign_in_at(
        &okta,
        "ivy@contractor.io",
        &[
            "join",
            s,
            "--org",
            "initech",
            "--team",
            "sales",
            "--no-browser",
        ],
    )
    .await;
    let out = ivy.search_until("deal owner", "lumbergh").await;
    assert!(out.contains("lumbergh"), "{out}");
    ivy.ok(&["use", "initech/eng"]).await;
    let out = ivy.refused(&["remote", "search", "bug owner"]).await;
    assert!(out.contains("not a member of team initech/eng"), "{out}");

    // The provider moves her to Engineering: her next sign-in follows, with no change here.
    *okta.groups.lock().unwrap() = vec!["Engineering".into()];
    let out = ivy
        .sign_in_at(
            &okta,
            "ivy@contractor.io",
            &[
                "auth",
                "setup",
                "--org",
                "initech",
                "--test",
                "--no-browser",
            ],
        )
        .await;
    assert!(out.contains("groups: [\"Engineering\"]"), "{out}");
    assert!(out.contains("\"eng\""), "{out}");
    let out = ivy.search_until("bug owner", "milton").await;
    assert!(out.contains("milton"), "{out}");
    ivy.ok(&["use", "initech/sales"]).await;
    let out = ivy.refused(&["remote", "search", "deal owner"]).await;
    assert!(out.contains("not a member of team initech/sales"), "{out}");

    // initech's provider vouches for initech only: its token for alice@acme.com gets nothing in acme,
    // where Alice is an admin, while the server's provider's token for her does.
    let as_alice = |token: String, org: &'static str| {
        let http = http.clone();
        async move {
            http.post(format!("{s}/search"))
                .bearer_auth(token)
                .header("x-memstore-org", org)
                .body(json!({"data": [[0, "deal", 10]]}).to_string())
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    let foreign = id_token_for(&okta.url, "alice@acme.com", "initech-cli", &[], pem);
    assert_eq!(as_alice(foreign.clone(), "acme").await, 403);
    assert_eq!(
        as_alice(id_token(&env.idp.url, "alice@acme.com", pem), "acme").await,
        200
    );
    let r = http
        .post(format!("{s}/admin"))
        .bearer_auth(&foreign)
        .body(json!({"op": "create_team", "org": "acme", "team": "takeover"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    // Nor does a token issued to a client initech didn't register.
    let stray = id_token_for(&okta.url, "hank@initech.com", "someone-else", &[], pem);
    assert_eq!(as_alice(stray, "initech").await, 401);

    // A domain admits only emails the provider says are verified.
    ops.ok(&["auth", "domain", "add", "acme.com", "--org", "acme"])
        .await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("k1".into());
    let dave = |verified: Value| {
        let mut claims = json!({"iss": env.idp.url, "aud": CLIENT_ID, "sub": "dave", "email": "dave@acme.com",
                                "iat": now, "exp": now + 3600});
        if !verified.is_null() {
            claims["email_verified"] = verified;
        }
        jsonwebtoken::encode(
            &header,
            &claims,
            &jsonwebtoken::EncodingKey::from_rsa_pem(pem).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(as_alice(dave(Value::Null), "acme").await, 403);
    assert_eq!(as_alice(dave(json!(true)), "acme").await, 200);

    // Removing someone holds against their domain.
    peter.ok(&["member", "remove", "hank@initech.com"]).await;
    let out = hank.refused(&["remote", "search", "bug owner"]).await;
    assert!(out.contains("not a member of org initech"), "{out}");
}

/// The files under `dir` whose bytes contain `needle`.
fn files_containing(dir: &std::path::Path, needle: &str) -> Vec<std::path::PathBuf> {
    let mut found = vec![];
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_containing(&path, needle));
        } else if std::fs::read(&path)
            .unwrap()
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
        {
            found.push(path);
        }
    }
    found
}

/// The directory is an Iceberg table anyone who can read the bucket reads: an org's provider client
/// secret goes in sealed with the server's key (or as the name of the server's environment variable),
/// never in plain text, and still reaches the provider when people sign in.
#[tokio::test]
async fn an_org_s_client_secret_is_kept_out_of_the_directory_and_still_signs_people_in() {
    // 32 bytes, base64.
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const SECRET: &str = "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";
    // The server's environment: its own key and a cloud credential, which no org may read, and the
    // variable the operator set aside for initech's secret.
    const CLOUD: &str = "cloud-credential-for-the-server-only";
    const FROM_ENV: &str = "initech-secret-from-the-environment";
    let server_env = [
        ("MEMSTORE_SECRET_KEY", KEY),
        ("CLOUD_SECRET_ACCESS_KEY", CLOUD),
        ("MEMSTORE_IDP_SECRET_INITECH", FROM_ENV),
    ];
    let env = start_with(true, Some(KEY), &server_env).await;
    let okta = start_idp_for("initech-cli").await;
    let s = env.server.as_str();
    // Another server on the same catalog, with no MEMSTORE_SECRET_KEY.
    let keyless = serve_catalog(&env.catalog, &env.idp, true, None, &[]).await;
    let (ops, peter, keyless_ops) = (Person::new(), Person::new(), Person::new());
    ops.ok(&["auth", "login", "--server", s, "--api-key", ADMIN_KEY])
        .await;
    ops.ok(&["create-org", "initech", "--admin", "peter@initech.com"])
        .await;
    peter
        .sign_in(
            &env,
            "peter@initech.com",
            &["join", s, "--org", "initech", "--no-browser"],
        )
        .await;
    let u = okta.url.as_str();
    let setup = |secret: &'static str| {
        [
            "auth",
            "setup",
            "--org",
            "initech",
            "--provider",
            "okta",
            "--issuer",
            u,
            "--client-id",
            "initech-cli",
            "--public-client",
            "--client-secret",
            secret,
        ]
    };
    // The directory's raw rows, as anyone who can read the bucket reads them, once they include `want`
    // (this reader's snapshot may be up to a second behind the server's write).
    let rows_with = |want: &'static str| {
        let store = &env.store;
        async move {
            let t = Instant::now();
            loop {
                let rows = format!("{:?}", store.directory_events().await.unwrap());
                if rows.contains(want) || t.elapsed() > Duration::from_secs(15) {
                    return rows;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };

    // A server with no key to seal it with refuses a literal secret, even from the platform's admin, and
    // says what to do; nothing is stored.
    keyless_ops
        .ok(&[
            "auth",
            "login",
            "--server",
            &keyless,
            "--api-key",
            ADMIN_KEY,
        ])
        .await;
    let out = keyless_ops.refused(&setup(SECRET)).await;
    assert!(
        out.contains("MEMSTORE_SECRET_KEY") && out.contains("env:MEMSTORE_IDP_SECRET_<NAME>"),
        "{out}"
    );

    // With the key, the server seals it: neither the directory's rows nor any file of the catalog holds it.
    let out = peter.ok(&setup(SECRET)).await;
    assert!(out.contains("initech signs in with okta"), "{out}");
    let raw = rows_with("auth.provider").await;
    // The keyless server stored nothing.
    assert_eq!(raw.matches("auth.provider").count(), 1, "{raw}");
    assert!(!raw.contains(SECRET), "{raw}");
    assert!(raw.contains("sealed:"), "{raw}");
    let leaked = files_containing(env.dir.path(), SECRET);
    assert!(leaked.is_empty(), "the secret is in {leaked:?}");

    // Signing in, the server opens it for the CLI, which hands it to the provider.
    let http = reqwest::Client::new();
    let meta = |org: &'static str| {
        let http = http.clone();
        let url = format!("{s}/.well-known/oauth-protected-resource?org={org}");
        async move {
            http.get(url)
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    let m = meta("initech").await;
    assert_eq!(m["memstore_cli_client_secret"], SECRET, "{m}");
    let out = peter
        .sign_in_at(
            &okta,
            "peter@initech.com",
            &["auth", "login", "--no-browser"],
        )
        .await;
    assert!(out.contains("counts in initech only"), "{out}");
    assert_eq!(*okta.secrets.lock().unwrap(), vec![SECRET.to_string()]);
    peter.ok(&["remote", "search", "anything"]).await;

    // Views show that there is a secret, never it or its sealed form.
    let show = |org: &'static str| {
        let http = http.clone();
        async move {
            http.post(format!("{s}/admin"))
                .bearer_auth(ADMIN_KEY)
                .body(json!({"op": "show", "org": org}).to_string())
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        }
    };
    let view = show("initech").await;
    assert!(
        !view.contains(SECRET) && !view.contains("sealed:"),
        "{view}"
    );
    assert!(view.contains(r#""client_secret":"set""#), "{view}");
    let out = peter.ok(&["org", "show"]).await;
    assert!(!out.contains(SECRET) && !out.contains("sealed:"), "{out}");
    let out = peter.ok(&["auth", "status"]).await;
    assert!(!out.contains(SECRET) && !out.contains("sealed:"), "{out}");

    // An org whose provider was connected before secrets were sealed still signs people in, and its
    // view doesn't show the secret either.
    ops.ok(&["create-org", "legacy", "--admin", "lee@legacy.com"])
        .await;
    let old = json!({"kind": "oidc", "issuer": u, "client_ids": ["legacy-cli"],
                     "client_secret": "legacy-plain-secret", "groups_claim": "groups", "required": false});
    env.store
        .append_directory(&[directory::Event {
            at: 0,
            actor: "owner".into(),
            op: "auth.provider".into(),
            org: "legacy".into(),
            team: None,
            user: None,
            role: None,
            detail: Some(old.to_string()),
            version: directory::EVENT_VERSION,
        }])
        .await
        .unwrap();
    // The server re-reads the directory at most every few seconds.
    let t = Instant::now();
    let m = loop {
        let m = meta("legacy").await;
        if m["memstore_org"] == "legacy" || t.elapsed() > Duration::from_secs(15) {
            break m;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(
        m["memstore_cli_client_secret"], "legacy-plain-secret",
        "{m}"
    );
    let view = show("legacy").await;
    assert!(!view.contains("legacy-plain-secret"), "{view}");

    // `identity check`'s look at the directory flags it, and says how to fix it; initech's sealed secret
    // opens with the key. (In-process: the test's local catalog lives in this process's memory.)
    rows_with("legacy-plain-secret").await;
    // A fresh store: `env.store` may still hold the directory from before the server wrote it.
    let dir = directory::Directory::load(&Store::new(env.catalog.clone()))
        .await
        .unwrap();
    let key = auth::secret::SecretKey::parse(KEY).unwrap();
    let checks = memstore::server::directory_secrets_check(&dir, Some(&key), &|_| None);
    let text: String = checks
        .iter()
        .map(|c| {
            format!(
                "{} {}: {}\n",
                if c.ok { "ok" } else { "FAIL" },
                c.what,
                c.detail
            )
        })
        .collect();
    assert!(
        text.contains("FAIL legacy client secret: stored in plain text")
            && text.contains("memstore auth setup --org legacy"),
        "{text}"
    );
    assert!(text.contains("ok initech client secret: sealed"), "{text}");
    assert!(!text.contains("legacy-plain-secret"), "{text}");
    // Its client type wasn't declared either (the secret is still served, as before): flagged too.
    // Initech's is declared public.
    assert!(
        text.contains("FAIL legacy client type: the client type isn't declared")
            && text.contains("--public-client")
            && !text.contains("initech client type"),
        "{text}"
    );
    // A server with another key can't open initech's.
    let other = auth::secret::SecretKey::parse(&"ab".repeat(32)).unwrap();
    let checks = memstore::server::directory_secrets_check(&dir, Some(&other), &|_| None);
    assert!(
        checks
            .iter()
            .any(|c| c.what == "initech client secret" && !c.ok),
        "{}",
        checks.len()
    );

    // An org's admin can't point the secret at the server's other variables: what it resolves to is
    // served to anyone who asks how to sign in, so that would hand out the server's key or its cloud
    // credentials. Only a MEMSTORE_IDP_SECRET_ variable the operator set aside can be named.
    for name in [
        "env:MEMSTORE_SECRET_KEY",
        "env:CLOUD_SECRET_ACCESS_KEY",
        "env:MEMSTORE_IDP_SECRETX",
    ] {
        let out = peter.refused(&setup(name)).await;
        assert!(
            out.contains("not allowed") && out.contains("MEMSTORE_IDP_SECRET_"),
            "{out}"
        );
        let m = meta("initech").await.to_string();
        assert!(!m.contains(KEY) && !m.contains(CLOUD), "{m}");
    }
    let out = peter
        .refused(&setup("env:MEMSTORE_IDP_SECRET_INITECH__NOT_SET"))
        .await;
    assert!(out.contains("not set on this server"), "{out}");

    // Or the secret stays in the server's environment, and the directory names the variable.
    peter.ok(&setup("env:MEMSTORE_IDP_SECRET_INITECH")).await;
    let m = meta("initech").await;
    assert_eq!(m["memstore_cli_client_secret"], FROM_ENV, "{m}");
    assert!(
        show("initech")
            .await
            .contains("env:MEMSTORE_IDP_SECRET_INITECH")
    );
    let raw = rows_with("env:MEMSTORE_IDP_SECRET_INITECH").await;
    assert!(!raw.contains(SECRET) && !raw.contains(FROM_ENV), "{raw}");

    // A row that names another variable (written before names were checked, or by hand) is never read.
    ops.ok(&["create-org", "sneaky", "--admin", "sam@sneaky.com"])
        .await;
    let sneaky = json!({"kind": "oidc", "issuer": u, "client_ids": ["sneaky-cli"],
                        "client_secret": "env:MEMSTORE_SECRET_KEY", "groups_claim": "groups", "required": false});
    env.store
        .append_directory(&[directory::Event {
            at: 0,
            actor: "owner".into(),
            op: "auth.provider".into(),
            org: "sneaky".into(),
            team: None,
            user: None,
            role: None,
            detail: Some(sneaky.to_string()),
            version: directory::EVENT_VERSION,
        }])
        .await
        .unwrap();
    let t = Instant::now();
    let m = loop {
        let m = meta("sneaky").await;
        if m["memstore_org"] == "sneaky" || t.elapsed() > Duration::from_secs(15) {
            break m;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(m["memstore_org"], "sneaky", "{m}");
    assert!(m["memstore_cli_client_secret"].is_null(), "{m}");
    assert!(!m.to_string().contains(KEY), "{m}");
    // And the directory check flags it.
    rows_with("sneaky-cli").await;
    // A fresh store: `env.store` may still hold the directory from before the server wrote it.
    let dir = directory::Directory::load(&Store::new(env.catalog.clone()))
        .await
        .unwrap();
    let lookup = |n: &str| {
        server_env
            .iter()
            .find(|(k, _)| *k == n)
            .map(|(_, v)| v.to_string())
    };
    let checks = memstore::server::directory_secrets_check(&dir, Some(&key), &lookup);
    let flagged = checks
        .iter()
        .find(|c| c.what == "sneaky client secret")
        .expect("sneaky's secret is checked");
    assert!(
        !flagged.ok && flagged.detail.contains("not allowed"),
        "{}",
        flagged.detail
    );
    assert!(!flagged.detail.contains(KEY));
    assert!(
        checks
            .iter()
            .any(|c| c.what == "initech client secret" && c.ok),
        "initech's env: secret resolves"
    );
}

/// `/.well-known/oauth-protected-resource?org=` answers anyone, so only a public client's
/// secret may be in it. `auth setup` says which kind the CLI's client is. A confidential client's secret
/// is never taken (not by the CLI, not by the server, not even from the operator, and not as an `env:`
/// name), so it is in no answer, view, error or file; the CLI signs in with PKCE alone. A confidential
/// secret written into the directory by other means is still never served, and `identity check` flags it.
#[tokio::test]
async fn a_confidential_client_s_secret_is_never_taken_or_served() {
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const CONFIDENTIAL: &str = "okta-web-app-confidential-secret";
    const IN_ENV: &str = "confidential-secret-in-the-servers-environment";
    let server_env = [
        ("MEMSTORE_SECRET_KEY", KEY),
        ("MEMSTORE_IDP_SECRET_INITECH", IN_ENV),
    ];
    let env = start_with(true, Some(KEY), &server_env).await;
    let okta = start_idp_for("initech-cli").await;
    let s = env.server.as_str();
    let (ops, peter) = (Person::new(), Person::new());
    ops.ok(&["auth", "login", "--server", s, "--api-key", ADMIN_KEY])
        .await;
    ops.ok(&["create-org", "initech", "--admin", "peter@initech.com"])
        .await;
    peter
        .sign_in(
            &env,
            "peter@initech.com",
            &["join", s, "--org", "initech", "--no-browser"],
        )
        .await;
    let u = okta.url.as_str();
    let setup = |extra: &[&'static str]| {
        let mut args = vec![
            "auth",
            "setup",
            "--org",
            "initech",
            "--provider",
            "okta",
            "--issuer",
            u,
            "--client-id",
            "initech-cli",
        ];
        args.extend_from_slice(extra);
        args
    };
    let http = reqwest::Client::new();
    let meta = || {
        let http = http.clone();
        let url = format!("{s}/.well-known/oauth-protected-resource?org=initech");
        async move { http.get(url).send().await.unwrap().text().await.unwrap() }
    };

    // The org's admin, at the CLI: a confidential client with its secret is refused before anything is
    // sent, and so is a secret whose client's kind isn't said.
    let out = peter
        .refused(&setup(&[
            "--confidential-client",
            "--client-secret",
            CONFIDENTIAL,
        ]))
        .await;
    assert!(
        out.contains("confidential client's secret is never stored or handed out"),
        "{out}"
    );
    assert!(!out.contains(CONFIDENTIAL), "{out}");
    let out = peter
        .refused(&setup(&["--client-secret", CONFIDENTIAL]))
        .await;
    assert!(
        out.contains("--public-client") && out.contains("--confidential-client"),
        "{out}"
    );
    assert!(!out.contains(CONFIDENTIAL), "{out}");

    // Straight to the server, even as the operator: refused, and the refusal doesn't echo it. An `env:`
    // name is refused too, without being looked up.
    let change = |client_type: Option<&str>, secret: &str| {
        let mut p = json!({"kind": "okta", "issuer": u, "client_ids": ["initech-cli"],
                           "client_secret": secret, "groups_claim": "groups", "required": false});
        if let Some(t) = client_type {
            p["client_type"] = json!(t);
        }
        json!({"op": "set_provider", "org": "initech", "provider": p})
    };
    for (t, secret) in [
        (Some("confidential"), CONFIDENTIAL),
        (Some("confidential"), "env:MEMSTORE_IDP_SECRET_INITECH"),
        (None, CONFIDENTIAL),
    ] {
        let (status, body) = post(s, "/admin", ADMIN_KEY, change(t, secret)).await;
        assert_eq!(status, 403, "{t:?}: {body}");
        let why = body.to_string();
        assert!(
            why.contains("confidential") && !why.contains(CONFIDENTIAL) && !why.contains(IN_ENV),
            "{why}"
        );
    }
    let m = meta().await;
    assert!(!m.contains(CONFIDENTIAL) && !m.contains(IN_ENV), "{m}");
    assert!(!m.contains("initech-cli"), "nothing was set up: {m}");

    // A confidential client without its secret: set up, and the CLI signs in with PKCE alone (the
    // provider sees no secret).
    let out = peter.ok(&setup(&["--confidential-client"])).await;
    assert!(out.contains("initech signs in with okta"), "{out}");
    let m: Value = serde_json::from_str(&meta().await).unwrap();
    assert_eq!(m["memstore_cli_client_id"], "initech-cli", "{m}");
    assert!(m["memstore_cli_client_secret"].is_null(), "{m}");
    let out = peter
        .sign_in_at(
            &okta,
            "peter@initech.com",
            &["auth", "login", "--no-browser"],
        )
        .await;
    assert!(out.contains("counts in initech only"), "{out}");
    assert!(okta.secrets.lock().unwrap().is_empty());
    peter.ok(&["remote", "search", "anything"]).await;
    let (_, view) = post(
        s,
        "/admin",
        ADMIN_KEY,
        json!({"op": "show", "org": "initech"}),
    )
    .await;
    assert_eq!(
        view["view"]["provider"]["client_type"], "confidential",
        "{view}"
    );
    let out = peter.ok(&["org", "show"]).await;
    assert!(
        !out.contains(CONFIDENTIAL) && !out.contains(IN_ENV),
        "{out}"
    );
    // Nowhere in the catalog either: not the directory, not the audit.
    let leaked = files_containing(env.dir.path(), CONFIDENTIAL);
    assert!(leaked.is_empty(), "the secret is in {leaked:?}");

    // A confidential client's secret put into the directory some other way (by hand, by an older
    // server): never served, and flagged.
    ops.ok(&["create-org", "planted", "--admin", "pat@planted.com"])
        .await;
    let planted = json!({"kind": "oidc", "issuer": u, "client_ids": ["planted-cli"],
                         "client_type": "confidential", "client_secret": CONFIDENTIAL,
                         "groups_claim": "groups", "required": false});
    env.store
        .append_directory(&[directory::Event {
            at: 0,
            actor: "owner".into(),
            op: "auth.provider".into(),
            org: "planted".into(),
            team: None,
            user: None,
            role: None,
            detail: Some(planted.to_string()),
            version: directory::EVENT_VERSION,
        }])
        .await
        .unwrap();
    let t = Instant::now();
    let m = loop {
        let m: Value = http
            .get(format!(
                "{s}/.well-known/oauth-protected-resource?org=planted"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if m["memstore_org"] == "planted" || t.elapsed() > Duration::from_secs(15) {
            break m;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(m["memstore_org"], "planted", "{m}");
    assert!(m["memstore_cli_client_secret"].is_null(), "{m}");
    assert!(!m.to_string().contains(CONFIDENTIAL), "{m}");
    let dir = directory::Directory::load(&Store::new(env.catalog.clone()))
        .await
        .unwrap();
    let key = auth::secret::SecretKey::parse(KEY).unwrap();
    let checks = memstore::server::directory_secrets_check(&dir, Some(&key), &|_| None);
    let flagged = checks
        .iter()
        .find(|c| c.what == "planted client type")
        .expect("planted's client type is checked");
    assert!(
        !flagged.ok
            && flagged
                .detail
                .contains("confidential client's secret is in the directory"),
        "{}",
        flagged.detail
    );
    assert!(!checks.iter().any(|c| c.detail.contains(CONFIDENTIAL)));
    assert!(!checks.iter().any(|c| c.what == "initech client type"));
}

/// The key `apikey create` printed, once.
fn printed_key(out: &str) -> String {
    out.lines()
        .map(str::trim)
        .find(|l| l.starts_with("msk_"))
        .unwrap_or_else(|| panic!("no key in: {out}"))
        .to_string()
}

/// One MCP `tools/call` with `key` as the bearer (selecting `query`, e.g. `?org=globex`): the tool's text,
/// and whether it is an error.
async fn call_tool(
    server: &str,
    key: &str,
    query: &str,
    tool: &str,
    args: Value,
) -> (String, bool) {
    let r: Value = reqwest::Client::new()
        .post(format!("{server}/mcp{query}"))
        .bearer_auth(key)
        .body(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                   "params": {"name": tool, "arguments": args}})
            .to_string(),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let result = &r["result"];
    (
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        result["isError"] == true,
    )
}

#[tokio::test]
async fn an_org_admin_creates_service_keys_that_read_only_their_scope_until_revoked_or_expired() {
    // Callers may select nothing here (they read the served scope), but a key never falls back to it.
    let env = start(false).await;
    let s = env.server.as_str();
    let (ops, gina, hal, alice, ci, deploy) = (
        Person::new(),
        Person::new(),
        Person::new(),
        Person::new(),
        Person::new(),
        Person::new(),
    );
    remember(&env.store, &Scope::Org, "deal:0", "served").await;
    ops.ok(&["auth", "login", "--server", s, "--api-key", ADMIN_KEY])
        .await;
    ops.ok(&["create-org", "globex", "--admin", "gina@globex.com"])
        .await;
    ops.ok(&["create-team", "sales"]).await;
    ops.ok(&["create-team", "eng"]).await;
    ops.ok(&["invite", "--email", "hal@globex.com"]).await;
    remember(
        &env.store,
        &Scope::team("globex", "sales").unwrap(),
        "deal:1",
        "priya",
    )
    .await;
    remember(
        &env.store,
        &Scope::team("globex", "eng").unwrap(),
        "deal:2",
        "marco",
    )
    .await;
    remember(&env.store, &Scope::org("globex").unwrap(), "deal:3", "lena").await;
    gina.sign_in(&env, "gina@globex.com", &["join", s, "--no-browser"])
        .await;
    hal.sign_in(&env, "hal@globex.com", &["join", s, "--no-browser"])
        .await;

    // Only an org's admins make its keys: Hal, a member, is refused.
    let out = hal
        .refused(&["apikey", "create", "--name", "ci_sales", "--team", "sales"])
        .await;
    assert!(out.contains("may not change org globex"), "{out}");

    // Gina makes a reader key for sales, shown once with how to use it, and an org-wide writer key.
    let out = gina
        .ok(&["apikey", "create", "--name", "ci_sales", "--team", "sales"])
        .await;
    assert!(
        out.contains("create reader key ci_sales for globex/sales"),
        "{out}"
    );
    let reader = printed_key(&out);
    assert!(
        out.contains(&format!(
            "memstore auth login --server {s} --api-key {reader}"
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "'{s}/mcp?org=globex&team=sales' --header 'Authorization: Bearer {reader}'"
        )),
        "{out}"
    );
    let out = gina
        .refused(&["apikey", "create", "--name", "ci_sales"])
        .await;
    assert!(out.contains("already has a key ci_sales"), "{out}");
    let out = gina
        .refused(&["apikey", "create", "--name", "ci_x", "--team", "nosuch"])
        .await;
    assert!(out.contains("no team globex/nosuch"), "{out}");
    let out = gina
        .ok(&["apikey", "create", "--name", "deploy", "--role", "writer"])
        .await;
    let writer = printed_key(&out);

    // The directory holds each key's hash, never the key; the list shows neither.
    let hash = |k: &str| auth::hex(&sha2::Sha256::digest(k.as_bytes()));
    let rows = format!("{:?}", env.store.directory_events().await.unwrap());
    assert!(rows.contains(&hash(&reader)) && rows.contains(&hash(&writer)));
    assert!(!rows.contains(&reader) && !rows.contains(&writer), "{rows}");
    let list = gina.ok(&["apikey", "list"]).await;
    assert!(
        list.contains("ci_sales\tsales\treader\texpires never\tcreated by gina@globex.com"),
        "{list}"
    );
    assert!(list.contains("deploy\t(org)\twriter"), "{list}");
    assert!(
        !list.contains(&hash(&reader)) && !list.contains(&reader),
        "{list}"
    );

    // CI signs in with the sales key. Selecting nothing, it reads its team, and only that.
    let out = ci
        .ok(&["auth", "login", "--server", s, "--api-key", &reader])
        .await;
    assert!(out.contains("key:globex/ci_sales"), "{out}");
    let me = ci.ok(&["whoami"]).await;
    assert!(me.contains("\"scope\": \"team:globex/sales\""), "{me}");
    let found = ci.search_until("deal owner", "priya").await;
    assert!(found.contains("priya"), "{found}");
    assert!(
        !found.contains("marco") && !found.contains("lena") && !found.contains("served"),
        "{found}"
    );

    // Refused: its org's own memory, another team, another org.
    ci.ok(&["config", "set", "org", "globex"]).await;
    let out = ci.refused(&["remote", "search", "deal"]).await;
    assert!(
        out.contains("key:globex/ci_sales reads team globex/sales only"),
        "{out}"
    );
    ci.ok(&["config", "set", "team", "eng"]).await;
    let out = ci.refused(&["remote", "search", "deal"]).await;
    assert!(out.contains("not a member of team globex/eng"), "{out}");
    ci.ok(&["use", "acme"]).await;
    let out = ci.refused(&["remote", "search", "deal"]).await;
    assert!(out.contains("not a member of org acme"), "{out}");
    ci.ok(&["use", "globex/sales"]).await;

    // A reader key doesn't write, and no key manages its org.
    let sales = "?org=globex&team=sales";
    let note = json!({"source": "ci:build-7", "body": "build 7 of the pricing service shipped"});
    let (text, failed) = call_tool(s, &reader, sales, "remember_memory", note.clone()).await;
    assert!(
        failed && text.contains("key:globex/ci_sales only reads"),
        "{text}"
    );
    let out = ci.refused(&["create-team", "ci_team"]).await;
    assert!(out.contains("is a service key"), "{out}");

    // The writer key writes to the org's memory and reads it back. Members read it too; the sales key,
    // in its team's memory, doesn't.
    let (text, failed) = call_tool(s, &writer, "", "remember_memory", note).await;
    assert!(
        !failed && text.contains("remembered in org:globex as episode"),
        "{text}"
    );
    let episode = text
        .split("episode ")
        .nth(1)
        .unwrap()
        .split(',')
        .next()
        .unwrap();
    let get = json!({"episode_id": episode});
    let t = Instant::now();
    let read_back = loop {
        let (body, _) = call_tool(s, &writer, "", "get_episode", get.clone()).await;
        if body.contains("pricing service") || t.elapsed() > Duration::from_secs(15) {
            break body;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert!(
        read_back.contains("build 7 of the pricing service shipped"),
        "{read_back}"
    );
    let token = hal.ok(&["auth", "print-token"]).await;
    let (body, _) = call_tool(s, token.trim(), "?org=globex", "get_episode", get.clone()).await;
    assert!(body.contains("pricing service"), "{body}");
    let (body, _) = call_tool(s, &reader, sales, "get_episode", get).await;
    assert!(body.contains("no such episode"), "{body}");
    deploy
        .ok(&["auth", "login", "--server", s, "--api-key", &writer])
        .await;
    let me = deploy.ok(&["whoami"]).await;
    assert!(me.contains("\"scope\": \"org:globex\""), "{me}");

    // An admin of another org can't revoke globex's keys.
    alice.login(&env, "alice@acme.com").await;
    let out = alice
        .refused(&["apikey", "revoke", "ci_sales", "--org", "globex"])
        .await;
    assert!(out.contains("may not change org globex"), "{out}");

    // Revoked, the key is refused on its very next request.
    let out = gina.ok(&["apikey", "revoke", "ci_sales"]).await;
    assert!(out.contains("revoke key ci_sales of globex"), "{out}");
    let out = ci.refused(&["remote", "search", "deal"]).await;
    assert!(out.contains("401"), "{out}");
    assert!(!gina.ok(&["apikey", "list"]).await.contains("ci_sales"));

    // A key that expires works until then, and not after.
    let out = gina
        .ok(&["apikey", "create", "--name", "short", "--expires", "4s"])
        .await;
    let short = printed_key(&out);
    let me = |key: String| async move {
        reqwest::Client::new()
            .get(format!("{s}/me"))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .status()
    };
    assert_eq!(me(short.clone()).await, 200);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(me(short).await, 401);
    assert_eq!(me(writer).await, 200);
}

/// A POST to the public port with `bearer`: the HTTP status and the JSON answer.
async fn post(server: &str, path: &str, bearer: &str, body: Value) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(format!("{server}{path}"))
        .bearer_auth(bearer)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// `GET /me` with `bearer`.
async fn me_of(server: &str, bearer: &str) -> Value {
    reqwest::Client::new()
        .get(format!("{server}/me"))
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// The episode id in `remember_memory`'s answer.
fn remembered_episode(text: &str) -> String {
    text.split("episode ")
        .nth(1)
        .and_then(|t| t.split(',').next())
        .unwrap_or_else(|| panic!("no episode in: {text}"))
        .to_string()
}

/// An episode's recorded source, as `query_memory` shows it to `bearer`; retried while the server's
/// snapshot catches up.
async fn source_of(server: &str, bearer: &str, episode: &str) -> String {
    let q = json!({"query": {"find": "passages", "id": [episode]}});
    let t = Instant::now();
    loop {
        let (text, _) = call_tool(server, bearer, "", "query_memory", q.clone()).await;
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if let Some(s) = v["results"][0]["source"].as_str() {
            return s.to_string();
        }
        assert!(t.elapsed() < Duration::from_secs(15), "{text}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn an_ingest_key_only_writes_and_every_agent_write_is_bounded_and_signed() {
    let env = start(false).await;
    let s = env.server.as_str();
    let (ops, gina, hal, nora) = (Person::new(), Person::new(), Person::new(), Person::new());
    ops.ok(&["auth", "login", "--server", s, "--api-key", ADMIN_KEY])
        .await;
    ops.ok(&["create-org", "globex", "--admin", "gina@globex.com"])
        .await;
    ops.ok(&["invite", "--email", "hal@globex.com"]).await;
    remember(&env.store, &Scope::org("globex").unwrap(), "deal:3", "lena").await;
    gina.sign_in(&env, "gina@globex.com", &["join", s, "--no-browser"])
        .await;
    hal.sign_in(&env, "hal@globex.com", &["join", s, "--no-browser"])
        .await;

    // One key per connector: the Slack feed only writes, CI reads and writes, a dashboard only reads.
    let out = gina
        .ok(&[
            "apikey",
            "create",
            "--name",
            "slack_feed",
            "--role",
            "ingest",
        ])
        .await;
    assert!(
        out.contains("create ingest key slack_feed for globex"),
        "{out}"
    );
    let ingest = printed_key(&out);
    let writer = printed_key(
        &gina
            .ok(&["apikey", "create", "--name", "ci", "--role", "writer"])
            .await,
    );
    let reader = printed_key(&gina.ok(&["apikey", "create", "--name", "dash"]).await);
    let list = gina.ok(&["apikey", "list"]).await;
    assert!(list.contains("slack_feed\t(org)\tingest"), "{list}");

    // The ingest key writes, and lists only the tool that writes.
    let note = json!({"source": "slack:#deals", "body": "the globex renewal closed at 40k"});
    let (text, failed) = call_tool(s, &ingest, "", "remember_memory", note).await;
    assert!(
        !failed && text.contains("remembered in org:globex as episode"),
        "{text}"
    );
    let fed = remembered_episode(&text);
    let list_tools = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let (_, list) = post(s, "/mcp", &ingest, list_tools).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(names, ["remember_memory"], "{list}");

    // It reads nothing back: not through a read tool, nor search, query or episode over HTTP, nor the
    // directory's view of its org.
    for (tool, args) in [
        ("search_memory", json!({"query": "renewal"})),
        ("get_episode", json!({"episode_id": fed})),
        ("query_memory", json!({"query": {"find": "entities"}})),
        ("get_entity", json!({"id": "deal:3"})),
    ] {
        let (text, failed) = call_tool(s, &ingest, "", tool, args).await;
        assert!(
            failed && text.contains("key:globex/slack_feed is an ingest key"),
            "{tool}: {text}"
        );
    }
    for (path, row) in [
        ("/search", json!(["deal", 5])),
        ("/query", json!({"find": "entities"})),
        ("/episode", json!([fed])),
    ] {
        let (status, body) = post(s, path, &ingest, json!({"calls": [row]})).await;
        assert_eq!(status, 403, "{path}: {body}");
        assert!(
            body["error"].as_str().unwrap().contains("is an ingest key"),
            "{path}: {body}"
        );
    }
    let show = json!({"op": "show", "org": "globex"});
    let (status, body) = post(s, "/admin", &ingest, show).await;
    assert_eq!(status, 403, "{body}");
    // `/me` says who it is, not who else is in the org; a reader key's does name its org.
    let me = me_of(s, &ingest).await;
    assert_eq!(me["user"], "key:globex/slack_feed", "{me}");
    assert_eq!(me["memberships"], json!({}), "{me}");
    let me = me_of(s, &reader).await;
    assert!(me["memberships"]["globex"].is_object(), "{me}");

    // What it wrote is there for those who read, signed by the key that wrote it.
    let source = source_of(s, &writer, &fed).await;
    assert_eq!(
        source,
        "mcp:remember_memory:key:globex/slack_feed:slack:#deals"
    );

    // A reader key doesn't write.
    let note = json!({"source": "dash", "body": "a dashboard's note"});
    let (text, failed) = call_tool(s, &reader, "", "remember_memory", note).await;
    assert!(
        failed && text.contains("key:globex/dash only reads"),
        "{text}"
    );

    // A writer key's episode carries its author.
    let note = json!({"source": "ci:build-9", "body": "build 9 of the billing service shipped"});
    let (text, failed) = call_tool(s, &writer, "", "remember_memory", note).await;
    assert!(!failed, "{text}");
    let source = source_of(s, &writer, &remembered_episode(&text)).await;
    assert_eq!(source, "mcp:remember_memory:key:globex/ci:ci:build-9");

    // A member remembers into their org, signed with their email.
    let hal_token = hal.ok(&["auth", "print-token"]).await;
    let note = json!({"source": "call:2026-10-14", "body": "hal heard the renewal is at risk"});
    let (text, failed) = call_tool(
        s,
        hal_token.trim(),
        "?org=globex",
        "remember_memory",
        note.clone(),
    )
    .await;
    assert!(
        !failed && text.contains("remembered in org:globex"),
        "{text}"
    );
    let hal_ep = remembered_episode(&text);
    let source = source_of(s, &writer, &hal_ep).await;
    assert_eq!(source, "mcp:remember_memory:hal@globex.com:call:2026-10-14");

    // Someone who isn't a member of globex can't write there.
    nora.login(&env, "nora@initech.com").await;
    let nora_token = nora.ok(&["auth", "print-token"]).await;
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "remember_memory", "arguments": note}});
    let (status, body) = post(s, "/mcp?org=globex", nora_token.trim(), call).await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("nora@initech.com is not a member of org globex"),
        "{body}"
    );

    // `POST /remember` is the same write without JSON-RPC (hooks, scripts), held to the same rules.
    let note = json!({"source": "ci:build-10", "body": "build 10 of the billing service shipped"});
    let (status, body) = post(s, "/remember", &writer, note.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["scope"], "org:globex", "{body}");
    let id = body["episode_id"].as_str().unwrap().to_string();
    assert_eq!(
        source_of(s, &writer, &id).await,
        "mcp:remember_memory:key:globex/ci:ci:build-10"
    );
    let (status, body) = post(s, "/remember", &reader, note.clone()).await;
    assert_eq!(status, 403, "a reader key: {body}");
    assert!(
        body["error"].as_str().unwrap().contains("only reads"),
        "{body}"
    );
    let (status, body) = post(s, "/remember?org=globex", nora_token.trim(), note.clone()).await;
    assert_eq!(status, 403, "not a member: {body}");
    let wider = json!({"source": "ci", "body": "b", "acl": ["group:globex.exec"]});
    let (status, body) = post(s, "/remember", &writer, wider).await;
    assert_eq!(status, 400, "sharing beyond what it holds: {body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("you can't share with"),
        "{body}"
    );
    let (status, _) = post(s, "/remember", &writer, json!({"source": "ci"})).await;
    assert_eq!(status, 400, "no body");
    let res = reqwest::Client::new()
        .get(format!("{s}/remember"))
        .bearer_auth(&writer)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 405);

    // Only its author forgets a memory. Another writer, a reader key and a non-member are refused, and
    // learn nothing: someone else's episode answers as one that doesn't exist.
    let hal_note = json!({"episode_id": hal_ep});
    let (text, failed) = call_tool(s, &writer, "", "forget_memory", hal_note.clone()).await;
    assert!(
        failed && text.contains("no episode") && text.contains("remembered by key:globex/ci"),
        "{text}"
    );
    let (text, failed) = call_tool(s, &reader, "", "forget_memory", hal_note.clone()).await;
    assert!(failed, "a reader key: {text}");
    let (status, body) = post(s, "/forget", &reader, hal_note.clone()).await;
    assert_eq!(status, 403, "a reader key: {body}");
    let (status, body) = post(s, "/forget?org=globex", nora_token.trim(), hal_note.clone()).await;
    assert_eq!(status, 403, "not a member: {body}");
    let (status, body) = post(s, "/forget", &writer, hal_note.clone()).await;
    assert_eq!(status, 404, "not its author: {body}");
    assert_eq!(
        source_of(s, &writer, &hal_ep).await,
        "mcp:remember_memory:hal@globex.com:call:2026-10-14"
    );
    // Nor by remembering the same words: the copy is the copier's own episode, and forgetting it leaves
    // Hal's alone.
    let copy = json!({"source": "copy", "body": "hal heard the renewal is at risk"});
    let (status, body) = post(s, "/remember", &writer, copy).await;
    assert_eq!(status, 200, "{body}");
    let copy_ep = body["episode_id"].as_str().unwrap().to_string();
    let (status, body) = post(s, "/forget", &writer, json!({"episode_id": copy_ep})).await;
    assert_eq!(status, 200, "{body}");
    assert_ne!(copy_ep, hal_ep, "a copy is its own episode");
    assert_eq!(
        source_of(s, &writer, &hal_ep).await,
        "mcp:remember_memory:hal@globex.com:call:2026-10-14"
    );

    // Hal forgets it: no one reads it any more, Hal included.
    let (text, failed) = call_tool(
        s,
        hal_token.trim(),
        "?org=globex",
        "forget_memory",
        hal_note.clone(),
    )
    .await;
    assert!(!failed && text.contains("forgot episode"), "{text}");
    for (who, q) in [
        (&writer, ""),
        (&hal_token.trim().to_string(), "?org=globex"),
    ] {
        let (text, _) = call_tool(s, who, q, "get_episode", hal_note.clone()).await;
        assert!(text.contains("no such episode"), "{text}");
    }

    // `POST /forget` is the same, for the CI key's own note; asking twice is harmless.
    let (status, body) = post(s, "/forget", &writer, json!({"episode_id": id})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["forgotten"], id.as_str(), "{body}");
    let (text, _) = call_tool(s, &writer, "", "get_episode", json!({"episode_id": id})).await;
    assert!(text.contains("no such episode"), "{text}");
    let (status, body) = post(s, "/forget", &writer, json!({"episode_id": id})).await;
    assert_eq!(status, 200, "{body}");
    let (status, _) = post(s, "/forget", &writer, json!({})).await;
    assert_eq!(status, 400, "no episode id");
    let res = reqwest::Client::new()
        .get(format!("{s}/forget"))
        .bearer_auth(&writer)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 405);
}

/// The `apikey list` line for key `name`.
fn key_line(list: &str, name: &str) -> String {
    list.lines()
        .find(|l| l.starts_with(&format!("{name}\t")))
        .unwrap_or_else(|| panic!("no key {name} in: {list}"))
        .to_string()
}

/// `args` as `&str`s, for [`Person::ok`] and [`Person::refused`].
fn strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

#[tokio::test]
async fn an_operator_s_file_keys_move_into_the_directory_with_no_more_rights_and_show_when_last_used()
 {
    let env = start(false).await;
    let s = env.server.as_str();
    let (ops, gina, hal, ci) = (Person::new(), Person::new(), Person::new(), Person::new());
    ops.ok(&["auth", "login", "--server", s, "--api-key", ADMIN_KEY])
        .await;
    ops.ok(&["create-org", "globex", "--admin", "gina@globex.com"])
        .await;
    ops.ok(&["create-team", "sales"]).await;
    ops.ok(&["create-team", "eng"]).await;
    ops.ok(&["invite", "--email", "hal@globex.com", "--team", "sales"])
        .await;
    remember(
        &env.store,
        &Scope::team("globex", "sales").unwrap(),
        "deal:1",
        "priya",
    )
    .await;
    remember(&env.store, &Scope::org("globex").unwrap(), "deal:3", "lena").await;

    // The operator's keys file, as `memstore keys new` writes it: Hal's CI key, an admin key, a key that
    // holds groups, and someone else's key. A second server reads it at start, as servers always have.
    const HAL_KEY: &str = "msk_hal_ci_file_key_for_tests_0123456789";
    const OPS_KEY: &str = "msk_ops_file_admin_key_for_tests_0123456789";
    let hash = |k: &str| auth::hex(&sha2::Sha256::digest(k.as_bytes()));
    let rows = vec![
        json!({"id": "Hal-CI", "sha256": hash(HAL_KEY), "user": "hal@globex.com"}),
        json!({"id": "ops", "sha256": hash(OPS_KEY), "user": "svc:ops", "admin": true}),
        json!({"id": "sales_bot", "sha256": hash("msk_sales_bot"), "user": "hal@globex.com",
               "groups": ["team.sales"]}),
        json!({"id": "stranger", "sha256": hash("msk_stranger"), "user": "nina@initech.com"}),
    ];
    let file = env.dir.path().join("keys.json");
    std::fs::write(&file, Value::from(rows.clone()).to_string()).unwrap();
    let file = file.to_str().unwrap().to_string();
    let s2 = serve_with_file_keys(&env.catalog, &env.idp, false, None, &[], rows).await;
    let me = me_of(&s2, HAL_KEY).await;
    assert_eq!(me["user"], "hal@globex.com", "{me}");
    assert!(me["api_key"].is_null(), "{me}");
    let import = |extra: &[&str]| {
        let mut a = vec!["apikey", "import", "--org", "globex", "--from", &file];
        a.extend_from_slice(extra);
        a.into_iter().map(String::from).collect::<Vec<_>>()
    };

    // A file key is imported by the operator or by its own holder, never by anyone else: an import makes
    // the directory answer for the key, and revoking it stops the key. Hal, a member signed in as
    // himself (not with the key), is refused; so is Gina, globex's admin, even through the server that
    // holds the keys file. Nothing is written.
    hal.sign_in(&env, "hal@globex.com", &["join", s, "--no-browser"])
        .await;
    let hal_ci = import(&["--only", "Hal-CI", "--team", "sales"]);
    let out = hal.refused(&strs(&hal_ci)).await;
    assert!(out.contains("may not import file keys"), "{out}");
    gina.sign_in(&env, "gina@globex.com", &["join", s, "--no-browser"])
        .await;
    let gina2 = Person::new();
    gina2
        .sign_in(&env, "gina@globex.com", &["join", &s2, "--no-browser"])
        .await;
    let out = gina2.refused(&strs(&hal_ci)).await;
    assert!(
        out.contains("gina@globex.com may not import file keys"),
        "{out}"
    );
    let out = gina
        .refused(&[
            "apikey", "import", "--org", "acme", "--from", &file, "--only", "Hal-CI",
        ])
        .await;
    assert!(out.contains("may not import file keys"), "{out}");
    let events = format!("{:?}", env.store.directory_events().await.unwrap());
    assert!(!events.contains(&hash(HAL_KEY)), "{events}");

    // The operator imports the whole file: refused, since some rows can't keep what they hold, and none
    // goes in.
    let ops2 = Person::new();
    ops2.ok(&["auth", "login", "--server", &s2, "--api-key", ADMIN_KEY])
        .await;
    let out = ops2.refused(&strs(&import(&[]))).await;
    assert!(out.contains("file key ops is an admin key"), "{out}");
    assert!(gina.ok(&["apikey", "list"]).await.contains("no keys"));
    for (extra, why) in [
        (
            vec!["--only", "sales_bot"],
            "file key sales_bot holds groups (team.sales)",
        ),
        (
            vec!["--only", "stranger"],
            "acts as nina@initech.com, who is not a member of globex",
        ),
        // Hal isn't in eng: as an eng key it would read more than it does.
        (
            vec!["--only", "Hal-CI", "--team", "eng"],
            "acts as hal@globex.com, who is not a member of globex/eng",
        ),
    ] {
        let out = ops2.refused(&strs(&import(&extra))).await;
        assert!(out.contains(why), "{out}");
    }
    // Through a server that doesn't hold the file key, even the operator's import can't be checked
    // against the key: refused, so a hash read from a keys file never becomes a directory key (one that
    // would answer the real key on such a server, its requests and writes landing in another org).
    let out = ops.refused(&strs(&hal_ci)).await;
    assert!(
        out.contains("run the import against a server that has the keys file"),
        "{out}"
    );

    // A row passed off as a lesser key than the one the server holds under that hash is refused: the
    // admin key can't be taken over by importing it as Hal's.
    let gina_token = gina.ok(&["auth", "print-token"]).await;
    let forged = json!({"op": "import_keys", "org": "globex", "team": null, "role": "writer",
                        "keys": [{"id": "ops", "sha256": hash(OPS_KEY), "user": "hal@globex.com"}]});
    let (status, body) = post(&s2, "/admin", gina_token.trim(), forged).await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("not the key this server holds"),
        "{body}"
    );

    // Nor can a key be created with a hash: the server hashes the key it is sent, so only a key's
    // holder can register it. A hash passed off as the key is no key.
    let steal = json!({"op": "create_key", "org": "globex", "name": "stolen", "team": null,
                       "role": "writer", "expires_at": null, "sha256": hash(HAL_KEY)});
    let (status, body) = post(s, "/admin", gina_token.trim(), steal).await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("hash is computed by the server"),
        "{body}"
    );
    let steal = json!({"op": "create_key", "org": "globex", "name": "stolen", "team": null,
                       "role": "writer", "expires_at": null, "key": hash(HAL_KEY)});
    let (status, body) = post(s, "/admin", gina_token.trim(), steal).await;
    assert_eq!(status, 403, "{body}");
    let events = format!("{:?}", env.store.directory_events().await.unwrap());
    assert!(!events.contains(&hash(HAL_KEY)), "{events}");
    // And a server's own file key (here the admin key) can't be made a directory key by its holder.
    let reuse = json!({"op": "create_key", "org": "globex", "name": "stolen", "team": null,
                       "role": "writer", "expires_at": null, "key": OPS_KEY});
    let (status, body) = post(&s2, "/admin", gina_token.trim(), reuse).await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("already in use"),
        "{body}"
    );

    // Hal's CI job, holding the key, imports it itself, signed in with it, for sales, the team Hal is
    // in (not eng, which he isn't). The directory holds its hash only.
    ci.ok(&["auth", "login", "--server", &s2, "--api-key", HAL_KEY])
        .await;
    let out = ci
        .refused(&[
            "apikey", "import", "--self", "--org", "globex", "--team", "eng",
        ])
        .await;
    assert!(out.contains("not a member of globex/eng"), "{out}");
    let out = ci
        .ok(&[
            "apikey", "import", "--self", "--org", "globex", "--team", "sales",
        ])
        .await;
    assert!(
        out.contains(
            "import file key Hal-CI (hal@globex.com) as writer key hal_ci for globex/sales"
        ),
        "{out}"
    );
    let events = format!("{:?}", env.store.directory_events().await.unwrap());
    assert!(!events.contains(HAL_KEY), "{events}");
    // From now on the key is the directory's: as a service key it manages nothing, not even this.
    let out = ci
        .refused(&[
            "apikey", "import", "--self", "--org", "globex", "--team", "sales",
        ])
        .await;
    assert!(out.contains("is a service key"), "{out}");
    gina.ok(&["apikey", "create", "--name", "unused"]).await;

    // The same key works on the server whose file still lists it, now as the directory's key: its team
    // only, and nothing it couldn't do before.
    let t = Instant::now();
    let me = loop {
        let me = me_of(&s2, HAL_KEY).await;
        if me["user"] == "key:globex/hal_ci" || t.elapsed() > Duration::from_secs(15) {
            break me;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(me["user"], "key:globex/hal_ci", "{me}");
    assert_eq!(me["scope"], "team:globex/sales", "{me}");
    assert_eq!(me["admin"], false, "{me}");
    ci.ok(&["auth", "login", "--server", &s2, "--api-key", HAL_KEY])
        .await;
    let found = ci.search_until("deal owner", "priya").await;
    assert!(
        found.contains("priya") && !found.contains("lena"),
        "{found}"
    );
    ci.ok(&["config", "set", "org", "globex"]).await;
    let out = ci.refused(&["remote", "search", "deal"]).await;
    assert!(out.contains("reads team globex/sales only"), "{out}");
    ci.ok(&["use", "acme"]).await;
    let out = ci.refused(&["remote", "search", "deal"]).await;
    assert!(out.contains("not a member of org acme"), "{out}");
    let out = ci.refused(&["create-team", "ci_team"]).await;
    assert!(out.contains("is a service key"), "{out}");
    // The admin file key stays the file's, and still an admin.
    assert_eq!(me_of(&s2, OPS_KEY).await["admin"], true);

    // Used, the key shows when; the key nobody used shows never. Gina asks the other server, which
    // reads what the first one recorded.
    let t = Instant::now();
    let list = loop {
        let list = gina.ok(&["apikey", "list"]).await;
        if !key_line(&list, "hal_ci").contains("last used never")
            || t.elapsed() > Duration::from_secs(15)
        {
            break list;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let year = chrono::Utc::now().format("%Y-").to_string();
    assert!(
        key_line(&list, "hal_ci").contains(&format!("last used {year}")),
        "{list}"
    );
    assert!(
        key_line(&list, "unused").ends_with("last used never"),
        "{list}"
    );

    // Revoked in the directory, the key is refused, though the server's keys file still lists it.
    gina.ok(&["apikey", "revoke", "hal_ci"]).await;
    let t = Instant::now();
    let status = loop {
        let status = reqwest::Client::new()
            .get(format!("{s2}/me"))
            .bearer_auth(HAL_KEY)
            .send()
            .await
            .unwrap()
            .status();
        if status == 401 || t.elapsed() > Duration::from_secs(15) {
            break status;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(status, 401);
    // And it stays revoked: no server, not even one without the keys file, takes it as a new key, even
    // from its holder, which would bring the file key back.
    let revive = json!({"op": "create_key", "org": "globex", "name": "revived", "team": null,
                        "role": "writer", "expires_at": null, "key": HAL_KEY});
    let (status, body) = post(s, "/admin", gina_token.trim(), revive).await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("was revoked"),
        "{body}"
    );
    assert_eq!(
        reqwest::Client::new()
            .get(format!("{s2}/me"))
            .bearer_auth(HAL_KEY)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
}
