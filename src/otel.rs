//! OpenTelemetry traces in: `POST /v1/traces`, the OTLP/HTTP export any OpenTelemetry SDK, OpenRouter's Broadcast
//! (its "OpenTelemetry Collector" or webhook destination) and a Vercel trace drain send. An application's AI agent
//! at work becomes memory its readers can search.
//!
//! It takes an org's ingest key (`Authorization: Bearer msk_…`) and is held to everything `/ingest` holds a write to:
//! the key writes its own org's (or team's) memory, only sources its key may write, personal identifiers and
//! credentials redacted, the org's caps and limits. OTLP says nothing of who may read what it carries, so the sender
//! names the readers in a header, [`READERS`] (`group:support,user:amy@example.com`), as `/ingest` names them per
//! episode: at least one, never `*`. A batch with spans worth keeping and no readers is refused.
//!
//! What is read:
//!
//! - **The wire.** OTLP/HTTP in protobuf (`application/x-protobuf`) or JSON (`application/json`: hex ids, 64-bit
//!   integers as strings or numbers, lowerCamelCase or the protobuf's own field names), gzipped or not. Unknown
//!   fields are passed over. An export with no spans (OpenRouter's "test connection") is answered as a success.
//! - **The spans an AI agent made.** A span is kept when it carries an AI attribute in one of the dialects in use:
//!   OpenTelemetry's GenAI conventions (`gen_ai.*`: the current `gen_ai.input.messages` and the older
//!   `gen_ai.prompt` / `gen_ai.completion` OpenRouter sends), Vercel's AI SDK (`ai.*`) and OpenInference
//!   (`llm.*`, `openinference.span.kind`). Everything else a trace holds (HTTP handlers, database calls) is skipped,
//!   and a trace with no AI span is skipped whole.
//! - **Conversations.** A trace's spans are grouped with the other traces of its conversation, named by
//!   `gen_ai.conversation.id`, `session.id` or the AI SDK's runtime context (`ai.settings.context.sessionId`); a trace with none is a
//!   conversation of its own. Each conversation becomes one episode of type `agent_trace`
//!   ([`memstore_core::episode_types::agent_trace`]): its turns in time order (the system's instructions, what the
//!   user said, what the model answered, each tool call with its arguments and result), each said once however
//!   many model calls repeated it, with a line on the models, calls, tokens, cost, time and errors.
//!
//! Spans of one conversation arrive in many exports, out of order. Each export's spans of a conversation are a part of
//! it, never merged into an earlier part (two replicas, or two exports at once, would lose spans): document
//! `otel/<key>/<service>/<conversation>/<part>`, the part named by its spans' ids, so an exporter's retry is the same
//! part and replaces it, and one key never shadows what another key sent. The source is
//! `otel:<service>:<conversation>`. A model doesn't read traces (`agent_trace` uses none), and a conversation with no
//! words in it (an AI gateway's spans carry only the model, tokens and cost) isn't kept.

use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// Where OTLP/HTTP sends traces.
pub const PATH: &str = "/v1/traces";
/// The header that names who may read what a request sends: ACL entries, comma-separated.
pub const READERS: &str = "x-memstore-readers";
/// Most bytes a gzipped export may unpack to: what `/ingest` takes unzipped, and what the write budget charges it.
const MAX_UNZIPPED: usize = 8 << 20;
/// Longest turn kept, in characters: a tool's whole result is rarely what is searched for.
const MAX_TURN: usize = 4000;
/// Most turns kept of one conversation's part.
const MAX_TURNS: usize = 400;
/// Longest a source's or a document's name part may be before it is replaced by a digest of it.
const MAX_NAME: usize = 80;

/// What a request says about its body, read before the body is.
#[derive(Clone, Debug, Default)]
pub struct Meta {
    pub protobuf: bool,
    pub gzip: bool,
    pub readers: Vec<String>,
}

impl Meta {
    pub fn of(headers: &hyper::HeaderMap) -> Self {
        let get = |h: &str| {
            headers
                .get(h)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_ascii_lowercase()
        };
        let readers = headers
            .get(READERS)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(String::from)
            .collect();
        Meta {
            protobuf: get("content-type").contains("protobuf"),
            gzip: get("content-encoding").contains("gzip"),
            readers,
        }
    }
}

/// What an export came to: the `/ingest` body of its conversations (None when there is nothing to keep), and counts.
#[derive(Debug, Default)]
pub struct Built {
    pub ingest: Option<Vec<u8>>,
    pub spans: usize,
    pub kept: usize,
    pub conversations: usize,
    /// Its model and tool calls, each with the place of the conversation it is in among the body's episodes: the
    /// episode's id is the commit's to say.
    pub calls: Vec<(usize, crate::otel_calls::CallRow)>,
}

