//! Review queues over applications' traces ([`memstore_core::otel_lists`]): a named queue, kept by an org or a
//! team, of spans and traces waiting for a person's feedback ([`crate::trace_feedback`]).
//!
//! A queue has a rule that says which traces enter it, and takes items by hand too. The rule is an object whose
//! conditions must all hold: `kind` (the trace's kind, `ampup.trace.kind`), `service` (a span of the trace is that
//! service's), `error: true` (a span of it failed) and `judge` (`{outcome?, confidence_under?}`: a judge call's
//! span that says that outcome, `ampup.judge.outcome`, or a confidence, `ampup.judge.confidence`, under that
//! number; the item is then that span, not its trace). A queue with no rule holds what is added by hand.
//!
//! Nothing runs in the background: the rule is evaluated when the queue is read, over the window asked for (`days`,
//! 1 to 30, 1 by default) and over the spans the reader may read, so what a rule lets in is stored nowhere. An item
//! is done when a person's feedback stands on it that the reader reads (on the span, or for a trace's item on the
//! trace or any span of it; for an item added by hand, feedback given since; never what an application's key sent
//! for its users), or when someone said so (`done`).
//!
//! - **Write**: `POST /traces/queues {op: "create", name, rule?}`, `{op: "add", queue, trace_id, span_id?, note?}`,
//!   `{op: "next", queue, days?, skip?}` (takes the item waiting longest that nobody else took in the last
//!   [`HOLD_MINUTES`] minutes, with its span's input and output; `skip`, `[{trace_id, span_id?}]`, passes over
//!   the items a reviewer put aside, theirs held or not) and `{op: "done", queue, trace_id, span_id?}`,
//!   by a person who reads and writes this memory.
//! - **Read**: `/browse {op: "otel_queues", days?}` (the queues, each with how many items wait and how many are
//!   done) and `{op: "otel_queue", queue, days?, state?}` (one queue's items).
//!
//! What is said of an item (added, taken, done) cites every episode its target was read through then, as an item
//! of a test set does ([`crate::trace_sets`]): read only by who reads them all, gone when any of them is erased or
//! expires, and with its author when they are forgotten. So an item on a trace a reader can't read is not theirs
//! to see, to take or to count, whether a rule let it in or a person did.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use memstore_core::genai_trace::{JUDGE_OUTCOME, KIND_AGENT, KIND_GENERIC, TRACE_KIND};
use serde_json::{Value, json};

use crate::otel_feedback::FeedbackRow;
use crate::otel_lists::ListRow;
use crate::otel_spans::SpanRow;
use crate::trace_feedback::{Refused, bad, when};
use crate::trace_sets::{List, MAX_ITEMS, MAX_NOTE, item_target, lists, named, readable, says};
use crate::{MAIN, Principal, Scope, Store};

/// How long an item taken (`next`) is held for the reviewer who took it.
const HOLD_MINUTES: i64 = 15;
/// Most days a queue's rule looks back.
const MAX_DAYS: u64 = 30;
/// Most items one read of a queue answers with.
const MAX_LISTED: usize = 500;
/// The attribute a judge call's span says how sure its verdict is under, beside its outcome
/// ([`JUDGE_OUTCOME`]), as a span's row keeps them for a list: a number.
const JUDGE_CONFIDENCE: &str = "ampup.judge.confidence";

/// Which traces enter a queue.
#[derive(Clone, Debug, Default, PartialEq)]
struct Rule {
    kind: Option<String>,
    service: Option<String>,
    error: bool,
    judge: Option<(Option<String>, Option<f64>)>,
}

