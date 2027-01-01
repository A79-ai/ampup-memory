//! Sessions with agents as a list: `/browse {op: "agent_sessions", harness?}`, Studio's Traces (`harness`: one agent's).
//!
//! A row per conversation the reader had with that agent (a harness ends a session at a compaction or when idle and
//! opens the next for the same conversation: those parts share a `thread` and make one row), and per task where the
//! hooks cut a conversation into one session per task ([`crate::task_turns`]: a part that follows a cut starts a
//! row), newest first, with
//! what it was about, how it went and what it cost; and over the whole window the rows match, a day-by-day count and
//! the totals the page's boxes show.
//!
//! - **Whose.** The reader's own sessions, whoever reads: each row carries what its person asked. A memory's admins
//!   (those who read every person's sessions, [`Reader::every_session`]) may ask for everyone's (`whose: "all"`), of
//!   every agent unless `harness` names one, or one person's (`user`): each row then says whose it is (`user`), and the
//!   answer lists the window's people (`people`), whichever person the request picked.
//! - **Usage is a part's own.** A hook sends a part's usage from where that part began ([`crate::session_usage`]),
//!   so a row's is the sum of its parts'. Only Claude Code's transcripts carry usage, and a part ended without its
//!   hook has none: a row's cost is null where none of its parts sent any, or where a model in it has no list price
//!   (`priced` false). The totals' cost is the priced rows' (`priced` of `with_usage`).
//! - **How it went** is the latest part's settled outcome ([`crate::sessions::settled`]): what became of its pull
//!   requests, else the person's rating, else how they answered its requests. None where nothing says.
//! - **Kind of task** (its topic) is, of its parts in order, the first that says ([`Row::kind`]): the team situation
//!   advice was routed to, the one the learn sorted it under, or the kind of task the decisions model picked for it
//!   ([`crate::session_topics`]), named as the team's advice map names it. None where nothing says; empty where the
//!   model found none fitted.
//! - Left out: sessions ended discarded or empty, and an eval's split sessions. A program's (`automated`) and a
//!   backfilled past one are listed, marked.
//! - **When.** A row is listed, windowed, counted by day and paged by when it began (`asked_at`): its first part's
//!   start, or for a backfilled one (a past session sent long after it ran, [`crate::sessions::BACKFILL`]) when it
//!   ran, its conversation's episode's date ([`ran_at`]), not the day it was sent.
//! - **A program's sessions** (`claude -p`, an SDK run: [`crate::sessions::automated`]) are listed with a person's
//!   unless the request says `automated`: `false` keeps a person's alone, `true` a program's alone. It narrows the
//!   window itself, before the kinds, the insights and the totals, so all of them count what the list shows.
//!   `automated_sessions` is how many of the window's are a program's, whichever the request keeps, and
//!   `hidden_threads` the conversations of those it left out.
//! - **Worth a look** (`insights`) are the window's kinds of task that stand out, over every row it holds (not the
//!   narrowed ones, as `kinds`): the costliest at the median, the one that goes wrong most, and one whose sessions
//!   were handed no advice. A situation first, else its kind; none for a kind with fewer than [`INSIGHT_MIN`]
//!   sessions saying so, or that stands out by less than [`COSTLIER`] or [`WORSE`]. And the tool that fails most
//!   often, where the hook client counted failures ([`FAILS_MORE`]). Counts alone: the page words them.
//! - **Per person** (`by_person`, everyone's only): the rows the narrowing kept, summed by whose they are, in the
//!   same pass as the totals and kept with them: sessions, cost, tokens, turns, tool calls, how they went, their 3
//!   most frequent kinds of task, their newest session, and their PRs ([`PrTally`]). A PR several of a person's
//!   sessions touched counts once for them. `prs` is the same over everyone (a PR once, whoever touched it), with
//!   the merges by day and the newest reverts and regressions.
//! - **A row's PRs** (`pull_requests`): each PR its parts opened or pushed to, once, and where it stands
//!   ([`pr_state`]); `prs` is how many.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use serde_json::{Value, json};

use crate::browse::{Reader, bad};
use crate::qa_log::Logged;
use crate::session_usage::{ModelUsage, Usage};
use crate::{Session, Store, now_micros};

/// The days a window may span.
pub const MAX_DAYS: u64 = 365;
/// Rows on a page, unless the request asks for fewer or more.
const PAGE: usize = 50;
/// The most rows a page holds.
const PAGE_MAX: usize = 200;
/// The longest title a row carries, in characters.
const TITLE: usize = 200;
/// The longest search text.
const Q_MAX: usize = 200;
const DAY_MICROS: i64 = 86_400_000_000;
/// The fewest sessions saying so before a kind of task is named as worth a look.
const INSIGHT_MIN: usize = 3;
/// How many times the median session a kind's median must cost to be named the costliest.
const COSTLIER: f64 = 1.5;
/// How far under the window's share that went well a kind's share must fall to be named.
const WORSE: f64 = 0.15;
/// The fewest calls, and failed calls, before a tool is named as failing often.
const TOOL_CALLS_MIN: u64 = 20;
const TOOL_ERRORS_MIN: u64 = 3;
/// How many times the window's share of failed tool calls a tool's share must be, and the least it may be.
const FAILS_MORE: f64 = 2.0;
const FAILS_AT_LEAST: f64 = 0.05;

/// One conversation: its parts, oldest first.
struct Row<'a> {
    parts: Vec<&'a Logged>,
    /// When it began: its first part's start, or when a backfilled one ran ([`ran_at`]).
    at: i64,
}

