//! The nightly maintenance window: the only time `serve` rewrites storage, but for the directory, which is also
//! compacted during the day once it holds too many files (`compaction::watch_directory`), and a scope's tables that
//! no read's state is made from (`compaction::watch_scopes`).
//!
//! A rewrite (a compaction of a table, `compaction`) reads a whole table and writes it again. Run on
//! a timer at any hour, they landed in the working day (one org's summaries: 428 MB rewritten at 13:45 Pacific), and
//! right after a start every scope's ran at once, and object storage answered the burst with 429s. So every rewrite
//! runs in one announced window a night, `AMPUP_MEMORY_MAINTAIN_WINDOW` (default `02:00-06:00 America/Los_Angeles`;
//! `<HH:MM>-<HH:MM> [<IANA zone>]`, the zone America/Los_Angeles when not given; a window may cross midnight):
//!
//! - on the writer lease's holder only, through its fenced store (a server that lost the lease commits nothing);
//! - one scope at a time, a pause of 2 s between two, until the window closes. Then nothing more starts, and a scope
//!   not reached is logged as skipped and waits for the next night;
//! - least recently maintained first: when the window last finished with a scope is a property of its episodes
//!   table ([`crate::offboard::MAINTAINED_AT_PROP`]), so a scope the night didn't reach goes first the next night,
//!   whatever restarts came between, and a scope finished earlier in the night isn't done twice;
//! - a throttled catalog or store (429, 503) is backed off, not counted a failure: the scope goes to the back of
//!   the night's queue, tried again after a longer pause (up to [`THROTTLE_TRIES`] times), and if it is still
//!   refused it goes first the next night.
//!
//! The system tables (the ledger, the directory, the audit log, ...) come first, by the default cell. Then the purges of
//! teams that stopped partway are finished ([`crate::team_purge::retry`]). Then, in each scope, in this order:
//!
//! 1. the dream step ([`dream_step`], `crate::dream`, on the scopes `AMPUP_MEMORY_DREAM_ON` names): a pass over the
//!    scope's memory before it is rewritten. It never holds back what follows: a failure, or a pass past its budget
//!    ([`DREAM_BUDGET`], and never past the night's), is logged and the rewrite and the sweep
//!    run anyway; no model call starts past 85% of it, so what the pass did by then is committed (and a pass commits
//!    in batches as it goes, so one cut off keeps what it committed before). A pass cut off, or one that left work,
//!    doesn't end the night's dreaming: once the window has closed, the dream's hourly look goes on with it until
//!    nothing is left or the scope's day of calls is spent (`AMPUP_MEMORY_DREAM_CALLS_PER_DAY`). Deletion never
//!    waits on it either: forget and retract take effect on request, not here. Then the skills' dream
//!    (`crate::skill_dream`, in every org that doesn't turn its `skill_review` setting off, whether or not the facts'
//!    dream is on): each skill with new evidence revised from the sessions that used it, within
//!    10 minutes, logged and never in the way of what follows either;
//! 2. the rewrites: the scope's tables listed once, and each past its threshold compacted (`compaction`), what
//!    cites episodes first and the episodes last; the files a rewrite replaced are deleted as it lands, and what an
//!    interrupted one left is finished. Where the scope's org turned on the scheduled purge (`Settings::purge`),
//!    what its sources deleted and what aged past its retention, hidden for longer than `AMPUP_MEMORY_PURGE_GRACE`
//!    (default `7d`), is left out of the same rewrites ([`crate::offboard::Erasure`], as `memstore org purge`
//!    deletes it), a table with rows to delete rewritten whether or not a compaction is due, and the org's audit
//!    says how much went. A rewrite of the facts or the episodes makes every file new to the scope's
//!    search indexes, which trust only the files they cover: they are brought up to date then and there
//!    (`"reindex"`, one index update at a time on a server, reusing the vectors they hold), not left to scan the
//!    whole table until the day's refresh. Then the indexes are tidied for the night (`"index_tidy"`,
//!    `search::tidy_night`): the deltas the day's updates left beside each index merged into it, which an update
//!    leaves alone (merging it every few updates rewrote one org's whole vector index, 1.2 GB, for a dozen rows),
//!    their files compacted once there are too many, and rows written twice dropped;
//! 3. the sweep: every table's snapshots past the newest [`crate::MAINTAIN_KEEP`] expired, and the manifest lists
//!    and metadata files only they named deleted;
//! 4. the count of the files nothing names ([`crate::offboard::unnamed`]), those older than 7 days by kind. A table
//!    it can't read whole isn't counted. It starts from the tables as the sweep loaded them, and asks the catalog
//!    again only for one that seems to have such files, 2 s apart. Its line says how many of them the delete would take,
//!    on or off, and how many it would leave in tables with too many. With `AMPUP_MEMORY_DELETE_UNNAMED_FILES` on, what
//!    it counted is then deleted (`"unnamed_deleted"`), unless the catalog fails [`Store::check_rewrites`], tried once a
//!    night and only if there is something to delete;
//! 5. the count of the stored texts against the records ([`crate::offboard::texts`]), both ways: texts older than 7 days
//!    that no record names, and current records whose text isn't there (`"lost"`, with an `ALERT` line of its own).
//!    Nothing is repaired or deleted. A scope where nothing changed has no turn, so it isn't counted that night: the
//!    night's last line says how many were counted and how many not (`"texts_scopes"`).
//!
//! Each scope's turn logs one line, counts only: `maintenance: {"night":...,"scope":...,"result":"done",
//! "dream":{...},"rewrites":{"facts":{"result":"ok","data_files_before":...,"data_files_after":...,"rows":...},
//! "episodes":{"result":"not_due","data_files":12},...},"reindex":{...},"index_tidy":{...},"sweep":{"tables":13,
//! "snapshots_before":...,"snapshots_after":...},"unnamed":{"tables":13,"files":{"manifest":2},"bytes":...,
//! "younger":0,"over_a_quarter":0,"would_delete":{"files":2,"bytes":...,"tables":{"ledger":{"files":2,"bytes":...}}},
//! "left_over_a_quarter":{"files":0,"bytes":0,"tables":[]},...},"duration_ms":...}`, a scope the night didn't reach
//! `{"result":"skipped_for_budget"}`, and the night one more (`maintenance night: {...}`). The day's maintenance round
//! (`AMPUP_MEMORY_MAINTAIN_SECS`) still expires snapshots of busy tables, which every write needs, and keeps the
//! ledger's metrics; it rewrites nothing.
//!
//! `AMPUP_MEMORY_MAINTAIN_WINDOW=always` keeps the window open: a pass every round, each one a "night" (to watch it
//! work); `off` rewrites nothing on a timer (`memstore compact-ledger` still does by hand).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::{DateTime, Days, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use futures::FutureExt;
use iceberg::table::Table;
use serde_json::{Value, json};

