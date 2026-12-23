//! Test sets made from applications' traces ([`memstore_core::otel_lists`]): a named set, kept by an org or a team,
//! of spans and traces, each with the output it should have given, to run an evaluation over.
//!
//! An item is a reference to a span (`trace_id` and `span_id`) or a whole trace (`trace_id`), with an optional
//! expected output (`expected`, text, or `expected_label`, a short label) and a note. It holds no copy of the
//! span's text: a read resolves each item's input and output from the stored span, so an item whose span is gone
//! is gone with it.
//!
//! - **Write**: `POST /traces/sets {op: "create", name}`, `{op: "add", set, trace_id, span_id?, expected? |
//!   expected_label?, note?}` and `{op: "remove", set, trace_id, span_id?}`, by a person who reads and writes this
//!   memory. An item is added from a span or trace the caller may read, as feedback on one is given
//!   ([`crate::trace_feedback`]): the answer for one they can't read is the one a trace never sent gets.
//! - **Read**: `/browse {op: "otel_sets"}` (the sets, each with how many items the reader reads), `{op: "otel_set",
//!   set, limit?, offset?}` (its items, each with its span's input and output as stored now) and `{op:
//!   "otel_set_export", set}` (the same as JSON Lines, a line an item: `input`, `output`, `expected` and the ids).
//!
//! An item cites every episode its target was read through when it was added. A reader reads it only where they
//! read them all, so an item on a trace they can't read is left out as if it had never been added, and isn't
//! counted; its input and output are read from the spans of those episodes alone, never from another trace sent
//! under the same ids. It goes when any of them is erased or expires, as that episode's spans do, and with the
//! person who added it, or who made its set, when they are forgotten. A set is named by its id or its name.
//!
//! What this module shares with review queues ([`crate::trace_queues`]): the lists, their names, an item's target
//! and what a span says it was given and answered.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::otel_lists::ListRow;
use crate::otel_spans::SpanRow;
use crate::trace_feedback::{Giver, Refused, Target, bad, when};
use crate::{MAIN, Principal, Scope, Store};

/// Longest name of a set or a queue, in characters.
const MAX_NAME: usize = 120;
/// Longest note kept, in characters.
pub(crate) const MAX_NOTE: usize = 2000;
/// Longest expected output kept, in characters.
const MAX_EXPECTED: usize = 20_000;
/// Longest expected label: as a value of feedback is.
const MAX_LABEL: usize = 64;
/// Most sets, and most queues, a scope keeps.
const MAX_LISTS: usize = 200;
/// Most items added to one set, or by hand to one queue.
pub(crate) const MAX_ITEMS: usize = 1000;
/// Most items one read of a set answers with, and how many it does unasked.
const MAX_PAGE: usize = 1000;
const PAGE: usize = 100;

/// A set or a queue as it stands.
#[derive(Clone, Debug)]
pub(crate) struct List {
    pub(crate) id: String,
    pub(crate) name: String,
    /// A queue's rule; null for a set.
    pub(crate) rule: Value,
    pub(crate) author: String,
    pub(crate) at: i64,
}

impl List {
    /// As its readers get it.
    pub(crate) fn shown(&self) -> Value {
        let mut v = json!({
            "id": self.id,
            "name": self.name,
            "created_by": self.author,
            "created_at": when(self.at),
        });
        if !self.rule.is_null() {
            v["rule"] = self.rule.clone();
        }
        v
    }
}

/// The lists of `kind` (`set` or `queue`) among `rows`, by name.
pub(crate) fn lists(rows: &[ListRow], kind: &str) -> Vec<List> {
    let mut newest: HashMap<&str, &ListRow> = HashMap::new();
    for r in rows.iter().filter(|r| r.kind == kind) {
        if newest
            .get(r.list_id.as_str())
            .is_none_or(|n| r.recorded_at > n.recorded_at)
        {
            newest.insert(&r.list_id, r);
        }
    }
    let mut out: Vec<List> = newest
        .into_values()
        .filter(|r| r.state == "open")
        .map(|r| List {
            id: r.list_id.clone(),
            name: r.name.clone(),
            rule: serde_json::from_str(&r.rule).unwrap_or(Value::Null),
            author: r.author.clone(),
            at: r.recorded_at,
        })
        .collect();
    out.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    out
}