impl<'a> Row<'a> {
    fn first(&self) -> &'a Logged {
        self.parts[0]
    }

    /// The name its harness gave the conversation, as its newest part that has one says.
    fn name(&self) -> Option<&'a str> {
        self.parts
            .iter()
            .rev()
            .find_map(|p| p.session.as_ref()?.name.as_deref())
            .map(str::trim)
            .filter(|n| !n.is_empty())
    }

    /// What it was asked: its first goal, else its first question.
    fn asked(&self) -> &'a str {
        self.parts
            .iter()
            .find_map(|p| {
                p.goal
                    .as_deref()
                    .map(str::trim)
                    .filter(|g| !g.is_empty())
                    .or(Some(p.question.trim()).filter(|q| !q.is_empty()))
            })
            .unwrap_or_default()
    }

    /// What a row is titled: its [`Row::name`], else what it was asked.
    fn title(&self) -> String {
        let t = self.name().unwrap_or_else(|| self.asked());
        let mut out: String = t.chars().take(TITLE).collect();
        if t.chars().count() > TITLE {
            out.push('…');
        }
        out
    }

    /// The latest settled outcome among its parts, and what settled it.
    fn outcome(&self) -> (Option<bool>, Option<&'static str>) {
        self.parts
            .iter()
            .rev()
            .map(|p| crate::sessions::settled(p))
            .find(|(ok, _)| ok.is_some())
            .unwrap_or((None, None))
    }

    /// Whether a part is still open.
    fn running(&self) -> bool {
        self.parts
            .iter()
            .any(|p| p.session.as_ref().is_some_and(|s| s.ended_at.is_none()))
    }

    /// What its model calls used on each day, by model and the machine it was on: a part's of no known day on the day
    /// that part began.
    fn used(&self) -> BTreeMap<(chrono::NaiveDate, &'a str, Option<&'a str>), ModelUsage> {
        let mut out: BTreeMap<_, ModelUsage> = BTreeMap::new();
        for (i, p) in self.parts.iter().enumerate() {
            let Some(u) = p.session.as_ref().and_then(|s| s.usage.as_ref()) else {
                continue;
            };
            // A backfilled one began when it ran (`at`), not when it was sent.
            let began = if i == 0 { self.at } else { p.asked_at };
            for ((day, m), x) in u.by_day(date_of(began)) {
                out.entry((day, m, u.machine.as_deref()))
                    .or_default()
                    .add(&x);
            }
        }
        out
    }

    /// Its parts' usage summed (`days` left out: [`Row::used`]); none where no part sent any.
    fn usage(&self) -> Option<Usage> {
        let mut sent = self
            .parts
            .iter()
            .filter_map(|p| p.session.as_ref()?.usage.as_ref())
            .peekable();
        sent.peek()?;
        let mut all = Usage::default();
        for u in sent {
            all.tool_calls = all.tool_calls.saturating_add(u.tool_calls);
            // Failures are counted only where every part said: a part from an older client would read as none.
            all.tool_errors = match (all.tool_errors, u.tool_errors) {
                (_, None) => None,
                (None, Some(e)) if all.tool_calls == u.tool_calls => Some(e),
                (None, Some(_)) => None,
                (Some(a), Some(e)) => Some(a.saturating_add(e)),
            };
            for (t, x) in &u.tools {
                let e = all.tools.entry(t.clone()).or_default();
                e.calls = e.calls.saturating_add(x.calls);
                e.errors = e.errors.saturating_add(x.errors);
            }
            for (m, x) in &u.models {
                all.models.entry(m.clone()).or_default().add(x);
            }
        }
        Some(all)
    }

    /// Its parts' person stepping in ([`stepped_of`]), each part a session of its own. None where no part counts.
    fn stepped(&self) -> Option<Stepped> {
        self.parts
            .iter()
            .filter_map(|p| stepped_of(p))
            .fold(None, |out, x| {
                let mut o: Stepped = out.unwrap_or_default();
                o.add(&x);
                Some(o)
            })
    }

    /// Of the team notes served to it that the judge read, how many it says the agent applied.
    fn applied(&self) -> (u64, u64) {
        let (mut judged, mut applied) = (0, 0);
        for s in self.parts.iter().filter_map(|p| p.session.as_ref()) {
            let Some(v) = s
                .verdicts
                .as_deref()
                .and_then(|v| serde_json::from_str::<Value>(v).ok())
            else {
                continue;
            };
            for k in s.served.iter().filter(|k| !k.starts_with("mine:")) {
                if let Some(n) = v["notes"].get(k).filter(|n| n.is_object()) {
                    judged += 1;
                    applied += (n["applied"].as_bool() == Some(true)) as u64;
                }
            }
        }
        (judged, applied)
    }

    /// Its parts' rules told ([`crate::repeat_rules`]), the session counted once however many parts were graded.
    fn rules(&self, told: &HashMap<String, crate::repeat_rules::Told>) -> Option<Rules> {
        let mut out: Option<Rules> = None;
        for t in self.parts.iter().filter_map(|p| told.get(&p.answer_id)) {
            out.get_or_insert_with(Rules::default).told(t);
        }
        out
    }

    fn holdout(&self) -> bool {
        self.first()
            .session
            .as_ref()
            .is_some_and(|s| s.arm == crate::sessions::HOLDOUT)
    }

    /// Its topic ([`crate::session_topics`]): a situation's key, or a kind of task's slug alone.
    fn kind<'s>(&'s self, t: &'s crate::advice::Topics) -> Option<&'s str> {
        self.parts
            .iter()
            .find_map(|p| crate::session_topics::of(p, t))
    }

    /// The PRs its parts opened or pushed to, each once, with the events of all of them
    /// ([`crate::session_prs::merge`]).
    fn prs(&self) -> Vec<crate::session_prs::Pr> {
        let mut out = vec![];
        for s in self.parts.iter().filter_map(|p| p.session.as_ref()) {
            crate::session_prs::merge(&mut out, s.prs.to_vec());
        }
        out
    }

    /// The team notes its parts were served (or, held out, withheld), each once, in the order they came.
    fn notes(&self) -> Vec<&'a String> {
        let mut out: Vec<&String> = vec![];
        for p in &self.parts {
            let Some(s) = p.session.as_ref() else {
                continue;
            };
            let list = match s.arm == crate::sessions::HOLDOUT {
                true => &s.withheld,
                false => &s.served,
            };
            for k in list.iter().filter(|k| !k.starts_with("mine:")) {
                if !out.contains(&k) {
                    out.push(k);
                }
            }
        }
        out
    }
}

/// What a request narrows the rows to.
#[derive(Debug)]
struct Narrow {
    q: Option<String>,
    outcome: Option<String>,
    arm: Option<String>,
    kind: Option<String>,
}

impl Narrow {
    fn of(req: &Value) -> Result<Self> {
        let text = |k: &str, max: usize| -> Result<Option<String>> {
            match &req[k] {
                Value::Null => Ok(None),
                Value::String(s) if s.trim().is_empty() => Ok(None),
                Value::String(s) if s.chars().count() <= max => Ok(Some(s.trim().to_string())),
                _ => Err(bad(format!("{k} is text, at most {max} characters"))),
            }
        };
        let one_of = |k: &str, allowed: &[&str]| -> Result<Option<String>> {
            match text(k, 40)? {
                Some(v) if allowed.contains(&v.as_str()) => Ok(Some(v)),
                Some(_) => Err(bad(format!("{k} is one of {}", allowed.join(", ")))),
                None => Ok(None),
            }
        };
        Ok(Narrow {
            q: text("q", Q_MAX)?.map(|q| q.to_lowercase()),
            outcome: one_of("outcome", &["went_well", "went_wrong", "none", "running"])?,
            arm: one_of("arm", &["advice", "holdout"])?,
            kind: text("kind", 1024)?,
        })
    }

    fn keeps(&self, r: &Row, t: &crate::advice::Topics) -> bool {
        if let Some(q) = &self.q {
            let kind = r.kind(t).and_then(|k| t.names.get(k));
            let hay = [
                Some(r.title()),
                r.name().map(|_| r.asked().chars().take(TITLE).collect()),
                r.first()
                    .session
                    .as_ref()
                    .and_then(|s| s.repo.as_deref().map(String::from)),
                kind.map(|(c, s)| format!("{c} {s}")),
            ];
            if !hay
                .iter()
                .flatten()
                .any(|h| h.to_lowercase().contains(q.as_str()))
            {
                return false;
            }
        }
        if let Some(o) = &self.outcome {
            let ok = r.outcome().0;
            let keep = match o.as_str() {
                "went_well" => ok == Some(true),
                "went_wrong" => ok == Some(false),
                "running" => r.running(),
                _ => ok.is_none() && !r.running(),
            };
            if !keep {
                return false;
            }
        }
        if let Some(a) = &self.arm
            && (a == "holdout") != r.holdout()
        {
            return false;
        }
        // A kind of task alone (a category's slug) keeps its situations too.
        if let Some(k) = &self.kind
            && !r.kind(t).is_some_and(|rk| {
                rk == k
                    || (!k.contains('/')
                        && rk
                            .strip_prefix(k.as_str())
                            .is_some_and(|r| r.starts_with('/')))
            })
        {
            return false;
        }
        true
    }
}

/// Whether part `l` is one of `harness`'s sessions the list shows: a session of that agent (its harness's first
/// part: `claude-code:sdk` is Claude Code's), asked something, not ended discarded, not an eval's.
pub(crate) fn shown(l: &Logged, harness: Option<&str>) -> bool {
    let Some(s) = l.session.as_ref() else {
        return false;
    };
    s.harness
        .as_deref()
        .is_some_and(|h| harness.is_none_or(|want| h.split(':').next() == Some(want)))
        && !crate::sessions::discarded(l)
        && crate::sessions::split(l).is_none()
        && (!l.question.trim().is_empty() || l.goal.is_some() || !l.episodes.is_empty())
}

/// How many of the newest reverts and regressions the answer lists.
const REVERTS_SHOWN: usize = 10;

/// A PR's name across sessions: `repo#number`, else `repo@branch` while its number isn't known.
pub(crate) fn pr_id(p: &crate::session_prs::Pr) -> String {
    let repo = p.repo.to_ascii_lowercase();
    match (p.number, &p.branch) {
        (Some(n), _) => format!("{repo}#{n}"),
        (None, b) => format!("{repo}@{}", b.as_deref().unwrap_or_default()),
    }
}

/// Where a PR stands by its events: `reverted` or `regression` (with when, and the PR that undid it), else
/// `merged` (when), else `closed` (unmerged), else `open` (nothing came of it yet).
fn pr_state(p: &crate::session_prs::Pr) -> (&'static str, Option<i64>, Option<u64>) {
    for kind in ["reverted", "regression", "merged", "closed"] {
        if let Some(e) = p.events.iter().find(|e| e.kind == kind) {
            return (kind, Some(e.at), e.by);
        }
    }
    ("open", None, None)
}

