//! Filterable lists of what a scope remembers and has learned, as `POST /facts/list` and `POST /advice/list`
//! (the `facts` and `advice` ops of `/browse`, which gives them its scope and branch selection, its ACLs and its
//! metering), and of the source records it was given (the `episodes` op). Each pages with a `cursor` over a total
//! order, so pages together are the whole answer.
//!
//! `facts`: the facts the caller may read (over all valid time, once each), narrowed by any of
//! - `entity` (an id or a list), `entity_type`, `predicate` (each a string or a list: any of them);
//! - `source`: source prefixes (`mcp:remember_memory:` for conversations, `slack:`, `ampup:meeting:`): the fact
//!   cites an episode whose source starts with one of them;
//! - `tags`: the fact carries any of them;
//! - `status`: `open` (no end, or one still to come), `ended`, or `any` (default), each fact's end as the caller sees
//!   it; `valid_from`: `{gte, gt, lte, lt}`, each a time in microseconds, an RFC 3339 time or a `YYYY-MM-DD` date;
//! - `text`: a case-insensitive substring of the value or its quote;
//! - `notes: false`: without the fact each note is kept as (the facts `entities/` files);
//!
//! newest `valid_from` first (`order: "oldest"` reverses it). Each fact says which episodes it cites and their
//! sources. `limit` is 50 by default and at most 500.
//!
//! `advice`: the situations whose advice the caller may read, from their own space (`space: "mine"`), the
//! team's (`"team"`) or both (`"all"`, the default), narrowed by `category`, `situation`, `text` (a substring of
//! the situation's `when` or its note), `ratified` (an admin ratified it, or outcomes or people back its runs and it
//! is past the evidence bar: `crate::advice::team_ratified`; every note is listed and served either way, ratifying
//! is reported only), `min_helped`, `min_served` and `learned` (`{gte, gt, lte,
//! lt}` on when the note was written). With `include: "text"` each entry carries its note. A person's own
//! entries show no evidence: a tally is the team's, and counts other people's sessions. Where the scope curates
//! advice (`crate::advice_curate`), a note withheld by reward says so (`withheld`: its served runs against the rest),
//! and a situation merged into another is listed with its note's history and `merged_into`. A note an org admin wrote
//! rather than one learned from runs carries `written_by` (`crate::advice::write_admin`): the label they gave.
//!
//! `episodes`: the source records the caller may read ([`source_record`]: what a connector, an import or a program
//! filed, and text or a recording someone added in Studio; not the engine's own documents, an agent's sessions or a
//! person's own notes), each once, narrowed by any of
//! - `kind`: what a source starts with, up to its first `:` (`slack`, `github`; a string or a list: any of them);
//! - `source`: source prefixes (`slack:acme:C04`): the record's source starts with one of them;
//! - `about`: entity ids or names (a string or a list): the record is about any of them, or is a pull request, a
//!   ticket or a Slack thread whose text names one so (`mara-k`);
//! - `occurred`: `{gte, gt, lte, lt}` on when it happened, each as `valid_from`'s are;
//! - `ids`: record ids (a string or a list): these alone, of those the caller may read (what a search found);
//! - `ticket`: `{state, priority}`, each a string or a list: the tickets whose text says so (`Triage`, `Urgent`);
//! - `grouped: true`: a pull or merge request is one record: its reviews and review threads, each filed under its
//!   source, are its `parts` (their ids, oldest first), those the caller may read, and it is about whom they are;
//!
//! newest `occurred_at` first (`order: "oldest"` reverses it; `by: "recorded"` orders by when each reached memory
//! instead of when it happened). Each record says its source and kind, its title and first line, what its text `says`
//! of it ([`crate::arrivals::Says`]), the entities it is about, and how many facts the caller may read that cite it.
//! With the page come `count` (every record the filters take), `week`
//! (those of the last seven days), `latest` (the newest's time), `kinds` (how many of each kind, before `kind`
//! narrows them, so a page's tabs keep their counts) and `groups` (the sources holding the most of them, a source
//! without its last segment: a channel, a repository) and `busiest` (the accounts most of the last seven days'
//! are about, five at most). `limit` is 50 by default and at most 200. With `people: true` come `people`: everyone and
//! every company those records are about, for a list to filter by ([`Named`]).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};

use crate::browse::{bad, episode_sources_where, fact_json, once_each};
use crate::search::{Cited, Col, Filter, Lit, Op};
use crate::{Fact, Principal, Session, Store};

const LIMIT: usize = 50;
const MAX_FACTS: usize = 500;
pub(crate) const MAX_ADVICE: usize = 200;
const MAX_EPISODES: usize = 200;
/// The sources holding the most records that an `episodes` page names, at most.
const GROUPS: usize = 20;

/// Whom a page names in `people`, at most: those most records are about.
const PEOPLE: usize = 5_000;
/// The records of each of [`TEXT_KINDS`] whose text is read for whom it names, the newest: few enough bodies in all
/// that the read waits for no turn ([`crate::arrivals::titled`]), and held once read.
const PEOPLE_READ: usize = 200;
/// The kinds that say who is in them in their text alone; a call or an email is about its people by id.
const TEXT_KINDS: [&str; 4] = ["github", "gitlab", "linear", "slack"];

/// A field that is a string or a list of strings: the strings, none when it is absent.
fn strings(req: &Value, field: &str) -> Result<Vec<String>> {
    match &req[field] {
        Value::Null => Ok(vec![]),
        Value::String(s) => Ok(vec![s.clone()]),
        Value::Array(a) => a
            .iter()
            .map(|s| s.as_str().map(String::from))
            .collect::<Option<_>>()
            .ok_or_else(|| bad(format!("{field} is a string or a list of strings"))),
        _ => Err(bad(format!("{field} is a string or a list of strings"))),
    }
}

/// A time as microseconds: an integer already, an RFC 3339 time or a date.
fn micros(v: &Value, field: &str) -> Result<i64> {
    let parsed = match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => crate::query::schema::parse_time(s).map(|t| t.timestamp_micros()),
        _ => None,
    };
    parsed.ok_or_else(|| {
        bad(format!(
            "{field} is microseconds, an RFC 3339 time or a YYYY-MM-DD date"
        ))
    })
}

