//! Goals (GM1): a named, approved purpose that a scope's memory serves.
//!
//! A goal says four things, and that is all memstore needs to know about it: what to extract beyond the
//! scope's base schema (its schema slice), from which sources, within what budget, and how to serve it (its
//! named fixed lookups). It also carries opaque references to the question set and measure that score it,
//! which live outside memstore (the benchmark runner keeps them); memstore stores them so eval records can
//! say what they scored, and never runs them.
//!
//! A goal is a document kept in versions, `goals/<id>`, in the scope (on any branch): each `set` writes a
//! new version, readable by everyone who reads the scope, so its versions are its history. A goal is
//! `proposed`, `active` or `closed`; only active goals are served (`memstore goal list`, `GET /goals`, the
//! MCP `goals` tool). Nothing else reads goals yet: extraction (GM2), backfill (GM3) and default search
//! (GM10) will, so a scope with no active goal behaves as it always has.
//!
//! memstore ships no goals of its own, as it ships schemas but no data: in production people propose and
//! approve them, and an experiment's goals are files in its own repo, set on a workspace branch.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::query::schema::{MetricDef, Schema, TypeDef};
use crate::{Episode, Principal, Scope, Session, Store};

/// Where goals live: `goals/<id>`.
pub const PREFIX: &str = "goals/";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Written down, not yet approved: it does nothing.
    #[default]
    Proposed,
    Active,
    Closed,
}

/// A goal as written: what a goal file holds and `POST /goals` takes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Goal {
    /// lower_snake_case or kebab-case, the document key's last part.
    pub id: String,
    /// What the memory is for, in a sentence or two.
    pub statement: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    #[serde(default)]
    pub status: Status,
    /// What to extract beyond the base schema: types, predicates, enum values and metrics added to it, and
    /// guidance for the writer. Additive only: a slice that would break the scope's schema is refused.
    #[serde(default, skip_serializing_if = "Slice::is_empty")]
    pub schema: Slice,
    #[serde(default, skip_serializing_if = "Sources::is_empty")]
    pub sources: Sources,
    #[serde(default, skip_serializing_if = "Budget::is_empty")]
    pub budget: Budget,
    /// How the goal's facts are summarised per subject (GM4): which predicates feed which elements of a
    /// methodology, what statuses items take, when facts go stale. Status is derived here, never extracted.
    /// Only a goal that extracts (`extract: true`) has facts of its own to summarise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregates: Option<Aggregates>,
    /// Named fixed lookups (`review`: the queries a reviewer runs, how many facts and episodes each), served
    /// by default search (GM10); kept as written until then.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub serve: BTreeMap<String, Value>,
    /// Opaque ids of what scores the goal, kept outside memstore: `questions` (a question set), `measure`,
    /// `split`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub refs: BTreeMap<String, String>,
    /// How often the lifecycle features (GM7, GM8) revisit the goal's memory (`weekly`, `30d`); read by
    /// nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cadence: Option<String>,
    /// Read by nothing: skills compile per scope, from its compile sources (`crate::compile`), not per goal. Kept
    /// so a goal that names it still parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile: Option<bool>,
    /// Whether the engine extracts this goal's typed facts from its sources (goal-oriented fact extraction,
    /// `crate::extract::goals`). Unset or false: it doesn't. True: extracted as its sources come in, and `goal
    /// backfill` reads its history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extract: Option<bool>,
}

/// A goal's additive part of a schema.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slice {
    /// New types, or more predicates (or enum values) on the base schema's types.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub types: BTreeMap<String, TypeDef>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metrics: BTreeMap<String, MetricDef>,
    /// What the writer should keep, and in what order of need.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guidance: Vec<String>,
}

impl Slice {
    pub fn is_empty(&self) -> bool {
        self.types.is_empty() && self.metrics.is_empty() && self.guidance.is_empty()
    }
}

/// Which episodes a goal's slice reads (GM3 backfills over them).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sources {
    /// Source prefixes (`github:`, `slack:`, `meeting:`); none is every source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prefixes: Vec<String>,
    /// Entity types an episode must be about; none is any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub about: Vec<String>,
    /// When the episodes occurred: RFC 3339 times or dates, either end open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
}