/// One PR as a person's sessions (or everyone's) touched it: when the first of them began, and what came of it.
#[derive(Default)]
struct PrSeen {
    repo: String,
    /// A GitLab merge request's instance ([`crate::session_prs::Pr::host`]).
    host: Option<String>,
    number: Option<u64>,
    branch: Option<String>,
    first_session: i64,
    /// The session that first touched it, and whose it is.
    session: String,
    user: String,
    merged: Option<i64>,
    closed: bool,
    /// `reverted` or `regression`, when, and by which PR.
    undone: Option<(&'static str, i64, Option<u64>)>,
}

/// PRs, each once, as one person's sessions (or everyone's) touched them.
#[derive(Default)]
struct PrTally(BTreeMap<String, PrSeen>);

impl PrTally {
    /// Adds the PRs of row `r` (begun at `at`, `id`, whose `user`).
    fn add(&mut self, prs: &[crate::session_prs::Pr], at: i64, id: &str, user: &str) {
        for p in prs {
            let e = self.0.entry(pr_id(p)).or_insert_with(|| PrSeen {
                repo: p.repo.clone(),
                host: p.host.clone(),
                first_session: at,
                session: id.to_string(),
                user: user.to_string(),
                ..Default::default()
            });
            if at < e.first_session {
                e.first_session = at;
                e.session = id.to_string();
                e.user = user.to_string();
            }
            e.number = e.number.or(p.number);
            if e.branch.is_none() {
                e.branch = p.branch.clone();
            }
            for ev in &p.events {
                match ev.kind.as_str() {
                    "merged" => e.merged = Some(e.merged.map_or(ev.at, |m| m.min(ev.at))),
                    "closed" => e.closed = true,
                    k @ ("reverted" | "regression") if e.undone.is_none() => {
                        let k = if k == "reverted" {
                            "reverted"
                        } else {
                            "regression"
                        };
                        e.undone = Some((k, ev.at, ev.by));
                    }
                    _ => {}
                }
            }
        }
    }

    /// What they came to at `now`: opened, merged, closed unmerged, reverted (or a regression), merged and standing
    /// [`crate::session_prs::STANDING_DAYS`] days, the median hours from the first session on a PR to its merge,
    /// and the repositories.
    fn summary(&self, now: i64) -> Value {
        let stood = crate::session_prs::STANDING_DAYS * DAY_MICROS;
        let all = self.0.values();
        let merged = all.clone().filter(|p| p.merged.is_some()).count();
        let closed = all
            .clone()
            .filter(|p| p.closed && p.merged.is_none())
            .count();
        let undone = all.clone().filter(|p| p.undone.is_some()).count();
        let standing = all
            .clone()
            .filter(|p| p.undone.is_none() && p.merged.is_some_and(|m| now - m >= stood))
            .count();
        let mut hours: Vec<f64> = all
            .clone()
            .filter_map(|p| {
                p.merged
                    .map(|m| (m - p.first_session).max(0) as f64 / 3.6e9)
            })
            .collect();
        let repos: std::collections::BTreeSet<String> =
            all.map(|p| p.repo.to_ascii_lowercase()).collect();
        json!({"opened": self.0.len(), "merged": merged, "closed": closed, "reverted": undone,
               "standing": standing, "median_hours_to_merge": median(&mut hours), "repos": repos})
    }

    /// The newest reverts and regressions, each with the PR that undid it and the session that first touched it.
    fn reverts(&self) -> Vec<Value> {
        let mut out: Vec<&PrSeen> = self.0.values().filter(|p| p.undone.is_some()).collect();
        out.sort_by_key(|p| std::cmp::Reverse(p.undone.map(|u| u.1)));
        out.into_iter()
            .take(REVERTS_SHOWN)
            .map(|p| {
                let (kind, at, by) = p.undone.expect("undone");
                json!({"repo": p.repo, "host": p.host, "number": p.number, "branch": p.branch, "kind": kind,
                       "at": at, "by": by, "user": p.user, "session": p.session})
            })
            .collect()
    }
}

/// The first request grader whose sessions count toward interventions, as the holdout readout keeps them.
const STEPPED_GRADER: u64 = 5;

/// The person stepping in on the agent ([`Row::stepped`]), each session part counted on its own as the holdout readout
/// counts them: interventions are corrected requests, interrupts and mid-turn messages, its headline; `followups` is
/// every message after the first, for comparison. Lookups are counted apart, over the parts whose client counted them.
#[derive(Default, Clone, Copy)]
pub(crate) struct Stepped {
    pub sessions: u64,
    pub corrected: u64,
    pub interrupts: u64,
    pub mid_turn: u64,
    pub followups: u64,
    /// Lookups (files read, code and web searched) and those repeating one made earlier in the same session.
    pub lookups: u64,
    pub lookups_again: u64,
}

/// Session part `p`'s person stepping in, as the holdout readout counts it (PLAN.md C1): corrected requests from its
/// grades (none where it wasn't graded), interrupts and mid-turn messages from its transcript (`turns`, counted for
/// every ended session: [`crate::sessions::count_turns`]; none where it kept no transcript). A part graded by a grader
/// before [`STEPPED_GRADER`] is left out, as the readout drops it, and so is one still running or whose transcript
/// isn't counted yet. Its lookups are what its client counted from the full calls
/// ([`crate::session_usage::Usage::lookups`]). None where nothing counts.
pub(crate) fn stepped_of(p: &Logged) -> Option<Stepped> {
    let s = p.session.as_ref()?;
    let mut out: Option<Stepped> = None;
    if let Some((all, again)) = s
        .usage
        .as_ref()
        .and_then(|u| Some((u.lookups?, u.lookups_again?)))
    {
        let o = out.get_or_insert_with(Stepped::default);
        o.lookups += all;
        o.lookups_again += again;
    }
    let v = s
        .verdicts
        .as_deref()
        .and_then(|v| serde_json::from_str::<Value>(v).ok())
        .unwrap_or(Value::Null);
    let t = &v["tasks"];
    if s.ended_at.is_none()
        || (t.is_object() && t["v"].as_u64().unwrap_or(1) < STEPPED_GRADER)
        || (!p.episodes.is_empty() && v["turns"].is_null())
    {
        return out;
    }
    let corrected = t["graded"].as_array().map_or(0, |g| {
        g.iter().filter(|g| g["grade"] == "corrected").count() as u64
    });
    let turns = &v["turns"];
    let o = out.get_or_insert_with(Stepped::default);
    o.sessions += 1;
    o.corrected += corrected;
    o.interrupts += turns["interrupts"].as_u64().unwrap_or(0);
    o.mid_turn += turns["mid_turn"].as_u64().unwrap_or(0);
    o.followups += turns["followups"].as_u64().unwrap_or(0);
    out
}

impl Stepped {
    pub(crate) fn add(&mut self, o: &Stepped) {
        self.sessions += o.sessions;
        self.corrected += o.corrected;
        self.interrupts += o.interrupts;
        self.mid_turn += o.mid_turn;
        self.followups += o.followups;
        self.lookups += o.lookups;
        self.lookups_again += o.lookups_again;
    }

    pub(crate) fn json(&self) -> Value {
        json!({"sessions": self.sessions, "corrected": self.corrected, "interrupts": self.interrupts,
               "mid_turn": self.mid_turn, "followups": self.followups, "lookups": self.lookups,
               "lookups_again": self.lookups_again})
    }
}

/// Standing rules told over sessions a rule-giving grader graded ([`crate::repeat_rules`]).
#[derive(Default, Clone, Copy)]
pub(crate) struct Rules {
    pub graded: u64,
    pub rules: u64,
    pub repeats: u64,
    pub preventable: u64,
    /// The sessions whose rules were compared with the team's, the team's rules told again in them (each once a
    /// session), and of those, the ones their session had been handed.
    pub team_checked: u64,
    pub team_repeats: u64,
    pub team_handed: u64,
}

impl Rules {
    /// A part's rules told ([`crate::repeat_rules::Told`]), each graded part a session of its own.
    pub(crate) fn told(&mut self, t: &crate::repeat_rules::Told) {
        self.graded += t.graded as u64;
        self.rules += t.rules;
        self.repeats += t.repeats;
        self.preventable += t.preventable;
        self.team_checked += t.team_checked as u64;
        self.team_repeats += t.team_repeats;
        self.team_handed += t.team_handed;
    }

    fn add(&mut self, o: &Rules) {
        self.graded += o.graded;
        self.rules += o.rules;
        self.repeats += o.repeats;
        self.preventable += o.preventable;
        self.team_checked += o.team_checked;
        self.team_repeats += o.team_repeats;
        self.team_handed += o.team_handed;
    }

