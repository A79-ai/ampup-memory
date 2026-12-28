//! What Claude Code's own OpenTelemetry says people used, in `/browse {op: "team_usage"}`'s answer: the sessions
//! nothing else gives the use of. The hooks count a session once it ends, and a machine's totals
//! ([`crate::local_usage`]) are sent every few hours by a client that has them on; a member who sends their Claude
//! Code's traces ([`crate::otel`]) has the plugin, or neither.
//!
//! Only what a member's own key sent counts as theirs ([`crate::otel::sent_by`]), read from the numbers kept of each
//! model and tool call ([`crate::otel_calls`]), never from what was said. A session the hooks recorded keeps its
//! repository, and its use where they counted it; one they recorded and the answer leaves out (discarded, a
//! program's, begun before the window) stays out. One they never saw is a session of no known repository, on the day
//! of its first call; what either used is on the day of each call. A machine's totals, added after, take the place of both.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use serde_json::{Value, json};

use crate::otel_calls::CallRow;
use crate::people::directory::user_id;
use crate::qa_log::Logged;
use crate::session_usage::ToolUse;
use crate::{Scope, Store};

/// The one agent whose telemetry is read: as the hooks name it.
const AGENT: &str = "claude-code";
const DAY_MICROS: i64 = 86_400_000_000;

/// One session the answer counts: a conversation is several where it was cut by task.
#[derive(Clone)]
struct Counted {
    at: i64,
    day: u32,
    repo: String,
    /// Its use is known without its traces.
    has_usage: bool,
}

/// The Claude Code conversations the answer counts, by person and their id, each with its sessions.
#[derive(Default)]
pub(crate) struct Known(HashMap<(String, String), Vec<Counted>>);

fn key(l: &Logged) -> Option<(String, String)> {
    let s = l.session.as_ref()?;
    let agent = s.harness.as_deref()?.split(':').next()?;
    (agent == AGENT).then_some(())?;
    Some((user_id(&l.asker), s.thread.as_deref()?.to_string()))
}

impl Known {
    /// One session, begun `at`, on its `day` of the window.
    pub(crate) fn counted(&mut self, l: &Logged, at: i64, day: u32, has_usage: bool) {
        if let Some(k) = key(l) {
            let repo = l.session.as_ref().and_then(|s| s.repo.as_deref());
            self.0.entry(k).or_default().push(Counted {
                at,
                day,
                repo: repo.map(str::trim).unwrap_or_default().to_string(),
                has_usage,
            });
        }
    }

    /// Roughly the heap bytes it holds.
    pub(crate) fn bytes(&self) -> usize {
        let one = std::mem::size_of::<((String, String), Vec<Counted>)>();
        self.0
            .iter()
            .map(|((u, t), s)| {
                one + u.capacity()
                    + t.capacity()
                    + s.iter()
                        .map(|c| std::mem::size_of::<Counted>() + c.repo.capacity())
                        .sum::<usize>()
            })
            .sum()
    }
}

/// One model's calls in a session.
struct Model {
    tokens: u64,
    /// In dollars. None once a call its sender put no price on is among them.
    cost: Option<f64>,
    calls: u64,
}

/// The calls of one session.
#[derive(Default)]
struct Used {
    /// By the day of the call (days since 1970, UTC) and the model.
    models: BTreeMap<(i64, String), Model>,
    tools: BTreeMap<String, ToolUse>,
    last: i64,
}

impl Used {
    fn add(&mut self, c: &CallRow) {
        self.last = self.last.max(c.started_at + c.duration_ms * 1000);
        if c.kind == "tool" {
            let t = self.tools.entry(c.name.to_string()).or_default();
            t.calls += 1;
            t.errors += c.error as u64;
            return;
        }
        // Input as sent holds the cached tokens too, as the hooks' and a machine's counts do.
        let tokens = (c.input_tokens.max(0) + c.output_tokens.max(0)) as u64;
        // One that failed, or was tried again, used none.
        if tokens == 0 {
            return;
        }
        let day = c.started_at.div_euclid(DAY_MICROS);
        let m = self
            .models
            .entry((day, c.name.to_string()))
            .or_insert(Model {
                tokens: 0,
                cost: Some(0.0),
                calls: 0,
            });
        m.tokens += tokens;
        m.cost = m.cost.filter(|_| c.cost > 0.0).map(|had| had + c.cost);
        m.calls += 1;
    }
}

