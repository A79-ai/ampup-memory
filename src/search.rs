//! The derived index over facts (spec A-4): one Lance dataset per scope, kept next to the data
//! and rebuildable from the facts table at any time (design rule 3). It carries a BM25
//! inverted index for lexical search, an embedding per fact for semantic search (the two are
//! fused by reciprocal rank), and BTree scalar indexes for fact-key lookups, so none needs the
//! scope's facts in memory.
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
    Array, ArrayRef, FixedSizeListArray, Float32Array, Int64Array, RecordBatch,
    RecordBatchIterator, StringArray, cast::AsArray,
};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use lance::Dataset;
use lance::dataset::{WriteMode, WriteParams};
use lance::index::DatasetIndexExt;
use lance_index::IndexType;
use lance_index::scalar::{
    BuiltinIndexType, FullTextSearchQuery, InvertedIndexParams, ScalarIndexParams,
};

use crate::{Fact, Principal, Scope, Store};

const FTS_INDEX: &str = "facts_text";
/// Embedding width of [`EMBED_MODEL`].
pub(crate) const DIMS: i32 = 384;
const EMBED_MODEL: fastembed::EmbeddingModel = fastembed::EmbeddingModel::BGESmallENV15;
/// Reciprocal rank fusion constant: a fact's score is the sum of 1/(RRF_K + rank) over the
/// keyword and vector rankings.
pub(crate) const RRF_K: f32 = 60.0;
/// Parts with at least this many rows get a vector index; smaller ones are scanned.
pub(crate) const VEC_INDEX_ROWS: usize = 20_000;
/// IVF partitions probed per vector search: all of them (a part has ~sqrt(rows) partitions,
/// so up to ~260k rows). Measured on 87k facts: probing 32 of 295 changed 22% of the top 15
/// and cost 8 points on R1; probing all gives the exact top 15 at 58 ms vs 132 ms for a scan
/// without the index, whose layout is what makes it faster.
pub(crate) const NPROBES: usize = 512;
/// Most unindexed facts one search embeds (see `search_with`).
pub(crate) const TAIL_EMBED_MAX: usize = 500;
/// Vectors of unindexed facts by text, so repeated searches don't re-embed the same tail.
/// Cleared when it passes TAIL_CACHE_MAX entries (about 1.5 KB each).
static TAIL_CACHE: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Vec<f32>>>> =
    std::sync::LazyLock::new(Default::default);
const TAIL_CACHE_MAX: usize = 50_000;

/// The local embedding model, loaded once per process. Its files are fetched on first use into
/// `MEMSTORE_MODEL_DIR` (default `~/.cache/memstore/models`); bake them into images that have
/// no egress.
static EMBEDDER: std::sync::LazyLock<std::sync::Mutex<Option<fastembed::TextEmbedding>>> =
    std::sync::LazyLock::new(Default::default);

/// The unit-length embedding of one text.
pub async fn embed_text(text: &str) -> Result<Vec<f32>> {
    Ok(embed(vec![text.to_string()]).await?.remove(0))
}

/// The embedding provider, from `MEMSTORE_EMBED`:
/// - `local` (default): the built-in model (`EMBED_MODEL`), on this machine's CPU.
/// - `openai`: any OpenAI-compatible `/embeddings` endpoint (OpenAI, Gemini's compatible endpoint,
///   Together, Fireworks, a self-hosted TEI or Ollama...): `MEMSTORE_EMBED_URL` (the base URL, e.g.
///   `https://api.openai.com/v1`), `MEMSTORE_EMBED_MODEL`, and a key in `MEMSTORE_EMBED_KEY` or a
///   file named by `MEMSTORE_EMBED_KEY_FILE` (none for keyless local servers). Texts go in
///   batches of `MEMSTORE_EMBED_BATCH` (default 256), `MEMSTORE_EMBED_CONCURRENCY` at a time
///   (default 8), asking for `DIMS`-wide vectors (models that support `dimensions`).
///
/// Every provider yields `DIMS` dimensions, so the index layout is the same; the index path names
/// the provider and model (`embedder_id`), so switching models builds a fresh index instead of
/// mixing vectors from two models.
pub fn embedder_id() -> String {
    match std::env::var("MEMSTORE_EMBED").as_deref() {
        Ok("openai") => {
            let m = std::env::var("MEMSTORE_EMBED_MODEL").unwrap_or_default();
            format!(
                "openai-{}",
                m.chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
                    .collect::<String>()
            )
        }
        _ => "local".into(),
    }
}

/// Unit-length embeddings of `texts`.
pub(crate) async fn embed(texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
    let mut v = match std::env::var("MEMSTORE_EMBED").as_deref() {
        Ok("openai") => embed_http(texts).await?,
        Ok("local") | Err(_) => embed_local(texts).await?,
        Ok(other) => anyhow::bail!("unknown MEMSTORE_EMBED {other:?} (local | openai)"),
    };
    for e in &mut v {
        anyhow::ensure!(
            e.len() == DIMS as usize,
            "embedder {} returned {} dimensions, the index holds {DIMS}",
            embedder_id(),
            e.len()
        );
        let n = e.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-9);
        e.iter_mut().for_each(|x| *x /= n);
    }
    Ok(v)
}