impl Built {
    /// OTLP's answer: success, with a warning naming what wasn't kept.
    pub fn reply(&self, meta: &Meta) -> hyper::Response<http_body_util::Full<bytes::Bytes>> {
        let skipped = self.spans - self.kept;
        let note = match (self.conversations, skipped) {
            (_, 0) => String::new(),
            (n, s) => format!(
                "kept {n} conversation{} ({} spans); {s} spans carried no AI attributes, or no words, and were skipped",
                if n == 1 { "" } else { "s" },
                self.kept
            ),
        };
        let (body, kind) = match meta.protobuf {
            true => {
                let r = pb::ExportTraceServiceResponse {
                    partial_success: (!note.is_empty()).then_some(pb::PartialSuccess {
                        rejected_spans: 0,
                        error_message: note,
                    }),
                };
                (prost::Message::encode_to_vec(&r), "application/x-protobuf")
            }
            false => {
                let v = match note.is_empty() {
                    true => json!({}),
                    false => json!({"partialSuccess": {"errorMessage": note}}),
                };
                (v.to_string().into_bytes(), "application/json")
            }
        };
        let mut r = hyper::Response::new(http_body_util::Full::new(bytes::Bytes::from(body)));
        r.headers_mut().insert(
            hyper::header::CONTENT_TYPE,
            hyper::header::HeaderValue::from_static(kind),
        );
        r
    }
}

/// An export's conversations as an `/ingest` body, its parts' documents under `otel/<namespace>/`: the key that sent
/// it. Errors are the sender's: a body that doesn't decode, or spans to keep and no readers.
pub fn build(raw: &[u8], meta: &Meta, namespace: &str) -> Result<Built> {
    let raw = unzip(raw, meta.gzip)?;
    let spans = match raw.iter().all(u8::is_ascii_whitespace) {
        true => vec![],
        false if meta.protobuf => from_protobuf(&raw)?,
        false => from_json(&raw)?,
    };
    let mut built = Built {
        spans: spans.len(),
        ..Built::default()
    };
    let mut by_trace: BTreeMap<String, Vec<Span>> = BTreeMap::new();
    for s in spans {
        by_trace.entry(s.trace.clone()).or_default().push(s);
    }
    // Each trace with an AI span, its AI spans alone, under its conversation.
    let mut convs: BTreeMap<(String, String), Vec<Span>> = BTreeMap::new();
    for (trace, spans) in by_trace {
        let conv = spans
            .iter()
            .find_map(|s| CONVERSATION.iter().find_map(|k| text(s.attrs.get(*k))))
            .unwrap_or(trace);
        let ai: Vec<Span> = spans.into_iter().filter(Span::is_ai).collect();
        if let Some(first) = ai.first() {
            let service = first.service.clone();
            convs.entry((service, conv)).or_default().extend(ai);
        }
    }
    let mut episodes = Vec::new();
    for ((service, conv), mut spans) in convs {
        spans.sort_by_key(|s| (s.start, s.end));
        let Some(body) = render(&service, &spans) else {
            continue;
        };
        built.kept += spans.len();
        built.conversations += 1;
        let mut ids: Vec<&str> = spans.iter().map(|s| s.id.as_str()).collect();
        ids.sort_unstable();
        let part = &digest(&ids.join(","))[..16];
        let (service, conv) = (name(&service), name(&conv));
        for s in spans.iter().filter(|s| s.is_call() || s.is_tool()) {
            built.calls.push((episodes.len(), s.call(&service, &conv)));
        }
        let start = spans.iter().map(|s| s.start).filter(|t| *t > 0).min();
        episodes.push(json!({
            "source": format!("otel:{service}:{conv}"),
            "document": format!("otel/{}/{service}/{conv}/{part}", name(namespace)),
            "body": body,
            // Microseconds; a span with no time is dated now.
            "occurred_at": start.map_or_else(crate::now_micros, |t| (t / 1000) as i64),
            "acl": meta.readers,
        }));
    }
    if !episodes.is_empty() {
        if meta.readers.is_empty() {
            bail!(
                "name who may read these traces in the {READERS} header (group:<id>, user:<id> or role:<name>, \
                 comma-separated): OTLP carries no readers"
            );
        }
        built.ingest = Some(json!({"episodes": episodes}).to_string().into_bytes());
    }
    Ok(built)
}

fn unzip(raw: &[u8], gzip: bool) -> Result<Vec<u8>> {
    if !gzip {
        return Ok(raw.to_vec());
    }
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(raw)
        .take(MAX_UNZIPPED as u64 + 1)
        .read_to_end(&mut out)
        .context("body is not gzip")?;
    if out.len() > MAX_UNZIPPED {
        bail!("body unpacks to more than {} MB", MAX_UNZIPPED >> 20);
    }
    Ok(out)
}

/// Attributes naming a conversation, in the order they are trusted.
const CONVERSATION: [&str; 7] = [
    "gen_ai.conversation.id",
    "session.id",
    "ai.settings.context.conversationId",
    "ai.settings.context.sessionId",
    "ai.telemetry.metadata.conversationId",
    "ai.telemetry.metadata.sessionId",
    "session_id",
];

/// Where each dialect says a call's tokens and cost.
const INPUT_TOKENS: [&str; 5] = [
    "gen_ai.usage.input_tokens",
    "gen_ai.usage.prompt_tokens",
    "ai.usage.promptTokens",
    "ai.usage.inputTokens",
    "llm.token_count.prompt",
];
const OUTPUT_TOKENS: [&str; 5] = [
    "gen_ai.usage.output_tokens",
    "gen_ai.usage.completion_tokens",
    "ai.usage.completionTokens",
    "ai.usage.outputTokens",
    "llm.token_count.completion",
];
const TOTAL_TOKENS: [&str; 3] = [
    "gen_ai.usage.total_tokens",
    "ai.usage.totalTokens",
    "llm.token_count.total",
];
const COST: [&str; 3] = [
    "gen_ai.usage.total_cost",
    "gen_ai.usage.cost",
    "llm.cost.total",
];

