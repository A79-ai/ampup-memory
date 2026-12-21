//! Fact search ranked by the graph too ([`Rank::graph`]), as Graphiti (Zep's open-source graph memory) ranks:
//!
//! - Three ranked lists. The keyword and the meaning lists are the usual ones, fused by reciprocal rank with
//!   Graphiti's k ([`k`]) in place of the blend (see `ranked`). The third is a walk: the facts one link from where it
//!   starts, ranked against the query.
//! - The walk starts from the center, the entity the query names by identifier ([`super::named`]) when the
//!   reader may read it, else from the entities behind the best hits ([`from`]), as Graphiti does when told nowhere to
//!   start. It goes one link each way, not Graphiti's three: through a repository, three links reach every pull
//!   request in it. And it starts one link out: the starting entities' own facts are already the best hits, so the
//!   walk lists only what they link to and what links to them.
//! - The lists are merged by rank: a fact scores `1 / (k + rank)` in each list it is in, summed. A hit's keyword and
//!   meaning parts are as `ranked` scored them; its walk part is scaled by its origin as they are (an agent's note
//!   counts `AGENT_SCALE` as much).
//! - With a center, Graphiti's node-distance rerank: the center's facts first, in the order a search of them alone
//!   ranks them, then the facts of what is one link from it, then the rest, each by its merged score.
//!
//! A link is read as the entity page reads it: a fact's `value_ref`, or a value that is an entity id, out; another
//! entity's fact whose `value_ref` or value is it, in. Only facts the reader may read count, so a link they can't see
//! never brings anything in, and every fact the walk finds is searched as they read it, like any other.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;

use super::{Col, Filter, Hit, IndexPin, Lit, Miss, Rank, knob, named, scan, search_why_once};
use crate::{FactId, Principal, Scope, Store};

/// Whether a scope that doesn't say ranks by the graph (`AMPUP_MEMORY_RANK_GRAPH`): on unless set to 0.
pub fn from_env() -> bool {
    knob("GRAPH", 1.0) > 0.0
}

/// The reciprocal-rank constant of the graph ranking (`AMPUP_MEMORY_RANK_GRAPH_K`): Graphiti's 1, so a list's first
/// fact scores 1, its second ½ and its third ⅓.
pub fn k() -> f32 {
    knob("GRAPH_K", 1.0).max(0.01)
}

/// Hits at least each list holds (`AMPUP_MEMORY_RANK_GRAPH_LIST`): Graphiti's lists are twice the hits asked, so a
/// page of 30 ranks over lists of 60.
fn list() -> usize {
    knob("GRAPH_LIST", 60.0).max(1.0) as usize
}

/// How many of the best hits' entities a walk starts from when the query names none
/// (`AMPUP_MEMORY_RANK_GRAPH_FROM`).
fn from() -> usize {
    knob("GRAPH_FROM", 5.0).max(1.0) as usize
}

/// Entities a walk reaches at most each way, as the entity page lists at most (`AMPUP_MEMORY_RANK_GRAPH_LINKS`).
fn links() -> usize {
    knob("GRAPH_LINKS", 200.0).max(1.0) as usize
}

/// Whether `v` reads as an entity id: a type, a colon, a key (the entity page's test).
fn entity_like(v: &str) -> bool {
    let Some((t, k)) = v.split_once(':') else {
        return false;
    };
    !t.is_empty()
        && !k.is_empty()
        && t.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && !k.contains(char::is_whitespace)
}

fn entities(ids: &[String]) -> Vec<Lit> {
    ids.iter().map(|e| Lit::Str(e.clone())).collect()
}

/// The entities one link from `origins`, as the reader reads the links at `valid_at` (now when None or not a time),
/// the origins themselves left out: what their facts point to, then what points to them, at most [`links`] each way.
async fn neighbours(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    who: &Principal,
    origins: &[String],
    valid_at: Option<i64>,
) -> Result<Vec<String>> {
    let past = valid_at.filter(|&t| t > 0 && t < i64::MAX);
    let at = Some(past.unwrap_or(i64::MAX));
    let from: HashSet<&str> = origins.iter().map(String::as_str).collect();
    let mut out = BTreeSet::new();
    for (commit, f) in scan(
        store,
        scope,
        &Filter::In(Col::Entity, entities(origins)),
        past.is_some(),
    )
    .await?
    {
        if crate::is_note_fact(&f) || !vis.allows(&commit, &f, who, at) {
            continue;
        }
        let to = match f.value_ref.as_deref() {
            Some(r) => Some(r.to_string()),
            None => entity_like(&f.value).then(|| f.value.clone()),
        };
        if let Some(to) = to.filter(|to| !from.contains(to.as_str())) {
            out.insert(to);
        }
    }
    let naming = Filter::Or(vec![
        Filter::In(Col::ValueRef, entities(origins)),
        Filter::In(Col::Value, entities(origins)),
    ]);
    let mut into = BTreeSet::new();
    for (commit, f) in scan(store, scope, &naming, past.is_some()).await? {
        if crate::is_note_fact(&f) || !vis.allows(&commit, &f, who, at) {
            continue;
        }
        if !from.contains(f.entity.as_str()) {
            into.insert(f.entity.to_string());
        }
    }
    let mut near: Vec<String> = out.into_iter().take(links()).collect();
    let seen: HashSet<String> = near.iter().cloned().collect();
    near.extend(into.into_iter().filter(|e| !seen.contains(e)).take(links()));
    Ok(near)
}

