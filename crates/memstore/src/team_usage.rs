//! Usage by person, as `/browse {op: "team_usage"}` answers it ([`crate::agent_sessions::team_usage`]): what each
//! person's agent sessions used and how they went, in cells small enough that a page narrows, groups and compares
//! them itself (by day, model, repository and agent) without asking again.
//!
//! It is summed in the pass [`crate::agent_sessions`] already makes over the window's sessions, from the same rows,
//! so it reads no more than that list does and is erased with it: a forgotten person's sessions are gone from the
//! log it is worked out from.
//!
//! `at` is when it was worked out (µs): the window ends there, not when it is read, as an answer kept from before may
//! be given while a newer one is worked out.
//!
//! The answer names each model, repository and agent once (`models`, `repos`, `harnesses`; a session with no
//! repository is the empty name), and each person's cells point at them by position:
//!
//! - `use`: `[day, model, repo, harness, tokens, cost_usd, calls]`, a day being its position in the window (0 the
//!   first): the day the calls were made, as a session may go on for days and begin before the window (one whose client
//!   didn't say is all of the day it began). `cost_usd` is at list price, null for a model the price table doesn't name.
//!   Until the answer is given each also says its machine, by its position in `machines` (null: not said), which
//!   [`crate::local_usage`] reads and [`crate::local_usage::unsaid`] takes out again.
//! - `runs`: `[day, repo, harness, sessions, with_outcome, went_well, graded, stepped_in, lookups, lookups_again,
//!   tool_calls, tool_calls_checked, tool_errors, with_usage]`. `stepped_in` (corrected requests, interrupts and mid-turn
//!   messages) is over the `graded` sessions alone (those of an agent whose hooks record it), and `tool_errors` over the `tool_calls_checked` (the calls of
//!   the sessions whose client counted failures). `with_usage` is how many of the sessions their use is known for.
//! - `prs`: each pull request their sessions opened or pushed to, once: `id`, the same number for everyone in the
//!   answer who touched it (count each once where people are summed), `{day, repo, harness}` of the first session
//!   that touched it, `state` (`open`, `merged`, `closed`, `reverted`, `regression`), `merged`, `hours` from that
//!   session to the merge, `standing` (merged and not undone for [`crate::session_prs::STANDING_DAYS`] days), and
//!   `rounds` and `ci_green` where its merge reported its reviews and first-push CI. One on GitHub whose number is
//!   known says which it is (`pr`, `owner/repo#12`, lower case) and whether a session of theirs opened it (`opened`):
//!   the sessions saw only some merges, and a console that reads GitHub finds the rest by who wrote these.
//! - `last_at`: when they last took a step in a session, and `sessions`, `with_usage` (those whose use is known).
//! - `tools` (their most-called, with failures) and `kinds` (their most frequent kinds of task).

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use crate::agent_sessions::Stepped;
use crate::session_prs::Pr;
use crate::session_usage::{ModelUsage, ToolUse, Usage};

const DAY_MICROS: i64 = 86_400_000_000;
/// The most tools, and kinds of task, listed for a person.
pub(crate) const TOOLS: usize = 12;
const KINDS: usize = 5;

/// Names, each given its position in the order they were first seen.
#[derive(Default)]
struct Names {
    ids: HashMap<String, u32>,
    list: Vec<String>,
}

impl Names {
    fn id(&mut self, name: &str) -> u32 {
        if let Some(i) = self.ids.get(name) {
            return *i;
        }
        let i = self.list.len() as u32;
        self.ids.insert(name.to_string(), i);
        self.list.push(name.to_string());
        i
    }
}

/// One model's use on a day, in a repository, through an agent.
#[derive(Default)]
struct Used {
    tokens: u64,
    calls: u64,
    cost: f64,
    /// The price table doesn't name the model: its cost is unknown, not nothing.
    unpriced: bool,
}

/// The sessions of a day, in a repository, through an agent.
#[derive(Default)]
struct Runs {
    sessions: u64,
    with_outcome: u64,
    went_well: u64,
    graded: u64,
    stepped_in: u64,
    lookups: u64,
    lookups_again: u64,
    tool_calls: u64,
    checked: u64,
    tool_errors: u64,
    with_usage: u64,
}

/// A pull request as one person's sessions touched it.
struct Seen {
    /// Its number in this answer, the same whoever touched it.
    id: u32,
    repo: u32,
    harness: u32,
    /// When the first session that touched it began.
    first: i64,
    merged: Option<i64>,
    closed: bool,
    undone: Option<&'static str>,
    rounds: Option<u32>,
    ci: Option<bool>,
    /// It is on GitHub, and its number is known.
    github: bool,
    /// A session of theirs opened it, not only pushed to it or spoke of it.
    opened: bool,
}

