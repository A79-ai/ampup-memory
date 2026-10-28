//! Each person's activity in a memory, for its org's admins (`/admin {op: "activity"}`, the console's Studio):
//! what the answer log holds of them ([`crate::qa_log`]): their sessions, runs and logged answers, with the
//! questions asked, the answers given, and the facts, episodes and advice each used.
//!
//! An entry's words (its question and answer) are shown only where the reader may read everything it rests on:
//! a logged answer whose episodes they may all read, or their own. A session's transcript is kept to its asker,
//! and a run's trace to its recorder, so theirs show as counts and ids alone; ids of episodes the reader can't
//! read are left out.
//!
//! The org's `activity` setting turns it off (`set_settings {activity: false}`): an org that keeps people's
//! questions to themselves. Forgetting a person erases their rows from the log, so they leave this too.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::qa_log::Logged;

/// Longest answer shown, in characters: the console shows a preview, the log keeps it whole.
const ANSWER_PREVIEW: usize = 2_000;

/// What `entries` (the log, newest first) says of each person active since `since` (µs), and, for `user`, their
/// newest `limit` entries; for no `user`, everyone's.
pub fn view(
    entries: &[Logged],
    user: Option<&str>,
    since: i64,
    limit: usize,
    reader: &str,
    sees: impl Fn(&str) -> bool,
) -> Value {
    #[derive(Default)]
    struct Person {
        sessions: usize,
        runs: usize,
        answers: usize,
        helpful: usize,
        not_helpful: usize,
        facts: BTreeSet<String>,
        episodes: BTreeSet<String>,
        advice: BTreeSet<String>,
        last: i64,
    }
    let recent: Vec<&Logged> = entries
        .iter()
        .filter(|l| l.updated_at.max(l.asked_at) >= since)
        .collect();
    let mut people: BTreeMap<&str, Person> = BTreeMap::new();
    for l in &recent {
        let p = people.entry(l.asker.as_str()).or_default();
        match (l.kind.as_deref(), &l.session) {
            (Some("session"), _) | (_, Some(_)) => p.sessions += 1,
            (Some("run"), _) => p.runs += 1,
            _ => p.answers += 1,
        }
        match l.rating.as_deref() {
            Some("helpful") => p.helpful += 1,
            Some("not_helpful") => p.not_helpful += 1,
            _ => {}
        }
        p.facts.extend(l.cited.iter().cloned());
        p.episodes.extend(l.episodes.iter().cloned());
        if let Some(s) = &l.session {
            p.advice.extend(s.served.iter().cloned());
        }
        p.last = p.last.max(l.updated_at.max(l.asked_at));
    }
    let mut summary: Vec<Value> = people
        .iter()
        .map(|(u, p)| {
            json!({"user": u, "sessions": p.sessions, "runs": p.runs, "answers": p.answers,
                   "helpful": p.helpful, "not_helpful": p.not_helpful, "facts": p.facts.len(),
                   "episodes": p.episodes.len(), "advice": p.advice.len(), "last_active": p.last})
        })
        .collect();
    summary.sort_by_key(|v| std::cmp::Reverse(v["last_active"].as_i64()));
    let mut mine: Vec<&&Logged> = recent
        .iter()
        .filter(|l| user.is_none_or(|u| l.asker == u))
        .collect();
    mine.sort_by_key(|l| std::cmp::Reverse(l.updated_at.max(l.asked_at)));
    let shown: Vec<Value> = mine
        .iter()
        .take(limit)
        .map(|l| entry(l, readable(l, reader, &sees), &sees))
        .collect();
    json!({"people": summary, "entries": shown, "more": mine.len() > limit})
}

/// Whether `reader` may read `l`'s words: their own, or a logged answer resting only on episodes they may read.
pub(crate) fn readable(l: &Logged, reader: &str, sees: impl Fn(&str) -> bool) -> bool {
    l.asker == reader
        || (l.session.is_none()
            && l.kind.as_deref() != Some("run")
            && l.episodes.iter().all(|e| sees(e)))
}

fn entry(l: &Logged, words: bool, sees: impl Fn(&str) -> bool) -> Value {
    let kind = match (&l.session, l.kind.as_deref()) {
        (Some(_), _) | (_, Some("session")) => "session",
        (_, Some("run")) => "run",
        _ => "answer",
    };
    let episodes: Vec<&String> = l.episodes.iter().filter(|e| sees(e)).collect();
    let mut v = json!({"id": l.answer_id, "kind": kind, "user": l.asker, "asked_at": l.asked_at,
                       "updated_at": l.updated_at, "cited": l.cited.len(), "episodes": episodes,
                       "episodes_hidden": l.episodes.len() - episodes.len()});
    if !words {
        // Kept to its asker (a session's transcript, a run's trace) or resting on what the reader can't read.
        v["withheld"] = json!(true);
    } else {
        v["question"] = json!(l.question);
        v["cited"] = json!(l.cited);
    }
    if let Some(a) = l.answer.as_ref().filter(|_| words) {
        let cut: String = a.chars().take(ANSWER_PREVIEW).collect();
        v["answer"] = json!(cut);
        v["answer_cut"] = json!(cut.len() < a.len());
    }
    for (k, x) in [
        ("goal", &l.goal.clone().filter(|_| words)),
        ("rating", &l.rating),
        ("reward_reason", &l.reward_reason.clone().filter(|_| words)),
    ] {
        if let Some(x) = x {
            v[k] = json!(x);
        }
    }
    if let Some(r) = l.reward {
        v["reward"] = json!(r);
    }
    if let Some(s) = &l.session {
        v["session"] = json!({"harness": s.harness, "arm": s.arm, "served": s.served,
                              "withheld": s.withheld, "ended_at": s.ended_at, "ended_by": s.ended_by});
    }
    v
}
