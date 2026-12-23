//! The search every caller runs: `/search`, `search_memory` (its JSON answer and its text answer, `super::cards`),
//! the prompt hook's recall and `ask_memory`. Its answer is three lists, in this order:
//!
//! 1. By name ([`by_name`]): what the query names exactly (a pull request or ticket by its number, a session by its
//!    id, a skill by its name, an advice note by its title) comes back as its own row, ahead of every other, never
//!    cut.
//! 2. The hybrid list ([`source_text`], `Reads::passages`): one search of the episodes' text by keyword and by
//!    meaning, merged by rank, the best [`ITEMS`] episodes, each one row of its kind ([`kind_of`]) shown by its best
//!    passage: a pull request, a ticket, a thread, a session, an advice note, a skill. A match on meaning alone
//!    counts. Advice and skills are kept as documents whose text is indexed, so source text finds them, and up to
//!    [`NOTES`] more of them are searched for apart; their working files (indexes, graphs, candidates) are left out.
//! 3. The graph list ([`lists`], `fact_search::walk`): the facts of, and one link from, the entities the query names by
//!    number or id, else those it calls by name ([`called`]: `Jane Roe` is `contact:jane_roe`) and those the first
//!    [`WALK_FROM`] hybrid rows are about, at most [`GRAPH_ROWS`], less any fact a shown row's excerpt already states
//!    ([`states`]). This is where a general search's facts come from: a fact that only matches the query's words or
//!    meaning is not a row of its own, its episode is.
//!
//! Then the hybrid rows are cut at the steep drop in their own scores, if there is one ([`cut`]): the hybrid
//! search's fused score, in its order. No model rates a row. The graph rows are all kept, in the walk's order, after
//! the hybrid rows. Grouped by kind ([`groups`]), the item kinds go in order of their first row and facts last.
//!
//! No search asks for facts alone: facts are no longer extracted by default, so a fact is only ever a graph row.
//!
//! Callers differ only in which kinds they ask for and how they write the rows.

use std::collections::{HashMap, HashSet};
use std::future::Future;

use serde_json::{Value, json};

use super::fact_search;
use super::reads::Reads;
use crate::{Principal, Store, search};

/// The kinds of row `/search`'s `kinds` option asks for, as each row's `kind` names them. A graph row's kind is
/// `fact`, which no option asks for: asking for none of these kinds is what brings the graph rows.
pub(super) const KINDS: [&str; 6] = ["pr", "ticket", "thread", "session", "advice", "skill"];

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
    /// Found by name: pinned first, never cut.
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
    /// As a search's JSON answer writes it.
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "kind": self.kind, "episode_id": self.episode_id, "source": self.source,
            "source_kind": search::passages::source_kind(&self.source),
            "occurred_at": self.occurred_at, "title": self.title, "text": self.text,
            "score": self.score,
        });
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

/// A general search's two lists, before the hybrid list is cut (see the module): the hybrid list (`hybrid`:
/// [`source_text`]'s items, in its order) and the graph list, the facts of, and one link from, where the walk starts
/// (`fact_search::walk`), in the walk's order.
///
/// The walk starts from the entities the query names (`named`), and then runs beside the hybrid search; else from
/// the entities the query calls by name ([`called`], looked up beside the hybrid search), then those the first
/// [`WALK_FROM`] hybrid rows are about, in the hybrid search's own order. A name is only a likely match, so it adds to
/// where the walk starts and never replaces it. The facts of what the query names or calls come first in the graph list,
/// then the rest, each in the walk's order. A hybrid row that the query names is left out: it is a named row
/// already. Which facts the rows already say is decided once the rows shown are known ([`cut`]). `facts`: whether the
/// search asks for facts; if not, nothing is walked.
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
    let (mut items, found, asked) = match facts && named.entities.is_empty() {
        true => {
            let (items, called) = tokio::join!(hybrid, called(reads, store, who, plan.query));
            crate::phases::mark("hybrid list and names");
            let mut origins = called.clone();
            for e in items.iter().take(WALK_FROM).flat_map(|i| &i.about) {
                if !origins.contains(e) {
                    origins.push(e.clone());
                }
            }
            let found = walk(origins).await;
            (items, found, called)
        }
        false => {
            let origins = match facts {
                true => named.entities.clone(),
                false => vec![],
            };
            let (items, found) = tokio::join!(hybrid, walk(origins.clone()));
            (items, found, origins)
        }
    };
    let mut found = found?;
    crate::phases::mark("graph walk");
    // What the query asks about, before what is only linked to it or to the rows: a page has room for few entities, and
    // a person with one fact is outranked by any account with hundreds. The walk's order is kept within each.
    found
        .hits
        .items
        .sort_by_key(|h| !asked.iter().any(|e| *e == *h.fact.entity));
    found.asked = asked;
    items.retain(|i| !named.items.iter().any(|n| n.episode_id == i.episode_id));
    Ok((found, items))
}