/// What a search ranked by the graph found in one scope, before any of it is merged (see the module): each list in its
/// own order, each hit with its keyword and meaning parts as `ranked` scored them. [`merge_by_rank`] merges it as the
/// graph ranking does; a caller may order it another way.
#[derive(Clone, Debug)]
pub struct Candidates {
    /// The hits the search returns at most.
    pub k: usize,
    /// The keyword and meaning lists fused by reciprocal rank, best first; a deeper pool's hits after the first's.
    pub main: Vec<Hit>,
    /// The facts one link from where the walk started, ranked against the query, best first.
    pub walk: Vec<Hit>,
    /// The entities the query names by identifier that the reader may read: the center. Empty: no center.
    pub centers: Vec<String>,
    /// The center's facts, ranked against the query alone, best first.
    pub center_hits: Vec<Hit>,
    /// The entities one link from the center (else from the entities behind the best hits).
    pub near: Vec<String>,
    /// With `explain`, the candidates the main list found that aren't among its hits, and why.
    pub missed: Vec<Miss>,
}

impl Candidates {
    /// Every hit of every list, each fact once, in list order: main, walk, then the center's.
    pub fn hits(&self) -> impl Iterator<Item = &Hit> {
        let mut seen = HashSet::new();
        self.main
            .iter()
            .chain(&self.walk)
            .chain(&self.center_hits)
            .filter(move |h| seen.insert(h.fact.fact_id.clone()))
    }

    /// The first `n` facts of each list, each fact once: the keyword list's and the meaning list's (read apart from
    /// `main`, where they're fused: a fact's part from a side is `1 / (k + its rank there)`, so the larger the part,
    /// the higher it ranked on that side), the walk's, and the named entity's. Nothing merged or ranked: what a
    /// model asked to order the search is shown (`jev_rank`). `main` holds the fused lists' best (at least 60), so a
    /// fact in either side's first 20 is nearly always in it.
    pub fn firsts(&self, n: usize) -> HashSet<FactId> {
        let side = |part: fn(&Hit) -> f32| {
            let mut on: Vec<&Hit> = self.main.iter().filter(|h| part(h) > 0.0).collect();
            on.sort_by(|a, b| part(b).total_cmp(&part(a)));
            on.into_iter()
                .take(n)
                .map(|h| h.fact.fact_id.clone())
                .collect::<Vec<_>>()
        };
        side(|h| h.parts.keyword)
            .into_iter()
            .chain(side(|h| h.parts.meaning))
            .chain(self.walk.iter().take(n).map(|h| h.fact.fact_id.clone()))
            .chain(
                self.center_hits
                    .iter()
                    .take(n)
                    .map(|h| h.fact.fact_id.clone()),
            )
            .collect()
    }

    /// How many hits its lists hold together, a fact in two counted twice.
    pub fn listed(&self) -> usize {
        self.main.len() + self.walk.len() + self.center_hits.len()
    }

    /// Without the facts `drop` holds, from every list: another scope's copy is kept instead.
    pub fn without(mut self, drop: &HashSet<FactId>) -> Candidates {
        for l in [&mut self.main, &mut self.walk, &mut self.center_hits] {
            l.retain(|h| !drop.contains(&h.fact.fact_id));
        }
        self.missed.retain(|m| !drop.contains(&m.hit.fact.fact_id));
        self
    }
}

/// [`super::search_why`] ranked by the graph too (see the module): what [`candidates`] finds, merged by
/// [`merge_by_rank`].
#[allow(clippy::too_many_arguments)]
pub(super) async fn search_why_graph(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    pin: Option<&IndexPin>,
    who: &Principal,
    query: &str,
    k_hits: usize,
    valid_at: Option<i64>,
    filter: Option<&Filter>,
    rank: Rank,
    explain: bool,
) -> Result<(Vec<Hit>, Vec<Miss>)> {
    let found = candidates(
        store, scope, vis, pin, who, query, k_hits, valid_at, filter, rank, explain,
    )
    .await?;
    Ok(merge_by_rank(found))
}

