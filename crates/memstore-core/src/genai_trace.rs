//! OpenTelemetry traces out: one span for each call memstore makes to a model, in OpenTelemetry's GenAI semantic
//! conventions, exported over OTLP/HTTP to whatever collector the environment names. Any OTLP receiver takes them,
//! memstore's own `/v1/traces` included, which renders them as the conversations they were.
//!
//! Off unless `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is set (the URL is used as it is, `/v1/traces` included).
//! `OTEL_EXPORTER_OTLP_TRACES_HEADERS` (`key=value,key2=value2`, values percent-decoded) are sent with every export,
//! `OTEL_SERVICE_NAME` names the service (`memstore` when unset) and `OTEL_RESOURCE_ATTRIBUTES` adds to the resource.
//! The body is OTLP's JSON encoding (`http/json`). `AMPUP_MEMORY_TRACE_ORGS`, comma-separated, traces only the calls
//! made for those orgs: what a call is sent and answers reaches whoever reads the traces, so a process that serves
//! many orgs names the ones whose calls may go there.
//!
//! What a span says: `gen_ai.operation.name`, `gen_ai.provider.name`, `gen_ai.request.model`,
//! `gen_ai.response.model`, the tokens and cost its reply reported, the system instructions and messages it was sent
//! and the messages it answered (`gen_ai.system_instructions`, `gen_ai.input.messages`, `gen_ai.output.messages`,
//! texts cut at [`MAX_TEXT`]), an error status where it failed, and which org (`memstore.org`) and which of
//! memstore's work (`memstore.task`) it was for. The calls of one piece of work ([`within`]) share a trace, and its
//! `gen_ai.conversation.id` where the work names one (an episode, a session).
//!
//! Never in a request's way: a finished span is handed to a bounded queue without waiting (dropped, and counted,
//! when the queue is full), and a thread of its own batches the queue and posts it. The export's own HTTP calls are
//! not model calls and make no span. A call that makes no request (a reply the model-call cache gave) makes none
//! either.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

/// Longest text of one message part kept in a span, in characters; the rest is cut and said to be.
pub const MAX_TEXT: usize = 32_000;
/// Spans waiting to be sent, at most: past this a finished span is dropped rather than waited for.
const QUEUE: usize = 4096;
/// Bytes of spans waiting to be sent, about, at most: a span carries whole prompts, and a burst of replies (a batch
/// run's) or a receiver that hangs must not pile them up in memory. Past this a finished span is dropped.
const QUEUE_BYTES: usize = 32 << 20;
/// Spans in one export, at most.
const BATCH: usize = 256;
/// Bytes of spans in one export, about: well under what a receiver takes in one body.
const BATCH_BYTES: usize = 3 << 20;
/// How long a span waits for others to go out with it.
const EVERY: Duration = Duration::from_secs(5);
/// How long one export may take.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The piece of work model calls are made for: what it is, the conversation it is part of, and the trace its calls
/// share.
#[derive(Clone)]
struct Work {
    task: &'static str,
    conversation: Option<String>,
    trace: [u8; 16],
}

tokio::task_local! {
    static WORK: Work;
}

/// Runs `fut`, its model calls traced as `task`'s (`memstore.task`), in one trace, and in `conversation` where it is
/// part of one (`gen_ai.conversation.id`). Inside another piece of work, the innermost names the calls.
pub async fn within<F: std::future::Future>(
    task: &'static str,
    conversation: Option<&str>,
    fut: F,
) -> F::Output {
    if !enabled() {
        return fut.await;
    }
    let work = Work {
        task,
        conversation: conversation.filter(|c| !c.is_empty()).map(str::to_string),
        trace: random(),
    };
    WORK.scope(work, fut).await
}

/// Whether model calls are traced here: the environment names where to send them.
pub fn enabled() -> bool {
    EXPORT.is_some()
}

