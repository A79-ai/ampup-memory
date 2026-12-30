//! `/retract` in an org's memory, end to end: a real `memstore serve` over HTTP on a local catalog, every caller
//! selecting an org (`AMPUP_MEMORY_DIRECTORY=required`), two orgs (`acme`, admin alice and member bob, and `globex`),
//! each with its connector's `ingest` key.
//!
//! The rule (`/retract`): it acts in the org the request selects, as reads do. The operator's admin key and the
//! org's admins retract anything there, by prefix too. The org's ingest key retracts in its own memory only what
//! it could write: one exact source (or its other versions, `except` the current one), one episode that is
//! there, or a prefix naming a source family and something in it (`<kind>:<more>`, so a removed connector's
//! source goes), never under a source the server owns, never outside its key's sources, and it is told only how
//! many. A member, a writer or reader key and another org's key are refused, and change nothing. Facts an episode
//! alone supports go with it; facts another episode wrote stay. A delete is for good: a deleted version sent again
//! never comes back, also one a newer version had only retired (`replaces_source`), which sent again alone would.
//! A prefix holds only what exists now. With `"hold": false` (a prefix only) the delete holds nothing back: what
//! it took is gone, purged too, and the same record sent again later is back.
//!
//! An import undone (`/admin {"op": "forget_source"}`): an org's admins in their org and the operator delete every
//! episode of the org whose source a prefix (`<kind>:<more>`, never a whole connector) or a list names, every version
//! of each, with every fact citing them, for every reader and from storage at once; never a source the server files
//! itself, never another org's. A member, a key and another org's admin are refused; a dry run changes nothing. The
//! same record sent again later is back.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::search::passages::{self, PassageFilter};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, MAIN, Principal, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const ADMIN_KEY: &str = "msk_platform_admin_for_org_retract";

const CLIENT_ID: &str = "memstore-cli";

/// A person's ID token from the stand-in identity provider.
fn id_token(issuer: &str, user: &str) -> String {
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
async fn start_idp() -> String {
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
async fn post(url: &str, bearer: &str, headers: &[(&str, &str)], body: &Value) -> (u16, Value) {
    let mut r = CLIENT.post(url).bearer_auth(bearer).body(body.to_string());
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let r = r.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or_default())
}

/// Every file under `root` whose path doesn't hold `besides` and whose bytes hold `tag` (a data file's rows
/// uncompressed: [`crate::stored_bytes`]).
fn files_with(root: &Path, besides: &str, tag: &str) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if !p.to_string_lossy().contains(besides)
                && let Some(bytes) = crate::stored_bytes(&p)
                && bytes.windows(tag.len()).any(|w| w == tag.as_bytes())
            {
                out.push(p);
            }
        }
    }
    out
}

/// One episode as a connector sends it.
fn batch(source: &str, body: &str, acl: &[&str]) -> Value {
    json!({"episodes": [{"source": source, "occurred_at": 1_760_000_000_000_000i64, "acl": acl, "body": body}]})
}