impl Sources {
    pub fn is_empty(&self) -> bool {
        self == &Sources::default()
    }

    /// Whether the goal reads this episode: its source starts with one of the prefixes, it is about an
    /// entity of one of the types, and it occurred in the window (each check passes when unset). A goal's
    /// own document is never one of its sources.
    pub fn matches(&self, ep: &Episode) -> bool {
        let micros = |t: &Option<String>| {
            t.as_deref()
                .and_then(parse_time)
                .map(|t| t.timestamp_micros())
        };
        // The engine's own documents (goals, compiled skills, learned advice) are about the memory, not sources.
        !crate::episode_types::engine_source(&ep.source)
            && !ep
                .document
                .as_deref()
                .is_some_and(|d| d.starts_with(PREFIX))
            && (self.prefixes.is_empty()
                || self
                    .prefixes
                    .iter()
                    .any(|p| ep.source.starts_with(p.as_str())))
            && (self.about.is_empty()
                || ep.about.iter().any(|a| {
                    a.split_once(':')
                        .is_some_and(|(t, _)| self.about.iter().any(|x| x == t))
                }))
            && micros(&self.from).is_none_or(|t| ep.occurred_at >= t)
            && micros(&self.to).is_none_or(|t| ep.occurred_at <= t)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// Facts per episode the goal's slice may write (GM2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<u32>,
    /// Tokens per answer the goal's memory may take when served (GM10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<u32>,
    /// Below this many tokens, hand the goal's memory over whole instead of searching it (GM10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole_below: Option<u32>,
}

impl Budget {
    pub fn is_empty(&self) -> bool {
        self == &Budget::default()
    }
}

/// How a goal's facts are summarised, per subject, in batches (GM4, [`crate::aggregate`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Aggregates {
    /// The entity type summarised per subject (`deal`): a batch is every fact of every episode about one.
    pub subject: String,
    /// Scored elements (`meddpicc.metrics`) and the predicates that feed each.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub elements: BTreeMap<String, Vec<String>>,
    /// Scale an element is scored on; default `none | identified | partial | confirmed`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scale: Vec<String>,
    /// Item types and the statuses each takes (`commitment`: `open`, `done`, `dropped`); the first is where
    /// an item stays while nothing shows otherwise.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub items: BTreeMap<String, Vec<String>>,
    /// Days after which a fact of a predicate is stale (shown, flagged, never presented as current).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub freshness_days: BTreeMap<String, u32>,
    /// Date predicates that are plans (`next_meeting`, `due`): flagged once their date has passed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plans: Vec<String>,
    /// Rules the summariser follows, in plain words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    /// New episodes about a subject before it is summarised again (default 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<u32>,
    /// Longest a subject's new episodes wait for a batch, in minutes (default 60).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wait_minutes: Option<u32>,
}

impl Aggregates {
    /// A subject type, statuses for every item type, predicates for every element, `every` at least 1. `owner`
    /// names what holds it in an error (`goal deals`, `schema deals`).
    pub fn check(&self, owner: &str) -> Result<()> {
        ensure!(
            !self.subject.trim().is_empty() && !self.subject.contains(':'),
            "{owner}: aggregates.subject names an entity type, such as deal"
        );
        for (item, statuses) in &self.items {
            ensure!(
                !statuses.is_empty(),
                "{owner}: aggregates.items.{item} lists no statuses"
            );
        }
        for (el, preds) in &self.elements {
            ensure!(
                !el.trim().is_empty() && !preds.is_empty(),
                "{owner}: aggregates.elements.{el:?} needs predicates"
            );
        }
        ensure!(
            self.every.is_none_or(|n| n > 0),
            "{owner}: aggregates.every must be at least 1"
        );
        Ok(())
    }

