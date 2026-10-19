//! How a goal is doing (GX7): what its sources hold and what it has read of them, the facts it wrote (by
//! version), its summaries and how far behind they are, the answers logged against it, and what failed. Counts
//! only, as of main now; read by whoever owns the catalog (`memstore goal stats`).

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::extract::goals::key;
use crate::{
    AGGREGATES, EXTRACTIONS, FACTS, FAILED_TRY, MAIN, Principal, Scope, Store, decode_facts, longs,
    optional_longs, strings,
};

/// What reading one episode type cost the goal.
#[derive(Debug, Default, Serialize)]
pub struct TypeCost {
    /// Reads whose cost was kept (reads from before costs were kept count in `read`, not here).
    pub reads: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    /// Per read, rounded down.
    pub input_per_read: i64,
    pub output_per_read: i64,
    /// Dollars in all and per read, when a price is given.
    pub usd: Option<f64>,
    pub usd_per_read: Option<f64>,
}

#[derive(Debug, Default, Serialize)]
pub struct GoalStats {
    pub goal: String,
    pub version: u32,
    /// Whether the goal extracts its facts (`extract: true`). One that doesn't reads nothing, so nothing is
    /// pending for it.
    pub extracts: bool,
    /// Episodes the goal's sources match.
    pub episodes: usize,
    /// Of those, read by the goal (any version).
    pub read: usize,
    /// Matched and not yet read, by a goal that extracts.
    pub pending: usize,
    /// Episodes the goal tried and failed to read, not yet given up on, and those given up on.
    pub failing: usize,
    pub given_up: usize,
    /// Facts the goal's extraction and backfills wrote that are read now, by the goal version that wrote them.
    pub facts: BTreeMap<String, usize>,
    /// Subjects with a summary, the summary rows, and the oldest summary's age behind its newest episode.
    pub subjects_summarised: usize,
    pub summary_rows: usize,
    pub summary_lag_hours: Option<f64>,
    /// Answers logged for the goal, and how they were rated.
    pub answers: usize,
    pub helpful: usize,
    pub not_helpful: usize,
    /// What the goal's reads cost, by episode type (extraction and backfills, as the model's API counted).
    pub cost_by_episode_type: BTreeMap<String, TypeCost>,
    /// What summarising cost: `reads` is the summary runs whose cost was kept (one model call each).
    pub aggregation_cost: TypeCost,
}