#[tokio::test(flavor = "multi_thread")]
async fn an_org_retracts_its_own_episodes_and_nobody_elses() {
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    // Its own index, beside the catalog, so a check of what is left on disk sees the index's files too.
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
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
            index_base: Some(store.index_base().to_string()),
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
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let key = async |org: &str, name: &str, role: &str| {
        let k = format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
        let change = json!({"op": "create_key", "org": org, "name": name, "role": role, "key": k});
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
        k
    };
    let a_ingest = key("acme", "feed", "ingest").await;
    let a_writer = key("acme", "bot", "writer").await;
    let a_reader = key("acme", "dash", "reader").await;
    let b_ingest = key("globex", "feed", "ingest").await;
    let alice = id_token(&issuer, "alice@acme.com");
    let bob = id_token(&issuer, "bob@acme.com");
    let acme = Scope::org("acme").unwrap();
    let in_acme = [("x-memstore-org", "acme")];

    // What acme's connector wrote: an email and the newer body it was re-sent with, another email, two test
    // notes; and one episode under a source the server owns, which only the operator writes.
    let sent = [
        ("email:hubspot:1", "Meet Tuesday?"),
        ("email:hubspot:1", "Meet Tuesday at 3pm?"),
        ("email:hubspot:2", "Pricing attached."),
        ("note:test:1", "a test record"),
        ("note:test:2", "another test record"),
    ];
    let mut ids = vec![];
    for (source, text) in sent {
        let (status, v) = post(
            &format!("{s}/ingest"),
            &a_ingest,
            &[],
            &batch(source, text, &["group:sales"]),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        ids.push(v["episode_ids"][0].as_str().unwrap().to_string());
    }
    let (old, new, other, note1, note2) = (&ids[0], &ids[1], &ids[2], &ids[3], &ids[4]);
    let (status, v) = post(
        &format!("{s}/ingest"),
        ADMIN_KEY,
        &in_acme,
        &batch(
            "mcp:remember_memory:svc:probe",
            "the server's own",
            &["group:sales"],
        ),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let owned = v["episode_ids"][0].as_str().unwrap().to_string();
    // A fact each version of the first email supports.
    let ep = |source: &str, text: &str| Episode::sourced(source, text.as_bytes(), &["group:sales"]);
    let facts = [
        Fact::new("deal:D1", "meeting_proposed", "Tuesday")
            .from_episodes(&[&ep(sent[0].0, sent[0].1)]),
        Fact::new("deal:D1", "meeting_proposed", "Tuesday at 3pm")
            .from_episodes(&[&ep(sent[1].0, sent[1].1)]),
    ];
    store
        .commit(&acme, "extract:test", &[], &facts)
        .await
        .unwrap();
    // The sales team's lens read the first version too: its fact lives in acme, tagged for the team, and goes
    // with the version it cites as the org's own does.
    let first = ep(sent[0].0, sent[0].1);
    let mut lensed = Fact::new("deal:D1", "meeting_proposed", "Tuesday").from_episodes(&[&first]);
    lensed.tags = lensed
        .tags
        .iter()
        .cloned()
        .chain(["lens-sales".into()])
        .collect();
    let read = memstore::Extraction {
        episode_id: first.episode_id.clone(),
        extractor: "lens:sales_email@v7".into(),
        facts: 1,
        tokens: None,
        usd: None,
    };
    store
        .commit_lens_extracted(&acme, "sales_email@v7", "test", &[lensed], &[read], None)
        .await
        .unwrap();
    let sales_lens = Principal::new("amy@acme.com", &["sales"]).with_lens("lens-sales");
    let lensed_read = async || -> usize {
        store
            .read(&acme, &sales_lens, None)
            .await
            .unwrap()
            .iter()
            .filter(|f| f.is_lens())
            .count()
    };
    assert_eq!(
        lensed_read().await,
        1,
        "the sales lens's reader didn't read its fact"
    );

    let retract = async |bearer: &str, sel: &[(&str, &str)], body: Value| {
        post(&format!("{s}/retract"), bearer, sel, &body).await
    };
    let live = async || -> Vec<String> {
        let mut v: Vec<String> = store
            .current_episodes(&acme)
            .await
            .unwrap()
            .into_keys()
            .collect();
        v.sort();
        v
    };
    let before = live().await;
    assert_eq!(before.len(), 6, "{before:?}");

    // Refused, and nothing changes: callers who aren't acme's admins or its connector, and what the connector
    // may not retract.
    let refused = [
        (
            "no credential",
            "",
            vec![],
            json!({"source": "email:hubspot:2"}),
            401,
        ),
        (
            "an unknown key",
            "msk_nobody_knows_this",
            vec![],
            json!({"source": "email:hubspot:2"}),
            401,
        ),
        (
            "acme's writer key",
            a_writer.as_str(),
            vec![],
            json!({"source": "email:hubspot:2"}),
            403,
        ),
        (
            "acme's reader key",
            a_reader.as_str(),
            vec![],
            json!({"source": "email:hubspot:2"}),
            403,
        ),
        (
            "an acme member",
            bob.as_str(),
            in_acme.to_vec(),
            json!({"source": "email:hubspot:2"}),
            403,
        ),
        (
            "globex's key, acme selected",
            b_ingest.as_str(),
            in_acme.to_vec(),
            json!({"source": "email:hubspot:2"}),
            403,
        ),
        (
            "acme's key, globex selected",
            a_ingest.as_str(),
            vec![("x-memstore-org", "globex")],
            json!({"source": "email:hubspot:2"}),
            403,
        ),
        (
            "acme's key, a whole connector by prefix",
            a_ingest.as_str(),
            vec![],
            json!({"source_prefix": "email:"}),
            403,
        ),
        (
            "acme's key, a prefix with no family",
            a_ingest.as_str(),
            vec![],
            json!({"source_prefix": ":hubspot"}),
            403,
        ),
        (
            "acme's key, the whole org by prefix",
            a_ingest.as_str(),
            vec![],
            json!({"source_prefix": ""}),
            400,
        ),
        (
            "acme's key, a prefix too short",
            a_ingest.as_str(),
            vec![],
            json!({"source_prefix": "x"}),
            400,
        ),
        (
            "acme's key, the server's sources by prefix",
            a_ingest.as_str(),
            vec![],
            json!({"source_prefix": "mcp:remember_memory:"}),
            403,
        ),
        (
            "acme's key, a source not held back",
            a_ingest.as_str(),
            vec![],
            json!({"source": "email:hubspot:2", "hold": false}),
            400,
        ),
        (
            "the operator, an episode not held back",
            ADMIN_KEY,
            in_acme.to_vec(),
            json!({"episode_id": note1, "hold": false}),
            400,
        ),
        (
            "acme's key, the server's source",
            a_ingest.as_str(),
            vec![],
            json!({"source": "mcp:remember_memory:svc:probe"}),
            403,
        ),
        (
            "acme's key, the server's episode",
            a_ingest.as_str(),
            vec![],
            json!({"episode_id": owned}),
            403,
        ),
        (
            "acme's key, an episode not here",
            a_ingest.as_str(),
            vec![],
            json!({"episode_id": "0".repeat(64)}),
            403,
        ),
        (
            "acme's key, except without a source",
            a_ingest.as_str(),
            vec![],
            json!({"episode_id": note1, "except": [new]}),
            400,
        ),
    ];
    for (who, bearer, sel, body, want) in &refused {
        let (status, v) = retract(bearer, sel, body.clone()).await;
        assert_eq!(status, *want, "{who}: {v}");
    }
    // Two not-here answers look alike, whether the episode exists or not.
    let not_here = |id: &str| format!("no episode {id} this key may retract here");
    let (_, v) = retract(&a_ingest, &[], json!({"episode_id": owned})).await;
    assert_eq!(v["error"], not_here(&owned));
    // Globex's key in its own memory finds nothing of acme's.
    let (status, v) = retract(&b_ingest, &[], json!({"source": "email:hubspot:2"})).await;
    assert_eq!((status, v["retracted"].as_u64()), (200, Some(0)), "{v}");
    assert_eq!(live().await, before);

    // Acme's connector replaces the first email's old body: the old version and the fact it alone supports
    // go, the new version and its fact stay. It learns how many, not which.
    let (status, v) = retract(
        &a_ingest,
        &[],
        json!({"source": "email:hubspot:1", "except": [new]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v, json!({"retracted": 1}));
    let amy = Principal::new("amy@acme.com", &["sales"]);
    let t = Instant::now();
    loop {
        let values: Vec<String> = store
            .read(&acme, &amy, None)
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.value)
            .collect();
        if values == ["Tuesday at 3pm"] {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(15), "{values:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(
        lensed_read().await,
        0,
        "the sales lens's fact outlived the version it cites"
    );
    // The same email re-sent with its newer body again stays: only the versions that were there went.
    let (status, _) = post(
        &format!("{s}/ingest"),
        &a_ingest,
        &[],
        &batch("email:hubspot:1", "Meet Tuesday at 3pm?", &["group:sales"]),
    )
    .await;
    assert_eq!(status, 200);
    // One test note by id.
    let (status, v) = retract(&a_ingest, &[], json!({"episode_id": note1})).await;
    assert_eq!((status, v), (200, json!({"retracted": 1})));
    // Acme's admin sweeps the rest of the test notes by prefix, and sees which.
    let (status, v) = retract(&alice, &in_acme, json!({"source_prefix": "note:test:"})).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["episode_ids"], json!([note2]), "{v}");
    // The operator, with acme selected, deletes the other email.
    let (status, v) = retract(ADMIN_KEY, &in_acme, json!({"source": "email:hubspot:2"})).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["episode_ids"], json!([other]), "{v}");
    let mut left = vec![new.clone(), owned.clone()];
    left.sort();
    assert_eq!(live().await, left);
    assert!(!live().await.contains(old));

    // A version a newer one replaced (`replaces_source`) is only retired: sent again, it would be current again.
    // A delete holds over that for good, whichever way it names the version.
    let replace = async |bearer: &str, sel: &[(&str, &str)], source: &str, text: &str| -> String {
        let body = json!({"episodes": [{"source": source, "occurred_at": 1_760_000_000_000_000i64,
                          "acl": ["group:sales"], "body": text, "replaces_source": true}]});
        let (status, v) = post(&format!("{s}/ingest"), bearer, sel, &body).await;
        assert_eq!(status, 200, "{v}");
        v["episode_ids"][0].as_str().unwrap().to_string()
    };
    // By its own id: the connector may name a retired version it wrote, though no reader sees it.
    let v1 = replace(&a_ingest, &[], "email:hubspot:3", "Lunch Friday?").await;
    replace(&a_ingest, &[], "email:hubspot:3", "Lunch Friday at noon?").await;
    let (status, v) = retract(&a_ingest, &[], json!({"episode_id": v1})).await;
    assert_eq!((status, v), (200, json!({"retracted": 0})));
    // By its source, with no version current: the retired one is there, so the delete is written.
    let w1 = replace(&a_ingest, &[], "email:hubspot:4", "Invoice 7 due.").await;
    let w2 = replace(&a_ingest, &[], "email:hubspot:4", "Invoice 7 paid.").await;
    let (status, _) = retract(&a_ingest, &[], json!({"episode_id": w2})).await;
    assert_eq!(status, 200);
    let (status, v) = retract(&a_ingest, &[], json!({"source": "email:hubspot:4"})).await;
    assert_eq!((status, v), (200, json!({"retracted": 0})));
    // As one of the source's other versions.
    let u1 = replace(&a_ingest, &[], "email:hubspot:5", "Demo at 2?").await;
    let u2 = replace(&a_ingest, &[], "email:hubspot:5", "Demo at 3?").await;
    let (status, _) = retract(
        &a_ingest,
        &[],
        json!({"source": "email:hubspot:5", "except": [u2]}),
    )
    .await;
    assert_eq!(status, 200);
    // A retired version of a source the server owns is still not the connector's to delete.
    let m1 = replace(ADMIN_KEY, &in_acme, "mcp:remember_memory:svc:probe", "v1").await;
    replace(ADMIN_KEY, &in_acme, "mcp:remember_memory:svc:probe", "v2").await;
    let (status, v) = retract(&a_ingest, &[], json!({"episode_id": m1})).await;
    assert_eq!((status, &v["error"]), (403, &json!(not_here(&m1))), "{v}");
    // Every deleted version sent again as its record's current one: none is back.
    for (source, text, gone) in [
        ("email:hubspot:1", "Meet Tuesday?", old),
        ("email:hubspot:2", "Pricing attached.", other),
        ("note:test:1", "a test record", note1),
        ("note:test:2", "another test record", note2),
        ("email:hubspot:3", "Lunch Friday?", &v1),
        ("email:hubspot:4", "Invoice 7 due.", &w1),
        ("email:hubspot:4", "Invoice 7 paid.", &w2),
        ("email:hubspot:5", "Demo at 2?", &u1),
    ] {
        replace(&a_ingest, &[], source, text).await;
        let now = live().await;
        assert!(!now.contains(gone), "{source} {gone} is back: {now:?}");
    }

    // A connector removed from the org: its ingest key retracts what it wrote by prefix, with the facts citing
    // it, and nothing of another org's, though globex wrote the very same source and body.
    let globex = Scope::org("globex").unwrap();
    let ingest = async |bearer: &str, source: &str, text: &str| -> String {
        let (status, v) = post(
            &format!("{s}/ingest"),
            bearer,
            &[],
            &batch(source, text, &["group:sales"]),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        v["episode_ids"][0].as_str().unwrap().to_string()
    };
    let issue1 = ingest(&a_ingest, "sentry:acme/api/1", "TypeError in checkout").await;
    let issue2 = ingest(&a_ingest, "sentry:acme/api/2", "Timeout on login").await;
    let web1 = ingest(&a_ingest, "sentry:acme/web/1", "Hydration mismatch").await;
    let theirs = ingest(&b_ingest, "sentry:acme/api/1", "TypeError in checkout").await;
    store
        .commit(
            &acme,
            "extract:test",
            &[],
            &[Fact::new("issue:acme/api/1", "error", "TypeError")
                .from_episodes(&[&ep("sentry:acme/api/1", "TypeError in checkout")])],
        )
        .await
        .unwrap();
    let values = async |want: &[&str], absent: &[&str]| {
        let t = Instant::now();
        loop {
            let v: Vec<String> = store
                .read(&acme, &amy, None)
                .await
                .unwrap()
                .into_iter()
                .map(|f| f.value)
                .collect();
            if want.iter().all(|w| v.iter().any(|x| x == w))
                && absent.iter().all(|a| !v.iter().any(|x| x == a))
            {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(15), "{v:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    values(&["TypeError"], &[]).await;
    // A key held to some sources retracts no prefix wider than they are.
    let web_key = format!("msk_{}web", uuid::Uuid::new_v4().simple());
    let (status, v) = post(
        &format!("{s}/admin"),
        ADMIN_KEY,
        &[],
        &json!({"op": "create_key", "org": "acme", "name": "web", "role": "ingest",
                "key": web_key, "sources": ["sentry:acme/web/"]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    for prefix in ["sentry:acme/", "sentry:acme/api/"] {
        let (status, v) = retract(&web_key, &[], json!({"source_prefix": prefix})).await;
        assert_eq!(status, 403, "{prefix}: {v}");
    }
    let (status, v) = retract(&a_ingest, &[], json!({"source_prefix": "sentry:"})).await;
    assert_eq!(status, 403, "{v}");
    let (status, v) = retract(&a_ingest, &[], json!({"source_prefix": "sentry:acme/api/"})).await;
    assert_eq!((status, v), (200, json!({"retracted": 2})));
    let now = live().await;
    assert!(!now.contains(&issue1) && !now.contains(&issue2), "{now:?}");
    assert!(now.contains(&web1), "{now:?}");
    values(&[], &["TypeError"]).await;
    assert!(
        store
            .current_episodes(&globex)
            .await
            .unwrap()
            .contains_key(&theirs),
        "globex's episode went with acme's"
    );
    // Sent again, it stays gone: a prefix delete holds for what it took.
    ingest(&a_ingest, "sentry:acme/api/1", "TypeError in checkout").await;
    assert!(!live().await.contains(&issue1));
    // A prefix with nothing under it retracts nothing and holds nothing back.
    let (status, v) = retract(
        &a_ingest,
        &[],
        json!({"source_prefix": "sentry:acme/jobs/"}),
    )
    .await;
    assert_eq!((status, v), (200, json!({"retracted": 0})));
    let job1 = ingest(&a_ingest, "sentry:acme/jobs/1", "Queue backed up").await;
    assert!(live().await.contains(&job1));

    // Removed with `"hold": false`, as a source the org may add back: gone now with its facts, and back when
    // the same record is sent again, before a purge and after it. One the source deleted for good stays gone.
    let pr1 = ingest(&a_ingest, "github:acme/app#1", "Fix the login redirect").await;
    let pr2 = ingest(&a_ingest, "github:acme/app#2", "Bump the parser").await;
    let pr3 = ingest(&a_ingest, "github:acme/app#3", "Drop the old cache").await;
    // An extractor read the first two.
    let read = |id: &str, facts: i64| memstore::Extraction {
        episode_id: id.to_string(),
        extractor: "extract:test".into(),
        facts,
        tokens: None,
        usd: None,
    };
    store
        .commit_extracted(
            &acme,
            "extract:test",
            &[Fact::new("pr:acme/app#1", "fixes", "login redirect")
                .from_episodes(&[&ep("github:acme/app#1", "Fix the login redirect")])],
            &[read(&pr1, 1), read(&pr2, 0)],
            &[],
            None,
        )
        .await
        .unwrap();
    values(&["login redirect"], &[]).await;
    let (status, _) = retract(&a_ingest, &[], json!({"source": "github:acme/app#3"})).await;
    assert_eq!(status, 200);
    let (status, v) = retract(
        &a_ingest,
        &[],
        json!({"source_prefix": "github:acme/app#", "hold": false}),
    )
    .await;
    assert_eq!((status, v), (200, json!({"retracted": 2})));
    let now = live().await;
    assert!(
        [&pr1, &pr2, &pr3].iter().all(|id| !now.contains(id)),
        "{now:?}"
    );
    values(&[], &["login redirect"]).await;
    // Sent again before a purge: back, with the fact it supports.
    assert_eq!(
        ingest(&a_ingest, "github:acme/app#1", "Fix the login redirect").await,
        pr1
    );
    assert!(live().await.contains(&pr1));
    values(&["login redirect"], &[]).await;
    // A purge erases the one not sent again, and keeps the one that came back.
    let ns = acme.namespace();
    crate::put_long_ago(dir.path());
    let purgeable = store.purgeable_in(&ns, Duration::ZERO).await.unwrap();
    assert!(
        purgeable.contains(&pr2) && !purgeable.contains(&pr1),
        "{purgeable:?}"
    );
    store.purge_retracted_in(&ns).await.unwrap();
    assert!(
        store
            .purgeable_in(&ns, Duration::ZERO)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(live().await.contains(&pr1));
    // Sent again after the purge: back, and read again (its facts went with the purge). The one deleted for good
    // is not.
    assert_eq!(
        ingest(&a_ingest, "github:acme/app#2", "Bump the parser").await,
        pr2
    );
    let extracted = store.extracted(&acme, "extract:test").await.unwrap();
    assert!(
        extracted.contains(&pr1) && !extracted.contains(&pr2),
        "{extracted:?}"
    );
    ingest(&a_ingest, "github:acme/app#3", "Drop the old cache").await;
    let now = live().await;
    assert!(now.contains(&pr1) && now.contains(&pr2), "{now:?}");
    assert!(!now.contains(&pr3), "{now:?}");
    // A delete for good by the same prefix after it holds for what came back.
    let (status, v) = retract(&a_ingest, &[], json!({"source_prefix": "github:acme/app#"})).await;
    assert_eq!((status, v), (200, json!({"retracted": 2})));
    ingest(&a_ingest, "github:acme/app#2", "Bump the parser").await;
    assert!(!live().await.contains(&pr2));
    // An admin may hold nothing back too, and sees which.
    let (status, v) = retract(
        &alice,
        &in_acme,
        json!({"source_prefix": "sentry:acme/web/", "hold": false}),
    )
    .await;
    assert_eq!((status, &v["episode_ids"]), (200, &json!([web1])), "{v}");
    assert!(!live().await.contains(&web1));
    ingest(&a_ingest, "sentry:acme/web/1", "Hydration mismatch").await;
    assert!(live().await.contains(&web1));

    // An import undone: what acme's connector sent under `doc:policy/` (a document and the newer version that retired
    // it, another document), a fact drawn from them, and one document outside the prefix; globex sent one of the
    // very same records.
    let tag = "zephyrimport";
    let all = format!("group:{}", memstore::auth::acl::org_wide("acme"));
    let doc = async |bearer: &str, source: &str, text: &str| -> String {
        let body = json!({"episodes": [{"source": source, "occurred_at": 1_760_000_000_000_000i64,
                          "acl": [all.as_str()], "body": text, "replaces_source": true}]});
        let (status, v) = post(&format!("{s}/ingest"), bearer, &[], &body).await;
        assert_eq!(status, 200, "{v}");
        v["episode_ids"][0].as_str().unwrap().to_string()
    };
    let leave1 = doc(
        &a_ingest,
        "doc:policy/leave",
        &format!("{tag} leave: 10 days"),
    )
    .await;
    let leave2 = doc(
        &a_ingest,
        "doc:policy/leave",
        &format!("{tag} leave: 20 days"),
    )
    .await;
    let travel = doc(
        &a_ingest,
        "doc:policy/travel",
        &format!("{tag} travel: economy"),
    )
    .await;
    let intro = doc(&a_ingest, "doc:handbook/intro", "welcome aboard").await;
    let theirs = doc(
        &b_ingest,
        "doc:policy/travel",
        &format!("{tag} travel: economy"),
    )
    .await;
    let mut f = Fact::new("policy:leave", "days", &format!("{tag} 20"));
    f.source_episodes = [leave2.as_str().into(), intro.as_str().into()].into();
    store
        .commit(&acme, "extract:test", &[], &[f])
        .await
        .unwrap();
    let reader = Principal::new("ann@acme.com", &["acme.all"]);
    let fact_values = async || -> Vec<String> {
        store
            .read(&acme, &reader, None)
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.value)
            .collect()
    };
    let t = Instant::now();
    while !fact_values().await.iter().any(|v| v.contains(tag)) {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "the fact never showed"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Globex's copy of the same record is the only one that may stay on disk.
    let globex_ns = globex.namespace();
    // Acme's admin reads it on the read paths checked after the delete.
    let paths = |id: &str| {
        [
            (
                "/query",
                json!({"data": [[0, {"find": "passages", "text": tag, "limit": 100}]]}),
            ),
            ("/episode", json!({"data": [[0, id]]})),
        ]
    };
    for id in [&leave2, &travel] {
        for (path, body) in paths(id) {
            let t = Instant::now();
            loop {
                let (status, v) = post(&format!("{s}{path}"), &alice, &in_acme, &body).await;
                assert_eq!(status, 200, "{path}: {v}");
                if v.to_string().contains(tag) {
                    break;
                }
                assert!(
                    t.elapsed() < Duration::from_secs(15),
                    "{path} never read it: {v}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
    let before_files = files_with(dir.path(), &globex_ns, tag);
    assert!(
        !before_files.is_empty(),
        "the import is not on disk: {before_files:?}"
    );
    let before = live().await;
    for id in [&leave2, &travel, &intro] {
        assert!(before.contains(id), "{id} isn't current: {before:?}");
    }
    let forget = async |bearer: &str, body: Value| {
        let mut body = body;
        body["op"] = json!("forget_source");
        post(&format!("{s}/admin"), bearer, &[], &body).await
    };
    let gary = id_token(&issuer, "gary@globex.com");
    let policy = json!({"org": "acme", "source_prefix": "doc:policy/"});
    // Refused, and nothing changes: who may not, and what nobody may name this way.
    for (who, bearer, body, want) in [
        ("an acme member", bob.as_str(), policy.clone(), 403),
        ("acme's ingest key", a_ingest.as_str(), policy.clone(), 403),
        ("acme's reader key", a_reader.as_str(), policy.clone(), 403),
        ("globex's admin", gary.as_str(), policy.clone(), 403),
        ("no credential", "", policy.clone(), 401),
        (
            "a whole connector",
            alice.as_str(),
            json!({"org": "acme", "source_prefix": "doc:"}),
            400,
        ),
        (
            "no family",
            alice.as_str(),
            json!({"org": "acme", "source_prefix": "doc"}),
            400,
        ),
        (
            "the whole org",
            alice.as_str(),
            json!({"org": "acme", "source_prefix": ""}),
            400,
        ),
        (
            "the server's notes",
            alice.as_str(),
            json!({"org": "acme", "source_prefix": "mcp:remember_memory:"}),
            400,
        ),
        (
            "the server's notes, as the operator",
            ADMIN_KEY,
            json!({"org": "acme", "source_prefix": "MCP:remember_memory:"}),
            400,
        ),
        (
            "learned advice",
            alice.as_str(),
            json!({"org": "acme", "sources": ["advice:learn"]}),
            400,
        ),
        (
            "a dream's links",
            alice.as_str(),
            json!({"org": "acme", "source_prefix": "dream:same/"}),
            400,
        ),
        (
            "both",
            alice.as_str(),
            json!({"org": "acme", "source_prefix": "doc:policy/", "sources": ["doc:policy/leave"]}),
            400,
        ),
        ("neither", alice.as_str(), json!({"org": "acme"}), 400),
        (
            "an empty list",
            alice.as_str(),
            json!({"org": "acme", "sources": []}),
            400,
        ),
    ] {
        let (status, v) = forget(bearer, body).await;
        assert_eq!(status, want, "{who}: {v}");
    }
    assert_eq!(live().await, before);
    // A dry run says what would go, and changes nothing.
    let mut dry = policy.clone();
    dry["dry_run"] = json!(true);
    let (status, v) = forget(&alice, dry).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        (&v["episodes"], &v["current"], &v["facts"]),
        (&json!(3), &json!(2), &json!(1)),
        "{v}"
    );
    assert_eq!(live().await, before);
    assert!(fact_values().await.iter().any(|v| v.contains(tag)));
    // Acme's admin deletes it: every version of each record, the fact citing one, for every reader and from disk.
    let (status, v) = forget(&alice, policy.clone()).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        (
            &v["current"],
            &v["deleted"]["episodes"],
            &v["deleted"]["facts"]
        ),
        (&json!(2), &json!(3), &json!(1)),
        "{v}"
    );
    let now = live().await;
    for id in [&leave1, &leave2, &travel] {
        assert!(!now.contains(id), "{id} survived: {now:?}");
    }
    assert!(now.contains(&intro), "{now:?}");
    assert!(!fact_values().await.iter().any(|v| v.contains(tag)));
    for (path, body) in [
        ("/search", json!({"data": [[0, tag, 50, -1]]})),
        (
            "/query",
            json!({"data": [[0, {"find": "passages", "text": tag, "limit": 100}]]}),
        ),
        (
            "/query",
            json!({"data": [[0, {"find": "facts", "time": "all", "limit": 500}]]}),
        ),
        ("/episode", json!({"data": [[0, leave1]]})),
        ("/episode", json!({"data": [[0, leave2]]})),
        ("/episode", json!({"data": [[0, travel]]})),
    ] {
        let (status, v) = post(&format!("{s}{path}"), &alice, &in_acme, &body).await;
        assert_eq!(status, 200, "{path}: {v}");
        assert!(!v.to_string().contains(tag), "{path} still reads it: {v}");
    }
    let left = files_with(dir.path(), &globex_ns, tag);
    assert!(left.is_empty(), "still on disk: {left:?}");
    // Globex's own copy of the same record stays, as it was.
    assert!(
        store
            .current_episodes(&globex)
            .await
            .unwrap()
            .contains_key(&theirs),
        "globex's episode went with acme's"
    );
    // Run again, nothing is left to delete.
    let (status, v) = forget(&alice, policy.clone()).await;
    assert_eq!((status, &v["deleted"]["episodes"]), (200, &json!(0)), "{v}");
    // A corrected import of the same record is current again.
    assert_eq!(
        doc(
            &a_ingest,
            "doc:policy/travel",
            &format!("{tag} travel: economy")
        )
        .await,
        travel
    );
    assert!(live().await.contains(&travel));
    // The operator deletes by a list of exact sources.
    let (status, v) = forget(
        ADMIN_KEY,
        json!({"org": "acme", "sources": ["doc:policy/travel"]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(&v["deleted"]["episodes"], &json!(1), "{v}");
    assert!(!live().await.contains(&travel));

    // Agents' notes and sessions' records recorded by mistake (an automated run's): acme's admin deletes them by
    // their exact sources, with the fact citing one, and nothing else of that person's or anyone else's.
    let note = async |source: &str, text: &str| -> String {
        let (status, v) = post(
            &format!("{s}/ingest"),
            ADMIN_KEY,
            &in_acme,
            &batch(source, text, &[all.as_str()]),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        v["episode_ids"][0].as_str().unwrap().to_string()
    };
    let run = "mcp:remember_memory:bob@acme.com:memstore:session:run-1";
    let run_said = format!("{run}:conversation");
    let run1 = note(run, "Session run-1: a benchmark task").await;
    let run1_said = note(&run_said, "User: a benchmark task").await;
    let work = note(
        "mcp:remember_memory:bob@acme.com:claude-code:app",
        "bob's real work",
    )
    .await;
    let carol = note(
        "mcp:remember_memory:carol@acme.com:memstore:session:run-1",
        "Session run-1: carol's own",
    )
    .await;
    let mut f = Fact::new("task:bench", "status", "a benchmark task");
    f.source_episodes = [run1.as_str().into()].into();
    store
        .commit(&acme, "extract:test", &[], &[f])
        .await
        .unwrap();
    let runs = json!({"org": "acme", "sources": [run, run_said]});
    for (who, bearer, body, want) in [
        ("an acme member", bob.as_str(), runs.clone(), 403),
        (
            "a person's every note",
            alice.as_str(),
            json!({"org": "acme", "source_prefix": "mcp:remember_memory:bob@acme.com:"}),
            400,
        ),
        (
            "a person's profile",
            alice.as_str(),
            json!({"org": "acme", "sources": ["mcp:remember_memory:bob@acme.com:memstore:profile"]}),
            400,
        ),
        (
            "a person's advice trace",
            alice.as_str(),
            json!({"org": "acme", "sources": ["mcp:remember_memory:bob@acme.com:advice-trace:s1:t"]}),
            400,
        ),
        (
            "what the org shares",
            alice.as_str(),
            json!({"org": "acme", "sources": ["mcp:remember_memory:memstore:shared-fact:agent:repo:app:x"]}),
            400,
        ),
        (
            "a goal",
            alice.as_str(),
            json!({"org": "acme", "sources": ["goal:g1"]}),
            400,
        ),
    ] {
        let (status, v) = forget(bearer, body).await;
        assert_eq!(status, want, "{who}: {v}");
    }
    let mut dry = runs.clone();
    dry["dry_run"] = json!(true);
    let (status, v) = forget(&alice, dry).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        (&v["episodes"], &v["current"], &v["facts"]),
        (&json!(2), &json!(2), &json!(1)),
        "{v}"
    );
    let (status, v) = forget(&alice, runs).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        (&v["deleted"]["episodes"], &v["deleted"]["facts"]),
        (&json!(2), &json!(1)),
        "{v}"
    );
    let now = live().await;
    assert!(!now.contains(&run1) && !now.contains(&run1_said), "{now:?}");
    assert!(now.contains(&work) && now.contains(&carol), "{now:?}");

    // A session the sweep ended idle, its record deleted the same way, stays deleted: its row from before its end is
    // no session still open, for the next sweep to end again and write the same record back.
    let open = async || -> String {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "start_session",
            "arguments": {"context": "xqbench summarize the benchmark notes"}}});
        let (status, v) = post(&format!("{s}/mcp?org=acme"), &bob, &[], &call).await;
        assert_eq!(status, 200, "{v}");
        let started: Value =
            serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap_or("{}"))
                .unwrap_or_default();
        let sid = started["session_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(!sid.is_empty(), "{v}");
        sid
    };
    // What the server wrote, read by this store as it is now.
    let fresh = || {
        store.invalidate(memstore::SYSTEM_NS, memstore::LEDGER);
        for t in [memstore::EPISODES, memstore::RETRACTIONS, memstore::QA_LOG] {
            store.invalidate(&acme.namespace(), t);
        }
    };
    // A flush commits every test's held rows in this process: another's gone catalog fails it, not this one's.
    let sweep = async || {
        let _ = memstore::sessions::flush().await;
        fresh();
        memstore::sessions::sweep(&store, &acme, None, false, Duration::ZERO, |a| {
            format!("mcp:remember_memory:{a}:")
        })
        .await
        .unwrap();
        let _ = memstore::sessions::flush().await;
        fresh();
    };
    let record = |sid: &str| format!("mcp:remember_memory:bob@acme.com:memstore:session:{sid}");
    let kept = async |sid: &str| -> usize {
        store
            .current_episodes(&acme)
            .await
            .unwrap()
            .into_values()
            .filter(|e| e.source.starts_with(&record(sid)))
            .count()
    };
    let listed = async |sid: &str| {
        memstore::sessions::list(&store, &acme)
            .await
            .unwrap()
            .iter()
            .any(|l| l.answer_id == sid)
    };
    let stays_deleted = async |sid: &str| {
        for _ in 0..2 {
            sweep().await;
            assert_eq!(kept(sid).await, 0, "its record came back");
            assert!(!listed(sid).await, "its session came back");
        }
    };
    let sid = open().await;
    sweep().await;
    assert_eq!(kept(&sid).await, 1, "the idle end kept no record");
    let (status, v) = forget(
        &alice,
        json!({"org": "acme", "sources": [record(&sid), format!("{}:conversation", record(&sid))]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(&v["deleted"]["episodes"], &json!(1), "{v}");
    stays_deleted(&sid).await;
    // And one whose delete stopped after the retraction, before the erase (its server stopped): the same.
    let sid = open().await;
    sweep().await;
    assert_eq!(kept(&sid).await, 1, "the idle end kept no record");
    store
        .retract_released(&acme, "alice@acme.com", &record(&sid))
        .await
        .unwrap();
    stays_deleted(&sid).await;

    // A session deleted from Traces by its id (`session_delete`): its person deletes their own, acme's admin anyone's,
    // and nobody else does. It stays deleted through the sweep and through its client ending it afterwards.
    let delete = async |bearer: &str, sid: &str| {
        let body = json!({"op": "session_delete", "org": "acme", "id": sid});
        post(&format!("{s}/admin"), bearer, &[], &body).await
    };
    let end = async |bearer: &str, sid: &str| -> Value {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "end_session",
            "arguments": {"session_id": sid, "transcript": "User: xqbench again\nAssistant: done", "outcome": "done"}}});
        let (status, v) = post(&format!("{s}/mcp?org=acme"), bearer, &[], &call).await;
        assert_eq!(status, 200, "{v}");
        v
    };
    let (mine, admins, open_one) = (open().await, open().await, open().await);
    end(&bob, &mine).await;
    end(&bob, &admins).await;
    let _ = memstore::sessions::flush().await;
    fresh();
    assert_eq!((kept(&mine).await, kept(&admins).await), (1, 1));
    assert!(listed(&mine).await && listed(&admins).await && listed(&open_one).await);
    // Alice's own session, which bob (a member) may not delete, nor may another org's admin delete anything of acme's.
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "start_session",
        "arguments": {"context": "xqbench alice plans the offsite"}}});
    let (status, v) = post(&format!("{s}/mcp?org=acme"), &alice, &[], &call).await;
    assert_eq!(status, 200, "{v}");
    let started: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap_or("{}")).unwrap();
    let hers = started["session_id"].as_str().unwrap().to_string();
    end(&alice, &hers).await;
    let _ = memstore::sessions::flush().await;
    fresh();
    for (who, bearer, sid) in [
        ("a member, another's session", bob.as_str(), hers.as_str()),
        ("another org's admin", gary.as_str(), mine.as_str()),
        ("a member, no such session", bob.as_str(), "no-such-session"),
    ] {
        let (status, v) = delete(bearer, sid).await;
        assert_eq!(status, 403, "{who}: {v}");
    }
    let body = json!({"op": "session_delete", "org": "acme"});
    let (status, v) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &body).await;
    assert_eq!(status, 400, "no id: {v}");
    assert!(
        listed(&hers).await && listed(&mine).await,
        "a refused delete took something"
    );
    // Bob deletes his own, acme's admin another of his, and one still open with nothing written of it yet.
    for (bearer, sid) in [(&bob, &mine), (&alice, &admins), (&alice, &open_one)] {
        let (status, v) = delete(bearer, sid).await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(&v["sessions"], &json!(1), "{v}");
    }
    // Its client ends it afterwards: nothing of it is kept or listed again.
    let v = end(&bob, &open_one).await;
    assert!(
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("forgotten"),
        "{v}"
    );
    for sid in [&mine, &admins, &open_one] {
        stays_deleted(sid).await;
    }
    assert!(
        listed(&hers).await,
        "a delete took another person's session"
    );
    // Asked again (a delete whose server stopped part way), it goes on from its mark and finds nothing more; to
    // anyone else it is still no session of theirs.
    let (status, v) = delete(&bob, &mine).await;
    assert_eq!((status, &v["episodes"]), (200, &json!(0)), "{v}");
    assert_eq!(delete(&gary, &mine).await.0, 403);
    // The purge takes their rows from the log, the one with no conversation of its own too: nothing is left to
    // delete again. Alice's stays.
    crate::put_long_ago(dir.path());
    fresh();
    store.purge_retracted_in(&acme.namespace()).await.unwrap();
    fresh();
    let log = store
        .rows(&acme.namespace(), memstore::QA_LOG)
        .await
        .unwrap();
    let left: Vec<String> = (log.rows.iter())
        .flat_map(|b| memstore::strings(b, "answer_id"))
        .collect();
    for sid in [&mine, &admins, &open_one] {
        let there = left.iter().any(|id| id.starts_with(sid.as_str()));
        assert!(!there, "its row outlived the purge: {sid}");
    }
    assert!(left.contains(&hers), "{left:?}");
    assert!(
        listed(&hers).await,
        "the purge took another person's session"
    );

    // Its client ends one after the purge took its row: still nothing of it is kept or listed.
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "end_session",
        "arguments": {"session_id": open_one, "transcript": "User: xqbench once more\nAssistant: done"}}});
    let (status, v) = post(&format!("{s}/mcp?org=acme"), &bob, &[], &call).await;
    assert_eq!(status, 200, "{v}");
    stays_deleted(&open_one).await;

    // A team's memory is its members' alone: acme's admin, a member of it too, deletes no teammate's session there,
    // and its person does.
    for change in [
        json!({"op": "create_team", "org": "acme", "team": "xq"}),
        json!({"op": "add_to_team", "org": "acme", "team": "xq", "users": ["bob@acme.com", "alice@acme.com"]}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "start_session",
        "arguments": {"context": "xqbench a team task"}}});
    let (status, v) = post(&format!("{s}/mcp?org=acme&team=xq"), &bob, &[], &call).await;
    assert_eq!(status, 200, "{v}");
    let started: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap_or("{}")).unwrap();
    let teams = started["session_id"].as_str().unwrap().to_string();
    let xq = Scope::team("acme", "xq").unwrap();
    let in_team = async || {
        let _ = memstore::sessions::flush().await;
        store.invalidate(memstore::SYSTEM_NS, memstore::LEDGER);
        store.invalidate(&xq.namespace(), memstore::QA_LOG);
        (memstore::sessions::list(&store, &xq).await.unwrap().iter()).any(|l| l.answer_id == teams)
    };
    assert!(in_team().await, "the session isn't the team's");
    let body = json!({"op": "session_delete", "org": "acme", "team": "xq", "id": teams});
    let (status, v) = post(&format!("{s}/admin"), &alice, &[], &body).await;
    assert_eq!(
        status, 403,
        "an org admin deleted a teammate's session in a team: {v}"
    );
    assert!(in_team().await, "a refused delete took something");
    let (status, v) = post(&format!("{s}/admin"), &bob, &[], &body).await;
    assert_eq!((status, &v["sessions"]), (200, &json!(1)), "{v}");

    // A conversation a harness named, in two sessions (it was cut at a new task): deleted by either's id, both go.
    // No key deletes it, nor acme's admin while acme keeps each person's activity to themselves; and once bob has
    // left acme, the admin's delete still holds for all of it.
    let threaded = async |task: &str| -> String {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "start_session",
            "arguments": {"context": task, "harness": "claude-code", "thread": "conv-xq-1", "fresh": true}}});
        let (status, v) = post(&format!("{s}/mcp?org=acme"), &bob, &[], &call).await;
        assert_eq!(status, 200, "{v}");
        let started: Value =
            serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap_or("{}"))
                .unwrap();
        started["session_id"].as_str().unwrap().to_string()
    };
    let one = threaded("xqbench first task").await;
    end(&bob, &one).await;
    let two = threaded("xqbench second task").await;
    end(&bob, &two).await;
    assert_ne!(one, two);
    let _ = memstore::sessions::flush().await;
    fresh();
    assert!(listed(&one).await && listed(&two).await);
    assert_ne!(
        delete(&a_ingest, &one).await.0,
        200,
        "a key deleted a session"
    );
    let activity =
        |on: bool| json!({"op": "set_settings", "org": "acme", "settings": {"activity": on}});
    let (status, v) = post(&format!("{s}/admin"), &alice, &[], &activity(false)).await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = delete(&alice, &one).await;
    assert_eq!(
        status, 403,
        "an admin who reads no one's activity deleted it: {v}"
    );
    let (status, v) = post(&format!("{s}/admin"), &alice, &[], &activity(true)).await;
    assert_eq!(status, 200, "{v}");
    assert!(
        listed(&one).await && listed(&two).await,
        "a refused delete took something"
    );
    let change = json!({"op": "remove_member", "org": "acme", "user": "bob@acme.com"});
    let (status, v) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = delete(&alice, &two).await;
    assert_eq!((status, &v["sessions"]), (200, &json!(2)), "{v}");
    for sid in [&one, &two] {
        stays_deleted(sid).await;
    }
    assert!(listed(&hers).await);
}

