//! The search every caller runs: `/search`, `search_memory` (its JSON answer and its text answer, `super::cards`),
//! the prompt hook's recall and `ask_memory`. Its answer is three lists, in this order:
//!
//! 1. By name ([`by_name`]): what the query names exactly (a pull request or ticket by its number, a session by its
//!    id, a skill by its name, an advice note by its title) comes back as its own row, ahead of every other, never
//!    rated.
//! 2. The hybrid list ([`source_text`], `Reads::passages`): one search of the episodes' text by keyword and by
//!    meaning, merged by rank, the best [`ITEMS`] episodes, each one row of its kind ([`kind_of`]) shown by its best
//!    passage: a pull request, a ticket, a thread, a session, an advice note, a skill. A match on meaning alone
//!    counts. Advice and skills are kept as documents whose text is indexed, so source text finds them, and up to
//!    [`NOTES`] more of them are searched for apart; their working files (indexes, graphs, candidates) are left out.
//! 3. The graph list ([`lists`], `fact_search::walk`): the facts of, and one link from, the entities the query names, else
//!    from the entities the first [`WALK_FROM`] hybrid rows are about, at most [`GRAPH_ROWS`], less any fact whose
//!    source episode is already a hybrid row. This is where a general search's facts come from: a fact that only
//!    matches the query's words or meaning is not a row of its own, its episode is.
//!
//! Then the decisions model rates the hybrid and graph rows once, in one batch ([`rank_lists`], `crate::jev_rank`).
//! The hybrid rows are sorted by its scores and kept down to the steep drop in them, if there is one
//! (`jev_rank::step_cut`); the graph rows are sorted by theirs and all kept, after the hybrid rows. Where the model
//! can't rate them in time, the hybrid rows come back as found and the graph rows are left out; where the scope
//! isn't ordered by the model, both come back as found. Grouped by kind ([`groups`]), the item kinds go in order of
//! their best row and facts last.
//!
//! A search that asks for facts alone (`kinds` of `fact`, or `/search` with no options) has no hybrid list: fact
//! search gathers its facts by keyword, meaning and the graph walk (`super::fact_search`), and the model rates them
//! against a floor ([`rank`]).
//!
//! Callers differ only in which kinds they ask for, how long the model may take (`jev_rank::Budget`), and how they
//! write the rows.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use serde_json::{Value, json};

use super::fact_search;
use super::reads::Reads;
use crate::{Principal, Store, search};

/// The kinds of row a search returns, as `/search`'s `kinds` option and each row's `kind` name them.
pub(super) const KINDS: [&str; 7] = [
    "fact", "pr", "ticket", "thread", "session", "advice", "skill",
];

/// An item: one episode the search found by its source text or by name, as one row of its kind.
#[derive(Clone, Debug)]
pub(super) struct Item {
    /// Its kind ([`kind_of`]): `pr`, `ticket`, `thread`, `session`, `advice`, `skill`, or its source's kind
    /// (`email`, `meeting`, …) for any other.
    pub kind: String,
    pub episode_id: String,
    pub source: String,
    pub occurred_at: i64,
    /// What it is called: a pull request's or ticket's title, a skill's or advice note's, else its source.
    pub title: String,
    /// The part of its text that best matches the query.
    pub text: String,
    /// Source text's own score (reciprocal-rank fusion), or none for an item found by name.
    pub score: f32,
    /// The decisions model's score, once [`rank`] rated it.
    pub judged: Option<f32>,
    /// Found by name: pinned first, never rated.
    pub named: bool,
    /// The scope read it is from, across scopes.
    pub scope: Option<String>,
    /// The document it is a version of (`skills/<slug>`, `repo-skills/OWNER/REPO/<path>`, `advice/<situation>`), where
    /// it is one: what Studio's Skills and Advice pages key it by, so its row opens it there.
    pub document: Option<String>,
    /// A pull request's state as its record's first line says it ([`pr_state`]): `open`, `merged` or `closed`.
    pub state: Option<&'static str>,
    /// The entities its episode is about: where the graph walk starts from a hybrid row ([`lists`]).
    pub about: Vec<String>,
}

impl Item {
    /// What the decisions model reads of it: its kind, its title and its best line.
    fn line(&self) -> String {
        let text: String = self.text.chars().take(400).collect();
        format!("{} · {} · {}", self.kind, self.title, text)
    }

    /// As a search's JSON answer writes it.
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "kind": self.kind, "episode_id": self.episode_id, "source": self.source,
            "source_kind": search::passages::source_kind(&self.source),
            "occurred_at": self.occurred_at, "title": self.title, "text": self.text,
            "score": self.score,
        });
        if let Some(j) = self.judged {
            v["judged"] = json!(j);
        }
        if self.named {
            v["named"] = json!(true);
        }
        if let Some(s) = &self.scope {
            v["scope"] = json!(s);
        }
        if let Some(d) = &self.document {
            v["document"] = json!(d);
        }
        if let Some(s) = self.state {
            v["state"] = json!(s);
        }
        v
    }
}

