//! Supersession and explicit ends on a local catalog. Every version of a one-valued attribute is
//! written open (no `valid_to`), as an export that re-states the current value does: reads keep
//! only the newest version the reader can see, in text search as in entity cards, and stale
//! versions never take a search slot. Closures end a value with no successor, for readers who
//! can see the closure's evidence. Each check runs before the search index holds the facts (the
//! unindexed tail) and after.

use memstore::harness::corpus;
use memstore::query::schema::{self, Schema};
use memstore::{Episode, Fact, MAIN, Principal, Scope, Store, platform, query, search};
use serde_json::{Value, json};

const DAY: i64 = 86_400_000_000;

fn at(day: &str) -> i64 {
    schema::parse_instant(day).unwrap()
}

fn fact(e: &str, p: &str, v: &str, from: i64, ep: &Episode) -> Fact {
    let mut f = Fact::new(e, p, v).from_episodes(&[ep]);
    f.valid_from = from;
    f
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

fn results(v: &Value) -> &Vec<Value> {
    v["results"].as_array().unwrap()
}

/// The values of `entity`'s facts among the results.
fn values_of<'a>(v: &'a Value, entity: &str) -> Vec<&'a str> {
    results(v)
        .iter()
        .filter(|f| f["entity"] == entity)
        .map(|f| f["value"].as_str().unwrap())
        .collect()
}

/// One attribute of one entity's card, under `time`.
async fn card(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    attr: &str,
    time: Value,
) -> Value {
    let r = q(
        store,
        scope,
        who,
        json!({"id": id, "select": [attr], "time": time}),
    )
    .await;
    r["results"][0]["values"][attr].clone()
}

async fn seed(store: &Store, scope: &Scope) {
    let crm = Episode::new("crm:hubspot", b"crm export", &["group:sales"]);
    let ana_only = Episode::new("note:ana", b"deal 5 moved on", &["user:ana"]);
    let start = at("2026-01-01");
    let mut facts = vec![];
    // deal 1: a hundred re-stated versions of next_step, all open, each mentioning pricing
    // more densely than the current facts of deals 2-4 do, so they outrank them.
    for i in 0..100 {
        facts.push(fact(
            "deal:1",
            "next_step",
            &format!("pricing pricing pricing {i}"),
            start + i * DAY,
            &crm,
        ));
    }
    for (d, who) in [
        ("deal:2", "finance"),
        ("deal:3", "legal"),
        ("deal:4", "the cfo"),
    ] {
        facts.push(fact(
            d,
            "next_step",
            &format!("send the pricing deck to {who}"),
            start,
            &crm,
        ));
    }
    // deal 5: the newer stage cites a note only Ana can see.
    facts.push(fact("deal:5", "stage", "discovery", at("2026-03-01"), &crm));
    facts.push(fact(
        "deal:5",
        "stage",
        "negotiation",
        at("2026-04-01"),
        &ana_only,
    ));
    // deals 6-9 get closures below.
    facts.push(fact(
        "deal:6",
        "next_step",
        "book the exec sponsor call",
        at("2026-05-01"),
        &crm,
    ));
    facts.push(fact(
        "deal:7",
        "next_step",
        "draft the proposal",
        at("2026-05-01"),
        &crm,
    ));
    facts.push(fact(
        "deal:7",
        "next_step",
        "review the proposal",
        at("2026-05-10"),
        &crm,
    ));
    facts.push(fact("deal:8", "stage", "proposal", at("2026-05-01"), &crm));
    facts.push(fact("deal:9", "stage", "pilot", at("2026-05-01"), &crm));
    store
        .commit(scope, "seed", &[crm, ana_only], &facts)
        .await
        .unwrap();

    let id_of = |e: &str, v: &str| {
        facts
            .iter()
            .find(|f| f.entity == e && f.value == v)
            .unwrap()
            .fact_id
            .clone()
    };
    // The sponsor left: deal 6's next step ends with no successor, and so does deal 7's newer one.
    let left = Episode::new(
        "call:2026-06-01",
        b"the exec sponsor left; the proposal review is off",
        &["group:sales"],
    );
    let end = at("2026-06-01");
    let d6 = id_of("deal:6", "book the exec sponsor call");
    let d7 = id_of("deal:7", "review the proposal");
    store
        .close_facts(scope, MAIN, "test", &[(&d6, end, &left), (&d7, end, &left)])
        .await
        .unwrap();
    // Deal 8's stage is ended by a note only Ana can see: for everyone else it stands.
    let ana_note = Episode::new("note:ana", b"deal 8 is dead, between us", &["user:ana"]);
    let d8 = id_of("deal:8", "proposal");
    store
        .close_facts(scope, MAIN, "test", &[(&d8, end, &ana_note)])
        .await
        .unwrap();
    // A later closure of deal 6 that only Ana can see moves the end for her alone.
    let ana_fix = Episode::new("note:ana", b"the sponsor stayed until July", &["user:ana"]);
    store
        .close_facts(scope, MAIN, "test", &[(&d6, at("2026-07-01"), &ana_fix)])
        .await
        .unwrap();
    // Deal 9's closure is written but never committed.
    let pending = Episode::new("note:x", b"deal 9 maybe over", &["group:sales"]);
    let d9 = id_of("deal:9", "pilot");
    store
        .write_pending_closures(scope, &[(&d9, end, &pending)])
        .await
        .unwrap();

    // A closure must end a fact the scope has, after it began.
    let err = store
        .close_facts(scope, MAIN, "test", &[("no-such-fact", end, &left)])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no committed fact"), "{err}");
    let err = store
        .close_facts(scope, MAIN, "test", &[(&d6, at("2026-04-01"), &left)])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("after the fact began"), "{err}");
}

