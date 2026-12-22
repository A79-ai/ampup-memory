//! Fact search as its callers run it. A caller says what it searches for ([`Plan`]): the words, how deep, as of
//! when, which tags and filter, and whether its hits come grouped. There are two searches:
//!
//! - A search of the facts themselves ([`search`]), for a caller that asks for facts alone (Studio's `/search` with
//!   no options, or with `fact` its only kind). Its order is the scope's: this module reads the scope's ranking
//!   settings, builds the search's [`search::Rank`], gathers what every scope read finds into one pool before
//!   anything orders it (`Reads::candidates`), and orders it by the graph ranking's merge ([`order`]). It only
//!   gathers: where the scope's search is ordered by the decisions model (`Settings::judged_ranking`), it hands on
//!   the facts the model is to rate first ([`Found::rate`]), and the search rates them once, at its end
//!   (`super::universal::rank`), then cuts ([`cut`]).
//! - The graph list of a general search ([`walk`]), for `search_memory` (its JSON answer and its text answer,
//!   `super::cards`), the prompt hook's recall, `ask_memory` and `/search` with options: the facts of, and one link from,
//!   where the caller says to start, with the same plan's filters. No keyword or meaning list finds a fact there;
//!   `super::universal::lists` says where the walk starts and what it leaves out.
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
    /// With each scope's candidates the caller may read that aren't hits, and why.
    pub explain: bool,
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
    /// Judged: the first this many hits are the facts the model is to rate (the first `jev_rank::per_list` of each
    /// list, each once), in the graph ranking's order, the rest after them; nothing cut yet. The search rates them
    /// and cuts ([`cut`]). 0 where the scope isn't judged: the hits are cut and noted already.
    pub rate: usize,
}

/// What `plan` finds across the scopes `reads` reads, ranked by `rank` (see [`rank`]) ([`Found`]).
pub(super) async fn search(
    reads: &Reads,
    store: &Store,
    who: &Principal,
    plan: &Plan<'_>,
    rank: search::Rank,
) -> Result<Found> {
    let only = only(plan);
    // Ranked by the graph, every scope's candidates are gathered into one pool and only then ordered ([`order`]).
    // Any other ranking (the classic one) merges in each scope as it always has (`Reads::search_why`).
    if !(rank.graph && !rank.classic) {
        let (hits, missed) = reads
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
            .await?;
        return Ok(Found {
            hits,
            missed,
            judged: false,
            rate: 0,
        });
    }
    let judged = ranks_judged(reads, store).await;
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
    order(reads, store, pool, plan, judged).await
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
/// ([`ranks_judged`]), as [`search`] says it.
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
        rate: 0,
    })
}

/// The order a search's pool is shown in, at most `plan.depth` hits: the graph ranking's merge in each scope
/// ([`search::graph::merge_by_rank`]: its lists merged by rank, the center's facts first, then those one link from
/// it), then the scopes merged as every fact search merges them (`Reads::combine`). `judged`, where the scope asks the
/// decisions model to order it: the first `jev_rank::per_list` facts of each list, every scope's, each once, first,
/// in the graph ranking's order, the rest after them, uncut ([`Found::rate`]): the model rates them at the search's end.
async fn order(
    reads: &Reads,
    store: &Store,
    pool: reads::Pool,
    plan: &Plan<'_>,
    judged: bool,
) -> Result<Found> {
    let reads::Pool { scopes, sources } = pool;
    // Judged, the model is asked about the first `jev_rank::per_list` facts of each list (keyword, meaning, the walk
    // and the named entity's), whatever the merge would have made of them: each scope's lists are merged whole, so
    // every one of them is there to be asked about, and the merge's order is only what's kept where the model can't
    // answer, and the order of the rest.
    let per = crate::jev_rank::per_list();
    let mut asked: HashSet<FactId> = HashSet::new();
    let mut take = plan.depth;
    let mut lists = Vec::with_capacity(scopes.len());
    let mut missed = vec![];
    for (i, found) in scopes.into_iter().enumerate() {
        let (hits, m) = found
            .map(|mut c| {
                if judged {
                    asked.extend(c.firsts(per));
                    c.k = c.k.max(c.listed());
                    take += c.listed();
                }
                search::graph::merge_by_rank(c)
            })
            .unwrap_or_default();
        missed.extend(m.into_iter().map(|m| (i, m)));
        lists.push(hits);
    }
    if !judged {
        let (hits, missed) = reads
            .combine(store, lists, missed, Some(&sources), take, plan.explain)
            .await?;
        return Ok(Found {
            hits,
            missed,
            judged: false,
            rate: 0,
        });
    }
    let (mut hits, missed) = reads
        .combine_unserved(store, lists, missed, Some(&sources), take, plan.explain)
        .await?;
    // The facts the model is asked about, in the merge's order, and the rest after them in it.
    let (mut pooled, rest): (Vec<search::Hit>, Vec<search::Hit>) = std::mem::take(&mut hits.items)
        .into_iter()
        .partition(|h| asked.contains(&h.fact.fact_id));
    let rate = pooled.len();
    pooled.extend(rest);
    hits.items = pooled;
    Ok(Found {
        hits,
        missed,
        judged: true,
        rate,
    })
}

/// A judged search's facts ([`Found::rate`]) cut to the `depth` its caller reads, once the search has rated them:
/// with `explain`, what the cut leaves out is a candidate ranked below it; what is kept is noted as what the read
/// returned (`Reads::served`). A search that isn't judged was cut already, and is left as it is.
pub(super) fn cut(reads: &Reads, found: &mut Found, depth: usize, explain: bool) {
    if !found.judged {
        return;
    }
    let hits = &mut found.hits;
    let cut = hits.items.split_off(depth.min(hits.items.len()));
    for h in cut {
        let i = hits.from.remove(&h.fact.fact_id).unwrap_or(0);
        if explain {
            let cut = search::Cut::Below;
            found.missed.push((i, search::Miss { hit: h, cut }));
        }
    }
    found.rate = found.rate.min(hits.items.len());
    reads.served(&hits.items);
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
