//! OpenTelemetry traces in: `POST /v1/traces`, the OTLP/HTTP export any OpenTelemetry SDK, OpenRouter's Broadcast
//! (its "OpenTelemetry Collector" or webhook destination) and a Vercel trace drain send. An application's AI agent
//! at work becomes memory its readers can search.
//!
//! It takes an org's ingest key (`Authorization: Bearer msk_…`) and is held to everything `/ingest` holds a write to:
//! the key writes its own org's (or team's) memory, only sources its key may write, personal identifiers and
//! credentials redacted, the org's caps and limits. OTLP says nothing of who may read what it carries, so the sender
//! names the readers in a header, [`READERS`] (`group:support,user:amy@example.com`), as `/ingest` names them per
//! episode: at least one, never `*`. An ingest key made with readers names them for every export it sends, as a
//! tracing platform's project key does, and the header may then only narrow them ([`with_key_readers`]). A batch
//! with spans and no readers is refused.
//!
//! What is read:
//!
//! - **The wire.** OTLP/HTTP in protobuf (`application/x-protobuf`) or JSON (`application/json`: hex ids, 64-bit
//!   integers as strings or numbers, lowerCamelCase or the protobuf's own field names), gzipped or not, every field
//!   of opentelemetry-proto's traces ([`crate::otlp`]). An export with no spans (OpenRouter's "test connection") is
//!   answered as a success.
//! - **Every span, whole.** Each span is stored as it was sent, with its resource and instrumentation scope
//!   ([`memstore_core::otel_spans`]): parent, kind, flags, trace state, times, every attribute, event and link, its
//!   status and dropped counts. Its texts are masked as tracing platforms mask a trace's values
//!   ([`crate::pii::span_text`]): a credential known by its form (a key's prefix, a JWT, `Bearer …`, a URL's
//!   password), the value of a credential header or of an attribute named for a secret, and personal identifiers
//!   where the org asks. Ids are kept as sent, and nothing else is changed or left out. The conversation's episode is
//!   masked in full on its way into memory. `/browse otel_trace` reads a trace back as OTLP JSON, and
//!   `/browse otel_traces` lists them. A span not stored is counted in the answer's `partialSuccess`, with why.
//! - **Conversations.** The spans an AI agent made carry an AI attribute in one of the dialects in use:
//!   OpenTelemetry's GenAI conventions (`gen_ai.*`: the current `gen_ai.input.messages` and the older
//!   `gen_ai.prompt` / `gen_ai.completion` OpenRouter sends), Vercel's AI SDK (`ai.*`) and OpenInference
//!   (`llm.*`, `openinference.span.kind`). A trace's AI spans are grouped with the other traces of its
//!   conversation, named by `gen_ai.conversation.id`, `session.id` or the AI SDK's runtime context
//!   (`ai.settings.context.sessionId`); a trace with none is a conversation of its own. Each conversation becomes one
//!   episode of type `agent_trace` ([`memstore_core::episode_types::agent_trace`]): its turns in time order (the
//!   system's instructions, what the user said, what the model answered, each tool call with its arguments and
//!   result), each said once however many model calls repeated it, with a line on the models, calls, tokens, cost,
//!   time and errors. Every span of its traces, AI or not, is read through it.
//! - **Each trace's kind.** A trace is of a kind, which says which view a reader's page opens it in: its root span's
//!   `ampup.trace.kind` where the sender says one (`agent`, `judge`, `extraction`, `request`, `advice`, `generic`, or a kind
//!   of the sender's own: [`memstore_core::genai_trace`] says them for memstore's own work), else `agent` where a
//!   span of it is an OpenInference agent's run, else `generic`. Never from a span's name: two kinds of work may
//!   share one. Kept beside each span with the root's other `ampup.trace.*` attributes ([`Span::listed_attrs`]),
//!   so a list of traces says the kind, and what the trace says of itself in a line, without reading span bodies.
//! - **Each trace's session and links.** Where a span names its conversation (the attributes above), its trace is
//!   of that session: a list of traces says it, and lists one session's traces in the order they ran
//!   (`otel_traces` with `session`). Where a span links to another trace (OTLP's span links; a link's
//!   `ampup.link.kind` says what it is, as `caused_by` on a background job's root:
//!   [`memstore_core::genai_trace`]), the trace is listed with what it links to, and read (`otel_trace`) with the
//!   traces it links to and those that link to it. Both are kept beside each span ([`Span::listed_attrs`]), and
//!   both are held to what the reader may read: a session lists only the traces a span of which is theirs, and a
//!   link to or from a trace none of whose spans is theirs is left out, of the span as it is read back too, as if
//!   it had never been sent.
//! - **Spans of no conversation** (an application's HTTP handlers and database calls, a gateway's spans with no
//!   words) are listed, by service, in one more `agent_trace` episode per export: each trace a tree of its spans'
//!   names, kinds, times and errors, so a reader finds a trace by what ran in it. They are read through it.
//!
//! Spans of one conversation arrive in many exports, out of order. Each export's spans of a conversation are a part of
//! it, never merged into an earlier part (two replicas, or two exports at once, would lose spans): document
//! `otel/<key>/<service>/<conversation>/<part>`, the part named by its spans' ids, so an exporter's retry is the same
//! part and replaces it, and one key never shadows what another key sent. The source is
//! `otel:<service>:<conversation>:<copy>` (`otel:<service>:spans:<copy>` for a listing), and the document is
//! `otel/<key>/<service>/<conversation>/<copy>/<part>`: `<copy>` names who sent it and to whom ([`copy_of`]). An
//! episode's id is its source's and body's, so without it the same spans sent to two sets of readers would be one
//! episode, read by whoever was sent it last. A model doesn't read traces (`agent_trace` uses none).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read as _;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::otlp::pb;
use sha2::{Digest, Sha256};

/// Where OTLP/HTTP sends traces.
pub const PATH: &str = "/v1/traces";
/// The attribute marking a span that was a log event ([`crate::otel_logs`]).
pub const LOG_EVENT: &str = "ampup.log_event";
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
        // Percent-decoded first: OpenTelemetry's `OTEL_EXPORTER_OTLP_HEADERS` separates headers with commas, so
        // readers are joined there with `%2C`, and an exporter (Claude Code's) may send that as written.
        let readers = percent_decoded(
            headers
                .get(READERS)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default(),
        )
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

/// `s` with each `%XX` (two hex digits) made the byte it stands for, as OpenTelemetry's header settings are
/// encoded; `s` as it is where that is no UTF-8.
fn percent_decoded(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (
            b[i],
            b.get(i + 1).and_then(|c| hex(*c)),
            b.get(i + 2).and_then(|c| hex(*c)),
        ) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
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
    /// Every span, whole, with the place among the body's episodes of the one it is read through.
    pub span_rows: Vec<(usize, crate::otel_spans::SpanRow)>,
    /// Spans of a trace whose conversation's episode came before, citing it.
    pub cited: Vec<crate::otel_spans::SpanRow>,
    /// The model and tool calls among `cited`, citing the same episode.
    pub cited_calls: Vec<crate::otel_calls::CallRow>,
    /// Spans not stored, and why: the commit's to say (an episode waiting for its owners' approval).
    pub rejected: usize,
    pub why: String,
    /// How many episodes the body holds.
    pub ingest_episodes: usize,
    /// Spans of the export left out as stored before ([`Decoded::without`]).
    pub already: usize,
}

