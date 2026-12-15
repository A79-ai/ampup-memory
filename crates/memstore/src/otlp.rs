//! OTLP trace messages, whole: every field of opentelemetry-proto's `trace/v1` (resources, scopes, spans with their
//! parents, kinds, flags, trace state, events, links, status and dropped counts, attributes of any value kind) as
//! [`pb`], read from the protobuf wire or from OTLP JSON ([`request_from_json`]), and written back as OTLP JSON
//! ([`span_json`], [`resource_json`], [`scope_json`]) the way the protobuf-to-JSON mapping writes it: lowerCamelCase
//! names, ids in hex, 64-bit integers and times as strings, bytes in base64, enums as their numbers. A span read in
//! either form and written back reads in again as the same message, so what is stored of it is all it carried.

use anyhow::{Context, Result};
use base64::Engine as _;
use serde_json::{Map, Value, json};

/// The trace messages of opentelemetry-proto, by their field numbers.
pub mod pb {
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
        #[prost(string, tag = "3")]
        pub schema_url: String,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Resource {
        #[prost(message, repeated, tag = "1")]
        pub attributes: Vec<KeyValue>,
        #[prost(uint32, tag = "2")]
        pub dropped_attributes_count: u32,
        #[prost(message, repeated, tag = "3")]
        pub entity_refs: Vec<EntityRef>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct EntityRef {
        #[prost(string, tag = "1")]
        pub schema_url: String,
        #[prost(string, tag = "2")]
        pub r#type: String,
        #[prost(string, repeated, tag = "3")]
        pub id_keys: Vec<String>,
        #[prost(string, repeated, tag = "4")]
        pub description_keys: Vec<String>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct ScopeSpans {
        #[prost(message, optional, tag = "1")]
        pub scope: Option<InstrumentationScope>,
        #[prost(message, repeated, tag = "2")]
        pub spans: Vec<Span>,
        #[prost(string, tag = "3")]
        pub schema_url: String,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct InstrumentationScope {
        #[prost(string, tag = "1")]
        pub name: String,
        #[prost(string, tag = "2")]
        pub version: String,
        #[prost(message, repeated, tag = "3")]
        pub attributes: Vec<KeyValue>,
        #[prost(uint32, tag = "4")]
        pub dropped_attributes_count: u32,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Span {
        #[prost(bytes = "vec", tag = "1")]
        pub trace_id: Vec<u8>,
        #[prost(bytes = "vec", tag = "2")]
        pub span_id: Vec<u8>,
        #[prost(string, tag = "3")]
        pub trace_state: String,
        #[prost(bytes = "vec", tag = "4")]
        pub parent_span_id: Vec<u8>,
        #[prost(fixed32, tag = "16")]
        pub flags: u32,
        #[prost(string, tag = "5")]
        pub name: String,
        #[prost(int32, tag = "6")]
        pub kind: i32,
        #[prost(fixed64, tag = "7")]
        pub start_time_unix_nano: u64,
        #[prost(fixed64, tag = "8")]
        pub end_time_unix_nano: u64,
        #[prost(message, repeated, tag = "9")]
        pub attributes: Vec<KeyValue>,
        #[prost(uint32, tag = "10")]
        pub dropped_attributes_count: u32,
        #[prost(message, repeated, tag = "11")]
        pub events: Vec<Event>,
        #[prost(uint32, tag = "12")]
        pub dropped_events_count: u32,
        #[prost(message, repeated, tag = "13")]
        pub links: Vec<Link>,
        #[prost(uint32, tag = "14")]
        pub dropped_links_count: u32,
        #[prost(message, optional, tag = "15")]
        pub status: Option<Status>,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Event {
        #[prost(fixed64, tag = "1")]
        pub time_unix_nano: u64,
        #[prost(string, tag = "2")]
        pub name: String,
        #[prost(message, repeated, tag = "3")]
        pub attributes: Vec<KeyValue>,
        #[prost(uint32, tag = "4")]
        pub dropped_attributes_count: u32,
    }
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Link {
        #[prost(bytes = "vec", tag = "1")]
        pub trace_id: Vec<u8>,
        #[prost(bytes = "vec", tag = "2")]
        pub span_id: Vec<u8>,
        #[prost(string, tag = "3")]
        pub trace_state: String,
        #[prost(message, repeated, tag = "4")]
        pub attributes: Vec<KeyValue>,
        #[prost(uint32, tag = "5")]
        pub dropped_attributes_count: u32,
        #[prost(fixed32, tag = "6")]
        pub flags: u32,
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

use pb::any_value::Value as V;

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    let s = s.trim();
    match s.len().is_multiple_of(2) && s.bytes().all(|c| c.is_ascii_hexdigit()) {
        true => (0..s.len())
            .step_by(2)
            .filter_map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
            .collect(),
        // Not hex: some senders write ids in base64, as the generic protobuf-to-JSON mapping writes bytes.
        false => base64::engine::general_purpose::STANDARD
            .decode(s)
            .unwrap_or_default(),
    }
}

// OTLP JSON in: either naming of each field, numbers as strings or numbers, enums as numbers or names.

static NULL: Value = Value::Null;

fn field<'a>(v: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter().find_map(|k| v.get(*k)).unwrap_or(&NULL)
}

fn items<'a>(v: &'a Value, keys: &[&str]) -> impl Iterator<Item = &'a Value> {
    field(v, keys).as_array().into_iter().flatten()
}

fn string(v: &Value, keys: &[&str]) -> String {
    field(v, keys).as_str().unwrap_or_default().to_string()
}

/// A 64-bit number written as a string or a number (0 where it is neither).
pub fn u64_text(v: &Value) -> u64 {
    u64_of(v)
}

fn u64_of(v: &Value) -> u64 {
    match v {
        Value::String(s) => s.trim().parse().unwrap_or(0),
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f as u64))
            .unwrap_or(0),
        _ => 0,
    }
}

fn i64_of(v: &Value) -> i64 {
    match v {
        Value::String(s) => s.trim().parse().unwrap_or(0),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        _ => 0,
    }
}

fn u32_of(v: &Value, keys: &[&str]) -> u32 {
    u64_of(field(v, keys)) as u32
}

/// An enum's number, written as its number or its name (`SPAN_KIND_SERVER`, `STATUS_CODE_ERROR`).
fn enum_of(v: &Value, names: &[&str]) -> i32 {
    match v {
        Value::String(s) => names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(s.trim()))
            .map_or_else(|| s.trim().parse().unwrap_or(0), |p| p as i32),
        other => i64_of(other) as i32,
    }
}

