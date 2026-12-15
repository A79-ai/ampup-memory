//! OpenTelemetry logs in: `POST /v1/logs`, the OTLP/HTTP export of an agent's log events, read as the words of the
//! traces they happened in.
//!
//! Some agents put a turn's words in log events, not in its spans. Claude Code is one: its spans carry the prompt,
//! each model call's numbers and each tool's call and output, but what the model answered goes out only as an
//! `assistant_response` log event (`OTEL_LOG_ASSISTANT_RESPONSES`), with the prompt as a `user_prompt` one beside it.
//! Each such event names the trace and the span it happened in, so it is read as a span of that trace: a span of no
//! length, at the event's time, under the span it names, carrying the event's attributes and its words as the GenAI
//! conventions' messages (`gen_ai.input.messages`, `gen_ai.output.messages`). The spans go through `/v1/traces` as
//! any export does ([`crate::otel`]): the same writes, readers, masking and limits, and the answer is read in the
//! conversation of its session.
//!
//! What is kept: an event with words (a prompt or an answer, in Claude Code's names, or GenAI messages already in
//! the conversations' attributes) that names its trace. Everything else an agent logs (a hook ran, a plugin loaded,
//! an MCP server connected; numbers its spans already carry) is taken and left out, as the traces are what is kept.
//! A log record is the same span however many times it is sent: its span id is a digest of its trace, its span, its
//! time and its words.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Where OTLP/HTTP sends logs.
pub const PATH: &str = "/v1/logs";