impl Rule {
    /// The rule a request gives (`rule`), with what it is stored as. None for a queue filled by hand alone.
    fn given(v: &Value) -> Result<Option<(Rule, Value)>> {
        let word = |v: &Value, what: &str, max: usize| match v {
            Value::Null => Ok(None),
            v => v
                .as_str()
                .filter(|t| !t.is_empty() && t.len() <= max && !t.chars().any(char::is_control))
                .map(|t| Some(t.to_string()))
                .ok_or_else(|| bad(format!("rule.{what}, as the traces name it"))),
        };
        let o = match v {
            Value::Null => return Ok(None),
            Value::Object(o) => o,
            _ => return Err(bad("rule is an object: {kind?, service?, error?, judge?}")),
        };
        if let Some(k) = o
            .keys()
            .find(|k| !["kind", "service", "error", "judge"].contains(&k.as_str()))
        {
            return Err(bad(format!(
                "rule.{k} is no condition: kind, service, error and judge are"
            )));
        }
        let judge = match &v["judge"] {
            Value::Null => None,
            Value::Object(j) => {
                if let Some(k) = j
                    .keys()
                    .find(|k| !["outcome", "confidence_under"].contains(&k.as_str()))
                {
                    return Err(bad(format!(
                        "rule.judge.{k} is no condition: outcome and confidence_under are"
                    )));
                }
                let under = match &v["judge"]["confidence_under"] {
                    Value::Null => None,
                    n => Some(n.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
                        bad("rule.judge.confidence_under is a number: a confidence below it enters")
                    })?),
                };
                Some((word(&v["judge"]["outcome"], "judge.outcome", 64)?, under))
            }
            _ => {
                return Err(bad(
                    "rule.judge is an object: {outcome?, confidence_under?}",
                ));
            }
        };
        let rule = Rule {
            kind: word(&v["kind"], "kind is a trace's kind", 40)?,
            service: word(&v["service"], "service is a service's name", 256)?,
            error: match &v["error"] {
                Value::Null => false,
                e => e
                    .as_bool()
                    .ok_or_else(|| bad("rule.error is true or false"))?,
            },
            judge,
        };
        if rule == Rule::default() {
            return Ok(None);
        }
        let mut stored = json!({});
        if let Some(k) = &rule.kind {
            stored["kind"] = json!(k);
        }
        if let Some(s) = &rule.service {
            stored["service"] = json!(s);
        }
        if rule.error {
            stored["error"] = json!(true);
        }
        if let Some((outcome, under)) = &rule.judge {
            stored["judge"] = json!({});
            if let Some(o) = outcome {
                stored["judge"]["outcome"] = json!(o);
            }
            if let Some(u) = under {
                stored["judge"]["confidence_under"] = json!(u);
            }
        }
        Ok(Some((rule, stored)))
    }

    /// The rule a queue was stored with.
    fn stored(v: &Value) -> Option<Rule> {
        Rule::given(v).ok().flatten().map(|(r, _)| r)
    }

    /// What of one trace enters, from the `spans` of it a reader may read (their heads): the trace (an empty span
    /// id), or with a `judge` condition each judge call's span that meets it. With when each started.
    /// `acts`: whether the rows kept of its calls say model calls and tool runs both ([`kind_of`]).
    fn lets_in(&self, spans: &[&SpanRow], acts: bool) -> Vec<(String, i64)> {
        let start = spans.iter().map(|s| s.started_at).min().unwrap_or_default();
        if self
            .kind
            .as_deref()
            .is_some_and(|k| kind_of(spans, acts) != k)
            || self
                .service
                .as_deref()
                .is_some_and(|v| !spans.iter().any(|s| s.service == v))
            || (self.error && !spans.iter().any(|s| s.status_code == 2))
        {
            return vec![];
        }
        let Some((outcome, under)) = &self.judge else {
            return vec![(String::new(), start)];
        };
        let mut out: Vec<(String, i64)> = spans
            .iter()
            .filter(|s| s.listed_attrs.contains("ampup.judge."))
            .filter(|s| {
                let said = listed(s);
                outcome
                    .as_deref()
                    .is_none_or(|o| said[JUDGE_OUTCOME].as_str() == Some(o))
                    && under.is_none_or(|u| said[JUDGE_CONFIDENCE].as_f64().is_some_and(|c| c < u))
                    && (said.get(JUDGE_OUTCOME).is_some() || said.get(JUDGE_CONFIDENCE).is_some())
            })
            .map(|s| (s.span_id.clone(), s.started_at))
            .collect();
        out.sort();
        out.dedup_by(|a, b| a.0 == b.0);
        out
    }
}

/// What a span's row says for a list (its `ampup.*` attributes), as JSON.
fn listed(s: &SpanRow) -> Value {
    serde_json::from_str(&s.listed_attrs).unwrap_or(Value::Null)
}

