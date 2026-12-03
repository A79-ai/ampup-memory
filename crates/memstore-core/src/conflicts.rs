//! Facts that disagree. Where two facts give one thing's attribute values that can't both be taken as its value,
//! and neither plainly corrects the other (two sources that disagree, an estimate beside a reported figure, a figure
//! on another basis), write-time reconcile records the two as in conflict instead of ending one: both stay, and a
//! read that serves one says what the other says, from where and when, so a reader never takes one for the other.
//!
//! A conflict is a record of its own: an engine document of ids only, `conflicts/<known fact>/<new fact>`, from a
//! [`SOURCE`] source, committed with the facts reconcile kept. No reader reads the record itself ([`ACL`]): a read
//! serves a conflict only to a reader who may read both facts at the time read ([`marks`]), so one who can't read
//! a side sees nothing of it, and a side forgotten, retracted, aged out or ended (a closure, a correction that
//! supersedes it) ends the conflict for everyone it took from. Withdrawing the extractor takes its records too.
//!
//! Reconcile records conflicts and reads mark them only where the scope asks ([`on`]): it changes what readers see
//! and the reconcile prompt.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde_json::{Value, json};

use crate::{Fact, Principal, Session, Store, search};

/// Where conflicts are recorded, `conflicts/<known fact>/<new fact>`.
pub const PREFIX: &str = "conflicts/";
/// The source of a conflict record ([`crate::episode_types::ENGINE_SOURCES`]): `reconcile:<extractor>`.
pub const SOURCE: &str = "reconcile:";
/// The ACL of a conflict record: an entry no reader holds (no sign-in names an address under `.invalid`). Reads
/// serve what it records only to readers of both its facts.
pub const ACL: &str = "user:conflicts@memstore.invalid";
/// The environment variable that turns conflicts on for every scope that doesn't set `conflicts` itself.
pub const ENV: &str = "AMPUP_MEMORY_CONFLICTS";

/// How much of the other value a mark quotes.
const VALUE_CHARS: usize = 160;

/// What a read says beside a value another fact disagrees with: the other fact, its value, where it is from (its
/// first episode's source) and when it began.
#[derive(Clone, Debug, PartialEq)]
pub struct Conflict {
    pub fact_id: String,
    pub value: String,
    pub since: i64,
    pub episode_id: String,
    pub source: String,
}

impl Conflict {
    /// `conflict: "~$252M, an analyst's estimate" (gdrive:analyst-note, 2026-08-15)`.
    pub fn note(&self) -> String {
        let mut v: String = self.value.chars().take(VALUE_CHARS).collect();
        if v.len() < self.value.len() {
            v.push('…');
        }
        format!(
            "conflict: \"{v}\" ({}, {})",
            self.source,
            crate::freshness::day(self.since)
        )
    }

    /// `{"fact_id", "value", "since", "episode_id", "source", "note"}`, as JSON answers carry it (`conflict`).
    pub fn to_json(&self) -> Value {
        json!({
            "fact_id": self.fact_id, "value": self.value, "since": crate::freshness::day(self.since),
            "episode_id": self.episode_id, "source": self.source, "note": self.note(),
        })
    }
}

/// Whether the environment turns conflicts on (`AMPUP_MEMORY_CONFLICTS=1`, `true` or `on`) where no setting says.
pub fn from_env() -> bool {
    std::env::var(ENV).is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    })
}

/// Whether `scope` records conflicts and its reads mark them: its team's `conflicts` setting, else its org's, else
/// [`ENV`] or its schema's `extract.conflicts` (a memory with no directory to hold the setting, such as a personal
/// one a local server keeps, turns it on there). Off unless one of them turns it on, as the directory requests are
/// signed in by has it ([`Store::directory_behind`]). A directory that can't be read now answers as this server
/// last read it, and off before it ever has: never [`ENV`] or the schema alone, which a scope's own setting may
/// contradict, so an error can't turn the setting over for one run.
pub async fn on(store: &Store, scope: &crate::Scope) -> bool {
    let default = || async {
        from_env()
            || store
                .write_schema(scope, crate::MAIN)
                .await
                .ok()
                .flatten()
                .is_some_and(|s| s.extract.as_ref().is_some_and(|x| x.conflicts))
    };
    match store.directory_behind().await {
        Ok(d) => d.dir.marks_conflicts(scope, default().await),
        Err(_) => match store.directory_held().await {
            Some(d) => d.dir.marks_conflicts(scope, default().await),
            None => false,
        },
    }
}

