//! Multi-tenant sign-in through the platform's Auth0 tenant, end to end through the real binary: `memstore
//! serve` takes ID tokens from one Auth0 issuer (`MEMSTORE_AUTH0_ISSUER`, a stand-in here: discovery and
//! its signing key, in this process), each for the org bound to the Auth0 Organization the token names
//! (`org_id`), and only for a person the directory says is a member there. Members of the operators'
//! Organization manage orgs and nothing else. Each caller who must be refused is: another Organization's
//! token, an unverified email, another client, another issuer, a non-member, an org that requires its own
//! provider, an org admin or a plain member binding orgs, an operator outside org management, and the
//! server's own provider's token carrying the operators' `org_id`. With the tenant unset, its tokens are
//! nobody's and nothing else changes.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use memstore::auth;
use serde_json::{Value, json};
use sha2::Digest;

const ADMIN_KEY: &str = "msk_platform_admin_for_auth0_orgs";
/// The memstore application's client id in the Auth0 tenant.
const AUTH0_CLIENT: &str = "auth0-memstore-app";
/// The server's own provider's client (the CLI's).
const CLI_CLIENT: &str = "memstore-cli";
const OPERATORS: &str = "org_OPS";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// An ID token for `email` signed with the stand-in providers' key: issued by `iss` to the Auth0 client,
/// verified, with `extra` over that (a null removes a claim).
fn token(iss: &str, email: &str, extra: Value) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = json!({"iss": iss, "aud": AUTH0_CLIENT, "sub": format!("auth0|{email}"),
                            "email": email, "email_verified": true, "iat": now, "exp": now + 3600});
    for (k, v) in extra.as_object().unwrap() {
        match v {
            Value::Null => claims.as_object_mut().unwrap().remove(k),
            v => claims.as_object_mut().unwrap().insert(k.clone(), v.clone()),
        };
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

/// An identity provider's public side (OpenID discovery and its signing key), in this process; the
/// servers, other processes, read it over HTTP. Its issuer, with no trailing slash.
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
                            let bearer = req
                                .headers()
                                .get("authorization")
                                .and_then(|h| h.to_str().ok())
                                .and_then(|h| h.strip_prefix("Bearer "))
                                .unwrap_or_default()
                                .to_string();
                            let body = match req.uri().path() {
                                "/.well-known/openid-configuration" => json!({
                                    "issuer": format!("{iss}/"), "authorization_endpoint": format!("{iss}/authorize"),
                                    "token_endpoint": format!("{iss}/oauth/token"), "jwks_uri": format!("{iss}/.well-known/jwks.json"),
                                }),
                                "/.well-known/jwks.json" => {
                                    json!({"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256",
                                    "n": include_str!("../fixtures/idp_key.n").trim(), "e": "AQAB"}]})
                                }
                                // Who holds an access token: the stand-in reads it off the token's
                                // subject (`auth0|<email>`); one for `unverified…` isn't vouched for.
                                "/userinfo" => {
                                    let sub =
                                        jsonwebtoken::dangerous::insecure_decode::<Value>(&bearer)
                                            .map(|t| {
                                                t.claims["sub"]
                                                    .as_str()
                                                    .unwrap_or_default()
                                                    .to_string()
                                            })
                                            .unwrap_or_default();
                                    let email =
                                        sub.split_once('|').map_or("", |(_, e)| e).to_string();
                                    json!({"sub": sub, "email": email,
                                           "email_verified": !email.starts_with("unverified")})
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

/// The `memstore` binary with nothing from the developer's environment but a local catalog in `dir`,
/// token identity, the operator's admin key, and `env`.
fn memstore(dir: &std::path::Path, env: &[(&str, &str)]) -> Command {
    let keys = json!([{"id": "platform", "user": "svc:platform", "admin": true,
                       "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes()))}]);
    let keys_file = dir.join("keys.json");
    std::fs::write(&keys_file, keys.to_string()).unwrap();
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
    cmd
}

/// `memstore serve` as a process of its own; killed when dropped.
struct Serve {
    child: Child,
    url: String,
    log: std::path::PathBuf,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn serve(dir: &std::path::Path, env: &[(&str, &str)]) -> Serve {
    let port = free_port();
    let log = dir.join(format!("serve-{port}.log"));
    let child = memstore(dir, env)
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

/// `memstore serve` refusing to start: what it said.
fn serve_refuses(dir: &std::path::Path, env: &[(&str, &str)]) -> String {
    let out = memstore(dir, env)
        .args(["serve", "org", &free_port().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap();
    assert!(!out.status.success(), "memstore serve started with {env:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

/// A POST to `path` with `bearer`: the status and the answer.
async fn post(s: &Serve, path: &str, bearer: &str, body: &Value) -> (u16, Value) {
    let r = CLIENT
        .post(format!("{}{path}", s.url))
        .bearer_auth(bearer)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(json!(text)))
}

/// `/admin` as `bearer`.
async fn admin_as(s: &Serve, bearer: &str, req: Value) -> (u16, Value) {
    post(s, "/admin", bearer, &req).await
}

/// `/admin` with the operator's admin key; must succeed.
async fn admin(s: &Serve, req: Value) -> Value {
    let (status, body) = admin_as(s, ADMIN_KEY, req.clone()).await;
    assert_eq!(status, 200, "{req}: {body}");
    body
}

/// `/me` as `bearer`, with `org` selected.
async fn me(s: &Serve, bearer: &str, org: &str) -> (u16, Value) {
    let r = CLIENT
        .get(format!("{}/me?org={org}", s.url))
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// The status of a read of `org`'s memory (its facts) as `bearer`.
async fn reads(s: &Serve, bearer: &str, org: &str) -> u16 {
    let q = json!({"data": [[0, {"find": "facts", "time": "all", "limit": 5}]]});
    post(s, &format!("/query?org={org}"), bearer, &q).await.0
}

/// An MCP client (Claude's connector) registers its own client with the tenant and asks for an access token
/// for this deployment (`<public url>/mcp`, what the protected-resource metadata names). Such a token
/// carries no email, so the server asks the tenant's userinfo endpoint who holds it; the person then counts
/// as the directory's member, like the CLI's ID token would. Another resource's token, and one whose
/// holder the tenant doesn't vouch for, are refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_clients_access_token_for_this_deployment_signs_in_through_the_tenants_userinfo() {
    let dir = tempfile::tempdir().unwrap();
    let auth0 = start_idp().await;
    let auth0_iss = format!("{auth0}/");
    let env = [
        ("MEMSTORE_AUTH0_ISSUER", auth0_iss.as_str()),
        ("MEMSTORE_AUTH0_CLIENT_IDS", AUTH0_CLIENT),
        ("MEMSTORE_PUBLIC_URL", "https://memstore.test"),
    ];
    let s = &serve(dir.path(), &env).await;
    // acme is bound to Auth0 Organization org_A, as a customer org is; alice and bob are its members.
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com", "auth0_org": "org_A"}),
    )
    .await;
    admin(
        s,
        json!({"op": "add_member", "org": "acme", "user": "bob@acme.com", "role": "member"}),
    )
    .await;
    // An access token: issued to a client the server never heard of, for this deployment, naming no
    // Organization and no email; its holder signed in through `connection`.
    let access = |connection: &str, email: &str, resource: &str| {
        token(
            &auth0_iss,
            email,
            json!({"aud": [resource, format!("{auth0_iss}userinfo")], "azp": "dcr-client-7",
                   "sub": format!("{connection}|{email}"), "scope": "openid email offline_access",
                   "email": null, "email_verified": null}),
        )
    };
    let alice = access("auth0", "alice@acme.com", "https://memstore.test/mcp");
    let (status, m) = me(s, &alice, "acme").await;
    assert_eq!(status, 200);
    assert_eq!(reads(s, &alice, "acme").await, 200, "{m}");
    assert_eq!(m["user"], "alice@acme.com", "{m}");
    assert_eq!(m["scope"], "org:acme", "{m}");
    // Refused outright: a token for another deployment, a holder the tenant doesn't vouch for.
    for (what, t) in [
        (
            "other resource",
            access("auth0", "alice@acme.com", "https://other.test/mcp"),
        ),
        (
            "unverified holder",
            access("auth0", "unverified@acme.com", "https://memstore.test/mcp"),
        ),
    ] {
        assert_eq!(reads(s, &t, "acme").await, 401, "{what}");
    }
    // Signed in, reaching nothing: a non-member, and a member who came through an enterprise connection
    // (the customer's, which asserts any email it likes) with no Organization named.
    for (what, t) in [
        (
            "non-member",
            access("auth0", "mallory@evil.com", "https://memstore.test/mcp"),
        ),
        (
            "enterprise connection",
            access("samlp", "bob@acme.com", "https://memstore.test/mcp"),
        ),
    ] {
        assert_eq!(reads(s, &t, "acme").await, 403, "{what}");
    }
    // The CLI's ID token, naming the Organization, signs in as before.
    let id = token(&auth0_iss, "alice@acme.com", json!({"org_id": "org_A"}));
    assert_eq!(reads(s, &id, "acme").await, 200);
    // A third-party client's token gets no OIDC scopes from Auth0 (userinfo refuses it); the tenant's
    // post-login Action stamps the holder's email on it instead, and that signs in the same way.
    let stamped = |email: &str, verified: bool| {
        token(
            &auth0_iss,
            email,
            json!({"aud": "https://memstore.test/mcp", "azp": "tpc_claude", "scope": "offline_access",
                   "sub": format!("google-oauth2|{email}"), "email": null, "email_verified": null,
                   "https://memstore/email": email, "https://memstore/email_verified": verified}),
        )
    };
    let (status, m) = me(s, &stamped("bob@acme.com", true), "acme").await;
    assert_eq!(status, 200, "{m}");
    assert_eq!(m["user"], "bob@acme.com", "{m}");
    assert_eq!(reads(s, &stamped("bob@acme.com", false), "acme").await, 401);
    assert_eq!(
        reads(s, &stamped("mallory@evil.com", true), "acme").await,
        403
    );
}

// Multi-threaded: `serve_refuses` waits on its process, and the stand-in providers answer it meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn auth0_tokens_count_in_the_org_bound_to_their_organization_and_operators_manage_orgs() {
    let dir = tempfile::tempdir().unwrap();
    let auth0 = start_idp().await;
    let own = start_idp().await;
    // Auth0 names its issuer with a trailing slash, in its tokens too.
    let auth0_iss = format!("{auth0}/");
    let env = [
        ("MEMSTORE_OIDC_ISSUER", own.as_str()),
        ("MEMSTORE_OIDC_AUDIENCE", CLI_CLIENT),
        ("MEMSTORE_AUTH0_ISSUER", auth0_iss.as_str()),
        ("MEMSTORE_AUTH0_CLIENT_IDS", AUTH0_CLIENT),
        ("MEMSTORE_AUTH0_OPERATORS_ORG", OPERATORS),
    ];
    let s = &serve(dir.path(), &env).await;

    // acme is Auth0 organization org_A, beta org_B; alice belongs to both, carol to acme.
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com", "auth0_org": "org_A"}),
    )
    .await;
    admin(s, json!({"op": "create_org", "org": "beta"})).await;
    admin(
        s,
        json!({"op": "set_auth0_org", "org": "beta", "auth0_org": "org_B"}),
    )
    .await;
    for (org, user) in [("beta", "alice@acme.com"), ("acme", "carol@acme.com")] {
        admin(
            s,
            json!({"op": "add_member", "org": org, "user": user, "role": "member"}),
        )
        .await;
    }
    let shown = admin(s, json!({"op": "show", "org": "acme"})).await;
    assert_eq!(shown["view"]["auth0_org"], "org_A", "{shown}");

    // Alice's org_A token reads acme, and nothing of beta, though she is beta's member too.
    let alice_a = token(&auth0_iss, "alice@acme.com", json!({"org_id": "org_A"}));
    assert_eq!(reads(s, &alice_a, "acme").await, 200);
    let (status, m) = me(s, &alice_a, "acme").await;
    assert_eq!(status, 200);
    assert_eq!(m["scope"], "org:acme", "{m}");
    assert_eq!(m["admin"], false, "{m}");
    assert!(m["memberships"].get("beta").is_none(), "{m}");
    assert_eq!(reads(s, &alice_a, "beta").await, 403);
    // Her org_B token reads beta, not acme.
    let alice_b = token(&auth0_iss, "alice@acme.com", json!({"org_id": "org_B"}));
    assert_eq!(reads(s, &alice_b, "beta").await, 200);
    assert_eq!(reads(s, &alice_b, "acme").await, 403);
    // An Organization no org is bound to, or none at all: signed in, bound to nothing.
    for t in [
        token(
            &auth0_iss,
            "alice@acme.com",
            json!({"org_id": "org_Nobody"}),
        ),
        token(&auth0_iss, "alice@acme.com", json!({})),
    ] {
        let (status, m) = me(s, &t, "acme").await;
        assert_eq!(status, 200);
        assert!(m["scope"].is_null(), "{m}");
        assert_eq!(m["memberships"], json!({}), "{m}");
        assert_eq!(m["admin"], false, "{m}");
        assert_eq!(reads(s, &t, "acme").await, 403);
    }
    // Refused outright: an email not said to be verified, another client, another issuer.
    for (what, t) in [
        (
            "unverified",
            token(
                &auth0_iss,
                "alice@acme.com",
                json!({"org_id": "org_A", "email_verified": false}),
            ),
        ),
        (
            "no email_verified",
            token(
                &auth0_iss,
                "alice@acme.com",
                json!({"org_id": "org_A", "email_verified": null}),
            ),
        ),
        (
            "other client",
            token(
                &auth0_iss,
                "alice@acme.com",
                json!({"org_id": "org_A", "aud": "another-app"}),
            ),
        ),
        (
            "other issuer",
            token(
                "https://evil.example/",
                "alice@acme.com",
                json!({"org_id": "org_A"}),
            ),
        ),
    ] {
        assert_eq!(reads(s, &t, "acme").await, 401, "{what}");
        assert_eq!(me(s, &t, "acme").await.0, 401, "{what}");
    }
    // Bob is no member of acme: its Organization doesn't make him one, nor does acme's email domain
    // (which admits him through the server's own provider).
    admin(
        s,
        json!({"op": "add_domain", "org": "acme", "domain": "acme.com"}),
    )
    .await;
    let bob_a = token(&auth0_iss, "bob@acme.com", json!({"org_id": "org_A"}));
    assert_eq!(reads(s, &bob_a, "acme").await, 403);
    let bob_own = token(&own, "bob@acme.com", json!({"aud": CLI_CLIENT}));
    assert_eq!(reads(s, &bob_own, "acme").await, 200);
    admin(
        s,
        json!({"op": "remove_domain", "org": "acme", "domain": "acme.com"}),
    )
    .await;

    // An org that requires its own provider takes no Auth0 sign-in, and can't name the tenant as its own.
    let (status, body) = admin_as(
        s,
        ADMIN_KEY,
        json!({"op": "set_provider", "org": "beta", "provider": {"kind": "oidc", "issuer": auth0,
               "client_ids": ["beta-app"], "required": false}}),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    admin(
        s,
        json!({"op": "set_provider", "org": "acme", "provider": {"kind": "oidc", "issuer": own,
               "client_ids": ["acme-own"], "required": true}}),
    )
    .await;
    assert_eq!(reads(s, &alice_a, "acme").await, 403);
    admin(s, json!({"op": "remove_provider", "org": "acme"})).await;
    assert_eq!(reads(s, &alice_a, "acme").await, 200);

    // Her own memory (`scope=mine`): an Auth0 sign-in to an org she belongs to has one. Refused: a sign-in
    // through an org's own provider (it vouches for its members only, and could name anyone), an Auth0
    // sign-in bound to no org, and an operator.
    let mine = |bearer: String| async move {
        let q = json!({"data": [[0, {"find": "facts", "time": "all", "limit": 5}]]});
        post(s, "/query?scope=mine", &bearer, &q).await
    };
    let (status, body) = mine(alice_a.clone()).await;
    assert_eq!(status, 200, "{body}");
    let theirs = start_idp().await;
    admin(
        s,
        json!({"op": "set_provider", "org": "acme", "provider": {"kind": "oidc", "issuer": theirs,
               "client_ids": ["acme-own"], "required": false}}),
    )
    .await;
    let via_acme = token(&theirs, "carol@acme.com", json!({"aud": "acme-own"}));
    assert_eq!(reads(s, &via_acme, "acme").await, 200);
    // Through an Organization's enterprise connection (the customer's SAML or OIDC, which asserts any email it
    // likes), alice reads acme as its member, and has no own memory: it vouches for her in acme only.
    let via_saml = token(
        &auth0_iss,
        "alice@acme.com",
        json!({"org_id": "org_A", "sub": "samlp|acme-okta|alice"}),
    );
    assert_eq!(reads(s, &via_saml, "acme").await, 200);
    for (what, t) in [
        ("an enterprise connection", via_saml),
        ("an org's own provider", via_acme),
        (
            "bound to no org",
            token(
                &auth0_iss,
                "alice@acme.com",
                json!({"org_id": "org_Nobody"}),
            ),
        ),
        (
            "an operator",
            token(&auth0_iss, "olga@example.com", json!({"org_id": OPERATORS})),
        ),
    ] {
        let (status, body) = mine(t).await;
        assert_ne!(status, 200, "{what}: {body}");
        assert!(body.to_string().contains("scope=mine"), "{what}: {body}");
    }
    admin(s, json!({"op": "remove_provider", "org": "acme"})).await;

    // An operator: `/me` says admin, and they manage orgs.
    let op = token(&auth0_iss, "olga@example.com", json!({"org_id": OPERATORS}));
    let (status, m) = me(s, &op, "acme").await;
    assert_eq!(status, 200);
    assert_eq!(m["admin"], true, "{m}");
    for req in [
        json!({"op": "create_org", "org": "gamma", "admin": "gina@gamma.com", "auth0_org": "org_G"}),
        json!({"op": "set_auth0_org", "org": "gamma", "auth0_org": "org_G2"}),
        json!({"op": "add_member", "org": "gamma", "user": "gus@gamma.com", "role": "admin"}),
        json!({"op": "invite", "org": "gamma", "members": [{"user": "gail@gamma.com"}]}),
        json!({"op": "remove_member", "org": "gamma", "user": "gus@gamma.com"}),
        json!({"op": "add_member", "org": "acme", "user": "dave@acme.com", "role": "admin"}),
    ] {
        let (status, body) = admin_as(s, &op, req.clone()).await;
        assert_eq!(status, 200, "operator {req}: {body}");
    }
    let (status, list) = admin_as(s, &op, json!({"op": "show"})).await;
    assert_eq!(status, 200);
    for org in ["acme", "beta", "gamma"] {
        assert!(
            list["view"].as_array().unwrap().contains(&json!(org)),
            "{list}"
        );
    }
    let (_, gamma) = admin_as(s, &op, json!({"op": "show", "org": "gamma"})).await;
    assert_eq!(gamma["view"]["auth0_org"], "org_G2", "{gamma}");
    assert_eq!(
        gamma["view"]["members"]["gina@gamma.com"], "admin",
        "{gamma}"
    );
    // The operator mints the new org's ingest key, as the control plane's create-org does, and it feeds
    // gamma; any other role is refused, and only an ingest key is theirs to revoke.
    let feed = format!("msk_{}", uuid::Uuid::new_v4().simple());
    let mint = |name: &str, role: &str, key: &str| {
        json!({"op": "create_key", "org": "gamma", "name": name, "team": null, "role": role,
               "expires_at": null, "key": key})
    };
    let (status, body) = admin_as(s, &op, mint("control_plane_ingest", "ingest", &feed)).await;
    assert_eq!(status, 200, "{body}");
    let episode = json!({"episodes": [{"source": "note:crm:gamma", "occurred_at": 1_760_000_000_000_000i64,
                                       "acl": ["group:gamma.all"], "body": "gamma's first note"}]});
    let (status, body) = post(s, "/ingest", &feed, &episode).await;
    assert_eq!(status, 200, "{body}");
    for role in ["reader", "writer", "admin"] {
        let key = format!("msk_{}", uuid::Uuid::new_v4().simple());
        let (status, body) = admin_as(s, &op, mint(&format!("k_{role}"), role, &key)).await;
        assert!(
            status == 403 || status == 400,
            "operator {role} key: {status} {body}"
        );
    }
    admin(
        s,
        json!({"op": "create_key", "org": "gamma", "name": "dash", "role": "reader",
               "key": format!("msk_{}", uuid::Uuid::new_v4().simple())}),
    )
    .await;
    let (status, body) = admin_as(
        s,
        &op,
        json!({"op": "revoke_key", "org": "gamma", "name": "dash"}),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    // Nor may a non-operator mint one: gamma's plain member.
    let gail = token(&auth0_iss, "gail@gamma.com", json!({"org_id": "org_G2"}));
    let key = format!("msk_{}", uuid::Uuid::new_v4().simple());
    let (status, body) = admin_as(s, &gail, mint("gail_feed", "ingest", &key)).await;
    assert_eq!(status, 403, "{body}");
    let (status, body) = admin_as(
        s,
        &op,
        json!({"op": "revoke_key", "org": "gamma", "name": "control_plane_ingest"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(post(s, "/ingest", &feed, &episode).await.0, 401);
    // Gina signs in to gamma through its new Organization; the old one is no longer gamma's.
    let gina = token(&auth0_iss, "gina@gamma.com", json!({"org_id": "org_G2"}));
    assert_eq!(reads(s, &gina, "gamma").await, 200);
    let gina_old = token(&auth0_iss, "gina@gamma.com", json!({"org_id": "org_G"}));
    assert_eq!(reads(s, &gina_old, "gamma").await, 403);
    // Nothing else an admin key may do is the operator's, and they read no org's memory.
    for req in [
        json!({"op": "delete_org", "org": "beta", "confirm": "beta"}),
        json!({"op": "create_team", "org": "acme", "team": "sales"}),
        json!({"op": "create_key", "org": "acme", "name": "ci",
               "key": format!("msk_{}", uuid::Uuid::new_v4().simple())}),
        json!({"op": "set_provider", "org": "gamma", "provider": {"kind": "oidc", "issuer": own,
               "client_ids": ["gamma-own"]}}),
        json!({"op": "set_profile", "org": "acme", "profile": {"description": "x"}}),
        json!({"op": "sync", "org": "acme", "members": []}),
        json!({"op": "snapshot"}),
        json!({"op": "check_directory"}),
        json!({"op": "audit", "operator": true}),
        json!({"op": "audit", "org": "acme"}),
        json!({"op": "set_schema", "org": "acme", "schema": "sales"}),
        json!({"op": "forget_user", "org": "acme", "user": "carol@acme.com"}),
        json!({"op": "export_org", "org": "acme"}),
    ] {
        let (status, body) = admin_as(s, &op, req.clone()).await;
        assert_eq!(status, 403, "operator {req}: {body}");
    }
    assert_eq!(reads(s, &op, "acme").await, 403);
    // One Auth0 Organization is one org's, and the operators' is no org's.
    for req in [
        json!({"op": "set_auth0_org", "org": "gamma", "auth0_org": "org_A"}),
        json!({"op": "create_org", "org": "delta", "auth0_org": "org_B"}),
        json!({"op": "set_auth0_org", "org": "gamma", "auth0_org": OPERATORS}),
        json!({"op": "set_auth0_org", "org": "gamma", "auth0_org": "not-an-org-id"}),
        json!({"op": "set_auth0_org", "org": "gamma"}),
    ] {
        for bearer in [op.as_str(), ADMIN_KEY] {
            let (status, body) = admin_as(s, bearer, req.clone()).await;
            assert!(status == 403 || status == 400, "{req}: {status} {body}");
        }
    }
    let (_, gamma) = admin_as(s, &op, json!({"op": "show", "org": "gamma"})).await;
    assert_eq!(gamma["view"]["auth0_org"], "org_G2", "{gamma}");
    assert_eq!(reads(s, &alice_a, "acme").await, 200);

    // Org admins and plain members don't bind orgs or create them; neither does the server's own
    // provider's token carrying the operators' Organization.
    let carol = token(&auth0_iss, "carol@acme.com", json!({"org_id": "org_A"}));
    let own_op = token(
        &own,
        "olga@example.com",
        json!({"aud": CLI_CLIENT, "org_id": OPERATORS}),
    );
    let (status, m) = me(s, &own_op, "acme").await;
    assert_eq!(status, 200, "{m}");
    assert_eq!(m["admin"], false, "{m}");
    for (who, bearer, org) in [
        ("acme's admin", &alice_a, "acme"),
        ("gamma's admin", &gina, "gamma"),
        ("a member", &carol, "acme"),
        ("the server's provider", &own_op, "acme"),
    ] {
        for req in [
            json!({"op": "set_auth0_org", "org": org, "auth0_org": "org_Z"}),
            json!({"op": "set_auth0_org", "org": org, "auth0_org": null}),
            json!({"op": "create_org", "org": "epsilon", "auth0_org": "org_E"}),
        ] {
            let (status, body) = admin_as(s, bearer, req.clone()).await;
            assert_eq!(status, 403, "{who} {req}: {body}");
        }
    }
    // The org admin still administers their own org through Auth0.
    let (status, body) = admin_as(
        s,
        &alice_a,
        json!({"op": "create_team", "org": "acme", "team": "sales"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // Unbound, acme takes no Auth0 sign-in.
    admin(
        s,
        json!({"op": "set_auth0_org", "org": "acme", "auth0_org": null}),
    )
    .await;
    assert_eq!(reads(s, &alice_a, "acme").await, 403);

    // The tenant's settings are checked at start: client ids without an issuer, or the tenant as the
    // server's own sign-in too (whatever its client), are refused.
    let err = serve_refuses(dir.path(), &[("MEMSTORE_AUTH0_CLIENT_IDS", AUTH0_CLIENT)]);
    assert!(err.contains("MEMSTORE_AUTH0_ISSUER"), "{err}");
    let err = serve_refuses(
        dir.path(),
        &[
            ("MEMSTORE_OIDC_ISSUER", auth0.as_str()),
            ("MEMSTORE_OIDC_AUDIENCE", CLI_CLIENT),
            ("MEMSTORE_AUTH0_ISSUER", auth0_iss.as_str()),
            ("MEMSTORE_AUTH0_CLIENT_IDS", AUTH0_CLIENT),
        ],
    );
    assert!(
        err.contains("MEMSTORE_OIDC_ISSUER is the Auth0 tenant"),
        "{err}"
    );
}

// A sign-in for no Organization learns where its person belongs (`auth0_orgs`), and still reads nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_for_no_organization_learns_where_it_belongs_and_reaches_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let auth0 = start_idp().await;
    let own = start_idp().await;
    let auth0_iss = format!("{auth0}/");
    let env = [
        ("MEMSTORE_OIDC_ISSUER", own.as_str()),
        ("MEMSTORE_OIDC_AUDIENCE", CLI_CLIENT),
        ("MEMSTORE_AUTH0_ISSUER", auth0_iss.as_str()),
        ("MEMSTORE_AUTH0_CLIENT_IDS", AUTH0_CLIENT),
        ("MEMSTORE_AUTH0_OPERATORS_ORG", OPERATORS),
    ];
    let s = &serve(dir.path(), &env).await;
    // alice is in acme (org_A) and beta (org_B), and was in gamma (org_G) until removed; delta has no
    // Auth0 Organization; epsilon (org_E) admits acme.com by domain only.
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com", "auth0_org": "org_A"}),
    )
    .await;
    for (org, id) in [
        ("beta", Some("org_B")),
        ("gamma", Some("org_G")),
        ("delta", None),
        ("epsilon", Some("org_E")),
    ] {
        admin(s, json!({"op": "create_org", "org": org})).await;
        if let Some(id) = id {
            admin(
                s,
                json!({"op": "set_auth0_org", "org": org, "auth0_org": id}),
            )
            .await;
        }
    }
    for org in ["beta", "gamma", "delta"] {
        admin(
            s,
            json!({"op": "add_member", "org": org, "user": "alice@acme.com", "role": "member"}),
        )
        .await;
    }
    admin(
        s,
        json!({"op": "remove_member", "org": "gamma", "user": "alice@acme.com"}),
    )
    .await;
    admin(
        s,
        json!({"op": "add_domain", "org": "epsilon", "domain": "acme.com"}),
    )
    .await;

    let none = token(&auth0_iss, "alice@acme.com", json!({}));
    let (status, m) = me(s, &none, "acme").await;
    assert_eq!(status, 200);
    assert_eq!(
        m["auth0_orgs"],
        json!([{"org": "acme", "auth0_org": "org_A"}, {"org": "beta", "auth0_org": "org_B"}]),
        "{m}"
    );
    // It grants nothing.
    assert_eq!(m["memberships"], json!({}), "{m}");
    assert!(m["scope"].is_null(), "{m}");
    assert_eq!(reads(s, &none, "acme").await, 403);

    // Named only to a sign-in for no Organization through the tenant's own connections.
    for (what, t) in [
        (
            "an Organization's sign-in",
            token(&auth0_iss, "alice@acme.com", json!({"org_id": "org_A"})),
        ),
        (
            "an enterprise connection, which vouches for no email",
            token(
                &auth0_iss,
                "alice@acme.com",
                json!({"sub": "oidc|acme-okta|alice"}),
            ),
        ),
        (
            "an operator",
            token(&auth0_iss, "alice@acme.com", json!({"org_id": OPERATORS})),
        ),
    ] {
        let (_, m) = me(s, &t, "acme").await;
        assert_eq!(m["auth0_orgs"], json!([]), "{what}: {m}");
    }
    // Someone in no org belongs nowhere.
    let (_, m) = me(s, &token(&auth0_iss, "mallory@acme.com", json!({})), "acme").await;
    assert_eq!(m["auth0_orgs"], json!([]), "{m}");
}

#[tokio::test]
async fn with_the_tenant_unset_its_tokens_are_nobodys_and_nothing_else_changes() {
    let dir = tempfile::tempdir().unwrap();
    let auth0 = start_idp().await;
    let own = start_idp().await;
    let auth0_iss = format!("{auth0}/");
    let s = &serve(
        dir.path(),
        &[
            ("MEMSTORE_OIDC_ISSUER", own.as_str()),
            ("MEMSTORE_OIDC_AUDIENCE", CLI_CLIENT),
        ],
    )
    .await;
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com", "auth0_org": "org_A"}),
    )
    .await;
    for t in [
        token(&auth0_iss, "alice@acme.com", json!({"org_id": "org_A"})),
        token(&auth0_iss, "olga@example.com", json!({"org_id": OPERATORS})),
    ] {
        assert_eq!(me(s, &t, "acme").await.0, 401);
        assert_eq!(reads(s, &t, "acme").await, 401);
        assert_eq!(
            admin_as(s, &t, json!({"op": "create_org", "org": "x"}))
                .await
                .0,
            401
        );
    }
    // The server's own provider and the admin key work as before.
    let alice = token(&own, "alice@acme.com", json!({"aud": CLI_CLIENT}));
    assert_eq!(reads(s, &alice, "acme").await, 200);
    let (status, m) = me(s, &alice, "acme").await;
    assert_eq!(status, 200);
    assert_eq!(
        (m["scope"].clone(), m["admin"].clone()),
        (json!("org:acme"), json!(false))
    );
    let shown = admin(s, json!({"op": "show", "org": "acme"})).await;
    assert_eq!(shown["view"]["auth0_org"], "org_A", "{shown}");
}
