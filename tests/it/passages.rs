//! Passage search end to end on a local catalog: episodes that say which entities they are about,
//! chunked and searched by text, narrowed by `about` (ids or a sub-query, with the parts of what
//! it names) and `evidence` (source and time), visible only to readers of the episode, and the
//! same before the passage index holds them (searched from memory) and after (Lance prefilters).
//! Hits are snippets with ids; reading the ids returns the text. Hits roll up into the entities
//! they are about, and names' aliases widen the keyword search.

use memstore::query::schema::{self, Schema};
use memstore::search::passages;
use memstore::{Episode, Fact, MAIN, Principal, Scope, Store, platform, query, search};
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
    let mut crm = Episode::new(
        "crm:deal:hubspot",
        br#"{"record": "crm sync", "marker": "zanzibar"}"#,
        &["group:sales"],
    )
    .without_text_index();
    crm.occurred_at = at("2026-09-01");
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
        f("competitor:zocks", "_name", "Zocks"),
        f("competitor:zocks", "_alias", "Zox"),
        f("competitor:zocks", "_alias", "Zocks AI"),
        f("account:9", "_name", "Initech"),
        f("account:9", "industry", "software"),
        f("deal:44", "_name", "Initech expansion"),
        f("deal:44", "account", "account:9"),
    ];
    // A long call summary: several chunks, the budget line deep in a later one.
    let filler =
        "We walked through onboarding, reporting and the rollout plan in detail. ".repeat(120);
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
            "meeting:2026-08-20",
            &call,
            &["group:sales"],
            &["deal:42"],
            "2026-08-20",
        ),
        episode(
            "note:globex-tools",
            "Globex already records advisor calls in Zox and likes its summaries.",
            &["group:sales"],
            &["deal:43"],
            "2026-09-16",
        ),
        episode(
            "note:ana",
            "Exec sponsor confirmed for the Acme renewal.",
            &["user:ana"],
            &["deal:42"],
            "2026-10-05",
        ),
        // Recency: the old note is the closer match to "renewal quote volume", the new one says
        // the same thing a year later with more words.
        episode(
            "note:initech-2025",
            "Initech renewal quote volume pricing.",
            &["group:sales"],
            &["deal:44"],
            "2025-06-01",
        ),
        episode(
            "note:initech",
            "Initech asked again for a renewal quote at volume, and for a discount.",
            &["group:sales"],
            &["deal:44"],
            "2026-10-02",
        ),
        // Diversity: three Slack messages match "discount pricing" better than the one call.
        episode(
            "slack:deals",
            "Discount: Initech wants a 15% discount on pricing.",
            &["group:sales"],
            &["deal:44"],
            "2026-10-03",
        ),
        episode(
            "slack:deals",
            "Discount pricing for Initech: legal says 15% is the floor.",
            &["group:sales"],
            &["deal:44"],
            "2026-10-04",
        ),
        episode(
            "slack:deals",
            "Pricing discount for Initech approved at 15%.",
            &["group:sales"],
            &["deal:44"],
            "2026-10-06",
        ),
        episode(
            "meeting:2026-10-07",
            "Initech's CFO walked through the board calendar, the audit timeline and her travel, \
             and said a discount on pricing might come up with procurement later.",
            &["group:sales"],
            &["deal:44"],
            "2026-10-07",
        ),
        // Freshness: a meeting booked for later is dated when it will be held.
        episode(
            "doc:calendar-initech-qbr",
            r#"{"meeting": "Initech QBR", "status": "scheduled"}"#,
            &["group:sales"],
            &["deal:44"],
            "2099-01-15",
        )
        .without_text_index(),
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
    assert_eq!(sources(&r)[0], "note:globex", "{r}");
    assert!(
        sources(&r)
            .iter()
            .all(|s| s == "note:globex" || s == "note:globex-tools"),
        "{r}"
    );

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
    assert_eq!(
        got.iter().filter(|s| *s == "meeting:2026-08-20").count(),
        1,
        "one hit per episode, though the call has several chunks: {r}"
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
    assert_eq!(sources(&r), ["note:globex-tools", "note:globex"], "{r}");

    // Recency: a newer source outranks an older one that matches a little better; recency: false
    // ranks by match alone. The answer says how far the reader's memory reaches.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "deal:44", "text": "renewal quote volume",
        "limit": 2, "diverse": false}),
    )
    .await;
    assert_eq!(sources(&r), ["note:initech", "note:initech-2025"], "{r}");
    assert!(
        r["as_of"].as_str().unwrap().starts_with("2026-"),
        "ranked as of now: {r}"
    );
    // The meeting booked for 2099 isn't how far memory reaches.
    assert_eq!(r["newest_source"], "2026-10-07T00:00:00Z", "{r}");
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "deal:44", "text": "renewal quote volume",
        "limit": 2, "recency": false, "diverse": false}),
    )
    .await;
    assert_eq!(sources(&r), ["note:initech-2025", "note:initech"], "{r}");
    // As of a date, recency is judged against that date (the answer's as_of).
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "deal:44", "text": "renewal quote volume",
        "limit": 2, "time": {"as_of": "2025-07-01"}, "diverse": false}),
    )
    .await;
    assert_eq!(r["as_of"], "2025-07-01T00:00:00Z", "{r}");
    assert_eq!(r["newest_source"], "2025-06-01T00:00:00Z", "{r}");
    // Without text, passages come newest first and say how far memory reaches too.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "deal:44", "limit": 1}),
    )
    .await;
    assert_eq!(sources(&r), ["meeting:2026-10-07"], "{r}");
    assert_eq!(r["newest_source"], "2026-10-07T00:00:00Z", "{r}");
    // A reader who may see nothing learns nothing about when anything happened.
    let cy = Principal::new("cy", &["ops"]);
    let r = q(
        store,
        scope,
        &cy,
        json!({"find": "passages", "about": "deal:44", "limit": 1}),
    )
    .await;
    assert_eq!(r["total"], 0, "{r}");
    assert!(r.get("newest_source").is_none(), "{r}");

    // An episode written without a text index never surfaces as a passage, though its facts do.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "zanzibar crm sync record"}),
    )
    .await;
    assert!(sources(&r).iter().all(|s| s != "crm:deal:hubspot"), "{r}");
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
    assert_eq!(hit["source"], "meeting:2026-08-20", "{r}");
    assert_eq!(hit["title"], CALL, "{r}");
    let id = hit["id"].as_str().unwrap();
    let (episode, chunk) = id.split_once('#').unwrap();
    assert!(chunk.parse::<i32>().unwrap() > 0, "{r}");
    let snippet = hit["snippet"].as_str().unwrap();
    assert!(
        snippet.contains("budget was approved") && snippet.starts_with('…'),
        "a short stretch around the match: {r}"
    );
    assert!(snippet.len() <= passages::SNIPPET_BYTES + 8, "{r}");

    // Reading a hit's id returns the text around it; an episode id alone, its start.
    let r = q(store, scope, &bo, json!({"find": "passages", "id": [id]})).await;
    let text = r["results"][0]["text"].as_str().unwrap();
    assert!(text.contains("budget was approved for Q1"), "{r}");
    assert!(
        r["results"][0]["shown"]
            .as_str()
            .unwrap()
            .ends_with(&format!("of {}", r["results"][0]["chunks"])),
        "{r}"
    );
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "id": episode}),
    )
    .await;
    let text = r["results"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with(CALL) && text.len() <= passages::READ_BYTES,
        "{r}"
    );

    // Searching the email and reading it gives the whole message.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "SOC 2 report", "limit": 1}),
    )
    .await;
    let id = r["results"][0]["id"].as_str().unwrap().to_string();
    let r = q(store, scope, &bo, json!({"find": "passages", "id": [id]})).await;
    assert!(
        r["results"][0]["text"]
            .as_str()
            .unwrap()
            .ends_with("Pricing looks fine."),
        "{r}"
    );
    assert!(r["results"][0].get("shown").is_none(), "whole: {r}");

    // about an account includes passages about its deals.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "account:7", "text": "security procurement"}),
    )
    .await;
    assert_eq!(r["results"][0]["source"], "email:dana@acme.example", "{r}");
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "account:8"}),
    )
    .await;
    assert_eq!(sources(&r), ["note:globex-tools", "note:globex"], "{r}");

    // Grouped by account: one row per account the hits roll up to, with its best hit.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "implementation timeline security report",
        "group_by": "account"}),
    )
    .await;
    let groups: Vec<(&str, &str)> = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["id"].as_str().unwrap(), g["name"].as_str().unwrap()))
        .collect();
    assert!(
        groups.contains(&("account:7", "Acme Insurance"))
            && groups.contains(&("account:8", "Globex Retail")),
        "{r}"
    );
    let acme = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == "account:7")
        .unwrap();
    assert!(
        acme["passages"].as_u64().unwrap() >= 2,
        "email and call: {r}"
    );
    assert!(acme["best"]["snippet"].is_string(), "{r}");

    // A name's alias joins the keyword search: the note says Zox, the question Zocks.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "Zocks", "limit": 3}),
    )
    .await;
    assert_eq!(r["results"][0]["source"], "note:globex-tools", "{r}");
    assert_eq!(r["variants"], json!({"Zocks": ["Zox"]}), "{r}");

    // Pages: the cursor continues where a limited search stopped.
    let first = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "Globex", "limit": 1}),
    )
    .await;
    let cursor = first["cursor"].as_str().expect("more hits remain");
    let second = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "text": "Globex", "limit": 1, "cursor": cursor}),
    )
    .await;
    assert_ne!(first["results"][0]["id"], second["results"][0]["id"]);

    // Nothing found says so without claiming absence.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "deal:404"}),
    )
    .await;
    assert!(r["note"].as_str().unwrap().contains("may not see"), "{r}");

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
    // ... nor does reading its id.
    let id = r["results"][0]["id"].as_str().unwrap().to_string();
    let r = q(store, scope, &bo, json!({"find": "passages", "id": [&id]})).await;
    assert_eq!(r["total"], 0, "{r}");
    assert_eq!(r["not_found"], json!([id]), "{r}");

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
    for (bad, says) in [
        (json!({"find": "passages", "id": "abc"}), "too short"),
        (
            json!({"find": "passages", "id": "abcdefgh#x"}),
            "<episode>#<chunk number>",
        ),
        (
            json!({"find": "passages", "id": "abcdefgh", "text": "x"}),
            "not both",
        ),
        (
            json!({"find": "passages", "text": "x", "group_by": "owner.name"}),
            "one entity type",
        ),
        (
            json!({"find": "passages", "text": "x", "group_by": "planet"}),
            "no type",
        ),
    ] {
        let e = query::run_json(store, &session, &bo, &bad)
            .await
            .unwrap_err();
        assert!(e.to_string().contains(says), "{bad}: {e}");
    }
}

