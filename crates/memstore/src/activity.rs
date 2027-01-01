//! Each person's activity in a memory, for its org's admins (`/admin {op: "activity"}`, the console's Studio):
//! what the answer log holds of them ([`crate::qa_log`]): their sessions, runs and logged answers, with the
//! questions asked, the answers given, and the facts, episodes and advice each used.
//!
//! An org's admins read all of it, every person's words included, and a session's or a run's transcript
//! (`/admin {op: "conversation"}`, [`transcript`]): Studio is where they trace what went wrong in a conversation.
//! The org's `activity` setting turns all of it off (`set_settings {activity: false}`): an org that keeps people's
//! questions to themselves. Forgetting a person erases their rows from the log, so they leave this too.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};

use crate::qa_log::Logged;
use crate::{Scope, Store};

/// Longest answer shown, in characters: the console shows a preview, the log keeps it whole.
const ANSWER_PREVIEW: usize = 2_000;
/// Longest transcript shown, in characters: its end, where a conversation went wrong.
const TRANSCRIPT_MAX: usize = 200_000;

/// Which of the window's entries a list reads, and from where (`/admin {op: "activity"}`'s `light`, `gaps_only` and
/// `after`).
#[derive(Default)]
pub struct Listing {
    /// A list's read: only the entries a row shows (no session opened with nothing asked yet), each one of several
    /// parts of a conversation with its `part`, worked out over the whole window rather than the page.
    pub light: bool,
    /// Only the entries not answered well ([`gap`]), each with its `why`.
    pub gaps_only: bool,
    /// Where the page starts: after this entry (its time and id, a page's `next`).
    pub after: Option<(i64, String)>,
}

impl Listing {
    /// What a kept answer is kept by, of the listing.
    pub fn key(&self) -> String {
        format!(
            "{} {} {}",
            self.light,
            self.gaps_only,
            self.after
                .as_ref()
                .map_or_else(String::new, |(t, id)| format!("{t}:{id}"))
        )
    }
}

/// A page's `next`, read back: `<time>:<id>`.
pub fn cursor_of(s: &str) -> Option<(i64, String)> {
    let (t, id) = s.split_once(':')?;
    Some((t.parse().ok()?, id.to_string()))
}

/// When an entry was last active: where the list orders it, newest first.
fn active(l: &Logged) -> i64 {
    l.updated_at.max(l.asked_at)
}