use super::{ScopeWalk, State, cell, compaction};
use crate::offboard::unnamed::Leftover;
use crate::{Scope, Store};

/// The window when `AMPUP_MEMORY_MAINTAIN_WINDOW` is not set.
pub const DEFAULT_WINDOW: &str = "02:00-06:00 America/Los_Angeles";
/// The zone of a window that names none.
const DEFAULT_ZONE: Tz = chrono_tz::America::Los_Angeles;
/// A throttled scope is tried this many times in a night, the pause doubling each time.
pub const THROTTLE_TRIES: u32 = 3;
/// The pause between two reads of when a scope was last maintained, the first night after a start.
const MARKER_PACE: Duration = Duration::from_millis(100);

/// When the window is open (`AMPUP_MEMORY_MAINTAIN_WINDOW`).
#[derive(Clone, Debug, PartialEq)]
pub enum Window {
    /// Each night from `start` to `end`, local time in `zone`.
    Daily {
        start: NaiveTime,
        end: NaiveTime,
        zone: Tz,
    },
    /// Always open: a pass every round.
    Always,
    /// Never: nothing is rewritten on a timer.
    Off,
}

/// One night's opening of the window: which night (the local date it opened on, or the pass's start when the
/// window is always open), when it opened, and when it closes.
#[derive(Clone, Debug)]
pub struct Night {
    pub name: String,
    pub opened: DateTime<Utc>,
    pub closes: DateTime<Utc>,
}

impl Window {
    /// `02:00-06:00 America/Los_Angeles`, `22:30-01:00 UTC`, `always` or `off`.
    pub fn parse(s: &str) -> Result<Window> {
        let s = s.trim();
        match s {
            "always" => return Ok(Window::Always),
            "off" => return Ok(Window::Off),
            _ => {}
        }
        let bad = || {
            anyhow::anyhow!(
                "AMPUP_MEMORY_MAINTAIN_WINDOW is <HH:MM>-<HH:MM> [<IANA zone>] (like {DEFAULT_WINDOW:?}), always or \
                 off, got {s:?}"
            )
        };
        let (times, zone) = match s.split_once(char::is_whitespace) {
            Some((t, z)) => (
                t,
                z.trim().parse::<Tz>().map_err(|_| {
                    anyhow::anyhow!(
                        "AMPUP_MEMORY_MAINTAIN_WINDOW: {:?} is not an IANA time zone",
                        z.trim()
                    )
                })?,
            ),
            None => (s, DEFAULT_ZONE),
        };
        let (a, b) = times.split_once('-').ok_or_else(bad)?;
        let time = |t: &str| NaiveTime::parse_from_str(t.trim(), "%H:%M").map_err(|_| bad());
        let (start, end) = (time(a)?, time(b)?);
        anyhow::ensure!(
            start != end,
            "AMPUP_MEMORY_MAINTAIN_WINDOW opens and closes at the same time ({s:?}): use always or off"
        );
        Ok(Window::Daily { start, end, zone })
    }

    /// The window from the environment.
    pub fn from_env() -> Result<Window> {
        match crate::settings::MAINTAIN_WINDOW.given() {
            Some(v) => Window::parse(&v),
            None => Window::parse(DEFAULT_WINDOW),
        }
    }

    /// The night's opening the window is in at `now`; None while it is closed (and always for `off`). When it
    /// is always open, the opening starts now and lasts an hour.
    pub fn open_at(&self, now: DateTime<Utc>) -> Option<Night> {
        match self {
            Window::Off => None,
            Window::Always => Some(Night {
                name: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                opened: now,
                closes: now + Duration::from_secs(3600),
            }),
            Window::Daily { zone, .. } => {
                let today = now.with_timezone(zone).date_naive();
                // Opened yesterday (a window across midnight) or today.
                [today.pred_opt(), Some(today)]
                    .into_iter()
                    .flatten()
                    .filter_map(|d| self.opening(d))
                    .find(|n| n.opened <= now && now < n.closes)
            }
        }
    }

    /// The most recent opening of a daily window at or before `at` (open now or closed since); None for `always`
    /// and `off`. What the dream keeps its nightly pass to (`crate::dream::Gate`): a clock time, so a pass that ran
    /// late one night never moves the next.
    pub fn last_opening(&self, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let Window::Daily { zone, .. } = self else {
            return None;
        };
        let today = at.with_timezone(zone).date_naive();
        [Some(today), today.pred_opt()]
            .into_iter()
            .flatten()
            .filter_map(|d| self.opening(d))
            .map(|n| n.opened)
            .find(|o| *o <= at)
    }

    /// When the window next opens after `now`, for the announcement.
    pub fn next_open(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let Window::Daily { zone, .. } = self else {
            return None;
        };
        let today = now.with_timezone(zone).date_naive();
        (0..3)
            .filter_map(|d| today.checked_add_days(Days::new(d)))
            .filter_map(|d| self.opening(d))
            .map(|n| n.opened)
            .find(|at| *at > now)
    }

    /// The opening of a daily window on the local date `day`.
    fn opening(&self, day: NaiveDate) -> Option<Night> {
        let Window::Daily { start, end, zone } = self else {
            return None;
        };
        let end_day = match end > start {
            true => day,
            false => day.checked_add_days(Days::new(1))?,
        };
        Some(Night {
            name: day.to_string(),
            opened: local(zone, day, *start)?,
            closes: local(zone, end_day, *end)?,
        })
    }

    /// The window as it is set, for the log and the advice status (`crate::advice_loop::status`).
    pub fn describe(&self) -> String {
        match self {
            Window::Daily { start, end, zone } => {
                format!("{}-{} {zone}", start.format("%H:%M"), end.format("%H:%M"))
            }
            Window::Always => "always open (AMPUP_MEMORY_MAINTAIN_WINDOW=always)".into(),
            Window::Off => {
                "off (AMPUP_MEMORY_MAINTAIN_WINDOW=off): nothing is rewritten on a timer".into()
            }
        }
    }
}

