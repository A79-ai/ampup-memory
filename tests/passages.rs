//! Passage search end to end on a local catalog: episodes that say which entities they are about,
//! chunked and searched by text, narrowed by `about` (ids or a sub-query) and `evidence` (source
//! and time), visible only to readers of the episode, and the same before the passage index holds
//! them (searched from memory) and after (Lance prefilters).

use memstore::schema::{self, Schema};
use memstore::{Episode, Fact, MAIN, Principal, Scope, Store, passages, platform, query, search};
use serde_json::{Value, json};

fn at(day: &str) -> i64 {
    schema::parse_instant(day).unwrap()
}

fn episode(source: &str, body: &str, acl: &[&str], about: &[&str], day: &str) -> Episode {
    let mut e = Episode::new(source, body.as_bytes(), acl).with_about(about);
    e.occurred_at = at(day);
    e
}

async fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}/wh", dir.path().display()))
        .await
        .unwrap();
    let store = Store::new(catalog).with_index_base(format!("{}/index", dir.path().display()));
    (dir, store)
}

async fn q(store: &Store, scope: &Scope, who: &Principal, query: Value) -> Value {
    let session = store.pin(scope, MAIN).await.unwrap();
    query::run_json(store, &session, who, &query)
        .await
        .unwrap_or_else(|e| panic!("{query}: {e:#}"))
}

fn sources(v: &Value) -> Vec<String> {
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["source"].as_str().unwrap().to_string())
        .collect()
}

const CALL: &str = "Call with Acme, Aug 20.";

async fn seed(store: &Store, scope: &Scope) {
    // A CRM record's JSON isn't prose: stored and cited, but left out of passage search.
    let crm = Episode::new(
        "crm:hubspot",
        br#"{"record": "crm sync", "marker": "zanzibar"}"#,
        &["group:sales"],
    )
    .without_text_index();
    let f = |e: &str, p: &str, v: &str| Fact::new(e, p, v).from_episodes(&[&crm]);
    let facts = vec![
        f("account:7", "_name", "Acme Insurance"),
        f("account:7", "industry", "insurance"),
        f("account:8", "_name", "Globex Retail"),
        f("account:8", "industry", "retail"),
        f("deal:42", "_name", "Acme renewal"),
        f("deal:42", "account", "account:7"),
        f("deal:43", "_name", "Globex pilot"),
        f("deal:43", "account", "account:8"),
    ];
    // A long call summary: several chunks, the budget line deep in a later one.
    let filler =
        "We walked through onboarding, reporting and the rollout plan in detail. ".repeat(40);
    let call = format!("{CALL}\n\n{filler}\n\nDana confirmed the budget was approved for Q1.");
    let episodes = vec![
        crm.clone(),
        episode(
            "email:dana@acme.example",
            "Dana: our security team needs your SOC 2 report before procurement signs. Pricing looks fine.",
            &["group:sales"],
            &["deal:42", "contact:3"],
            "2026-10-01",
        ),
        episode(
            "note:globex",
            "Globex worries the implementation timeline slips past Q1.",
            &["group:sales"],
            &["deal:43"],
            "2026-09-15",
        ),
        episode(
            "call:2026-08-20",
            &call,
            &["group:sales"],
            &["deal:42"],
            "2026-08-20",
        ),
        episode(
            "note:ana",
            "Exec sponsor confirmed for the Acme renewal.",
            &["user:ana"],
            &["deal:42"],
            "2026-10-05",
        ),
    ];
    store
        .commit(scope, "seed", &episodes, &facts)
        .await
        .unwrap();
}

