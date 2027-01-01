//! `/browse`: a scope's memory as a file tree, for a UI to walk. Up to three trees hang off the root:
//!
//! - `sources/…`: episodes by their source split at `:` (`slack:C09:1712.3` is `sources/slack/C09/1712.3`), but for
//!   the engine's own documents (advice, compiled skills, dreams: [`crate::episode_types::ENGINE_SOURCES`]). Those are
//!   what the memory wrote about itself, not what it was told: each version shows on its own page instead (a note's
//!   under `advice/`, a skill's under `skills/`), and an episode op names that page as its path.
//! - `entities/<type>/<key>`: facts by the entity they are about (`deal:42` is `entities/deal/42`).
//! - `skills/<slug>`: the skills compiled from the scope's documents (`crate::compile`), there only when the
//!   caller may read one on the branch read. The folder lists the routing index and each skill with when it
//!   applies; a skill reads as its markdown with its AIP step graph.
//!   A note (what a person asked to be remembered, what AmpUp Memory kept from what they typed, `crate::keep`, and
//!   what it shared with everyone once enough people said the same) is listed here as the fact it is kept as
//!   (`crate::note_facts`), under `entities/note/<key>`, like any other fact: read by who may read the note, no one
//!   else, so a person's notes are theirs alone, an org's admins included. `by` narrows them to one person's.
//! - `advice/<team|mine>/<category>/<situation>`: the advice the caller may read (`crate::listing::advice`), each a
//!   note to read in full.
//! - `sessions/…`: the caller's own sessions: `ended/<day>` their records (what facts are extracted from) and
//!   `<harness>/<repo>` what a coding session's hooks kept as it went.
//!
//! In those three, a leaf has a `title` (its first line, or a session's first request) to show for its name.
//!
//! A path is a JSON array of segments, so a segment may hold `/`. Every listing is built from what the
//! caller may read and nothing else: an episode they can't see is in no count and names no folder, and a
//! fact shows only when they can see every episode it cites (the same rules as every other read).
//!
//! Requests: `{"op": "ls", "path": [...], "limit"?, "after"?}` lists a folder (children sorted by name,
//! `after` the last name of the previous page) or, at `entities/<type>/<key>`, the entity's facts; at `entities`
//! and `entities/<type>`, `"from"` (source prefixes) and `"by"` (a person, for the org's admins) narrow the
//! entities and their counts to what was learned from those sources or that person ([`Narrow`]); at `entities`,
//! each type also says how many facts its entities hold, when the newest was first recorded and how many were in the
//! last week ([`TypeSum`]), a page's summary in the one read; and `"sources":
//! true` at `entities` counts each type's records by source, `"facts": true` at `entities/<type>` lists each record's
//! current facts with it ([`With`]);
//! `{"op": "sources", "prefixes"?, "top"?}` says what each source taught the memory (`crate::learned_from`);
//! `{"op": "entity", "path": [...]}` reads one entity as its page shows it (`crate::entity_page`);
//! `{"op": "episode", "id": "..."}` reads one episode with the facts that cite it, when it reached memory and who may
//! read it; `{"op": "episodes", …}` lists the source records, newest first (`crate::listing`); `{"op": "branches"}` names
//! the scope's branches, each with how many compiled skills the caller may read there (null while a branch's state
//! is still being built); `{"op": "schema"}` reads
//! the scope's schema on the branch read, with every version committed there; `{"op": "lessons", …}` what it
//! learned, lesson by lesson, with each one's trail (`crate::lessons`, also `POST /lessons`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};

use crate::search::{Col, Filter};
use crate::{Fact, Principal, Scope, Session, Store};

/// Children per page unless the request asks for fewer or more (at most [`MAX_LIMIT`]).
const LIMIT: usize = 200;
const MAX_LIMIT: usize = 1000;
/// An episode's text is returned up to this many bytes.
const BODY_BYTES: usize = 256 << 10;

/// A request the caller got wrong: shown to them.
#[derive(Debug)]
pub struct BadRequest(pub String);

impl std::fmt::Display for BadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for BadRequest {}

/// Nothing at that path the caller may see (whether or not it exists for someone else).
#[derive(Debug)]
pub struct NotFound;

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("nothing there (or not visible)")
    }
}
impl std::error::Error for NotFound {}

pub(crate) fn bad(msg: impl Into<String>) -> anyhow::Error {
    BadRequest(msg.into()).into()
}

/// One visible episode, without its text.
#[derive(Clone)]
pub(crate) struct Ep {
    pub(crate) id: String,
    pub(crate) source: String,
    pub(crate) occurred_at: i64,
    /// When it was written to memory.
    pub(crate) recorded_at: i64,
    pub(crate) about: Vec<String>,
}

impl Ep {
    fn segments(&self) -> Vec<&str> {
        self.source.split(':').collect()
    }
}

/// Who is browsing: the caller, and whether they read every person's sessions the advice page lists, not only
/// their own (an org's admins and the operator, on the org's own memory, where the org shows its people's
/// activity: the server decides). Notes are read by their ACL alone, whoever browses.
#[derive(Clone, Copy)]
pub struct Reader<'a> {
    pub who: &'a Principal,
    pub every_session: bool,
    /// The teams whose people's usage they may read together (`team_usage`'s `members_of`), and nothing else of theirs:
    /// the server decides, for that op alone. Empty wherever it wasn't asked.
    pub teams: &'a [UsageTeam],
}

/// One of the org's teams, and its people as the directory holds them (`directory::user_id`).
pub struct UsageTeam {
    pub name: String,
    pub people: std::collections::BTreeSet<String>,
}

/// The `/browse` ops, as the Studio's read latency names them (`memstore_studio_read_seconds`): one of these, else
/// `other`, never the caller's own text. `home`, `scopes`, `context`, `context_history`, `open_traces` and `open_trace`
/// the server answers itself; the rest [`run`] does.
const OPS: [&str; 37] = [
    "home",
    "open_traces",
    "open_trace",
    "context",
    "context_history",
    "scopes",
    "facts",
    "advice",
    "episodes",
    "advice_usage",
    "lessons",
    "ls",
    "sources",
    "episode",
    "entity",
    "branches",
    "schema",
    "savings",
    "reuse",
    "landing",
    "connector_answers",
    "agent_sessions",
    "sessions_had",
    "team_usage",
    "taught",
    "otel_traces",
    "otel_trace",
    "otel_feedback",
    "otel_feedback_traces",
    "otel_sets",
    "otel_set",
    "otel_set_export",
    "otel_queues",
    "otel_queue",
    "otel_prompts",
    "otel_scores",
    "otel_metrics",
];

/// The ids one `sessions_had` asks about, at most.
const HAD_MAX: usize = 1000;

/// A `/browse` request's op as a metric's label ([`OPS`]); a request naming none is an `ls`, as [`run`] takes it.
pub fn op_label(req: &Value) -> &'static str {
    let op = req["op"].as_str().unwrap_or("ls");
    OPS.into_iter().find(|o| *o == op).unwrap_or("other")
}