/// `day` at `time` in `zone`, in UTC. A time the clocks skip (02:30 as summer time starts) is taken an hour
/// later; one they pass twice, the first time.
fn local(zone: &Tz, day: NaiveDate, time: NaiveTime) -> Option<DateTime<Utc>> {
    let at = day.and_time(time);
    zone.from_local_datetime(&at)
        .earliest()
        .or_else(|| {
            zone.from_local_datetime(&(at + chrono::Duration::hours(1)))
                .earliest()
        })
        .map(|t| t.with_timezone(&Utc))
}

/// The most the dream step may take in one scope.
const DREAM_BUDGET: Duration = Duration::from_secs(600);

/// The most counting the files nothing names may take in one scope, and deleting them as much again.
const UNNAMED_BUDGET: Duration = Duration::from_secs(300);

/// The most counting the stored texts may take in one scope.
const TEXTS_BUDGET: Duration = Duration::from_secs(300);

/// The window and what it does.
#[derive(Clone, Debug)]
pub struct Config {
    pub window: Window,
    /// The pause between two scopes.
    pub pace: Duration,
    pub ledger: compaction::Config,
    /// Every other table's.
    pub tables: compaction::Config,
    /// How long what a scheduled purge deletes must have been hidden first (`AMPUP_MEMORY_PURGE_GRACE`).
    pub purge_grace: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Ok(Config {
            window: Window::from_env()?,
            pace: Duration::from_secs(crate::settings::fixed("maintain_pace_secs", 2)),
            ledger: compaction::Config::ledger(),
            tables: compaction::Config::tables(),
            purge_grace: crate::settings::PURGE_GRACE.get(),
        })
    }

    fn announce(&self, now: DateTime<Utc>) -> String {
        let mut line = format!("maintenance window: {}", self.window.describe());
        if let Some(n) = self.window.open_at(now) {
            line.push_str(&format!(
                ", open now until {}",
                n.closes.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ));
        } else if let Some(at) = self.window.next_open(now) {
            line.push_str(&format!(
                ", next opening {}",
                at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ));
        }
        if self.window != Window::Off {
            line.push_str(&format!(
                "; one scope at a time, {}s apart, until it closes, dream step up to {}s a scope; rewrites (table \
                 compaction) run only then, but the directory's past its file count",
                self.pace.as_secs_f64(),
                DREAM_BUDGET.as_secs()
            ));
        }
        line
    }
}

/// The pre-rewrite dream step: a pass over a scope's memory before the night's rewrite of it, within `budget`
/// ([`run_dream`] bounds it). It is the dream's own gated step (`crate::dream::tick`: releases when something was
/// taken away, and a pass when none has finished with nothing left since tonight's opening, the day has calls left
/// and enough new facts wait), only on the scopes `AMPUP_MEMORY_DREAM_ON` names, so off by default; it answers
/// what it did as counts for the night's line. Whatever it returns, or however long it takes, the rewrite and the
/// sweep run after it ([`run_dream`] catches its failure).
pub async fn dream_step(store: &Store, scope: &Scope, budget: Duration) -> Result<Value> {
    // What a forget that stopped left of the suggestions about a note, whether or not anything dreams here: no model call.
    if let Err(e) = crate::dream_notes::settle(store, scope, None, false).await {
        eprintln!("dream notes {scope}: suggestions about notes that are gone not deleted: {e:#}");
    }
    if let Err(e) = crate::dream_notes::settle_changes(store, scope).await {
        eprintln!("dream notes {scope}: changes that quote what is gone not deleted: {e:#}");
    }
    if !crate::dream::internal_scheduler() {
        return Ok(json!({"result":"external_scheduler"}));
    }
    // Its org may ask no model now (`crate::limits`): dreamed on a later night.
    if crate::limits::paused(scope.org_name()) {
        return Ok(json!({"result": "paused_by_org_limits"}));
    }
    let on = crate::dream::On::from_env().is_some_and(|on| on.covers(scope));
    let ex = crate::extract::Extractor::dream_from_env()?;
    match (on, ex) {
        (true, Some(ex)) => {
            // No call starts past 85% of the budget, so the calls in flight finish and what the pass did is committed
            // before [`run_dream`] gives up on it. A pass cut off there still keeps the batches it committed before
            // ([`crate::dream::Budget`]), and the next goes on after them.
            let mut gate = crate::dream::Gate::from_env();
            gate.budget.until = Some(Instant::now() + budget.mul_f64(0.85));
            // Due once none has finished since tonight's opening, however late the last one ran: one cut off (a
            // restart midway) is gone on with.
            gate.window = running();
            Ok(crate::dream::tick(store, scope, &ex, &gate).await?.counts())
        }
        // Where the dream is off, the team's standing rules are still tidied (`AMPUP_MEMORY_DREAM_RULES`): rewordings
        // and conflicts stood, and were handed, for as long as nothing named the scope.
        (false, Some(ex)) if crate::settings::DREAM_RULES.get() => {
            let mut gate = crate::dream::Gate::from_env();
            gate.budget.until = Some(Instant::now() + budget.mul_f64(0.85));
            gate.window = running();
            Ok(
                json!({"result": "rules_only", "rules": crate::dream::rules_step(store, scope, &ex, &gate).await,
                    "notes": crate::dream::notes_step(store, scope, &ex, &gate).await}),
            )
        }
        _ => Ok(json!({"result": "none"})),
    }
}

/// The skills' dream in `scope` (`crate::skill_dream::pass`), bounded by `budget` and never failing: what it did, or
/// why it didn't, for the night's line. `excerpts`: whether what happened after a skill was loaded is read.
async fn run_skill_dream(store: &Store, scope: &Scope, budget: Duration, excerpts: bool) -> Value {
    let started = Instant::now();
    if crate::limits::paused(scope.org_name()) {
        return json!({"result": "paused_by_org_limits"});
    }
    let cx = match crate::extract::Extractor::advice_from_env() {
        Ok(Some(cx)) => cx,
        Ok(None) => return json!({"result": "no_learning_model"}),
        Err(e) => return json!({"result": "failed", "error": super::writer::redacted(&e)}),
    };
    // No skill starts past 85% of the budget, so the one in flight finishes and is kept.
    let until = Instant::now() + budget.mul_f64(0.85);
    let pass = crate::skill_dream::pass(
        store,
        scope,
        &cx,
        excerpts,
        crate::skill_dream::SKILLS_PER_NIGHT,
        Some(until),
        false,
    );
    let mut out = match tokio::time::timeout(budget, pass).await {
        Ok(Ok(r)) => json!(r),
        Ok(Err(e)) => json!({"result": "failed", "error": super::writer::redacted(&e)}),
        Err(_) => json!({"result": "timed_out", "budget_ms": budget.as_millis() as u64}),
    };
    out["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    out
}

/// [`dream_step`], bounded by `budget` and never failing: what it did, or why it didn't, for the night's line.
async fn run_dream(store: &Store, scope: &Scope, budget: Duration) -> Value {
    let started = Instant::now();
    let mut out = match tokio::time::timeout(budget, dream_step(store, scope, budget)).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => json!({"result": "failed", "error": super::writer::redacted(&e)}),
        Err(_) => json!({"result": "timed_out", "budget_ms": budget.as_millis() as u64}),
    };
    if let Some(o) = out.as_object_mut() {
        o.insert(
            "duration_ms".into(),
            json!(started.elapsed().as_millis() as u64),
        );
    }
    out
}

