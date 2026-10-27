//! Read-time freshness: what a read shouldn't serve as plainly current. The scope's schema says, per predicate,
//! how long a value holds without being stated again (`freshness_days`), which dates are plans (`plan`: a due
//! date, a close date) and which values of a status mean its entity is still pending (`pending`: `open`). A
//! schema's `extract.aggregates` `freshness_days` and `plans` count too, for every type that has the predicate.
//!
//! Given an entity's current facts and the time a read is as of, [`marks`] says which of them are:
//!
//! - **stale**: not stated again within the predicate's `freshness_days` ("as of <date>, not confirmed since"); a
//!   status with `pending` values ages only while pending;
//! - **overdue**: a plan date that has passed while nothing says its entity is settled (no status, or a status
//!   still at a `pending` value), and that pending status ("overdue since <date> (due)"). A settled status (`done`,
//!   `won`) marks nothing.
//!
//! Nothing is written, no model is asked and no job runs: the marks come from the facts' own times on every read,
//! so a value stated again is fresh again at once, and history (`as_of`, `changes`) reads as it did. Nothing is
//! dropped and nothing ranks differently either: a mark is a note on what is served. Reads mark facts only where
//! the scope asks ([`on`]), so the two can be compared.

use std::collections::{BTreeSet, HashMap};

use serde_json::{Value, json};

use crate::Fact;
use crate::query::schema::{Schema, ValueType, parse_time};

const DAY_US: i64 = 86_400_000_000;

/// The environment variable that turns marks on for every scope that doesn't set `freshness` itself.
pub const ENV: &str = "MEMSTORE_FRESHNESS";

/// What a read says about a current fact instead of serving it as plainly current.
#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    /// Last stated at `since`, longer ago than its predicate's `freshness_days`.
    Stale { since: i64 },
    /// Its entity's plan `plan` (a predicate such as `due`) passed at `since` while nothing says the entity is
    /// settled: the plan fact itself, or a status still pending.
    Overdue { since: i64, plan: String },
}

impl Mark {
    pub fn kind(&self) -> &'static str {
        match self {
            Mark::Stale { .. } => "stale",
            Mark::Overdue { .. } => "overdue",
        }
    }

    /// What a reader is told after a value of `predicate`: `stale: as of 2026-04-02, not confirmed since`,
    /// `overdue` (the plan itself), `overdue since 2026-04-15 (due)` (its status).
    pub fn note(&self, predicate: &str) -> String {
        match self {
            Mark::Stale { since } => format!("stale: as of {}, not confirmed since", day(*since)),
            Mark::Overdue { plan, .. } if plan == predicate => "overdue".into(),
            Mark::Overdue { since, plan } => format!("overdue since {} ({plan})", day(*since)),
        }
    }

    /// `{"mark", "since", "plan"?, "note"}`, as JSON answers carry it (`freshness`) on a value of `predicate`.
    pub fn to_json(&self, predicate: &str) -> Value {
        let mut v = json!({"mark": self.kind(), "note": self.note(predicate)});
        match self {
            Mark::Stale { since } => v["since"] = json!(day(*since)),
            Mark::Overdue { since, plan } => {
                v["since"] = json!(day(*since));
                v["plan"] = json!(plan);
            }
        }
        v
    }
}

/// `2026-04-15`, UTC.
pub fn day(us: i64) -> String {
    chrono::DateTime::from_timestamp_micros(us)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| us.to_string())
}

/// Whether the environment turns marks on (`MEMSTORE_FRESHNESS=1`, `true` or `on`) where no setting says.
pub fn from_env() -> bool {
    std::env::var(ENV).is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    })
}

/// Whether reads in `scope` mark freshness: its team's `freshness` setting, else its org's, else [`ENV`]. Off
/// unless one of them turns it on, until an A/B shows it helps.
pub async fn on(store: &crate::Store, scope: &crate::Scope) -> bool {
    match store.directory().await {
        Ok(d) => d.dir.marks_freshness(scope),
        Err(_) => from_env(),
    }
}