/// `price`: dollars per million input and output tokens, to put costs in dollars.
pub async fn stats(
    store: &Store,
    scope: &Scope,
    goal_id: &str,
    price: Option<(f64, f64)>,
) -> Result<GoalStats> {
    let session = store.pin(scope, MAIN).await?;
    let Some(g) = crate::goal::get(&session, store, &Principal::new("stats", &[]), goal_id).await?
    else {
        bail!("no goal {goal_id} in {scope}");
    };
    let ns = scope.namespace();
    let vis = store.visibility(scope, MAIN).await?;
    let episodes = store.current_episodes(scope).await?;
    let mine: HashMap<&str, i64> = episodes
        .values()
        .filter(|e| g.goal.sources.matches(e))
        .map(|e| (e.episode_id.as_str(), e.occurred_at))
        .collect();
    let read = store.extracted(scope, &key(goal_id)).await?;
    // Tries per episode under the goal's key: failed ones, and whether any succeeded.
    let mut failed: HashMap<String, usize> = HashMap::new();
    let mut cost: BTreeMap<String, TypeCost> = BTreeMap::new();
    let goal_key = key(goal_id);
    let version_keys = format!("{goal_key}@v");
    for b in store.side_rows(&ns, EXTRACTIONS).await?.iter() {
        let (commit, ep, by, n) = (
            strings(b, "commit_id"),
            strings(b, "episode_id"),
            strings(b, "extractor"),
            longs(b, "facts"),
        );
        let (tin, tout) = (
            optional_longs(b, "input_tokens"),
            optional_longs(b, "output_tokens"),
        );
        for i in 0..b.num_rows() {
            if !vis.committed.contains(&commit[i]) {
                continue;
            }
            if by[i] == goal_key && n[i] == Some(FAILED_TRY) {
                *failed.entry(ep[i].clone()).or_default() += 1;
            }
            // Each counted read carries its cost on one row, under the goal's key or a version's.
            if (by[i] == goal_key || by[i].starts_with(&version_keys))
                && let (Some(a), Some(z)) = (tin[i], tout[i])
            {
                let kind = episodes.get(&ep[i]).map_or("unknown", |e| {
                    crate::episode_types::of(e).map_or("untyped", |t| t.name())
                });
                let c = cost.entry(kind.to_string()).or_default();
                c.reads += 1;
                c.input_tokens += a;
                c.output_tokens += z;
            }
        }
    }
    // Summary runs: every committed run of the goal's, once each (its rows all carry the run's cost).
    let mut agg = TypeCost::default();
    let mut runs_seen = HashSet::new();
    for b in store.side_rows(&ns, AGGREGATES).await?.iter() {
        let (commit, goal) = (strings(b, "commit_id"), strings(b, "goal"));
        let (tin, tout) = (
            optional_longs(b, "input_tokens"),
            optional_longs(b, "output_tokens"),
        );
        for i in 0..b.num_rows() {
            if goal[i] == goal_id
                && vis.committed.contains(&commit[i])
                && let (Some(a), Some(z)) = (tin[i], tout[i])
                && runs_seen.insert(commit[i].clone())
            {
                agg.reads += 1;
                agg.input_tokens += a;
                agg.output_tokens += z;
            }
        }
    }
    for c in cost.values_mut().chain(std::iter::once(&mut agg)) {
        let n = c.reads.max(1) as i64;
        (c.input_per_read, c.output_per_read) = (c.input_tokens / n, c.output_tokens / n);
        if let Some((pi, po)) = price {
            let usd = (c.input_tokens as f64 * pi + c.output_tokens as f64 * po) / 1e6;
            c.usd = Some((usd * 1e4).round() / 1e4);
            c.usd_per_read = Some((usd / n as f64 * 1e4).round() / 1e4);
        }
    }
    let read_mine = mine.keys().filter(|e| read.contains(**e)).count();
    let mut out = GoalStats {
        cost_by_episode_type: cost,
        aggregation_cost: agg,
        goal: goal_id.to_string(),
        version: g.version,
        extracts: g.goal.extracts(),
        episodes: mine.len(),
        read: read_mine,
        pending: if g.goal.extracts() {
            mine.len() - read_mine
        } else {
            0
        },
        ..Default::default()
    };
    for (ep, _) in failed.iter().filter(|(e, _)| mine.contains_key(e.as_str())) {
        if read.contains(ep) {
            out.given_up += 1;
        } else {
            out.failing += 1;
        }
    }
    // Facts by the goal version in their commit's actor (`.../goal:<id>@v<n>/...`).
    let tag = format!("/goal:{goal_id}@v");
    let facts = store.rows(&ns, FACTS).await?;
    for (commit, f) in facts
        .rows
        .iter()
        .flat_map(|b| decode_facts(b, "source_episodes"))
    {
        if !vis.committed.contains(&commit) || vis.retracted_facts.contains(&f.fact_id) {
            continue;
        }
        if let Some(actor) = vis.actors.get(&commit)
            && let Some((_, rest)) = actor.split_once(&tag)
        {
            let v = rest
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap_or_default();
            *out.facts.entry(format!("v{v}")).or_default() += 1;
        }
    }
    // Summaries: each subject's newest run (any audience), how many rows, and how far the oldest lags.
    let rows = crate::aggregate::all_current(store, scope).await?;
    let mut subjects: HashSet<&str> = HashSet::new();
    let mut lag: Option<i64> = None;
    for (r, newest_episode) in rows.iter().filter(|(r, _)| r.goal == goal_id) {
        subjects.insert(r.subject.as_str());
        out.summary_rows += 1;
        let behind = newest_episode.saturating_sub(r.as_of).max(0);
        lag = Some(lag.map_or(behind, |l| l.max(behind)));
    }
    out.subjects_summarised = subjects.len();
    out.summary_lag_hours = lag.map(|us| (us as f64 / 3.6e9 * 10.0).round() / 10.0);
    for l in crate::qa_log::list(store, scope, Some(goal_id)).await? {
        out.answers += 1;
        match l.rating.as_deref() {
            Some("helpful") => out.helpful += 1,
            Some("not_helpful") => out.not_helpful += 1,
            _ => {}
        }
    }
    Ok(out)
}