impl Built {
    /// OTLP's answer: success, or a partial success counting the spans not stored and saying why.
    pub fn reply(&self, meta: &Meta) -> hyper::Response<http_body_util::Full<bytes::Bytes>> {
        let note = match self.rejected {
            0 => String::new(),
            n => format!(
                "{n} span{} not stored: {}",
                if n == 1 { "" } else { "s" },
                self.why
            ),
        };
        let (body, kind) = match meta.protobuf {
            true => {
                let r = pb::ExportTraceServiceResponse {
                    partial_success: (!note.is_empty()).then_some(pb::PartialSuccess {
                        rejected_spans: self.rejected as i64,
                        error_message: note,
                    }),
                };
                (prost::Message::encode_to_vec(&r), "application/x-protobuf")
            }
            false => {
                let v = match note.is_empty() {
                    true => json!({}),
                    false => json!({"partialSuccess": {
                        "rejectedSpans": self.rejected.to_string(),
                        "errorMessage": note,
                    }}),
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

/// The most spans one export may carry (an SDK's batch is 512 by default).
const MAX_EXPORT_SPANS: usize = 10_000;
/// The most bytes a span's resource, or its scope, may take as OTLP JSON: each is kept with every span.
const MAX_SHARED_JSON: usize = 64 * 1024;
/// The most bytes an export's spans may take as stored, each with its resource and scope.
const MAX_STORED_BYTES: usize = 64 * 1024 * 1024;
/// How deep attribute values may nest (an array in a key-value list in an array …).
const MAX_DEPTH: usize = 32;
/// How far ahead of now a span may start or end: clocks drift, never by a day.
const MAX_AHEAD_NS: u64 = 86_400_000_000_000;

/// An export, decoded, its texts masked and its spans read: what [`build`] needs, and which traces of it have no
/// conversation in it ([`Decoded::unplaced`]), to look up before.
pub struct Decoded {
    spans: Vec<Span>,
}

impl Decoded {
    /// Its spans' ids, each a trace id and a span id (what makes a span the same span in another export), with
    /// when it started (µs, as stored): what bounds the look for those sent before.
    pub fn ids(&self) -> Vec<(String, String, i64)> {
        self.spans
            .iter()
            .map(|s| (s.trace.clone(), s.id.clone(), (s.start / 1000) as i64))
            .collect()
    }

    /// Leaves out the spans of `stored` (stored before by the same sender to the same readers): an exporter's
    /// retry, or a span it sends again in another batch, is not a second span. How many it left out.
    pub fn without(&mut self, stored: &HashSet<(String, String)>) -> usize {
        let before = self.spans.len();
        self.spans
            .retain(|s| !stored.contains(&(s.trace.clone(), s.id.clone())));
        before - self.spans.len()
    }

    /// The Claude Code sessions its spans are of: each session's spans from one sender are read through one
    /// episode, the first its spans came in ([`build`]), found again by [`session_documents`].
    pub fn sessions(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .spans
            .iter()
            .filter(|s| s.service == CLAUDE_CODE)
            .filter_map(Span::conversation)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Its traces with no AI span in this export: a trace whose conversation came in an earlier one goes with it.
    pub fn unplaced(&self) -> Vec<String> {
        let mut ai: HashSet<&str> = HashSet::new();
        let mut all: BTreeMap<&str, ()> = BTreeMap::new();
        for s in &self.spans {
            all.insert(&s.trace, ());
            if s.is_ai() {
                ai.insert(&s.trace);
            }
        }
        all.into_keys()
            .filter(|t| !ai.contains(t))
            .map(str::to_string)
            .collect()
    }
}

/// Decode an export and mask its texts as [`crate::pii::span_text`] does (secrets, and personal identifiers where `pii`).
/// Errors are the sender's: a body that doesn't decode, too much of it, spans dated a day ahead or more, or spans
/// and no readers.
pub fn decode(raw: &[u8], meta: &Meta, pii: bool) -> Result<Decoded> {
    let raw = unzip(raw, meta.gzip)?;
    let mut req = match raw.iter().all(u8::is_ascii_whitespace) {
        true => pb::ExportTraceServiceRequest::default(),
        false if meta.protobuf => {
            prost::Message::decode(raw.as_slice()).context("body is not an OTLP protobuf export")?
        }
        false => crate::otlp::request_from_json(&raw)?,
    };
    let count: usize = req
        .resource_spans
        .iter()
        .flat_map(|r| &r.scope_spans)
        .map(|ss| ss.spans.len())
        .sum();
    if count > MAX_EXPORT_SPANS {
        bail!("{count} spans in one export: send at most {MAX_EXPORT_SPANS} at a time");
    }
    if crate::otlp::depth(&req) > MAX_DEPTH {
        bail!("attribute values nest more than {MAX_DEPTH} deep");
    }
    let ahead = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
        .saturating_add(MAX_AHEAD_NS);
    let late = req
        .resource_spans
        .iter()
        .flat_map(|r| &r.scope_spans)
        .flat_map(|ss| &ss.spans)
        .find(|s| s.start_time_unix_nano > ahead || s.end_time_unix_nano > ahead);
    if let Some(s) = late {
        bail!(
            "span {} is dated a day or more ahead of now: check the sender's clock",
            crate::otlp::hex(&s.span_id)
        );
    }
    crate::otlp::map_texts(&mut req, &mut |key, t| match t.is_empty() {
        true => String::new(),
        false => crate::pii::span_text(key, t, pii),
    });
    let spans = spans_of(&req);
    let mut stored = 0usize;
    for s in &spans {
        if s.whole.resource.len() > MAX_SHARED_JSON || s.whole.scope.len() > MAX_SHARED_JSON {
            bail!(
                "a resource or instrumentation scope over {MAX_SHARED_JSON} bytes: it is kept with every span"
            );
        }
        stored += s.whole.span.len() + s.whole.resource.len() + s.whole.scope.len();
        if stored > MAX_STORED_BYTES {
            bail!("an export over {MAX_STORED_BYTES} bytes as stored: send smaller batches");
        }
    }
    if !spans.is_empty() && meta.readers.is_empty() {
        bail!(
            "name who may read these traces in the {READERS} header (group:<id>, user:<id> or role:<name>, \
             comma-separated): OTLP carries no readers"
        );
    }
    Ok(Decoded { spans })
}

/// The readers an export goes to, given its key's ([`memstore_core::people::directory::ServiceKey::readers`]): those it
/// names in [`READERS`], each of which must be one of the key's when the key names any, or the key's when it names
/// none. A key with no readers leaves the export's as they are, so each export must name its own. Err: a reader the
/// key may not send to.
pub fn with_key_readers(meta: &Meta, key: &[String]) -> std::result::Result<Meta, String> {
    if key.is_empty() {
        return Ok(meta.clone());
    }
    if meta.readers.is_empty() {
        return Ok(Meta {
            readers: key.to_vec(),
            ..meta.clone()
        });
    }
    match meta.readers.iter().find(|r| !key.contains(r)) {
        Some(r) => Err(format!(
            "these traces go only to {}: {READERS} may name some of them, not {r}",
            key.join(", ")
        )),
        None => Ok(meta.clone()),
    }
}

/// A span row's `writer`: who sent it (`sender`, a key's `key:<org>/<name>` or the caller's `caller:<id>`) and to
/// which readers, sorted, so a late span joins only a conversation the same sender sent to the same readers.
pub fn writer(sender: &str, meta: &Meta) -> String {
    let mut readers = meta.readers.clone();
    readers.sort();
    readers.dedup();
    format!("{sender} to {}", readers.join(","))
}

/// The [`writer`] of what `owner`'s own trace keys send to an org that opens its members' traces: the person, to
/// them alone, whichever of their keys sent it. Only the server writes it, by the key's owner, so it says whose a
/// session is where its spans may not (`user.email` is their agent's account, not who they are here).
pub fn own_writer(org: &str, owner: &str) -> String {
    let user = memstore_core::people::directory::user_id(owner);
    format!("own:{org}/{user} to user:{user}")
}

/// The Claude Code session that document `doc`, read by `acl`, is of, and whose it is, where that person's own key
/// sent it to `org` ([`own_writer`]).
pub fn own_session<'a>(org: &str, doc: &'a str, acl: &'a [String]) -> Option<(&'a str, &'a str)> {
    let [reader] = acl else {
        return None;
    };
    let owner = reader.strip_prefix("user:")?;
    let mut at = doc.strip_prefix("otel/")?.split('/').skip(1);
    let (service, session, copy) = (at.next()?, at.next()?, at.next()?);
    // `spans`: those that name no session.
    (service == CLAUDE_CODE && session != "spans" && copy == copy_of(&own_writer(org, owner)))
        .then_some((owner, session))
}

/// Whose Claude Code session document `doc`, read by `acl`, is of, where a personal key of theirs sent it to `org`:
/// [`own_session`], or in an org that keeps its members' traces to themselves, one of `keys` (the org's, by name) that
/// is theirs. An org's own key says nothing of who ran what it sends, whoever it names as the reader. The first is the
/// server's own word on whose the session is, so it outlasts the key; the second is read off the key, so once that is
/// revoked nothing says whose they were.
pub fn sent_by<'a>(
    org: &str,
    keys: &BTreeMap<String, memstore_core::people::directory::ServiceKey>,
    doc: &str,
    acl: &'a [String],
) -> Option<&'a str> {
    let [reader] = acl else {
        return None;
    };
    let owner = reader.strip_prefix("user:")?;
    if own_session(org, doc, acl).is_some() {
        return Some(owner);
    }
    let mut at = doc.strip_prefix("otel/")?.split('/');
    let (key, service, session, copy) = (at.next()?, at.next()?, at.next()?, at.next()?);
    (service == CLAUDE_CODE
        && session != "spans"
        && keys.get(key).and_then(|k| k.owner.as_deref()) == Some(owner)
        && copy == copy_of(&format!("key:{org}/{key} to {reader}")))
    .then_some(owner)
}

/// A Claude Code session's spans (OTLP JSON, as stored) as a kept transcript's paragraphs
/// ([`memstore_client::hook::paragraphs`]), in the order they happened: what was asked and answered, each
/// tool's call and what it returned (memory's own tools', a reference to what they named). Nothing else a span says is in it: not the account, the organization or the
/// machine that sent it.
pub fn session_text(spans: &[String]) -> Vec<String> {
    /// What one span says: when (ns, then its event's place), and its heading and words, a call's result after it.
    enum Said {
        Turn(&'static str, String),
        Call(&'static str, String, String, Option<(bool, String)>),
    }
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let all: Vec<(Value, Map<String, Value>)> = spans
        .iter()
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|s| {
            let id = |k: &str| s[k].as_str().unwrap_or_default().to_string();
            seen.insert((id("traceId"), id("spanId")))
        })
        .map(|s| {
            let mut attrs = json_attrs(&s["attributes"]);
            // What a call returned, in its output event beside its input again (the command, the path).
            let returned: Vec<String> = s["events"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|e| e["name"] == TOOL_OUTPUT)
                .filter_map(|e| {
                    let o = json_attrs(&e["attributes"]);
                    ["output", "content", "diff"]
                        .iter()
                        .find_map(|k| text(o.get(*k)))
                })
                .collect();
            if !returned.is_empty() {
                attrs.insert("gen_ai.tool.call.result".into(), json!(returned.join("\n")));
            }
            (s, attrs)
        })
        .collect();
    let say = |a: &Map<String, Value>, k: &str| {
        text(a.get(k)).filter(|t| !t.trim().is_empty() && t != "<REDACTED>")
    };
    // Why a call failed: its execution's span says it, by the call's id.
    let failed: HashMap<String, String> = all
        .iter()
        .filter(|(s, a)| {
            s["name"] == "claude_code.tool.execution"
                && say(a, "success").as_deref() == Some("false")
        })
        .filter_map(|(_, a)| {
            let why = say(a, "error").unwrap_or_else(|| "failed".into());
            Some((say(a, "tool_use_id")?, why))
        })
        .collect();
    let event = |a: &Map<String, Value>| a.get(LOG_EVENT) == Some(&Value::Bool(true));
    // A turn whose prompt came as an event says it again on its span.
    let prompted: HashSet<&str> = all
        .iter()
        .filter(|(_, a)| event(a) && a.contains_key("prompt"))
        .filter_map(|(s, _)| s["traceId"].as_str())
        .collect();
    let mut said: Vec<((u64, u64), Said)> = vec![];
    for (s, a) in &all {
        let at = (
            crate::otlp::u64_text(&s["startTimeUnixNano"]),
            say(a, "event.sequence")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0),
        );
        if event(a) {
            if let Some(t) = say(a, "prompt") {
                said.push((at, Said::Turn("User:", t)));
            } else if let Some(t) = say(a, "response") {
                // A sub-agent's names it; the main thread's, or an SDK's run, doesn't.
                let main = say(a, "query_source")
                    .is_none_or(|q| q.starts_with("repl_main_thread") || q.starts_with("sdk"));
                said.push((
                    at,
                    Said::Turn(if main { "Claude:" } else { "Sub agent:" }, t),
                ));
            }
        } else if s["name"] == "claude_code.interaction" {
            if let Some(t) = say(a, "user_prompt")
                && !s["traceId"].as_str().is_some_and(|t| prompted.contains(t))
            {
                said.push((at, Said::Turn("User:", t)));
            }
        } else if s["name"] == "claude_code.tool" {
            let tool = say(a, "tool_name")
                .or_else(|| say(a, "gen_ai.tool.name"))
                .unwrap_or_else(|| "a tool".into());
            let input = [
                "tool_input",
                "full_command",
                "file_path",
                "skill_name",
                "subagent_type",
            ]
            .iter()
            .find_map(|k| say(a, k))
            .unwrap_or_default();
            let result = say(a, "tool_use_id")
                .and_then(|id| failed.get(&id))
                .map(|why| (true, why.clone()))
                .or_else(|| Some((false, say(a, "gen_ai.tool.call.result")?)));
            let who = match a.contains_key("agent_id") {
                true => "Sub agent",
                false => "Claude",
            };
            said.push((
                at,
                Said::Call(who, first(&tool.replace('\n', " "), 100), input, result),
            ));
        }
    }
    said.sort_by_key(|(at, _)| *at);
    let mut out = vec![];
    let mut calls = 0;
    for (_, s) in said {
        let paragraphs = memstore_client::hook::paragraphs;
        match s {
            Said::Turn(head, t) => paragraphs(head, &t, &mut out),
            Said::Call(who, tool, input, result) => {
                calls += 1;
                paragraphs(
                    &format!("{who} called {tool} (call {calls}):"),
                    &input,
                    &mut out,
                );
                if let Some((failed, t)) = result {
                    let how = if failed { "Error from" } else { "Result of" };
                    paragraphs(&format!("{how} {tool} (call {calls}):"), &t, &mut out);
                }
            }
        }
    }
    // What a memory's own tools answered stays under that memory's access rules: a reference here, as the hooks keep it.
    match out.is_empty() {
        true => out,
        false => memstore_client::hook::without_memory(&out.join("\n\n"))
            .split("\n\n")
            .map(String::from)
            .collect(),
    }
}

/// OTLP JSON attributes by key.
fn json_attrs(v: &Value) -> Map<String, Value> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let value = a["value"].as_object()?.values().next()?.clone();
            Some((a["key"].as_str()?.to_string(), value))
        })
        .collect()
}

