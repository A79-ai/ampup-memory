//! The model-call cache (`MEMSTORE_MODEL_CACHE`) against real `--local` stores and a fake model: a memory built a
//! second time, in a fresh store from the same inputs (a corpus, a goal, scored runs loaded in a batch), asks the
//! model nothing. `goal compile` and `advice` say every call came from the cache, and the runs get the same ids.
//! With the cache off, the same build asks again. A request made differently each time (a random fence, a random
//! run id, episodes read in whatever order their bodies arrive) would be a miss here, and paid for on every build.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::fake_model::{Model, fake_model};

const NOTE: &str = "# Advice: replace a card\n\n## When\nA customer's card is lost.\n\n## Steps\n1. Verify the \
customer.\n2. Freeze the card, then order a replacement.\n\n## Pitfalls\nOrdering a replacement before freezing.\n\n\
## Evidence\nBoth wrong runs ordered first.";

fn model() -> Arc<Mutex<Model>> {
    Arc::new(Mutex::new(Model {
        finished: true,
        replies: vec![
            (
                "You maintain a skill library",
                json!({"skills": [{"slug": "replace-lost-card", "title": "Replace a lost card",
                    "when": "A customer reports a lost card", "steps": ["Verify the customer",
                    "Freeze the card with freeze_card", "Order a replacement with order_card"],
                    "if": [], "sources": ["SRC1", "SRC2"]}]}),
            ),
            (
                "Compile this skill into an AIP step graph",
                json!({"purpose": "Replace a lost card", "trigger_when": ["a card is lost"],
                    "do_not_use_when": [], "steps": [
                        {"name": "verify", "description": "Verify the customer", "inputs": [], "outputs": ["customer"]},
                        {"name": "freeze", "description": "Freeze the card", "inputs": ["customer"], "outputs": []}]}),
            ),
            (
                "You keep the map of the situations",
                json!({"map": {"cards": {"description": "Card problems", "situations":
                          {"lost-card": {"when": "a customer lost a card"}}}},
                       "assign": {"T1": ["cards", "lost-card"], "T2": ["cards", "lost-card"],
                                  "T3": ["cards", "lost-card"]}}),
            ),
            (
                "An organization's agents work in the situations below",
                json!({"links": {"cards/lost-card": ["banking/replace-lost-card"]}}),
            ),
        ],
        raw: vec![("You write advice for an organization's agents", NOTE.into())],
        ..Default::default()
    }))
}

/// `memstore <args>` for a `--local` store, every model the fake on `port`, `HOME` (where builds keep the cache)
/// `home`, and `env` set: its stdout, after it succeeded.
pub(crate) async fn memstore(
    args: &[&str],
    home: &Path,
    port: u16,
    env: &[(&str, &str)],
) -> String {
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
    c.args(args)
        .env("HOME", home)
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        )
        .env_remove("MEMSTORE_MODEL_CACHE");
    crate::session_lifecycle::model_env(&mut c, port);
    for (k, v) in env {
        c.env(k, v);
    }
    // Off this runtime's thread: the fake model it asks runs on it.
    let out = tokio::task::spawn_blocking(move || c.output().unwrap())
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "memstore {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// What building one store printed: `goal compile`'s line, `runs load`'s ids and `advice`'s JSON.
struct Built {
    compiled: String,
    runs: String,
    advice: Value,
}

/// A store built as a benchmark's fold is: the corpus loaded, the goal set and compiled, the scored runs loaded in
/// one batch, advice learned.
async fn build(store: &Path, inputs: &Path, home: &Path, port: u16, env: &[(&str, &str)]) -> Built {
    let s = store.to_str().unwrap();
    let file = |f: &str| inputs.join(f).display().to_string();
    memstore(&["load", &file("corpus"), "--local", s], home, port, env).await;
    memstore(
        &["goal", "set", "org", &file("goal.json"), "--local", s],
        home,
        port,
        env,
    )
    .await;
    let compiled = memstore(
        &["goal", "compile", "org", "banking", "--local", s],
        home,
        port,
        env,
    )
    .await;
    let runs = memstore(
        &["runs", "load", "org", &file("runs.jsonl"), "--local", s],
        home,
        port,
        env,
    )
    .await;
    let advice = memstore(
        &["advice", "org", "--min-wrong", "1", "--local", s],
        home,
        port,
        env,
    )
    .await;
    Built {
        compiled,
        runs,
        advice: serde_json::from_str(advice.trim()).unwrap(),
    }
}