/// A skill's proposed revision (`/skills/review`) goes with what it rests on. It is the engine's own record, read by
/// nobody directly: served only to whoever may read its skill now, so a narrower audience on the skill applies to it
/// at once; hidden the moment the skill's source is deleted (the connector's prefix delete when a repository is
/// removed); and erased from storage, its bytes with it, by the purge that erases the skill.
#[tokio::test(flavor = "multi_thread")]
async fn a_skill_s_proposal_goes_with_its_skill() {
    if !crate::own_process("org_retract::a_skill_s_proposal_goes_with_its_skill") {
        return;
    }
    // The learning model a review asks: a revision that holds a tag, so what is left of it on disk can be looked for.
    let tag = "zzproposaltag";
    let (url, asked) = crate::access_flow::stand_in_model(move |prompt| dreamed(prompt, tag)).await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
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
            index_base: Some(store.index_base().to_string()),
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
    let feed = format!("msk_{}feed", uuid::Uuid::new_v4().simple());
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}, {"user": "carol@acme.com"}]}),
        json!({"op": "create_key", "org": "acme", "name": "feed", "role": "ingest", "key": feed}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let (alice, bob) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "bob@acme.com"),
    );
    let in_acme = [("x-memstore-org", "acme")];
    // The repository's skill, as its connector writes it: under the repository's own source prefix.
    let source = "github:acme/app#skill/.claude/skills/ship/SKILL.md";
    let key = "repo-skills/acme/app/.claude/skills/ship/SKILL.md";
    let skill = json!({"episodes": [{"source": source, "occurred_at": 1_760_000_000_000_000i64,
        "acl": ["group:acme.all"], "document": key,
        "body": "---\nname: ship\ndescription: Ship a release.\n---\n\n# Ship\n\n1. Build.\n"}]});
    let (status, v) = post(&format!("{s}/ingest"), &feed, &[], &skill).await;
    assert_eq!(status, 200, "{v}");
    // Bob's session used it: what a revision is drawn from.
    used_skill(&s, &bob, "ship").await;
    let review = |who: &str| {
        let who = who.to_string();
        let s = s.clone();
        async move {
            post(
                &format!("{s}/skills/review"),
                &who,
                &[("x-memstore-org", "acme")],
                &json!({"op": "review", "skill": "ship"}),
            )
            .await
        }
    };
    let v = revised(|| review(&alice)).await;
    assert_eq!(v["proposal"]["verdict"], "revise", "{v}");
    assert!(!asked.lock().unwrap().is_empty());
    let get = async |who: &str| {
        post(
            &format!("{s}/skills/review"),
            who,
            &in_acme,
            &json!({"op": "get", "skill": "ship"}),
        )
        .await
    };
    // Both read the skill, so both are served its proposal (once a read is served the state holding it: a write that
    // only adds may be read a moment behind).
    for who in [&alice, &bob] {
        let t = Instant::now();
        let v = loop {
            let (status, v) = get(who).await;
            assert_eq!(status, 200, "{v}");
            if !v["proposal"].is_null() || t.elapsed() > Duration::from_secs(15) {
                break v;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        assert!(
            v["proposal"]["skill_md"]
                .as_str()
                .is_some_and(|m| m.contains(tag)),
            "{v}"
        );
        assert!(v["proposal"].get("rests_on").is_none(), "{v}");
    }
    // Nobody reads it directly, not even the admin who asked for it: no document, no listing, no episode.
    let proposal_key = "skill-proposals/repo/acme/app/.claude/skills/ship/SKILL.md";
    for who in [&alice, &bob] {
        for body in [
            json!({"calls": [[proposal_key]]}),
            json!({"calls": [["skill-proposals/"]]}),
        ] {
            let (status, v) = post(&format!("{s}/document"), who, &in_acme, &body).await;
            assert_eq!(status, 200, "{v}");
            assert!(
                !v.to_string().contains(tag) && !v.to_string().contains("skill-proposals/"),
                "{v}"
            );
        }
        let (status, v) = post(
            &format!("{s}/search"),
            who,
            &in_acme,
            &json!({"calls": [[tag, 10, -1]]}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        assert!(!v.to_string().contains(tag), "{v}");
    }
    // Carol, who wrote nothing here, votes against it; Alice's list counts her vote once it has read it.
    let carol = id_token(&issuer, "carol@acme.com");
    let (status, v) = post(
        &format!("{s}/feedback"),
        &carol,
        &in_acme,
        &json!({"fact_id": format!("skill:{key}"), "signal": "negative", "reason": "it skipped the check"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let against = async |who: &str| {
        let (status, v) = post(
            &format!("{s}/skills/review"),
            who,
            &in_acme,
            &json!({"op": "list"}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["key"] == key)
            .map(|k| k["feedback"]["negative"].as_u64().unwrap())
    };
    let t = Instant::now();
    while against(&alice).await != Some(1) {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "the vote never counted"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Carol forgotten by another server (or a maintenance run): her votes rewritten away there, with no loss
    // counted here. Once this server reads the votes again, Alice's kept list is never answered with her vote.
    let ns = Scope::org("acme").unwrap().namespace();
    let removed = store
        .rewrite_table(&ns, memstore::FEEDBACK, &mut |b| {
            Ok(memstore::strings(b, "giver")
                .iter()
                .map(|g| Some(!g.contains("carol@acme.com")))
                .collect())
        })
        .await
        .unwrap();
    assert_eq!(removed, 1);
    // Reads may be up to `AMPUP_MEMORY_MAX_STALENESS_MS` (1 s) behind another server: the first list past that may
    // still be answered from the votes as last read, and has them read again behind it. The list after that has
    // read the votes without Carol's, and is never the kept list that counted her.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    against(&alice).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(
        against(&alice).await,
        Some(0),
        "a forgotten vote was still counted"
    );
    // Both list it, which keeps each one's list (`skill_review::list`): what is taken away below is never answered
    // from those.
    let list = async |who: &str| {
        let (status, v) = post(
            &format!("{s}/skills/review"),
            who,
            &in_acme,
            &json!({"op": "list"}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        v
    };
    for who in [&alice, &bob] {
        let v = list(who).await;
        assert!(v.to_string().contains(key), "{v}");
    }
    // A pull request for it: an admin approves it, a member can't; the org's connector (its ingest key, and nobody
    // else) lists what to open, with the revised text, and says what came of it, which the proposal then shows.
    let ask = |who: &str, body: Value| {
        let (s, who) = (s.clone(), who.to_string());
        async move {
            post(
                &format!("{s}/skills/review"),
                &who,
                &[("x-memstore-org", "acme")],
                &body,
            )
            .await
        }
    };
    let (status, v) = ask(&bob, json!({"op": "approve", "skill": "ship"})).await;
    assert_eq!(status, 400, "{v}");
    let (status, v) = ask(&alice, json!({"op": "approve", "skill": "ship"})).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["proposal"]["approved"]["by"], "alice@acme.com", "{v}");
    for who in [&alice, &bob] {
        let (status, v) = ask(who, json!({"op": "connector_list"})).await;
        assert_eq!(status, 400, "{v}");
        assert!(!v.to_string().contains(tag), "{v}");
    }
    let (status, v) = post(
        &format!("{s}/skills/review"),
        &feed,
        &[],
        &json!({"op": "connector_list"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let listed = v["proposals"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{v}");
    assert!(listed[0]["skill_md"].as_str().unwrap().contains(tag), "{v}");
    assert_eq!(listed[0]["approved"]["by"], "alice@acme.com", "{v}");
    // The key reads nothing else here: an ingest key reads no memory.
    for op in ["get", "list"] {
        let (status, v) = post(
            &format!("{s}/skills/review"),
            &feed,
            &[],
            &json!({"op": op, "skill": "ship"}),
        )
        .await;
        assert_eq!(status, 403, "{op}: {v}");
        assert!(!v.to_string().contains(tag), "{v}");
    }
    let (status, v) = post(
        &format!("{s}/skills/review"),
        &feed,
        &[],
        &json!({"op": "pr", "skill": key, "pr": {"state": "open", "number": 7,
                "url": "https://github.com/acme/app/pull/7", "branch": "memstore/skill-ship"}}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let t = Instant::now();
    loop {
        let (status, v) = get(&alice).await;
        assert_eq!(status, 200, "{v}");
        if v["proposal"]["pr"]["number"] == 7 {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(15), "{v}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // The repository's readers narrowed to Alice: Bob loses the proposal with the skill.
    let (status, v) = post(
        &format!("{s}/acl"),
        ADMIN_KEY,
        &in_acme,
        &json!({"source": source, "acl": ["user:alice@acme.com"]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = get(&bob).await;
    assert_eq!(status, 400, "{v}");
    assert!(!v.to_string().contains(tag), "{v}");
    let v = list(&bob).await;
    assert!(!v.to_string().contains(key), "{v}");
    let (status, v) = get(&alice).await;
    assert_eq!(status, 200, "{v}");
    assert!(
        v["proposal"]["skill_md"].as_str().unwrap().contains(tag),
        "{v}"
    );
    // The repository removed: its connector deletes everything under its prefix, the skill with it. The proposal is
    // served to nobody from then on.
    let (status, v) = post(
        &format!("{s}/retract"),
        &feed,
        &[],
        &json!({"source_prefix": "github:acme/app#"}),
    )
    .await;
    assert_eq!((status, v), (200, json!({"retracted": 1})));
    let (status, v) = get(&alice).await;
    assert_eq!(status, 400, "{v}");
    let v = list(&alice).await;
    assert!(
        !v.to_string().contains(tag) && !v.to_string().contains(key),
        "{v}"
    );
    // Nor is it the connector's to open any more.
    let (status, v) = post(
        &format!("{s}/skills/review"),
        &feed,
        &[],
        &json!({"op": "connector_list"}),
    )
    .await;
    assert_eq!((status, v["proposals"].clone()), (200, json!([])), "{v}");
    // The purge erases the skill and the proposal resting on it: nothing of either is left on disk.
    let ns = Scope::org("acme").unwrap().namespace();
    assert!(
        !files_with(dir.path(), "index", tag).is_empty(),
        "the proposal was never stored"
    );
    store.purge_retracted_in(&ns).await.unwrap();
    let left = files_with(dir.path(), "\u{0}", tag);
    assert!(left.is_empty(), "the proposal is still on disk: {left:?}");
}

/// The learning model's answers to a skill's revision (`crate::skill_dream`): a reconciliation, then the rule
/// ledger's operations, a rule for each session it is shown, resting on that session alone and holding `tag` and the
/// last word of the session's task (so what is left of each on disk can be looked for). Anything else it is asked
/// gets nothing to keep.
fn dreamed(prompt: &str, tag: &str) -> String {
    if prompt.contains("You maintain the rule ledger") {
        let ops: Vec<Value> = prompt
            .split("\"session\": \"S")
            .skip(1)
            .filter_map(|chunk| {
                let label = chunk.split('"').next()?;
                let task = chunk.split("\"task\": \"").nth(1)?.split('"').next()?;
                let word = task.split_whitespace().last()?;
                Some(json!({"op": "add", "section": "always", "status": "observed",
                    "text": format!("Run the {tag}{word} check before you ship."), "sessions": [format!("S{label}")],
                    "because": "a session that skipped it was corrected"}))
            })
            .collect();
        json!({"summary": "Add the missing check.", "ops": ops}).to_string()
    } else if prompt.contains("You improve a team's agent skill") {
        format!("## Rules to add or change\n1. Run the {tag} check before you ship (S1).")
    } else {
        "{}".to_string()
    }
}

/// A session of `who`'s whose agent loaded skill `name` (a `Skill` call in its transcript) and was corrected, ended:
/// what a skill's revision is drawn from. Answers its session id.
async fn used_skill(s: &str, who: &str, name: &str) -> String {
    used_skill_for(s, who, name, "ship the release").await
}

/// [`used_skill`], for `task`.
async fn used_skill_for(s: &str, who: &str, name: &str, task: &str) -> String {
    let mcp = format!("{s}/mcp?org=acme");
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "start_session",
        "arguments": {"context": task}}});
    let (status, v) = post(&mcp, who, &[], &call).await;
    assert_eq!(status, 200, "{v}");
    let started: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap_or("{}"))
            .unwrap_or_default();
    let sid = started["session_id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!sid.is_empty(), "{v}");
    let transcript = format!(
        "User: {task}\n  tool Skill {{\"skill\":\"{name}\"}}\nClaude: shipped\n\
         User: you skipped the release check, run it first\nClaude: ran it and shipped again\n"
    );
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "end_session",
        "arguments": {"session_id": sid, "task": task, "transcript": transcript}}});
    let (status, v) = post(&mcp, who, &[], &call).await;
    assert_eq!(status, 200, "{v}");
    assert!(
        v["error"].is_null() && v["result"]["isError"] != true,
        "{v}"
    );
    memstore::sessions::flush().await.unwrap();
    sid
}

/// Asks `review` (a skill's revision now) until it has read the session that used the skill (a write that only adds
/// may be read a moment behind): its answer, once it revises.
async fn revised<F, Fut>(review: F) -> Value
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = (u16, Value)>,
{
    let t = Instant::now();
    loop {
        let (status, v) = review().await;
        if status == 200 && v["proposal"]["verdict"] == "revise" {
            return v;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "never revised: {status} {v}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// An imported skill the dream revised (`crate::skill_dream`) is served revised to the agents that load it once it is
/// approved (rejected, what was approved before it stays), and the revision goes with the sessions it rests on: hidden the moment one is deleted (the skill served as imported
/// again); the next revision keeps only the rules that rest on none of them, and the purge erases the rest from
/// storage, its bytes with it. An admin's undo serves it as imported too. Neither is for another member.
#[tokio::test(flavor = "multi_thread")]
async fn an_imported_skill_s_revision_goes_with_its_sessions() {
    if !crate::own_process("org_retract::an_imported_skill_s_revision_goes_with_its_sessions") {
        return;
    }
    let tag = "zzdreamrevisiontag";
    // Once `QUIET`, the model proposes nothing: what a revision holds then is what it kept.
    static QUIET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let (url, _asked) = crate::access_flow::stand_in_model(move |prompt| {
        if QUIET.load(std::sync::atomic::Ordering::SeqCst)
            && prompt.contains("You maintain the rule ledger")
        {
            return json!({"summary": "Nothing new.", "ops": []}).to_string();
        }
        dreamed(prompt, tag)
    })
    .await;
    unsafe {
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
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
            index_base: Some(store.index_base().to_string()),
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
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let (alice, bob) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "bob@acme.com"),
    );
    let in_acme = [("x-memstore-org", "acme")];
    let skills = async |who: &str, body: Value| {
        post(&format!("{s}/skills/review"), who, &in_acme, &body).await
    };
    // Alice imports a skill for the whole org.
    let (status, v) = skills(
        &alice,
        json!({"op": "import", "share": "org", "skills": [{"path": "ship/SKILL.md",
            "body": "---\nname: ship\ndescription: Ship a release.\n---\n\n# Ship\n\n1. Build.\n"}]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    // As agents are served it: the skills client's sync.
    let served = async |who: &str| -> String {
        let (status, v) = skills(who, json!({"op": "imported"})).await;
        assert_eq!(status, 200, "{v}");
        v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["name"] == "ship")
            .map(|k| k["skill_md"].as_str().unwrap().to_string())
            .unwrap_or_default()
    };
    // Until `who` is served what `holds` says (a write that only adds may be read a moment behind).
    let until = async |who: &str, holds: &dyn Fn(&str) -> bool| {
        let t = Instant::now();
        loop {
            let md = served(who).await;
            if holds(&md) {
                return;
            }
            let (_, got) = skills(who, json!({"op": "get", "skill": "ship"})).await;
            assert!(
                t.elapsed() < Duration::from_secs(15),
                "never served as expected: {md}\n{got}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    until(&bob, &|md| !md.is_empty()).await;
    assert!(!served(&bob).await.contains(tag));
    // Bob's session used it and was corrected; the dream's revision of it (an admin's, now) waits until it is approved.
    let (alpha, beta) = (format!("{tag}alpha"), format!("{tag}beta"));
    let first = used_skill_for(&s, &bob, "ship", "ship the release alpha").await;
    let (status, v) = skills(&bob, json!({"op": "review", "skill": "ship"})).await;
    assert_eq!(status, 400, "only an admin asks for a revision: {v}");
    let v = revised(|| skills(&alice, json!({"op": "review", "skill": "ship"}))).await;
    assert!(v["proposal"]["applied"].is_null(), "{v}");
    assert!(!v.to_string().contains("rests_on"), "{v}");
    assert!(!served(&bob).await.contains(tag));
    for op in ["approve", "reject"] {
        let (status, v) = skills(&bob, json!({"op": op, "skill": "ship"})).await;
        assert_eq!(status, 400, "another member decides nothing: {v}");
    }
    let (status, v) = skills(&alice, json!({"op": "approve", "skill": "ship"})).await;
    assert_eq!(status, 200, "{v}");
    for who in [&alice, &bob] {
        until(who, &|md| md.contains(&alpha) && md.contains("1. Build.")).await;
    }
    // An admin's undo serves it as imported again; a member can't undo it.
    let (status, v) = skills(&bob, json!({"op": "undo", "skill": "ship"})).await;
    assert_eq!(status, 400, "{v}");
    assert!(served(&bob).await.contains(&alpha));
    let (status, v) = skills(&alice, json!({"op": "undo", "skill": "ship"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(!v.to_string().contains("rests_on"), "{v}");
    until(&bob, &|md| !md.contains(tag) && md.contains("1. Build.")).await;
    // Revised again after the undo, and approved.
    revised(|| skills(&alice, json!({"op": "review", "skill": "ship"}))).await;
    assert!(!served(&bob).await.contains(tag));
    let (status, v) = skills(&alice, json!({"op": "approve", "skill": "ship"})).await;
    assert_eq!(status, 200, "{v}");
    until(&bob, &|md| md.contains(&alpha)).await;
    // A second session; the next revision holds a rule from each. While it waits, and once it is rejected, the one
    // approved before it is served.
    let second = used_skill_for(&s, &bob, "ship", "ship the release beta").await;
    let mut waits = Value::Null;
    for reject in [true, false] {
        let t = Instant::now();
        loop {
            let (status, v) = skills(&alice, json!({"op": "review", "skill": "ship"})).await;
            assert_eq!(status, 200, "{v}");
            let changes = v["proposal"]["changes"].as_array().unwrap();
            if changes.iter().any(|c| c.to_string().contains(&beta)) {
                assert_eq!(changes.len(), 1, "what was approved isn't listed: {v}");
                assert!(v["proposal"]["applied"].is_null(), "{v}");
                assert!(!v.to_string().contains("rests_on"), "{v}");
                waits = v["proposal"].clone();
                break;
            }
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "never read the second session: {v}"
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let md = served(&bob).await;
        assert!(md.contains(&alpha) && !md.contains(&beta), "{md}");
        if reject {
            let mut no = json!({"op": "reject", "skill": "ship", "at": 1});
            let (status, v) = skills(&alice, no.clone()).await;
            assert_eq!(status, 400, "not the revision they saw: {v}");
            no["at"] = waits["proposed_at"].clone();
            let (status, v) = skills(&alice, no).await;
            assert_eq!(status, 200, "{v}");
            assert!(!v.to_string().contains(&beta), "nothing is kept of it: {v}");
            assert!(v["proposal"]["applied"].is_object(), "{v}");
            let md = served(&bob).await;
            assert!(md.contains(&alpha) && !md.contains(&beta), "{md}");
        }
    }
    // Edited before it is approved, a rule and the skill's own text both, it is served as the person wrote it.
    let said = format!("Before shipping, run the {beta} check.");
    let rule = format!("- Run the {beta} check before you ship.");
    let md = waits["skill_md"].as_str().unwrap();
    assert!(md.contains(&rule) && md.contains("name: ship\n"), "{md}");
    let text = md.replace(&rule, &format!("- {said}"));
    // The first session's rule split in two: the new half goes with that session too.
    let first_rule = format!("- Run the {alpha} check before you ship.");
    assert!(text.contains(&first_rule), "{text}");
    let text = text.replace(
        &first_rule,
        &format!("{first_rule}\n- Read what {alpha} prints."),
    );
    let text = text.replacen("name: ship\n", "name: ship\nowner: release\n", 1);
    let change = json!({"op": "edit", "skill": "ship", "at": waits["proposed_at"], "text": text});
    let (status, v) = skills(&bob, change.clone()).await;
    assert_eq!(status, 400, "{v}");
    let (status, v) = skills(&alice, change.clone()).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["proposal"]["skill_md"], text.as_str(), "{v}");
    let (status, v) = skills(&alice, change).await;
    assert_eq!(status, 400, "a newer revision isn't written over: {v}");
    let (status, v) = skills(&alice, json!({"op": "approve", "skill": "ship"})).await;
    assert_eq!(status, 200, "{v}");
    until(&bob, &|md| {
        md.contains(&alpha) && md.contains(&said) && md.contains("owner: release")
    })
    .await;
    // The first session deleted: the revision is served as imported again the moment it goes.
    let source = format!("mcp:remember_memory:bob@acme.com:memstore:session:{first}");
    let (status, v) = post(
        &format!("{s}/retract"),
        ADMIN_KEY,
        &in_acme,
        &json!({"source": source}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert!(v["retracted"].as_u64().unwrap_or(0) >= 1, "{v}");
    for who in [&alice, &bob] {
        let md = served(who).await;
        assert!(!md.contains(tag) && md.contains("1. Build."), "{md}");
        let (status, v) = skills(who, json!({"op": "get", "skill": "ship"})).await;
        assert_eq!(status, 200, "{v}");
        assert!(!v.to_string().contains(tag), "{v}");
    }
    // The next revision, the model proposing nothing new, keeps the rule resting on the second session alone, and
    // nothing drawn from the first (its rule, the revision undone before), and is served again, as it was approved already.
    QUIET.store(true, std::sync::atomic::Ordering::SeqCst);
    let v = revised(|| skills(&alice, json!({"op": "review", "skill": "ship"}))).await;
    let kept = v.to_string();
    assert!(kept.contains(&beta) && !kept.contains(&alpha), "{v}");
    assert!(
        kept.contains("owner: release"),
        "drawn from no session: {v}"
    );
    for who in [&alice, &bob] {
        until(who, &|md| md.contains(&beta) && !md.contains(&alpha)).await;
    }
    // The purge erases the first session and every revision drawn from it: nothing of it is left on disk.
    let ns = Scope::org("acme").unwrap().namespace();
    store.purge_retracted_in(&ns).await.unwrap();
    let left = files_with(dir.path(), "\u{0}", &alpha);
    assert!(left.is_empty(), "the revision is still on disk: {left:?}");
    let _ = second;
}

/// An org's proposed context (`crate::context_review`) goes with the runs it rests on. Made from the corrections
/// people gave their own runs (a reward with a reason, `"by": "person"`), it is the engine's own record, served only
/// to the org's admins; hidden the moment the traces of those runs are deleted (an admin's `/retract` of each), and
/// erased from storage, its bytes with it, by the purge that erases them. Nor is one made, or the call logged, where
/// one of the runs is forgotten while the model reads it.
#[tokio::test(flavor = "multi_thread")]
async fn an_org_s_context_proposal_goes_with_its_runs() {
    if !crate::own_process("org_retract::an_org_s_context_proposal_goes_with_its_runs") {
        return;
    }
    // The learning model a review asks: a revised context that holds a tag, so what is left of it on disk can be
    // looked for. Anything else it is asked gets nothing to keep.
    let tag = "zzcontextproposaltag";
    // While this holds, a review's answer waits.
    let held = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waits = held.clone();
    let (url, asked) = crate::access_flow::stand_in_model(move |prompt| {
        if prompt.contains("People corrected how some runs were judged") {
            // Off the runtime's own thread, which others' requests may need.
            tokio::task::block_in_place(|| {
                let t = Instant::now();
                while waits.load(std::sync::atomic::Ordering::SeqCst)
                    && t.elapsed() < Duration::from_secs(60)
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            json!({"verdict": "revise", "summary": "Say what done means.",
                   "why": "Several people marked runs done that skipped the release check.",
                   "context": format!("# Acme\n\nA release is done once {tag} passes.\n")})
            .to_string()
        } else {
            "{}".to_string()
        }
    })
    .await;
    let log = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("AMPUP_MEMORY_TRAIN_LOG", log.path());
        std::env::set_var("AMPUP_MEMORY_MODEL_CACHE", "off");
        std::env::set_var("AMPUP_MEMORY_CONTEXT_REVIEW_SECS", "0");
        std::env::set_var("AMPUP_MEMORY_LLM", "openai");
        std::env::set_var("AMPUP_MEMORY_LLM_URL", &url);
        std::env::set_var("AMPUP_MEMORY_LLM_KEY", "stand-in");
        std::env::set_var("AMPUP_MEMORY_LLM_MODEL", "stand-in");
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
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
            index_base: Some(store.index_base().to_string()),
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
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}, {"user": "carol@acme.com"}]}),
        json!({"op": "set_settings", "org": "acme", "settings": {"train_log": true}}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let (alice, bob, carol) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "bob@acme.com"),
        id_token(&issuer, "carol@acme.com"),
    );
    let in_acme = [("x-memstore-org", "acme")];
    // Bob's two runs and Carol's one, each corrected by the person who ran it, with a reason: three corrections from
    // two people, enough for a review.
    let mut traces = vec![];
    for (who, user, n) in [
        (&bob, "bob@acme.com", 1),
        (&bob, "bob@acme.com", 2),
        (&carol, "carol@acme.com", 3),
    ] {
        let (status, v) = post(
            &format!("{s}/runs"),
            who,
            &in_acme,
            &json!({"task": format!("Ship release {n}"), "trace": "Built it and called it done.",
                    "used": [], "outcome": "done"}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        let id = v["run_id"].as_str().unwrap().to_string();
        let (status, v) = post(
            &format!("{s}/runs/reward"),
            who,
            &in_acme,
            &json!({"run_id": id, "reward": -1, "by": "person",
                    "reason": "it was not done: the release check never ran"}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        traces.push(format!("mcp:remember_memory:{user}:run:{id}"));
    }
    let proposal = async |who: &str, review: bool| {
        post(
            &format!("{s}/admin"),
            who,
            &in_acme,
            &json!({"op": "context_proposal", "org": "acme", "review": review}),
        )
        .await
    };
    // Alice, the org's admin, has the corrections reviewed now (once a read is served the state holding them).
    let t = Instant::now();
    let v = loop {
        let (status, v) = proposal(&alice, true).await;
        assert_eq!(status, 200, "{v}");
        if !v["proposal"].is_null() || t.elapsed() > Duration::from_secs(15) {
            break v;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(v["proposal"]["verdict"], "revise", "{v}");
    assert!(
        v["proposal"]["context"]
            .as_str()
            .is_some_and(|c| c.contains(tag)),
        "{v}"
    );
    assert_eq!(v["proposal"]["corrections"], 3, "{v}");
    assert_eq!(v["proposal"]["people"], 2, "{v}");
    assert!(v["proposal"].get("rests_on").is_none(), "{v}");
    assert!(
        asked
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("People corrected how some runs were judged")),
        "the learning model was never asked"
    );
    // A member who is no admin sees none of it, nor has one made: not even Bob, whose runs it rests on.
    for review in [false, true] {
        let (status, v) = proposal(&bob, review).await;
        assert_eq!(status, 403, "{v}");
        assert!(!v.to_string().contains(tag), "{v}");
    }
    let (status, v) = proposal(&alice, false).await;
    assert_eq!(status, 200, "{v}");
    assert!(v.to_string().contains(tag), "{v}");
    // Studio's Context page (`/browse` `context`): Bob reads the org's context, but may not edit it, and is shown no
    // proposal; Alice may edit it and is shown the proposal.
    let context = async |who: &str| {
        post(
            &format!("{s}/browse"),
            who,
            &in_acme,
            &json!({"op": "context"}),
        )
        .await
    };
    let (status, v) = context(&bob).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        (&v["may_edit"], &v["proposals"]),
        (&json!(false), &Value::Null),
        "{v}"
    );
    assert!(!v.to_string().contains(tag), "{v}");
    let (status, v) = context(&alice).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["may_edit"], true, "{v}");
    assert!(v["proposals"]["org"].to_string().contains(tag), "{v}");
    // A team Alice only reads (her org reads it; she is not in it) is its own people's to run: she reads its context,
    // but neither edits it nor sees what is proposed for it, as `decide_context` refuses her there.
    for change in [
        json!({"op": "create_team", "org": "acme", "team": "eng"}),
        json!({"op": "add_to_team", "org": "acme", "team": "eng", "users": ["bob@acme.com"]}),
        json!({"op": "set_settings", "org": "acme", "settings": {"reads": ["team:acme/eng"]}}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let in_eng = [("x-memstore-org", "acme"), ("x-memstore-team", "eng")];
    let t = Instant::now();
    let v = loop {
        let (status, v) = post(
            &format!("{s}/browse"),
            &alice,
            &in_eng,
            &json!({"op": "context"}),
        )
        .await;
        if status == 200 || t.elapsed() > Duration::from_secs(15) {
            assert_eq!(status, 200, "{v}");
            break v;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(
        (&v["team"], &v["may_edit_team"]),
        (&json!("eng"), &json!(false)),
        "{v}"
    );
    assert!(v["proposals"].get("team").is_none(), "{v}");
    // An org that keeps each person's activity to themselves keeps what was made from it from its admins too.
    let activity =
        |on: bool| json!({"op": "set_settings", "org": "acme", "settings": {"activity": on}});
    let (status, v) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &activity(false)).await;
    assert_eq!(status, 200, "{v}");
    for review in [false, true] {
        let (status, v) = proposal(&alice, review).await;
        assert_eq!(status, 403, "{v}");
        assert!(!v.to_string().contains(tag), "{v}");
    }
    let (status, v) = context(&alice).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        (&v["proposals"], &v["proposals_off"]),
        (&Value::Null, &json!(true)),
        "{v}"
    );
    assert!(!v.to_string().contains(tag), "{v}");
    let (status, v) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &activity(true)).await;
    assert_eq!(status, 200, "{v}");
    // The runs' traces deleted (the org's admin retracts each): the proposal is served to nobody from then on.
    for source in &traces {
        let (status, v) = post(
            &format!("{s}/retract"),
            &alice,
            &in_acme,
            &json!({"source": source}),
        )
        .await;
        assert_eq!((status, &v["retracted"]), (200, &json!(1)), "{source}: {v}");
    }
    let (status, v) = proposal(&alice, false).await;
    assert_eq!(status, 200, "{v}");
    assert!(v["proposal"].is_null(), "{v}");
    // The purge erases the traces and the proposal resting on them: nothing of it is left on disk.
    let ns = Scope::org("acme").unwrap().namespace();
    assert!(
        !files_with(dir.path(), "index", tag).is_empty(),
        "the proposal was never stored"
    );
    store.purge_retracted_in(&ns).await.unwrap();
    let left = files_with(dir.path(), "\u{0}", tag);
    assert!(left.is_empty(), "the proposal is still on disk: {left:?}");

    // One of the runs a review reads, forgotten by its person while the model reads it: nothing is proposed, and the
    // training log keeps nothing of the call.
    let mut last = String::new();
    for (who, n) in [(&carol, 4), (&bob, 5), (&bob, 6)] {
        let run = json!({"task": format!("Ship zzreviewed {n}"), "trace": "Called it done.",
                         "used": [], "outcome": "done"});
        let (status, v) = post(&format!("{s}/runs"), who, &in_acme, &run).await;
        assert_eq!(status, 200, "{v}");
        last = v["run_id"].as_str().unwrap().to_string();
        let reward =
            json!({"run_id": last, "reward": -1, "by": "person", "reason": "it was not done"});
        let (status, v) = post(&format!("{s}/runs/reward"), who, &in_acme, &reward).await;
        assert_eq!(status, 200, "{v}");
    }
    let shown = || (asked.lock().unwrap().iter()).any(|p| p.contains("zzreviewed 6"));
    held.store(true, std::sync::atomic::Ordering::SeqCst);
    let reviewed = async {
        let t = Instant::now();
        loop {
            let (status, v) = proposal(&alice, true).await;
            assert_eq!(status, 200, "{v}");
            if shown() {
                break v;
            }
            assert!(t.elapsed() < Duration::from_secs(30), "never reviewed");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let forgotten = async {
        let t = Instant::now();
        while !shown() {
            assert!(t.elapsed() < Duration::from_secs(30), "never asked");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let all = store.current_episodes(&Scope::org("acme").unwrap()).await;
        let of = format!(":run:{last}");
        let mut all = all.unwrap().into_values();
        let trace = all.find(|e| e.source.ends_with(&of)).expect("its trace");
        let id = json!({"episode_id": trace.episode_id});
        let (status, v) = post(&format!("{s}/forget"), &bob, &in_acme, &id).await;
        assert_eq!(status, 200, "{v}");
        held.store(false, std::sync::atomic::Ordering::SeqCst);
    };
    let (v, ()) = tokio::join!(reviewed, forgotten);
    assert!(v["proposal"].is_null(), "{v}");
    let left = files_with(log.path(), "\u{0}", "zzreviewed");
    assert!(left.is_empty(), "the training log: {left:?}");
}

/// Once memory lost something, a server makes its recent Studio readers' reads again ahead of their next visit
/// (`home_readers`' round after a loss), and each holds none of what was taken and is its own reader's alone. Bob (a
/// member, who alone reads one note), Alice (acme's admin) and Carol open Home and list acme's sources, and are
/// written down as its readers; Carol then leaves acme. The connector deletes a note everyone read: the server makes
/// Alice's and Bob's listings again (and not Carol's), and each one's next listing is answered from what was made
/// for them, without the deleted note, Bob's with his own note and Alice's without it. Carol is refused.
#[tokio::test(flavor = "multi_thread")]
async fn reads_made_again_after_a_delete_hold_none_of_it_and_are_their_readers_alone() {
    if !crate::own_process(
        "org_retract::reads_made_again_after_a_delete_hold_none_of_it_and_are_their_readers_alone",
    ) {
        return;
    }
    // SAFETY: this process runs this test alone, and nothing reads the environment yet.
    unsafe {
        // Readers are written down every second; the loop that makes watched readers' reads again is off, so what
        // is answered from below was made by the round after the loss.
        std::env::set_var(
            "AMPUP_MEMORY_TEST",
            "home_readers_secs=1;reads_ahead_secs=0",
        );
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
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
            index_base: Some(store.index_base().to_string()),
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
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}, {"user": "carol@acme.com"}]}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let feed = format!("msk_{}feed", uuid::Uuid::new_v4().simple());
    let change =
        json!({"op": "create_key", "org": "acme", "name": "feed", "role": "ingest", "key": feed});
    let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
    assert_eq!(status, 200, "{change}: {body}");
    let [alice, bob, carol] =
        ["alice@acme.com", "bob@acme.com", "carol@acme.com"].map(|u| id_token(&issuer, u));
    let in_acme = [("x-memstore-org", "acme")];
    let acme = Scope::org("acme").unwrap();
    // A note everyone reads, one the connector deletes below, and one for Bob alone.
    // Each its own kind of source, so the sources' listing names it: a folder of its kind.
    let (kept, gone, bobs) = ("doc", "email", "note");
    for (kind, acl) in [
        (kept, "group:acme.all"),
        (gone, "group:acme.all"),
        (bobs, "user:bob@acme.com"),
    ] {
        let source = format!("{kind}:xqafter");
        let (status, v) = post(
            &format!("{s}/ingest"),
            &feed,
            &[],
            &batch(&source, &format!("the {source} body"), &[acl]),
        )
        .await;
        assert_eq!(status, 200, "{v}");
    }
    let sources = json!({"op": "ls", "path": ["sources"]});
    // Whether a listing of the sources holds a folder of `kind`.
    let names = |l: &Value, kind: &str| {
        l["children"]
            .as_array()
            .is_some_and(|c| c.iter().any(|f| f["name"] == kind))
    };
    let listing =
        async |bearer: &str| post(&format!("{s}/browse"), bearer, &in_acme, &sources).await;
    // Each opens Home and lists the sources until it shows what they read: written down as acme's readers, with
    // that listing beside them.
    for (who, bearer, tag) in [
        ("alice", &alice, gone),
        ("bob", &bob, bobs),
        ("carol", &carol, gone),
    ] {
        let t = Instant::now();
        loop {
            let (status, h) = post(
                &format!("{s}/browse"),
                bearer,
                &in_acme,
                &json!({"op": "home"}),
            )
            .await;
            assert_eq!(status, 200, "{who}'s Home: {h}");
            let (status, l) = listing(bearer).await;
            assert_eq!(status, 200, "{who}'s sources: {l}");
            if names(&l, tag) {
                break;
            }
            assert!(
                t.elapsed() < Duration::from_secs(60),
                "{who}'s sources never listed {tag}: {l}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    let t = Instant::now();
    loop {
        let readers = store.recent_readers(&acme).await.unwrap();
        let listed = |u: &str| {
            readers
                .iter()
                .any(|r| r.user == u && r.reads.contains(&sources))
        };
        if ["alice@acme.com", "bob@acme.com", "carol@acme.com"]
            .iter()
            .all(|u| listed(u))
        {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "the readers aren't written down with their listing"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Carol leaves acme: still written down, she is never read as before.
    let change = json!({"op": "remove_member", "org": "acme", "user": "carol@acme.com"});
    let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
    assert_eq!(status, 200, "{change}: {body}");
    // The connector deletes the note everyone read: every answer kept before is gone, and the server makes Alice's
    // and Bob's listings again.
    let made = memstore::metrics::READS_MADE_AFTER_LOSS.get();
    let (status, v) = post(
        &format!("{s}/retract"),
        &feed,
        &[],
        &json!({"source": format!("{gone}:xqafter")}),
    )
    .await;
    assert_eq!((status, &v["retracted"]), (200, &json!(1)), "{v}");
    let t = Instant::now();
    while memstore::metrics::READS_MADE_AFTER_LOSS.get() < made + 2 {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "the server never made its readers' listings again after the delete"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for (who, bearer, sees_bobs) in [("bob", &bob, true), ("alice", &alice, false)] {
        let served = memstore::metrics::KEPT_ANSWERS_SERVED.get();
        let (status, l) = listing(bearer).await;
        assert_eq!(status, 200, "{who}'s sources: {l}");
        assert!(
            memstore::metrics::KEPT_ANSWERS_SERVED.get() > served,
            "{who}'s first listing after the delete wasn't answered from what was made again for them"
        );
        assert!(
            names(&l, kept) && !names(&l, gone),
            "{who}'s sources after the delete: {l}"
        );
        assert_eq!(names(&l, bobs), sees_bobs, "{who}'s sources: {l}");
    }
    let (status, l) = listing(&carol).await;
    assert!(
        status == 403 || status == 401,
        "carol, out of acme, listed its sources: {status} {l}"
    );
}

/// The console's Sources page asks what each source taught by prefixes that name a repo or a channel: never written
/// down beside its reader, it is held by the server alone and made again right after a loss. Alice and Bob open Home
/// and ask what `doc:` and the `email:xqnamed` thread taught; the connector deletes the thread. The server makes their
/// read again, and each one's next ask is answered from it, holding none of the thread; the prefix is never in the
/// readers' file.
#[tokio::test(flavor = "multi_thread")]
async fn a_sources_read_by_name_made_again_after_a_delete_holds_none_of_it_and_is_never_written() {
    if !crate::own_process(
        "org_retract::a_sources_read_by_name_made_again_after_a_delete_holds_none_of_it_and_is_never_written",
    ) {
        return;
    }
    // SAFETY: this process runs this test alone, and nothing reads the environment yet.
    unsafe {
        // Readers are written down every second; the loop that makes watched readers' reads again is off, so what
        // is answered from below was made by the round after the loss.
        std::env::set_var(
            "AMPUP_MEMORY_TEST",
            "home_readers_secs=1;reads_ahead_secs=0",
        );
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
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
            index_base: Some(store.index_base().to_string()),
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
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}, {"user": "carol@acme.com"}]}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let feed = format!("msk_{}feed", uuid::Uuid::new_v4().simple());
    let change =
        json!({"op": "create_key", "org": "acme", "name": "feed", "role": "ingest", "key": feed});
    let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
    assert_eq!(status, 200, "{change}: {body}");
    let [alice, bob] = ["alice@acme.com", "bob@acme.com"].map(|u| id_token(&issuer, u));
    let in_acme = [("x-memstore-org", "acme")];
    let acme = Scope::org("acme").unwrap();
    let (kept, gone) = ("doc:xqnamed", "email:xqnamed");
    for source in [kept, gone] {
        let (status, v) = post(
            &format!("{s}/ingest"),
            &feed,
            &[],
            &batch(source, &format!("the {source} body"), &["group:acme.all"]),
        )
        .await;
        assert_eq!(status, 200, "{v}");
    }
    let sources = json!({"op": "sources", "prefixes": ["doc:", gone], "top": 3});
    // How many episodes the answer counts under `prefix`.
    let episodes = |a: &Value, prefix: &str| {
        a["sources"]
            .as_array()
            .and_then(|all| all.iter().find(|t| t["source"] == prefix))
            .and_then(|t| t["episodes"].as_u64())
    };
    let ask = async |bearer: &str| post(&format!("{s}/browse"), bearer, &in_acme, &sources).await;
    for (who, bearer) in [("alice", &alice), ("bob", &bob)] {
        let t = Instant::now();
        loop {
            let (status, h) = post(
                &format!("{s}/browse"),
                bearer,
                &in_acme,
                &json!({"op": "home"}),
            )
            .await;
            assert_eq!(status, 200, "{who}'s Home: {h}");
            let (status, a) = ask(bearer).await;
            assert_eq!(status, 200, "{who}'s sources: {a}");
            if episodes(&a, gone) == Some(1) && episodes(&a, "doc:") == Some(1) {
                break;
            }
            assert!(
                t.elapsed() < Duration::from_secs(60),
                "{who}'s sources never counted the thread: {a}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    let t = Instant::now();
    loop {
        let readers = store.recent_readers(&acme).await.unwrap();
        if ["alice@acme.com", "bob@acme.com"]
            .iter()
            .all(|u| readers.iter().any(|r| r.user == *u))
        {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(30),
            "the readers aren't written down"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let made = memstore::metrics::READS_MADE_AFTER_LOSS.get();
    let (status, v) = post(
        &format!("{s}/retract"),
        &feed,
        &[],
        &json!({"source": gone}),
    )
    .await;
    assert_eq!((status, &v["retracted"]), (200, &json!(1)), "{v}");
    let t = Instant::now();
    while memstore::metrics::READS_MADE_AFTER_LOSS.get() < made + 2 {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "the server never made its readers' reads again after the delete"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for (who, bearer) in [("alice", &alice), ("bob", &bob)] {
        let served = memstore::metrics::KEPT_ANSWERS_SERVED.get();
        let (status, a) = ask(bearer).await;
        assert_eq!(status, 200, "{who}'s sources: {a}");
        assert!(
            memstore::metrics::KEPT_ANSWERS_SERVED.get() > served,
            "{who}'s first ask after the delete wasn't answered from what was made again for them"
        );
        assert_eq!(
            (episodes(&a, "doc:"), episodes(&a, gone)),
            (Some(1), Some(0)),
            "{who}'s sources after the delete: {a}"
        );
    }
    // Never written down: the readers' file names no repo, channel or thread.
    let written = serde_json::to_string(&store.recent_readers(&acme).await.unwrap()).unwrap();
    assert!(
        !written.contains("xqnamed"),
        "the readers' file names it: {written}"
    );
}

/// Alice (acme's admin) and Bob (a member) ask what each source taught. Alice asks first, so the sources' index of
/// acme's facts is made while it holds a thread only she reads: Bob is answered of it what he is of a source nobody
/// wrote, zeros, and nothing of what it says. The connector then deletes another thread both read: the delete drops
/// the index whole, the next answers count none of the thread and name nothing it said, the counts kept for every
/// reader made again hold neither its source nor what it was about, and once a purge erases its rows the index holds
/// none of them. A forgotten sentence and withdrawn commits go the same way, from the answers and the counts.
#[tokio::test(flavor = "multi_thread")]
async fn the_sources_index_answers_a_reader_nothing_of_others_and_drops_what_a_delete_took() {
    if !crate::own_process(
        "org_retract::the_sources_index_answers_a_reader_nothing_of_others_and_drops_what_a_delete_took",
    ) {
        return;
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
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
            index_base: Some(store.index_base().to_string()),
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
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}]}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let feed = format!("msk_{}feed", uuid::Uuid::new_v4().simple());
    let change =
        json!({"op": "create_key", "org": "acme", "name": "feed", "role": "ingest", "key": feed});
    let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
    assert_eq!(status, 200, "{change}: {body}");
    let [alice, bob] = ["alice@acme.com", "bob@acme.com"].map(|u| id_token(&issuer, u));
    let in_acme = [("x-memstore-org", "acme")];
    let acme = Scope::org("acme").unwrap();
    let ns = acme.namespace();
    // Three threads, two facts each: one everyone reads and keeps, one everyone reads and is deleted, one Alice's.
    let (kept, gone, hers) = ("doc:xqkept/1", "email:xqgone/1", "chat:xqhers/1");
    for (source, acl, entity) in [
        (kept, "group:acme.all", "xqkeptabout"),
        (gone, "group:acme.all", "xqgoneabout"),
        (hers, "user:alice@acme.com", "xqhersabout"),
    ] {
        let e = Episode::new(source, format!("the {source} body").as_bytes(), &[acl]);
        let facts: Vec<Fact> = ["said", "asked"]
            .iter()
            .map(|p| Fact::new(entity, p, &format!("{source} {p}")).from_episodes(&[&e]))
            .collect();
        store.commit(&acme, "feed", &[e], &facts).await.unwrap();
    }
    let ask = json!({"op": "sources", "prefixes": ["doc:", "email:xqgone", "chat:xqhers", "chat:xqnobody"], "top": 3});
    // Each source's answer by its prefix, without the prefix and the kind it names: what it taught.
    let of = |a: &Value, prefix: &str| -> Value {
        let mut t = a["sources"]
            .as_array()
            .and_then(|all| all.iter().find(|t| t["source"] == prefix))
            .cloned()
            .unwrap_or_else(|| panic!("no {prefix} in {a}"));
        let t2 = t.as_object_mut().unwrap();
        t2.remove("source");
        t2.remove("type");
        t
    };
    let facts = |a: &Value, prefix: &str| of(a, prefix)["facts"].as_u64();
    let t = Instant::now();
    let answer = loop {
        let (status, a) = post(&format!("{s}/browse"), &alice, &in_acme, &ask).await;
        assert_eq!(status, 200, "alice's sources: {a}");
        if ["doc:", "email:xqgone", "chat:xqhers"]
            .iter()
            .all(|p| facts(&a, p) == Some(2))
        {
            break a;
        }
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "alice's sources never counted the three threads: {a}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    assert!(answer.to_string().contains("xqhersabout"), "{answer}");
    let made = memstore::learned_from::index::held(&ns).expect("alice's ask made the index");
    assert!(made.rows >= 6, "{made:?}");
    // The counts kept for every reader hold each thread (its group of sources) and what it is about, by a hash of
    // each name.
    let counts = |name: &str| memstore::learned_from::index::counts_name(&ns, name);
    for name in [gone, "xqgoneabout", hers, "xqhersabout"] {
        assert_eq!(counts(name), Some(true), "the counts don't hold {name}");
    }

    // Bob, answered from the index Alice's ask made: her thread is a source nobody wrote, and nothing it said.
    let (status, a) = post(&format!("{s}/browse"), &bob, &in_acme, &ask).await;
    assert_eq!(status, 200, "bob's sources: {a}");
    assert_eq!(of(&a, "chat:xqhers"), of(&a, "chat:xqnobody"), "{a}");
    assert_eq!(of(&a, "chat:xqhers")["episodes"], 0, "{a}");
    assert!(
        !a.to_string().contains("xqhersabout"),
        "bob read alice's: {a}"
    );
    assert_eq!(
        (facts(&a, "doc:"), facts(&a, "email:xqgone")),
        (Some(2), Some(2)),
        "{a}"
    );

    // The connector deletes the thread both read: the loss drops the index, and what answers next was made after it.
    let (status, v) = post(
        &format!("{s}/retract"),
        &feed,
        &[],
        &json!({"source": gone}),
    )
    .await;
    assert_eq!((status, &v["retracted"]), (200, &json!(1)), "{v}");
    let lost = memstore::losses(&ns);
    assert!(
        memstore::learned_from::index::held(&ns).is_none_or(|h| h.made_at_losses >= lost),
        "the index outlived the delete"
    );
    for (who, bearer) in [("alice", &alice), ("bob", &bob)] {
        let (status, a) = post(&format!("{s}/browse"), bearer, &in_acme, &ask).await;
        assert_eq!(status, 200, "{who}'s sources: {a}");
        assert_eq!(
            of(&a, "email:xqgone"),
            of(&a, "chat:xqnobody"),
            "{who}: {a}"
        );
        assert!(
            !a.to_string().contains("xqgoneabout"),
            "{who} read the deleted thread: {a}"
        );
        assert_eq!(facts(&a, "doc:"), Some(2), "{who}: {a}");
    }
    let after = memstore::learned_from::index::held(&ns).expect("the asks made the index again");
    assert!(after.made_at_losses >= lost, "{after:?}");
    assert!(after.placed_runs < made.placed_runs, "{made:?} {after:?}");
    // The counts made again hold neither the deleted thread's source nor what it was about.
    for name in [gone, "xqgoneabout"] {
        assert_eq!(
            counts(name),
            Some(false),
            "the counts outlived the delete of {name}"
        );
    }
    assert_eq!(counts("xqkeptabout"), Some(true));

    // The purge erases the deleted thread's rows: the index made after holds none of them.
    store.purge_retracted_in(&ns).await.unwrap();
    let t = Instant::now();
    loop {
        let (status, a) = post(&format!("{s}/browse"), &alice, &in_acme, &ask).await;
        assert_eq!(status, 200, "alice's sources: {a}");
        assert!(!a.to_string().contains("xqgoneabout"), "{a}");
        let now = memstore::learned_from::index::held(&ns).unwrap();
        if now.rows + 2 <= made.rows {
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "the index still holds the erased rows: {made:?} {now:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    // A note of Alice's both read says a sentence twice, and an extractor writes one more fact of the kept thread.
    // Alice forgets the sentence, and the extractor's commits are withdrawn: no reader counts or names either, though
    // their rows stay in the table (the index tells them once for every reader, as each reader's read would).
    let said = "mcp:remember_memory:alice@acme.com:xqsaid";
    let e = Episode::new(said, b"the xqsaid body", &["group:acme.all"]);
    let sentence = "the launch slips to the spring";
    let [forgot, again, stays] = [
        ("xqforgotabout", sentence.to_string()),
        ("xqagainabout", format!("everyone heard {sentence} twice")),
        ("xqstaysabout", "the budget holds".to_string()),
    ]
    .map(|(entity, value)| Fact::new(entity, "said", &value).from_episodes(&[&e]));
    store
        .commit(&acme, "feed", &[e], &[forgot.clone(), again, stays])
        .await
        .unwrap();
    let k = Episode::new(
        kept,
        format!("the {kept} body").as_bytes(),
        &["group:acme.all"],
    );
    let extracted = Fact::new("xqextractedabout", "said", "an extractor's").from_episodes(&[&k]);
    store
        .commit(&acme, "extract:xqmodel@g1", &[], &[extracted])
        .await
        .unwrap();
    let ask = json!({"op": "sources", "prefixes": ["doc:", said, "chat:xqnobody"], "top": 5});
    let t = Instant::now();
    loop {
        let (status, a) = post(&format!("{s}/browse"), &bob, &in_acme, &ask).await;
        assert_eq!(status, 200, "bob's sources: {a}");
        if (facts(&a, "doc:"), facts(&a, said)) == (Some(3), Some(3)) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(60), "never counted: {a}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    store
        .forget_fact(&acme, "alice@acme.com", &forgot.fact_id, Some(sentence))
        .await
        .unwrap();
    store
        .retract_facts(&acme, "alice@acme.com", None, Some("extract:xqmodel@g1"))
        .await
        .unwrap();
    // Written by this store, not the server's: the server's state takes them in on its next look.
    for (who, bearer) in [("alice", &alice), ("bob", &bob)] {
        let t = Instant::now();
        let a = loop {
            let (status, a) = post(&format!("{s}/browse"), bearer, &in_acme, &ask).await;
            assert_eq!(status, 200, "{who}'s sources: {a}");
            if (facts(&a, "doc:"), facts(&a, said)) == (Some(2), Some(1)) {
                break a;
            }
            assert!(
                t.elapsed() < Duration::from_secs(60),
                "{who} still counts the forgotten or withdrawn: {a}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        for gone in ["xqforgotabout", "xqagainabout", "xqextractedabout"] {
            assert!(!a.to_string().contains(gone), "{who} read {gone}: {a}");
        }
        assert!(a.to_string().contains("xqstaysabout"), "{who}: {a}");
    }
    // Nor do the counts kept for every reader.
    for gone in ["xqforgotabout", "xqagainabout", "xqextractedabout"] {
        assert_eq!(counts(gone), Some(false), "the counts outlived {gone}");
    }
    assert_eq!(counts("xqstaysabout"), Some(true));
}

/// What `who` finds for the tag, as (source, text).
async fn passages_found(store: &Store, scope: &Scope, who: &Principal) -> Vec<(String, String)> {
    let vis = store.visibility(scope, MAIN).await.unwrap();
    let mut out: Vec<(String, String)> = passages::search(
        store,
        scope,
        &vis,
        None,
        who,
        Some("xqslips launch spring"),
        &[],
        &PassageFilter::default(),
        10,
        memstore::search::Rank::now(),
    )
    .await
    .unwrap()
    .into_iter()
    .map(|h| (h.passage.source, h.passage.text))
    .collect();
    out.sort();
    out
}

/// A sentence its sayer forgot leaves passage search too: of the passages that say it only the sayer's own are hidden,
/// whether their rows are in memory or read from the index, and every hit shown has its text.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_sentence_leaves_passage_search() {
    if !crate::own_process("org_retract::a_forgotten_sentence_leaves_passage_search") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let alice = Principal::new("alice@acme.com", &["all"]);
    let bob = Principal::new("bob@acme.com", &["all"]);
    let sentence = "the xqslips launch moves to the spring";
    let hers = "mcp:remember_memory:alice@acme.com";
    let said = [
        (hers, format!("alice said {sentence} today"), "*"),
        (
            hers,
            "alice said the xqslips launch budget holds".into(),
            "*",
        ),
        ("note:bob", format!("bob said {sentence} too"), "*"),
        (
            "note:private",
            format!("bob alone says {sentence}"),
            "user:bob@acme.com",
        ),
    ];
    let hit = |i: usize| (said[i].0.to_string(), said[i].1.clone());
    let sorted = |mut v: Vec<(String, String)>| {
        v.sort();
        v
    };
    let episodes: Vec<Episode> = said
        .iter()
        .map(|(source, body, acl)| Episode::new(source, body.as_bytes(), &[acl]))
        .collect();
    let fact = Fact::new("launch", "said", sentence).from_episodes(&[&episodes[0]]);
    store
        .commit(&scope, "test", &episodes, std::slice::from_ref(&fact))
        .await
        .unwrap();
    passages::update(&store, &scope).await.unwrap();
    assert_eq!(
        passages_found(&store, &scope, &alice).await,
        sorted(vec![hit(0), hit(1), hit(2)])
    );
    assert_eq!(
        passages_found(&store, &scope, &bob).await,
        sorted((0..4).map(hit).collect())
    );

    store
        .forget_fact(&scope, "alice@acme.com", &fact.fact_id, Some(sentence))
        .await
        .unwrap();
    // With the rows still in memory, then read from the index again.
    for _ in 0..2 {
        assert_eq!(
            passages_found(&store, &scope, &alice).await,
            sorted(vec![hit(1), hit(2)])
        );
        assert_eq!(
            passages_found(&store, &scope, &bob).await,
            sorted(vec![hit(1), hit(2), hit(3)])
        );
        passages::forget_open("");
    }
}

/// A sentence someone forgot stays forgotten where another person saved the same text: whoever saved it first, no reader
/// finds the text or a fact drawn from it. What another says in a text of their own stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_sentence_stays_so_in_a_text_two_people_saved() {
    if !crate::own_process("org_retract::a_forgotten_sentence_stays_so_in_a_text_two_people_saved")
    {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let (hers, his) = (
        "mcp:remember_memory:alice@acme.com",
        "mcp:remember_memory:bob@acme.com",
    );
    let readers = ["alice", "bob"].map(|u| Principal::new(&format!("{u}@acme.com"), &["all"]));
    let said = |n: &str| format!("the xqslips launch {n} moves to the spring");
    let mut facts = vec![];
    for (n, by) in [("one", [hers, his]), ("two", [his, hers])] {
        for source in by {
            let e = Episode::new(source, said(n).as_bytes(), &["*"]);
            let f = Fact::new(&format!("launch {n}"), "said", &said(n)).from_episodes(&[&e]);
            store
                .commit(&scope, "test", &[e], std::slice::from_ref(&f))
                .await
                .unwrap();
            facts.push(f.fact_id);
        }
    }
    let own = format!("bob heard {}", said("one"));
    let e = Episode::new(his, own.as_bytes(), &["*"]);
    let f = Fact::new("bob", "heard", &said("one")).from_episodes(&[&e]);
    store
        .commit(&scope, "test", &[e], std::slice::from_ref(&f))
        .await
        .unwrap();
    passages::update(&store, &scope).await.unwrap();
    for who in &readers {
        assert_eq!(passages_found(&store, &scope, who).await.len(), 3);
    }

    for n in ["one", "two"] {
        let key = memstore::sentence_key("alice@acme.com", &said(n));
        store
            .forget_fact(&scope, "alice@acme.com", &key, Some(&said(n)))
            .await
            .unwrap();
    }
    // The server that ran then, and one that starts now.
    let index = store.index_base().to_string();
    let started = Store::new(store.catalog()).with_index_base(index);
    for store in [&store, &started] {
        for who in &readers {
            assert_eq!(
                passages_found(store, &scope, who).await,
                [(his.to_string(), own.clone())]
            );
            for id in &facts {
                let shown = store.fact_seen(&scope, who, id).await.unwrap();
                assert!(shown.is_none(), "{shown:?}");
            }
            let shown = store.fact_seen(&scope, who, &f.fact_id).await.unwrap();
            assert!(shown.is_some());
        }
    }
}

/// What a rewrite of the episodes leaves for their index to go on from ([`passages::rewritten`]) shows no reader a
/// note taken from them before the index caught up, and none of it is left once a purge erased one.
#[tokio::test(flavor = "multi_thread")]
async fn a_table_rewrite_s_record_shows_and_keeps_nothing_taken_away() {
    if !crate::own_process(
        "org_retract::a_table_rewrite_s_record_shows_and_keeps_nothing_taken_away",
    ) {
        return;
    }
    // SAFETY: this test runs in a process of its own (`own_process`), before any store.
    unsafe { std::env::set_var("AMPUP_MEMORY_TEST", "index_turn_wait_ms=500") };
    let dir = tempfile::tempdir().unwrap();
    let store = crate::local_store(dir.path()).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    let alice = Principal::new("alice@acme.com", &["all"]);
    let bob = Principal::new("bob@acme.com", &["all"]);
    let notes: Vec<Episode> = ["narrowed", "deleted", "stays", "late"]
        .iter()
        .map(|n| {
            let text = format!("the {n} note says the xqslips launch moves to the spring");
            Episode::new(&format!("note:{n}"), text.as_bytes(), &["group:all"])
        })
        .collect();
    let sources = |found: Vec<(String, String)>| -> Vec<String> {
        found.into_iter().map(|(source, _)| source).collect()
    };
    store
        .commit(&scope, "test", &notes[..3], &[])
        .await
        .unwrap();
    passages::update(&store, &scope).await.unwrap();
    // One the index doesn't hold: the record names it.
    store
        .commit(&scope, "test", &notes[3..], &[])
        .await
        .unwrap();
    let wait = Some(Duration::from_secs(60));
    store
        .rewrite_told(
            Some(&scope),
            memstore::EPISODES,
            true,
            None,
            wait,
            &memstore::offboard::quiet,
        )
        .await
        .unwrap()
        .expect("rewritten");
    assert_eq!(records(dir.path()).len(), 1, "no record was left");
    passages::forget_open("");
    let all = ["note:deleted", "note:late", "note:narrowed", "note:stays"];
    assert_eq!(sources(passages_found(&store, &scope, &bob).await), all);

    let delete = |i: usize| memstore::AclTarget::Episode(notes[i].episode_id.clone());
    let only_alice = ["user:alice@acme.com".to_string()];
    store
        .change_acl(&scope, "test", &delete(0), &only_alice)
        .await
        .unwrap();
    for i in [1, 3] {
        store
            .retract_episodes(&scope, "test", &delete(i))
            .await
            .unwrap();
    }
    // With the rows still in memory, then read from the index again.
    for _ in 0..2 {
        assert_eq!(
            sources(passages_found(&store, &scope, &bob).await),
            ["note:stays"]
        );
        assert_eq!(
            sources(passages_found(&store, &scope, &alice).await),
            ["note:narrowed", "note:stays"]
        );
        passages::forget_open("");
    }

    // A purge that finds the index being written erases the note from the tables and leaves the index to the next index
    // round, but not the record.
    let turn = memstore::writer::Turn::acquire(
        &store,
        &format!("index:{scope}"),
        chrono::Utc::now() + chrono::Duration::seconds(60),
    )
    .await
    .unwrap();
    store
        .purge_retracted_in(&scope.namespace())
        .await
        .expect_err("the index was to be left");
    assert_eq!(
        records(dir.path()),
        Vec::<PathBuf>::new(),
        "a record of a purged note is left"
    );
    turn.finish().await;
}

/// The records rewrites left in the indexes under `dir`.
fn records(dir: &Path) -> Vec<PathBuf> {
    files_with(dir, "\u{0}", "\"unindexed\"")
}

/// An imported skill is deleted by whoever imported it or an admin, nobody else: deleted, no reader is served it, and
/// the same SKILL.md imported again later is a skill again (a delete doesn't hold for good against its text).
#[tokio::test(flavor = "multi_thread")]
async fn an_imported_skill_is_deleted_by_its_importer_or_an_admin() {
    if !crate::own_process("org_retract::an_imported_skill_is_deleted_by_its_importer_or_an_admin")
    {
        return;
    }
    let issuer = start_idp().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store =
        Store::new(catalog.clone()).with_index_base(dir.path().join("index").display().to_string());
    store.ensure_scope(&Scope::Org).await.unwrap();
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
            index_base: Some(store.index_base().to_string()),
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
        json!({"op": "invite", "org": "acme", "members": [{"user": "bob@acme.com"}, {"user": "carol@acme.com"}]}),
    ] {
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    let (alice, bob, carol) = (
        id_token(&issuer, "alice@acme.com"),
        id_token(&issuer, "bob@acme.com"),
        id_token(&issuer, "carol@acme.com"),
    );
    let in_acme = [("x-memstore-org", "acme")];
    let skills = async |who: &str, body: Value| {
        post(&format!("{s}/skills/review"), who, &in_acme, &body).await
    };
    let import = json!({"op": "import", "share": "org", "skills": [{"path": "deploy/SKILL.md",
        "body": "---\nname: deploy\ndescription: Deploy it.\n---\n\n# Deploy\n\n1. Roll out.\n"}]});
    let served = async |who: &str| -> bool {
        let (status, v) = skills(who, json!({"op": "imported"})).await;
        assert_eq!(status, 200, "{v}");
        v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k["name"] == "deploy")
    };
    // Until `who` is served the skill or not (a write may be read a moment behind).
    let until = async |who: &str, want: bool| {
        let t = Instant::now();
        while served(who).await != want {
            assert!(
                t.elapsed() < Duration::from_secs(15),
                "deploy never served = {want}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let delete = json!({"op": "delete", "skill": "deploy"});

    // Bob imports it for the org; Carol reads it but may not delete it.
    let (status, v) = skills(&bob, import.clone()).await;
    assert_eq!(status, 200, "{v}");
    until(&carol, true).await;
    let (status, v) = skills(&carol, json!({"op": "get", "skill": "deploy"})).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["may_delete"], false, "{v}");
    let (status, v) = skills(&carol, delete.clone()).await;
    assert_eq!(status, 400, "only its importer or an admin deletes it: {v}");
    assert!(served(&carol).await);

    // Bob, who imported it, deletes it: gone for everyone.
    let (status, v) = skills(&bob, json!({"op": "get", "skill": "deploy"})).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["may_delete"], true, "{v}");
    let (status, v) = skills(&bob, delete.clone()).await;
    assert_eq!(status, 200, "{v}");
    for who in [&alice, &bob, &carol] {
        until(who, false).await;
    }

    // The same file imported again is a skill again; an admin deletes it this time.
    let (status, v) = skills(&bob, import.clone()).await;
    assert_eq!(status, 200, "{v}");
    until(&carol, true).await;
    let (status, v) = skills(&alice, json!({"op": "get", "skill": "deploy"})).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["may_delete"], true, "an admin may delete it: {v}");
    let (status, v) = skills(&alice, delete).await;
    assert_eq!(status, 200, "{v}");
    for who in [&alice, &bob, &carol] {
        until(who, false).await;
    }

    // Kept to himself, Bob's skill is read by an admin in Studio as he reads it (listed, opened, its versions), but
    // not loaded by her agents, nor changed or deleted by her; Carol reads none of it.
    let notes = json!({"op": "import", "skills": [{"path": "notes/SKILL.md",
        "body": "---\nname: notes\ndescription: Bob's notes.\n---\n\n# Notes\n\n1. Write them.\n"}]});
    let (status, v) = skills(&bob, notes).await;
    assert_eq!(status, 200, "{v}");
    let key = v["imported"][0]["key"].as_str().unwrap().to_string();
    let listed = async |who: &str| -> bool {
        let (status, v) = skills(who, json!({"op": "list"})).await;
        assert_eq!(status, 200, "{v}");
        v["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["key"] == key.as_str())
    };
    let t = Instant::now();
    while !listed(&alice).await {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "an admin never listed Bob's private skill"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let (status, v) = skills(&alice, json!({"op": "get", "skill": key})).await;
    assert_eq!(status, 200, "{v}");
    assert!(v["body"].as_str().unwrap().contains("Write them"), "{v}");
    assert_eq!(v["share"], "me", "{v}");
    assert_eq!(v["versions"].as_array().map(Vec::len), Some(1), "{v}");
    assert_eq!(
        (&v["may_delete"], &v["may_share"]),
        (&json!(false), &json!(false)),
        "{v}"
    );
    let (status, v) = skills(&alice, json!({"op": "delete", "skill": key})).await;
    assert_eq!(status, 400, "read, not deleted, by an admin: {v}");
    let (status, v) = skills(&alice, json!({"op": "imported"})).await;
    assert_eq!(status, 200, "{v}");
    assert!(
        !v.to_string().contains("Write them"),
        "her agents don't load it: {v}"
    );
    assert!(!listed(&carol).await);
    let (status, v) = skills(&carol, json!({"op": "get", "skill": key})).await;
    assert_eq!(status, 400, "{v}");

    // `ampup-memory-client index` on Bob's machine imports a project's skills only where he says who reads them, and
    // none of a repository he leaves out, nor his own (a session run in his home directory has them beside it).
    let home = dir.path().join("home");
    let started = chrono::Utc::now().to_rfc3339();
    for (repo, skill) in [("app", "runbook"), ("side", "sideline"), ("", "mine")] {
        let cwd = home.join(repo);
        let folder = cwd.join(".claude/skills").join(skill);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("SKILL.md"), format!("# {skill}\n\n1. Do it.\n")).unwrap();
        let said = |kind: &str, content: Value| {
            json!({"type": kind, "sessionId": format!("s-{skill}"), "cwd": cwd, "timestamp": started,
                   "message": {"role": kind, "content": content}})
        };
        let project = home.join(".claude/projects").join(skill);
        std::fs::create_dir_all(&project).unwrap();
        let ask = said("user", json!("fix the parser ".repeat(40)));
        let reply = said(
            "assistant",
            json!([{"type": "text", "text": "fixed it ".repeat(200)}]),
        );
        std::fs::write(project.join("s.jsonl"), format!("{ask}\n{reply}\n")).unwrap();
    }
    // SAFETY: this process runs this test alone, and nothing reads these meanwhile.
    unsafe {
        std::env::set_var("CLAUDE_CONFIG_DIR", home.join(".claude"));
        std::env::set_var("AMPUP_MEMORY_CONFIG_DIR", dir.path().join("client"));
        std::env::set_var("AMPUP_MEMORY_URL", &s);
        std::env::set_var("AMPUP_MEMORY_ORG", "acme");
        std::env::set_var("AMPUP_MEMORY_TOKEN", &bob);
    }
    let index = async |project_skills: Option<&str>, skip: &str| {
        memstore::hook::index::run(memstore::hook::index::Options {
            days: 30,
            send: true,
            notes: 0,
            model: String::new(),
            notes_with: memstore::hook::index::NotesWith::Memory,
            estimate: false,
            local: false,
            personal_skills: vec![],
            share: "me".into(),
            project_skills: project_skills.map(String::from),
            skip_repos: vec![skip.into()],
            open: false,
        })
        .await
        .unwrap()
    };
    index(None, "app").await;
    index(Some("org"), "side").await;
    let reads = async |who: &str| skills(who, json!({"op": "imported"})).await.1.to_string();
    let t = Instant::now();
    while !reads(&carol).await.contains("runbook") {
        assert!(
            t.elapsed() < Duration::from_secs(15),
            "the skill Bob shared never reached Carol"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for (who, name) in [(&carol, "Carol"), (&bob, "Bob")] {
        let v = reads(who).await;
        assert!(
            !v.contains("sideline"),
            "no one was named for it, {name}: {v}"
        );
        assert!(!v.contains("\"mine\""), "his own, never named, {name}: {v}");
    }
}