const SPAN_KINDS: [&str; 6] = [
    "SPAN_KIND_UNSPECIFIED",
    "SPAN_KIND_INTERNAL",
    "SPAN_KIND_SERVER",
    "SPAN_KIND_CLIENT",
    "SPAN_KIND_PRODUCER",
    "SPAN_KIND_CONSUMER",
];
const STATUS_CODES: [&str; 3] = ["STATUS_CODE_UNSET", "STATUS_CODE_OK", "STATUS_CODE_ERROR"];

fn kvs(v: &Value, keys: &[&str]) -> Vec<pb::KeyValue> {
    items(v, keys)
        .map(|kv| pb::KeyValue {
            key: string(kv, &["key"]),
            value: kv.get("value").map(any_from_json),
        })
        .collect()
}

fn any_from_json(v: &Value) -> pb::AnyValue {
    let get = |k: &[&str]| k.iter().find_map(|k| v.get(*k));
    let value = if let Some(s) = get(&["stringValue", "string_value"]) {
        Some(V::StringValue(s.as_str().unwrap_or_default().to_string()))
    } else if let Some(b) = get(&["boolValue", "bool_value"]) {
        Some(V::BoolValue(match b {
            Value::Bool(b) => *b,
            Value::String(s) => s == "true",
            _ => false,
        }))
    } else if let Some(i) = get(&["intValue", "int_value"]) {
        Some(V::IntValue(i64_of(i)))
    } else if let Some(d) = get(&["doubleValue", "double_value"]) {
        Some(V::DoubleValue(match d {
            Value::String(s) => match s.as_str() {
                "NaN" => f64::NAN,
                "Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                s => s.parse().unwrap_or(0.0),
            },
            other => other.as_f64().unwrap_or(0.0),
        }))
    } else if let Some(a) = get(&["arrayValue", "array_value"]) {
        Some(V::ArrayValue(pb::ArrayValue {
            values: items(a, &["values"]).map(any_from_json).collect(),
        }))
    } else if let Some(kv) = get(&["kvlistValue", "kvlist_value"]) {
        Some(V::KvlistValue(pb::KeyValueList {
            values: kvs(kv, &["values"]),
        }))
    } else {
        get(&["bytesValue", "bytes_value"]).map(|b| {
            V::BytesValue(
                base64::engine::general_purpose::STANDARD
                    .decode(b.as_str().unwrap_or_default())
                    .unwrap_or_default(),
            )
        })
    };
    pb::AnyValue { value }
}

