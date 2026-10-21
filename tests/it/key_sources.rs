//! An ingest key held to source prefixes, and `/ingest`'s `replaces_source`, end to end: a real `memstore serve`
//! over HTTP on a local catalog, every caller selecting an org (`MEMSTORE_DIRECTORY=required`).
//!
//! The rule: a key made (or later set) with source prefixes writes and retracts only sources under them; a batch
//! with one episode outside is refused whole (403), and a retract outside is refused. A key with no prefixes is as
//! before. Only an org's admins (or the operator) set a key's prefixes, never the key itself. No ingest key places
//! a standing delete: a plain `source` retract of a source with no episode yet retracts nothing and leaves the
//! source writable, while the operator may still pre-block one. An episode sent with `replaces_source` retires its
//! source's other versions in its scope, and the facts they alone support, once its batch commits.

use std::time::{Duration, Instant};

use memstore::auth::{self, TokenAuth};
use memstore::server::{Options, serve_with};
use memstore::{Episode, Fact, Principal, Scope, Store, platform};
use serde_json::{Value, json};
use sha2::Digest;

use crate::ingest_keys::{batch, post};

const ADMIN_KEY: &str = "msk_platform_admin_for_key_sources";

/// A server on a fresh local catalog, with orgs `acme` and `globex`; its URL, the store under it and the
/// catalog's directory (kept while the test runs).
async fn start() -> (String, Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let keys = json!([{"id": "platform", "sha256": auth::hex(&sha2::Sha256::digest(ADMIN_KEY.as_bytes())),
                       "user": "svc:platform", "admin": true}]);
    let auth = TokenAuth::new(Some(&keys.to_string()), None).unwrap();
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
    for org in ["acme", "globex"] {
        let change = json!({"op": "create_org", "org": org});
        let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_eq!(status, 200, "{change}: {body}");
    }
    (s, store, dir)
}

/// A new key of `org`, made by the operator with `extra` fields (`sources`).
async fn key(s: &str, org: &str, name: &str, role: &str, extra: Value) -> String {
    let k = format!("msk_{}{name}", uuid::Uuid::new_v4().simple());
    let mut change = json!({"op": "create_key", "org": org, "name": name, "role": role, "key": k});
    for (f, v) in extra.as_object().unwrap() {
        change[f] = v.clone();
    }
    let (status, body) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
    assert_eq!(status, 200, "{change}: {body}");
    k
}