async fn checks(store: &Store, scope: &Scope) {
    let bo = Principal::new("bo", &["sales"]);
    let ana = Principal::new("ana", &["sales"]);
    let now = json!("now");

    // Stale versions take no slots: the three best current hits come back, not three of
    // deal 1's hundred superseded next steps.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "facts", "type": "deal", "text": "pricing", "limit": 3}),
    )
    .await;
    assert_eq!(results(&r).len(), 3, "{r}");
    for f in results(&r) {
        let v = f["value"].as_str().unwrap();
        assert!(
            v == "pricing pricing pricing 99" || v.starts_with("send the pricing deck"),
            "a superseded version took a slot: {r}"
        );
    }
    // With room for all, deal 1 appears once, at its newest version.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "facts", "type": "deal", "text": "pricing", "limit": 50}),
    )
    .await;
    assert_eq!(
        values_of(&r, "deal:1"),
        ["pricing pricing pricing 99"],
        "{r}"
    );
    let pricing = results(&r)
        .iter()
        .filter(|f| f["value"].as_str().unwrap().contains("pricing"))
        .count();
    assert_eq!(pricing, 4, "{r}");
    // As of day 6 the newest version is the one from day 6.
    let day6 = schema::format_instant(at("2026-01-01") + 5 * DAY);
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "facts", "type": "deal", "text": "pricing", "limit": 50,
               "time": {"as_of": day6}}),
    )
    .await;
    assert_eq!(
        values_of(&r, "deal:1"),
        ["pricing pricing pricing 5"],
        "{r}"
    );
    // Entity text ranking and cards: deal 1 shows only its newest next step.
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "deal", "text": "pricing", "select": ["next_step"], "limit": 10}),
    )
    .await;
    let d1 = results(&r).iter().find(|c| c["id"] == "deal:1").unwrap();
    assert_eq!(
        d1["values"]["next_step"]["value"], "pricing pricing pricing 99",
        "{r}"
    );
    assert_eq!(
        card(
            store,
            scope,
            &bo,
            "deal:1",
            "next_step",
            json!({"as_of": day6}),
        )
        .await["value"],
        "pricing pricing pricing 5"
    );

    // Per reader: Bo can't see deal 5's newer stage, so the older one is still current for him.
    assert_eq!(
        card(store, scope, &bo, "deal:5", "stage", now.clone()).await["value"],
        "discovery"
    );
    assert_eq!(
        card(store, scope, &ana, "deal:5", "stage", now.clone()).await["value"],
        "negotiation"
    );
    let discovery = json!({"find": "facts", "type": "deal", "text": "discovery", "limit": 10});
    let r = q(store, scope, &bo, discovery.clone()).await;
    assert_eq!(values_of(&r, "deal:5"), ["discovery"], "{r}");
    // Ana's newer stage hides the older one (it may still come back as a weak vector match).
    let r = q(store, scope, &ana, discovery).await;
    assert!(!values_of(&r, "deal:5").contains(&"discovery"), "{r}");
    let in_discovery = json!({"type": "deal", "where": [{"attr": "stage", "eq": "discovery"}]});
    let ids = |r: &Value| -> Vec<String> {
        results(r)
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        ids(&q(store, scope, &bo, in_discovery.clone()).await),
        ["deal:5"]
    );
    assert!(ids(&q(store, scope, &ana, in_discovery).await).is_empty());

    // A closure ends a value with no successor: gone now, there before the end.
    assert!(
        card(store, scope, &bo, "deal:6", "next_step", now.clone())
            .await
            .is_null()
    );
    let before = json!({"as_of": "2026-05-15"});
    let v = card(store, scope, &bo, "deal:6", "next_step", before.clone()).await;
    assert_eq!(v["value"], "book the exec sponsor call");
    assert_eq!(v["valid_to"], "2026-06-01T00:00:00Z");
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "facts", "type": "deal", "text": "exec sponsor call", "limit": 10}),
    )
    .await;
    assert!(values_of(&r, "deal:6").is_empty(), "{r}");
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "changes", "id": "deal:6",
               "time": {"between": ["2026-05-20", "2026-06-10"]}}),
    )
    .await;
    assert_eq!(results(&r).len(), 1, "{r}");
    assert_eq!(results(&r)[0]["change"], "ended", "{r}");

    // Ending the newer version doesn't bring the older one back.
    assert!(
        card(store, scope, &bo, "deal:7", "next_step", now.clone())
            .await
            .is_null()
    );
    assert_eq!(
        card(store, scope, &bo, "deal:7", "next_step", before).await["value"],
        "review the proposal"
    );
    assert_eq!(
        card(
            store,
            scope,
            &bo,
            "deal:7",
            "next_step",
            json!({"as_of": "2026-05-05"})
        )
        .await["value"],
        "draft the proposal"
    );
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "facts", "type": "deal", "text": "proposal", "limit": 10}),
    )
    .await;
    assert!(values_of(&r, "deal:7").is_empty(), "{r}");
    assert_eq!(values_of(&r, "deal:8"), ["proposal"], "{r}");
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "changes", "id": "deal:7",
               "time": {"between": ["2026-05-01", "2026-06-10"]}}),
    )
    .await;
    let changes: Vec<(&str, &str)> = results(&r)
        .iter()
        .map(|c| (c["change"].as_str().unwrap(), c["value"].as_str().unwrap()))
        .collect();
    assert_eq!(
        changes,
        [
            ("ended", "review the proposal"),
            ("changed", "review the proposal"),
            ("added", "draft the proposal")
        ],
        "{r}"
    );

    // A closure whose evidence Bo can't see doesn't end the fact for him; Ana's does.
    assert_eq!(
        card(store, scope, &bo, "deal:8", "stage", now.clone()).await["value"],
        "proposal"
    );
    assert!(
        card(store, scope, &ana, "deal:8", "stage", now.clone())
            .await
            .is_null()
    );
    let in_proposal = json!({"type": "deal", "where": [{"attr": "stage", "eq": "proposal"}]});
    assert_eq!(
        ids(&q(store, scope, &bo, in_proposal.clone()).await),
        ["deal:8"]
    );
    assert!(ids(&q(store, scope, &ana, in_proposal).await).is_empty());
    let r = q(
        store,
        scope,
        &ana,
        json!({"find": "facts", "type": "deal", "text": "proposal", "limit": 10}),
    )
    .await;
    assert!(values_of(&r, "deal:8").is_empty(), "{r}");

    // The newest closure a reader can see applies: Ana's later one for her; for Bo, who can't
    // see it, the earlier one still stands.
    let mid_june = json!({"as_of": "2026-06-15"});
    assert!(
        card(store, scope, &bo, "deal:6", "next_step", mid_june.clone())
            .await
            .is_null()
    );
    let v = card(store, scope, &ana, "deal:6", "next_step", mid_june).await;
    assert_eq!(v["valid_to"], "2026-07-01T00:00:00Z", "{v}");

    // An uncommitted closure is ignored by everyone.
    for who in [&bo, &ana] {
        assert_eq!(
            card(store, scope, who, "deal:9", "stage", now.clone()).await["value"],
            "pilot"
        );
    }
}