/// Cuts a general search's hybrid rows (`items`, in the hybrid search's order) at the steep drop in their scores
/// ([`step_cut`]), if there is one: the hybrid search's own fused scores ([`scaled`]). The rows that score at least
/// the lowest one above the drop are kept, in the order found; all of them where the scores have no such drop. The
/// advice notes and skills searched apart are cut by the same score. No model rates a row. Named rows are never cut:
/// they come first, always kept.
///
/// Then the graph rows (`found`), in the order of [`lists`], after the hybrid rows: a fact that an excerpt the answer shows
/// already states is left out ([`states`]), and at most [`GRAPH_ROWS`] are kept, noted as what the read returned
/// (`Reads::served`). Only the rows shown count: the `named` ones and the first `rows` of `items`. A fact whose episode
/// was cut, or is shown by a part that says something else, is said nowhere else in the answer. A fact about what the
/// query asks for is never left out: it is the answer, and the text answer may show another line of its episode than the
/// excerpt read here (`super::cards` picks the best unit of the whole episode).
pub(super) fn cut(
    reads: &Reads,
    query: &str,
    named: &[Item],
    rows: usize,
    found: &mut fact_search::Found,
    items: &mut Vec<Item>,
) {
    let mut sorted: Vec<f64> = items.iter().map(|i| scaled(i.score)).collect();
    sorted.sort_by(|a, b| b.total_cmp(a));
    let keep = step_cut(&sorted);
    if let Some(&lowest) = sorted
        .get(keep.wrapping_sub(1))
        .filter(|_| keep < sorted.len())
    {
        items.retain(|i| scaled(i.score) >= lowest);
        eprintln!(
            "search: kept {} of {} hybrid rows at the step in their scores",
            items.len(),
            sorted.len()
        );
    }
    let mut excerpts: HashMap<&str, String> = HashMap::new();
    for i in named.iter().chain(items.iter().take(rows)) {
        let text = super::best_window(&i.text, query, super::cards::SNIPPET_CHARS);
        excerpts.insert(&i.episode_id, spaced(&text));
    }
    let asked = std::mem::take(&mut found.asked);
    let said = |f: &crate::Fact| {
        !asked.iter().any(|e| *e == *f.entity)
            && f.source_episodes
                .iter()
                .filter_map(|e| excerpts.get(e.as_str()))
                .any(|text| states(text, f))
    };
    let hits = &mut found.hits.items;
    hits.retain(|h| !said(&h.fact));
    // A kept fact's group (its entity's other facts from the same sources) leaves the same ones out.
    for h in hits.iter_mut() {
        h.group.retain(|f| !said(f));
    }
    hits.truncate(GRAPH_ROWS);
    reads.served(hits);
}

/// `text`'s words in lower case, one space around each: what a phrase is looked for in whole.
fn spaced(text: &str) -> String {
    let mut out = String::from(" ");
    for w in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        out.extend(w.chars().flat_map(char::to_lowercase));
        out.push(' ');
    }
    out
}

/// Whether an excerpt ([`spaced`]) states `f`: it holds the fact's value whole, and either its entity's name or the
/// fact's quote. The value alone is not enough: `yes`, `2` or a title says nothing of whom it is about.
fn states(excerpt: &str, f: &crate::Fact) -> bool {
    let holds = |text: &str| {
        let text = spaced(text);
        text.len() > 1 && excerpt.contains(&text)
    };
    let name = f.entity.split_once(':').map_or(&*f.entity, |(_, k)| k);
    holds(&f.value) && (holds(name) || f.quote.as_deref().is_some_and(holds))
}

/// A hybrid row's fused score (the sum of `1 / (search::RRF_K + rank)` over the keyword and the meaning rankings it
/// is in) as a share of the most a row can score, first in both: 1 for that row, 1/2 for a row first in one ranking
/// alone, about 0.27 for one 50th in one alone. So a row that both rankings put near the top scores near 1, and one
/// that only its words or only its meaning found scores 1/2 at most.
fn scaled(score: f32) -> f64 {
    f64::from(score) * f64::from(search::RRF_K) / 2.0
}

/// A ranking knob (`search::knob`) read to six places: as `f32`, 0.3 is 0.3000000119, and a score of exactly 0.3
/// is to meet a knob set to 0.3.
fn six_places(name: &str, default: f32) -> f64 {
    (f64::from(search::knob(name, default)) * 1e6).round() / 1e6
}

/// Rows of a window around a cut that [`step`] reads the fall across: a drop is steep only if enough of it happens
/// within this many rows in a row.
const STEP_ROWS: usize = 3;

