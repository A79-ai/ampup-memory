//! Browsing memory as a file tree (`/browse`), as the memory UI does it. A real `memstore serve` over HTTP on
//! a local catalog holds episodes from a knowledge base (`doc:kb-1`, `doc:kb-2`) and Slack (`slack:C09:…`,
//! plus one in private channel `C11` only bob may read), and facts drawn from them.
//!
//! Alice walks both trees from the root: `sources/doc`, `sources/slack/C09` and an episode with the facts
//! citing it, then `entities/deal/42` and its facts with their evidence, a page at a time where she asks for
//! one. Bob's private episode is nowhere in what she gets: no folder, no count, no fact, and reading it by
//! path or id is 404, as for something that doesn't exist. Bob, who may read it, finds it.
//!
//! Refused: no credential, an unknown key, a selection of an org alice isn't in, and an ingest key (it writes
//! memory, it doesn't read it).

use std::time::{Duration, Instant};

use memstore::auth::{self, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

const ADMIN_KEY: &str = "msk_operator_for_browse";
const ALICE_KEY: &str = "msk_alice_for_browse";
const BOB_KEY: &str = "msk_bob_for_browse";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn key_row(id: &str, key: &str, user: &str, admin: bool) -> Value {
    json!({"id": id, "sha256": auth::hex(&sha2::Sha256::digest(key.as_bytes())), "user": user,
           "admin": admin})
}

/// A POST with `bearer` (none: no credential): the HTTP status and the answer.
async fn post(url: &str, bearer: Option<&str>, body: &Value) -> (u16, Value) {
    let mut r = reqwest::Client::new().post(url).body(body.to_string());
    if let Some(b) = bearer {
        r = r.bearer_auth(b);
    }
    let r = r.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or(Value::Null))
}

/// One folder listing as `bearer`, which must succeed.
async fn ls(server: &str, bearer: &str, path: &[&str]) -> Value {
    ls_page(server, bearer, json!({"op": "ls", "path": path})).await
}

async fn ls_page(server: &str, bearer: &str, req: Value) -> Value {
    let (status, v) = post(&format!("{server}/browse"), Some(bearer), &req).await;
    assert_eq!(status, 200, "{req}: {v}");
    v
}