async fn embed_http(texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
    use futures::StreamExt;
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let url = format!(
        "{}/embeddings",
        env("MEMSTORE_EMBED_URL")
            .context("MEMSTORE_EMBED=openai needs MEMSTORE_EMBED_URL")?
            .trim_end_matches('/')
    );
    let model = env("MEMSTORE_EMBED_MODEL").context("MEMSTORE_EMBED=openai needs MEMSTORE_EMBED_MODEL")?;
    let key = match env("MEMSTORE_EMBED_KEY") {
        Some(k) => Some(k),
        None => env("MEMSTORE_EMBED_KEY_FILE")
            .map(std::fs::read_to_string)
            .transpose()?
            .map(|k| k.trim().to_string()),
    };
    let batch = env("MEMSTORE_EMBED_BATCH").map_or(Ok(256), |b| b.parse())?;
    let conc = env("MEMSTORE_EMBED_CONCURRENCY").map_or(Ok(8), |c| c.parse())?;
    static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(reqwest::Client::new);
    let chunks: Vec<Vec<String>> = texts.chunks(batch).map(|c| c.to_vec()).collect();
    let results: Vec<Result<Vec<Vec<f32>>>> = futures::stream::iter(chunks)
        .map(|chunk| {
            let (url, model, key) = (url.clone(), model.clone(), key.clone());
            async move {
                // Empty strings are refused by some providers; a single space embeds the same.
                let input: Vec<String> = chunk
                    .into_iter()
                    .map(|t| if t.trim().is_empty() { " ".into() } else { t })
                    .collect();
                let body = serde_json::json!({"model": model, "input": input, "dimensions": DIMS});
                let mut wait = std::time::Duration::from_millis(500);
                for attempt in 0.. {
                    let mut req = CLIENT.post(&url).json(&body);
                    if let Some(k) = &key {
                        req = req.bearer_auth(k);
                    }
                    let resp = req.send().await?;
                    let status = resp.status();
                    if (status.as_u16() == 429 || status.is_server_error()) && attempt < 6 {
                        tokio::time::sleep(wait).await;
                        wait *= 2;
                        continue;
                    }
                    let text = resp.text().await?;
                    anyhow::ensure!(status.is_success(), "embeddings {status}: {}", &text[..text.len().min(300)]);
                    let v: serde_json::Value = serde_json::from_str(&text)?;
                    let mut data: Vec<&serde_json::Value> =
                        v["data"].as_array().context("embeddings reply has no data")?.iter().collect();
                    data.sort_by_key(|d| d["index"].as_u64().unwrap_or(0));
                    return data
                        .iter()
                        .map(|d| {
                            d["embedding"]
                                .as_array()
                                .context("embedding is not a list")?
                                .iter()
                                .map(|x| x.as_f64().map(|f| f as f32).context("embedding value"))
                                .collect()
                        })
                        .collect();
                }
                unreachable!()
            }
        })
        .buffered(conc)
        .collect()
        .await;
    let mut out = Vec::with_capacity(texts.len());
    for r in results {
        out.extend(r?);
    }
    anyhow::ensure!(out.len() == texts.len(), "embeddings: {} texts, {} vectors", texts.len(), out.len());
    Ok(out)
}

async fn embed_local(texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
    tokio::task::spawn_blocking(move || -> Result<Vec<Vec<f32>>> {
        let mut m = EMBEDDER.lock().unwrap();
        if m.is_none() {
            let dir = std::env::var("MEMSTORE_MODEL_DIR").unwrap_or_else(|_| {
                format!(
                    "{}/.cache/memstore/models",
                    std::env::var("HOME").unwrap_or_else(|_| ".".into())
                )
            });
            *m = Some(fastembed::TextEmbedding::try_new(
                fastembed::TextInitOptions::new(EMBED_MODEL)
                    .with_cache_dir(dir.into())
                    .with_show_download_progress(false),
            )?);
        }
        Ok(m.as_mut().unwrap().embed(&texts, Some(64))?)
    })
    .await?
}

pub(crate) fn vec_field() -> Field {
    Field::new(
        "vec",
        DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), DIMS),
        false,
    )
}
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

/// Default index location: `MEMSTORE_INDEX_URI` (a local path, `gs://…` or `s3://…`), else
/// `~/.cache/memstore/index`. A store can override it (see `Store::with_index_base`).
pub fn default_index_base() -> String {
    std::env::var("MEMSTORE_INDEX_URI").unwrap_or_else(|_| {
        format!(
            "{}/.cache/memstore/index",
            std::env::var("HOME").unwrap_or_else(|_| ".".into())
        )
    })
}

fn base_uri(base: &str, scope: &Scope) -> String {
    // v6: open/closed parts with the fact's quote, embedding and typed columns (filterable),
    // plus a files marker; older layouts are ignored (the next `update` rebuilds the index from
    // the facts table).
    // The built-in model keeps the original path, so existing indexes stay valid.
    let emb = match embedder_id().as_str() {
        "local" => String::new(),
        id => format!("-{id}"),
    };
    format!("{}/{}/v6{emb}", base.trim_end_matches('/'), scope.namespace())
}

/// A scope's index is two Lance datasets of fact rows, split by whether the row's validity
/// window is still open, plus `files`, the list of data-file keys fully indexed. "Current"
/// queries search only `open`, so a hub entity's hundreds of superseded versions (in `closed`)
/// can neither crowd out its current fact nor force a full-table prefilter.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    Open,
    Closed,
    Files,
}

const PARTS: [Part; 3] = [Part::Open, Part::Closed, Part::Files];

impl Part {
    fn uri(self, base: &str, scope: &Scope) -> String {
        let name = match self {
            Part::Open => "open",
            Part::Closed => "closed",
            Part::Files => "files",
        };
        format!("{}/{name}.lance", base_uri(base, scope))
    }
}

/// The URI prefix holding a scope's index in a store's index location.
pub fn index_uri(store: &Store, scope: &Scope) -> String {
    base_uri(store.index_base(), scope)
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
        Field::new("quote", DataType::Utf8, true),
        vec_field(),
        // Typed columns (null in untyped scopes), each with a scalar index for filters.
        Field::new("entity_type", DataType::Utf8, true),
        Field::new("value_type", DataType::Utf8, true),
        Field::new("value_num", DataType::Float64, true),
        Field::new("value_ts", DataType::Int64, true),
        Field::new("value_ref", DataType::Utf8, true),
    ]))
}

pub(crate) fn files_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![Field::new(
        "data_file",
        DataType::Utf8,
        false,
    )]))
}

/// The text a fact is searched by.
fn fact_text(entity: &str, predicate: &str, value: &str) -> String {
    format!("{entity} {} {value}", predicate.replace('_', " "))
}

