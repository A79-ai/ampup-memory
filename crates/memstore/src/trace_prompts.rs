//! Prompt versions of model calls: which prompt each call was made from, and how each version of a prompt did.
//!
//! A model call says its prompt with `gen_ai.prompt.name` and `gen_ai.prompt.version` (memstore's own calls say
//! them: [`memstore_core::genai_trace::Prompt`]; Langfuse's `langfuse.observation.prompt.*` and
//! `langfuse.prompt.*` are read too), kept beside the call's numbers at ingest ([`crate::otel_calls`]).
//!
//! - `/browse {op: "otel_prompts", days?, service?, name?}`: each prompt version seen in the last `days` (1 to 30,
//!   7 by default), with its calls, failures and error rate, mean latency, tokens, reported cost, when it was first
//!   and last seen, and the feedback that stands on its calls ([`crate::trace_feedback`]): `good`, `bad` and
//!   `relabelled`. Feedback on a call's span counts for that call's version; feedback on a whole trace counts once for
//!   each version called in it. Versions of one prompt are listed newest first, so two can be compared.
//! - `otel_traces` rows and the `otel_trace` answer carry `prompts`: the prompt versions their model calls say.
//!
//! Every figure is of the calls the reader may read: a call is read where the episode it is rendered in is, as its
//! spans are, and feedback where every episode it cites is. A call or a record of a trace they can't read is left
//! out as if never sent.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use serde_json::{Value, json};

use crate::otel_calls::CallRow;
use crate::{MAIN, Principal, Scope, Store};

/// Most days a window looks back.
const MAX_DAYS: u64 = 30;
/// Most versions one answer lists.
const MAX_VERSIONS: usize = 500;

/// The model calls `who` may read that started at or after `since` and name a prompt, once per call (two copies of
/// one call, sent to two sets of readers, are one call).
pub(crate) fn readable_calls(
    calls: Vec<CallRow>,
    vis: &crate::Vis,
    who: &Principal,
    since: i64,
) -> Vec<CallRow> {
    let mut seen = HashSet::new();
    let mut calls: Vec<CallRow> = calls
        .into_iter()
        .filter(|c| c.kind == "model")
        .filter(|c| vis.can_see_episode(&c.episode, who))
        .filter(|c| seen.insert(c.call_id.clone()))
        .collect();
    // An answer served again from a cache counts its tokens once, among the calls this reader reads: marked before
    // the window narrows them, so a call is cached or not whatever window it is read in.
    crate::otel_calls::mark_cached(&mut calls);
    calls.retain(|c| c.started_at >= since);
    calls
}

fn days(req: &Value, default: u64) -> Result<u64> {
    match &req["days"] {
        Value::Null => Ok(default),
        v => v
            .as_u64()
            .filter(|d| (1..=MAX_DAYS).contains(d))
            .ok_or_else(|| crate::browse::bad("days is a whole number of days, 1 to 30")),
    }
}

fn text_arg<'a>(req: &'a Value, k: &str) -> Result<Option<&'a str>> {
    match &req[k] {
        Value::Null => Ok(None),
        v => v
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .map(Some)
            .ok_or_else(|| crate::browse::bad(format!("{k} is a name, as the traces say it"))),
    }
}

#[derive(Default)]
struct Sum {
    calls: u64,
    errors: u64,
    ms: i64,
    input: i64,
    output: i64,
    cost: f64,
    first: i64,
    last: i64,
    services: BTreeSet<String>,
    good: u64,
    bad: u64,
    relabelled: u64,
}