fn status_from_json(v: &Value) -> Option<pb::Status> {
    v.is_object().then(|| pb::Status {
        message: string(v, &["message"]),
        code: enum_of(field(v, &["code"]), &STATUS_CODES),
    })
}

fn span_from_json(s: &Value) -> pb::Span {
    pb::Span {
        trace_id: unhex(
            field(s, &["traceId", "trace_id"])
                .as_str()
                .unwrap_or_default(),
        ),
        span_id: unhex(
            field(s, &["spanId", "span_id"])
                .as_str()
                .unwrap_or_default(),
        ),
        trace_state: string(s, &["traceState", "trace_state"]),
        parent_span_id: unhex(
            field(s, &["parentSpanId", "parent_span_id"])
                .as_str()
                .unwrap_or_default(),
        ),
        flags: u32_of(s, &["flags"]),
        name: string(s, &["name"]),
        kind: enum_of(field(s, &["kind"]), &SPAN_KINDS),
        start_time_unix_nano: u64_of(field(s, &["startTimeUnixNano", "start_time_unix_nano"])),
        end_time_unix_nano: u64_of(field(s, &["endTimeUnixNano", "end_time_unix_nano"])),
        attributes: kvs(s, &["attributes"]),
        dropped_attributes_count: u32_of(
            s,
            &["droppedAttributesCount", "dropped_attributes_count"],
        ),
        events: items(s, &["events"])
            .map(|e| pb::Event {
                time_unix_nano: u64_of(field(e, &["timeUnixNano", "time_unix_nano"])),
                name: string(e, &["name"]),
                attributes: kvs(e, &["attributes"]),
                dropped_attributes_count: u32_of(
                    e,
                    &["droppedAttributesCount", "dropped_attributes_count"],
                ),
            })
            .collect(),
        dropped_events_count: u32_of(s, &["droppedEventsCount", "dropped_events_count"]),
        links: items(s, &["links"])
            .map(|l| pb::Link {
                trace_id: unhex(
                    field(l, &["traceId", "trace_id"])
                        .as_str()
                        .unwrap_or_default(),
                ),
                span_id: unhex(
                    field(l, &["spanId", "span_id"])
                        .as_str()
                        .unwrap_or_default(),
                ),
                trace_state: string(l, &["traceState", "trace_state"]),
                attributes: kvs(l, &["attributes"]),
                dropped_attributes_count: u32_of(
                    l,
                    &["droppedAttributesCount", "dropped_attributes_count"],
                ),
                flags: u32_of(l, &["flags"]),
            })
            .collect(),
        dropped_links_count: u32_of(s, &["droppedLinksCount", "dropped_links_count"]),
        status: status_from_json(field(s, &["status"])),
    }
}

