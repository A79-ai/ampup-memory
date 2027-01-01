//! What a person's coding agents used, worked out on their own machine and sent as totals by day
//! (`POST /usage/local`): the agents their hooks don't record, the type of work, the skills loaded, and what each
//! agent's plan says is left. Taken only while the org's `local_usage` setting is on, from a member as themselves,
//! about themselves; kept in a table of its own ([`memstore_core::usage_days`]) and read only by `/browse
//! {op: "team_usage"}` ([`add_to`]).
//!
//! What may be sent is what [`Sent`] names, and a request saying anything else is refused whole: no prompt, path,
//! session or account has a field, and names are held to the characters a model, an agent, a skill or a repository
//! has. A machine names a repository only where the person's own sessions already did ([`Repos`]), and one they
//! didn't is kept as none.
//!
//! A machine's logs hold the work of everyone who signed in on it, so its client counts for a person only what was
//! used while they were signed in there, by a list of its own, and marks each such day ([`Day::split`]). A day not
//! marked is all the machine's; where two people sent one of the same machine and day, whose it was isn't known and it
//! is counted for neither ([`unknown`]).
//!
//! A machine that couldn't work them out says at which step instead ([`failed`]): that is logged and counted, and kept
//! nowhere.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use anyhow::{Result, anyhow};
use prometheus::IntCounterVec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::acl::norm_id;
use crate::session_usage::ModelUsage;
use crate::usage_days::UsageDay;
use crate::{Principal, Scope, Store};

/// The kinds of work a turn may be, as the client's parser sorts them (CodeBurn's).
const WORK: [&str; 14] = [
    "coding",
    "debugging",
    "feature",
    "refactoring",
    "testing",
    "exploration",
    "planning",
    "delegation",
    "git",
    "build/deploy",
    "conversation",
    "brainstorming",
    "general",
    "background",
];

/// The most days, and rows of a day, one request may hold.
const DAYS_MAX: usize = 62;
const ROWS_MAX: usize = 100;
/// The most machines one person sends from.
const MACHINES_MAX: usize = 20;
/// How long a machine's word on its plans stands (µs): one not used for this long says nothing of them now.
const PLANS_STAND: i64 = 14 * 86_400 * 1_000_000;
/// The most plans, and windows of one.
const PLANS_MAX: usize = 8;
const WINDOWS_MAX: usize = 4;
const COUNT_MAX: u64 = 1 << 40;
/// The longest repository name, and the most a machine is told of.
const REPO_LEN: usize = 100;
const REPOS_MAX: usize = 300;
/// The days kept: a year, which is the longest `team_usage` reads, and the days either side of it.
pub const KEPT_DAYS: i64 = 370;
/// The name a machine's plans are kept under, where a day's date is.
const PLANS: &str = "plans";

/// A request refused, and why. Its message is the caller's.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

fn refuse(why: impl Into<String>) -> anyhow::Error {
    anyhow!(Refused(why.into()))
}

/// A `POST /usage/local`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sent {
    machine: String,
    #[serde(default)]
    days: Vec<Day>,
    #[serde(default)]
    plans: Option<Vec<Plan>>,
}

/// One day (UTC) of a machine, whole: it replaces what was sent for that day before.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Day {
    #[serde(skip_serializing)]
    day: String,
    #[serde(default)]
    r#use: Vec<Use>,
    #[serde(default)]
    work: Vec<Work>,
    #[serde(default)]
    skills: Vec<Skill>,
    /// Only what was used while the person was signed in on that machine. None from a client from before, or of a day
    /// its list of who was doesn't cover: all the machine used.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    split: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Use {
    /// As the hooks name a session's (`claude-code`, `codex`).
    agent: String,
    model: String,
    /// The git repository it was in, by name, where it is one of [`Repos`]'s. None from a client from before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    /// The tokens as [`ModelUsage`] counts them: `input` leaves out what was read from or written to a cache.
    #[serde(default)]
    input: u64,
    #[serde(default)]
    cache_write: u64,
    #[serde(default)]
    cache_write_1h: u64,
    #[serde(default)]
    cache_read: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    calls: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Work {
    /// The agent it was in, as [`Use`] names one. None from a client from before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    kind: String,
    turns: u64,
    tokens: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Skill {
    /// The agent it was in, as [`Use`] names one. None from a client from before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    name: String,
    turns: u64,
}

/// An agent's plan, as the agent itself last wrote it down on that machine.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub agent: String,
    /// The plan's name (`Pro`, `Max 5x`), where the machine has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// Its limits, where the agent writes them down.
    #[serde(default)]
    pub windows: Vec<Window>,
    /// When the agent wrote it (µs).
    pub at: i64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    /// How long the limit runs: 300 is five hours, 10080 a week.
    pub minutes: u64,
    pub used_percent: f64,
    /// When it starts over (µs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

fn named(what: &str, v: &str, max: usize, more: &str) -> Result<()> {
    let ok = !v.is_empty()
        && v.len() <= max
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || more.contains(c));
    match ok {
        true => Ok(()),
        false => Err(refuse(format!("{what} isn't one"))),
    }
}