#[derive(Default)]
struct Person {
    sessions: u64,
    with_usage: u64,
    last: i64,
    /// By day, model, repository, agent and machine.
    used: BTreeMap<(u32, u32, u32, u32, Option<u32>), Used>,
    runs: BTreeMap<(u32, u32, u32), Runs>,
    tools: BTreeMap<String, ToolUse>,
    kinds: BTreeMap<String, u64>,
    prs: BTreeMap<String, Seen>,
}

/// What a session used of one model on one day of the window.
pub(crate) struct DayUse {
    /// As its position.
    pub day: u32,
    pub model: String,
    pub machine: Option<String>,
    pub used: ModelUsage,
}

/// One session of the window, as [`Tally::add`] takes it.
pub(crate) struct Session<'a> {
    /// Whose it is, normalised.
    pub user: &'a str,
    /// The day it began, as its position in the window.
    pub day: u32,
    /// When it began, and its person's last step in it.
    pub at: i64,
    pub last: i64,
    pub repo: Option<&'a str>,
    pub harness: Option<&'a str>,
    pub usage: Option<&'a Usage>,
    /// Of it, each model's use on each day of the window, as its position.
    pub used: &'a [DayUse],
    pub went_well: Option<bool>,
    pub stepped: Option<&'a Stepped>,
    /// Its kind of task's key, where one was found.
    pub kind: Option<&'a str>,
    pub prs: &'a [Pr],
}

/// Whether a session's agent is one whose hooks record it, turn by turn (`crate::hook::Harness`).
fn hooked(harness: &str) -> bool {
    let name = harness.split(':').next().unwrap_or_default();
    crate::hook::Harness::ALL.iter().any(|h| h.name() == name)
}

/// The window's sessions, summed by person.
#[derive(Default)]
pub(crate) struct Tally {
    models: Names,
    repos: Names,
    harnesses: Names,
    machines: Names,
    prs: Names,
    people: BTreeMap<String, Person>,
}

impl Tally {
    /// The positions of a session's repository and agent among the names.
    fn place(&mut self, repo: Option<&str>, harness: Option<&str>) -> (u32, u32) {
        // A program's run of an agent (`claude-code:sdk`) is that agent's.
        let agent = harness.and_then(|h| h.split(':').next());
        (
            self.repos.id(repo.map(str::trim).unwrap_or_default()),
            self.harnesses.id(agent.unwrap_or_default()),
        )
    }

    /// What `user`'s session used on days of the window ([`Session::used`]).
    pub(crate) fn used(
        &mut self,
        user: &str,
        repo: Option<&str>,
        harness: Option<&str>,
        used: &[DayUse],
    ) {
        if used.is_empty() {
            return;
        }
        let (repo, harness) = self.place(repo, harness);
        let p = self.people.entry(user.to_string()).or_default();
        for u in used {
            let (m, x) = (&u.model, &u.used);
            let machine = u.machine.as_deref().map(|m| self.machines.id(m));
            let e = p
                .used
                .entry((u.day, self.models.id(m), repo, harness, machine))
                .or_default();
            e.tokens = e.tokens.saturating_add(x.tokens());
            e.calls = e.calls.saturating_add(x.calls);
            match crate::pricing::model_cost(m, x) {
                Some(c) => e.cost += c,
                None => e.unpriced = true,
            }
        }
    }

    pub(crate) fn add(&mut self, s: Session<'_>) {
        let (repo, harness) = self.place(s.repo, s.harness);
        self.used(s.user, s.repo, s.harness, s.used);
        let p = self.people.entry(s.user.to_string()).or_default();
        p.sessions += 1;
        p.last = p.last.max(s.last);
        if let Some(k) = s.kind {
            *p.kinds.entry(k.to_string()).or_default() += 1;
        }
        let r = p.runs.entry((s.day, repo, harness)).or_default();
        r.sessions += 1;
        if let Some(ok) = s.went_well {
            r.with_outcome += 1;
            r.went_well += ok as u64;
        }
        if let Some(x) = s.stepped {
            // Once, however many parts it was kept in. A chat app's says nothing of it: no hook heard the person there.
            if x.sessions > 0 && s.harness.is_some_and(hooked) {
                r.graded += 1;
                r.stepped_in += x.corrected + x.interrupts + x.mid_turn;
            }
            r.lookups += x.lookups;
            r.lookups_again += x.lookups_again;
        }
        if let Some(u) = s.usage {
            p.with_usage += 1;
            r.with_usage += 1;
            r.tool_calls = r.tool_calls.saturating_add(u.tool_calls);
            if let Some(e) = u.tool_errors {
                r.checked = r.checked.saturating_add(u.tool_calls);
                r.tool_errors = r.tool_errors.saturating_add(e);
            }
            for (t, x) in &u.tools {
                let e = p.tools.entry(t.clone()).or_default();
                e.calls = e.calls.saturating_add(x.calls);
                e.errors = e.errors.saturating_add(x.errors);
            }
        }
        for pr in s.prs {
            let name = crate::agent_sessions::pr_id(pr);
            let id = self.prs.id(&name);
            let e = p.prs.entry(name).or_insert(Seen {
                id,
                repo,
                harness,
                first: s.at,
                merged: None,
                closed: false,
                undone: None,
                rounds: None,
                ci: None,
                github: pr.host.is_none() && pr.number.is_some(),
                opened: false,
            });
            e.opened |= pr.how == "created";
            if s.at < e.first {
                (e.first, e.repo, e.harness) = (s.at, repo, harness);
            }
            for ev in &pr.events {
                match ev.kind.as_str() {
                    "merged" => {
                        e.merged = Some(e.merged.map_or(ev.at, |m| m.min(ev.at)));
                        e.rounds = e.rounds.or(ev.review_rounds);
                        e.ci = e.ci.or(ev.ci_first_push);
                    }
                    "closed" => e.closed = true,
                    "reverted" if e.undone.is_none() => e.undone = Some("reverted"),
                    "regression" if e.undone.is_none() => e.undone = Some("regression"),
                    _ => {}
                }
            }
        }
    }