/// Whether any of `schemas` says anything about freshness, so a read has anything to mark.
pub fn any(schemas: &[&Schema]) -> bool {
    schemas.iter().any(|s| {
        s.types.values().any(|t| {
            t.predicates
                .values()
                .any(|p| p.freshness_days.is_some() || p.plan || !p.pending.is_empty())
        }) || aggregates(s).is_some_and(|a| !a.freshness_days.is_empty() || !a.plans.is_empty())
    })
}

/// What a read of `facts` reads beside them so [`marks`] sees each entity's plans and statuses: the entities
/// whose type has a plan or a pending status, and those predicates. Both empty when none has.
pub fn beside(schemas: &[&Schema], facts: &[&Fact]) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut ids, mut preds) = (BTreeSet::new(), BTreeSet::new());
    for f in facts {
        let Some(ty) = type_of(schemas, f) else {
            continue;
        };
        let mut has = false;
        for s in schemas {
            let Some(t) = s.types.get(ty) else {
                continue;
            };
            let plans = aggregates(s).map_or(&[][..], |a| a.plans.as_slice());
            for (p, d) in &t.predicates {
                if d.plan || !d.pending.is_empty() || plans.contains(p) {
                    preds.insert(p.clone());
                    has = true;
                }
            }
        }
        if has {
            ids.insert(f.entity.clone());
        }
    }
    (ids, preds)
}

/// The type of `f`'s entity, as written or as the first schema that names one gives it.
pub fn type_of<'a>(schemas: &[&'a Schema], f: &'a Fact) -> Option<&'a str> {
    f.entity_type
        .as_deref()
        .or_else(|| schemas.iter().find_map(|s| s.entity_type(&f.entity)))
}

fn aggregates(s: &Schema) -> Option<&crate::query::schema::Aggregates> {
    s.extract.as_ref().and_then(|x| x.aggregates.as_ref())
}

/// What the schemas say of `predicate` on `ty`: the first that declares it, or whose aggregates name it. None
/// when that says nothing about freshness.
struct Rule<'a> {
    days: Option<u32>,
    plan: bool,
    pending: &'a [String],
}

impl Rule<'_> {
    /// Whether `f`'s value is one of the pending ones (case and surrounding space aside).
    fn pends(&self, f: &Fact) -> bool {
        let v = f.value.trim();
        self.pending
            .iter()
            .any(|p| p.trim().eq_ignore_ascii_case(v))
    }
}

fn rule<'a>(schemas: &[&'a Schema], ty: Option<&str>, predicate: &str) -> Option<Rule<'a>> {
    for s in schemas {
        let def = ty
            .and_then(|t| s.types.get(t))
            .and_then(|t| t.predicates.get(predicate));
        let agg = aggregates(s);
        let agg_days = agg.and_then(|a| a.freshness_days.get(predicate).copied());
        let agg_plan = agg.is_some_and(|a| a.plans.iter().any(|p| p == predicate));
        if def.is_none() && agg_days.is_none() && !agg_plan {
            continue;
        }
        let r = Rule {
            days: def.and_then(|d| d.freshness_days).or(agg_days),
            plan: def.is_some_and(|d| d.plan) || agg_plan,
            pending: def.map_or(&[][..], |d| d.pending.as_slice()),
        };
        return (r.days.is_some() || r.plan || !r.pending.is_empty()).then_some(r);
    }
    None
}

/// When `f`'s plan date passed, if it has by `at`: a date at the end of its day, a time at once.
fn passed(f: &Fact, at: i64) -> Option<i64> {
    let ts = f
        .value_ts
        .or_else(|| parse_time(f.value.trim()).map(|t| t.timestamp_micros()))?;
    let date = match f.value_type.as_deref() {
        Some(t) => t == ValueType::Date.as_str(),
        None => chrono::NaiveDate::parse_from_str(f.value.trim(), "%Y-%m-%d").is_ok(),
    };
    let due = if date { ts.saturating_add(DAY_US) } else { ts };
    (due <= at).then_some(ts)
}