fn agent(v: &str) -> Result<()> {
    named("agent", v, 40, "-_")
}

fn counts(ns: &[u64]) -> Result<()> {
    match ns.iter().all(|n| *n <= COUNT_MAX) {
        true => Ok(()),
        false => Err(refuse("a count is out of range")),
    }
}

impl Day {
    fn check(&self, today: chrono::NaiveDate) -> Result<()> {
        let day = chrono::NaiveDate::parse_from_str(&self.day, "%Y-%m-%d")
            .ok()
            .filter(|d| d.format("%Y-%m-%d").to_string() == self.day)
            .ok_or_else(|| refuse("day is a date, YYYY-MM-DD"))?;
        // A machine's clock may be ahead of the server's by a time zone.
        let age = (today - day).num_days();
        if !(-1..=KEPT_DAYS).contains(&age) {
            return Err(refuse("day is one of the last year's"));
        }
        if [self.r#use.len(), self.work.len(), self.skills.len()]
            .iter()
            .any(|n| *n > ROWS_MAX)
        {
            return Err(refuse(format!("at most {ROWS_MAX} rows of a kind a day")));
        }
        for u in &self.r#use {
            agent(&u.agent)?;
            // No path and no account: an id's last part names the model, and twelve digits together are an account's.
            named("model", &u.model, 100, "-_.:@[]")?;
            let digits = u.model.split(|c: char| !c.is_ascii_digit());
            if digits.map(str::len).max() >= Some(12) {
                return Err(refuse("model isn't one"));
            }
            if let Some(r) = &u.repo {
                named("repo", r, REPO_LEN, "-_.")?;
            }
            counts(&[
                u.input,
                u.cache_write,
                u.cache_write_1h,
                u.cache_read,
                u.output,
                u.calls,
            ])?;
        }
        for w in &self.work {
            if !WORK.contains(&w.kind.as_str()) {
                return Err(refuse(format!("work's kind is one of {}", WORK.join(", "))));
            }
            w.agent.as_deref().map_or(Ok(()), agent)?;
            counts(&[w.turns, w.tokens])?;
        }
        for s in &self.skills {
            named("skill", &s.name, 80, "-_.:")?;
            s.agent.as_deref().map_or(Ok(()), agent)?;
            counts(&[s.turns])?;
        }
        Ok(())
    }
}

impl Plan {
    fn check(&self) -> Result<()> {
        agent(&self.agent)?;
        if let Some(p) = &self.plan {
            named("plan", p, 40, " -_.")?;
        }
        if self.windows.len() > WINDOWS_MAX {
            return Err(refuse(format!("at most {WINDOWS_MAX} windows a plan")));
        }
        for w in &self.windows {
            if w.minutes > 100_000 || !(0.0..=1000.0).contains(&w.used_percent) {
                return Err(refuse("a plan's window is out of range"));
            }
        }
        Ok(())
    }
}

/// The repositories each person's own sessions name, by when they last did: those a session of theirs still in the log,
/// and listed as theirs, says. The only ones their machine may name; one that is on no such session any more (forgotten,
/// past its retention) is shown on no use either ([`add_to`]).
pub struct Repos(HashMap<String, BTreeMap<String, i64>>);

impl Repos {
    pub async fn read(store: &Store, scope: &Scope) -> Result<Self> {
        let mut by: HashMap<String, BTreeMap<String, i64>> = HashMap::new();
        for l in crate::sessions::list(store, scope).await?.iter() {
            let Some(r) = l.session.as_ref().and_then(|s| s.repo.as_deref()) else {
                continue;
            };
            if crate::agent_sessions::shown(l, None) && named("repo", r, REPO_LEN, "-_.").is_ok() {
                let theirs = by.entry(norm_id(&l.asker)).or_default();
                let at = theirs.entry(r.to_string()).or_default();
                *at = l.asked_at.max(*at);
            }
        }
        Ok(Self(by))
    }

    fn holds(&self, person: &str, repo: &str) -> bool {
        self.0.get(person).is_some_and(|r| r.contains_key(repo))
    }