#[tokio::test]
async fn a_memory_built_again_from_the_same_inputs_pays_for_no_model_call() {
    let m = model();
    let port = fake_model(m.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let inputs = dir.path().join("inputs");
    std::fs::create_dir_all(inputs.join("corpus")).unwrap();
    // Two documents of the same time: which comes first must not depend on which body is read first.
    let docs: Vec<String> = [
        "# Lost cards\nFreeze a lost card with freeze_card before anything else.",
        "# Replacement cards\nOrder a replacement with order_card once the card is frozen.",
    ]
    .iter()
    .enumerate()
    .map(|(i, body)| {
        json!({"episode_id": format!("doc{i}"), "source": format!("kb:doc_{i}"), "occurred_at": 1763078400000000_i64,
               "scope": "org", "acl": ["*"], "body": body})
        .to_string()
    })
    .collect();
    std::fs::write(inputs.join("corpus/episodes.jsonl"), docs.join("\n") + "\n").unwrap();
    std::fs::write(
        inputs.join("goal.json"),
        json!({"id": "banking", "statement": "Serve a bank's customers by its written policy.",
               "status": "active"})
        .to_string(),
    )
    .unwrap();
    let runs: Vec<String> = [
        ("I lost my card", "ordered a replacement", -1.0),
        ("My card is gone", "ordered a replacement", -1.0),
        ("Lost my debit card", "froze it, then ordered one", 1.0),
    ]
    .iter()
    .map(|(task, trace, reward)| {
        json!({"task": task, "trace": trace, "outcome": "done", "reward": reward, "reason": "freeze first"})
            .to_string()
    })
    .collect();
    std::fs::write(inputs.join("runs.jsonl"), runs.join("\n") + "\n").unwrap();
    let home = dir.path().join("home");
    let asked = || m.lock().unwrap().prompts.len();

    // The first build pays for every call.
    let first = build(&dir.path().join("one"), &inputs, &home, port, &[]).await;
    let paid = asked();
    assert!(paid >= 5, "compile, AIP, sort, link and a note: {paid}");
    assert!(
        first
            .compiled
            .contains(" model calls paid, 0 from the cache"),
        "{}",
        first.compiled
    );
    assert_eq!(first.advice["calls"]["cached"], 0, "{}", first.advice);
    assert!(
        home.join(".cache/memstore/model-calls/v1").is_dir(),
        "builds keep the cache in ~/.cache/memstore/model-calls"
    );

    // A fresh store of the same inputs asks nothing: every call comes from the cache.
    let second = build(&dir.path().join("two"), &inputs, &home, port, &[]).await;
    assert_eq!(
        asked(),
        paid,
        "the rebuild asked the model: {:?}",
        &m.lock().unwrap().prompts[paid..]
    );
    assert!(
        second.compiled.contains("0 model calls paid"),
        "{}",
        second.compiled
    );
    assert_eq!(second.advice["calls"]["paid"], 0, "{}", second.advice);
    assert_eq!(
        second.advice["calls"]["cached"], first.advice["calls"]["paid"],
        "{}",
        second.advice
    );
    assert_eq!(second.advice["tokens"]["in"], 0, "{}", second.advice);
    assert!(
        second.advice["tokens"]["cached"]["in"].as_u64() > Some(0),
        "{}",
        second.advice
    );
    assert_eq!(
        second.runs, first.runs,
        "runs loaded in a batch get ids made from what they are"
    );
    // The same notes, each saying what it cost: paid for the first time, nothing from the cache.
    let (mut one, mut two) = (
        first.advice["learned"].clone(),
        second.advice["learned"].clone(),
    );
    for (learned, tokens) in [(&mut one, 1000), (&mut two, 0)] {
        for w in learned["written"].as_array_mut().unwrap() {
            assert_eq!(w["tokens"]["in"], tokens, "{w}");
            w.as_object_mut().unwrap().remove("tokens");
        }
    }
    assert_eq!(two, one);

    // With the cache off, the same build pays again.
    build(
        &dir.path().join("three"),
        &inputs,
        &home,
        port,
        &[("MEMSTORE_MODEL_CACHE", "off")],
    )
    .await;
    assert_eq!(asked(), 2 * paid, "with the cache off every call is paid");
}