#[tokio::test]
async fn supersession_and_closures() {
    // Boxed: index builds and queries make large futures; keep them off the test thread's stack.
    Box::pin(supersession()).await
}

async fn supersession() {
    let (_dir, store) = store().await;
    let scope = Scope::Team("sales".into());
    store.ensure_scope(&scope).await.unwrap();
    store
        .set_schema(&scope, MAIN, "test", &Schema::load("sales").unwrap(), false)
        .await
        .unwrap();
    seed(&store, &scope).await;
    Box::pin(checks(&store, &scope)).await;
    // Closure-ended rows stay in the open part (their stored `valid_to` is empty): deal 8 must
    // stay current for Bo after indexing, which it couldn't if it moved to the closed part.
    let (rows, _) = Box::pin(search::update(&store, &scope)).await.unwrap();
    assert!(rows > 100, "indexed {rows} rows");
    Box::pin(checks(&store, &scope)).await;
}

#[tokio::test]
async fn untyped_scopes_keep_every_version() {
    Box::pin(untyped()).await
}

async fn untyped() {
    let (_dir, store) = store().await;
    let scope = Scope::User("u1".into());
    store.ensure_scope(&scope).await.unwrap();
    let ep = Episode::new("note", b"two plans", &["*"]);
    let start = at("2026-01-01");
    store
        .commit(
            &scope,
            "t",
            std::slice::from_ref(&ep),
            &[
                fact("trip", "plan", "fly to lisbon", start, &ep),
                fact("trip", "plan", "fly to porto", start + DAY, &ep),
            ],
        )
        .await
        .unwrap();
    let who = Principal::new("u1", &[]);
    for indexed in [false, true] {
        if indexed {
            Box::pin(search::update(&store, &scope)).await.unwrap();
        }
        let r = q(
            &store,
            &scope,
            &who,
            json!({"find": "facts", "text": "fly", "limit": 10}),
        )
        .await;
        assert_eq!(results(&r).len(), 2, "untyped means many-valued: {r}");
    }
}