/// A general search's two lists, before anything rates them (see the module): the hybrid list (`hybrid`:
/// [`source_text`]'s items, in its order) and the graph list, the facts of, and one link from, where the walk starts
/// (`fact_search::walk`), in the walk's order.
///
/// The walk starts from the entities the query names (`named`), and then runs beside the hybrid search; else from
/// the entities the first [`WALK_FROM`] hybrid rows are about, in the hybrid search's own order. It never waits for
/// the decisions model, so every row is rated in one batch ([`rank_lists`]). Before anything is rated, a fact whose
/// source episode is a hybrid row is left out, whichever hybrid row it is (the model hasn't cut any yet): that
/// episode's row already says it. Then the graph list is cut to [`GRAPH_ROWS`]. A hybrid row that the query names
/// is left out too: it is a named row already. `facts`: whether the search asks for facts; if not, nothing is
/// walked.
#[allow(clippy::too_many_arguments)]
pub(super) async fn lists(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    plan: &fact_search::Plan<'_>,
    rank: search::Rank,
    named: &Named,
    hybrid: impl Future<Output = Vec<Item>>,
    facts: bool,
) -> anyhow::Result<(fact_search::Found, Vec<Item>)> {
    let walk = |origins: Vec<String>| async move {
        fact_search::walk(reads, store, who, plan, rank, &origins).await
    };
    let (mut items, found) = match facts && named.entities.is_empty() {
        true => {
            let items = hybrid.await;
            let mut origins: Vec<String> = vec![];
            for e in items.iter().take(WALK_FROM).flat_map(|i| &i.about) {
                if !origins.contains(e) {
                    origins.push(e.clone());
                }
            }
            let found = walk(origins).await;
            (items, found)
        }
        false => {
            let origins = match facts {
                true => named.entities.clone(),
                false => vec![],
            };
            tokio::join!(hybrid, walk(origins))
        }
    };
    let mut found = found?;
    crate::phases::mark("graph walk");
    let shown: HashSet<&str> = items.iter().map(|i| i.episode_id.as_str()).collect();
    let said = |f: &crate::Fact| f.source_episodes.iter().any(|e| shown.contains(e.as_str()));
    found.hits.items.retain(|h| !said(&h.fact));
    // A kept fact's group (its entity's other facts from the same sources) leaves the same ones out.
    for h in &mut found.hits.items {
        h.group.retain(|f| !said(f));
    }
    found.hits.items.truncate(GRAPH_ROWS);
    items.retain(|i| !named.items.iter().any(|n| n.episode_id == i.episode_id));
    Ok((found, items))
}

/// Orders a general search's rows once, at its end: the hybrid rows (`items`) and the graph rows (`found`, as
/// [`lists`] left them), rated in one batch (`crate::jev_rank::scores`) where the scope's search is ordered by the
/// decisions model (`found.judged`).
///
/// - Rated: the hybrid rows are sorted by score, equal scores keeping the order found, and kept down to the steep
///   drop in the scores (`crate::jev_rank::step_cut`): all of them where the scores have no such drop, none where
///   even the best is low. No score is asked of them otherwise. The graph rows are sorted by score the same way and
///   all kept: they come after the hybrid rows, whatever their scores.
/// - The model can't rate them in time, or fails: every hybrid row is kept, in the order found, and the graph rows
///   are left out. Unrated, a fact one link away is as likely beside the point as not.
/// - The scope isn't ordered by the model (it has none, or its settings say so): both lists are kept as found,
///   nothing left out.
///
/// Named rows are never rated: they come first, always kept. The facts kept are noted as what the read returned
/// (`Reads::served`). Whether the model rated the rows is returned.
pub(super) async fn rank_lists(
    reads: &Reads,
    query: &str,
    found: &mut fact_search::Found,
    items: &mut Vec<Item>,
    budget: crate::jev_rank::Budget,
    searched: Duration,
) -> bool {
    let graph = found.hits.items.len();
    let mut rated_ok = false;
    // One row alone is kept as it is: the model orders rows against each other, and there is nothing to cut.
    if found.judged && graph + items.len() > 1 {
        let mut rated = crate::jev_rank::facts(&found.hits.items);
        rated.extend(items.iter().map(|i| crate::jev_rank::Rated {
            id: format!("item:{}", i.episode_id),
            line: i.line(),
            item: true,
        }));
        match crate::jev_rank::scores(query, &rated, budget, searched).await {
            Some(scores) => {
                rated_ok = true;
                let (facts, hybrid) = scores.split_at(graph);
                for (h, s) in found.hits.items.iter_mut().zip(facts) {
                    h.parts.judged = Some(*s as f32);
                }
                for (i, s) in items.iter_mut().zip(hybrid) {
                    i.judged = Some(*s as f32);
                }
                // Stable sorts: equal scores keep the walk's order, and the hybrid search's.
                let by = |a: Option<f32>, b: Option<f32>| {
                    b.unwrap_or_default().total_cmp(&a.unwrap_or_default())
                };
                found
                    .hits
                    .items
                    .sort_by(|a, b| by(a.parts.judged, b.parts.judged));
                items.sort_by(|a, b| by(a.judged, b.judged));
                let sorted: Vec<f64> = items
                    .iter()
                    .map(|i| f64::from(i.judged.unwrap_or_default()))
                    .collect();
                let keep = crate::jev_rank::step_cut(&sorted);
                eprintln!(
                    "jev rank: kept {keep} of {} hybrid rows at the step, and {graph} graph rows after them",
                    items.len(),
                );
                items.truncate(keep);
            }
            None => {
                found.hits.items.clear();
                found.hits.from.clear();
            }
        }
        crate::phases::mark("jev ranked");
    }
    reads.served(&found.hits.items);
    rated_ok
}