/// What `entries` (the log, newest first) says of each person active since `since` (µs), and, for `user`, their
/// newest `limit` entries; for no `user`, everyone's (`how` narrows them, and says where the page starts: its `next`
/// says where the one after starts). `gaps` counts the entries in the window not answered well, by why ([`gap`]),
/// all of them, not only the `limit` listed.
pub(crate) fn view(
    entries: &[Arc<Logged>],
    user: Option<&str>,
    since: i64,
    limit: usize,
    how: &Listing,
    topics: Option<&crate::advice::Topics>,
) -> Value {
    #[derive(Default)]
    struct Person {
        sessions: usize,
        runs: usize,
        answers: usize,
        helpful: usize,
        not_helpful: usize,
        facts: BTreeSet<crate::FactId>,
        episodes: BTreeSet<String>,
        advice: BTreeSet<String>,
        last: i64,
    }
    let recent: Vec<&Logged> = entries
        .iter()
        .map(|l| &**l)
        // Dream candidates have source ACLs of their own; only the job API may expose them. A digest's rows are
        // the engine's own.
        .filter(|l| !crate::qa_log::internal(l))
        .filter(|l| l.updated_at.max(l.asked_at) >= since)
        // A session that kept nothing (a harness's subprocess, or one closed before anything was asked) isn't a
        // conversation anyone had.
        .filter(|l| !crate::sessions::discarded(l))
        .collect();
    let mut people: BTreeMap<&str, Person> = BTreeMap::new();
    for l in &recent {
        let p = people.entry(l.asker.as_str()).or_default();
        match kind_of(l) {
            "session" => p.sessions += 1,
            "run" => p.runs += 1,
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
            p.advice
                .extend(crate::skill_review::handed_in(s).map(String::from));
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
    // Newest first, then by id: the order a page's `next` continues.
    mine.sort_by(|a, b| {
        active(b)
            .cmp(&active(a))
            .then_with(|| a.answer_id.cmp(&b.answer_id))
    });
    let listed: Vec<&Logged> = mine
        .iter()
        .map(|l| **l)
        .filter(|l| !how.light || asked(l))
        .filter(|l| !how.gaps_only || gap(l).is_some())
        .filter(|l| {
            how.after.as_ref().is_none_or(|(t, id)| {
                active(l) < *t || active(l) == *t && l.answer_id.as_str() > id.as_str()
            })
        })
        .collect();
    let page = &listed[..listed.len().min(limit)];
    let parts = if how.light {
        parts(mine.iter().map(|l| **l).filter(|l| asked(l)), page)
    } else {
        BTreeMap::new()
    };
    // A conversation's topic, for its parts that have none of their own (a harness splits one at a compaction).
    let threads: BTreeMap<(&str, &str), &str> = match topics {
        Some(t) => {
            let mut by = BTreeMap::new();
            let mut oldest: Vec<&&Logged> = recent.iter().collect();
            oldest.sort_by_key(|l| l.asked_at);
            for l in oldest {
                let thread = l.session.as_ref().and_then(|s| s.thread.as_deref());
                if let (Some(th), Some(k)) = (thread, crate::session_topics::of(l, t)) {
                    by.entry((l.asker.as_str(), th)).or_insert(k);
                }
            }
            by
        }
        None => BTreeMap::new(),
    };
    let shown: Vec<Value> = page
        .iter()
        .map(|l| {
            let mut v = entry(l);
            if let Some(t) = topics {
                let thread = l.session.as_ref().and_then(|s| s.thread.as_deref());
                let k = crate::session_topics::of(l, t)
                    .or_else(|| threads.get(&(l.asker.as_str(), thread?)).copied());
                if let Some(k) = k {
                    v["topic"] = crate::session_topics::named(t, k);
                }
            }
            if how.gaps_only
                && let Some(why) = gap(l)
            {
                v["why"] = json!(why);
            }
            if let Some(p) = parts.get(l.answer_id.as_str()) {
                v["part"] = p.clone();
            }
            v
        })
        .collect();
    let more = listed.len() > limit;
    let next = more
        .then(|| {
            page.last()
                .map(|l| format!("{}:{}", active(l), l.answer_id))
        })
        .flatten();
    let serving = serving(mine.iter().map(|l| **l), since);
    let mut gaps = json!({"unhelpful": 0, "went_wrong": 0, "no_facts": 0});
    for g in mine.iter().filter_map(|l| gap(l)) {
        gaps[g] = json!(gaps[g].as_u64().unwrap_or(0) + 1);
    }
    let mut v = json!({"people": summary, "entries": shown, "more": more, "serving": serving, "gaps": gaps,
           "by_day": by_day(entries)});
    if how.light || how.gaps_only || how.after.is_some() {
        // What a list's reader reads it by: where the next page starts, and how its entries were picked.
        v["next"] = json!(next);
        v["parts"] = json!(how.light);
        v["gaps_only"] = json!(how.gaps_only);
    }
    v
}

/// Whether a row shows `l`: all but a session a harness opened before anything was asked, with nothing kept yet (the
/// start hook opens one as the harness starts, and its first prompt names it).
fn asked(l: &Logged) -> bool {
    kind_of(l) != "session" || !l.question.trim().is_empty() || transcript_of(l).is_some()
}

/// Where each of `page`'s entries stands in its conversation, among `window`'s entries: its part and how many there
/// are, and for a later part the conversation's first question (its start), for a session that is one of several
/// (a harness ends one at a compaction or when idle, and opens the next for the same conversation). A conversation is
/// its person's: an entry of somebody else's that names the same one is no part of it.
fn parts<'a>(
    window: impl Iterator<Item = &'a Logged>,
    page: &[&'a Logged],
) -> BTreeMap<&'a str, Value> {
    let of = |l: &'a Logged| Some((l.asker.as_str(), l.session.as_ref()?.thread.as_deref()?));
    let wanted: BTreeSet<(&str, &str)> = page.iter().filter_map(|l| of(l)).collect();
    let mut by: BTreeMap<(&str, &str), Vec<&Logged>> = BTreeMap::new();
    for l in window {
        if let Some(c) = of(l).filter(|c| wanted.contains(c)) {
            by.entry(c).or_default().push(l);
        }
    }
    let mut out = BTreeMap::new();
    for mut same in by.into_values().filter(|p| p.len() > 1) {
        same.sort_by(|a, b| {
            a.asked_at
                .cmp(&b.asked_at)
                .then_with(|| a.answer_id.cmp(&b.answer_id))
        });
        let task = same
            .iter()
            .find_map(|p| {
                p.goal
                    .as_deref()
                    .filter(|g| !g.is_empty())
                    .or(Some(p.question.as_str()).filter(|q| !q.is_empty()))
            })
            .unwrap_or_default();
        let task: String = task.chars().take(QUESTION_PREVIEW).collect();
        for (i, p) in same.iter().enumerate() {
            let mut v = json!({"k": i + 1, "n": same.len()});
            if i > 0 {
                v["task"] = json!(task);
            }
            out.insert(p.answer_id.as_str(), v);
        }
    }
    out
}

/// The days [`by_day`] counts back over.
pub const BY_DAY_DAYS: i64 = 30;

/// The first of the days [`by_day`] counts (UTC midnight, µs): it counts no entry asked before it.
pub fn by_day_from() -> i64 {
    let today = chrono::Utc::now().timestamp_micros().div_euclid(DAY_MICROS) * DAY_MICROS;
    today - (BY_DAY_DAYS - 1) * DAY_MICROS
}
const DAY_MICROS: i64 = 86_400_000_000;

/// Sessions, runs and answers begun on each of the last [`BY_DAY_DAYS`] days (UTC), oldest first, a day with none
/// included: Home's chart of the month. Counted as the window above counts them (no internal or discarded entry).
fn by_day(entries: &[Arc<Logged>]) -> Vec<Value> {
    let first = by_day_from();
    let mut n = vec![0u64; BY_DAY_DAYS as usize];
    for l in entries
        .iter()
        .filter(|l| !crate::qa_log::internal(l) && !crate::sessions::discarded(l))
        .filter(|l| l.asked_at >= first)
    {
        let i = ((l.asked_at - first) / DAY_MICROS) as usize;
        if let Some(c) = n.get_mut(i) {
            *c += 1;
        }
    }
    n.iter()
        .enumerate()
        .map(|(i, c)| json!([first + i as i64 * DAY_MICROS, c]))
        .collect()
}

/// Why an entry wasn't answered well, if it wasn't: its asker rated it unhelpful, a session or run went wrong (its
/// reward is below zero), or a logged answer used no fact or episode from the memory (unless its asker rated it
/// helpful). Counted over the whole window in `view`'s `gaps`, however few entries `limit` lets it list, so a page
/// of gaps shows how many there are in all.
fn gap(l: &Logged) -> Option<&'static str> {
    match l.rating.as_deref() {
        Some("not_helpful") => Some("unhelpful"),
        _ if l.reward.is_some_and(|r| r < 0.0) => Some("went_wrong"),
        Some("helpful") => None,
        _ => (kind_of(l) == "answer" && l.cited.is_empty() && l.episodes.is_empty())
            .then_some("no_facts"),
    }
}

