//! `/ingest` on a multi-org deployment, end to end: a real `memstore serve` over HTTP on a local catalog, every
//! caller selecting an org (`MEMSTORE_DIRECTORY=required`), two orgs (`acme`, with team `a1`, and `globex`) and
//! a workspace with an episode cap (`trial`). A control plane's connector holds each org's own `ingest` key.
//!
//! The rule (README, `/ingest`): an org's `ingest` key writes into its own org's memory (a team's key into
//! its team's), and nowhere else: not another org it selects, not its org from a team key, not the served
//! scope a `?scope=` names. A writer key (an agent's, which must not pose as a connector's source), a reader
//! key, a person and an unknown key are refused, and an ingest key still reads nothing. The operator's admin
//! key writes into the org or team it selects, else the served scope. Episode ACLs stay as sent, inside the org's memory: naming another org's member there lets them
//! read nothing. The workspace's episode cap holds for its key's ingests.

use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

pub(crate) const CLIENT_ID: &str = "memstore-cli";
const ADMIN_KEY: &str = "msk_platform_admin_for_ingest_keys";

/// A person's ID token from the stand-in identity provider (as `tests/it/isolation.rs` mints them).
pub(crate) fn id_token(issuer: &str, user: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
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
pub(crate) async fn start_idp() -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let issuer = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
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

static CLIENT: std::sync::LazyLock<reqwest::Client> =
    std::sync::LazyLock::new(reqwest::Client::new);

/// A POST to `url` with `bearer` and these headers: the status and the answer.
pub(crate) async fn post(
    url: &str,
    bearer: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, Value) {
    let mut r = CLIENT.post(url).bearer_auth(bearer).body(body.to_string());
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or_default())
}

/// One episode as a connector sends it.
pub(crate) fn batch(source: &str, body: &str, acl: &[&str]) -> Value {
    json!({"episodes": [{"source": source, "occurred_at": 1_760_000_000_000_000i64, "acl": acl, "body": body}]})
}

