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
//! memstore's work (`memstore.task`) it was for.
//!
//! Traces are shaped as tracing platforms (Langfuse, LangSmith) shape an agent's run: one trace for each unit of
//! work, whose root span (INTERNAL, named for the task: `extract`, `request`, `decide`...) holds its calls (CLIENT,
//! `chat <model>`) as children, and a unit named inside another as a child span of it. A unit is a piece of work
//! the code names ([`within`]: an episode's extraction, a request), else a round of a background loop ([`rounds`]):
//! its calls for one scope, until it turns to another or goes quiet. Where the work is part of a conversation (an
//! episode, a session), every span of it carries the id under the names platforms group sessions by:
//! `gen_ai.conversation.id`, `session.id` and `langsmith.metadata.session_id`.
//!
//! A trace's root span says what kind of trace it is, [`TRACE_KIND`] (`ampup.trace.kind`), so a reader's page can
//! open it in the view made for that kind: the code that runs the work says the kind ([`within_kind`], [`kind`]),
//! never the task's name (an episode's extraction and the fact check of a round's records are both the extraction
//! loop's). A root no code named a kind for says `generic`. The work adds what a list of traces says of it in one
//! line ([`note`]: `ampup.trace.*`, such as how many facts a fact check kept).
//!
//! Each call says which prompt produced it: `gen_ai.prompt.name` names the call site (a decision's kind, the
//! extraction, a fact check...) and `gen_ai.prompt.version` is a short hash of its template, the fixed text the
//! prompt is made from and never what fills it, so the version changes only when the template does
//! ([`Prompt`], [`with_prompt`], [`prompt!`](crate::prompt)). A call made under no named prompt names its task
//! alone, with no version.
//!
//! A background job's trace names the trace that caused it, with a span link on its root span whose
//! [`LINK_KIND`] attribute (`ampup.link.kind`) says what the link is ([`LINK_CAUSED_BY`]): the work that made
//! something says so ([`makes`]: a request the record it wrote, an extraction the record it read), and the job
//! later run for that thing names it ([`caused_by`]: an extraction its record, a fact check each extraction it
//! judges). Only a trace that was sent is linked to, and only while this process remembers it ([`MADE`]).
//!
//! Never in a request's way: a finished span is handed to a bounded queue without waiting (dropped, and counted,
//! when the queue is full), and a thread of its own batches the queue and posts it, and posts it again while the
//! receiver can't take it, as the OTLP spec says ([`Settings`]). The export's own HTTP calls are
//! not model calls and make no span. A call that makes no request (a reply the model-call cache gave) makes none
//! either.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

/// Longest text of one message part kept in a span, in characters; the rest is cut and said to be.
pub const MAX_TEXT: usize = 32_000;
/// Bytes of spans waiting to be sent, about, at most: a span carries whole prompts, and a burst of replies (a batch
/// run's) or a receiver that hangs must not pile them up in memory. Past this a finished span is dropped.
const QUEUE_BYTES: usize = 32 << 20;
/// Bytes of spans in one export, about: well under what a receiver takes in one body.
const BATCH_BYTES: usize = 3 << 20;

/// How the exporter batches and sends, from OpenTelemetry's own variables and with their defaults: the batch span
/// processor's (`OTEL_BSP_*`) and the OTLP exporter's timeout. Retries follow the OTLP spec (the codes it names
/// retryable, `Retry-After` honoured, otherwise exponential backoff with jitter) with the OpenTelemetry Collector's
/// exporter defaults: 5 s first, each wait 1.5 times the last up to 30 s, each varied by up to half either way, and
/// given up 5 minutes after the first failure.
struct Settings {
    /// Spans waiting to be sent, at most (`OTEL_BSP_MAX_QUEUE_SIZE`, 2048): past it a finished span is dropped.
    queue: usize,
    /// Spans in one export, at most (`OTEL_BSP_MAX_EXPORT_BATCH_SIZE`, 512).
    batch: usize,
    /// How long a span waits for others to go out with it (`OTEL_BSP_SCHEDULE_DELAY`, 5000 ms).
    every: Duration,
    /// How long one send may take (`OTEL_EXPORTER_OTLP_TRACES_TIMEOUT`, else `OTEL_EXPORTER_OTLP_TIMEOUT`, 10000 ms).
    timeout: Duration,
}