/// Lookups and sessions counted together: how many, how many gave advice, and what the rest came to.
#[derive(Default)]
struct Tally {
    sessions: usize,
    /// Sessions served at least one note (their `served`, kept since sessions began) or compiled skill
    /// ([`crate::skill_review::handed_in`]), or handed one of the person's own notes' learned preferences.
    sessions_served: usize,
    /// Sessions in the holdout arm that had advice withheld.
    sessions_withheld: usize,
    lookups: usize,
    served: usize,
    outcomes: BTreeMap<String, usize>,
}

impl Tally {
    fn session(&mut self, l: &Logged) {
        let Some(s) = &l.session else { return };
        self.sessions += 1;
        self.sessions_served += usize::from(was_served(s));
        self.sessions_withheld += usize::from(!s.withheld.is_empty());
    }

    fn lookup(&mut self, o: &str) {
        self.lookups += 1;
        self.served += usize::from(crate::advice_lookups::outcome::served(o));
        *self.outcomes.entry(o.to_string()).or_default() += 1;
    }

    fn json(&self) -> Value {
        json!({"sessions": self.sessions, "sessions_served": self.sessions_served,
               "sessions_withheld": self.sessions_withheld, "lookups": self.lookups, "served": self.served,
               "outcomes": self.outcomes})
    }
}

/// Whether session `s` was served a note, a compiled skill or a note's learned preferences: a session handed only a
/// note's learned preferences, or only a compiled skill, was served it too.
fn was_served(s: &crate::qa_log::SessionPart) -> bool {
    !s.served.is_empty()
        || crate::skill_review::handed_in(s).next().is_some()
        || !crate::advice_lookups::recalled(s).is_empty()
}

/// A window's trend points since `since` (µs) up to now: a day each over [`DAILY_UP_TO`] days or fewer, else a week,
/// the oldest taking the days left over (as the savings report's `trend`). Its step in days, and each point's start.
/// Points cover at most [`TREND_DAYS_AT_MOST`] days, as the savings report's window does: a longer window's oldest
/// point takes the rest, so an admin's read of years stays a year of points.
fn points_since(since: i64) -> (i64, Vec<i64>) {
    let now = crate::now_micros();
    let days = ((now - since) / DAY_MICROS).clamp(1, TREND_DAYS_AT_MOST);
    let step = if days <= DAILY_UP_TO { 1 } else { 7 };
    let n = (days / step).max(1);
    let starts = (0..n)
        .map(|i| {
            if i == 0 {
                since
            } else {
                now - (n - i) * step * DAY_MICROS
            }
        })
        .collect();
    (step, starts)
}
const DAILY_UP_TO: i64 = 7;
const TREND_DAYS_AT_MOST: i64 = 365;

