//! Clean indexes, end to end on a workspace and a real `memstore serve --workspaces` over HTTP:
//!
//! - Loading a corpus twice leaves the same row counts (the second load commits nothing, and says what it
//!   skipped); `--fresh` refuses a workspace that holds anything and takes an empty one.
//! - `index status` says what the indexes cover: before the first update, nothing and the whole tail; after
//!   it, every branch's head and no tail; after another commit, not that head and its one row. `index
//!   --wait` gives up while nothing indexes, and returns once another task has.
//! - A rebuild goes into an empty location only, and `index verify` finds it equal to the incremental
//!   index; an incremental index missing a row it claims to hold fails verify.
//! - A snapshot pins the index versions covering it: a search pinned to it gives exactly the same hits and
//!   scores, facts and passages, after more data is loaded and indexed, while an unpinned search finds the
//!   new data. A snapshot taken before its last commits were indexed says so.
//! - Another chunking builds a second passage index beside the first, which keeps serving; `index list`
//!   shows both, and `index drop` removes the other one but refuses the one this configuration reads.

use std::path::Path;
use std::time::{Duration, Instant};

use memstore::harness::corpus::{GenClosure, GenEpisode, GenFact, load_into};
use memstore::search::manage;
use memstore::server::{Options, serve_with};
use memstore::workspace::{self, Spec};
use memstore::{Episode, Fact, MAIN, Scope, Store, platform};
use serde_json::{Value, json};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

const SERVICES: [&str; 6] = [
    "checkout", "cart", "payment", "shipping", "currency", "email",
];

/// One line of a corpus file.
fn line<T: serde::Serialize>(v: &T) -> String {
    format!("{}\n", serde_json::to_string(v).unwrap())
}

/// An on-call corpus: per service, a few incident notes (one episode each, with a fact), and one closure.
fn corpus(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let (mut eps, mut facts) = (String::new(), String::new());
    let mut closing = None;
    for (i, svc) in SERVICES.iter().enumerate() {
        for (j, symptom) in ["latency rose", "error rate spiked", "pods restarted"]
            .iter()
            .enumerate()
        {
            let body = format!(
                "incident {i}-{j}: {svc} service {symptom} after the deploy; the on-call engineer rolled back \
                 the {svc} release and the {symptom} alert cleared."
            );
            let ep = Episode::new("doc:pagerduty", body.as_bytes(), &["*"]);
            let at = 1_790_000_000_000_000 + (i * 10 + j) as i64 * 3_600_000_000;
            eps.push_str(&line(&GenEpisode {
                episode_id: ep.episode_id.clone(),
                source: "doc:pagerduty".into(),
                occurred_at: at,
                scope: "org".into(),
                acl: vec!["*".into()],
                index_text: true,
                about: vec![],
                document: None,
                body,
            }));
            let f = Fact::new(
                &format!("service:{svc}"),
                "symptom",
                &format!("{svc} {symptom}"),
            )
            .from_episodes(&[&ep]);
            if closing.is_none() {
                closing = Some(f.fact_id.clone());
            }
            facts.push_str(&line(&GenFact {
                fact_id: f.fact_id,
                scope: "org".into(),
                entity: f.entity,
                predicate: f.predicate,
                value: f.value,
                valid_from: at,
                valid_to: None,
                source_episodes: vec![ep.episode_id],
                supersedes: None,
                quote: None,
                unit: None,
                cite: None,
                time_basis: None,
            }));
        }
    }
    // One fact ended later, as an episode of its own shows.
    let body = "postmortem: the checkout latency alert was a dashboard bug, closed";
    let ep = Episode::new("doc:pagerduty", body.as_bytes(), &["*"]);
    eps.push_str(&line(&GenEpisode {
        episode_id: ep.episode_id.clone(),
        source: "doc:pagerduty".into(),
        occurred_at: 1_790_500_000_000_000,
        scope: "org".into(),
        acl: vec!["*".into()],
        index_text: true,
        about: vec![],
        document: None,
        body: body.into(),
    }));
    std::fs::write(
        dir.join("closures.jsonl"),
        line(&GenClosure {
            fact_id: closing.unwrap(),
            scope: "org".into(),
            valid_to: 1_790_500_000_000_000,
            episode_id: ep.episode_id,
        }),
    )
    .unwrap();
    std::fs::write(dir.join("episodes.jsonl"), eps).unwrap();
    std::fs::write(dir.join("facts.jsonl"), facts).unwrap();
}

async fn post(url: &str, headers: &[(&str, &str)], body: Value) -> (u16, Value) {
    let mut r = reqwest::Client::new().post(url).body(body.to_string());
    for (k, v) in headers {
        r = r.header(*k, *v);
    }
    let r = r.send().await.unwrap();
    let status = r.status().as_u16();
    (
        status,
        serde_json::from_str(&r.text().await.unwrap()).unwrap(),
    )
}