static SETTINGS: LazyLock<Settings> = LazyLock::new(|| {
    let num = |names: &[&str], default: u64| {
        names
            .iter()
            .find_map(|n| std::env::var(n).ok()?.trim().parse::<u64>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(default)
    };
    let queue = num(&["OTEL_BSP_MAX_QUEUE_SIZE"], 2048) as usize;
    Settings {
        queue,
        // At most the queue, as the specification says.
        batch: (num(&["OTEL_BSP_MAX_EXPORT_BATCH_SIZE"], 512) as usize).min(queue),
        every: Duration::from_millis(num(&["OTEL_BSP_SCHEDULE_DELAY"], 5000)),
        timeout: Duration::from_millis(num(
            &[
                "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT",
                "OTEL_EXPORTER_OTLP_TIMEOUT",
            ],
            10_000,
        )),
    }
});

/// The wait before the first retry of an export.
const RETRY_FIRST: Duration = Duration::from_secs(5);
/// Each wait is this many times the last.
const RETRY_GROWS: f64 = 1.5;
/// The longest wait between two sends of an export.
const RETRY_MOST: Duration = Duration::from_secs(30);
/// An export still failing this long after its first failure is dropped (and counted).
const RETRY_FOR: Duration = Duration::from_secs(300);

/// A round of background work goes on being one trace until its loop turns to another scope or org, or until it
/// has been quiet this long.
const ROUND_QUIET: Duration = Duration::from_secs(60);
/// The longest a round of background work goes on being one trace.
const ROUND_LONGEST: Duration = Duration::from_secs(600);

/// The attribute a trace's root span names its kind under: which view a reader opens the trace in.
pub const TRACE_KIND: &str = "ampup.trace.kind";
/// A root span's attributes under this prefix are what a list of traces may say of the trace without reading its
/// spans (`ampup.trace.kept`, `ampup.trace.facts`...): scalars, set with [`note`].
pub const TRACE_ATTR: &str = "ampup.trace.";
/// The kind of a trace of an agent's turn: its model calls and tool runs. An outside agent's (OpenInference).
pub const KIND_AGENT: &str = "agent";
/// The kind of a trace of independent judge calls, an item each (the fact check of what a round wrote down).
pub const KIND_JUDGE: &str = "judge";
/// The kind of a trace of one record read into what is written down from it.
pub const KIND_EXTRACTION: &str = "extraction";
/// The kind of a trace of one request served.
pub const KIND_REQUEST: &str = "request";
/// The kind of a trace of a question routed to a line of advice, where that is not a step of a request's trace.
pub const KIND_ADVICE: &str = "advice";
/// The kind of a trace no view was made for: its spans as they came.
pub const KIND_GENERIC: &str = "generic";
/// On a span link: what the link is ([`LINK_CAUSED_BY`]).
pub const LINK_KIND: &str = "ampup.link.kind";
/// The kind of a link from a job's trace to the trace of the work that caused it.
pub const LINK_CAUSED_BY: &str = "caused_by";
/// The kind of a link from a replay's trace to the model call it asked again ([`links_to`]).
pub const LINK_REPLAY_OF: &str = "replay_of";
/// The most things one unit of work is remembered to have made, and the most links one span names.
const MAX_MADE: usize = 64;
/// The most things made whose traces are remembered, for the jobs they cause to link to.
const MAX_REMEMBERED: usize = 20_000;

/// On a model call's span: the prompt it was made from (its call site's name), and that prompt's version.
pub const PROMPT_NAME: &str = "gen_ai.prompt.name";
pub const PROMPT_VERSION: &str = "gen_ai.prompt.version";

/// The prompt a model call is made from: the call site's name, and the version of its template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prompt {
    pub name: &'static str,
    /// The first 12 hex digits of the SHA-256 of the template's parts; empty where tracing is off (nothing reads it).
    pub version: String,
}

impl Prompt {
    /// `name`'s prompt, at the version its template's `parts` hash to: the fixed text it is made from (its format
    /// string, its instructions and examples), in the order given, never the values that fill it.
    pub fn of(name: &'static str, parts: &[&str]) -> Prompt {
        Prompt {
            name,
            version: if enabled() {
                version(parts)
            } else {
                String::new()
            },
        }
    }
}

/// The version of a template made of `parts`: the first 12 hex digits of the SHA-256 of the parts, each ended by a
/// zero byte (so two parts never read as one).
pub fn version(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0u8]);
    }
    h.finalize()
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `format!`, and the [`Prompt`] it makes: `prompt!(name, [parts...], "format {x}", args...)` is the text and the
/// prompt `name` at the version of its format string and the other fixed `parts` (instructions it adds, read from
/// a constant), never of what fills them.
#[macro_export]
macro_rules! prompt {
    ($name:expr, [$($part:expr),* $(,)?], $fmt:literal $(, $arg:expr)* $(,)?) => {
        (
            $crate::genai_trace::Prompt::of($name, &[$fmt $(, $part)*]),
            format!($fmt $(, $arg)*),
        )
    };
}

/// Runs `fut` with its model calls made from `prompt`: each call's span says its name and version
/// ([`PROMPT_NAME`], [`PROMPT_VERSION`]). The innermost prompt named is the one a call says.
pub async fn with_prompt<F: std::future::Future>(prompt: Prompt, fut: F) -> F::Output {
    if !enabled() {
        return fut.await;
    }
    PROMPT.scope(prompt, fut).await
}

/// The prompt this runs under ([`with_prompt`]), if it runs under one and tracing is on.
pub fn current_prompt() -> Option<Prompt> {
    PROMPT.try_with(Clone::clone).ok()
}

/// On a judge call's span: what became of the item it judged, `kept` or `dropped`.
pub const JUDGE_OUTCOME: &str = "ampup.judge.outcome";
/// On a judge call's span: how sure the judge was of its verdict, from 0 to 1.
pub const JUDGE_CONFIDENCE: &str = "ampup.judge.confidence";
/// On a judge call's span whose item was dropped: why, in a word (`transient`, `private`...).
pub const JUDGE_REASON: &str = "ampup.judge.reason";