/// One span, in any of the wire forms.
#[derive(Clone, Debug, Default)]
struct Span {
    trace: String,
    id: String,
    name: String,
    start: u64,
    end: u64,
    attrs: Map<String, Value>,
    error: Option<String>,
    service: String,
}

impl Span {
    fn attr(&self, k: &str) -> Option<String> {
        text(self.attrs.get(k))
    }
    fn op(&self) -> String {
        self.attr("gen_ai.operation.name").unwrap_or_default()
    }
    fn kind(&self) -> String {
        self.attr("openinference.span.kind")
            .unwrap_or_default()
            .to_ascii_uppercase()
    }
    /// It carries an attribute of one of the AI dialects.
    fn is_ai(&self) -> bool {
        self.attrs.keys().any(|k| {
            k.starts_with("gen_ai.")
                || k.starts_with("ai.")
                || k.starts_with("llm.")
                || k == "openinference.span.kind"
        })
    }
    /// A call to a model: what tokens and cost are counted on (an AI SDK's outer span, which repeats its calls'
    /// usage, is not one).
    fn is_call(&self) -> bool {
        let op = self.op();
        matches!(
            op.as_str(),
            "chat" | "text_completion" | "generate_content" | "completion"
        ) || self.kind() == "LLM"
            || self.name.ends_with(".doGenerate")
            || self.name.ends_with(".doStream")
            || (op.is_empty()
                && !self.name.starts_with("ai.")
                && (self.attrs.contains_key("gen_ai.prompt")
                    || self.attrs.contains_key("gen_ai.completion")
                    || self.attrs.contains_key("gen_ai.usage.input_tokens")))
    }
    /// Its tokens in and out: where only a total is said, it counts as in.
    fn tokens_in_out(&self) -> (f64, f64) {
        let (i, o) = (self.number(&INPUT_TOKENS), self.number(&OUTPUT_TOKENS));
        match i + o {
            0.0 => (self.number(&TOTAL_TOKENS), 0.0),
            _ => (i, o),
        }
    }
    fn tokens(&self) -> f64 {
        let (i, o) = self.tokens_in_out();
        i + o
    }
    fn tool(&self) -> String {
        ["gen_ai.tool.name", "ai.toolCall.name", "tool.name"]
            .iter()
            .find_map(|k| self.attr(k))
            .unwrap_or_else(|| self.name.trim_start_matches("execute_tool ").to_string())
    }
    /// Its row of numbers ([`crate::otel_calls`]), in the conversation `conv` of `service` (names as stored).
    fn call(&self, service: &str, conv: &str) -> crate::otel_calls::CallRow {
        let (input, output) = self.tokens_in_out();
        let tool = self.is_tool() && !self.is_call();
        crate::otel_calls::CallRow {
            call_id: format!("{}:{}", self.trace, self.id),
            episode: String::new(),
            service: service.to_string(),
            conversation: conv.to_string(),
            kind: if tool { "tool" } else { "model" }.to_string(),
            name: first(
                &match tool {
                    true => self.tool(),
                    false => self.model().unwrap_or_default(),
                },
                MAX_NAME,
            ),
            input_tokens: input as i64,
            output_tokens: output as i64,
            cost: self.number(&COST),
            started_at: (self.start / 1000) as i64,
            duration_ms: (self.end.saturating_sub(self.start) / 1_000_000) as i64,
            error: self.error.is_some(),
        }
    }
    fn is_tool(&self) -> bool {
        self.op() == "execute_tool" || self.name == "ai.toolCall" || self.kind() == "TOOL"
    }
    fn model(&self) -> Option<String> {
        [
            "gen_ai.response.model",
            "gen_ai.request.model",
            "ai.response.model",
            "ai.model.id",
            "llm.model_name",
        ]
        .iter()
        .find_map(|k| self.attr(k))
    }
    fn number(&self, keys: &[&str]) -> f64 {
        keys.iter()
            .find_map(|k| match self.attrs.get(*k)? {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.parse().ok(),
                _ => None,
            })
            .unwrap_or(0.0)
    }
}