/// The latest of `facts`' passed plans (each plan's newest statement, of whichever entity), as (when, predicate):
/// what an item a summary still holds open is overdue since. None when no plan has passed by `at`.
pub fn passed_plan(schemas: &[&Schema], facts: &[&Fact], at: i64) -> Option<(i64, String)> {
    let mut newest: HashMap<(&str, &str), &Fact> = HashMap::new();
    for f in facts {
        let ty = type_of(schemas, f);
        if rule(schemas, ty, &f.predicate).is_some_and(|r| r.plan)
            && newest
                .get(&(f.entity.as_str(), f.predicate.as_str()))
                .is_none_or(|g| (g.valid_from, &g.fact_id) < (f.valid_from, &f.fact_id))
        {
            newest.insert((f.entity.as_str(), f.predicate.as_str()), f);
        }
    }
    newest
        .values()
        .filter_map(|f| passed(f, at).map(|t| (t, f.predicate.clone())))
        .max()
}

/// A value as compared for "stated again": case, spacing and punctuation aside.
fn squash(v: &str) -> String {
    v.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The marks on `facts` (current facts, each entity's plans and statuses among them) as of `at`, by fact id.
/// A fact both stale and overdue is overdue.
pub fn marks(schemas: &[&Schema], facts: &[&Fact], at: i64) -> HashMap<String, Mark> {
    let mut out = HashMap::new();
    let ruled: Vec<(&Fact, Rule)> = facts
        .iter()
        .filter(|f| f.valid_to.is_none_or(|t| t > at))
        .filter_map(|f| rule(schemas, type_of(schemas, f), &f.predicate).map(|r| (*f, r)))
        .collect();
    if ruled.is_empty() {
        return out;
    }
    // The newest statement of each plan and status, per entity.
    let mut newest: HashMap<(&str, &str), (&Fact, &Rule)> = HashMap::new();
    for (f, r) in &ruled {
        if (r.plan || !r.pending.is_empty())
            && newest
                .get(&(f.entity.as_str(), f.predicate.as_str()))
                .is_none_or(|(g, _)| (g.valid_from, &g.fact_id) < (f.valid_from, &f.fact_id))
        {
            newest.insert((f.entity.as_str(), f.predicate.as_str()), (f, r));
        }
    }
    // Per entity: its plans that have passed, its statuses still pending, and whether a status says it's settled.
    #[derive(Default)]
    struct Standing<'a> {
        plans: Vec<(&'a Fact, i64)>,
        pending: Vec<&'a Fact>,
        settled: bool,
    }
    let mut standing: HashMap<&str, Standing> = HashMap::new();
    for ((entity, _), (f, r)) in &newest {
        let s = standing.entry(*entity).or_default();
        if r.plan
            && let Some(ts) = passed(f, at)
        {
            s.plans.push((f, ts));
        }
        if !r.pending.is_empty() {
            match r.pends(f) {
                true => s.pending.push(f),
                false => s.settled = true,
            }
        }
    }
    for s in standing.values() {
        if s.settled {
            continue;
        }
        let Some(&(last, since)) = s
            .plans
            .iter()
            .max_by(|a, b| (a.1, &a.0.predicate).cmp(&(b.1, &b.0.predicate)))
        else {
            continue;
        };
        for (f, ts) in &s.plans {
            out.insert(
                f.fact_id.clone(),
                Mark::Overdue {
                    since: *ts,
                    plan: f.predicate.clone(),
                },
            );
        }
        for f in &s.pending {
            out.insert(
                f.fact_id.clone(),
                Mark::Overdue {
                    since,
                    plan: last.predicate.clone(),
                },
            );
        }
    }
    // Stale: last stated (this value, by any of its facts here) longer ago than the predicate's window.
    let mut stated: HashMap<(&str, &str, String), i64> = HashMap::new();
    for (f, r) in &ruled {
        if r.days.is_some() {
            let t = stated
                .entry((f.entity.as_str(), f.predicate.as_str(), squash(&f.value)))
                .or_insert(f.valid_from);
            *t = (*t).max(f.valid_from);
        }
    }
    for (f, r) in &ruled {
        let Some(days) = r.days else {
            continue;
        };
        // A settled status (`done`, `won`) stays settled: only a pending one ages.
        if out.contains_key(&f.fact_id) || (!r.pending.is_empty() && !r.pends(f)) {
            continue;
        }
        let last = stated[&(f.entity.as_str(), f.predicate.as_str(), squash(&f.value))];
        if at.saturating_sub(last) > days as i64 * DAY_US {
            out.insert(f.fact_id.clone(), Mark::Stale { since: last });
        }
    }
    out
}
