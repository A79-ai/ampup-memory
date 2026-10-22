//! Skills learned from runs (`memstore::advice`), against real `--local` stores with a fake model as the
//! compiler, the advisor and the router:
//! - **Learned incrementally.** Runs recorded, learned from, more recorded, learned from again (`memstore advice`,
//!   which keeps what it learned before). A note whose runs didn't change stays byte for byte, and its model call
//!   isn't made again; a new situation gets a note; a changed one is rewritten. `memstore advice` says which notes
//!   it wrote and what each cost, and a learn with nothing new asks the model nothing.
//! - **Served as a skill.** A situation's note comes alone, and the answer names the skill: its key, how many runs
//!   it was learned from, right and wrong, and its version. Its linked procedures come with it only when the call
//!   asks (`procedures: true`) or the org's admins set `advice_procedures`, which a call can still turn down. A
//!   situation with no note is served its procedures, and a skill no situation links its own (a cold start), each
//!   named as compiled from its goal's documents. The MCP tool `skills` lists the learned skills by their notes'
//!   *When*, and reads one by its key.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memstore::people::directory::{self, Actor, Change, Settings};
use memstore::{Episode, MAIN, Principal, Scope};
use serde_json::{Value, json};

use crate::claude_code_plugin::{Server, free_port};
use crate::fake_model::{Model, fake_model};
use crate::model_cache::memstore;
use crate::session_lifecycle::call;

/// A note as the advisor writes one.
fn note(title: &str, when: &str, step: &str) -> String {
    format!(
        "# Advice: {title}\n\n## When\n{when}\n\n## Steps\n1. {step}\n\n## Pitfalls\n- Skipping step 1.\n\n\
         ## Evidence\nThe wrong runs skipped it."
    )
}

/// Scored runs as `memstore runs load` takes them, one line each.
fn runs_file(path: &Path, runs: &[(&str, f64)]) {
    let lines: Vec<String> = runs
        .iter()
        .map(|(task, reward)| {
            json!({"task": task, "trace": "looked the customer up, answered", "outcome": "done",
                   "reward": reward, "reason": "the policy's first step decides it"})
            .to_string()
        })
        .collect();
    std::fs::write(path, lines.join("\n") + "\n").unwrap();
}

/// Every version of advice note `key` in the `--local` store at `dir`, newest first.
async fn versions(dir: &Path, scope: &Scope, key: &str) -> Vec<String> {
    let store = crate::local_store(dir).await;
    store
        .pin(scope, MAIN)
        .await
        .unwrap()
        .versions(
            &store,
            &Principal::new("reader", &["local"]),
            &format!("advice/{key}"),
        )
        .await
        .unwrap()
        .into_iter()
        .map(|(_, _, b)| String::from_utf8(b).unwrap())
        .collect()
}