/// The three lists a search ranked by the graph merges, and its center (see the module), unmerged.
#[allow(clippy::too_many_arguments)]
pub(super) async fn candidates(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    pin: Option<&IndexPin>,
    who: &Principal,
    query: &str,
    k_hits: usize,
    valid_at: Option<i64>,
    filter: Option<&Filter>,
    rank: Rank,
    explain: bool,
) -> Result<Candidates> {
    let list = k_hits.max(list());
    let within = |only: Filter| Filter::and(filter.cloned().into_iter().chain([only]));
    let (main, missed) = search_why_once(
        store, scope, vis, pin, who, query, list, valid_at, filter, rank, explain,
    )
    .await?;

    // The center: what the query names by identifier, as far as the reader may read it, its facts ranked alone.
    let named = named(query);
    let center_hits = match named.is_empty() {
        true => vec![],
        false => {
            let by_id = within(Filter::In(Col::Entity, entities(&named)));
            search_why_once(
                store,
                scope,
                vis,
                pin,
                who,
                query,
                list,
                valid_at,
                Some(&by_id),
                rank,
                false,
            )
            .await?
            .0
        }
    };
    let mut centers: Vec<String> = vec![];
    for h in &center_hits {
        let e = h.fact.entity.to_string();
        if !centers.contains(&e) {
            centers.push(e);
        }
    }

    // The walk: from the center, else from the entities behind the best hits; one link out.
    let origins: Vec<String> = match centers.is_empty() {
        false => centers.clone(),
        true => {
            let mut seen = HashSet::new();
            main.iter()
                .map(|h| h.fact.entity.to_string())
                .filter(|e| seen.insert(e.clone()))
                .take(from())
                .collect()
        }
    };
    let near = match origins.is_empty() {
        true => vec![],
        false => neighbours(store, scope, vis, who, &origins, valid_at).await?,
    };
    let walk = match near.is_empty() {
        true => vec![],
        false => {
            let in_near = within(Filter::In(Col::Entity, entities(&near)));
            search_why_once(
                store,
                scope,
                vis,
                pin,
                who,
                query,
                list,
                valid_at,
                Some(&in_near),
                rank,
                false,
            )
            .await?
            .0
        }
    };

    Ok(Candidates {
        k: k_hits,
        main,
        walk,
        centers,
        center_hits,
        near,
        missed,
    })
}

/// The walk alone, from `origins` the caller chose: the facts of those entities and of the entities one link from
/// them ([`neighbours`]), ranked against the query, best first. A search that answers with source text and starts the walk from what that
/// found asks for this (the server's general search), where [`candidates`] starts it from the best fact hits. Each
/// hit is scored as [`merge_by_rank`] scores a fact only the walk found (`1 / (k + rank)`, an agent's note counting
/// `AGENT_SCALE` as much), and the list is in that order. At least [`list`] hits where there are as many, so a
/// caller that leaves some out still has `k_hits`. Only facts the reader may read, within `filter`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn walk(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    pin: Option<&IndexPin>,
    who: &Principal,
    query: &str,
    origins: &[String],
    k_hits: usize,
    valid_at: Option<i64>,
    filter: Option<&Filter>,
    rank: Rank,
) -> Result<Vec<Hit>> {
    if origins.is_empty() {
        return Ok(vec![]);
    }
    // The origins' own facts too: nothing else in such a search finds a fact about what the query names.
    let mut near = origins.to_vec();
    near.extend(neighbours(store, scope, vis, who, origins, valid_at).await?);
    let in_near = Filter::and(
        filter
            .cloned()
            .into_iter()
            .chain([Filter::In(Col::Entity, entities(&near))]),
    );
    let (mut hits, _) = search_why_once(
        store,
        scope,
        vis,
        pin,
        who,
        query,
        k_hits.max(list()),
        valid_at,
        Some(&in_near),
        rank,
        false,
    )
    .await?;
    let rrf = k();
    for (r, h) in hits.iter_mut().enumerate() {
        let scale = match h.parts.origin > 0.0 {
            true => h.parts.origin,
            false => 1.0,
        };
        let part = scale / (rrf + r as f32);
        h.score = part;
        h.parts.keyword = 0.0;
        h.parts.meaning = 0.0;
        h.parts.walk = part;
    }
    // A stable sort: equal scores keep the order the search ranked them in.
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok(hits)
}