/// A conversation's spans as the body of an `agent_trace` episode; None when they hold no words.
fn render(service: &str, spans: &[Span]) -> Option<String> {
    let mut turns: Vec<(u64, String, String)> = Vec::new();
    let mut said: HashSet<String> = HashSet::new();
    let mut say = |at: u64, who: String, text: String, turns: &mut Vec<(u64, String, String)>| {
        let text = text.trim().to_string();
        if text.is_empty() || !said.insert(format!("{who}\u{0}{text}")) {
            return;
        }
        turns.push((at, who, clip(&text)));
    };
    // Where the model calls are spans of their own, their messages are the conversation: an agent's root span (the
    // AI SDK's `invoke_agent`, its legacy `ai.generateText`) repeats them, its output all its calls' at once. Where
    // the tools ran in spans of their own, those are each call and its result: the messages that carry them again
    // (an assistant's tool call, the tool's message in the next call's input) are left out.
    let has_calls = spans.iter().any(Span::is_call);
    let has_tools = spans.iter().any(Span::is_tool);
    let tool_part = |who: &str, text: &str| {
        has_tools
            && (who == "Tool"
                || (who == "Assistant"
                    && text
                        .lines()
                        .all(|l| l.starts_with("calls ") || l.starts_with("returned "))))
    };
    let (mut calls, mut tools, mut tokens, mut cost) = (0usize, 0usize, 0f64, 0f64);
    let mut models: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for s in spans {
        if s.is_call() {
            calls += 1;
            tokens += s.tokens();
            cost += s.number(&COST);
        }
        if let Some(m) = s.model()
            && !models.contains(&m)
        {
            models.push(m);
        }
        if let Some(e) = &s.error
            && errors.len() < 3
        {
            errors.push(format!("{}: {}", s.name, first(e, 200)));
        }
        if s.is_tool() {
            tools += 1;
            let tool = s.tool();
            let args = [
                "gen_ai.tool.call.arguments",
                "ai.toolCall.args",
                "input.value",
            ]
            .iter()
            .find_map(|k| s.attr(k));
            let result = [
                "gen_ai.tool.call.result",
                "ai.toolCall.result",
                "output.value",
            ]
            .iter()
            .find_map(|k| s.attr(k));
            let mut t = String::new();
            if let Some(a) = args {
                t.push_str(&format!("called with {a}"));
            }
            if let Some(r) = result {
                t.push_str(&format!(
                    "{}returned {r}",
                    if t.is_empty() { "" } else { "; " }
                ));
            }
            if let Some(e) = &s.error {
                t.push_str(&format!(
                    "{}failed: {e}",
                    if t.is_empty() { "" } else { "; " }
                ));
            }
            say(s.start, format!("Tool {}", first(&tool, 60)), t, &mut turns);
            continue;
        }
        if has_calls && !s.is_call() {
            continue;
        }
        for (who, text) in inputs(s) {
            if !tool_part(&who, &text) {
                say(s.start, who, text, &mut turns);
            }
        }
        for (who, text) in outputs(s) {
            if !tool_part(&who, &text) {
                say(s.end, who, text, &mut turns);
            }
        }
    }
    if turns.is_empty() {
        return None;
    }
    turns.sort_by_key(|t| t.0);
    turns.truncate(MAX_TURNS);
    let title = turns
        .iter()
        .find(|t| t.1 == "User")
        .map(|t| first(&t.2, 80))
        .unwrap_or_else(|| first(&spans[0].name, 80));
    let start = spans.iter().map(|s| s.start).filter(|t| *t > 0).min();
    let end = spans.iter().map(|s| s.end).max().unwrap_or(0);
    let mut about = format!("Agent trace from {service}");
    if let Some(t) = start {
        about.push_str(&format!(", {}", when(t, "%Y-%m-%d")));
    }
    about.push('.');
    if !models.is_empty() {
        about.push_str(&format!(" Model {}.", models.join(", ")));
    }
    let plural = |n: usize, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    about.push_str(&format!(
        " {}, {}",
        plural(calls, "model call"),
        plural(tools, "tool call")
    ));
    if tokens > 0.0 {
        about.push_str(&format!(", {tokens:.0} tokens"));
    }
    if cost > 0.0 {
        about.push_str(&format!(", ${cost:.4}"));
    }
    if let Some(t) = start
        && end > t
    {
        about.push_str(&format!(", {:.1} s", (end - t) as f64 / 1e9));
    }
    about.push('.');
    if !errors.is_empty() {
        about.push_str(&format!(" Errors: {}.", errors.join("; ")));
    }
    let mut body = format!("# {title}\n\n{about}\n");
    for (at, who, text) in turns {
        let at = match at {
            0 => String::new(),
            t => format!(" ({})", when(t, "%H:%M:%S UTC")),
        };
        body.push_str(&format!("\n**{who}**{at}: {text}\n"));
    }
    Some(body)
}

/// What a model call was given: its system instructions and the messages it was sent, in each dialect.
fn inputs(s: &Span) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(v) = s.attrs.get("gen_ai.system_instructions") {
        out.extend(parts(v).map(|t| ("System".to_string(), t)));
    }
    for k in ["gen_ai.input.messages", "ai.prompt.messages"] {
        if let Some(v) = s.attrs.get(k) {
            out.extend(messages(v, "User"));
        }
    }
    if let Some(v) = s.attrs.get("ai.prompt") {
        let v = parsed(v);
        if let Some(t) = text(v.get("system")) {
            out.push(("System".into(), t));
        }
        if let Some(m) = v.get("messages") {
            out.extend(messages(m, "User"));
        }
        if let Some(t) = text(v.get("prompt")) {
            out.push(("User".into(), t));
        }
    }
    for k in ["gen_ai.prompt", "span.input"] {
        if let Some(v) = s.attrs.get(k) {
            out.extend(messages(v, "User"));
        }
    }
    out.extend(indexed(s, "gen_ai.prompt.", ".role", ".content", "User"));
    out.extend(indexed(
        s,
        "llm.input_messages.",
        ".message.role",
        ".message.content",
        "User",
    ));
    if out.is_empty()
        && s.kind() == "LLM"
        && let Some(v) = s.attrs.get("input.value")
    {
        let p = parsed(v);
        match p.get("messages") {
            Some(m) => out.extend(messages(m, "User")),
            None => out.extend(messages(v, "User")),
        }
    }
    out
}

