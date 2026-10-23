//! Goal-oriented extraction from the scope's schema, with no goal: the schema's `extract` section names the
//! episodes to read (recorded calls about a deal), and each is read with the schema and its episode type's
//! catalog offered, told what the memory is for by the schema's description and guidance. A page outside the
//! sources is never read. The schema's next version adds a predicate, and `memstore backfill` asks the calls only
//! that, once.
//!
//! With `extract.aggregates` the schema also summarises what it extracts per subject, and the brief reads that
//! summary, as a goal's.
//!
//! A real `memstore serve --local` reads; the model is goal_flow's fake, which answers only the predicates a
//! prompt offers, and scores a summary by which calls' facts it was shown.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memstore::query::schema::Schema;
use memstore::{Episode, MAIN, Scope};
use serde_json::json;

use crate::goal_flow::{
    CALL_A, CALL_B, Model, REP, brief, cli, fake_model, free_port, json_of, note_of,
    read_and_summarise, serve, values,
};

/// The scope's schema: deals and the calls about them, read from recorded AmpUp meetings; `budget` adds
/// `deal.budget_note`.
fn schema(budget: bool) -> Schema {
    let mut deal = json!({"description": "A sales deal", "predicates": {
        "stage": {"type": "string", "description": "where the deal stands"}}});
    if budget {
        deal["predicates"]["budget_note"] =
            json!({"type": "string", "description": "the budget as stated"});
    }
    Schema::parse(
        &json!({"name": "deals", "description": "Know where every deal stands",
                "guidance": ["Keep what the buyer says hurts, and who else they look at."],
                "types": {"deal": deal, "meeting": {"description": "A recorded call", "predicates": {
                    "title": {"type": "string", "description": "what the call was called"}}}},
                "extract": {"sources": {"prefixes": ["ampup:meeting:"]}}})
        .to_string(),
    )
    .unwrap()
}

/// Two calls about deal D1 and a handbook page, under the first schema.
async fn fill(dir: &std::path::Path) {
    fill_with(dir, &schema(false)).await
}