/// An OTLP JSON export as the protobuf message it stands for.
pub fn request_from_json(raw: &[u8]) -> Result<pb::ExportTraceServiceRequest> {
    let v: Value = serde_json::from_slice(raw)
        .context("body is neither OTLP JSON nor, by its content type, protobuf")?;
    Ok(pb::ExportTraceServiceRequest {
        resource_spans: items(&v, &["resourceSpans", "resource_spans"])
            .map(|r| {
                let res = field(r, &["resource"]);
                pb::ResourceSpans {
                    resource: res.is_object().then(|| pb::Resource {
                        attributes: kvs(res, &["attributes"]),
                        dropped_attributes_count: u32_of(
                            res,
                            &["droppedAttributesCount", "dropped_attributes_count"],
                        ),
                        entity_refs: items(res, &["entityRefs", "entity_refs"])
                            .map(|e| pb::EntityRef {
                                schema_url: string(e, &["schemaUrl", "schema_url"]),
                                r#type: string(e, &["type"]),
                                id_keys: items(e, &["idKeys", "id_keys"])
                                    .filter_map(|k| k.as_str().map(String::from))
                                    .collect(),
                                description_keys: items(
                                    e,
                                    &["descriptionKeys", "description_keys"],
                                )
                                .filter_map(|k| k.as_str().map(String::from))
                                .collect(),
                            })
                            .collect(),
                    }),
                    scope_spans: items(r, &["scopeSpans", "scope_spans"])
                        .map(|ss| {
                            let sc = field(ss, &["scope"]);
                            pb::ScopeSpans {
                                scope: sc.is_object().then(|| pb::InstrumentationScope {
                                    name: string(sc, &["name"]),
                                    version: string(sc, &["version"]),
                                    attributes: kvs(sc, &["attributes"]),
                                    dropped_attributes_count: u32_of(
                                        sc,
                                        &["droppedAttributesCount", "dropped_attributes_count"],
                                    ),
                                }),
                                spans: items(ss, &["spans"]).map(span_from_json).collect(),
                                schema_url: string(ss, &["schemaUrl", "schema_url"]),
                            }
                        })
                        .collect(),
                    schema_url: string(r, &["schemaUrl", "schema_url"]),
                }
            })
            .collect(),
    })
}

// OTLP JSON out: the protobuf-to-JSON mapping, fields at their defaults left out as it leaves them out.

fn put(m: &mut Map<String, Value>, k: &str, v: Value, default: bool) {
    if !default {
        m.insert(k.into(), v);
    }
}

pub fn any_json(v: &pb::AnyValue) -> Value {
    match &v.value {
        Some(V::StringValue(s)) => json!({"stringValue": s}),
        Some(V::BoolValue(b)) => json!({"boolValue": b}),
        Some(V::IntValue(i)) => json!({"intValue": i.to_string()}),
        Some(V::DoubleValue(d)) => json!({"doubleValue": match d {
            d if d.is_nan() => json!("NaN"),
            d if *d == f64::INFINITY => json!("Infinity"),
            d if *d == f64::NEG_INFINITY => json!("-Infinity"),
            d => json!(d),
        }}),
        Some(V::ArrayValue(a)) => {
            json!({"arrayValue": {"values": a.values.iter().map(any_json).collect::<Vec<_>>()}})
        }
        Some(V::KvlistValue(kv)) => json!({"kvlistValue": {"values": kvs_json(&kv.values)}}),
        Some(V::BytesValue(b)) => {
            json!({"bytesValue": base64::engine::general_purpose::STANDARD.encode(b)})
        }
        None => json!({}),
    }
}

pub fn kvs_json(kvs: &[pb::KeyValue]) -> Vec<Value> {
    kvs.iter()
        .map(|kv| {
            let mut m = Map::new();
            m.insert("key".into(), json!(kv.key));
            if let Some(v) = &kv.value {
                m.insert("value".into(), any_json(v));
            }
            Value::Object(m)
        })
        .collect()
}

fn attrs_into(m: &mut Map<String, Value>, attrs: &[pb::KeyValue], dropped: u32) {
    put(m, "attributes", json!(kvs_json(attrs)), attrs.is_empty());
    put(m, "droppedAttributesCount", json!(dropped), dropped == 0);
}