/// An export as an `/ingest` body, its parts' documents under `otel/<namespace>/`: the key that sent it. Its
/// conversations each become an episode, and the spans of none (an application's HTTP handlers and database calls,
/// a gateway's spans with no words) one more per service, listing them; every span is kept whole, citing one of them.
/// A trace of no conversation in this export whose conversation this key sent before (`known`: trace to its
/// episode) is read through that episode. A Claude Code session's spans, which say no words, are listed in an
/// episode of the session's own rather than the service's: one per sender, the first its spans came in
/// (`sessions`: session to that episode), so a session of many exports is one episode, not one per export.
pub fn build(
    decoded: Decoded,
    meta: &Meta,
    namespace: &str,
    writer: &str,
    known: &std::collections::HashMap<String, String>,
    sessions: &std::collections::HashMap<String, String>,
) -> Result<Built> {
    let spans = decoded.spans;
    let copy = copy_of(writer);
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
    let mut conv_of: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (trace, spans) in &by_trace {
        let conv = conversation(trace, spans);
        let ai: Vec<Span> = spans.iter().filter(|s| s.is_ai()).cloned().collect();
        if let Some(first) = ai.first() {
            let key = (first.service.clone(), conv);
            conv_of.insert(trace.clone(), key.clone());
            convs.entry(key).or_default().extend(ai);
        }
    }
    let mut episodes = Vec::new();
    // The episode each conversation is in, once it has one.
    let mut placed: BTreeMap<(String, String), usize> = BTreeMap::new();
    for ((service, conv), mut spans) in convs {
        spans.sort_by_key(|s| (s.start, s.end));
        // A Claude Code session's traces say what its tools returned, not what was asked or answered: theirs is the
        // session's listing ([`session_documents`]). Its log events' prompts and answers make a conversation.
        let said = |s: &&Span| service != CLAUDE_CODE || !s.is_tool();
        if service == CLAUDE_CODE
            && render(
                &service,
                &spans.iter().filter(said).cloned().collect::<Vec<_>>(),
            )
            .is_none()
        {
            continue;
        }
        let Some(body) = render(&service, &spans) else {
            continue;
        };
        built.kept += spans.len();
        built.conversations += 1;
        let mut ids: Vec<&str> = spans.iter().map(|s| s.id.as_str()).collect();
        ids.sort_unstable();
        let part = &digest(&ids.join(","))[..16];
        placed.insert((service.clone(), conv.clone()), episodes.len());
        let (service, conv) = (name(&service), name(&conv));
        let i = episodes.len();
        built
            .calls
            .extend(calls(&spans, &service, &conv).map(|c| (i, c)));
        let start = spans.iter().map(|s| s.start).filter(|t| *t > 0).min();
        episodes.push(json!({
            "source": format!("otel:{service}:{conv}:{copy}"),
            "document": format!("otel/{}/{service}/{conv}/{copy}/{part}", name(namespace)),
            "body": body,
            // Microseconds; a span with no time is dated now.
            "occurred_at": start.map_or_else(crate::now_micros, |t| (t / 1000) as i64),
            "acl": meta.readers,
        }));
    }
    // Every span in its trace's conversation's episode; those of none, by service, in a listing of their own, but
    // a Claude Code session's, in its session's.
    let mut loose: BTreeMap<String, Vec<Span>> = BTreeMap::new();
    let mut by_session: BTreeMap<String, Vec<Span>> = BTreeMap::new();
    for (trace, spans) in by_trace {
        match conv_of.get(&trace).and_then(|k| placed.get(k)) {
            Some(&i) => built
                .span_rows
                .extend(spans.iter().map(|s| (i, s.row(writer, false)))),
            None if known.contains_key(&trace) => {
                let episode = &known[&trace];
                built
                    .cited
                    .extend(spans.iter().map(|s| crate::otel_spans::SpanRow {
                        episode: episode.into(),
                        ..s.row(writer, false)
                    }));
                let ai: Vec<Span> = spans.iter().filter(|s| s.is_ai()).cloned().collect();
                let (service, conv) =
                    (name(&spans[0].service), name(&conversation(&trace, &spans)));
                built
                    .cited_calls
                    .extend(
                        calls(&ai, &service, &conv).map(|c| crate::otel_calls::CallRow {
                            episode: episode.into(),
                            ..c
                        }),
                    );
            }
            None => {
                // A Claude Code session's spans: in the episode its first export made, else in one made now.
                let session = (spans[0].service == CLAUDE_CODE)
                    .then(|| spans.iter().find_map(Span::conversation))
                    .flatten();
                match session {
                    Some(session) => match sessions.get(&session) {
                        Some(episode) => {
                            // What a sub-agent's tools returned is in no transcript the session keeps (its hooks
                            // see the main thread's alone, and its log events don't say it): those spans are listed
                            // in an episode of this export's, under the session, so it is found; the rest are read
                            // through the session's.
                            let (said, spans): (Vec<Span>, Vec<Span>) =
                                spans.into_iter().partition(Span::sub_agent_returned);
                            if !said.is_empty() {
                                by_session.entry(session.clone()).or_default().extend(said);
                            }
                            built
                                .cited
                                .extend(spans.iter().map(|s| crate::otel_spans::SpanRow {
                                    episode: episode.into(),
                                    ..s.row(writer, true)
                                }));
                            let ai: Vec<Span> =
                                spans.iter().filter(|s| s.is_ai()).cloned().collect();
                            built
                                .cited_calls
                                .extend(calls(&ai, CLAUDE_CODE, &name(&session)).map(|c| {
                                    crate::otel_calls::CallRow {
                                        episode: episode.into(),
                                        ..c
                                    }
                                }));
                        }
                        None => by_session.entry(session).or_default().extend(spans),
                    },
                    None => {
                        for s in spans {
                            loose.entry(s.service.clone()).or_default().push(s);
                        }
                    }
                }
            }
        }
    }
    // A Claude Code session's spans this sender sends for the first time: an episode of the session's own, under
    // the prefix its later exports find it by.
    for (session, mut spans) in by_session {
        spans.sort_by_key(|s| (s.start, s.end));
        let mut ids: Vec<String> = spans
            .iter()
            .map(|s| format!("{}:{}", s.trace, s.id))
            .collect();
        ids.sort_unstable();
        let part = &digest(&ids.join(","))[..16];
        let start = spans.iter().map(|s| s.start).filter(|t| *t > 0).min();
        let i = episodes.len();
        built
            .span_rows
            .extend(spans.iter().map(|s| (i, s.row(writer, true))));
        let mut traces: BTreeMap<&str, Vec<Span>> = BTreeMap::new();
        for s in spans.iter().filter(|s| s.is_ai()) {
            traces.entry(s.trace.as_str()).or_default().push(s.clone());
        }
        let conv = name(&session);
        for ai in traces.values() {
            built
                .calls
                .extend(calls(ai, CLAUDE_CODE, &conv).map(|c| (i, c)));
        }
        episodes.push(json!({
            "source": format!("otel:{CLAUDE_CODE}:{conv}:{copy}"),
            "document": format!("{}{part}", session_documents(namespace, writer, &session)),
            "body": listing(CLAUDE_CODE, &spans),
            "occurred_at": start.map_or_else(crate::now_micros, |t| (t / 1000) as i64),
            "acl": meta.readers,
        }));
    }
    for (service, mut spans) in loose {
        spans.sort_by_key(|s| (s.start, s.end));
        let mut ids: Vec<String> = spans
            .iter()
            .map(|s| format!("{}:{}", s.trace, s.id))
            .collect();
        ids.sort_unstable();
        let part = &digest(&ids.join(","))[..16];
        let start = spans.iter().map(|s| s.start).filter(|t| *t > 0).min();
        built
            .span_rows
            .extend(spans.iter().map(|s| (episodes.len(), s.row(writer, true))));
        // Their calls' numbers too, by trace, read through this listing: a trace with no words to keep (an agent
        // sending no content) still says what its calls cost.
        let mut traces: BTreeMap<&str, Vec<Span>> = BTreeMap::new();
        for s in spans.iter().filter(|s| s.is_ai()) {
            traces.entry(s.trace.as_str()).or_default().push(s.clone());
        }
        for (trace, ai) in &traces {
            let conv = name(&conversation(trace, ai));
            let i = episodes.len();
            built
                .calls
                .extend(calls(ai, &name(&service), &conv).map(|c| (i, c)));
        }
        let service_name = name(&service);
        episodes.push(json!({
            "source": format!("otel:{service_name}:spans:{copy}"),
            "document": format!("otel/{}/{service_name}/spans/{copy}/{part}", name(namespace)),
            "body": listing(&service, &spans),
            "occurred_at": start.map_or_else(crate::now_micros, |t| (t / 1000) as i64),
            "acl": meta.readers,
        }));
    }
    if !episodes.is_empty() {
        built.ingest_episodes = episodes.len();
        built.ingest = Some(json!({"episodes": episodes}).to_string().into_bytes());
    }
    Ok(built)
}

/// Which copy of what it sent an episode is: its sender's and readers' (`writer`), as a short digest. Two sets of
/// readers sent the same spans each get an episode of their own, its id another's, so neither takes over the
/// other's readers; the same sender's retry to the same readers is the same episode again.
fn copy_of(writer: &str) -> String {
    digest(writer)[..16].to_string()
}

/// Where the episode of one Claude Code session's spans from one sender (`writer`, which names its readers too) is
/// kept: a document under this prefix. Each episode is a document of its own, never a new version of another (a
/// version hides the one before it, and with it every span read through that one), so a session's later exports
/// find the first by this prefix and cite it ([`build`]'s `sessions`).
pub fn session_documents(namespace: &str, writer: &str, session: &str) -> String {
    format!(
        "otel/{}/{CLAUDE_CODE}/{}/{}/",
        name(namespace),
        name(session),
        copy_of(writer)
    )
}