/// A window `{gte, gt, lte, lt}` over a time: its bounds as (op, µs).
fn window(req: &Value, field: &str) -> Result<Vec<(Op, i64)>> {
    let w = &req[field];
    if w.is_null() {
        return Ok(vec![]);
    }
    let Some(o) = w.as_object() else {
        return Err(bad(format!("{field} is {{gte, gt, lte, lt}}")));
    };
    let mut out = vec![];
    for (k, v) in o {
        let op = match k.as_str() {
            "gte" => Op::Ge,
            "gt" => Op::Gt,
            "lte" => Op::Le,
            "lt" => Op::Lt,
            _ => return Err(bad(format!("{field} is {{gte, gt, lte, lt}}"))),
        };
        out.push((op, micros(v, &format!("{field}.{k}"))?));
    }
    Ok(out)
}

fn holds(at: i64, bounds: &[(Op, i64)]) -> bool {
    bounds.iter().all(|(op, t)| match op {
        Op::Ge => at >= *t,
        Op::Gt => at > *t,
        Op::Le => at <= *t,
        Op::Lt => at < *t,
        Op::Ne => at != *t,
    })
}

fn limit(req: &Value, max: usize) -> Result<usize> {
    match &req["limit"] {
        Value::Null => Ok(LIMIT),
        v => v
            .as_u64()
            .filter(|n| *n >= 1)
            .map(|n| (n as usize).min(max))
            .ok_or_else(|| bad("limit is a positive integer")),
    }
}

/// The cursor a request continues from: `<time>:<id>`, the last entry of the previous page.
fn cursor(req: &Value) -> Result<Option<(i64, String)>> {
    match &req["cursor"] {
        Value::Null => Ok(None),
        Value::String(c) => c
            .split_once(':')
            .and_then(|(t, id)| Some((t.parse().ok()?, id.to_string())))
            .map(Some)
            .ok_or_else(|| bad("cursor is one a previous page returned")),
        _ => Err(bad("cursor is one a previous page returned")),
    }
}

/// A day, in µs: `facts {by_day: true}` counts by UTC day.
const DAY_MICROS: i64 = 86_400_000_000;

/// `facts`: see the module's description.
pub async fn facts(
    store: &Store,
    session: &Session,
    who: &Principal,
    req: &Value,
) -> Result<Value> {
    let (entities, types, predicates, prefixes, tags) = (
        strings(req, "entity")?,
        strings(req, "entity_type")?,
        strings(req, "predicate")?,
        strings(req, "source")?,
        strings(req, "tags")?,
    );
    let status = req["status"].as_str().unwrap_or("any");
    if !["open", "ended", "any"].contains(&status) {
        return Err(bad("status is open, ended or any"));
    }
    let oldest = match req["order"].as_str() {
        None | Some("newest") => false,
        Some("oldest") => true,
        Some(_) => return Err(bad("order is newest or oldest")),
    };
    let from = window(req, "valid_from")?;
    let text = req["text"].as_str().map(str::to_lowercase);
    // `notes: false`: the facts `entities/` files, without the one each note is kept as ([`crate::is_note_fact`]).
    let notes = req["notes"].as_bool() != Some(false);
    let (limit, after) = (limit(req, MAX_FACTS)?, cursor(req)?);

    // The episodes table as read, for the sources filter and to say what each fact on the page cites: only the
    // episodes those need are taken from it ([`episode_sources_where`]), not every one the memory holds.
    let files = store.episode_files(session.scope()).await?;
    crate::phases::mark("episode files read");
    let many_episodes = crate::browse::many_rows(&files);

    // Narrowed by nothing but when the facts began.
    let only_dated = !from.is_empty()
        && predicates.is_empty()
        && entities.is_empty()
        && tags.is_empty()
        && prefixes.is_empty();
    // What the index can narrow on goes into one filter; the rest is checked on what comes back.
    let mut all = vec![];
    if !predicates.is_empty() {
        all.push(Filter::In(
            Col::Predicate,
            predicates.iter().cloned().map(Lit::Str).collect(),
        ));
    }
    if !entities.is_empty() {
        all.push(Filter::In(
            Col::Entity,
            entities.iter().cloned().map(Lit::Str).collect(),
        ));
    }
    if !tags.is_empty() {
        all.push(Filter::Or(
            tags.iter()
                .map(|t| Filter::Contains(Col::Tags, format!(",{t},")))
                .collect(),
        ));
    }
    for (op, t) in &from {
        all.push(Filter::Cmp(Col::ValidFrom, *op, Lit::Int(*t)));
    }
    // A source no episode the caller may read came from: none of its facts can be read.
    let mut no_source = false;
    if !prefixes.is_empty() {
        let ids: BTreeSet<String> = crate::running::cpu(many_episodes, || {
            episode_sources_where(&files, session, who, |_, s| {
                prefixes.iter().any(|p| s.starts_with(p.as_str()))
            })
        })
        .into_keys()
        .collect();
        crate::phases::mark("source episodes found");
        no_source = ids.is_empty();
        all.push(Filter::Cites(Cited {
            label: format!("source {}", prefixes.join(" ")),
            ids: Arc::new(ids),
        }));
    }
    // With nothing to narrow on, a page reads every fact the caller may: a listing of every fact as the Explorer's
    // are, so it waits its turn as they do ([`crate::browse::whole_listing_turn`]), and holds each fact shared with
    // the store's decoded rows rather than a copy of every one ([`Session::read_shared`]).
    let (found, _turn): (Vec<Arc<Fact>>, _) = if no_source {
        (vec![], None)
    } else if all.is_empty() {
        let turn = crate::browse::whole_listing_turn().await?;
        let rows = store.fact_rows(&session.scope().namespace()).await?;
        let found = crate::running::cpu(rows.len() >= crate::running::CPU_ROWS, || {
            session.read_decoded(&rows, who, None)
        });
        (found, Some(turn))
    } else if only_dated && store.fact_rows_held(&session.scope().namespace()) {
        // The index would read a month of facts from storage, hundreds of requests for each reader's Home, each time
        // it is worked out. Where every fact is in memory already, they are picked out of those.
        let rows = store.fact_rows(&session.scope().namespace()).await?;
        let found = crate::running::cpu(rows.len() >= crate::running::CPU_ROWS, || {
            session.read_decoded_where(&rows, who, None, |f| holds(f.valid_from, &from))
        });
        (found, None)
    } else {
        let found = session
            .read_where(store, who, &Filter::And(all), None)
            .await?;
        (found.into_iter().map(Arc::new).collect(), None)
    };
    crate::phases::mark("facts read");
    // What follows passes over every fact read, seconds of CPU on a large org (Home's week reads a month of them), and
    // over the episodes table for the page's sources: off the async workers ([`crate::running::cpu`]).
    let many = found.len() >= crate::running::CPU_ROWS || many_episodes;
    let page = crate::running::cpu(many, || {
        page_of(
            found, session, who, req, &files, notes, &types, &text, status, oldest, &after, limit,
        )
    });
    crate::phases::mark("page cut");
    page
}