/// The kind of the trace whose spans a reader may read are `spans`, as a list of traces says it (`crate::otel`'s
/// `trace_kind`, which this follows): the one its root names, else an agent's where a span is an agent's run or
/// where model calls come with tool runs (as its spans' rows say, or `acts`: as the rows kept of its calls do),
/// else generic.
pub(crate) fn kind_of(spans: &[&SpanRow], acts: bool) -> String {
    let ids: HashSet<&str> = spans.iter().map(|s| s.span_id.as_str()).collect();
    let root = spans
        .iter()
        .find(|s| !ids.contains(s.parent_span_id.as_str()))
        .or(spans.first());
    let named = root.and_then(|r| {
        listed(r)[TRACE_KIND]
            .as_str()
            .filter(|k| {
                (1..=40).contains(&k.len())
                    && k.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
            })
            .map(str::to_string)
    });
    named.unwrap_or_else(|| {
        let any = |what: &str| {
            spans.iter().any(|s| {
                s.listed_attrs.contains(&format!("\"{what}\"")) && !listed(s)[what].is_null()
            })
        };
        let agent = any("agent") || acts || (any("call") && any("tool"));
        if agent { KIND_AGENT } else { KIND_GENERIC }.to_string()
    })
}

/// One item of a queue, as one reader reads it.
#[derive(Clone, Debug)]
struct Item {
    trace_id: String,
    span_id: String,
    /// When it entered: when it was added by hand, else when its trace (or its span) started.
    entered: i64,
    /// Who added it by hand, with their note; None for one the rule let in.
    added: Option<(String, Option<String>)>,
    /// Who holds it now (`next`), and since when.
    taken: Option<(String, i64)>,
    /// When it was done and how: `feedback` or `marked`.
    done: Option<(i64, &'static str)>,
}

impl Item {
    fn state(&self) -> &'static str {
        match (&self.done, &self.taken) {
            (Some(_), _) => "done",
            (None, Some(_)) => "taken",
            _ => "waiting",
        }
    }

    fn shown(&self) -> Value {
        let mut v = json!({
            "kind": if self.span_id.is_empty() { "trace" } else { "span" },
            "trace_id": self.trace_id,
            "state": self.state(),
            "by": if self.added.is_some() { "hand" } else { "rule" },
            "entered_at": when(self.entered),
        });
        if !self.span_id.is_empty() {
            v["span_id"] = json!(self.span_id);
        }
        if let Some((who, note)) = &self.added {
            v["added_by"] = json!(who);
            if let Some(note) = note {
                v["note"] = json!(note);
            }
        }
        if let Some((who, at)) = &self.taken {
            v["taken_by"] = json!(who);
            v["taken_at"] = json!(when(*at));
        }
        if let Some((at, how)) = &self.done {
            v["done_at"] = json!(when(*at));
            v["done_by"] = json!(how);
        }
        v
    }
}

/// What a reader reads of a scope's traces, to read its queues from: the heads of the spans of the window that
/// are theirs, by trace, the feedback that stands for them, and every row of the lists.
struct Read {
    by_trace: BTreeMap<String, Vec<SpanRow>>,
    /// The traces the rows kept of whose calls say model calls and tool runs both.
    acts: HashSet<String>,
    feedback: Vec<FeedbackRow>,
    rows: Vec<ListRow>,
    vis: std::sync::Arc<crate::Vis>,
    now: i64,
}

impl Read {
    async fn of(store: &Store, scope: &Scope, who: &Principal, days: u64) -> Result<Read> {
        let now = crate::now_micros();
        let vis = store.visibility(scope, MAIN).await?;
        let since = now - days as i64 * 86_400_000_000;
        let mut by_trace: BTreeMap<String, Vec<SpanRow>> = BTreeMap::new();
        for s in store.otel_span_heads(scope, since).await? {
            if vis.can_see_episode(&s.episode, who) {
                by_trace.entry(s.trace_id.clone()).or_default().push(s);
            }
        }
        let (mut models, mut tools) = (HashSet::new(), HashSet::new());
        for c in store.otel_calls(scope).await? {
            if c.started_at >= since && vis.can_see_episode(&c.episode, who) {
                let trace = c.call_id.split(':').next().unwrap_or_default().to_string();
                match c.kind.as_str() {
                    "model" => models.insert(trace),
                    _ => tools.insert(trace),
                };
            }
        }
        // A reviewer's feedback: a person's. What an application's key sent for its own users is no review.
        let people: Vec<FeedbackRow> = store
            .otel_feedback(scope)
            .await?
            .into_iter()
            .filter(|f| f.end_user.is_empty() && !f.author.starts_with("key:"))
            .collect();
        let feedback = crate::trace_feedback::standing(people, |e| vis.can_see_episode(e, who));
        Ok(Read {
            by_trace,
            acts: models.intersection(&tools).cloned().collect(),
            feedback,
            rows: store.otel_lists(scope).await?,
            vis,
            now,
        })
    }