/// Answers one `/browse` request as `reader`.
pub async fn run(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    req: &Value,
) -> Result<Value> {
    let who = reader.who;
    match req["op"].as_str().unwrap_or("ls") {
        // The filterable lists (`crate::listing`): `/facts/list` and `/advice/list` are these ops.
        "facts" => crate::listing::facts(store, session, who, req).await,
        "advice" => crate::listing::advice(store, session, who, req).await,
        // The source records the caller may read, newest first (`crate::listing`): the Episodes page.
        "episodes" => crate::listing::episodes(store, session, who, req).await,
        // The advice page: each team note's use and outcomes, and with `note`, that note's sessions: everyone's for
        // those who read everyone's notes (an org's admins, where it shows people's activity), else the reader's own.
        "advice_usage" => {
            let days = match &req["days"] {
                Value::Null => None,
                v => Some(
                    v.as_u64()
                        .filter(|d| (1..=3650).contains(d))
                        .ok_or_else(|| bad("days is a whole number of days, 1 to 3650"))?,
                ),
            };
            // One person's own notes instead of the reader's: an admin's view of someone (as `/lessons` reads
            // them), or the reader naming themselves. Every person's own notes at once (`"person": "*"`) are the
            // platform operator's view, for support: only a reader of all of the org's memory, whose own sign-in
            // already reads what people keep to themselves, never an org's admin or the operator's admin key.
            let person = match req["person"].as_str().filter(|p| !p.is_empty()) {
                Some(crate::advice::EVERYONE) if !who.reads_all() => {
                    return Err(bad(
                        "only the platform's operator reads every person's own advice",
                    ));
                }
                Some(crate::advice::EVERYONE) => Some(crate::advice::EVERYONE.to_string()),
                Some(p)
                    if !reader.every_session
                        && crate::auth::acl::norm_id(p)
                            != crate::auth::acl::norm_id(who.user()) =>
                {
                    return Err(bad("you read only your own advice and the team's"));
                }
                p => p.map(crate::auth::acl::norm_id),
            };
            // One note's key: that note alone, with its sessions (the list carries only their count).
            let note = match &req["note"] {
                Value::Null => None,
                v => Some(
                    v.as_str()
                        .filter(|k| !k.is_empty() && k.len() <= 1024)
                        .ok_or_else(|| bad("note is an advice note's key"))?
                        .to_string(),
                ),
            };
            // Without each note's `text` and `when`, for a page that shows neither (Home): most of the answer's size.
            let light = match &req["light"] {
                Value::Null => false,
                Value::Bool(b) => *b,
                _ => return Err(bad("light is true or false")),
            };
            usage_kept(store, session.scope(), reader, days, person, note, light).await
        }
        // About what memory changed for its agents' cost and outcomes, advice against the holdout (`crate::savings`):
        // every person's sessions, so the memory's admins alone.
        "savings" => {
            if !reader.every_session {
                return Err(bad("only this memory's admins read what it saved"));
            }
            let days = match &req["days"] {
                Value::Null => 30,
                v => v
                    .as_u64()
                    .filter(|d| (1..=365).contains(d))
                    .ok_or_else(|| bad("days is a whole number of days, 1 to 365"))?,
            };
            log_kept(&SAVINGS, store, session.scope(), reader, days, |store, scope, _, days| async move {
                crate::savings::run(&store, &scope, days).await
            })
            .await
        }
        // What memory saved by being reused, as an estimate (`crate::fact_reuse`): every person's reads, so the
        // memory's admins alone.
        "reuse" => {
            if !reader.every_session {
                return Err(bad("only this memory's admins read what it saved"));
            }
            let days = match &req["days"] {
                Value::Null => crate::fact_reuse::DAYS,
                v => v
                    .as_u64()
                    .filter(|d| (1..=crate::fact_reuse::KEEP_DAYS as u64).contains(d))
                    .ok_or_else(|| bad("days is a whole number of days, 1 to 35"))?,
            };
            crate::fact_reuse::run(store, session.scope(), days).await
        }
        // What agents paid connectors to read (`crate::connector_answers`): every person's sessions for the memory's
        // admins, the reader's own for anyone else; names and counts alone.
        "connector_answers" => {
            let days = match &req["days"] {
                Value::Null => 30,
                v => v
                    .as_u64()
                    .filter(|d| (1..=crate::connector_answers::MAX_DAYS).contains(d))
                    .ok_or_else(|| bad("days is a whole number of days, 1 to 365"))?,
            };
            log_kept(
                &CONNECTORS,
                store,
                session.scope(),
                reader,
                days,
                |store, scope, (who, every), days| async move {
                    let reader = Reader {
                        who: &who,
                        every_session: every,
                        teams: &[],
                    };
                    crate::connector_answers::run(&store, &scope, reader, days).await
                },
            )
            .await
        }
        // One agent's sessions, a row per conversation with what it cost and how it went (`crate::agent_sessions`):
        // the reader's own alone.
        "agent_sessions" => crate::agent_sessions::run(store, session, reader, req).await,
        // Which of the caller's own past sessions this memory had already, for `ampup-memory-client index` to send only
        // the rest: `kept`, and `not_kept` (forgotten, discarded or run with saving off). `erases`: what people forget
        // is erased here in time, after which nothing tells that it was had.
        "sessions_had" => {
            let ids: Vec<&str> = req["ids"]
                .as_array()
                .filter(|a| a.len() <= HAD_MAX)
                .and_then(|a| a.iter().map(Value::as_str).collect())
                .ok_or_else(|| bad("ids is a list of at most 1000 session ids"))?;
            let harness = req["harness"].as_str().unwrap_or("claude-code");
            // As every server left it by now: a session one of them just ended is there with its transcript.
            store.fresh_visibility(session.scope(), crate::MAIN).await?;
            crate::qa_log::read_now(store, session.scope()).await?;
            let had = crate::sessions::had(store, session.scope(), who, harness, &ids).await?;
            let of = |kept: bool| -> Vec<&String> {
                had.iter()
                    .filter(|(_, k)| **k == kept)
                    .map(|(id, _)| id)
                    .collect()
            };
            Ok(json!({"kept": of(true), "not_kept": of(false),
                      "erases": crate::settings::PURGE_FORGOTTEN.get()}))
        }
        // What each person's sessions used and how they went (`crate::team_usage`): everyone's for a memory's
        // admin, a team's people's for that team's admin who names it, the reader's own alone for anyone else.
        "team_usage" => crate::agent_sessions::team_usage(store, session, reader, req).await,
        // What one person's sessions taught the team, and how many of others' sessions it helped (`crate::contributors`):
        // the reader's own, or anyone's for those who read everyone's sessions.
        "taught" => {
            crate::contributors::one(store, session.scope(), who, reader.every_session, req).await
        }
        // What it learned, lesson by lesson, with where each came from and where it was served (`/lessons`).
        "lessons" => crate::lessons::run(store, session, reader, req).await,
        // The traces an application sent over OTLP: only those the reader may read.
        // Each with the prompt versions its model calls say (`crate::trace_prompts`), of the calls the reader reads.
        "otel_traces" => {
            let listed = crate::otel::traces(store, session.scope(), reader.who, req).await?;
            crate::trace_prompts::on_traces(store, session.scope(), reader.who, listed).await
        }
        "otel_trace" => {
            let read = crate::otel::trace(store, session.scope(), reader.who, req).await?;
            let read =
                crate::trace_prompts::on_trace(store, session.scope(), reader.who, read).await?;
            crate::trace_scores::on_trace_answer(store, session.scope(), reader.who, read).await
        }
        // The scores the scope's rules gave traces as they were stored (`crate::trace_scores`), of traces the
        // reader reads; and their figures over time (`crate::trace_metrics`), counting only those.
        "otel_scores" => crate::trace_scores::read(store, session.scope(), reader.who, req).await,
        "otel_metrics" => crate::trace_metrics::read(store, session.scope(), reader.who, req).await,
        // The prompt versions seen in a window, each with its calls' numbers and feedback (`crate::trace_prompts`).
        "otel_prompts" => crate::trace_prompts::list(store, session.scope(), reader.who, req).await,
        // The feedback on a trace (its spans' too) or a session, and the traces and sessions that have any
        // (`crate::trace_feedback`): only what is on a trace the reader may read.
        "otel_feedback" => {
            crate::trace_feedback::read(store, session.scope(), reader.who, req).await
        }
        "otel_feedback_traces" => {
            crate::trace_feedback::list(store, session.scope(), reader.who, req).await
        }
        // The test sets made from traces and the queues of traces waiting for review (`crate::trace_sets`,
        // `crate::trace_queues`): only the items on a trace the reader may read.
        "otel_sets" => crate::trace_sets::list(store, session.scope(), reader.who, req).await,
        "otel_set" => crate::trace_sets::read(store, session.scope(), reader.who, req).await,
        "otel_set_export" => {
            crate::trace_sets::export(store, session.scope(), reader.who, req).await
        }
        "otel_queues" => crate::trace_queues::list(store, session.scope(), reader.who, req).await,
        "otel_queue" => crate::trace_queues::read(store, session.scope(), reader.who, req).await,
        "ls" => {
            let path: Vec<String> = match &req["path"] {
                Value::Null => vec![],
                Value::Array(a) => a
                    .iter()
                    .map(|s| s.as_str().map(String::from))
                    .collect::<Option<_>>()
                    .ok_or_else(|| bad("path is an array of strings"))?,
                _ => return Err(bad("path is an array of strings")),
            };
            let limit = req["limit"]
                .as_u64()
                .map_or(LIMIT, |n| n as usize)
                .clamp(1, MAX_LIMIT);
            let after = req["after"].as_str();
            let narrow = Narrow::of(req, reader)?;
            let with = With::of(req, &path)?;
            // The entities and their types, the sessions, the sources and the skills, unnarrowed: kept
            // ([`entities_kept`]).
            if narrow.is_empty()
                && match path.first().map(String::as_str) {
                    Some("entities") => path.len() <= 2,
                    Some("sessions" | "sources") => true,
                    Some("skills") => path.len() == 1,
                    _ => false,
                }
            {
                return entities_kept(store, session, reader, &path, limit, after, with).await;
            }
            ls(store, session, reader, &path, limit, after, &narrow, with).await
        }
        // What each source taught the memory: its episodes, the facts drawn from them and the entities they are
        // about (`crate::learned_from`).
        "sources" => crate::learned_from::run(store, session, who, req).await,
        // What the caller's own sessions taught as they land: for a page watching a first index arrive
        // (`crate::landing`).
        "landing" => crate::landing::run(store, session, who, req).await,
        "episode" => {
            let id = req["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| bad("episode needs an id"))?;
            episode(store, session, who, id).await
        }
        // One entity's page: its facts with where each came from and who may read it, and what it links to.
        "entity" => {
            let path: Vec<String> = req["path"]
                .as_array()
                .and_then(|a| a.iter().map(|s| s.as_str().map(String::from)).collect())
                .ok_or_else(|| bad("entity needs a path, an array of strings"))?;
            let (page, eps) = tokio::try_join!(
                crate::entity_page::run(store, session, who, &path),
                episodes(store, session, who)
            )?;
            crate::names::attach(store, session, who, page, &eps).await
        }
        // `build: true`: the branches not built are built in the background for the next listing. Not by default:
        // each is a build of the whole memory, and a server keeps only a few branches' states, so a listing that
        // built every branch built most of them for nothing, each time it was asked.
        "branches" => branches(store, session.scope(), who, req["build"] == true).await,
        // The schema the memory is typed with on the branch read, and every version committed there (oldest
        // first): it holds no memory, only the types and what its `extract` section names.
        // `history: false`: only how many versions there are (`versions`), not each of them (a page counting them
        // needn't read every version's types).
        "schema" => {
            let schemas = &session.vis().schemas;
            let mut v = json!({"schema": session.schema().as_deref(), "versions": schemas.len()});
            if req["history"] != false {
                let history: Vec<&crate::query::schema::Schema> =
                    schemas.iter().map(|s| &**s).collect();
                v["history"] = json!(history);
            }
            Ok(v)
        }
        op => Err(bad(format!(
            "unknown op {op:?}: ls, entity, episode, episodes, branches, schema, sources, facts, advice, advice_usage, lessons or home"
        ))),
    }
}

/// The scope's branches, main first, each with the compiled skills the caller may read on it: a memory build
/// often compiles on a branch of its own, so a reader on main learns where to look.
async fn branches(store: &Store, scope: &Scope, who: &Principal, build: bool) -> Result<Value> {
    // Listed only: the ledger as this server holds it, and each branch's skills read at once.
    let mut names: Vec<String> = store.branch_heads_held(scope).await?.into_keys().collect();
    crate::phases::mark("branches listed");
    names.sort_by_key(|b| (b.as_str() != crate::MAIN, b.clone()));
    if names.is_empty() {
        names.push(crate::MAIN.to_string());
    }
    // Main as a request's reads pin it; another branch only as a state already built ([`Store::pin_if_built`]): a
    // listing waits for no branch's build. A branch without one has its skills unknown (null), and with `build` is
    // built in the background, one branch at a time, for the next listing.
    let pinned = futures::future::try_join_all(names.iter().map(|b| async move {
        match b == crate::MAIN {
            true => store.pin_lagging(scope, b).await.map(Some),
            false => store.pin_if_built(scope, b).await,
        }
    }))
    .await?;
    crate::phases::mark("branches pinned");
    let mut unbuilt = vec![];
    let mut out: Vec<Value> = Vec::with_capacity(names.len());
    for (b, session) in names.into_iter().zip(pinned) {
        let skills = match session {
            Some(s) => json!(skill_keys(&s, who).len()),
            None => {
                unbuilt.push(b.clone());
                Value::Null
            }
        };
        out.push(json!({"name": b, "skills": skills}));
    }
    if build {
        store.build_later(scope, unbuilt);
    }
    Ok(json!({"branches": out}))
}

/// What a listing of entities carries beside each child, in the one read (the Team page's ontology):
/// - `sources: true` at `entities`: each type's records by the source they were learned from (`{"slack": 12}`), as
///   one read of `entities` narrowed to each source (`from: "<source>:"`) would count them: a record counts under
///   every source of the episodes its facts cite, of those episodes the caller may read.
/// - `facts: true` at `entities/<type>`: each listed record's current facts (no `valid_to`), their predicate and value
///   alone: what a sample of the record shows, in place of listing each record (`entities/<type>/<key>`) after.
#[derive(Clone, Copy, Default)]
pub(crate) struct With {
    sources: bool,
    facts: bool,
}

impl With {
    fn of(req: &Value, path: &[String]) -> Result<With> {
        let flag = |k: &str| match &req[k] {
            Value::Null | Value::Bool(false) => Ok(false),
            Value::Bool(true) => Ok(true),
            _ => Err(bad(format!("{k} is true or false"))),
        };
        let with = With {
            sources: flag("sources")?,
            facts: flag("facts")?,
        };
        let at = |n: usize| path.first().map(String::as_str) == Some("entities") && path.len() == n;
        if with.sources && !at(1) {
            return Err(bad(
                "sources is for a listing of entities' types (path [\"entities\"])",
            ));
        }
        if with.facts && !at(2) {
            return Err(bad(
                "facts is for a listing of one type's entities (path [\"entities\", type])",
            ));
        }
        Ok(with)
    }

    /// As a kept answer's key has it.
    fn key(self) -> &'static str {
        match (self.sources, self.facts) {
            (false, false) => "",
            (true, false) => "sources",
            (false, true) => "facts",
            (true, true) => "sources facts",
        }
    }
}

/// What the Explorer's lists of entities are narrowed to (`ls` at `entities` and `entities/<type>`): the facts
/// learned from the sources starting with one of `from` (`"from": "slack:C09"` or a list), and the facts from what
/// one person (`by`) wrote or said: their notes, their own learned advice and their conversations' transcripts, as
/// Studio's "from person" search reads them (`/admin {op: "user_facts"}`). `by` is for those who read everyone's
/// activity ([`Reader::every_session`]); either reads only what the caller may read, as every list does.
#[derive(Default)]
pub(crate) struct Narrow {
    from: Vec<String>,
    by: Option<String>,
}

impl Narrow {
    fn of(req: &Value, reader: Reader<'_>) -> Result<Narrow> {
        let from: Vec<String> = match &req["from"] {
            Value::Null => vec![],
            Value::String(s) => vec![s.clone()],
            Value::Array(a) => a
                .iter()
                .map(|s| s.as_str().map(String::from))
                .collect::<Option<_>>()
                .ok_or_else(|| bad("from is a source prefix or a list of them"))?,
            _ => return Err(bad("from is a source prefix or a list of them")),
        };
        let from: Vec<String> = from.into_iter().filter(|p| !p.is_empty()).collect();
        let by = match &req["by"] {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) => Some(s.trim().to_string()),
            _ => return Err(bad("by is a person's id")),
        };
        if by.is_some() && !reader.every_session {
            return Err(bad(
                "by is for the org's admins, on the org's own memory where it shows its people's activity",
            ));
        }
        Ok(Narrow { from, by })
    }

    fn is_empty(&self) -> bool {
        self.from.is_empty() && self.by.is_none()
    }

    /// `facts` (the caller's own reads) less those it doesn't keep.
    async fn keep(
        &self,
        store: &Store,
        session: &Session,
        who: &Principal,
        mut facts: Vec<Arc<Fact>>,
    ) -> Result<Vec<Arc<Fact>>> {
        if !self.from.is_empty() {
            let files = store.episode_files(session.scope()).await?;
            let from: BTreeMap<String, String> = crate::running::cpu(many_rows(&files), || {
                episode_sources_where(&files, session, who, |_, s| {
                    self.from.iter().any(|p| s.starts_with(p.as_str()))
                })
            });
            facts.retain(|f| {
                f.source_episodes
                    .iter()
                    .any(|e| from.contains_key(e.as_str()))
            });
        }
        if let Some(user) = &self.by {
            let log = crate::qa_log::list(store, session.scope(), None).await?;
            let also = crate::activity::transcripts_of(&log, user);
            let (theirs, _) = store
                .facts_from(session.scope(), who, user, &also, usize::MAX)
                .await?;
            let theirs: std::collections::HashSet<&crate::FactId> =
                theirs.iter().map(|f| &f.fact_id).collect();
            facts.retain(|f| theirs.contains(&f.fact_id));
        }
        Ok(facts)
    }
}

/// Each reader's savings panel (`savings`), by memory state and answer log.
static SAVINGS: std::sync::LazyLock<crate::kept_answers::Kept<Value>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(100)
            .however_old()
            .sized("savings", crate::kept_answers::value_bytes)
    });

/// Each reader's connectors panel (`connector_answers`), by memory state and answer log.
static CONNECTORS: std::sync::LazyLock<crate::kept_answers::Kept<Value>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(200)
            .however_old()
            .sized("connector answers", crate::kept_answers::value_bytes)
    });