/// The keys of the notes a learn wrote.
fn wrote(learned: &Value) -> Vec<&str> {
    learned["learned"]["written"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["key"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn skills_are_learned_incrementally_leaving_unchanged_notes_as_they_were() {
    // In the prompt of one situation's note, and in no other prompt.
    const LOST: &str = "\"cards: lost-card\"";
    const LIMIT: &str = "\"cards: card-limit\"";
    const TRAVEL: &str = "\"cards: travel-notice\"";
    let lost = note(
        "replace a lost card",
        "A customer lost a card.",
        "Freeze the card.",
    );
    let lost_again = note(
        "replace a lost card",
        "A customer lost a card, at home or abroad.",
        "Freeze the card, then send the new one where the customer is.",
    );
    let limit = note(
        "raise a card limit",
        "A customer wants a higher limit.",
        "Check the income on file.",
    );
    let travel = note(
        "note a trip",
        "A customer will use a card abroad.",
        "Record the countries and dates.",
    );
    let model = Arc::new(Mutex::new(Model {
        replies: vec![
            // Each learn sorts only the runs it hasn't sorted: the first task of each batch says which.
            (
                "T1: ZB1",
                json!({"map": {"cards": {"description": "Card problems", "situations": {
                          "lost-card": {"when": "a customer lost a card"},
                          "card-limit": {"when": "a customer wants a higher card limit"}}}},
                       "assign": {"T1": ["cards", "lost-card"], "T2": ["cards", "lost-card"],
                                  "T3": ["cards", "card-limit"], "T4": ["cards", "card-limit"]}}),
            ),
            (
                "T1: ZB2",
                json!({"map": {"cards": {"description": "Card problems", "situations": {
                          "travel-notice": {"when": "a customer will use a card abroad"}}}},
                       "assign": {"T1": ["cards", "lost-card"], "T2": ["cards", "lost-card"],
                                  "T3": ["cards", "travel-notice"], "T4": ["cards", "travel-notice"]}}),
            ),
        ],
        raw: vec![
            (LOST, lost.clone()),
            (LIMIT, limit.clone()),
            (TRAVEL, travel.clone()),
        ],
        ..Default::default()
    }));
    let port = fake_model(model.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("store");
    let s = dir.to_str().unwrap();
    let home = tmp.path().join("home");
    let file = |f: &str| tmp.path().join(f).display().to_string();
    let learn = || async {
        let out = memstore(
            &["advice", "org", "--min-wrong", "1", "--local", s],
            &home,
            port,
            &[],
        )
        .await;
        serde_json::from_str::<Value>(out.trim()).unwrap()
    };

    // Day one: two kinds of task, a run of each right and one wrong. Each gets a note, a model call each.
    runs_file(
        &tmp.path().join("day1.jsonl"),
        &[
            ("ZB1 I lost my card", -1.0),
            ("My card is gone", 1.0),
            ("Raise my card limit", -1.0),
            ("My card limit is too low", 1.0),
        ],
    );
    memstore(
        &["runs", "load", "org", &file("day1.jsonl"), "--local", s],
        &home,
        port,
        &[],
    )
    .await;
    let one = learn().await;
    assert_eq!(
        wrote(&one),
        ["cards/card-limit", "cards/lost-card"],
        "{one}"
    );
    assert_eq!(
        one["learned"]["written"][1],
        json!({"key": "cards/lost-card", "new": true, "runs": 2, "right": 1, "wrong": 1,
               "tokens": {"in": 1000, "out": 50}}),
        "each note says what its call cost: {one}"
    );
    assert_eq!(
        versions(&dir, &Scope::Org, "cards/lost-card").await,
        [lost.as_str()]
    );

    // Day two: more lost cards, two of them wrong, and a new kind of task. The lost-card note is rewritten
    // (the advisor now answers differently), the trip gets its first note, and the card-limit note, whose runs
    // didn't change, isn't asked for again.
    model.lock().unwrap().raw[0].1 = lost_again.clone();
    runs_file(
        &tmp.path().join("day2.jsonl"),
        &[
            ("ZB2 I lost my card abroad", -1.0),
            ("Card lost on a trip", -1.0),
            ("I'm travelling to Peru", -1.0),
            ("Travelling next week", 1.0),
        ],
    );
    memstore(
        &["runs", "load", "org", &file("day2.jsonl"), "--local", s],
        &home,
        port,
        &[],
    )
    .await;
    let two = learn().await;
    assert_eq!(
        wrote(&two),
        ["cards/lost-card", "cards/travel-notice"],
        "{two}"
    );
    assert_eq!(
        two["learned"]["written"][0],
        json!({"key": "cards/lost-card", "new": false, "runs": 4, "right": 1, "wrong": 3,
               "tokens": {"in": 1000, "out": 50}}),
        "{two}"
    );
    assert_eq!(two["learned"]["written"][1]["new"], true, "{two}");
    assert_eq!(
        (
            two["learned"]["notes"].as_u64(),
            two["learned"]["waiting"].as_u64()
        ),
        (Some(2), Some(0)),
        "{two}"
    );
    assert_eq!(
        versions(&dir, &Scope::Org, "cards/card-limit").await,
        [limit.as_str()],
        "unchanged runs leave their note as it was, byte for byte"
    );
    assert_eq!(
        versions(&dir, &Scope::Org, "cards/lost-card").await,
        [lost_again.as_str(), lost.as_str()],
        "a changed situation's note is rewritten, its last version kept"
    );
    assert_eq!(
        versions(&dir, &Scope::Org, "cards/travel-notice").await,
        [travel.as_str()]
    );
    assert_eq!(
        (
            Model::asked(&model, LIMIT),
            Model::asked(&model, LOST),
            Model::asked(&model, TRAVEL)
        ),
        (1, 2, 1),
        "one model call per note written, none for the one left"
    );
    {
        let m = model.lock().unwrap();
        let sorts: Vec<&String> = m
            .prompts
            .iter()
            .filter(|p| p.contains("You keep the map of the situations"))
            .collect();
        assert_eq!(sorts.len(), 2);
        assert!(
            !sorts[1].contains("My card is gone"),
            "the second learn sorts only the new runs: {}",
            sorts[1]
        );
    }

    // Nothing new: a third learn writes nothing and asks the model nothing.
    let asked = model.lock().unwrap().prompts.len();
    let three = learn().await;
    assert_eq!(wrote(&three), Vec::<&str>::new(), "{three}");
    assert_eq!(three["calls"]["paid"], 0, "{three}");
    assert_eq!(model.lock().unwrap().prompts.len(), asked);
}

const NOTE_WHEN: &str = "A customer wants one charge refunded, not their whole order.";

/// The fake model as the compiler, the advisor and the router: two skills compiled from two documents, a note for
/// refunding a charge, and routes by marker.
fn serving_model() -> Arc<Mutex<Model>> {
    Arc::new(Mutex::new(Model {
        replies: vec![
            (
                "You maintain a skill library",
                json!({"skills": [
                    {"slug": "refund-one-charge", "title": "Refund one charge",
                     "when": "a customer wants a charge refunded",
                     "steps": ["Look the charge up with get_charge.", "Refund it with refund_charge."],
                     "if": [], "sources": ["SRC1"]},
                    {"slug": "close-account", "title": "Close an account",
                     "when": "a customer wants their account closed",
                     "steps": ["Check the balance is zero with get_balance.", "Close it with close_account."],
                     "if": [], "sources": ["SRC2"]}]}),
            ),
            (
                "You keep the map of the situations",
                json!({"map": {"refunds": {"description": "Money back to customers", "situations": {
                          "refund-a-charge": {"when": "a customer wants a charge refunded"},
                          "refund-an-order": {"when": "a customer wants a whole order refunded"}}}},
                       "assign": {"T1": ["refunds", "refund-a-charge"], "T2": ["refunds", "refund-a-charge"],
                                  "T3": ["refunds", "refund-an-order"]}}),
            ),
            (
                "An organization's agents work in the situations below",
                json!({"links": {"refunds/refund-a-charge": ["support/refund-one-charge"],
                                 "refunds/refund-an-order": ["support/refund-one-charge"]}}),
            ),
        ],
        raw: vec![
            // No AIP graph: a procedure is served from its skill's own steps.
            ("Compile this skill into an AIP", "{}".into()),
            (
                "You write advice for an organization's agents",
                note(
                    "refund a charge",
                    NOTE_WHEN,
                    "Refund it with refund_charge(charge_id, amount).",
                ),
            ),
            ("ZNOTE", "`refunds/refund-a-charge`".into()),
            ("ZORDER", "`refunds/refund-an-order`".into()),
            ("ZCLOSE", "`skill:support/close-account`".into()),
        ],
        ..Default::default()
    }))
}

/// `memstore serve --local dir <scope>` on `port`, every model the fake, a note served as soon as it's learned.
async fn serve(dir: &Path, scope: &str, port: u16, model_port: u16) -> Server {
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
    c.args(["serve", "--local"])
        .arg(dir)
        .args([scope, &port.to_string()])
        .env("HOME", dir.with_extension("home"))
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        );
    crate::session_lifecycle::model_env(&mut c, model_port);
    c.env("MEMSTORE_METRICS_PORT", free_port().to_string())
        .env("MEMSTORE_ADVICE_EVIDENCE", "0")
        .env("MEMSTORE_ADVICE_TRIAL", "0")
        .env("MEMSTORE_ADVICE_LEARN", "off")
        .env("MEMSTORE_MCP_TOOLS", "all")
        .env_remove("MEMSTORE_ADVICE_HOLDOUT")
        .env_remove("MEMSTORE_ADVICE_FORMAT")
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_SERVE_BIND");
    let server = Server(
        c.stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let up = Instant::now();
    while reqwest::get(format!("http://127.0.0.1:{port}/"))
        .await
        .is_err()
    {
        assert!(
            up.elapsed() < Duration::from_secs(60),
            "server never came up"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    server
}

/// `POST /advice` with `body`: the status and the answer.
async fn advise(port: u16, body: Value) -> (u16, Value) {
    let r = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/advice"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    (
        status,
        serde_json::from_str(&r.text().await.unwrap()).unwrap(),
    )
}

/// The answer's skills, without the times they were written (checked to be there).
fn skills(v: &Value) -> Value {
    let mut skills = v["skills"].clone();
    for s in skills.as_array_mut().unwrap() {
        assert!(s["written_at"].is_string(), "{v:#}");
        s.as_object_mut().unwrap().remove("written_at");
    }
    skills
}

#[tokio::test]
async fn a_learned_note_is_served_alone_and_named_with_the_runs_it_was_learned_from() {
    let model = serving_model();
    let model_port = fake_model(model.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("store");
    let s = dir.to_str().unwrap();
    let home = tmp.path().join("home");
    let scope = Scope::org("acme").unwrap();

    // The org's documents and its goal, compiled into two skills; then its scored runs, learned from.
    {
        let store = crate::local_store(&dir).await;
        store.ensure_scope(&scope).await.unwrap();
        let goal = json!({"id": "support", "statement": "Serve a bank's customers by its written policy.",
                          "status": "active", "sources": {"prefixes": ["kb:"]}});
        memstore::goal::set(
            &store,
            &scope,
            MAIN,
            "admin",
            memstore::goal::Goal::parse(&goal.to_string()).unwrap(),
        )
        .await
        .unwrap();
        let docs = [
            Episode::sourced(
                "kb:refunds",
                b"# Refunds\nRefund one charge with refund_charge, never the whole order.",
                &["*"],
            ),
            Episode::sourced(
                "kb:accounts",
                b"# Closing\nClose an account with close_account once its balance is zero.",
                &["*"],
            ),
        ];
        store.commit(&scope, "connector", &docs, &[]).await.unwrap();
    }
    memstore(
        &["goal", "compile", "org:acme", "support", "--local", s],
        &home,
        model_port,
        &[],
    )
    .await;
    runs_file(
        &tmp.path().join("runs.jsonl"),
        &[
            ("Refund charge ch_1 on order 7 for Ana", -1.0),
            ("Refund charge ch_9 on order 3 for Bo", 1.0),
            ("Refund all of order 5 for Cy", 1.0),
        ],
    );
    let runs = tmp.path().join("runs.jsonl").display().to_string();
    memstore(
        &["runs", "load", "org:acme", &runs, "--local", s],
        &home,
        model_port,
        &[],
    )
    .await;
    let learned = memstore(
        &["advice", "org:acme", "--min-wrong", "1", "--local", s],
        &home,
        model_port,
        &[],
    )
    .await;
    assert!(learned.contains("\"linked\":2"), "{learned}");

    let port = free_port();
    let server = serve(&dir, "org:acme", port, model_port).await;
    let learned_skill = json!({"key": "refunds/refund-a-charge", "from": "runs", "runs": 2, "right": 1,
                               "wrong": 1, "version": 1});
    let compiled = |slug: &str| {
        json!({"key": format!("skill:support/{slug}"), "from": "documents", "goal": "support",
               "goal_version": 1, "version": 1})
    };

    // The note, alone, naming the skill it is.
    let (status, v) = advise(
        port,
        json!({"question": "ZNOTE: refund charge ch_4 for Di"}),
    )
    .await;
    assert_eq!(status, 200, "{v:#}");
    assert_eq!(v["situation"], "refunds/refund-a-charge", "{v:#}");
    let text = v["advice"].as_str().unwrap();
    assert!(text.contains("refund_charge(charge_id, amount)"), "{v:#}");
    assert!(!text.contains("## Procedure:"), "the note alone: {text}");
    assert_eq!(skills(&v), json!([learned_skill]), "{v:#}");

    // Asked for, the linked procedure comes with it, named as compiled from the goal's documents.
    let (_, v) = advise(
        port,
        json!({"question": "ZNOTE: refund charge ch_4 for Di", "procedures": true}),
    )
    .await;
    let text = v["advice"].as_str().unwrap();
    assert!(
        text.contains("refund_charge(charge_id, amount)")
            && text.contains("## Procedure: Refund one charge"),
        "{text}"
    );
    assert_eq!(
        skills(&v),
        json!([learned_skill, compiled("refund-one-charge")]),
        "{v:#}"
    );
    let (status, v) = advise(port, json!({"question": "ZNOTE: x", "procedures": "yes"})).await;
    assert_eq!(status, 400, "{v:#}");

    // A situation with no note is still served its procedure; a skill no situation links, its own.
    let (_, v) = advise(port, json!({"question": "ZORDER: refund order 6"})).await;
    assert_eq!(v["situation"], "refunds/refund-an-order", "{v:#}");
    assert!(
        v["advice"]
            .as_str()
            .unwrap()
            .contains("## Procedure: Refund one charge"),
        "{v:#}"
    );
    assert_eq!(skills(&v), json!([compiled("refund-one-charge")]), "{v:#}");
    let (_, v) = advise(port, json!({"question": "ZCLOSE: close my account"})).await;
    assert_eq!(v["situation"], "skill:support/close-account", "{v:#}");
    assert!(
        v["advice"].as_str().unwrap().contains("close_account"),
        "{v:#}"
    );
    assert_eq!(skills(&v), json!([compiled("close-account")]), "{v:#}");

    // Over MCP the answer's text names the skill too; a harness may ask for the procedures (each call here opens
    // a session of its own).
    let named = "Skill: `refunds/refund-a-charge` (version 1), learned from 2 runs of this kind of task \
                 (1 right, 1 wrong).";
    let (text, err) = call(
        port,
        "get_advice",
        json!({"question": "ZNOTE: refund charge ch_5"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(
        text.starts_with(&format!("Situation: `refunds/refund-a-charge`\n{named}\n")),
        "{text}"
    );
    assert!(!text.contains("## Procedure:"), "{text}");
    let (text, err) = call(
        port,
        "get_advice",
        json!({"question": "ZNOTE: refund charge ch_6", "procedures": true}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(
        text.contains(named)
            && text.contains(
                "Skill: `skill:support/refund-one-charge` (version 1), compiled from the documents of goal \
                 `support` (version 1)."
            )
            && text.contains("## Procedure: Refund one charge"),
        "{text}"
    );

    // `skills` lists the learned skill by its note's When, beside the goal's compiled ones, and reads it.
    let (text, err) = call(port, "skills", json!({})).await;
    assert!(!err, "{text}");
    assert!(
        text.contains(&format!(
            "- `refunds/refund-a-charge`: {NOTE_WHEN} (version 1, learned from 2 runs of this kind of task \
             (1 right, 1 wrong))"
        )),
        "{text}"
    );
    assert!(
        text.contains("refund-one-charge") && text.contains("close-account"),
        "{text}"
    );
    let (text, err) = call(port, "skills", json!({"skill": "refunds/refund-a-charge"})).await;
    assert!(!err, "{text}");
    assert!(
        text.starts_with(named) && text.contains("# Advice: refund a charge"),
        "{text}"
    );
    drop(server);

    // The org's admins bring back the note with its procedures for everyone; a call can still ask for the note
    // alone.
    {
        let store = crate::local_store(&dir).await;
        let owner = Actor {
            user: "owner".into(),
            superuser: true,
            ..Default::default()
        };
        for change in [
            Change::CreateOrg {
                org: "acme".into(),
                admin: Some("alice@acme.com".into()),
                auth0_org: None,
            },
            Change::SetSettings {
                org: "acme".into(),
                team: None,
                settings: Settings {
                    advice_procedures: Some(true),
                    ..Default::default()
                },
            },
        ] {
            directory::apply(&store, &owner, &change).await.unwrap();
        }
    }
    let port = free_port();
    let _server = serve(&dir, "org:acme", port, model_port).await;
    let (_, v) = advise(port, json!({"question": "ZNOTE: refund charge ch_7"})).await;
    assert!(
        v["advice"]
            .as_str()
            .unwrap()
            .contains("## Procedure: Refund one charge"),
        "{v:#}"
    );
    assert_eq!(
        skills(&v),
        json!([learned_skill, compiled("refund-one-charge")]),
        "{v:#}"
    );
    let (_, v) = advise(
        port,
        json!({"question": "ZNOTE: refund charge ch_7", "procedures": false}),
    )
    .await;
    assert!(
        !v["advice"].as_str().unwrap().contains("## Procedure:"),
        "{v:#}"
    );
    assert_eq!(skills(&v), json!([learned_skill]), "{v:#}");
}