/// Orders the facts of a search for facts alone, at its end: the first `found.rate` facts fact search gathered for
/// the model, rated in one batch (`crate::jev_rank::scores`). They are then sorted by score, equal scores keeping
/// the order found, and what the model rated below the relevance floor (`crate::jev_rank::min_score`) is left out, as
/// are the facts past `found.rate`, which it wasn't asked about: rated, a search shows only what the model says
/// answers the query, and may show nothing. Then the facts are cut to `depth` ([`fact_search::cut`]). Where the model
/// can't rate them in time, or the scope isn't ordered by it, the graph ranking's order is kept, nothing left out. A
/// fact that links what the query names (`named`) to another entity, either way ([`attached`]), is kept rated or
/// not, after what the model kept: a search for a pull request still lists the ticket and the decision that name it,
/// and one for a person who they're linked with. Whether the model rated the facts is returned.
#[allow(clippy::too_many_arguments)]
pub(super) async fn rank(
    reads: &Reads,
    query: &str,
    named: &[String],
    found: &mut fact_search::Found,
    depth: usize,
    explain: bool,
    budget: crate::jev_rank::Budget,
    searched: Duration,
) -> bool {
    let judged = found.judged;
    let mut rated_ok = false;
    if judged {
        let rate = found.rate.min(found.hits.items.len());
        let rated = crate::jev_rank::facts(&found.hits.items[..rate]);
        if let Some(facts) = crate::jev_rank::scores(query, &rated, budget, searched).await {
            rated_ok = true;
            let floor = crate::jev_rank::min_score();
            let mut order: Vec<usize> = (0..rate).collect();
            // A stable sort: equal scores keep the graph ranking's order.
            order.sort_by(|&a, &b| facts[b].total_cmp(&facts[a]));
            // The entities the search found facts of: a named entity's fact whose value is one links to it.
            let known: HashSet<String> = found
                .hits
                .items
                .iter()
                .map(|h| h.fact.entity.to_string())
                .collect();
            let attached = |f: &crate::Fact| attached(f, named, &known);
            let mut taken: Vec<Option<search::Hit>> =
                found.hits.items.drain(..rate).map(Some).collect();
            // Kept: what the model says answers the query, then what is attached to what the query names.
            let (mut kept, mut pointing, mut left_out) = (vec![], vec![], vec![]);
            for i in order {
                let Some(mut h) = taken[i].take() else {
                    continue;
                };
                h.parts.judged = Some(facts[i] as f32);
                match (facts[i] >= floor, attached(&h.fact)) {
                    (true, _) => kept.push(h),
                    (false, true) => pointing.push(h),
                    (false, false) => left_out.push(h),
                }
            }
            // The facts past those rated: below the first of every list the model was asked about, and never rated
            // themselves. Shown only where the floor is off (0), as before it, or where they're attached to what the
            // query names.
            for h in std::mem::take(&mut found.hits.items) {
                match floor <= 0.0 || attached(&h.fact) {
                    true => pointing.push(h),
                    false => left_out.push(h),
                }
            }
            kept.append(&mut pointing);
            // A kept fact's group (its entity's other facts from the same sources, as `/search` shows them) keeps
            // only what is attached to what the query names: the rest the model didn't keep, or wasn't asked about.
            if floor > 0.0 {
                for h in &mut kept {
                    h.group.retain(|f| attached(f));
                }
            }
            found.hits.items = kept;
            found.rate = found.rate.min(found.hits.items.len());
            let dropped = left_out.len();
            for h in left_out {
                let i = found.hits.from.remove(&h.fact.fact_id).unwrap_or(0);
                if explain {
                    let cut = search::Cut::NotRelevant;
                    found.missed.push((i, search::Miss { hit: h, cut }));
                }
            }
            eprintln!(
                "jev rank: kept {} facts at {floor:.2}, left out {dropped}",
                found.hits.items.len(),
            );
        }
        crate::phases::mark("jev ranked");
    }
    fact_search::cut(reads, found, depth, explain);
    rated_ok
}

/// The kinds of a search's rows in the order their groups are shown: the items' kinds in order of their best row's
/// score (as source text found them, where the model didn't rate them), then `fact` where the answer has facts
/// (`facts`). Facts are last: a general search's are its graph rows, which come after its hybrid rows, and a search
/// for facts alone has no other group. Kinds with no rows are left out.
pub(super) fn groups(facts: bool, items: &[Item], judged: bool) -> Vec<String> {
    let mut best: Vec<(String, f32, usize)> = vec![];
    for (i, item) in items.iter().enumerate() {
        let score = item.judged.unwrap_or(f32::MIN);
        match best.iter_mut().find(|(k, _, _)| *k == item.kind) {
            Some(b) => b.1 = b.1.max(score),
            None => best.push((item.kind.clone(), score, i)),
        }
    }
    match judged {
        true => best.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.2.cmp(&b.2))),
        false => best.sort_by_key(|b| b.2),
    }
    let mut out: Vec<String> = best.into_iter().map(|(k, _, _)| k).collect();
    if facts {
        out.push("fact".into());
    }
    out
}

/// How many rows of each kind an answer has: facts and items, the named ones counted with their kind.
pub(super) fn counts(facts: usize, named: &[Item], items: &[Item]) -> Value {
    let mut out: serde_json::Map<String, Value> = serde_json::Map::new();
    if facts > 0 {
        out.insert("fact".into(), json!(facts));
    }
    for i in named.iter().chain(items) {
        let n = out.get(&i.kind).and_then(Value::as_u64).unwrap_or(0);
        out.insert(i.kind.clone(), json!(n + 1));
    }
    Value::Object(out)
}

/// `kinds` (a search's `kinds` option) checked: each one of [`KINDS`]. Empty asks for every kind.
pub(super) fn kinds(v: &Value) -> std::result::Result<Vec<String>, String> {
    let list: Vec<&Value> = match v {
        Value::Null => return Ok(vec![]),
        Value::String(_) => vec![v],
        Value::Array(a) => a.iter().collect(),
        _ => return Err("kinds is a kind or a list of them".into()),
    };
    list.into_iter()
        .map(|k| match k.as_str() {
            Some(k) if KINDS.contains(&k) => Ok(k.to_string()),
            _ => Err(format!(
                "unknown kind {k}: a search's kinds are {}",
                KINDS.join(", ")
            )),
        })
        .collect()
}

/// Whether a search asking for `kinds` reads facts (none asked, or `fact` among them).
pub(super) fn wants_facts(kinds: &[String]) -> bool {
    kinds.is_empty() || kinds.iter().any(|k| k == "fact")
}

/// Whether a search asking for `kinds` reads source text (none asked, or any kind but `fact`).
pub(super) fn wants_items(kinds: &[String]) -> bool {
    kinds.is_empty() || kinds.iter().any(|k| k != "fact")
}

/// Episodes a search's hybrid list holds at most, before the advice notes and skills searched apart ([`NOTES`]):
/// each one row, rated with the graph rows.
const ITEMS: usize = 50;
/// Advice notes and skills a search with no kinds asked reads apart from the rest, at most, and adds to its hybrid
/// list: rows of their own beyond [`ITEMS`], so a long thread doesn't crowd out the note that answers. Few: the
/// search widens until it holds this many, and where a memory's notes are a small share of its source text each
/// wider round reads thousands of rows for a few more of them (20 took a median 4.5 s on a deployment, where the
/// first round held 5).
const NOTES: usize = 5;