/// Waits, at most `wait`, for the spans finished so far to be sent: what a process does before it exits.
pub async fn flush(wait: Duration) {
    let Some(e) = EXPORT.as_ref() else {
        return;
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    if e.tx.try_send(Msg::Flush(tx)).is_ok() {
        let _ = tokio::time::timeout(wait, rx).await;
    }
}

/// One model call's span. Made by [`Call::start`]; sent when dropped, as a success where [`Call::ok`] was said, as
/// a failure where [`Call::fail`] was, and as a call given up on (a timeout, a request cut off) where neither was.
/// Inert, and free, where tracing is off or the call's org isn't traced.
pub struct Call(Option<Box<Open>>);

struct Open {
    name: String,
    trace: [u8; 16],
    span: [u8; 8],
    start: u64,
    began: Instant,
    attrs: Map<String, Value>,
    /// None until the call is said to have answered; then whether it failed, and why.
    outcome: Option<Option<String>>,
    /// Made inside a piece of work ([`within`]), which names its task.
    in_work: bool,
}

impl Call {
    /// A call of `operation` (`chat`, `text_completion`, ...) to `model` through `provider` (`openrouter`,
    /// `anthropic`, `aws.bedrock`, `ollama`, a CLI's name...).
    pub fn start(operation: &str, provider: &str, model: &str) -> Call {
        let Some(e) = EXPORT.as_ref() else {
            return Call(None);
        };
        let org = crate::log_org::current();
        if let Some(only) = &e.orgs
            && !org.as_ref().is_some_and(|o| only.iter().any(|x| x == o))
        {
            return Call(None);
        }
        let work = WORK.try_with(Work::clone).ok();
        let mut attrs = Map::new();
        attrs.insert("gen_ai.operation.name".into(), json!(operation));
        attrs.insert("gen_ai.provider.name".into(), json!(provider));
        attrs.insert("gen_ai.request.model".into(), json!(model));
        if let Some(o) = &org {
            attrs.insert("memstore.org".into(), json!(o));
        }
        let caller = crate::loads::caller();
        let task = work.as_ref().map_or(caller, |w| w.task);
        attrs.insert("memstore.task".into(), json!(task));
        attrs.insert("memstore.caller".into(), json!(caller));
        if let Some(c) = work.as_ref().and_then(|w| w.conversation.as_deref()) {
            attrs.insert("gen_ai.conversation.id".into(), json!(c));
        }
        let in_work = work.is_some();
        Call(Some(Box::new(Open {
            in_work,
            name: format!("{operation} {model}"),
            trace: work.map_or_else(random, |w| w.trace),
            span: random(),
            start: now_nanos(),
            began: Instant::now(),
            attrs,
            outcome: None,
        })))
    }

    /// Names the call as `task`'s (`memstore.task`) where no piece of work it is made in ([`within`]) names it.
    pub fn default_task(&mut self, task: &'static str) {
        if let Some(o) = &mut self.0
            && !o.in_work
        {
            o.attrs.insert("memstore.task".into(), json!(task));
        }
    }

    /// Whether this call is traced: what a caller checks before it builds anything only a span would read.
    pub fn on(&self) -> bool {
        self.0.is_some()
    }

    /// Sets an attribute (a string, number or bool; anything else as its JSON).
    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        if let Some(o) = &mut self.0 {
            o.attrs.insert(key.to_string(), value.into());
        }
    }

    /// The system instructions it was sent.
    pub fn system(&mut self, text: &str) {
        if self.on() {
            self.set(
                "gen_ai.system_instructions",
                json!([text_part(text)]).to_string(),
            );
        }
    }

    /// The messages it was sent, in an OpenAI-compatible chat request's form (`[{role, content, tool_calls}]`).
    pub fn input(&mut self, messages: &Value) {
        if self.on() {
            self.set(
                "gen_ai.input.messages",
                Value::Array(chat_messages(messages)).to_string(),
            );
        }
    }

    /// The one user message it was sent.
    pub fn prompt(&mut self, text: &str) {
        if self.on() {
            self.set(
                "gen_ai.input.messages",
                json!([{"role": "user", "parts": [text_part(text)]}]).to_string(),
            );
        }
    }

    /// What it answered: its text, and why it stopped where the reply says.
    pub fn answer(&mut self, text: &str, finish: Option<&str>) {
        if self.on() {
            let mut m = json!({"role": "assistant", "parts": [text_part(text)]});
            if let Some(f) = finish {
                m["finish_reason"] = json!(f);
                self.set("gen_ai.response.finish_reasons", json!([f]).to_string());
            }
            self.set("gen_ai.output.messages", json!([m]).to_string());
        }
    }

    /// What it answered, as an OpenAI-compatible chat reply's message (`{role, content, tool_calls}`).
    pub fn answer_message(&mut self, message: &Value, finish: Option<&str>) {
        if self.on() {
            let mut ms = chat_messages(&json!([message]));
            if let (Some(f), Some(m)) = (finish, ms.first_mut()) {
                m["finish_reason"] = json!(f);
                self.set("gen_ai.response.finish_reasons", json!([f]).to_string());
            }
            self.set("gen_ai.output.messages", Value::Array(ms).to_string());
        }
    }

    /// The tokens its reply reported reading and writing.
    pub fn usage(&mut self, input: u64, output: u64) {
        self.set("gen_ai.usage.input_tokens", input);
        self.set("gen_ai.usage.output_tokens", output);
    }

    /// What it cost, in US dollars.
    pub fn cost(&mut self, usd: Option<f64>) {
        if let Some(c) = usd {
            self.set("gen_ai.usage.cost", c);
        }
    }

    /// The model that answered, where the reply names it.
    pub fn response_model(&mut self, model: Option<&str>) {
        if let Some(m) = model.filter(|m| !m.is_empty()) {
            self.set("gen_ai.response.model", m);
        }
    }

    /// It answered.
    pub fn ok(&mut self) {
        if let Some(o) = &mut self.0 {
            o.outcome = Some(None);
        }
    }

    /// It failed, for `why`.
    pub fn fail(&mut self, why: &dyn std::fmt::Display) {
        if let Some(o) = &mut self.0 {
            let why = cut(&format!("{why:#}"), 2_000);
            o.attrs.insert("error.type".into(), json!("model_call"));
            o.outcome = Some(Some(why));
        }
    }

    /// [`Call::ok`] or [`Call::fail`], as `r` came out.
    pub fn ended<T, E: std::fmt::Display>(&mut self, r: &Result<T, E>) {
        match r {
            Ok(_) => self.ok(),
            Err(e) => self.fail(e),
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        let (Some(o), Some(e)) = (self.0.take(), EXPORT.as_ref()) else {
            return;
        };
        let end = o.start + o.began.elapsed().as_nanos() as u64;
        let status = match &o.outcome {
            Some(None) => json!({"code": 1}),
            Some(Some(why)) => json!({"code": 2, "message": why}),
            None => json!({"code": 2, "message": "given up on before it answered"}),
        };
        let span = json!({
            "traceId": hex(&o.trace),
            "spanId": hex(&o.span),
            "name": o.name,
            // CLIENT: a call out to a model.
            "kind": 3,
            "startTimeUnixNano": o.start.to_string(),
            "endTimeUnixNano": end.to_string(),
            "attributes": attributes(&o.attrs),
            "status": status,
        });
        let size = span.to_string().len();
        if QUEUED.fetch_add(size, Ordering::Relaxed) + size > QUEUE_BYTES
            || e.tx.try_send(Msg::Span(span, size)).is_err()
        {
            QUEUED.fetch_sub(size, Ordering::Relaxed);
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Spans dropped because the queue was full or the export failed, since the process started.
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// Bytes of the spans in the queue and in the batch not sent yet.
static QUEUED: AtomicUsize = AtomicUsize::new(0);

enum Msg {
    /// A span, and its size in bytes.
    Span(Value, usize),
    Flush(tokio::sync::oneshot::Sender<()>),
}

struct Export {
    tx: mpsc::Sender<Msg>,
    orgs: Option<Vec<String>>,
}

/// The exporter, started the first time a span is made where the environment names an endpoint.
static EXPORT: LazyLock<Option<Export>> = LazyLock::new(|| {
    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let headers = headers(&std::env::var("OTEL_EXPORTER_OTLP_TRACES_HEADERS").unwrap_or_default());
    let orgs = std::env::var("AMPUP_MEMORY_TRACE_ORGS")
        .ok()
        .map(|v| {
            v.split(',')
                .map(|o| o.trim().to_string())
                .filter(|o| !o.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());
    let resource = resource();
    let (tx, rx) = mpsc::channel(QUEUE);
    let started = std::thread::Builder::new()
        .name("genai-trace-export".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(export(endpoint, headers, resource, rx)),
                Err(e) => eprintln!("traces: no runtime to export model calls on: {e}"),
            }
        });
    if let Err(e) = started {
        eprintln!("traces: no thread to export model calls on: {e}");
        return None;
    }
    eprintln!(
        "traces: exporting a span for each model call{}",
        orgs.as_ref()
            .map(|o| format!(" made for {}", o.join(", ")))
            .unwrap_or_default()
    );
    Some(Export { tx, orgs })
});

/// Sends the queue's spans in batches until every sender is gone.
async fn export(
    endpoint: String,
    headers: Vec<(String, String)>,
    resource: Value,
    mut rx: mpsc::Receiver<Msg>,
) {
    let http = match reqwest::Client::builder().timeout(TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("traces: no HTTP client to export model calls with: {e}");
            return;
        }
    };
    let send = |spans: Vec<Value>| {
        let body = json!({"resourceSpans": [{
            "resource": resource,
            "scopeSpans": [{"scope": {"name": "memstore", "version": env!("CARGO_PKG_VERSION")}, "spans": spans}],
        }]});
        let mut req = http
            .post(&endpoint)
            .header("content-type", "application/json")
            .body(body.to_string());
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let n = spans_len(&body);
        async move {
            let failed = match req.send().await {
                Ok(r) if r.status().is_success() => None,
                Ok(r) => Some(format!(
                    "{}: {}",
                    r.status(),
                    cut(&r.text().await.unwrap_or_default(), 300)
                )),
                Err(e) => Some(format!("{e}")),
            };
            if let Some(why) = failed {
                let dropped = DROPPED.fetch_add(n, Ordering::Relaxed) + n;
                say_failed(&why, dropped);
            }
        }
    };
    let (mut batch, mut bytes) = (Vec::new(), 0usize);
    let mut tick = tokio::time::interval(EVERY);
    loop {
        let (full, done, last) = tokio::select! {
            m = rx.recv() => match m {
                Some(Msg::Span(s, size)) => {
                    bytes += size;
                    batch.push(s);
                    (batch.len() >= BATCH || bytes >= BATCH_BYTES, None, false)
                }
                Some(Msg::Flush(done)) => (true, Some(done), false),
                None => (true, None, true),
            },
            _ = tick.tick() => (true, None, false),
        };
        if full && !batch.is_empty() {
            send(std::mem::take(&mut batch)).await;
            QUEUED.fetch_sub(bytes, Ordering::Relaxed);
            bytes = 0;
        }
        if let Some(done) = done {
            let _ = done.send(());
        }
        if last {
            return;
        }
    }
}

fn spans_len(body: &Value) -> u64 {
    body["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .map_or(0, |a| a.len() as u64)
}

/// An export that failed, said at most once a minute.
fn say_failed(why: &str, dropped: u64) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
        *last = Some(Instant::now());
        eprintln!(
            "traces: an export of model calls failed ({why}); {dropped} spans dropped so far"
        );
    }
}

/// `OTEL_EXPORTER_OTLP_TRACES_HEADERS`: `key=value` pairs, comma-separated, each value percent-decoded.
fn headers(v: &str) -> Vec<(String, String)> {
    v.split(',')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            let k = k.trim();
            (!k.is_empty()).then(|| (k.to_string(), percent_decoded(v.trim())))
        })
        .collect()
}

