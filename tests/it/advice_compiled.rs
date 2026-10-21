//! Advice from what a goal compiled, against a real `memstore serve --local` with a fake model as the compiler
//! and the router: a goal that compiles turns an email into a skill, and `/advice` serves its procedure. Set to
//! `"compile": false` (a new version of the goal), its skills stay stored but are served no more, and with no
//! runs learned either, advice has none; set to compile again, the same skill is served again.

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use memstore::{Episode, MAIN, Scope};
use serde_json::{Value, json};

use crate::claude_code_plugin::{Server, free_port};
use crate::fake_model::{Model, fake_model};

const QUESTION: &str = "ZMEETQ how do I settle the meeting time after the prospect pushes back?";

fn goal_json(compile: bool) -> Value {
    json!({"id": "deals", "statement": "Know where every deal stands.", "status": "active",
           "compile": compile, "sources": {"prefixes": ["email:hubspot:"]}})
}

fn goal(compile: bool) -> memstore::goal::Goal {
    memstore::goal::Goal::parse(&goal_json(compile).to_string()).unwrap()
}

/// A new version of the goal, set through the server (which sees its own writes at once).
async fn set_goal(port: u16, compile: bool) {
    let r = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/goals"))
        .body(goal_json(compile).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200, "{}", r.text().await.unwrap());
}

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

#[tokio::test(flavor = "multi_thread")]
async fn a_goal_that_stops_compiling_stops_serving_its_skills_as_advice() {
    let model = Arc::new(Mutex::new(Model {
        raw: vec![
            (
                "You maintain a skill library",
                json!({"skills": [{"slug": "finalize-meeting-time", "title": "Finalize meeting time",
                    "when": "a prospect pushes back on a proposed meeting time",
                    "steps": ["Offer two new times in the prospect's zone.", "Send the invite once one is accepted."],
                    "if": [], "sources": ["SRC1"]}]})
                .to_string(),
            ),
            ("Compile this skill into an AIP", "{}".into()),
            (QUESTION, "`skill:deals/finalize-meeting-time`".into()),
        ],
        ..Default::default()
    }));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    {
        let store = crate::local_store(dir.path()).await;
        store.ensure_scope(&Scope::Org).await.unwrap();
        memstore::goal::set(&store, &Scope::Org, MAIN, "admin", goal(true))
            .await
            .unwrap();
        let e = Episode::sourced(
            "email:hubspot:m1",
            b"From: dana@prospect.com\nDate: 2026-10-19T18:09:00Z\n\nTuesday doesn't work; could we do Thursday?",
            &["*"],
        );
        store
            .commit(&Scope::Org, "connector", &[e], &[])
            .await
            .unwrap();
    }
    let port = free_port();
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let mut c = Command::new(env!("CARGO_BIN_EXE_memstore"));
    c.args(["serve", "--local"])
        .arg(dir.path())
        .args(["org", &port.to_string()])
        .env("HOME", dir.path().with_extension("home"))
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        )
        .env("MEMSTORE_COMPILE_SECS", "1")
        .env("MEMSTORE_METRICS_PORT", free_port().to_string())
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_SERVE_BIND");
    crate::session_lifecycle::model_env(&mut c, model_port);
    let _server = Server(
        c.stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    // Compiled from the email, and served.
    let served = advice_until(port, |v| v["advice"].is_string()).await;
    assert_eq!(
        served["situation"], "skill:deals/finalize-meeting-time",
        "{served}"
    );
    assert!(
        served["advice"]
            .as_str()
            .unwrap()
            .contains("Offer two new times"),
        "{served}"
    );
    // The goal stops compiling: its skill is served no more, and there is no other advice.
    set_goal(port, false).await;
    let none = advice_until(port, |v| v.is_object() && v["advice"].is_null()).await;
    assert_eq!(none, json!({"situation": null, "advice": null}));
    // The skill was kept: compiling again serves it again.
    set_goal(port, true).await;
    let again = advice_until(port, |v| v["advice"].is_string()).await;
    assert_eq!(
        again["situation"], "skill:deals/finalize-meeting-time",
        "{again}"
    );
}