    /// The element scale, or the default one.
    pub fn scale(&self) -> Vec<String> {
        if self.scale.is_empty() {
            ["none", "identified", "partial", "confirmed"]
                .map(String::from)
                .to_vec()
        } else {
            self.scale.clone()
        }
    }
}

/// A goal as stored: the goal, which version it is, and who set it when.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stored {
    #[serde(flatten)]
    pub goal: Goal,
    pub version: u32,
    pub set_by: String,
    /// RFC 3339.
    pub set_at: String,
}

impl Goal {
    /// Parse and check a goal (JSON).
    pub fn parse(json: &str) -> Result<Goal> {
        let g: Goal = serde_json::from_str(json).map_err(|e| anyhow::anyhow!("parse goal: {e}"))?;
        g.check()?;
        Ok(g)
    }

    /// A goal file.
    pub fn load(path: &str) -> Result<Goal> {
        Goal::parse(&std::fs::read_to_string(path).with_context(|| format!("read {path}"))?)
    }

    pub fn key(&self) -> String {
        format!("{PREFIX}{}", self.id)
    }

    /// Whether the engine extracts this goal's facts: only when it asks to (`extract: true`).
    pub fn extracts(&self) -> bool {
        self.extract == Some(true)
    }

    /// Whether an episode is one of this goal's sources: its source has one of the goal's prefixes (any,
    /// when it names none), and it occurred inside the goal's window. Documents (goals, skills, other
    /// kept-in-versions writes) are never sources.
    pub fn selects(&self, source: &str, occurred_at: i64, document: Option<&str>) -> bool {
        if document.is_some() {
            return false;
        }
        let s = &self.sources;
        let micros = |t: &Option<String>| {
            t.as_deref()
                .and_then(parse_time)
                .map(|d| d.timestamp_micros())
        };
        (s.prefixes.is_empty() || s.prefixes.iter().any(|p| source.starts_with(p.as_str())))
            && micros(&s.from).is_none_or(|f| occurred_at >= f)
            && micros(&s.to).is_none_or(|t| occurred_at <= t)
    }

    /// The id names a document key's last part; the statement says something; times parse.
    pub fn check(&self) -> Result<()> {
        ensure!(
            !self.id.is_empty()
                && self.id.len() <= 64
                && self.id.starts_with(|c: char| c.is_ascii_lowercase())
                && self
                    .id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'),
            "goal id {:?} must be lower-case letters, digits, _ and -, starting with a letter",
            self.id
        );
        ensure!(
            !self.statement.trim().is_empty(),
            "goal {} needs a statement",
            self.id
        );
        if let Some(a) = &self.aggregates {
            a.check(&format!("goal {}", self.id))?;
        }
        for (end, t) in [("from", &self.sources.from), ("to", &self.sources.to)] {
            if let Some(t) = t {
                ensure!(
                    parse_time(t).is_some(),
                    "goal {}: sources.{end} {t:?} is neither an RFC 3339 time nor a date",
                    self.id
                );
            }
        }
        Ok(())
    }

    /// The scope's schema with this goal's slice added, checked: what the goal's writer would extract
    /// with. `None` when the scope is untyped and the slice declares no types.
    pub fn effective_schema(&self, base: Option<&Schema>) -> Result<Option<Schema>> {
        let s = &self.schema;
        let Some(base) = base else {
            if s.types.is_empty() {
                ensure!(
                    s.metrics.is_empty(),
                    "goal {}: metrics need types, and this scope has no schema",
                    self.id
                );
                return Ok(None);
            }
            let own = Schema {
                name: format!("goal:{}", self.id),
                version: 1,
                description: String::new(),
                mode: Default::default(),
                default_type: None,
                types: s.types.clone(),
                metrics: s.metrics.clone(),
                guidance: s.guidance.clone(),
                extract: None,
            };
            own.check()
                .with_context(|| format!("goal {}'s schema slice", self.id))?;
            return Ok(Some(own));
        };
        let mut merged = base.clone();
        for (ty, def) in &s.types {
            match merged.types.get_mut(ty) {
                None => {
                    merged.types.insert(ty.clone(), def.clone());
                }
                Some(have) => {
                    if def.id_prefix.is_some() {
                        have.id_prefix = def.id_prefix.clone();
                    }
                    for (p, pd) in &def.predicates {
                        have.predicates.insert(p.clone(), pd.clone());
                    }
                }
            }
        }
        for (m, def) in &s.metrics {
            ensure!(
                !merged.metrics.contains_key(m),
                "goal {}: metric {m} is already in schema {}",
                self.id,
                base.name
            );
            merged.metrics.insert(m.clone(), def.clone());
        }
        merged.guidance.extend(s.guidance.iter().cloned());
        merged
            .check()
            .with_context(|| format!("goal {}'s schema slice on {}", self.id, base.name))?;
        let breaks = merged.breaking_changes(base);
        if !breaks.is_empty() {
            bail!(
                "goal {}'s schema slice would break schema {} (a slice only adds): {}",
                self.id,
                base.name,
                breaks.join("; ")
            );
        }
        Ok(Some(merged))
    }
}

