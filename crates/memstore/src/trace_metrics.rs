//! Metrics over time of applications' traces: `/browse {op: "otel_metrics", days?, by?, service?, kind?, model?}`.
//!
//! Series over the last `days` (1 to 30, 7 by default), a point per day, or per hour for a window of 2 days or less,
//! each point by when its trace started: `traces`, `errors` (traces with a failed span), `calls` (model calls),
//! `call_errors`, `p50_ms` and `p95_ms` (of the traces' durations, top span to last end), `input_tokens`,
//! `output_tokens`, `cost` (as the calls reported it), `auto_scores` (scores the scope's rules found,
//! [`crate::trace_scores`]) and `bad_feedback` (feedback that stands and says `bad`, [`crate::trace_feedback`]).
//! With `by` (`service`, `kind` or `model`), one series per service, kind of trace or model; by model, a trace is
//! counted in each model it called, and a call in its own model's. `service`, `kind` and `model` narrow to one, and
//! `key` to the traces an ingest key sent (by its name, as the key list says it); `keys` lists the names of the keys
//! that sent the traces of the window the reader reads, to narrow by.
//!
//! Every figure is of what the reader may read: a span, a call, a score and feedback each where every episode it is
//! read through is. A trace counts only the spans of it the reader reads.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use serde_json::{Value, json};

use memstore_core::otel_spans::SpanRow;

use crate::{MAIN, Principal, Scope, Store};

/// One point of a series, as it is added up.
#[derive(Default, Clone)]
pub(crate) struct Point {
    pub traces: u64,
    pub errors: u64,
    pub calls: u64,
    pub call_errors: u64,
    pub ms: Vec<f64>,
    pub input: i64,
    pub output: i64,
    pub cost: f64,
    pub auto_scores: u64,
    pub bad_feedback: u64,
}

impl Point {
    fn pct(&self, p: f64) -> Option<f64> {
        if self.ms.is_empty() {
            return None;
        }
        let mut v = self.ms.clone();
        v.sort_by(|a, b| a.total_cmp(b));
        let i = ((v.len() as f64 - 1.0) * p).round() as usize;
        Some((v[i] * 10.0).round() / 10.0)
    }

    pub(crate) fn shown(&self, at: &str) -> Value {
        json!({
            "at": at,
            "traces": self.traces,
            "errors": self.errors,
            "calls": self.calls,
            "call_errors": self.call_errors,
            "p50_ms": self.pct(0.5),
            "p95_ms": self.pct(0.95),
            "input_tokens": self.input,
            "output_tokens": self.output,
            "cost": (self.cost * 1e6).round() / 1e6,
            "auto_scores": self.auto_scores,
            "bad_feedback": self.bad_feedback,
        })
    }

    /// The figure `metric` names, for an alert: `error_rate` is errors over traces (0 with no trace).
    pub(crate) fn figure(&self, metric: &str) -> Option<f64> {
        Some(match metric {
            "traces" => self.traces as f64,
            "errors" => self.errors as f64,
            "error_rate" => match self.traces {
                0 => 0.0,
                n => self.errors as f64 / n as f64,
            },
            "calls" => self.calls as f64,
            "call_errors" => self.call_errors as f64,
            "p50_ms" => self.pct(0.5).unwrap_or(0.0),
            "p95_ms" => self.pct(0.95).unwrap_or(0.0),
            "tokens" => (self.input + self.output) as f64,
            "cost" => self.cost,
            "auto_scores" => self.auto_scores as f64,
            "bad_feedback" => self.bad_feedback as f64,
            _ => return None,
        })
    }

    fn add(&mut self, o: &Point) {
        self.traces += o.traces;
        self.errors += o.errors;
        self.calls += o.calls;
        self.call_errors += o.call_errors;
        self.ms.extend(&o.ms);
        self.input += o.input;
        self.output += o.output;
        self.cost += o.cost;
        self.auto_scores += o.auto_scores;
        self.bad_feedback += o.bad_feedback;
    }
}

/// What a window of traces is narrowed to and grouped by.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    pub by: Option<String>,
    pub service: Option<String>,
    pub kind: Option<String>,
    pub model: Option<String>,
    /// The name of the ingest key that sent a trace.
    pub key: Option<String>,
}