/// When advice was served and when it wasn't, over `entries`' sessions and their lookups since `since` (µs): in sum,
/// by outcome, by moment, by caller (people, or programs: sessions a program ran, [`crate::sessions::automated`]),
/// by person and by harness; the notes served most, and the kinds of task most often matched with no advice to serve,
/// judged off-task or withheld for a `When` the request wasn't in. Sessions kept before lookups were recorded count
/// in `sessions` and `sessions_served` only: `lookups_since` says from when lookups are known.
fn serving<'a>(entries: impl Iterator<Item = &'a Logged>, since: i64) -> Value {
    use crate::advice_lookups::outcome;
    let (mut all, mut moments, mut callers) = (
        Tally::default(),
        BTreeMap::<String, Tally>::new(),
        BTreeMap::<&str, Tally>::new(),
    );
    let (mut people, mut harnesses) = (
        BTreeMap::<String, Tally>::new(),
        BTreeMap::<String, Tally>::new(),
    );
    let (mut top_served, mut no_advice, mut off_task, mut when_mismatch) = (
        BTreeMap::<String, (usize, BTreeSet<&str>)>::new(),
        BTreeMap::<String, usize>::new(),
        BTreeMap::<String, usize>::new(),
        BTreeMap::<String, usize>::new(),
    );
    let mut first: Option<i64> = None;
    // Sessions and those served, by trend point (when each was asked). One asked before the window but active in it
    // counts in the oldest point, so the points add up to the window's sessions.
    let (step, starts) = points_since(since);
    let mut points = vec![(0usize, 0usize); starts.len()];
    for l in entries {
        let Some(s) = &l.session else { continue };
        let i = starts.iter().rposition(|&t| t <= l.asked_at).unwrap_or(0);
        points[i].0 += 1;
        points[i].1 += usize::from(was_served(s));
        let caller = if crate::sessions::automated(l) {
            "programs"
        } else {
            "people"
        };
        let harness = s.harness.as_deref().unwrap_or("unknown").to_string();
        all.session(l);
        callers.entry(caller).or_default().session(l);
        people.entry(l.asker.clone()).or_default().session(l);
        harnesses.entry(harness.clone()).or_default().session(l);
        let handed = crate::advice_lookups::recalled(s);
        let skills = crate::skill_review::handed_in(s);
        for k in s
            .served
            .iter()
            .map(String::as_str)
            .chain(handed)
            .chain(skills)
        {
            top_served
                .entry(k.to_string())
                .or_default()
                .1
                .insert(l.answer_id.as_str());
        }
        for x in s.lookups.iter().filter(|x| x.at >= since) {
            first = Some(first.map_or(x.at, |f| f.min(x.at)));
            let o = x.outcome.as_str();
            all.lookup(o);
            moments.entry(x.moment.clone()).or_default().lookup(o);
            callers.entry(caller).or_default().lookup(o);
            people.entry(l.asker.clone()).or_default().lookup(o);
            harnesses.entry(harness.clone()).or_default().lookup(o);
            if let Some(k) = &x.key {
                match o {
                    outcome::SERVED
                    | outcome::SERVED_OWN
                    | outcome::SERVED_PROCEDURES
                    | outcome::RECALLED => {
                        top_served.entry(k.clone()).or_default().0 += 1;
                    }
                    outcome::NO_ADVICE => *no_advice.entry(k.clone()).or_default() += 1,
                    outcome::OFF_TASK => *off_task.entry(k.clone()).or_default() += 1,
                    outcome::WHEN_MISMATCH | outcome::STEP_WHEN_MISMATCH => {
                        *when_mismatch.entry(k.clone()).or_default() += 1
                    }
                    _ => {}
                }
            }
        }
    }
    let ranked = |m: BTreeMap<String, usize>| -> Vec<Value> {
        let mut v: Vec<(String, usize)> = m.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v.into_iter()
            .take(15)
            .map(|(key, n)| json!({"key": key, "lookups": n}))
            .collect()
    };
    let mut served: Vec<(String, usize, usize)> = top_served
        .into_iter()
        .map(|(k, (n, sessions))| (k, n, sessions.len()))
        .collect();
    served.sort_by(|a, b| b.2.cmp(&a.2).then(b.1.cmp(&a.1)).then(a.0.cmp(&b.0)));
    let by = |m: BTreeMap<String, Tally>, name: &str| -> Vec<Value> {
        let mut v: Vec<(String, Tally)> = m.into_iter().collect();
        v.sort_by(|a, b| b.1.sessions.cmp(&a.1.sessions).then(a.0.cmp(&b.0)));
        v.into_iter()
            .map(|(k, t)| {
                let mut j = t.json();
                j[name] = json!(k);
                j
            })
            .collect()
    };
    let mut out = all.json();
    out["lookups_since"] = json!(first);
    out["by_moment"] = json!(
        moments
            .into_iter()
            .map(|(k, t)| (k, t.json()))
            .collect::<BTreeMap<_, _>>()
    );
    out["by_caller"] = json!(
        callers
            .into_iter()
            .map(|(k, t)| (k, t.json()))
            .collect::<BTreeMap<_, _>>()
    );
    out["by_person"] = json!(by(people, "user"));
    out["by_harness"] = json!(by(harnesses, "harness"));
    out["top_served"] = json!(
        served
            .into_iter()
            .take(15)
            .map(|(key, lookups, sessions)| json!({"key": key, "lookups": lookups, "sessions": sessions}))
            .collect::<Vec<_>>()
    );
    out["trend"] = json!({
        "step_days": step,
        "points": starts.iter().zip(&points).enumerate().map(|(i, (from, (n, served)))| {
            let to = starts.get(i + 1).copied().unwrap_or_else(crate::now_micros);
            json!({"from": from, "to": to, "sessions": n, "sessions_served": served})
        }).collect::<Vec<_>>(),
    });
    out["top_no_advice"] = json!(ranked(no_advice));
    out["top_off_task"] = json!(ranked(off_task));
    out["top_when_mismatch"] = json!(ranked(when_mismatch));
    out
}

