//! Fact search ranked by the graph too ([`Rank::graph`]).
//!
//! - A fact's score is how well it matched, not where it came in a list: `KEYWORD_WEIGHT` times its keyword match
//!   plus `MEANING_WEIGHT` times its similarity to the query, each between 0 and 1 (see `ranked`).
//! - The graph only brings in what the two searches didn't find. A walk goes one link each way from the center, the
//!   entity the query names by identifier ([`super::named_entities`]) when the reader may read it, else from the
//!   entities behind the best hits ([`from`]). One link, not three: through a repository, three links reach every
//!   pull request in it. A fact the walk adds scores [`WALK_SCALE`] of its own match (its time tier, if any, kept whole); a fact the
//!   searches found gains nothing from being linked.
//! - Tiers, each wholly before the next ([`super::TIER`]): with a center, its facts in the order a search of them
//!   alone ranks them, then the facts of what is one link from it; then the facts in the time the query names;
//!   then the rest, each tier by score.
//!
//! A link is read as the entity page reads it: a fact's `value_ref`, or a value that is an entity id, out; another
//! entity's fact whose `value_ref` or value is it, in. Only facts the reader may read count, so a link they can't see
//! never brings anything in, and every fact the walk finds is searched as they read it, like any other.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;

use super::{
    Col, Filter, Hit, IndexPin, Lit, Miss, Rank, TIER, knob, named_entities, scan, search_why_once,
};
use crate::{FactId, Principal, Scope, Store};

/// Whether a scope that doesn't say ranks by the graph (`AMPUP_MEMORY_RANK_GRAPH`): on unless set to 0.
pub fn from_env() -> bool {
    knob("GRAPH", 1.0) > 0.0
}

/// What a fact only the walk found scores of its own match.
const WALK_SCALE: f32 = 0.5;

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

/// The main list with what only the walk found after it, and where each fact is in it.
///
/// The main list's scores are its keyword and meaning matches; a deeper pool's hits come after the first pool's
/// (see `search_why_once`), so its scores are kept from rising above those before them. The walk only brings in
/// what the two searches didn't find: a fact it adds scores [`WALK_SCALE`] of its own match, and one the searches
/// found gains nothing from being linked. A fact in the time the query names keeps that tier whole, so it still
/// comes before every fact outside it: only its match is scaled.
fn merge(main: Vec<Hit>, walk: Vec<Hit>) -> (Vec<Hit>, HashMap<FactId, usize>) {
    let mut merged: Vec<Hit> = vec![];
    let mut at: HashMap<FactId, usize> = HashMap::new();
    let mut ceiling = f32::INFINITY;
    for mut h in main {
        h.score = h.score.min(ceiling);
        ceiling = h.score;
        at.insert(h.fact.fact_id.clone(), merged.len());
        merged.push(h);
    }
    for mut h in walk {
        if at.contains_key(&h.fact.fact_id) {
            continue;
        }
        let tier = match h.parts.time_first {
            true => TIER,
            false => 0.0,
        };
        h.parts.walk = (h.score - tier) * WALK_SCALE;
        h.score = h.parts.walk + tier;
        h.parts.keyword = 0.0;
        h.parts.meaning = 0.0;
        at.insert(h.fact.fact_id.clone(), merged.len());
        merged.push(h);
    }
    (merged, at)
}

