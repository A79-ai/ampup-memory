//! The derived index over facts (spec A-4): one Lance dataset per scope, kept next to the data
//! and rebuildable from the facts table at any time (design rule 3). It carries a BM25
//! inverted index for lexical search and BTree scalar indexes for fact-key lookups, so
//! neither needs the scope's facts in memory.
//!
//! The index covers whole Iceberg data files, keyed by path plus delete files. Index rows are
//! trusted only for keys still in the table's current snapshot; every other current file
//! (newer than the last `update`, rewritten by compaction, or with new row deletes such as an
//! erasure) is scanned directly. So the index can be stale but never serves a deleted row, and
//! freshness never waits on indexing (NFR-3). Every hit is post-filtered like a read.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::{
    Array, ArrayRef, Float32Array, Int64Array, RecordBatch, RecordBatchIterator, StringArray,
    cast::AsArray,
};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use lance::Dataset;
use lance::dataset::{WriteMode, WriteParams};
use lance::index::DatasetIndexExt;
use lance_index::IndexType;
use lance_index::scalar::{FullTextSearchQuery, InvertedIndexParams, ScalarIndexParams};

use crate::{Fact, Principal, Scope, Store};

const FTS_INDEX: &str = "facts_text";
/// Separates the parts of a key column; not expected inside entity, predicate or value.
const SEP: char = '\u{1f}';

/// A fact key, as stored in the `ekey` / `vkey` columns.
pub enum Key<'a> {
    /// (entity, predicate): "what is X's role".
    Entity(&'a str, &'a str),
    /// (predicate, value): "who has team = T".
    Value(&'a str, &'a str),
}

impl Key<'_> {
    fn column(&self) -> &'static str {
        match self {
            Key::Entity(..) => "ekey",
            Key::Value(..) => "vkey",
        }
    }
    fn text(&self) -> String {
        match self {
            Key::Entity(a, b) | Key::Value(a, b) => format!("{a}{SEP}{b}"),
        }
    }
    fn matches(&self, f: &Fact) -> bool {
        match self {
            Key::Entity(e, p) => f.entity == *e && f.predicate == *p,
            Key::Value(p, v) => f.predicate == *p && f.value == *v,
        }
    }
}

/// Where indexes live: `MEMSTORE_INDEX_URI` (a local path, `gs://…` or `s3://…`), else
/// `~/.cache/memstore/index`. One Lance dataset per scope.
pub fn index_uri(scope: &Scope) -> String {
    let base = std::env::var("MEMSTORE_INDEX_URI").unwrap_or_else(|_| {
        format!(
            "{}/.cache/memstore/index",
            std::env::var("HOME").unwrap_or_else(|_| ".".into())
        )
    });
    format!(
        // v2 added the key columns; an older index is simply ignored and rebuilt.
        "{}/{}/facts-v2.lance",
        base.trim_end_matches('/'),
        scope.namespace()
    )
}

fn lance_schema() -> Arc<Schema> {
    let s = |n: &str| Field::new(n, DataType::Utf8, false);
    Arc::new(Schema::new(vec![
        // The Iceberg data file's key (path plus delete files) these rows came from.
        s("data_file"),
        s("commit_id"),
        s("fact_id"),
        s("entity"),
        s("predicate"),
        s("value"),
        Field::new("valid_from", DataType::Int64, true),
        Field::new("valid_to", DataType::Int64, true),
        s("sources"),
        s("text"),
        s("ekey"),
        s("vkey"),
    ]))
}

/// The text a fact is searched by.
fn fact_text(entity: &str, predicate: &str, value: &str) -> String {
    format!("{entity} {} {value}", predicate.replace('_', " "))
}

/// Facts table rows of one Iceberg data file, as Lance rows.
fn to_lance(data_file: &str, b: &RecordBatch) -> Result<RecordBatch> {
    let col = |n: &str| crate::strings(b, n);
    let (ent, pred, val) = (col("entity"), col("predicate"), col("value"));
    let n = b.num_rows();
    let text: Vec<String> = (0..n)
        .map(|i| fact_text(&ent[i], &pred[i], &val[i]))
        .collect();
    let ekey: Vec<String> = (0..n)
        .map(|i| Key::Entity(&ent[i], &pred[i]).text())
        .collect();
    let vkey: Vec<String> = (0..n)
        .map(|i| Key::Value(&pred[i], &val[i]).text())
        .collect();
    let ts = |n: &str| -> ArrayRef { Arc::new(Int64Array::from(crate::timestamps(b, n))) };
    let st = |v: Vec<String>| -> ArrayRef { Arc::new(StringArray::from(v)) };
    Ok(RecordBatch::try_new(
        lance_schema(),
        vec![
            st(vec![data_file.to_string(); b.num_rows()]),
            st(col("commit_id")),
            st(col("fact_id")),
            st(ent),
            st(pred),
            st(val),
            ts("valid_from"),
            ts("valid_to"),
            st(col("source_episodes")),
            st(text),
            st(ekey),
            st(vkey),
        ],
    )?)
}

