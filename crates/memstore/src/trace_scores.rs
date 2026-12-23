//! Automatic scoring of applications' traces: rules a scope's admins set (`POST /traces/monitors`,
//! [`crate::trace_monitors`]) are checked against each span as it is stored, and each hit is a score
//! ([`memstore_core::otel_scores`]) on the span or on its trace, `source: auto`, named for its rule.
//!
//! A rule is `{name, check, value?, service?}`; `check` is one of:
//!
//! | check | hits | on | `value` |
//! |---|---|---|---|
//! | `judge_confidence_under` | a span whose `ampup.judge.confidence` is under `value` | the span | 0 to 1 |
//! | `tool_failed` | a tool's run that failed (status error) | the span | |
//! | `empty_reply` | a model call that answered (no error) with no text and no tool call | the span | |
//! | `call_cost_over` | a model call that reported costing more than `value` dollars | the span | dollars |
//! | `cost_over` | a trace whose model calls cost more than `value` dollars, checked when its top span is stored | the trace | dollars |
//! | `latency_over` | a trace whose top span took longer than `value` ms, checked when that span is stored | the trace | ms |
//!
//! A trace's top span is sent when its work ends, after its calls, so a trace's rules read its calls as stored by
//! then; a call stored after its trace's top span is not added to the trace's cost. Nothing is scored by a model.
//! A rule scores what arrives after it was set: spans stored before are left as they were.
//!
//! A score cites the episodes its target was read through when it was found: a reader reads it where they read all
//! of them, as feedback is read, and it goes when one of them is erased or expires. An exporter's retry, which
//! stores a span again, scores nothing twice.
//!
//! - `/browse {op: "otel_scores", trace_id}`: the scores on one trace and its spans; `{op: "otel_scores", days?}`:
//!   the traces scored in the window (1 to 30 days, 1 by default), each with its hits by rule. A score on a trace the
//!   reader can't read is left out as if never found.
//! - `otel_trace`'s answer carries `scores`.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use serde_json::{Map, Value, json};

use memstore_core::otel_calls::CallRow;
use memstore_core::otel_scores::ScoreRow;
use memstore_core::otel_spans::SpanRow;

use crate::{MAIN, Principal, Scope, Store};

/// The checks a rule may make.
pub const CHECKS: [&str; 6] = [
    "judge_confidence_under",
    "tool_failed",
    "empty_reply",
    "call_cost_over",
    "cost_over",
    "latency_over",
];

/// One scoring rule, as stored.
#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub name: String,
    pub check: String,
    pub value: f64,
    pub service: Option<String>,
}

impl Rule {
    /// The rule a request (or a stored row's body) says; why not, if it says none.
    pub fn of(v: &Value) -> std::result::Result<Rule, String> {
        let name = v["name"]
            .as_str()
            .filter(|n| {
                (1..=64).contains(&n.len())
                    && n.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
            .ok_or("name is up to 64 letters, digits, '.', '_' and '-'")?
            .to_string();
        let check = v["check"]
            .as_str()
            .filter(|c| CHECKS.contains(c))
            .ok_or_else(|| format!("check is one of {}", CHECKS.join(", ")))?
            .to_string();
        let needs = !matches!(check.as_str(), "tool_failed" | "empty_reply");
        let value = match (&v["value"], needs) {
            (Value::Null, false) => 0.0,
            (x, true) => x
                .as_f64()
                .filter(|x| x.is_finite() && *x >= 0.0)
                .ok_or_else(|| format!("{check} takes a value: a number, 0 or more"))?,
            (_, false) => return Err(format!("{check} takes no value")),
        };
        if check == "judge_confidence_under" && value > 1.0 {
            return Err("a confidence is from 0 to 1".into());
        }
        let service = match &v["service"] {
            Value::Null => None,
            s => Some(
                s.as_str()
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                    .ok_or("service is a service's name")?
                    .to_string(),
            ),
        };
        Ok(Rule {
            name,
            check,
            value,
            service,
        })
    }

    pub fn shown(&self) -> Value {
        let mut v = json!({"name": self.name, "check": self.check});
        if !matches!(self.check.as_str(), "tool_failed" | "empty_reply") {
            v["value"] = json!(self.value);
        }
        if let Some(s) = &self.service {
            v["service"] = json!(s);
        }
        v
    }
}

/// A stored span's attributes, by key (OTLP JSON's `{key, value: {stringValue | intValue | ...}}`).
fn attrs(row: &SpanRow) -> Map<String, Value> {
    let span: Value = serde_json::from_str(&row.span).unwrap_or(Value::Null);
    span["attributes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let value = a["value"].as_object()?.values().next()?.clone();
            Some((a["key"].as_str()?.to_string(), value))
        })
        .collect()
}

fn number(a: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| match a.get(*k)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    })
}