/// How a scope's turn in the window ended. Several steps of one turn may each end it some way: the turn ends as the
/// worst of them ([`Ended::and`]), in the order below, so what one step said is never hidden by a milder one after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Ended {
    /// Every rewrite due ran (or wasn't due), and the sweep: recorded as maintained.
    Done,
    /// The budget ran out before a rewrite: the rest waits for the next night.
    OutOfBudget,
    /// A catalog or store refused for load (429, 503): tried again later, this night while it has budget.
    Throttled,
    /// Something failed: logged; the next night tries again first.
    Failed,
}

impl Ended {
    /// The turn as it ends once a step also ended it `other`: the worse of the two. A failure stays a failure; a
    /// throttled turn that then runs out of budget stays throttled, so it is tried again tonight, not the next night.
    fn and(self, other: Ended) -> Ended {
        self.max(other)
    }

    fn name(self) -> &'static str {
        match self {
            Ended::Done => "done",
            Ended::OutOfBudget => "skipped_for_budget",
            Ended::Throttled => "throttled",
            Ended::Failed => "failed",
        }
    }
}

/// What a step's failure makes of the turn: throttled for a refusal for load, failed otherwise.
fn failed(ended: &mut Ended, e: &anyhow::Error) -> Value {
    let throttled = crate::is_transient(e);
    *ended = ended.and(if throttled {
        Ended::Throttled
    } else {
        Ended::Failed
    });
    json!({"result": if throttled { "throttled" } else { "failed" }, "error": super::writer::redacted(e)})
}

/// Where the skills' dream runs in a scope's turn (its org's `skill_review` setting), and whether it reads what
/// happened after a skill was loaded (where the scope learns from its sessions).
#[derive(Clone, Copy, Debug)]
struct SkillStep {
    excerpts: bool,
}

/// Where a scope's org asked for the scheduled purge (`Settings::purge`): the org's incarnation, for its audit row.
#[derive(Clone, Copy, Debug)]
struct Purges {
    incarnation: i64,
}

/// What deleting the files nothing names needs, where it is on.
#[derive(Clone, Copy)]
struct Clears<'a> {
    /// Whether the catalog can be trusted with it ([`Store::check_rewrites`]), once it was asked tonight.
    checked: &'a tokio::sync::OnceCell<bool>,
    /// Of the scope's org, for its audit rows.
    incarnation: Option<i64>,
}