async fn open(scope: &Scope) -> Result<Option<Dataset>> {
    match Dataset::open(&index_uri(scope)).await {
        Ok(d) => Ok(Some(d)),
        Err(lance::Error::DatasetNotFound { .. }) => Ok(None),
        Err(e) => Err(e).context("open search index"),
    }
}

/// An open index and the file keys it holds, reused across searches until it is older than
/// the store's staleness window. Re-reading the key column costs O(rows) per search otherwise.
struct OpenIndex {
    opened: std::time::Instant,
    ds: Dataset,
    held: Arc<HashSet<String>>,
}

static OPEN: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Arc<OpenIndex>>>> =
    std::sync::LazyLock::new(Default::default);

async fn open_cached(
    scope: &Scope,
    max_age: std::time::Duration,
) -> Result<Option<Arc<OpenIndex>>> {
    let uri = index_uri(scope);
    if let Some(o) = OPEN.lock().unwrap().get(&uri)
        && o.opened.elapsed() < max_age
    {
        return Ok(Some(o.clone()));
    }
    let Some(ds) = open(scope).await? else {
        return Ok(None);
    };
    let held = Arc::new(covered(&ds).await?);
    let o = Arc::new(OpenIndex {
        opened: std::time::Instant::now(),
        ds,
        held,
    });
    OPEN.lock().unwrap().insert(uri, o.clone());
    Ok(Some(o))
}

/// File keys the index holds rows for.
async fn covered(ds: &Dataset) -> Result<HashSet<String>> {
    let batches: Vec<RecordBatch> = ds
        .scan()
        .project(&["data_file"])?
        .try_into_stream()
        .await?
        .try_collect()
        .await?;
    Ok(batches
        .iter()
        .flat_map(|b| {
            let a = b.column(0).as_string::<i32>();
            (0..a.len())
                .map(|i| a.value(i).to_string())
                .collect::<Vec<_>>()
        })
        .collect())
}

