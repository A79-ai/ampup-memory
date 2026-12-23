//! A scope on main as the background passes read it, whole: its episodes that stand, each with who may read it, and
//! the facts citing only those. The team sharing (`crate::keep`, `crate::facts_share`), the notes' facts, the
//! standing rules' dreams and extraction's own passes work from it.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Result;

use crate::{
    EPISODES, Fact, MAIN, Scope, Store, optional_strings, split_list, strings, timestamps,
};

/// An episode, as the view holds it.
#[derive(Clone)]
pub(crate) struct Ep {
    pub(crate) id: String,
    pub(crate) source: String,
    pub(crate) occurred_at: i64,
    pub(crate) about: Vec<String>,
    /// Who may read it.
    pub(crate) acl: Vec<String>,
}

/// The engine's view of a scope on main: committed, unretracted episodes, and the facts citing them.
pub(crate) struct View {
    pub(crate) episodes: Vec<Ep>,
    /// Each shared with the store's decoded rows ([`Store::fact_rows`]), not a copy.
    pub(crate) facts: Vec<Arc<Fact>>,
}

/// The view as a [`Store`]'s own read.
pub(crate) trait StoreAggregates {
    async fn aggregation_view(&self, scope: &Scope) -> Result<View>;
}

impl StoreAggregates for Store {
    async fn aggregation_view(&self, scope: &Scope) -> Result<View> {
        let ns = scope.namespace();
        let (vis, eps, facts) = tokio::try_join!(
            self.visibility(scope, MAIN),
            self.rows(&ns, EPISODES),
            self.fact_rows(&ns)
        )?;
        // A pass over every episode and every fact: off the async workers on a large org ([`crate::running::cpu`]).
        let rows = eps.rows.iter().map(|b| b.num_rows()).sum::<usize>() + facts.len();
        Ok(crate::running::cpu(
            rows >= crate::running::CPU_ROWS,
            || {
                let mut episodes: BTreeMap<String, Ep> = BTreeMap::new();
                for b in eps.rows.iter() {
                    let (commit, id, source) = (
                        strings(b, "commit_id"),
                        strings(b, "episode_id"),
                        strings(b, "source"),
                    );
                    let (at, about) = (timestamps(b, "occurred_at"), optional_strings(b, "about"));
                    for i in 0..b.num_rows() {
                        if !vis.committed.contains(&commit[i]) || vis.is_retracted(&id[i]) {
                            continue;
                        }
                        episodes.entry(id[i].clone()).or_insert_with(|| Ep {
                            id: id[i].clone(),
                            source: source[i].clone(),
                            occurred_at: at[i].unwrap_or_default(),
                            about: about[i].as_deref().map(split_list).unwrap_or_default(),
                            acl: vis.acls.get(&id[i]).cloned().unwrap_or_default(),
                        });
                    }
                }
                let mut out = vec![];
                for (commit, f) in facts.iter() {
                    // A value a merge set aside for the other side's never held on main: left out, or the newest
                    // version would be it and the value kept would read as superseded.
                    // A team lens's facts are its team's, never the org's ([`crate::LENS_TAG`]).
                    if vis.committed.contains(&**commit)
                        && !f.is_lens()
                        && !vis.withheld(f)
                        && !vis.closed_by_merge(&f.fact_id)
                        && !f.source_episodes.is_empty()
                        && f.source_episodes
                            .iter()
                            .all(|e| episodes.contains_key(e.as_str()))
                    {
                        out.push(f.clone());
                    }
                }
                View {
                    episodes: episodes.into_values().collect(),
                    facts: out,
                }
            },
        ))
    }
}
