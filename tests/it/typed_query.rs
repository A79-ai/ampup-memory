//! Typed memory end to end on a local catalog: a schema committed into a scope, typed writes
//! checked against it, and the query language over them, both before the search index holds
//! the facts (the unindexed tail, filtered in memory) and after (Lance prefilters), which must
//! agree. The sales schema is one schema among several: a branch tries another, and a scope
//! without one stays untyped.

use memstore::query::schema::{self, Schema};
use memstore::{Episode, Fact, MAIN, Principal, Scope, Store, platform, query, search};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

fn at(day: &str) -> i64 {
    schema::parse_instant(day).unwrap()
}

/// A fact citing `ep`, valid from `day`.
fn fact(e: &str, p: &str, v: &str, day: &str, ep: &Episode) -> Fact {
    let mut f = Fact::new(e, p, v).from_episodes(&[ep]);
    f.valid_from = at(day);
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

fn ids(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

/// Seed a small sales org: two accounts, three deals (one with a stage history), contacts,
/// a competitor, a commitment, and one fact only Ana may see.
async fn seed(store: &Store, scope: &Scope) {
    let crm = Episode::new("crm:hubspot", b"crm sync 2026-10-07", &["group:sales"]);
    let call = Episode::new(
        "call:2026-10-08",
        b"Dana: we are also looking at Gong. Ana: I will send the security review by Oct 20.",
        &["group:sales"],
    );
    let private = Episode::new("note:ana", b"exec sponsor call booked", &["user:ana"]);
    let e = &crm;
    let mut facts = vec![
        fact("rep:ana", "_name", "Ana Ruiz", "2026-01-01", e),
        fact("rep:bo", "_name", "Bo Chen", "2026-01-01", e),
        fact("account:7", "_name", "Acme Insurance", "2026-01-01", e),
        fact("account:7", "_alias", "Acme", "2026-01-01", e),
        fact("account:7", "industry", "insurance", "2026-01-01", e),
        fact("account:7", "owner", "rep:ana", "2026-01-01", e),
        fact("account:8", "_name", "Globex Retail", "2026-01-01", e),
        fact("account:8", "industry", "retail", "2026-01-01", e),
        fact("contact:3", "_name", "Dana Ruiz", "2026-02-01", e),
        fact("contact:3", "account", "account:7", "2026-02-01", e),
        fact(
            "contact:3",
            "last_contacted_at",
            "2026-09-01T10:00:00Z",
            "2026-09-01",
            e,
        ),
        fact("contact:4", "_name", "Eli Park", "2026-02-01", e),
        fact("contact:4", "account", "account:8", "2026-02-01", e),
        fact(
            "contact:4",
            "last_contacted_at",
            "2026-10-10T10:00:00Z",
            "2026-10-10",
            e,
        ),
        fact("competitor:gong", "_name", "Gong", "2026-01-01", e),
        // deal 42: discovery, then negotiation on Oct 7
        fact("deal:42", "_name", "Acme renewal", "2026-08-01", e),
        fact("deal:42", "account", "account:7", "2026-08-01", e),
        fact("deal:42", "owner", "rep:ana", "2026-08-01", e),
        fact("deal:42", "amount", "$120,000", "2026-08-01", e),
        fact("deal:42", "close_date", "2026-12-15", "2026-08-01", e),
        fact("deal:42", "status", "open", "2026-08-01", e),
        fact("deal:42", "stage", "discovery", "2026-08-01", e),
        fact("deal:42", "stage", "negotiation", "2026-10-07", e),
        fact("deal:42", "champion", "contact:3", "2026-08-15", &call),
        fact(
            "deal:42",
            "competitor",
            "competitor:gong",
            "2026-10-08",
            &call,
        ),
        // deal 43: negotiation, then won
        fact("deal:43", "_name", "Globex pilot", "2026-07-01", e),
        fact("deal:43", "account", "account:8", "2026-07-01", e),
        fact("deal:43", "owner", "rep:bo", "2026-07-01", e),
        fact("deal:43", "amount", "30000", "2026-07-01", e),
        fact("deal:43", "stage", "negotiation", "2026-09-01", e),
        fact("deal:43", "stage", "closed_won", "2026-10-01T15:30:00Z", e),
        fact("deal:43", "status", "won", "2026-10-01T15:30:00Z", e),
        // deal 44
        fact("deal:44", "_name", "Acme expansion", "2026-09-01", e),
        fact("deal:44", "account", "account:7", "2026-09-01", e),
        fact("deal:44", "owner", "rep:ana", "2026-09-01", e),
        fact("deal:44", "amount", "60000", "2026-09-01", e),
        fact("deal:44", "stage", "proposal", "2026-09-01", e),
        fact("deal:44", "status", "open", "2026-09-01", e),
        fact("deal:44", "champion", "contact:4", "2026-09-10", e),
        fact("deal:44", "competitor", "competitor:gong", "2026-09-10", e),
        fact(
            "deal:44",
            "next_step",
            "Exec sponsor call",
            "2026-10-09",
            &private,
        ),
        // a commitment from the call
        fact("commitment:1", "owner", "rep:ana", "2026-10-08", &call),
        fact(
            "commitment:1",
            "action",
            "Send the security review",
            "2026-10-08",
            &call,
        ),
        fact("commitment:1", "due", "2026-10-20", "2026-10-08", &call),
        fact("commitment:1", "status", "open", "2026-10-08", &call),
        fact("commitment:1", "about", "deal:42", "2026-10-08", &call),
        // objections, each tied to the meeting it was raised in
        fact("meeting:m1", "status", "completed", "2026-10-08", &call),
        fact("meeting:m2", "status", "completed", "2026-09-10", e),
        fact("meeting:m3", "status", "completed", "2026-09-20", e),
        fact("objection:1", "category", "pricing", "2026-10-08", &call),
        fact("objection:1", "about", "deal:42", "2026-10-08", &call),
        fact(
            "objection:1",
            "raised_in",
            "meeting:m1",
            "2026-10-08",
            &call,
        ),
        fact("objection:2", "category", "security", "2026-10-08", &call),
        fact("objection:2", "about", "deal:42", "2026-10-08", &call),
        fact(
            "objection:2",
            "raised_in",
            "meeting:m1",
            "2026-10-08",
            &call,
        ),
        fact("objection:3", "category", "pricing", "2026-09-10", e),
        fact("objection:3", "about", "deal:44", "2026-09-10", e),
        fact("objection:3", "raised_in", "meeting:m2", "2026-09-10", e),
    ];
    facts[0].quote = Some("Ana Ruiz".into());
    store
        .commit(
            scope,
            "seed",
            &[crm.clone(), call.clone(), private.clone()],
            &facts,
        )
        .await
        .unwrap();
}

/// Every query family the language supports, as a member of the sales team.
async fn queries_hold(store: &Store, scope: &Scope) {
    let bo = Principal::new("bo", &["sales"]);
    let ana = Principal::new("ana", &["sales"]);
    let pinned = json!({"as_of": "2026-10-12T12:00:00Z"});

    // Entity card: the current stage wins, money is a number, dotted selects follow refs.
    let r = q(
        store,
        scope,
        &bo,
        json!({"id": "deal:42",
        "select": ["stage", "amount", "owner.name", "account.name"], "include": ["evidence"]}),
    )
    .await;
    let card = &r["results"][0];
    assert_eq!(card["values"]["stage"]["value"], "negotiation", "{r}");
    assert_eq!(card["values"]["amount"]["value"], 120000.0);
    assert_eq!(card["values"]["owner.name"], "Ana Ruiz");
    assert_eq!(card["values"]["account.name"], "Acme Insurance");
    assert_eq!(card["name"], "Acme renewal");
    assert!(card["values"]["stage"]["evidence"]["source_episodes"].is_array());
    assert_eq!(r["schema_version"], "sales@1");

    // As of mid-September the stage was still discovery.
    let r = q(
        store,
        scope,
        &bo,
        json!({"id": "deal:42", "select": ["stage"],
        "time": {"as_of": "2026-09-15"}}),
    )
    .await;
    assert_eq!(
        r["results"][0]["values"]["stage"]["value"], "discovery",
        "{r}"
    );

    // Only the current value counts: deal 43 was in negotiation but is won now.
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "deal",
        "where": [{"attr": "stage", "eq": "negotiation"}]}),
    )
    .await;
    assert_eq!(ids(&r), ["deal:42"], "{r}");
    // ...but in September it was in negotiation.
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "deal", "time": {"as_of": "2026-09-15"},
        "where": [{"attr": "stage", "eq": "negotiation"}]}),
    )
    .await;
    assert_eq!(ids(&r), ["deal:43"], "{r}");

    // Ranges on money, and ordering by it.
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "deal", "where": [{"attr": "amount", "gte": 50000}],
        "order": [{"by": "amount", "dir": "desc"}]}),
    )
    .await;
    let order: Vec<&str> = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["deal:42", "deal:44"], "{r}");

    // Relations: deals at insurance accounts; the champion of deal 42.
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "deal", "where": [
        {"rel": "account", "to": {"where": [{"attr": "industry", "eq": "insurance"}]}}]}),
    )
    .await;
    assert_eq!(ids(&r), ["deal:42", "deal:44"], "{r}");
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "contact", "where": [
        {"rel_from": "champion", "from": {"id": "deal:42"}}]}),
    )
    .await;
    assert_eq!(ids(&r), ["contact:3"], "{r}");

    // Cross-entity screen: Gong came up and the champion has gone quiet for two weeks.
    let r = q(store, scope, &bo, json!({"type": "deal", "time": pinned, "where": [
        {"attr": "competitor", "eq": "competitor:gong"},
        {"rel": "champion", "to": {"where": [{"attr": "last_contacted_at", "older_than": "14d"}]}}]})).await;
    assert_eq!(ids(&r), ["deal:42"], "{r}");

    // Counts with a group and a sum.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "count", "type": "deal", "group_by": "stage",
        "metrics": ["count", {"sum": "amount"}]}),
    )
    .await;
    assert_eq!(r["total"], 3, "{r}");
    let groups = r["groups"].as_array().unwrap();
    let neg = groups.iter().find(|g| g["stage"] == "negotiation").unwrap();
    assert_eq!(
        (neg["count"].as_u64(), neg["sum_amount"].as_f64()),
        (Some(1), Some(120000.0))
    );

    // Several attributes group together; a dotted path groups by the referenced record.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "count", "type": "deal", "group_by": ["owner.name", "status"],
        "metrics": [{"sum": "amount"}]}),
    )
    .await;
    let groups: Vec<(String, String, u64, f64)> = r["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["owner.name"].as_str().unwrap().to_string(),
                g["status"].as_str().unwrap().to_string(),
                g["count"].as_u64().unwrap(),
                g["sum_amount"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        groups,
        [
            ("Ana Ruiz".into(), "open".into(), 2, 180000.0),
            ("Bo Chen".into(), "won".into(), 1, 30000.0)
        ],
        "{r}"
    );
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "count", "type": "contact", "group_by": "account.industry"}),
    )
    .await;
    let mut industries: Vec<(String, u64)> = r["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["account.industry"].as_str().unwrap().to_string(),
                g["count"].as_u64().unwrap(),
            )
        })
        .collect();
    industries.sort();
    assert_eq!(
        industries,
        [("insurance".into(), 1), ("retail".into(), 1)],
        "{r}"
    );

    // The whole history of deal 42, oldest change last; a naive timestamp reads as UTC.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "changes", "id": "deal:42", "select": ["stage"], "time": "all"}),
    )
    .await;
    let stages: Vec<(&str, &str)> = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["change"].as_str().unwrap(), c["value"].as_str().unwrap()))
        .collect();
    assert_eq!(
        stages,
        [("changed", "negotiation"), ("added", "discovery")],
        "{r}"
    );
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "changes", "id": "deal:42", "select": ["stage"],
        "time": {"as_of": "2026-10-01T00:00:00"}}),
    )
    .await;
    assert_eq!(
        r["total"], 1,
        "only the discovery stage had begun by Oct 1: {r}"
    );

    // Counts per event: objections grouped by their deal's stage (one hop), and how many of
    // the meetings raised a pricing objection.
    let r = q(
        store,
        scope,
        &ana,
        json!({"find": "count", "type": "objection", "group_by": "about.stage"}),
    )
    .await;
    let by: BTreeMap<String, u64> = r["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["about.stage"].as_str().unwrap().to_string(),
                g["count"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        by,
        BTreeMap::from([("negotiation".into(), 2), ("proposal".into(), 1)]),
        "{r}"
    );
    let r = q(
        store,
        scope,
        &ana,
        json!({"find": "count", "type": "meeting", "where": [{"rel_from": "raised_in", "from":
            {"type": "objection", "where": [{"attr": "category", "eq": "pricing"}]}}]}),
    )
    .await;
    assert_eq!(r["total"], 2, "{r}");

    // Named metrics from the schema; a caller can narrow them.
    let r = q(
        store,
        scope,
        &ana,
        json!({"metric": "objections_by_deal_stage"}),
    )
    .await;
    assert_eq!(r["total"], 3, "{r}");
    let r = q(
        store,
        scope,
        &ana,
        json!({"metric": "objections_by_category",
               "where": [{"attr": "raised_in", "eq": "meeting:m1"}]}),
    )
    .await;
    assert_eq!(r["total"], 2, "{r}");
    let r = q(
        store,
        scope,
        &ana,
        json!({"metric": "open_commitments_by_owner"}),
    )
    .await;
    assert_eq!(r["groups"][0]["owner.name"], "Ana Ruiz", "{r}");

    // A window ending on a date includes that whole day: deal 43 was won at 15:30 on Oct 1.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "changes", "id": "deal:43", "select": ["status"],
        "time": {"between": ["2026-09-25", "2026-10-01"]}}),
    )
    .await;
    assert_eq!(
        r["total"], 1,
        "the Oct 1 win is inside a window ending Oct 1: {r}"
    );

    // What changed on deal 42 this week.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "changes", "id": "deal:42",
        "time": {"between": ["2026-10-01", "2026-10-12"]}}),
    )
    .await;
    let stage = r["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["predicate"] == "stage")
        .unwrap();
    assert_eq!(
        (stage["change"].as_str(), stage["previous"].as_str()),
        (Some("changed"), Some("discovery")),
        "{r}"
    );
    assert!(
        r["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["predicate"] == "competitor")
    );

    // Open commitments by owner, and resolving a name.
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "commitment", "where": [
        {"attr": "owner", "eq": "rep:ana"}, {"attr": "status", "in": ["open", "stale"]}],
        "select": ["action", "due"]}),
    )
    .await;
    assert_eq!(
        r["results"][0]["values"]["action"]["value"], "Send the security review",
        "{r}"
    );
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "account", "match": {"name": "acme"}}),
    )
    .await;
    assert_eq!(ids(&r), ["account:7"], "{r}");

    // Missing and not.
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "deal", "where": [{"attr": "close_date", "missing": true}]}),
    )
    .await;
    assert_eq!(ids(&r), ["deal:43", "deal:44"], "{r}");
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "deal", "where": [{"not": {"attr": "status", "eq": "open"}}]}),
    )
    .await;
    assert_eq!(ids(&r), ["deal:43"], "{r}");

    // Permissions: Ana's private next step is hers alone.
    let mine = q(
        store,
        scope,
        &ana,
        json!({"id": "deal:44", "select": ["next_step"]}),
    )
    .await;
    assert_eq!(
        mine["results"][0]["values"]["next_step"]["value"],
        "Exec sponsor call"
    );
    let theirs = q(
        store,
        scope,
        &bo,
        json!({"id": "deal:44", "select": ["next_step"]}),
    )
    .await;
    assert!(
        theirs["results"][0]["values"].get("next_step").is_none(),
        "{theirs}"
    );
    let r = q(
        store,
        scope,
        &bo,
        json!({"type": "deal", "where": [{"attr": "next_step", "exists": true}]}),
    )
    .await;
    assert!(ids(&r).is_empty(), "{r}");

    // Facts for one entity, filtered to predicates.
    let r = q(
        store,
        scope,
        &bo,
        json!({"find": "facts", "id": "deal:42", "select": ["stage"], "time": "all"}),
    )
    .await;
    assert_eq!(r["total"], 2, "{r}");

    // Paging: the pages of a query, followed by their cursors, are exactly its full result.
    for base in [
        json!({"find": "facts", "type": "deal"}),
        json!({"type": "deal", "order": [{"by": "amount", "dir": "desc"}]}),
    ] {
        let mut all = base.clone();
        all["limit"] = json!(500);
        let whole = q(store, scope, &ana, all).await;
        let key = |v: &Value| match v.get("evidence") {
            Some(e) => e["fact_id"].as_str().unwrap().to_string(),
            None => v["id"].as_str().unwrap().to_string(),
        };
        let want: Vec<String> = whole["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(key)
            .collect();
        assert!(want.len() > 2, "{whole}");
        assert_eq!(whole["cursor"], Value::Null);
        let (mut got, mut cursor) = (vec![], Value::Null);
        loop {
            let mut page = base.clone();
            page["limit"] = json!(2);
            if !cursor.is_null() {
                page["cursor"] = cursor.clone();
            }
            let r = q(store, scope, &ana, page).await;
            got.extend(r["results"].as_array().unwrap().iter().map(key));
            cursor = r["cursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        assert_eq!(got, want, "{base}");
    }

    // Mistakes come back as reasons.
    let session = store.pin(scope, MAIN).await.unwrap();
    for (bad, why) in [
        (json!({"type": "dael"}), "no type"),
        (
            json!({"type": "deal", "where": [{"attr": "colour", "eq": "red"}]}),
            "no attribute",
        ),
        (
            json!({"type": "deal", "where": [{"attr": "stage", "gt": "a"}]}),
            "ranges need",
        ),
        (json!({"find": "changes", "id": "deal:42"}), "between"),
        (
            json!({"find": "count", "type": "deal", "group_by": "stage.name"}),
            "not a reference",
        ),
        (
            json!({"find": "count", "type": "deal", "group_by": "owner.colour"}),
            "no attribute",
        ),
        (
            json!({"find": "count", "type": "deal", "group_by": "account.owner.name"}),
            "one hop",
        ),
        (
            json!({"find": "count", "type": "deal", "group_by": 7}),
            "group_by is",
        ),
        (
            json!({"find": "count", "type": "objection", "group_by": "category.x"}),
            "not a reference",
        ),
        (
            json!({"find": "count", "type": "objection", "group_by": "about.account.name"}),
            "one hop",
        ),
        (json!({"metric": "win_rate"}), "no metric"),
        (
            json!({"type": "deal", "cursor": "2.0000000000000000"}),
            "different query",
        ),
        (
            json!({"find": "count", "type": "deal", "cursor": "2.x"}),
            "cursor pages",
        ),
        (
            json!({"metric": "pipeline_by_stage", "select": ["x"]}),
            "a metric query takes",
        ),
    ] {
        let e = query::run_json(store, &session, &bo, &bad)
            .await
            .unwrap_err();
        assert!(e.to_string().contains(why), "{bad}: {e}");
        assert!(
            e.downcast_ref::<query::QueryError>().is_some(),
            "{bad}: not a caller error"
        );
    }
}

#[tokio::test]
async fn sales_schema_typed_writes_and_queries() {
    // Boxed: index builds and queries make large futures; keep them off the test thread's stack.
    Box::pin(sales_schema()).await
}

async fn sales_schema() {
    let (_dir, store) = store().await;
    let scope = Scope::Team("sales".into());
    store.ensure_scope(&scope).await.unwrap();
    store
        .set_schema(&scope, MAIN, "test", &Schema::load("sales").unwrap(), false)
        .await
        .unwrap();
    seed(&store, &scope).await;

    // Writes are checked against the schema.
    let ep = Episode::new("crm", b"bad writes", &["group:sales"]);
    for (e, p, v, why) in [
        ("deal:42", "amount", "lots", "not a number"),
        ("deal:42", "account", "contact:3", "expected account"),
        ("deal:42", "status", "maybe", "not one of"),
        ("acme", "industry", "x", "names no type"),
        ("deal:42", "colour", "red", "no predicate"),
    ] {
        let err = store
            .commit(
                &scope,
                "test",
                std::slice::from_ref(&ep),
                &[Fact::new(e, p, v).from_episodes(&[&ep])],
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains(why), "{e}.{p}={v}: {err}");
    }

    // Before indexing (unindexed tail, filtered in memory) and after (index prefilters).
    Box::pin(queries_hold(&store, &scope)).await;
    let (rows, _) = Box::pin(search::update(&store, &scope)).await.unwrap();
    assert!(rows > 40, "indexed {rows} rows");
    Box::pin(queries_hold(&store, &scope)).await;

    // Text search narrowed by type.
    let bo = Principal::new("bo", &["sales"]);
    let r = q(
        &store,
        &scope,
        &bo,
        json!({"type": "commitment", "text": "security review"}),
    )
    .await;
    assert_eq!(ids(&r), ["commitment:1"], "{r}");
    let r = q(
        &store,
        &scope,
        &bo,
        json!({"find": "facts", "type": "deal", "text": "security review"}),
    )
    .await;
    assert!(
        r["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["type"] == "deal"),
        "{r}"
    );
}

#[tokio::test]
async fn schemas_are_per_scope_and_per_branch() {
    Box::pin(per_scope_and_branch()).await
}

async fn per_scope_and_branch() {
    let (_dir, store) = store().await;
    let sales = Scope::Team("sales".into());
    let eng = Scope::Team("eng".into());
    let plain = Scope::User("u1".into());
    for s in [&sales, &eng, &plain] {
        store.ensure_scope(s).await.unwrap();
    }
    store
        .set_schema(&sales, MAIN, "t", &Schema::load("sales").unwrap(), false)
        .await
        .unwrap();
    store
        .set_schema(
            &eng,
            MAIN,
            "t",
            &Schema::load("engineering").unwrap(),
            false,
        )
        .await
        .unwrap();
    let ep = Episode::new(
        "slack:#eng",
        b"we decided to ship csv export behind a flag",
        &["*"],
    );
    let feature = Fact::new("csv export", "decision", "ship behind a flag").from_episodes(&[&ep]);

    // The same fact: untyped scope takes it as is, the engineering schema types it,
    // the sales schema refuses it (no type names "csv export").
    store
        .commit(
            &plain,
            "t",
            std::slice::from_ref(&ep),
            std::slice::from_ref(&feature),
        )
        .await
        .unwrap();
    store
        .commit(
            &eng,
            "t",
            std::slice::from_ref(&ep),
            std::slice::from_ref(&feature),
        )
        .await
        .unwrap();
    assert!(
        store
            .commit(
                &sales,
                "t",
                std::slice::from_ref(&ep),
                std::slice::from_ref(&feature)
            )
            .await
            .is_err()
    );

    let anyone = Principal::new("x", &[]);
    let r = q(
        &store,
        &eng,
        &anyone,
        json!({"type": "feature", "where": [{"attr": "decision", "contains": "flag"}]}),
    )
    .await;
    assert_eq!(ids(&r), ["csv export"], "{r}");
    assert_eq!(r["schema_version"], "engineering@1");
    // No schema: no types, but filters on attributes still work, untyped.
    let r = q(
        &store,
        &plain,
        &anyone,
        json!({"where": [{"attr": "decision", "contains": "flag"}]}),
    )
    .await;
    assert_eq!(ids(&r), ["csv export"], "{r}");
    assert_eq!(r["schema_version"], Value::Null);

    // Try the engineering schema on a branch of the sales scope: main keeps sales.
    store.create_branch(&sales, "try-eng", "t").await.unwrap();
    store
        .set_schema(
            &sales,
            "try-eng",
            "t",
            &Schema::load("engineering").unwrap(),
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        store.schema(&sales, MAIN).await.unwrap().unwrap().name,
        "sales"
    );
    assert_eq!(
        store.schema(&sales, "try-eng").await.unwrap().unwrap().name,
        "engineering"
    );
    store
        .commit_on(
            &sales,
            "try-eng",
            "t",
            std::slice::from_ref(&ep),
            std::slice::from_ref(&feature),
        )
        .await
        .unwrap();
    assert!(
        store
            .commit(
                &sales,
                "t",
                std::slice::from_ref(&ep),
                std::slice::from_ref(&feature)
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn breaking_schema_changes_need_a_version_on_main() {
    Box::pin(breaking_on_main()).await
}

async fn breaking_on_main() {
    let (_dir, store) = store().await;
    let scope = Scope::Team("sales".into());
    store.ensure_scope(&scope).await.unwrap();
    let v1 = Schema::load("sales").unwrap();
    store
        .set_schema(&scope, MAIN, "t", &v1, false)
        .await
        .unwrap();

    // Additive (a new predicate) goes straight onto main at the same version.
    let mut more = v1.clone();
    more.types.get_mut("deal").unwrap().predicates.insert(
        "region".into(),
        serde_json::from_value(json!({"type": "string"})).unwrap(),
    );
    store
        .set_schema(&scope, MAIN, "t", &more, false)
        .await
        .unwrap();

    // Breaking (an enum value removed): refused on main, even when allowed, until the version rises.
    let mut fewer = more.clone();
    let status = fewer
        .types
        .get_mut("deal")
        .unwrap()
        .predicates
        .get_mut("status")
        .unwrap();
    status.values = Some(vec!["open".into(), "won".into()]);
    let e = store
        .set_schema(&scope, MAIN, "t", &fewer, false)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("enum values removed"), "{e}");
    let e = store
        .set_schema(&scope, MAIN, "t", &fewer, true)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("breaking change"), "{e}");

    // A branch takes it as is, but merging it onto main needs the version raised.
    store.create_branch(&scope, "v2", "t").await.unwrap();
    store
        .set_schema(&scope, "v2", "t", &fewer, false)
        .await
        .unwrap();
    let e = store.merge(&scope, "v2", "t").await.unwrap_err();
    assert!(e.to_string().contains("raise"), "{e}");
    assert_eq!(
        store.schema(&scope, MAIN).await.unwrap().unwrap(),
        Arc::new(more.clone())
    );
    fewer.version = 2;
    store
        .set_schema(&scope, "v2", "t", &fewer, false)
        .await
        .unwrap();
    store.merge(&scope, "v2", "t").await.unwrap();
    // Main can also take it directly at v2 with the go-ahead.
    store
        .set_schema(&scope, MAIN, "t", &fewer, true)
        .await
        .unwrap();
    assert_eq!(
        store.schema(&scope, MAIN).await.unwrap().unwrap().version,
        2
    );

    // Never backwards.
    let e = store
        .set_schema(&scope, MAIN, "t", &more, true)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("backwards"), "{e}");
}

/// The example query a built-in schema gives agents runs on a scope with that schema.
#[tokio::test]
async fn schema_example_queries_run() {
    Box::pin(async {
        let (_dir, store) = store().await;
        let who = Principal::new("ana", &[]);
        for name in schema::BUILTIN {
            let scope = Scope::Team((*name).into());
            store.ensure_scope(&scope).await.unwrap();
            let s = Schema::load(name).unwrap();
            store
                .set_schema(&scope, MAIN, "test", &s, false)
                .await
                .unwrap();
            let example = s.example_query().unwrap();
            let out = q(&store, &scope, &who, example).await;
            assert!(out["results"].is_array(), "{name}: {out}");
        }
    })
    .await
}

#[tokio::test]
async fn counts_over_many_entities_match_each_reader() {
    Box::pin(many_entities()).await
}

/// More entities of one type than fit in one id chunk: their grouped values and newer versions
/// are read in one scan of the type, and each reader's counts must still be what they can see,
/// before indexing and after.
async fn many_entities() {
    let (_dir, store) = store().await;
    let scope = Scope::Team("sales".into());
    store.ensure_scope(&scope).await.unwrap();
    store
        .set_schema(&scope, MAIN, "test", &Schema::load("sales").unwrap(), false)
        .await
        .unwrap();
    let crm = Episode::new("crm:a", b"crm sync", &["group:sales"]);
    let later = Episode::new("crm:b", b"crm sync, later", &["group:sales"]);
    let private = Episode::new("note:ana", b"ana's own notes", &["user:ana"]);
    let n = 1200;
    let mut facts = vec![];
    for i in 0..n {
        let d = format!("deal:{i}");
        facts.push(fact(&d, "_name", &format!("Deal {i}"), "2026-01-01", &crm));
        if i < n - 20 {
            facts.push(fact(
                &d,
                "stage",
                &format!("S{}", i % 3),
                "2026-01-01",
                &crm,
            ));
        }
        if i < 300 {
            facts.push(fact(&d, "stage", "Won", "2026-02-01", &later));
        } else if i < 400 {
            facts.push(fact(&d, "stage", "Lost", "2026-02-01", &private));
        }
    }
    store
        .commit(&scope, "test", &[crm, later, private], &facts)
        .await
        .unwrap();
    let expected = |ana: bool| -> BTreeMap<String, u64> {
        let mut m = BTreeMap::new();
        for i in 0..n {
            let stage = match i {
                _ if i >= n - 20 => "(none)".to_string(),
                _ if i < 300 => "Won".to_string(),
                _ if i < 400 && ana => "Lost".to_string(),
                _ => format!("S{}", i % 3),
            };
            *m.entry(stage).or_default() += 1;
        }
        m
    };
    let hold = async |store: &Store| {
        for (name, ana) in [("dana", false), ("ana", true)] {
            let r = q(
                store,
                &scope,
                &Principal::new(name, &["sales"]),
                json!({"find": "count", "type": "deal", "group_by": "stage"}),
            )
            .await;
            let got: BTreeMap<String, u64> = r["groups"]
                .as_array()
                .unwrap()
                .iter()
                .map(|g| {
                    (
                        g["stage"].as_str().unwrap().to_string(),
                        g["count"].as_u64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(r["total"], json!(n), "{r}");
            assert_eq!(got, expected(ana), "as {name}");
        }
    };
    hold(&store).await;
    Box::pin(search::update(&store, &scope)).await.unwrap();
    hold(&store).await;
}