    pub(crate) fn json(&self) -> Value {
        json!({"sessions": self.graded, "rules": self.rules, "repeats": self.repeats, "preventable": self.preventable,
               "team_checked": self.team_checked, "team_repeats": self.team_repeats, "team_handed": self.team_handed})
    }
}

/// One person's sessions over the window, as `by_person` sums them.
#[derive(Default)]
struct PersonSum {
    sessions: u64,
    with_usage: u64,
    priced: u64,
    cost: f64,
    tokens: u64,
    turns: u64,
    tool_calls: u64,
    checked: u64,
    tool_errors: u64,
    with_outcome: u64,
    went_well: u64,
    kinds: BTreeMap<String, usize>,
    last: i64,
    prs: PrTally,
}

/// What a kind of task's sessions came to, for [`insights`].
#[derive(Default)]
struct Kind {
    sessions: usize,
    /// What each priced session cost.
    costs: Vec<f64>,
    with_outcome: usize,
    went_well: usize,
    /// Sessions not held out, and of those, the ones handed advice.
    offered: usize,
    advised: usize,
}

fn median(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(match n % 2 {
        1 => v[n / 2],
        _ => (v[n / 2 - 1] + v[n / 2]) / 2.0,
    })
}

/// The window's kinds of task worth a look (see the module's notes), each `{type, kind, ...counts}`: `cost` (its
/// median against the window's), `went_wrong` (how many went well against the window's share) and `no_advice`.
fn insights(
    rows: &[Row],
    topics: &crate::advice::Topics,
    named: &dyn Fn(&str) -> Value,
) -> Vec<Value> {
    // By situation, and by its kind of task (a situation's key is `<kind>/<situation>`).
    let mut situations: BTreeMap<&str, Kind> = BTreeMap::new();
    let mut categories: BTreeMap<&str, Kind> = BTreeMap::new();
    let mut costs = vec![];
    let (mut with_outcome, mut went_well) = (0usize, 0usize);
    let mut tools: BTreeMap<String, crate::session_usage::ToolUse> = BTreeMap::new();
    for r in rows {
        let usage = r.usage();
        for (t, x) in usage.iter().flat_map(|u| &u.tools) {
            let e = tools.entry(t.clone()).or_default();
            e.calls = e.calls.saturating_add(x.calls);
            e.errors = e.errors.saturating_add(x.errors);
        }
        let cost = usage
            .as_ref()
            .map(crate::pricing::cost)
            .and_then(|(c, all)| all.then_some(c));
        let ok = r.outcome().0;
        costs.extend(cost);
        if let Some(ok) = ok {
            with_outcome += 1;
            went_well += ok as usize;
        }
        let Some(k) = r.kind(topics).filter(|k| !k.is_empty()) else {
            continue;
        };
        let mut levels = vec![&mut categories];
        let category = match k.split_once('/') {
            Some((c, _)) => {
                levels.push(&mut situations);
                c
            }
            None => k,
        };
        for (i, level) in levels.into_iter().enumerate() {
            let e = level.entry(if i == 0 { category } else { k }).or_default();
            e.sessions += 1;
            e.costs.extend(cost);
            if let Some(ok) = ok {
                e.with_outcome += 1;
                e.went_well += ok as usize;
            }
            if !r.holdout() {
                e.offered += 1;
                e.advised += !r.notes().is_empty() as usize;
            }
        }
    }
    let overall = median(&mut costs);
    let rate = (with_outcome >= INSIGHT_MIN).then(|| went_well as f64 / with_outcome as f64);
    let mut out = vec![];
    // Each kind of insight from the situations, else from the kinds of task.
    for level in [&mut situations, &mut categories] {
        if out.iter().all(|i: &Value| i["type"] != "cost")
            && let Some(m) = overall.filter(|m| *m > 0.0)
            && let Some((k, med, n)) = level
                .iter_mut()
                .filter(|(_, e)| e.costs.len() >= INSIGHT_MIN)
                .filter_map(|(k, e)| Some((*k, median(&mut e.costs)?, e.costs.len())))
                .filter(|(_, med, _)| *med >= COSTLIER * m)
                .max_by(|a, b| a.1.total_cmp(&b.1))
        {
            out.push(json!({"type": "cost", "kind": named(k), "priced": n,
                            "median_usd": med, "overall_median_usd": m}));
        }
        if out.iter().all(|i: &Value| i["type"] != "went_wrong")
            && let Some(rate) = rate
            && let Some((k, e)) = level
                .iter()
                .filter(|(_, e)| e.with_outcome >= INSIGHT_MIN)
                .filter(|(_, e)| (e.went_well as f64 / e.with_outcome as f64) <= rate - WORSE)
                .min_by(|a, b| {
                    let r = |e: &Kind| e.went_well as f64 / e.with_outcome as f64;
                    r(a.1).total_cmp(&r(b.1))
                })
        {
            out.push(json!({"type": "went_wrong", "kind": named(k), "with_outcome": e.with_outcome,
                            "went_well": e.went_well, "overall": {"with_outcome": with_outcome, "went_well": went_well}}));
        }
        if out.iter().all(|i: &Value| i["type"] != "no_advice")
            && let Some((k, e)) = level
                .iter()
                .filter(|(_, e)| e.offered >= INSIGHT_MIN && e.advised == 0)
                .max_by_key(|(_, e)| e.offered)
        {
            out.push(json!({"type": "no_advice", "kind": named(k), "sessions": e.offered}));
        }
    }
    let calls: u64 = tools.values().map(|t| t.calls).sum();
    let errors: u64 = tools.values().map(|t| t.errors).sum();
    if calls > 0 {
        let share = errors as f64 / calls as f64;
        let rate = |t: &crate::session_usage::ToolUse| t.errors as f64 / t.calls as f64;
        if let Some((name, t)) = tools
            .iter()
            .filter(|(_, t)| t.calls >= TOOL_CALLS_MIN && t.errors >= TOOL_ERRORS_MIN)
            .filter(|(_, t)| rate(t) >= FAILS_AT_LEAST && rate(t) >= FAILS_MORE * share)
            .max_by(|a, b| rate(a.1).total_cmp(&rate(b.1)))
        {
            out.push(
                json!({"type": "tool", "tool": name, "calls": t.calls, "errors": t.errors,
                            "overall": {"calls": calls, "errors": errors}}),
            );
        }
    }
    out
}

/// The answer to `/browse {op: "agent_sessions", harness?, days?, automated?, q?, outcome?, arm?, kind?, limit?, after?,
/// whose?, user?}`: `reader`'s own sessions, or everyone's for a memory's admin (`whose: "all"`), with
/// every agent unless `harness` names one.
pub async fn run(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    req: &Value,
) -> Result<Value> {
    // Checked before anything is read or kept: a reader refused everyone's sessions is refused at once.
    let everyone = match &req["whose"] {
        Value::Null => false,
        v => match v.as_str() {
            Some("mine") => false,
            Some("all") => true,
            _ => return Err(bad("whose is \"mine\" or \"all\"")),
        },
    };
    if everyone && !reader.every_session {
        return Err(bad("only this memory's admins read everyone's sessions"));
    }
    let harness = match &req["harness"] {
        Value::Null => None,
        v => Some(
            v.as_str()
                .filter(|h| {
                    !h.is_empty()
                        && h.len() <= 40
                        && h.chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
                })
                .ok_or_else(|| {
                    bad("harness is an agent's name, as its sessions folder names it")
                })?,
        ),
    };
    let user = match &req["user"] {
        Value::Null => None,
        v => Some(
            v.as_str()
                .filter(|u| !u.trim().is_empty() && u.len() <= 320)
                .map(crate::auth::acl::norm_id)
                .ok_or_else(|| bad("user is a person's id"))?,
        ),
    };
    if user.is_some() && !everyone {
        return Err(bad(
            "user picks a person of everyone's sessions (whose: \"all\")",
        ));
    }
    let days = match &req["days"] {
        Value::Null => 30,
        v => v
            .as_u64()
            .filter(|d| (1..=MAX_DAYS).contains(d))
            .ok_or_else(|| bad("days is a whole number of days, 1 to 365"))?,
    };
    let limit = req["limit"]
        .as_u64()
        .map_or(PAGE, |n| n as usize)
        .clamp(1, PAGE_MAX);
    // Newest first, or by how many later sessions of others each one's notes helped over the `days`, whenever it ran
    // itself: those that helped any, for one who reads everyone's.
    let helped = match &req["sort"] {
        Value::Null => None,
        v if v == "newest" => None,
        v if v == "helped" && everyone => {
            Some(crate::contributors::helped_by(store, session.scope(), reader.who, days).await?)
        }
        _ => {
            return Err(bad(
                "sort is \"newest\", or \"helped\" of everyone's sessions",
            ));
        }
    };
    // The last row a page showed, `<asked_at>:<id>` (`<helped>:<id>` by that): the next page carries on past it.
    let after: Option<(i64, String)> = match &req["after"] {
        Value::Null => None,
        v => Some(
            v.as_str()
                .and_then(|a| a.split_once(':'))
                .and_then(|(t, id)| Some((t.parse().ok()?, id.to_string())))
                .ok_or_else(|| bad("after is the `next` a page gave"))?,
        ),
    };
    let automated = match &req["automated"] {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        _ => {
            return Err(bad(
                "automated is true (a program's sessions alone) or false (a person's alone)",
            ));
        }
    };
    let narrow = Narrow::of(req)?;
    let asked = Asked {
        among: None,
        helped,
        everyone,
        harness: harness.map(String::from),
        user,
        days,
        automated,
        narrow,
    };
    // Whether it is the list as the log stands now: an older one is answered while the next is worked out, and the page
    // reads it again shortly (`refreshing`), as the skills list's does.
    let (whole, now) =
        crate::kept_answers::sharable(whole_kept(store, session, reader, asked)).await;
    let whole = whole?;

    // The page: past the last row the one before showed.
    let start = match &after {
        None => 0,
        Some((t, id)) => whole
            .rows
            .iter()
            .position(|r| (r.rank, &r.id) < (*t, id))
            .unwrap_or(whole.rows.len()),
    };
    let page: Vec<&Listed> = whole.rows.iter().skip(start).take(limit).collect();
    let next = (start + page.len() < whole.rows.len())
        .then(|| page.last().map(|r| format!("{}:{}", r.rank, r.id)))
        .flatten();
    // The reader's own hook notes of the agent named (another person's row opens its trace, not a note): read on
    // every page, never kept.
    let notes = match harness {
        Some(h) => crate::browse::hook_notes(store, session, reader.who, h).await?,
        None => Default::default(),
    };
    let rows: Vec<Value> = page
        .iter()
        .map(|r| {
            let mut row = r.row.clone();
            row["episode_id"] = json!(r.thread.as_ref().and_then(|t| notes.get(t)));
            row
        })
        .collect();
    let mut out = whole.head.clone();
    out["rows"] = json!(rows);
    out["next"] = json!(next);
    out["refreshing"] = json!(!now);
    Ok(out)
}

/// What a request asks for, checked, but the page: what [`Whole`] is worked out for.
#[derive(Debug)]
struct Asked {
    /// Every person's, not the reader's own alone; of `among` alone where it is given.
    everyone: bool,
    /// A team's people (`directory::user_id`), whose sessions alone are read: nothing of anyone else's reaches the
    /// answer, not a name it lists.
    among: Option<BTreeSet<String>>,
    /// Those that helped later sessions of others alone, by how many ([`crate::contributors::helped_by`]), most first,
    /// whenever they ran.
    helped: Option<BTreeMap<String, i64>>,
    harness: Option<String>,
    user: Option<String>,
    days: u64,
    automated: Option<bool>,
    narrow: Narrow,
}

/// A row of [`Whole`], as a page lists it, but its hook note (`episode_id`, read on each page).
struct Listed {
    /// What the rows are ordered by, most first: when it began, or how many later sessions it helped.
    rank: i64,
    id: String,
    thread: Option<String>,
    row: Value,
}

/// The answer to a request but its page: every row it keeps, newest first, and the rest of the answer (`head`: the
/// totals, the days, the kinds, the insights, the people).
struct Whole {
    head: Value,
    rows: Vec<Listed>,
    /// The same rows summed by person ([`crate::team_usage`]), as [`team_usage`] answers them.
    usage: Value,
    /// Those rows' conversations, for the use only their traces say ([`crate::traced_usage`]).
    known: crate::traced_usage::Known,
}

impl Whole {
    /// Roughly the heap bytes it holds.
    fn bytes(&self) -> usize {
        crate::kept_answers::value_bytes(&self.head)
            + crate::kept_answers::value_bytes(&self.usage)
            + self.known.bytes()
            + self
                .rows
                .iter()
                .map(|r| {
                    std::mem::size_of::<Listed>()
                        + r.id.capacity()
                        + r.thread.as_ref().map_or(0, String::capacity)
                        + crate::kept_answers::value_bytes(&r.row)
                })
                .sum::<usize>()
    }
}

/// The [`Whole`] answers kept ([`whole_kept`]).
static WHOLE: std::sync::LazyLock<crate::kept_answers::Kept<Whole>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new(16)
            .however_old()
            .sized("agent_sessions", Whole::bytes)
    });

