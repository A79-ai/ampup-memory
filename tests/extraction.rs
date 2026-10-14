//! Extraction inside the engine: what someone remembers turns into facts a few seconds later, read by a model
//! once per episode, kept only where the text says so, and visible only to those who may read the text.
//!
//! The model is a fake OpenAI-compatible server in this test; the engine talks to it over HTTP as it would to
//! OpenAI, OpenRouter, vLLM or Ollama.

use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use memstore::{Episode, MAIN, Principal, Scope, Store, platform};
use serde_json::{Value, json};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// What the fake model answers for a text containing a key, and how often it was asked.
#[derive(Default)]
struct Model {
    replies: Vec<(&'static str, Value)>,
    /// Texts containing this key fail once with a 500, then succeed.
    flaky: Option<&'static str>,
    asked: HashMap<&'static str, usize>,
}

impl Model {
    fn asked(m: &Mutex<Model>, key: &str) -> usize {
        m.lock().unwrap().asked.get(key).copied().unwrap_or(0)
    }
}

/// An OpenAI-compatible `/v1/chat/completions` on a free port.
async fn fake_model(model: Arc<Mutex<Model>>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (conn, _) = listener.accept().await.unwrap();
            let model = model.clone();
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                    let model = model.clone();
                    async move {
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        let prompt = v["messages"][0]["content"].as_str().unwrap().to_string();
                        let mut m = model.lock().unwrap();
                        let hit = m.replies.iter().find(|(k, _)| prompt.contains(k)).cloned();
                        let (status, rows) = match hit {
                            Some((key, rows)) => {
                                let n = {
                                    let n = m.asked.entry(key).or_default();
                                    *n += 1;
                                    *n
                                };
                                match m.flaky {
                                    Some(f) if f == key && n == 1 => (500, json!({})),
                                    _ => (200, rows),
                                }
                            }
                            None => (200, json!({"rows": []})),
                        };
                        // The model wraps its JSON in prose, as models do.
                        let content = format!("Here you go:\n```json\n{rows}\n```");
                        let reply = json!({"choices": [{"message": {"role": "assistant", "content": content}}]});
                        Ok::<_, hyper::Error>(
                            Response::builder()
                                .status(status)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(reply.to_string())))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(conn), svc)
                    .await;
            });
        }
    });
    port
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `memstore serve --local dir`, extracting with the model on `model_port` every second.
async fn serve(dir: &std::path::Path, port: u16, model_port: u16) -> Server {
    let models = format!("{}/.cache/memstore/models", std::env::var("HOME").unwrap());
    let child = Command::new(env!("CARGO_BIN_EXE_memstore"))
        .args(["serve", "--local"])
        .arg(dir)
        .args(["org", &port.to_string()])
        .env("HOME", dir.with_extension("home"))
        .env(
            "MEMSTORE_MODEL_DIR",
            std::env::var("MEMSTORE_MODEL_DIR").unwrap_or(models),
        )
        .env("MEMSTORE_EXTRACT", "openai")
        .env(
            "MEMSTORE_EXTRACT_URL",
            format!("http://127.0.0.1:{model_port}/v1"),
        )
        .env("MEMSTORE_EXTRACT_MODEL", "fake-model")
        .env("MEMSTORE_EXTRACT_SECS", "1")
        .env_remove("MEMSTORE_EXTRACT_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("MEMSTORE_CALLER_IDENTITY")
        .env_remove("MEMSTORE_SERVE_BIND")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let server = Server(child);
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

async fn remember(port: u16, source: &str, body: &str) -> String {
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/remember"))
        .body(json!({"source": source, "body": body}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let v: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    v["episode_id"].as_str().unwrap().to_string()
}

async fn search(port: u16, query: &str) -> String {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "search_memory", "arguments": {"query": query}}});
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .body(call.to_string())
        .send()
        .await
        .unwrap();
    let v: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// Search until `want` shows up (extraction runs every second), or fail after 30 s.
async fn search_until(port: u16, query: &str, want: &str) -> String {
    let start = Instant::now();
    loop {
        let hits = search(port, query).await;
        if hits.contains(want) {
            return hits;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{want} never extracted: {hits}"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

const NOTE: &str =
    "Standup: we decided Priya owns the billing export from now on. Lena is on leave.";

fn row(kind: &str, feature: &str, value: &str, quote: &str) -> Value {
    json!({"kind": kind, "feature": feature, "value": value, "quote": quote})
}

#[tokio::test]
async fn a_remembered_note_becomes_cited_facts_read_once_and_only_as_the_text_says() {
    let model = Arc::new(Mutex::new(Model {
        replies: vec![
            (
                "Priya owns the billing export",
                json!({"rows": [
                    row("owner", "Billing Export", "Priya", "Priya owns the billing export"),
                    // Not in the text: dropped.
                    row("owner", "payroll", "Bob", "Bob runs payroll for the whole company"),
                    // Too short a quote to show anything: dropped.
                    row("issue", "leave", "Lena away", "Lena is"),
                    // Not a kind the engine extracts: dropped.
                    row("gossip", "lena", "on leave", "Lena is on leave"),
                ]}),
            ),
            (
                "Omar owns the slack connector",
                json!({"rows": [row("owner", "slack connector", "Omar", "Omar owns the slack connector")]}),
            ),
        ],
        flaky: Some("Omar owns the slack connector"),
        ..Default::default()
    }));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let server = serve(dir.path(), port, model_port).await;

    let episode = remember(port, "standup:2026-10-14", NOTE).await;
    let hits = search_until(port, "billing export owner", "Priya").await;
    let hit: Value = serde_json::from_str(&hits).unwrap();
    let fact = hit
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h.to_string().contains("Priya"))
        .unwrap();
    assert!(
        fact.to_string().contains(&episode),
        "the fact cites its note: {fact}"
    );
    assert!(
        fact.to_string().contains("billing export"),
        "entities are lower-cased: {fact}"
    );
    for absent in ["Bob", "Lena away", "gossip"] {
        assert!(
            !search(port, "payroll Lena leave gossip")
                .await
                .contains(absent),
            "{absent}"
        );
    }

    // A call that fails is tried again on the next run.
    remember(
        port,
        "standup:2026-10-15",
        "Also: Omar owns the slack connector.",
    )
    .await;
    search_until(port, "slack connector owner", "Omar").await;
    assert_eq!(Model::asked(&model, "Omar owns the slack connector"), 2);

    // Each note was read once, and stays read across a restart.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(Model::asked(&model, "Priya owns the billing export"), 1);
    drop(server);
    let port = free_port();
    let _server = serve(dir.path(), port, model_port).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(Model::asked(&model, "Priya owns the billing export"), 1);
    assert_eq!(Model::asked(&model, "Omar owns the slack connector"), 2);
    assert!(search(port, "billing export owner").await.contains("Priya"));
}

#[tokio::test]
async fn facts_from_a_private_note_are_only_for_those_who_may_read_it() {
    let model = Arc::new(Mutex::new(Model {
        replies: vec![(
            "the acme renewal is at risk",
            json!({"rows": [row("issue", "acme renewal", "at risk", "the acme renewal is at risk")]}),
        )],
        ..Default::default()
    }));
    let model_port = fake_model(model.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    // A DM only Amy may read, written before the server starts (as an import would).
    {
        let store = Store::new(platform::local_dir(dir.path()).await.unwrap());
        store.ensure_scope(&Scope::Org).await.unwrap();
        let dm = Episode::new(
            "slack:D1",
            b"amy: heads up, the acme renewal is at risk",
            &["user:amy@x.com"],
        );
        store
            .commit(&Scope::Org, "import", &[dm], &[])
            .await
            .unwrap();
    }
    let port = free_port();
    let server = serve(dir.path(), port, model_port).await;
    let start = Instant::now();
    while Model::asked(&model, "the acme renewal is at risk") == 0 {
        assert!(start.elapsed() < Duration::from_secs(30), "never extracted");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await; // the commit lands
    // The local caller (group `local`) may not read the DM, so not its facts either.
    assert!(!search(port, "acme renewal").await.contains("at risk"));
    drop(server);

    let store = Store::new(platform::local_dir(dir.path()).await.unwrap());
    let read = |who: Principal| {
        let store = &store;
        async move {
            memstore::search::search(
                store,
                &Scope::Org,
                MAIN,
                &who,
                "acme renewal",
                10,
                Some(i64::MAX),
            )
            .await
            .unwrap()
            .iter()
            .map(|h| h.fact.value.clone())
            .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        read(Principal::new("amy@x.com", &[])).await,
        vec!["at risk"]
    );
    assert!(
        read(Principal::new("ben@x.com", &["local"]))
            .await
            .is_empty()
    );
}