/// [`facts`]' page of `found`, on this thread.
#[allow(clippy::too_many_arguments)]
fn page_of(
    found: Vec<Arc<Fact>>,
    session: &Session,
    who: &Principal,
    req: &Value,
    files: &HashMap<String, Arc<Vec<arrow_array::RecordBatch>>>,
    notes: bool,
    types: &[String],
    text: &Option<String>,
    status: &str,
    oldest: bool,
    after: &Option<(i64, String)>,
    limit: usize,
) -> Result<Value> {
    let type_of = |f: &Fact| {
        f.entity_type
            .as_deref()
            .map(String::from)
            .unwrap_or_else(|| f.entity.split_once(':').map_or("_", |(t, _)| t).to_string())
    };
    // Not narrowed on in the index: a fact's row has only the end it was written with, not one set since
    // ([`crate::Vis::valid_to`]), which `found` has.
    let now = crate::now_micros();
    let mut facts: Vec<Arc<Fact>> = once_each(found)
        .into_iter()
        .filter(|f| {
            let ended = f.valid_to.is_some_and(|t| t <= now);
            status == "any" || ended == (status == "ended")
        })
        .filter(|f| notes || !crate::is_note_fact(f))
        .filter(|f| types.is_empty() || types.contains(&type_of(f)))
        .filter(|f| {
            text.as_ref().is_none_or(|t| {
                f.value.to_lowercase().contains(t)
                    || f.quote
                        .as_ref()
                        .is_some_and(|q| q.to_lowercase().contains(t))
            })
        })
        .collect();
    let total = facts.len();
    // `by_day: true`: how many of them took effect on each day (UTC), oldest first, before the page is cut: Home's
    // chart of the month, without the facts themselves.
    let by_day = (req["by_day"].as_bool() == Some(true)).then(|| {
        let mut days: BTreeMap<i64, u64> = BTreeMap::new();
        for f in &facts {
            *days
                .entry(f.valid_from.div_euclid(DAY_MICROS) * DAY_MICROS)
                .or_default() += 1;
        }
        days.into_iter()
            .map(|(d, n)| json!([d, n]))
            .collect::<Vec<_>>()
    });
    // A total order: newest first (or oldest), ties by id.
    let order = |a: &Arc<Fact>, b: &Arc<Fact>| {
        let by_time = if oldest {
            a.valid_from.cmp(&b.valid_from)
        } else {
            b.valid_from.cmp(&a.valid_from)
        };
        by_time.then_with(|| a.fact_id.cmp(&b.fact_id))
    };
    if let Some((t, id)) = after {
        // The cursor's id is the client's text: converted once, it orders as that text does.
        let id = &crate::FactId::from(id);
        facts.retain(|f| {
            let key = (f.valid_from, &f.fact_id);
            let at = (*t, id);
            if oldest {
                key > at
            } else {
                key.0 < at.0 || (key.0 == at.0 && key.1 > at.1)
            }
        });
    }
    // Only the page (and one past it, to know there is more) is sorted: sorting every fact in a scope of
    // hundreds of thousands was most of what a page cost.
    if facts.len() > limit + 1 {
        facts.select_nth_unstable_by(limit, order);
        facts.truncate(limit + 1);
    }
    facts.sort_by(order);
    let more = facts.len() > limit;
    facts.truncate(limit);
    let next = more
        .then(|| {
            facts
                .last()
                .map(|f| format!("{}:{}", f.valid_from, f.fact_id))
        })
        .flatten();
    // The sources of the episodes the page cites, those the caller may read.
    let cited: HashSet<&str> = facts
        .iter()
        .flat_map(|f| f.source_episodes.iter().map(|s| s.as_str()))
        .collect();
    let eps = episode_sources_where(files, session, who, |e, _| cited.contains(e));
    let page: Vec<Value> = facts
        .iter()
        .map(|f| {
            let mut v = fact_json(f);
            v["entity_type"] = json!(type_of(f));
            v["tags"] = json!(f.tags);
            if let Some(o) = session.vis().fact_origin(f) {
                v["origin"] = json!(o.name());
            }
            // How many independent sources say it (`crate::corroboration`): its own and those that stated it again.
            v["corroboration"] = json!(crate::corroboration::count(&[session.vis()], who, &[f]));
            v["sources"] = json!(
                f.source_episodes
                    .iter()
                    .map(|id| json!({"episode_id": id, "source": eps.get(id.as_str())}))
                    .collect::<Vec<_>>()
            );
            v
        })
        .collect();
    let mut out = json!({"facts": page, "count": total, "cursor": next});
    if let Some(d) = by_day {
        out["by_day"] = json!(d);
    }
    Ok(out)
}

/// Whether an episode from `source` is a source record, one `episodes` lists: what a connector, an import or a
/// program with a service key filed, and text or a recording someone added in Studio. Not the engine's own documents
/// ([`crate::episode_types::engine_source`]), a trace of served advice or an imported skill, nor what a person's agent
/// wrote under their name: their sessions' records, transcripts and notes, which the sessions and facts pages show.
pub fn source_record(source: &str) -> bool {
    if crate::episode_types::engine_source(source)
        || source.starts_with(crate::advice_traces::SOURCE)
        || source.starts_with(crate::skill_review::IMPORT_SOURCE)
    {
        return false;
    }
    match crate::profile::author_of(source) {
        Some((author, rest)) => {
            crate::origin::learned(rest)
                || crate::origin::recorded(rest)
                || (author.starts_with("key:") && crate::profile::is_note(rest))
        }
        // Anything else under the remembered-note prefix is the server's own filing (a shared fact's record).
        None => !source.starts_with(crate::REMEMBER_SOURCE),
    }
}