/// A unit of work model calls are made for: one trace, whose root span is the unit (named for its task) and whose
/// children are its calls, as tracing platforms (Langfuse, LangSmith) model an agent's run. A unit made inside
/// another named one ([`within`]) is a child span of it, in its trace.
struct Unit {
    task: &'static str,
    /// What kind of trace it is, where the code that runs it says ([`within_kind`], [`kind`]).
    kind: Mutex<Option<&'static str>>,
    /// What the work says of itself for its span ([`note`]).
    notes: Mutex<Map<String, Value>>,
    /// The conversation it says it is part of: named with it, or learned as it ran ([`session`]).
    conversation: Mutex<Option<String>>,
    /// The spans of the traces that caused it ([`caused_by`]), or that it otherwise names ([`links_to`]), each with
    /// what the link is ([`LINK_KIND`]): its span's links.
    links: Mutex<Vec<(Made, &'static str)>>,
    /// What it made ([`makes`]), remembered as its trace's once its span is sent.
    made: Mutex<Vec<String>>,
    /// The org its first call was made for (a request knows its org only once it has read who asks).
    org: Mutex<Option<String>>,
    trace: [u8; 16],
    span: [u8; 8],
    parent: Option<Arc<Unit>>,
    start: u64,
    /// When a call in it last started or ended.
    touched: AtomicU64,
    /// Calls made in it and in the units inside it, and how many of them failed.
    calls: AtomicU64,
    failed: AtomicU64,
    /// Named by the code that runs it ([`within`]), not a round of a background loop ([`rounds`]).
    named: bool,
    /// Its work is over: it takes no more calls and no more units inside it.
    closed: std::sync::atomic::AtomicBool,
    /// When its work ended, once it has.
    ended: AtomicU64,
    /// The units inside it, as its span waits for them ([`Unit::settle`]).
    inner: Mutex<Inner>,
}

/// What a unit's span waits for: the units inside it whose spans aren't settled yet, as a request that answers while
/// the work it started (an advice routing still under way) goes on.
#[derive(Default)]
struct Inner {
    open: usize,
    /// When the last of them ended.
    end: u64,
    /// Its span is settled: sent, or (no call made in it or in the units inside it) never to be. No unit joins it
    /// then.
    settled: bool,
}

impl Unit {
    fn new(
        task: &'static str,
        conversation: Option<String>,
        parent: Option<Arc<Unit>>,
        named: bool,
    ) -> Arc<Unit> {
        let now = now_nanos();
        // Inside `parent` while its span waits: one already settled would never name it, nor be sent if it wasn't.
        let parent = parent.filter(|p| {
            let mut i = p.inner.lock().unwrap();
            if !i.settled {
                i.open += 1;
            }
            !i.settled
        });
        Arc::new(Unit {
            task,
            kind: Mutex::new(None),
            notes: Mutex::new(Map::new()),
            conversation: Mutex::new(conversation.or_else(|| parent.as_ref()?.conversation())),
            links: Mutex::new(Vec::new()),
            made: Mutex::new(Vec::new()),
            org: Mutex::new(crate::log_org::current()),
            trace: parent.as_ref().map_or_else(random, |p| p.trace),
            span: random(),
            parent,
            start: now,
            touched: AtomicU64::new(now),
            calls: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            named,
            closed: Default::default(),
            ended: AtomicU64::new(0),
            inner: Default::default(),
        })
    }

    /// The conversation it is part of.
    fn conversation(&self) -> Option<String> {
        self.conversation.lock().unwrap().clone()
    }

    /// Runs `f` on this unit and each it is inside: a call made in it is theirs too.
    fn up(&self, mut f: impl FnMut(&Unit)) {
        let mut u = Some(self);
        while let Some(x) = u {
            f(x);
            u = x.parent.as_deref();
        }
    }

    /// Ends its work at `end` (else its last call's end), once: its span goes ([`Unit::settle`]) once the units
    /// inside it have ended too.
    fn close(&self, end: Option<u64>) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let end = end.unwrap_or_else(|| self.touched.load(Ordering::Relaxed));
        self.ended.store(end, Ordering::SeqCst);
        self.settle();
    }

    /// Sends its span, once its work and that of every unit inside it is over, where a call was made in it or in
    /// them: from its start to when the last of them ended. A unit inside it may make its first call after its own
    /// work ended (a request that answered while the routing it started goes on): the calls are counted only then,
    /// and its span is what their spans name as their parent.
    fn settle(&self) {
        self.settle_now(false);
    }

    /// [`Unit::settle`], or with `now` whatever units inside it are still under way (the process is exiting).
    fn settle_now(&self, now: bool) {
        let end = {
            let mut i = self.inner.lock().unwrap();
            if i.settled || (i.open > 0 && !now) || !self.closed.load(Ordering::SeqCst) {
                return;
            }
            i.settled = true;
            self.ended.load(Ordering::SeqCst).max(i.end)
        };
        self.send(end);
        if let Some(p) = &self.parent {
            {
                let mut i = p.inner.lock().unwrap();
                i.open = i.open.saturating_sub(1);
                i.end = i.end.max(end);
            }
            p.settle();
        }
    }

    /// Sends its span, ending at `end`, where a call was made in it.
    fn send(&self, end: u64) {
        let calls = self.calls.load(Ordering::Relaxed);
        let failed = self.failed.load(Ordering::Relaxed);
        let Some(e) = EXPORT.as_ref().filter(|_| calls > 0) else {
            return;
        };
        let mut attrs = Map::new();
        attrs.insert("memstore.task".into(), json!(self.task));
        if let Some(o) = self.org.lock().unwrap().as_ref() {
            attrs.insert("memstore.org".into(), json!(o));
        }
        attrs.insert("memstore.calls".into(), json!(calls));
        attrs.insert("memstore.failed_calls".into(), json!(failed));
        // LangSmith's run kind for a step that is no model call itself.
        attrs.insert("langsmith.span.kind".into(), json!("chain"));
        for (k, v) in self.notes.lock().unwrap().iter() {
            attrs.insert(k.clone(), v.clone());
        }
        // A trace's root says its kind: `generic` where no code named one.
        if self.parent.is_none() {
            let kind = self.kind.lock().unwrap().unwrap_or(KIND_GENERIC);
            attrs.insert(TRACE_KIND.into(), json!(kind));
        }
        conversation_attrs(&mut attrs, self.conversation().as_deref());
        let mut span = json!({
            "traceId": hex(&self.trace),
            "spanId": hex(&self.span),
            "name": self.task,
            // INTERNAL: a step of memstore's own work.
            "kind": 1,
            "startTimeUnixNano": self.start.to_string(),
            "endTimeUnixNano": end.max(self.start).to_string(),
            "attributes": attributes(&attrs),
            "status": {"code": 0},
        });
        if let Some(p) = &self.parent {
            span["parentSpanId"] = json!(hex(&p.span));
        }
        let links = self.links.lock().unwrap();
        if !links.is_empty() {
            let links: Vec<Value> = links
                .iter()
                .map(|((trace, span), kind)| {
                    let mut what = Map::new();
                    what.insert(LINK_KIND.into(), json!(kind));
                    json!({"traceId": hex(trace), "spanId": hex(span), "attributes": attributes(&what)})
                })
                .collect();
            span["links"] = json!(links);
        }
        drop(links);
        queue(e, span);
        // Its span is on its way: what it made is its trace's, for the jobs those cause.
        let made = std::mem::take(&mut *self.made.lock().unwrap());
        if !made.is_empty() {
            let mut known = MADE.lock().unwrap();
            for key in made {
                known.put(key, (self.trace, self.span));
            }
        }
    }
}

