//! Feedback on applications' traces ([`memstore_core::otel_feedback`]): a reader says a judged fact's verdict was
//! wrong, or marks an agent's reply good or bad, and an application sends its own users' thumbs up or down.
//!
//! One record attaches to one span, one trace or one session (a conversation), and holds a value (`good`, `bad`, or a
//! short label such as the verdict a judge should have given), an optional note, who wrote it and when.
//!
//! - **Write**: `POST /traces/feedback {trace_id, span_id?, value, note?}` on a span or a trace,
//!   `{conversation_id, service?, value, note?}` on a session; `{..., withdraw: true}` in place of a value takes the
//!   caller's own back. A person writes on what they may read: a span is read where its episode is
//!   ([`memstore_core::otel_spans`]), and the answer for a trace they can't read is the one a trace never sent gets.
//!   An application's ingest key writes on the spans it sent itself, and names the user of its own it writes for
//!   (`user`, an opaque id): it reads nothing back.
//! - **Read**: `/browse {op: "otel_feedback", trace_id}` (the trace's and its spans') or `{conversation_id,
//!   service?}` (the session's), and `{op: "otel_feedback_traces", days?}`: the traces and sessions with feedback
//!   given in the window, each with how many said `good`, `bad` or gave another label.
//!
//! Each author has one say per target: their newest stands, and a withdrawal leaves none. A note is masked as a
//! span's text is ([`crate::pii::span_text`]): credentials always, personal identifiers where the org asks.
//!
//! A record cites every episode its target was read through when it was given, as a vote on a fact cites the fact's
//! ([`crate::feedback`]): it is read only by someone who reads them all, so never beside a copy of the trace its
//! author couldn't have meant, and it goes when any of them is erased or expires, as that episode's spans do, and
//! with its author when they are forgotten.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use serde_json::{Value, json};

use crate::otel_feedback::FeedbackRow;
use crate::{MAIN, Principal, Scope, Store};

/// Longest note kept, in characters.
const MAX_NOTE: usize = 2000;
/// Longest value: `good`, `bad` or a label.
const MAX_VALUE: usize = 64;
/// Longest id of an application's own user.
const MAX_USER: usize = 128;
/// Longest name of a service or a conversation asked for.
const MAX_NAME: usize = 256;
/// Most days a list looks back.
const MAX_DAYS: u64 = 30;
/// Most traces, and most sessions, a list answers with, newest first.
const MAX_LISTED: usize = 1000;