    /// `who`'s, the newest first, so those left out past the most are the longest unused: what their client is told
    /// before it reads anything (`{check: true}`). Never another person's.
    pub fn of(&self, who: &Principal) -> Vec<&str> {
        let theirs = self.0.get(&norm_id(who.user().trim()));
        let mut all: Vec<(&str, i64)> = theirs
            .into_iter()
            .flatten()
            .map(|(r, at)| (r.as_str(), *at))
            .collect();
        all.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        all.into_iter().take(REPOS_MAX).map(|(r, _)| r).collect()
    }
}

/// Keeps what `who`'s machine sent (`args`) in `scope`; how many days. Refused ([`Refused`]) where it says anything
/// a [`Sent`] doesn't hold.
pub async fn keep(store: &Store, scope: &Scope, who: &Principal, args: &Value) -> Result<usize> {
    let mut sent: Sent =
        serde_json::from_value(args.clone()).map_err(|e| refuse(format!("usage: {e}")))?;
    named("machine", &sent.machine, 64, "-")?;
    if sent.days.len() > DAYS_MAX {
        return Err(refuse(format!("at most {DAYS_MAX} days at once")));
    }
    let today = chrono::Utc::now().date_naive();
    let me = norm_id(who.user().trim());
    let names = |d: &Day| d.r#use.iter().any(|u| u.repo.is_some());
    let known = match sent.days.iter().any(names) {
        true => Some(Repos::read(store, scope).await?),
        false => None,
    };
    let mut rows = vec![];
    let mut seen = BTreeSet::new();
    for d in &mut sent.days {
        d.check(today)?;
        for u in &mut d.r#use {
            u.repo = (u.repo.take()).filter(|r| known.as_ref().is_some_and(|k| k.holds(&me, r)));
        }
        let d = &*d;
        if !seen.insert(d.day.as_str()) {
            return Err(refuse("each day once"));
        }
        rows.push((d.day.clone(), serde_json::to_string(d)?));
    }
    let days = rows.len();
    if let Some(plans) = &sent.plans {
        if plans.len() > PLANS_MAX {
            return Err(refuse(format!("at most {PLANS_MAX} plans")));
        }
        for p in plans {
            p.check()?;
        }
        rows.push((PLANS.into(), serde_json::to_string(plans)?));
    }
    let org = scope.org_name().unwrap_or(crate::DEFAULT_ORG);
    let made = since(&store.directory().await?.dir, org);
    let held = store.usage_days(scope, made).await?;
    let machines: BTreeSet<&str> = held
        .iter()
        .filter(|r| r.person == me)
        .map(|r| r.machine.as_str())
        .collect();
    if machines.len() >= MACHINES_MAX && !machines.contains(sent.machine.as_str()) {
        return Err(refuse(format!("at most {MACHINES_MAX} machines a person")));
    }
    // An older client beside a newer one (another agent's copy of the plugin) doesn't put back what isn't theirs.
    let split: BTreeSet<&str> = held
        .iter()
        .filter(|r| r.person == me && r.machine == sent.machine && is_split(&r.body))
        .map(|r| r.day.as_str())
        .collect();
    rows.retain(|(day, body)| is_split(body) || !split.contains(day.as_str()));
    store
        .put_usage_days(scope, who.user(), &sent.machine, &rows)
        .await?;
    // Forgotten while it was being written: the forget's last sweep may have run before the write landed. A forget
    // takes the person out of the org before it deletes anything, so that is what is looked for; someone forgotten
    // once and a member again keeps theirs.
    let dir = crate::people::directory::Directory::fresh(store).await?;
    if let Some(org) = scope.org_name()
        && dir.orgs.get(org).is_none_or(|o| o.removed(&me))
    {
        store.forget_usage_days(&scope.namespace(), &me).await?;
    }
    Ok(days)
}

fn is_split(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|v| v["split"] == true)
}

/// Takes out of `rows` the days nobody knows whose they are: those a machine sent as all it used, where another person's
/// use of that day came from it too. What is taken out, by person and day.
fn unknown(rows: &mut Vec<UsageDay>) -> BTreeSet<(String, String)> {
    let mut by: HashMap<(&str, &str), Vec<(usize, bool)>> = HashMap::new();
    for (i, r) in rows.iter().enumerate().filter(|(_, r)| r.day != PLANS) {
        let v: Value = serde_json::from_str(&r.body).unwrap_or_default();
        let any = |k: &str| v[k].as_array().is_some_and(|u| !u.is_empty());
        if ["use", "work", "skills"].into_iter().any(any) {
            by.entry((&r.machine, &r.day))
                .or_default()
                .push((i, v["split"] == true));
        }
    }
    // The newest row of each person's alone is here, so more than one is more than one person's.
    let out: BTreeSet<usize> = (by.values().filter(|all| all.len() > 1))
        .flat_map(|all| all.iter().filter(|(_, split)| !split).map(|(i, _)| *i))
        .collect();
    let mut i = 0;
    let mut taken = BTreeSet::new();
    rows.retain(|r| {
        let keep = !out.contains(&i);
        i += 1;
        if !keep {
            taken.insert((r.person.clone(), r.day.clone()));
        }
        keep
    });
    taken
}