/// The list of `lists` a request names under `key` (`set`, `queue`), by its id or its name. Err: what to say.
pub(crate) fn named<'a>(
    lists: &'a [List],
    req: &Value,
    key: &str,
    scope: &Scope,
) -> std::result::Result<&'a List, String> {
    let Some(asked) = req[key].as_str().filter(|t| !t.is_empty()) else {
        return Err(format!("{key} is a {key}'s id or name"));
    };
    lists
        .iter()
        .find(|l| l.id == asked)
        .or_else(|| lists.iter().find(|l| l.name == asked))
        .ok_or_else(|| {
            let shown: String = asked.chars().take(MAX_NAME).collect();
            format!("no {key} {shown} in {scope}")
        })
}

/// A text a request gives under `key`, trimmed and masked as a span's text is ([`crate::pii::span_text`]); None
/// where it gives none.
pub(crate) fn text(req: &Value, key: &str, max: usize, pii: bool) -> Result<Option<String>> {
    match &req[key] {
        Value::Null => Ok(None),
        v => {
            let t = v
                .as_str()
                .map(str::trim)
                .ok_or_else(|| bad(format!("{key} is text")))?;
            if t.chars().count() > max {
                return Err(bad(format!("{key} is at most {max} characters")));
            }
            Ok((!t.is_empty()).then(|| crate::pii::span_text(None, t, pii)))
        }
    }
}

/// The span or trace a request names for an item.
pub(crate) fn item_target(req: &Value) -> Result<Target> {
    let t = crate::trace_feedback::target(req)?;
    match t.kind {
        "session" => Err(bad(
            "name a trace (trace_id) or one of its spans (trace_id and span_id)",
        )),
        _ => Ok(t),
    }
}

/// The episodes `target` is read through that `who` reads, by the check feedback on a trace is given under
/// ([`crate::trace_feedback::episodes`]), sorted. Err where there are none: said as for a trace never sent.
pub(crate) async fn readable(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    who: &Principal,
    target: &mut Target,
) -> Result<Vec<String>> {
    let reads =
        crate::trace_feedback::episodes(store, scope, vis, Giver::Reader(who), target).await?;
    if reads.is_empty() {
        return Err(
            Refused::NotFound(format!("no {} you can read in {scope}", target.named())).into(),
        );
    }
    Ok(reads.into_iter().collect())
}

/// Makes the list (`kind`: `set` or `queue`) a request names, with `rule` for a queue. Answers it.
pub(crate) async fn create(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    pii: bool,
    kind: &'static str,
    req: &Value,
    rule: Value,
) -> Result<Value> {
    let name = text(req, "name", MAX_NAME, pii)?
        .filter(|n| !n.chars().any(char::is_control))
        .ok_or_else(|| {
            bad(format!(
                "name the {kind}: up to {MAX_NAME} characters, on one line"
            ))
        })?;
    let all = lists(&store.otel_lists(scope).await?, kind);
    if all.iter().any(|l| l.name == name) {
        return Err(bad(format!("{scope} has a {kind} named {name} already")));
    }
    if all.len() >= MAX_LISTS {
        return Err(bad(format!(
            "{scope} has {} {kind}s, the most it keeps",
            all.len()
        )));
    }
    let row = ListRow {
        row_id: uuid::Uuid::new_v4().to_string(),
        kind: kind.to_string(),
        list_id: uuid::Uuid::new_v4().to_string(),
        name,
        rule: match &rule {
            Value::Null => String::new(),
            r => r.to_string(),
        },
        author: who.user().to_string(),
        state: "open".into(),
        ..Default::default()
    };
    let at = store
        .write_otel_lists(scope, std::slice::from_ref(&row))
        .await?;
    let made = List {
        id: row.list_id,
        name: row.name,
        rule,
        author: row.author,
        at,
    };
    Ok(json!({kind: made.shown()}))
}