fn kind_of(l: &Logged) -> &'static str {
    match (&l.session, l.kind.as_deref()) {
        (Some(_), _) | (_, Some("session")) => "session",
        (_, Some("run")) => "run",
        _ => "answer",
    }
}

pub(crate) fn entry(l: &Logged) -> Value {
    let kind = kind_of(l);
    let mut v = json!({"id": l.answer_id, "kind": kind, "user": l.asker, "question": l.question,
                       "asked_at": l.asked_at, "updated_at": l.updated_at, "cited": l.cited,
                       "episodes": l.episodes, "episodes_hidden": 0,
                       "transcript": kind != "answer" && transcript_of(l).is_some()});
    if let Some(a) = &l.answer {
        let cut: String = a.chars().take(ANSWER_PREVIEW).collect();
        v["answer"] = json!(cut);
        v["answer_cut"] = json!(cut.len() < a.len());
    }
    for (k, x) in [
        ("goal", &l.goal),
        ("rating", &l.rating),
        ("reward_reason", &l.reward_reason),
    ] {
        if let Some(x) = x {
            v[k] = json!(x);
        }
    }
    if let Some(r) = l.reward {
        v["reward"] = json!(r);
    }
    // How it went, as Traces' Outcome filter and `agent_sessions` say it: settled by people alone (its PRs, a
    // rating, how its person answered), never by the agent's own reward.
    v["outcome"] = json!(match crate::sessions::settled(l).0 {
        Some(true) => "went_well",
        Some(false) => "went_wrong",
        None => "none",
    });
    if let Some(s) = &l.session {
        v["session"] = json!({"harness": s.harness, "arm": s.arm, "served": s.served,
                              "served_versions": s.served_versions, "withheld": s.withheld, "ended_at": s.ended_at, "ended_by": s.ended_by,
                              "fires": s.fires, "lookups": s.lookups, "prs": s.prs, "verdicts": s.verdicts.as_deref()
                                  .and_then(crate::sessions::verdicts_shown)});
        if let Some(n) = &s.name {
            v["session"]["name"] = json!(n);
        }
        // What its arm withholds, where a holdout ran when it started (`crate::sessions::ARM_VERSION`).
        if let Some(a) = s.arm_version {
            v["session"]["arm_version"] = json!(a);
        }
        if let Some(t) = &s.thread {
            v["session"]["thread"] = json!(t);
        }
        // One task of a conversation cut into one session per task: the task before it and its stretch of the
        // conversation's transcript, where its code traces are ([`crate::task_turns`]).
        if let Some(p) = &s.span {
            v["session"]["span"] = json!(p);
        }
        if let Some(t) = &s.split {
            v["session"]["split"] = json!(t);
        }
        if let Some(r) = &s.repo {
            v["session"]["repo"] = json!(r);
        }
        // Its handover arm and what its start handed it of its person's own recent sessions (ids and harnesses, and
        // the characters sent), or withheld in the handover's holdout ([`crate::sessions::hand_over`]).
        if let Some(h) = &s.handover {
            v["session"]["handover_arm"] = json!(h.arm);
            v["session"]["handover"] =
                json!({"handed": h.handed, "withheld": h.withheld, "chars": h.chars});
        }
    }
    v
}