/// `/browse {op: "otel_prompts", days?, service?, name?}`: see the module's docs.
pub async fn list(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let days = days(req, 7)?;
    let service = text_arg(req, "service")?;
    let name = text_arg(req, "name")?;
    let since = crate::now_micros() - days as i64 * 86_400_000_000;
    let vis = store.visibility(scope, MAIN).await?;
    let calls: Vec<CallRow> = readable_calls(store.otel_calls(scope).await?, &vis, who, since)
        .into_iter()
        .filter(|c| !c.prompt_name.is_empty())
        .filter(|c| {
            service.is_none_or(|s| c.service == s) && name.is_none_or(|n| c.prompt_name == n)
        })
        .collect();
    let mut sums: BTreeMap<(String, String), Sum> = BTreeMap::new();
    // Which versions each trace called, and which version each call's span is.
    let mut of_trace: HashMap<String, BTreeSet<(String, String)>> = HashMap::new();
    let mut of_span: HashMap<String, (String, String)> = HashMap::new();
    for c in &calls {
        let key = (c.prompt_name.clone(), c.prompt_version.clone());
        let s = sums.entry(key.clone()).or_default();
        s.calls += 1;
        s.errors += c.error as u64;
        s.ms += c.duration_ms;
        s.input += c.input_tokens;
        s.output += c.output_tokens;
        s.cost += c.cost;
        s.first = if s.first == 0 {
            c.started_at
        } else {
            s.first.min(c.started_at)
        };
        s.last = s.last.max(c.started_at);
        s.services.insert(c.service.clone());
        let trace = c.call_id.split(':').next().unwrap_or_default().to_string();
        of_trace.entry(trace).or_default().insert(key.clone());
        of_span.insert(c.call_id.clone(), key);
    }
    // The feedback that stands, as this reader reads it, on these calls' spans and traces.
    let stands = crate::trace_feedback::standing(store.otel_feedback(scope).await?, |e| {
        vis.can_see_episode(e, who)
    });
    for r in stands.iter().filter(|r| r.kind != "session") {
        let keys: Vec<(String, String)> = match r.kind.as_str() {
            "span" => of_span
                .get(&format!("{}:{}", r.trace_id, r.span_id))
                .into_iter()
                .cloned()
                .collect(),
            _ => of_trace
                .get(&r.trace_id)
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
        };
        for k in keys {
            if let Some(s) = sums.get_mut(&k) {
                match r.value.as_str() {
                    "good" => s.good += 1,
                    "bad" => s.bad += 1,
                    _ => s.relabelled += 1,
                }
            }
        }
    }
    let round = |x: f64, by: f64| (x * by).round() / by;
    let mut versions: Vec<Value> = sums
        .into_iter()
        .map(|((name, version), s)| {
            let feedback = s.good + s.bad + s.relabelled;
            json!({
                "name": name,
                "version": (!version.is_empty()).then_some(version),
                "calls": s.calls,
                "errors": s.errors,
                "error_rate": round(s.errors as f64 / s.calls as f64, 1e4),
                "mean_ms": round(s.ms as f64 / s.calls as f64, 10.0),
                "input_tokens": s.input,
                "output_tokens": s.output,
                "cost": round(s.cost, 1e6),
                "first_at": crate::trace_feedback::when(s.first),
                "last_at": crate::trace_feedback::when(s.last),
                "services": s.services,
                "feedback": feedback,
                "good": s.good,
                "bad": s.bad,
                "relabelled": s.relabelled,
                "bad_rate": (feedback > 0).then(|| round(s.bad as f64 / feedback as f64, 1e4)),
            })
        })
        .collect();
    // By prompt, and of one prompt its newest version first.
    versions.sort_by(|a, b| {
        (a["name"].as_str(), b["first_at"].as_str())
            .cmp(&(b["name"].as_str(), a["first_at"].as_str()))
    });
    let total = versions.len();
    versions.truncate(MAX_VERSIONS);
    Ok(json!({"days": days, "versions": versions, "total": total}))
}

/// The prompt versions the readable model calls of each trace say, by trace: `[{name, version, calls}]`.
fn by_trace(calls: &[CallRow]) -> HashMap<String, Vec<Value>> {
    let mut counts: HashMap<String, BTreeMap<(String, String), u64>> = HashMap::new();
    for c in calls.iter().filter(|c| !c.prompt_name.is_empty()) {
        let trace = c.call_id.split(':').next().unwrap_or_default().to_string();
        *counts
            .entry(trace)
            .or_default()
            .entry((c.prompt_name.clone(), c.prompt_version.clone()))
            .or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(t, m)| {
            let list = m
                .into_iter()
                .map(|((name, version), n)| {
                    json!({"name": name, "version": (!version.is_empty()).then_some(version), "calls": n})
                })
                .collect();
            (t, list)
        })
        .collect()
}

/// `otel_traces`' answer with each row's `prompts`: the versions of the model calls of it the reader may read.
pub async fn on_traces(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    mut answer: Value,
) -> Result<Value> {
    let vis = store.visibility(scope, MAIN).await?;
    let since = crate::now_micros() - MAX_DAYS as i64 * 86_400_000_000;
    let calls = readable_calls(store.otel_calls(scope).await?, &vis, who, since);
    let of = by_trace(&calls);
    for key in ["traces", "linked"] {
        for row in answer[key].as_array_mut().into_iter().flatten() {
            let id = row["trace_id"].as_str().unwrap_or_default();
            row["prompts"] = json!(of.get(id).cloned().unwrap_or_default());
        }
    }
    Ok(answer)
}

/// `otel_trace`'s answer with `prompts`: each readable model call's span and the prompt version it says.
pub async fn on_trace(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    mut answer: Value,
) -> Result<Value> {
    let Some(id) = answer["trace_id"].as_str().map(str::to_string) else {
        return Ok(answer);
    };
    let vis = store.visibility(scope, MAIN).await?;
    let calls: Vec<CallRow> = readable_calls(store.otel_calls(scope).await?, &vis, who, 0)
        .into_iter()
        .filter(|c| c.call_id.split(':').next() == Some(id.as_str()) && !c.prompt_name.is_empty())
        .collect();
    answer["prompts"] = calls
        .iter()
        .map(|c| {
            json!({
                "span_id": c.call_id.split(':').nth(1),
                "name": c.prompt_name,
                "version": (!c.prompt_version.is_empty()).then_some(&c.prompt_version),
            })
        })
        .collect::<Vec<_>>()
        .into();
    Ok(answer)
}