/// A Studio panel over the answer log's sessions in a window of `days` (`savings`, `connector_answers`), as `reader`
/// reads it: kept by the reader exactly, whether they read every session, and the window, at the memory state and
/// answer log it was worked out at. While main only moved on, the last is answered at once and the next worked out
/// in the background, so a read never waits for its turn at the log behind the agents' own reads of it
/// ([`crate::qa_log::list`]); a loss, or rows the log lost, works it out on that read.
async fn log_kept<F, Fut>(
    kept: &'static crate::kept_answers::Kept<Value>,
    store: &Store,
    scope: &crate::Scope,
    reader: Reader<'_>,
    days: u64,
    work: F,
) -> Result<Value>
where
    F: FnOnce(Store, crate::Scope, (Principal, bool), u64) -> Fut,
    Fut: std::future::Future<Output = Result<Value>> + Send + 'static,
{
    let mark = crate::kept_answers::Mark::read(store, scope).await?;
    let now = store.lagging_visibility(scope, crate::MAIN).await?;
    let log = crate::kept_answers::Log::read(store, scope).await?;
    let at = crate::kept_answers::At::with_log(mark, &now, log).windowed();
    let key = format!(
        "{}\n{}\n{days}",
        crate::kept_answers::reader_key(reader.who),
        reader.every_session,
    );
    let (store2, scope2, who) = (store.clone(), scope.clone(), reader.who.clone());
    let answer = kept
        .get(&scope.namespace(), &key, at, true, || {
            work(store2, scope2, (who, reader.every_session), days)
        })
        .await?;
    Ok((*answer).clone())
}

/// Each reader's advice page (`advice_usage`), by memory state and answer log.
static USAGE: std::sync::LazyLock<crate::kept_answers::Kept<Value>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(500)
            .however_old()
            .sized("advice usage", crate::kept_answers::value_bytes)
    });

/// `advice_usage` over the last `days` (none: all), of every note or only `note`, kept by memory state and the scope's
/// answer log ([`crate::kept_answers`]): it reads every note the reader may read and every session logged. Kept by
/// the reader (who, every group they read as, and whether they read everyone's sessions), the note and the days asked
/// for. A window of days ends when the answer was worked out ([`crate::kept_answers::At::windowed`]): one answered
/// while the next is worked out ends its window then, and the next read's ends it now. `light` leaves each note's
/// `text` and `when` out of the copy answered: one answer is kept for both.
async fn usage_kept(
    store: &Store,
    scope: &crate::Scope,
    reader: Reader<'_>,
    days: Option<u64>,
    person: Option<String>,
    note: Option<String>,
    light: bool,
) -> Result<Value> {
    let mark = crate::kept_answers::Mark::read(store, scope).await?;
    let now = store.lagging_visibility(scope, crate::MAIN).await?;
    let log = crate::kept_answers::Log::read(store, scope).await?;
    let at = crate::kept_answers::At::with_log(mark, &now, log);
    let at = match days {
        Some(_) => at.windowed(),
        None => at,
    };
    let key = format!(
        "{}\n{}\n{}\n{}\n{}",
        crate::kept_answers::reader_key(reader.who),
        reader.every_session,
        person.as_deref().unwrap_or_default(),
        // None for the list: a note's key is never empty.
        note.as_deref().unwrap_or_default(),
        days.map_or_else(|| "all".to_string(), |d| d.to_string())
    );
    let (store2, scope2, who, every) = (
        store.clone(),
        scope.clone(),
        reader.who.clone(),
        reader.every_session,
    );
    let usage = USAGE
        .get(&scope.namespace(), &key, at, true, || async move {
            let since = days.map_or(0, |d| crate::now_micros() - d as i64 * 86_400_000_000);
            crate::advice::usage(
                &store2,
                &scope2,
                &who,
                every,
                since,
                person.as_deref(),
                note.as_deref(),
            )
            .await
        })
        .await?;
    if !light {
        return Ok((*usage).clone());
    }
    let bare = |note: &Value| -> Value {
        (note.as_object().into_iter().flatten())
            .filter(|(k, _)| !["text", "when"].contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    Ok((usage.as_object().into_iter().flatten())
        .map(|(k, v)| match (k.as_str(), v) {
            ("advice", Value::Array(notes)) => (k.clone(), notes.iter().map(bare).collect()),
            _ => (k.clone(), v.clone()),
        })
        .collect::<serde_json::Map<_, _>>()
        .into())
}

/// Each reader's listing of the entity types, of one type's entities, of their sessions, of the sources, of the notes
/// or of the skills, by memory state (none: no such type or folder), kept as its JSON text ([`Listing`]). One that
/// reads the facts is worked out from the facts table's rows of the snapshot its state names or a later one, and kept
/// only then ([`Listed::caught_up`]).
static ENTITIES: std::sync::LazyLock<crate::kept_answers::Kept<Listed>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new(500)
            .however_old()
            .keeping_only(|l: &Listed| l.caught_up)
            .sized("listings", listing_bytes)
    });

/// [`ENTITIES`] for the skills (`ls skills`): the Skills page's list, a page's summary answered at once on a return visit
/// however long after while the next is worked out ([`crate::kept_answers::Kept::however_old`]).
static SKILLS: std::sync::LazyLock<crate::kept_answers::Kept<Listed>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(500)
            .however_old()
            .keeping_only(|l: &Listed| l.caught_up)
            .sized("skills listings", listing_bytes)
    });

/// A kept listing as its JSON text: a page of a thousand entities is about 1 MB as a tree of values (each child an
/// object, its own B-tree node of 640 bytes, with its keys and strings allocated one by one) and a fifth of that as
/// text, and every reader keeps their own pages. A read parses it again: the same value, as a kept one was cloned.
type Listing = Box<str>;

/// A listing worked out for [`ENTITIES`] or [`SKILLS`].
struct Listed {
    /// The listing (none: no such type or folder).
    listing: Option<Listing>,
    /// Whether the facts table's rows it read, if any, are of the snapshot the state it was asked at names
    /// ([`crate::kept_answers::Mark`]) or a later one. The state names the snapshot of the table's plan, and the rows
    /// held are refreshed apart from it, only by the reads that read them: rows that lag it hold none of the facts
    /// written since. Kept as the state's, such a listing would leave out a new thing (or a new type) until main moved
    /// on again (the next write, however long after). So it reads rows of that snapshot ([`FACTS_READ`]), and one
    /// that still read earlier ones (another listing's, read beside it: [`Pass`]) is answered to the asks that waited
    /// for it, never kept.
    caught_up: bool,
}

/// The bytes a kept listing holds ([`Listing`]).
fn listing_bytes(l: &Listed) -> usize {
    l.listing.as_ref().map_or(0, |t| t.len())
}

tokio::task_local! {
    /// Set while a kept listing is worked out ([`entities_kept`]): the sequence number of the facts table's snapshot
    /// its state names, which [`facts`] reads the rows of (or of a later one), and the earliest snapshot whose rows it
    /// read (`i64::MAX` while none).
    static FACTS_READ: (i64, std::cell::Cell<i64>);
}

/// The facts table's snapshot the kept listing being worked out names ([`FACTS_READ`]); none outside one.
fn facts_named() -> Option<i64> {
    FACTS_READ.try_with(|(named, _)| *named).ok()
}

/// The listing being worked out read the facts table's rows of snapshot `seq` ([`FACTS_READ`]); nothing outside a
/// kept one.
fn facts_were_read(seq: i64) {
    let _ = FACTS_READ.try_with(|(_, read)| read.set(read.get().min(seq)));
}

/// `ls` of `entities` or `entities/<type>`, of `sessions` or `sources` (and their folders), of `notes` or of `skills`,
/// unnarrowed, kept by memory state ([`crate::kept_answers`]) for main as it is now: listing them reads every fact,
/// every episode or every routing index the reader may read. Kept by the reader (who, and every group they read as)
/// and what they listed (the path, the page); a read of a branch or of a past state lists them itself.
async fn entities_kept(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    path: &[String],
    limit: usize,
    after: Option<&str>,
    with: With,
) -> Result<Value> {
    let at = match session.on_main_now() {
        true => {
            let mark = crate::kept_answers::Mark::read(store, session.scope()).await?;
            let now = store
                .lagging_visibility(session.scope(), crate::MAIN)
                .await?;
            std::ptr::eq(session.vis(), &*now).then(|| crate::kept_answers::At::of(mark, &now))
        }
        false => None,
    };
    let Some(at) = at else {
        return ls(
            store,
            session,
            reader,
            path,
            limit,
            after,
            &Narrow::default(),
            with,
        )
        .await;
    };
    let key = format!(
        "{}\n{}\n{limit}\n{}{}",
        crate::kept_answers::reader_key(reader.who),
        path.join("\u{1f}"),
        after.unwrap_or_default(),
        match with.key() {
            "" => String::new(),
            k => format!("\n{k}"),
        }
    );
    let (store2, session2, who, every) = (
        store.clone(),
        session.clone(),
        reader.who.clone(),
        reader.every_session,
    );
    let kept: &'static crate::kept_answers::Kept<Listed> = match path.first().map(String::as_str) {
        Some("skills") => &SKILLS,
        _ => &ENTITIES,
    };
    let (path, after) = (path.to_vec(), after.map(String::from));
    let named = at.facts_sequence();
    let listed = kept
        .get(&session.scope().namespace(), &key, at, true, || {
            let work = async move {
                let reader = Reader {
                    who: &who,
                    every_session: every,
                    teams: &[],
                };
                let narrow = Narrow::default();
                let listing = match ls(
                    &store2,
                    &session2,
                    reader,
                    &path,
                    limit,
                    after.as_deref(),
                    &narrow,
                    with,
                )
                .await
                {
                    Err(e) if e.is::<NotFound>() => None,
                    got => Some(serde_json::to_string(&got?)?.into_boxed_str()),
                };
                let caught_up = FACTS_READ.with(|(named, read)| read.get() >= *named);
                Ok(Listed { listing, caught_up })
            };
            FACTS_READ.scope((named, std::cell::Cell::new(i64::MAX)), work)
        })
        .await?;
    match &listed.listing {
        Some(text) => Ok(serde_json::from_str(text)?),
        None => Err(NotFound.into()),
    }
}

/// Listings worked out at once that read every fact or every episode the reader may read. One holds an async worker for
/// its CPU for 1-3 s on a large org, decoding and copying each fact or episode, and a page asks for several at once. On
/// staging ampup a burst of seven, when a new server met Studio with nothing kept, held all eight of the runtime's
/// workers for 1.5-7 s, and every other request (`/ready` too) waited that long for a worker before it started. Past
/// the cap a listing waits its turn without holding a worker, so the rest of the server keeps answering.
static WHOLE_LISTINGS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

/// One read of every fact and of every episode a reader may see at one memory state, shared by the whole listings
/// worked out side by side ([`Pass::join`]): Studio asks for the entities, notes, sessions and sources and the root's
/// counts at once, and each read every episode (or every fact) again, a second or more of CPU each on a large org.
/// Kept only while a listing that joined it is worked out, or while the loop that makes a reader's listings again
/// ahead holds it for the next of them ([`HeldReads`]): none of it outlives them.
#[derive(Default)]
pub(crate) struct Pass {
    /// The facts, and the sequence number of the facts table's snapshot whose rows they were read from.
    facts: tokio::sync::OnceCell<(Arc<Vec<Arc<Fact>>>, i64)>,
    episodes: tokio::sync::OnceCell<Arc<Vec<Ep>>>,
    /// The source records alone ([`crate::listing::source_record`]), apart from `episodes`: a small part of them on an
    /// org whose agents record their sessions, so the lists of records don't copy the rest.
    records: tokio::sync::OnceCell<Arc<Vec<Ep>>>,
}

/// The passes being worked out, by memory state (its visibility's address), scope and reader: each with the state
/// it is of, so an address reused by a later state never answers for it, and the scope's loss count and facts table as
/// read before the pass was made. An erasure or a retention pass rewrites the tables and leaves the visibility state as
/// it was: a listing begun after one never joins a pass whose rows were read before it.
type Passes = HashMap<
    (usize, String, String),
    (
        std::sync::Weak<crate::Vis>,
        crate::kept_answers::Mark,
        std::sync::Weak<Pass>,
    ),
>;

static PASSES: std::sync::LazyLock<std::sync::Mutex<Passes>> =
    std::sync::LazyLock::new(Default::default);