/// Bring a scope's index up to date: drop rows of files no longer current, append the facts
/// table's uncovered data files, then rebuild the inverted and key indexes. Returns (rows added, files added).
pub async fn update(store: &Store, scope: &Scope) -> Result<(usize, usize)> {
    let mut ds = open(scope).await?;
    let held = match &ds {
        Some(d) => covered(d).await?,
        None => HashSet::new(),
    };
    let (current, files) = store.fact_files(scope, &held).await?;
    // Rows of files that are gone or gained deletes must leave the index.
    let stale: Vec<String> = held.difference(&current).cloned().collect();
    if let Some(d) = &mut ds
        && !stale.is_empty()
    {
        let list = stale
            .iter()
            .map(|k| format!("'{}'", k.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        d.delete(&format!("data_file IN ({list})")).await?;
    }
    let mut batches = vec![];
    for (file, rows) in &files {
        for b in rows.iter() {
            batches.push(to_lance(file, b)?);
        }
    }
    let n_rows: usize = batches.iter().map(|b| b.num_rows()).sum();
    if n_rows == 0 && ds.is_some() && stale.is_empty() {
        return Ok((0, 0));
    }
    let reader = RecordBatchIterator::new(batches.into_iter().map(Ok), lance_schema());
    match &mut ds {
        Some(d) => d.append(reader, None).await?,
        None => {
            let params = WriteParams {
                mode: WriteMode::Create,
                ..Default::default()
            };
            ds = Some(Dataset::write(reader, index_uri(scope).as_str(), Some(params)).await?);
        }
    }
    let ds = ds.as_mut().unwrap();
    // ponytail: full inverted-index rebuild per update; switch to optimize_indices (merge new
    // fragments into the existing index) when rebuild time at 10M facts matters.
    ds.create_index(
        &["text"],
        IndexType::Inverted,
        Some(FTS_INDEX.into()),
        &InvertedIndexParams::default(),
        true,
    )
    .await?;
    // valid_from / valid_to let the valid-time prefilter use an index instead of evaluating
    // every row (p50 338 ms at 6.8M facts without them).
    for col in ["ekey", "vkey", "valid_from", "valid_to"] {
        ds.create_index(
            &[col],
            IndexType::BTree,
            Some(col.into()),
            &ScalarIndexParams::default(),
            true,
        )
        .await?;
    }
    OPEN.lock().unwrap().remove(&index_uri(scope));
    Ok((n_rows, files.len()))
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub fact: Fact,
    /// Distinct query terms the fact's text contains; the primary sort key.
    pub terms_matched: usize,
    /// BM25 from the index, 0 for rows found in the unindexed tail.
    pub bm25: f32,
    pub from_tail: bool,
}

fn terms(s: &str) -> HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Top-`k` facts matching `query` that the principal may see on `branch`, valid at `valid_at`
/// (None = any time).
pub async fn search(
    store: &Store,
    scope: &Scope,
    branch: &str,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
) -> Result<Vec<Hit>> {
    let vis = store.visibility(scope, branch).await?;
    let q_terms = terms(query);
    let mut hits: HashMap<String, Hit> = HashMap::new();
    let mut consider = |fact: Fact, commit: &str, bm25: f32, from_tail: bool| {
        if !vis.allows(commit, &fact, who, valid_at) {
            return;
        }
        let matched = terms(&fact_text(&fact.entity, &fact.predicate, &fact.value))
            .intersection(&q_terms)
            .count();
        if matched == 0 {
            return;
        }
        hits.entry(fact.fact_id.clone()).or_insert(Hit {
            fact,
            terms_matched: matched,
            bm25,
            from_tail,
        });
    };

    let index = open_cached(scope, store.max_staleness()).await?;
    let held = index.as_ref().map(|o| o.held.clone()).unwrap_or_default();
    // `tail` is every current file the index doesn't hold, read directly below. Index rows are
    // trusted only for files that are still current with the same deletes.
    let (current, tail) = store.fact_files(scope, &held).await?;
    if let Some(o) = &index {
        let ds = &o.ds;
        {
            // Over-fetch: visibility filtering happens after ranking.
            let mut scan = ds.scan();
            // Valid time is pushed into the index query: a hub entity has hundreds of superseded
            // versions with identical text, which would otherwise crowd out the current one.
            if let Some(t) = valid_at {
                scan.filter(&format!(
                    "(valid_from IS NULL OR valid_from <= {t}) AND (valid_to IS NULL OR valid_to > {t})"
                ))?
                .prefilter(true);
            }
            let batches: Vec<RecordBatch> = scan
                // The limit must be on the query: it makes the index return the BM25 top-k.
                // A scanner limit would truncate an unranked match stream instead.
                .full_text_search(
                    FullTextSearchQuery::new(query.to_owned()).limit(Some((k * 20) as i64)),
                )?
                .try_into_stream()
                .await?
                .try_collect()
                .await?;
            for b in &batches {
                let file = crate::strings(b, "data_file");
                let score = b
                    .column_by_name("_score")
                    .and_then(|c| c.as_any().downcast_ref::<Float32Array>().cloned());
                for (i, (commit, fact)) in crate::decode_facts(b, "sources").into_iter().enumerate()
                {
                    if current.contains(&file[i]) {
                        consider(
                            fact,
                            &commit,
                            score.as_ref().map_or(0.0, |s| s.value(i)),
                            false,
                        );
                    }
                }
            }
        }
    }

    // The unindexed tail: newer, rewritten or newly-deleted-from data files, scanned directly.
    for (_, rows) in &tail {
        for b in rows.iter() {
            for (commit, fact) in crate::decode_facts(b, "source_episodes") {
                consider(fact, &commit, 0.0, true);
            }
        }
    }

    let mut out: Vec<Hit> = hits.into_values().collect();
    out.sort_by(|a, b| {
        b.terms_matched
            .cmp(&a.terms_matched)
            .then(b.bm25.total_cmp(&a.bm25))
            .then(a.fact.fact_id.cmp(&b.fact.fact_id))
    });
    out.truncate(k);
    Ok(out)
}

/// Every fact row with this key, as (commit id, fact), before visibility filtering: from the
/// index's BTree key index for files it holds that are still current, and by scanning the
/// unindexed tail for the rest.
pub(crate) async fn key_lookup(
    store: &Store,
    scope: &Scope,
    key: Key<'_>,
) -> Result<Vec<(String, Fact)>> {
    let index = open_cached(scope, store.max_staleness()).await?;
    let held = index.as_ref().map(|o| o.held.clone()).unwrap_or_default();
    let (current, tail) = store.fact_files(scope, &held).await?;
    let mut out = vec![];
    if let Some(o) = &index {
        let literal = key.text().replace('\'', "''");
        let batches: Vec<RecordBatch> =
            o.ds.scan()
                .filter(&format!("{} = '{literal}'", key.column()))?
                .try_into_stream()
                .await?
                .try_collect()
                .await?;
        for b in &batches {
            let file = crate::strings(b, "data_file");
            for (i, row) in crate::decode_facts(b, "sources").into_iter().enumerate() {
                // Re-check the real fields: a value containing the separator could otherwise
                // make one key column value collide with another key's.
                if current.contains(&file[i]) && key.matches(&row.1) {
                    out.push(row);
                }
            }
        }
    }
    for (_, rows) in &tail {
        for b in rows.iter() {
            out.extend(
                crate::decode_facts(b, "source_episodes")
                    .into_iter()
                    .filter(|(_, f)| key.matches(f)),
            );
        }
    }
    Ok(out)
}