/// Facts table rows of one Iceberg data file, as Lance rows.
/// `known` holds vectors already computed for a fact text; only other texts are embedded.
async fn to_lance(
    data_file: &str,
    b: &RecordBatch,
    known: &HashMap<String, Vec<f32>>,
) -> Result<RecordBatch> {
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
    let missing: Vec<String> = text
        .iter()
        .filter(|t| !known.contains_key(*t))
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let fresh: HashMap<String, Vec<f32>> = missing
        .iter()
        .cloned()
        .zip(embed(missing.clone()).await?)
        .collect();
    let vecs: Vec<Vec<f32>> = text
        .iter()
        .map(|t| known.get(t).or_else(|| fresh.get(t)).unwrap().clone())
        .collect();
    let vec: ArrayRef = Arc::new(FixedSizeListArray::try_new(
        Arc::new(Field::new("item", DataType::Float32, true)),
        DIMS,
        Arc::new(Float32Array::from(vecs.concat())),
        None,
    )?);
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
            Arc::new(StringArray::from(crate::optional_strings(b, "quote"))),
            vec,
            Arc::new(StringArray::from(crate::optional_strings(b, "entity_type"))),
            Arc::new(StringArray::from(crate::optional_strings(b, "value_type"))),
            Arc::new(arrow_array::Float64Array::from(crate::optional_f64(
                b,
                "value_num",
            ))),
            Arc::new(Int64Array::from(crate::optional_micros(b, "value_ts"))),
            Arc::new(StringArray::from(crate::optional_strings(b, "value_ref"))),
        ],
    )?)
}

async fn open_part(base: &str, scope: &Scope, part: Part) -> Result<Option<Dataset>> {
    match Dataset::open(&part.uri(base, scope)).await {
        Ok(d) => Ok(Some(d)),
        Err(lance::Error::DatasetNotFound { .. }) => Ok(None),
        Err(e) => Err(e).context("open search index"),
    }
}

/// The index's datasets and the file keys it fully holds. The handles live for the whole
/// process so their sessions keep index caches; after the staleness window only the latest
/// version of `files` is checked, and everything is re-opened only when an `update` wrote.
struct OpenIndex {
    checked: std::time::Instant,
    files_version: Option<u64>,
    open: Option<Dataset>,
    closed: Option<Dataset>,
    held: Arc<HashSet<String>>,
}

static OPEN: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Arc<OpenIndex>>>> =
    std::sync::LazyLock::new(Default::default);

async fn load_index(base: &str, scope: &Scope) -> Result<OpenIndex> {
    let (open, closed, files) = tokio::try_join!(
        open_part(base, scope, Part::Open),
        open_part(base, scope, Part::Closed),
        open_part(base, scope, Part::Files)
    )?;
    let held = match &files {
        Some(f) => covered(f).await?,
        None => HashSet::new(),
    };
    Ok(OpenIndex {
        checked: std::time::Instant::now(),
        files_version: files.as_ref().map(|f| f.version().version),
        open,
        closed,
        held: Arc::new(held),
    })
}

async fn open_cached(
    base: &str,
    scope: &Scope,
    max_age: std::time::Duration,
) -> Result<Arc<OpenIndex>> {
    let uri = base_uri(base, scope);
    let cached = OPEN.lock().unwrap().get(&uri).cloned();
    if let Some(o) = &cached
        && o.checked.elapsed() < max_age
    {
        return Ok(o.clone());
    }
    let unchanged = match &cached {
        Some(o) => match open_part(base, scope, Part::Files).await? {
            Some(f) => Some(f.version().version) == o.files_version,
            None => o.files_version.is_none(),
        },
        None => false,
    };
    let fresh = Arc::new(match (cached, unchanged) {
        (Some(o), true) => OpenIndex {
            checked: std::time::Instant::now(),
            files_version: o.files_version,
            open: o.open.clone(),
            closed: o.closed.clone(),
            held: o.held.clone(),
        },
        _ => load_index(base, scope).await?,
    });
    OPEN.lock().unwrap().insert(uri, fresh.clone());
    Ok(fresh)
}

