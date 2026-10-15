//! Offboarding, end to end, on a real `memstore serve` over HTTP and a local catalog: two orgs, `acme`
//! (team `a1`) and `globex`, filled with memories that each carry a tag no other memory has. Then:
//!
//! - `memstore org export acme` (the operator, through the CLI) and the `/admin` export as acme's admin:
//!   acme's facts, entities and episodes, nothing of globex's, no key or key hash;
//! - callers who must be refused are: globex's admin forgetting an acme member, a plain member forgetting
//!   anyone, acme's admin deleting acme, acme's admin exporting globex, a service key exporting;
//! - acme's admin forgets carol: her episodes are gone from search, queries and episode reads, and from
//!   every file in the warehouse and the search index; everyone else's memory stays; a tombstone is in
//!   acme's audit and carol no longer belongs to acme;
//! - an org deleted only in the directory (a delete that stopped halfway) can't be created again until
//!   `org delete` is run again, which finishes it;
//! - `memstore org delete acme --confirm acme` (the operator): acme's key and people are refused, its
//!   tags are in no file under the warehouse or the index, its rows are gone from the audit and key usage
//!   tables, and globex is untouched;
//! - on a catalog that can't rename a table, put a second table at one location, or delete a purged table's
//!   files (as some REST catalogs can't), a forget and a delete are refused before anything changes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use http_body_util::Full;
use hyper::body::Bytes;
use iceberg::table::Table;
use iceberg::{NamespaceIdent, TableIdent};
use memstore::audit::{Entry, Kind};
use memstore::auth::{self, OidcConfig, TokenAuth};
use memstore::people::directory::Event;
use memstore::server::{Options, serve_with};
use memstore::{AclTarget, Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const CLIENT_ID: &str = "memstore-cli";
const ADMIN_KEY: &str = "msk_platform_admin_for_offboarding";
const ALICE_FILE_KEY: &str = "msk_plain_file_key_in_alices_name";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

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
    // Bound here, not picked and then re-bound: a test running alongside could take a port in between.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let issuer = format!("http://127.0.0.1:{port}");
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

/// A POST with `bearer`: the HTTP status and the raw answer.
async fn post(url: &str, bearer: &str, body: &Value) -> (u16, String) {
    let r = CLIENT
        .post(url)
        .bearer_auth(bearer)
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

/// `/admin` as `bearer`.
async fn admin_as(s: &str, bearer: &str, req: Value) -> (u16, String) {
    post(&format!("{s}/admin"), bearer, &req).await
}

/// `/admin` as the operator; must succeed.
async fn admin(s: &str, req: Value) -> Value {
    let (status, body) = admin_as(s, ADMIN_KEY, req.clone()).await;
    assert_eq!(status, 200, "{req}: {body}");
    serde_json::from_str(&body).unwrap()
}

/// The `memstore` binary with its own config dir.
fn memstore(home: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(args)
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env("MEMSTORE_CONFIG_DIR", home)
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `remember_memory` over MCP as `bearer` into the selection `sel`: the new episode's id.
async fn remember(s: &str, sel: &str, bearer: &str, text: &str) -> String {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "remember_memory", "arguments": {"source": "notes", "body": text}}});
    let (_, raw) = post(&format!("{s}/mcp{sel}"), bearer, &call).await;
    let v: Value = serde_json::from_str(&raw).unwrap();
    let t = v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(t.contains("remembered in"), "{raw}");
    t.split("episode ")
        .nth(1)
        .and_then(|t| t.split(',').next())
        .unwrap()
        .to_string()
}

/// Everything `bearer` gets back from every read path of selection `sel`: search, facts and passage
/// queries, and the episodes `ids`, as one text. `None` when the selection is refused.
async fn reads(s: &str, sel: &str, bearer: &str, ids: &[&str]) -> Option<String> {
    let mut out = String::new();
    let mut paths = vec![
        ("/search", json!({"data": [[0, "owner note deal", 50, -1]]})),
        (
            "/query",
            json!({"data": [[0, {"find": "facts", "time": "all", "limit": 500}]]}),
        ),
        (
            "/query",
            json!({"data": [[0, {"find": "passages", "text": "note owner", "limit": 100}]]}),
        ),
    ];
    for id in ids {
        paths.push(("/episode", json!({"data": [[0, id]]})));
    }
    for (path, body) in paths {
        let (status, text) = post(&format!("{s}{path}{sel}"), bearer, &body).await;
        if status == 401 || status == 403 {
            return None;
        }
        assert_eq!(status, 200, "{path}{sel}: {text}");
        out.push_str(&text);
    }
    let call = |name: &str, args: Value| json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}});
    let mut tools = vec![call("search_memory", json!({"query": "owner note deal"}))];
    for id in ids {
        tools.push(call("get_episode", json!({"episode_id": id})));
    }
    for c in tools {
        let (status, text) = post(&format!("{s}/mcp{sel}"), bearer, &c).await;
        if status == 401 || status == 403 {
            return None;
        }
        out.push_str(&text);
    }
    Some(out)
}