/// A source without its last segment: the channel a thread is in (`slack:acme:C04` of `slack:acme:C04:1727.1`), the
/// repository a pull request is in (`github:acme/api` of `github:acme/api#12`). Segments end at `:`, `/` or `#`, as
/// connectors write them. A source of one segment is its own group.
fn group_of(source: &str) -> &str {
    match source
        .trim_end_matches([':', '/', '#'])
        .rfind([':', '/', '#'])
    {
        Some(i) if i > 0 => &source[..i],
        _ => source,
    }
}

/// How `episodes` orders its records: by when each reached memory rather than when it happened, and oldest first
/// rather than newest.
#[derive(Clone, Copy)]
struct EpisodeOrder {
    recorded: bool,
    oldest: bool,
}

/// The accounts named as the week's busiest, at most: a page that counts an email exchange once picks among them.
const BUSIEST: usize = 5;

/// What [`episodes`] reads from the episodes table for one request, before its page is titled.
struct EpisodePage {
    page: Vec<crate::browse::Ep>,
    count: usize,
    week: usize,
    latest: Option<i64>,
    kinds: Vec<Value>,
    groups: Vec<Value>,
    /// The accounts most of the last seven days' records are about, most first, at most [`BUSIEST`].
    busiest: Vec<String>,
    next: Option<String>,
}

/// Whom the records a list takes are about: each person, contact, account and deal by id, with how many records are
/// about them and when the newest happened; and whom a pull request, a ticket or a Slack thread names in its text
/// alone, by that name, over the newest [`PEOPLE_READ`] of each kind. All from records the caller may read: someone
/// only another's records name isn't here.
struct Named {
    by_id: HashMap<String, (usize, i64)>,
    /// The records whose text is read, by the record of the list each is of (itself, or the request it is a part of).
    read: Vec<(String, crate::browse::Ep)>,
}

impl Named {
    fn of(taken: &[&crate::browse::Ep], parts: &Parts<'_>, kinds: &[String]) -> Named {
        let mut by_id: HashMap<String, (usize, i64)> = HashMap::new();
        let mut text: BTreeMap<&str, Vec<&crate::browse::Ep>> = BTreeMap::new();
        for e in taken {
            let kind = crate::arrivals::kind_of(&e.source);
            if !kinds.is_empty() && !kinds.contains(&kind) {
                continue;
            }
            // Once a record, however many of its parts are about them.
            let about: BTreeSet<&str> = whole(e, parts)
                .flat_map(|e| e.about.iter().map(String::as_str))
                .filter(|a| {
                    a.split_once(':').is_some_and(|(t, _)| {
                        ["person", "rep", "contact", "account", "deal"].contains(&t)
                    })
                })
                .collect();
            for a in about {
                match by_id.get_mut(a) {
                    Some(at) => *at = (at.0 + 1, at.1.max(e.occurred_at)),
                    None => drop(by_id.insert(a.to_string(), (1, e.occurred_at))),
                }
            }
            if let Some(k) = TEXT_KINDS.iter().find(|k| **k == kind) {
                text.entry(k).or_default().push(e);
            }
        }
        let mut read = vec![];
        for (_, mut eps) in text {
            eps.sort_by(|a, b| (b.occurred_at, &b.id).cmp(&(a.occurred_at, &a.id)));
            let of = eps.into_iter().flat_map(|e| {
                whole(e, parts).map(|p| {
                    let mut p = p.clone();
                    // When the record of the list happened, as `latest` says of the others.
                    p.occurred_at = e.occurred_at;
                    (e.id.clone(), p)
                })
            });
            read.extend(of.take(PEOPLE_READ));
        }
        Named { by_id, read }
    }

    /// `[{id, name?, company?, count, latest}]`, those most records are about first. `id` is what the list's `about`
    /// takes: an entity id, or the name itself where the text gives no id the record is about.
    async fn people(self, store: &Store, session: &Session, who: &Principal) -> Result<Value> {
        let ask: Vec<(String, String)> = (self.read.iter())
            .map(|(_, e)| (e.id.clone(), e.source.clone()))
            .collect();
        let read = crate::arrivals::titled(store, session, who, &ask).await?;
        crate::phases::mark("people read");
        let mut names: HashMap<&str, &str> = HashMap::new();
        // A name's records, each once.
        let mut by_name: HashMap<&str, (HashSet<&str>, i64, bool)> = HashMap::new();
        for (of, e) in &self.read {
            let Some(says) = read.get(&e.id).map(|t| &t.says) else {
                continue;
            };
            for p in says.people.iter().filter(|p| !p.name.is_empty()) {
                match p.id.as_deref().filter(|id| self.by_id.contains_key(*id)) {
                    Some(id) => drop(names.entry(id).or_insert(&p.name)),
                    None => {
                        let at = by_name.entry(&p.name).or_insert_with(|| {
                            (
                                HashSet::new(),
                                i64::MIN,
                                says.customer.as_ref() == Some(&p.name),
                            )
                        });
                        at.0.insert(of);
                        at.1 = at.1.max(e.occurred_at);
                    }
                }
            }
        }
        let mut all: Vec<(&str, Option<&str>, bool, usize, i64)> = (self.by_id.iter())
            .map(|(id, (n, latest))| {
                (
                    id.as_str(),
                    names.get(id.as_str()).copied(),
                    false,
                    *n,
                    *latest,
                )
            })
            .chain((by_name.iter()).map(|(name, (of, latest, company))| {
                (*name, Some(*name), *company, of.len(), *latest)
            }))
            .collect();
        all.sort_by_key(|(id, _, _, n, latest)| (Reverse(*n), Reverse(*latest), *id));
        let row = |(id, name, company, count, latest): (&str, Option<&str>, bool, usize, i64)| {
            let mut v = json!({"id": id, "count": count, "latest": latest});
            if let Some(name) = name {
                v["name"] = json!(name);
            }
            if company {
                v["company"] = json!(true);
            }
            v
        };
        Ok(all.into_iter().take(PEOPLE).map(row).collect())
    }
}

/// The further parts of each record a list keeps one of ([`one_each`]), by its id.
type Parts<'a> = HashMap<&'a str, Vec<&'a crate::browse::Ep>>;