impl Ask {
    pub(crate) fn of(req: &Value) -> std::result::Result<Ask, String> {
        let text = |k: &str| -> std::result::Result<Option<String>, String> {
            match &req[k] {
                Value::Null => Ok(None),
                v => v
                    .as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .map(|s| Some(s.to_string()))
                    .ok_or_else(|| format!("{k} is a name, as the traces say it")),
            }
        };
        let by = text("by")?;
        if by
            .as_deref()
            .is_some_and(|b| !["service", "kind", "model"].contains(&b))
        {
            return Err("by is service, kind or model".into());
        }
        Ok(Ask {
            by,
            service: text("service")?,
            kind: text("kind")?,
            model: text("model")?,
            key: text("key")?,
        })
    }
}

/// The ingest key a span was sent with, by its name: its writer is `key:<org>/<name> to <readers>`. None for a span a
/// caller sent itself.
fn key_of(writer: &str) -> Option<&str> {
    let sender = writer.split(" to ").next()?.strip_prefix("key:")?;
    sender.split_once('/').map(|(_, name)| name)
}

/// A reader's traces between `since` and `until` (µs), added up into buckets of `step` µs from `since`, by group
/// (`""` where not grouped).
pub(crate) async fn points(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    since: i64,
    until: i64,
    step: i64,
    ask: &Ask,
) -> Result<BTreeMap<String, BTreeMap<i64, Point>>> {
    Ok(points_keys(store, scope, who, since, until, step, ask)
        .await?
        .0)
}

/// [`points`], and the names of the keys that sent the window's traces the reader reads (whatever `ask` narrows to).
pub(crate) async fn points_keys(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    since: i64,
    until: i64,
    step: i64,
    ask: &Ask,
) -> Result<(BTreeMap<String, BTreeMap<i64, Point>>, BTreeSet<String>)> {
    let vis = store.visibility(scope, MAIN).await?;
    let reads = |e: &str| vis.can_see_episode(e, who);
    let mut by_trace: BTreeMap<String, Vec<SpanRow>> = BTreeMap::new();
    for s in store.otel_span_heads(scope, since).await? {
        if s.started_at < until && reads(&s.episode) {
            by_trace.entry(s.trace_id.clone()).or_default().push(s);
        }
    }
    // The model calls of the window the reader reads, once each, by trace.
    let mut seen = HashSet::new();
    let mut calls: HashMap<String, Vec<memstore_core::otel_calls::CallRow>> = HashMap::new();
    let mut tools: HashSet<String> = HashSet::new();
    // An answer served again from a cache counts its tokens once, among the calls this reader reads.
    let mut readable: Vec<memstore_core::otel_calls::CallRow> = store
        .otel_calls(scope)
        .await?
        .into_iter()
        .filter(|c| reads(&c.episode))
        .collect();
    // Before the window narrows them: a call is cached or not whatever window it is read in.
    memstore_core::otel_calls::mark_cached(&mut readable);
    for c in readable {
        if c.started_at < since || c.started_at >= until {
            continue;
        }
        let trace = c.call_id.split(':').next().unwrap_or_default().to_string();
        if c.kind != "model" {
            tools.insert(trace);
            continue;
        }
        if seen.insert(c.call_id.clone()) {
            calls.entry(trace).or_default().push(c);
        }
    }
    let scores = crate::trace_scores::readable(store.otel_scores(scope).await?, &vis, who);
    let mut scored: HashMap<&str, u64> = HashMap::new();
    for s in &scores {
        *scored.entry(s.trace_id.as_str()).or_default() += 1;
    }
    let bad = crate::trace_feedback::standing(store.otel_feedback(scope).await?, |e| reads(e));
    let mut bads: HashMap<&str, u64> = HashMap::new();
    for f in bad
        .iter()
        .filter(|f| f.value == "bad" && f.kind != "session")
    {
        *bads.entry(f.trace_id.as_str()).or_default() += 1;
    }
    let mut out: BTreeMap<String, BTreeMap<i64, Point>> = BTreeMap::new();
    let mut keys = BTreeSet::new();
    for (trace, spans) in &by_trace {
        let heads: Vec<&SpanRow> = spans.iter().collect();
        let sent_by: BTreeSet<&str> = heads.iter().filter_map(|s| key_of(&s.writer)).collect();
        keys.extend(sent_by.iter().map(|k| k.to_string()));
        let service = {
            let ids: HashSet<&str> = heads.iter().map(|s| s.span_id.as_str()).collect();
            heads
                .iter()
                .find(|s| !ids.contains(s.parent_span_id.as_str()))
                .unwrap_or(&heads[0])
                .service
                .clone()
        };
        let its_calls = calls.get(trace).map(Vec::as_slice).unwrap_or_default();
        let acts = !its_calls.is_empty() && tools.contains(trace);
        let kind = crate::trace_queues::kind_of(&heads, acts);
        let models: BTreeSet<&str> = its_calls.iter().map(|c| c.name.as_str()).collect();
        if ask.service.as_ref().is_some_and(|v| *v != service)
            || ask.kind.as_ref().is_some_and(|v| *v != kind)
            || ask
                .model
                .as_ref()
                .is_some_and(|m| !models.contains(m.as_str()))
            || ask
                .key
                .as_ref()
                .is_some_and(|k| !sent_by.contains(k.as_str()))
        {
            continue;
        }
        let start = heads.iter().map(|s| s.started_at).min().unwrap_or_default();
        let end = heads
            .iter()
            .map(|s| s.started_at as f64 * 1000.0 + s.duration_ns as f64)
            .fold(0.0, f64::max);
        let bucket = since + (start - since) / step * step;
        let failed = heads.iter().any(|s| s.status_code == 2);
        let groups: Vec<String> = match ask.by.as_deref() {
            Some("service") => vec![service.clone()],
            Some("kind") => vec![kind.clone()],
            Some("model") => models.iter().map(|m| m.to_string()).collect(),
            _ => vec![String::new()],
        };
        for g in groups {
            let p = out.entry(g.clone()).or_default().entry(bucket).or_default();
            p.traces += 1;
            p.errors += failed as u64;
            p.ms.push(((end - start as f64 * 1000.0) / 1e6).max(0.0));
            p.auto_scores += scored.get(trace.as_str()).copied().unwrap_or_default();
            p.bad_feedback += bads.get(trace.as_str()).copied().unwrap_or_default();
            for c in its_calls
                .iter()
                .filter(|c| ask.by.as_deref() != Some("model") || c.name == g)
                .filter(|c| ask.model.as_ref().is_none_or(|m| c.name == *m))
            {
                p.calls += 1;
                p.call_errors += c.error as u64;
                p.input += c.input_tokens;
                p.output += c.output_tokens;
                p.cost += c.cost;
            }
        }
    }
    Ok((out, keys))
}