/// Longest question a light entry ([`light`]) carries, in characters: a row shows two lines of it.
const QUESTION_PREVIEW: usize = 400;

/// An activity page's entries as a list shows them (`light: true`), each marked `light`: the question's start
/// (`question_cut` where more was asked), what a row shows, and none of what an opened entry shows (its answer, only
/// `has_answer`; the reward's reason; its advice lookups and PRs; the judge's reasons): `/admin {op: "activity", id}`
/// reads that entry whole. Of the judge's verdicts it keeps the outcome and whether each note served helped.
pub fn light(v: &mut Value) {
    // A list shows neither the window's serving nor its days: the Advice page and Home read those.
    if let Some(o) = v.as_object_mut() {
        o.remove("serving");
        o.remove("by_day");
    }
    let Some(entries) = v["entries"].as_array_mut() else {
        return;
    };
    for e in entries {
        let Some(o) = e.as_object_mut() else {
            continue;
        };
        for k in ["question", "goal"] {
            if let Some(q) = o.get(k).and_then(Value::as_str)
                && q.chars().count() > QUESTION_PREVIEW
            {
                let cut: String = q.chars().take(QUESTION_PREVIEW).collect();
                o.insert(k.into(), json!(cut));
                o.insert(format!("{k}_cut"), json!(true));
            }
        }
        if o.remove("answer").is_some() {
            o.insert("has_answer".into(), json!(true));
        }
        o.remove("answer_cut");
        o.remove("reward_reason");
        o.insert("light".into(), json!(true));
        if let Some(s) = o.get_mut("session").and_then(Value::as_object_mut) {
            for k in ["lookups", "prs", "fires", "served_versions"] {
                s.remove(k);
            }
            if let Some(verdicts) = s.get("verdicts").filter(|v| v.is_object()) {
                let notes: serde_json::Map<String, Value> = verdicts["notes"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(k, n)| (k.clone(), json!({"helped": n["helped"]})))
                    .collect();
                let kept = json!({"outcome": verdicts["outcome"], "notes": notes});
                s.insert("verdicts".into(), kept);
            }
        }
    }
}

/// `id`'s entry in `log` whole, as an activity page lists it ([`entry`]), unless it is the engine's own.
pub fn one(log: &[Arc<Logged>], id: &str) -> Option<Value> {
    log.iter()
        .map(|l| &**l)
        .find(|l| l.answer_id == id && !crate::qa_log::internal(l))
        .map(entry)
}

/// The sessions of `l`'s conversation, oldest first, `l` among them: its asker's sessions with the same
/// [`crate::qa_log::SessionPart::thread`] (a harness splits one conversation into several at a compaction, or
/// after it went idle). Empty for an entry with no thread.
fn thread_sessions(log: &[Arc<Logged>], l: &Logged) -> Vec<Value> {
    let Some(thread) = l.session.as_ref().and_then(|s| s.thread.as_deref()) else {
        return vec![];
    };
    let mut same: Vec<&Logged> = log
        .iter()
        .map(|l| &**l)
        .filter(|o| {
            o.asker == l.asker
                && o.session
                    .as_ref()
                    .is_some_and(|s| s.thread.as_deref() == Some(thread))
        })
        .collect();
    same.sort_by_key(|o| (o.asked_at, o.answer_id.clone()));
    same.iter()
        .map(|o| {
            let s = o.session.as_ref();
            let outcome = s
                .and_then(|s| s.verdicts.as_deref())
                .and_then(|v| serde_json::from_str::<Value>(v).ok())
                .and_then(|v| v["outcome"].as_str().map(str::to_string));
            json!({"id": o.answer_id, "asked_at": o.asked_at, "updated_at": o.updated_at,
                   "question": o.question, "reward": o.reward, "outcome": outcome,
                   "ended_by": s.and_then(|s| s.ended_by.clone())})
        })
        .collect()
}

