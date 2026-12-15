//! Fact search as every caller runs it: Studio's `/search`, `search_memory` (its JSON answer and its text answer,
//! `super::cards`), the prompt hook's recall and `ask_memory`. A caller says what it searches for ([`Plan`]): the
//! words, how deep, as of when, which tags and filter, and how its order is set ([`Ranking`]). This module reads the
//! scope's ranking settings, builds the search's [`search::Rank`], searches every scope read (`Reads::search_why`)
//! and, where the caller asks, has the decisions model judge the hits ([`judge`]). Paging, filling hits in and
//! writing the answer stay with the caller.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::reads::{self, Reads};
use crate::{FactId, Principal, Store, search};

/// How a search's order is set.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Ranking {
    /// As the scope's admins ask (`Settings::classic_ranking`, `Settings::graph_ranking`): the classic ranking, or
    /// the graph's, else keyword and meaning blended. Each hit brings its entity's other facts from its source
    /// episodes (`Rank::group`), unless the scope ranks the classic way.
    Scope,
    /// Keyword and meaning blended, no graph walk and no grouping: `search_memory`'s text answer, which groups
    /// the facts per entity itself.
    Blend,
}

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
    pub ranking: Ranking,
    /// A deeper pool only for the judge, read only until then (`Rank::widen_until`).
    pub widen_until: Option<(usize, Instant)>,
}

/// The hits of `plan` across the scopes `reads` reads, best first, each with the scope it is from, and with
/// `explain` the candidates that aren't hits.
pub(super) async fn search(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    plan: &Plan<'_>,
) -> Result<(
    reads::Scoped<search::Hit, FactId>,
    Vec<(usize, search::Miss)>,
)> {
    let rank = rank(reads, store, plan).await;
    // Only facts carrying every tag asked for, and matching `filter`, before ranking.
    let mut only: Vec<search::Filter> = plan
        .tags
        .iter()
        .map(|t| search::Filter::Contains(search::Col::Tags, format!(",{t},")))
        .collect();
    only.extend(plan.filter.cloned());
    let only = (!only.is_empty()).then_some(search::Filter::And(only));
    // Each scope read is searched with this scope's ranking, and the hits merged (`Reads::search_why`).
    reads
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
        .await
}

/// The ranking `plan` searches with (and a caller's source-text search beside it).
pub(super) async fn rank(reads: &Reads, store: &Store, plan: &Plan<'_>) -> search::Rank {
    let (classic, graph) = match plan.ranking {
        Ranking::Blend => (false, false),
        // The scope's admins may have asked for the earlier ranking (`Settings::classic_ranking`), or for the
        // graph (`Settings::graph_ranking`); the classic ranking wins.
        Ranking::Scope => {
            let (classic, graph) = match store.directory().await {
                Ok(d) => (
                    d.dir.ranks_classic(reads.scope()),
                    d.dir.ranks_by_graph(reads.scope()),
                ),
                Err(_) => (false, search::graph::from_env()),
            };
            (classic, graph && !classic)
        }
    };
    let group = match (plan.ranking, classic) {
        (Ranking::Scope, false) => search::knob("GROUP", search::GROUP as f32) as usize,
        _ => 0,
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