/// An RFC 3339 time, or a date (its start, UTC).
pub(crate) fn parse_time(t: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(t)
        .map(|d| d.with_timezone(&chrono::Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|d| d.and_utc())
        })
}

fn stored(body: &[u8]) -> Result<Stored> {
    serde_json::from_slice(body).context("a goals/ document that isn't a goal")
}

/// The newest version of goal `id` that `who` sees in this session.
pub async fn get(
    session: &Session,
    store: &Store,
    who: &Principal,
    id: &str,
) -> Result<Option<Stored>> {
    match session
        .document(store, who, &format!("{PREFIX}{id}"), None)
        .await?
    {
        Some((_, _, body)) => Ok(Some(stored(&body)?)),
        None => Ok(None),
    }
}

/// Every goal's newest version, by id; with `all` false, only the active ones.
pub async fn list(
    session: &Session,
    store: &Store,
    who: &Principal,
    all: bool,
) -> Result<Vec<Stored>> {
    let mut out = vec![];
    // `goals/<id>` only: what's compiled for a goal (`crate::compile`) lives under `goals/<id>/`.
    for key in session.documents(who, PREFIX, None) {
        if key.strip_prefix(PREFIX).is_none_or(|id| id.contains('/')) {
            continue;
        }
        if let Some((_, _, body)) = session.document(store, who, &key, None).await? {
            let g = stored(&body)?;
            if all || g.goal.status == Status::Active {
                out.push(g);
            }
        }
    }
    Ok(out)
}

/// Every version of goal `id` that `who` sees, newest first.
pub async fn history(
    session: &Session,
    store: &Store,
    who: &Principal,
    id: &str,
) -> Result<Vec<Stored>> {
    session
        .versions(store, who, &format!("{PREFIX}{id}"))
        .await?
        .iter()
        .map(|(_, _, body)| stored(body))
        .collect()
}

/// Write `goal` as the next version of `goals/<id>` on `branch`, readable by everyone who reads the scope.
/// Its slice must only add to the branch's schema.
pub async fn set(
    store: &Store,
    scope: &Scope,
    branch: &str,
    actor: &str,
    goal: Goal,
) -> Result<Stored> {
    goal.check()?;
    store.ensure_scope(scope).await?;
    let session = store.pin(scope, branch).await?;
    goal.effective_schema(session.schema().as_deref())?;
    let reader = Principal::new(actor, &[]);
    let version = get(&session, store, &reader, &goal.id)
        .await?
        .map_or(1, |g| g.version + 1);
    let s = Stored {
        goal,
        version,
        set_by: actor.to_string(),
        set_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
    };
    let body = serde_json::to_vec_pretty(&s)?;
    // The version number is in the body, so setting the same goal again is a new version, not the same
    // content-addressed episode.
    let ep =
        Episode::sourced(&format!("goal:{}", s.goal.id), &body, &["*"]).version_of(&s.goal.key());
    store.commit_on(scope, branch, actor, &[ep], &[]).await?;
    Ok(s)
}