/// A span as OTLP JSON.
pub fn span_json(s: &pb::Span) -> Value {
    let mut m = Map::new();
    put(
        &mut m,
        "traceId",
        json!(hex(&s.trace_id)),
        s.trace_id.is_empty(),
    );
    put(
        &mut m,
        "spanId",
        json!(hex(&s.span_id)),
        s.span_id.is_empty(),
    );
    put(
        &mut m,
        "traceState",
        json!(s.trace_state),
        s.trace_state.is_empty(),
    );
    put(
        &mut m,
        "parentSpanId",
        json!(hex(&s.parent_span_id)),
        s.parent_span_id.is_empty(),
    );
    put(&mut m, "flags", json!(s.flags), s.flags == 0);
    put(&mut m, "name", json!(s.name), s.name.is_empty());
    put(&mut m, "kind", json!(s.kind), s.kind == 0);
    put(
        &mut m,
        "startTimeUnixNano",
        json!(s.start_time_unix_nano.to_string()),
        s.start_time_unix_nano == 0,
    );
    put(
        &mut m,
        "endTimeUnixNano",
        json!(s.end_time_unix_nano.to_string()),
        s.end_time_unix_nano == 0,
    );
    attrs_into(&mut m, &s.attributes, s.dropped_attributes_count);
    let events: Vec<Value> = s
        .events
        .iter()
        .map(|e| {
            let mut m = Map::new();
            put(
                &mut m,
                "timeUnixNano",
                json!(e.time_unix_nano.to_string()),
                e.time_unix_nano == 0,
            );
            put(&mut m, "name", json!(e.name), e.name.is_empty());
            attrs_into(&mut m, &e.attributes, e.dropped_attributes_count);
            Value::Object(m)
        })
        .collect();
    put(&mut m, "events", json!(events), events.is_empty());
    put(
        &mut m,
        "droppedEventsCount",
        json!(s.dropped_events_count),
        s.dropped_events_count == 0,
    );
    let links: Vec<Value> = s
        .links
        .iter()
        .map(|l| {
            let mut m = Map::new();
            put(
                &mut m,
                "traceId",
                json!(hex(&l.trace_id)),
                l.trace_id.is_empty(),
            );
            put(
                &mut m,
                "spanId",
                json!(hex(&l.span_id)),
                l.span_id.is_empty(),
            );
            put(
                &mut m,
                "traceState",
                json!(l.trace_state),
                l.trace_state.is_empty(),
            );
            attrs_into(&mut m, &l.attributes, l.dropped_attributes_count);
            put(&mut m, "flags", json!(l.flags), l.flags == 0);
            Value::Object(m)
        })
        .collect();
    put(&mut m, "links", json!(links), links.is_empty());
    put(
        &mut m,
        "droppedLinksCount",
        json!(s.dropped_links_count),
        s.dropped_links_count == 0,
    );
    if let Some(st) = &s.status {
        let mut sm = Map::new();
        put(&mut sm, "message", json!(st.message), st.message.is_empty());
        put(&mut sm, "code", json!(st.code), st.code == 0);
        m.insert("status".into(), Value::Object(sm));
    }
    Value::Object(m)
}