impl Pass {
    /// The pass of `who` at `session`'s state, joined while a listing beside it holds it and memory lost nothing since
    /// it was made, else a new one.
    pub(crate) async fn join(
        store: &Store,
        session: &Session,
        who: &Principal,
    ) -> Result<Arc<Pass>> {
        let mark = crate::kept_answers::Mark::read(store, session.scope()).await?;
        let vis = session.vis_arc();
        let key = (
            Arc::as_ptr(vis) as usize,
            session.scope().namespace(),
            crate::kept_answers::reader_key(who),
        );
        let mut passes = PASSES.lock().unwrap();
        passes.retain(|_, (_, _, pass)| pass.strong_count() > 0);
        if let Some((of, at, pass)) = passes.get(&key)
            && *at == mark
            && of.upgrade().is_some_and(|of| Arc::ptr_eq(&of, vis))
            && let Some(pass) = pass.upgrade()
        {
            return Ok(pass);
        }
        let pass = Arc::new(Pass::default());
        passes.insert(key, (Arc::downgrade(vis), mark, Arc::downgrade(&pass)));
        Ok(pass)
    }

    /// [`facts`], read once for the pass: as the listing that read them read them, the rows of the snapshot its
    /// state names when it was a kept one, else those held ([`FACTS_READ`]).
    async fn facts(
        &self,
        store: &Store,
        session: &Session,
        who: &Principal,
    ) -> Result<Arc<Vec<Arc<Fact>>>> {
        let mut read = false;
        let (got, of) = self
            .facts
            .get_or_try_init(|| {
                read = true;
                async {
                    let (facts, of) = facts(store, session, who).await?;
                    anyhow::Ok((Arc::new(facts), of))
                }
            })
            .await?;
        if !read {
            crate::phases::mark("facts from the pass");
            facts_were_read(*of);
        }
        Ok(got.clone())
    }

    /// [`episodes`], read once for the pass.
    async fn episodes(
        &self,
        store: &Store,
        session: &Session,
        who: &Principal,
    ) -> Result<Arc<Vec<Ep>>> {
        let mut read = false;
        let got = self
            .episodes
            .get_or_try_init(|| {
                read = true;
                async { episodes(store, session, who).await.map(Arc::new) }
            })
            .await?;
        if !read {
            crate::phases::mark("episodes from the pass");
        }
        Ok(got.clone())
    }

    /// The source records `who` may read ([`episodes_in_sourced`]), read once for the pass.
    pub(crate) async fn records(
        &self,
        store: &Store,
        session: &Session,
        who: &Principal,
    ) -> Result<Arc<Vec<Ep>>> {
        let mut read = false;
        let got = self
            .records
            .get_or_try_init(|| {
                read = true;
                async {
                    let files = store.episode_files(session.scope()).await?;
                    crate::phases::mark("episode files read");
                    anyhow::Ok(Arc::new(crate::running::cpu(many_rows(&files), || {
                        episodes_in_sourced(&files, session, who, crate::listing::source_record)
                    })))
                }
            })
            .await?;
        crate::phases::mark(match read {
            true => "records taken",
            false => "records from the pass",
        });
        Ok(got.clone())
    }
}

/// A reader's reads of every fact and episode ([`Pass`]), held between listings of theirs made one after another
/// ([`hold_reads`]), so the next joins them.
pub struct HeldReads {
    _pass: Arc<Pass>,
}

/// Holds `who`'s reads of every fact and episode at `session`'s state, for the listings about to be made of it: those
/// held before, while main is as it was and lost nothing since. Nothing is read until a listing reads it.
pub async fn hold_reads(store: &Store, session: &Session, who: &Principal) -> Result<HeldReads> {
    Ok(HeldReads {
        _pass: Pass::join(store, session, who).await?,
    })
}

/// Whether `ls` of `path` reads every fact or every episode the reader may read ([`Pass`]).
pub(crate) fn whole_listing(path: &[&str]) -> bool {
    match path.first() {
        Some(&"entities") => path.len() < 3,
        Some(&"sources") => true,
        _ => false,
    }
}

/// A turn at working out a listing of every fact or episode ([`WHOLE_LISTINGS`]), held while it is worked
/// out. A wait for one is marked in the phases of the request, or of the background work it is
/// ([`crate::kept_answers`] logs slow work with its phases). None is started while memory is short: a
/// [`crate::running::Shed`] error, which a request answers 429.
pub(crate) async fn whole_listing_turn() -> Result<tokio::sync::SemaphorePermit<'static>> {
    if crate::running::shed("whole_listing") {
        return Err(crate::running::Shed.into());
    }
    if let Ok(turn) = WHOLE_LISTINGS.try_acquire() {
        return Ok(turn);
    }
    // Never closed, so acquire can't fail.
    let turn = WHOLE_LISTINGS.acquire().await.unwrap();
    crate::phases::mark("listing turn waited");
    Ok(turn)
}

#[allow(clippy::too_many_arguments)]
async fn ls(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    path: &[String],
    limit: usize,
    after: Option<&str>,
    narrow: &Narrow,
    with: With,
) -> Result<Value> {
    let who = reader.who;
    // The listings that read every fact or every episode share those reads with the others worked out beside them
    // ([`Pass`]), joined before their turn so one waiting for it keeps the reads of those before it.
    // Not the sessions: those are the caller's own alone, read by their source ([`filed_rows`]).
    let at: Vec<&str> = path.iter().map(String::as_str).collect();
    let pass = match whole_listing(&at) {
        true => Pass::join(store, session, who).await?,
        false => Default::default(),
    };
    // They take a turn too ([`WHOLE_LISTINGS`]); the root (its counts are worked out in the background,
    // [`count_root`]), one entity, the skills and the advice don't.
    let _turn = match path.first().map(String::as_str) {
        Some("entities") if path.len() < 3 => {
            crate::phases::mark("ls entities");
            Some(whole_listing_turn().await?)
        }
        Some("sources") => {
            crate::phases::mark("ls sources");
            Some(whole_listing_turn().await?)
        }
        _ => None,
    };
    let page = |mut children: Vec<Value>| {
        children.retain(|c| after.is_none_or(|a| c["name"].as_str().unwrap_or_default() > a));
        let more = children.len() > limit;
        children.truncate(limit);
        let next = more.then(|| children.last().map(|c| c["name"].clone()));
        json!({"path": path, "children": children, "next": next.flatten()})
    };
    match path.first().map(String::as_str) {
        None => {
            // Until the caller's counts are worked out every folder shows, without a count: one that turns out
            // empty drops from a later listing.
            let children: Vec<Value> = match root_counts(store, session, who).await {
                Some(counts) => counts
                    .iter()
                    .filter(|(name, n)| *n != 0 || matches!(*name, "entities" | "sources"))
                    .map(|(name, n)| json!({"name": name, "kind": "folder", "path": [name], "count": n}))
                    .collect(),
                None => ROOT_FOLDERS
                    .iter()
                    .map(|name| json!({"name": name, "kind": "folder", "path": [name]}))
                    .collect(),
            };
            Ok(page(children))
        }
        Some("skills") => skills(store, session, who, path, page).await,
        Some("sessions") => {
            crate::phases::mark("ls sessions");
            let eps = episodes_sourced(store, session, who, |s| filed_rows(s, who)).await?;
            let leaves = filed(&eps, who);
            let children = folder(path, &leaves)?;
            let listed = match children.iter().all(|c| c["kind"] == "episode") {
                true => newest_first(path, children, after, limit),
                false => page(children),
            };
            titled(store, session.scope(), listed).await
        }
        Some("advice") => {
            let advice = advice(store, session, who).await?;
            let leaves: Vec<(Vec<String>, Value)> = advice
                .into_iter()
                .map(|a| {
                    let at = vec![
                        a["space"].as_str().unwrap_or("team").to_string(),
                        a["category"]
                            .as_str()
                            .unwrap_or("uncategorized")
                            .to_string(),
                        a["situation"].as_str().unwrap_or("general").to_string(),
                    ];
                    (at, a)
                })
                .collect();
            let at = &path[1..];
            if let [space, category, situation] = at {
                // One piece of advice: its note in full, with how it has done.
                let found = leaves
                    .into_iter()
                    .find(|(p, _)| p == &[space.clone(), category.clone(), situation.clone()]);
                let Some((_, a)) = found else {
                    return Err(NotFound.into());
                };
                // Every version of its note the caller may read, newest first.
                let doc = a["note_id"]
                    .as_str()
                    .and_then(|id| session.vis().document_of(id))
                    .map(str::to_string);
                let history = match doc {
                    Some(k) => history(store, session, who, &k).await?,
                    None => vec![],
                };
                return Ok(json!({"path": path, "advice": a, "history": history}));
            }
            let mut folders: BTreeMap<&str, (usize, Option<&Value>)> = BTreeMap::new();
            for (p, a) in &leaves {
                if p.starts_with(at) {
                    let e = folders.entry(p[at.len()].as_str()).or_default();
                    e.0 += 1;
                    e.1 = Some(a);
                }
            }
            if folders.is_empty() && !at.is_empty() {
                return Err(NotFound.into());
            }
            let children = folders
                .into_iter()
                .map(|(name, (n, a))| {
                    let mut p = path.to_vec();
                    p.push(name.to_string());
                    match (at.len(), a) {
                        (2, Some(a)) => json!({"name": name, "kind": "advice", "path": p, "title": name,
                            "status": advice_status(a), "runs": a["runs"], "learned_at": a["learned_at"]}),
                        _ => json!({"name": name, "kind": "folder", "path": p, "count": n}),
                    }
                })
                .collect();
            Ok(page(children))
        }
        Some("sources") => {
            let at: Vec<&str> = path[1..].iter().map(String::as_str).collect();
            let eps = pass.episodes(store, session, who).await?;
            let under: Vec<&Ep> = eps
                .iter()
                .filter(|e| listed_source(&e.source) && e.segments().starts_with(&at))
                .collect();
            if under.is_empty() && !at.is_empty() {
                return Err(NotFound.into());
            }
            // Each next segment, with the episodes under it; episodes whose source ends here are listed
            // by id.
            let mut folders: BTreeMap<&str, Vec<&Ep>> = BTreeMap::new();
            let mut here = vec![];
            for e in under {
                match e.segments().get(at.len()) {
                    Some(s) => folders.entry(s).or_default().push(e),
                    None => here.push(e),
                }
            }
            let mut children: Vec<Value> = folders
                .into_iter()
                .map(|(name, eps)| {
                    let mut p = path.to_vec();
                    p.push(name.to_string());
                    // A folder holding just one episode whose source ends at it is that episode.
                    match eps.as_slice() {
                        [e] if e.segments().len() == at.len() + 1 => {
                            json!({"name": name, "kind": "episode", "path": p, "episode_id": e.id,
                                   "occurred_at": e.occurred_at})
                        }
                        _ => json!({"name": name, "kind": "folder", "path": p, "count": eps.len(),
                                    "latest": eps.iter().map(|e| e.occurred_at).max()}),
                    }
                })
                .chain(here.into_iter().map(|e| {
                    json!({"name": e.id, "kind": "episode", "path": path, "episode_id": e.id,
                           "occurred_at": e.occurred_at})
                }))
                .collect();
            children.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            sources_titled(store, session, who, page(children), &eps).await
        }
        Some("entities") if path.len() == 3 => {
            // One entity's facts: read by the entity index, not out of every fact.
            let (t, k) = (path[1].as_str(), path[2].as_str());
            let mut ids = vec![format!("{t}:{k}")];
            if t == "_" && !k.contains(':') {
                ids.push(k.to_string());
            }
            let facts = once_each(session.read_in(store, who, Col::Entity, &ids, None).await?);
            let mut fs: Vec<&Fact> = facts
                .iter()
                .filter(|f| split_entity(&f.entity) == (t, k))
                .collect();
            if fs.is_empty() {
                return Err(NotFound.into());
            }
            // The fact id last, so facts stated at the same moment keep one order however they were read.
            fs.sort_by(|a, b| {
                (&a.predicate, a.valid_from, &a.fact_id).cmp(&(
                    &b.predicate,
                    b.valid_from,
                    &b.fact_id,
                ))
            });
            Ok(json!({"path": path, "entity": fs[0].entity,
                      "facts": fs.iter().map(|f| fact_json(f)).collect::<Vec<_>>()}))
        }
        Some("entities") => {
            // Named from every fact the caller may read, the narrowing aside: a name from another source is still
            // theirs to read.
            let names = |facts: &[Arc<Fact>]| match path.len() == 2 {
                true => crate::query::schema::display_names(
                    facts.iter().map(|f| &**f),
                    crate::now_micros(),
                ),
                false => Default::default(),
            };
            // Narrowed, its own read (the narrowing keeps what it reads); else the pass's.
            let (facts, shown) = match narrow.is_empty() {
                true => {
                    let facts = pass.facts(store, session, who).await?;
                    let shown = names(&facts);
                    (facts, shown)
                }
                false => {
                    let (facts, _) = facts(store, session, who).await?;
                    let shown = names(&facts);
                    (
                        Arc::new(narrow.keep(store, session, who, facts).await?),
                        shown,
                    )
                }
            };
            let entities = by_entity(&facts);
            match &path[1..] {
                [] => {
                    // Each type's entities and, for a page's summary at once (Studio's Facts tiles and type rows),
                    // what they hold: added up here from the facts this listing reads anyway, so a page doesn't read
                    // every type's entities to add them up itself.
                    let week = crate::now_micros() - WEEK_MICROS;
                    let mut types: BTreeMap<&str, TypeSum> = BTreeMap::new();
                    for ((t, _), fs) in &entities {
                        // When the entity was first recorded: its facts' earliest `valid_from`, as its row's
                        // `since` says it (`display_names`).
                        let since = fs.iter().map(|f| f.valid_from).min().unwrap_or_default();
                        let sum = types.entry(t).or_default();
                        sum.entities += 1;
                        sum.facts += fs.len();
                        sum.newest = sum.newest.max(since);
                        sum.named_week += usize::from(since > week);
                    }
                    let by_source = match with.sources {
                        true => Some(by_source(
                            &entities,
                            &pass.episodes(store, session, who).await?,
                        )),
                        false => None,
                    };
                    Ok(page(
                        types
                            .into_iter()
                            .map(|(t, sum)| {
                                let mut c = json!({"name": t, "kind": "folder", "path": ["entities", t],
                                    "count": sum.entities, "facts": sum.facts, "newest": sum.newest,
                                    "named_week": sum.named_week});
                                if let Some(by) = &by_source {
                                    c["sources"] = json!(by.get(t).cloned().unwrap_or_default());
                                }
                                c
                            })
                            .collect(),
                    ))
                }
                [t] => {
                    let children: Vec<Value> = entities
                        .iter()
                        .filter(|((et, _), _)| et == t)
                        .map(|((_, k), fs)| {
                            let mut c = json!({"name": k, "kind": "entity", "path": ["entities", t, k],
                                   "entity": fs[0].entity, "count": fs.len()});
                            if let Some(s) = shown.get(fs[0].entity.as_str()) {
                                if let Some(title) = &s.title {
                                    c["title"] = json!(title);
                                }
                                c["since"] = json!(s.since);
                            }
                            // A note has no name fact: it shows its first line, as its episode does.
                            if c["title"].is_null() && crate::is_note_fact(fs[0]) {
                                c["title"] = json!(title(&fs[0].value));
                            }
                            c
                        })
                        .collect();
                    // Narrowed, a type with nothing from that source or person is an empty list, not a
                    // missing folder.
                    if children.is_empty() && narrow.is_empty() {
                        return Err(NotFound.into());
                    }
                    let mut listed = page(children);
                    if with.facts {
                        for c in listed["children"].as_array_mut().into_iter().flatten() {
                            let k = c["name"].as_str().unwrap_or_default();
                            let held: Vec<Value> = entities
                                .get(&(t.as_str(), k))
                                .into_iter()
                                .flatten()
                                .filter(|f| f.valid_to.is_none())
                                .map(|f| json!({"predicate": f.predicate, "value": f.value}))
                                .collect();
                            c["facts"] = json!(held);
                        }
                    }
                    named(store, session, who, listed).await
                }
                _ => Err(NotFound.into()),
            }
        }
        Some(_) => Err(NotFound.into()),
    }
}