/// The agents whose use every client that sends totals counts.
const COUNTED: [&str; 2] = ["claude-code", "codex"];
/// How far back [`quiet`] looks for use a machine never sent.
const QUIET_DAYS: u64 = 7;

/// Warns in the log of each person whose sessions used models on a day of the last week that no machine of theirs has
/// sent totals since; how many. Their page then shows only what the hooks saw. For the nightly window: one line a
/// person a night. Today and yesterday don't count yet, as totals are sent at a session's start.
pub async fn quiet(store: &Store, scope: &Scope) -> Result<usize> {
    let Some(org) = scope.org_name() else {
        return Ok(0);
    };
    let directory = store.directory().await?;
    if matches!(scope, Scope::Team(_)) || !directory.dir.takes_local_usage(org) {
        return Ok(0);
    }
    let date = |at: i64| {
        chrono::DateTime::from_timestamp_micros(at)
            .unwrap_or_default()
            .date_naive()
    };
    let today = chrono::Utc::now().date_naive();
    let (first, last) = (
        today - chrono::Days::new(QUIET_DAYS),
        today - chrono::Days::new(2),
    );
    // The days each person's own sessions used models on.
    let mut used: BTreeMap<String, BTreeSet<chrono::NaiveDate>> = BTreeMap::new();
    for l in crate::sessions::list(store, scope).await?.iter() {
        let counted = COUNTED
            .iter()
            .any(|a| crate::agent_sessions::shown(l, Some(a)));
        if !counted || crate::sessions::automated(l) || crate::sessions::backfilled(l) {
            continue;
        }
        let Some(u) = l.session.as_ref().and_then(|s| s.usage.as_ref()) else {
            continue;
        };
        let days = u.by_day(date(l.asked_at)).into_keys().map(|(d, _)| d);
        used.entry(norm_id(&l.asker))
            .or_default()
            .extend(days.filter(|d| (first..=last).contains(d)));
    }
    let mut heard: HashMap<String, i64> = HashMap::new();
    for r in store.usage_days(scope, since(&directory.dir, org)).await? {
        let at = heard.entry(r.person).or_default();
        *at = r.at.max(*at);
    }
    let mut n = 0;
    for (person, days) in used {
        let sent = heard.get(&person).map(|at| date(*at));
        let missing = days.iter().filter(|d| sent.is_none_or(|s| **d > s)).count();
        let gone = (directory.dir.orgs.get(org)).is_none_or(|o| o.removed(&person));
        let Some(newest) = days.last().filter(|_| missing > 0 && !gone) else {
            continue;
        };
        let sent = sent.map_or("never".into(), |d| d.to_string());
        eprintln!(
            "warning: usage totals missing: user={person} last_sent={sent} days_missing={missing} latest_missing={newest}"
        );
        n += 1;
    }
    Ok(n)
}

/// Machines that couldn't work out their person's totals, by the step that failed and their system. Served as
/// `memstore_usage_local_failures_total`.
pub static FAILURES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        prometheus::Opts::new(
            "memstore_usage_local_failures_total",
            "Times a person's machine couldn't work out the totals of what their coding agents used, by the step that failed and the machine's system",
        ),
        &["why", "os"],
    )
    .unwrap()
});

/// The steps that may fail, as the client names them (`Failed`, crates/memstore-client/src/usage.rs).
const STEPS: [&str; 10] = [
    "no_node",
    "node_download",
    "node_refused",
    "node_unpack",
    "node_start",
    "memory",
    "killed",
    "time",
    "crash",
    "output",
];

/// A `POST /usage/local` that says why a machine sent none.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotSent {
    failed: String,
    /// The client's version (`v0.1.80`).
    client: String,
    os: String,
}

/// Logs and counts that `who`'s machine couldn't work out its totals (`args`).
pub fn failed(who: &Principal, args: &Value) -> Result<()> {
    let n: NotSent =
        serde_json::from_value(args.clone()).map_err(|e| refuse(format!("usage: {e}")))?;
    let why = (STEPS.iter().find(|s| **s == n.failed)).ok_or_else(|| refuse("failed isn't one"))?;
    named("client", &n.client, 60, "-_.")?;
    let os = match n.os.as_str() {
        "macos" => "macos",
        "linux" => "linux",
        "windows" => "windows",
        _ => "other",
    };
    FAILURES.with_label_values(&[why, os]).inc();
    let user = norm_id(who.user().trim());
    eprintln!(
        "warning: usage totals not worked out: user={user} why={why} client={} os={os}",
        n.client
    );
    Ok(())
}