#[tokio::test]
async fn load_commits_closures_with_their_episodes() {
    Box::pin(load_closures()).await
}

async fn load_closures() {
    let (dir, store) = store().await;
    let corpus_dir = dir.path().join("corpus");
    std::fs::create_dir(&corpus_dir).unwrap();
    let row = Episode::new("crm", b"contact 3 title VP Sales", &["*"]);
    let left = Episode::new("call", b"Dana has left Acme", &["*"]);
    let episode = |e: &Episode, body: &str| {
        json!({"episode_id": e.episode_id, "source": e.source, "occurred_at": at("2026-01-01"),
               "scope": "team:load", "acl": ["*"], "body": body})
    };
    let lines = |rows: &[Value]| rows.iter().map(|r| format!("{r}\n")).collect::<String>();
    std::fs::write(
        corpus_dir.join("episodes.jsonl"),
        lines(&[
            episode(&row, "contact 3 title VP Sales"),
            episode(&left, "Dana has left Acme"),
        ]),
    )
    .unwrap();
    std::fs::write(
        corpus_dir.join("facts.jsonl"),
        lines(&[
            json!({"fact_id": "f-title", "scope": "team:load", "entity": "contact:3",
                       "predicate": "title", "value": "VP Sales",
                       "valid_from": at("2026-01-01"), "valid_to": null,
                       "source_episodes": [row.episode_id], "supersedes": null}),
        ]),
    )
    .unwrap();
    std::fs::write(
        corpus_dir.join("closures-000.jsonl"),
        lines(&[json!({"fact_id": "f-title", "scope": "team:load",
                       "valid_to": at("2026-06-01").to_string(), "episode_id": left.episode_id})]),
    )
    .unwrap();
    let msg = corpus::load(&store, &corpus_dir, 100, None).await.unwrap();
    assert!(
        msg.contains("2 episodes") && msg.contains("1 closures"),
        "{msg}"
    );
    let scope = Scope::Team("load".into());
    let who = Principal::new("u", &[]);
    for indexed in [false, true] {
        if indexed {
            Box::pin(search::update(&store, &scope)).await.unwrap();
        }
        let now = q(
            &store,
            &scope,
            &who,
            json!({"find": "facts", "id": "contact:3"}),
        )
        .await;
        assert!(results(&now).is_empty(), "{now}");
        let then = q(
            &store,
            &scope,
            &who,
            json!({"find": "facts", "id": "contact:3", "time": {"as_of": "2026-03-01"}}),
        )
        .await;
        assert_eq!(values_of(&then, "contact:3"), ["VP Sales"], "{then}");
        assert_eq!(results(&then)[0]["valid_to"], "2026-06-01T00:00:00Z");
    }

    // A closure citing an episode the corpus doesn't have is refused.
    std::fs::write(
        corpus_dir.join("closures-001.jsonl"),
        lines(&[json!({"fact_id": "f-title", "scope": "team:load",
                       "valid_to": at("2026-07-01"), "episode_id": "0".repeat(64)})]),
    )
    .unwrap();
    let err = corpus::load(&store, &corpus_dir, 100, None)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("not in team:load's episodes"),
        "{err}"
    );
}