async fn passages_hold(store: &Store, scope: &Scope) {
    let bo = Principal::new("bo", &["sales"]);
    let ana = Principal::new("ana", &["sales"]);

    // Text alone finds the email, with what it is about.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "security SOC 2 report procurement"}),
    )
    .await;
    assert_eq!(r["results"][0]["source"], "email:dana@acme.example", "{r}");
    assert_eq!(r["results"][0]["about"], json!(["deal:42", "contact:3"]));

    // about by id narrows before ranking.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "deal:43", "text": "timeline"}),
    )
    .await;
    assert_eq!(sources(&r), ["note:globex"], "{r}");

    // about by sub-query: passages about deals at insurance accounts, newest first; the private
    // note is Ana's alone.
    let insurance = json!({"type": "deal", "where": [
        {"rel": "account", "to": {"where": [{"attr": "industry", "eq": "insurance"}]}}]});
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": insurance}),
    )
    .await;
    let got = sources(&r);
    assert_eq!(got[0], "email:dana@acme.example", "{r}");
    assert!(
        got.iter().all(|s| s != "note:globex" && s != "note:ana"),
        "{r}"
    );
    assert!(
        got.iter().filter(|s| *s == "call:2026-08-20").count() >= 2,
        "call chunked: {r}"
    );
    let r = q(
        store,
        scope,
        &ana,
        json!({"find": "passages", "about": insurance, "limit": 1}),
    )
    .await;
    assert_eq!(sources(&r), ["note:ana"], "{r}");

    // evidence: source kind, and when it happened.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "evidence": {"source": ["email"]}}),
    )
    .await;
    assert_eq!(sources(&r), ["email:dana@acme.example"], "{r}");
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages",
        "evidence": {"occurred": {"gte": "2026-09-01", "lte": "2026-09-30"}}}),
    )
    .await;
    assert_eq!(sources(&r), ["note:globex"], "{r}");

    // An episode written without a text index never surfaces as a passage, though its facts do.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "zanzibar crm sync record"}),
    )
    .await;
    assert!(sources(&r).iter().all(|s| s != "crm:hubspot"), "{r}");
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "evidence": {"source": ["crm"]}}),
    )
    .await;
    assert!(sources(&r).is_empty(), "{r}");
    let r = q(
        store,
        scope,
        &bo,
        json!({"id": "account:7", "select": ["industry"]}),
    )
    .await;
    assert_eq!(
        r["results"][0]["values"]["industry"]["value"], "insurance",
        "{r}"
    );

    // A line deep in a long episode is found in its own chunk.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "deal:42",
        "text": "budget approved", "limit": 1}),
    )
    .await;
    let hit = &r["results"][0];
    assert_eq!(hit["source"], "call:2026-08-20", "{r}");
    assert!(
        hit["chunk"].as_i64().unwrap() > 0
            && hit["text"]
                .as_str()
                .unwrap()
                .contains("budget was approved")
    );

    // Permissions: the private note never reaches Bo.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "exec sponsor confirmed"}),
    )
    .await;
    assert!(sources(&r).iter().all(|s| s != "note:ana"), "{r}");
    let r = q(
        store,
        scope,
        &ana,
        json!({"find": "passages", "text": "exec sponsor confirmed", "limit": 1}),
    )
    .await;
    assert_eq!(sources(&r), ["note:ana"], "{r}");

    // about and evidence belong to find passages.
    let session = store.pin(scope, MAIN).await.unwrap();
    let e = query::run_json(
        store,
        &session,
        &bo,
        &json!({"type": "deal", "about": "deal:42"}),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("find: passages"), "{e}");
}

#[tokio::test]
async fn passages_search_by_text_about_and_evidence() {
    Box::pin(run()).await
}

async fn run() {
    let (_dir, store) = store().await;
    let scope = Scope::Team("sales".into());
    store.ensure_scope(&scope).await.unwrap();
    store
        .set_schema(&scope, MAIN, "test", &Schema::load("sales").unwrap(), false)
        .await
        .unwrap();
    seed(&store, &scope).await;

    // In a typed scope, what an episode is about must name a declared type.
    let bad = Episode::new("note:x", b"about nothing known", &["*"]).with_about(&["acme"]);
    let err = store.commit(&scope, "t", &[bad], &[]).await.unwrap_err();
    assert!(err.to_string().contains("names no type"), "{err}");

    // From memory first, then from the index.
    Box::pin(passages_hold(&store, &scope)).await;
    Box::pin(search::update(&store, &scope)).await.unwrap();
    let (n, files) = Box::pin(passages::update(&store, &scope)).await.unwrap();
    assert!(
        n >= 6 && files >= 1,
        "indexed {n} passages from {files} files"
    );
    // Everything is held now: the second pass reads the index, not the tail.
    let again = Box::pin(passages::update(&store, &scope)).await.unwrap();
    assert_eq!(again, (0, 0), "nothing left to index");
    Box::pin(passages_hold(&store, &scope)).await;
}