/// The episodes that are the OpenTelemetry copy of `person`'s Claude Code session `session`, theirs to forget with
/// their own record of it ([`crate::transcripts`]): each episode exports made of that session (whichever key sent
/// them, to whichever readers), every span of which names them in `user.email`. An export is an ingest key's (an org's, or
/// a member's personal one, read by them alone), never a signed-in person's, and a session's id is anyone's to write
/// in a transcript of their own: what says whose a copy is is
/// what its spans say, of every one of them. A copy whose spans name someone else, no one, or more than one person
/// is not in the answer, and nothing says it exists, but one their own key sent ([`own_session`]), whatever account
/// its spans name. With no `person` (a server whose every request is one fixed
/// caller: there is no one else's), every copy with a span is. Beside them, how many of the session's copies hold
/// spans naming `person` and spans that don't: those stay, and the caller is told so (they are theirs in part).
pub async fn session_copies(
    store: &memstore_core::Store,
    scope: &memstore_core::Scope,
    vis: &memstore_core::Vis,
    person: Option<&str>,
    session: &str,
) -> Result<(Vec<String>, usize)> {
    // `otel/<key>/claude-code/<session>/<copy>/…`: the session's conversations and its listings, under any key.
    let under = format!("/{CLAUDE_CODE}/{}/", name(session));
    let candidates: Vec<String> = vis
        .document_versions("otel/")
        .into_iter()
        .filter(|(doc, _)| {
            doc["otel/".len()..]
                .find('/')
                .is_some_and(|key| doc["otel/".len() + key..].starts_with(&under))
        })
        .flat_map(|(_, versions)| versions)
        .filter(|id| !vis.is_gone(id))
        .map(str::to_string)
        .collect();
    // Per copy: whether every span names them, and whether one does.
    let mut theirs: HashMap<String, (bool, bool)> = HashMap::new();
    for (episode, span) in store.otel_spans_citing(scope, &candidates).await? {
        let named = serde_json::from_str::<Value>(&span).ok().and_then(|v| {
            v["attributes"].as_array()?.iter().find_map(|a| {
                (a["key"] == "user.email")
                    .then(|| a["value"]["stringValue"].as_str().map(str::to_string))?
            })
        });
        let is = person.is_none_or(|p| named.is_some_and(|n| n.eq_ignore_ascii_case(p)));
        let e = theirs.entry(episode).or_insert((true, false));
        e.0 &= is;
        e.1 |= is;
    }
    if let (Some(p), Some(org)) = (person, scope.org_name()) {
        let me = memstore_core::people::directory::user_id(p);
        for (doc, versions) in vis.document_versions("otel/") {
            for id in versions {
                if let Some(acl) = vis.acls.get(id)
                    && own_session(org, doc, acl) == Some((me.as_str(), name(session).as_str()))
                {
                    theirs.insert(id.to_string(), (true, true));
                }
            }
        }
    }
    let mixed = theirs.values().filter(|(all, one)| !all && *one).count();
    let copies = candidates
        .into_iter()
        .filter(|id| theirs.get(id).is_some_and(|(all, _)| *all))
        .collect();
    Ok((copies, mixed))
}

/// The Claude Code session a person's own record is of, from its source: a part of its transcript
/// (`…:memstore:transcript:claude-code:<repo>:<session>`, [`crate::transcripts`]) or its conversation as the plugin's
/// hooks keep it (`…:claude-code:<repo>:<session>`). None for any other source.
pub fn plugin_session(source: &str) -> Option<&str> {
    let (_, own) = memstore_core::own_source(source)?;
    let own = own.strip_prefix(crate::TRANSCRIPT_SOURCE).unwrap_or(own);
    let session = own
        .strip_prefix(CLAUDE_CODE)?
        .strip_prefix(':')?
        .rsplit(':')
        .next()?;
    (name(session) == session).then_some(session)
}

/// Whether `source` is that of an episode made of a Claude Code session's exports ([`session_copies`]).
pub fn is_session_copy(source: &str) -> bool {
    source
        .strip_prefix("otel:")
        .is_some_and(|s| s.starts_with(&format!("{CLAUDE_CODE}:")))
}

/// The conversation a trace's spans say they are in, or the trace itself.
fn conversation(trace: &str, spans: &[Span]) -> String {
    spans
        .iter()
        .find_map(Span::conversation)
        .unwrap_or_else(|| trace.to_string())
}

/// The rows of numbers of the model and tool calls among a conversation's AI `spans` (names as stored).
fn calls<'a>(
    spans: &'a [Span],
    service: &'a str,
    conv: &'a str,
) -> impl Iterator<Item = crate::otel_calls::CallRow> + 'a {
    let has_calls = spans.iter().any(Span::is_call);
    let of_call = |s: &Span| s.attr("gen_ai.tool.call.id");
    // Claude Code's tool span ends well however its tool did: the span of its running, inside it, says it failed.
    let failed: HashSet<String> = spans
        .iter()
        .filter(|s| s.error.is_some())
        .filter_map(of_call)
        .collect();
    spans
        .iter()
        .filter(move |s| s.is_counted(has_calls) || s.is_tool())
        .map(move |s| {
            let mut row = s.call(service, conv);
            row.error |= s.is_tool() && of_call(s).is_some_and(|id| failed.contains(&id));
            row
        })
}

/// Spans of no conversation as the body of an `agent_trace` episode: by trace, each a tree of its spans with
/// their kinds, times and errors, so a reader finds the trace by what ran in it.
fn listing(service: &str, spans: &[Span]) -> String {
    let mut traces: BTreeMap<&str, Vec<&Span>> = BTreeMap::new();
    for s in spans {
        traces.entry(s.trace.as_str()).or_default().push(s);
    }
    let errors = spans.iter().filter(|s| s.error.is_some()).count();
    let day = spans
        .iter()
        .map(|s| s.start)
        .filter(|t| *t > 0)
        .min()
        .map(|t| when(t, "%Y-%m-%d"))
        .unwrap_or_default();
    let mut out = format!(
        "# Spans from {service}\n\nTrace spans from {service}, {day}. {} span{} in {} trace{}, {errors} with an error.\n",
        spans.len(),
        if spans.len() == 1 { "" } else { "s" },
        traces.len(),
        if traces.len() == 1 { "" } else { "s" },
    );
    let mut lines = 0;
    for (trace, spans) in traces {
        let ids: HashSet<&str> = spans.iter().map(|s| s.id.as_str()).collect();
        let mut children: BTreeMap<&str, Vec<&Span>> = BTreeMap::new();
        let mut roots = Vec::new();
        for s in &spans {
            match ids.contains(s.whole.parent.as_str()) {
                true => children.entry(s.whole.parent.as_str()).or_default().push(s),
                false => roots.push(*s),
            }
        }
        out.push_str(&format!("\n## Trace {trace}\n\n"));
        let mut stack: Vec<(&Span, usize)> = roots.into_iter().rev().map(|s| (s, 0)).collect();
        while let Some((s, depth)) = stack.pop() {
            lines += 1;
            if lines > MAX_TURNS {
                out.push_str("- …\n");
                return out;
            }
            let ms = s.end.saturating_sub(s.start) as f64 / 1e6;
            let error = s
                .error
                .as_ref()
                .map(|e| format!(", error: {}", first(e, 200)))
                .unwrap_or_default();
            // A tool's name and what it returned, where its span says them: what was read or run, findable.
            let tool = match s.is_tool() {
                true => {
                    let returned = s
                        .attr("gen_ai.tool.call.result")
                        .map(|r| format!(" returned {}", first(&r.replace('\n', " "), 300)))
                        .unwrap_or_default();
                    format!(": {}{returned}", first(&s.tool(), 60))
                }
                false => String::new(),
            };
            out.push_str(&format!(
                "{}- {} ({}, {ms:.1} ms{error}){tool}\n",
                "  ".repeat(depth.min(12)),
                first(&s.name, 200),
                KINDS.get(s.whole.kind as usize).copied().unwrap_or("span"),
            ));
            for c in children.get(s.id.as_str()).into_iter().flatten().rev() {
                stack.push((c, depth + 1));
            }
        }
    }
    out
}

/// OTLP's span kinds by number, as a listing names them.
const KINDS: [&str; 6] = [
    "span", "internal", "server", "client", "producer", "consumer",
];

