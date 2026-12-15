//! Fact search as every caller runs it: Studio's `/search`, `search_memory` (its JSON answer and its text answer,
//! `super::cards`), the prompt hook's recall and `ask_memory`. A caller says what it searches for ([`Plan`]): the
//! words, how deep, as of when, which tags and filter, and whether its hits come grouped. Every caller's order is the
//! scope's: this module reads the scope's ranking settings, builds the search's [`search::Rank`], gathers what every
//! scope read finds into one pool before anything orders it (`Reads::candidates`), orders it ([`order`]) and, where
//! the caller asks, has the decisions model judge the hits ([`judge`]). Paging, filling hits in and
//! writing the answer stay with the caller.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::reads::{self, Reads};
use crate::{FactId, Principal, Store, search};

/// One fact search, as a caller asks it.
pub(super) struct Plan<'a> {
    pub query: &'a str,
    /// How many hits to read: the caller cuts its page from them.
    pub depth: usize,
    /// The memory as it stood then (None: any time, `i64::MAX`: now), and recency ranked as of `rank_at`, else
    /// `valid_at` when it is a time, else as of the read's time.
    pub valid_at: Option<i64>,
    pub rank_at: Option<i64>,
    /// Only facts carrying every one of these tags, and matching `filter`, before ranking.
    pub tags: &'a [String],
    pub filter: Option<&'a search::Filter>,
    /// With each scope's candidates the caller may read that aren't hits, and why.
    pub explain: bool,
    /// Each hit brings its entity's other facts from its source episodes (`Rank::group`), unless the scope ranks
    /// the classic way. Off for a caller that groups the facts per entity itself (`search_memory`'s text answer):
    /// a grouped fact is not a hit of its own, so it would be missing from that caller's pool.
    pub grouped: bool,
    /// A deeper pool only for the judge, read only until then (`Rank::widen_until`).
    pub widen_until: Option<(usize, Instant)>,
}

/// The hits of `plan` across the scopes `reads` reads, ranked by `rank` (see [`rank`]), best first, each with
/// the scope it is from, and with `explain` the candidates that aren't hits.
pub(super) async fn search(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    plan: &Plan<'_>,
    rank: search::Rank,
) -> Result<(
    reads::Scoped<search::Hit, FactId>,
    Vec<(usize, search::Miss)>,
)> {
    // Only facts carrying every tag asked for, and matching `filter`, before ranking.
    let mut only: Vec<search::Filter> = plan
        .tags
        .iter()
        .map(|t| search::Filter::Contains(search::Col::Tags, format!(",{t},")))
        .collect();
    only.extend(plan.filter.cloned());
    let only = (!only.is_empty()).then_some(search::Filter::And(only));
    // Ranked by the graph, every scope's candidates are gathered into one pool and only then ordered ([`order`]).
    // Any other ranking (the classic one) merges in each scope as it always has (`Reads::search_why`).
    if !(rank.graph && !rank.classic) {
        return reads
            .search_why(
                store,
                who,
                plan.query,
                plan.depth,
                plan.valid_at,
                only.as_ref(),
                rank,
                plan.explain,
            )
            .await;
    }
    let pool = reads
        .candidates(
            store,
            who,
            plan.query,
            plan.depth,
            plan.valid_at,
            only.as_ref(),
            rank,
            plan.explain,
        )
        .await?;
    order(reads, store, pool, plan).await
}

/// The order a search's pool is shown in: the graph ranking's merge in each scope ([`search::graph::merge_by_rank`]:
/// its lists merged by rank, the center's facts first, then those one link from it), then the scopes merged as every
/// fact search merges them (`Reads::combine`), at most `plan.depth` hits.
async fn order(
    reads: &Reads,
    store: &Store,
    pool: reads::Pool,
    plan: &Plan<'_>,
) -> Result<(
    reads::Scoped<search::Hit, FactId>,
    Vec<(usize, search::Miss)>,
)> {
    let reads::Pool { scopes, sources } = pool;
    let mut lists = Vec::with_capacity(scopes.len());
    let mut missed = vec![];
    for (i, found) in scopes.into_iter().enumerate() {
        let (hits, m) = found.map(search::graph::merge_by_rank).unwrap_or_default();
        missed.extend(m.into_iter().map(|m| (i, m)));
        lists.push(hits);
    }
    reads
        .combine(
            store,
            lists,
            missed,
            Some(&sources),
            plan.depth,
            plan.explain,
        )
        .await
}

/// The ranking `plan` searches with (and a caller's source-text search beside it).
pub(super) async fn rank(reads: &Reads, store: &Store, plan: &Plan<'_>) -> search::Rank {
    // The scope's admins may have asked for the earlier ranking (`Settings::classic_ranking`), or for the graph
    // (`Settings::graph_ranking`); the classic ranking wins.
    let (classic, graph) = match store.directory().await {
        Ok(d) => (
            d.dir.ranks_classic(reads.scope()),
            d.dir.ranks_by_graph(reads.scope()),
        ),
        Err(_) => (false, search::graph::from_env()),
    };
    let graph = graph && !classic;
    let group = match plan.grouped && !classic {
        true => search::knob("GROUP", search::GROUP as f32) as usize,
        false => 0,
    };
    search::Rank {
        as_of: Some(
            plan.rank_at
                .or(plan.valid_at.filter(|&t| t < i64::MAX))
                .unwrap_or(reads.now()),
        ),
        diverse: false,
        group,
        classic,
        graph,
        widen_until: plan.widen_until,
    }
}

/// What the decisions model reads of a hit when it judges them ([`judge`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Lines {
    /// The hit's fact and the facts grouped with it; a hit moved up keeps only those of its grouped facts the model
    /// is sure of.
    WithGroup,
    /// The hit's own fact.
    Own,
}

/// `hits` (search's, best first) judged by the decisions model for `query` and cut to `k`
/// ([`crate::recall_judge::judged`]), and the facts of the hits it moved up. `searched`: how long the search took.
pub(super) async fn judge(
    query: &str,
    hits: Vec<search::Hit>,
    k: usize,
    searched: Duration,
    lines: Lines,
) -> (Vec<search::Hit>, HashSet<FactId>) {
    let moved: Mutex<HashSet<FactId>> = Default::default();
    let line = |h: &search::Hit| match lines {
        Lines::WithGroup => std::iter::once(&h.fact)
            .chain(&h.group)
            .map(crate::recall_judge::line)
            .collect(),
        Lines::Own => vec![crate::recall_judge::line(&h.fact)],
    };
    let narrow = |h: &mut search::Hit, keep: &[bool]| {
        moved.lock().unwrap().insert(h.fact.fact_id.clone());
        if lines == Lines::WithGroup {
            let mut i = 0;
            h.group.retain(|_| {
                i += 1;
                keep.get(i - 1).copied().unwrap_or(false)
            });
        }
    };
    let kept = crate::recall_judge::judged(query, hits, k, searched, line, narrow).await;
    (kept, moved.into_inner().unwrap())
}