/// A reader's own sessions of every agent, as [`team_usage`] asks for them, kept apart from [`WHOLE`]: each member
/// who opens their own usage keeps one, and they must not push out the admins' answers, which take far longer to
/// work out again.
static OWN: std::sync::LazyLock<crate::kept_answers::Kept<Whole>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new(32)
            .however_old()
            .sized("team_usage_own", Whole::bytes)
    });

/// Everyone's sessions that helped later ones, most helpful first: kept apart, as each is worked out again once another
/// session is helped.
static HELPED: std::sync::LazyLock<crate::kept_answers::Kept<Whole>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new(8)
            .however_old()
            .sized("agent_sessions_helped", Whole::bytes)
    });

/// Teams' people's sessions, as [`team_usage`]'s `members_of` asks for them: kept apart too, so an admin going from
/// team to team pushes out neither.
static TEAMS: std::sync::LazyLock<crate::kept_answers::Kept<Whole>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new(16)
            .however_old()
            .sized("team_usage_teams", Whole::bytes)
    });

/// The answer to `/browse {op: "team_usage", days?, automated?}` ([`crate::team_usage`]): what each person's sessions
/// used and how they went, over the last `days` (30). Everyone's for a memory's admin (`of: "everyone"`), exactly
/// where `agent_sessions` lists everyone's ([`Reader::every_session`]); the reader's own alone for anyone else
/// (`of: "you"`): it names no person and no `whose`. `members_of` names a team: its people's alone, wherever they
/// worked in the org's memory (`of: "team"`), for that team's admins and the org's ([`Reader::teams`]), refused to
/// anyone else. `may` says which of these the reader may ask for, and with everyone's, `teams` which of them are on
/// each team. A person's sessions alone unless `automated` is true (a program's alone).
///
/// It is the [`Whole`] a page of everyone's sessions is read from, so an admin's read shares that kept answer and
/// makes no second pass over the log.
pub async fn team_usage(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    req: &Value,
) -> Result<Value> {
    let days = match &req["days"] {
        Value::Null => 30,
        v => v
            .as_u64()
            .filter(|d| (1..=MAX_DAYS).contains(d))
            .ok_or_else(|| bad("days is a whole number of days, 1 to 365"))?,
    };
    let automated = match &req["automated"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        _ => {
            return Err(bad(
                "automated is true (a program's sessions alone) or false (a person's alone)",
            ));
        }
    };
    let team = match &req["members_of"] {
        Value::Null => None,
        v => Some(
            v.as_str()
                .and_then(|name| reader.teams.iter().find(|t| t.name == name))
                .ok_or_else(|| {
                    bad("only a team's admins, and the org's, read its people's usage, while the org shows its people's activity")
                })?,
        ),
    };
    let asked = Asked {
        // Never the request's to say: a team it names is one the server let this reader read.
        everyone: reader.every_session || team.is_some(),
        among: team.map(|t| t.people.clone()),
        helped: None,
        harness: None,
        user: None,
        days,
        automated: Some(automated),
        narrow: Narrow::of(&Value::Null)?,
    };
    let kept = whole_kept(store, session, reader, asked).await?;
    let mut usage = kept.usage.clone();
    if let Some(t) = team {
        usage["of"] = json!("team");
        usage["team"] = json!(t.name);
    }
    usage["may"] = json!({"everyone": reader.every_session,
                          "teams": reader.teams.iter().map(|t| &t.name).collect::<Vec<_>>()});
    let me = crate::auth::acl::norm_id(reader.who.user());
    let of = |person: &str| match team {
        Some(t) => t
            .people
            .contains(&crate::people::directory::user_id(person)),
        None => reader.every_session || person == me,
    };
    // What Claude Code's own telemetry says of the sessions whose use nothing else does, read apart from the kept
    // answer too: an export is sent every few seconds of a session. Before the machines' totals, which cover it.
    if !automated {
        crate::traced_usage::add_to(store, session.scope(), &mut usage, &kept.known, of).await?;
    }
    // What people's own machines sent ([`crate::local_usage`]), read apart from the kept answer: a machine's send
    // then costs no one a second pass over the log. Never beside a program's sessions alone, and only while the org
    // takes it: turned off, what was sent before is no longer shown.
    let (takes, since) = match session.scope().org_name() {
        Some(org) => {
            let dir = &store.directory().await?.dir;
            (
                dir.takes_local_usage(org),
                crate::local_usage::since(dir, org),
            )
        }
        None => (false, 0),
    };
    if takes && !automated {
        let rows = store.usage_days(session.scope(), since).await?;
        let repos = crate::local_usage::Repos::read(store, session.scope()).await?;
        crate::local_usage::add_to(&mut usage, rows, &repos, of);
    }
    crate::local_usage::unsaid(&mut usage);
    // Who of these is on which team, for a page of teams: only for one who reads everyone's.
    if reader.every_session && team.is_none() {
        let users: Vec<&str> = usage["people"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p["user"].as_str())
            .collect();
        let teams: BTreeMap<&str, Vec<&str>> = reader
            .teams
            .iter()
            .map(|t| {
                let on = |u: &&&str| t.people.contains(&crate::people::directory::user_id(u));
                (t.name.as_str(), users.iter().filter(on).copied().collect())
            })
            .collect();
        usage["teams"] = json!(teams);
    }
    Ok(usage)
}