/// Diversity over source kinds, and the flags' validation.
async fn diversity_holds(store: &Store, scope: &Scope) {
    let bo = Principal::new("bo", &["sales"]);
    // Diversity: the three Slack messages match best, but a page spreads over kinds of source,
    // so the call is on it by the second place; diverse: false keeps pure rank order. (Checked
    // against the index: before it, keyword scores of unindexed passages are estimates that tie.)
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "deal:44", "text": "discount pricing", "limit": 3}),
    )
    .await;
    let got = sources(&r);
    assert_eq!(got.len(), 3, "{r}");
    assert!(got[0].starts_with("slack:"), "{r}");
    assert_eq!(got[1], "meeting:2026-10-07", "{r}");
    assert!(
        got.iter().filter(|s| s.starts_with("slack:")).count() < 3,
        "{r}"
    );
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "passages", "about": "deal:44", "text": "discount pricing", "limit": 3,
        "diverse": false}),
    )
    .await;
    assert!(sources(&r).iter().all(|s| s.starts_with("slack:")), "{r}");
    for (bad, says) in [
        (
            json!({"find": "passages", "text": "x", "recency": "yes"}),
            "true or false",
        ),
        (
            json!({"find": "passages", "text": "x", "diverse": 1}),
            "true or false",
        ),
    ] {
        let session = store.pin(scope, MAIN).await.unwrap();
        let e = query::run_json(store, &session, &bo, &bad)
            .await
            .unwrap_err();
        assert!(e.to_string().contains(says), "{bad}: {e}");
    }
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
    let (n, files, embedded) = Box::pin(passages::update(&store, &scope)).await.unwrap();
    assert!(
        n >= 6 && files >= 1 && embedded >= 1 && embedded <= n,
        "indexed {n} passages ({embedded} embedded) from {files} files"
    );
    // Everything is held now: the second pass reads the index, not the tail.
    let again = Box::pin(passages::update(&store, &scope)).await.unwrap();
    assert_eq!(again, (0, 0, 0), "nothing left to index");
    Box::pin(passages_hold(&store, &scope)).await;
    Box::pin(diversity_holds(&store, &scope)).await;

    // The same episodes in new data files (a reload, or a compaction outside the engine): every
    // file the index holds is gone and every current one is new, yet no chunk is embedded again.
    let reload = tempfile::tempdir().unwrap();
    let catalog = platform::local(&format!("file://{}/wh", reload.path().display()))
        .await
        .unwrap();
    let reloaded = Store::new(catalog).with_index_base(store.index_base().to_string());
    reloaded.ensure_scope(&scope).await.unwrap();
    reloaded
        .set_schema(&scope, MAIN, "test", &Schema::load("sales").unwrap(), false)
        .await
        .unwrap();
    seed(&reloaded, &scope).await;
    Box::pin(search::update(&reloaded, &scope)).await.unwrap();
    let (n2, files2, embedded2) = Box::pin(passages::update(&reloaded, &scope)).await.unwrap();
    assert_eq!(
        (n2, files2, embedded2),
        (n, files, 0),
        "a rewrite keeps every chunk's vector"
    );
    Box::pin(passages_hold(&reloaded, &scope)).await;
}