pub fn unzip(raw: &[u8], gzip: bool) -> Result<Vec<u8>> {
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

/// Claude Code's `service.name`.
const CLAUDE_CODE: &str = "claude-code";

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
const COST: [&str; 4] = [
    "gen_ai.usage.total_cost",
    "gen_ai.usage.cost",
    "llm.cost.total",
    // Claude Code's, in US dollars.
    "cost_usd",
];

/// Where a call says the input tokens it read from the prompt cache, and wrote to it: OpenTelemetry's GenAI names,
/// OpenInference's and Claude Code's.
const CACHE_READ_TOKENS: [&str; 3] = [
    "gen_ai.usage.cache_read.input_tokens",
    "llm.token_count.prompt_details.cache_read",
    "cache_read_tokens",
];
const CACHE_WRITE_TOKENS: [&str; 4] = [
    "gen_ai.usage.cache_creation.input_tokens",
    "gen_ai.usage.cache_write.input_tokens",
    "llm.token_count.prompt_details.cache_write",
    "cache_creation_tokens",
];
/// Of those written, the ones kept for an hour (priced at twice the input rate, not the 5-minute write rate): no
/// OpenTelemetry or OpenInference name says them, so this is AmpUp Memory's Agent SDK tracer's.
const CACHE_WRITE_1H_TOKENS: [&str; 1] = ["llm.token_count.prompt_details.cache_write_1h"];

/// Where a model call says the prompt it was made from, and that prompt's version: OpenTelemetry's GenAI names
/// (as [`memstore_core::genai_trace`] sends them) and Langfuse's.
const PROMPT_NAME: [&str; 3] = [
    "gen_ai.prompt.name",
    "langfuse.observation.prompt.name",
    "langfuse.prompt.name",
];
const PROMPT_VERSION: [&str; 3] = [
    "gen_ai.prompt.version",
    "langfuse.observation.prompt.version",
    "langfuse.prompt.version",
];

/// The most `ampup.*` attributes of a span a list of traces keeps, and the longest text of one, in characters.
const MAX_LISTED_ATTRS: usize = 24;
const MAX_LISTED_TEXT: usize = 200;
/// The most links of a span a list of traces keeps, and the most traces one trace is read with links to.
const MAX_LISTED_LINKS: usize = 16;
/// The longest a link's kind is kept, in characters.
const MAX_LINK_KIND: usize = 40;
/// What a span's row keeps its session and its links under ([`Span::listed_attrs`]): no `ampup.*` attribute's name.
const SESSION: &str = "session";
/// Beside a span, as [`SESSION`] is: it is a model call, or a tool's run (an agent's handed to another counts).
const CALL: &str = "call";
const TOOL: &str = "tool";
const LINKS: &str = "links";

/// A link a trace names: the trace and span it links to, and what the link is (its `ampup.link.kind`; empty
/// where it says none).
#[derive(Clone, Debug, PartialEq)]
struct Link {
    trace: String,
    span: String,
    kind: String,
}

/// What a span's row says for a list ([`Span::listed_attrs`]); nothing for a row that says none.
fn listed(s: &crate::otel_spans::SpanRow) -> Map<String, Value> {
    match s.listed_attrs.is_empty() {
        true => Map::new(),
        false => serde_json::from_str(&s.listed_attrs).unwrap_or_default(),
    }
}

/// The session the trace of `spans` (a reader's) is of, where one says: its root's, else its earliest span's
/// that names one.
fn session_of(
    root: &crate::otel_spans::SpanRow,
    spans: &[crate::otel_spans::SpanRow],
) -> Option<String> {
    let said = |s: &crate::otel_spans::SpanRow| -> Option<String> {
        if !s.listed_attrs.contains("\"session\"") {
            return None;
        }
        listed(s).get(SESSION)?.as_str().map(str::to_string)
    };
    said(root).or_else(|| {
        spans
            .iter()
            .filter_map(|s| said(s).map(|id| (s.started_at, id)))
            .min_by_key(|(at, _)| *at)
            .map(|(_, id)| id)
    })
}

/// A trace's spans by the session each is of, where they are of more than one: a span's own session, else the
/// nearest span above it that names one, else the trace's ([`session_of`]). None where they are all of one.
fn by_session(
    spans: &[crate::otel_spans::SpanRow],
) -> Option<BTreeMap<String, Vec<crate::otel_spans::SpanRow>>> {
    let said = |s: &crate::otel_spans::SpanRow| -> Option<String> {
        if !s.listed_attrs.contains("\"session\"") {
            return None;
        }
        listed(s).get(SESSION)?.as_str().map(str::to_string)
    };
    let own: HashMap<&str, String> = spans
        .iter()
        .filter_map(|s| said(s).map(|id| (s.span_id.as_str(), id)))
        .collect();
    if own.values().collect::<HashSet<_>>().len() < 2 {
        return None;
    }
    let parent: HashMap<&str, &str> = spans
        .iter()
        .map(|s| (s.span_id.as_str(), s.parent_span_id.as_str()))
        .collect();
    let ids: HashSet<&str> = spans.iter().map(|s| s.span_id.as_str()).collect();
    let root = spans
        .iter()
        .find(|s| !ids.contains(s.parent_span_id.as_str()))
        .unwrap_or(&spans[0]);
    let fallback = session_of(root, spans).unwrap_or_default();
    let mut out: BTreeMap<String, Vec<crate::otel_spans::SpanRow>> = BTreeMap::new();
    for s in spans {
        let mut at = s.span_id.as_str();
        let mut hops = 0;
        let id = loop {
            if let Some(id) = own.get(at) {
                break id.clone();
            }
            match parent.get(at) {
                Some(p) if hops < spans.len() => (at, hops) = (*p, hops + 1),
                _ => break fallback.clone(),
            }
        };
        out.entry(id).or_default().push(s.clone());
    }
    Some(out)
}

/// The links the spans of trace `trace` (a reader's) name to other traces, each once.
fn links_of(trace: &str, spans: &[crate::otel_spans::SpanRow]) -> Vec<Link> {
    let mut out: Vec<Link> = Vec::new();
    for s in spans
        .iter()
        .filter(|s| s.listed_attrs.contains("\"links\""))
    {
        let said = listed(s);
        for l in said
            .get(LINKS)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let text = |k: &str| l[k].as_str().unwrap_or_default().to_string();
            let link = Link {
                trace: text("trace"),
                span: text("span"),
                kind: text("kind"),
            };
            if link.trace != trace && !out.contains(&link) && out.len() < MAX_LISTED_LINKS {
                out.push(link);
            }
        }
    }
    out
}

/// The span event Claude Code puts a tool's result in (its span says only the tool's name and input).
const TOOL_OUTPUT: &str = "tool.output";

/// `attrs` with the result of a tool its `outputs` events say, as `gen_ai.tool.call.result`, where no attribute
/// says one: a single text (a file's content, a command's output) as itself, more as their JSON.
fn with_tool_output(
    mut attrs: Map<String, Value>,
    outputs: impl Iterator<Item = Map<String, Value>>,
) -> Map<String, Value> {
    if attrs.contains_key("gen_ai.tool.call.result") {
        return attrs;
    }
    let said: Vec<String> = outputs
        .filter(|o| !o.is_empty())
        .map(|o| {
            let texts: Vec<&str> = o
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "file_path" | "path"))
                .filter_map(|(_, v)| v.as_str())
                .collect();
            match texts.as_slice() {
                [one] => one.to_string(),
                _ => Value::Object(o).to_string(),
            }
        })
        .collect();
    if !said.is_empty() {
        attrs.insert("gen_ai.tool.call.result".into(), json!(said.join("\n")));
    }
    attrs
}

/// A stored span's name and attributes again, as it arrived: enough for it to say what it is
/// ([`Span::is_call`], [`Span::is_tool`]).
fn stored(row: &crate::otel_spans::SpanRow) -> Option<Span> {
    let span: Value = serde_json::from_str(&row.span).ok()?;
    let outputs = span["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["name"] == TOOL_OUTPUT)
        .map(|e| json_attrs(&e["attributes"]));
    Some(Span {
        name: row.name.to_string(),
        attrs: with_tool_output(json_attrs(&span["attributes"]), outputs),
        ..Default::default()
    })
}

/// The kind of the trace whose spans a reader may read are `spans` and whose root among them is `root`
/// ([`memstore_core::genai_trace::TRACE_KIND`]): the one its root names, else an agent's where a span is an agent's
/// run (OpenInference's `AGENT`) or where model calls come with tool runs (`acts`, or as its spans' rows say: a
/// span of `execute_tool` or `invoke_agent`, or OpenInference's `TOOL`), else generic. With it, the root's other
/// `ampup.trace.*` attributes, by the rest of their names: what the trace says of itself. A row stored before
/// spans kept these says nothing, and its trace reads by `acts` alone.
fn trace_kind(
    root: &crate::otel_spans::SpanRow,
    spans: &[crate::otel_spans::SpanRow],
    acts: bool,
) -> (String, Map<String, Value>) {
    use memstore_core::genai_trace::{KIND_AGENT, KIND_GENERIC, TRACE_ATTR, TRACE_KIND};
    let read = listed;
    let mut said = read(root);
    // A kind is a short lowercase word: anything else is not one.
    let named = said
        .get(TRACE_KIND)
        .and_then(Value::as_str)
        .filter(|k| {
            (1..=40).contains(&k.len())
                && k.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
        })
        .map(str::to_string);
    let kind = named.unwrap_or_else(|| {
        let any = |what: &str| {
            spans.iter().any(|s| {
                s.listed_attrs.contains(&format!("\"{what}\"")) && read(s).contains_key(what)
            })
        };
        let agent = any("agent") || acts || (any(CALL) && any(TOOL));
        if agent { KIND_AGENT } else { KIND_GENERIC }.to_string()
    });
    said.retain(|k, _| k.starts_with(TRACE_ATTR) && k != TRACE_KIND);
    let attrs = said
        .into_iter()
        .map(|(k, v)| (k[TRACE_ATTR.len()..].to_string(), v))
        .collect();
    (kind, attrs)
}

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
    /// The spans it links to.
    links: Vec<Link>,
    whole: Whole,
}

/// What is kept of a span beyond what its episode says: all of it ([`memstore_core::otel_spans`]).
#[derive(Clone, Debug, Default)]
struct Whole {
    parent: String,
    kind: i64,
    status: i64,
    span: String,
    resource: std::sync::Arc<String>,
    scope: std::sync::Arc<String>,
}

impl Span {
    /// Its row in [`memstore_core::otel_spans`], to cite its episode once that is committed.
    fn row(&self, writer: &str, listed: bool) -> crate::otel_spans::SpanRow {
        crate::otel_spans::SpanRow {
            writer: writer.into(),
            listed,
            trace_id: (&self.trace).into(),
            span_id: (&self.id).into(),
            parent_span_id: (&self.whole.parent).into(),
            episode: Default::default(),
            service: (&self.service).into(),
            name: (&self.name).into(),
            kind: self.whole.kind,
            status_code: self.whole.status,
            started_at: (self.start / 1000) as i64,
            duration_ns: self.end.saturating_sub(self.start) as i64,
            span: (&self.whole.span).into(),
            resource: self.whole.resource.as_str().into(),
            scope: self.whole.scope.as_str().into(),
            listed_attrs: self.listed_attrs().into(),
        }
    }

    /// What a list of traces says of this span's trace without reading its body, as a JSON object; empty for a
    /// span that says nothing: its `ampup.*` attributes that are scalars (the kind its trace is, the figures a
    /// root says of its trace, a judge call's outcome), `agent` where it is an OpenInference agent's run, the
    /// session it names ([`CONVERSATION`]; a longer id than a list keeps is left out, never cut) and the spans of
    /// other traces it links to.
    fn listed_attrs(&self) -> String {
        let mut out = Map::new();
        for (k, v) in &self.attrs {
            if !k.starts_with("ampup.") || k.len() > MAX_NAME || out.len() == MAX_LISTED_ATTRS {
                continue;
            }
            match v {
                Value::String(t) => out.insert(k.clone(), json!(first(t, MAX_LISTED_TEXT))),
                Value::Number(_) | Value::Bool(_) => out.insert(k.clone(), v.clone()),
                _ => None,
            };
        }
        if self.kind() == "AGENT" {
            out.insert("agent".into(), json!(true));
        }
        // What an agent's turn is told by where its sender names no kind ([`trace_kind`]).
        if self.is_call() {
            out.insert(CALL.into(), json!(true));
        } else if self.is_tool() || self.op() == "invoke_agent" {
            out.insert(TOOL.into(), json!(true));
        }
        if let Some(id) = self
            .conversation()
            .filter(|id| id.chars().count() <= MAX_LISTED_TEXT)
        {
            out.insert(SESSION.into(), json!(id));
        }
        let links: Vec<Value> = self
            .links
            .iter()
            .filter(|l| l.trace != self.trace)
            .take(MAX_LISTED_LINKS)
            .map(|l| json!({"trace": l.trace, "span": l.span, "kind": l.kind}))
            .collect();
        if !links.is_empty() {
            out.insert(LINKS.into(), json!(links));
        }
        match out.is_empty() {
            true => String::new(),
            false => Value::Object(out).to_string(),
        }
    }