/// A write or read refused, said back to the caller as is.
#[derive(Debug)]
pub enum Refused {
    /// What was asked makes no sense (400).
    Bad(String),
    /// Nothing there the caller may give feedback on (404): the same for what they can't read as for what was never
    /// sent.
    NotFound(String),
    /// Not this caller's to do (403).
    Forbidden(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Bad(m) | Refused::NotFound(m) | Refused::Forbidden(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Refused {}

pub(crate) fn bad(m: impl Into<String>) -> anyhow::Error {
    Refused::Bad(m.into()).into()
}

/// Who gives feedback.
#[derive(Clone, Copy)]
pub enum Giver<'a> {
    /// A person, on what they may read.
    Reader(&'a Principal),
    /// An application's ingest key (`key:<org>/<name>`), on the spans it sent.
    Key(&'a str),
}

/// What a record is on.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Target {
    pub(crate) kind: &'static str,
    pub(crate) trace_id: String,
    pub(crate) span_id: String,
    pub(crate) service: String,
    pub(crate) conversation: String,
}

impl Target {
    fn of(r: &FeedbackRow) -> Target {
        Target {
            kind: match r.kind.as_str() {
                "span" => "span",
                "session" => "session",
                _ => "trace",
            },
            trace_id: r.trace_id.clone(),
            span_id: r.span_id.clone(),
            service: r.service.clone(),
            conversation: r.conversation.clone(),
        }
    }

    /// As a refusal names it.
    pub(crate) fn named(&self) -> String {
        match self.kind {
            "span" => format!("span {} of trace {}", self.span_id, self.trace_id),
            "session" => format!("session {}", self.conversation),
            _ => format!("trace {}", self.trace_id),
        }
    }
}

fn hex_id(v: &Value, len: usize, what: &str) -> Result<Option<String>> {
    match v {
        Value::Null => Ok(None),
        v => v
            .as_str()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| t.len() == len && t.bytes().all(|c| c.is_ascii_hexdigit()))
            .map(Some)
            .ok_or_else(|| bad(format!("{what}: {len} hex digits"))),
    }
}

fn name(v: &Value, what: &str) -> Result<Option<String>> {
    match v {
        Value::Null => Ok(None),
        v => v
            .as_str()
            .filter(|t| !t.is_empty() && t.len() <= MAX_NAME && !t.chars().any(char::is_control))
            .map(|t| Some(t.to_string()))
            .ok_or_else(|| bad(format!("{what}, as the traces name it"))),
    }
}

/// The target a request names: a span (`trace_id` and `span_id`), a trace (`trace_id`) or a session
/// (`conversation_id`, with its `service` where two services share the id). `kind`, when given, must say the same.
pub(crate) fn target(req: &Value) -> Result<Target> {
    let trace = hex_id(&req["trace_id"], 32, "trace_id is a trace's id")?;
    let span = hex_id(&req["span_id"], 16, "span_id is a span's id")?;
    let conversation = name(&req["conversation_id"], "conversation_id is a session's id")?;
    let service = name(&req["service"], "service is a service's name")?;
    let t = match (trace, span, conversation) {
        (Some(trace_id), span, None) => Target {
            kind: if span.is_some() { "span" } else { "trace" },
            trace_id,
            span_id: span.unwrap_or_default(),
            service: String::new(),
            conversation: String::new(),
        },
        (None, None, Some(conversation)) => Target {
            kind: "session",
            trace_id: String::new(),
            span_id: String::new(),
            service: service.unwrap_or_default(),
            conversation,
        },
        _ => {
            return Err(bad(
                "name a trace (trace_id), one of its spans (trace_id and span_id) or a session (conversation_id)",
            ));
        }
    };
    match req["kind"].as_str() {
        None if req["kind"].is_null() => Ok(t),
        Some(k) if k == t.kind => Ok(t),
        _ => Err(bad(format!(
            "kind is span, trace or session, and what is named here is a {}",
            t.kind
        ))),
    }
}

/// Whether a span row's `writer` (`<sender> to <readers>`) names `key` as its sender.
fn sent_by(writer: &str, key: &str) -> bool {
    writer.split_once(" to ").is_some_and(|(s, _)| s == key)
}

/// The episodes `target` is read through that `giver` may give feedback on: those a person reads, or those an
/// application's key sent the spans of. A session with no `service` named takes the one service that has it (Err
/// where two do).
pub(crate) async fn episodes(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    giver: Giver<'_>,
    target: &mut Target,
) -> Result<BTreeSet<String>> {
    let reads = |episode: &str, writer: Option<&str>| match giver {
        Giver::Reader(who) => vis.can_see_episode(episode, who),
        Giver::Key(key) => writer.is_some_and(|w| sent_by(w, key)),
    };
    if target.kind != "session" {
        let refs = store.otel_trace_refs(scope, &target.trace_id).await?;
        return Ok(refs
            .iter()
            .filter(|r| target.kind == "trace" || r.span_id == target.span_id)
            .filter(|r| reads(&r.episode, Some(&r.writer)))
            .map(|r| r.episode.clone())
            .collect());
    }
    // A session's episodes are those its calls are rendered in ([`crate::otel_calls`]).
    let calls: Vec<(String, String)> = store
        .otel_calls(scope, |_| true)
        .await?
        .into_iter()
        .filter(|c| {
            c.conversation == target.conversation
                && (target.service.is_empty() || c.service == target.service)
        })
        .map(|c| (c.service.into(), c.episode.into()))
        .collect();
    let mine: HashSet<String> = match giver {
        Giver::Reader(_) => calls
            .iter()
            .filter(|(_, e)| reads(e, None))
            .map(|(_, e)| e.clone())
            .collect(),
        Giver::Key(_) => {
            let all: Vec<String> = calls
                .iter()
                .map(|(_, e)| e.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            store
                .otel_episode_refs(scope, &all)
                .await?
                .into_iter()
                .filter(|r| reads(&r.episode, Some(&r.writer)))
                .map(|r| r.episode)
                .collect()
        }
    };
    let services: BTreeSet<&str> = calls
        .iter()
        .filter(|(_, e)| mine.contains(e))
        .map(|(s, _)| s.as_str())
        .collect();
    if services.len() > 1 {
        return Err(bad(format!(
            "session {} is in more than one service: name its service ({})",
            target.conversation,
            services.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }
    if let Some(s) = services.into_iter().next() {
        target.service = s.to_string();
    }
    Ok(mine.into_iter().collect())
}

/// Whether row `a` was written after `b`; of one write's rows, the one that says something over those that take
/// an earlier say back.
fn newer(a: &FeedbackRow, b: &FeedbackRow) -> bool {
    (a.recorded_at, !a.value.is_empty()) > (b.recorded_at, !b.value.is_empty())
}

/// What stands of `rows` for a reader who reads the episodes `reads` says: each author's newest per target, where
/// it says something (not a withdrawal) and they read every episode it cites. An author's newest that they may not
/// read hides what that author said before it too. Newest first.
pub(crate) fn standing(rows: Vec<FeedbackRow>, reads: impl Fn(&str) -> bool) -> Vec<FeedbackRow> {
    let mut newest: HashMap<(Target, String, String), FeedbackRow> = HashMap::new();
    for r in rows {
        let key = (Target::of(&r), r.author.clone(), r.end_user.clone());
        if newest.get(&key).is_none_or(|n| newer(&r, n)) {
            newest.insert(key, r);
        }
    }
    let mut out: Vec<FeedbackRow> = newest
        .into_values()
        .filter(|r| !r.value.is_empty())
        .filter(|r| !r.episodes.is_empty() && r.episodes.iter().all(|e| reads(e)))
        .collect();
    out.sort_by(|a, b| {
        (b.recorded_at, &a.feedback_id, &a.author).cmp(&(a.recorded_at, &b.feedback_id, &b.author))
    });
    out
}

pub(crate) fn when(micros: i64) -> String {
    chrono::DateTime::from_timestamp_micros(micros)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// A record as its readers get it. `me`: the reader, whose own records say so.
fn shown(r: &FeedbackRow, me: Option<&str>) -> Value {
    let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
    let mut v = json!({
        "kind": Target::of(r).kind,
        "value": r.value,
        "author": r.author,
        "at": when(r.recorded_at),
    });
    for (k, s) in [
        ("trace_id", some(&r.trace_id)),
        ("span_id", some(&r.span_id)),
        ("service", some(&r.service)),
        ("conversation_id", some(&r.conversation)),
        ("user", some(&r.end_user)),
        ("note", r.note.clone()),
    ] {
        if let Some(s) = s {
            v[k] = json!(s);
        }
    }
    if let Some(me) = me {
        v["mine"] =
            json!(r.end_user.is_empty() && crate::people::directory::forgets(&r.author, me));
    }
    v
}

/// How many of `rows` say `good`, `bad`, or give another label (`relabelled`).
#[derive(Default)]
struct Counts {
    good: usize,
    bad: usize,
    relabelled: usize,
    newest: i64,
}

impl Counts {
    fn add(&mut self, r: &FeedbackRow) {
        match r.value.as_str() {
            "good" => self.good += 1,
            "bad" => self.bad += 1,
            _ => self.relabelled += 1,
        }
        self.newest = self.newest.max(r.recorded_at);
    }

    /// `v` with the counts, and when the newest was given (null where there is none).
    fn onto(self, mut v: Value) -> Value {
        let n = self.good + self.bad + self.relabelled;
        v["feedback"] = json!(n);
        v["good"] = json!(self.good);
        v["bad"] = json!(self.bad);
        v["relabelled"] = json!(self.relabelled);
        v["last_at"] = json!((n > 0).then(|| when(self.newest)));
        v
    }
}

/// `POST /traces/feedback`: records `giver`'s feedback on the span, trace or session `req` names, or withdraws it
/// (`withdraw: true`). `pii`: whether the org masks personal identifiers. Answers the record as its readers get it.
pub async fn give(
    store: &Store,
    scope: &Scope,
    giver: Giver<'_>,
    pii: bool,
    req: &Value,
) -> Result<Value> {
    let mut target = target(req)?;
    // As a span's text is kept: a credential is never stored, nor a personal identifier where the org asks.
    let clean = |text: &str| crate::pii::span_text(None, text, pii);
    let withdraw = match &req["withdraw"] {
        Value::Null | Value::Bool(false) => false,
        Value::Bool(true) => true,
        _ => return Err(bad("withdraw is true or false")),
    };
    let value = match (&req["value"], withdraw) {
        (Value::Null, true) => String::new(),
        (_, true) => return Err(bad("give a value or withdraw: true, not both")),
        (v, false) => v
            .as_str()
            .filter(|t| {
                !t.is_empty()
                    && t.len() <= MAX_VALUE
                    && t.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    && clean(t) == *t
            })
            .ok_or_else(|| {
                bad(format!(
                    "value is good, bad or a label: up to {MAX_VALUE} letters, digits, '.', '_' and '-'"
                ))
            })?
            .to_string(),
    };
    let note = match &req["note"] {
        Value::Null => None,
        v => {
            let t = v
                .as_str()
                .map(str::trim)
                .ok_or_else(|| bad("note is text"))?;
            if t.chars().count() > MAX_NOTE {
                return Err(bad(format!("note is at most {MAX_NOTE} characters")));
            }
            (!t.is_empty() && !withdraw).then(|| clean(t))
        }
    };
    let (author, end_user) = match (giver, &req["user"]) {
        (Giver::Reader(who), Value::Null) => (who.user().to_string(), String::new()),
        (Giver::Reader(_), _) => {
            return Err(Refused::Forbidden(
                "user names an application's own user: only its ingest key writes for one".into(),
            )
            .into());
        }
        (Giver::Key(key), Value::Null) => (key.to_string(), String::new()),
        (Giver::Key(key), v) => {
            let user = v
                .as_str()
                .filter(|t| {
                    !t.is_empty()
                        && t.len() <= MAX_USER
                        && t.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._:@+-".contains(&b))
                })
                .ok_or_else(|| {
                    bad(format!(
                        "user is the id of one of the application's users: up to {MAX_USER} letters, digits and ._:@+-"
                    ))
                })?;
            if clean(user) != user {
                return Err(bad(
                    "user is masked here as a credential or a personal identifier: send an opaque id",
                ));
            }
            (key.to_string(), user.to_string())
        }
    };
    let vis = store.visibility(scope, MAIN).await?;
    let reads = episodes(store, scope, &vis, giver, &mut target).await?;
    if reads.is_empty() {
        return Err(Refused::NotFound(match giver {
            Giver::Reader(_) => format!("no {} you can read in {scope}", target.named()),
            Giver::Key(_) => format!("no {} this key sent into {scope}", target.named()),
        })
        .into());
    }
    let all = store.otel_feedback(scope).await?;
    // A person's writes in a day are held as their feedback on memory is; an application's by its key's rate.
    if matches!(giver, Giver::Reader(_)) {
        let since = crate::now_micros() - 86_400_000_000;
        let today: HashSet<&str> = all
            .iter()
            .filter(|r| r.author == author && r.recorded_at >= since)
            .map(|r| r.feedback_id.as_str())
            .collect();
        if today.len() >= crate::feedback::MAX_PER_DAY {
            return Err(bad(format!(
                "{author} has given feedback on traces {} times in {scope} today, the most a day",
                today.len()
            )));
        }
    }
    // Their earlier say on this target, the newest per set of episodes cited. One that cites other episodes than
    // this write does (the trace has more parts now, or they read fewer) is taken back with it: were this write's row
    // erased with an episode only it cites, what they said before would otherwise stand again.
    let reads: Vec<String> = reads.into_iter().collect();
    let mut before: HashMap<Vec<String>, FeedbackRow> = HashMap::new();
    for mut r in all {
        if Target::of(&r) != target || r.author != author || r.end_user != end_user {
            continue;
        }
        r.episodes.sort();
        if before.get(&r.episodes).is_none_or(|n| newer(&r, n)) {
            before.insert(r.episodes.clone(), r);
        }
    }
    let last = before
        .values()
        .reduce(|a, b| if newer(b, a) { b } else { a });
    if withdraw && last.is_none_or(|r| r.value.is_empty()) {
        return Err(Refused::NotFound(format!(
            "no feedback of yours on {} to withdraw",
            target.named()
        ))
        .into());
    }
    let id = uuid::Uuid::new_v4().to_string();
    let row = |episodes: &[String], value: &str, note: Option<String>| FeedbackRow {
        feedback_id: id.clone(),
        kind: target.kind.to_string(),
        trace_id: target.trace_id.clone(),
        span_id: target.span_id.clone(),
        service: target.service.clone(),
        conversation: target.conversation.clone(),
        episodes: episodes.to_vec(),
        author: author.clone(),
        end_user: end_user.clone(),
        value: value.to_string(),
        note,
        recorded_at: 0,
    };
    let mut rows = vec![row(&reads, &value, note)];
    rows.extend(
        before
            .values()
            .filter(|r| !r.value.is_empty() && r.episodes != reads)
            .map(|r| row(&r.episodes, "", None)),
    );
    let at = store.write_otel_feedback(scope, &rows).await?;
    let mut written = rows.swap_remove(0);
    written.recorded_at = at;
    Ok(match withdraw {
        true => json!({"withdrawn": true, "kind": target.kind, "at": when(at)}),
        false => json!({"feedback": shown(&written, None)}),
    })
}

/// `/browse {op: "otel_feedback", trace_id}` or `{op: "otel_feedback", conversation_id, service?}`: the feedback
/// that stands on one trace and on its spans, or on one session, as `who` may read it: a record is read where the
/// episode its target is read through is, so one on a trace they can't read is left out as if never given. Newest
/// first, with how many say `good`, `bad` or another label.
pub async fn read(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let asked = target(req).map_err(|e| crate::browse::bad(e.to_string()))?;
    if asked.kind == "span" {
        return Err(crate::browse::bad(
            "name a trace (trace_id: its spans' feedback comes with it) or a session (conversation_id)",
        ));
    }
    let vis = store.visibility(scope, MAIN).await?;
    let rows: Vec<FeedbackRow> = store
        .otel_feedback(scope)
        .await?
        .into_iter()
        .filter(|r| match asked.kind {
            "session" => {
                r.kind == "session"
                    && r.conversation == asked.conversation
                    && (asked.service.is_empty() || r.service == asked.service)
            }
            _ => r.kind != "session" && r.trace_id == asked.trace_id,
        })
        .collect();
    let stands = standing(rows, |e| vis.can_see_episode(e, who));
    let mut counts = Counts::default();
    stands.iter().for_each(|r| counts.add(r));
    let mut out = match asked.kind {
        "session" => json!({"conversation_id": asked.conversation}),
        _ => json!({"trace_id": asked.trace_id}),
    };
    out["records"] = stands
        .iter()
        .map(|r| shown(r, Some(who.user())))
        .collect::<Vec<_>>()
        .into();
    Ok(counts.onto(out))
}

/// `/browse {op: "otel_feedback_traces", days?}`: the traces, and the sessions, with feedback that stands and was
/// given in the last `days` (1 to 30, 1 by default), as `who` may read it, newest first: each with how many records
/// it has (its spans' among a trace's) and how many say `good`, `bad` or another label (`relabelled`), so a list of
/// traces says "1 marked wrong" and filters on it.
pub async fn list(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let days = match &req["days"] {
        Value::Null => 1,
        v => v
            .as_u64()
            .filter(|d| (1..=MAX_DAYS).contains(d))
            .ok_or_else(|| crate::browse::bad("days is a whole number of days, 1 to 30"))?,
    };
    let since = crate::now_micros() - days as i64 * 86_400_000_000;
    let vis = store.visibility(scope, MAIN).await?;
    let stands = standing(store.otel_feedback(scope).await?, |e| {
        vis.can_see_episode(e, who)
    });
    let mut traces: BTreeMap<String, (Counts, BTreeSet<String>)> = BTreeMap::new();
    let mut sessions: BTreeMap<(String, String), Counts> = BTreeMap::new();
    for r in stands.iter().filter(|r| r.recorded_at >= since) {
        match r.kind.as_str() {
            "session" => sessions
                .entry((r.service.clone(), r.conversation.clone()))
                .or_default()
                .add(r),
            _ => {
                let (counts, spans) = traces.entry(r.trace_id.clone()).or_default();
                counts.add(r);
                if !r.span_id.is_empty() {
                    spans.insert(r.span_id.clone());
                }
            }
        }
    }
    let newest_first = |list: &mut Vec<Value>| {
        list.sort_by(|a, b| b["last_at"].as_str().cmp(&a["last_at"].as_str()));
        let total = list.len();
        list.truncate(MAX_LISTED);
        total
    };
    let mut traces: Vec<Value> = traces
        .into_iter()
        .map(|(id, (c, spans))| c.onto(json!({"trace_id": id, "spans": spans.len()})))
        .collect();
    let mut sessions: Vec<Value> = sessions
        .into_iter()
        .map(|((service, conv), c)| c.onto(json!({"service": service, "conversation_id": conv})))
        .collect();
    let (total, total_sessions) = (newest_first(&mut traces), newest_first(&mut sessions));
    Ok(json!({
        "days": days,
        "traces": traces,
        "total": total,
        "sessions": sessions,
        "total_sessions": total_sessions,
    }))
}