fn text<'a>(a: &'a Map<String, Value>, k: &str) -> &'a str {
    a.get(k).and_then(Value::as_str).unwrap_or_default()
}

pub(crate) fn is_call(row: &SpanRow, a: &Map<String, Value>) -> bool {
    matches!(
        text(a, "gen_ai.operation.name"),
        "chat" | "text_completion" | "generate_content" | "completion"
    ) || text(a, "openinference.span.kind").eq_ignore_ascii_case("LLM")
        || row.name.ends_with(".doGenerate")
        || row.name.ends_with(".doStream")
}

pub(crate) fn is_tool(row: &SpanRow, a: &Map<String, Value>) -> bool {
    text(a, "gen_ai.operation.name") == "execute_tool"
        || row.name == "ai.toolCall"
        || text(a, "openinference.span.kind").eq_ignore_ascii_case("TOOL")
}

/// Whether a call's span says it answered with some text or a tool call, in any dialect it may say it in.
fn answered(a: &Map<String, Value>) -> bool {
    if let Some(m) = a.get("gen_ai.output.messages").and_then(Value::as_str) {
        let v: Value = serde_json::from_str(m).unwrap_or(Value::Null);
        return v.as_array().into_iter().flatten().any(|m| {
            m["parts"].as_array().into_iter().flatten().any(|p| {
                p["type"] != "text" || p["content"].as_str().is_some_and(|t| !t.trim().is_empty())
            })
        });
    }
    ["gen_ai.completion", "ai.response.text", "output.value"]
        .iter()
        .any(|k| !text(a, k).trim().is_empty())
        || a.contains_key("ai.response.toolCalls")
        || a.keys().any(|k| {
            k.starts_with("llm.output_messages.")
                && (k.ends_with(".content") || k.contains("tool_calls"))
                && a.get(k)
                    .is_some_and(|v| v.as_str().is_none_or(|t| !t.trim().is_empty()))
        })
}

const COST: [&str; 3] = [
    "gen_ai.usage.total_cost",
    "gen_ai.usage.cost",
    "llm.cost.total",
];

/// What a score is on, as kept: its kind, trace, span and the episodes it cites.
type Key = (String, String, String, String, Vec<String>);

fn key(s: &ScoreRow) -> Key {
    let mut eps = s.episodes.clone();
    eps.sort();
    (
        s.rule.clone(),
        s.kind.clone(),
        s.trace_id.clone(),
        s.span_id.clone(),
        eps,
    )
}

/// The scope's scoring rules now: the newest row of each name that isn't a deletion.
pub async fn rules(store: &Store, scope: &Scope) -> Result<Vec<Rule>> {
    Ok(crate::trace_monitors::standing(store, scope, "score_rule")
        .await?
        .into_iter()
        .filter_map(|r| Rule::of(&serde_json::from_str(&r.body).unwrap_or(Value::Null)).ok())
        .collect())
}

