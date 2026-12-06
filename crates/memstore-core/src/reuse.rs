//! The store's side of what memory saved by being reused (`memstore::fact_reuse`): where a scope's book of reuses is
//! kept, how large the episodes its facts came from are, and what extracting facts cost.
//!
//! - **The book.** One small JSON file per scope, beside the scope's facts table (`<facts table>/stats/reuse.json`), as
//!   the Home readers' file is ([`crate::recent_readers`]): overwritten whole, no catalog commit. It holds counts and
//!   episode ids alone (never a fact, a quote, a person or a caller), and goes with the table's files when the scope is
//!   deleted, cleared or purged. A scope with no facts table is written nothing.
//! - **Episode sizes.** An episode's body is one object of its own, named by its content's hash, so its size is one
//!   metadata read and never changes: kept here once read ([`SIZES`]). Only episodes committed on main are sized: one
//!   forgotten, deleted or never committed is left out, whatever the book says of it.
//! - **Extraction spend.** What the reads of a scope's episodes cost (`extractions.cost_usd`, kept in storage alone:
//!   the table cache doesn't hold it) and the facts those same reads found, read from storage.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use anyhow::{Context, Result};
use arrow_array::Array;
use arrow_array::cast::AsArray;

use crate::{EPISODES, EXTRACTIONS, MAIN, Scope, Store, longs, strings, timestamps};

/// Episode sizes read so far, by episode id (bytes). Cleared whole past [`SIZES_MAX`].
static SIZES: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);
const SIZES_MAX: usize = 200_000;
/// Body sizes read at once.
const SIZES_AT_ONCE: usize = 32;

/// What extracting a scope's facts cost since a time: the reads whose cost was kept, the dollars and the facts they
/// found; and the facts found by reads whose cost wasn't (before costs were kept, or a model priced nowhere).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ExtractionSpend {
    pub reads: u64,
    pub usd: f64,
    pub facts: u64,
    pub facts_unpriced: u64,
}

impl ExtractionSpend {
    /// Dollars per fact found, over the reads whose cost was kept; none before any was.
    pub fn per_fact(&self) -> Option<f64> {
        (self.facts > 0).then(|| self.usd / self.facts as f64)
    }
}

impl Store {
    fn reuse_path(table: &iceberg::table::Table) -> String {
        format!(
            "{}/stats/reuse.json",
            table.metadata().location().trim_end_matches('/')
        )
    }

    /// The scope's book of reuses as last written: none when there is none, or no facts table.
    pub async fn reuse_book(&self, scope: &Scope) -> Result<Option<Vec<u8>>> {
        let Some(table) = self.readers_table(&scope.namespace()).await? else {
            return Ok(None);
        };
        let path = Self::reuse_path(&table);
        let input = table.file_io().new_input(&path)?;
        if !input.exists().await? {
            return Ok(None);
        }
        Ok(Some(
            input
                .read()
                .await
                .with_context(|| format!("read {path}"))?
                .to_vec(),
        ))
    }

    /// Write the scope's book of reuses in place of the one before. Whether the scope is still there: one deleted,
    /// cleared or purged (no facts table) is written nothing.
    pub async fn put_reuse_book(&self, scope: &Scope, bytes: Vec<u8>) -> Result<bool> {
        let Some(table) = self.readers_table(&scope.namespace()).await? else {
            return Ok(false);
        };
        let path = Self::reuse_path(&table);
        table
            .file_io()
            .new_output(&path)?
            .write(bytes.into())
            .await
            .with_context(|| format!("write {path}"))?;
        Ok(true)
    }