async fn episode(store: &Store, session: &Session, who: &Principal, id: &str) -> Result<Value> {
    // The facts citing it: those whose sources name it (a scan of that one column), then exactly.
    let cites_it = Filter::Contains(Col::Sources, id.to_string());
    let citing = session.read_where(store, who, &cites_it, None);
    // This episode alone, not a list of every one the caller may read: that list (252k on one org) was each
    // request's own copy, held to the end, and a burst of 57 of these held 57 of them.
    let this = episodes_kept(store, session, who, |e, _| e == id);
    let (eps, facts) = tokio::try_join!(this, citing)?;
    let facts = once_each(facts);
    let Some(e) = eps.first() else {
        return Err(NotFound.into());
    };
    // Read with the caller's own access, again: an ACL change since the listing hides it.
    let Some(body) = session.episode_body(store, who, id).await? else {
        return Err(NotFound.into());
    };
    let truncated = body.len() > BODY_BYTES;
    let text = String::from_utf8_lossy(&body[..body.len().min(BODY_BYTES)]).into_owned();
    // Where the Explorer lists it: a note as the first thing its facts are kept on (`entities/topic/<key>`), else
    // its own entity (`entities/note/<key>`); anything else under `sources/`.
    let path = if crate::note_facts::is_note(&e.source) {
        let own = crate::note_fact(&e.id, "", e.occurred_at, vec![]).entity;
        let on = facts
            .iter()
            .filter(|f| crate::is_note_fact(f) && f.source_episodes.iter().any(|s| s == id))
            .map(|f| f.entity.clone())
            .min()
            .unwrap_or(own);
        let (t, k) = split_entity(&on);
        ["entities", t, k].map(String::from).to_vec()
    } else if !listed_source(&e.source) {
        engine_path(store, session, who, &e.id).await?
    } else {
        std::iter::once("sources")
            .chain(e.segments())
            .map(String::from)
            .collect::<Vec<_>>()
    };
    let cites: Vec<Value> = facts
        .iter()
        .filter(|f| f.source_episodes.iter().any(|s| s == id))
        .map(fact_json)
        .collect();
    let titled =
        crate::arrivals::titled(store, session, who, &[(e.id.clone(), e.source.clone())]).await?;
    let title = titled.get(&e.id).and_then(|t| t.shown());
    // Who may read it, as its ACL names them (as an entity's page says of each record it cites).
    let readers: Vec<&String> = session
        .vis()
        .acls
        .get(&e.id)
        .into_iter()
        .flatten()
        .filter(|a| a.as_str() != crate::FORGOTTEN)
        .collect();
    let v = json!({"episode_id": e.id, "source": e.source, "path": path, "occurred_at": e.occurred_at,
                   "recorded_at": e.recorded_at, "readers": readers,
                   "title": title, "about": e.about, "body": text, "truncated": truncated, "facts": cites});
    // Naming reads only the episodes about an id the page shows ([`crate::names::of`]), so those alone are listed.
    let mut ids = vec![];
    crate::names::ids_in(&v, &mut ids);
    let ids: HashSet<String> = ids.into_iter().collect();
    let about = match ids.is_empty() {
        true => vec![],
        false => {
            episodes_kept(store, session, who, |_, about| {
                about.split(',').any(|a| ids.contains(a))
            })
            .await?
        }
    };
    crate::names::attach(store, session, who, v, &about).await
}

/// A source's page of children with each episode on it titled by what its type says it is (a call by its
/// recorder's title), else by its first line ([`crate::arrivals::Titled::shown`]).
async fn sources_titled(
    store: &Store,
    session: &Session,
    who: &Principal,
    mut listed: Value,
    eps: &[Ep],
) -> Result<Value> {
    let on_page: HashSet<&str> = listed["children"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["episode_id"].as_str())
        .collect();
    let ask: Vec<(String, String)> = eps
        .iter()
        .filter(|e| on_page.contains(e.id.as_str()))
        .map(|e| (e.id.clone(), e.source.clone()))
        .collect();
    if ask.is_empty() {
        return Ok(listed);
    }
    let titled = crate::arrivals::titled(store, session, who, &ask).await?;
    for c in listed["children"].as_array_mut().into_iter().flatten() {
        let Some(t) = c["episode_id"].as_str().and_then(|id| titled.get(id)) else {
            continue;
        };
        if let Some(name) = t.shown() {
            c["title"] = json!(name);
        }
    }
    Ok(listed)
}

/// An entity type's page of entities with each one named ([`crate::names`]) titled by its name.
async fn named(
    store: &Store,
    session: &Session,
    who: &Principal,
    mut listed: Value,
) -> Result<Value> {
    let ids: Vec<String> = listed["children"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["entity"].as_str().map(String::from))
        .filter(|e| crate::names::opaque(e))
        .collect();
    if ids.is_empty() {
        return Ok(listed);
    }
    let eps = episodes(store, session, who).await?;
    let names = crate::names::of(store, session, who, &ids, &eps).await?;
    for c in listed["children"].as_array_mut().into_iter().flatten() {
        if let Some(n) = c["entity"].as_str().and_then(|e| names.get(e)) {
            c["title"] = json!(n);
        }
    }
    Ok(listed)
}

/// The compiled skills the caller may read: (slug, document key). The routing indexes (one per audience,
/// `skills/index` or `skills/index~<hash>`) are not skills.
fn skill_keys(session: &Session, who: &Principal) -> Vec<(String, String)> {
    session
        .documents(who, crate::compile::SKILLS, None)
        .into_iter()
        .filter(|k| !crate::compile::is_index(k))
        .filter_map(|k| {
            let slug = k.strip_prefix(crate::compile::SKILLS)?.to_string();
            (!slug.is_empty() && !slug.contains('/')).then_some((slug, k))
        })
        .collect()
}

/// The routing indexes the caller may read, by name (`index`, `index~<hash>`), as document keys.
fn index_keys(session: &Session, who: &Principal) -> Vec<(String, String)> {
    session
        .documents(who, crate::compile::SKILLS, None)
        .into_iter()
        .filter(|k| crate::compile::is_index(k))
        .filter_map(|k| Some((k.strip_prefix(crate::compile::SKILLS)?.to_string(), k)))
        .collect()
}

/// `skills/…`: the routing indexes and the compiled skills, or one of them read in full.
async fn skills(
    store: &Store,
    session: &Session,
    who: &Principal,
    path: &[String],
    page: impl Fn(Vec<Value>) -> Value,
) -> Result<Value> {
    match &path[1..] {
        [] => {
            let skills = skill_keys(session, who);
            // When each skill applies, from the index lines (`- `slug`: when (`aip key`)`) of every index
            // the caller may read.
            // The indexes are read at once: each is a body read from object storage.
            let indexes = futures::future::try_join_all(index_keys(session, who).into_iter().map(
                |(name, key)| async move {
                    let doc = session.document(store, who, &key, None).await?;
                    anyhow::Ok(doc.map(|(_, at, body)| (name, at, body)))
                },
            ))
            .await?;
            crate::phases::mark("skills indexes read");
            let mut when: BTreeMap<String, String> = BTreeMap::new();
            let mut children = vec![];
            for (name, at, body) in indexes.into_iter().flatten() {
                let mut lines = 0;
                for line in String::from_utf8_lossy(&body).lines() {
                    let Some((slug, rest)) =
                        line.strip_prefix("- `").and_then(|l| l.split_once("`: "))
                    else {
                        continue;
                    };
                    lines += 1;
                    let w = rest.rsplit_once(" (`").map_or(rest, |(w, _)| w).trim();
                    when.entry(slug.to_string())
                        .or_insert_with(|| w.to_string());
                }
                children.push(
                    json!({"name": name, "kind": "skill_index", "path": ["skills", name],
                                     "count": lines, "occurred_at": at}),
                );
            }
            children.extend(skills.iter().map(|(slug, _)| {
                json!({"name": slug, "kind": "skill", "path": ["skills", slug],
                       "when": when.get(slug)})
            }));
            children.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            Ok(page(children))
        }
        [name] => {
            let key = crate::compile::skill_key(name);
            let index = crate::compile::is_index(&key);
            let Some((id, at, body)) = session.document(store, who, &key, None).await? else {
                return Err(NotFound.into());
            };
            // A skill's first line is the compiler's own record of it (`<!-- memstore skill {...} -->`).
            let text = String::from_utf8_lossy(&body);
            let markdown = match text.split_once('\n') {
                Some((first, rest)) if first.starts_with("<!-- memstore skill ") => rest,
                _ => text.as_ref(),
            };
            let mut v = json!({"path": path, "name": name,
                               "kind": if index { "skill_index" } else { "skill" },
                               "markdown": markdown, "episode_id": id, "occurred_at": at,
                               "history": history(store, session, who, &key).await?});
            // The episodes it was compiled from that the caller may read, each with its name; the rest
            // are only counted.
            if let Some((meta, _)) = crate::compile::parse_skill(&body) {
                let vis = session.vis();
                let (seen, hidden): (Vec<_>, Vec<_>) = meta
                    .sources
                    .iter()
                    .enumerate()
                    .partition(|(_, e)| vis.can_see_episode(e, who));
                v["sources"] = json!(
                    seen.iter()
                        .map(|(i, e)| json!({"episode_id": e, "name": meta.names.get(*i)}))
                        .collect::<Vec<_>>()
                );
                if !hidden.is_empty() {
                    v["sources_hidden"] = json!(hidden.len());
                }
            }
            if !index {
                let graph = session
                    .document(store, who, &crate::compile::aip_key(name), None)
                    .await?;
                v["aip"] = graph.map_or(Value::Null, |(_, _, b)| {
                    serde_json::from_slice(&b)
                        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&b).into_owned()))
                });
            }
            Ok(v)
        }
        _ => Err(NotFound.into()),
    }
}

pub(crate) fn fact_json(f: &Fact) -> Value {
    let mut v = json!({"fact_id": f.fact_id, "entity": f.entity, "predicate": f.predicate, "value": f.value,
           "valid_from": f.valid_from, "valid_to": f.valid_to, "source_episodes": f.source_episodes,
           "quote": f.quote});
    for (k, x) in [("unit", f.unit()), ("time_basis", f.time_basis.as_ref())] {
        if let Some(x) = x {
            v[k] = json!(x);
        }
    }
    if let Some(c) = crate::cite_json(f) {
        v["cite"] = c;
    }
    v
}