/// What a trial pinned with `headers` gets: the fact hits (all of each) for a search, and the passage hits
/// for a typed passage query.
async fn reads(s: &str, headers: &[(&str, &str)]) -> (Value, Value) {
    let (status, facts) = post(
        &format!("{s}/search"),
        headers,
        json!({"data": [[0, "service latency rolled back", 10]]}),
    )
    .await;
    assert_eq!(status, 200, "{facts}");
    let (status, passages) = post(
        &format!("{s}/query"),
        headers,
        json!({"data": [[0, {"find": "passages", "text": "service latency rolled back", "limit": 10}]]}),
    )
    .await;
    assert_eq!(status, 200, "{passages}");
    let mut p = passages["data"][0][1].clone();
    // When the answer was made is not part of it.
    p.as_object_mut().unwrap().remove("as_of");
    (facts["data"][0][1].clone(), p)
}

/// The fact hits (all of each) for `query`, as a trial with `headers` gets them.
async fn facts_for(s: &str, headers: &[(&str, &str)], query: &str) -> Value {
    let (status, v) = post(
        &format!("{s}/search"),
        headers,
        json!({"data": [[0, query, 10]]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    v["data"][0][1].clone()
}

/// A note in its own episode: `entity` says `value`.
fn note(entity: &str, value: &str) -> (Episode, Fact) {
    let ep = Episode::new(
        "note:notes",
        format!("{entity}: {value}").as_bytes(),
        &["*"],
    );
    let f = Fact::new(entity, "says", value).from_episodes(&[&ep]);
    (ep, f)
}

async fn rows(store: &Store, ws: &str) -> (Value, Value) {
    let shown = workspace::show(store, ws).await.unwrap();
    let s = &shown["scopes"][format!("org:{ws}")];
    (s["episodes"].clone(), s["facts"].clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn indexes_are_pinned_verifiable_rebuilt_per_configuration_and_loads_are_idempotent() {
    // Its index location is set in the environment (below), which no other test may see.
    if !crate::own_process(
        "clean_indexes::indexes_are_pinned_verifiable_rebuilt_per_configuration_and_loads_are_idempotent",
    ) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let warehouse = dir.path().join("warehouse");
    let index_dir = dir.path().join("index");
    std::fs::create_dir_all(&warehouse).unwrap();
    unsafe {
        std::env::set_var("MEMSTORE_INDEX_URI", &index_dir);
        std::env::remove_var("MEMSTORE_CALLER_IDENTITY");
        std::env::remove_var("MEMSTORE_CHUNK_BYTES");
        std::env::remove_var("MEMSTORE_CHUNK_OVERLAP");
    }
    let catalog = platform::local(&format!("file://{}", warehouse.display()))
        .await
        .unwrap();
    let store = Store::new(catalog.clone());
    store.ensure_scope(&Scope::Org).await.unwrap();
    let owner = memstore::people::cli::owner();
    let ws = "orca";
    let scope = Scope::org(ws).unwrap();
    workspace::create(&store, &owner, ws, Spec::default(), None)
        .await
        .unwrap();
    let corpus_dir = dir.path().join("corpus");
    corpus(&corpus_dir);

    // Loading twice: the second load commits nothing.
    let first = load_into(&store, &corpus_dir, 7, None, Some(ws), MAIN, false)
        .await
        .unwrap();
    assert!(
        first.contains("loaded 19 episodes and 18 facts (and 1 closures)"),
        "{first}"
    );
    let after_first = rows(&store, ws).await;
    let second = load_into(&store, &corpus_dir, 7, None, Some(ws), MAIN, false)
        .await
        .unwrap();
    assert!(
        second.contains("loaded 0 episodes and 0 facts")
            && second.contains("skipped 18 episodes, 18 facts and 1 closures already committed"),
        "{second}"
    );
    assert_eq!(
        rows(&store, ws).await,
        after_first,
        "a second load changed the row counts"
    );
    assert_eq!(after_first, (json!(19), json!(18)));
    let fresh = load_into(&store, &corpus_dir, 7, None, Some(ws), MAIN, true).await;
    assert!(
        format!("{:#}", fresh.unwrap_err()).contains("--fresh: org:orca already holds"),
        "--fresh must refuse a workspace that holds anything"
    );
    workspace::create(&store, &owner, "orca_empty", Spec::default(), None)
        .await
        .unwrap();
    let ok = load_into(&store, &corpus_dir, 7, None, Some("orca_empty"), MAIN, true)
        .await
        .unwrap();
    assert!(ok.contains("loaded 19 episodes"), "{ok}");

    // Status: nothing covered before the first update, everything after it.
    let s = manage::status(&store, &scope).await.unwrap();
    assert_eq!(s["facts"]["covers"]["main"], json!(false), "{s}");
    assert_eq!(s["facts"]["unindexed"]["rows"], json!(18), "{s}");
    assert_eq!(s["passages"]["unindexed"]["episodes"], json!(19), "{s}");
    memstore::search::update(&store, &scope).await.unwrap();
    memstore::search::passages::update(&store, &scope)
        .await
        .unwrap();
    let s = manage::status(&store, &scope).await.unwrap();
    assert_eq!(s["up_to_date"], json!(true), "{s}");
    assert_eq!(s["facts"]["unindexed"]["rows"], json!(0), "{s}");
    assert_eq!(s["passages"]["config"]["chunk_bytes"], json!(1500), "{s}");
    assert!(
        s["facts"]["config"]["embedding"]
            .as_str()
            .unwrap()
            .contains("dims"),
        "{s}"
    );
    assert!(
        s["facts"]["config"]["bm25"]
            .as_str()
            .unwrap()
            .contains("simple"),
        "{s}"
    );

    // A rebuild into an empty location equals the incremental index; into a used one it is refused.
    let rebuilt = Store::new(catalog.clone())
        .with_index_base(dir.path().join("rebuild").display().to_string());
    manage::rebuild(&rebuilt, &scope).await.unwrap();
    assert!(
        format!("{:#}", manage::rebuild(&rebuilt, &scope).await.unwrap_err())
            .contains("isn't empty"),
        "a rebuild into a used location must be refused"
    );
    let ok = manage::verify(&store, &rebuilt, &scope).await.unwrap();
    assert!(ok.starts_with("ok:"), "{ok}");

    // Keyword statistics a later load shifts: "quokka" is rarer than "wombat" now, so a fact saying
    // quokka ranks first by keyword for "quokka wombat"; thirty more quokkas later make it the commoner.
    let (eps, facts): (Vec<Episode>, Vec<Fact>) = [
        note("note:x", "quokka"),
        note("note:y", "wombat"),
        note("note:z", "wombat"),
    ]
    .into_iter()
    .unzip();
    store.commit(&scope, "test", &eps, &facts).await.unwrap();
    memstore::search::update(&store, &scope).await.unwrap();
    memstore::search::passages::update(&store, &scope)
        .await
        .unwrap();

    // The snapshot pins the index versions that cover it.
    let snap = workspace::snapshot(&store, "test", ws, MAIN, Some("before"))
        .await
        .unwrap();
    let pin = &snap.index["org:orca"];
    assert!(pin.facts.is_some() && pin.passages.is_some(), "{pin:?}");
    assert!(
        workspace::unindexed(&store, &snap)
            .await
            .unwrap()
            .is_empty()
    );

    // One more commit: not covered until indexed; --wait gives up while nothing indexes.
    let ep = Episode::new(
        "doc:pagerduty",
        b"incident 9-9: inventory service latency rose; rolled back the inventory release",
        &["*"],
    );
    let late = Fact::new(
        "service:inventory",
        "symptom",
        "inventory latency rose rolled back",
    )
    .from_episodes(&[&ep]);
    store
        .commit(&scope, "test", std::slice::from_ref(&ep), &[late])
        .await
        .unwrap();
    let s = manage::status(&store, &scope).await.unwrap();
    assert_eq!(s["facts"]["covers"]["main"], json!(false), "{s}");
    assert_eq!(s["facts"]["unindexed"]["rows"], json!(1), "{s}");
    let gave_up = manage::wait(&store, &scope, Some(MAIN), Duration::from_secs(3)).await;
    assert!(
        gave_up.is_err(),
        "--wait must give up while nothing indexes"
    );
    let unpinned_snap = workspace::snapshot(&store, "test", ws, MAIN, Some("tail"))
        .await
        .unwrap();
    let gaps = workspace::unindexed(&store, &unpinned_snap).await.unwrap();
    assert_eq!(gaps.len(), 2, "{gaps:?}");
    let (bg_store, bg_scope) = (Store::new(catalog.clone()), scope.clone());
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        memstore::search::update(&bg_store, &bg_scope)
            .await
            .unwrap();
        memstore::search::passages::update(&bg_store, &bg_scope)
            .await
            .unwrap();
    });
    let s = manage::wait(&store, &scope, Some(MAIN), Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(s["facts"]["covers"]["main"], json!(true), "{s}");

    // Updated twice, the incremental index still equals a rebuild (made by verify into an empty place).
    let rebuilt2 = Store::new(catalog.clone())
        .with_index_base(dir.path().join("rebuild2").display().to_string());
    let ok = manage::verify(&store, &rebuilt2, &scope).await.unwrap();
    assert!(ok.contains("0 not indexed yet"), "{ok}");

    // An incremental index missing a row of a file it claims to hold fails verify.
    let tampered = Store::new(catalog.clone())
        .with_index_base(dir.path().join("tampered").display().to_string());
    manage::rebuild(&tampered, &scope).await.unwrap();
    let open = dir
        .path()
        .join("tampered")
        .join(scope.namespace())
        .join(memstore::search::dir_name())
        .join("open.lance");
    let mut ds = lance::Dataset::open(open.to_str().unwrap()).await.unwrap();
    ds.delete("entity = 'service:cart'").await.unwrap();
    let err = manage::verify(&tampered, &rebuilt2, &scope)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("rows incrementally"), "{err:#}");

    // Served side by side: a pinned read gives the same hits after more data is loaded and indexed.
    let port = free_port();
    tokio::spawn(serve_with(
        port,
        Scope::Org,
        vec!["acme".into()],
        Options {
            catalog: Some(catalog.clone()),
            workspaces: true,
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
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let pinned = [("x-memstore-org", ws), ("x-memstore-at", snap.id.as_str())];
    let before = reads(&s, &pinned).await;
    assert!(before.0.as_array().unwrap().len() >= 5, "{}", before.0);
    let before_q = facts_for(&s, &pinned, "quokka wombat").await;
    assert_eq!(before_q[0]["entity"], json!("note:x"), "{before_q}");
    let more: Vec<(Episode, Fact)> = SERVICES
        .iter()
        .map(|svc| {
            let ep = Episode::new(
                "doc:pagerduty",
                format!("incident 7: {svc} service latency rose again; rolled back the {svc} release again")
                    .as_bytes(),
                &["*"],
            );
            let f = Fact::new(
                &format!("service:{svc}"),
                "symptom",
                &format!("{svc} latency rose again, rolled back"),
            )
            .from_episodes(&[&ep]);
            (ep, f)
        })
        .collect();
    let quokkas = (0..30).map(|i| note(&format!("note:q{i}"), "quokka"));
    let (eps, facts): (Vec<Episode>, Vec<Fact>) = more.into_iter().chain(quokkas).unzip();
    store.commit(&scope, "test", &eps, &facts).await.unwrap();
    memstore::search::update(&store, &scope).await.unwrap();
    memstore::search::passages::update(&store, &scope)
        .await
        .unwrap();
    let after = reads(&s, &pinned).await;
    assert_eq!(after.0, before.0, "pinned fact hits changed");
    assert_eq!(after.1, before.1, "pinned passage hits changed");
    assert_eq!(
        facts_for(&s, &pinned, "quokka wombat").await,
        before_q,
        "pinned hits changed with the index's keyword statistics"
    );
    let waited = Instant::now();
    loop {
        let (now, _) = reads(&s, &[("x-memstore-org", ws)]).await;
        if now.to_string().contains("again") {
            break;
        }
        assert!(
            waited.elapsed() < Duration::from_secs(15),
            "unpinned: {now}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Another chunking: a second passage index beside the first, which still serves.
    let small = Store::new(catalog.clone()).with_chunking(400, 40);
    memstore::search::passages::update(&small, &scope)
        .await
        .unwrap();
    let listed = manage::list(&store, &scope).await.unwrap();
    let dirs: Vec<(String, bool)> = listed
        .iter()
        .map(|i| {
            (
                i["dir"].as_str().unwrap().to_string(),
                i["read_here"].as_bool().unwrap(),
            )
        })
        .collect();
    assert!(
        dirs.contains(&("passages-v1".into(), true))
            && dirs.contains(&("passages-v1-c400-40".into(), false))
            && dirs.contains(&(memstore::search::dir_name(), true)),
        "{dirs:?}"
    );
    let small_cfg = listed
        .iter()
        .find(|i| i["dir"] == "passages-v1-c400-40")
        .unwrap();
    assert_eq!(
        small_cfg["config"]["chunk_bytes"],
        json!(400),
        "{small_cfg}"
    );
    let again = reads(&s, &pinned).await;
    assert_eq!(
        again.1, before.1,
        "the first passage index stopped serving the same way"
    );
    assert!(
        manage::drop_dir(&store, &scope, "passages-v1")
            .await
            .is_err(),
        "dropping the index this configuration reads must be refused"
    );
    manage::drop_dir(&store, &scope, "passages-v1-c400-40")
        .await
        .unwrap();
    let dirs: Vec<String> = manage::list(&store, &scope)
        .await
        .unwrap()
        .iter()
        .map(|i| i["dir"].as_str().unwrap().to_string())
        .collect();
    assert!(
        !dirs.contains(&"passages-v1-c400-40".to_string()),
        "{dirs:?}"
    );
}
