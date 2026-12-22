//! Fact search as its callers run it. A caller says what it searches for ([`Plan`]): the words, how deep, as of
//! when, which tags and filter, and whether its hits come grouped. This module reads the scope's ranking settings and
//! builds the search's [`search::Rank`] ([`rank`]).
//!
//! The only fact search is a general search's graph list ([`walk`]), for `/search`, `search_memory` (its JSON answer
//! and its text answer, `super::cards`), the prompt hook's recall and `ask_memory`: the facts of, and one link from,
//! where the caller says to start, with the same plan's filters. No keyword or meaning list finds a fact by itself
//! (facts are no longer extracted by default, so such a search would find less and less); `super::universal::lists`
//! says where the walk starts and what it leaves out.
//!
//! Where the caller asks, the decisions model judges the hits the recall judge's way ([`judge`]). Paging, filling
//! hits in and writing the answer stay with the caller.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::reads::{self, Reads};
use crate::stage_timing::Search as Stage;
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
    /// Each hit brings its entity's other facts from its source episodes (`Rank::group`), unless the scope ranks
    /// the classic way. Off for a caller that groups the facts per entity itself (`search_memory`'s text answer):
    /// a grouped fact is not a hit of its own, so it would be missing from that caller's pool.
    pub grouped: bool,
    /// A deeper pool only for the judge, read only until then (`Rank::widen_until`).
    pub widen_until: Option<(usize, Instant)>,
}

/// What a fact search found: its hits across the scopes read, best first, each with the scope it is from; with
/// `explain`, the candidates that aren't hits; and whether the scope's search is ordered by the decisions model
/// (`Settings::judged_ranking`). Then the recall judge doesn't judge it again, and its pages aren't paged on: the model
/// orders each search afresh.
pub(super) struct Found {
    pub hits: reads::Scoped<search::Hit, FactId>,
    pub missed: Vec<(usize, search::Miss)>,
    pub judged: bool,
}

/// What `plan` narrows its facts to, before ranking: only those carrying every tag asked for, and matching its filter.
fn only(plan: &Plan<'_>) -> Option<search::Filter> {
    let mut only: Vec<search::Filter> = plan
        .tags
        .iter()
        .map(|t| search::Filter::Contains(search::Col::Tags, format!(",{t},")))
        .collect();
    only.extend(plan.filter.cloned());
    (!only.is_empty()).then_some(search::Filter::And(only))
}

/// A general search's graph list (`super::universal::lists`): the facts of, and one link from, the entities `origins`, as
/// the graph walk reads links (`search::graph`), ranked against `plan`'s query, best first, across the scopes read;
/// narrowed as `plan` narrows any fact search. Nothing is cut, rated or noted as returned: the search leaves out
/// what its other rows already show, rates the rest with them and notes what it keeps
/// (`super::universal::rank_lists`). `judged`: whether the scope's search is ordered by the decisions model
/// ([`ranks_judged`]).
pub(super) async fn walk(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    plan: &Plan<'_>,
    rank: search::Rank,
    origins: &[String],
) -> Result<Found> {
    let _t = (!origins.is_empty()).then(|| Stage::Graph.start());
    let only = only(plan);
    let hits = reads
        .walk(
            store,
            who,
            plan.query,
            origins,
            plan.depth,
            plan.valid_at,
            only.as_ref(),
            rank,
        )
        .await?;
    Ok(Found {
        hits,
        missed: vec![],
        judged: ranks_judged(reads, store).await,
    })
}

/// Whether the scope `reads` reads has its fact search ordered by the decisions model (`Settings::judged_ranking`):
/// only what the graph ranking finds is, so only where the graph ranking is on and the classic one off. A directory
/// that can't be read leaves the graph ranking's order, and so does a server with no decisions model on its
/// extraction's route (`Decider::on_extraction_route`): its searches page and are judged as before. A caller that
/// widens its search for the recall judge asks this first: a search the model orders isn't judged again.
pub(super) async fn ranks_judged(reads: &Reads, store: &Store) -> bool {
    match directory(store).await {
        Ok(d) => {
            let scope = reads.scope();
            d.dir.ranks_judged(scope)
                && d.dir.ranks_by_graph(scope)
                && !d.dir.ranks_classic(scope)
                && matches!(crate::decide::Decider::on_extraction_route(), Ok(Some(_)))
        }
        Err(_) => false,
    }
}

/// The directory a search reads its scope's settings from.
async fn directory(store: &Store) -> Result<std::sync::Arc<crate::people::directory::Folded>> {
    let _t = Stage::AccessChecks.start();
    store.directory().await
}

/// The ranking `plan` searches with (and a caller's source-text search beside it).
pub(super) async fn rank(reads: &Reads, store: &Store, plan: &Plan<'_>) -> search::Rank {
    // The scope's admins may have asked for the earlier ranking (`Settings::classic_ranking`), or for the graph
    // (`Settings::graph_ranking`); the classic ranking wins.
    let (classic, graph) = match directory(store).await {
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