/// The scopes among `scopes` that hold episode `id` committed on main, read from the catalog itself.
async fn holders(
    catalog: &std::sync::Arc<dyn iceberg::Catalog>,
    scopes: &[Scope],
    id: &str,
) -> Vec<String> {
    let store = Store::new(catalog.clone());
    let mut out = vec![];
    for s in scopes {
        if store
            .episode_times(s, &[id.to_string()])
            .await
            .is_ok_and(|t| t.contains_key(id))
        {
            out.push(s.to_string());
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn an_orgs_ingest_key_writes_into_its_own_org_and_nowhere_else() {
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    Store::new(catalog.clone())
        .ensure_scope(&Scope::Org)
        .await
        .unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
                .await
                .unwrap(),
        );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            listener: Some(listener),
            catalog: Some(catalog.clone()),
            token_auth: Some(auth),
            directory_only: true,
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
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
        json!({"op": "invite", "org": "globex", "members": [{"user": "erin@globex.com"}]}),
        json!({"op": "create_workspace", "org": "trial", "spec": {"limits": {"max_episodes": 2}}}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let key = async |org: &str, name: &str, team: Option<&str>, role: &str| {
        let k = format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
        let change = json!({"op": "create_key", "org": org, "name": name, "team": team, "role": role, "key": k});
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
        k
    };
    let a_ingest = key("acme", "feed", None, "ingest").await;
    let a_writer = key("acme", "bot", None, "writer").await;
    let a_reader = key("acme", "dash", None, "reader").await;
    let a1_ingest = key("acme", "a1feed", Some("a1"), "ingest").await;
    let b_ingest = key("globex", "feed", None, "ingest").await;
    let t_ingest = key("trial", "feed", None, "ingest").await;

    let acme = Scope::org("acme").unwrap();
    let a1 = Scope::team("acme", "a1").unwrap();
    let globex = Scope::org("globex").unwrap();
    let all = [Scope::Org, acme.clone(), a1.clone(), globex.clone()];
    let ingest = async |bearer: &str, sel: &[(&str, &str)], query: &str, body: &Value| {
        post(&format!("{s}/ingest{query}"), bearer, sel, body).await
    };
    let id_of =
        |source: &str, body: &str| Episode::sourced(source, body.as_bytes(), &[]).episode_id;

    // Each accepted write lands in exactly one scope: the one its caller writes into.
    let accepted = [
        ("acme's ingest key", a_ingest.as_str(), vec![], &acme),
        (
            "acme's ingest key, acme selected",
            a_ingest.as_str(),
            vec![("x-memstore-org", "acme")],
            &acme,
        ),
        ("a1's ingest key", a1_ingest.as_str(), vec![], &a1),
        ("globex's ingest key", b_ingest.as_str(), vec![], &globex),
        (
            "the operator, nothing selected",
            ADMIN_KEY,
            vec![],
            &Scope::Org,
        ),
        (
            "the operator, acme selected",
            ADMIN_KEY,
            vec![("x-memstore-org", "acme")],
            &acme,
        ),
        (
            "the operator, a1 selected",
            ADMIN_KEY,
            vec![("x-memstore-org", "acme"), ("x-memstore-team", "a1")],
            &a1,
        ),
    ];
    let mut landed = vec![];
    for (i, (who, bearer, sel, home)) in accepted.iter().enumerate() {
        let (source, text) = (format!("note:crm:{i}"), format!("record {i} from {who}"));
        let (status, v) = ingest(bearer, sel, "", &batch(&source, &text, &["group:sales"])).await;
        assert_eq!(status, 200, "{who}: {v}");
        let id = id_of(&source, &text);
        assert_eq!(v["episode_ids"], json!([id]), "{who}");
        landed.push((who, id, home.to_string()));
    }
    for (who, id, home) in &landed {
        assert_eq!(
            holders(&catalog, &all, id).await,
            vec![home.clone()],
            "{who}"
        );
    }

    // Refused: nothing they sent lands anywhere.
    let bob = id_token(&issuer, "bob@acme.com");
    let refused = [
        ("acme's writer key", a_writer.as_str(), vec![], "", 403),
        (
            "acme's key, globex selected",
            a_ingest.as_str(),
            vec![("x-memstore-org", "globex")],
            "",
            403,
        ),
        (
            "acme's key, the served scope named",
            a_ingest.as_str(),
            vec![],
            "?scope=org",
            403,
        ),
        (
            "acme's key, globex's scope named",
            a_ingest.as_str(),
            vec![],
            "?scope=org:globex",
            403,
        ),
        (
            "a1's key, its org selected",
            a1_ingest.as_str(),
            vec![("x-memstore-org", "acme")],
            "",
            403,
        ),
        ("acme's reader key", a_reader.as_str(), vec![], "", 403),
        (
            "an acme member",
            bob.as_str(),
            vec![("x-memstore-org", "acme")],
            "",
            403,
        ),
        (
            "an unknown key",
            "msk_nobody_knows_this_key",
            vec![],
            "",
            401,
        ),
        (
            "acme's key on a branch",
            a_ingest.as_str(),
            vec![("x-memstore-branch", "dev")],
            "",
            400,
        ),
        (
            "the operator, an org that isn't here",
            ADMIN_KEY,
            vec![("x-memstore-org", "initech")],
            "",
            400,
        ),
    ];
    for (i, (who, bearer, sel, query, want)) in refused.iter().enumerate() {
        let (source, text) = (
            format!("note:crm:refused:{i}"),
            format!("refused record {i}"),
        );
        let (status, v) =
            ingest(bearer, sel, query, &batch(&source, &text, &["group:sales"])).await;
        assert_eq!(status, *want, "{who}: {v}");
        assert!(
            holders(&catalog, &all, &id_of(&source, &text))
                .await
                .is_empty(),
            "{who}"
        );
    }
    // What the server writes and reads back as its own, an org's key may not write: its source families
    // (agents' notes and closures, goals, compiled skills; with the same body the key's episode would be the
    // server's, under the key's ACL), its document keys (a goal, a compiled skill or its index: agents are served
    // the newest version), or a record dated far ahead (it would outrank every later version of its document).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_micros() as i64;
    let one = |source: &str, document: Option<&str>, at: i64| {
        json!({"episodes": [{"source": source, "occurred_at": at, "acl": ["group:sales"],
                             "body": format!("forged {source} {document:?}"), "document": document}]})
    };
    let year = 365 * 24 * 3600 * 1_000_000i64;
    let forged = [
        (
            "an agent's note",
            one("mcp:remember_memory:bob@acme.com:notes", None, now),
        ),
        (
            "another mcp tool's source",
            one("mcp:close_memory:x", None, now),
        ),
        ("a goal", one("goal:win-rate", None, now)),
        ("a goal, upper case", one("GOAL:win-rate", None, now)),
        ("a compiled skill", one("compile:skills", None, now)),
        (
            "an old goal's compiled skill",
            one("compile:win-rate", None, now),
        ),
        (
            "a goal's document",
            one("note:crm:1", Some("goals/win-rate"), now),
        ),
        (
            "a skill's document",
            one("note:crm:1", Some("skills/triage"), now),
        ),
        (
            "the skills' index",
            one("note:crm:1", Some("skills/index"), now),
        ),
        (
            "an AIP's document",
            one("note:crm:1", Some("aip/triage"), now),
        ),
        (
            "an old goal's skill",
            one("note:crm:1", Some("goals/win-rate/skills/triage"), now),
        ),
        ("the goals root", one("note:crm:1", Some("goals"), now)),
        ("learned advice", one("advice:learn", None, now)),
        (
            "the advice index",
            one("note:crm:1", Some("advice/index"), now),
        ),
        (
            "an advice note",
            one("note:crm:1", Some("advice/quotes/approve-a-quote"), now),
        ),
        (
            "a record a year ahead",
            one("note:crm:1", Some("crm/deal-42"), now + year),
        ),
    ];
    for (what, body) in &forged {
        let (status, v) = ingest(&a_ingest, &[], "", body).await;
        assert_eq!(status, 400, "{what}: {v}");
        assert!(
            !v.to_string().contains("no episode type"),
            "{what} is refused as the server's own, not for its type: {v}"
        );
    }
    // A source merely named like a family isn't one of the server's: it is refused only for being of no
    // episode type, as any untyped source is.
    let (status, v) = ingest(&a_ingest, &[], "", &one("goalkeeper:7", None, now)).await;
    assert_eq!(status, 400, "{v}");
    assert!(v.to_string().contains("no episode type"), "{v}");
    // A connector's own sources and documents go through.
    for (what, body) in [
        ("a Slack record", one("slack:C01:1.0", None, now)),
        (
            "a document of the connector's own",
            one("note:crm:2", Some("crm/deal-42"), now),
        ),
    ] {
        let (status, v) = ingest(&a_ingest, &[], "", &body).await;
        assert_eq!(status, 200, "{what}: {v}");
    }

    // An ingest key still reads nothing.
    let (status, v) = post(
        &format!("{s}/search"),
        &a_ingest,
        &[],
        &json!({"calls": [["record", 5]]}),
    )
    .await;
    assert_eq!(status, 403, "{v}");

    // ACLs stay as sent, inside the org: an acme record naming bob is his to read in acme; one naming a
    // globex member gives her nothing, not through acme (she isn't in it) and not through globex.
    let (for_bob, for_erin) = ("acme note for bob xbobonly", "acme note for erin xerinonly");
    for (text, acl) in [
        (for_bob, "user:bob@acme.com"),
        (for_erin, "user:erin@globex.com"),
    ] {
        let (status, v) = ingest(&a_ingest, &[], "", &batch("note:crm:acl", text, &[acl])).await;
        assert_eq!(status, 200, "{v}");
    }
    let (bob_id, erin_id) = (
        id_of("note:crm:acl", for_bob),
        id_of("note:crm:acl", for_erin),
    );
    let erin = id_token(&issuer, "erin@globex.com");
    let episode = |id: &str| json!({"calls": [[id]]});
    let t = Instant::now();
    loop {
        let (status, v) = post(
            &format!("{s}/episode?org=acme"),
            &bob,
            &[],
            &episode(&bob_id),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        if v.to_string().contains("xbobonly") {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "bob never read his record: {v}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (status, v) = post(
        &format!("{s}/episode?org=acme"),
        &bob,
        &[],
        &episode(&erin_id),
    )
    .await;
    assert!(status == 200 && !v.to_string().contains("xerinonly"), "{v}");
    let (status, v) = post(
        &format!("{s}/episode?org=acme"),
        &erin,
        &[],
        &episode(&erin_id),
    )
    .await;
    assert!(status == 403 && !v.to_string().contains("xerinonly"), "{v}");
    let (status, v) = post(&format!("{s}/episode"), &erin, &[], &episode(&erin_id)).await;
    assert!(status == 200 && !v.to_string().contains("xerinonly"), "{v}");

    // The workspace's cap holds for its own key: of six writes at once, two fit and the rest are refused
    // (racing writes can't each pass the check), and a write after them is refused too.
    let burst = (0..6).map(|i| {
        let (s, k) = (s.clone(), t_ingest.clone());
        tokio::spawn(async move {
            let body = batch("note:crm:trial", &format!("trial {i}"), &["group:t"]);
            post(&format!("{s}/ingest"), &k, &[], &body).await
        })
    });
    let mut landed = 0;
    for b in burst.collect::<Vec<_>>() {
        let (status, v) = b.await.unwrap();
        match status {
            200 => landed += 1,
            403 => assert_eq!(v["cap_reached"], true, "{v}"),
            _ => panic!("{status}: {v}"),
        }
    }
    assert_eq!(landed, 2, "a burst of writes went past the workspace's cap");
    let (status, v) = ingest(
        &t_ingest,
        &[],
        "",
        &batch("note:crm:trial", "trial 2", &["group:t"]),
    )
    .await;
    assert_eq!(status, 403, "{v}");
    assert_eq!(v["cap_reached"], true, "{v}");
}