/// A span, by its trace's id and its own.
type Made = ([u8; 16], [u8; 8]);

/// What units of work made ([`makes`]), each with the span of the unit that made it: the newest
/// [`MAX_REMEMBERED`], in this process alone. A job run after a restart, or long after, names no cause.
#[derive(Default)]
struct Remembered {
    by: std::collections::HashMap<String, Made>,
    order: std::collections::VecDeque<String>,
}

impl Remembered {
    fn put(&mut self, key: String, span: Made) {
        if self.by.insert(key.clone(), span).is_none() {
            self.order.push_back(key);
        }
        while self.order.len() > MAX_REMEMBERED {
            if let Some(old) = self.order.pop_front() {
                self.by.remove(&old);
            }
        }
    }
}

static MADE: LazyLock<Mutex<Remembered>> = LazyLock::new(Default::default);

/// `what`, as one org's: two orgs' records never name each other's traces.
fn made_key(what: &str) -> String {
    format!("{}\n{what}", crate::log_org::current().unwrap_or_default())
}

/// Says the unit of work this runs in ([`within`]) made `what` (`episode:<id>` for a record it wrote,
/// `extract:<id>` for a record it read into facts): a job later run for `what` links its trace to this one
/// ([`caused_by`]). Remembered once the unit's span is sent, so never for a unit that made no model call (it has
/// no trace to link to). Nothing outside a named unit, or where tracing is off.
pub fn makes(what: &str) {
    if !enabled() {
        return;
    }
    let Ok(u) = WORK.try_with(Arc::clone) else {
        return;
    };
    if !u.named {
        return;
    }
    let key = made_key(what);
    if u.closed.load(Ordering::Relaxed) {
        // Its work is over, its span sent or on its way where it made a call: work it left running (a write after
        // its answer).
        if u.calls.load(Ordering::Relaxed) > 0 {
            MADE.lock().unwrap().put(key, (u.trace, u.span));
        }
        return;
    }
    let mut made = u.made.lock().unwrap();
    if made.len() < MAX_MADE {
        made.push(key);
    }
}

/// Says the work this runs in was caused by the work that made `what` ([`makes`]): its trace's root span, where
/// the code named it ([`within`]), links to that work's span ([`LINK_KIND`] = [`LINK_CAUSED_BY`]). Nothing where
/// no trace is remembered to have made `what`, where that trace is this one, or outside a named unit.
pub fn caused_by(what: &str) {
    if !enabled() {
        return;
    }
    let Ok(u) = WORK.try_with(Arc::clone) else {
        return;
    };
    if !u.named || u.closed.load(Ordering::Relaxed) {
        return;
    }
    let Some(cause) = MADE.lock().unwrap().by.get(&made_key(what)).copied() else {
        return;
    };
    let mut top = &*u;
    while let Some(p) = top.parent.as_deref().filter(|p| p.named) {
        top = p;
    }
    if top.trace == cause.0 {
        return;
    }
    let mut links = top.links.lock().unwrap();
    if links.len() < MAX_MADE && !links.contains(&(cause, LINK_CAUSED_BY)) {
        links.push((cause, LINK_CAUSED_BY));
    }
}

/// Says the trace this runs in names span `span` of trace `trace` (their hex ids, as a span carries them), as `kind`
/// ([`LINK_REPLAY_OF`]: a replay of that model call): its root span, where the code named it ([`within`]), links to
/// that span. Nothing for ids that aren't a trace's and a span's, outside a named unit, or where tracing is off.
pub fn links_to(trace: &str, span: &str, kind: &'static str) {
    if !enabled() {
        return;
    }
    let (Some(t), Some(s)) = (unhex::<16>(trace), unhex::<8>(span)) else {
        return;
    };
    let Ok(u) = WORK.try_with(Arc::clone) else {
        return;
    };
    if !u.named || u.closed.load(Ordering::Relaxed) {
        return;
    }
    let mut top = &*u;
    while let Some(p) = top.parent.as_deref().filter(|p| p.named) {
        top = p;
    }
    let mut links = top.links.lock().unwrap();
    if links.len() < MAX_MADE && !links.contains(&((t, s), kind)) {
        links.push(((t, s), kind));
    }
}

