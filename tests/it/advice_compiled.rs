//! Advice from what a scope compiled, against a real `memstore serve --local` with a fake model as the compiler
//! and the router. With compile sources (`MEMSTORE_COMPILE_SOURCES`, the server's for a scope the directory
//! doesn't hold) an email under them turns into a skill, and `/advice` serves its procedure, though the router
//! names the skill by its bare slug; a document outside them is never read. With none, nothing compiles and
//! advice has none.

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memstore::{Episode, Scope};
use serde_json::{Value, json};

use crate::claude_code_plugin::{Server, free_port};
use crate::fake_model::{Model, fake_model};

const QUESTION: &str = "ZMEETQ how do I settle the meeting time after the prospect pushes back?";
const COMPILE: &str = "You maintain the skill library";

/// What `/advice` answers for [`QUESTION`]; null while the server isn't up yet.
async fn ask(port: u16) -> Value {
    let r = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/advice"))
        .body(json!({"question": QUESTION}).to_string())
        .send()
        .await;
    match r {
        Ok(r) => r.json().await.unwrap_or_default(),
        Err(_) => Value::Null,
    }
}

/// What `/advice` answers once it says what `done` wants, within 60 seconds.
async fn advice_until(port: u16, done: impl Fn(&Value) -> bool) -> Value {
    let t = Instant::now();
    loop {
        let v = ask(port).await;
        if done(&v) {
            return v;
        }
        assert!(t.elapsed() < Duration::from_secs(60), "{v}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// A local store holding an email (a compile source) and a handbook page (not one).
async fn store_with_sources(dir: &std::path::Path) {
    let store = crate::local_store(dir).await;
    store.ensure_scope(&Scope::Org).await.unwrap();
    let email = Episode::sourced(
        "email:hubspot:m1",
        b"From: dana@prospect.com\nDate: 2026-10-19T18:09:00Z\n\nTuesday doesn't work; could we do Thursday?",
        &["*"],
    );
    let page = Episode::sourced(
        "doc:handbook",
        b"ZHANDBOOK Expense reports are due on the fifth of each month.",
        &["*"],
    );
    store
        .commit(&Scope::Org, "connector", &[email, page], &[])
        .await
        .unwrap();
}

/// `memstore serve --local` over `dir` on `port`, compiling every second from `sources`, if any.
fn serve(dir: &std::path::Path, port: u16, model_port: u16, sources: Option<&str>) -> Server {
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
    c.args(["serve", "--local"])
        .arg(dir)
        .args(["org", &port.to_string()])
        .env("HOME", dir.with_extension("home"))
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        )
        .env("MEMSTORE_COMPILE_SECS", "1")
        .env("MEMSTORE_METRICS_PORT", free_port().to_string())
        .env_remove("MEMSTORE_COMPILE_SOURCES")
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_SERVE_BIND");
    if let Some(s) = sources {
        c.env("MEMSTORE_COMPILE_SOURCES", s);
    }
    crate::session_lifecycle::model_env(&mut c, model_port);
    Server(
        c.stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    )
}

fn compile_prompts(model: &Mutex<Model>) -> Vec<String> {
    model
        .lock()
        .unwrap()
        .prompts
        .iter()
        .filter(|p| p.starts_with(COMPILE))
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn compile_sources_turn_an_email_into_a_served_skill_and_nothing_else_compiles() {
    let model = Arc::new(Mutex::new(Model {
        raw: vec![
            (
                COMPILE,
                json!({"skills": [{"slug": "finalize-meeting-time", "title": "Finalize meeting time",
                    "when": "a prospect pushes back on a proposed meeting time",
                    "steps": ["Offer two new times in the prospect's zone.", "Send the invite once one is accepted."],
                    "if": [], "sources": ["SRC1"]}]})
                .to_string(),
            ),
            ("Compile this skill into an AIP", "{}".into()),
            // Routers often shorten a key: the bare slug still names the skill.
            (QUESTION, "`finalize-meeting-time`".into()),
        ],
        ..Default::default()
    }));
    let model_port = fake_model(model.clone()).await;

    // With compile sources: the email compiles into a skill, served as advice by its key.
    let dir = tempfile::tempdir().unwrap();
    store_with_sources(dir.path()).await;
    let port = free_port();
    let server = serve(dir.path(), port, model_port, Some("email:hubspot:"));
    let served = advice_until(port, |v| v["advice"].is_string()).await;
    assert_eq!(
        served["situation"], "skill:finalize-meeting-time",
        "{served}"
    );
    assert!(
        served["advice"]
            .as_str()
            .unwrap()
            .contains("Offer two new times"),
        "{served}"
    );
    assert_eq!(served["skills"][0]["key"], "skill:finalize-meeting-time");
    assert_eq!(served["skills"][0]["from"], "documents");
    assert_eq!(served["skills"][0]["version"], 1);
    assert!(served["skills"][0].get("goal").is_none(), "{served}");
    // The compiler read the email, under no goal, and never the page outside the sources.
    let prompts = compile_prompts(&model);
    assert_eq!(prompts.len(), 1, "{prompts:#?}");
    assert!(
        prompts[0].contains("could we do Thursday"),
        "{}",
        prompts[0]
    );
    assert!(!prompts[0].contains("ZHANDBOOK"), "{}", prompts[0]);
    assert!(!prompts[0].contains("GOAL:"), "{}", prompts[0]);
    drop(server);

    // With none: nothing compiles, and there is no advice.
    let bare = tempfile::tempdir().unwrap();
    store_with_sources(bare.path()).await;
    let port = free_port();
    let _server = serve(bare.path(), port, model_port, None);
    let none = advice_until(port, |v| v.is_object()).await;
    // Several compile rounds' time.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let none_later = ask(port).await;
    assert_eq!(none, json!({"situation": null, "advice": null}));
    assert_eq!(none_later, json!({"situation": null, "advice": null}));
    assert_eq!(
        compile_prompts(&model).len(),
        1,
        "a store with no compile sources compiled"
    );
}