    /// The size in bytes of each of `ids` committed on main and not forgotten; one deleted, never committed,
    /// forgotten ([`crate::FORGOTTEN`] its whole ACL) or whose body doesn't read is left out.
    pub async fn episode_sizes(
        &self,
        scope: &Scope,
        ids: &HashSet<String>,
    ) -> Result<HashMap<String, u64>> {
        let ns = scope.namespace();
        let vis = self.visibility(scope, MAIN).await?;
        let mut live = HashSet::new();
        for b in self.rows(&ns, EPISODES).await?.rows.iter() {
            let (commit, id) = (strings(b, "commit_id"), strings(b, "episode_id"));
            for i in 0..b.num_rows() {
                let forgotten = || {
                    vis.acls
                        .get(&id[i])
                        .is_some_and(|a| !a.is_empty() && a.iter().all(|e| e == crate::FORGOTTEN))
                };
                if ids.contains(&id[i]) && vis.committed.contains(&commit[i]) && !forgotten() {
                    live.insert(id[i].clone());
                }
            }
        }
        let mut out = HashMap::new();
        let mut unknown = vec![];
        {
            let sizes = SIZES.lock().unwrap();
            for id in live {
                match sizes.get(&id) {
                    Some(n) => {
                        out.insert(id, *n);
                    }
                    None => unknown.push(id),
                }
            }
        }
        if unknown.is_empty() {
            return Ok(out);
        }
        let table = self.rows(&ns, EPISODES).await?.table;
        let io = table.file_io().clone();
        let read: Vec<(String, u64)> = {
            use futures::StreamExt;
            futures::stream::iter(unknown.into_iter().map(|id| {
                let (io, path) = (io.clone(), crate::body_path(&table, &id));
                async move {
                    let size = async { io.new_input(&path)?.metadata().await }.await;
                    size.ok().map(|m| (id, m.size))
                }
            }))
            .buffer_unordered(SIZES_AT_ONCE)
            .filter_map(|x| async move { x })
            .collect()
            .await
        };
        let mut sizes = SIZES.lock().unwrap();
        if sizes.len() + read.len() > SIZES_MAX {
            sizes.clear();
        }
        for (id, n) in read {
            sizes.insert(id.clone(), n);
            out.insert(id, n);
        }
        Ok(out)
    }

    /// What the reads of the scope's episodes recorded since `since` (µs) cost, read from storage: each read's cost
    /// is on one of its rows, and only that row's facts are counted with it.
    pub async fn extraction_spend(&self, scope: &Scope, since: i64) -> Result<ExtractionSpend> {
        let ns = scope.namespace();
        let ident =
            iceberg::TableIdent::new(iceberg::NamespaceIdent::new(ns.clone()), EXTRACTIONS.into());
        if !self.has_table(&ident).await? {
            return Ok(ExtractionSpend::default());
        }
        let table = self.table(&ns, EXTRACTIONS).await?;
        let schema = table.metadata().current_schema().clone();
        let mut columns = vec!["facts", "recorded_at"];
        columns.extend(
            ["input_tokens", "cost_usd"]
                .into_iter()
                .filter(|c| schema.field_by_name(c).is_some()),
        );
        let after = iceberg::expr::Reference::new("recorded_at")
            .greater_than_or_equal_to(iceberg::spec::Datum::timestamptz_micros(since));
        let mut s = ExtractionSpend::default();
        for b in crate::scan_rows(&table, Some(&columns), Some(after)).await? {
            let (facts, at, tokens) = (
                longs(&b, "facts"),
                timestamps(&b, "recorded_at"),
                crate::optional_longs(&b, "input_tokens"),
            );
            let cost = b
                .column_by_name("cost_usd")
                .map(|c| c.as_primitive::<arrow_array::types::Float64Type>().clone());
            for i in 0..b.num_rows() {
                // A failed try (a negative count) found nothing; a row read before `since` is the filter's slack.
                let Some(n) = facts[i].filter(|n| *n >= 0) else {
                    continue;
                };
                if at[i].is_none_or(|t| t < since) {
                    continue;
                }
                match cost.as_ref().filter(|c| !c.is_null(i)).map(|c| c.value(i)) {
                    Some(usd) => {
                        s.reads += 1;
                        s.usd += usd;
                        s.facts += n as u64;
                    }
                    // A read's cost-less row: the other row of a read that kept it on its contract's row has no
                    // tokens either, and is counted once there.
                    None if tokens[i].is_some() => s.facts_unpriced += n as u64,
                    None => {}
                }
            }
        }
        Ok(s)
    }
}