/// What a model call answered, in each dialect.
fn outputs(s: &Span) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for k in ["gen_ai.output.messages", "gen_ai.completion", "span.output"] {
        if let Some(v) = s.attrs.get(k) {
            out.extend(messages(v, "Assistant"));
        }
    }
    out.extend(indexed(
        s,
        "gen_ai.completion.",
        ".role",
        ".content",
        "Assistant",
    ));
    out.extend(indexed(
        s,
        "llm.output_messages.",
        ".message.role",
        ".message.content",
        "Assistant",
    ));
    if let Some(t) = s.attr("ai.response.text") {
        out.push(("Assistant".into(), t));
    }
    if let Some(Value::Array(calls)) = s.attrs.get("ai.response.toolCalls").map(parsed) {
        for c in calls {
            let name = text(c.get("toolName")).unwrap_or_default();
            let args = c
                .get("args")
                .or(c.get("input"))
                .map(compact)
                .unwrap_or_default();
            out.push(("Assistant".into(), format!("calls {name} with {args}")));
        }
    }
    if out.is_empty()
        && s.kind() == "LLM"
        && let Some(t) = s.attr("output.value")
    {
        out.push(("Assistant".into(), t));
    }
    out
}

/// Messages a value holds: a list (or the JSON of one) of `{role, content | parts}`, else plain text said by `who`.
fn messages(v: &Value, who: &str) -> Vec<(String, String)> {
    let v = parsed(v);
    let list = match &v {
        Value::Array(a) => a.clone(),
        Value::Object(o) if o.contains_key("role") => vec![v.clone()],
        Value::Object(o) if o.contains_key("messages") => match o.get("messages") {
            Some(Value::Array(a)) => a.clone(),
            _ => vec![],
        },
        _ => {
            return text(Some(&v))
                .map(|t| vec![(who.to_string(), t)])
                .unwrap_or_default();
        }
    };
    list.iter()
        .filter_map(|m| {
            let role = role(&text(m.get("role")).unwrap_or_else(|| who.to_string()));
            let body = m
                .get("parts")
                .or(m.get("content"))
                .map(|c| parts(c).collect::<Vec<_>>().join("\n"))
                .or_else(|| text(m.get("text")))?;
            Some((role, body))
        })
        .collect()
}

/// The text of a message's content: a string, or its parts (text, a tool call, a tool's response).
fn parts(v: &Value) -> impl Iterator<Item = String> {
    let v = parsed(v);
    let list = match v {
        Value::Array(a) => a,
        other => vec![other],
    };
    list.into_iter().filter_map(|p| match &p {
        Value::String(s) => Some(s.clone()),
        Value::Object(o) => {
            let kind = o.get("type").and_then(Value::as_str).unwrap_or("text");
            match kind {
                "tool_call" | "tool-call" => Some(format!(
                    "calls {} with {}",
                    text(o.get("name").or(o.get("toolName"))).unwrap_or_default(),
                    o.get("arguments")
                        .or(o.get("args"))
                        .or(o.get("input"))
                        .map(compact)
                        .unwrap_or_default()
                )),
                "tool_call_response" | "tool-result" => o
                    .get("response")
                    .or(o.get("result"))
                    .or(o.get("output"))
                    .map(|r| format!("returned {}", compact(r))),
                _ => text(o.get("content").or(o.get("text"))),
            }
        }
        _ => None,
    })
}

/// Messages under flattened attributes (`gen_ai.prompt.0.role`, `gen_ai.prompt.0.content`, …).
fn indexed(
    s: &Span,
    prefix: &str,
    role_k: &str,
    content_k: &str,
    who: &str,
) -> Vec<(String, String)> {
    let mut by: BTreeMap<usize, (Option<String>, Option<String>)> = BTreeMap::new();
    for (k, v) in &s.attrs {
        let Some(rest) = k.strip_prefix(prefix) else {
            continue;
        };
        let Some((i, field)) = rest.split_once('.') else {
            continue;
        };
        let Ok(i) = i.parse::<usize>() else {
            continue;
        };
        let field = format!(".{field}");
        let e = by.entry(i).or_default();
        if field == role_k {
            e.0 = text(Some(v));
        } else if field == content_k {
            e.1 = text(Some(v));
        }
    }
    by.into_values()
        .filter_map(|(r, c)| Some((role(&r.unwrap_or_else(|| who.to_string())), c?)))
        .collect()
}

fn role(r: &str) -> String {
    match r.to_ascii_lowercase().as_str() {
        "user" | "human" => "User".into(),
        "assistant" | "model" | "ai" => "Assistant".into(),
        "system" | "developer" => "System".into(),
        "tool" | "function" => "Tool".into(),
        _ => first(r, 30),
    }
}

/// A value that holds JSON in a string, parsed; anything else as it is.
fn parsed(v: &Value) -> Value {
    match v {
        Value::String(s) if s.trim_start().starts_with(['[', '{']) => {
            serde_json::from_str(s).unwrap_or_else(|_| v.clone())
        }
        _ => v.clone(),
    }
}