/// How many of a general search's hybrid rows to keep, given their scores sorted high to low ([`scaled`]; [`step`],
/// with the deployment's knobs): the rows above the steep drop in the scores, all of them where there is none.
///
/// A drop is steep when both hold: the rows above it score at least `AMPUP_MEMORY_RANK_STEP_HEIGHT` (0.3 when unset)
/// more on average than the rows below, and at least `AMPUP_MEMORY_RANK_STEP_STEEP` of that (0.5 when unset) falls
/// within three rows in a row.
fn step_cut(sorted: &[f64]) -> usize {
    step(
        sorted,
        six_places("STEP_HEIGHT", 0.3),
        six_places("STEP_STEEP", 0.5),
    )
}

/// How many of `sorted` (scores, high to low) come before the steep drop in them: the rows a search keeps.
///
/// Where a few episodes match a query by both their words and their meaning, both rankings put them near the top, and
/// they score near 1; the rest, which only one ranking found or both put far down, score 1/2 or less. Where that
/// step is, and how many rows are above it, differs by query, so no fixed score and no fixed count finds it. This
/// fits the step instead: for every cut `c` from 1 to `n - 1`, the rows above the cut are read as one flat level
/// (their mean) and the rows below as another, and the cut whose two levels fit the scores with the least squared
/// error is the step (the first such cut on a tie). One pass, with running sums: a cut's error is the sum of the
/// squares less each side's sum squared over its count.
///
/// The step is a steep drop only if both hold:
///
/// - its height (the mean above less the mean below) is at least `height`;
/// - at least `steep` of that height falls within [`STEP_ROWS`] rows in a row that hold the cut (the row above it
///   and the row below it among them). A long even slope has a best cut too, and a tall one, but no three rows of
///   it fall far.
///
/// Steep: the rows above the cut are kept, `c` of them. Not steep: every row is kept, the scores saying nothing
/// about where the answers end. Fewer than 4 rows are all kept: too few to tell a step from chance.
fn step(sorted: &[f64], height: f64, steep: f64) -> usize {
    let n = sorted.len();
    if n < 4 {
        return n;
    }
    let total: f64 = sorted.iter().sum();
    // The cut with the least squared error is the one whose sides' sums squared over their counts add up highest.
    let (mut above, mut cut, mut best) = (0.0, 1, f64::NEG_INFINITY);
    for c in 1..n {
        above += sorted[c - 1];
        let below = total - above;
        let fit = above * above / c as f64 + below * below / (n - c) as f64;
        if fit > best {
            (cut, best) = (c, fit);
        }
    }
    let above: f64 = sorted[..cut].iter().sum();
    let rise = above / cut as f64 - (total - above) / (n - cut) as f64;
    // The most the scores fall across a window of `STEP_ROWS` rows that holds the cut.
    let fall = (cut.saturating_sub(STEP_ROWS - 1)..cut)
        .map(|i| sorted[i] - sorted[(i + STEP_ROWS - 1).min(n - 1)])
        .fold(0.0, f64::max);
    match rise >= height && fall >= steep * rise {
        true => cut,
        false => n,
    }
}

/// The kinds of a search's rows in the order their groups are shown: the items' kinds in order of their first row
/// (the hybrid search's order), then `fact` where the answer has facts (`facts`). Facts are last: they are the graph
/// rows, which come after the hybrid rows. Kinds with no rows are left out.
pub(super) fn groups(facts: bool, items: &[Item]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for i in items {
        if !out.contains(&i.kind) {
            out.push(i.kind.clone());
        }
    }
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

/// Whether a search asking for `kinds` walks the graph for its facts: only one asking for every kind (none named).
pub(super) fn wants_facts(kinds: &[String]) -> bool {
    kinds.is_empty()
}

/// Episodes a search's hybrid list holds at most, before the advice notes and skills searched apart ([`NOTES`]):
/// each one row, cut at the step in their scores ([`cut`]).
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

/// What a query names exactly ([`by_name`]): each as its own row, and the pull requests, tickets and other entities
/// it names by id as the entities fact search's graph walk starts from (`search::naming`).
#[derive(Clone, Debug, Default)]
pub(super) struct Named {
    pub items: Vec<Item>,
    pub entities: Vec<String>,
}

/// The pull request or ticket a query names, by its title: `pr 14370` or `#14370` says nothing of what it is about,
/// so its words and meaning find the same rows whatever the number. Source text searches by the title in its place
/// ([`source_text`]).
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
}

/// Entity types a single word names (`Acme`): people, companies and deals. A word of any other type's name is mostly
/// just a word (`search`, `billing`).
const PARTIES: [&str; 11] = [
    "person",
    "contact",
    "rep",
    "account",
    "company",
    "customer",
    "organization",
    "deal",
    "competitor",
    "lead",
    "stakeholder",
];
/// The other types a name of several words, or one written as an id's key (`billing_rollout`), is looked up in, beside
/// those the scope's schemas declare.
const THINGS: [&str; 8] = [
    "topic", "feature", "project", "product", "meeting", "repo", "task", "finding",
];
/// Words of a query read for names, and of one name, at most: a prompt of pages is searched, not looked up.
const CALLED_WORDS: usize = 40;
const NAME_WORDS: usize = 6;