/// Scores the spans just stored in `scope` (`spans`, each citing its episode) by the scope's rules, with the calls
/// just stored beside them: what [`crate::server`]'s `/v1/traces` does once an export is written. Writes nothing
/// where there is no rule.
pub async fn on_stored(
    store: &Store,
    scope: &Scope,
    spans: &[SpanRow],
    calls: &[CallRow],
) -> Result<usize> {
    if spans.is_empty() {
        return Ok(0);
    }
    let rules = rules(store, scope).await?;
    if rules.is_empty() {
        return Ok(0);
    }
    let roots: Vec<&SpanRow> = spans
        .iter()
        .filter(|s| s.parent_span_id.is_empty())
        .collect();
    // A trace's calls as stored so far, this export's among them, by trace: only where a trace rule needs them.
    let mut trace_calls: HashMap<String, Vec<CallRow>> = HashMap::new();
    if !roots.is_empty() && rules.iter().any(|r| r.check == "cost_over") {
        let wanted: HashSet<&str> = roots.iter().map(|r| r.trace_id.as_str()).collect();
        let mut seen = HashSet::new();
        for c in store
            .otel_calls(scope, |_| true)
            .await?
            .into_iter()
            .chain(calls.iter().cloned())
        {
            let trace = c.call_id.split(':').next().unwrap_or_default().to_string();
            if c.kind == "model"
                && wanted.contains(trace.as_str())
                && seen.insert((c.call_id.clone(), c.episode.clone()))
            {
                trace_calls.entry(trace).or_default().push(c);
            }
        }
    }
    let mut found: Vec<ScoreRow> = Vec::new();
    let score =
        |kind: &str, s: &SpanRow, rule: &Rule, value: f64, episodes: Vec<String>| ScoreRow {
            kind: kind.to_string(),
            trace_id: s.trace_id.to_string(),
            span_id: if kind == "span" {
                s.span_id.to_string()
            } else {
                String::new()
            },
            episodes,
            rule: rule.name.clone(),
            source: "auto".into(),
            value,
            recorded_at: 0,
        };
    for s in spans.iter().filter(|s| !s.episode.is_empty()) {
        let a = attrs(s);
        for rule in rules
            .iter()
            .filter(|r| r.service.as_ref().is_none_or(|v| *v == s.service))
        {
            let on_span = |value: f64| Some(("span", value, vec![s.episode.to_string()]));
            let hit = match rule.check.as_str() {
                "judge_confidence_under" => {
                    number(&a, &[memstore_core::genai_trace::JUDGE_CONFIDENCE])
                        .filter(|c| *c < rule.value)
                        .and_then(on_span)
                }
                "tool_failed" => (is_tool(s, &a) && s.status_code == 2)
                    .then_some(0.0)
                    .and_then(on_span),
                "empty_reply" => (is_call(s, &a) && s.status_code != 2 && !answered(&a))
                    .then_some(0.0)
                    .and_then(on_span),
                "call_cost_over" => number(&a, &COST)
                    .filter(|c| is_call(s, &a) && *c > rule.value)
                    .and_then(on_span),
                "latency_over" if s.parent_span_id.is_empty() => {
                    let ms = s.duration_ns as f64 / 1e6;
                    (ms > rule.value).then(|| ("trace", ms, vec![s.episode.to_string()]))
                }
                "cost_over" if s.parent_span_id.is_empty() => {
                    // The calls the same readers read: those cited through this top span's episode.
                    let theirs: Vec<&CallRow> = trace_calls
                        .get(s.trace_id.as_str())
                        .into_iter()
                        .flatten()
                        .filter(|c| c.episode == s.episode)
                        .collect();
                    let mut seen = HashSet::new();
                    let cost: f64 = theirs
                        .iter()
                        .filter(|c| seen.insert(c.call_id.as_str()))
                        .map(|c| c.cost)
                        .sum();
                    (cost > rule.value).then(|| ("trace", cost, vec![s.episode.to_string()]))
                }
                _ => None,
            };
            if let Some((kind, value, episodes)) = hit {
                found.push(score(kind, s, rule, (value * 1e6).round() / 1e6, episodes));
            }
        }
    }
    if found.is_empty() {
        return Ok(0);
    }
    // What was scored before (a retry stores the same spans again) is not scored twice.
    let before: HashSet<Key> = store.otel_scores(scope).await?.iter().map(key).collect();
    let mut new = HashSet::new();
    found.retain(|s| {
        let k = key(s);
        !before.contains(&k) && new.insert(k)
    });
    store.write_otel_scores(scope, &found).await?;
    Ok(found.len())
}