/// Two calls about deal D1 and a handbook page, under `first`.
async fn fill_with(dir: &std::path::Path, first: &Schema) {
    let store = crate::local_store(dir).await;
    let scope = Scope::Org;
    store.ensure_scope(&scope).await.unwrap();
    store
        .set_schema(&scope, MAIN, "admin", first, false)
        .await
        .unwrap();
    let call = |id: &str, said: &str| {
        let body = json!({"meeting": format!("meeting:{id}"),
                          "participants": [{"id": format!("rep:{REP}"), "name": "Rep"}],
                          "turns": [{"speaker": said.split(':').next().unwrap(), "start_time": 1.0,
                                     "text": said.split_once(": ").unwrap().1}]});
        let mut e = Episode::sourced(
            &format!("ampup:meeting:{id}"),
            body.to_string().as_bytes(),
            &["group:local"],
        );
        e.about = vec![format!("meeting:{id}"), "deal:D1".into()];
        e
    };
    let page = Episode::sourced(
        "doc:handbook",
        b"ZHANDBOOK our pain is that expenses are filed late.",
        &["group:local"],
    );
    store
        .commit(
            &scope,
            "connector",
            &[call("A", CALL_A), call("B", CALL_B), page],
            &[],
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schemas_extract_section_reads_its_sources_and_its_next_version_backfills_only_what_it_adds()
 {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    fill(dir.path()).await;

    // Served: the calls are read with the schema, until both calls' facts are there.
    {
        let port = free_port();
        let _server = serve(dir.path(), port, model_port).await;
        let t = Instant::now();
        while values(dir.path(), "deal:D1", "competitor").await.is_empty() {
            assert!(t.elapsed() < Duration::from_secs(60), "never extracted");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
    assert_eq!(
        values(dir.path(), "deal:D1", "pain").await,
        ["manual call scoring"]
    );
    assert_eq!(values(dir.path(), "deal:D1", "competitor").await, ["Gong"]);
    let reads: Vec<String> = model
        .lock()
        .unwrap()
        .prompts
        .iter()
        .filter(|p| p.contains("Predicates by subject"))
        .cloned()
        .collect();
    assert_eq!(reads.len(), 2, "one read per call, none of the page");
    for p in &reads {
        assert!(
            p.contains(
                "What this memory is for: Know where every deal stands. Keep what the buyer says hurts"
            ),
            "{p}"
        );
        // The schema's own predicate is offered beside the catalog's; what v2 adds isn't yet.
        assert!(p.contains("  - stage:") && p.contains("  - pain:"), "{p}");
        assert!(!p.contains("  - budget_note:"), "{p}");
        assert!(!p.contains("ZHANDBOOK"), "{p}");
    }
    let store = crate::local_store(dir.path()).await;
    assert_eq!(
        store
            .extracted(&Scope::Org, "schema@v1")
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        store.extracted(&Scope::Org, "schema").await.unwrap().len(),
        2
    );

    // The schema's next version adds deal.budget_note: a backfill asks each call only that.
    store
        .set_schema(&Scope::Org, MAIN, "admin", &schema(true), false)
        .await
        .unwrap();
    drop(store);
    let backfill = |args: &[&str]| {
        let mut a = vec!["backfill", "org"];
        a.extend_from_slice(args);
        let (ok, text) = cli(dir.path(), model_port, &a);
        assert!(ok, "{text}");
        json_of(&text)
    };
    let dry = backfill(&["--dry-run"]);
    assert_eq!(
        (dry["goal"].clone(), dry["version"].clone()),
        (json!("schema"), json!(2)),
        "{dry}"
    );
    assert_eq!(
        (dry["read_whole"].clone(), dry["read_since"].clone()),
        (json!(0), json!(2)),
        "{dry}"
    );
    let before = model.lock().unwrap().prompts.len();
    let run = backfill(&[]);
    assert_eq!(run["read_since"], 2, "{run}");
    assert_eq!(run["facts"], 1, "only B states a budget: {run}");
    let asked: Vec<String> = model.lock().unwrap().prompts[before..].to_vec();
    assert_eq!(asked.len(), 2);
    for p in &asked {
        assert!(p.contains("  - budget_note:"), "{p}");
        assert!(
            !p.contains("  - pain:") && !p.contains("  - competitor:"),
            "asked again: {p}"
        );
    }
    assert_eq!(
        values(dir.path(), "deal:D1", "budget_note").await,
        ["50k for the year"]
    );
    // A second run reads nothing.
    let again = backfill(&[]);
    assert_eq!(
        (again["read_since"].clone(), again["read_whole"].clone()),
        (json!(0), json!(0)),
        "{again}"
    );

    // A schema with no `extract` section reads nothing more: there is nothing to backfill.
    {
        let store = crate::local_store(dir.path()).await;
        let mut plain = schema(true);
        plain.extract = None;
        store
            .set_schema(&Scope::Org, MAIN, "admin", &plain, false)
            .await
            .unwrap();
    }
    let (ok, text) = cli(dir.path(), model_port, &["backfill", "org"]);
    assert!(!ok && text.contains("extracts nothing"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_schemas_extract_section_summarises_its_subjects_and_the_brief_reads_the_summary() {
    let model = Arc::new(Mutex::new(Model::default()));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let mut first = schema(false);
    first.extract.as_mut().unwrap().aggregates = Some(
        serde_json::from_value(json!({"subject": "deal", "every": 1,
                                      "elements": {"pain": ["pain"], "competition": ["competitor"]}}))
        .unwrap(),
    );
    fill_with(dir.path(), &first).await;
    read_and_summarise(dir.path(), model_port).await;

    // The local caller's group reads both calls: the summary over both, made under the schema's version.
    let b = brief(dir.path(), model_port, "amy@acme.com:local");
    assert_eq!(b["summarised"], true, "{b}");
    assert_eq!(note_of(&b, "pain"), "both calls", "{b}");
    assert!(
        b["aggregator"].as_str().unwrap().ends_with("/schema@v1"),
        "{b}"
    );
    assert_eq!(b["covers"][0]["goal"], "schema", "{b}");
    // Summarised with what the memory is for, the schema's description, and no goal.
    let summaries: Vec<String> = model
        .lock()
        .unwrap()
        .prompts
        .iter()
        .filter(|p| p.contains("You derive the state of"))
        .cloned()
        .collect();
    assert!(!summaries.is_empty());
    for p in &summaries {
        assert!(p.contains("Goal: Know where every deal stands"), "{p}");
    }
    // Someone on neither call reads nothing about D1.
    let outsider = brief(dir.path(), model_port, "eve@other.com");
    assert_eq!(outsider["summarised"], false, "{outsider}");
}