/// The two facts a record's key names (`conflicts/<known fact>/<new fact>`), if it is one.
pub fn named(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix(PREFIX).and_then(|r| r.split_once('/'))
}

/// Whether `ep` is a record of a conflict ([`SOURCE`], filed under [`PREFIX`]), and if so the two facts it names.
pub fn record_of(ep: &crate::Episode) -> Option<(&str, &str)> {
    ep.source
        .starts_with(SOURCE)
        .then(|| named(ep.document.as_deref()?))
        .flatten()
}

// What a conflict is ever about: one answer two sources can disagree on. Two values of an attribute that holds
// several (a thing's requirements, a summary, free text) are both true, never in conflict: reconcile records no
// conflict on one, and marks, lists and an entity's page leave out one recorded before it checked.
//
// Where an attribute is declared decides it, as the facts were typed: the scope's schema first, then the episode
// types' catalogs that extraction lays over it ([`crate::episode_types::catalog`]), which declare most of what calls,
// emails and threads say (a deal's pains and requirements, many each). An attribute neither declares, in a scope
// with a schema, accumulates, as the schema's own reads take it ([`crate::query::schema::Schema::card`]): only a
// scope with no schema at all has nothing to go by but the value's shape.
/// Whether `f` is one answer two sources can disagree on: a predicate the scope's schema, else the episode types'
/// catalogs, declare as holding one value that is not free text; in a scope with no schema, an
/// undeclared one whose value is a short label. Never one the engine keeps (`_alias`).
pub fn one_value(schema: Option<&crate::query::schema::Schema>, f: &Fact) -> bool {
    if f.predicate.starts_with('_') {
        return false;
    }
    let ty = f
        .entity_type
        .as_deref()
        .map(String::from)
        .or_else(|| {
            schema
                .and_then(|s| s.entity_type(&f.entity))
                .map(String::from)
        })
        .unwrap_or_else(|| {
            f.entity
                .split_once(':')
                .map(|(t, _)| t)
                .unwrap_or("")
                .into()
        });
    match schema.and_then(|s| s.predicate(&ty, &f.predicate)) {
        Some(p) => holds_one(&p),
        None => match catalogs_hold_one(&ty, &f.predicate) {
            Some(one) => one,
            // Declared nowhere: in a schema's scope it accumulates; with no schema, only a short label (a date, an
            // amount, a name) is taken for one answer, never a sentence.
            None => schema.is_none() && short_label(&f.value),
        },
    }
}

/// Whether a declared predicate holds one answer: one value at a time, not a list, and not free text (notes, not one
/// answer that two sources can disagree on). A reference that holds one (where someone lives, who they work for) is
/// one answer, as a date or an amount is.
fn holds_one(p: &crate::query::schema::PredicateDef) -> bool {
    use crate::query::schema::{Card, ValueType};
    !p.list && p.card != Card::Many && p.value != ValueType::Text
}

/// Whether the episode types' catalogs take `(ty, predicate)` for one answer, if any declares it: only where every one
/// that declares it does (one that keeps several values of it says they can all be true).
fn catalogs_hold_one(ty: &str, predicate: &str) -> Option<bool> {
    static DECLARED: std::sync::LazyLock<HashMap<(String, String), bool>> =
        std::sync::LazyLock::new(|| {
            let mut out: HashMap<(String, String), bool> = HashMap::new();
            for kind in crate::episode_types::all() {
                // A catalog that doesn't parse types nothing it would have declared.
                let Ok(catalog) = crate::episode_types::catalog(*kind) else {
                    continue;
                };
                for (t, def) in &catalog.types {
                    for (p, pd) in &def.predicates {
                        let one = holds_one(pd);
                        out.entry((t.clone(), p.clone()))
                            .and_modify(|o| *o &= one)
                            .or_insert(one);
                    }
                }
            }
            out
        });
    DECLARED
        .get(&(ty.to_string(), predicate.to_string()))
        .copied()
}

