//! Documents kept in versions, end to end on a local catalog. An episode can be one version of a
//! document (a page, a policy, compiled notes). A reader sees one version at a time, the newest they
//! may read that occurred by the time asked: by key, in the list of keys, and in passage search,
//! both before the passage index holds them (searched from memory) and after. Episodes that share a
//! source without being versions (a call's segments) all still show. An ACL change keeps an
//! episode's document.

use memstore::query::schema;
use memstore::search::passages;
use memstore::{AclTarget, Episode, MAIN, Principal, Scope, Store, platform, query, search};
use serde_json::{Value, json};

fn at(day: &str) -> i64 {
    schema::parse_instant(day).unwrap()
}

fn version(key: &str, body: &str, acl: &[&str], day: &str) -> Episode {
    let mut e = Episode::sourced(&format!("note:{key}"), body.as_bytes(), acl).version_of(key);
    e.occurred_at = at(day);
    e
}

fn segment(body: &str, day: &str) -> Episode {
    let mut e = Episode::sourced("meeting:standup", body.as_bytes(), &["group:eng"]);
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

/// (source, day) of each passage hit.
async fn hits(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    query: Value,
) -> Vec<(String, String)> {
    let session = store.pin(scope, MAIN).await.unwrap();
    let r = query::run_json(store, &session, who, &query)
        .await
        .unwrap_or_else(|e| panic!("{query}: {e:#}"));
    r["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{r}"))
        .iter()
        .map(|p| {
            (
                p["source"].as_str().unwrap().to_string(),
                p["occurred_at"].as_str().unwrap()[..10].to_string(),
            )
        })
        .collect()
}

async fn body(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    key: &str,
    day: Option<&str>,
) -> Option<String> {
    store
        .document(scope, who, key, day.map(at))
        .await
        .unwrap()
        .map(|(_, _, b)| String::from_utf8(b).unwrap())
}

const V1: &str = "Retries: the job worker retries a failed job three times, then parks it.";
const V2: &str = "Retries: the job worker retries a failed job five times with backoff.";
const V3: &str = "Retries: the job worker gives up after one try while the queue is paused.";

async fn versions_hold(store: &Store, scope: &Scope) {
    let bo = Principal::new("bo", &["eng"]);
    let ana = Principal::new("ana", &["eng"]);
    let jobs = "guide/jobs.md";

    // By key: the newest version each reader may read; ana alone may read the third.
    assert_eq!(
        body(store, scope, &bo, jobs, None).await.as_deref(),
        Some(V2)
    );
    assert_eq!(
        body(store, scope, &ana, jobs, None).await.as_deref(),
        Some(V3)
    );
    // As of a time: the version current then, and none before the first.
    assert_eq!(
        body(store, scope, &bo, jobs, Some("2026-06-15"))
            .await
            .as_deref(),
        Some(V1)
    );
    assert_eq!(
        body(store, scope, &ana, jobs, Some("2026-07-31"))
            .await
            .as_deref(),
        Some(V2)
    );
    assert_eq!(
        body(store, scope, &bo, jobs, Some("2026-05-01")).await,
        None
    );
    assert_eq!(body(store, scope, &bo, "guide/none.md", None).await, None);

    // Keys under a prefix, by what the reader sees then.
    let keys = store.documents(scope, &bo, "guide/", None).await.unwrap();
    assert_eq!(keys, vec!["guide/jobs.md", "guide/ui.md"]);
    let keys = store
        .documents(scope, &bo, "guide/", Some(at("2026-05-01")))
        .await
        .unwrap();
    assert!(keys.is_empty(), "{keys:?}");

    // Passage search shows only the current version, and every segment of the call.
    let r = hits(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "job worker retries"}),
    )
    .await;
    let notes: Vec<&(String, String)> = r
        .iter()
        .filter(|(s, _)| s == "note:guide/jobs.md")
        .collect();
    assert_eq!(
        notes,
        vec![&("note:guide/jobs.md".to_string(), "2026-07-01".to_string())],
        "{r:?}"
    );
    assert_eq!(
        r.iter().filter(|(s, _)| s == "meeting:standup").count(),
        2,
        "{r:?}"
    );
    // Words only an older version has don't bring it back.
    let r = hits(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "three times parks"}),
    )
    .await;
    assert!(
        !r.iter()
            .any(|(s, d)| s == "note:guide/jobs.md" && d == "2026-06-01"),
        "{r:?}"
    );
    // With a time bound, the version current by its end.
    let r = hits(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "job worker retries",
               "evidence": {"occurred": {"lt": "2026-06-20"}}}),
    )
    .await;
    let notes: Vec<&(String, String)> = r
        .iter()
        .filter(|(s, _)| s == "note:guide/jobs.md")
        .collect();
    assert_eq!(
        notes,
        vec![&("note:guide/jobs.md".to_string(), "2026-06-01".to_string())],
        "{r:?}"
    );
    let r = hits(
        store,
        scope,
        &ana,
        json!({"find": "passages", "text": "job worker queue paused"}),
    )
    .await;
    let notes: Vec<&(String, String)> = r
        .iter()
        .filter(|(s, _)| s == "note:guide/jobs.md")
        .collect();
    assert_eq!(
        notes,
        vec![&("note:guide/jobs.md".to_string(), "2026-08-01".to_string())],
        "{r:?}"
    );
}

#[tokio::test]
async fn documents_show_one_version_at_a_time() {
    Box::pin(run()).await
}

async fn run() {
    let (_dir, store) = store().await;
    let scope = Scope::Team("eng".into());
    store.ensure_scope(&scope).await.unwrap();
    let v2 = version("guide/jobs.md", V2, &["group:eng"], "2026-07-01");
    let episodes = vec![
        version("guide/jobs.md", V1, &["group:eng"], "2026-06-01"),
        v2.clone(),
        version("guide/jobs.md", V3, &["user:ana"], "2026-08-01"),
        version(
            "guide/ui.md",
            "Pages call the generated client.",
            &["group:eng"],
            "2026-06-01",
        ),
        segment(
            "Standup: the job worker retries were noisy overnight.",
            "2026-07-10",
        ),
        segment(
            "Standup, later: the job worker retries are fixed.",
            "2026-07-11",
        ),
    ];
    store.commit(&scope, "seed", &episodes, &[]).await.unwrap();

    // From memory first, then from the index.
    Box::pin(versions_hold(&store, &scope)).await;
    Box::pin(search::update(&store, &scope)).await.unwrap();
    let (n, _, _) = Box::pin(passages::update(&store, &scope)).await.unwrap();
    assert!(n >= 6, "indexed {n} passages");
    Box::pin(versions_hold(&store, &scope)).await;

    // Narrowing the second version to ana keeps it a version: bo falls back to the first.
    let changed = store
        .change_acl(
            &scope,
            "t",
            &AclTarget::Episode(v2.episode_id.clone()),
            &["user:ana".into()],
        )
        .await
        .unwrap();
    assert_eq!(changed, 1);
    let bo = Principal::new("bo", &["eng"]);
    assert_eq!(
        body(&store, &scope, &bo, "guide/jobs.md", None)
            .await
            .as_deref(),
        Some(V1)
    );
    let ana = Principal::new("ana", &["eng"]);
    assert_eq!(
        body(&store, &scope, &ana, "guide/jobs.md", Some("2026-07-15"))
            .await
            .as_deref(),
        Some(V2)
    );
}