/// `eps` with each pull or merge request once, and its further parts by the id of the one kept: the request
/// itself (its newest text), else a review thread (whose heading carries the request's title), else what there is.
fn one_each(eps: Vec<&crate::browse::Ep>) -> (Vec<&crate::browse::Ep>, Parts<'_>) {
    let mut out = vec![];
    let mut pulls: BTreeMap<String, Vec<&crate::browse::Ep>> = BTreeMap::new();
    for e in eps {
        // Code's alone, and by number (`#12`, `#!12`): a `#` elsewhere is a channel's name, or a repository's skill file.
        let code = e.source.starts_with("github:") || e.source.starts_with("gitlab:");
        let number = e
            .source
            .split_once('#')
            .map(|(_, n)| n.trim_start_matches('!'));
        match code && number.is_some_and(|n| n.starts_with(|c: char| c.is_ascii_digit())) {
            true => {
                let pull = crate::compile::record(&e.source).to_string();
                pulls.entry(pull).or_default().push(e);
            }
            false => out.push(e),
        }
    }
    let mut parts = HashMap::new();
    for (pull, mut of) in pulls {
        of.sort_by(|a, b| {
            (a.occurred_at, &a.source, &a.id).cmp(&(b.occurred_at, &b.source, &b.id))
        });
        let best = |e: &crate::browse::Ep| {
            (
                e.source == pull,
                e.source[pull.len()..].starts_with("/thread/"),
            )
        };
        let Some(kept) = (0..of.len()).max_by_key(|i| best(of[*i])) else {
            continue;
        };
        let kept = of.remove(kept);
        if !of.is_empty() {
            parts.insert(kept.id.as_str(), of);
        }
        out.push(kept);
    }
    (out, parts)
}

/// A record and its parts: a pull request is about whom any of them is.
fn whole<'a>(
    e: &'a crate::browse::Ep,
    parts: &'a Parts<'_>,
) -> impl Iterator<Item = &'a crate::browse::Ep> {
    std::iter::once(e).chain(parts.get(e.id.as_str()).into_iter().flatten().copied())
}

/// `episodes`: see the module's description.
pub async fn episodes(
    store: &Store,
    session: &Session,
    who: &Principal,
    req: &Value,
) -> Result<Value> {
    let kinds: Vec<String> = strings(req, "kind")?
        .into_iter()
        .map(|k| k.to_lowercase())
        .collect();
    let prefixes = strings(req, "source")?;
    let about = strings(req, "about")?;
    let ids = strings(req, "ids")?;
    let occurred = window(req, "occurred")?;
    let ticket = &req["ticket"];
    if !ticket.is_null() && !ticket.is_object() {
        return Err(bad("ticket is {state, priority}"));
    }
    let (states, priorities) = (strings(ticket, "state")?, strings(ticket, "priority")?);
    let grouped = match &req["grouped"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        _ => return Err(bad("grouped is true or false")),
    };
    let wants_people = match &req["people"] {
        Value::Null => false,
        Value::Bool(b) => *b,
        _ => return Err(bad("people is true or false")),
    };
    let order = EpisodeOrder {
        oldest: match &req["order"] {
            Value::Null => false,
            v => match v.as_str() {
                Some("newest") => false,
                Some("oldest") => true,
                _ => return Err(bad("order is newest or oldest")),
            },
        },
        recorded: match &req["by"] {
            Value::Null => false,
            v => match v.as_str() {
                Some("occurred") => false,
                Some("recorded") => true,
                _ => return Err(bad("by is occurred or recorded")),
            },
        },
    };
    // An entity id has its type before a `:`; anything else is a name.
    let names: HashSet<String> = about
        .iter()
        .filter(|a| !a.contains(':'))
        .map(|a| a.to_lowercase())
        .collect();
    let limit = limit(req, MAX_EPISODES)?;
    let after = cursor(req)?;
    // Every record the caller may read is passed over, once for the lists of them asked for side by side
    // ([`crate::browse::Pass`]: the page asks for several at once). It waits its turn as a listing of every source does
    // ([`crate::browse::whole_listing_turn`]), having joined the pass before, so one waiting keeps what was read.
    let pass = crate::browse::Pass::join(store, session, who).await?;
    let mut _turn = Some(crate::browse::whole_listing_turn().await?);
    let records = pass.records(store, session, who).await?;
    let big = records.len() >= crate::running::CPU_ROWS;
    let now = crate::now_micros();
    // Taken by reference: only the page's own records are copied ([`episode_page`]).
    let mut taken: Vec<&crate::browse::Ep> = crate::running::cpu(big, || {
        (records.iter())
            .filter(|e| prefixes.is_empty() || prefixes.iter().any(|p| e.source.starts_with(p)))
            .filter(|e| ids.is_empty() || ids.contains(&e.id))
            .collect()
    });
    // A ticket's state and a person's name are in records' text, which may be every ticket's: not read while other
    // listings wait for this one's turn.
    let of_tickets = !states.is_empty() || !priorities.is_empty();
    let reads_text = of_tickets || !names.is_empty();
    if reads_text {
        _turn = None;
    }
    let ask = |of: &mut dyn Iterator<Item = &crate::browse::Ep>| -> Vec<(String, String)> {
        of.map(|e| (e.id.clone(), e.source.clone())).collect()
    };
    if of_tickets {
        taken.retain(|e| {
            crate::arrivals::kind_of(&e.source) == "linear" && holds(e.occurred_at, &occurred)
        });
        let says = |asked: &[String], said: &Option<String>| {
            asked.is_empty() || said.as_ref().is_some_and(|s| asked.contains(s))
        };
        let read =
            crate::arrivals::titled(store, session, who, &ask(&mut taken.iter().copied())).await?;
        crate::phases::mark("tickets read");
        taken.retain(|e| {
            read.get(&e.id).is_some_and(|t| {
                says(&states, &t.says.state) && says(&priorities, &t.says.priority)
            })
        });
    }
    let (mut taken, parts) = crate::running::cpu(big, || {
        let (mut taken, parts) = match grouped {
            true => one_each(taken),
            false => (taken, HashMap::new()),
        };
        taken.retain(|e| holds(e.occurred_at, &occurred));
        (taken, parts)
    });
    if !about.is_empty() {
        // Those kinds say who is in them in their text alone; a call or an email is about its people by id.
        let named = match names.is_empty() {
            true => HashMap::new(),
            false => {
                let mut of = taken
                    .iter()
                    .flat_map(|e| whole(e, &parts))
                    .filter(|e| TEXT_KINDS.contains(&crate::arrivals::kind_of(&e.source).as_str()));
                crate::arrivals::titled(store, session, who, &ask(&mut of)).await?
            }
        };
        let names_one = |e: &crate::browse::Ep| {
            named.get(&e.id).is_some_and(|t| {
                let mut people = t.says.people.iter();
                people.any(|p| names.contains(&p.name.to_lowercase()))
            })
        };
        taken.retain(|e| {
            whole(e, &parts).any(|e| names_one(e) || e.about.iter().any(|a| about.contains(a)))
        });
    }
    if reads_text {
        _turn = Some(crate::browse::whole_listing_turn().await?);
    }
    let (named, read) = crate::running::cpu(big, || {
        let named = wants_people.then(|| Named::of(&taken, &parts, &kinds));
        (
            named,
            episode_page(taken, &kinds, order, &after, limit, now),
        )
    });
    // What follows reads the page's bodies and its facts' index, which may wait on storage: no pass over every record.
    drop(_turn);
    crate::phases::mark("episodes listed");
    let people = match named {
        Some(n) => Some(n.people(store, session, who).await?),
        None => None,
    };
    // The page's titles (held once per server: only one not read before has its body read) and the facts citing
    // its records, those the caller may read.
    let ask: Vec<(String, String)> = read
        .page
        .iter()
        .map(|e| (e.id.clone(), e.source.clone()))
        .collect();
    let ids: BTreeSet<String> = read.page.iter().map(|e| e.id.clone()).collect();
    let citing = async {
        if ids.is_empty() {
            return anyhow::Ok(vec![]);
        }
        let cites = Filter::Cites(Cited {
            label: "episodes page".into(),
            ids: Arc::new(ids.clone()),
        });
        session.read_where(store, who, &cites, None).await
    };
    let (titled, citing) =
        tokio::try_join!(crate::arrivals::titled(store, session, who, &ask), citing)?;
    crate::phases::mark("page titled");
    let mut cited: HashMap<&str, usize> = HashMap::new();
    let citing = once_each(citing);
    for f in &citing {
        for e in f
            .source_episodes
            .iter()
            .filter(|e| ids.contains(e.as_str()))
        {
            *cited.entry(e.as_str()).or_default() += 1;
        }
    }
    let rows: Vec<Value> = read
        .page
        .iter()
        .map(|e| {
            let t = titled.get(&e.id);
            let title = t.and_then(|t| t.shown());
            // Its first line, where its title is its type's own (a call's recorder title) and says something else.
            let line = t
                .filter(|t| t.named.is_some() && !t.title.is_empty())
                .map(|t| t.title.clone())
                .filter(|l| title.as_ref() != Some(l));
            json!({"episode_id": e.id, "source": e.source, "kind": crate::arrivals::kind_of(&e.source),
                   "title": title, "line": line, "says": t.map(|t| &t.says),
                   "parts": parts.get(e.id.as_str()).map(|of| of.iter().map(|p| &p.id).collect::<Vec<_>>()),
                   "occurred_at": e.occurred_at, "recorded_at": e.recorded_at,
                   "about": e.about, "facts": cited.get(e.id.as_str()).copied().unwrap_or(0)})
        })
        .collect();
    let out = json!({"episodes": rows, "count": read.count, "week": read.week, "latest": read.latest,
                     "kinds": read.kinds, "groups": read.groups, "cursor": read.next,
                     "busiest": (!read.busiest.is_empty()).then(|| json!({"about": read.busiest})),
                     "people": people});
    // An entity a record is about is named by its `_name` fact, else by a record of it on this page.
    crate::names::attach(store, session, who, out, &read.page).await
}