/// Rows each list of the advice notes' and skills' search ([`NOTES`]) asks for in its first round, where its filter
/// is applied after ranking (`PassageFilter::after_ranking_fetch`). On staging, of everyone's best ranked passages,
/// that search found none it could show in 200 rows, none in 800, and about 20 in 3,200, so it widened through three
/// rounds every time (1.5-2.5 s, longer than the hybrid list's own search); the last round alone took 0.7-1 s.
const NOTES_FETCH: usize = 1_600;

/// Source text read per search for its hybrid list, best first: a few more than [`ITEMS`], since the working files
/// among them (an index, a connector's state) are never rows.
const ITEM_POOL: usize = 60;

/// Hybrid rows whose entities the graph walk starts from, where the query names none: the first of them, in the
/// hybrid search's own order.
const WALK_FROM: usize = 5;

/// Graph rows a general search holds at most, once the facts a hybrid row already shows are left out.
const GRAPH_ROWS: usize = 20;

/// Things a query names that a search looks up at most: past it, the rest of the query is only searched.
const NAMED_MAX: usize = 5;

/// Whether `fact` links an entity the query names by its id (`named`, as [`by_name`] found them) to another: another
/// entity's fact that points at it (a ticket that links a named pull request, a decision made in it, an account
/// someone owns), or its own that points at another (who it's linked with). A link is the graph walk's: a
/// `value_ref`, or a value that is an entity's id, as far as `known` (the entities the search found facts of) holds
/// them. What is attached to the exact thing searched for is about it, so a search the model rated keeps it, whatever
/// the model said. The named entity's other facts (its team, its title) aren't: a search for one thing about it shows
/// that thing, not all it holds.
fn attached(fact: &crate::Fact, named: &[String], known: &HashSet<String>) -> bool {
    let value = fact.value.trim();
    let is_named = |e: &str| named.iter().any(|n| n == e);
    match is_named(&fact.entity) {
        true => fact.value_ref.is_some() || (known.contains(value) && value != &*fact.entity),
        false => is_named(value) || fact.value_ref.as_deref().is_some_and(is_named),
    }
}

/// What a query names exactly ([`by_name`]): each as its own row, and the pull requests, tickets and other entities
/// it names by id as the entities fact search's graph walk starts from (`search::naming`).
#[derive(Clone, Debug, Default)]
pub(super) struct Named {
    pub items: Vec<Item>,
    pub entities: Vec<String>,
}

/// The pull request or ticket a query names, by its title: `pr 14370` or `#14370` says nothing of what it is about,
/// so its words and meaning find the same rows whatever the number. Source text searches by the title in its place
/// ([`source_text`]) and the decisions model rates rows against both ([`About::query`]).
#[derive(Clone, Debug)]
pub(super) struct About {
    pub title: String,
}

impl About {
    /// Whether `query` may name a pull request or ticket (one [`About::of`] finds): it names one only by a number, a
    /// URL or an id ([`named`]), each with a digit or a colon in it. A query with neither is searched by its own words,
    /// so its source text's search needn't wait for what it names.
    pub fn may_name(query: &str) -> bool {
        query.contains(|c: char| c.is_ascii_digit() || c == ':')
    }

    /// The first pull request or ticket `named` holds with a title: None when it holds none.
    pub fn of(named: &Named) -> Option<About> {
        named
            .items
            .iter()
            .find(|i| (i.kind == "pr" || i.kind == "ticket") && !i.title.trim().is_empty())
            .map(|i| About {
                title: i.title.clone(),
            })
    }

    /// What the decisions model rates rows against: the query and what it names (`pr 14370 (feat: …)`).
    pub fn query(&self, query: &str) -> String {
        format!("{query} ({})", self.title)
    }
}

/// What `query` names exactly, as far as the reader may read it:
///
/// - a pull request or ticket by its number ([`numbers`]): `#413`, `ampup-memory#413`, `PR 413`, `PDE-6288`,
///   `PDE 6288`, or by its URL or `owner/repo#N` (`search::named_entities`);
/// - an episode by its id, a session by its id;
/// - a skill by its name, an advice note by its situation (the query is the name, or holds it whole).
///
/// A lookup that fails names nothing: the search still runs.
pub(super) async fn by_name(reads: &Reads, store: &Store, who: &Principal, query: &str) -> Named {
    match named(reads, store, who, query).await {
        Ok(n) => n,
        Err(e) => {
            eprintln!("search: by name: {}", super::writer::redacted(&e));
            Named::default()
        }
    }
}