/// [`whole`], kept by memory state ([`crate::kept_answers`]) for main as it is now. Working it out reads the scope's
/// whole answer log, then names, counts and sums every row of the window: 12-27 s on staging ampup for everyone's 30
/// days, the same for a page of 20 as of 50, and again for each "Show more". Kept, a page past the first and a visit
/// back are answered at once. Kept by the reader exactly, whether they read everyone's, what they asked (but the
/// page) and the sessions log as well as main's state:
/// - Everyone's (an admin's page): once a session was logged since (in the answer log, or held here for its next
///   flush), answered the last answer while the next is worked out in the background, as lessons are; never past a
///   loss (a session forgotten or retracted, a person offboarded).
/// - The reader's own: worked out again once the log moved, so a session they just ended is listed on their next
///   read; answered at once only at the same state.
async fn whole_kept(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    asked: Asked,
) -> Result<std::sync::Arc<Whole>> {
    let at = match session.on_main_now() {
        true => {
            let mark = crate::kept_answers::Mark::read(store, session.scope()).await?;
            let now = store
                .lagging_visibility(session.scope(), crate::MAIN)
                .await?;
            match std::ptr::eq(session.vis(), &*now) {
                true => {
                    let log = crate::kept_answers::Log::read(store, session.scope()).await?;
                    let mut at = crate::kept_answers::At::with_log(mark, &now, log);
                    let (held, newest) = crate::sessions::held_mark(store, session.scope());
                    at.heads.push(format!("held sessions {held} {newest}"));
                    // Its window ends when it is worked out.
                    Some(at.windowed())
                }
                false => None,
            }
        }
        false => None,
    };
    crate::phases::mark("agent sessions state");
    let Some(at) = at else {
        return Ok(std::sync::Arc::new(
            whole(store, session, reader, &asked).await?,
        ));
    };
    let key = format!(
        "{}\n{}\n{asked:?}",
        crate::kept_answers::reader_key(reader.who),
        reader.every_session,
    );
    let lag = asked.everyone;
    // A reader's own of every agent: [`team_usage`]'s and Traces' share one.
    let kept: &crate::kept_answers::Kept<Whole> = match (&asked.among, &asked.harness) {
        _ if asked.helped.is_some() => &HELPED,
        (Some(_), _) => &TEAMS,
        (None, None) if !asked.everyone => &OWN,
        _ => &WHOLE,
    };
    let (store2, session2, who, every) = (
        store.clone(),
        session.clone(),
        reader.who.clone(),
        reader.every_session,
    );
    kept.get(&session.scope().namespace(), &key, at, lag, || async move {
        let reader = Reader {
            who: &who,
            every_session: every,
            teams: &[],
        };
        whole(&store2, &session2, reader, &asked).await
    })
    .await
}

/// When each backfilled session of `logged` ran, by its id: a past session `ampup-memory-client index` sent long after
/// it ran is logged when it was sent, its transcript's episode dated when it ran (`end_session`'s `occurred_at`,
/// [`crate::sessions::end`]). The row's own times stay the server's, which the day's most, grading and whether it is
/// still its person's read. Its transcript is its last episode (as the judge reads it), held for the next flush or
/// committed on main ([`crate::sessions::times`]); never a date after it was sent. Only the transcripts of the rows
/// given: those the reader already reads.
pub(crate) async fn ran_at<'a>(
    store: &Store,
    scope: &crate::Scope,
    logged: impl IntoIterator<Item = &'a Logged>,
) -> Result<std::collections::HashMap<String, i64>> {
    let of: BTreeMap<String, &Logged> = logged
        .into_iter()
        .filter(|l| crate::sessions::backfilled(l))
        .filter_map(|l| Some((l.episodes.last()?.clone(), l)))
        .collect();
    if of.is_empty() {
        return Ok(Default::default());
    }
    let ids: Vec<String> = of.keys().cloned().collect();
    Ok(crate::sessions::times(store, scope, ids)
        .await?
        .into_iter()
        .filter(|(_, t)| *t > 0)
        .filter_map(|(e, t)| of.get(&e).map(|l| (l.answer_id.clone(), t.min(l.asked_at))))
        .collect())
}

/// The day (UTC) of `at` (µs).
fn date_of(at: i64) -> chrono::NaiveDate {
    chrono::DateTime::from_timestamp_micros(at)
        .unwrap_or_default()
        .date_naive()
}