/// The episode holding `l`'s conversation: an open session's conversation so far, else the transcript an ended
/// session or a run kept, added after the episodes its cited facts come from (`sessions::end`,
/// `qa_log::log_runs`). Only ever an episode id (64 hex digits), never a source's.
pub(crate) fn transcript_of(l: &Logged) -> Option<&str> {
    l.session
        .as_ref()
        .and_then(|s| s.conversation.as_deref())
        .or_else(|| l.episodes.last().map(String::as_str))
        .filter(|e| e.len() == 64 && e.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// The transcripts of `user`'s sessions and runs in `log`: the episodes holding what they said.
pub fn transcripts_of(log: &[Arc<Logged>], user: &str) -> std::collections::HashSet<String> {
    let user = crate::people::directory::user_id(user);
    log.iter()
        .map(|l| &**l)
        .filter(|l| kind_of(l) != "answer" && crate::people::directory::user_id(&l.asker) == user)
        .filter_map(transcript_of)
        .map(str::to_string)
        .collect()
}

/// Entry `id` of `log` with its transcript (its end, past [`TRANSCRIPT_MAX`] characters), for an org's admin
/// (`/admin {op: "conversation"}`): read whatever its ACL, since the admins read their people's activity, but for
/// what was deleted or forgotten, which no one reads ([`crate::sessions::pointed`]).
/// A session's also carries what memory saved it ([`savings`]) and what its advice is known to do
/// ([`advice_effect`]): `admin` says whether its situation is compared over everyone's sessions or the reader's own.
/// None: no such entry.
pub async fn transcript(
    store: &Store,
    scope: &Scope,
    log: &[Arc<Logged>],
    id: &str,
    admin: bool,
) -> Result<Option<Value>> {
    let Some(l) = log
        .iter()
        .find(|l| l.answer_id == id && !crate::qa_log::internal(l))
    else {
        return Ok(None);
    };
    let mut v = entry(l);
    // A backfilled session is dated when it ran, as Traces lists it ([`crate::agent_sessions::ran_at`]): how long it
    // ran the server never heard, so it ends then too, not weeks later when it was sent.
    let ran = crate::agent_sessions::ran_at(store, scope, [&**l]).await?;
    crate::phases::mark("conversation time read");
    if let Some(t) = ran.get(&l.answer_id) {
        v["asked_at"] = json!(t);
        if v["session"]["ended_at"].is_i64() {
            v["session"]["ended_at"] = json!(t);
        }
    }
    // What this part's model calls used and cost (its own, not its conversation's other parts'), if its hook said.
    if let Some(u) = l.session.as_ref().and_then(|s| s.usage.as_ref()) {
        v["session"]["usage"] = crate::pricing::summary(u);
    }
    let thread = thread_sessions(log, l);
    if !thread.is_empty() {
        v["thread_sessions"] = json!(thread);
    }
    // A session whose hook sent its conversation in parts, where no record holds it whole: an open one's row points at
    // the last part alone, and an ended one's at nothing once its record went with some of its conversation, until one
    // is written from what is left (`sessions::keep_without`), which only a judge does.
    let open = l.session.as_ref().is_some_and(|s| s.ended_at.is_none());
    let body = async {
        let parted = match open || (l.session.is_some() && transcript_of(l).is_none()) {
            true => crate::sessions::stitched(store, scope, None, &l.answer_id).await?,
            false => None,
        };
        let body = match transcript_of(l).filter(|_| kind_of(l) != "answer") {
            _ if parted.is_some() => parted,
            // A transcript still held for the next flush is read from where it is held: a session just ended opens
            // whole.
            Some(e) => crate::sessions::pointed(store, scope, None, e).await?,
            None => None,
        };
        crate::phases::mark("conversation text read");
        anyhow::Ok(body)
    };
    let saved = async {
        let saved = match &l.session {
            Some(s) => savings(store, scope, l, s).await,
            None => Ok(None),
        };
        crate::phases::mark("conversation savings read");
        saved
    };
    // Side by side: both read storage, and neither needs the other.
    let (body, saved) = tokio::join!(body, saved);
    let body = body?;
    if let Some(t) = body {
        // The repository by `owner/name`, as the end's header names it: the row keeps its name alone, the key advice
        // routes by (`session.repo`).
        if !open
            && v["session"].is_object()
            && let Some(r) = crate::sessions::transcript_repo(&t)
        {
            v["session"]["repo_full"] = json!(r);
        }
        let n = t.chars().count();
        let tail: String = t.chars().skip(n.saturating_sub(TRANSCRIPT_MAX)).collect();
        v["transcript_text"] = json!(tail);
        v["transcript_cut"] = json!(n > TRANSCRIPT_MAX);
    }
    // Figures that never cost the transcript: one that doesn't read is left out.
    if let Some(s) = &l.session {
        match saved {
            Ok(Some(x)) => v["session"]["savings"] = x,
            Ok(None) => {}
            Err(e) => eprintln!("conversation {id} in {scope}: savings left out: {e:#}"),
        }
        match advice_effect(store, scope, log, l, s, admin).await {
            Ok(x) => v["session"]["advice_effect"] = x,
            Err(e) => eprintln!("conversation {id} in {scope}: advice effect left out: {e:#}"),
        }
        crate::phases::mark("conversation advice effect");
    }
    Ok(Some(v))
}

/// What memory's reads saved session `l`, as Home's reuse prices them ([`crate::fact_reuse::session`]): what its row
/// kept as it ended, or for an open one what this server holds of its person's reads since it began. None where
/// none is known: one that ended before these were kept, or whose reads this server didn't serve.
async fn savings(
    store: &Store,
    scope: &Scope,
    l: &Logged,
    s: &crate::qa_log::SessionPart,
) -> Result<Option<Value>> {
    let kinds = match (&s.reuse, s.ended_at) {
        (Some(r), _) => (**r).clone(),
        (None, None) => {
            crate::fact_reuse::of_session(scope, &l.asker, l.asked_at, crate::now_micros())
        }
        (None, Some(_)) => return Ok(None),
    };
    if crate::fact_reuse::reads_in(&kinds) == 0 {
        return Ok(None);
    }
    crate::fact_reuse::session(store, scope, &kinds)
        .await
        .map(Some)
}

/// The days a session's situation is compared over ([`advice_effect`]): the savings report's default.
const SITUATION_DAYS: i64 = 30;

/// Whether `k` names a team situation: not a person's own note, a compiled skill or another scope's line.
fn team_key(k: &str) -> bool {
    !k.starts_with("mine:") && !k.starts_with(crate::advice::SKILL) && !k.contains('#')
}

/// What the advice session `l` was served, withheld or looked up is known to do over `scope`'s sessions: each such
/// team note's evidence ([`crate::sessions::evidence`]: each person's latest judged session with it), with its value
/// in points of success rate over the holdout once each side has `min_sessions` decided; and its situation (the
/// first it was routed, [`crate::savings::kind_of`], else its first lookup's) given advice against held out over the
/// last [`SITUATION_DAYS`], as the savings report reads sessions: everyone's for an `admin`, else the reader's own.
/// Both from `log`, the listing `l` was found in, and only from the sessions they concern: what a judge said of a
/// session is parsed for those that had one of its notes, not for every session of the scope.
async fn advice_effect(
    store: &Store,
    scope: &Scope,
    log: &[Arc<Logged>],
    l: &Logged,
    s: &crate::qa_log::SessionPart,
    admin: bool,
) -> Result<Value> {
    let mut keys: Vec<&str> = vec![];
    let looked: Vec<&str> = s.lookups.iter().filter_map(|x| x.key.as_deref()).collect();
    for k in s
        .served
        .iter()
        .chain(s.withheld.iter())
        .map(String::as_str)
        .chain(looked.iter().copied())
    {
        if team_key(k) && !keys.contains(&k) {
            keys.push(k);
        }
    }
    let bar = match store.directory_behind().await {
        Ok(d) => crate::sessions::min_evidence(Some(&d.dir), scope),
        Err(_) => crate::sessions::min_evidence(None, scope),
    };
    // A note's evidence counts only the sessions that had it, served or withheld: those alone, in the log's order (each
    // person's newest counts), make the same tallies of these notes as the whole log.
    let had: Vec<Arc<Logged>> = log
        .iter()
        .filter(|o| {
            o.session.as_ref().is_some_and(|s| {
                (s.served.iter().chain(s.withheld.iter())).any(|k| keys.contains(&k.as_str()))
            })
        })
        .cloned()
        .collect();
    let tallies = crate::sessions::evidence_of(&had);
    let points = |v: Option<f64>| v.map(|v| (v * 1000.0).round() / 10.0);
    let notes: Vec<Value> = keys
        .iter()
        .map(|k| {
            let t = tallies.get(*k).cloned().unwrap_or_default();
            let decided = (
                t.served_succeeded + t.served_failed,
                t.withheld_succeeded + t.withheld_failed,
            );
            json!({"key": k,
                   "served": s.served.iter().any(|x| x == k),
                   "withheld": s.withheld.iter().any(|x| x == k),
                   "looked_up": looked.iter().filter(|x| *x == k).count(),
                   "evidence": t,
                   "decided": {"served": decided.0, "withheld": decided.1},
                   "sessions": decided.0 + decided.1,
                   "value_points": points(t.value(bar)),
                   "checked_value_points": points(t.checked_value()),
                   "ratified": t.ratified(bar),
                   "proven": t.proven()})
        })
        .collect();
    let kind = crate::savings::kind_of(s)
        .map(String::as_str)
        .or_else(|| looked.iter().copied().find(|k| team_key(k)));
    let situation = match kind {
        Some(k) => {
            let since = crate::now_micros() - SITUATION_DAYS * DAY_MICROS;
            let mut v = crate::savings::arms_of(log, k, since, |o| admin || o.asker == l.asker);
            v["key"] = json!(k);
            v["days"] = json!(SITUATION_DAYS);
            v["of"] = json!(if admin { "everyone" } else { "you" });
            v
        }
        None => Value::Null,
    };
    Ok(json!({"min_sessions": bar, "notes": notes, "situation": situation}))
}