/// [`episodes`]' page of `taken` (the source records its other filters take), on this thread.
fn episode_page(
    taken: Vec<&crate::browse::Ep>,
    kinds: &[String],
    order: EpisodeOrder,
    after: &Option<(i64, String)>,
    limit: usize,
    now: i64,
) -> EpisodePage {
    let mut eps: Vec<(String, &crate::browse::Ep)> = taken
        .into_iter()
        .map(|e| (crate::arrivals::kind_of(&e.source), e))
        .collect();
    // How many of each kind, before `kind` narrows them: most first, ties by name.
    let mut by_kind: BTreeMap<&str, (usize, i64)> = BTreeMap::new();
    for (k, e) in &eps {
        let at = by_kind.entry(k.as_str()).or_insert((0, i64::MIN));
        at.0 += 1;
        at.1 = at.1.max(e.occurred_at);
    }
    let mut by_kind: Vec<(&str, (usize, i64))> = by_kind.into_iter().collect();
    by_kind.sort_by_key(|(k, (n, _))| (Reverse(*n), *k));
    let kinds_json: Vec<Value> = by_kind
        .into_iter()
        .map(|(k, (n, latest))| json!({"kind": k, "count": n, "latest": latest}))
        .collect();
    eps.retain(|(k, _)| kinds.is_empty() || kinds.contains(k));
    let count = eps.len();
    let week = eps
        .iter()
        .filter(|(_, e)| e.occurred_at >= now - 7 * DAY_MICROS)
        .count();
    let mut accounts: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, e) in eps
        .iter()
        .filter(|(_, e)| (now - 7 * DAY_MICROS..=now).contains(&e.occurred_at))
    {
        for a in e.about.iter().filter(|a| a.starts_with("account:")) {
            *accounts.entry(a.as_str()).or_default() += 1;
        }
    }
    let mut accounts: Vec<(&str, usize)> = accounts.into_iter().collect();
    accounts.sort_by_key(|(a, n)| (Reverse(*n), *a));
    let busiest = accounts
        .into_iter()
        .take(BUSIEST)
        .map(|(a, _)| a.to_string())
        .collect();
    let latest = eps.iter().map(|(_, e)| e.occurred_at).max();
    let mut by_group: HashMap<&str, usize> = HashMap::new();
    for (_, e) in &eps {
        *by_group.entry(group_of(&e.source)).or_default() += 1;
    }
    let mut by_group: Vec<(&str, usize)> = by_group.into_iter().collect();
    by_group.sort_by_key(|(g, n)| (Reverse(*n), *g));
    let groups: Vec<Value> = by_group
        .into_iter()
        .take(GROUPS)
        .map(|(g, n)| json!({"source": g, "count": n}))
        .collect();
    // A total order: by the time the order names (newest first, or oldest), ties by id.
    let at = |e: &crate::browse::Ep| match order.recorded {
        true => e.recorded_at,
        false => e.occurred_at,
    };
    let oldest = order.oldest;
    let ordered = |a: &crate::browse::Ep, b: &crate::browse::Ep| {
        let by_time = if oldest {
            at(a).cmp(&at(b))
        } else {
            at(b).cmp(&at(a))
        };
        by_time.then_with(|| a.id.cmp(&b.id))
    };
    let mut eps: Vec<&crate::browse::Ep> = eps.into_iter().map(|(_, e)| e).collect();
    if let Some((t, id)) = after {
        eps.retain(|e| {
            let key = (at(e), &e.id);
            if oldest {
                key > (*t, id)
            } else {
                key.0 < *t || (key.0 == *t && key.1 > id)
            }
        });
    }
    // Only the page (and one past it, to know there is more) is sorted, as [`page_of`] does.
    if eps.len() > limit + 1 {
        eps.select_nth_unstable_by(limit, |a, b| ordered(a, b));
        eps.truncate(limit + 1);
    }
    eps.sort_by(|a, b| ordered(a, b));
    let more = eps.len() > limit;
    eps.truncate(limit);
    let next = more
        .then(|| eps.last().map(|e| format!("{}:{}", at(e), e.id)))
        .flatten();
    EpisodePage {
        page: eps.into_iter().cloned().collect(),
        count,
        week,
        latest,
        kinds: kinds_json,
        groups,
        busiest,
        next,
    }
}