/// A scope's (or, for `None`, the system tables') turn in the night: the dream step, the rewrites due (with the
/// scheduled purge's rows left out where the org asked for it), the sweep.
#[allow(clippy::too_many_arguments)]
async fn turn(
    store: &Store,
    scope: Option<&Scope>,
    c: &Config,
    night: &Night,
    deadline: DateTime<Utc>,
    purges: Option<Purges>,
    skills: Option<SkillStep>,
    clears: Option<Clears<'_>>,
) -> (Ended, Value) {
    let started = Instant::now();
    let mut ended = Ended::Done;
    let mut line = json!({"night": night.name});
    let o = line.as_object_mut().unwrap();
    o.insert(
        "scope".into(),
        json!(scope.map_or("memory_system".into(), |s| s.to_string())),
    );
    let left = || (deadline - Utc::now()).to_std().unwrap_or_default();
    // 1. The dream step: never in the way of what follows.
    if let Some(scope) = scope {
        o.insert(
            "dream".into(),
            run_dream(store, scope, DREAM_BUDGET.min(left())).await,
        );
        if let Some(k) = skills {
            o.insert(
                "skills".into(),
                run_skill_dream(
                    store,
                    scope,
                    crate::skill_dream::BUDGET.min(left()),
                    k.excerpts,
                )
                .await,
            );
        }
    }
    // What machines sent of their agents' use, once enough of it was replaced or is too old to be read.
    if let Some(scope) = scope
        && !left().is_zero()
    {
        match crate::local_usage::prune(store, scope).await {
            Ok(0) => {}
            Ok(n) => {
                o.insert("usage_days_pruned".into(), json!(n));
            }
            Err(e) => {
                let v = failed(&mut ended, &e);
                o.insert("usage_days_pruned".into(), v);
            }
        }
        // Only a warning: failing to work it out is no failure of the night's.
        match crate::local_usage::quiet(store, scope).await {
            Ok(0) => {}
            Ok(n) => {
                o.insert("usage_totals_missing".into(), json!(n));
            }
            Err(e) => eprintln!(
                "usage totals missing in {scope}: not worked out: {}",
                super::writer::redacted(&e)
            ),
        }
    }
    // 2. The rewrites, each table past its threshold, each only with budget left. The age triggers are read as of
    // the window's close: a table compacted at this hour last night is due again tonight.
    let as_of = night.closes.timestamp_millis();
    let mut rewrites = serde_json::Map::new();
    let mut indexed_files_rewritten = false;
    // Which tables there are, in one listing: each is then read once for its files, never asked about first.
    let there = match store.tables_in(scope).await {
        Ok(t) => t,
        Err(e) => {
            let v = failed(&mut ended, &e);
            o.insert("tables".into(), v);
            o.insert("result".into(), json!(ended.name()));
            return (ended, line);
        }
    };
    let tables: Vec<&str> = match scope {
        None => &crate::offboard::SYSTEM_TABLES[..],
        Some(_) => &crate::offboard::SCOPE_TABLES[..],
    }
    .iter()
    .copied()
    .filter(|t| there.contains(*t))
    .collect();
    // What the scheduled purge deletes, where the org asked for it: what the scope's sources deleted and what aged
    // past its retention, hidden for longer than the grace. Left out of the same rewrites that compact the tables,
    // after the dream step, which it never waits for beyond its budget.
    let (mut erasure, mut waits) = (None, None);
    if let (Some(scope), Some(_)) = (scope, purges) {
        match store.purge_plan(scope, c.purge_grace).await {
            // All of it waits: no table is rewritten for it, and the audit says so below.
            Ok(Some(e)) if e.takes_nothing() => waits = Some(e),
            Ok(e) => erasure = e,
            Err(e) => {
                let v = failed(&mut ended, &e);
                o.insert("purge".into(), v);
            }
        }
    }
    let mut purged_episodes = false;
    // The purge's tables whose replaced files were kept ([`crate::offboard::KeptReplaced`]).
    let mut kept: Vec<&str> = vec![];
    for &table in &tables {
        if left().is_zero() {
            ended = ended.and(Ended::OutOfBudget);
            rewrites.insert(table.into(), json!({"result": "skipped_for_budget"}));
            continue;
        }
        let t = compaction::Target { scope, table };
        let config = match (scope, table) {
            (None, crate::offboard::LEDGER_TABLE) => &c.ledger,
            _ => &c.tables,
        };
        let v = match compaction::run(store, t, config, as_of, erasure.as_mut()).await {
            Ok(v) => summary(&v),
            Err(e) => {
                if let Some(erasure) = erasure.as_mut()
                    && crate::offboard::ERASED_TABLES.contains(&table)
                {
                    erasure.stop();
                    if e.is::<crate::offboard::KeptReplaced>() {
                        kept.push(table);
                    }
                }
                failed(&mut ended, &e)
            }
        };
        if table == crate::EPISODES && erasure.is_some() && v["result"] == "ok" {
            purged_episodes = true;
        }
        // A rewritten file is new to the search indexes, whose rows of the files it replaced are no longer trusted.
        if scope.is_some()
            && [crate::FACTS, crate::EPISODES].contains(&table)
            && v["result"] == "ok"
        {
            indexed_files_rewritten = true;
        }
        rewrites.insert(table.into(), v);
    }
    o.insert("rewrites".into(), Value::Object(rewrites));
    // What the purge took, in the org's audit as `org purge` records it: counts only, never what went.
    let nothing_taken = waits.is_some();
    if let (Some(scope), Some(p), Some(e)) = (scope, purges, erasure.as_mut().or(waits.as_mut())) {
        if purged_episodes {
            e.counts.episodes = e.episodes();
        }
        let mut v = json!(e.counts);
        let took = e.counts.episodes
            + e.counts.facts
            + e.counts.quotes
            + e.counts.closures
            + e.counts.answers;
        let failed = !nothing_taken && o["rewrites"][crate::EPISODES]["result"] == "failed";
        let (left, waiting) = (e.left(), e.counts.left_for_later);
        if left > 0 {
            v["finished"] = json!(false);
            v["left_for_later"] = json!(left + waiting);
        }
        if !kept.is_empty() {
            v["replaced_files_kept"] = json!(kept);
        }
        if took > 0 || failed || left > 0 || waiting > 0 || !kept.is_empty() {
            let detail = format!(
                "scheduled purge (deleted at the source or past retention for over {}s): {}{}{}{}",
                c.purge_grace.as_secs(),
                serde_json::to_string(&e.counts).unwrap_or_default(),
                match waiting {
                    0 => String::new(),
                    n => format!(
                        ": {n} record(s) too recent to judge, taken by a later purge, the first due {}s ago",
                        e.counts.oldest_left_secs
                    ),
                },
                match (failed, left) {
                    (true, _) => ": unfinished (a later night or index round finishes it)".into(),
                    (_, 0) => String::new(),
                    (_, n) => format!(
                        ": unfinished ({n} record(s) were written again while it ran and are left for the next night)"
                    ),
                },
                match kept.is_empty() {
                    true => String::new(),
                    false => format!(
                        ": the files that {} had before were kept, as the table didn't read back as it should, and may \
                         hold what was deleted: a later purge may leave them, so someone has to look",
                        kept.join(", ")
                    ),
                }
            );
            if let Err(err) = audit_purge(store, scope, p, detail).await {
                v["audit_error"] = json!(super::writer::redacted(&err));
            }
        }
        if !purged_episodes && !nothing_taken {
            v["episodes_left_for_next_night"] = json!(e.episodes());
        }
        o.insert("purge".into(), v);
    }
    // Its facts or episodes rewritten, the scope's search indexes cover none of their files: searches would scan
    // them whole (keyword only past a few hundred facts) until the next index update. That runs now, in the
    // window, reusing the vectors the indexes hold. Then the indexes are tidied for the night: what the day's
    // updates left beside each index merged into it.
    if let Some(scope) = scope {
        let (reindexed, tidied) = reindex(store, scope, deadline, indexed_files_rewritten).await;
        if let Some(r) = reindexed {
            o.insert("reindex".into(), r);
        }
        o.insert("index_tidy".into(), tidied);
    }
    // 3. The sweep: every table's snapshots past the newest `keep` expired, and the manifest lists and metadata files
    // only they named deleted. (What an interrupted rewrite left was finished in step 2: a table marked so is
    // planned as a sweep.)
    let sweep = async {
        let trimmed = store
            .trim_listed(scope, &tables, crate::MAINTAIN_KEEP)
            .await?;
        let (before, after) = trimmed.iter().fold((0, 0), |(b, a), (x, t)| {
            (b + x, a + t.metadata().snapshots().count())
        });
        let line =
            json!({"tables": trimmed.len(), "snapshots_before": before, "snapshots_after": after});
        anyhow::Ok((line, trimmed))
    };
    let mut swept = vec![];
    let v = match sweep.await {
        Ok((line, trimmed)) => {
            swept.extend(trimmed.into_iter().map(|(_, t)| t));
            line
        }
        Err(e) => failed(&mut ended, &e),
    };
    o.insert("sweep".into(), v);
    // 4. The files nothing names, counted: never in the way of the turn, nor added to a refusal for load.
    if ended == Ended::Done && !left().is_zero() {
        let (counted, found) = count_unnamed(store, &swept, UNNAMED_BUDGET.min(left())).await;
        o.insert("unnamed".into(), counted);
        if let Some(clears) = clears {
            let budget = UNNAMED_BUDGET.min(left());
            if let Some(v) = delete_unnamed(store, scope, &swept, found, clears, budget).await {
                o.insert("unnamed_deleted".into(), v);
            }
        }
    }
    // 5. The stored texts against the records, counted: in no one's way either.
    if ended == Ended::Done
        && let Some(scope) = scope
        && !left().is_zero()
    {
        let v = count_texts(store, scope, TEXTS_BUDGET.min(left())).await;
        o.insert("texts".into(), v);
    }
    o.insert(
        "duration_ms".into(),
        json!(started.elapsed().as_millis() as u64),
    );
    o.insert("result".into(), json!(ended.name()));
    (ended, line)
}

