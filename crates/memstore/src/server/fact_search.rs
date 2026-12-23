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
//! No model reorders the hits. Paging, filling hits in and writing the answer stay with the caller.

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
}

/// What a fact search found: its hits across the scopes read, best first, each with the scope it is from; with
/// `explain`, the candidates that aren't hits.
pub(super) struct Found {
    pub hits: reads::Scoped<search::Hit, FactId>,
    pub missed: Vec<(usize, search::Miss)>,
    /// The entities the query names or calls by name (`super::universal::lists`): what it asks about.
    pub asked: Vec<String>,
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
/// narrowed as `plan` narrows any fact search. Nothing is cut or noted as returned: the search leaves out what its
/// other rows already show and notes what it keeps (`super::universal::cut`).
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
        asked: vec![],
    })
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
    }
}