/// The says about the items of list `id` (rows of `kind`: `set_item` or `queue_item`) that a reader who reads the
/// episodes `reads` says may read: those whose every cited episode they read. Oldest first.
pub(crate) fn says<'a>(
    rows: &'a [ListRow],
    kind: &str,
    id: &str,
    reads: impl Fn(&str) -> bool,
) -> Vec<&'a ListRow> {
    let mut out: Vec<&ListRow> = rows
        .iter()
        .filter(|r| r.kind == kind && r.list_id == id)
        .filter(|r| !r.episodes.is_empty() && r.episodes.iter().all(|e| reads(e)))
        .collect();
    out.sort_by(|a, b| (a.recorded_at, &a.row_id).cmp(&(b.recorded_at, &b.row_id)));
    out
}

fn cited(r: &ListRow) -> Vec<&str> {
    let mut eps: Vec<&str> = r.episodes.iter().map(String::as_str).collect();
    eps.sort_unstable();
    eps
}

/// Of `says` (a reader's, oldest first), the newest about each item: a target and the episodes cited.
fn newest<'a>(says: &[&'a ListRow]) -> Vec<&'a ListRow> {
    let mut by: BTreeMap<(&str, &str, Vec<&str>), &ListRow> = BTreeMap::new();
    for r in says {
        by.insert((r.trace_id.as_str(), r.span_id.as_str(), cited(r)), r);
    }
    by.into_values().collect()
}

/// The items of a set that stand among `says` (a reader's, oldest first): one per target, the newest added that
/// was not removed since, in the order they were added.
fn standing<'a>(says: &[&'a ListRow]) -> Vec<&'a ListRow> {
    let mut by: BTreeMap<(&str, &str), &ListRow> = BTreeMap::new();
    for r in newest(says).into_iter().filter(|r| r.state == "added") {
        let key = (r.trace_id.as_str(), r.span_id.as_str());
        if by.get(&key).is_none_or(|n| r.recorded_at > n.recorded_at) {
            by.insert(key, r);
        }
    }
    let mut out: Vec<&ListRow> = by.into_values().collect();
    out.sort_by(|a, b| (a.recorded_at, &a.row_id).cmp(&(b.recorded_at, &b.row_id)));
    out
}

/// An OTLP JSON value as plain JSON; text that holds JSON (a list of messages) parsed.
fn any(v: &Value) -> Value {
    if let Some(s) = v["stringValue"].as_str() {
        return match s.trim_start().starts_with(['[', '{']) {
            true => serde_json::from_str(s).unwrap_or_else(|_| json!(s)),
            false => json!(s),
        };
    }
    if let Some(i) = v.get("intValue") {
        let n = i.as_str().and_then(|s| s.parse::<i64>().ok());
        return n.map(Value::from).unwrap_or_else(|| i.clone());
    }
    for k in ["boolValue", "doubleValue", "bytesValue"] {
        if let Some(x) = v.get(k) {
            return x.clone();
        }
    }
    if let Some(a) = v["arrayValue"]["values"].as_array() {
        return Value::Array(a.iter().map(any).collect());
    }
    if let Some(kvs) = v["kvlistValue"]["values"].as_array() {
        return Value::Object(attributes(kvs));
    }
    Value::Null
}

pub(crate) fn attributes(kvs: &[Value]) -> Map<String, Value> {
    kvs.iter()
        .filter_map(|a| Some((a["key"].as_str()?.to_string(), any(&a["value"]))))
        .collect()
}

/// The attributes a model call's input is said under, in the dialects spans come in, and its output's.
const INPUTS: [&str; 7] = [
    "gen_ai.input.messages",
    "gen_ai.prompt",
    "ai.prompt.messages",
    "ai.prompt",
    "gen_ai.tool.call.arguments",
    "input.value",
    "span.input",
];
const OUTPUTS: [&str; 6] = [
    "gen_ai.output.messages",
    "gen_ai.completion",
    "ai.response.text",
    "gen_ai.tool.call.result",
    "output.value",
    "span.output",
];

/// Messages said one attribute a field (`gen_ai.prompt.0.role`, `llm.input_messages.0.message.content`), as a list.
fn indexed(attrs: &Map<String, Value>, prefix: &str) -> Option<Value> {
    let mut by: BTreeMap<usize, Map<String, Value>> = BTreeMap::new();
    for (k, v) in attrs {
        let Some((i, field)) = k.strip_prefix(prefix).and_then(|r| r.split_once('.')) else {
            continue;
        };
        let Ok(i) = i.parse::<usize>() else {
            continue;
        };
        let field = field.strip_prefix("message.").unwrap_or(field);
        by.entry(i).or_default().insert(field.into(), v.clone());
    }
    (!by.is_empty()).then(|| Value::Array(by.into_values().map(Value::Object).collect()))
}