    /// The conversation it says it is in ([`CONVERSATION`]). A Claude Code session's sub-agents name themselves in
    /// `gen_ai.conversation.id` and the session in `session.id`, the transcript's and the plugin's session id: its
    /// spans, a sub-agent's (nested or not) as much as the main agent's, are of their session.
    fn conversation(&self) -> Option<String> {
        if self.service == CLAUDE_CODE
            && let Some(id) = self.attr("session.id")
        {
            return Some(id);
        }
        CONVERSATION.iter().find_map(|k| self.attr(k))
    }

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
            call_id: format!("{}:{}", self.trace, self.id).into(),
            episode: Default::default(),
            service: service.into(),
            conversation: conv.into(),
            kind: if tool { "tool" } else { "model" }.into(),
            name: first(
                &match tool {
                    true => self.tool(),
                    false => self.model().unwrap_or_default(),
                },
                MAX_NAME,
            )
            .into(),
            input_tokens: input as i64,
            output_tokens: output as i64,
            cost: self.cost(),
            started_at: (self.start / 1000) as i64,
            duration_ms: (self.end.saturating_sub(self.start) / 1_000_000) as i64,
            error: self.error.is_some(),
            prompt_name: first(&self.attr_of(&PROMPT_NAME).unwrap_or_default(), MAX_NAME).into(),
            prompt_version: first(&self.attr_of(&PROMPT_VERSION).unwrap_or_default(), MAX_NAME)
                .into(),
            response_id: match tool {
                true => Default::default(),
                false => first(
                    &self.attr("gen_ai.response.id").unwrap_or_default(),
                    MAX_NAME,
                )
                .into(),
            },
            cached: false,
        }
    }
    /// The first of `keys` it says, as text (a number as its digits: Langfuse's prompt versions are numbers).
    fn attr_of(&self, keys: &[&str]) -> Option<String> {
        keys.iter().find_map(|k| self.attr(k))
    }
    /// Counted as a model call among spans that have `has_calls`: a call, or, where no call is a span of its own, an
    /// agent span that says its run's tokens (the Claude Agent SDK's, whose model calls happen inside it).
    fn is_counted(&self, has_calls: bool) -> bool {
        self.is_call() || (!has_calls && self.kind() == "AGENT" && self.tokens() > 0.0)
    }
    /// Whether it is a tool a sub-agent ran (Claude Code names the agent: `agent_id`) that says what it returned.
    fn sub_agent_returned(&self) -> bool {
        self.is_tool()
            && self.attr("agent_id").is_some()
            && self.attr("gen_ai.tool.call.result").is_some()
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
    /// What it cost in dollars: as its sender said, else priced by [`crate::pricing`] from its model and tokens (the
    /// OpenInference instrumentors say tokens but no cost). Its input counts the cached tokens where it is at least
    /// their sum (OpenInference's prompt count, OpenTelemetry's GenAI), else only those read at the full rate
    /// (Anthropic's own). 0 where neither is known.
    fn cost(&self) -> f64 {
        let said = self.number(&COST);
        if said > 0.0 {
            return said;
        }
        let Some(model) = self.model() else {
            return 0.0;
        };
        let (input, output) = self.tokens_in_out();
        let (read, write) = (
            self.number(&CACHE_READ_TOKENS),
            self.number(&CACHE_WRITE_TOKENS),
        );
        let full = match input >= read + write {
            true => input - read - write,
            false => input,
        };
        let u = crate::session_usage::ModelUsage {
            input: full as u64,
            cache_write: write as u64,
            cache_write_1h: self.number(&CACHE_WRITE_1H_TOKENS) as u64,
            cache_read: read as u64,
            output: output as u64,
            calls: 1,
        };
        crate::pricing::model_cost(&model, &u).unwrap_or(0.0)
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
    // An assistant's message keeps only its text: the next call re-sends "text + tool call", which would otherwise
    // read as a second, different reply.
    let bare = |who: &str, text: String| -> String {
        if !has_tools {
            return text;
        }
        match who {
            "Tool" => String::new(),
            "Assistant" => text
                .lines()
                .filter(|l| !l.starts_with("calls ") && !l.starts_with("returned "))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => text,
        }
    };
    let (mut calls, mut tools, mut tokens, mut cost) = (0usize, 0usize, 0f64, 0f64);
    let mut models: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for s in spans {
        if s.is_counted(has_calls) {
            calls += 1;
            tokens += s.tokens();
            cost += s.cost();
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
        // A log event read as a span ([`crate::otel_logs`]) says words no call span carries: an agent's answer.
        if has_calls && !s.is_call() && s.attrs.get(LOG_EVENT) != Some(&Value::Bool(true)) {
            continue;
        }
        for (who, text) in inputs(s) {
            let text = bare(&who, text);
            say(s.start, who, text, &mut turns);
        }
        for (who, text) in outputs(s) {
            let text = bare(&who, text);
            say(s.end, who, text, &mut turns);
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
        && matches!(s.kind().as_str(), "LLM" | "AGENT")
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
    // `output.value` repeats the messages said above; it is read only where they aren't (a tool call alone isn't).
    if out.is_empty()
        && matches!(s.kind().as_str(), "LLM" | "AGENT")
        && !s
            .attrs
            .keys()
            .any(|k| k.starts_with("llm.output_messages."))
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
        } else if (field == content_k
            // A content said as a list, one attribute an item (`….message.content.0`).
            || field
                .strip_prefix(content_k)
                .and_then(|n| n.strip_prefix('.'))
                .is_some_and(|n| n.parse::<usize>().is_ok()))
            && let Some(t) = text(Some(v))
        {
            match &mut e.1 {
                Some(c) => {
                    c.push('\n');
                    c.push_str(&t);
                }
                None => e.1 = Some(t),
            }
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

/// An export's spans, each with what is kept of it whole ([`Whole`]).
fn spans_of(req: &pb::ExportTraceServiceRequest) -> Vec<Span> {
    let mut out = Vec::new();
    for r in &req.resource_spans {
        let res = pb_attrs(
            r.resource
                .as_ref()
                .map(|r| r.attributes.as_slice())
                .unwrap_or_default(),
        );
        let service = text(res.get("service.name")).unwrap_or_else(|| "app".into());
        let resource = std::sync::Arc::new(
            crate::otlp::resource_json(r.resource.as_ref(), &r.schema_url).to_string(),
        );
        for ss in &r.scope_spans {
            let scope = std::sync::Arc::new(
                crate::otlp::scope_json(ss.scope.as_ref(), &ss.schema_url).to_string(),
            );
            for s in &ss.spans {
                let error = s.status.as_ref().filter(|st| st.code == 2).map(|st| {
                    match st.message.is_empty() {
                        true => "error".to_string(),
                        false => st.message.clone(),
                    }
                });
                out.push(Span {
                    trace: crate::otlp::hex(&s.trace_id),
                    id: crate::otlp::hex(&s.span_id),
                    name: s.name.clone(),
                    start: s.start_time_unix_nano,
                    end: s.end_time_unix_nano,
                    attrs: with_tool_output(
                        pb_attrs(&s.attributes),
                        s.events
                            .iter()
                            .filter(|e| e.name == TOOL_OUTPUT)
                            .map(|e| pb_attrs(&e.attributes)),
                    ),
                    error,
                    service: service.clone(),
                    links: s
                        .links
                        .iter()
                        .map(|l| Link {
                            trace: crate::otlp::hex(&l.trace_id),
                            span: crate::otlp::hex(&l.span_id),
                            kind: text(
                                pb_attrs(&l.attributes).get(memstore_core::genai_trace::LINK_KIND),
                            )
                            .map(|k| k.chars().take(MAX_LINK_KIND).collect())
                            .unwrap_or_default(),
                        })
                        // A trace's id is 16 bytes, a span's 8: anything else links to nothing.
                        .filter(|l| l.trace.len() == 32 && l.span.len() == 16)
                        .collect(),
                    whole: Whole {
                        parent: crate::otlp::hex(&s.parent_span_id),
                        kind: s.kind as i64,
                        status: s.status.as_ref().map_or(0, |st| st.code as i64),
                        span: crate::otlp::span_json(s).to_string(),
                        resource: resource.clone(),
                        scope: scope.clone(),
                    },
                });
            }
        }
    }
    out
}

fn pb_attrs(kvs: &[pb::KeyValue]) -> Map<String, Value> {
    kvs.iter()
        .map(|kv| {
            (
                kv.key.clone(),
                kv.value.as_ref().map(pb_any).unwrap_or(Value::Null),
            )
        })
        .collect()
}

fn pb_any(v: &pb::AnyValue) -> Value {
    use pb::any_value::Value as V;
    match &v.value {
        Some(V::StringValue(s)) => Value::String(s.clone()),
        Some(V::BoolValue(b)) => Value::Bool(*b),
        Some(V::IntValue(i)) => Value::from(*i),
        Some(V::DoubleValue(d)) => {
            serde_json::Number::from_f64(*d).map_or(Value::Null, Value::Number)
        }
        Some(V::ArrayValue(a)) => Value::Array(a.values.iter().map(pb_any).collect()),
        Some(V::KvlistValue(kv)) => Value::Object(pb_attrs(&kv.values)),
        Some(V::BytesValue(b)) => Value::String(crate::otlp::hex(b)),
        // An index into a profile's string table: a trace has none, so it reads as no value.
        Some(V::StringValueStrindex(_)) | None => Value::Null,
    }
}

/// Most traces a list answers with, newest first.
const MAX_TRACES: usize = 200;
/// Most spans one trace's answer holds.
const MAX_TRACE_SPANS: usize = 10_000;

/// The most characters of a root span's name a trace's listing shows.
const MAX_ROOT_NAME: usize = 200;
/// The most bytes of spans one `otel_trace` answers with (it says `truncated` past them).
const MAX_TRACE_BYTES: usize = 32 * 1024 * 1024;

/// Each reader's list of traces (`otel_traces` with no `service`, as Studio's Traces asks it), by memory state and
/// window: at most [`MAX_TRACES`] small rows each.
static TRACES: std::sync::LazyLock<crate::kept_answers::Kept<Value>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(100)
            .however_old()
            .sized("otel traces", crate::kept_answers::value_bytes)
    });

/// `/browse {op: "otel_traces", days?, service?, session?, q?}`: the traces `who` may read that started in the last
/// `days` (1 to 30, 1 by default), newest first, each with its service, root span, kind ([`trace_kind`]) and what
/// its root says of it (`attrs`), the session it is of where it names one ([`session_of`]), the traces it links to
/// (`links`: only those listed for this reader in the window), start, duration, span count, errors and its model
/// calls' tokens and reported cost. A span is read where its episode is ([`memstore_core::otel_spans`]); a trace no
/// span of which they may read is left out as if never sent.
///
/// With `session`, only that session's traces, in the order they ran (oldest first), and `linked`: the traces
/// outside it that link to one of them or that one of them links to, and on from those (the background work a
/// session caused), likewise only what this reader may read.
///
/// With `q`, only the traces whose row says it ([`row_says`]): a search of the whole window, where a list holds
/// its newest [`MAX_TRACES`] alone. It narrows the rows this reader is listed, each made of the spans they may
/// read and nothing else, so it finds no trace, and matches no word, that the list without it would not show them.
///
/// Each row says `unfinished` where its trace may still be under way: the span at its top names a parent that has
/// not come (a unit of work sends its own span when it ends, after its calls'), or says no end.
///
/// Read at main's state as it was last built ([`crate::Store::lagging_visibility`]: never holding what was taken
/// away), and, unnarrowed by a service or a session, kept for the reader exactly and the window at that state
/// ([`crate::kept_answers`]): Studio's Traces asks it on every visit, and working it out scans every span of the
/// window. A kept answer is never served past a loss (an erased episode takes its spans with it, and counts one);
/// spans only added since (a new trace, a late span) show once the answer is worked out again, in the background
/// after main moved on or its window grew old.
pub async fn traces(
    store: &crate::Store,
    scope: &crate::Scope,
    who: &crate::Principal,
    req: &Value,
) -> Result<Value> {
    let bad = |m: &str| crate::browse::bad(m.to_string());
    let days = match &req["days"] {
        Value::Null => 1,
        v => v
            .as_u64()
            .filter(|d| (1..=30).contains(d))
            .ok_or_else(|| bad("days is a whole number of days, 1 to 30"))?,
    };
    let service = match &req["service"] {
        Value::Null => None,
        v => Some(
            v.as_str()
                .filter(|s| !s.is_empty() && s.len() <= 256)
                .ok_or_else(|| bad("service is a service's name"))?
                .to_string(),
        ),
    };
    let session = match &req["session"] {
        Value::Null => None,
        v => Some(
            v.as_str()
                .filter(|s| !s.is_empty() && s.chars().count() <= MAX_LISTED_TEXT)
                .ok_or_else(|| bad("session is a session's id"))?
                .to_string(),
        ),
    };
    let q = match &req["q"] {
        Value::Null => None,
        v => Some(
            v.as_str()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty() && s.chars().count() <= MAX_LISTED_TEXT)
                .ok_or_else(|| bad("q is the words to find"))?,
        ),
    };
    let mark = crate::kept_answers::Mark::read(store, scope).await?;
    let vis = store.lagging_visibility(scope, crate::MAIN).await?;
    crate::phases::mark("otel traces state");
    if service.is_some() || session.is_some() || q.is_some() {
        let narrow = Narrow {
            service: service.as_deref(),
            session: session.as_deref(),
            q: q.as_deref(),
        };
        return list_traces(store, scope, who, &vis, days, narrow).await;
    }
    let mut at = crate::kept_answers::At::of(mark, &vis).windowed();
    // Pinned to this server's writes of spans: a list kept from before a trace was stored is worked out again at
    // once, not answered for the window's freshness while the new trace is missing from it.
    at.pinned = vec![format!(
        "otel spans written {}",
        memstore_core::otel_spans::writes(&scope.namespace())
    )];
    let key = format!("{}\n{days}", crate::kept_answers::reader_key(who));
    let (store2, scope2, who2) = (store.clone(), scope.clone(), who.clone());
    let answer = TRACES
        .get(&scope.namespace(), &key, at, true, || async move {
            list_traces(&store2, &scope2, &who2, &vis, days, Narrow::default()).await
        })
        .await?;
    Ok((*answer).clone())
}

/// Whether a span's name is a model call's, as OpenTelemetry's GenAI conventions name one (`{operation} {model}`).
fn is_call_name(name: &str) -> bool {
    ["chat ", "text_completion ", "generate_content "]
        .iter()
        .any(|p| name.starts_with(p))
}

/// What a list of traces is narrowed to: one service's spans, one session's traces, the rows that say some words
/// (lowercase).
#[derive(Clone, Copy, Default)]
struct Narrow<'a> {
    service: Option<&'a str>,
    session: Option<&'a str>,
    q: Option<&'a str>,
}

/// Whether a trace's row, as a reader is listed it ([`listed_row`]), says `q` (lowercase), whatever the row's own
/// case: in its trace id, its service, its root span's name, its kind, its session, or what its root says of it
/// (`attrs`: a request's route, the record an extraction read). Only the row is read: it holds nothing of a span
/// the reader may not read.
fn row_says(row: &Value, q: &str) -> bool {
    let said = |v: &Value| match v {
        Value::String(s) => s.to_lowercase().contains(q),
        Value::Number(n) => n.to_string().contains(q),
        _ => false,
    };
    ["trace_id", "service", "root", "kind", "session"]
        .iter()
        .any(|k| said(&row[*k]))
        || row["attrs"]
            .as_object()
            .is_some_and(|a| a.values().any(said))
}

/// Each model call's tokens, reported cost, model and whether its answer came from a cache
/// ([`crate::otel_calls::CallRow::cached`]) by `trace:span`, as stored for it at ingest ([`Span::call`]); a tool
/// run's row says only that it is one (`None`).
type Usage = HashMap<crate::SharedStr, Option<(i64, i64, f64, crate::SharedStr, bool)>>;

/// One trace as a list says it, from the `spans` of it a reader may read (at least one), their heads alone.
fn listed_row(trace: &str, spans: &[crate::otel_spans::SpanRow], usage: &Usage) -> Value {
    let unique: HashSet<&str> = spans.iter().map(|s| s.span_id.as_str()).collect();
    let root = spans
        .iter()
        .find(|s| !unique.contains(s.parent_span_id.as_str()))
        .unwrap_or(&spans[0]);
    let start = spans.iter().map(|s| s.started_at).min().unwrap_or_default();
    let end = spans
        .iter()
        .map(|s| {
            s.started_at
                .saturating_mul(1000)
                .saturating_add(s.duration_ns)
        })
        .max()
        .unwrap_or_default();
    let named = |is: fn(&str) -> bool| {
        spans
            .iter()
            .filter(|s| is(&s.name))
            .map(|s| s.span_id.as_str())
            .collect::<HashSet<_>>()
            .len()
    };
    let (mut calls, mut tools) = (
        named(is_call_name),
        named(|n| n.starts_with("execute_tool")),
    );
    let (mut input, mut output, mut cost) = (0, 0, 0.0);
    let (mut call_rows, mut tool_rows, mut cached) = (0, 0, 0);
    // The models its calls were made with, by how many calls each made.
    let mut models: HashMap<&str, usize> = HashMap::new();
    for row in unique
        .iter()
        .filter_map(|id| usage.get(format!("{trace}:{id}").as_str()))
    {
        match row {
            Some((i, o, c, m, from_cache)) => {
                (input, output, cost) = (input + i, output + o, cost + c);
                call_rows += 1;
                cached += *from_cache as usize;
                if !m.is_empty() {
                    *models.entry(m.as_str()).or_default() += 1;
                }
            }
            None => tool_rows += 1,
        }
    }
    // Counted by the names OpenTelemetry's GenAI conventions give the spans (the heads carry no attributes).
    // A trace none of whose spans is named so (an OpenInference agent's) is counted by the rows kept of its
    // model calls and tool runs at ingest, read from their attributes as the trace's own page reads them;
    // one with neither says no count rather than a wrong 0.
    // And a span the conventions' names don't tell (a tool's run named for its tool alone, `Read`) is counted
    // by its row too.
    (calls, tools) = (calls.max(call_rows), tools.max(tool_rows));
    let known = calls + tools > 0;
    // From the spans this reader may read alone, as everything here is. A trace stored before its spans said
    // which are calls and which tool runs is told an agent's by the rows kept of them.
    let acts = call_rows > 0 && tool_rows > 0;
    let (kind, attrs) = trace_kind(root, spans, acts);
    let errors = spans
        .iter()
        .filter(|s| s.status_code == 2)
        .map(|s| s.span_id.as_str())
        .collect::<HashSet<_>>()
        .len();
    let models = {
        let mut m: Vec<(&str, usize)> = models.into_iter().collect();
        m.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        m.into_iter().map(|(name, _)| name).collect::<Vec<_>>()
    };
    json!({
        "trace_id": trace,
        "service": root.service,
        "root": root.name.chars().take(MAX_ROOT_NAME).collect::<String>(),
        "kind": kind,
        // What its root says of it (`ampup.trace.*`, by the rest of the name): none for most traces.
        "attrs": attrs,
        // The session it is of, where a span of it names one.
        "session": session_of(root, spans),
        // It may still be under way: its top span names a parent that has not come, or says no end.
        "unfinished": !root.parent_span_id.is_empty() || root.duration_ns <= 0,
        "started_at": when(start.max(0) as u64 * 1000, "%Y-%m-%dT%H:%M:%S%.3fZ"),
        "duration_ms": end.saturating_sub(start.saturating_mul(1000)).max(0) as f64 / 1e6,
        "spans": unique.len(),
        "errors": errors,
        // Whether the trace itself failed (its root did): one whose root ended well recovered from its errors.
        "failed": root.status_code == 2,
        "calls": known.then_some(calls),
        // Of its model calls, those given an answer an earlier call made (no model ran: their tokens aren't counted).
        "cached": cached,
        "tools": known.then_some(tools),
        // None where no call said its usage (a trace with no words to keep has no call rows).
        "input_tokens": (input + output > 0).then_some(input),
        "output_tokens": (input + output > 0).then_some(output),
        "cost": (cost > 0.0).then(|| (cost * 1e6).round() / 1e6),
        // The models its calls said, the one that made the most calls first; none where no call said one.
        "models": models,
    })
}

/// A trace's links as a list says them, those to a trace `readable` alone: a link to a trace none of whose spans
/// is the reader's is left out as if it had never been made.
fn links_json(links: &[Link], readable: impl Fn(&str) -> bool) -> Vec<Value> {
    links
        .iter()
        .filter(|l| readable(&l.trace))
        .map(|l| json!({"trace_id": l.trace, "span_id": l.span, "kind": l.kind}))
        .collect()
}

/// [`traces`] worked out at state `vis`.
async fn list_traces(
    store: &crate::Store,
    scope: &crate::Scope,
    who: &crate::Principal,
    vis: &crate::Vis,
    days: u64,
    narrow: Narrow<'_>,
) -> Result<Value> {
    let since = crate::now_micros() - days as i64 * 86_400_000_000;
    let reads = |e: &str| vis.can_see_episode(e, who);
    // The spans' heads carry no attributes: usage is read from the rows kept of each call.
    let mut readable = store.otel_calls(scope, reads).await?;
    // Before the window narrows them: a call is cached or not whatever window it is read in, as its own page says.
    crate::otel_calls::mark_cached(&mut readable);
    let usage: Usage = readable
        .into_iter()
        .filter(|c| c.started_at >= since)
        .map(|c| {
            let model = (c.kind == "model").then_some((
                c.input_tokens,
                c.output_tokens,
                c.cost,
                c.name,
                c.cached,
            ));
            (c.call_id, model)
        })
        .collect();
    // Every span the reader may read, by trace: all that is listed, linked to or counted comes from these.
    let by_trace = store.otel_span_heads(scope, since, reads).await?;
    crate::phases::mark("otel span heads read");
    let links: HashMap<&str, Vec<Link>> = by_trace
        .iter()
        .map(|(trace, spans)| (trace.as_str(), links_of(trace, spans)))
        .filter(|(_, links)| !links.is_empty())
        .collect();
    let row = |trace: &str, spans: &[crate::otel_spans::SpanRow]| -> Value {
        let mut row = listed_row(trace, spans, &usage);
        // Sessions that share a trace (a `claude -p` run from inside another session carries its trace on): each
        // session's part as a row of its own says it, so none is credited another's calls.
        if let Some(parts) = by_session(spans) {
            row["sessions"] = parts
                .iter()
                .map(|(id, part)| {
                    let r = listed_row(trace, part, &usage);
                    let mut one = json!({});
                    for k in [
                        "spans",
                        "calls",
                        "tools",
                        "input_tokens",
                        "output_tokens",
                        "cost",
                        "started_at",
                        "duration_ms",
                    ] {
                        one[k] = r[k].clone();
                    }
                    (id.clone(), one)
                })
                .collect::<serde_json::Map<String, Value>>()
                .into();
        }
        let named = links.get(trace).map(Vec::as_slice).unwrap_or_default();
        row["links"] = json!(links_json(named, |t| by_trace.contains_key(t)));
        row
    };
    // Of one service: its spans alone, as the trace is listed for it.
    let of_service = |spans: &[crate::otel_spans::SpanRow]| -> Vec<crate::otel_spans::SpanRow> {
        let of = |s: &&crate::otel_spans::SpanRow| narrow.service.is_none_or(|v| s.service == v);
        spans.iter().filter(of).cloned().collect()
    };
    // The traces listed, each by when it started (to the millisecond its row says): a row is made for the few the
    // list holds, and let go at once where only its words are looked at, never kept for every trace of the window.
    let mut found: Vec<(i64, &str)> = Vec::new();
    for (trace, spans) in &by_trace {
        let spans = of_service(spans);
        let Some(start) = spans.iter().map(|s| s.started_at).min() else {
            continue;
        };
        if narrow.session.is_some() || narrow.q.is_some() {
            let row = row(trace, &spans);
            if !(narrow.session.is_none_or(|id| {
                row["session"].as_str() == Some(id) || row["sessions"].get(id).is_some()
            }) && narrow.q.is_none_or(|q| row_says(&row, q)))
            {
                continue;
            }
        }
        found.push((start.max(0) / 1000, trace));
    }
    // One session's in the order they ran, any other list newest first.
    match narrow.session {
        Some(_) => found.sort_by_key(|(start, _)| *start),
        None => found.sort_by_key(|(start, _)| std::cmp::Reverse(*start)),
    }
    let total = found.len();
    found.truncate(MAX_TRACES);
    let list: Vec<Value> = found
        .iter()
        .map(|(_, trace)| row(trace, &of_service(&by_trace[*trace])))
        .collect();
    let Some(session) = narrow.session else {
        return Ok(json!({"days": days, "traces": list, "total": total}));
    };
    // With the traces linked to them either way, and on from those.
    let started = |v: &Value| v["started_at"].as_str().unwrap_or_default().to_string();
    let of_session: HashSet<&str> = list.iter().filter_map(|v| v["trace_id"].as_str()).collect();
    let mut reached: HashSet<&str> = HashSet::new();
    let mut frontier: Vec<&str> = of_session.iter().copied().collect();
    while let Some(at) = frontier.pop() {
        let to = links
            .get(at)
            .into_iter()
            .flatten()
            .map(|l| l.trace.as_str());
        let from = links
            .iter()
            .filter(|(_, named)| named.iter().any(|l| l.trace == at))
            .map(|(t, _)| *t);
        for next in to.chain(from) {
            if reached.len() < MAX_TRACES
                && !of_session.contains(next)
                && let Some((known, _)) = by_trace.get_key_value(next)
                && reached.insert(known.as_str())
            {
                frontier.push(known.as_str());
            }
        }
    }
    let mut linked: Vec<Value> = reached.iter().map(|t| row(t, &by_trace[*t])).collect();
    linked.sort_by_key(started);
    Ok(json!({"days": days, "session": session, "traces": list, "total": total, "linked": linked}))
}

/// The most days back the traces that link to a trace are looked for: as far as a list of traces goes.
const LINKED_DAYS: i64 = 30;

/// `/browse {op: "otel_trace", trace_id, linked_from?, spans?}`: every span of one trace that `who` may read, whole, as it
/// was sent (OTLP JSON: `span`, with its `resource` and `scope`), in start order, each with the episode it is read
/// through; the trace's kind as its list says it ([`trace_kind`]; none where no span is theirs to read) and its
/// session ([`session_of`]). A span two senders sent (the same ids under other readers) is listed once per copy
/// the reader may read.
///
/// Its links both ways, each with the linked trace as a list says it and what the link is (`kind`): `links.to`,
/// the traces its spans link to, and, asked for with `linked_from: true` (it reads the heads of the last
/// [`LINKED_DAYS`] days' spans), `links.from`, the traces that link to it. Only a trace a span of which the
/// reader may read is among them, read where its episode is as every span is; a link to any other is left out of
/// the span's own `links` too, as if it had never been made. With `spans: false` the answer holds no span: what
/// a page that has the trace asks for its links with.
pub async fn trace(
    store: &crate::Store,
    scope: &crate::Scope,
    who: &crate::Principal,
    req: &Value,
) -> Result<Value> {
    let id = req["trace_id"]
        .as_str()
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| t.len() == 32 && t.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| crate::browse::bad("trace_id is a trace's id: 32 hex digits"))?;
    let linked_from = match &req["linked_from"] {
        Value::Null => false,
        v => v
            .as_bool()
            .ok_or_else(|| crate::browse::bad("linked_from is true or false"))?,
    };
    let with_spans = match &req["spans"] {
        Value::Null => true,
        v => v
            .as_bool()
            .ok_or_else(|| crate::browse::bad("spans is true or false"))?,
    };
    let vis = store.visibility(scope, crate::MAIN).await?;
    let mut spans: Vec<Value> = Vec::new();
    let (mut truncated, mut bytes) = (false, 0usize);
    // The spans this reader may read: the trace's kind is theirs to say, as its list says it.
    let mine: Vec<crate::otel_spans::SpanRow> = store
        .otel_trace_spans(scope, &id)
        .await?
        .into_iter()
        .filter(|s| vis.can_see_episode(&s.episode, who))
        .collect();
    let ids: HashSet<&str> = mine.iter().map(|s| s.span_id.as_str()).collect();
    let root = mine
        .iter()
        .find(|s| !ids.contains(s.parent_span_id.as_str()))
        .or(mine.first());
    // Read whole, each span says itself whether it is a model call or a tool run, however long ago it was stored.
    let acts = {
        let whole: Vec<Span> = mine.iter().filter_map(stored).collect();
        whole.iter().any(Span::is_call)
            && whole
                .iter()
                .any(|s| !s.is_call() && (s.is_tool() || s.op() == "invoke_agent"))
    };
    let kind = root.map(|root| trace_kind(root, &mine, acts).0);
    let session = root.and_then(|root| session_of(root, &mine));
    // Its model calls given an answer an earlier call made (`cached` on the span): no model ran for them.
    let prefix = format!("{id}:");
    let cached: HashSet<String> = match with_spans {
        false => HashSet::new(),
        true => {
            let mut readable = store
                .otel_calls(scope, |e| vis.can_see_episode(e, who))
                .await?;
            crate::otel_calls::mark_cached(&mut readable);
            readable
                .into_iter()
                .filter(|c| c.cached)
                .filter_map(|c| c.call_id.strip_prefix(&prefix).map(str::to_string))
                .collect()
        }
    };
    for s in &mine {
        bytes += s.span.len() + s.resource.len() + s.scope.len();
        if spans.len() == MAX_TRACE_SPANS || bytes > MAX_TRACE_BYTES {
            truncated = true;
            break;
        }
        let parse = |t: &str| serde_json::from_str::<Value>(t).unwrap_or(Value::Null);
        spans.push(json!({
            "episode": s.episode,
            "span": parse(&s.span),
            "resource": parse(&s.resource),
            "scope": parse(&s.scope),
        }));
        if cached.contains(s.span_id.as_str()) {
            spans.last_mut().expect("pushed")["cached"] = json!(true);
        }
    }
    // The traces its spans link to, as the spans themselves say (so a span stored before links were kept beside
    // it says its links too): each read as any trace is, and one no span of which is the reader's dropped from
    // the span that names it.
    let lower = |v: &Value| v.as_str().unwrap_or_default().to_ascii_lowercase();
    let mut named: Vec<Link> = Vec::new();
    for s in &spans {
        for l in s["span"]["links"].as_array().into_iter().flatten() {
            let kind = l["attributes"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|a| a["key"] == memstore_core::genai_trace::LINK_KIND)
                .and_then(|a| a["value"]["stringValue"].as_str())
                .unwrap_or_default();
            let link = Link {
                trace: lower(&l["traceId"]),
                span: lower(&l["spanId"]),
                kind: kind.chars().take(MAX_LINK_KIND).collect(),
            };
            if link.trace != id && !named.iter().any(|n| n.trace == link.trace) {
                named.push(link);
            }
        }
    }
    let none = Usage::new();
    let mut to: Vec<Value> = Vec::new();
    let mut readable: HashSet<String> = HashSet::from([id.clone()]);
    // Past the most links a trace is read with, the rest are left out, as one not theirs to read is.
    for l in named.iter().take(MAX_LISTED_LINKS) {
        let theirs: Vec<crate::otel_spans::SpanRow> = store
            .otel_trace_spans(scope, &l.trace)
            .await?
            .into_iter()
            .filter(|s| vis.can_see_episode(&s.episode, who))
            .collect();
        if theirs.is_empty() {
            continue;
        }
        readable.insert(l.trace.clone());
        to.push(json!({
            "kind": l.kind,
            "span_id": l.span,
            "trace": listed_row(&l.trace, &theirs, &none),
        }));
    }
    for s in &mut spans {
        if let Some(links) = s["span"]["links"].as_array_mut() {
            links.retain(|l| readable.contains(&lower(&l["traceId"])));
            if links.is_empty()
                && let Some(span) = s["span"].as_object_mut()
            {
                span.remove("links");
            }
        }
    }
    // The traces that link to it: found among the heads of the spans the reader may read.
    let from = match linked_from && !mine.is_empty() {
        false => None,
        true => {
            let since = crate::now_micros() - LINKED_DAYS * 86_400_000_000;
            let mut by_trace = store
                .otel_span_heads(scope, since, |e| vis.can_see_episode(e, who))
                .await?;
            by_trace.remove(id.as_str());
            let mut from: Vec<Value> = by_trace
                .iter()
                .filter_map(|(trace, theirs)| {
                    let link = links_of(trace, theirs)
                        .into_iter()
                        .find(|l| l.trace == id)?;
                    Some(json!({
                        "kind": link.kind,
                        "span_id": link.span,
                        "trace": listed_row(trace, theirs, &none),
                    }))
                })
                .collect();
            from.sort_by_key(|v| {
                v["trace"]["started_at"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            });
            from.truncate(MAX_TRACES);
            Some(from)
        }
    };
    if !with_spans {
        spans.clear();
    }
    Ok(json!({
        "trace_id": id,
        "kind": kind,
        "session": session,
        "links": {"to": to, "from": from},
        "spans": spans,
        "truncated": truncated,
    }))
}