/// Warns in the log that a machine's send was refused, once a day for each person and reason: a client asks again at
/// each session's start.
pub fn log_refused(org: &str, who: &Principal, why: &str) {
    static LOGGED: std::sync::Mutex<BTreeMap<(String, String, String), i64>> =
        std::sync::Mutex::new(BTreeMap::new());
    // Past a colon it may quote what was sent; `usage: ` is a body that isn't a send's.
    let why = match why.split(':').next().unwrap_or_default() {
        "usage" => "not the fields a send has",
        w => w,
    };
    let user = norm_id(who.user().trim());
    let now = crate::now_micros();
    let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    logged.retain(|_, at| now - *at < 86_400 * 1_000_000);
    let key = (org.to_string(), user.clone(), why.to_string());
    if let std::collections::btree_map::Entry::Vacant(e) = logged.entry(key) {
        eprintln!("warning: usage totals refused: user={user} why={why:?}");
        e.insert(now);
    }
}

/// Since when (µs) what `org`'s machines sent is its own: its making, or the last time its memory was cleared.
pub(crate) fn since(dir: &crate::people::directory::Directory, org: &str) -> i64 {
    dir.orgs.get(org).map_or(0, |o| o.since())
}

/// Drops what is no longer read: days past [`KEPT_DAYS`], what was sent before the org was made or cleared, and those a
/// later send replaced. For the nightly window.
pub async fn prune(store: &Store, scope: &Scope) -> Result<usize> {
    let oldest = chrono::Utc::now().date_naive() - chrono::Days::new(KEPT_DAYS as u64);
    let org = scope.org_name().unwrap_or(crate::DEFAULT_ORG);
    let made = since(&store.directory().await?.dir, org);
    store
        .prune_usage_days(
            &scope.namespace(),
            &oldest.to_string(),
            made.max(crate::now_micros() - KEPT_DAYS * 86_400 * 1_000_000),
            500,
        )
        .await
}

/// One person's, over the window.
#[derive(Default)]
struct Person {
    /// By day, agent, machine, model and repository (empty: none named).
    used: BTreeMap<(u32, String, String, String, String), ModelUsage>,
    /// By day, the agent (none: not said) and the kind or the name.
    work: BTreeMap<(u32, Option<String>, String), (u64, u64)>,
    skills: BTreeMap<(u32, Option<String>, String), u64>,
    plans: BTreeMap<String, Plan>,
    sent: i64,
    /// The days their machines' totals cover, as positions in the window: from the first one sent (0 where that is
    /// before the window) to the last send's.
    covers: Option<(u32, u32)>,
    /// Of those, the days nobody knows whose the totals are ([`unknown`]).
    not: BTreeSet<u32>,
}

impl Person {
    fn covered(&self, day: u64) -> bool {
        let within = |(a, b): (u32, u32)| (a as u64..=b as u64).contains(&day);
        self.covers.is_some_and(within) && !self.not.contains(&(day as u32))
    }
}