/// The sources of the episodes live in `scope` now.
async fn live_sources(store: &Store, scope: &Scope) -> Vec<String> {
    let mut v: Vec<String> = store
        .current_episodes(scope)
        .await
        .unwrap()
        .into_values()
        .map(|e| e.source)
        .collect();
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ingest_key_writes_and_retracts_only_its_own_sources() {
    let (s, store, _dir) = start().await;
    let acme = Scope::org("acme").unwrap();
    let feed = key(
        &s,
        "acme",
        "feed",
        "ingest",
        json!({"sources": ["email:", "slack:acme:"]}),
    )
    .await;
    let any = key(&s, "acme", "any", "ingest", json!({})).await;
    let ingest =
        async |bearer: &str, body: &Value| post(&format!("{s}/ingest"), bearer, &[], body).await;
    let retract = async |bearer: &str, sel: &[(&str, &str)], body: Value| {
        post(&format!("{s}/retract"), bearer, sel, &body).await
    };

    // Prefixes are an ingest key's: a writer key with them, or an empty prefix, is refused.
    for (who, change) in [
        (
            "a writer key with prefixes",
            json!({"op": "create_key", "org": "acme", "name": "bot", "role": "writer",
                   "key": format!("msk_{}", "b".repeat(40)), "sources": ["email:"]}),
        ),
        (
            "an empty prefix",
            json!({"op": "set_key_sources", "org": "acme", "name": "feed", "sources": [" "]}),
        ),
        (
            "a misspelt list (never taken for any source)",
            json!({"op": "set_key_sources", "org": "acme", "name": "feed", "source": ["email:"]}),
        ),
        (
            "no such key",
            json!({"op": "set_key_sources", "org": "acme", "name": "nope", "sources": ["email:"]}),
        ),
    ] {
        let (status, v) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &change).await;
        assert_ne!(status, 200, "{who}: {v}");
    }
    // The key can't widen itself (nor can the other ingest key): keys manage nothing.
    let widen = json!({"op": "set_key_sources", "org": "acme", "name": "feed", "sources": []});
    for bearer in [&feed, &any] {
        let (status, v) = post(&format!("{s}/admin"), bearer, &[], &widen).await;
        assert_eq!(status, 403, "{v}");
    }
    // The org's view shows each key's prefixes; a key without any shows none.
    let (status, v) = post(
        &format!("{s}/admin"),
        ADMIN_KEY,
        &[],
        &json!({"op": "show", "org": "acme"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(
        v["view"]["keys"]["feed"]["sources"],
        json!(["email:", "slack:acme:"])
    );
    assert!(v["view"]["keys"]["any"].get("sources").is_none(), "{v}");

    // In its prefixes: written.
    let (status, v) = ingest(&feed, &batch("email:m1", "Meet Tuesday?", &["group:sales"])).await;
    assert_eq!(status, 200, "{v}");
    let (status, v) = ingest(
        &feed,
        &batch("slack:acme:C1:1", "shipped", &["group:sales"]),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    // One episode outside refuses the whole batch, the one inside with it.
    let mixed = json!({"episodes": [
        {"source": "email:m2", "occurred_at": 1_760_000_000_000_000i64, "acl": ["group:sales"], "body": "inside"},
        {"source": "note:deal:1", "occurred_at": 1_760_000_000_000_000i64, "acl": ["group:sales"], "body": "outside"},
    ]});
    let (status, v) = ingest(&feed, &mixed).await;
    assert_eq!(status, 403, "{v}");
    assert!(v["error"].as_str().unwrap().contains("note:deal:1"), "{v}");
    // Another org's Slack is outside too: `slack:acme:` is not `slack:`.
    let (status, v) = ingest(&feed, &batch("slack:globex:C1:1", "x", &["group:sales"])).await;
    assert_eq!(status, 403, "{v}");
    // A key with no prefixes writes any source, as before.
    let (status, v) = ingest(&any, &batch("note:deal:1", "Deal won", &["group:sales"])).await;
    assert_eq!(status, 200, "{v}");
    let crm_id = v["episode_ids"][0].as_str().unwrap().to_string();
    assert_eq!(
        live_sources(&store, &acme).await,
        ["email:m1", "note:deal:1", "slack:acme:C1:1"]
    );

    // Retracting outside its prefixes is refused, by source, by except and by episode (the episode answer is
    // the same as for one that isn't here); nothing goes.
    for body in [
        json!({"source": "note:deal:1"}),
        json!({"source": "note:deal:1", "except": []}),
        json!({"episode_id": crm_id}),
    ] {
        let (status, v) = retract(&feed, &[], body.clone()).await;
        assert_eq!(status, 403, "{body}: {v}");
    }
    let (_, v) = retract(&feed, &[], json!({"episode_id": crm_id})).await;
    assert_eq!(
        v["error"],
        format!("no episode {crm_id} this key may retract here")
    );
    assert_eq!(live_sources(&store, &acme).await.len(), 3);
    // Inside: retracted. The key with no prefixes retracts any source, as before.
    let (status, v) = retract(&feed, &[], json!({"source": "email:m1"})).await;
    assert_eq!((status, v), (200, json!({"retracted": 1})));
    let (status, v) = retract(&any, &[], json!({"source": "note:deal:1"})).await;
    assert_eq!((status, v), (200, json!({"retracted": 1})));
    assert_eq!(live_sources(&store, &acme).await, ["slack:acme:C1:1"]);

    // No standing delete from an ingest key: a source with nothing here yet retracts nothing, and the record
    // arriving after is kept.
    for bearer in [&feed, &any] {
        let (status, v) = retract(bearer, &[], json!({"source": "email:later"})).await;
        assert_eq!((status, v), (200, json!({"retracted": 0})));
    }
    let (status, _) = ingest(
        &feed,
        &batch("email:later", "arrived late", &["group:sales"]),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        live_sources(&store, &acme)
            .await
            .contains(&"email:later".to_string())
    );
    // The operator still pre-blocks one: the record arriving after stays retracted.
    let in_acme = [("x-memstore-org", "acme")];
    let (status, v) = retract(ADMIN_KEY, &in_acme, json!({"source": "email:blocked"})).await;
    assert_eq!(status, 200, "{v}");
    let (status, _) = ingest(
        &feed,
        &batch("email:blocked", "never seen", &["group:sales"]),
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        !live_sources(&store, &acme)
            .await
            .contains(&"email:blocked".to_string())
    );

    // The operator widens the key (an empty list: any source), and it writes outside its old prefixes.
    let (status, v) = post(&format!("{s}/admin"), ADMIN_KEY, &[], &widen).await;
    assert_eq!(status, 200, "{v}");
    let t = Instant::now();
    loop {
        let (status, v) = ingest(&feed, &batch("note:deal:2", "Deal lost", &["group:sales"])).await;
        if status == 200 {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(15), "{status} {v}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_episode_that_replaces_its_source_retires_the_older_versions() {
    let (s, store, _dir) = start().await;
    let acme = Scope::org("acme").unwrap();
    let globex = Scope::org("globex").unwrap();
    let feed = key(&s, "acme", "feed", "ingest", json!({"sources": ["email:"]})).await;
    let g_feed = key(&s, "globex", "feed", "ingest", json!({})).await;
    let at = 1_760_000_000_000_000i64;
    let episode = |source: &str, body: &str, replaces: bool| {
        json!({"source": source, "occurred_at": at, "acl": ["group:sales"], "body": body,
               "replaces_source": replaces})
    };
    let ingest = async |bearer: &str, eps: Vec<Value>| {
        post(
            &format!("{s}/ingest"),
            bearer,
            &[],
            &json!({"episodes": eps}),
        )
        .await
    };

    // Version 1 of two emails, another email, and the same source in globex (another scope).
    let (status, v) = ingest(
        &feed,
        vec![
            episode("email:t1", "Meet Tuesday?", false),
            episode("email:t2", "Pricing attached.", false),
            episode("email:other", "Unrelated.", false),
        ],
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert!(v.get("retired").is_none(), "{v}");
    let (status, v) = ingest(&g_feed, vec![episode("email:t1", "Meet Tuesday?", false)]).await;
    assert_eq!(status, 200, "{v}");
    // A fact the first version of email:t1 alone supports.
    let v1 = Episode::sourced("email:t1", b"Meet Tuesday?", &["group:sales"]);
    store
        .commit(
            &acme,
            "extract:test",
            &[],
            &[Fact::new("deal:D1", "meeting_proposed", "Tuesday").from_episodes(&[&v1])],
        )
        .await
        .unwrap();
    let amy = Principal::new("amy@acme.com", &["sales"]);
    assert_eq!(store.read(&acme, &amy, None).await.unwrap().len(), 1);

    // Version 2 of both emails in one batch, each replacing its source: both older versions go in one call.
    let (status, v) = ingest(
        &feed,
        vec![
            episode("email:t1", "Meet Tuesday at 3pm?", true),
            episode("email:t2", "Pricing attached, v2.", true),
        ],
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["committed"], 2, "{v}");
    assert_eq!(v["retired"], 2, "{v}");
    let v2: Vec<String> = serde_json::from_value(v["episode_ids"].clone()).unwrap();
    let mut live: Vec<String> = store
        .current_episodes(&acme)
        .await
        .unwrap()
        .into_keys()
        .collect();
    live.sort();
    let mut want = vec![
        v2[0].clone(),
        v2[1].clone(),
        Episode::sourced("email:other", b"Unrelated.", &[]).episode_id,
    ];
    want.sort();
    assert_eq!(live, want);
    // Globex's copy is another scope's: untouched.
    assert_eq!(live_sources(&store, &globex).await, ["email:t1"]);
    // The fact the old version alone supported is gone.
    let t = Instant::now();
    while !store.read(&acme, &amy, None).await.unwrap().is_empty() {
        assert!(t.elapsed() < Duration::from_secs(15), "the old fact stays");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Not a standing delete: a later version of the source is written as any is.
    let (status, _) = ingest(
        &feed,
        vec![episode("email:t1", "Meet Tuesday at 4pm?", false)],
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(live_sources(&store, &acme).await.len(), 4);
    // Replacing is held to the key's prefixes like any write: outside, the batch is refused and nothing goes.
    let (status, v) = ingest(&feed, vec![episode("note:deal:x", "x", true)]).await;
    assert_eq!(status, 403, "{v}");
    // A flag that isn't a boolean is the caller's mistake.
    let mut bad = episode("email:t1", "v3", true);
    bad["replaces_source"] = json!("yes");
    let (status, v) = ingest(&feed, vec![bad]).await;
    assert_eq!(status, 400, "{v}");
}