    /// The items of `queue` as `who` reads them, the one that entered first first.
    fn items(&self, queue: &List, who: &Principal) -> Vec<Item> {
        let mut items: BTreeMap<(String, String), Item> = BTreeMap::new();
        if let Some(rule) = Rule::stored(&queue.rule) {
            for (trace, spans) in &self.by_trace {
                let spans: Vec<&SpanRow> = spans.iter().collect();
                for (span_id, entered) in rule.lets_in(&spans, self.acts.contains(trace)) {
                    items.insert(
                        (trace.clone(), span_id.clone()),
                        Item {
                            trace_id: trace.clone(),
                            span_id,
                            entered,
                            added: None,
                            taken: None,
                            done: None,
                        },
                    );
                }
            }
        }
        // What was said of each target that this reader reads, oldest first: added and removed by hand, taken, done.
        let theirs = says(&self.rows, "queue_item", &queue.id, |e| {
            self.vis.can_see_episode(e, who)
        });
        let mut said: BTreeMap<(String, String), Vec<&ListRow>> = BTreeMap::new();
        for r in theirs {
            said.entry((r.trace_id.clone(), r.span_id.clone()))
                .or_default()
                .push(r);
        }
        for (key, rows) in &said {
            let by_hand = rows
                .iter()
                .rev()
                .find(|r| r.state == "added" || r.state == "removed")
                .filter(|r| r.state == "added");
            if let Some(r) = by_hand {
                let item = items.entry(key.clone()).or_insert_with(|| Item {
                    trace_id: key.0.clone(),
                    span_id: key.1.clone(),
                    entered: r.recorded_at,
                    added: None,
                    taken: None,
                    done: None,
                });
                item.entered = r.recorded_at;
                item.added = Some((r.author.clone(), r.note.clone()));
            }
            let Some(item) = items.get_mut(key) else {
                continue;
            };
            // Added by hand, it waits again from then: what was said of it before no longer holds.
            let since = by_hand.map_or(0, |r| r.recorded_at);
            let last = |state: &str| {
                rows.iter()
                    .rev()
                    .find(|r| r.state == state && r.recorded_at >= since)
            };
            item.done = last("done").map(|r| (r.recorded_at, "marked"));
            item.taken = last("taken")
                .filter(|r| self.now - r.recorded_at < HOLD_MINUTES * 60_000_000)
                .map(|r| (r.author.clone(), r.recorded_at));
        }
        // Feedback the reader reads on an item's span, or for a trace's item on the trace or any span of it.
        for item in items.values_mut().filter(|i| i.done.is_none()) {
            let since = if item.added.is_some() {
                item.entered
            } else {
                0
            };
            item.done = self
                .feedback
                .iter()
                .filter(|f| f.kind != "session" && f.trace_id == item.trace_id)
                .filter(|f| item.span_id.is_empty() || f.span_id == item.span_id)
                .filter(|f| f.recorded_at >= since)
                .map(|f| f.recorded_at)
                .max()
                .map(|at| (at, "feedback"));
        }
        let mut out: Vec<Item> = items.into_values().collect();
        out.sort_by(|a, b| {
            (a.entered, &a.trace_id, &a.span_id).cmp(&(b.entered, &b.trace_id, &b.span_id))
        });
        out
    }
}

/// `next`'s `skip`: the items, `[{trace_id, span_id?}]`, it passes over.
fn skipped(req: &Value) -> Result<HashSet<(&str, &str)>> {
    let Some(list) = req.get("skip").filter(|v| !v.is_null()) else {
        return Ok(HashSet::new());
    };
    let list = list
        .as_array()
        .filter(|l| l.len() <= MAX_SKIPPED)
        .ok_or_else(|| bad(format!("skip is a list of at most {MAX_SKIPPED} items")))?;
    list.iter()
        .map(|i| match (i["trace_id"].as_str(), &i["span_id"]) {
            (Some(t), Value::Null) => Ok((t, "")),
            (Some(t), Value::String(s)) => Ok((t, s.as_str())),
            _ => Err(bad("each item skipped is {trace_id, span_id?}")),
        })
        .collect()
}

/// The most items one `next` passes over.
const MAX_SKIPPED: usize = 1000;

fn days(req: &Value, default: u64) -> Result<u64> {
    match &req["days"] {
        Value::Null => Ok(default),
        v => v
            .as_u64()
            .filter(|d| (1..=MAX_DAYS).contains(d))
            .ok_or_else(|| bad("days is a whole number of days, 1 to 30")),
    }
}