/// What a stored span (OTLP JSON) says it was given and answered, and its system instructions: each as the span
/// says it, None where it says none.
pub(crate) fn io(span: &str) -> [Option<Value>; 3] {
    let v: Value = serde_json::from_str(span).unwrap_or(Value::Null);
    let attrs = attributes(v["attributes"].as_array().map_or(&[][..], Vec::as_slice));
    let first = |keys: &[&str], flat: [&str; 2]| {
        keys.iter()
            .find_map(|k| attrs.get(*k).filter(|v| !v.is_null()).cloned())
            .or_else(|| flat.iter().find_map(|p| indexed(&attrs, p)))
    };
    [
        first(&INPUTS, ["gen_ai.prompt.", "llm.input_messages."]),
        first(&OUTPUTS, ["gen_ai.completion.", "llm.output_messages."]),
        attrs.get("gen_ai.system_instructions").cloned(),
    ]
}

/// An item's span as it is stored now, from `spans`: the rows of its trace in the episodes the item cites. A span's
/// item says that span's input and output; a trace's its root's, or where the root says none the first input and
/// the last output a span of it says. None where the span (or every span of the trace) is gone.
pub(crate) fn resolved(spans: &[&SpanRow], span_id: &str) -> Option<Value> {
    let said: Vec<(&SpanRow, [Option<Value>; 3])> = spans
        .iter()
        .filter(|s| span_id.is_empty() || s.span_id == span_id)
        .map(|s| (*s, io(&s.span)))
        .collect();
    let ids: HashSet<&str> = said.iter().map(|(s, _)| s.span_id.as_str()).collect();
    // A span sent twice is said once: by the copy that says an input or an output, where one does.
    let (head, own) = match span_id.is_empty() {
        true => said
            .iter()
            .find(|(s, _)| !ids.contains(s.parent_span_id.as_str()))
            .or(said.first())?,
        false => said
            .iter()
            .find(|(_, io)| io[0].is_some() || io[1].is_some())
            .or(said.first())?,
    };
    let pick = |i: usize, last: bool| {
        let mut others = said.iter().filter_map(|(_, io)| io[i].clone());
        own[i].clone().or_else(|| match last {
            true => others.next_back(),
            false => others.next(),
        })
    };
    let mut v = json!({
        "service": head.service,
        "name": head.name,
        "started_at": when(head.started_at),
        "failed": head.status_code == 2,
        "input": pick(0, false),
        "output": pick(1, true),
    });
    if let Some(system) = pick(2, false) {
        v["system"] = system;
    }
    Some(v)
}

/// The spans of `rows` an item's row is read through: its trace's, in the episodes it cites.
pub(crate) fn spans_of<'a>(rows: &'a [SpanRow], item: &ListRow) -> Vec<&'a SpanRow> {
    rows.iter()
        .filter(|s| s.trace_id == item.trace_id && item.episodes.iter().any(|e| s.episode == e))
        .collect()
}

/// A set's item as its readers get it, with its span's input and output as stored now (`span`).
fn shown(r: &ListRow, span: Value, me: &str) -> Value {
    let mut v = json!({
        "kind": if r.span_id.is_empty() { "trace" } else { "span" },
        "trace_id": r.trace_id,
        "added_by": r.author,
        "added_at": when(r.recorded_at),
        "mine": crate::people::directory::forgets(&r.author, me),
    });
    if !r.span_id.is_empty() {
        v["span_id"] = json!(r.span_id);
    }
    for k in ["service", "name", "started_at", "failed", "system"] {
        if let Some(x) = span.get(k) {
            v[k] = x.clone();
        }
    }
    v["input"] = span["input"].clone();
    v["output"] = span["output"].clone();
    v["expected"] = json!(r.expected);
    if r.expected.is_some() {
        v["expected_kind"] = json!(r.expected_kind);
    }
    if let Some(note) = &r.note {
        v["note"] = json!(note);
    }
    v
}