/// The logs messages of opentelemetry-proto, by their field numbers (`logs/v1`, `collector/logs/v1`).
pub mod lpb {
    use crate::otlp::pb::{AnyValue, InstrumentationScope, KeyValue, Resource};

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ExportLogsServiceRequest {
        #[prost(message, repeated, tag = "1")]
        pub resource_logs: Vec<ResourceLogs>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ResourceLogs {
        #[prost(message, optional, tag = "1")]
        pub resource: Option<Resource>,
        #[prost(message, repeated, tag = "2")]
        pub scope_logs: Vec<ScopeLogs>,
        #[prost(string, tag = "3")]
        pub schema_url: String,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ScopeLogs {
        #[prost(message, optional, tag = "1")]
        pub scope: Option<InstrumentationScope>,
        #[prost(message, repeated, tag = "2")]
        pub log_records: Vec<LogRecord>,
        #[prost(string, tag = "3")]
        pub schema_url: String,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct LogRecord {
        #[prost(fixed64, tag = "1")]
        pub time_unix_nano: u64,
        #[prost(fixed64, tag = "11")]
        pub observed_time_unix_nano: u64,
        #[prost(int32, tag = "2")]
        pub severity_number: i32,
        #[prost(string, tag = "3")]
        pub severity_text: String,
        #[prost(message, optional, tag = "5")]
        pub body: Option<AnyValue>,
        #[prost(message, repeated, tag = "6")]
        pub attributes: Vec<KeyValue>,
        #[prost(uint32, tag = "7")]
        pub dropped_attributes_count: u32,
        #[prost(fixed32, tag = "8")]
        pub flags: u32,
        #[prost(bytes = "vec", tag = "9")]
        pub trace_id: Vec<u8>,
        #[prost(bytes = "vec", tag = "10")]
        pub span_id: Vec<u8>,
        #[prost(string, tag = "12")]
        pub event_name: String,
    }
    /// The answer to a logs export: the same fields, by number, as a traces export's.
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ExportLogsServiceResponse {
        #[prost(message, optional, tag = "1")]
        pub partial_success: Option<ExportLogsPartialSuccess>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ExportLogsPartialSuccess {
        #[prost(int64, tag = "1")]
        pub rejected_log_records: i64,
        #[prost(string, tag = "2")]
        pub error_message: String,
    }
}

/// What a logs export came to: the traces export its kept events make (OTLP JSON), and how many records it held
/// and kept.
pub struct AsTraces {
    pub traces: Vec<u8>,
    pub records: usize,
    pub kept: usize,
}

/// A logs export (`raw`, gzipped or not, protobuf or OTLP JSON as `meta` says) as the traces export of the events
/// in it that carry words ([`AsTraces`]), in OTLP JSON.
pub fn as_traces(raw: &[u8], meta: &crate::otel::Meta) -> Result<AsTraces> {
    let raw = crate::otel::unzip(raw, meta.gzip)?;
    let mut logs: Value = match raw.iter().all(u8::is_ascii_whitespace) {
        true => json!({}),
        false if meta.protobuf => {
            let req: lpb::ExportLogsServiceRequest = prost::Message::decode(raw.as_slice())
                .context("body is not an OTLP protobuf logs export")?;
            let n: usize = req
                .resource_logs
                .iter()
                .flat_map(|r| &r.scope_logs)
                .map(|s| s.log_records.len())
                .sum();
            if n > MAX_RECORDS {
                bail!("{n} log records in one export: send at most {MAX_RECORDS} at a time");
            }
            json_of(&req)
        }
        false => serde_json::from_slice(&raw)
            .context("body is neither OTLP JSON nor, by its content type, protobuf")?,
    };
    drop(raw);
    // Counted before anything is converted: an export past the cap costs no more than its parse.
    let records: usize = items(&logs, &["resourceLogs", "resource_logs"])
        .flat_map(|rl| items(rl, &["scopeLogs", "scope_logs"]))
        .map(|sl| items(sl, &["logRecords", "log_records"]).count())
        .sum();
    if records > MAX_RECORDS {
        bail!("{records} log records in one export: send at most {MAX_RECORDS} at a time");
    }
    let mut kept = 0;
    let mut resource_spans = vec![];
    // Each resource and scope is moved, not copied: its records are taken out and only the spans go back in.
    for mut rl in take(&mut logs, &["resourceLogs", "resource_logs"]) {
        let mut scope_spans = vec![];
        for mut sl in take(&mut rl, &["scopeLogs", "scope_logs"]) {
            let spans: Vec<Value> = take(&mut sl, &["logRecords", "log_records"])
                .iter()
                .filter_map(span_of)
                .collect();
            kept += spans.len();
            if !spans.is_empty() {
                if let Some(o) = sl.as_object_mut() {
                    o.insert("spans".into(), Value::Array(spans));
                }
                scope_spans.push(sl);
            }
        }
        if !scope_spans.is_empty() {
            if let Some(o) = rl.as_object_mut() {
                o.insert("scopeSpans".into(), Value::Array(scope_spans));
            }
            resource_spans.push(rl);
        }
    }
    Ok(AsTraces {
        traces: json!({"resourceSpans": resource_spans})
            .to_string()
            .into_bytes(),
        records,
        kept,
    })
}

/// The most log records one export may carry.
const MAX_RECORDS: usize = 50_000;

/// The protobuf export as OTLP JSON, ids in hex.
fn json_of(req: &lpb::ExportLogsServiceRequest) -> Value {
    let resource_logs: Vec<Value> = req
        .resource_logs
        .iter()
        .map(|rl| {
            let mut r = crate::otlp::resource_json(rl.resource.as_ref(), &rl.schema_url);
            let scope_logs: Vec<Value> = rl
                .scope_logs
                .iter()
                .map(|sl| {
                    let mut s = crate::otlp::scope_json(sl.scope.as_ref(), &sl.schema_url);
                    let records: Vec<Value> = sl
                        .log_records
                        .iter()
                        .map(|l| {
                            json!({
                                "timeUnixNano": l.time_unix_nano.to_string(),
                                "observedTimeUnixNano": l.observed_time_unix_nano.to_string(),
                                "traceId": crate::otlp::hex(&l.trace_id),
                                "spanId": crate::otlp::hex(&l.span_id),
                                "eventName": l.event_name,
                                "body": l.body.as_ref().map(crate::otlp::any_json).unwrap_or(Value::Null),
                                "attributes": crate::otlp::kvs_json(&l.attributes),
                            })
                        })
                        .collect();
                    s["logRecords"] = Value::Array(records);
                    s
                })
                .collect();
            r["scopeLogs"] = Value::Array(scope_logs);
            r
        })
        .collect();
    json!({"resourceLogs": resource_logs})
}

/// A log record as the span it is read as (OTLP JSON), or None where it carries no words or names no trace.
fn span_of(r: &Value) -> Option<Value> {
    let trace = text(field(r, &["traceId", "trace_id"]))?;
    let parent = text(field(r, &["spanId", "span_id"])).unwrap_or_default();
    let mut attrs: Vec<Value> = items(r, &["attributes"]).cloned().collect();
    let attr = |k: &str| {
        attrs
            .iter()
            .find(|a| a["key"] == k)
            .and_then(|a| a["value"].as_object()?.values().next()?.as_str())
            .map(str::to_string)
    };
    let event = text(field(r, &["eventName", "event_name"]))
        .or_else(|| attr("event.name"))
        .or_else(|| text(field(field(r, &["body"]), &["stringValue", "string_value"])))
        .unwrap_or_else(|| "log".into());
    let short = event.rsplit('.').next().unwrap_or(&event).to_string();
    // Its words, as the GenAI conventions' messages: Claude Code's prompt and answer, or messages it already says so.
    let said = |role: &str, words: String| {
        json!([{"role": role, "parts": [{"type": "text", "content": words}]}]).to_string()
    };
    let words = match short.as_str() {
        "user_prompt" => attr("prompt").map(|p| ("gen_ai.input.messages", said("user", p))),
        "assistant_response" => {
            attr("response").map(|a| ("gen_ai.output.messages", said("assistant", a)))
        }
        _ => None,
    };
    let has_messages = attrs
        .iter()
        .any(|a| a["key"] == "gen_ai.input.messages" || a["key"] == "gen_ai.output.messages");
    if words.is_none() && !has_messages {
        return None;
    }
    let sequence = attr("event.sequence").unwrap_or_default();
    if let Some((k, v)) = &words {
        attrs.push(json!({"key": k, "value": {"stringValue": v}}));
    }
    attrs.push(json!({"key": crate::otel::LOG_EVENT, "value": {"boolValue": true}}));
    let at = field(r, &["timeUnixNano", "time_unix_nano"]);
    let at = match crate::otlp::u64_text(at) {
        0 => crate::otlp::u64_text(field(
            r,
            &["observedTimeUnixNano", "observed_time_unix_nano"],
        )),
        t => t,
    };
    // The same record is the same span: its id a digest of where and when it happened and what it said.
    let mut h = Sha256::new();
    for part in [
        trace.as_str(),
        parent.as_str(),
        &at.to_string(),
        &event,
        &sequence,
        &words.as_ref().map(|w| w.1.clone()).unwrap_or_default(),
    ] {
        h.update(part.as_bytes());
        h.update([0]);
    }
    let id = crate::otlp::hex(&h.finalize()[..8]);
    Some(json!({
        "traceId": trace,
        "spanId": id,
        "parentSpanId": parent,
        "name": event,
        "kind": 1,
        "startTimeUnixNano": at.to_string(),
        "endTimeUnixNano": at.to_string(),
        "attributes": attrs,
    }))
}

/// OTLP's answer to a logs export, from what its traces came to: success, or the records not stored and why.
pub fn reply(
    built: &crate::otel::Built,
    meta: &crate::otel::Meta,
) -> hyper::Response<http_body_util::Full<bytes::Bytes>> {
    let note = match built.rejected {
        0 => String::new(),
        n => format!(
            "{n} log record{} not stored: {}",
            if n == 1 { "" } else { "s" },
            built.why
        ),
    };
    let (body, kind) = match meta.protobuf {
        true => {
            let r = lpb::ExportLogsServiceResponse {
                partial_success: (!note.is_empty()).then_some(lpb::ExportLogsPartialSuccess {
                    rejected_log_records: built.rejected as i64,
                    error_message: note,
                }),
            };
            (prost::Message::encode_to_vec(&r), "application/x-protobuf")
        }
        false => {
            let v = match note.is_empty() {
                true => json!({}),
                false => json!({"partialSuccess": {
                    "rejectedLogRecords": built.rejected.to_string(),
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

static NULL: Value = Value::Null;

fn field<'a>(v: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter().find_map(|k| v.get(*k)).unwrap_or(&NULL)
}

fn items<'a>(v: &'a Value, keys: &[&str]) -> impl Iterator<Item = &'a Value> {
    field(v, keys).as_array().into_iter().flatten()
}

/// The array under the first of `keys` that `v` has, taken out of it, by the rule [`field`] reads it with (so what
/// is counted is what is converted); every naming is removed.
fn take(v: &mut Value, keys: &[&str]) -> Vec<Value> {
    let Some(o) = v.as_object_mut() else {
        return vec![];
    };
    let first = keys.iter().find(|k| o.contains_key(**k)).copied();
    let out = match first.and_then(|k| o.remove(k)) {
        Some(Value::Array(a)) => a,
        _ => vec![],
    };
    for k in keys {
        o.remove(*k);
    }
    out
}

/// A non-empty string.
fn text(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}
