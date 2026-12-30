//! Batch APIs: the same requests at half the price, answered within 24 hours (usually minutes) instead of seconds.
//! OpenRouter's ([`Kind::OpenRouter`]: every request with `AMPUP_MEMORY_LLM=openrouter-batch`, for experiments;
//! recorded calls' reads otherwise, [`super::Extractor::for_calls`]) and Anthropic's Message Batches
//! ([`Kind::Anthropic`]: recorded calls' reads).
//!
//! A caller asks as it would synchronously ([`super::Extractor::complete_with`]) and waits for its own reply.
//! Everything asked of one model within a short window ([`GATHER`]) goes to OpenRouter as one batch, up to
//! [`MAX_REQUESTS`] requests and [`MAX_BYTES`] of request bodies; a run that asks more fills several batches at once.
//! In batch mode the extractor and the compiler put every request of a run in flight together
//! ([`super::Extractor::parallel`]), so a run's requests share batches.
//!
//! The batch is polled until it ends, its results go back to their callers, and it is deleted however it ended
//! (failed, expired, cancelled or not done within a day too), so the text doesn't stay at the API for the 29 or 30
//! days it otherwise keeps a batch; a delete the API refuses is said in the log (Anthropic deletes only a batch that
//! ended: one not done within a day is left to expire). As with a synchronous call, a request
//! the API refuses (a 4xx, a failed batch) costs its episode a try, and one it couldn't answer (a 5xx, an
//! expired or cancelled batch, no answer within a day) costs none.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{HTTP, Refused};

/// The longest a batch is waited on: its window is a day.
const DEADLINE: Duration = Duration::from_secs(25 * 3600);

/// The version of Anthropic's API asked for, as the synchronous calls ask for it.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Whose batch API: OpenRouter's, of chat-completions bodies, or Anthropic's Message Batches, of Messages API bodies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    OpenRouter,
    Anthropic,
}

struct Job {
    body: Value,
    reply: oneshot::Sender<Result<Value, Failure>>,
}

/// Why a request got no reply: the API refused it (costs a try) or couldn't answer it (costs none).
#[derive(Clone, Debug)]
enum Failure {
    Refused(String),
    Down(String),
}

impl Failure {
    fn into_error(self) -> anyhow::Error {
        match self {
            Failure::Refused(m) => Refused(m).into(),
            Failure::Down(m) => anyhow!(m),
        }
    }
}

/// One queue per API, model and key, each drained by a task of its own.
static QUEUES: LazyLock<Mutex<HashMap<String, mpsc::UnboundedSender<Job>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// How long requests gather into one batch.
const GATHER: Duration = Duration::from_secs(5);
/// The most requests a batch holds.
const MAX_REQUESTS: usize = 5_000;
/// The most bytes of request bodies a batch holds.
const MAX_BYTES: usize = 100_000_000;

/// The reply to one request `body` (as `kind`'s synchronous API takes it), through a batch at `url` (`…/api/v1`,
/// `…/v1`).
pub(crate) async fn ask(
    kind: Kind,
    url: &str,
    key: Option<&str>,
    model: &str,
    body: Value,
) -> Result<Value> {
    let name = format!("{kind:?}\n{url}\n{model}\n{}", key.unwrap_or_default());
    let (tx, rx) = oneshot::channel();
    let mut job = Job { body, reply: tx };
    // A queue whose task has ended is replaced.
    for _ in 0..2 {
        let queue = QUEUES
            .lock()
            .unwrap()
            .entry(name.clone())
            .or_insert_with(|| {
                let (qtx, qrx) = mpsc::unbounded_channel();
                tokio::spawn(drain(
                    kind,
                    url.to_string(),
                    key.map(String::from),
                    model.to_string(),
                    qrx,
                ));
                qtx
            })
            .clone();
        match queue.send(job) {
            Ok(()) => {
                let mut rx = rx;
                // The batch may take its provider hours, a day at most: whoever waits for it is at work meanwhile.
                let reply = loop {
                    match tokio::time::timeout(Duration::from_secs(60), &mut rx).await {
                        Ok(reply) => break reply,
                        Err(_) => crate::loops::moved(),
                    }
                };
                return reply
                    .map_err(|_| {
                        anyhow!("{}: the batch ended without an answer", batches(kind, url))
                    })?
                    .map_err(Failure::into_error);
            }
            Err(mpsc::error::SendError(j)) => {
                job = j;
                QUEUES.lock().unwrap().remove(&name);
            }
        }
    }
    Err(anyhow!("{}: no batch queue", batches(kind, url)))
}

/// Where `kind`'s batches are.
fn batches(kind: Kind, url: &str) -> String {
    match kind {
        Kind::OpenRouter => format!("{url}/batches"),
        Kind::Anthropic => format!("{url}/messages/batches"),
    }
}