/// `POST /traces/sets`: makes a set (`op: "create"`), adds a span or trace `who` may read to one (`add`) or takes
/// one out (`remove`). `pii`: whether the org masks personal identifiers.
pub async fn write(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    pii: bool,
    req: &Value,
) -> Result<Value> {
    match req["op"].as_str() {
        Some("create") => create(store, scope, who, pii, "set", req, Value::Null).await,
        Some("add") => add(store, scope, who, pii, req).await,
        Some("remove") => remove(store, scope, who, req).await,
        _ => Err(bad("op is create, add or remove")),
    }
}

async fn add(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    pii: bool,
    req: &Value,
) -> Result<Value> {
    let mut target = item_target(req)?;
    let note = text(req, "note", MAX_NOTE, pii)?;
    let expected = text(req, "expected", MAX_EXPECTED, pii)?;
    let label = match &req["expected_label"] {
        Value::Null => None,
        v => Some(
            v.as_str()
                .filter(|t| {
                    !t.is_empty()
                        && t.len() <= MAX_LABEL
                        && t.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                        && crate::pii::span_text(None, t, pii) == *t
                })
                .ok_or_else(|| {
                    bad(format!(
                        "expected_label is a label: up to {MAX_LABEL} letters, digits, '.', '_' and '-'"
                    ))
                })?
                .to_string(),
        ),
    };
    let (expected, expected_kind) = match (expected, label) {
        (Some(_), Some(_)) => return Err(bad("give expected or expected_label, not both")),
        (Some(t), None) => (Some(t), "text"),
        (None, Some(l)) => (Some(l), "label"),
        (None, None) => (None, ""),
    };
    let vis = store.visibility(scope, MAIN).await?;
    let episodes = readable(store, scope, &vis, who, &mut target).await?;
    let rows = store.otel_lists(scope).await?;
    let sets = lists(&rows, "set");
    let set = named(&sets, req, "set", scope).map_err(Refused::NotFound)?;
    let held = standing(&says(&rows, "set_item", &set.id, |_| true));
    let again = |r: &&ListRow| r.trace_id == target.trace_id && r.span_id == target.span_id;
    if held.len() >= MAX_ITEMS && !held.iter().any(again) {
        return Err(bad(format!(
            "set {} holds {MAX_ITEMS} items, the most one does",
            set.name
        )));
    }
    let mut row = ListRow {
        row_id: uuid::Uuid::new_v4().to_string(),
        kind: "set_item".into(),
        list_id: set.id.clone(),
        trace_id: target.trace_id.clone(),
        span_id: target.span_id.clone(),
        episodes,
        author: who.user().to_string(),
        state: "added".into(),
        expected,
        expected_kind: expected_kind.into(),
        note,
        ..Default::default()
    };
    // The item as it was added before, where this caller reads it and it cites other episodes than this one does
    // (the trace has more parts now, or they read fewer), is taken out with it: were this row erased with an
    // episode only it cites, the earlier one would otherwise stand again.
    let theirs = says(&rows, "set_item", &set.id, |e| vis.can_see_episode(e, who));
    let mut written = vec![row.clone()];
    written.extend(
        newest(&theirs)
            .into_iter()
            .filter(|r| r.state == "added" && again(r) && cited(r) != cited(&row))
            .map(|r| ListRow {
                episodes: r.episodes.clone(),
                state: "removed".into(),
                expected: None,
                expected_kind: String::new(),
                note: None,
                ..row.clone()
            }),
    );
    row.recorded_at = store.write_otel_lists(scope, &written).await?;
    let spans = store.otel_trace_spans(scope, &row.trace_id).await?;
    let span = resolved(&spans_of(&spans, &row), &row.span_id).unwrap_or(Value::Null);
    Ok(json!({"set": set.id, "item": shown(&row, span, who.user())}))
}