async fn named(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    query: &str,
) -> anyhow::Result<Named> {
    let mut out = Named::default();
    // Pull requests and tickets: the entities whose number the query names, then each one's own episode.
    let numbers = numbers(query);
    let mut entities: Vec<String> = search::named_entities(query);
    if !numbers.is_empty() {
        let range = |kind: &str| {
            search::Filter::And(vec![
                search::Filter::Cmp(
                    search::Col::Entity,
                    search::Op::Ge,
                    search::Lit::Str(format!("{kind}:")),
                ),
                search::Filter::Cmp(
                    search::Col::Entity,
                    search::Op::Lt,
                    search::Lit::Str(format!("{kind};")),
                ),
            ])
        };
        let filter = search::Filter::And(vec![
            search::Filter::Or(vec![range("pr"), range("issue")]),
            search::Filter::Or(
                numbers
                    .iter()
                    .map(|(n, _)| search::Filter::Contains(search::Col::Entity, n.clone()))
                    .collect(),
            ),
        ]);
        for f in reads
            .read_where(store, who, &filter, Some(i64::MAX))
            .await?
        {
            let e = f.entity.to_string();
            if is_named(&e, &numbers) && !entities.contains(&e) {
                entities.push(e);
            }
        }
    }
    // Any entity the query names by its id (`p000007`, `customer:acme`): a word with a digit or a colon in it that is
    // an entity the reader may read. The graph walk then starts from it, and what is attached to it is kept
    // ([`attached`]).
    let ids: Vec<String> = query
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| "<>()[]{}\"'`,.;!?".contains(c)))
        .filter(|w| w.len() >= 3 && w.contains(|c: char| c.is_ascii_digit() || c == ':'))
        .filter(|w| !w.contains("://") && !entities.iter().any(|e| e == w))
        .take(NAMED_MAX)
        .map(String::from)
        .collect();
    if !ids.is_empty() {
        for f in reads
            .read_in(store, who, search::Col::Entity, &ids, Some(i64::MAX))
            .await?
        {
            let e = f.entity.to_string();
            if !entities.contains(&e) {
                entities.push(e);
            }
        }
    }
    entities.truncate(NAMED_MAX * 2);
    // Ids: an episode's, or a session's (its record's source ends `:session:<id>`).
    let words: Vec<&str> = query
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-'))
        .filter(|w| looks_like_id(w))
        .collect();
    let mut wanted: Vec<String> = vec![];
    for w in &words {
        if reads.holder(w, who).is_some() && !wanted.iter().any(|x| x == w) {
            wanted.push(w.to_string());
        }
    }
    let sessions: Vec<&str> = words.iter().copied().filter(|w| is_uuid(w)).collect();
    // Records by their source, in one pass over the episodes the reader may read: each named entity's own (an ingester
    // writes a pull request's as `github:owner/repo#N`, a Linear ticket's as `linear:workspace/KEY`), a pull request
    // or ticket whose number the query names (one with no facts yet too), and the session named by its id. An entity
    // only extraction spelled (`pr:owner_repo_413`) is only where the walk starts.
    let sources: Vec<String> = entities.iter().flat_map(|e| record_sources(e)).collect();
    let mut prefixes: Vec<&str> = sources.iter().map(String::as_str).collect();
    if !numbers.is_empty() {
        prefixes.extend(["github:", "gitlab:", "linear:"]);
    }
    if !sessions.is_empty() {
        prefixes.push("mcp:remember_memory:");
    }
    if !prefixes.is_empty() {
        for s in reads.sessions() {
            for (id, source, _) in s.sourced(store, who, &prefixes).await? {
                let named = sources.contains(&source)
                    || record_named(&source, &numbers)
                    || sessions
                        .iter()
                        .any(|w| source.ends_with(&format!(":session:{w}")));
                if named && !wanted.contains(&id) {
                    wanted.push(id);
                }
            }
        }
    }
    // Skills by name, advice notes by situation: the query is the name, or holds it whole.
    let asked = slug(query);
    // The document each was found as: its episode's record doesn't say it.
    let mut kept_as: HashMap<String, String> = HashMap::new();
    if asked.contains('-') || asked.len() >= 6 {
        for s in reads.sessions() {
            let keys = s
                .documents(who, crate::compile::SKILLS, None)
                .into_iter()
                .chain(s.documents(who, "advice/", None))
                .chain(s.documents(who, "advice-mine/", None));
            for key in keys {
                if !is_titled_document(&key) {
                    continue;
                }
                let name = key.rsplit('/').next().unwrap_or_default();
                if names(&asked, name)
                    && let Some((id, _, _)) = s.document(store, who, &key, None).await?
                    && !wanted.contains(&id)
                {
                    kept_as.insert(id.clone(), key.clone());
                    wanted.push(id);
                }
            }
        }
    }
    wanted.truncate(NAMED_MAX);
    out.items = records(reads, store, who, query, &wanted).await?;
    for i in out.items.iter_mut().filter(|i| i.document.is_none()) {
        i.document = kept_as.remove(&i.episode_id);
    }
    advice_titles(reads, store, who, &mut out.items).await?;
    // A named pull request's tickets: those the ticket tracker linked it to, as its record says (the Linear source
    // writes a ticket about each pull request attached to it, open, closed or merged: `pr:owner/repo#N`). A search
    // for the PR then lists the ticket it answers, however the PR is titled, not only tickets that happen to say
    // the PR's words.
    let mut pulls: Vec<String> = entities
        .iter()
        .filter(|e| e.starts_with("pr:"))
        .cloned()
        .collect();
    for i in out.items.iter().filter(|i| i.kind == "pr") {
        if let Some(pr) = i.source.strip_prefix("github:").map(|r| format!("pr:{r}"))
            && !pulls.contains(&pr)
        {
            pulls.push(pr);
        }
    }
    if !pulls.is_empty() {
        let mut tickets: Vec<String> = vec![];
        for s in reads.sessions() {
            for (id, _, _) in s
                .sourced_about(store, who, &["linear:", "jira:"], &pulls)
                .await?
            {
                if !wanted.contains(&id) && !tickets.contains(&id) {
                    tickets.push(id);
                }
            }
        }
        tickets.truncate(NAMED_MAX);
        out.items
            .extend(records(reads, store, who, query, &tickets).await?);
    }
    out.entities = entities;
    Ok(out)
}

/// The records `ids` name, each as a named row of its kind, in that order: those the reader can't read are left out.
async fn records(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    query: &str,
    ids: &[String],
) -> anyhow::Result<Vec<Item>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let found = reads.episodes(store, who, ids).await?;
    let mut out = vec![];
    for id in ids {
        let Some((i, ep)) = found.get(id) else {
            continue;
        };
        let text = String::from_utf8_lossy(&ep.body);
        let kind = kind_of(&ep.source, ep.document.as_deref(), &ep.about)
            .unwrap_or_else(|| search::passages::source_kind(&ep.source));
        out.push(Item {
            kind,
            episode_id: id.clone(),
            source: ep.source.clone(),
            occurred_at: ep.occurred_at,
            title: title_of(&text),
            text: super::best_window(readable(&text), query, super::PASSAGE_CHARS),
            score: 0.0,
            judged: None,
            named: true,
            scope: reads
                .fans_out()
                .then(|| reads.session_at(*i).scope().to_string()),
            document: ep.document.clone(),
            state: pr_state(&text),
            about: ep.about.clone(),
        });
    }
    Ok(out)
}