/// Waits until `check` holds for what `bearer` reads (within the servers' staleness window).
async fn until(
    s: &str,
    sel: &str,
    bearer: &str,
    ids: &[&str],
    what: &str,
    check: impl Fn(&Option<String>) -> bool,
) {
    let t = Instant::now();
    loop {
        let got = reads(s, sel, bearer, ids).await;
        if check(&got) {
            return;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "{what}: {got:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Every file under `root` whose bytes hold `tag`.
fn files_with(root: &Path, tag: &str) -> Vec<PathBuf> {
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
            } else if let Ok(bytes) = std::fs::read(&p)
                && bytes.windows(tag.len()).any(|w| w == tag.as_bytes())
            {
                out.push(p);
            }
        }
    }
    out
}

/// A memory written straight to the catalog (as ingest would): an episode holding `tag` and a fact whose
/// entity and value carry it. Returns the episode id.
async fn seed(store: &Store, scope: &Scope, tag: &str) -> String {
    store.ensure_scope(scope).await.unwrap();
    let ep = Episode::new("note", format!("{tag} owner note").as_bytes(), &["*"]);
    let id = ep.episode_id.clone();
    let f = Fact::new(&format!("deal:{tag}"), "owner", tag).from_episodes(&[&ep]);
    store.commit(scope, "test", &[ep], &[f]).await.unwrap();
    id
}

/// A fact extracted from episodes already committed (as extraction would): entity and value carry `tag`.
async fn extract(store: &Store, scope: &Scope, tag: &str, from: &[&str]) {
    let mut f = Fact::new(&format!("deal:{tag}"), "owner", tag);
    f.source_episodes = from.iter().map(|s| s.to_string()).collect();
    store.commit(scope, "extractor", &[], &[f]).await.unwrap();
}