/// An entity id's type and key: `deal:42` is (`deal`, `42`); an id without a type has type `_`.
fn split_entity(e: &str) -> (&str, &str) {
    e.split_once(':').unwrap_or(("_", e))
}

/// Visible facts by entity (type, key).
/// A week in µs: an entity type's `named_week` counts those first recorded within one ([`TypeSum`]).
const WEEK_MICROS: i64 = 7 * 86_400 * 1_000_000;

/// What `ls entities` says of each type beside its name: how many entities it holds (`count`), how many facts they
/// hold (`facts`, each entity's `count` added up), when the newest of them was first recorded (`newest`, µs) and how
/// many were first recorded in the week before the listing was worked out (`named_week`; a kept listing answers as
/// of when it was worked out, until the memory changes).
#[derive(Default)]
struct TypeSum {
    entities: usize,
    facts: usize,
    newest: i64,
    named_week: usize,
}

fn by_entity(facts: &[Arc<Fact>]) -> BTreeMap<(&str, &str), Vec<&Fact>> {
    // Found by hash, then put in order once an entity: in order from the start, every fact was a walk down the tree.
    let mut out: HashMap<(&str, &str), Vec<&Fact>> = HashMap::new();
    for f in facts {
        out.entry(split_entity(&f.entity)).or_default().push(f);
    }
    out.into_iter().collect()
}

/// Each type's records by the source they were learned from ([`With::sources`]): a record counts once under each
/// source (the first part of its name, `slack` of `slack:C09`) of the episodes its facts cite, of `eps`, the episodes
/// the caller may read; an engine's own episodes name no source.
fn by_source(
    entities: &BTreeMap<(&str, &str), Vec<&Fact>>,
    eps: &[Ep],
) -> BTreeMap<String, BTreeMap<String, usize>> {
    let source: HashMap<&str, &str> = eps
        .iter()
        .filter(|e| listed_source(&e.source))
        .filter_map(|e| Some((e.id.as_str(), e.source.split_once(':')?.0)))
        .collect();
    let mut out: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for ((t, _), fs) in entities {
        let from: std::collections::BTreeSet<&str> = fs
            .iter()
            .flat_map(|f| f.source_episodes.iter())
            .filter_map(|e| source.get(e.as_str()).copied())
            .collect();
        for s in from {
            *out.entry(t.to_string())
                .or_default()
                .entry(s.to_string())
                .or_default() += 1;
        }
    }
    out
}

/// Every fact the caller may read, over all valid time (history included), once each: a corpus loaded
/// twice into one catalog commits each fact twice, under the same id.
/// The facts `entities/` files: every one the caller may read, a note's own among them (under `entities/note/` or
/// the thing it names).
pub(crate) async fn facts(
    store: &Store,
    session: &Session,
    who: &Principal,
) -> Result<(Vec<Arc<Fact>>, i64)> {
    // As [`Session::read_shared`]: the table's rows decoded once for every reader (kept by the store), then those
    // this reader may read, each shared rather than copied. For a kept listing, the rows of the snapshot its state
    // names or a later one ([`FACTS_READ`]).
    let (rows, of) = store
        .fact_rows_at_least(&session.scope().namespace(), facts_named())
        .await?;
    facts_were_read(of);
    // Seconds of CPU on a large org: off the async workers ([`crate::running::cpu`]).
    let many = rows.len() >= crate::running::CPU_ROWS;
    let facts = crate::running::cpu(many, || {
        let read = session.read_decoded(&rows, who, None);
        crate::phases::mark("facts read");
        once_each(read)
    });
    crate::phases::mark("facts once each");
    Ok((facts, of))
}

/// Each fact once, by id: the first of each.
pub(crate) fn once_each<F: std::borrow::Borrow<Fact>>(mut facts: Vec<F>) -> Vec<F> {
    let keep: Vec<bool> = {
        let mut seen = std::collections::HashSet::with_capacity(facts.len());
        facts
            .iter()
            .map(|f| seen.insert(&f.borrow().fact_id))
            .collect()
    };
    let mut keep = keep.into_iter();
    facts.retain(|_| keep.next().unwrap_or(false));
    facts
}

/// The advice the caller may read, each with its note's text: every page of it, not the listing's first.
async fn advice(store: &Store, session: &Session, who: &Principal) -> Result<Vec<Value>> {
    let mut req = json!({"op": "advice", "include": "text", "limit": crate::listing::MAX_ADVICE});
    let mut all = Vec::new();
    loop {
        let listed = crate::listing::advice(store, session, who, &req).await?;
        all.extend(listed["advice"].as_array().cloned().unwrap_or_default());
        match listed["cursor"].as_str() {
            Some(next) => req["cursor"] = json!(next),
            None => return Ok(all),
        }
    }
}

/// The root's folders and how many each holds as the caller reads them, by name.
type Counts = Vec<(&'static str, usize)>;

/// The root's folders, by name, as [`count_root`] lists them.
const ROOT_FOLDERS: [&str; 5] = ["advice", "entities", "sessions", "skills", "sources"];

/// How long a reader's counts are kept for certain once there are [`MAX_ROOTS`] readers: older ones go first.
const ROOT_STALE: std::time::Duration = std::time::Duration::from_secs(600);
/// How long after a count that read a part from an earlier state the next is started, at the same state.
const ROOT_AGAIN: std::time::Duration = std::time::Duration::from_secs(5);
/// Readers whose counts are kept, at most.
const MAX_ROOTS: usize = 1000;

struct RootCounts {
    /// The state they were counted at (or, while none are kept yet, are being counted at): its ledger heads and
    /// its removals ([`crate::Vis::removals`]). A loss that commits nothing (an erasure or a retention policy
    /// rewrites the tables, the heads stay) is a state of its own: the counts before it are not its counts.
    state: (Vec<String>, u64),
    /// For counts read on main as it is now, main's state with the scope's loss count and facts table read before
    /// it was pinned ([`crate::kept_answers::At`]): counts from before a loss this server counted (an erasure, a
    /// forget of a fact) are never answered after it, though neither the heads nor the removals moved.
    main: Option<crate::kept_answers::At>,
    at: std::time::Instant,
    /// None until the reader's first count is done.
    counts: Option<Counts>,
    /// Whether everything counted was of the state above ([`crate::kept_answers::of_its_state`]): counts that took the
    /// advice from a list kept from an earlier state are counted again ([`ROOT_AGAIN`]).
    whole: bool,
    /// The count under way for it, which holds the mark this points to until it ends, however it ends: counted, failed,
    /// crashed or dropped. Its own, so a count that outlives its entry says nothing of the entry made after it.
    counting: std::sync::Weak<()>,
}

/// Each reader's last root counts, by scope, whether read on main as it is now, and the reader's closure: never
/// shared between readers.
static ROOTS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, RootCounts>>,
> = std::sync::LazyLock::new(Default::default);

/// Wakes whoever waits for a reader's root counts when any reader's are kept, to look again as it did before: it says
/// nothing of whose. Not when a count fails: the next look starts it again, so that one waits its usual time.
pub(crate) static ROOT_COUNTED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The root's counts for the caller, if they are known yet. Counting reads every fact the caller may read, which
/// takes long in a large org, so it never runs on the request: the counts are kept by reader, and at the same
/// ledger state they are the same. On main as it is now, counts from an earlier state answer, however old, while
/// the new state's are counted in the background, but only while memory lost nothing since they were counted (the
/// same removals, loss count and facts generation: [`crate::kept_answers`]): past a loss they answer None, so a
/// page waiting for them (Home's) shows the new state's once counted, never what was taken away. With none kept for
/// the caller (a first visit, a restart, or a read off main whose state moved) this answers None and counts in the
/// background for a later read.
async fn root_counts(store: &Store, session: &Session, who: &Principal) -> Option<Counts> {
    let state = (session.vis().heads().to_vec(), session.vis().removals);
    let now_main = session.on_main_now();
    let main = match now_main {
        true => main_at(store, session).await,
        false => None,
    };
    let key = format!(
        "{}\n{now_main}\n{}\n{}",
        session.scope().namespace(),
        who.user(),
        who.tokens().join(",")
    );
    // Held by the count started here, if one is.
    let mark = Arc::new(());
    let mut kept = ROOTS.lock();
    let (answer, refresh) = match kept.get_mut(&key) {
        Some(c) => {
            // Lost since they were counted: a loss this server counted, or one main's state shows. Without a mark
            // to compare (a read off main, or a state not main's now), the removals alone.
            let lost = match (&c.main, &main) {
                (Some(was), Some(now)) => !was.lost_nothing(now),
                _ => c.state.1 != state.1,
            };
            // The same build of main's state, not only the same heads: built again as its tables catch up with each
            // other, the same heads can hold more ([`crate::kept_answers::At`]).
            let same_build = match (&c.main, &main) {
                (_, None) => true,
                (was, now) => was == now,
            };
            let current = c.state == state && same_build && !lost;
            let answer = if current || now_main && !lost {
                c.counts.clone()
            } else {
                None
            };
            let done = c.counts.is_some() && (c.whole || c.at.elapsed() < ROOT_AGAIN);
            let refresh = c.counting.strong_count() == 0 && !(current && done);
            if refresh {
                c.counting = Arc::downgrade(&mark);
            }
            (answer, refresh)
        }
        None => {
            keep_root(
                &mut kept,
                key.clone(),
                state.clone(),
                main.clone(),
                None,
                false,
                Arc::downgrade(&mark),
            );
            (None, true)
        }
    };
    drop(kept);
    if refresh {
        let (store, session, who) = (store.clone(), session.clone(), who.clone());
        tokio::spawn(async move {
            let _mark = mark;
            let began = std::time::Instant::now();
            // Boxed: it is large, and a spawned task's future is built on the stack before it is moved to the heap.
            let count = Box::pin(count_root(&store, &session, &who));
            let ((got, whole), timed) =
                crate::phases::timed(crate::kept_answers::of_its_state(count)).await;
            if began.elapsed() >= crate::kept_answers::SLOW_WORK {
                eprintln!(
                    "root counts of {} worked out in {} ms: {}",
                    session.scope().namespace(),
                    began.elapsed().as_millis(),
                    timed.marks
                );
            }
            match got {
                Ok(counts) => {
                    let mut kept = ROOTS.lock();
                    keep_root(
                        &mut kept,
                        key,
                        state,
                        main,
                        Some(counts),
                        whole,
                        Default::default(),
                    );
                    ROOT_COUNTED.notify_waiters();
                }
                // Counts kept from before still answer; the next read counts again. Not started while memory is
                // short: counted, not logged each time.
                Err(e) if !e.is::<crate::running::Shed>() => {
                    eprintln!("root counts: {}: {e:#}", session.scope().namespace());
                }
                Err(_) => {}
            }
        });
    }
    answer
}

/// Main's state as `session` reads it, with the scope's loss count and facts table read before it ([`At::of`]), when
/// `session` reads main's state as it is now: None when a read fails, or `session` pinned a state main has moved on
/// from since (its counts then answer by its removals alone).
///
/// [`At::of`]: crate::kept_answers::At::of
pub(crate) async fn main_at(store: &Store, session: &Session) -> Option<crate::kept_answers::At> {
    let mark = crate::kept_answers::Mark::read(store, session.scope())
        .await
        .ok()?;
    let now = store
        .lagging_visibility(session.scope(), crate::MAIN)
        .await
        .ok()?;
    std::ptr::eq(session.vis(), &*now).then(|| crate::kept_answers::At::of(mark, &now))
}

fn keep_root(
    kept: &mut std::collections::HashMap<String, RootCounts>,
    key: String,
    state: (Vec<String>, u64),
    main: Option<crate::kept_answers::At>,
    counts: Option<Counts>,
    whole: bool,
    counting: std::sync::Weak<()>,
) {
    if kept.len() >= MAX_ROOTS && !kept.contains_key(&key) {
        kept.retain(|_, c| c.at.elapsed() < ROOT_STALE);
        if kept.len() >= MAX_ROOTS {
            kept.clear();
        }
    }
    let at = std::time::Instant::now();
    kept.insert(
        key,
        RootCounts {
            state,
            main,
            at,
            counts,
            whole,
            counting,
        },
    );
}

/// Whether `sources/` lists an episode from `source`: anything but the engine's own documents
/// ([`crate::episode_types::engine_source`]), whose versions show on their own pages.
fn listed_source(source: &str) -> bool {
    !crate::episode_types::engine_source(source)
}

/// Versions of a document's history shown, at most.
const HISTORY: usize = 50;

/// Every version of document `key` the caller may read, newest first, each with when it was written and its first
/// line: a note's or a skill's history, each version readable with the `episode` op.
async fn history(
    store: &Store,
    session: &Session,
    who: &Principal,
    key: &str,
) -> Result<Vec<Value>> {
    let versions = session.versions(store, who, key).await?;
    Ok(versions
        .iter()
        .take(HISTORY)
        .map(|(id, at, body)| {
            let text = String::from_utf8_lossy(body);
            // A skill's first line is the compiler's record of it, not its title.
            let shown = match text.split_once('\n') {
                Some((first, rest)) if first.starts_with("<!-- memstore skill ") => rest,
                _ => text.as_ref(),
            };
            json!({"episode_id": id, "occurred_at": at, "title": title(shown)})
        })
        .collect())
}

/// Where the Explorer shows a version of one of the engine's own documents: the piece of advice or the skill it is a
/// version of, else the folder of its kind (`advice` for the advice index and map, `skills` for a skills index).
/// Anything else the engine wrote (a dream's, a merge's or reconcile's record) has no page and is named by its source
/// alone, under no folder.
async fn engine_path(
    store: &Store,
    session: &Session,
    who: &Principal,
    id: &str,
) -> Result<Vec<String>> {
    let Some(doc) = session.vis().document_of(id).map(str::to_string) else {
        return Ok(vec![]);
    };
    let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    if let Some(slug) = doc
        .strip_prefix(crate::compile::SKILLS)
        .or_else(|| doc.strip_prefix(crate::compile::AIP))
    {
        return Ok(match crate::compile::is_index(&doc) {
            true => strings(&["skills"]),
            false => strings(&["skills", slug]),
        });
    }
    if doc.starts_with(crate::advice::PREFIX) || doc.starts_with(crate::advice::MINE) {
        let vis = session.vis();
        let found = advice(store, session, who)
            .await?
            .into_iter()
            .find(|a| a["note_id"].as_str().and_then(|n| vis.document_of(n)) == Some(doc.as_str()));
        return Ok(match found {
            Some(a) => {
                ["space", "category", "situation"]
                    .iter()
                    .fold(strings(&["advice"]), |mut p, k| {
                        p.push(a[*k].as_str().unwrap_or_default().to_string());
                        p
                    })
            }
            None => strings(&["advice"]),
        });
    }
    Ok(vec![])
}

/// `part` of a count on a task of its own, so another part's long passes over rows ([`crate::running::cpu`] holds the
/// task it is called on) don't hold it back. It is stopped when the count is dropped or its other part fails, and what
/// it needs of the count's own task is carried here: its marks, and whether what it read was of the state counted
/// ([`crate::kept_answers::carry`]).
async fn beside<T: Send + 'static>(
    part: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let mut task = tokio::task::JoinSet::new();
    task.spawn(crate::phases::carry("", crate::kept_answers::carry(part)));
    let done = task.join_next().await.expect("one task was started");
    done.map_err(crate::crash::stopped)?
}