/// The answer to `asked` but its page ([`run`]).
async fn whole(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    asked: &Asked,
) -> Result<Whole> {
    let Asked {
        everyone,
        among,
        helped,
        harness,
        user,
        days,
        automated,
        narrow,
    } = asked;
    let (everyone, harness, days, automated) = (*everyone, harness.as_deref(), *days, *automated);
    let who = reader.who;
    let me = crate::auth::acl::norm_id(who.user());
    let scope = session.scope();
    let now = now_micros();
    let today = now.div_euclid(DAY_MICROS) * DAY_MICROS;
    let first_day = today - (days as i64 - 1) * DAY_MICROS;
    let since = match helped {
        Some(_) => i64::MIN,
        None => first_day,
    };

    // Begun before the window, and used in it: their use alone counts, by person ([`crate::team_usage`]).
    let first_date = date_of(first_day);
    let went_on = |r: &Row| {
        r.at < since
            && (r.parts.iter()).any(|p| {
                let u = p.session.as_ref().and_then(|s| s.usage.as_ref());
                u.is_some_and(|u| u.days.keys().next_back().is_some_and(|d| *d >= first_date))
            })
    };
    // What the sessions were about is read beside them: neither read needs the other, and both wait on storage.
    let listed = std::sync::OnceLock::new();
    let sessions = async {
        let got = crate::sessions::list(store, scope).await?;
        let log: &[std::sync::Arc<Logged>] = listed.get_or_init(|| got);
        crate::phases::mark("agent sessions log read");
        // The reader's own parts of this agent's sessions (everyone's, of every agent unless one is named), by
        // conversation, which is its person's: another's that names the same one is a row of its own.
        let mut by: BTreeMap<(&str, &str), Vec<&Logged>> = BTreeMap::new();
        for l in log.iter().map(|l| &**l) {
            let theirs = match among {
                Some(people) => people.contains(&crate::people::directory::user_id(&l.asker)),
                None => everyone || crate::auth::acl::norm_id(&l.asker) == me,
            };
            if !theirs || !shown(l, harness) {
                continue;
            }
            let key = l
                .session
                .as_ref()
                .and_then(|s| s.thread.as_deref())
                .unwrap_or(&l.answer_id);
            by.entry((l.asker.as_str(), key)).or_default().push(l);
        }
        let rows: Vec<Row> = by
            .into_values()
            .flat_map(|mut parts| {
                parts.sort_by(|a, b| (a.asked_at, &a.answer_id).cmp(&(b.asked_at, &b.answer_id)));
                // A conversation cut into one session per task ([`crate::task_turns`]): a row per task, from each part
                // that follows a cut on.
                let mut tasks: Vec<Vec<&Logged>> = vec![];
                for p in parts {
                    let follows = p
                        .session
                        .as_ref()
                        .and_then(|s| s.span.as_ref())
                        .is_some_and(|s| s.after.is_some());
                    match tasks.last_mut() {
                        Some(t) if !follows => t.push(p),
                        _ => tasks.push(vec![p]),
                    }
                }
                tasks.into_iter().map(|parts| Row {
                    at: parts[0].asked_at,
                    parts,
                })
            })
            .filter(|r| r.at >= since || went_on(r))
            .collect();
        // A backfilled one began when it ran, before it was sent: the window is the days it ran in.
        let ran = ran_at(store, scope, rows.iter().map(|r| r.first())).await?;
        crate::phases::mark("agent sessions run times read");
        anyhow::Ok((log, rows, ran))
    };
    let topics = async {
        let topics = crate::advice::topics(session, store, who).await?;
        crate::phases::mark("agent sessions topics read");
        anyhow::Ok(topics)
    };
    let ((log, mut rows, ran), topics) = tokio::try_join!(sessions, topics)?;
    for r in &mut rows {
        if let Some(t) = ran.get(r.first().answer_id.as_str()) {
            r.at = *t;
        }
    }
    let (mut rows, mut earlier): (Vec<Row>, Vec<Row>) = (rows.into_iter())
        .filter(|r| r.at >= since || went_on(r))
        .partition(|r| r.at >= since);
    // Everyone's: the window's people, whichever is picked, then the one picked alone.
    let people: Option<Vec<String>> = everyone.then(|| {
        let set: std::collections::BTreeSet<String> = rows
            .iter()
            .map(|r| crate::auth::acl::norm_id(&r.first().asker))
            .collect();
        set.into_iter().collect()
    });
    if let Some(u) = &user {
        let theirs = |r: &Row| crate::auth::acl::norm_id(&r.first().asker) == *u;
        rows.retain(theirs);
        earlier.retain(theirs);
    }
    let automated_sessions = rows
        .iter()
        .filter(|r| crate::sessions::automated(r.first()))
        .count();
    // The conversations of the sessions the narrowing leaves out: a page listing OpenTelemetry traces by the session
    // they name leaves theirs out as well, rather than list a trace of a session it says it hides.
    let mut hidden_threads: Vec<String> = Vec::new();
    if let Some(a) = automated {
        rows.retain(|r| {
            let keep = crate::sessions::automated(r.first()) == a;
            if !keep && let Some(t) = r.first().session.as_ref().and_then(|s| s.thread.as_deref()) {
                hidden_threads.push(t.to_string());
            }
            keep
        });
        hidden_threads.sort();
        hidden_threads.dedup();
        earlier.retain(|r| crate::sessions::automated(r.first()) == a);
    }
    // A conversation's parts are one row: the most any of them helped, as the parts' notes help the same sessions.
    let rank = |r: &Row| match helped {
        Some(h) => r
            .parts
            .iter()
            .filter_map(|p| h.get(&p.answer_id))
            .max()
            .copied()
            .unwrap_or(0),
        None => r.at,
    };
    if helped.is_some() {
        rows.retain(|r| rank(r) > 0);
    }
    rows.sort_by(|a, b| (rank(b), &b.first().answer_id).cmp(&(rank(a), &a.first().answer_id)));

    let named = |k: &str| crate::session_topics::named(&topics, k);
    // Rules told and repeated, over every session kept (an earlier teller may be before the window): everyone's only,
    // where every teller is the reader's to count.
    let told = match everyone {
        true => crate::repeat_rules::of(log),
        false => HashMap::new(),
    };
    crate::phases::mark("agent sessions rules told");

    // The kinds over the whole window (a filter's options stay put as the rows narrow).
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for r in &rows {
        if let Some(k) = r.kind(&topics) {
            *kinds.entry(k).or_default() += 1;
        }
    }
    let mut kinds: Vec<(&str, usize)> = kinds.into_iter().collect();
    kinds.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let kinds: Vec<Value> = kinds
        .into_iter()
        .map(|(k, n)| {
            let mut v = named(k);
            v["sessions"] = json!(n);
            v
        })
        .collect();

    let insights = insights(&rows, &topics, &named);
    crate::phases::mark("agent sessions insights");

    let rows: Vec<Row> = rows
        .into_iter()
        .filter(|r| narrow.keeps(r, &topics))
        .collect();
    earlier.retain(|r| narrow.keeps(r, &topics));

    // Totals and the days, over every row the narrowing kept.
    #[derive(Default, Clone)]
    struct Day {
        sessions: u64,
        with_outcome: u64,
        went_well: u64,
        with_usage: u64,
        /// Of `with_usage`, those every model of which has a list price: `cost` is theirs.
        priced: u64,
        cost: f64,
        tool_calls: u64,
        /// The tool calls of the sessions whose client said how many failed, and how many did.
        checked: u64,
        tool_errors: u64,
        /// Team notes served to its people's ended sessions that the judge read, and those it says were applied.
        notes_judged: u64,
        notes_applied: u64,
    }
    let n_days = days as usize;
    let mut each = vec![Day::default(); n_days];
    let mut total = Day::default();
    let (mut tokens, mut turns) = (0u64, 0u64);
    // Per arm: sessions, with an outcome, went well.
    let mut arms = [[0u64; 3]; 2];
    // The person stepping in, and the rules told and repeated, over everything.
    let mut stepped = Stepped::default();
    let mut rules = Rules::default();
    let (mut notes_judged, mut notes_applied) = (0u64, 0u64);
    // Everyone's: by person, and their PRs over everyone.
    let mut people_sums: BTreeMap<String, PersonSum> = BTreeMap::new();
    let mut team_prs = PrTally::default();
    let mut merged_days = vec![0u64; n_days];
    // The same rows by person, in cells ([`crate::team_usage`]): the reader's own where not everyone's.
    let mut tally = crate::team_usage::Tally::default();
    let mut known = crate::traced_usage::Known::default();
    // Each day's use at its place in the window: none for a day before it.
    let in_window = |r: &Row| -> Vec<crate::team_usage::DayUse> {
        (r.used().into_iter())
            .filter_map(|((day, m, machine), used)| {
                let i = u32::try_from((day - first_date).num_days()).ok()?;
                // A machine whose clock runs ahead: today's.
                Some(crate::team_usage::DayUse {
                    day: i.min(n_days as u32 - 1),
                    model: m.to_string(),
                    machine: machine.map(str::to_string),
                    used,
                })
            })
            .collect()
    };
    for r in &earlier {
        let f = r.first();
        let s = f.session.as_ref();
        tally.used(
            &crate::auth::acl::norm_id(&f.asker),
            s.and_then(|s| s.repo.as_deref()),
            s.and_then(|s| s.harness.as_deref()),
            &in_window(r),
        );
    }
    for r in &rows {
        let i = ((r.at - first_day).div_euclid(DAY_MICROS)).clamp(0, n_days as i64 - 1) as usize;
        let ok = r.outcome().0;
        let usage = r.usage();
        let st = r.stepped();
        if let Some(x) = &st {
            stepped.add(x);
        }
        let ru = r.rules(&told);
        if let Some(x) = &ru {
            rules.add(x);
        }
        let cost = usage.as_ref().map(crate::pricing::cost);
        for d in [&mut each[i], &mut total] {
            d.sessions += 1;
            if let Some(ok) = ok {
                d.with_outcome += 1;
                d.went_well += ok as u64;
            }
            if let (Some(u), Some((c, all))) = (&usage, cost) {
                d.with_usage += 1;
                d.tool_calls += u.tool_calls;
                if let Some(e) = u.tool_errors {
                    d.checked += u.tool_calls;
                    d.tool_errors += e;
                }
                if all {
                    d.priced += 1;
                    d.cost += c;
                }
            }
        }
        if let Some(u) = &usage {
            tokens = tokens.saturating_add(u.tokens());
            turns = turns.saturating_add(u.calls());
        }
        let prs = r.prs();
        {
            let f = r.first();
            let s = f.session.as_ref();
            known.counted(f, r.at, i as u32, usage.is_some());
            tally.add(crate::team_usage::Session {
                user: &crate::auth::acl::norm_id(&f.asker),
                day: i as u32,
                at: r.at,
                // A backfilled one's steps are dated when it was sent: it was last used when it ran.
                last: match ran.contains_key(f.answer_id.as_str()) {
                    true => r.at,
                    false => r
                        .parts
                        .iter()
                        .filter(|p| p.session.is_some())
                        .map(|p| crate::sessions::last_step(p))
                        .fold(r.at, i64::max),
                },
                repo: s.and_then(|s| s.repo.as_deref()),
                harness: s.and_then(|s| s.harness.as_deref()),
                usage: usage.as_ref(),
                used: &in_window(r),
                went_well: ok,
                stepped: st.as_ref(),
                kind: r.kind(&topics).filter(|k| !k.is_empty()),
                prs: &prs,
            });
        }
        if everyone {
            let f = r.first();
            let user = crate::auth::acl::norm_id(&f.asker);
            team_prs.add(&prs, r.at, &f.answer_id, &user);
            let p = people_sums.entry(user.clone()).or_default();
            p.sessions += 1;
            p.last = p.last.max(r.at);
            if let Some(ok) = ok {
                p.with_outcome += 1;
                p.went_well += ok as u64;
            }
            if let (Some(u), Some((c, all))) = (&usage, cost) {
                p.with_usage += 1;
                p.tokens = p.tokens.saturating_add(u.tokens());
                p.turns = p.turns.saturating_add(u.calls());
                p.tool_calls += u.tool_calls;
                if let Some(e) = u.tool_errors {
                    p.checked += u.tool_calls;
                    p.tool_errors += e;
                }
                if all {
                    p.priced += 1;
                    p.cost += c;
                }
            }
            if let Some(k) = r.kind(&topics).filter(|k| !k.is_empty()) {
                *p.kinds.entry(k.to_string()).or_default() += 1;
            }
            p.prs.add(&prs, r.at, &f.answer_id, &user);
        }
        // The arms as the savings report counts them: a person's ended sessions only.
        if !crate::sessions::automated(r.first())
            && !crate::sessions::backfilled(r.first())
            && !r.running()
        {
            let arm = r.holdout() as usize;
            if arm == 0 {
                let (j, a) = r.applied();
                notes_judged += j;
                notes_applied += a;
                each[i].notes_judged += j;
                each[i].notes_applied += a;
            }
            let a = &mut arms[r.holdout() as usize];
            a[0] += 1;
            if let Some(ok) = ok {
                a[1] += 1;
                a[2] += ok as u64;
            }
        }
    }
    crate::phases::mark("agent sessions counted");
    let by_day: Vec<Value> = each
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let day = chrono::DateTime::from_timestamp_micros(first_day + i as i64 * DAY_MICROS)
                .map(|t| t.format("%Y-%m-%d").to_string());
            json!({"day": day, "sessions": d.sessions, "with_outcome": d.with_outcome,
                   "went_well": d.went_well, "with_usage": d.with_usage, "priced": d.priced,
                   "cost_usd": (d.priced > 0).then_some(d.cost), "tool_calls": d.tool_calls,
                   "tool_calls_checked": d.checked, "tool_errors": d.tool_errors,
                   "notes_judged": d.notes_judged, "notes_applied": d.notes_applied})
        })
        .collect();
    let arm = |a: [u64; 3]| json!({"sessions": a[0], "with_outcome": a[1], "went_well": a[2]});
    // Everyone's: each person, most sessions first; and the PRs over everyone, with the merges by day.
    let (by_person, prs) = match everyone {
        false => (Value::Null, Value::Null),
        true => {
            let mut list: Vec<(String, PersonSum)> = people_sums.into_iter().collect();
            list.sort_by(|a, b| b.1.sessions.cmp(&a.1.sessions).then_with(|| a.0.cmp(&b.0)));
            let list: Vec<Value> = list
                .into_iter()
                .map(|(user, p)| {
                    let mut kinds: Vec<(String, usize)> = p.kinds.into_iter().collect();
                    kinds.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    let kinds: Vec<Value> = kinds
                        .into_iter()
                        .take(3)
                        .map(|(k, n)| {
                            let mut v = named(&k);
                            v["sessions"] = json!(n);
                            v
                        })
                        .collect();
                    json!({"user": user, "sessions": p.sessions, "with_usage": p.with_usage,
                           "priced": p.priced, "cost_usd": (p.priced > 0).then_some(p.cost),
                           "tokens": p.tokens, "turns": p.turns, "tool_calls": p.tool_calls,
                           "tool_calls_checked": p.checked, "tool_errors": p.tool_errors,
                           "with_outcome": p.with_outcome, "went_well": p.went_well,
                           "kinds": kinds, "last_at": p.last, "prs": p.prs.summary(now)})
                })
                .collect();
            for p in team_prs.0.values() {
                if let Some(m) = p.merged.filter(|m| *m >= first_day) {
                    let i = ((m - first_day).div_euclid(DAY_MICROS)).clamp(0, n_days as i64 - 1);
                    merged_days[i as usize] += 1;
                }
            }
            let mut prs = team_prs.summary(now);
            prs["merged_by_day"] = json!(merged_days);
            prs["reverts"] = json!(team_prs.reverts());
            (json!(list), prs)
        }
    };

    let listed: Vec<Listed> = rows
        .iter()
        .map(|r| {
            let f = r.first();
            let s = f.session.as_ref();
            let (ok, by) = r.outcome();
            // Its parts' usage summed, as a page shows it (a cost only where every model in it has a list price).
            let usage = r.usage().as_ref().map(crate::pricing::summary);
            let thread = s.and_then(|s| s.thread.as_deref().map(String::from));
            let last = r.parts.last().expect("a part");
            let prs = r.prs();
            let mut row = json!({
                "id": f.answer_id,
                "thread": thread,
                "title": r.title(),
                "name": r.name(),
                "asked_at": r.at,
                // A backfilled one dated when it ran ends then too: how long it ran the server never heard.
                "ended_at": last.session.as_ref().and_then(|s| s.ended_at).map(|e| match r.at < f.asked_at {
                    true => r.at,
                    false => e,
                }),
                "parts": r.parts.len(),
                "repo": s.and_then(|s| s.repo.clone()),
                "harness": s.and_then(|s| s.harness.clone()),
                "automated": crate::sessions::automated(f),
                "backfilled": crate::sessions::backfilled(f),
                "running": r.running(),
                "arm": if r.holdout() { "holdout" } else { "advice" },
                "kind": r.kind(&topics).map(named),
                "notes": r.notes().into_iter().map(|k| named(k)).collect::<Vec<_>>(),
                "outcome": match ok { Some(true) => "went_well", Some(false) => "went_wrong", None => "none" },
                "outcome_by": by,
                "prs": prs.len(),
                "pull_requests": prs.iter().map(|p| {
                    let (state, at, by) = pr_state(p);
                    json!({"repo": p.repo, "host": p.host, "number": p.number, "branch": p.branch,
                           "how": p.how, "state": state, "at": at, "by": by})
                }).collect::<Vec<_>>(),
            });
            if everyone {
                row["user"] = json!(f.asker);
            }
            // Each figure null where none of its parts sent usage (`tools` too where none were counted).
            for k in ["tool_calls", "tool_errors", "tools", "turns", "tokens", "cost_usd", "priced", "models"] {
                row[k] = usage.as_ref().map_or(Value::Null, |u| u[k].clone());
            }
            if helped.is_some() {
                row["helped"] = json!(rank(r));
            }
            Listed {
                rank: rank(r),
                id: f.answer_id.clone(),
                thread,
                row,
            }
        })
        .collect();
    crate::phases::mark("agent sessions rows made");
    let mut usage = tally.json(now, first_day, n_days, &named);
    usage["of"] = json!(if everyone { "everyone" } else { "you" });
    usage["days"] = json!(days);
    usage["at"] = json!(now);
    usage["first_day"] = json!(
        chrono::DateTime::from_timestamp_micros(first_day)
            .map(|t| t.format("%Y-%m-%d").to_string())
    );
    usage["priced_as"] = json!(crate::pricing::priced_as());
    Ok(Whole {
        usage,
        known,
        head: json!({
        "harness": harness,
        "days": days,
        "of": if everyone { "everyone" } else { "you" },
        "people": people,
        "automated_sessions": automated_sessions,
        "hidden_threads": hidden_threads,
        "priced_as": crate::pricing::priced_as(),
        "totals": {
            "sessions": total.sessions,
            "with_outcome": total.with_outcome,
            "went_well": total.went_well,
            "with_usage": total.with_usage,
            "priced": total.priced,
            "cost_usd": (total.priced > 0).then_some(total.cost),
            "tokens": tokens,
            "turns": turns,
            "tool_calls": total.tool_calls,
            "tool_calls_checked": total.checked,
            "tool_errors": total.tool_errors,
            "advice": arm(arms[0]),
            "holdout": arm(arms[1]),
            "stepped_in": stepped.json(),
            "rules": rules.json(),
            "notes_applied": {"judged": notes_judged, "applied": notes_applied},
        },
        "by_day": by_day,
        "kinds": kinds,
        "insights": insights,
        "by_person": by_person,
        "prs": prs,
        }),
        rows: listed,
    })
}