fn read(rows: Vec<UsageDay>, first: chrono::NaiveDate, days: u32) -> HashMap<String, Person> {
    let mut out: HashMap<String, Person> = HashMap::new();
    let now = crate::now_micros();
    for r in rows {
        if r.day == PLANS {
            if now - r.at > PLANS_STAND {
                continue;
            }
            let p = out.entry(r.person).or_default();
            for plan in serde_json::from_str::<Vec<Plan>>(&r.body).unwrap_or_default() {
                // One plan on two machines is one plan: as the machine that saw it last says.
                match p.plans.get(&plan.agent) {
                    Some(seen) if seen.at > plan.at => {}
                    _ => {
                        p.plans.insert(plan.agent.clone(), plan);
                    }
                }
            }
            continue;
        }
        let Ok(date) = chrono::NaiveDate::parse_from_str(&r.day, "%Y-%m-%d") else {
            continue;
        };
        let at = |d: chrono::NaiveDate| (d - first).num_days();
        // A send says what each day before it held, those with nothing among them.
        if let Some(sent) = chrono::DateTime::from_timestamp_micros(r.at)
            && at(sent.date_naive()) >= 0
        {
            let (from, to) = (at(date).max(0) as u32, at(sent.date_naive()) as u32);
            let p = out.entry(r.person.clone()).or_default();
            p.covers = Some(match p.covers {
                Some((a, b)) => (a.min(from), b.max(to)),
                None => (from, to),
            });
        }
        let Some(day) = u32::try_from(at(date)).ok().filter(|d| *d < days) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&r.body) else {
            continue;
        };
        let p = out.entry(r.person.clone()).or_default();
        p.sent = p.sent.max(r.at);
        let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
        for u in list("use") {
            if let Ok(u) = serde_json::from_value::<Use>(u) {
                let repo = u.repo.unwrap_or_default();
                let at = (day, u.agent, r.machine.clone(), u.model, repo);
                let e = p.used.entry(at).or_default();
                let n = ModelUsage {
                    input: u.input,
                    cache_write: u.cache_write,
                    cache_write_1h: u.cache_write_1h,
                    cache_read: u.cache_read,
                    output: u.output,
                    calls: u.calls,
                };
                e.add(&n);
            }
        }
        for w in list("work") {
            if let Ok(w) = serde_json::from_value::<Work>(w) {
                let e = p.work.entry((day, w.agent, w.kind)).or_default();
                e.0 = e.0.saturating_add(w.turns);
                e.1 = e.1.saturating_add(w.tokens);
            }
        }
        for s in list("skills") {
            if let Ok(s) = serde_json::from_value::<Skill>(s) {
                let e = p.skills.entry((day, s.agent, s.name)).or_default();
                *e = e.saturating_add(s.turns);
            }
        }
    }
    out
}

/// The position of `name` in `usage[list]`, added at its end where it isn't there.
pub(crate) fn place(usage: &mut Value, list: &str, name: &str) -> usize {
    let Some(names) = usage[list].as_array_mut() else {
        return 0;
    };
    if let Some(i) = names.iter().position(|n| n == name) {
        return i;
    }
    names.push(json!(name));
    names.len() - 1
}

/// The position of `user` among the answer's people, added with no session where they have none in the window.
pub(crate) fn person(usage: &mut Value, user: &str) -> usize {
    let all = usage["people"].as_array_mut().expect("people is a list");
    if let Some(i) = all.iter().position(|x| x["user"] == json!(user)) {
        return i;
    }
    all.push(
        json!({"user": user, "sessions": 0, "with_usage": 0, "last_at": 0,
                    "use": [], "runs": [], "tools": [], "kinds": [], "prs": []}),
    );
    all.len() - 1
}

/// The machine a session's cell says it was on; empty where it doesn't.
fn named_machine<'a>(machines: &'a [Value], cell: &Value) -> &'a str {
    (cell[7].as_u64())
        .and_then(|i| machines.get(i as usize)?.as_str())
        .unwrap_or_default()
}

/// Takes out of a `team_usage` answer which machine each cell was on: only [`add_to`] reads it.
pub(crate) fn unsaid(usage: &mut Value) {
    if let Some(all) = usage.as_object_mut() {
        all.remove("machines");
    }
    for p in usage["people"].as_array_mut().into_iter().flatten() {
        for c in p["use"].as_array_mut().into_iter().flatten() {
            if let Some(c) = c.as_array_mut() {
                c.truncate(7);
            }
        }
    }
}

/// The tokens sessions said, by model and repository, as positions.
type Said = BTreeMap<(u64, u64), u64>;

/// One row of what a person's machines counted of an agent.
struct Counted<'a> {
    day: u32,
    model: &'a String,
    /// Empty where the machine named none.
    repo: &'a str,
    used: &'a ModelUsage,
}