async fn remove(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let target = item_target(req)?;
    let vis = store.visibility(scope, MAIN).await?;
    let rows = store.otel_lists(scope).await?;
    let sets = lists(&rows, "set");
    let set = named(&sets, req, "set", scope).map_err(Refused::NotFound)?;
    // Every copy of the item this caller reads goes: one they can't read is not theirs to take out, nor to know of.
    let theirs = says(&rows, "set_item", &set.id, |e| vis.can_see_episode(e, who));
    let gone: Vec<ListRow> = newest(&theirs)
        .into_iter()
        .filter(|r| r.state == "added")
        .filter(|r| r.trace_id == target.trace_id && r.span_id == target.span_id)
        .map(|r| ListRow {
            row_id: uuid::Uuid::new_v4().to_string(),
            kind: "set_item".into(),
            list_id: set.id.clone(),
            trace_id: r.trace_id.clone(),
            span_id: r.span_id.clone(),
            episodes: r.episodes.clone(),
            author: who.user().to_string(),
            state: "removed".into(),
            ..Default::default()
        })
        .collect();
    if gone.is_empty() {
        return Err(Refused::NotFound(format!(
            "no {} you can read in set {}",
            target.named(),
            set.name
        ))
        .into());
    }
    let at = store.write_otel_lists(scope, &gone).await?;
    Ok(json!({"set": set.id, "removed": true, "at": when(at)}))
}

/// `/browse {op: "otel_sets"}`: the scope's test sets, by name, each with how many of its items `who` reads.
pub async fn list(store: &Store, scope: &Scope, who: &Principal, _req: &Value) -> Result<Value> {
    let vis = store.visibility(scope, MAIN).await?;
    let rows = store.otel_lists(scope).await?;
    let sets: Vec<Value> = lists(&rows, "set")
        .iter()
        .map(|l| {
            let theirs = says(&rows, "set_item", &l.id, |e| vis.can_see_episode(e, who));
            let mut v = l.shown();
            v["items"] = json!(standing(&theirs).len());
            v
        })
        .collect();
    Ok(json!({"total": sets.len(), "sets": sets}))
}

/// The items of the set a request names that `who` reads and whose spans are stored, each as [`shown`], in the
/// order they were added; with the set.
async fn items(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    req: &Value,
) -> Result<(List, Vec<Value>)> {
    let vis = store.visibility(scope, MAIN).await?;
    let rows = store.otel_lists(scope).await?;
    let sets = lists(&rows, "set");
    let set = named(&sets, req, "set", scope).map_err(crate::browse::bad)?;
    let theirs = says(&rows, "set_item", &set.id, |e| vis.can_see_episode(e, who));
    let stand = standing(&theirs);
    let traces: Vec<String> = stand
        .iter()
        .map(|r| r.trace_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let spans = store.otel_traces_spans(scope, &traces).await?;
    let items = stand
        .into_iter()
        .filter_map(|r| {
            let span = resolved(&spans_of(&spans, r), &r.span_id)?;
            Some(shown(r, span, who.user()))
        })
        .collect();
    Ok((set.clone(), items))
}

/// `/browse {op: "otel_set", set, limit?, offset?}`: one set and its items as `who` may read them, in the order
/// they were added, each with its span's input and output as stored now. An item on a trace they can't read is
/// left out as if it had never been added, and `total` doesn't count it.
pub async fn read(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let whole = |key: &str, default: usize, max: usize| match &req[key] {
        Value::Null => Ok(default),
        v => v
            .as_u64()
            .map(|n| n as usize)
            .filter(|n| *n <= max)
            .ok_or_else(|| crate::browse::bad(format!("{key} is a whole number, at most {max}"))),
    };
    let (limit, offset) = (
        whole("limit", PAGE, MAX_PAGE)?,
        whole("offset", 0, MAX_ITEMS)?,
    );
    let (set, items) = items(store, scope, who, req).await?;
    let total = items.len();
    let page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
    Ok(json!({"set": set.shown(), "total": total, "offset": offset, "items": page}))
}

/// `/browse {op: "otel_set_export", set}`: the set as JSON Lines (`jsonl`), a line an item `who` may read, in the
/// order they were added: `input` and `output` as its span says them now, `expected`, and its ids, for an
/// evaluation tool to run.
pub async fn export(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let (set, items) = items(store, scope, who, req).await?;
    let mut jsonl = String::new();
    for item in &items {
        let mut line = Map::new();
        for k in [
            "trace_id",
            "span_id",
            "system",
            "input",
            "output",
            "expected",
            "expected_kind",
            "note",
        ] {
            if let Some(v) = item.get(k) {
                line.insert(k.into(), v.clone());
            }
        }
        jsonl.push_str(&Value::Object(line).to_string());
        jsonl.push('\n');
    }
    Ok(json!({"set": set.shown(), "lines": items.len(), "jsonl": jsonl}))
}