/// Gather what arrives within the window into batches, and send each.
async fn drain(
    kind: Kind,
    url: String,
    key: Option<String>,
    model: String,
    mut rx: mpsc::UnboundedReceiver<Job>,
) {
    while let Some(first) = rx.recv().await {
        let until = tokio::time::Instant::now() + GATHER;
        let mut jobs = vec![first];
        while let Ok(Some(j)) = tokio::time::timeout_at(until, rx.recv()).await {
            jobs.push(j);
        }
        // As many batches as the limits need, sent together.
        let mut batch: Vec<Job> = vec![];
        let mut bytes = 0;
        for j in jobs {
            let n = j.body.to_string().len();
            if !batch.is_empty() && (batch.len() >= MAX_REQUESTS || bytes + n > MAX_BYTES) {
                tokio::spawn(send(
                    kind,
                    url.clone(),
                    key.clone(),
                    model.clone(),
                    std::mem::take(&mut batch),
                ));
                bytes = 0;
            }
            bytes += n;
            batch.push(j);
        }
        tokio::spawn(send(kind, url.clone(), key.clone(), model.clone(), batch));
    }
}

/// One batch: submit it, wait for it to end, hand each caller its reply, delete it. It is deleted however it ended
/// (answered, failed, expired, cancelled or not done within a day), once it has an id: what it ends as decides only
/// what its callers are told.
async fn send(kind: Kind, url: String, key: Option<String>, model: String, jobs: Vec<Job>) {
    let (bodies, replies): (Vec<Value>, Vec<_>) =
        jobs.into_iter().map(|j| (j.body, j.reply)).unzip();
    let n = bodies.len();
    let id = match submit(kind, &url, key.as_deref(), &model, bodies).await {
        Ok(id) => id,
        Err(f) => {
            eprintln!("batch of {n} requests to {model} failed: {f:?}");
            for reply in replies {
                let _ = reply.send(Err(f.clone()));
            }
            return;
        }
    };
    match wait(kind, &url, key.as_deref(), &id).await {
        Ok(mut results) => {
            for (i, reply) in replies.into_iter().enumerate() {
                let r = results.remove(&format!("r{i}")).unwrap_or_else(|| {
                    Err(Failure::Down(format!(
                        "{}/{id}: no result for request {i}",
                        batches(kind, &url)
                    )))
                });
                let _ = reply.send(r);
            }
            eprintln!("batch {id}: {n} requests to {model} answered");
        }
        Err(f) => {
            eprintln!("batch {id} of {n} requests to {model} failed: {f:?}");
            for reply in replies {
                let _ = reply.send(Err(f.clone()));
            }
        }
    }
    // Its callers answered, the batch's text needn't stay at the API.
    delete(kind, &url, key.as_deref(), &id).await;
}

/// Delete batch `id`, saying in the log when that didn't happen (the API then keeps it for its 29 or 30 days).
async fn delete(kind: Kind, url: &str, key: Option<&str>, id: &str) {
    match authed(
        kind,
        HTTP.delete(format!("{}/{id}", batches(kind, url))),
        key,
    )
    .send()
    .await
    {
        Ok(res) if res.status().is_success() => {}
        Ok(res) => eprintln!(
            "batch {id}: not deleted: {}: {}",
            res.status(),
            res.text()
                .await
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect::<String>()
        ),
        Err(e) => eprintln!("batch {id}: not deleted: {e}"),
    }
}

fn authed(kind: Kind, req: reqwest::RequestBuilder, key: Option<&str>) -> reqwest::RequestBuilder {
    match kind {
        Kind::OpenRouter => {
            let req = memstore_core::genai_trace::to_openrouter(req);
            match key {
                Some(k) => req.bearer_auth(k),
                None => req,
            }
        }
        Kind::Anthropic => {
            let req = req.header("anthropic-version", ANTHROPIC_VERSION);
            match key {
                Some(k) => req.header("x-api-key", k),
                None => req,
            }
        }
    }
}

/// A 5xx, 408 or 429 is the API down, as is a 401 to 404 (our key, account, access or model name: the
/// synchronous path's rule); any other non-success is a refusal.
fn classify(status: u16, msg: String) -> Failure {
    if status >= 500 || matches!(status, 401 | 402 | 403 | 404 | 408 | 429) {
        Failure::Down(msg)
    } else {
        Failure::Refused(msg)
    }
}

type Results = HashMap<String, Result<Value, Failure>>;

/// Submit `bodies` as one batch: its id.
async fn submit(
    kind: Kind,
    url: &str,
    key: Option<&str>,
    model: &str,
    bodies: Vec<Value>,
) -> Result<String, Failure> {
    let at = batches(kind, url);
    let submit = match kind {
        Kind::OpenRouter => {
            let requests: Vec<Value> = bodies
                .into_iter()
                .enumerate()
                .map(|(i, body)| json!({"custom_id": format!("r{i}"), "body": body}))
                .collect();
            // `endpoint` and `model` must come before `requests`, which serde_json's sorted keys give.
            json!({"endpoint": "/v1/chat/completions", "model": model, "requests": requests})
        }
        // Each request's body is its `params`, the model in it.
        Kind::Anthropic => {
            let requests: Vec<Value> = bodies
                .into_iter()
                .enumerate()
                .map(|(i, body)| json!({"custom_id": format!("r{i}"), "params": body}))
                .collect();
            json!({"requests": requests})
        }
    };
    let res = authed(kind, HTTP.post(&at), key)
        .header("content-type", "application/json")
        .body(submit.to_string())
        .send()
        .await
        .map_err(|e| Failure::Down(format!("POST {at}: {e}")))?;
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    if !status.is_success() {
        let msg = format!(
            "{at}: {status}: {}",
            text.chars().take(300).collect::<String>()
        );
        return Err(classify(status.as_u16(), msg));
    }
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v["id"].as_str().map(String::from))
        .ok_or_else(|| Failure::Refused(format!("{at}: no batch id in the reply")))
}