/// [`super::search_why`] ranked by the graph too (see the module).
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
    let list = k_hits.max(list());
    let within = |only: Filter| Filter::and(filter.cloned().into_iter().chain([only]));
    let (main, missed) = search_why_once(
        store, scope, vis, pin, who, query, list, valid_at, filter, rank, explain,
    )
    .await?;

    // The center: what the query names by identifier, as far as the reader may read it, its facts ranked alone.
    let named = named_entities(query);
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

    let (mut merged, mut at) = merge(main, walk);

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
    // reaches `step` (a match and the time tier together stay under two tiers).
    let step = 2.0 * TIER;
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
    Ok((out, missed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Fact;

    /// The best match a fact can score.
    const BEST: f32 = super::super::KEYWORD_WEIGHT + super::super::MEANING_WEIGHT;

    /// A hit for fact `id` with `score`, as `ranked` leaves it: in the time the query names when `in_time`, its
    /// score then already raised by the time tier.
    fn hit(id: &str, score: f32, in_time: bool) -> Hit {
        let mut fact = Fact::new("topic:t", "says", id);
        fact.fact_id = id.into();
        let mut parts = super::super::Parts {
            fusion: "weighted",
            keyword: score * 0.6,
            meaning: score * 0.4,
            time_first: in_time,
            ..Default::default()
        };
        parts.time = 1.0;
        Hit {
            fact,
            terms_matched: 1,
            bm25: 1.0,
            distance: Some(0.5),
            score: match in_time {
                true => score + TIER,
                false => score,
            },
            written_by: None,
            recency: 1.0,
            from_tail: false,
            signals: [0.0; 3],
            in_window: in_time,
            group: vec![],
            origin: None,
            parts,
        }
    }

    fn scores(hits: &[Hit]) -> Vec<(String, f32)> {
        hits.iter()
            .map(|h| (h.fact.fact_id.to_string(), h.score))
            .collect()
    }

    /// A fact the searches found gains nothing from the walk finding it too, however high the walk ranks it.
    #[test]
    fn a_fact_the_searches_found_gains_nothing_from_being_linked() {
        let main = vec![hit("a", 5.0, false), hit("b", 3.0, false)];
        let walk = vec![hit("b", 6.0, false)];
        let (merged, at) = merge(main, walk);
        assert_eq!(
            scores(&merged),
            [("a".to_string(), 5.0), ("b".to_string(), 3.0)]
        );
        assert_eq!(merged[1].parts.walk, 0.0);
        assert!(merged[1].parts.keyword > 0.0, "its own parts are kept");
        assert_eq!(at.len(), 2);
    }

    /// A fact only the walk found is brought in at half its own match, and says the walk brought it.
    #[test]
    fn a_fact_only_the_walk_found_counts_half_its_match() {
        let main = vec![hit("a", 5.0, false), hit("b", 3.0, false)];
        let walk = vec![hit("c", 4.0, false)];
        let (merged, at) = merge(main, walk);
        let c = &merged[at[&FactId::from("c")]];
        assert_eq!(c.score, 4.0 * WALK_SCALE);
        assert_eq!(c.parts.walk, c.score);
        assert_eq!((c.parts.keyword, c.parts.meaning), (0.0, 0.0));
        // The better match of two is still ahead of it: as well matched, a found fact beats a linked one.
        assert!(merged[0].score > c.score && merged[1].score > c.score);
    }

    /// The best walk-only fact never reaches the score of an equal match the searches found, whatever the match.
    #[test]
    fn a_linked_fact_never_outranks_an_equal_match_the_searches_found() {
        let (merged, at) = merge(vec![hit("a", BEST, false)], vec![hit("c", BEST, false)]);
        assert!(merged[at[&FactId::from("c")]].score < merged[0].score);
    }

    /// A walk-only fact in the time the query names keeps the time tier whole: only its match is halved. So it
    /// comes after the in-time facts the searches found that match as well, and before every fact outside the
    /// time, even the best match there.
    #[test]
    fn a_walk_only_fact_in_the_named_time_keeps_its_time_tier() {
        let best_outside = hit("out", BEST, false);
        let main = vec![hit("in", 4.0, true), best_outside];
        let walk = vec![hit("linked-in", 4.0, true), hit("linked-out", 4.0, false)];
        let (merged, at) = merge(main, walk);
        let of = |id: &str| merged[at[&FactId::from(id)]].clone();
        assert_eq!(of("linked-in").score, TIER + 4.0 * WALK_SCALE);
        assert_eq!(of("linked-in").parts.walk, 4.0 * WALK_SCALE);
        assert!(of("in").score > of("linked-in").score);
        assert!(of("linked-in").score > of("out").score);
        assert!(of("linked-in").score >= TIER, "it left the time tier");
        assert_eq!(of("linked-out").score, 4.0 * WALK_SCALE);
    }

    /// A deeper pool's hits never rise above those before them, as before the walk was merged in.
    #[test]
    fn a_deeper_pools_hits_stay_below_those_before_them() {
        let (merged, _) = merge(vec![hit("a", 2.0, false), hit("b", 3.0, false)], vec![]);
        assert_eq!(
            scores(&merged),
            [("a".to_string(), 2.0), ("b".to_string(), 2.0)]
        );
    }
}