/// A span's resource as OTLP JSON, with the resource spans' schema URL (`schemaUrl`) beside it.
pub fn resource_json(r: Option<&pb::Resource>, schema_url: &str) -> Value {
    let mut m = Map::new();
    if let Some(r) = r {
        let mut rm = Map::new();
        attrs_into(&mut rm, &r.attributes, r.dropped_attributes_count);
        let refs: Vec<Value> = r
            .entity_refs
            .iter()
            .map(|e| {
                let mut m = Map::new();
                put(
                    &mut m,
                    "schemaUrl",
                    json!(e.schema_url),
                    e.schema_url.is_empty(),
                );
                put(&mut m, "type", json!(e.r#type), e.r#type.is_empty());
                put(&mut m, "idKeys", json!(e.id_keys), e.id_keys.is_empty());
                put(
                    &mut m,
                    "descriptionKeys",
                    json!(e.description_keys),
                    e.description_keys.is_empty(),
                );
                Value::Object(m)
            })
            .collect();
        put(&mut rm, "entityRefs", json!(refs), refs.is_empty());
        m.insert("resource".into(), Value::Object(rm));
    }
    put(
        &mut m,
        "schemaUrl",
        json!(schema_url),
        schema_url.is_empty(),
    );
    Value::Object(m)
}

/// A span's instrumentation scope as OTLP JSON, with the scope spans' schema URL (`schemaUrl`) beside it.
pub fn scope_json(s: Option<&pb::InstrumentationScope>, schema_url: &str) -> Value {
    let mut m = Map::new();
    if let Some(s) = s {
        let mut sm = Map::new();
        put(&mut sm, "name", json!(s.name), s.name.is_empty());
        put(&mut sm, "version", json!(s.version), s.version.is_empty());
        attrs_into(&mut sm, &s.attributes, s.dropped_attributes_count);
        m.insert("scope".into(), Value::Object(sm));
    }
    put(
        &mut m,
        "schemaUrl",
        json!(schema_url),
        schema_url.is_empty(),
    );
    Value::Object(m)
}

/// How deep the request's attribute values nest (an array or key-value list in another is one deeper).
pub fn depth(req: &pb::ExportTraceServiceRequest) -> usize {
    fn any(v: &pb::AnyValue) -> usize {
        match &v.value {
            Some(V::ArrayValue(a)) => 1 + a.values.iter().map(any).max().unwrap_or(0),
            Some(V::KvlistValue(kv)) => 1 + kvs(&kv.values),
            _ => 0,
        }
    }
    fn kvs(kvs: &[pb::KeyValue]) -> usize {
        kvs.iter()
            .filter_map(|kv| kv.value.as_ref().map(any))
            .max()
            .unwrap_or(0)
    }
    let mut most = 0;
    for r in &req.resource_spans {
        most = most.max(r.resource.as_ref().map_or(0, |r| kvs(&r.attributes)));
        for ss in &r.scope_spans {
            most = most.max(ss.scope.as_ref().map_or(0, |s| kvs(&s.attributes)));
            for s in &ss.spans {
                most = most.max(kvs(&s.attributes));
                most = most.max(
                    s.events
                        .iter()
                        .map(|e| kvs(&e.attributes))
                        .max()
                        .unwrap_or(0),
                );
                most = most.max(
                    s.links
                        .iter()
                        .map(|l| kvs(&l.attributes))
                        .max()
                        .unwrap_or(0),
                );
            }
        }
    }
    most
}

/// Every text a request carries that a person or a program wrote, each replaced by `f(key, text)`: attribute values
/// at any depth (with the attribute's key; a bytes value as its text where it is UTF-8), names and versions, event
/// names, status messages, trace states, schema URLs and entity references (no key). Ids, times, counts and
/// attribute keys are left as they are.
pub fn map_texts(
    req: &mut pb::ExportTraceServiceRequest,
    f: &mut dyn FnMut(Option<&str>, &str) -> String,
) {
    fn any(key: &str, v: &mut pb::AnyValue, f: &mut dyn FnMut(Option<&str>, &str) -> String) {
        match &mut v.value {
            Some(V::StringValue(s)) => *s = f(Some(key), s),
            Some(V::BytesValue(b)) => {
                if let Ok(t) = std::str::from_utf8(b) {
                    *b = f(Some(key), t).into_bytes();
                }
            }
            Some(V::ArrayValue(a)) => a.values.iter_mut().for_each(|v| any(key, v, f)),
            Some(V::KvlistValue(kv)) => kvs(&mut kv.values, f),
            _ => {}
        }
    }
    fn kvs(kvs: &mut [pb::KeyValue], f: &mut dyn FnMut(Option<&str>, &str) -> String) {
        for kv in kvs {
            if let Some(v) = &mut kv.value {
                any(&kv.key, v, f);
            }
        }
    }
    let text = |s: &mut String, f: &mut dyn FnMut(Option<&str>, &str) -> String| *s = f(None, s);
    for r in &mut req.resource_spans {
        text(&mut r.schema_url, f);
        if let Some(res) = &mut r.resource {
            kvs(&mut res.attributes, f);
            for e in &mut res.entity_refs {
                text(&mut e.schema_url, f);
                text(&mut e.r#type, f);
            }
        }
        for ss in &mut r.scope_spans {
            text(&mut ss.schema_url, f);
            if let Some(sc) = &mut ss.scope {
                text(&mut sc.name, f);
                text(&mut sc.version, f);
                kvs(&mut sc.attributes, f);
            }
            for s in &mut ss.spans {
                text(&mut s.name, f);
                text(&mut s.trace_state, f);
                kvs(&mut s.attributes, f);
                for e in &mut s.events {
                    text(&mut e.name, f);
                    kvs(&mut e.attributes, f);
                }
                for l in &mut s.links {
                    text(&mut l.trace_state, f);
                    kvs(&mut l.attributes, f);
                }
                if let Some(st) = &mut s.status {
                    text(&mut st.message, f);
                }
            }
        }
    }
}