/// The figures of `groups`' points (by group), added up over all their buckets.
pub(crate) fn total(groups: &BTreeMap<String, BTreeMap<i64, Point>>) -> Point {
    let mut t = Point::default();
    for p in groups.values().flat_map(|b| b.values()) {
        t.add(p);
    }
    t
}

/// `/browse {op: "otel_metrics", ...}`: see the module's docs.
pub async fn read(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let bad = |m: String| crate::browse::bad(m);
    let days = match &req["days"] {
        Value::Null => 7,
        v => v
            .as_u64()
            .filter(|d| (1..=30).contains(d))
            .ok_or_else(|| bad("days is a whole number of days, 1 to 30".into()))?,
    };
    let ask = Ask::of(req).map_err(bad)?;
    let (step, unit) = match days {
        1 | 2 => (3_600_000_000i64, "hour"),
        _ => (86_400_000_000, "day"),
    };
    // Points on whole hours (or days, UTC), the last one the one now is in.
    let now = crate::now_micros();
    let until = (now / step + 1) * step;
    let since = until - days as i64 * 86_400_000_000;
    let (groups, keys) = points_keys(store, scope, who, since, until, step, &ask).await?;
    // The window's total counts a trace once: by model, one trace may be in several series.
    let whole = match &ask.by {
        None => total(&groups),
        Some(_) => {
            let all = Ask {
                by: None,
                ..ask.clone()
            };
            total(&points(store, scope, who, since, until, step, &all).await?)
        }
    };
    let fmt = |at: i64| crate::trace_feedback::when(at);
    let series: Vec<Value> = groups
        .iter()
        .map(|(g, buckets)| {
            let points: Vec<Value> = (0..(until - since) / step)
                .map(|i| {
                    let at = since + i * step;
                    buckets
                        .get(&at)
                        .cloned()
                        .unwrap_or_default()
                        .shown(&fmt(at))
                })
                .collect();
            let mut v = json!({"points": points});
            if let Some(by) = &ask.by {
                v[by] = json!(g);
            }
            v
        })
        .collect();
    Ok(json!({
        "days": days,
        "step": unit,
        "since": fmt(since),
        "until": fmt(until),
        "by": ask.by,
        "series": series,
        "keys": keys,
        "total": whole.shown(&fmt(since)),
    }))
}