/// `advice`: see the module's description.
pub async fn advice(
    store: &Store,
    session: &Session,
    who: &Principal,
    req: &Value,
) -> Result<Value> {
    let space = req["space"].as_str().unwrap_or("all");
    if !["mine", "team", "all"].contains(&space) {
        return Err(bad("space is mine, team or all"));
    }
    let (categories, situations) = (strings(req, "category")?, strings(req, "situation")?);
    let text = req["text"].as_str().map(str::to_lowercase);
    let ratified = match &req["ratified"] {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        _ => return Err(bad("ratified is true or false")),
    };
    let count = |field: &str| -> Result<usize> {
        match &req[field] {
            Value::Null => Ok(0),
            v => v
                .as_u64()
                .map(|n| n as usize)
                .ok_or_else(|| bad(format!("{field} is a whole number"))),
        }
    };
    let (min_helped, min_served) = (count("min_helped")?, count("min_served")?);
    let learned = window(req, "learned")?;
    let with_text = match req["include"].as_str() {
        None => false,
        Some("text") => true,
        Some(_) => return Err(bad("include is text")),
    };
    let (limit, after) = (limit(req, MAX_ADVICE)?, cursor(req)?);

    let mut entries: Vec<(i64, Value)> = vec![];
    let mut add = |space: &str,
                   l: &crate::advice::Listed,
                   evidence: Option<&crate::sessions::Tally>,
                   ratified_now: bool| {
        let at = l.note.as_ref().map_or(0, |(_, at, _)| *at);
        // As an agent is served it: item ids and their basis metadata are no part of what it says.
        let note = crate::advice_curate::without_ids(
            l.note.as_ref().map(|(_, _, t)| t.as_str()).unwrap_or(""),
        );
        if !categories.is_empty() && !categories.contains(&l.category)
            || !situations.is_empty() && !situations.contains(&l.situation)
            || text.as_ref().is_some_and(|t| {
                !l.when.to_lowercase().contains(t) && !note.to_lowercase().contains(t)
            })
            || ratified.is_some_and(|r| r != ratified_now)
            || !learned.is_empty() && !holds(at, &learned)
            || evidence.map_or(0, |e| e.helped) < min_helped
            || evidence.map_or(0, |e| e.served) < min_served
        {
            return;
        }
        let mut v = json!({"space": space, "key": l.key, "category": l.category, "situation": l.situation,
            "when": l.when, "skills": l.skills, "learned_at": l.note.as_ref().map(|(_, at, _)| at),
            "note_id": l.note.as_ref().map(|(id, _, _)| id), "note_chars": note.chars().count(),
            "runs": l.runs, "wrong": l.wrong, "ratified": ratified_now,
            "untested": evidence.is_some_and(|e| e.served + e.withheld == 0),
            "evidence": evidence});
        // Whether the holdout proves it by outcomes people gave (reported only; null until there are enough).
        if let Some(e) = evidence {
            v["proven"] = json!(e.proven());
        }
        // Where the scope curates advice: a note withheld by reward (and why), or a situation merged into another.
        if let Some(w) = &l.withheld {
            v["withheld"] = json!(w);
        }
        if l.held {
            v["held"] = json!(true);
        }
        // An admin ratified it, whatever its backing and evidence.
        if l.approved {
            v["approved"] = json!(true);
        }
        // Why outcomes or people don't back it yet, so it isn't ratified: served all the same.
        if let Some(why) = &l.needs_backing {
            v["needs_backing"] = json!(why);
        }
        // A team situation whose task is the conversation itself: the team serves it no note.
        if l.conversation {
            v["conversation"] = json!(true);
        }
        if let Some(m) = &l.merged_into {
            v["merged_into"] = json!(m);
        }
        // An org admin wrote it rather than learning from runs: where they said it came from.
        if let Some((label, at)) = &l.admin {
            v["written_by"] = json!({"admin": true, "label": label, "at": at});
        }
        if with_text {
            v["text"] = json!(note);
        }
        entries.push((at, v));
    };
    // The scope's settings, as the directory the request was signed in by has them (`Store::directory_behind`: never
    // more than its lag behind other servers, and never a catalog read of its own on a hot path): the evidence bar,
    // applied here to the team's kept tallies, and whether the scope curates advice, which the kept entries were read
    // under (a note withheld by reward says so only where it does).
    let dir = store.directory_behind().await?;
    let scope = session.scope();
    let bar = crate::sessions::min_evidence(Some(&dir.dir), scope);
    let curates = dir.dir.curates_advice(scope);
    let read = read_kept(store, session, who, space, curates).await?;
    for l in &read.mine {
        // A person's own: served to them at once, and nobody else's tally is theirs to see.
        if min_helped == 0 && min_served == 0 {
            add("mine", l, None, true);
        }
    }
    for (l, tally) in &read.team {
        // Everyone reads what the team serves, and it serves every note: ratifying is reported only.
        let past = crate::advice::team_ratified(
            l.approved,
            l.needs_backing.is_some(),
            tally.ratified(bar),
        );
        add("team", l, Some(tally), past);
    }
    entries.sort_by(|(a, av), (b, bv)| {
        Reverse(a)
            .cmp(&Reverse(b))
            .then_with(|| av["space"].as_str().cmp(&bv["space"].as_str()))
            .then_with(|| av["key"].as_str().cmp(&bv["key"].as_str()))
    });
    let total = entries.len();
    if let Some((t, id)) = &after {
        // The same order: older than the cursor's time, or the same time and a later key.
        entries.retain(|(at, v)| {
            let key = format!(
                "{}{}",
                v["space"].as_str().unwrap_or(""),
                v["key"].as_str().unwrap_or("")
            );
            *at < *t || (*at == *t && key.as_str() > id.as_str())
        });
    }
    let more = entries.len() > limit;
    entries.truncate(limit);
    let next = more
        .then(|| {
            entries.last().map(|(at, v)| {
                format!(
                    "{at}:{}{}",
                    v["space"].as_str().unwrap_or(""),
                    v["key"].as_str().unwrap_or("")
                )
            })
        })
        .flatten();
    Ok(
        json!({"advice": entries.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
              "count": total, "cursor": next}),
    )
}