/// Batch `id`'s results once it ends, or why it gave none.
async fn wait(kind: Kind, url: &str, key: Option<&str>, id: &str) -> Result<Results, Failure> {
    let at = format!("{}/{id}", batches(kind, url));
    // Poll until it ends: every 10 s at first, then less often, at most once a minute.
    let started = tokio::time::Instant::now();
    let mut every = Duration::from_secs(10);
    loop {
        tokio::time::sleep(every).await;
        every = (every * 3 / 2).min(Duration::from_secs(60));
        if started.elapsed() > DEADLINE {
            return Err(Failure::Down(format!("{at}: not done within a day")));
        }
        let Ok(res) = authed(kind, HTTP.get(&at), key).send().await else {
            continue;
        };
        let Ok(v) = res.json::<Value>().await else {
            continue;
        };
        // Anthropic's batch is `in_progress`, `canceling` or `ended`; its results are a file of their own, one
        // line a request.
        if kind == Kind::Anthropic {
            if v["processing_status"].as_str() != Some("ended") {
                continue;
            }
            let res = authed(kind, HTTP.get(format!("{at}/results")), key)
                .send()
                .await
                .map_err(|e| Failure::Down(format!("GET {at}/results: {e}")))?;
            let status = res.status();
            let text = res.text().await.unwrap_or_default();
            if !status.is_success() {
                let msg = format!(
                    "{at}/results: {status}: {}",
                    text.chars().take(300).collect::<String>()
                );
                return Err(classify(status.as_u16(), msg));
            }
            return Ok(anthropic_results(id, &text));
        }
        match v["status"].as_str().unwrap_or_default() {
            "completed" => return Ok(results(id, &v)),
            "failed" => {
                return Err(Failure::Refused(format!(
                    "{at} failed: {}",
                    v["error"].to_string().chars().take(300).collect::<String>()
                )));
            }
            s @ ("expired" | "cancelled") => {
                return Err(Failure::Down(format!("{at}: {s}")));
            }
            _ => {}
        }
    }
}

/// Each request's reply body, or why it has none, by its `custom_id`.
fn results(id: &str, v: &Value) -> Results {
    let mut out = HashMap::new();
    for r in v["results"].as_array().into_iter().flatten() {
        let Some(cid) = r["custom_id"].as_str() else {
            continue;
        };
        let res = &r["response"];
        let got = if res.is_object() {
            let status = res["status_code"].as_u64().unwrap_or(200) as u16;
            if (200..300).contains(&status) {
                Ok(res["body"].clone())
            } else {
                let body = res["body"].to_string();
                // As a synchronous call says it (`400 Bad Request`), so a refusal reads the same either way.
                let said = reqwest::StatusCode::from_u16(status)
                    .map_or_else(|_| status.to_string(), |s| s.to_string());
                Err(classify(
                    status,
                    format!(
                        "batch {id} {cid}: {said}: {}",
                        body.chars().take(300).collect::<String>()
                    ),
                ))
            }
        } else {
            let e = r["error"].to_string();
            Err(Failure::Refused(format!(
                "batch {id} {cid}: {}",
                e.chars().take(300).collect::<String>()
            )))
        };
        out.insert(cid.to_string(), got);
    }
    out
}

/// Each request's reply message, or why it has none, by its `custom_id`, from an Anthropic batch's results (one JSON
/// line a request). An invalid request is refused (costs a try); one that erred on Anthropic's side, was canceled or
/// expired, wasn't answered (costs none).
fn anthropic_results(id: &str, jsonl: &str) -> Results {
    let mut out = HashMap::new();
    for line in jsonl.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(r) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(cid) = r["custom_id"].as_str() else {
            continue;
        };
        let res = &r["result"];
        let got = match res["type"].as_str().unwrap_or_default() {
            "succeeded" => Ok(res["message"].clone()),
            "errored" => {
                let e = &res["error"]["error"];
                let msg = format!(
                    "batch {id} {cid}: {}",
                    e.to_string().chars().take(300).collect::<String>()
                );
                match e["type"].as_str() {
                    Some("invalid_request_error") => Err(Failure::Refused(msg)),
                    _ => Err(Failure::Down(msg)),
                }
            }
            other => Err(Failure::Down(format!("batch {id} {cid}: {other}"))),
        };
        out.insert(cid.to_string(), got);
    }
    out
}