/// The children's names, in order.
fn names(v: &Value) -> Vec<String> {
    v["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect()
}

fn child<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {v}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_browses_sources_and_entities_and_sees_only_what_they_may_read() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();

    // The memory: a knowledge base, a public channel and bob's private channel.
    let doc1 = Episode::new("doc:kb-1", b"Refunds are accepted within 30 days.", &["*"]);
    let doc2 = Episode::new("doc:kb-2", b"Shipping takes 5 business days.", &["*"]);
    let m1 = Episode::new("slack:C09:1712.1", b"deal 42 is in negotiation", &["*"]);
    let m2 = Episode::new("slack:C09:1712.2", b"we won deal 42", &["*"]);
    let secret = Episode::new(
        "slack:C11:9.9",
        b"xsecretbody: deal 99 belongs to bob",
        &["user:bob@acme.com"],
    );
    let facts = vec![
        Fact::new("policy:refund", "window", "30 days").from_episodes(&[&doc1]),
        Fact::new("deal:42", "stage", "negotiation").from_episodes(&[&m1]),
        Fact::new("deal:42", "stage", "won").from_episodes(&[&m2]),
        Fact::new("deal:99", "owner", "xsecretowner").from_episodes(&[&secret]),
    ];
    let episodes = vec![
        doc1.clone(),
        doc2.clone(),
        m1.clone(),
        m2.clone(),
        secret.clone(),
    ];
    store
        .commit(&scope, "test", &episodes, &facts)
        .await
        .unwrap();
    // The knowledge base loaded a second time: the same episode and fact, committed again.
    store
        .commit(&scope, "test", std::slice::from_ref(&doc1), &facts[..1])
        .await
        .unwrap();

    let keys = json!([
        key_row("operator", ADMIN_KEY, "svc:operator", true),
        key_row("alice", ALICE_KEY, "alice@acme.com", false),
        key_row("bob", BOB_KEY, "bob@acme.com", false),
    ]);
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        scope.clone(),
        vec![],
        Options {
            catalog: Some(catalog),
            token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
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
    // The server reads a snapshot up to ~1 s old: wait until the episodes reach alice.
    let t = Instant::now();
    let root = loop {
        let root = ls(s, ALICE_KEY, &[]).await;
        if child(&root, "sources")["count"] == 4 {
            break root;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "episodes never showed: {root}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let mut seen_by_alice = vec![root.to_string()];

    // The root: both trees, counted from what alice may read (bob's episode and fact aren't in them).
    assert_eq!(names(&root), ["entities", "sources"]);
    assert_eq!(child(&root, "entities")["count"], 2, "{root}");

    // sources/: one folder per source kind, then per segment.
    let sources = ls(s, ALICE_KEY, &["sources"]).await;
    assert_eq!(names(&sources), ["doc", "slack"]);
    assert_eq!(child(&sources, "doc")["count"], 2);
    assert_eq!(
        child(&sources, "slack")["count"],
        2,
        "bob's channel counted: {sources}"
    );
    let slack = ls(s, ALICE_KEY, &["sources", "slack"]).await;
    assert_eq!(names(&slack), ["C09"], "bob's channel named: {slack}");
    let c09 = ls(s, ALICE_KEY, &["sources", "slack", "C09"]).await;
    assert_eq!(names(&c09), ["1712.1", "1712.2"]);
    let first = child(&c09, "1712.1");
    assert_eq!(first["kind"], "episode");
    assert_eq!(first["episode_id"], m1.episode_id);
    assert_eq!(first["path"], json!(["sources", "slack", "C09", "1712.1"]));
    seen_by_alice.extend([sources.to_string(), slack.to_string(), c09.to_string()]);

    // An episode: its text, where it sits in the tree and the facts that cite it.
    let (status, ep) = post(
        &format!("{s}/browse"),
        Some(ALICE_KEY),
        &json!({"op": "episode", "id": m1.episode_id}),
    )
    .await;
    assert_eq!(status, 200, "{ep}");
    assert_eq!(ep["body"], "deal 42 is in negotiation");
    assert_eq!(ep["source"], "slack:C09:1712.1");
    assert_eq!(ep["path"], json!(["sources", "slack", "C09", "1712.1"]));
    assert_eq!(ep["facts"].as_array().unwrap().len(), 1, "{ep}");
    assert_eq!(ep["facts"][0]["entity"], "deal:42");
    assert_eq!(ep["facts"][0]["value"], "negotiation");
    seen_by_alice.push(ep.to_string());

    // A page at a time: one child per page, `next` naming where the next page starts.
    let p1 = ls_page(
        s,
        ALICE_KEY,
        json!({"op": "ls", "path": ["sources", "doc"], "limit": 1}),
    )
    .await;
    assert_eq!(names(&p1), ["kb-1"]);
    assert_eq!(p1["next"], "kb-1");
    let p2 = ls_page(
        s,
        ALICE_KEY,
        json!({"op": "ls", "path": ["sources", "doc"], "limit": 1, "after": "kb-1"}),
    )
    .await;
    assert_eq!(names(&p2), ["kb-2"]);
    assert_eq!(p2["next"], Value::Null);
    assert_eq!(child(&p2, "kb-2")["episode_id"], doc2.episode_id);

    // entities/: types, then keys, then an entity's facts with their evidence.
    let types = ls(s, ALICE_KEY, &["entities"]).await;
    assert_eq!(names(&types), ["deal", "policy"]);
    // A fact committed twice is shown once.
    let refund = ls(s, ALICE_KEY, &["entities", "policy", "refund"]).await;
    assert_eq!(refund["facts"].as_array().unwrap().len(), 1, "{refund}");
    let policies = ls(s, ALICE_KEY, &["entities", "policy"]).await;
    assert_eq!(child(&policies, "refund")["count"], 1, "{policies}");
    assert_eq!(
        child(&types, "deal")["count"],
        1,
        "bob's deal counted: {types}"
    );
    let deals = ls(s, ALICE_KEY, &["entities", "deal"]).await;
    assert_eq!(names(&deals), ["42"]);
    assert_eq!(child(&deals, "42")["entity"], "deal:42");
    assert_eq!(child(&deals, "42")["count"], 2);
    let deal = ls(s, ALICE_KEY, &["entities", "deal", "42"]).await;
    // Both stages were stated at the same moment: the page orders them by fact id, a random one, so look
    // each up by its value.
    let stage = |v: &str| {
        deal["facts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["value"] == v)
            .unwrap_or_else(|| panic!("no {v} stage: {deal}"))
            .clone()
    };
    assert_eq!(deal["facts"].as_array().unwrap().len(), 2, "{deal}");
    assert_eq!(
        stage("negotiation")["source_episodes"],
        json!([m1.episode_id])
    );
    assert_eq!(stage("won")["source_episodes"], json!([m2.episode_id]));
    seen_by_alice.extend([types.to_string(), deals.to_string(), deal.to_string()]);

    // Bob's episode, asked for by path or id, is not there for alice, exactly as a path that doesn't exist.
    for req in [
        json!({"op": "ls", "path": ["sources", "slack", "C11"]}),
        json!({"op": "ls", "path": ["entities", "deal", "99"]}),
        json!({"op": "episode", "id": secret.episode_id}),
        json!({"op": "ls", "path": ["sources", "nowhere"]}),
    ] {
        let (status, v) = post(&format!("{s}/browse"), Some(ALICE_KEY), &req).await;
        assert_eq!(status, 404, "{req}: {v}");
        seen_by_alice.push(v.to_string());
    }
    for answer in &seen_by_alice {
        for hidden in ["C11", "xsecret", "deal:99", secret.episode_id.as_str()] {
            assert!(!answer.contains(hidden), "LEAK {hidden} to alice: {answer}");
        }
    }

    // Bob may read his channel: he finds it in the tree and reads it.
    let slack = ls(s, BOB_KEY, &["sources", "slack"]).await;
    assert_eq!(names(&slack), ["C09", "C11"]);
    let (status, ep) = post(
        &format!("{s}/browse"),
        Some(BOB_KEY),
        &json!({"op": "episode", "id": secret.episode_id}),
    )
    .await;
    assert_eq!(status, 200, "{ep}");
    assert!(ep["body"].as_str().unwrap().contains("xsecretbody"));
    assert_eq!(ep["facts"][0]["value"], "xsecretowner");

    // A request the caller got wrong is told so.
    for req in [
        json!({"op": "ls", "path": "sources/doc"}),
        json!({"op": "rm"}),
        json!(["ls"]),
    ] {
        let (status, v) = post(&format!("{s}/browse"), Some(ALICE_KEY), &req).await;
        assert_eq!(status, 400, "{req}: {v}");
    }
    let r = reqwest::get(format!("{s}/browse")).await.unwrap();
    assert_eq!(r.status().as_u16(), 405);

    // Refused: no credential and an unknown key (401), an org alice isn't in (403), an ingest key (403).
    let ls_root = json!({"op": "ls", "path": []});
    let (status, _) = post(&format!("{s}/browse"), None, &ls_root).await;
    assert_eq!(status, 401);
    let (status, _) = post(&format!("{s}/browse"), Some("msk_nobody"), &ls_root).await;
    assert_eq!(status, 401);
    let (status, _) = post(
        &format!("{s}/admin"),
        Some(ADMIN_KEY),
        &json!({"op": "create_org",
                           "org": "globex", "admin": "gary@globex.com"}),
    )
    .await;
    assert_eq!(status, 200);
    let (status, v) = post(&format!("{s}/browse?org=globex"), Some(ALICE_KEY), &ls_root).await;
    assert_eq!(status, 403, "{v}");
    let ingest = format!("msk_{}feed", uuid::Uuid::new_v4().simple());
    let (status, v) = post(
        &format!("{s}/admin"),
        Some(ADMIN_KEY),
        &json!({"op": "create_key",
                           "org": "globex", "name": "feed", "role": "ingest", "key": ingest}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = post(&format!("{s}/browse"), Some(&ingest), &ls_root).await;
    assert_eq!(status, 403, "{v}");
    assert!(v["error"].as_str().unwrap().contains("ingest key"), "{v}");
}

/// A server that identifies no one, on 127.0.0.1, its scopes seeded with one episode each.
async fn fixed_server(any_scope: bool, scopes: &[(Scope, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    std::mem::forget(dir);
    let store = Store::new(catalog.clone());
    for (scope, source) in scopes {
        store.ensure_scope(scope).await.unwrap();
        let ep = Episode::new(source, format!("{scope} {source}").as_bytes(), &["*"]);
        store.commit(scope, "test", &[ep], &[]).await.unwrap();
    }
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog),
            any_scope,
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

#[tokio::test(flavor = "multi_thread")]
async fn the_dev_loops_server_browses_every_scope_in_its_catalog_and_no_other_server_does() {
    let scopes = [
        (Scope::Org, "note:crm-1"),
        (Scope::Team("taubank".into()), "doc:kb-1"),
        (Scope::User("p1".into()), "note:1"),
    ];
    let scopes_req = json!({"op": "scopes"});

    // The dev loop's server lists every scope in its catalog, and reads any of them by name.
    let s = fixed_server(true, &scopes).await;
    let (status, v) = post(&format!("{s}/browse"), None, &scopes_req).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["scopes"], json!(["org", "team:taubank", "user:p1"]));
    assert_eq!(v["scope"], "org");
    let t = Instant::now();
    let kb = loop {
        let (status, v) = post(
            &format!("{s}/browse?scope=team%3Ataubank"),
            None,
            &json!({"op": "ls", "path": ["sources"]}),
        )
        .await;
        assert_eq!(status, 200, "{v}");
        if !v["children"].as_array().unwrap().is_empty() {
            break v;
        }
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "kb never showed: {v}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(names(&kb), ["doc"]);
    let (status, me) = post(&format!("{s}/me?scope=user:p1"), None, &json!({})).await;
    assert_eq!(
        (status, me["scope"].as_str()),
        (200, Some("user:p1")),
        "{me}"
    );
    // A scope the catalog doesn't hold is refused, not created.
    let (status, v) = post(&format!("{s}/browse?scope=team:nope"), None, &scopes_req).await;
    assert_eq!(status, 403, "{v}");

    // Refused: any other server reads only its own scope, and says which scopes there are as just that one.
    let s = fixed_server(false, &scopes).await;
    let (status, v) = post(&format!("{s}/browse"), None, &scopes_req).await;
    assert_eq!((status, &v["scopes"]), (200, &json!(["org"])), "{v}");
    for path in ["/browse", "/search"] {
        let (status, v) = post(&format!("{s}{path}?scope=team:taubank"), None, &scopes_req).await;
        assert_eq!(status, 403, "{path}: {v}");
    }
    // `/me` answers who the caller is either way, with the refusal instead of a scope.
    let (status, me) = post(&format!("{s}/me?scope=team:taubank"), None, &json!({})).await;
    assert_eq!((status, &me["scope"]), (200, &Value::Null), "{me}");
    assert!(
        me["refused"].as_str().unwrap().contains("serves org only"),
        "{me}"
    );

    // And it is only for a server that identifies no one: with sign-in it refuses to start.
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let keys = json!([key_row("operator", ADMIN_KEY, "svc:operator", true)]);
    let started = serve_with(
        free_port(),
        Scope::Org,
        vec![],
        Options {
            catalog: Some(catalog),
            token_auth: Some(TokenAuth::new(Some(&keys.to_string()), None).unwrap()),
            any_scope: true,
            ..Default::default()
        },
    )
    .await;
    assert!(
        started
            .unwrap_err()
            .to_string()
            .contains("identifies no one"),
        "a server with sign-in started reading any scope"
    );
}