/// The scores `who` may read: those every episode of which they read.
pub(crate) fn readable(rows: Vec<ScoreRow>, vis: &crate::Vis, who: &Principal) -> Vec<ScoreRow> {
    rows.into_iter()
        .filter(|s| {
            !s.episodes.is_empty() && s.episodes.iter().all(|e| vis.can_see_episode(e, who))
        })
        .collect()
}

fn shown(s: &ScoreRow) -> Value {
    let mut v = json!({
        "kind": s.kind,
        "trace_id": s.trace_id,
        "rule": s.rule,
        "source": s.source,
        "value": s.value,
        "at": crate::trace_feedback::when(s.recorded_at),
    });
    if !s.span_id.is_empty() {
        v["span_id"] = json!(s.span_id);
    }
    v
}

/// `/browse {op: "otel_scores", trace_id}` or `{op: "otel_scores", days?}`: see the module's docs.
pub async fn read(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let vis = store.visibility(scope, MAIN).await?;
    let mine = readable(store.otel_scores(scope).await?, &vis, who);
    if !req["trace_id"].is_null() {
        let id = req["trace_id"]
            .as_str()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| t.len() == 32 && t.bytes().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| crate::browse::bad("trace_id is a trace's id: 32 hex digits"))?;
        return Ok(on_trace(&mine, &id));
    }
    let days = match &req["days"] {
        Value::Null => 1,
        v => v
            .as_u64()
            .filter(|d| (1..=30).contains(d))
            .ok_or_else(|| crate::browse::bad("days is a whole number of days, 1 to 30"))?,
    };
    let since = crate::now_micros() - days as i64 * 86_400_000_000;
    let mut traces: BTreeMap<String, (BTreeMap<String, u64>, i64)> = BTreeMap::new();
    for s in mine.iter().filter(|s| s.recorded_at >= since) {
        let (by_rule, last) = traces.entry(s.trace_id.clone()).or_default();
        *by_rule.entry(s.rule.clone()).or_default() += 1;
        *last = (*last).max(s.recorded_at);
    }
    let mut list: Vec<(i64, Value)> = traces
        .into_iter()
        .map(|(t, (by_rule, last))| {
            let hits: u64 = by_rule.values().sum();
            (
                last,
                json!({"trace_id": t, "hits": hits, "rules": by_rule, "last_at": crate::trace_feedback::when(last)}),
            )
        })
        .collect();
    list.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    let total = list.len();
    let list: Vec<Value> = list.into_iter().take(1000).map(|(_, v)| v).collect();
    Ok(json!({"days": days, "traces": list, "total": total}))
}

/// The scores on trace `id` among `mine` (the reader's), as an answer.
fn on_trace(mine: &[ScoreRow], id: &str) -> Value {
    let mut on: Vec<&ScoreRow> = mine.iter().filter(|s| s.trace_id == id).collect();
    on.sort_by_key(|s| s.recorded_at);
    json!({"trace_id": id, "scores": on.into_iter().map(shown).collect::<Vec<_>>()})
}

/// `otel_trace`'s answer with `scores`: those on the trace and its spans the reader reads.
pub async fn on_trace_answer(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    mut answer: Value,
) -> Result<Value> {
    let Some(id) = answer["trace_id"].as_str().map(str::to_string) else {
        return Ok(answer);
    };
    let vis = store.visibility(scope, MAIN).await?;
    let mine = readable(store.otel_scores(scope).await?, &vis, who);
    answer["scores"] = on_trace(&mine, &id)["scores"].take();
    Ok(answer)
}