/// Counts the root's folders: the episodes and the facts read side by side, in a turn, and the advice beside them.
/// The advice is on a task of its own ([`beside`]): on theirs it stood still until the facts were read.
///
/// The advice is read without a turn ([`WHOLE_LISTINGS`]): it reads neither every fact nor every episode, but its
/// evidence is counted from the answer log at main's state now, so past a loss it waits for main to be built in full,
/// 10-25 s on a large org. Read in the turn, as it was, the counts of three readers held every turn for that long, and
/// each listing and Episodes page beside them waited for a build none of them needed.
async fn count_root(store: &Store, session: &Session, who: &Principal) -> Result<Counts> {
    let read_whole = async {
        // It reads every fact and every episode, as the listings do ([`Pass`], [`WHOLE_LISTINGS`]): both the pass
        // and the turn end with these reads.
        let pass = Pass::join(store, session, who).await?;
        let _turn = whole_listing_turn().await?;
        let read_eps = async {
            let eps = pass.episodes(store, session, who).await?;
            crate::phases::mark("ls episodes");
            let sources = eps.iter().filter(|e| listed_source(&e.source)).count();
            anyhow::Ok((filed(&eps, who).len(), sources))
        };
        let read_facts = async {
            let n = by_entity(&pass.facts(store, session, who).await?).len();
            crate::phases::mark("ls facts");
            anyhow::Ok(n)
        };
        tokio::try_join!(read_eps, read_facts)
    };
    let (store2, session2, who2) = (store.clone(), session.clone(), who.clone());
    let read_advice = beside(async move {
        let req = json!({"op": "advice", "limit": 1});
        let listed = crate::listing::advice(&store2, &session2, &who2, &req).await?;
        crate::phases::mark("ls advice");
        anyhow::Ok(listed["count"].as_u64().unwrap_or_default() as usize)
    });
    // The advice first: it is under way before the facts first hold this task.
    let (advice, ((sessions, sources), entities)) = tokio::try_join!(read_advice, read_whole)?;
    Ok(vec![
        ("advice", advice),
        ("entities", entities),
        ("sessions", sessions),
        ("skills", skill_keys(session, who).len()),
        ("sources", sources),
    ])
}

/// How a piece of advice stands, in a word for a list: `merged`, `held`, `served` or, served all the same, `not
/// ratified` (outcomes or people don't back it yet).
fn advice_status(a: &Value) -> &'static str {
    if !a["merged_into"].is_null() {
        "merged"
    } else if a["held"] == true || !a["withheld"].is_null() {
        "held"
    } else if !a["needs_backing"].is_null() {
        "not ratified"
    } else {
        "served"
    }
}

/// Whether an episode of `source` is one [`filed`] files for `who`: their own session records and hook notes. Tested
/// as each row lies in the table ([`episodes_sourced`]), so a listing of the sessions copies out only the caller's
/// own, not every episode they may read (hundreds of thousands on a large memory), and waits for no whole listing's
/// turn.
fn filed_rows(source: &str, who: &Principal) -> bool {
    crate::profile::author_of(source).is_some_and(|(author, rest)| {
        author.eq_ignore_ascii_case(who.user())
            && (crate::session_record_source(source).is_some()
                || rest.starts_with("session:")
                || crate::keep::hook_session_note(source))
    })
}

/// The caller's own sessions among `eps`, each with the folders it is filed under (below `sessions/`): `ended/<day>`
/// a session's record, `<harness>` what a coding session's hooks kept as it went. One entry per session, its
/// latest save: a session's conversation is kept again at every step (each a new version of one document), and its
/// record and transcript come beside it, so listing every episode showed one session dozens of times.
fn filed<'a>(eps: &'a [Ep], who: &Principal) -> Vec<(Vec<String>, &'a Ep)> {
    let me = who.user();
    let mut latest: BTreeMap<(bool, &str, &str), &Ep> = BTreeMap::new();
    for e in eps {
        let Some((author, rest)) = crate::profile::author_of(&e.source) else {
            continue;
        };
        if !author.eq_ignore_ascii_case(me) {
            continue;
        }
        // (ended, the folder's key, the session): an ended session's records by its id; a hook's note by its source.
        let key =
            if crate::session_record_source(&e.source).is_some() || rest.starts_with("session:") {
                (true, "", session_of(rest))
            } else if crate::keep::hook_session_note(&e.source) {
                (false, rest, "")
            } else {
                continue;
            };
        let held = latest.entry(key).or_insert(e);
        if (e.occurred_at, e.recorded_at, &e.id) > (held.occurred_at, held.recorded_at, &held.id) {
            *held = e;
        }
    }
    latest
        .into_iter()
        .map(|((ended, rest, _), e)| {
            let at: Vec<String> = if ended {
                vec!["ended".into(), day(e.occurred_at)]
            } else {
                // One folder per agent: the repo a session ran in says nothing about what it did.
                vec![rest.split(':').next().unwrap_or(rest).into()]
            };
            (at, e)
        })
        .collect()
}

/// The caller's own hook notes under `sessions/<harness>`, by the harness's session id they were kept for (the last
/// part of their source, which is a session row's `thread`): what a row of `/browse {op: "agent_sessions"}` opens.
pub(crate) async fn hook_notes(
    store: &Store,
    session: &Session,
    who: &Principal,
    harness: &str,
) -> Result<HashMap<String, String>> {
    let files = store.episode_files(session.scope()).await?;
    crate::phases::mark("episode files read");
    // Only the episodes [`filed`] would put in `sessions/<harness>` as the caller's own hook notes are copied out,
    // told by each row's source as it lies in the table (an episode's id is of its source, so every row of one has
    // the same): the memory's other episodes, hundreds of thousands on a large one, are passed over, not listed.
    let theirs = |source: &str| {
        crate::profile::author_of(source).is_some_and(|(author, rest)| {
            author.eq_ignore_ascii_case(who.user())
                && crate::session_record_source(source).is_none()
                && !rest.starts_with("session:")
                && crate::keep::hook_session_note(source)
                && rest.split(':').next().unwrap_or(rest) == harness
        })
    };
    let eps = crate::running::cpu(many_rows(&files), || {
        episodes_in_sourced(&files, session, who, theirs)
    });
    crate::phases::mark("episodes listed");
    Ok(filed(&eps, who)
        .into_iter()
        .filter(|(at, _)| at.len() == 1 && at[0] == harness)
        .filter_map(|(_, e)| {
            let thread = e.source.rsplit(':').next()?;
            Some((thread.to_string(), e.id.clone()))
        })
        .collect())
}

/// The session a record of it is of, from its source past its author: `memstore:session:<id>` (and its
/// `…:conversation`), `memstore:transcript:<harness>:<repo>:<id>`, or the older `session:<id>`.
fn session_of(rest: &str) -> &str {
    if let Some(r) = rest.strip_prefix(crate::TRANSCRIPT_SOURCE) {
        return r.rsplit_once(':').map_or(r, |(_, id)| id);
    }
    let r = rest
        .strip_prefix(crate::SESSION_SOURCE)
        .or_else(|| rest.strip_prefix("session:"))
        .unwrap_or(rest);
    r.split(':').next().unwrap_or(r)
}

/// `text` past the lines the memstore client opens a condensed session with, if it opens with them (`<Harness> session <id> in <repo>.`
/// and, when files changed, `Files changed: …`): they name every session alike, so its first request names it.
fn without_session_head(text: &str) -> Option<&str> {
    let (first, rest) = text.split_once('\n')?;
    let head = first
        .strip_suffix('.')
        .and_then(|l| l.split_once(" session "))
        .and_then(|(_, r)| r.split_once(" in "))
        .is_some_and(|(id, _)| {
            // A session id, as harnesses name them (a uuid, say): never a word like "notes".
            id.len() >= 8
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        });
    if !head {
        return None;
    }
    Some(match rest.split_once('\n') {
        Some((files, after)) if files.starts_with("Files changed:") => after,
        _ => rest,
    })
}

/// A note's or a session's title: its first line that says something, at most 90 characters.
pub(crate) fn title(text: &str) -> String {
    let (text, condensed) = match without_session_head(text) {
        Some(rest) => (rest, true),
        None => (text, false),
    };
    // A session's record opens with `Session <id>`, then its `Task:`: the task is what names it. A condensed
    // session is named by its first request, though the agent may have written something before it.
    let task = text
        .lines()
        .take(8)
        .find_map(|l| l.trim().strip_prefix("Task:"))
        .or_else(|| {
            condensed
                .then(|| text.lines().find_map(|l| l.trim().strip_prefix("User:")))
                .flatten()
        })
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let line = task
        .into_iter()
        .chain(
            text.lines()
                .map(|l| l.trim().trim_start_matches('#').trim())
                .map(|l| {
                    l.strip_prefix("User:")
                        .or(l.strip_prefix("Task:"))
                        .unwrap_or(l)
                        .trim()
                }),
        )
        // Not the tag that opens what the person pasted.
        .find(|l| !l.is_empty() && !l.starts_with("<pasted_content"))
        .unwrap_or_default();
    let mut title: String = line.chars().take(90).collect();
    if line.chars().count() > 90 {
        title.push('…');
    }
    title
}

/// A time's day, `YYYY-MM-DD` (UTC).
fn day(us: i64) -> String {
    chrono::DateTime::from_timestamp_micros(us)
        .map_or_else(|| "undated".into(), |t| t.format("%Y-%m-%d").to_string())
}

/// A time to the second, `YYYY-MM-DD-HHMMSS` (UTC): sorts as the times do.
fn moment(us: i64) -> String {
    chrono::DateTime::from_timestamp_micros(us).map_or_else(
        || "undated".into(),
        |t| t.format("%Y-%m-%d-%H%M%S").to_string(),
    )
}