/// The calls people's own keys sent of their Claude Code sessions, by person and session, oldest first: those of the
/// people `of` names.
async fn read(
    store: &Store,
    scope: &Scope,
    of: impl Fn(&str) -> bool,
) -> Result<BTreeMap<(String, String), Vec<CallRow>>> {
    let mut out: BTreeMap<(String, String), Vec<CallRow>> = BTreeMap::new();
    let Some(org) = scope.org_name() else {
        return Ok(out);
    };
    let held = store.directory().await?;
    let Some(keys) = held.dir.orgs.get(org).map(|o| &o.keys) else {
        return Ok(out);
    };
    let vis = store.visibility(scope, crate::MAIN).await?;
    let mut whose: HashMap<&str, &str> = HashMap::new();
    for (doc, versions) in vis.document_versions("otel/") {
        for id in versions {
            if let Some(acl) = vis.acls.get(id)
                && !vis.is_gone(id)
                && let Some(owner) = crate::otel::sent_by(org, keys, doc, acl)
                && of(owner)
            {
                whose.insert(id, owner);
            }
        }
    }
    if whose.is_empty() {
        return Ok(out);
    }
    let mut seen = HashSet::new();
    for c in store.otel_calls(scope, |e| whose.contains_key(e)).await? {
        let owner = whose[&*c.episode].to_string();
        // The same call read through two episodes is one call, of each person who sent it.
        if seen.insert((owner.clone(), c.call_id.clone())) {
            out.entry((owner, c.conversation.to_string()))
                .or_default()
                .push(c);
        }
    }
    Ok(out)
}

/// Adds to a `team_usage` answer what `of`'s people's telemetry says of the sessions `known` has no use for, and of
/// those it doesn't know.
pub(crate) async fn add_to(
    store: &Store,
    scope: &Scope,
    usage: &mut Value,
    known: &Known,
    of: impl Fn(&str) -> bool,
) -> Result<()> {
    let first = usage["first_day"]
        .as_str()
        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc().timestamp_micros());
    let (Some(first), Some(days)) = (first, usage["days"].as_i64()) else {
        return Ok(());
    };
    let sent = read(store, scope, of).await?;
    if sent.is_empty() {
        return Ok(());
    }
    let logged: HashSet<(String, String)> = crate::sessions::list(store, scope)
        .await?
        .iter()
        .filter_map(|l| key(l))
        .collect();
    for (whose, calls) in sent {
        let user = &whose.0;
        let sessions = match known.0.get(&whose) {
            Some(s) => s.clone(),
            // Left out of the answer, or logged since it was worked out: the next one says which.
            None if logged.contains(&whose) => continue,
            None => {
                let at = calls[0].started_at;
                let day = (at - first).div_euclid(DAY_MICROS);
                if !(0..days).contains(&day) {
                    continue;
                }
                let new = Counted {
                    at,
                    day: day as u32,
                    repo: String::new(),
                    has_usage: false,
                };
                add(usage, user, &new, true, &used(&calls));
                continue;
            }
        };
        // Each call is of the session it was made in: the last to begin before it.
        for (i, s) in sessions.iter().enumerate().filter(|(_, s)| !s.has_usage) {
            let after = sessions.iter().map(|o| o.at).filter(|at| *at > s.at).min();
            let first_of = sessions.iter().all(|o| o.at >= s.at);
            // Two begun at once: the first listed has them.
            if sessions[..i].iter().any(|o| o.at == s.at) {
                continue;
            }
            let its: Vec<&CallRow> = calls
                .iter()
                .filter(|c| first_of || c.started_at >= s.at)
                .filter(|c| after.is_none_or(|t| c.started_at < t))
                .collect();
            add(usage, user, s, false, &used(its));
        }
    }
    Ok(())
}