/// A value short enough to be one answer: one line, at most six words and sixty characters.
fn short_label(v: &str) -> bool {
    let v = v.trim();
    !v.is_empty()
        && !v.contains('\n')
        && v.chars().count() <= 60
        && v.split_whitespace().count() <= 6
}

/// The recorded conflicts, from the committed documents' versions by key: each fact with the facts it was recorded
/// in conflict with, both ways. Only `records` count, the committed episodes from a [`SOURCE`] source that aren't
/// retracted: a document a caller files under [`PREFIX`] records nothing.
pub(crate) fn recorded<'a>(
    documents: impl IntoIterator<Item = (&'a String, &'a Vec<(i64, String)>)>,
    records: &HashSet<String>,
) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for (key, versions) in documents {
        let Some((a, b)) = named(key) else {
            continue;
        };
        if a == b || !versions.iter().any(|(_, id)| records.contains(id)) {
            continue;
        }
        for (x, y) in [(a, b), (b, a)] {
            let to = out.entry(x.to_string()).or_default();
            if !to.iter().any(|t| t == y) {
                to.push(y.to_string());
            }
        }
    }
    out
}

/// The conflicts `who` is shown on `facts`, by fact id, as `session` reads them at `valid_at` (`i64::MAX`: now; None,
/// a read over history: none). The other fact must be one the reader may read, valid at that time for them (not
/// ended by a closure they can see): otherwise nothing of it is said. Of several, the newest.
pub async fn marks(
    store: &Store,
    session: &Session,
    who: &Principal,
    facts: &[&Fact],
    valid_at: Option<i64>,
) -> Result<HashMap<String, Conflict>> {
    let Some(valid_at) = valid_at else {
        return Ok(HashMap::new());
    };
    let vis = session.vis();
    let schema = session.schema();
    let pairs: Vec<(&str, &str)> = facts
        .iter()
        .filter(|f| one_value(schema.as_deref(), f))
        .flat_map(|f| {
            vis.conflicts_of(&f.fact_id)
                .iter()
                .map(|o| (f.fact_id.as_str(), o.as_str()))
        })
        .collect();
    if pairs.is_empty() {
        return Ok(HashMap::new());
    }
    let mut ids: Vec<String> = pairs.iter().map(|(_, o)| o.to_string()).collect();
    ids.sort();
    ids.dedup();
    let others = session
        .read_in(store, who, search::Col::FactId, &ids, Some(valid_at))
        .await?;
    let by_id: HashMap<&str, &Fact> = others.iter().map(|f| (f.fact_id.as_str(), f)).collect();
    let episodes: Vec<String> = others
        .iter()
        .filter_map(|f| f.source_episodes.first().map(String::from))
        .collect();
    let sources = session.episode_sources(store, who, &episodes).await?;
    let mut out: HashMap<String, Conflict> = HashMap::new();
    for (shown, other) in pairs {
        let Some(o) = by_id.get(other) else {
            continue;
        };
        let Some((episode, (source, _))) = o
            .source_episodes
            .first()
            .and_then(|e| Some((e, sources.get(e.as_str())?)))
        else {
            continue;
        };
        if out
            .get(shown)
            .is_some_and(|c| (c.since, &c.fact_id) >= (o.valid_from, &o.fact_id))
        {
            continue;
        }
        out.insert(
            shown.to_string(),
            Conflict {
                fact_id: o.fact_id.clone(),
                value: o.value.clone(),
                since: o.valid_from,
                episode_id: episode.to_string(),
                source: source.clone(),
            },
        );
    }
    Ok(out)
}