/// The `use` cells of one agent's use as a person's machines counted it (`used`), in place of what their sessions said
/// of the same days (`said`: tokens by model and repository, as positions).
///
/// A machine counts every call its agents logged, on its day, and says the repository where it knows one (a client
/// from before never does); a session says one, but an older client's is counted whole on the day it began. So the days
/// and the totals are the machine's, and so is a repository it named. Of what it named none for, the tokens sessions
/// tied to a repository beyond what the machine did stay with it, spread over the days as that use is. The rest names
/// none.
fn counted_cells(usage: &mut Value, agent: &str, used: &[Counted], said: &Said) -> Vec<Value> {
    let h = place(usage, "harnesses", agent);
    let none = place(usage, "repos", "") as u64;
    let rows: Vec<(u64, u64, &Counted)> = used
        .iter()
        .map(|u| {
            let m = place(usage, "models", u.model) as u64;
            (m, place(usage, "repos", u.repo) as u64, u)
        })
        .collect();
    // What the machine named, and by model what it named none for.
    let mut named: BTreeMap<(u64, u64), u64> = BTreeMap::new();
    for (m, r, u) in &rows {
        *named.entry((*m, *r)).or_default() += u.used.tokens();
    }
    let mut cells = vec![];
    for (m, r, u) in rows {
        let mut parts: Vec<(u64, f64)> = vec![];
        if r == none {
            let left =
                |repo: &u64, t: &u64| t.saturating_sub(*named.get(&(m, *repo)).unwrap_or(&0));
            let tied: Vec<(u64, u64)> = said
                .iter()
                .filter(|((x, repo), _)| *x == m && *repo != none)
                .map(|((_, repo), t)| (*repo, left(repo, t)))
                .collect();
            let of = named[&(m, none)]
                .max(tied.iter().map(|(_, t)| t).sum())
                .max(1) as f64;
            parts.extend(tied.iter().map(|(r, t)| (*r, *t as f64 / of)));
        }
        parts.push((r, 1.0 - parts.iter().map(|(_, share)| share).sum::<f64>()));
        let cost = crate::pricing::model_cost(u.model, u.used);
        // Whole numbers that add up to what was used: what rounding down leaves goes to the largest part.
        let most = (0..parts.len())
            .max_by(|a, b| parts[*a].1.total_cmp(&parts[*b].1))
            .unwrap_or_default();
        let split = |n: u64| -> Vec<u64> {
            let mut all: Vec<u64> = (parts.iter())
                .map(|(_, share)| (n as f64 * share) as u64)
                .collect();
            all[most] += n.saturating_sub(all.iter().sum());
            all
        };
        let (tokens, calls) = (split(u.used.tokens()), split(u.used.calls));
        for (i, (repo, share)) in parts.iter().enumerate() {
            let (tokens, calls) = (tokens[i], calls[i]);
            if tokens > 0 {
                let cost = cost.map(|c| (c * share * 1e6).round() / 1e6);
                cells.push(json!([u.day, m, repo, h, tokens, cost, calls]));
            }
        }
    }
    cells
}