/// A scalar as text; None for an empty one, an object or a list.
fn text(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn compact(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn first(s: &str, n: usize) -> String {
    let line = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    match line.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_string(),
    }
}

fn clip(s: &str) -> String {
    match s.char_indices().nth(MAX_TURN) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

fn when(ns: u64, fmt: &str) -> String {
    chrono::DateTime::from_timestamp_nanos(ns as i64)
        .format(fmt)
        .to_string()
}

fn digest(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A sender's name for a service, conversation or key, as a source or document may hold it: letters, digits, `.`,
/// `_` and `-`, else a digest of it.
fn name(s: &str) -> String {
    let ok = !s.is_empty()
        && s.len() <= MAX_NAME
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    match ok {
        true => s.to_string(),
        false => digest(s)[..16].to_string(),
    }
}

// The wire: OTLP JSON.

fn from_json(raw: &[u8]) -> Result<Vec<Span>> {
    let v: Value = serde_json::from_slice(raw)
        .context("body is neither OTLP JSON nor, by its content type, protobuf")?;
    let mut out = Vec::new();
    for r in list(&v, &["resourceSpans", "resource_spans"]) {
        let res = attrs(&list(field(r, &["resource"]), &["attributes"]));
        let service = text(res.get("service.name")).unwrap_or_else(|| "app".into());
        for ss in list(r, &["scopeSpans", "scope_spans"]) {
            for s in list(ss, &["spans"]) {
                let status = field(s, &["status"]);
                let error =
                    (matches!(field(status, &["code"]), Value::Number(n) if n.as_i64() == Some(2))
                        || field(status, &["code"]).as_str() == Some("STATUS_CODE_ERROR"))
                    .then(|| {
                        text(Some(field(status, &["message"]))).unwrap_or_else(|| "error".into())
                    });
                out.push(Span {
                    trace: id(field(s, &["traceId", "trace_id"])),
                    id: id(field(s, &["spanId", "span_id"])),
                    name: text(Some(field(s, &["name"]))).unwrap_or_default(),
                    start: nanos(field(s, &["startTimeUnixNano", "start_time_unix_nano"])),
                    end: nanos(field(s, &["endTimeUnixNano", "end_time_unix_nano"])),
                    attrs: attrs(&list(s, &["attributes"])),
                    error,
                    service: service.clone(),
                });
            }
        }
    }
    Ok(out)
}

static NULL: Value = Value::Null;

fn field<'a>(v: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter().find_map(|k| v.get(*k)).unwrap_or(&NULL)
}

fn list<'a>(v: &'a Value, keys: &[&str]) -> Vec<&'a Value> {
    field(v, keys)
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn id(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_ascii_lowercase()
}

fn nanos(v: &Value) -> u64 {
    match v {
        Value::String(s) => s.parse().unwrap_or(0),
        Value::Number(n) => n.as_u64().unwrap_or(0),
        _ => 0,
    }
}

fn attrs(kvs: &[&Value]) -> Map<String, Value> {
    kvs.iter()
        .filter_map(|kv| {
            Some((
                kv.get("key")?.as_str()?.to_string(),
                any(field(kv, &["value"])),
            ))
        })
        .collect()
}

fn any(v: &Value) -> Value {
    let get = |k: &[&str]| keys_of(v, k);
    if let Some(s) = get(&["stringValue", "string_value"]) {
        return s.clone();
    }
    if let Some(b) = get(&["boolValue", "bool_value"]) {
        return b.clone();
    }
    if let Some(i) = get(&["intValue", "int_value"]) {
        return match i {
            Value::String(s) => s
                .parse::<i64>()
                .map(Value::from)
                .unwrap_or_else(|_| i.clone()),
            _ => i.clone(),
        };
    }
    if let Some(d) = get(&["doubleValue", "double_value"]) {
        return d.clone();
    }
    if let Some(a) = get(&["arrayValue", "array_value"]) {
        return Value::Array(list(a, &["values"]).into_iter().map(any).collect());
    }
    if let Some(kv) = get(&["kvlistValue", "kvlist_value"]) {
        return Value::Object(attrs(&list(kv, &["values"])));
    }
    if let Some(b) = get(&["bytesValue", "bytes_value"]) {
        return b.clone();
    }
    Value::Null
}

fn keys_of<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| v.get(*k))
}

// The wire: OTLP protobuf. Only the fields read are declared; prost passes over the rest.

fn from_protobuf(raw: &[u8]) -> Result<Vec<Span>> {
    let req: pb::ExportTraceServiceRequest =
        prost::Message::decode(raw).context("body is not an OTLP protobuf export")?;
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let mut out = Vec::new();
    for r in req.resource_spans {
        let res = pb_attrs(r.resource.map(|r| r.attributes).unwrap_or_default());
        let service = text(res.get("service.name")).unwrap_or_else(|| "app".into());
        for ss in r.scope_spans {
            for s in ss.spans {
                let error = s.status.as_ref().filter(|st| st.code == 2).map(|st| {
                    match st.message.is_empty() {
                        true => "error".to_string(),
                        false => st.message.clone(),
                    }
                });
                out.push(Span {
                    trace: hex(&s.trace_id),
                    id: hex(&s.span_id),
                    name: s.name,
                    start: s.start_time_unix_nano,
                    end: s.end_time_unix_nano,
                    attrs: pb_attrs(s.attributes),
                    error,
                    service: service.clone(),
                });
            }
        }
    }
    Ok(out)
}