fn used<'a>(calls: impl IntoIterator<Item = &'a CallRow>) -> Used {
    let mut u = Used::default();
    calls.into_iter().for_each(|c| u.add(c));
    u
}

/// Adds `n` to a cell's count at `i`.
fn more(cell: &mut Value, i: usize, n: u64) {
    cell[i] = json!(cell[i].as_u64().unwrap_or_default().saturating_add(n));
}

/// Adds one session's use to its person's, and the session itself where it is `new` to the answer.
fn add(usage: &mut Value, user: &str, s: &Counted, new: bool, u: &Used) {
    // Its use is what makes it a session worth counting: an export of tool calls alone says nothing of it.
    if u.models.is_empty() {
        return;
    }
    let place = crate::local_usage::place;
    let (h, repo) = (
        place(usage, "harnesses", AGENT),
        place(usage, "repos", &s.repo),
    );
    // The window's days as `s.day` counts them, from the day the session began.
    let began = s.at.div_euclid(DAY_MICROS) - i64::from(s.day);
    let days = usage["days"].as_i64().unwrap_or_default();
    let models: Vec<(i64, usize, &Model)> = u
        .models
        .iter()
        .map(|((day, m), x)| (day - began, place(usage, "models", m), x))
        .filter(|(day, ..)| (0..days).contains(day))
        .collect();
    // As the answer already names them: a key's owner is held in lower case.
    let named = usage["people"]
        .as_array()
        .and_then(|all| {
            all.iter()
                .find_map(|x| x["user"].as_str().filter(|n| user_id(n) == user))
        })
        .unwrap_or(user)
        .to_string();
    let i = crate::local_usage::person(usage, &named);
    let row = &mut usage["people"][i];
    for (day, m, x) in models {
        let cost = x.cost.map(|c| (c * 1e6).round() / 1e6);
        let cells = row["use"].as_array_mut().expect("use is a list");
        cells.push(json!([day, m, repo, h, x.tokens, cost, x.calls]));
    }
    let at = json!([s.day, repo, h]);
    let runs = row["runs"].as_array_mut().expect("runs is a list");
    let run = match runs.iter().position(|r| (0..3).all(|k| r[k] == at[k])) {
        Some(k) => k,
        None => {
            runs.push(json!([s.day, repo, h, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
            runs.len() - 1
        }
    };
    let (calls, errors) = u
        .tools
        .values()
        .fold((0, 0), |(c, e), t| (c + t.calls, e + t.errors));
    for (k, n) in [
        (3, new as u64),
        (10, calls),
        (11, calls),
        (12, errors),
        (13, 1),
    ] {
        more(&mut runs[run], k, n);
    }
    row["with_usage"] = json!(row["with_usage"].as_u64().unwrap_or_default() + 1);
    if new {
        row["sessions"] = json!(row["sessions"].as_u64().unwrap_or_default() + 1);
        row["last_at"] = json!(row["last_at"].as_i64().unwrap_or_default().max(u.last));
    }
    let tools = row["tools"].as_array_mut().expect("tools is a list");
    for (name, t) in &u.tools {
        match tools.iter_mut().find(|x| x["name"] == json!(name)) {
            Some(x) => {
                x["calls"] = json!(x["calls"].as_u64().unwrap_or_default() + t.calls);
                x["errors"] = json!(x["errors"].as_u64().unwrap_or_default() + t.errors);
            }
            None => tools.push(json!({"name": name, "calls": t.calls, "errors": t.errors})),
        }
    }
    tools.sort_by_key(|t| std::cmp::Reverse(t["calls"].as_u64()));
    tools.truncate(crate::team_usage::TOOLS);
}