/// Adds what machines sent to a `team_usage` answer ([`crate::team_usage`]): that of the
/// people the answer is of (`of`, by their id).
///
/// - Use (`use` cells), by [`counted_cells`]. A machine's totals of an agent and a day, and what sessions on that same
///   machine said of them, each hold only calls that were made, so the larger is the nearer and stands for both; what
///   ran on another machine is added to it. Sessions that don't say their machine (an older client's, and those only
///   telemetry knows) give way to the person's totals over all the days a send covers, unless they said more. The
///   sessions of those days count as ones whose use is known (`with_usage`).
/// - `work`: `[day, kind, turns, tokens, harness]`; `skills`: `[day, name, turns, harness]`, the agent they were in
///   by its position, null where their client didn't say; `plans`; `local_at`, when their machine last sent. Someone with no session in the window is added with none.
pub fn add_to(usage: &mut Value, rows: Vec<UsageDay>, repos: &Repos, of: impl Fn(&str) -> bool) {
    let Some(first) = usage["first_day"]
        .as_str()
        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
    else {
        return;
    };
    let days = usage["days"].as_u64().unwrap_or_default() as u32;
    // Before it is narrowed to who is read: another's totals say whose a day isn't.
    let mut rows = rows;
    let not = unknown(&mut rows);
    rows.retain(|r| of(&r.person));
    let mut by_person = read(rows, first, days);
    for (person, day) in not {
        let day =
            chrono::NaiveDate::parse_from_str(&day, "%Y-%m-%d").map(|d| (d - first).num_days());
        if let Some(p) = by_person.get_mut(&person)
            && let Ok(Ok(day)) = day.map(u32::try_from)
            // Another machine's totals of that day still stand for what sessions on no known one said.
            && !p.used.keys().any(|k| k.0 == day)
        {
            p.not.insert(day);
        }
    }
    let mut people: Vec<(String, Person)> = by_person.into_iter().collect();
    people.sort_by(|a, b| a.0.cmp(&b.0));
    for (user, mut p) in people {
        // A repository no session of theirs names any more is none, whatever was sent when one did.
        for ((day, agent, machine, model, repo), n) in std::mem::take(&mut p.used) {
            let repo = Some(repo)
                .filter(|r| repos.holds(&user, r))
                .unwrap_or_default();
            let e = (p.used.entry((day, agent, machine, model, repo))).or_default();
            e.add(&n);
        }
        let known = usage["people"]
            .as_array()
            .and_then(|all| all.iter().position(|x| x["user"] == json!(user)));
        let mut by_agent: BTreeMap<&String, BTreeMap<(u64, &str), Vec<Counted>>> = BTreeMap::new();
        for ((day, agent, machine, model, repo), used) in &p.used {
            let of = by_agent.entry(agent).or_default();
            of.entry((*day as u64, machine)).or_default().push(Counted {
                day: *day,
                model,
                repo,
                used,
            });
        }
        let machines = usage["machines"].as_array().cloned().unwrap_or_default();
        let mut cells = vec![];
        // The sessions' cells that give way: by agent, as its position, the days on each machine.
        let mut replaced: BTreeMap<u64, BTreeSet<(u64, &str)>> = BTreeMap::new();
        for (agent, mut counted) in by_agent {
            let h = place(usage, "harnesses", agent) as u64;
            // What the sessions said, by day and machine (empty: not said), and of it by model and repository.
            let mut said: BTreeMap<(u64, &str), Said> = BTreeMap::new();
            let theirs = known.and_then(|i| usage["people"][i]["use"].as_array());
            for c in theirs.into_iter().flatten() {
                let n = |i: usize| c[i].as_u64().unwrap_or_default();
                if n(3) == h {
                    let machine = named_machine(&machines, c);
                    let of = said.entry((n(0), machine)).or_default();
                    *of.entry((n(1), n(2))).or_default() += n(4);
                }
            }
            let sum = |of: &Said| of.values().sum::<u64>();
            let told = |k: &(u64, &str)| said.get(k).map_or(0, sum);
            // The larger of the two, where both say.
            counted.retain(|k, all| all.iter().map(|u| u.used.tokens()).sum::<u64>() >= told(k));
            if counted.is_empty() {
                continue;
            }
            let mut gives_way: BTreeSet<(u64, &str)> = counted.keys().copied().collect();
            let on_known: u64 = (said.iter())
                .filter(|(k, _)| !k.1.is_empty() && p.covered(k.0) && !gives_way.contains(*k))
                .map(|(_, of)| sum(of))
                .sum::<u64>()
                + (counted.values().flatten())
                    .map(|u| u.used.tokens())
                    .sum::<u64>();
            let all_said: u64 = (said.iter().filter(|(k, _)| p.covered(k.0)))
                .map(|(_, of)| sum(of))
                .sum();
            if on_known < all_said {
                continue;
            }
            gives_way
                .extend((said.keys().copied()).filter(|(day, m)| m.is_empty() && p.covered(*day)));
            // Each machine's repositories are its own sessions' where all of them say which machine they were on.
            let apart = !gives_way.iter().any(|(_, m)| m.is_empty());
            let of = |m: &str| if apart { m.to_string() } else { String::new() };
            let mut on: BTreeMap<String, (Vec<Counted>, Said)> = BTreeMap::new();
            for (k, of_k) in gives_way.iter().filter_map(|k| Some((k, said.get(k)?))) {
                for (repo, n) in of_k {
                    *on.entry(of(k.1)).or_default().1.entry(*repo).or_default() += n;
                }
            }
            for ((_, m), all) in counted {
                on.entry(of(m)).or_default().0.extend(all);
            }
            for (used, tied) in on.values() {
                cells.extend(counted_cells(usage, agent, used, tied));
            }
            replaced.insert(h, gives_way);
        }
        let sent = !(p.work.is_empty() && p.skills.is_empty() && p.plans.is_empty());
        if known.is_none() && cells.is_empty() && !sent {
            continue;
        }
        let mut at = |a: &Option<String>| a.as_ref().map(|a| place(usage, "harnesses", a));
        let work: Vec<Value> = (p.work.iter())
            .map(|((d, a, k), (turns, tokens))| json!([d, k, turns, tokens, at(a)]))
            .collect();
        let skills: Vec<Value> = (p.skills.iter())
            .map(|((d, a, s), turns)| json!([d, s, turns, at(a)]))
            .collect();
        let i = person(usage, &user);
        let row = &mut usage["people"][i];
        if let Some(all) = row["use"].as_array_mut() {
            all.retain(|c| {
                let day = c[0].as_u64().unwrap_or_default();
                let of = c[3].as_u64().and_then(|h| replaced.get(&h));
                of.is_none_or(|r| !r.contains(&(day, named_machine(&machines, c))))
            });
            all.extend(cells);
        }
        let mut with_usage = 0;
        for r in row["runs"].as_array_mut().into_iter().flatten() {
            let of = |h: u64| replaced.contains_key(&h);
            if r[2].as_u64().is_some_and(of) && r[0].as_u64().is_some_and(|d| p.covered(d)) {
                r[13] = r[3].clone();
            }
            with_usage += r[13].as_u64().unwrap_or_default();
        }
        row["with_usage"] = json!(with_usage);
        row["work"] = json!(work);
        row["skills"] = json!(skills);
        row["plans"] = p.plans.values().map(|p| json!(p)).collect();
        row["local_at"] = json!(p.sent);
    }
}