/// The children at `path` (its root first) of a derived tree's `leaves`: a folder per next segment with how
/// many are under it, and each leaf filed right here, newest first by name (`<day>-<id8>`).
fn folder(path: &[String], leaves: &[(Vec<String>, &Ep)]) -> Result<Vec<Value>> {
    let at = &path[1..];
    let mut folders: BTreeMap<&str, (usize, i64)> = BTreeMap::new();
    let mut here = vec![];
    for (p, e) in leaves.iter().filter(|(p, _)| p.starts_with(at)) {
        match p.get(at.len()) {
            Some(s) => {
                let f = folders.entry(s).or_default();
                f.0 += 1;
                f.1 = f.1.max(e.occurred_at);
            }
            None => here.push(*e),
        }
    }
    if folders.is_empty() && here.is_empty() && !at.is_empty() {
        return Err(NotFound.into());
    }
    let mut children: Vec<Value> = folders
        .into_iter()
        .map(|(name, (n, latest))| {
            let mut p = path.to_vec();
            p.push(name.to_string());
            json!({"name": name, "kind": "folder", "path": p, "count": n, "latest": latest})
        })
        .collect();
    // Newest first, by the name a page's `after` is read against ([`newest_first`]): the name carries the time
    // to the second, so names sort as the sessions happened, not by their ids within a day.
    let mut here: Vec<(String, &Ep)> = here
        .into_iter()
        .map(|e| {
            (
                format!("{}-{}", moment(e.occurred_at), &e.id[..e.id.len().min(8)]),
                e,
            )
        })
        .collect();
    here.sort_by(|(a, x), (b, y)| (b, y.occurred_at).cmp(&(a, x.occurred_at)));
    children.extend(here.into_iter().map(|(name, e)| {
        json!({"name": name, "kind": "episode", "path": path, "episode_id": e.id, "occurred_at": e.occurred_at})
    }));
    Ok(children)
}

/// A page of sessions listed newest first ([`folder`]): `after` is the last name a page showed, and the next one
/// carries on from the older sessions past it.
fn newest_first(
    path: &[String],
    mut children: Vec<Value>,
    after: Option<&str>,
    limit: usize,
) -> Value {
    children.retain(|c| after.is_none_or(|a| c["name"].as_str().unwrap_or_default() < a));
    let more = children.len() > limit;
    children.truncate(limit);
    let next = more
        .then(|| children.last().map(|c| c["name"].clone()))
        .flatten();
    json!({"path": path, "children": children, "next": next})
}

/// Page `listed`, with each session on it titled by its first request.
async fn titled(store: &Store, scope: &Scope, mut listed: Value) -> Result<Value> {
    let ids: Vec<String> = listed["children"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["episode_id"].as_str().map(String::from))
        .collect();
    if ids.is_empty() {
        return Ok(listed);
    }
    let bodies = store.episode_bodies(scope, ids).await?;
    for c in listed["children"].as_array_mut().into_iter().flatten() {
        let Some(b) = c["episode_id"].as_str().and_then(|id| bodies.get(id)) else {
            continue;
        };
        c["title"] = json!(title(&String::from_utf8_lossy(b)));
    }
    Ok(listed)
}

/// Every committed episode the session sees that the caller may read, once each.
pub(crate) async fn episodes(store: &Store, session: &Session, who: &Principal) -> Result<Vec<Ep>> {
    let files = store.episode_files(session.scope()).await?;
    crate::phases::mark("episode files read");
    let many = files
        .values()
        .flat_map(|bs| bs.iter())
        .map(|b| b.num_rows())
        .sum::<usize>()
        >= crate::running::CPU_ROWS;
    let eps = crate::running::cpu(many, || episodes_in(&files, session, who));
    crate::phases::mark("episodes listed");
    Ok(eps)
}

/// The episodes of [`episodes`] whose source `keep` takes ([`episodes_in_sourced`]): only those are copied out.
pub(crate) async fn episodes_sourced(
    store: &Store,
    session: &Session,
    who: &Principal,
    keep: impl Fn(&str) -> bool + Send,
) -> Result<Vec<Ep>> {
    let files = store.episode_files(session.scope()).await?;
    crate::phases::mark("episode files read");
    let eps = crate::running::cpu(many_rows(&files), || {
        episodes_in_sourced(&files, session, who, keep)
    });
    crate::phases::mark("episodes listed");
    Ok(eps)
}

/// [`episodes`] of the episodes table's files as already read ([`Store::episode_files`]).
pub(crate) fn episodes_in(
    files: &std::collections::HashMap<String, Arc<Vec<arrow_array::RecordBatch>>>,
    session: &Session,
    who: &Principal,
) -> Vec<Ep> {
    episodes_in_sourced(files, session, who, |_| true)
}

/// The episodes of [`episodes_in`] whose source `keep` takes, each as [`episodes_in`] gives it (its first row the caller
/// may read). Rows are tested as they lie in the table and only those kept are copied out.
pub(crate) fn episodes_in_sourced(
    files: &std::collections::HashMap<String, Arc<Vec<arrow_array::RecordBatch>>>,
    session: &Session,
    who: &Principal,
    keep: impl Fn(&str) -> bool,
) -> Vec<Ep> {
    use arrow_array::Array;
    use arrow_array::cast::AsArray;
    use arrow_array::types::TimestampMicrosecondType;
    // Who the reader is, worked out once; an episode kept once is told by its place in the state's index.
    let reading = session.vis().reading(who);
    let mut kept: HashSet<u32> = HashSet::new();
    let mut out: Vec<Ep> = vec![];
    for b in files.values().flat_map(|bs| bs.iter()) {
        let text = |c: &str| crate::text(b, c).expect(c);
        let (commit, id, source) = (text("commit_id"), text("episode_id"), text("source"));
        let about = crate::text(b, "about");
        let time = |c: &str| {
            b.column_by_name(c)
                .expect(c)
                .as_primitive::<TimestampMicrosecondType>()
        };
        let (at, recorded) = (time("occurred_at"), time("recorded_at"));
        let when = |a: &arrow_array::TimestampMicrosecondArray, i| match a.is_null(i) {
            true => 0,
            false => a.value(i),
        };
        for i in 0..b.num_rows() {
            let e = id.value(i);
            if !keep(source.value(i)) || !reading.committed(commit.value(i)) {
                continue;
            }
            // None: not the reader's to see.
            let Some(place) = reading.sees(e) else {
                continue;
            };
            if !kept.insert(place) {
                continue;
            }
            let a = about.filter(|a| !a.is_null(i)).map_or("", |a| a.value(i));
            out.push(Ep {
                id: e.to_string(),
                source: source.value(i).to_string(),
                occurred_at: when(at, i),
                recorded_at: when(recorded, i),
                about: crate::split_list(a),
            });
        }
    }
    out.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    out
}

/// The episodes of [`episodes`] that `keep` takes, by id and `about` (as the table holds it, comma-separated).
pub(crate) async fn episodes_kept(
    store: &Store,
    session: &Session,
    who: &Principal,
    keep: impl Fn(&str, &str) -> bool,
) -> Result<Vec<Ep>> {
    let files = store.episode_files(session.scope()).await?;
    crate::phases::mark("episode files read");
    let eps = crate::running::cpu(many_rows(&files), || {
        episodes_in_where(&files, session, who, keep)
    });
    crate::phases::mark("episodes listed");
    Ok(eps)
}

/// The episodes of [`episodes_in`] that `keep` takes, each as [`episodes_in`] gives it (its first row the caller may
/// read): `keep` is asked of that row. Rows are tested as they lie in the table and only those kept are copied out,
/// so a reader that wants one episode, or the few about some ids, holds those and not a copy of every episode.
pub(crate) fn episodes_in_where(
    files: &std::collections::HashMap<String, Arc<Vec<arrow_array::RecordBatch>>>,
    session: &Session,
    who: &Principal,
    keep: impl Fn(&str, &str) -> bool,
) -> Vec<Ep> {
    use arrow_array::Array;
    use arrow_array::cast::AsArray;
    use arrow_array::types::TimestampMicrosecondType;
    let vis = session.vis();
    let batches = || files.values().flat_map(|bs| bs.iter());
    fn text<'a>(b: &'a arrow_array::RecordBatch, c: &str) -> crate::Text<'a> {
        crate::text(b, c).expect(c)
    }
    // A row's `about` as [`episodes_in`] reads it: none (null, or no such column) is empty.
    fn about<'a>(a: Option<crate::Text<'a>>, i: usize) -> &'a str {
        a.filter(|a| !a.is_null(i)).map_or("", |a| a.value(i))
    }
    let visible =
        |commit: &str, id: &str| vis.committed.contains(commit) && vis.can_see_episode(id, who);
    // The ids `keep` takes a readable row of: only these can be kept.
    let mut wanted: HashSet<&str> = HashSet::new();
    for b in batches() {
        let (commit, id) = (text(b, "commit_id"), text(b, "episode_id"));
        let on = crate::text(b, "about");
        for i in 0..b.num_rows() {
            let e = id.value(i);
            if keep(e, about(on, i)) && visible(commit.value(i), e) {
                wanted.insert(e);
            }
        }
    }
    if wanted.is_empty() {
        return vec![];
    }
    // Each wanted id's first readable row, in the order [`episodes_in`] reads them, kept if `keep` takes that row.
    let mut out: BTreeMap<&str, Option<Ep>> = BTreeMap::new();
    for b in batches() {
        let (commit, id, source) = (
            text(b, "commit_id"),
            text(b, "episode_id"),
            text(b, "source"),
        );
        let on = crate::text(b, "about");
        let time = |c: &str| {
            b.column_by_name(c)
                .expect(c)
                .as_primitive::<TimestampMicrosecondType>()
        };
        let (at, recorded) = (time("occurred_at"), time("recorded_at"));
        let when = |a: &arrow_array::TimestampMicrosecondArray, i| match a.is_null(i) {
            true => 0,
            false => a.value(i),
        };
        for i in 0..b.num_rows() {
            let e = id.value(i);
            if !wanted.contains(e) || out.contains_key(e) || !visible(commit.value(i), e) {
                continue;
            }
            let a = about(on, i);
            let ep = keep(e, a).then(|| Ep {
                id: e.to_string(),
                source: source.value(i).to_string(),
                occurred_at: when(at, i),
                recorded_at: when(recorded, i),
                about: crate::split_list(a),
            });
            out.insert(e, ep);
        }
    }
    out.into_values().flatten().collect()
}

/// Whether the episodes table as read holds enough rows that a pass over it should leave the async workers
/// ([`crate::running::cpu`]).
pub(crate) fn many_rows(
    files: &std::collections::HashMap<String, Arc<Vec<arrow_array::RecordBatch>>>,
) -> bool {
    files
        .values()
        .flat_map(|bs| bs.iter())
        .map(|b| b.num_rows())
        .sum::<usize>()
        >= crate::running::CPU_ROWS
}

/// The episodes of [`episodes_in`] that `keep` takes, by id and source: each id once, with its source. Rows are
/// tested as they lie in the table and only those kept are copied out, so a reader that wants a few (a source's, or
/// the ones a page of facts cites) doesn't pay for a copy of every episode the memory holds.
pub(crate) fn episode_sources_where(
    files: &std::collections::HashMap<String, Arc<Vec<arrow_array::RecordBatch>>>,
    session: &Session,
    who: &Principal,
    keep: impl Fn(&str, &str) -> bool,
) -> BTreeMap<String, String> {
    let vis = session.vis();
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for b in files.values().flat_map(|bs| bs.iter()) {
        // As the table cache holds them, as stored or coded ([`crate::Text`]).
        let col = |c: &str| crate::text(b, c).expect(c);
        let (commit, id, source) = (col("commit_id"), col("episode_id"), col("source"));
        for i in 0..b.num_rows() {
            let (e, s) = (id.value(i), source.value(i));
            if out.contains_key(e)
                || !keep(e, s)
                || !vis.committed.contains(commit.value(i))
                || !vis.can_see_episode(e, who)
            {
                continue;
            }
            out.insert(e.to_string(), s.to_string());
        }
    }
    out
}

/// Browsing a [`Store`]'s scopes (an inherent impl until the store moved to memstore-core).
pub(crate) trait StoreBrowse {
    async fn scopes(&self) -> Result<Vec<Scope>>;
}

impl StoreBrowse for Store {
    /// Every scope in the catalog, from its namespaces (see [`Scope::namespace`]); org and team names hold no
    /// `__`, so each namespace names one scope.
    async fn scopes(&self) -> Result<Vec<Scope>> {
        let mut out: Vec<Scope> = self
            .catalog()
            .list_namespaces(None)
            .await?
            .into_iter()
            .filter_map(|n| scope_of(&n.to_url_string()))
            .collect();
        out.sort();
        Ok(out)
    }
}

fn scope_of(ns: &str) -> Option<Scope> {
    let s = match ns.strip_prefix("memory_")? {
        "org" => Scope::Org,
        rest => match (
            rest.strip_prefix("org_"),
            rest.strip_prefix("team_"),
            rest.strip_prefix("user_"),
        ) {
            (Some(o), _, _) => match o.split_once("__team_") {
                Some((org, team)) => Scope::team(org, team).ok()?,
                None => Scope::org(o).ok()?,
            },
            (_, Some(t), _) => Scope::Team(t.into()),
            (_, _, Some(u)) => Scope::User(u.into()),
            _ => return None,
        },
    };
    (s.namespace() == ns).then_some(s)
}