    /// The answer but what the request itself says (`of`, `days`): the names, then each person, most sessions first.
    /// `named` words a kind of task's key as the team's advice map does.
    pub(crate) fn json(
        self,
        now: i64,
        first_day: i64,
        n_days: usize,
        named: &dyn Fn(&str) -> Value,
    ) -> Value {
        let stood = crate::session_prs::STANDING_DAYS * DAY_MICROS;
        let mut people: Vec<(String, Person)> = self.people.into_iter().collect();
        people.sort_by(|a, b| b.1.sessions.cmp(&a.1.sessions).then_with(|| a.0.cmp(&b.0)));
        let people: Vec<Value> = people
            .into_iter()
            .map(|(user, p)| {
                let used: Vec<Value> = p
                    .used
                    .iter()
                    .map(|((day, model, repo, harness, machine), u)| {
                        // To the millionth of a dollar: a sum of the table's prices is no finer.
                        let cost = (!u.unpriced).then(|| (u.cost * 1e6).round() / 1e6);
                        json!([day, model, repo, harness, u.tokens, cost, u.calls, machine])
                    })
                    .collect();
                let runs: Vec<Value> = p
                    .runs
                    .iter()
                    .map(|((day, repo, harness), r)| {
                        json!([day, repo, harness, r.sessions, r.with_outcome, r.went_well, r.graded,
                               r.stepped_in, r.lookups, r.lookups_again, r.tool_calls, r.checked, r.tool_errors, r.with_usage])
                    })
                    .collect();
                let mut tools: Vec<(&String, &ToolUse)> = p.tools.iter().collect();
                tools.sort_by(|a, b| b.1.calls.cmp(&a.1.calls).then_with(|| a.0.cmp(b.0)));
                let tools: Vec<Value> = tools
                    .into_iter()
                    .take(TOOLS)
                    .map(|(name, t)| json!({"name": name, "calls": t.calls, "errors": t.errors}))
                    .collect();
                let mut kinds: Vec<(&String, &u64)> = p.kinds.iter().collect();
                kinds.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
                let kinds: Vec<Value> = kinds
                    .into_iter()
                    .take(KINDS)
                    .map(|(k, n)| {
                        let mut v = named(k);
                        v["sessions"] = json!(n);
                        v
                    })
                    .collect();
                let prs: Vec<Value> = p
                    .prs
                    .iter()
                    .map(|(name, e)| {
                        let day = (e.first - first_day)
                            .div_euclid(DAY_MICROS)
                            .clamp(0, n_days as i64 - 1);
                        let state = e.undone.unwrap_or(match (e.merged, e.closed) {
                            (Some(_), _) => "merged",
                            (None, true) => "closed",
                            (None, false) => "open",
                        });
                        let mut v = json!({
                            "id": e.id, "day": day, "repo": e.repo, "harness": e.harness, "state": state,
                            "merged": e.merged.is_some(),
                            "hours": e.merged.map(|m| (m - e.first).max(0) as f64 / 3.6e9),
                            "standing": e.undone.is_none() && e.merged.is_some_and(|m| now - m >= stood),
                            "rounds": e.rounds, "ci_green": e.ci,
                        });
                        if e.github {
                            v["pr"] = json!(name);
                            v["opened"] = json!(e.opened);
                        }
                        v
                    })
                    .collect();
                json!({"user": user, "sessions": p.sessions, "with_usage": p.with_usage, "last_at": p.last,
                       "use": used, "runs": runs, "tools": tools, "kinds": kinds, "prs": prs})
            })
            .collect();
        json!({"models": self.models.list, "repos": self.repos.list, "harnesses": self.harnesses.list,
               "machines": self.machines.list,
               "people": people})
    }
}