/// Each advice note titled by its situation's name, as Advice heads it ([`crate::advice::situation_names`]), not by
/// its text's first line (the note's own `# Advice: …`, which Advice shows under it). The name of the document it is
/// kept as (`advice/<key>`, `advice-mine/<hash>/<key>`), from its space's map, read once per space. A note no map
/// names keeps its title.
async fn advice_titles(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    items: &mut [Item],
) -> anyhow::Result<()> {
    let mut names: HashMap<String, HashMap<String, String>> = HashMap::new();
    for i in items.iter_mut().filter(|i| i.kind == "advice") {
        let Some(doc) = i.document.as_deref() else {
            continue;
        };
        // A note's key is its last two parts (`<category>/<situation>`, slugs, which hold no `/`); its space's prefix
        // is the rest.
        let Some(cut) = doc.rfind('/').and_then(|i| doc[..i].rfind('/')) else {
            continue;
        };
        let (prefix, key) = (doc[..=cut].to_string(), &doc[cut + 1..]);
        if !names.contains_key(&prefix) {
            let mut found = HashMap::new();
            for s in reads.sessions() {
                found = crate::advice::situation_names(s, store, who, &prefix).await?;
                if !found.is_empty() {
                    break;
                }
            }
            names.insert(prefix.clone(), found);
        }
        if let Some(name) = names[&prefix].get(key) {
            i.title = name.clone();
        }
    }
    Ok(())
}

/// The pull requests and tickets `query` names by number (`ampup-memory#369`, `#413`, `PR 13786`, `PDE-6265`,
/// `PDE 6265`): each as its number and the repo or ticket prefix before it, if the query gives one, both reduced to
/// letters and digits (`("369", "ampupmemory")`, `("6265", "pde")`). A bare number counts only after `#`, or after
/// `pr`, `pull`, `mr`, `issue` or `ticket`: a year or an amount names nothing.
fn numbers(query: &str) -> Vec<(String, String)> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut named = Vec::new();
    for (i, w) in words.iter().enumerate() {
        let w: String = w
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '#')
            .to_string();
        let number: String = w
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if number.len() < 2 {
            continue;
        }
        let before = &w[..w.len() - number.len()];
        let mut prefix: String = before.chars().filter(char::is_ascii_alphanumeric).collect();
        let marked = before.ends_with('#') || before.ends_with('-');
        let after_word = i > 0
            && matches!(
                words[i - 1].as_str(),
                "pr" | "pull" | "mr" | "issue" | "ticket"
            );
        // `PDE 6265`: a bare number after a ticket prefix written apart.
        let mut apart = false;
        if prefix.is_empty()
            && before.is_empty()
            && i > 0
            && !after_word
            && words[i - 1].chars().all(|c| c.is_ascii_alphabetic())
            && (2..=5).contains(&words[i - 1].len())
        {
            prefix = words[i - 1].clone();
            apart = true;
        }
        if marked || after_word || apart || !prefix.is_empty() {
            named.push((number, prefix));
        }
    }
    named
}

/// Whether `entity` is one of the pull requests or tickets `named`: a `pr:` or `issue:` whose number is the named one
/// (whole, not a part of a longer number) and that holds the named prefix, if any.
fn is_named(entity: &str, named: &[(String, String)]) -> bool {
    let entity = entity.to_lowercase();
    (entity.starts_with("pr:") || entity.starts_with("issue:")) && numbered(&entity, named)
}

/// Whether `source` is the record of one of the pull requests or tickets `named`, as an ingester writes it
/// (`github:owner/repo#N`, `gitlab:group/project#!N`, `linear:workspace/KEY-N`): not a review thread, a repo's skill or
/// a connector's state, which only name the number.
fn record_named(source: &str, named: &[(String, String)]) -> bool {
    let source = source.to_lowercase();
    let record = match source.split_once(':') {
        Some(("github" | "gitlab", id)) => match id.rsplit_once('#') {
            Some((repo, n)) => {
                let n = n.trim_start_matches('!');
                repo.contains('/') && !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
            }
            None => false,
        },
        Some(("linear", id)) => id.contains('/'),
        _ => false,
    };
    record && numbered(&source, named)
}

/// Whether `text` (an entity or a source, in lower case) ends in one of the `named` numbers, whole, after its prefix.
fn numbered(text: &str, named: &[(String, String)]) -> bool {
    let flat: String = text.chars().filter(char::is_ascii_alphanumeric).collect();
    let tail: String = flat
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    named
        .iter()
        .any(|(number, prefix)| tail == *number && flat.contains(&format!("{prefix}{number}")))
}

/// The sources an ingester writes an entity's own record under: a GitHub pull request or issue
/// (`pr:owner/repo#N` → `github:owner/repo#N`), a GitLab merge request (`pr:group/project!N` →
/// `gitlab:group/project#!N`) or issue, a Linear ticket (`issue:workspace/KEY-1` → `linear:workspace/KEY-1`).
fn record_sources(entity: &str) -> Vec<String> {
    let Some((kind, id)) = entity.split_once(':') else {
        return vec![];
    };
    match (kind, id.split_once('#'), id.rsplit_once('!')) {
        ("pr", _, Some((project, n))) => vec![format!("gitlab:{project}#!{n}")],
        ("pr" | "issue", Some((repo, n)), _) if !repo.contains('_') => {
            vec![format!("github:{repo}#{n}"), format!("gitlab:{repo}#{n}")]
        }
        ("issue", None, _) if id.contains('/') => vec![format!("linear:{id}")],
        _ => vec![],
    }
}

/// Whether a word of a query may be an id: long, of letters, digits and dashes, with digits in it.
fn looks_like_id(w: &str) -> bool {
    w.len() >= 16
        && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && w.chars().any(|c| c.is_ascii_digit())
}