/// `N` bytes from their `2 * N` hex digits.
fn unhex<const N: usize>(h: &str) -> Option<[u8; N]> {
    if h.len() != 2 * N {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(h.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Says the unit of work this runs in ([`within`]), and each it is inside, is part of session `id`, where it
/// names no conversation yet: what a request does once it has read which session it was made in (its unit opened
/// before it knew). The unit's span and the calls made in it from then on carry the id
/// (`gen_ai.conversation.id`, `session.id`). Nothing outside a named unit.
pub fn session(id: &str) {
    if id.is_empty() || !enabled() {
        return;
    }
    let Ok(u) = WORK.try_with(Arc::clone) else {
        return;
    };
    let mut at = Some(&*u);
    while let Some(a) = at.filter(|a| a.named) {
        let mut c = a.conversation.lock().unwrap();
        if c.is_none() {
            *c = Some(id.to_string());
        }
        drop(c);
        at = a.parent.as_deref();
    }
}

impl Drop for Unit {
    /// A unit no one holds any more is over: one whose work was cancelled (a timeout dropped [`within`]'s future) or
    /// whose loop ended mid-round still sends its span, or its calls would name a parent that never comes.
    fn drop(&mut self) {
        self.close(None);
    }
}

/// The conversation a span belongs to, under every name a tracing platform groups by: OpenTelemetry's
/// `gen_ai.conversation.id`, `session.id` (Langfuse's sessions read either) and LangSmith's thread metadata.
fn conversation_attrs(attrs: &mut Map<String, Value>, conversation: Option<&str>) {
    if let Some(c) = conversation {
        attrs.insert("gen_ai.conversation.id".into(), json!(c));
        attrs.insert("session.id".into(), json!(c));
        attrs.insert("langsmith.metadata.session_id".into(), json!(c));
    }
}

tokio::task_local! {
    /// The unit a named piece of work ([`within`]) is, or the one a spawned task carries ([`carry`]).
    static WORK: Arc<Unit>;
    /// The round a background loop is in ([`rounds`]): opened by its first call, ended by [`next_round`].
    static ROUND: RefCell<Option<Arc<Unit>>>;
    /// The prompt the model calls made in it are made from ([`with_prompt`]).
    static PROMPT: Prompt;
}

/// Runs `fut` as a unit of work for `task` (`memstore.task`): its model calls are one trace, under a span named
/// `task`, and in `conversation` where it is part of one (`gen_ai.conversation.id`, `session.id`). Inside another
/// such unit it is a child span of it, in its trace; the conversation is the innermost one named.
pub fn within<F: std::future::Future>(
    task: &'static str,
    conversation: Option<&str>,
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    // Boxed now, not on a first poll's stack ([`crate::loads::by`] says why).
    unit(task, None, conversation, Box::pin(fut))
}

/// [`within`], for work that is a trace of `kind` ([`TRACE_KIND`]: [`KIND_JUDGE`], [`KIND_REQUEST`]...) when it is
/// one: outside any other named unit it is a trace of its own, never a step of a background loop's round, so its
/// root is this unit and says the kind. Inside another named unit it is a child span of it, as [`within`]'s is, and
/// that unit's trace keeps its own kind.
pub fn within_kind<F: std::future::Future>(
    task: &'static str,
    kind: &'static str,
    conversation: Option<&str>,
    fut: F,
) -> impl std::future::Future<Output = F::Output> {
    unit(task, Some(kind), conversation, Box::pin(fut))
}

/// Says the unit of work this runs in ([`within`]) is a trace of `kind`, where the code that names the unit can't
/// (a caller's unit, named for its role): what its root span says if the unit is its trace's root.
pub fn kind(kind: &'static str) {
    if let Ok(u) = WORK.try_with(Arc::clone)
        && u.named
    {
        *u.kind.lock().unwrap() = Some(kind);
    }
}

/// Says `key` is `value` on the span of the unit of work this runs in ([`within`]): what the work came to, for a
/// reader of its trace (`ampup.trace.kept`, under [`TRACE_ATTR`], where a list of traces is to say it). Nothing
/// outside a named unit, or where tracing is off.
pub fn note(key: &str, value: impl Into<Value>) {
    if let Ok(u) = WORK.try_with(Arc::clone)
        && u.named
        && !u.closed.load(Ordering::Relaxed)
    {
        u.notes
            .lock()
            .unwrap()
            .insert(key.to_string(), value.into());
    }
}

/// The app a model call made now is, in OpenRouter's spend reports: `memory-<task>`, for the unit of work it is in,
/// else the loop making it ([`crate::loads::caller`]).
// ponytail: units exist only with tracing on; off, a request's calls are `memory-request`/`memory-other`.
pub fn openrouter_app() -> String {
    let task = WORK
        .try_with(|u| u.task)
        .unwrap_or_else(|_| crate::loads::caller());
    format!("memory-{}", task.replace(['_', '.', ' '], "-"))
}

/// `req`, a request to OpenRouter, naming its app ([`openrouter_app`]): OpenRouter groups spend by the
/// `HTTP-Referer`'s host.
pub fn to_openrouter(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    let app = openrouter_app();
    req.header("HTTP-Referer", format!("https://{app}.llm.ampup.ai"))
        .header("X-Title", app)
}

/// `body`, a request to OpenRouter, naming the org it is for as `user` and its conversation as `session_id`.
pub fn openrouter_body(body: &Value) -> Value {
    let mut body = body.clone();
    if let Some(b) = body.as_object_mut() {
        let user = crate::log_org::current().unwrap_or_else(|| "server".into());
        b.entry("user").or_insert(json!(user));
        // OpenRouter takes a session_id of at most 256 characters.
        if let Some(c) = WORK
            .try_with(|u| u.conversation())
            .ok()
            .flatten()
            .filter(|c| c.len() <= 256)
        {
            b.entry("session_id").or_insert(json!(c));
        }
    }
    body
}

/// Its callers box `fut`: this keeps it and also moves it into its unit's scope ([`rounds`] says what that costs).
async fn unit<F: std::future::Future>(
    task: &'static str,
    kind: Option<&'static str>,
    conversation: Option<&str>,
    fut: F,
) -> F::Output {
    if !enabled() {
        return fut.await;
    }
    let parent = WORK
        .try_with(Arc::clone)
        .ok()
        .filter(|p| p.named && !p.closed.load(Ordering::Relaxed));
    let conversation = conversation.filter(|c| !c.is_empty());
    // A step of a background loop that names no conversation is part of the loop's round, a child of it: unless
    // it is a trace of a kind of its own.
    let parent = match parent {
        None if conversation.is_none() && kind.is_none() => round(),
        p => p,
    };
    // The same work named again inside itself (a step that names its task as its caller did) is that work.
    if parent.as_ref().is_some_and(|p| {
        p.task == task && conversation.is_none_or(|c| p.conversation().as_deref() == Some(c))
    }) {
        return fut.await;
    }
    let unit = Unit::new(task, conversation.map(str::to_string), parent, true);
    *unit.kind.lock().unwrap() = kind;
    let out = WORK.scope(unit.clone(), fut).await;
    unit.close(Some(now_nanos()));
    out
}

/// Runs `fut`, a background loop or task, its model calls outside any named unit ([`within`]) grouped in rounds:
/// a round is one trace, named for the loop ([`crate::loads::caller`]), from its first call until the loop turns to
/// another scope or org ([`next_round`]), goes quiet for [`ROUND_QUIET`], or has run [`ROUND_LONGEST`].
///
/// `fut` is boxed: unboxed, this keeps it and also moves it into the round's scope, several times its size on top of
/// what wraps this ([`crate::log_org::spawn`] says what that did to a worker's stack).
pub fn rounds<F: std::future::Future>(fut: F) -> impl std::future::Future<Output = F::Output> {
    let fut = Box::pin(fut);
    async move {
        if !enabled() {
            return fut.await;
        }
        ROUND
            .scope(RefCell::new(None), async move {
                let out = fut.await;
                next_round();
                out
            })
            .await
    }
}

/// Ends this task's round, if one is open: the next call opens another. Called where a loop turns to another scope
/// or org ([`crate::log_org::set`]).
pub fn next_round() {
    if let Ok(Some(u)) = ROUND.try_with(|r| r.borrow_mut().take()) {
        u.close(None);
    }
}

/// `fut`, run in the unit this task's calls go to now: what a task spawned for this one's work carries along.
///
/// `fut` is boxed, as [`crate::running::carry`]'s is.
pub fn carry<F: std::future::Future>(fut: F) -> impl std::future::Future<Output = F::Output> {
    let fut = Box::pin(fut);
    let unit = if enabled() {
        WORK.try_with(Arc::clone)
            .ok()
            .or_else(|| ROUND.try_with(|r| r.borrow().clone()).ok().flatten())
    } else {
        None
    };
    async move {
        match unit {
            Some(u) => WORK.scope(u, fut).await,
            None => fut.await,
        }
    }
}

/// The unit a call made now belongs to: the named one it is in, else this loop's round (opened, or opened again
/// when the last one went quiet or ran too long), else none.
fn current_unit() -> Option<Arc<Unit>> {
    // A unit already ended (a request a spawned task outlived) takes no more calls: they go to the task's rounds.
    if let Ok(u) = WORK.try_with(Arc::clone)
        && !u.closed.load(Ordering::Relaxed)
    {
        return Some(u);
    }
    round()
}

/// This background loop's round, opened (or opened again) where none is open: none outside a loop ([`rounds`]).
fn round() -> Option<Arc<Unit>> {
    ROUND
        .try_with(|r| {
            let mut r = r.borrow_mut();
            let now = now_nanos();
            if let Some(u) = r.as_ref()
                && (u.closed.load(Ordering::Relaxed)
                    || now.saturating_sub(u.touched.load(Ordering::Relaxed))
                        > ROUND_QUIET.as_nanos() as u64
                    || now.saturating_sub(u.start) > ROUND_LONGEST.as_nanos() as u64
                    || *u.org.lock().unwrap() != crate::log_org::current())
            {
                r.take().unwrap().close(None);
            }
            r.get_or_insert_with(|| {
                let u = Unit::new(crate::loads::caller(), None, None, false);
                let mut open = OPEN_ROUNDS.lock().unwrap();
                open.retain(|w| w.strong_count() > 0);
                open.push(Arc::downgrade(&u));
                u
            })
            .clone()
        })
        .ok()
}

/// Rounds of the calls made outside any unit of work or loop's round, one open for each org and task at a time:
/// what work spawned with no context (a batch's sender, a writer's checks) still groups by.
/// An org (none for a server's own work) and a task.
type AmbientKey = (Option<String>, &'static str);
static AMBIENT: LazyLock<Mutex<std::collections::HashMap<AmbientKey, Arc<Unit>>>> =
    LazyLock::new(Default::default);

/// The open round for `task`'s calls made now, for this org, outside any unit or loop ([`AMBIENT`]): opened again
/// once the last one ended, went quiet or ran too long.
fn ambient(task: &'static str) -> Arc<Unit> {
    let key = (crate::log_org::current(), task);
    let now = now_nanos();
    let mut open = AMBIENT.lock().unwrap();
    if let Some(u) = open.get(&key)
        && (u.closed.load(Ordering::Relaxed)
            || now.saturating_sub(u.touched.load(Ordering::Relaxed))
                > ROUND_QUIET.as_nanos() as u64
            || now.saturating_sub(u.start) > ROUND_LONGEST.as_nanos() as u64)
    {
        open.remove(&key).unwrap().close(None);
    }
    open.retain(|_, u| !u.closed.load(Ordering::Relaxed));
    open.entry(key)
        .or_insert_with(|| {
            let u = Unit::new(task, None, None, false);
            let mut rounds = OPEN_ROUNDS.lock().unwrap();
            rounds.retain(|w| w.strong_count() > 0);
            rounds.push(Arc::downgrade(&u));
            u
        })
        .clone()
}

/// The rounds open in any task, so a quiet one is ended (its span sent) without waiting for its loop's next call.
static OPEN_ROUNDS: Mutex<Vec<std::sync::Weak<Unit>>> = Mutex::new(Vec::new());

/// Ends the rounds quiet for [`ROUND_QUIET`], or every open one with `all` (before the process exits).
fn end_quiet_rounds(all: bool) {
    let now = now_nanos();
    let ending: Vec<Arc<Unit>> = {
        let mut open = OPEN_ROUNDS.lock().unwrap();
        let mut ending = Vec::new();
        open.retain(|w| {
            let Some(u) = w.upgrade() else {
                return false;
            };
            if u.closed.load(Ordering::Relaxed) {
                return false;
            }
            let quiet = now.saturating_sub(u.touched.load(Ordering::Relaxed))
                > ROUND_QUIET.as_nanos() as u64;
            if all || quiet {
                ending.push(u);
                return false;
            }
            true
        });
        ending
    };
    for u in ending {
        u.close(None);
        if all {
            u.settle_now(true);
        }
    }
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
    end_quiet_rounds(true);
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
    /// The unit it was made in: its trace, and its parent span.
    unit: Option<Arc<Unit>>,
}

impl Call {
    /// A call of `operation` (`chat`, `text_completion`, ...) to `model` through `provider` (`openrouter`,
    /// `anthropic`, `aws.bedrock`, `ollama`, a CLI's name...).
    pub fn start(operation: &str, provider: &str, model: &str) -> Call {
        Call::start_as(crate::loads::caller(), operation, provider, model)
    }

    /// [`Call::start`], for `task`'s work where nothing it runs in names one: a call made outside any unit of work
    /// or loop's round goes to `task`'s round for its org ([`ambient`]), not to a trace of its own.
    pub fn start_as(task: &'static str, operation: &str, provider: &str, model: &str) -> Call {
        let Some(e) = EXPORT.as_ref() else {
            return Call(None);
        };
        let org = crate::log_org::current();
        if let Some(only) = &e.orgs
            && !org.as_ref().is_some_and(|o| only.iter().any(|x| x == o))
        {
            return Call(None);
        }
        let unit = current_unit().or_else(|| Some(ambient(task)));
        let mut attrs = Map::new();
        attrs.insert("gen_ai.operation.name".into(), json!(operation));
        attrs.insert("gen_ai.provider.name".into(), json!(provider));
        attrs.insert("gen_ai.request.model".into(), json!(model));
        if let Some(o) = &org {
            attrs.insert("memstore.org".into(), json!(o));
        }
        let caller = crate::loads::caller();
        let task = unit.as_ref().map_or(caller, |u| u.task);
        attrs.insert("memstore.task".into(), json!(task));
        attrs.insert("memstore.caller".into(), json!(caller));
        // The prompt it is made from; a call under none names its task as its prompt, with no version.
        match PROMPT.try_with(Clone::clone) {
            Ok(p) => {
                attrs.insert(PROMPT_NAME.into(), json!(p.name));
                attrs.insert(PROMPT_VERSION.into(), json!(p.version));
            }
            Err(_) => {
                attrs.insert(PROMPT_NAME.into(), json!(task));
            }
        }
        conversation_attrs(
            &mut attrs,
            unit.as_ref().and_then(|u| u.conversation()).as_deref(),
        );
        let start = now_nanos();
        if let Some(u) = &unit {
            let mut unit_org = u.org.lock().unwrap();
            if unit_org.is_none() {
                unit_org.clone_from(&org);
            }
            drop(unit_org);
            u.up(|a| {
                a.calls.fetch_add(1, Ordering::Relaxed);
                a.touched.fetch_max(start, Ordering::Relaxed);
            });
        }
        Call(Some(Box::new(Open {
            name: format!("{operation} {model}"),
            trace: unit.as_ref().map_or_else(random, |u| u.trace),
            unit,
            span: random(),
            start,
            began: Instant::now(),
            attrs,
            outcome: None,
        })))
    }

    /// Names the call as `task`'s (`memstore.task`) where no piece of work it is made in ([`within`]) names it.
    pub fn default_task(&mut self, task: &'static str) {
        if let Some(o) = &mut self.0
            && !o.unit.as_ref().is_some_and(|u| u.named)
        {
            o.attrs.insert("memstore.task".into(), json!(task));
            if !o.attrs.contains_key(PROMPT_VERSION) {
                o.attrs.insert(PROMPT_NAME.into(), json!(task));
            }
        }
    }

    /// Says the call is made from `prompt` ([`PROMPT_NAME`], [`PROMPT_VERSION`]), whatever prompt it runs under.
    pub fn made_from(&mut self, prompt: &Prompt) {
        if let Some(o) = &mut self.0 {
            o.attrs.insert(PROMPT_NAME.into(), json!(prompt.name));
            o.attrs.insert(PROMPT_VERSION.into(), json!(prompt.version));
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
        let mut span = json!({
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
        if let Some(u) = &o.unit {
            span["parentSpanId"] = json!(hex(&u.span));
            let failed = !matches!(o.outcome, Some(None));
            u.up(|a| {
                a.touched.fetch_max(end, Ordering::Relaxed);
                if failed {
                    a.failed.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        queue(e, span);
    }
}

/// Hands a finished span to the exporter, or drops it (counted) where the queue is full.
fn queue(e: &Export, span: Value) {
    let size = span.to_string().len();
    if QUEUED.fetch_add(size, Ordering::Relaxed) + size > QUEUE_BYTES
        || e.tx.try_send(Msg::Span(span, size)).is_err()
    {
        QUEUED.fetch_sub(size, Ordering::Relaxed);
        DROPPED.fetch_add(1, Ordering::Relaxed);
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
    let (tx, rx) = mpsc::channel(SETTINGS.queue);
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

/// Sends the queue's spans in batches until every sender is gone. An export that failed for a reason that passes
/// (see [`Settings`]) is sent again, unchanged, while the spans that came since wait behind it.
async fn export(
    endpoint: String,
    headers: Vec<(String, String)>,
    resource: Value,
    mut rx: mpsc::Receiver<Msg>,
) {
    let http = match reqwest::Client::builder().timeout(SETTINGS.timeout).build() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("traces: no HTTP client to export model calls with: {e}");
            return;
        }
    };
    let post = |spans: &[Value]| {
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
        async move {
            match req.send().await {
                // A partial success is not sent again (the OTLP spec says never to); what it rejected is counted.
                Ok(r) if r.status().is_success() => {
                    let v: Value = r.json().await.unwrap_or(Value::Null);
                    let p = &v["partialSuccess"];
                    match p["rejectedSpans"]
                        .as_u64()
                        .or_else(|| p["rejectedSpans"].as_str()?.parse().ok())
                    {
                        Some(n) if n > 0 => {
                            Sent::Partly(n, cut(p["errorMessage"].as_str().unwrap_or(""), 300))
                        }
                        _ => Sent::Done,
                    }
                }
                Ok(r) => {
                    let status = r.status();
                    let after = r
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
                        .map(Duration::from_secs);
                    let why = format!(
                        "{status}: {}",
                        cut(&r.text().await.unwrap_or_default(), 300)
                    );
                    // The codes the OTLP spec says to retry; it says never to retry any other.
                    match status.as_u16() {
                        408 | 429 | 502 | 503 | 504 => Sent::Again(why, after),
                        _ => Sent::Refused(why),
                    }
                }
                Err(e) => Sent::Again(causes(&e), None),
            }
        }
    };
    // What is waiting to go out, oldest first: the export being tried again (if one is) and the spans since.
    let (mut batch, mut bytes) = (Vec::<(Value, usize)>::new(), 0usize);
    // The export being tried again: how many spans at the head of `batch` it holds, when it first failed, the
    // wait the next failure grows from, and when it is sent next.
    let mut again: Option<Again> = None;
    let mut tick = tokio::time::interval(SETTINGS.every);
    loop {
        let next = again.as_ref().map(|a| a.at);
        let (due, done, last) = tokio::select! {
            m = rx.recv() => match m {
                Some(Msg::Span(s, size)) => {
                    bytes += size;
                    batch.push((s, size));
                    (batch.len() >= SETTINGS.batch || bytes >= BATCH_BYTES, None, false)
                }
                Some(Msg::Flush(done)) => (true, Some(done), false),
                None => (true, None, true),
            },
            _ = tick.tick() => {
                // Their spans reach the queue, and go out with the next batch.
                end_quiet_rounds(false);
                (true, None, false)
            }
            _ = async { tokio::time::sleep_until(next.unwrap()).await }, if next.is_some() => (true, None, false),
        };
        // Leaving (a flush, or every sender gone), the export being tried again goes now, once more, and each export
        // after it once.
        let leaving = done.is_some() || last;
        while due && !batch.is_empty() {
            let n = match &again {
                Some(a) if leaving || tokio::time::Instant::now() >= a.at => a.n,
                Some(_) => break,
                None => head(&batch),
            };
            let spans: Vec<Value> = batch[..n].iter().map(|(s, _)| s.clone()).collect();
            let gone = |batch: &mut Vec<(Value, usize)>, bytes: &mut usize| {
                let size: usize = batch.drain(..n).map(|(_, size)| size).sum();
                *bytes -= size;
                QUEUED.fetch_sub(size, Ordering::Relaxed);
            };
            let failed_at = again.as_ref().map_or_else(Instant::now, |a| a.since);
            match post(&spans).await {
                Sent::Done => {
                    again = None;
                    gone(&mut batch, &mut bytes);
                }
                Sent::Partly(rejected, why) => {
                    again = None;
                    gone(&mut batch, &mut bytes);
                    let dropped = DROPPED.fetch_add(rejected, Ordering::Relaxed) + rejected;
                    say_failed(
                        &format!("the receiver rejected {rejected} of {n} spans: {why}"),
                        dropped,
                    );
                }
                Sent::Again(why, after) if !leaving && failed_at.elapsed() < RETRY_FOR => {
                    let base = again
                        .as_ref()
                        .map_or(RETRY_FIRST, |a| a.base.mul_f64(RETRY_GROWS).min(RETRY_MOST));
                    // As the receiver asks; else the backoff, varied by up to half either way so senders that
                    // failed together don't come back together.
                    let wait = after.unwrap_or_else(|| base.mul_f64(0.5 + rand::random::<f64>()));
                    say_failed(
                        &format!("{why}; sending it again in {} s", wait.as_secs().max(1)),
                        DROPPED.load(Ordering::Relaxed),
                    );
                    again = Some(Again {
                        n,
                        since: failed_at,
                        base,
                        at: tokio::time::Instant::now() + wait,
                    });
                    break;
                }
                Sent::Again(why, _) | Sent::Refused(why) => {
                    again = None;
                    gone(&mut batch, &mut bytes);
                    let dropped = DROPPED.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
                    say_failed(&why, dropped);
                }
            }
        }
        if let Some(done) = done {
            let _ = done.send(());
        }
        if last {
            return;
        }
    }
}

/// An export being tried again.
struct Again {
    /// How many spans at the head of the batch it holds.
    n: usize,
    /// When it first failed.
    since: Instant,
    /// The wait before its next send, before jitter: what the next failure's grows from.
    base: Duration,
    /// When it is sent next.
    at: tokio::time::Instant,
}

/// What became of one send of an export.
enum Sent {
    Done,
    /// Taken, but for the spans it rejected (how many, and why): not sent again.
    Partly(u64, String),
    /// Failed for a reason that may pass (the receiver unreached, slow or busy), and when it said to try again.
    Again(String, Option<Duration>),
    /// Refused for a reason that won't pass: the spans are dropped.
    Refused(String),
}

/// How many of `batch`'s first spans make one export: at most `OTEL_BSP_MAX_EXPORT_BATCH_SIZE` spans and about
/// [`BATCH_BYTES`].
fn head(batch: &[(Value, usize)]) -> usize {
    let mut bytes = 0;
    batch
        .iter()
        .take(SETTINGS.batch)
        .take_while(|(_, size)| {
            bytes += size;
            bytes - size < BATCH_BYTES
        })
        .count()
}

/// An HTTP error and what caused it (a timeout, a refused connection...), which its own words leave out.
fn causes(e: &reqwest::Error) -> String {
    let mut out = e.to_string();
    let mut at: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(c) = at {
        out.push_str(": ");
        out.push_str(&c.to_string());
        at = c.source();
    }
    if e.is_timeout() {
        out.push_str(&format!(
            " (no answer in {} ms)",
            SETTINGS.timeout.as_millis()
        ));
    }
    out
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