/// Close goal `id`: a new version with status `closed`, which nothing serves.
pub async fn close(
    store: &Store,
    scope: &Scope,
    branch: &str,
    actor: &str,
    id: &str,
) -> Result<Stored> {
    let session = store.pin(scope, branch).await?;
    let Some(mut g) = get(&session, store, &Principal::new(actor, &[]), id).await? else {
        bail!("{scope} has no goal {id} on {branch}");
    };
    g.goal.status = Status::Closed;
    set(store, scope, branch, actor, g.goal).await
}

/// What an agent is told about a goal: its statement, slice, lookups and budget.
pub fn served(g: &Stored) -> Value {
    serde_json::json!({
        "id": g.goal.id,
        "statement": g.goal.statement,
        "version": g.version,
        "schema": g.goal.schema,
        "serve": g.goal.serve,
        "budget": g.goal.budget,
    })
}

/// A goal as `GET /goals`, `memstore goal list` and `get`, and `/doctor` show it to the people running it: as
/// stored, with whether the engine extracts its facts (`extracting`) and, when it doesn't, why
/// (`extracting_reason`). Extraction is opt-in per goal, so an active goal without `"extract": true` reads its
/// sources for its procedures and advice and writes no facts: said here, rather than left to be noticed.
pub fn shown(g: &Stored) -> Value {
    let mut v = serde_json::to_value(g).unwrap_or_default();
    let why = match (g.goal.status, g.goal.extract) {
        (Status::Active, Some(true)) => None,
        (Status::Active, None) => {
            Some("extract not set: goals extract only with \"extract\": true")
        }
        (Status::Active, Some(false)) => Some("extract is false"),
        (Status::Proposed, _) => Some("proposed: only an active goal extracts"),
        (Status::Closed, _) => Some("closed: only an active goal extracts"),
    };
    v["extracting"] = Value::Bool(why.is_none());
    if let Some(why) = why {
        v["extracting_reason"] = Value::String(why.into());
    }
    v
}

/// The schema a reader queries with: the branch's schema plus the slice of every active goal they see, in id
/// order. A goal whose slice no longer fits (a later schema took its predicate) is left out, as extraction would
/// refuse it. With no goal documents this is the branch's schema, without a read.
pub async fn served_schema(
    session: &Session,
    store: &Store,
    who: &Principal,
) -> Result<Option<Arc<Schema>>> {
    let base = session.schema();
    let keys: Vec<String> = session
        .documents(who, PREFIX, None)
        .into_iter()
        .filter(|k| k.strip_prefix(PREFIX).is_some_and(|id| !id.contains('/')))
        .collect();
    if keys.is_empty() {
        return Ok(base);
    }
    // Keyed by the versions read: a new goal version, or a new base schema, is a new entry.
    let mut cache_key = base
        .as_ref()
        .map(|s| format!("{}@{}", s.name, s.version))
        .unwrap_or_default();
    for k in &keys {
        if let Some((_, id)) = session.vis().version_at(k, who, None) {
            cache_key.push(' ');
            cache_key.push_str(id);
        }
    }
    if let Some(s) = SERVED.lock().unwrap().get(&cache_key) {
        return Ok(s.clone());
    }
    let mut merged = base.as_deref().cloned();
    for g in list(session, store, who, false).await? {
        match g.goal.effective_schema(merged.as_ref()) {
            Ok(s) => merged = s,
            Err(e) => eprintln!("goal {} left out of the served schema: {e:#}", g.goal.id),
        }
    }
    // An untyped scope's schema is its goals' slices: named for all of them, not the first.
    if base.is_none()
        && let Some(s) = merged.as_mut()
    {
        s.name = "goals".into();
    }
    let merged = merged.map(Arc::new);
    let mut cache = SERVED.lock().unwrap();
    if cache.len() >= 64 {
        cache.clear();
    }
    cache.insert(cache_key, merged.clone());
    Ok(merged)
}

/// Served schemas by the base schema and goal versions they merge.
static SERVED: LazyLock<Mutex<HashMap<String, Option<Arc<Schema>>>>> =
    LazyLock::new(Default::default);