/// Bring every scope's fact and passage index up to date, so the index holds what the tables hold.
async fn index(store: &Store, scopes: &[Scope]) {
    for s in scopes {
        memstore::search::update(store, s).await.unwrap();
        memstore::search::passages::update(store, s).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_org_is_exported_a_person_forgotten_and_an_org_deleted_for_good() {
    // Its index location is set in the environment (below), which no other test may see.
    if !crate::own_process(
        "offboarding::an_org_is_exported_a_person_forgotten_and_an_org_deleted_for_good",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&warehouse).unwrap();
    // The index lives under this test's directory, so its files are checked too. Set before any store.
    unsafe { std::env::set_var("MEMSTORE_INDEX_URI", &index_dir) };
    let roots = [warehouse.as_path(), index_dir.as_path()];
    let in_files =
        |tag: &str| -> Vec<PathBuf> { roots.iter().flat_map(|r| files_with(r, tag)).collect() };

    let issuer = start_idp().await;
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    // The operator's admin key, and a plain file key the keys file gives alice's name.
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true},
                      {"id": "alicefile", "sha256": auth::hex(&sha2::Sha256::digest(ALICE_FILE_KEY.as_bytes())),
                       "user": "alice@acme.com"}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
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
            token_auth: Some(token_auth),
            audit_flush: Some(Duration::from_millis(500)),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::get(s).await.is_err() {
        assert!(
            up.elapsed() < Duration::from_secs(30),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Two orgs; acme with a team. Alice and Gary are their admins; Bob and Carol plain members.
    for change in [
        json!({"op": "create_org", "org": "acme", "admin": "alice@acme.com"}),
        json!({"op": "create_team", "org": "acme", "team": "a1"}),
        json!({"op": "invite", "org": "acme", "members": [
            {"user": "bob@acme.com"}, {"user": "carol@acme.com", "teams": ["a1"]}]}),
        json!({"op": "create_org", "org": "globex", "admin": "gary@globex.com"}),
        json!({"op": "invite", "org": "globex", "members": [{"user": "erin@globex.com"}]}),
    ] {
        admin(s, change).await;
    }
    let a_key = format!("msk_{}acmereader", uuid::Uuid::new_v4().simple());
    let b_key = format!("msk_{}globexreader", uuid::Uuid::new_v4().simple());
    admin(
        s,
        json!({"op": "create_key", "org": "acme", "name": "dash", "role": "reader", "key": a_key}),
    )
    .await;
    admin(
        s,
        json!({"op": "create_key", "org": "globex", "name": "dash", "role": "reader", "key": b_key}),
    )
    .await;
    let a_key_sha = auth::hex(&sha2::Sha256::digest(a_key.as_bytes()));
    let [alice, bob, carol, gary, erin] = [
        "alice@acme.com",
        "bob@acme.com",
        "carol@acme.com",
        "gary@globex.com",
        "erin@globex.com",
    ]
    .map(|u| id_token(&issuer, u));

    // Memory. Ingested notes in each scope; notes people wrote over MCP; facts extracted from them.
    let acme = Scope::org("acme").unwrap();
    let a1 = Scope::team("acme", "a1").unwrap();
    let globex = Scope::org("globex").unwrap();
    let org_note = seed(&store, &acme, "xqorgalpha").await;
    let team_note = seed(&store, &a1, "xqteamalpha").await;
    let b_note = seed(&store, &globex, "xqorgbeta").await;
    // An acme episode only Bob may read (its ACL names him alone), and a fact from it.
    let secret = Episode::new("note", b"xqbobsecret owner note", &["user:bob@acme.com"]);
    let secret_fact =
        Fact::new("deal:xqbobsecret", "owner", "xqbobsecret").from_episodes(&[&secret]);
    store
        .commit(&acme, "test", &[secret], &[secret_fact])
        .await
        .unwrap();
    // An acme message, and a fact from it, that its source then deleted: in no export.
    let deleted = Episode::new("slack:C9:1.0", b"xqdeleted owner note", &["group:acme"]);
    let deleted_fact = Fact::new("deal:xqdeleted", "owner", "xqdeleted").from_episodes(&[&deleted]);
    store
        .commit(
            &acme,
            "test",
            std::slice::from_ref(&deleted),
            std::slice::from_ref(&deleted_fact),
        )
        .await
        .unwrap();
    store
        .retract_episodes(&acme, "test", &AclTarget::Source("slack:C9:1.0".into()))
        .await
        .unwrap();
    let carol_team = remember(s, "?org=acme&team=a1", &carol, "xqcarolteam owner note").await;
    let carol_org = remember(s, "?org=acme", &carol, "xqcarolorg owner note").await;
    let bob_org = remember(s, "?org=acme", &bob, "xqbobkeeps owner note").await;
    let erin_org = remember(s, "?org=globex", &erin, "xqerinbeta owner note").await;
    extract(&store, &a1, "xqcarolfact", &[&carol_team]).await;
    extract(&store, &acme, "xqbobfact", &[&bob_org]).await;
    // Cites both: once Carol's episode is gone nobody may read it (a fact needs every source), so it goes.
    extract(&store, &acme, "xqmixedfact", &[&carol_org, &bob_org]).await;
    index(&store, &[acme.clone(), a1.clone(), globex.clone()]).await;
    let carol_tags = ["xqcarolteam", "xqcarolorg", "xqcarolfact", "xqmixedfact"];
    let acme_tags = [
        "xqorgalpha",
        "xqteamalpha",
        "xqbobkeeps",
        "xqbobfact",
        "xqbobsecret",
    ];
    let globex_tags = ["xqorgbeta", "xqerinbeta"];
    // The file scan sees what is stored (else every "in no file" below would hold trivially).
    for t in carol_tags.iter().chain(&acme_tags).chain(&globex_tags) {
        assert!(!in_files(t).is_empty(), "{t} should be in the warehouse");
    }
    let acme_ids = [org_note.as_str(), bob_org.as_str(), carol_org.as_str()];
    let a1_ids = [team_note.as_str(), carol_team.as_str()];
    let b_ids = [b_note.as_str(), erin_org.as_str()];
    until(s, "?org=acme", &bob, &acme_ids, "bob reads acme", |r| {
        r.as_ref().is_some_and(|r| {
            [
                "xqorgalpha",
                "xqbobkeeps",
                "xqcarolorg",
                "xqbobfact",
                "xqmixedfact",
            ]
            .iter()
            .all(|t| r.contains(t))
        })
    })
    .await;
    until(
        s,
        "?org=acme&team=a1",
        &carol,
        &a1_ids,
        "carol reads a1",
        |r| {
            r.as_ref().is_some_and(|r| {
                ["xqteamalpha", "xqcarolteam", "xqcarolfact"]
                    .iter()
                    .all(|t| r.contains(t))
            })
        },
    )
    .await;
    // Acme's key reads acme (so its use is in the audit and key usage tables).
    until(s, "", &a_key, &acme_ids, "acme's key reads acme", |r| {
        r.as_ref().is_some_and(|r| r.contains("xqorgalpha"))
    })
    .await;

    // Export, by the operator through the CLI: everything of acme's, nothing else, no keys.
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (ok, out, err) = memstore(
        &home,
        &["auth", "login", "--server", s, "--api-key", ADMIN_KEY],
    );
    assert!(ok, "{out}{err}");
    let export = dir.path().join("export");
    let (ok, out, err) = memstore(
        &home,
        &["org", "export", "acme", "--out", export.to_str().unwrap()],
    );
    assert!(ok, "{out}{err}");
    let read = |p: &str| std::fs::read_to_string(export.join(p)).unwrap();
    let (org_facts, org_eps, team_facts, team_eps, entities) = (
        read("org/facts.jsonl"),
        read("org/episodes.jsonl"),
        read("team-a1/facts.jsonl"),
        read("team-a1/episodes.jsonl"),
        read("org/entities.jsonl"),
    );
    for t in ["xqorgalpha", "xqbobfact", "xqmixedfact"] {
        assert!(org_facts.contains(t), "{t} in {org_facts}");
    }
    for t in ["xqorgalpha", "xqbobkeeps", "xqcarolorg", "xqbobsecret"] {
        assert!(org_eps.contains(t), "{t} in {org_eps}");
    }
    assert!(org_facts.contains("xqbobsecret"), "{org_facts}");
    assert!(team_facts.contains("xqteamalpha") && team_facts.contains("xqcarolfact"));
    assert!(team_eps.contains("xqteamalpha") && team_eps.contains("xqcarolteam"));
    assert!(entities.contains("deal:xqbobfact"), "{entities}");
    assert!(org_eps.contains(&format!("mcp:remember_memory:{}:notes", "bob@acme.com")));
    let everything: String = [&org_facts, &org_eps, &team_facts, &team_eps, &entities]
        .iter()
        .map(|s| s.as_str())
        .collect();
    for t in globex_tags {
        assert!(!everything.contains(t), "globex's {t} exported with acme");
    }
    assert!(
        !everything.contains("xqdeleted"),
        "a deleted message exported"
    );
    assert!(
        !everything.contains(&a_key_sha) && !everything.contains("msk_"),
        "a key in the export"
    );
    // Acme's admin exports what she may read, as every read path gives it to her: the org's scope, not
    // team a1 (she isn't in it: a team is isolated from its org's admins), not the episode only Bob may
    // read nor the fact drawn from it.
    let (status, body) = admin_as(s, &alice, json!({"op": "export_org", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    for t in ["xqorgalpha", "xqbobkeeps", "xqcarolorg", "xqbobfact"] {
        assert!(body.contains(t), "{t} not in acme's admin's export: {body}");
    }
    for t in [
        "xqorgbeta",
        "xqteamalpha",
        "xqcarolteam",
        "xqcarolfact",
        "xqbobsecret",
        "team-a1",
    ] {
        assert!(!body.contains(t), "{t} in acme's admin's export: {body}");
    }

    // Refused: acme's admin exporting globex, a service key exporting its own org, globex's admin
    // forgetting an acme member (naming acme, or naming no org), a plain member forgetting anyone,
    // acme's admin deleting acme.
    let refusals = [
        (&alice, json!({"op": "export_org", "org": "globex"})),
        (&a_key, json!({"op": "export_org", "org": "acme"})),
        (
            &a_key,
            json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
        ),
        (
            &a_key,
            json!({"op": "delete_org", "org": "acme", "confirm": "acme"}),
        ),
        (
            &ALICE_FILE_KEY.to_string(),
            json!({"op": "export_org", "org": "acme"}),
        ),
        (
            &ALICE_FILE_KEY.to_string(),
            json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
        ),
        (
            &gary,
            json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
        ),
        (
            &gary,
            json!({"op": "forget_user", "user": "carol@acme.com"}),
        ),
        (
            &bob,
            json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"}),
        ),
        (
            &carol,
            json!({"op": "forget_user", "user": "bob@acme.com", "org": "acme"}),
        ),
        (
            &alice,
            json!({"op": "delete_org", "org": "acme", "confirm": "acme"}),
        ),
        (&a_key, json!({"op": "purge_retracted", "org": "acme"})),
        (
            &ALICE_FILE_KEY.to_string(),
            json!({"op": "purge_retracted", "org": "acme"}),
        ),
        (&gary, json!({"op": "purge_retracted", "org": "acme"})),
        (&bob, json!({"op": "purge_retracted", "org": "acme"})),
    ];
    for (who, req) in &refusals {
        let (status, body) = admin_as(s, who, req.clone()).await;
        assert_eq!(status, 403, "{req} should be refused: {body}");
        assert!(!body.contains("xq"), "{body}");
    }
    // An org that doesn't exist is refused the same way as another's: no probing for org names.
    for req in [
        json!({"op": "export_org", "org": "nosuchorg"}),
        json!({"op": "forget_user", "user": "carol@acme.com", "org": "nosuchorg"}),
        json!({"op": "purge_retracted", "org": "nosuchorg"}),
    ] {
        let (status, body) = admin_as(s, &alice, req.clone()).await;
        assert_eq!(status, 403, "{req} should be refused: {body}");
        assert!(
            body.contains("only its admins may") && !body.contains("no org"),
            "{req} tells whether the org exists: {body}"
        );
    }
    // Globex's admin forgetting in globex finds nothing of an acme member's there, and touches no acme memory.
    let (status, body) = admin_as(
        s,
        &gary,
        json!({"op": "forget_user", "user": "carol@acme.com", "org": "globex"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("0 episodes"), "{body}");
    // Acme's admin forgetting globex's admin touches acme only: Gary still runs globex.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "forget_user", "user": "gary@globex.com", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = admin_as(s, &gary, json!({"op": "export_org", "org": "globex"})).await;
    assert!(status == 200 && body.contains("xqorgbeta"), "{body}");
    // Nothing was refused into happening.
    until(
        s,
        "?org=acme&team=a1",
        &carol,
        &a1_ids,
        "carol still reads a1",
        |r| r.as_ref().is_some_and(|r| r.contains("xqcarolteam")),
    )
    .await;
    for t in carol_tags {
        assert!(!in_files(t).is_empty(), "{t} gone after refusals");
    }

    assert!(
        !in_files("xqdeleted").is_empty(),
        "a retracted message stays stored until a purge"
    );

    // Acme's admin purges what acme's sources deleted: the message and its fact leave every file, the rest
    // of acme's memory stays, and running it again finds nothing.
    let (status, body) = admin_as(s, &alice, json!({"op": "purge_retracted", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    let done: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(done["purged"]["episodes"], 1, "{body}");
    assert_eq!(done["purged"]["facts"], 1, "{body}");
    assert_eq!(in_files("xqdeleted"), Vec::<PathBuf>::new());
    for t in acme_tags.iter().chain(&carol_tags) {
        assert!(!in_files(t).is_empty(), "{t} went with a purge");
    }
    let (status, body) = admin_as(s, &alice, json!({"op": "purge_retracted", "org": "acme"})).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""episodes":0"#), "{body}");
    // A late retry of the purged message is still retracted.
    store
        .commit(
            &acme,
            "test",
            std::slice::from_ref(&deleted),
            &[deleted_fact],
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    until(
        s,
        "?org=acme",
        &bob,
        &[deleted.episode_id.as_str(), org_note.as_str()],
        "acme after a late retry",
        |r| {
            r.as_ref()
                .is_some_and(|r| !r.contains("xqdeleted") && r.contains("xqorgalpha"))
        },
    )
    .await;

    // Acme's admin forgets Carol.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "forget_user", "user": "Carol@acme.com", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let done: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(done["forgotten"]["acme"]["episodes"], 2, "{body}");
    assert_eq!(done["forgotten"]["acme"]["facts"], 2, "{body}");
    // Gone from every read path, for everyone; the rest of acme's memory stays.
    until(s, "?org=acme", &bob, &acme_ids, "acme after forget", |r| {
        r.as_ref().is_some_and(|r| {
            carol_tags.iter().all(|t| !r.contains(t))
                && ["xqorgalpha", "xqbobkeeps", "xqbobfact"]
                    .iter()
                    .all(|t| r.contains(t))
        })
    })
    .await;
    until(
        s,
        "?org=acme",
        &alice,
        &acme_ids,
        "alice, acme after forget",
        |r| {
            r.as_ref().is_some_and(|r| {
                carol_tags.iter().all(|t| !r.contains(t)) && r.contains("xqbobkeeps")
            })
        },
    )
    .await;
    // Carol no longer belongs to acme or its team.
    until(
        s,
        "?org=acme&team=a1",
        &carol,
        &a1_ids,
        "carol refused",
        |r| r.is_none(),
    )
    .await;
    // Dan joins a1 to check the team's memory: Carol's note and the fact from it are gone, the rest stays.
    admin(
        s,
        json!({"op": "add_to_team", "org": "acme", "team": "a1", "users": ["dan@acme.com"]}),
    )
    .await;
    let dan = id_token(&issuer, "dan@acme.com");
    until(
        s,
        "?org=acme&team=a1",
        &dan,
        &a1_ids,
        "a1 after forget",
        |r| {
            r.as_ref().is_some_and(|r| {
                carol_tags.iter().all(|t| !r.contains(t)) && r.contains("xqteamalpha")
            })
        },
    )
    .await;
    // And from every file: tables, old snapshots, bodies, the search index.
    for t in carol_tags {
        assert!(
            in_files(t).is_empty(),
            "{t} still stored: {:?}",
            in_files(t)
        );
    }
    for t in acme_tags.iter().chain(&globex_tags) {
        assert!(!in_files(t).is_empty(), "{t} lost by forgetting carol");
    }
    // Globex reads as before.
    until(
        s,
        "?org=globex",
        &erin,
        &b_ids,
        "globex after forget",
        |r| {
            r.as_ref()
                .is_some_and(|r| r.contains("xqorgbeta") && r.contains("xqerinbeta"))
        },
    )
    .await;
    // The tombstone: in acme's audit, who forgot whom, with counts and no content.
    let audit = admin(
        s,
        json!({"op": "audit", "org": "acme", "kind": "change", "since_secs": 3600}),
    )
    .await;
    let tomb = audit["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| {
            e["detail"]
                .as_str()
                .unwrap_or("")
                .starts_with("forget carol@acme.com in acme")
        })
        .unwrap_or_else(|| panic!("no tombstone: {audit}"));
    assert_eq!(tomb["actor"], "alice@acme.com", "{tomb}");
    assert!(!audit.to_string().contains("xq"), "{audit}");

    // A delete that stopped after the directory change: initech is gone from the directory, its memory
    // still stored. Its name can't be taken until the delete is run again, which finishes it.
    admin(
        s,
        json!({"op": "create_org", "org": "initech", "admin": "ida@initech.com"}),
    )
    .await;
    seed(&store, &Scope::org("initech").unwrap(), "xqinitech").await;
    let mut halfway = Event {
        at: 0,
        actor: "svc:platform".into(),
        op: "org.delete".into(),
        org: "initech".into(),
        team: None,
        user: None,
        role: None,
        detail: None,
        version: memstore::people::directory::EVENT_VERSION,
    };
    halfway.at = chrono::Utc::now().timestamp_micros();
    store.append_directory(&[halfway]).await.unwrap();
    let (status, body) = admin_as(
        s,
        ADMIN_KEY,
        json!({"op": "create_org", "org": "initech", "admin": "eve@initech.com"}),
    )
    .await;
    assert!(status == 403 && body.contains("isn't purged yet"), "{body}");
    assert!(!in_files("xqinitech").is_empty());
    let (ok, out, err) = memstore(&home, &["org", "delete", "initech", "--confirm", "initech"]);
    assert!(
        ok && out.contains("purge the memory of org initech"),
        "{out}{err}"
    );
    assert!(
        in_files("xqinitech").is_empty(),
        "{:?}",
        in_files("xqinitech")
    );
    // A server whose directory lagged wrote to initech after the purge. Taking the name again purges
    // that first: the new initech starts with nothing of the old one's.
    let lagging = Store::new(catalog.clone());
    seed(&lagging, &Scope::org("initech").unwrap(), "xqlatewrite").await;
    assert!(!in_files("xqlatewrite").is_empty());
    admin(
        s,
        json!({"op": "create_org", "org": "initech", "admin": "ivy@initech.com"}),
    )
    .await;
    assert!(
        in_files("xqlatewrite").is_empty(),
        "{:?}",
        in_files("xqlatewrite")
    );
    let ivy = id_token(&issuer, "ivy@initech.com");
    until(s, "?org=initech", &ivy, &[], "a new initech", |r| {
        r.as_ref().is_some_and(|r| !r.contains("xqlatewrite"))
    })
    .await;

    // Acme is deleted by the operator: only with its name repeated.
    let (ok, _, err) = memstore(&home, &["org", "delete", "acme"]);
    assert!(!ok && err.contains("--confirm acme"), "{err}");
    let (ok, _, err) = memstore(&home, &["org", "delete", "acme", "--confirm", "acmee"]);
    assert!(!ok && err.contains("--confirm acme"), "{err}");
    let (ok, out, err) = memstore(&home, &["org", "delete", "acme", "--confirm", "acme"]);
    assert!(ok, "{out}{err}");
    assert!(
        out.contains("delete org acme") && out.contains("purge the memory of org acme"),
        "{out}"
    );
    // Its key and its people are refused; nothing of it is readable.
    for (who, sel) in [
        (&a_key, ""),
        (&a_key, "?org=acme"),
        (&alice, "?org=acme"),
        (&bob, "?org=acme"),
        (&dan, "?org=acme&team=a1"),
    ] {
        until(s, sel, who, &acme_ids, "refused after delete", |r| {
            r.is_none()
        })
        .await;
    }
    // Its tags are in no file under the warehouse or the index.
    for t in acme_tags.iter().chain(&carol_tags) {
        assert!(
            in_files(t).is_empty(),
            "{t} still stored: {:?}",
            in_files(t)
        );
    }
    // Its rows are gone from the audit and key usage tables (read with a fresh store, no cache).
    let fresh = Store::new(catalog.clone());
    assert!(
        !fresh.key_usage().await.unwrap().contains_key(&a_key_sha),
        "acme's key usage kept"
    );
    let rows = fresh.audit_rows().await.unwrap();
    assert!(
        !rows.iter().any(|e| e.org.as_deref() == Some("acme")),
        "acme's audit rows kept"
    );
    // The delete itself is in the audit, under no org.
    assert!(
        rows.iter().any(|e| e.org.is_none()
            && e.detail
                .as_deref()
                .is_some_and(|d| d.starts_with("delete org acme"))),
        "no audit row for the delete"
    );
    // Globex is untouched: its people and key read all of it, its files are all there.
    until(
        s,
        "?org=globex",
        &erin,
        &b_ids,
        "globex after delete",
        |r| {
            r.as_ref()
                .is_some_and(|r| r.contains("xqorgbeta") && r.contains("xqerinbeta"))
        },
    )
    .await;
    until(s, "", &b_key, &b_ids, "globex's key after delete", |r| {
        r.as_ref().is_some_and(|r| r.contains("xqorgbeta"))
    })
    .await;
    for t in globex_tags {
        assert!(!in_files(t).is_empty(), "{t} lost deleting acme");
    }
    // The name is free again, and a new acme reads nothing of the old one.
    admin(
        s,
        json!({"op": "create_org", "org": "acme", "admin": "zed@acme.com"}),
    )
    .await;
    let zed = id_token(&issuer, "zed@acme.com");
    until(s, "?org=acme", &zed, &acme_ids, "a new acme", |r| {
        r.as_ref()
            .is_some_and(|r| acme_tags.iter().chain(&carol_tags).all(|t| !r.contains(t)))
    })
    .await;
    // A server whose directory still held the old acme flushes what it recorded for it after the purge
    // and the new acme's creation: a sign-in, a refusal and a key's use, all this hour.
    let old_acme = store
        .directory_events()
        .await
        .unwrap()
        .iter()
        .filter(|e| e.org == "acme" && e.op == "org.create")
        .map(|e| e.at)
        .min()
        .unwrap();
    let now = chrono::Utc::now().timestamp_micros();
    let late = |kind: Kind, actor: &str| Entry {
        at: now,
        kind,
        org: Some("acme".into()),
        actor: actor.into(),
        scope: Some("acme".into()),
        path: Some("/search".into()),
        detail: None,
        status: None,
        count: 1,
        reads: 1,
        writes: 0,
        incarnation: Some(old_acme),
    };
    let mut key_row = late(Kind::Key, "key:acme/dash");
    key_row.at = now.div_euclid(3_600_000_000) * 3_600_000_000;
    lagging
        .append_audit(&[
            late(Kind::Signin, "alice@acme.com"),
            late(Kind::Refusal, "bob@acme.com"),
            key_row,
        ])
        .await
        .unwrap();
    // Nor its audit: the new acme's admin sees the new org's history only, never who ran the old one,
    // whom it forgot or which keys it had (the directory's log keeps the old org's changes forever),
    // whenever a server wrote it.
    let (status, body) = admin_as(
        s,
        &zed,
        json!({"op": "audit", "org": "acme", "since_secs": 86_400}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let events: Value = serde_json::from_str(&body).unwrap();
    let events = events["events"].as_array().unwrap();
    // The new acme's own rows are there: its creation, and zed's sign-in this server recorded for it.
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "signin" && e["actor"] == "zed@acme.com"),
        "{body}"
    );
    for old in ["alice@acme.com", "carol@acme.com", "bob@acme.com", "dash"] {
        assert!(
            !body.contains(old),
            "the old acme's {old} in the new one's audit: {body}"
        );
    }
    // And the old acme's admin reads nothing of the new one's.
    let (status, body) = admin_as(
        s,
        &alice,
        json!({"op": "audit", "org": "acme", "since_secs": 86_400}),
    )
    .await;
    assert_eq!(status, 403, "{body}");
}

/// What the stand-in catalog below can't do.
const CAN_ALL: u8 = 0;
const NO_RENAME: u8 = 1;
/// No table created at a location given to it (memstore gives one only to put a table where another is).
const NO_SHARED_LOCATION: u8 = 2;
/// A purge drops the table and keeps its files (a soft delete, or a purge done later).
const SOFT_PURGE: u8 = 3;

/// A catalog without some of what a table rewrite needs, as some REST catalogs are: the local catalog, with
/// renames, creates at a given location or purges refused or watered down as `mode` says.
#[derive(Debug)]
struct Limited {
    inner: Arc<dyn iceberg::Catalog>,
    mode: Arc<AtomicU8>,
}

impl Limited {
    fn mode(&self) -> u8 {
        self.mode.load(Ordering::SeqCst)
    }
}

fn unsupported(what: &str) -> iceberg::Error {
    iceberg::Error::new(
        iceberg::ErrorKind::FeatureUnsupported,
        format!("{what} is not supported by this catalog"),
    )
}

#[async_trait::async_trait]
impl iceberg::Catalog for Limited {
    async fn list_namespaces(
        &self,
        parent: Option<&NamespaceIdent>,
    ) -> iceberg::Result<Vec<NamespaceIdent>> {
        self.inner.list_namespaces(parent).await
    }
    async fn create_namespace(
        &self,
        ns: &NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<iceberg::Namespace> {
        self.inner.create_namespace(ns, props).await
    }
    async fn get_namespace(&self, ns: &NamespaceIdent) -> iceberg::Result<iceberg::Namespace> {
        self.inner.get_namespace(ns).await
    }
    async fn namespace_exists(&self, ns: &NamespaceIdent) -> iceberg::Result<bool> {
        self.inner.namespace_exists(ns).await
    }
    async fn update_namespace(
        &self,
        ns: &NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        self.inner.update_namespace(ns, props).await
    }
    async fn drop_namespace(&self, ns: &NamespaceIdent) -> iceberg::Result<()> {
        self.inner.drop_namespace(ns).await
    }
    async fn list_tables(&self, ns: &NamespaceIdent) -> iceberg::Result<Vec<TableIdent>> {
        self.inner.list_tables(ns).await
    }
    async fn create_table(
        &self,
        ns: &NamespaceIdent,
        creation: iceberg::TableCreation,
    ) -> iceberg::Result<Table> {
        if self.mode() == NO_SHARED_LOCATION && creation.location.is_some() {
            return Err(unsupported("a table at a location another table holds"));
        }
        self.inner.create_table(ns, creation).await
    }
    async fn load_table(&self, table: &TableIdent) -> iceberg::Result<Table> {
        self.inner.load_table(table).await
    }
    async fn drop_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        self.inner.drop_table(table).await
    }
    async fn purge_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        match self.mode() {
            SOFT_PURGE => self.inner.drop_table(table).await,
            _ => self.inner.purge_table(table).await,
        }
    }
    async fn table_exists(&self, table: &TableIdent) -> iceberg::Result<bool> {
        self.inner.table_exists(table).await
    }
    async fn rename_table(&self, src: &TableIdent, dest: &TableIdent) -> iceberg::Result<()> {
        if self.mode() == NO_RENAME {
            return Err(unsupported("renaming a table"));
        }
        self.inner.rename_table(src, dest).await
    }
    async fn register_table(&self, table: &TableIdent, location: String) -> iceberg::Result<Table> {
        self.inner.register_table(table, location).await
    }
    async fn update_table(&self, commit: iceberg::TableCommit) -> iceberg::Result<Table> {
        self.inner.update_table(commit).await
    }
}

/// On a catalog that can't rewrite a table (no rename, no second table at one location, or a purge that
/// keeps the files), forgetting a person and deleting an org are refused before anything changes, saying
/// what the catalog can't do, instead of stopping halfway with the person already out of the org. Callers
/// who may not forget or delete are refused for that first. Once the catalog can, both go through.
#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_that_cant_rewrite_tables_refuses_forget_and_delete_up_front() {
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    std::fs::create_dir_all(&warehouse).unwrap();
    let issuer = start_idp().await;
    let local = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let mode = Arc::new(AtomicU8::new(CAN_ALL));
    let catalog: Arc<dyn iceberg::Catalog> = Arc::new(Limited {
        inner: local,
        mode: mode.clone(),
    });
    let set = |m: u8| mode.store(m, Ordering::SeqCst);
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let token_auth = TokenAuth::new(Some(&keys.to_string()), None)
        .unwrap()
        .allow_local_issuers()
        .with_oidc(
            OidcConfig::discover(&issuer, vec![CLIENT_ID.into()])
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
            token_auth: Some(token_auth),
            ..Default::default()
        },
    ));
    let s = format!("http://127.0.0.1:{port}");
    let s = s.as_str();
    let up = Instant::now();
    while reqwest::get(s).await.is_err() {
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
        admin(s, change).await;
    }
    let [alice, bob, carol] =
        ["alice@acme.com", "bob@acme.com", "carol@acme.com"].map(|u| id_token(&issuer, u));
    let note = remember(s, "?org=acme", &carol, "xqcarolkept owner note").await;
    let ids = [note.as_str()];
    let forget = json!({"op": "forget_user", "user": "carol@acme.com", "org": "acme"});
    let delete = json!({"op": "delete_org", "org": "acme", "confirm": "acme"});

    for (m, step) in [
        (NO_RENAME, "can't rename a table"),
        (
            NO_SHARED_LOCATION,
            "can't create a table at the location another table holds",
        ),
        (SOFT_PURGE, "can't delete a purged table's files"),
    ] {
        set(m);
        // Refused for who they are first, whatever the catalog can do: a plain member forgetting, an org
        // admin deleting their org.
        let (status, body) = admin_as(s, &bob, forget.clone()).await;
        assert!(
            status == 403 && body.contains("only its admins may"),
            "{body}"
        );
        let (status, body) = admin_as(s, &alice, delete.clone()).await;
        assert!(
            status == 403 && body.contains("may not change org acme"),
            "{body}"
        );
        // Acme's admin forgetting Carol, the operator deleting acme: refused up front, saying why.
        for (who, req) in [(alice.as_str(), &forget), (ADMIN_KEY, &delete)] {
            let (status, body) = admin_as(s, who, req.clone()).await;
            assert_eq!(status, 403, "{req}: {body}");
            assert!(
                body.contains(step) && body.contains("nothing was changed"),
                "{body}"
            );
        }
        // Nothing changed: Carol is still in acme and reads her note, its bytes are stored, acme is
        // there, and the probe left no table behind.
        let events = Store::new(catalog.clone())
            .directory_events()
            .await
            .unwrap();
        let changed: Vec<_> = events
            .iter()
            .filter(|e| {
                e.org == "acme"
                    && matches!(
                        e.op.as_str(),
                        "member.remove" | "member.forget" | "org.delete"
                    )
            })
            .collect();
        assert!(changed.is_empty(), "{changed:?}");
        until(
            s,
            "?org=acme",
            &carol,
            &ids,
            "carol still reads acme",
            |r| r.as_ref().is_some_and(|r| r.contains("xqcarolkept")),
        )
        .await;
        assert!(!files_with(&warehouse, "xqcarolkept").is_empty());
        let system = catalog
            .list_tables(&NamespaceIdent::new("memory_system".into()))
            .await
            .unwrap();
        assert!(
            system
                .iter()
                .all(|t| !t.name().starts_with("rewrite_probe_")),
            "{system:?}"
        );
    }

    // On a catalog that can, the same forget and delete go through.
    set(CAN_ALL);
    let (status, body) = admin_as(s, &alice, forget.clone()).await;
    assert_eq!(status, 200, "{body}");
    assert!(files_with(&warehouse, "xqcarolkept").is_empty());
    let (status, body) = admin_as(s, ADMIN_KEY, delete.clone()).await;
    assert_eq!(status, 200, "{body}");
}