/// Counts `scope`'s stored texts against its records ([`crate::offboard::texts`]), for the night's line and the metrics:
/// numbers, never whose or which.
async fn count_texts(store: &Store, scope: &Scope, budget: Duration) -> Value {
    let started = Instant::now();
    let mut v = match tokio::time::timeout(budget, store.count_texts(scope)).await {
        Ok(Ok(t)) => {
            for (kind, n) in [("lost", t.lost), ("unnamed", t.unnamed), ("empty", t.empty)] {
                crate::metrics::STORED_TEXTS
                    .with_label_values(&[kind])
                    .inc_by(n as u64);
            }
            if t.lost > 0 {
                let least = if t.lost_at_least { "at least " } else { "" };
                eprintln!(
                    "ALERT maintenance: {scope}: {least}{} current records have no stored text",
                    t.lost
                );
            }
            json!(t)
        }
        Ok(Err(e)) => json!({"not_counted": super::writer::redacted(&e)}),
        Err(_) => json!({"not_counted": "out of time"}),
    };
    v["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    v
}

/// Counts the files of `tables`, as the sweep left them, that nothing names ([`crate::offboard::unnamed`]), for the
/// night's line and the metrics.
async fn count_unnamed(
    store: &Store,
    tables: &[Table],
    budget: Duration,
) -> (Value, Vec<Leftover>) {
    let started = Instant::now();
    let (r, found) = store.count_unnamed(tables, started + budget).await;
    for (kind, n) in &r.files {
        crate::metrics::UNNAMED_FILES
            .with_label_values(&[*kind])
            .inc_by(*n as u64);
    }
    let not_counted: usize = r.not_counted.values().sum();
    for (outcome, n) in [("counted", r.tables), ("not_counted", not_counted)] {
        crate::metrics::UNNAMED_TABLES
            .with_label_values(&[outcome])
            .inc_by(n as u64);
    }
    let mut v = json!(r);
    v["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    (v, found)
}

/// Deletes the files the count `found` ([`Store::delete_unnamed`]), and says in the org's audit where that finished what a
/// forget or a purge left. None if there was nothing to do.
async fn delete_unnamed(
    store: &Store,
    scope: Option<&Scope>,
    tables: &[Table],
    found: Vec<Leftover>,
    clears: Clears<'_>,
    budget: Duration,
) -> Option<Value> {
    if !found.iter().any(Leftover::to_do) {
        return None;
    }
    let started = Instant::now();
    // Failed, or the catalog was busy: not tried again tonight.
    let ask = || async { store.check_rewrites().await.unwrap_or(false) };
    if !*clears.checked.get_or_init(ask).await {
        return Some(json!({"result": "the catalog didn't pass its check"}));
    }
    let done = store.delete_unnamed(tables, found, started + budget).await;
    let mut v = json!(done);
    // The audit first: a server that stops between the two says it again the next night, never not at all.
    if let Some(scope) = scope
        && !done.due_done.is_empty()
    {
        let names: Vec<&str> = done.due_done.iter().map(|(t, _)| t.name()).collect();
        let detail = format!(
            "clean-up after a forget or a purge finished: no data file or manifest from before it is left that {} doesn't name",
            names.join(", ")
        );
        if let Err(e) = audit_server(store, scope, clears.incarnation, detail).await {
            v["audit_error"] = json!(super::writer::redacted(&e));
            return Some(v);
        }
    }
    for (ident, at) in &done.due_done {
        if let Err(e) = store.cleared_due(ident, *at).await {
            v["mark_error"] = json!(super::writer::redacted(&e));
        }
    }
    v["duration_ms"] = json!(started.elapsed().as_millis() as u64);
    Some(v)
}

/// Whether a scope that nothing changed in should still have its turn the next night: files that nothing names are
/// left in it, or some were too young to be counted.
fn files_wait(line: &Value) -> bool {
    line["unnamed"]["younger"].as_u64().unwrap_or(0) > 0
        || line["unnamed"].get("not_counted").is_some()
        || line["unnamed_deleted"].get("not_deleted").is_some()
        || line["unnamed_deleted"].get("result").is_some()
}

/// Whether a scope that nothing changed in should still have its turn the next night for its stored texts: some are lost,
/// were too young to be counted, or couldn't be counted.
fn texts_wait(line: &Value) -> bool {
    let n = |k: &str| line["texts"][k].as_u64().unwrap_or(0);
    n("lost") > 0 || n("younger") > 0 || line["texts"].get("not_counted").is_some()
}

/// The scheduled purge's row in the org's audit (`memstore audit`), through the fenced store: as `org purge`'s,
/// with the server as its actor.
async fn audit_purge(store: &Store, scope: &Scope, p: Purges, detail: String) -> Result<()> {
    audit_server(store, scope, Some(p.incarnation), detail).await
}

async fn audit_server(
    store: &Store,
    scope: &Scope,
    incarnation: Option<i64>,
    detail: String,
) -> Result<()> {
    store.check_fence()?;
    store
        .append_audit(&[crate::audit::Entry {
            at: Utc::now().timestamp_micros(),
            kind: crate::audit::Kind::Change,
            org: scope.org_name().map(str::to_string),
            incarnation,
            actor: "server".into(),
            scope: Some(scope.to_string()),
            path: None,
            detail: Some(detail),
            owner: None,
            status: None,
            count: 1,
            reads: 0,
            writes: 0,
        }])
        .await
}

/// A rewrite's line, as the night's line carries it: its outcome and counts, not its scope again.
fn summary(v: &Value) -> Value {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("scope");
        o.remove("action");
    }
    v
}

/// Bring `scope`'s fact and passage indexes up to date after its facts or episodes were rewritten (`rewritten`),
/// then tidy them for the night (`search::tidy_night`): every index merged into one, which updates leave to the
/// night, and rows written twice dropped. One index update at a time on a server (two at once undo each other's
/// work): this waits for the refresh's to finish, up to the night's deadline, and otherwise leaves the update to
/// the refresh's next round and the tidy to the next night. Returns the reindex's line (when `rewritten`) and the
/// tidy's.
async fn reindex(
    store: &Store,
    scope: &Scope,
    deadline: DateTime<Utc>,
    rewritten: bool,
) -> (Option<Value>, Value) {
    let started = Instant::now();
    let Some(_turn) = super::Indexing::wait(deadline).await else {
        return (
            rewritten.then(|| json!({"result": "left_to_the_index_refresh"})),
            json!({"result": "left_for_the_next_night"}),
        );
    };
    let turn = match super::writer::Turn::acquire(store, &format!("index:{scope}"), deadline).await
    {
        Ok(turn) => turn,
        Err(e) => {
            return (
                None,
                json!({"result":"left_for_the_next_night", "error":super::writer::redacted(&e)}),
            );
        }
    };
    let indexed = turn.store(store);
    let store = &indexed;
    let reindexed = if rewritten {
        let r = async {
            let (facts, _) = crate::search::update(store, scope).await?;
            let (passages, _, _) = crate::search::passages::update(store, scope).await?;
            anyhow::Ok((facts, passages))
        }
        .await;
        Some(match r {
            Ok((facts, passages)) => {
                json!({"result": "ok", "fact_rows": facts, "passages": passages,
                                           "duration_ms": started.elapsed().as_millis() as u64})
            }
            Err(e) => json!({"result": "failed", "error": super::writer::redacted(&e),
                             "duration_ms": started.elapsed().as_millis() as u64}),
        })
    } else {
        None
    };
    let started = Instant::now();
    if reindexed.as_ref().is_some_and(|r| r["result"] != "ok") {
        turn.finish().await;
        return (reindexed, json!({"result":"left_for_the_next_night"}));
    }
    let r = async {
        let facts = crate::search::tidy_night(store, scope).await?;
        let passages = crate::search::passages::tidy_night(store, scope).await?;
        crate::turns::sync(store, scope, true).await?;
        anyhow::Ok((facts, passages))
    }
    .await;
    let counts = |(merged, compacted, duplicates): (usize, usize, usize)| json!({"merged": merged, "compacted": compacted, "duplicates_dropped": duplicates});
    let tidied = match r {
        Ok((facts, passages)) => json!({"result": "ok", "facts": counts(facts),
                                       "passages": counts(passages),
                                       "duration_ms": started.elapsed().as_millis() as u64}),
        Err(e) => json!({"result": "failed", "error": super::writer::redacted(&e),
                         "duration_ms": started.elapsed().as_millis() as u64}),
    };
    turn.finish().await;
    (reindexed, tidied)
}

/// The window this process runs ([`start`]), once it does: the dream's hourly look and its night step keep passes
/// to it (`crate::dream::Gate::window`).
static RUNNING: std::sync::OnceLock<Window> = std::sync::OnceLock::new();

/// The window this process runs nights in, if it runs one.
pub fn running() -> Option<Window> {
    RUNNING.get().cloned()
}

/// Start the window's loop: every `tick` (the maintenance round), on the writer lease's holder, a night's pass
/// once the window is open and tonight's isn't finished. As background writing, stopped at shutdown before the
/// lease is released.
pub(super) fn start(st: &Arc<State>, c: Config, tick: Duration) {
    eprintln!("{}", c.announce(Utc::now()));
    if c.window == Window::Off {
        return;
    }
    let _ = RUNNING.set(c.window.clone());
    let st2 = st.clone();
    st.background("maintenance_window", async move {
        let st = st2;
        // A scope it finished with is left out of the next nights until something is committed there (its dream
        // step waits a day after the last change), or a week has gone by; one with a scheduled purge never is.
        let mut walk = ScopeWalk::waiting(Duration::from_secs(26 * 3600))
            .rechecked(Duration::from_secs(7 * 86_400));
        // When the window last finished with each scope, as far as this server knows (read from the scope's
        // episodes table the first time).
        let mut maintained: HashMap<Scope, i64> = HashMap::new();
        let mut finished: Option<String> = None;
        loop {
            tokio::time::sleep(tick).await;
            if !st.writer.holds() {
                continue;
            }
            let now = Utc::now();
            let Some(night) = c.window.open_at(now) else {
                continue;
            };
            if finished.as_ref() == Some(&night.name) {
                continue;
            }
            let ran = pass(&st, &c, &night, &mut walk, &mut maintained);
            let ran = crate::rounds::caught("maintenance_window", "a night", ran).await;
            if ran.unwrap_or(false) {
                finished = Some(night.name);
            }
        }
    });
}

/// Finishes the purges of teams that stopped partway ([`crate::team_purge::retry`]), once a night, each cell its orgs';
/// what it did for the night's log, none when there was nothing to do.
async fn finish_team_purges(store: &Store, deadline: DateTime<Utc>) -> Option<Value> {
    let leftovers = crate::settings::PURGE_TEAM_LEFTOVERS.get();
    let r = match crate::team_purge::retry(store, leftovers, deadline).await {
        Ok(r) => r,
        Err(e) => {
            return Some(json!({"result": "none", "error": super::writer::redacted(&e)}));
        }
    };
    for scope in &r.finished {
        // As after the purge itself: nothing of it is kept in the training log.
        if let Err(e) = crate::extract::train_log::purge_scope(scope).await {
            let org = scope.org_name().unwrap_or_default();
            eprintln!("training log: purging the calls of a team of org {org} failed: {e:#}");
        }
    }
    let nothing =
        r.finished.is_empty() && r.failed + r.running + r.left == 0 && r.leftovers.is_empty();
    (!nothing).then(|| r.line())
}

/// How a turn that panicked ended: failed, as one a step failed in.
fn panicked(night: &Night, scope: Option<&Scope>) -> (Ended, Value) {
    let scope = scope.map_or("memory_system".into(), |s| s.to_string());
    let line = json!({"night": night.name, "scope": scope, "result": Ended::Failed.name(),
                      "error": crate::rounds::Panicked.to_string()});
    (Ended::Failed, line)
}

/// One night's pass. True once it is over for the night: every scope had its turn or was skipped for the
/// budget. False if the lease was lost (a later round of the same night goes on where it stopped).
async fn pass(
    st: &Arc<State>,
    c: &Config,
    night: &Night,
    walk: &mut ScopeWalk,
    maintained: &mut HashMap<Scope, i64>,
) -> bool {
    let clock = Instant::now();
    let deadline = night.closes;
    // Named in a memory jump's line while it runs ([`crate::running`]), each scope as it starts.
    let running = crate::running::running("maintenance night: system tables");
    let store = st.writing_store();
    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    let mut line = |ended: Ended, l: &Value| {
        *counts.entry(ended.name()).or_default() += 1;
        eprintln!("maintenance: {l}");
    };
    // The system tables first, once a night, by the default cell.
    let mut first = true;
    let checked = tokio::sync::OnceCell::new();
    let clears = |incarnation| {
        crate::offboard::unnamed::deletes().then_some(Clears {
            checked: &checked,
            incarnation,
        })
    };
    if cell::is_default() {
        let system = turn(&store, None, c, night, deadline, None, None, clears(None));
        let system = crate::rounds::caught("maintenance_window", "system tables", system).await;
        let (ended, l) = system.unwrap_or_else(|_| panicked(night, None));
        line(ended, &l);
        first = false;
    }
    running.step("maintenance night: team purges");
    let retried = finish_team_purges(&store, deadline);
    let retried = crate::rounds::caught("maintenance_window", "team purges", retried).await;
    if let Some(l) = retried.unwrap_or_else(|_| Some(json!({"result": "failed"}))) {
        eprintln!(
            "maintenance: {}",
            json!({"night": night.name, "team_purges": l})
        );
    }
    running.step("maintenance night: scopes");
    // Which orgs asked for the scheduled purge: none tonight if the directory can't be read.
    let dir = match crate::people::directory::Directory::load(&store).await {
        Ok(d) => Some(d),
        Err(e) => {
            eprintln!(
                "maintenance night: the directory is unreadable, so no scheduled purge runs tonight: {}",
                super::writer::redacted(&e)
            );
            None
        }
    };
    let incarnation = |scope: &Scope| Some(dir.as_ref()?.orgs.get(scope.org_name()?)?.created_at);
    let purges = |scope: &Scope| -> Option<Purges> {
        let incarnation = incarnation(scope)?;
        (dir.as_ref()?.purges(scope)).then_some(Purges { incarnation })
    };
    // Where the skills' dream runs: every org that doesn't turn `skill_review` off (none tonight if the directory
    // can't be read), and a fixed scope's own server.
    let skills = |scope: &Scope| -> Option<SkillStep> {
        let fixed = st.fixed() && *scope == st.scope;
        let on = fixed
            || scope
                .org_name()
                .is_some_and(|o| dir.as_ref().is_some_and(|d| d.skill_review(o)));
        let learns = fixed || dir.as_ref().is_some_and(|d| d.learns_advice(scope));
        on.then_some(SkillStep {
            excerpts: crate::advice_loop::judging() && learns,
        })
    };
    // This cell's scopes, least recently maintained first; those finished earlier tonight (before a restart, or a
    // lost lease) are not done again, nor those settled since nothing changed there (a scheduled purge runs by
    // the clock: its scopes always are).
    let scopes = walk
        .next_keeping(st, &store, &|s: &Scope| purges(s).is_some())
        .await;
    let unchanged = walk.left_out;
    let handed_out = scopes.len();
    let mut queue = vec![];
    for scope in scopes {
        let at = match maintained.get(&scope) {
            Some(at) => *at,
            // Read once per server, spaced out: a first night's reads of every scope must not be a burst either.
            None => match tokio::time::sleep(MARKER_PACE)
                .then(|_| store.maintained_at(&scope))
                .await
            {
                Ok(at) => {
                    let at = at.unwrap_or(0);
                    maintained.insert(scope.clone(), at);
                    at
                }
                // Unknown: taken as never, so it isn't left behind.
                Err(_) => 0,
            },
        };
        if at < night.opened.timestamp_millis() {
            queue.push((at, scope));
        }
    }
    queue.sort();
    let mut queue: VecDeque<(Scope, u32)> = queue.into_iter().map(|(_, s)| (s, 0)).collect();
    let (due, mut texts_counted) = (queue.len(), 0);
    let mut pause = c.pace;
    while let Some((scope, tries)) = queue.pop_front() {
        // A pause between two turns, so a night's reads and commits never come as a burst.
        if !first && !pause.is_zero() && Utc::now() < deadline {
            tokio::time::sleep(pause).await;
        }
        first = false;
        if !st.writer.holds() {
            eprintln!(
                "maintenance night: {}",
                json!({"night": night.name, "result": "lease_lost", "scopes_left": queue.len() + 1,
                       "duration_ms": clock.elapsed().as_millis() as u64})
            );
            return false;
        }
        if Utc::now() >= deadline {
            let l = json!({"night": night.name, "scope": scope.to_string(), "result": "skipped_for_budget"});
            line(Ended::OutOfBudget, &l);
            continue;
        }
        running.step(format!("maintenance night {scope}"));
        let ran = turn(
            &store,
            Some(&scope),
            c,
            night,
            deadline,
            purges(&scope),
            skills(&scope),
            clears(incarnation(&scope)),
        );
        let ran = crate::rounds::caught("maintenance_window", &scope, ran);
        let ran = crate::log_org::with(scope.org_name(), ran).await;
        let (ended, mut l) = ran.unwrap_or_else(|_| panicked(night, Some(&scope)));
        texts_counted += usize::from(l["texts"]["lost"].is_u64());
        match ended {
            Ended::Done => {
                let at = Utc::now().timestamp_millis();
                if let Err(e) = store.set_maintained_at(&scope, at).await {
                    l["mark_error"] = json!(super::writer::redacted(&e));
                }
                maintained.insert(scope.clone(), at);
                // Settled, it isn't looked at again until something changes there: not while its indexes wait.
                let untidy = l["index_tidy"]["result"] == "failed";
                if !(crate::offboard::unnamed::deletes() && files_wait(&l))
                    && !texts_wait(&l)
                    && !untidy
                {
                    walk.settled(&scope);
                }
                pause = c.pace;
            }
            // Backed off: the pause doubles, and the scope goes to the back of the queue.
            Ended::Throttled if tries + 1 < THROTTLE_TRIES => {
                pause = (pause.max(Duration::from_secs(1)) * 2).min(Duration::from_secs(300));
                l["retry_in_ms"] = json!(pause.as_millis() as u64);
                queue.push_back((scope.clone(), tries + 1));
            }
            _ => {}
        }
        line(ended, &l);
    }
    let mut summary = json!({"night": night.name, "result": "over",
                             "duration_ms": clock.elapsed().as_millis() as u64,
                             "deadline": deadline.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)});
    for (k, n) in counts {
        summary[k] = json!(n);
    }
    // So that no loss found is never read as every scope looked at.
    let texts = [
        ("counted", texts_counted),
        ("not_counted", due - texts_counted),
        ("unchanged_skipped", unchanged),
        ("done_earlier", handed_out - due),
    ];
    summary["texts_scopes"] = json!(std::collections::BTreeMap::from(texts));
    for (outcome, n) in texts {
        crate::metrics::STORED_TEXTS_SCOPES
            .with_label_values(&[outcome])
            .inc_by(n as u64);
    }
    eprintln!("maintenance night: {summary}");
    true
}