/// A say about an item of `queue`: on `target`, citing `episodes`.
fn say(
    queue: &List,
    who: &Principal,
    item: (&str, &str),
    episodes: Vec<String>,
    state: &str,
) -> ListRow {
    ListRow {
        row_id: uuid::Uuid::new_v4().to_string(),
        kind: "queue_item".into(),
        list_id: queue.id.clone(),
        trace_id: item.0.to_string(),
        span_id: item.1.to_string(),
        episodes,
        author: who.user().to_string(),
        state: state.into(),
        ..Default::default()
    }
}

/// `POST /traces/queues`: makes a queue (`op: "create"`), adds a span or trace `who` may read to one by hand
/// (`add`), takes the next item waiting in one (`next`) or says one is done (`done`). `pii`: whether the org masks
/// personal identifiers.
pub async fn write(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    pii: bool,
    req: &Value,
) -> Result<Value> {
    match req["op"].as_str() {
        Some("create") => {
            let rule = Rule::given(&req["rule"])?.map_or(Value::Null, |(_, stored)| stored);
            crate::trace_sets::create(store, scope, who, pii, "queue", req, rule).await
        }
        Some("add") => add(store, scope, who, pii, req).await,
        Some("next") => next(store, scope, who, req).await,
        Some("done") => done(store, scope, who, req).await,
        _ => Err(bad("op is create, add, next or done")),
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
    let note = crate::trace_sets::text(req, "note", MAX_NOTE, pii)?;
    let vis = store.visibility(scope, MAIN).await?;
    let episodes = readable(store, scope, &vis, who, &mut target).await?;
    let rows = store.otel_lists(scope).await?;
    let queues = lists(&rows, "queue");
    let queue = named(&queues, req, "queue", scope).map_err(Refused::NotFound)?;
    let mut by_hand: HashMap<(&str, &str, Vec<&str>), &str> = HashMap::new();
    for r in says(&rows, "queue_item", &queue.id, |_| true) {
        if r.state == "added" || r.state == "removed" {
            let mut eps: Vec<&str> = r.episodes.iter().map(String::as_str).collect();
            eps.sort_unstable();
            by_hand.insert((&r.trace_id, &r.span_id, eps), &r.state);
        }
    }
    if by_hand.values().filter(|s| **s == "added").count() >= MAX_ITEMS {
        return Err(bad(format!(
            "queue {} holds {MAX_ITEMS} items added by hand, the most one does",
            queue.name
        )));
    }
    let mut row = say(
        queue,
        who,
        (&target.trace_id, &target.span_id),
        episodes,
        "added",
    );
    row.note = note;
    let at = store
        .write_otel_lists(scope, std::slice::from_ref(&row))
        .await?;
    let item = Item {
        trace_id: row.trace_id,
        span_id: row.span_id,
        entered: at,
        added: Some((row.author, row.note)),
        taken: None,
        done: None,
    };
    Ok(json!({"queue": queue.id, "item": item.shown()}))
}

async fn next(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let days = days(req, 1)?;
    let read = Read::of(store, scope, who, days).await?;
    let queues = lists(&read.rows, "queue");
    let queue = named(&queues, req, "queue", scope).map_err(Refused::NotFound)?;
    let items = read.items(queue, who);
    let mine = |i: &Item| {
        i.taken
            .as_ref()
            .is_some_and(|(by, _)| crate::people::directory::forgets(by, who.user()))
    };
    let open: Vec<&Item> = items.iter().filter(|i| i.done.is_none()).collect();
    let waiting = open.len();
    // What the reviewer put aside this time round (Skip): passed over, whoever holds it.
    let skipped = skipped(req)?;
    let left: Vec<&Item> = open
        .iter()
        .copied()
        .filter(|i| !skipped.contains(&(i.trace_id.as_str(), i.span_id.as_str())))
        .collect();
    // The one this reviewer holds already, else the one waiting longest that nobody holds.
    let pick = left
        .iter()
        .find(|i| mine(i))
        .or_else(|| left.iter().find(|i| i.taken.is_none()));
    let Some(item) = pick else {
        return Ok(json!({"queue": queue.id, "days": days, "item": null, "waiting": waiting}));
    };
    // Held by this reviewer already: said again, not taken again.
    let held = item
        .taken
        .as_ref()
        .filter(|_| mine(item))
        .map(|(_, at)| *at);
    let mut target = crate::trace_feedback::Target {
        kind: if item.span_id.is_empty() {
            "trace"
        } else {
            "span"
        },
        trace_id: item.trace_id.clone(),
        span_id: item.span_id.clone(),
        service: String::new(),
        conversation: String::new(),
    };
    let episodes = readable(store, scope, &read.vis, who, &mut target).await?;
    let row = say(
        queue,
        who,
        (&item.trace_id, &item.span_id),
        episodes,
        "taken",
    );
    let at = match held {
        Some(at) => at,
        None => {
            store
                .write_otel_lists(scope, std::slice::from_ref(&row))
                .await?
        }
    };
    let mut taken = (*item).clone();
    taken.taken = Some((row.author.clone(), at));
    let spans = store.otel_trace_spans(scope, &row.trace_id).await?;
    let span =
        crate::trace_sets::resolved(&crate::trace_sets::spans_of(&spans, &row), &row.span_id);
    let mut shown = taken.shown();
    shown["span"] = json!(span);
    shown["held_until"] = json!(when(at + HOLD_MINUTES * 60_000_000));
    Ok(json!({"queue": queue.id, "days": days, "item": shown, "waiting": waiting}))
}

async fn done(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let mut target = item_target(req)?;
    let read = Read::of(store, scope, who, MAX_DAYS).await?;
    let episodes = readable(store, scope, &read.vis, who, &mut target).await?;
    let queues = lists(&read.rows, "queue");
    let queue = named(&queues, req, "queue", scope).map_err(Refused::NotFound)?;
    let items = read.items(queue, who);
    let Some(item) = items
        .iter()
        .find(|i| i.trace_id == target.trace_id && i.span_id == target.span_id)
    else {
        return Err(Refused::NotFound(format!(
            "no {} in queue {} for you",
            target.named(),
            queue.name
        ))
        .into());
    };
    if let Some((at, how)) = &item.done {
        return Ok(json!({"queue": queue.id, "done": true, "at": when(*at), "by": how}));
    }
    let row = say(
        queue,
        who,
        (&item.trace_id, &item.span_id),
        episodes,
        "done",
    );
    let at = store.write_otel_lists(scope, &[row]).await?;
    Ok(json!({"queue": queue.id, "done": true, "at": when(at), "by": "marked"}))
}

/// `/browse {op: "otel_queues", days?}`: the scope's review queues, by name, each with its rule and how many of its
/// items wait (`waiting`, those someone holds among them: `taken`) and how many are `done`, as `who` reads them
/// over the last `days` (1 to 30, 1 by default): an item on a trace they can't read is not counted.
pub async fn list(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let days = days(req, 1).map_err(|e| crate::browse::bad(e.to_string()))?;
    let read = Read::of(store, scope, who, days).await?;
    let queues: Vec<Value> = lists(&read.rows, "queue")
        .iter()
        .map(|q| {
            let items = read.items(q, who);
            let count = |state: &str| items.iter().filter(|i| i.state() == state).count();
            let mut v = q.shown();
            v["waiting"] = json!(count("waiting") + count("taken"));
            v["taken"] = json!(count("taken"));
            v["done"] = json!(count("done"));
            v
        })
        .collect();
    Ok(json!({"days": days, "total": queues.len(), "queues": queues}))
}

/// `/browse {op: "otel_queue", queue, days?, state?}`: one queue's items as `who` reads them over the last `days`,
/// the one that entered first first, each with its state (`waiting`, `taken` or `done`) and whether the rule or a
/// person let it in; `state: "waiting"` (those taken among them) or `"done"` keeps those alone.
pub async fn read(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let bad = |m: String| crate::browse::bad(m);
    let days = days(req, 1).map_err(|e| bad(e.to_string()))?;
    let keep: fn(&Item) -> bool = match req["state"].as_str() {
        None if req["state"].is_null() => |_| true,
        Some("waiting") => |i| i.done.is_none(),
        Some("done") => |i| i.done.is_some(),
        _ => return Err(bad("state is waiting or done".into())),
    };
    let read = Read::of(store, scope, who, days).await?;
    let queues = lists(&read.rows, "queue");
    let queue = named(&queues, req, "queue", scope).map_err(bad)?;
    let items = read.items(queue, who);
    let count = |state: &str| items.iter().filter(|i| i.state() == state).count();
    let listed: Vec<Value> = items
        .iter()
        .filter(|i| keep(i))
        .take(MAX_LISTED)
        .map(Item::shown)
        .collect();
    Ok(json!({
        "queue": queue.shown(),
        "days": days,
        "waiting": count("waiting") + count("taken"),
        "taken": count("taken"),
        "done": count("done"),
        "items": listed,
    }))
}