/// The graph ranking's merge of what [`candidates`] found: the lists merged by rank, then, with a center, its facts
/// first, then those one link from it, then the rest (see the module). At most `k` hits; with `explain`, what the
/// main list missed that the merge doesn't show.
pub fn merge_by_rank(found: Candidates) -> (Vec<Hit>, Vec<Miss>) {
    let Candidates {
        k: k_hits,
        main,
        walk,
        centers,
        center_hits,
        near,
        missed,
    } = found;
    // Merge by rank. The main list's scores are its keyword and meaning ranks; a deeper pool's hits come after the
    // first pool's (see `search_why_once`), so its scores are kept from rising above those before them.
    let rrf = k();
    let mut merged: Vec<Hit> = vec![];
    let mut at: HashMap<FactId, usize> = HashMap::new();
    let mut ceiling = f32::INFINITY;
    for mut h in main {
        h.score = h.score.min(ceiling);
        ceiling = h.score;
        at.insert(h.fact.fact_id.clone(), merged.len());
        merged.push(h);
    }
    for (r, mut h) in walk.into_iter().enumerate() {
        // An agent's note counts `AGENT_SCALE` as much here too, as `ranked` scaled its other parts.
        let scale = match h.parts.origin > 0.0 {
            true => h.parts.origin,
            false => 1.0,
        };
        let part = scale / (rrf + r as f32);
        match at.get(&h.fact.fact_id) {
            Some(&i) => {
                merged[i].score += part;
                merged[i].parts.walk = part;
            }
            None => {
                h.score = part;
                h.parts.keyword = 0.0;
                h.parts.meaning = 0.0;
                h.parts.walk = part;
                at.insert(h.fact.fact_id.clone(), merged.len());
                merged.push(h);
            }
        }
    }

    // With a center, rerank by distance from it: its facts in the order a search of them ranks them, then the facts
    // of what is one link from it, then the rest.
    let near: HashSet<&str> = near.iter().map(String::as_str).collect();
    let centered = !centers.is_empty();
    let mut center_order: HashMap<FactId, usize> = HashMap::new();
    if centered {
        for (i, h) in center_hits.into_iter().enumerate() {
            center_order.insert(h.fact.fact_id.clone(), i);
            if !at.contains_key(&h.fact.fact_id) {
                at.insert(h.fact.fact_id.clone(), merged.len());
                merged.push(h);
            }
        }
    }
    let distance = |h: &Hit| -> u8 {
        if centers.iter().any(|c| c.as_str() == h.fact.entity.as_str()) {
            0
        } else if near.contains(h.fact.entity.as_str()) {
            1
        } else {
            2
        }
    };
    let mut ranked: Vec<(u8, usize, Hit)> = merged
        .into_iter()
        .enumerate()
        .map(|(i, h)| (if centered { distance(&h) } else { 2 }, i, h))
        .collect();
    ranked.sort_by(|(da, ia, a), (db, ib, b)| {
        da.cmp(db)
            .then_with(|| {
                match (
                    *da,
                    center_order.get(&a.fact.fact_id),
                    center_order.get(&b.fact.fact_id),
                ) {
                    (0, Some(x), Some(y)) => x.cmp(y),
                    _ => std::cmp::Ordering::Equal,
                }
            })
            .then(b.score.total_cmp(&a.score))
            .then(ia.cmp(ib))
    });
    // Each group is scored above every later one, so a merge of scopes by score keeps the order: no merged score
    // reaches `step` (three lists at most 1/k each, and 1 more for the time the query names).
    let step = 3.0 / rrf + 2.0;
    let mut out: Vec<Hit> = vec![];
    let mut shown: HashSet<FactId> = HashSet::new();
    for (d, _, mut h) in ranked {
        if out.len() >= k_hits {
            break;
        }
        if !shown.insert(h.fact.fact_id.clone()) {
            continue;
        }
        h.group.retain(|f| shown.insert(f.fact_id.clone()));
        if centered && d < 2 {
            h.parts.graph_distance = Some(d);
            h.parts.lift = step * f32::from(2 - d);
            h.score += h.parts.lift;
        }
        out.push(h);
    }
    // What the merge shows was found, not missed.
    let shown: HashSet<&FactId> = out
        .iter()
        .flat_map(|h| std::iter::once(&h.fact).chain(&h.group))
        .map(|f| &f.fact_id)
        .collect();
    let missed = missed
        .into_iter()
        .filter(|m| !shown.contains(&m.hit.fact.fact_id))
        .collect();
    (out, missed)
}