/// File keys a dataset holds rows for.
pub(crate) async fn covered(ds: &Dataset) -> Result<HashSet<String>> {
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

pub(crate) fn in_list(keys: &[String]) -> String {
    let list = keys
        .iter()
        .map(|k| format!("'{}'", k.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(",");
    format!("data_file IN ({list})")
}

async fn append_part(
    base: &str,
    scope: &Scope,
    part: Part,
    batches: Vec<RecordBatch>,
    schema: Arc<Schema>,
) -> Result<Option<Dataset>> {
    let mut ds = open_part(base, scope, part).await?;
    if batches.iter().all(|b| b.num_rows() == 0) {
        return Ok(ds);
    }
    let reader = RecordBatchIterator::new(batches.into_iter().map(Ok), schema);
    match &mut ds {
        Some(d) => d.append(reader, None).await?,
        None => {
            let params = WriteParams {
                mode: WriteMode::Create,
                ..Default::default()
            };
            ds = Some(Dataset::write(reader, part.uri(base, scope).as_str(), Some(params)).await?);
        }
    }
    Ok(ds)
}

/// Bring a scope's index up to date: drop rows of files no longer current, write the facts
/// table's unindexed data files into `open`/`closed`, then mark them in `files` (the commit
/// point of an index update), and rebuild the text and key indexes. Returns (rows, files).
pub async fn update(store: &Store, scope: &Scope) -> Result<(usize, usize)> {
    let base = store.index_base();
    let held = match open_part(base, scope, Part::Files).await? {
        Some(f) => covered(&f).await?,
        None => HashSet::new(),
    };
    let (current, files) = store.fact_files(scope, &held).await?;
    // Rows of files that are gone or gained deletes must leave the index. Rows of files about
    // to be added are cleared too, so an update that crashed before marking them is redone
    // without duplicates.
    let mut clear: Vec<String> = held.difference(&current).cloned().collect();
    let stale = clear.len();
    clear.extend(files.iter().map(|(k, _)| k.clone()));
    // Vectors of the rows about to be cleared, by text: a rewritten or re-added file mostly
    // carries the same facts, and embedding is the slow part of an update.
    let mut known: HashMap<String, Vec<f32>> = HashMap::new();
    if !clear.is_empty() {
        for part in [Part::Open, Part::Closed] {
            let Some(d) = open_part(base, scope, part).await? else {
                continue;
            };
            let batches: Vec<RecordBatch> = d
                .scan()
                .filter(&in_list(&clear))?
                .project(&["text", "vec"])?
                .try_into_stream()
                .await?
                .try_collect()
                .await?;
            for b in &batches {
                let (t, v) = (
                    b.column(0).as_string::<i32>(),
                    b.column(1).as_fixed_size_list(),
                );
                for i in 0..b.num_rows() {
                    let row = v.value(i);
                    let f = row.as_primitive::<arrow_array::types::Float32Type>();
                    known.insert(t.value(i).to_string(), f.values().to_vec());
                }
            }
        }
    }
    if !clear.is_empty() {
        for part in PARTS {
            if let Some(mut d) = open_part(base, scope, part).await? {
                d.delete(&in_list(&clear)).await?;
            }
        }
    }
    if files.is_empty() && stale == 0 {
        return Ok((0, 0));
    }
    // Split on the stored `valid_to` alone. A closure (`fact_closures`) or a newer version ends a
    // fact only for readers who can see that evidence, and current reads skip `closed`, so moving
    // such a row there would hide it from everyone else too. Those rows stay in `open`, and reads
    // apply closures and supersession per reader.
    let (mut open_rows, mut closed_rows) = (vec![], vec![]);
    for (file, rows) in &files {
        for b in rows.iter() {
            let l = to_lance(file, b, &known).await?;
            let is_open = arrow_array::BooleanArray::from_iter(
                (0..l.num_rows()).map(|i| Some(l.column(7).is_null(i))),
            );
            let not_open = arrow_arith::boolean::not(&is_open)?;
            open_rows.push(arrow_select::filter::filter_record_batch(&l, &is_open)?);
            closed_rows.push(arrow_select::filter::filter_record_batch(&l, &not_open)?);
        }
    }
    let n_rows: usize = open_rows
        .iter()
        .chain(&closed_rows)
        .map(|b| b.num_rows())
        .sum();
    let open = append_part(base, scope, Part::Open, open_rows, lance_schema()).await?;
    let closed = append_part(base, scope, Part::Closed, closed_rows, lance_schema()).await?;
    for (ds, time_cols) in [(open, false), (closed, true)] {
        let Some(mut ds) = ds else { continue };
        // ponytail: full index rebuild per update; switch to optimize_indices (merge new
        // fragments into the existing indexes) when rebuild time at 10M facts matters.
        ds.create_index(
            &["text"],
            IndexType::Inverted,
            Some(FTS_INDEX.into()),
            &InvertedIndexParams::default(),
            true,
        )
        .await?;
        // Small parts are searched by a flat scan of their embeddings; past VEC_INDEX_ROWS that
        // scan dominates search time, so the part gets an IVF index (exact distances within the
        // probed partitions; about sqrt(rows) partitions, all probed: see NPROBES).
        let rows = ds.count_rows(None).await?;
        if rows >= VEC_INDEX_ROWS {
            ds.create_index(
                &["vec"],
                IndexType::Vector,
                Some("vec".into()),
                &lance::index::vector::VectorIndexParams::ivf_flat(
                    (rows as f64).sqrt() as usize,
                    lance_linalg::distance::MetricType::L2,
                ),
                true,
            )
            .await?;
        }
        // Key lookups and filters: BTree for ids, numbers and times, Bitmap for the few
        // distinct types and predicates.
        let mut btree = vec![
            "ekey",
            "vkey",
            "entity",
            "value_num",
            "value_ts",
            "value_ref",
            "valid_from",
        ];
        if time_cols {
            btree.push("valid_to");
        }
        for (cols, kind) in [
            (btree, BuiltinIndexType::BTree),
            (vec!["entity_type", "predicate"], BuiltinIndexType::Bitmap),
        ] {
            let index_type = match &kind {
                BuiltinIndexType::Bitmap => IndexType::Bitmap,
                _ => IndexType::BTree,
            };
            for col in cols {
                ds.create_index(
                    &[col],
                    index_type,
                    Some(col.into()),
                    &ScalarIndexParams::for_builtin(kind.clone()),
                    true,
                )
                .await?;
            }
        }
    }
    let marks = RecordBatch::try_new(
        files_schema(),
        vec![Arc::new(StringArray::from_iter_values(
            files.iter().map(|(k, _)| k.as_str()),
        ))],
    )?;
    append_part(base, scope, Part::Files, vec![marks], files_schema()).await?;
    OPEN.lock().unwrap().remove(&base_uri(base, scope));
    Ok((n_rows, files.len()))
}

/// A fact column a filter can test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Col {
    Entity,
    EntityType,
    Predicate,
    Value,
    ValueNum,
    ValueTs,
    ValueRef,
    ValidFrom,
    ValidTo,
}

impl Col {
    fn sql(self) -> &'static str {
        match self {
            Col::Entity => "`entity`",
            Col::EntityType => "`entity_type`",
            Col::Predicate => "`predicate`",
            Col::Value => "`value`",
            Col::ValueNum => "`value_num`",
            Col::ValueTs => "`value_ts`",
            Col::ValueRef => "`value_ref`",
            Col::ValidFrom => "`valid_from`",
            Col::ValidTo => "`valid_to`",
        }
    }

    fn of(self, f: &Fact) -> Option<Lit> {
        match self {
            Col::Entity => Some(Lit::Str(f.entity.clone())),
            Col::EntityType => f.entity_type.clone().map(Lit::Str),
            Col::Predicate => Some(Lit::Str(f.predicate.clone())),
            Col::Value => Some(Lit::Str(f.value.clone())),
            Col::ValueNum => f.value_num.map(Lit::Num),
            Col::ValueTs => f.value_ts.map(Lit::Int),
            Col::ValueRef => f.value_ref.clone().map(Lit::Str),
            Col::ValidFrom => Some(Lit::Int(f.valid_from)),
            Col::ValidTo => f.valid_to.map(Lit::Int),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Lit {
    Str(String),
    Num(f64),
    Int(i64),
}

impl Lit {
    fn sql(&self) -> String {
        match self {
            Lit::Str(s) => format!("'{}'", s.replace('\'', "''")),
            Lit::Num(n) => format!("{n:?}"),
            Lit::Int(i) => i.to_string(),
        }
    }

    fn cmp(&self, other: &Lit) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (Lit::Str(a), Lit::Str(b)) => Some(a.cmp(b)),
            (Lit::Num(a), Lit::Num(b)) => a.partial_cmp(b),
            (Lit::Int(a), Lit::Int(b)) => Some(a.cmp(b)),
            (Lit::Num(a), Lit::Int(b)) => a.partial_cmp(&(*b as f64)),
            (Lit::Int(a), Lit::Num(b)) => (*a as f64).partial_cmp(b),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// A predicate over fact rows. The index evaluates it as a Lance SQL prefilter (served by the
/// scalar indexes); unindexed rows, and every index row again, are checked in memory by
/// [`Filter::matches`], with SQL's three-valued logic, so both paths agree and the SQL only has
/// to be no stricter than the in-memory check.
#[derive(Clone, Debug, PartialEq)]
pub enum Filter {
    Eq(Col, Lit),
    In(Col, Vec<Lit>),
    Cmp(Col, Op, Lit),
    Null(Col),
    NotNull(Col),
    /// Case-insensitive substring of a text column.
    Contains(Col, String),
    And(Vec<Filter>),
    Or(Vec<Filter>),
    Not(Box<Filter>),
}

impl Filter {
    pub fn and(filters: impl IntoIterator<Item = Filter>) -> Filter {
        let v: Vec<Filter> = filters.into_iter().collect();
        if v.len() == 1 {
            v.into_iter().next().unwrap()
        } else {
            Filter::And(v)
        }
    }

    pub fn to_sql(&self) -> String {
        match self {
            Filter::Eq(c, l) => format!("{} = {}", c.sql(), l.sql()),
            Filter::In(_, ls) if ls.is_empty() => "false".into(),
            Filter::In(c, ls) => format!(
                "{} IN ({})",
                c.sql(),
                ls.iter().map(Lit::sql).collect::<Vec<_>>().join(", ")
            ),
            Filter::Cmp(c, op, l) => {
                let op = match op {
                    Op::Ne => "<>",
                    Op::Lt => "<",
                    Op::Le => "<=",
                    Op::Gt => ">",
                    Op::Ge => ">=",
                };
                format!("{} {op} {}", c.sql(), l.sql())
            }
            Filter::Null(c) => format!("{} IS NULL", c.sql()),
            Filter::NotNull(c) => format!("{} IS NOT NULL", c.sql()),
            // LIKE wildcards in the needle widen the pattern; the in-memory check is exact.
            Filter::Contains(c, s) => format!(
                "lower({}) LIKE '%{}%'",
                c.sql(),
                s.to_lowercase()
                    .replace(['%', '_'], "%")
                    .replace('\'', "''")
            ),
            Filter::And(fs) if fs.is_empty() => "true".into(),
            Filter::Or(fs) if fs.is_empty() => "false".into(),
            Filter::And(fs) => fs
                .iter()
                .map(|f| format!("({})", f.to_sql()))
                .collect::<Vec<_>>()
                .join(" AND "),
            Filter::Or(fs) => fs
                .iter()
                .map(|f| format!("({})", f.to_sql()))
                .collect::<Vec<_>>()
                .join(" OR "),
            Filter::Not(f) => format!("NOT ({})", f.to_sql()),
        }
    }

    pub fn matches(&self, f: &Fact) -> bool {
        self.eval(f) == Some(true)
    }

    /// SQL semantics: a comparison with a null column is unknown (None), and NOT unknown is too.
    fn eval(&self, f: &Fact) -> Option<bool> {
        use std::cmp::Ordering::*;
        match self {
            Filter::Eq(c, l) => Some(c.of(f)?.cmp(l)? == Equal),
            Filter::In(c, ls) => {
                let v = c.of(f)?;
                Some(ls.iter().any(|l| v.cmp(l) == Some(Equal)))
            }
            Filter::Cmp(c, op, l) => {
                let o = c.of(f)?.cmp(l)?;
                Some(match op {
                    Op::Ne => o != Equal,
                    Op::Lt => o == Less,
                    Op::Le => o != Greater,
                    Op::Gt => o == Greater,
                    Op::Ge => o != Less,
                })
            }
            Filter::Null(c) => Some(c.of(f).is_none()),
            Filter::NotNull(c) => Some(c.of(f).is_some()),
            Filter::Contains(c, s) => match c.of(f)? {
                Lit::Str(v) => Some(v.to_lowercase().contains(&s.to_lowercase())),
                _ => None,
            },
            Filter::And(fs) => {
                let mut unknown = false;
                for x in fs {
                    match x.eval(f) {
                        Some(false) => return Some(false),
                        None => unknown = true,
                        Some(true) => {}
                    }
                }
                (!unknown).then_some(true)
            }
            Filter::Or(fs) => {
                let mut unknown = false;
                for x in fs {
                    match x.eval(f) {
                        Some(true) => return Some(true),
                        None => unknown = true,
                        Some(false) => {}
                    }
                }
                (!unknown).then_some(false)
            }
            Filter::Not(x) => x.eval(f).map(|b| !b),
        }
    }
}

/// Columns read back from the index for a fact (everything but the embedding).
const FACT_COLUMNS: &[&str] = &[
    "data_file",
    "commit_id",
    "fact_id",
    "entity",
    "predicate",
    "value",
    "valid_from",
    "valid_to",
    "sources",
    "quote",
    "entity_type",
    "value_type",
    "value_num",
    "value_ts",
    "value_ref",
];

/// Every fact row matching `filter`, as (commit id, fact), before visibility filtering: from the
/// index (the filter as a prefilter, served by its scalar indexes) for files it holds that are
/// still current, and from the unindexed tail in memory. With `history`, superseded rows (the
/// closed part) are read too.
pub(crate) async fn scan(
    store: &Store,
    scope: &Scope,
    filter: &Filter,
    history: bool,
) -> Result<Vec<(String, Fact)>> {
    let index = open_cached(store.index_base(), scope, store.max_staleness()).await?;
    let (current, tail) = store.fact_files(scope, &index.held).await?;
    let sql = filter.to_sql();
    let mut out = vec![];
    let parts = [Some(&index.open), history.then_some(&index.closed)];
    for ds in parts.into_iter().flatten().flatten() {
        let batches: Vec<RecordBatch> = ds
            .scan()
            .filter(&sql)?
            .project(FACT_COLUMNS)?
            .try_into_stream()
            .await?
            .try_collect()
            .await?;
        for b in &batches {
            let file = crate::strings(b, "data_file");
            for (i, row) in crate::decode_facts(b, "sources").into_iter().enumerate() {
                if current.contains(&file[i]) && filter.matches(&row.1) {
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
                    .filter(|(_, f)| (history || f.valid_to.is_none()) && filter.matches(f)),
            );
        }
    }
    Ok(out)
}

/// An (entity, predicate) pair: the key a one-valued attribute's versions share.
pub(crate) type VersionKey = (String, String);

/// For each key, the newest version `who` can see that began by `t`, as (valid_from, fact_id).
/// That version is the attribute's value at `t` (if it is still valid then); every older version
/// is superseded by it. Visibility is the reader's own: a newer version they can't see doesn't
/// count, so it never hides the one they can. Whether the newer version is still valid at `t`
/// doesn't matter: once a value is replaced, the old one doesn't come back when the new one
/// ends. History is read (superseded rows live in the closed part), in chunks of keys.
pub(crate) async fn newest_versions(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    who: &Principal,
    keys: &std::collections::BTreeSet<VersionKey>,
    t: i64,
) -> Result<HashMap<VersionKey, (i64, String)>> {
    const CHUNK: usize = 500;
    let mut by_pred: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for (e, p) in keys {
        by_pred.entry(p.as_str()).or_default().push(e.as_str());
    }
    let mut out: HashMap<VersionKey, (i64, String)> = HashMap::new();
    for (pred, entities) in by_pred {
        for chunk in entities.chunks(CHUNK) {
            let filter = Filter::And(vec![
                Filter::Eq(Col::Predicate, Lit::Str(pred.to_string())),
                Filter::In(
                    Col::Entity,
                    chunk.iter().map(|e| Lit::Str(e.to_string())).collect(),
                ),
            ]);
            for (commit, f) in scan(store, scope, &filter, true).await? {
                if f.valid_from > t || !vis.allows(&commit, &f, who, None) {
                    continue;
                }
                let v = (f.valid_from, f.fact_id);
                let n = out.entry((f.entity, f.predicate)).or_insert(v.clone());
                if v > *n {
                    *n = v;
                }
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub fact: Fact,
    /// Distinct informative query terms the fact's text contains.
    pub terms_matched: usize,
    /// BM25 from the index (0 if the fact didn't match by keyword); for rows from the unindexed
    /// tail, an estimate (see `search_with`).
    pub bm25: f32,
    /// Distance of the fact's embedding from the query's, if it was among the nearest.
    pub distance: Option<f32>,
    /// Reciprocal-rank fusion of the keyword and vector rankings; hits are ordered by it.
    pub score: f32,
    pub from_tail: bool,
}

pub(crate) fn terms(s: &str) -> HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Words that carry no topic: question words, articles, auxiliaries, and pure digits (date parts
/// like 2026 / 04 / 02 match half the corpus; time is answered by valid-time, not by text).
pub(crate) fn informative(t: &str) -> bool {
    const STOP: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "by", "can", "did", "do", "does", "for", "from",
        "has", "have", "how", "i", "in", "is", "it", "its", "of", "on", "or", "our", "that", "the",
        "this", "to", "was", "we", "were", "what", "when", "where", "which", "who", "whom", "why",
        "will", "with", "you",
    ];
    !STOP.contains(&t) && !t.bytes().all(|b| b.is_ascii_digit())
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
    let session = store.pin(scope, branch).await?;
    session.search(store, who, query, k, valid_at).await
}

/// Index rows fetched per search part start at this multiple of `k`, and grow by 4x while too
/// few of them are visible to the principal (a selective filter or a narrow ACL), up to
/// MAX_FETCH, so a principal who may see few facts still gets their top `k`.
pub(crate) const FETCH_MULTIPLE: usize = 20;
pub(crate) const MAX_FETCH: usize = 20_000;

/// [`search`] against an already-pinned visibility state, optionally restricted by `filter`
/// (applied before ranking).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn search_with(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
    filter: Option<&Filter>,
) -> Result<Vec<Hit>> {
    let q_terms: HashSet<String> = terms(query)
        .into_iter()
        .filter(|t| informative(t))
        .collect();
    if query.trim().is_empty() {
        return Ok(vec![]);
    }
    let mut fts_query: Vec<&str> = q_terms.iter().map(String::as_str).collect();
    fts_query.sort_unstable();
    let fts_query = fts_query.join(" ");
    let q_vec = Float32Array::from(embed(vec![query.to_string()]).await?.remove(0));
    // Shared by `consider` and the fetch loop, which checks how many visible hits it has.
    let hits: std::sync::Mutex<HashMap<String, Hit>> = Default::default();
    // A fact the principal may see, found by keyword (with its BM25) or by vector (with its
    // distance), or both.
    let consider =
        |fact: Fact, commit: &str, bm25: Option<f32>, distance: Option<f32>, from_tail: bool| {
            if !vis.allows(commit, &fact, who, valid_at)
                || filter.is_some_and(|flt| !flt.matches(&fact))
            {
                return;
            }
            let matched = terms(&fact_text(&fact.entity, &fact.predicate, &fact.value))
                .intersection(&q_terms)
                .count();
            let bm25 = bm25.filter(|_| matched > 0);
            if bm25.is_none() && distance.is_none() {
                return;
            }
            let mut hits = hits.lock().unwrap();
            let h = hits.entry(fact.fact_id.clone()).or_insert(Hit {
                fact: vis.annotate(fact, who),
                terms_matched: matched,
                bm25: 0.0,
                distance: None,
                score: 0.0,
                from_tail,
            });
            if let Some(b) = bm25 {
                h.bm25 = h.bm25.max(b);
            }
            if let Some(d) = distance {
                h.distance = Some(h.distance.map_or(d, |x| x.min(d)));
            }
        };

    let index = open_cached(store.index_base(), scope, store.max_staleness()).await?;
    // `tail` is every current file the index doesn't hold, read directly below. Index rows are
    // trusted only for files that are still current with the same deletes.
    let (current, tail) = store.fact_files(scope, &index.held).await?;
    // Open rows are searched without a prefilter. Closed rows (the small part) are prefiltered
    // to those still valid at `valid_at`; at the end of time (`i64::MAX`, "current") none can
    // be, so that part is skipped.
    let user_sql = filter.map(Filter::to_sql);
    let parts: Vec<(&Dataset, Option<String>)> = [
        index.open.as_ref().map(|d| (d, user_sql.clone())),
        index
            .closed
            .as_ref()
            .filter(|_| valid_at != Some(i64::MAX))
            .map(|d| {
                let time = valid_at.map(|t| {
                    format!("(valid_from IS NULL OR valid_from <= {t}) AND valid_to > {t}")
                });
                let both = match (time, &user_sql) {
                    (Some(t), Some(u)) => Some(format!("({t}) AND ({u})")),
                    (t, u) => t.or(u.clone()),
                };
                (d, both)
            }),
    ]
    .into_iter()
    .flatten()
    .collect();
    // Supersession: under now/as_of, a hit on a one-valued attribute is dropped when the reader
    // can see a newer version of it (see `newest_versions`). Decided per reader at read time,
    // never in the index, so a version one principal can't see never hides one they can.
    let one = |f: &Fact| {
        valid_at.is_some()
            && vis.schema.as_ref().is_some_and(|s| {
                s.card(f.entity_type.as_deref(), &f.predicate) == crate::schema::Card::One
            })
    };
    let mut newest: HashMap<VersionKey, (i64, String)> = HashMap::new();
    let mut looked_up: std::collections::BTreeSet<VersionKey> = Default::default();
    let superseded = |f: &Fact, newest: &HashMap<VersionKey, (i64, String)>| {
        one(f)
            && newest
                .get(&(f.entity.clone(), f.predicate.clone()))
                .is_some_and(|(from, id)| (*from, id) > (f.valid_from, &f.fact_id))
    };
    // Looks up the keys of one-valued hits not looked up yet; returns how many hits are current.
    let settle = async |newest: &mut HashMap<VersionKey, (i64, String)>,
                        looked_up: &mut std::collections::BTreeSet<VersionKey>|
           -> Result<usize> {
        let todo: std::collections::BTreeSet<VersionKey> = hits
            .lock()
            .unwrap()
            .values()
            .filter(|h| one(&h.fact))
            .map(|h| (h.fact.entity.clone(), h.fact.predicate.clone()))
            .filter(|key| !looked_up.contains(key))
            .collect();
        if !todo.is_empty() {
            let t = valid_at.unwrap_or(i64::MAX);
            newest.extend(newest_versions(store, scope, vis, who, &todo, t).await?);
            looked_up.extend(todo);
        }
        Ok(hits
            .lock()
            .unwrap()
            .values()
            .filter(|h| !superseded(&h.fact, newest))
            .count())
    };
    let mut fetch = k * FETCH_MULTIPLE;
    loop {
        // Whether some ranked list was cut at `fetch` rows (more candidates exist past it).
        let mut saturated = false;
        for (ds, filter) in &parts {
            // Over-fetch: visibility filtering happens after ranking. The keyword limit must be on
            // the query, which makes the index return the BM25 top-k; a scanner limit would
            // truncate an unranked match stream instead.
            for by_vector in [false, true] {
                if !by_vector && q_terms.is_empty() {
                    continue;
                }
                let mut scan = ds.scan();
                if let Some(f) = filter {
                    scan.filter(f)?.prefilter(true);
                }
                if by_vector {
                    scan.nearest("vec", &q_vec, fetch)?.nprobes(NPROBES);
                } else {
                    scan.full_text_search(
                        FullTextSearchQuery::new(fts_query.clone()).limit(Some(fetch as i64)),
                    )?;
                }
                let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
                saturated |= batches.iter().map(|b| b.num_rows()).sum::<usize>() >= fetch;
                for b in &batches {
                    let file = crate::strings(b, "data_file");
                    let col = if by_vector { "_distance" } else { "_score" };
                    let v = b
                        .column_by_name(col)
                        .and_then(|c| c.as_any().downcast_ref::<Float32Array>().cloned());
                    // Keyword hits are scored by vector too, from their stored embedding: every
                    // candidate gets both ranks. Otherwise a fact that only keywords find (outside
                    // the nearest k*20, say behind hundreds of near-duplicates of one entity) is
                    // outvoted by any fact both lists happen to hold.
                    let vecs = b
                        .column_by_name("vec")
                        .map(|c| c.as_fixed_size_list().clone());
                    let q = q_vec.values();
                    for (i, (commit, fact)) in
                        crate::decode_facts(b, "sources").into_iter().enumerate()
                    {
                        if current.contains(&file[i]) {
                            let x = v.as_ref().map_or(0.0, |s| s.value(i));
                            if by_vector {
                                consider(fact, &commit, None, Some(x), false);
                            } else {
                                let d = vecs.as_ref().map(|vs| {
                                    let row = vs.value(i);
                                    let e = row.as_primitive::<arrow_array::types::Float32Type>();
                                    e.values()
                                        .iter()
                                        .zip(q.iter())
                                        .map(|(a, b)| (a - b) * (a - b))
                                        .sum()
                                });
                                consider(fact, &commit, Some(x), d, false);
                            }
                        }
                    }
                }
            }
        }
        if !saturated || fetch >= MAX_FETCH || settle(&mut newest, &mut looked_up).await? >= k {
            break;
        }
        fetch = (fetch * 4).min(MAX_FETCH);
    }

    // The unindexed tail: newer, rewritten or newly-deleted-from data files, scanned directly.
    // Its facts are embedded here too, unless there are more than TAIL_EMBED_MAX of them (after a
    // compaction, say), when they are found by keyword only until the next index update.
    let tail_facts: Vec<(String, Fact)> = tail
        .iter()
        .flat_map(|(_, rows)| rows.iter())
        .flat_map(|b| crate::decode_facts(b, "source_episodes"))
        .collect();
    let tail_vecs = if tail_facts.len() <= TAIL_EMBED_MAX && !tail_facts.is_empty() {
        let texts: Vec<String> = tail_facts
            .iter()
            .map(|(_, f)| fact_text(&f.entity, &f.predicate, &f.value))
            .collect();
        // Copy what's cached now: another search may clear the cache while this one embeds.
        let mut have: HashMap<String, Vec<f32>> = HashMap::new();
        let missing: Vec<String> = {
            let cache = TAIL_CACHE.lock().unwrap();
            for t in &texts {
                if let Some(v) = cache.get(t) {
                    have.insert(t.clone(), v.clone());
                }
            }
            texts
                .iter()
                .filter(|t| !have.contains_key(*t))
                .cloned()
                .collect::<HashSet<_>>()
                .into_iter()
                .collect()
        };
        let fresh: HashMap<String, Vec<f32>> = missing
            .iter()
            .cloned()
            .zip(embed(missing.clone()).await?)
            .collect();
        let mut cache = TAIL_CACHE.lock().unwrap();
        let out: Vec<Vec<f32>> = texts
            .iter()
            .map(|t| fresh.get(t).or_else(|| have.get(t)).unwrap().clone())
            .collect();
        if cache.len() + fresh.len() > TAIL_CACHE_MAX {
            cache.clear();
        }
        cache.extend(fresh);
        Some(out)
    } else {
        None
    };
    for (i, (commit, fact)) in tail_facts.into_iter().enumerate() {
        // Squared L2, as Lance reports `_distance`, so tail and index rows rank on one scale.
        let d = tail_vecs.as_ref().map(|v| {
            v[i].iter()
                .zip(q_vec.values().iter())
                .map(|(a, b)| (a - b) * (a - b))
                .sum::<f32>()
        });
        consider(fact, &commit, Some(0.0), d, true);
    }
    settle(&mut newest, &mut looked_up).await?;

    // Keyword ranking is by BM25 (IDF-weighted: a rare word counts for more than a common one).
    // Rows from the unindexed tail have no BM25 yet; they get the share of the query's
    // informative terms they contain, times the best indexed score, so a fresh exact match
    // ranks with the best hits.
    // ponytail: the tail estimate ignores IDF; keep index-wide term stats if fresh rows misrank.
    let mut out: Vec<Hit> = hits
        .into_inner()
        .unwrap()
        .into_values()
        .filter(|h| !superseded(&h.fact, &newest))
        .collect();
    let top = out
        .iter()
        .filter(|h| !h.from_tail)
        .map(|h| h.bm25)
        .fold(1.0_f32, f32::max);
    let n_terms = q_terms.len().max(1) as f32;
    for h in out.iter_mut().filter(|h| h.from_tail) {
        h.bm25 = top * h.terms_matched as f32 / n_terms;
    }
    // Fuse the keyword and vector rankings by reciprocal rank.
    let tiebreak = |a: &Hit, b: &Hit| {
        b.terms_matched
            .cmp(&a.terms_matched)
            .then(a.fact.fact_id.cmp(&b.fact.fact_id))
    };
    out.sort_by(|a, b| b.bm25.total_cmp(&a.bm25).then(tiebreak(a, b)));
    for (r, h) in out.iter_mut().filter(|h| h.bm25 > 0.0).enumerate() {
        h.score += 1.0 / (RRF_K + r as f32);
    }
    out.sort_by(|a, b| {
        let d = |h: &Hit| h.distance.unwrap_or(f32::INFINITY);
        d(a).total_cmp(&d(b)).then(tiebreak(a, b))
    });
    for (r, h) in out.iter_mut().filter(|h| h.distance.is_some()).enumerate() {
        h.score += 1.0 / (RRF_K + r as f32);
    }
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(b.bm25.total_cmp(&a.bm25))
            .then(tiebreak(a, b))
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
    let index = open_cached(store.index_base(), scope, store.max_staleness()).await?;
    let (current, tail) = store.fact_files(scope, &index.held).await?;
    let mut out = vec![];
    let literal = key.text().replace('\'', "''");
    for ds in [&index.open, &index.closed].into_iter().flatten() {
        let batches: Vec<RecordBatch> = ds
            .scan()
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
            // Match on the raw columns first; decode only the matching rows.
            let col = |n: &str| b.column_by_name(n).unwrap().as_string::<i32>();
            let (a, c, want_a, want_c) = match key {
                Key::Entity(e, p) => (col("entity"), col("predicate"), e, p),
                Key::Value(p, v) => (col("predicate"), col("value"), p, v),
            };
            let mask = arrow_array::BooleanArray::from_iter(
                (0..b.num_rows()).map(|i| Some(a.value(i) == want_a && c.value(i) == want_c)),
            );
            if mask.true_count() > 0 {
                let hits = arrow_select::filter::filter_record_batch(b, &mask)?;
                out.extend(crate::decode_facts(&hits, "source_episodes"));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod embed_tests {
    use super::*;

    /// A one-shot OpenAI-compatible embeddings server: each text's vector encodes its position
    /// and its batch, and replies list the data out of order, as some providers do.
    fn serve(batches: usize) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for _ in 0..batches {
                let (mut s, _) = l.accept().unwrap();
                let mut buf = vec![];
                let mut chunk = [0u8; 65536];
                let body = loop {
                    let n = s.read(&mut chunk).unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let len: usize = head
                            .lines()
                            .find_map(|h| h.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                            .unwrap_or(0);
                        if body.len() >= len {
                            break body.to_string();
                        }
                    }
                };
                let req: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(req["dimensions"], DIMS);
                let input = req["input"].as_array().unwrap();
                let mut data: Vec<serde_json::Value> = input
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let mut v = vec![0.0f32; DIMS as usize];
                        let n: usize = t.as_str().unwrap().trim().parse().unwrap_or(0);
                        v[n % DIMS as usize] = 1.0;
                        serde_json::json!({"index": i, "embedding": v})
                    })
                    .collect();
                data.reverse();
                let reply = serde_json::json!({"data": data}).to_string();
                write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn http_embeddings_keep_order_across_batches() {
        let url = serve(3);
        // SAFETY: this test alone sets these variables; other tests use the local model.
        unsafe {
            std::env::set_var("MEMSTORE_EMBED_URL", &url);
            std::env::set_var("MEMSTORE_EMBED_MODEL", "test-model");
            std::env::set_var("MEMSTORE_EMBED_BATCH", "4");
            std::env::set_var("MEMSTORE_EMBED_CONCURRENCY", "2");
        }
        let texts: Vec<String> = (0..10).map(|i| i.to_string()).collect();
        let v = embed_http(texts).await.unwrap();
        assert_eq!(v.len(), 10);
        for (i, e) in v.iter().enumerate() {
            assert_eq!(e[i], 1.0, "text {i} got another text's vector");
        }
    }
}