fn pb_attrs(kvs: Vec<pb::KeyValue>) -> Map<String, Value> {
    kvs.into_iter()
        .map(|kv| (kv.key, kv.value.map(pb_any).unwrap_or(Value::Null)))
        .collect()
}

fn pb_any(v: pb::AnyValue) -> Value {
    use pb::any_value::Value as V;
    match v.value {
        Some(V::StringValue(s)) => Value::String(s),
        Some(V::BoolValue(b)) => Value::Bool(b),
        Some(V::IntValue(i)) => Value::from(i),
        Some(V::DoubleValue(d)) => {
            serde_json::Number::from_f64(d).map_or(Value::Null, Value::Number)
        }
        Some(V::ArrayValue(a)) => Value::Array(a.values.into_iter().map(pb_any).collect()),
        Some(V::KvlistValue(kv)) => Value::Object(pb_attrs(kv.values)),
        Some(V::BytesValue(b)) => Value::String(b.iter().map(|x| format!("{x:02x}")).collect()),
        None => Value::Null,
    }
}

/// The OTLP trace messages this server reads, by their field numbers in opentelemetry-proto.
mod pb {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ExportTraceServiceRequest {
        #[prost(message, repeated, tag = "1")]
        pub resource_spans: Vec<ResourceSpans>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ExportTraceServiceResponse {
        #[prost(message, optional, tag = "1")]
        pub partial_success: Option<PartialSuccess>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct PartialSuccess {
        #[prost(int64, tag = "1")]
        pub rejected_spans: i64,
        #[prost(string, tag = "2")]
        pub error_message: String,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ResourceSpans {
        #[prost(message, optional, tag = "1")]
        pub resource: Option<Resource>,
        #[prost(message, repeated, tag = "2")]
        pub scope_spans: Vec<ScopeSpans>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Resource {
        #[prost(message, repeated, tag = "1")]
        pub attributes: Vec<KeyValue>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ScopeSpans {
        #[prost(message, repeated, tag = "2")]
        pub spans: Vec<Span>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Span {
        #[prost(bytes = "vec", tag = "1")]
        pub trace_id: Vec<u8>,
        #[prost(bytes = "vec", tag = "2")]
        pub span_id: Vec<u8>,
        #[prost(string, tag = "5")]
        pub name: String,
        #[prost(fixed64, tag = "7")]
        pub start_time_unix_nano: u64,
        #[prost(fixed64, tag = "8")]
        pub end_time_unix_nano: u64,
        #[prost(message, repeated, tag = "9")]
        pub attributes: Vec<KeyValue>,
        #[prost(message, optional, tag = "15")]
        pub status: Option<Status>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Status {
        #[prost(string, tag = "2")]
        pub message: String,
        #[prost(int32, tag = "3")]
        pub code: i32,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct KeyValue {
        #[prost(string, tag = "1")]
        pub key: String,
        #[prost(message, optional, tag = "2")]
        pub value: Option<AnyValue>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct AnyValue {
        #[prost(oneof = "any_value::Value", tags = "1, 2, 3, 4, 5, 6, 7")]
        pub value: Option<any_value::Value>,
    }
    pub mod any_value {
        // OTLP's own names for its value kinds.
        #[allow(clippy::enum_variant_names)]
        #[derive(Clone, PartialEq, prost::Oneof)]
        pub enum Value {
            #[prost(string, tag = "1")]
            StringValue(String),
            #[prost(bool, tag = "2")]
            BoolValue(bool),
            #[prost(int64, tag = "3")]
            IntValue(i64),
            #[prost(double, tag = "4")]
            DoubleValue(f64),
            #[prost(message, tag = "5")]
            ArrayValue(super::ArrayValue),
            #[prost(message, tag = "6")]
            KvlistValue(super::KeyValueList),
            #[prost(bytes = "vec", tag = "7")]
            BytesValue(Vec<u8>),
        }
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ArrayValue {
        #[prost(message, repeated, tag = "1")]
        pub values: Vec<AnyValue>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct KeyValueList {
        #[prost(message, repeated, tag = "1")]
        pub values: Vec<KeyValue>,
    }
}

/// Most conversations an insights answer lists.
const MAX_LISTED: usize = 50;

/// `/browse {op: "otel_calls"}`: what an application's agents cost and how they behaved, from the numbers of the
/// traces it sent ([`crate::otel_calls`]) that `who` may read, those of a trace they can't read left out as if never
/// sent. Over the last `days` (default 30, at most 365), of one `service` when named: totals; the costliest
/// conversations; per model its calls, tokens, reported cost, latency (p50, p95) and failures; per tool its calls,
/// failures and latency.
pub async fn insights(
    store: &crate::Store,
    scope: &crate::Scope,
    who: &crate::Principal,
    req: &Value,
) -> Result<Value> {
    let bad = |m: &str| crate::browse::bad(m.to_string());
    let days = match &req["days"] {
        Value::Null => 30,
        v => v
            .as_u64()
            .filter(|d| (1..=365).contains(d))
            .ok_or_else(|| bad("days is a whole number of days, 1 to 365"))?,
    };
    let service = match &req["service"] {
        Value::Null => None,
        v => Some(
            v.as_str()
                .filter(|s| !s.is_empty() && s.len() <= MAX_NAME)
                .ok_or_else(|| bad("service is a service's name"))?,
        ),
    };
    let since = crate::now_micros() - days as i64 * 86_400_000_000;
    let vis = store.visibility(scope, crate::MAIN).await?;
    let calls: Vec<crate::otel_calls::CallRow> = store
        .otel_calls(scope)
        .await?
        .into_iter()
        .filter(|c| c.started_at >= since && service.is_none_or(|s| c.service == s))
        .filter(|c| vis.can_see_episode(&c.episode, who))
        .collect();
    Ok(summarize(&calls, days))
}

/// [`insights`]' answer, from the calls the reader may read.
fn summarize(calls: &[crate::otel_calls::CallRow], days: u64) -> Value {
    #[derive(Default)]
    struct Sum {
        calls: u64,
        tool_calls: u64,
        input: i64,
        output: i64,
        cost: f64,
        errors: u64,
        first: i64,
        last_end: i64,
        episode: String,
        ms: Vec<i64>,
    }
    impl Sum {
        fn add(&mut self, c: &crate::otel_calls::CallRow) {
            match c.kind.as_str() {
                "tool" => self.tool_calls += 1,
                _ => self.calls += 1,
            }
            self.input += c.input_tokens;
            self.output += c.output_tokens;
            self.cost += c.cost;
            self.errors += c.error as u64;
            if self.first == 0 || c.started_at < self.first {
                self.first = c.started_at;
            }
            self.last_end = self.last_end.max(c.started_at + c.duration_ms * 1000);
            self.episode = c.episode.clone();
            self.ms.push(c.duration_ms);
        }
        fn pct(&mut self, p: f64) -> i64 {
            self.ms.sort_unstable();
            match self.ms.len() {
                0 => 0,
                n => self.ms[((n - 1) as f64 * p).round() as usize],
            }
        }
    }
    let round = |c: f64| (c * 1e6).round() / 1e6;
    let mut total = Sum::default();
    let mut convs: BTreeMap<(&str, &str), Sum> = BTreeMap::new();
    let mut models: BTreeMap<&str, Sum> = BTreeMap::new();
    let mut tools: BTreeMap<&str, Sum> = BTreeMap::new();
    for c in calls {
        total.add(c);
        convs
            .entry((&c.service, &c.conversation))
            .or_default()
            .add(c);
        match c.kind.as_str() {
            "tool" => tools.entry(&c.name).or_default().add(c),
            _ => models.entry(&c.name).or_default().add(c),
        }
    }
    let conversations = convs.len();
    let mut convs: Vec<((&str, &str), Sum)> = convs.into_iter().collect();
    convs.sort_by(|a, b| {
        b.1.cost
            .total_cmp(&a.1.cost)
            .then(b.1.last_end.cmp(&a.1.last_end))
    });
    let listed: Vec<Value> = convs
        .into_iter()
        .take(MAX_LISTED)
        .map(|((service, conversation), s)| {
            json!({
                "service": service,
                "conversation": conversation,
                // Its newest part, for `get_episode`.
                "episode": s.episode,
                "started_at": when(s.first.max(0) as u64 * 1000, "%Y-%m-%dT%H:%M:%SZ"),
                "seconds": ((s.last_end - s.first).max(0) as f64 / 1e6 * 10.0).round() / 10.0,
                "model_calls": s.calls,
                "tool_calls": s.tool_calls,
                "tokens": s.input + s.output,
                "cost": round(s.cost),
                "errors": s.errors,
            })
        })
        .collect();
    let mut models: Vec<Value> = models
        .into_iter()
        .map(|(name, mut s)| {
            json!({
                "model": name,
                "calls": s.calls,
                "input_tokens": s.input,
                "output_tokens": s.output,
                "cost": round(s.cost),
                "p50_ms": s.pct(0.5),
                "p95_ms": s.pct(0.95),
                "errors": s.errors,
            })
        })
        .collect();
    models.sort_by(|a, b| b["calls"].as_u64().cmp(&a["calls"].as_u64()));
    let mut tools: Vec<Value> = tools
        .into_iter()
        .map(|(name, mut s)| {
            json!({
                "tool": name,
                "calls": s.tool_calls,
                "errors": s.errors,
                "p50_ms": s.pct(0.5),
                "p95_ms": s.pct(0.95),
            })
        })
        .collect();
    tools.sort_by(|a, b| {
        b["errors"]
            .as_u64()
            .cmp(&a["errors"].as_u64())
            .then(b["calls"].as_u64().cmp(&a["calls"].as_u64()))
    });
    json!({
        "days": days,
        "totals": {
            "conversations": conversations,
            "model_calls": total.calls,
            "tool_calls": total.tool_calls,
            "input_tokens": total.input,
            "output_tokens": total.output,
            "cost": round(total.cost),
            "errors": total.errors,
        },
        "conversations": listed,
        "models": models,
        "tools": tools,
    })
}