fn percent_decoded(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(Ok(x)) = b
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .map(|h| u8::from_str_radix(h, 16))
        {
            out.push(x);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The resource the spans are of: `OTEL_SERVICE_NAME` (else `memstore`) and `OTEL_RESOURCE_ATTRIBUTES`.
fn resource() -> Value {
    let mut attrs = Map::new();
    for (k, v) in headers(&std::env::var("OTEL_RESOURCE_ATTRIBUTES").unwrap_or_default()) {
        attrs.insert(k, json!(v));
    }
    let name = std::env::var("OTEL_SERVICE_NAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            attrs
                .get("service.name")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "memstore".into());
    attrs.insert("service.name".into(), json!(name));
    attrs.insert("service.version".into(), json!(env!("CARGO_PKG_VERSION")));
    json!({"attributes": attributes(&attrs)})
}

/// Attributes as OTLP's JSON has them: `{key, value: {stringValue | intValue | doubleValue | boolValue}}`.
fn attributes(attrs: &Map<String, Value>) -> Vec<Value> {
    attrs
        .iter()
        .map(|(k, v)| {
            let value = match v {
                Value::String(s) => json!({"stringValue": s}),
                Value::Bool(b) => json!({"boolValue": b}),
                Value::Number(n) if n.is_i64() || n.is_u64() => json!({"intValue": n.to_string()}),
                Value::Number(n) => json!({"doubleValue": n.as_f64()}),
                other => json!({"stringValue": other.to_string()}),
            };
            json!({"key": k, "value": value})
        })
        .collect()
}

/// An OpenAI-compatible chat request's messages in the GenAI conventions' form: `{role, parts}`, a part each for the
/// text, each tool call and a tool's response.
fn chat_messages(messages: &Value) -> Vec<Value> {
    messages
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let role = m["role"].as_str().unwrap_or("user");
            let mut parts = Vec::new();
            if role == "tool" {
                parts.push(
                    json!({"type": "tool_call_response", "id": m["tool_call_id"],
                                  "response": cut(&content_text(&m["content"]), MAX_TEXT)}),
                );
            } else {
                let t = content_text(&m["content"]);
                if !t.is_empty() {
                    parts.push(text_part(&t));
                }
            }
            for c in m["tool_calls"].as_array().into_iter().flatten() {
                let args = &c["function"]["arguments"];
                let args = match args {
                    Value::String(s) => {
                        serde_json::from_str(s).unwrap_or_else(|_| json!(cut(s, MAX_TEXT)))
                    }
                    v => v.clone(),
                };
                parts.push(
                    json!({"type": "tool_call", "id": c["id"], "name": c["function"]["name"],
                                  "arguments": args}),
                );
            }
            json!({"role": role, "parts": parts})
        })
        .collect()
}

/// A message's content as text: a string, or its text parts.
fn content_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str().or(p.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn text_part(text: &str) -> Value {
    json!({"type": "text", "content": cut(text, MAX_TEXT)})
}

/// `s` up to `max` characters, the rest said to be cut.
fn cut(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((at, _)) => format!(
            "{}… [{} more characters cut]",
            &s[..at],
            s[at..].chars().count()
        ),
    }
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    rand::thread_rng().fill_bytes(&mut b);
    b
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}