/// The names `query` may call an entity by, longest first: each run of up to [`NAME_WORDS`] of its words that neither
/// starts nor ends in a word that says nothing (`the`, `of`), as where its words start and end and the keys an entity
/// of that name has (`Jane Roe` is `jane_roe`; an email address is also its own key).
fn runs(query: &str) -> Vec<(std::ops::Range<usize>, Vec<String>)> {
    let words: Vec<String> = query
        .split_whitespace()
        .take(CALLED_WORDS)
        .map(|w| {
            let w = w.trim_matches(|c: char| !c.is_alphanumeric());
            let w = w.strip_suffix("'s").or(w.strip_suffix("’s")).unwrap_or(w);
            w.to_lowercase()
        })
        .collect();
    // A word that says something: `search::informative`, or a number (a name may end in one).
    let says =
        |w: &str| search::informative(w) || w.bytes().all(|b| b.is_ascii_digit()) && !w.is_empty();
    let mut out = vec![];
    for n in (1..=NAME_WORDS.min(words.len())).rev() {
        for (i, run) in words.windows(n).enumerate() {
            if !says(&run[0]) || !says(&run[n - 1]) || (n == 1 && run[0].chars().count() < 3) {
                continue;
            }
            let key = slug(&run.join(" ")).replace('-', "_");
            if key.is_empty() || key.bytes().all(|b| b.is_ascii_digit() || b == b'_') {
                continue;
            }
            let mut keys = vec![key];
            if n == 1 && run[0].contains('@') {
                keys.push(run[0].clone());
            }
            out.push((i..i + n, keys));
        }
    }
    out
}

/// The entities `query` calls by name that the reader may read, longest name first: `Jane Roe's title` calls
/// `contact:jane_roe`, `the Acme renewal` calls `account:acme`. An entity's name is its id's key, so this looks up ids:
/// no list of names is read, and one known only by another name (an alias) isn't found. A name within a longer one that
/// was found (`Jane` in `Jane Roe`) names nothing of its own. A lookup that fails finds none: the search still runs.
async fn called(reads: &Reads, store: &Store, who: &Principal, query: &str) -> Vec<String> {
    let runs = runs(query);
    let mut types: Vec<&str> = PARTIES.iter().chain(&THINGS).copied().collect();
    for s in reads.sessions() {
        for t in s.vis().schema.iter().flat_map(|s| s.types.keys()) {
            if !types.contains(&t.as_str()) {
                types.push(t);
            }
        }
    }
    let ids = |(at, keys): &(std::ops::Range<usize>, Vec<String>)| -> Vec<String> {
        let whole = at.len() > 1 || keys[0].contains('_');
        let types = match whole {
            true => &types[..],
            false => &types[..PARTIES.len()],
        };
        keys.iter()
            .flat_map(|k| types.iter().map(move |t| format!("{t}:{k}")))
            .collect()
    };
    let asked: Vec<String> = runs.iter().flat_map(ids).collect();
    if asked.is_empty() {
        return vec![];
    }
    let read = reads
        .read_in(store, who, search::Col::Entity, &asked, Some(i64::MAX))
        .await;
    let known: HashSet<String> = match read {
        Ok(facts) => facts.into_iter().map(|f| f.entity.to_string()).collect(),
        Err(e) => {
            eprintln!("search: names: {}", super::writer::redacted(&e));
            return vec![];
        }
    };
    let mut out: Vec<String> = vec![];
    let mut taken: Vec<std::ops::Range<usize>> = vec![];
    for run in &runs {
        if taken
            .iter()
            .any(|t| t.start <= run.0.start && run.0.end <= t.end)
        {
            continue;
        }
        let found: Vec<String> = ids(run).into_iter().filter(|i| known.contains(i)).collect();
        if !found.is_empty() {
            taken.push(run.0.clone());
            out.extend(
                found
                    .into_iter()
                    .filter(|e| !out.contains(e))
                    .collect::<Vec<_>>(),
            );
        }
    }
    out.truncate(NAMED_MAX * 2);
    out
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
/// answers. An episode that only matches in meaning is a row like any other, scored as the hybrid search scores it
/// and cut with the rest ([`cut`]). Of the `kinds` asked (every kind when none) and of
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
    if query.trim().is_empty() {
        return Ok(vec![]);
    }
    let query = about.map_or(query, |a| a.title.as_str());
    let rank = search::Rank {
        as_of: Some(when.1.unwrap_or_else(|| reads.now())),
        diverse: true,
        group: 0,
        classic: false,
        graph: false,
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