/// What [`advice`] reads of `space` before it narrows and pages: the reader's own entries (`mine`, `all`) and the
/// team's with each one's tally (`team`, `all`).
struct Read {
    mine: Vec<crate::advice::Listed>,
    team: Vec<(crate::advice::Listed, crate::sessions::Tally)>,
}

/// Each reader's [`Read`], by memory state and the scope's sessions ([`crate::kept_answers`]): a page's summary,
/// answered at once on a return visit however long after while the next is worked out, never past a loss
/// ([`crate::kept_answers::Kept::however_old`]), as the Advice page's.
static KEPT: std::sync::LazyLock<crate::kept_answers::Kept<Read>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(500)
            .however_old()
            .sized("advice listings", |r| {
                r.mine.capacity() * std::mem::size_of::<crate::advice::Listed>()
                    + r.team.capacity()
                        * std::mem::size_of::<(crate::advice::Listed, crate::sessions::Tally)>()
                    + r.mine.iter().map(listed_bytes).sum::<usize>()
                    + r.team.iter().map(|(l, _)| listed_bytes(l)).sum::<usize>()
            })
    });

/// Roughly the heap bytes a listed situation holds, for the memory log.
fn listed_bytes(l: &crate::advice::Listed) -> usize {
    let opt = |o: &Option<String>| o.as_ref().map_or(0, String::capacity);
    l.key.capacity()
        + l.category.capacity()
        + l.situation.capacity()
        + l.when.capacity()
        + l.skills.iter().map(|s| s.capacity() + 24).sum::<usize>()
        + l.note
            .as_ref()
            .map_or(0, |(id, _, text)| id.capacity() + text.capacity())
        + opt(&l.needs_backing)
        + opt(&l.merged_into)
        + opt(&l.seeded)
        + l.admin.as_ref().map_or(0, |(by, _)| by.capacity())
        + l.wrote
            .as_ref()
            .map_or(0, crate::kept_answers::serialized_bytes)
        + crate::kept_answers::serialized_bytes(&l.edits)
}

/// [`read`], kept by memory state for main as it is now: it reads every note the reader may read of the advice maps,
/// and every session logged (the team's tallies). Kept by the reader (who, and every group they read as: an operator
/// reading as everyone is a reader of their own, and a person's own advice is only ever theirs), the spaces asked
/// for and whether the scope curates advice (`curates`), and by the sessions as well as main's
/// state, as the lessons are (`crate::lessons`): a session logged or judged since (in the answer log, or held here
/// for its next flush) is a newer state, answered as main moving on is (the last answer while the next is worked
/// out), and a session or note forgotten or retracted is a loss, never answered from what was kept before it. Every
/// argument but `space` narrows and pages what is read, so it is applied to the kept answer, never kept. A read of a
/// branch or of a past state reads it itself.
async fn read_kept(
    store: &Store,
    session: &Session,
    who: &Principal,
    space: &str,
    curates: bool,
) -> Result<Arc<Read>> {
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
                    Some(at)
                }
                false => None,
            }
        }
        false => None,
    };
    crate::phases::mark("advice state");
    let Some(at) = at else {
        return Ok(Arc::new(read(store, session, who, space).await?));
    };
    let key = format!(
        "{}\n{space}\n{}",
        crate::kept_answers::reader_key(who),
        if curates { "curated" } else { "uncurated" }
    );
    let (store2, session2, who2, space2) = (
        store.clone(),
        session.clone(),
        who.clone(),
        space.to_string(),
    );
    KEPT.get(
        &session.scope().namespace(),
        &key,
        at,
        true,
        || async move { read(&store2, &session2, &who2, &space2).await },
    )
    .await
}

/// What `who` reads of `space` for [`advice`]: their own entries and the team's, each with its tally.
async fn read(store: &Store, session: &Session, who: &Principal, space: &str) -> Result<Read> {
    let mut out = Read {
        mine: vec![],
        team: vec![],
    };
    if space != "team" {
        let mine = crate::advice::Space::mine(who.user());
        out.mine = crate::advice::listed(session, store, who, &mine).await?;
        crate::phases::mark("advice mine");
    }
    if space != "mine" {
        let tallies = crate::sessions::evidence(store, session.scope()).await?;
        crate::phases::mark("advice evidence");
        let listed =
            crate::advice::listed(session, store, who, &crate::advice::Space::team()).await?;
        crate::phases::mark("advice team");
        out.team = listed
            .into_iter()
            .map(|l| {
                let tally = tallies.get(&l.key).cloned().unwrap_or_default();
                (l, tally)
            })
            .collect();
    }
    Ok(out)
}