/// Whether a word is a UUID, as a session's id is.
fn is_uuid(w: &str) -> bool {
    let parts: Vec<&str> = w.split('-').collect();
    parts.iter().map(|p| p.len()).collect::<Vec<_>>() == [8, 4, 4, 4, 12]
        && parts
            .iter()
            .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Text as a document's name is written: lower case, its words joined by `-`.
fn slug(text: &str) -> String {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Whether the query (as [`slug`] writes it) names `name`: it is the name, or holds it whole, the name being of
/// two words or more.
fn names(asked: &str, name: &str) -> bool {
    let name = slug(name);
    !name.is_empty()
        && (asked == name
            || (name.contains('-') && format!("-{asked}-").contains(&format!("-{name}-"))))
}

/// Whether a document is a skill or an advice note, named by its key's last part, not one of their working files.
fn is_titled_document(key: &str) -> bool {
    if let Some(slug) = key.strip_prefix(crate::compile::SKILLS) {
        return !crate::compile::is_index(key) && !slug.contains('/');
    }
    let advice = key.starts_with("advice/") || key.starts_with("advice-mine/");
    advice
        && key != crate::advice::INDEX
        && !key.ends_with("/index")
        && !key.ends_with("/map")
        && key.matches('/').count() >= 2
}

/// An item's kind, from its episode's source, the document it is a version of and what it is about: `pr`, `ticket`,
/// `thread`, `session`, `advice`, `skill`, else its source's kind (`email`, `meeting`, …). None for a working file
/// no one searches for: an advice or skill index, a skill's graph, a candidate, a review, a connector's state.
pub(super) fn kind_of(source: &str, document: Option<&str>, about: &[String]) -> Option<String> {
    let kind = search::passages::source_kind(source);
    let named = |k: &str| Some(k.to_string());
    match kind.as_str() {
        "github" | "gitlab" => {
            if source.contains("#skill/") {
                return named("skill");
            }
            if source.ends_with("#state") {
                return None;
            }
            let pr = about.iter().any(|a| a.starts_with("pr:")) || source.contains("#!");
            let issue = about.iter().any(|a| a.starts_with("issue:"));
            match issue && !pr {
                true => named("ticket"),
                false => named("pr"),
            }
        }
        "linear" | "jira" => named("ticket"),
        "slack" => named("thread"),
        "mcp" if source.contains(":memstore:session:") || source.contains(":claude-code:") => {
            named("session")
        }
        "mcp" => named("note"),
        "advice" => match document {
            Some(k) if is_titled_document(k) => named("advice"),
            _ => None,
        },
        "compile" => match document {
            Some(k) if source == "compile:skills" && is_titled_document(k) => named("skill"),
            _ => None,
        },
        _ => Some(kind),
    }
}

/// The sources' kinds a search for `kinds` reads source text of: narrowed to them, or every source (empty) when it
/// asks for every kind.
fn source_kinds(kinds: &[String]) -> Vec<String> {
    let mut out: Vec<&str> = vec![];
    for k in kinds {
        out.extend(match k.as_str() {
            "pr" => &["github", "gitlab"][..],
            "ticket" => &["linear", "jira", "github", "gitlab"][..],
            "thread" => &["slack"][..],
            "session" => &["mcp"][..],
            "advice" => &["advice"][..],
            "skill" => &["compile", "github"][..],
            _ => &[][..],
        });
    }
    out.sort();
    out.dedup();
    out.into_iter().map(String::from).collect()
}

/// `text` as a person reads it: a compiled skill less its first line, the compiler's own record of it
/// (`<!-- memstore skill {...} -->`: its slug, ACL, and the episodes and sources it was compiled from). Anything else
/// as it is.
fn readable(text: &str) -> &str {
    match text.split_once('\n') {
        Some((first, rest)) if first.starts_with("<!-- memstore skill ") => rest.trim_start(),
        _ => text,
    }
}

/// An item's title: a pull request's or ticket's (its record's first line, less its `(pr …)` tail), a session's task,
/// an advice note's situation, a skill's name, else its first line that says something.
fn title_of(text: &str) -> String {
    let text = readable(text);
    // A record's heading (`# <title> (pr OWNER/REPO#N, merged …)`, `# <title> (linear WORKSPACE, Done)`) loses its
    // tail before the title is cut to length. Cut first, a long title kept part of the tail (`… (pr OWNER/REPO#N,
    // merged 2026-1…`), and a search by the title ([`About`]) searched the tail's words too.
    let heading = text
        .lines()
        .next()
        .filter(|l| l.starts_with("# "))
        .and_then(|l| l.trim_end().strip_suffix(')'))
        .and_then(|l| l.rsplit_once(" ("))
        .map(|(head, _)| head)
        .filter(|head| !head.trim_start_matches('#').trim().is_empty());
    let t = crate::browse::title(heading.unwrap_or(text));
    let t = t.strip_prefix("Advice:").map(str::trim).unwrap_or(&t);
    match t.rfind(" (") {
        Some(i) if heading.is_none() && t.ends_with(')') && i > 0 => t[..i].trim().to_string(),
        _ => t.trim().to_string(),
    }
}

/// A pull request's state, from its record's first line: `# <title> (pr OWNER/REPO#N, merged 2026-12-10)` (or `open`,
/// `closed`; `mr` for a GitLab merge request). None for any other record, or a first line that says none of them.
fn pr_state(text: &str) -> Option<&'static str> {
    let first = readable(text).lines().next()?.trim_end();
    let (_, tail) = first.strip_suffix(')')?.rsplit_once(" (")?;
    if !(tail.starts_with("pr ") || tail.starts_with("mr ")) {
        return None;
    }
    match tail.rsplit_once(", ")?.1.split_whitespace().next()? {
        "merged" => Some("merged"),
        "open" | "opened" => Some("open"),
        "closed" => Some("closed"),
        _ => None,
    }
}

/// A search's hybrid list: the items source text finds for `query`, by keyword and by meaning in one search
/// (`Reads::passages`, which merges the two by rank). Each episode whose text matches is one row of its kind
/// ([`kind_of`]), shown by its best passage, best first, at most [`ITEMS`]; then the advice notes and skills
/// searched apart that aren't among them, at most [`NOTES`], so a long thread doesn't crowd out the note that
/// answers. An episode that only matches in meaning is a row like any other: whether it answers the query is the
/// decisions model's to say ([`rank_lists`]), not its words'. Of the `kinds` asked (every kind when none) and of
/// the episode types asked (`episode_types`, none for any). Only what the reader may read, as every search. A
/// search that fails finds none. Where the query names a pull request or ticket (`about`), its title is searched in
/// the query's place.
#[allow(clippy::too_many_arguments)]
pub(super) async fn source_text(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    query: &str,
    about: Option<&About>,
    when: (Option<i64>, Option<i64>),
    kinds: &[String],
    episode_types: &[&str],
) -> anyhow::Result<Vec<Item>> {
    if query.trim().is_empty() || !wants_items(kinds) {
        return Ok(vec![]);
    }
    let query = about.map_or(query, |a| a.title.as_str());
    let rank = search::Rank {
        as_of: Some(when.1.unwrap_or_else(|| reads.now())),
        diverse: true,
        group: 0,
        classic: false,
        graph: false,
        widen_until: None,
    };
    let filter = |source_kinds: Vec<String>| search::passages::PassageFilter {
        occurred_from: when.0,
        occurred_to: when.1,
        source_kinds,
        ..Default::default()
    };
    let wide = filter(source_kinds(kinds));
    let notes = search::passages::PassageFilter {
        after_ranking_fetch: Some(NOTES_FETCH),
        ..filter(vec!["advice".into(), "compile".into()])
    };
    let (all, advice) = tokio::join!(
        reads.passages(store, who, Some(query), &wide, ITEM_POOL, rank),
        async {
            match kinds.is_empty() {
                true => Some(
                    reads
                        .passages(store, who, Some(query), &notes, NOTES, rank)
                        .await,
                ),
                false => None,
            }
        }
    );
    crate::phases::mark("passage search");
    let all = all?;
    let mut from = all.from;
    // The advice and skills searched apart come after the rest: kept in their own right, not ahead of it.
    let mut found: Vec<(search::passages::PassageHit, bool)> =
        all.items.into_iter().map(|p| (p, false)).collect();
    if let Some(a) = advice.transpose()? {
        from.extend(a.from);
        found.extend(a.items.into_iter().map(|p| (p, true)));
    }
    let mut seen = HashSet::new();
    let mut out: Vec<(Item, search::passages::PassageHit)> = vec![];
    for (p, apart) in found {
        let e = p.passage.episode_id.clone();
        // The rest hold `ITEMS` rows at most; a note searched apart is a row beyond them (its search read `NOTES`).
        if seen.contains(&e) || (!apart && out.len() >= ITEMS) {
            continue;
        }
        if !episode_types.is_empty()
            && !reads
                .episode_type(&e)
                .is_some_and(|t| episode_types.contains(&t))
        {
            continue;
        }
        let document = reads.sessions().find_map(|s| s.vis().document_of(&e));
        let Some(kind) = kind_of(&p.passage.source, document, &p.passage.about) else {
            continue;
        };
        if !kinds.is_empty() && !kinds.contains(&kind) {
            continue;
        }
        seen.insert(e.clone());
        let item = Item {
            kind,
            episode_id: e.clone(),
            source: p.passage.source.clone(),
            occurred_at: p.passage.occurred_at,
            title: String::new(),
            text: super::passage_text(reads, &p, query),
            score: p.score,
            judged: None,
            named: false,
            scope: reads
                .fans_out()
                .then(|| reads.scope_of(&from, &e).to_string()),
            document: document.map(str::to_string),
            state: None,
            about: p.passage.about.clone(),
        };
        out.push((item, p));
    }
    // Each one's title, from its record (read once per server, `crate::arrivals::titled`).
    let ask: Vec<(String, String)> = out
        .iter()
        .map(|(i, _)| (i.episode_id.clone(), i.source.clone()))
        .collect();
    let mut titles: HashMap<String, String> = HashMap::new();
    for s in reads.sessions() {
        for (id, t) in crate::arrivals::titled(store, s, who, &ask).await? {
            titles
                .entry(id)
                .or_insert_with(|| t.shown().unwrap_or(t.title));
        }
    }
    let mut items: Vec<Item> = out
        .into_iter()
        .map(|(mut i, p)| {
            let line = titles.remove(&i.episode_id);
            i.state = match i.kind.as_str() {
                "pr" => line
                    .as_deref()
                    .and_then(pr_state)
                    .or_else(|| pr_state(&p.passage.text)),
                _ => None,
            };
            i.title = match line.map(|l| title_of(&l)) {
                Some(t) if !t.is_empty() && !t.starts_with("Session ") => t,
                _ => title_of(&p.passage.text),
            };
            i
        })
        .collect();
    // A pull request's state and title from its record's whole first line: the title held for it is cut at 120
    // characters, which for a long title cuts off the `(pr …, merged …)` tail that says both.
    let prs: Vec<String> = items
        .iter()
        .filter(|i| i.kind == "pr" && i.state.is_none())
        .map(|i| i.episode_id.clone())
        .collect();
    if !prs.is_empty() {
        let found = reads.episodes(store, who, &prs).await?;
        for i in items
            .iter_mut()
            .filter(|i| i.kind == "pr" && i.state.is_none())
        {
            if let Some((_, ep)) = found.get(&i.episode_id) {
                let body = String::from_utf8_lossy(&ep.body);
                if let Some(state) = pr_state(&body) {
                    i.state = Some(state);
                    // Its first line less the tail, so a long title is cut at its own end, not mid-tail.
                    let first = readable(&body)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .trim_end();
                    let head = first
                        .strip_suffix(')')
                        .and_then(|f| f.rsplit_once(" ("))
                        .map_or(first, |(h, _)| h);
                    i.title = title_of(head);
                }
            }
        }
    }
    advice_titles(reads, store, who, &mut items).await?;
    // A skill as a person reads it ([`readable`]): the passage that matched may be its compiler's record (the
    // sources it was compiled from, which name every repository and pull request it learned from), and its title and
    // excerpt were then that record. Each is read whole, and titled and excerpted from the skill itself.
    let skills: Vec<String> = items
        .iter()
        .filter(|i| i.kind == "skill")
        .map(|i| i.episode_id.clone())
        .collect();
    if !skills.is_empty() {
        let found = reads.episodes(store, who, &skills).await?;
        for i in items.iter_mut().filter(|i| i.kind == "skill") {
            if let Some((_, ep)) = found.get(&i.episode_id) {
                let body = String::from_utf8_lossy(&ep.body);
                let text = readable(&body);
                i.title = title_of(text);
                i.text = super::best_window(text, query, super::PASSAGE_CHARS);
            }
        }
    }
    Ok(items)
}
