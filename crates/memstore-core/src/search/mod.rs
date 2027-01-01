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

mod bm25f;
mod cache;
pub mod dropping;
pub mod embed;
pub mod embed_cache;
pub mod graph;
pub mod hot;
pub mod manage;
#[cfg(feature = "ort-dynamic")]
pub mod ort_lib;
pub mod passages;
pub mod rerank;
pub mod rows;
pub mod turns;
mod unlisted;
pub mod when;
mod whole;

use std::collections::{BTreeMap, HashMap, HashSet};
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
use lance_index::scalar::inverted::query::CombinedFieldsQuery;
use lance_index::scalar::{
    BuiltinIndexType, FullTextSearchQuery, InvertedIndexParams, ScalarIndexParams,
};
use lance_io::utils::tracking_store::IOTracker;

use serde::{Deserialize, Serialize};

use crate::stage_timing::Search as Stage;
use crate::{Fact, FactId, Principal, Scope, Store};

/// The keyword-searched fields of a fact, each with its own inverted index, and the BM25F weight it has in a
/// search: what a fact says counts most, then whom it is about, its quote, and the
/// predicate least. Lance needs every weight at least 1, so the weights are these ratios scaled up.
pub const FTS_FIELDS: [(&str, &str, f32); 5] = [
    ("t_value", "VALUE", 1.0),
    ("t_subject", "SUBJECT", 0.6),
    ("t_quote", "QUOTE", 0.5),
    ("t_pred", "PRED", 0.2),
    ("t_date", "DATE", 0.2),
];
/// Embedding width of the process's provider (see `crate::search::embed`).
pub fn dims() -> i32 {
    crate::search::embed::dims()
}
/// How much of a fact's blended score is its meaning's; the rest is its keywords'.
const ALPHA: f32 = 0.4;
/// What a fact whose value names only times other than the query's keeps of its score.
const TIME_DAMP: f32 = 0.7;
/// The share of an agent's fact's words that a firmer fact must hold to be shown in its place.
const COVER: f32 = 0.8;
/// Reciprocal rank fusion constant: a fact's score is the sum of 1/(RRF_K + rank) over the
/// keyword and vector rankings.
pub const RRF_K: f32 = 60.0;
/// How many of one name's records of what happened ([`crate::WHAT_HAPPENED`]) a fact search serves: its newest.
pub const NEWEST_RECORDS: usize = 3;
/// A hit's keyword and vector scores are scaled by `max(1 / (1 + age in years), RECENCY_FLOOR)`
/// before ranking (see [`Rank`]): recency reorders near-ties and never outranks a clearly better match.
pub const RECENCY_FLOOR: f32 = 0.75;
/// A passage page spreads over kinds of source: each hit from a kind already on the page scores
/// this much less than it would (see [`Rank::diverse`]).
pub const DIVERSITY_DECAY: f32 = 0.9;
/// A fact only an agent wrote ([`crate::origin`]) scores this much of what its match gives it
/// so it ranks below an observed or stated fact that matches about as well: scores
/// are a convex blend of normalized matches, so it outranks one only by matching at least a quarter better (1 /
/// 0.8). Modest on purpose, as recency's floor is: it orders near-ties and leaves a clearly better match on top.
pub const AGENT_SCALE: f32 = 0.8;

/// How hits are ordered beyond how well they match.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rank {
    /// Date recency against this time (µs since the epoch): newer facts (by `valid_from`) and
    /// passages (by when their episode occurred) rank a little higher, by [`recency_bias`].
    /// None ranks by match alone.
    pub as_of: Option<i64>,
    /// Spread a page of passages over kinds of source (`email`, `slack`, `meeting`): once a kind
    /// is on the page, its next hit counts [`DIVERSITY_DECAY`] times as much, and so on. Facts
    /// ignore it.
    pub diverse: bool,
    /// Group fact hits: each hit carries up to this many facts about the same entity from its source
    /// episodes (and the other items of its list, the same entity and predicate) as [`Hit::group`], and a
    /// group is one of the `k` hits. 0 doesn't group. Passages ignore it.
    pub group: usize,
    /// Rank facts as before the current ranking, for a scope whose admins asked (`Settings::classic_ranking`): one keyword
    /// ranking (BM25 over a fact's subject, predicate and value alike, any of the terms) and the nearest ones,
    /// fused by reciprocal rank, each scaled by recency as of `as_of`; a pool of `FETCH_MULTIPLE` rows per hit
    /// asked for; no keyword rescoring of vector-only candidates, no time window, no near-duplicate folding and
    /// no groups. Passages ignore it.
    pub classic: bool,
    /// Rank facts by the graph too, as Graphiti does (`Settings::graph_ranking`, see [`graph`]): the keyword and
    /// meaning lists fused by reciprocal rank with k = `GRAPH_K` (1) instead of blended, then merged by rank with a
    /// third list, the facts one link from the entity the query names (else from the entities behind its best
    /// hits); when the query names one, its facts come first, then those one link from it, then the rest. `classic`
    /// wins over it. Passages ignore it.
    pub graph: bool,
}

impl Rank {
    /// Recency against now, no diversity: the default for fact search.
    pub fn now() -> Rank {
        Rank {
            as_of: Some(crate::now_micros()),
            diverse: false,
            group: 0,
            classic: false,
            graph: false,
        }
    }
    /// Match alone.
    pub fn plain() -> Rank {
        Rank {
            as_of: None,
            diverse: false,
            group: 0,
            classic: false,
            graph: false,
        }
    }
}

/// The recency scale of something from `at`, read as of `as_of`: 1 when it is new, unknown
/// (`at <= 0`) or there is no `as_of`; down to [`RECENCY_FLOOR`] (reached at four months) as it ages.
pub fn recency_bias(at: i64, as_of: Option<i64>) -> f32 {
    let Some(as_of) = as_of else { return 1.0 };
    if at <= 0 || at >= as_of {
        return 1.0;
    }
    let years = (as_of - at) as f64 / (365.25 * 86_400.0 * 1e6);
    (1.0 / (1.0 + years)).max(RECENCY_FLOOR as f64) as f32
}
/// Parts with at least this many rows get a vector index; smaller ones are scanned.
pub const VEC_INDEX_ROWS: usize = 20_000;
/// The vector index a part gets: about sqrt(rows) partitions, each vector quantized as [`vec_kind`] says.
pub fn vec_index(rows: usize) -> lance::index::vector::VectorIndexParams {
    vec_params(
        vec_kind(),
        lance_index::vector::ivf::IvfBuildParams::new(((rows as f64).sqrt() as usize).max(1)),
    )
}

/// How a vector index quantizes each vector: IVF_SQ, one byte a dimension, or IVF_RQ, `bits` a dimension (RaBitQ:
/// a rotated sign bit, plus `bits - 1` more for a finer distance).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VecKind {
    Sq,
    Rq(u8),
}

impl std::fmt::Display for VecKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VecKind::Sq => write!(f, "IVF_SQ"),
            VecKind::Rq(bits) => write!(f, "IVF_RQ ({bits} bits)"),
        }
    }
}

/// The kind vector indexes are built as and converted to (`AMPUP_MEMORY_INDEX_RQ_BITS`: 0, the default, IVF_SQ; 1 to
/// 9, IVF_RQ with that many bits a dimension). Every process that runs the nightly tidy must be given the same value:
/// a part whose index is of another kind is built again as this one ([`convert_vectors`]), back to IVF_SQ too.
///
/// IVF_SQ replaced IVF_FLAT (four bytes a dimension), whose index of a production deployment's facts (868k rows,
/// 5.3 GB) outgrew the index cache, so each search read it again from object storage: 7–28 s. Its codes take 1,544
/// bytes a row at 1,536 dimensions, and a search probes every partition, so a large org's three largest indexes
/// (1.9M rows) held 3.3–4.3 GB of a serving process's index cache.
///
/// IVF_RQ is smaller and quicker, but on its own it ranks further from the exact order than IVF_SQ does, so it is
/// off. Measured on 115k real 1,536-dimension embeddings, every partition probed:
/// - index cache a row: IVF_SQ 1,556 bytes (and its partition's chunk room, until it was given back: [`cache::fit`]); IVF_RQ 838 at 4 bits,
///   450 at 2;
/// - a search: IVF_SQ 51 ms, IVF_RQ 6–7 ms;
/// - recall@15 against the exact nearest: IVF_SQ 0.989–0.993, IVF_RQ 0.978 at 4 bits, 0.985 at 5, 0.956 at 2. On
///   500k synthetic vectors (less structured than embeddings): IVF_SQ 0.968, IVF_RQ 0.888 at 4 bits, 0.939 at 6;
/// - through `search_memory`, 99 questions against an exact index: the same ten subjects in the same order for 12
///   with IVF_SQ and 1 with IVF_RQ at 4 bits, 0.959 and 0.904 of the ten subjects shared.
///
/// IVF_RQ at 2 bits with the exact distances of twice the rows asked for (Lance's own refine) matched the
/// exact order in 96 of the 99, but those distances come from the stored vectors, which a store in object storage
/// reads row by row. `AMPUP_MEMORY_INDEX_RERANK=2` takes them from a half-precision copy on local disk instead
/// ([`rerank`]).
pub fn vec_kind() -> VecKind {
    static KIND: std::sync::LazyLock<VecKind> =
        std::sync::LazyLock::new(|| match crate::settings::INDEX_RQ_BITS.get() {
            0 => VecKind::Sq,
            bits => VecKind::Rq(bits.clamp(
                lance_index::vector::bq::RABIT_MIN_NUM_BITS as usize,
                lance_index::vector::bq::RABIT_MAX_NUM_BITS as usize,
            ) as u8),
        });
    *KIND
}

/// The parameters of a vector index of `kind` with partitions as `ivf` says.
fn vec_params(
    kind: VecKind,
    ivf: lance_index::vector::ivf::IvfBuildParams,
) -> lance::index::vector::VectorIndexParams {
    use lance::index::vector::VectorIndexParams;
    let l2 = lance_linalg::distance::MetricType::L2;
    match kind {
        VecKind::Sq => VectorIndexParams::with_ivf_sq_params(l2, ivf, Default::default()),
        VecKind::Rq(bits) => VectorIndexParams::with_ivf_rq_params(
            l2,
            ivf,
            // The fast rotation: a dense one is a 1,536 x 1,536 matrix held with every partition (3.3 GB of index
            // cache for 340 partitions), for no better recall.
            lance_index::vector::bq::RQBuildParams::with_rotation_type(bits, Default::default()),
        ),
    }
}

/// What Lance names the vector index kinds [`vec_params`] builds; a part whose vector index is another kind (an
/// IVF_FLAT from before) is rebuilt by its next update.
const VEC_INDEX_KINDS: [&str; 2] = ["IVF_SQ", "IVF_RQ"];
/// IVF partitions a vector search probes : all of them. Measured on a copy of a production
/// 868k facts with 38 real asks and 200 facts as queries: 40 ms, and 0.97 of the exact top 15 (0.99 of the top
/// 300); probing 320 of 931 partitions took 15 ms but kept 0.935 of an ask's top 15.
const NPROBES: usize = 1 << 20;

/// Sets how a vector search on an indexed part probes (see [`vec_index`]). Lance's own refine, which ranks the best
/// rows again by their full vectors, is not used: it reads them from object storage (about 1 s for 600 from GCS).
/// [`rerank`] does the same from a copy on local disk.
pub fn probe(scan: &mut lance::dataset::scanner::Scanner) {
    scan.minimum_nprobes(NPROBES);
}
/// Most unindexed facts one search embeds (see `search_with`).
pub const TAIL_EMBED_MAX: usize = 500;
/// Vectors of unindexed facts and passages by text, so repeated searches don't re-embed the same
/// tail, with their bytes ([`vector_bytes`]). Cleared when it passes TAIL_CACHE_MAX entries (about 6 KB each at
/// 1536 dimensions) or [`tail_cache_bytes`].
static TAIL_CACHE: std::sync::LazyLock<std::sync::Mutex<VectorsByText>> =
    std::sync::LazyLock::new(Default::default);
const TAIL_CACHE_MAX: usize = 50_000;
/// Vectors by their text, and the bytes they take ([`vector_bytes`]).
type VectorsByText = (HashMap<String, Vec<f32>>, usize);

/// The most bytes the tail's vectors take: [`TAIL_CACHE_MAX`] at 6 KB each,
/// or a fiftieth of the container's memory if that is less.
fn tail_cache_bytes() -> usize {
    static BYTES: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| crate::metrics::sized(TAIL_CACHE_MAX * (6 << 10), 0.02));
    *BYTES
}

/// The bytes a vector kept by its text takes in memory, about: the text, the floats and the map's entry.
pub fn vector_bytes(text: &str, v: &[f32]) -> usize {
    text.len() + std::mem::size_of_val(v) + 64
}

/// A cap on a cache of index rows ([`rows::RowCache`]) in rows and bytes: `rows`, and those
/// rows at `per_row` bytes each, or `share` of the container's memory if that is less ([`crate::metrics::sized`]).
/// Rows of about `per_row` behave as the row cap alone did; larger ones are held within the bytes.
pub(crate) fn rows_cap(rows: usize, per_row: usize, share: f64) -> (usize, usize) {
    let bytes = crate::metrics::sized(rows.saturating_mul(per_row), share);
    (rows, bytes)
}
/// Held by the search embedding tail text the cache lacks, so searches that arrive meanwhile wait
/// for its vectors instead of each embedding the same text.
static TAIL_EMBEDDING: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(Default::default);

/// Unit-length embeddings of `scope`'s unindexed text (`texts`, in order): from the tail cache, then from what the
/// deployment's other processes embedded ([`hot`]), embedding only what both lack, once however many searches ask at
/// the same time.
pub async fn embed_tail(store: &Store, scope: &Scope, texts: &[String]) -> Result<Vec<Vec<f32>>> {
    // What's cached now, copied: a search may clear the cache while another embeds.
    let cached = |texts: &[String]| -> (HashMap<String, Vec<f32>>, Vec<String>) {
        let guard = TAIL_CACHE.lock().unwrap();
        let cache = &guard.0;
        let have: HashMap<String, Vec<f32>> = texts
            .iter()
            .filter_map(|t| cache.get(t).map(|v| (t.clone(), v.clone())))
            .collect();
        let missing = texts
            .iter()
            .filter(|t| !have.contains_key(*t))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        (have, missing)
    };
    let (mut have, missing) = cached(texts);
    if !missing.is_empty() {
        let _turn = TAIL_EMBEDDING.lock().await;
        // The search ahead may have just embedded them.
        let (now, missing) = cached(texts);
        have = now;
        let fresh = hot::for_search(store, scope, missing).await?;
        let mut guard = TAIL_CACHE.lock().unwrap();
        let (cache, bytes) = &mut *guard;
        let adding: usize = fresh.iter().map(|(t, v)| vector_bytes(t, v)).sum();
        if cache.len() + fresh.len() > TAIL_CACHE_MAX || *bytes + adding > tail_cache_bytes() {
            cache.clear();
            *bytes = 0;
        }
        for (t, v) in &fresh {
            if let Some(old) = cache.insert(t.clone(), v.clone()) {
                *bytes = bytes.saturating_sub(vector_bytes(t, &old));
            }
            *bytes += vector_bytes(t, v);
        }
        have.extend(fresh);
    }
    Ok(texts.iter().map(|t| have[t].clone()).collect())
}

/// Embeddings of recent search texts, so the next page of a search, or the same question asked again,
/// doesn't embed it again. Keyed by the text as [`query_key`] spells it; one embedder (provider and model) serves a
/// process, so the text alone names a vector. Cleared when it passes QUERY_CACHE_MAX texts.
static QUERY_CACHE: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Vec<f32>>>> =
    std::sync::LazyLock::new(Default::default);
const QUERY_CACHE_MAX: usize = 1024;

/// Search texts being embedded now: a search's facts and its source text are searched at once, and both
/// embed the query, which is computed once. A failure is shared too: those waiting with it don't each try again
/// in turn, each waiting out the embedder's timeout.
#[allow(clippy::type_complexity)]
static EMBEDDING: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, Arc<tokio::sync::OnceCell<Result<Vec<f32>, (String, bool)>>>>>,
> = std::sync::LazyLock::new(Default::default);

/// A search text as the query cache knows it: trimmed, its runs of white space one space. Texts that differ only
/// there embed alike, so one asked again with another spacing (a pasted line, a trailing newline) is found.
fn query_key(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The unit-length embedding of one text (a search's), from the cache of recent ones when it is there.
pub async fn embed_text(text: &str) -> Result<Vec<f32>> {
    let key = query_key(text);
    let text = key.as_str();
    if let Some(v) = QUERY_CACHE.lock().unwrap().get(text) {
        return Ok(v.clone());
    }
    let cell = EMBEDDING
        .lock()
        .unwrap()
        .entry(text.to_string())
        .or_default()
        .clone();
    let v = cell
        .get_or_init(|| async {
            // As the model embeds a query (Qwen3's with its task line); the cache keeps it by the text as asked.
            let v = embed(vec![embed::provider().query_text(text).into_owned()])
                .await
                .map_err(|e| (format!("{e:#}"), e.is::<embed::Unavailable>()))?
                .remove(0);
            let mut cache = QUERY_CACHE.lock().unwrap();
            if cache.len() >= QUERY_CACHE_MAX {
                cache.clear();
            }
            cache.insert(text.to_string(), v.clone());
            Ok(v)
        })
        .await
        .clone()
        .map_err(|(e, unavailable)| match unavailable {
            true => embed::Unavailable(e).into(),
            false => anyhow::Error::msg(e),
        });
    // Done (or failed, and the next search tries again): it is in the cache now.
    EMBEDDING.lock().unwrap().remove(text);
    v
}

/// How long one try at embedding a search's query through an API may take: `AMPUP_MEMORY_EMBED_QUERY_TIMEOUT_MS`
/// (default 1,500), two tries at most ([`embed::quick`]). It is also how long a search waits, twice over, for the
/// unindexed tail's vectors ([`embed_tail_for_search`]).
fn query_embed_try() -> std::time::Duration {
    std::time::Duration::from_millis(crate::settings::EMBED_QUERY_TIMEOUT_MS.get())
}

/// When a search last ranked by keyword alone for want of vectors, to say so once a [`embed::LOAD_REST`].
static KEYWORD_ONLY: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// When and why the embedder last failed a search ([`keyword_only`]); cleared when a search's query embeds again.
#[allow(clippy::type_complexity)]
static UNEMBEDDED_WHY: std::sync::Mutex<Option<(std::time::Instant, String)>> =
    std::sync::Mutex::new(None);

/// The embedder's [`embed::Readiness`] for `/doctor`: the local model's, or for an API, whether the last search's
/// embedding failed (an API that doesn't answer, refuses the key, or is rate limited) and why.
pub fn embeddings() -> embed::Readiness {
    let r = embed::readiness();
    if !r.ok {
        return r;
    }
    match &*UNEMBEDDED_WHY.lock().unwrap() {
        Some((at, why)) => embed::Readiness {
            ok: false,
            keyword_only: true,
            why: Some(format!("{why} ({} s ago)", at.elapsed().as_secs())),
        },
        None => r,
    }
}

/// Whether a search for `query` just ranked by keyword alone: the embedder is failing ([`keyword_only`]) and the
/// query has no embedding ([`embed_query`] keeps every one it makes in the query cache). Said beside the answer, so
/// its reader knows the ranking missed what means the same in other words.
pub fn ranked_by_keyword(query: &str) -> bool {
    let (_, query) = when::request_date(query);
    let key = query_key(query);
    !key.is_empty()
        && UNEMBEDDED_WHY.lock().unwrap().is_some()
        && !QUERY_CACHE.lock().unwrap().contains_key(&key)
}

/// What a search's answer says of how it was ranked (`ranking`), where that isn't by words and meaning both: `keyword`
/// without the query's embedding, `partly_keyword` where some text it searched had none
/// ([`passages::Found::by_words`]).
pub fn ranking(query: &str, by_words: bool) -> Option<&'static str> {
    match (ranked_by_keyword(query), by_words) {
        (true, _) => Some("keyword"),
        (_, true) => Some("partly_keyword"),
        _ => None,
    }
}

/// Something a search left out, as its answer's `partial` names it: which part, and why. Never a scope's name or an
/// error's text, which its reader may not be allowed to see.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LeftOut {
    pub part: &'static str,
    pub reason: &'static str,
}

/// New texts still being indexed, more than a search may read in its time or memory ([`passages::Found::left_out`]).
pub const NEW_TEXT_LEFT_OUT: LeftOut = LeftOut {
    part: "new_passages",
    reason: "too many",
};
/// Another scope the caller reads, whose search failed.
pub const SCOPE_FAILED: LeftOut = LeftOut {
    part: "another_scope",
    reason: "failed",
};
/// The search of source text.
pub const PASSAGES_FAILED: LeftOut = LeftOut {
    part: "passages",
    reason: "failed",
};

impl LeftOut {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({"part": self.part, "reason": self.reason})
    }
}

/// A search's embedder failed (the local model not fetched yet, and no network to fetch it): it ranks by keyword
/// alone instead of failing, and the first in a while says why.
pub fn keyword_only(e: &anyhow::Error) {
    *UNEMBEDDED_WHY.lock().unwrap() = Some((std::time::Instant::now(), format!("{e:#}")));
    let mut at = KEYWORD_ONLY.lock().unwrap();
    if at.is_none_or(|t| t.elapsed() >= embed::LOAD_REST) {
        *at = Some(std::time::Instant::now());
        eprintln!("search: ranking by keyword alone: no embeddings ({e:#})");
    }
}

/// Whether the local model is still to be fetched ([`embed::fetch_pending`]): if so, the fetch is started on a task
/// of its own (one at a time; a failed one is tried again by the next search, after [`embed::LOAD_REST`]) and the
/// caller goes on without vectors. A search on a fresh install, and a standalone server's warm-up, waited on the
/// whole download: a minute, while the agent that asked gave up after 30 s.
fn model_coming() -> bool {
    static FETCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !embed::fetch_pending() {
        return false;
    }
    if !FETCHING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        crate::log_org::spawn(async {
            let t = std::time::Instant::now();
            match embed::embed(vec!["warm up".into()]).await {
                Ok(_) => {
                    // What `/doctor` said of the searches that went without it no longer holds.
                    *UNEMBEDDED_WHY.lock().unwrap() = None;
                    eprintln!(
                        "embeddings: local model fetched and loaded in {} ms: searches rank by meaning again",
                        t.elapsed().as_millis()
                    )
                }
                Err(e) => eprintln!("embeddings: fetching the local model failed: {e:#}"),
            }
            FETCHING.store(false, std::sync::atomic::Ordering::Release);
        });
    }
    true
}

/// [`embed_text`] for a search, given about three seconds through an API ([`query_embed_try`]), or None where the
/// embedder fails or doesn't answer in that time ([`keyword_only`]): the search ranks by keyword alone rather than
/// wait on it (an API's request had no deadline, and five tries over 15 s of backoff).
///
/// Once an API has failed to embed a query in time ([`embed::Unavailable`]: no answer, rate limited, its own
/// failure), the next [`QUERY_EMBED_REST`] of searches don't try again (one search makes several, one after
/// another, and each would wait out the embedder again): they use a cached query's vector, or rank by keyword
/// alone. A query the API refuses fails alone.
pub async fn embed_query(text: &str) -> Option<Vec<f32>> {
    if model_coming() {
        keyword_only(&anyhow::anyhow!(
            "the local embedding model is being fetched into {}",
            embed::model_dir().display()
        ));
        return None;
    }
    if QUERY_EMBED_FAILED
        .lock()
        .unwrap()
        .is_some_and(|t| t.elapsed() < QUERY_EMBED_REST)
    {
        return QUERY_CACHE.lock().unwrap().get(&query_key(text)).cloned();
    }
    let per_try = query_embed_try();
    let unavailable = || *QUERY_EMBED_FAILED.lock().unwrap() = Some(std::time::Instant::now());
    let quick = embed::quick(per_try, embed_text(text));
    let r = match embed::provider() {
        embed::Provider::Local { .. } => quick.await,
        // The same text being embedded already, for something that isn't a search (without the deadlines
        // [`embed::quick`] sets): no longer than this search's own tries.
        _ => {
            match tokio::time::timeout(per_try * embed::QUICK_ATTEMPTS + JOINED_SLACK, quick).await
            {
                Ok(r) => r,
                Err(_) => Err(embed::Unavailable(format!(
                    "embeddings: no reply in {} ms",
                    (per_try * embed::QUICK_ATTEMPTS + JOINED_SLACK).as_millis()
                ))
                .into()),
            }
        }
    };
    match r {
        Ok(v) => {
            *UNEMBEDDED_WHY.lock().unwrap() = None;
            Some(v)
        }
        Err(e) => {
            if e.is::<embed::Unavailable>() {
                unavailable();
            }
            keyword_only(&e);
            None
        }
    }
}

/// Starts embedding a search's query (as the fact and passage searches will: without a leading request date) on a
/// task of its own, for the org this one works for, while the search waits for its turn (the server's search
/// turns): an API's embedding takes none of the cores a turn guards, and took 0.3-1 s of a search that waited for
/// a turn 1-5 s. The search then finds it in the query cache, or joins it under way ([`embed_text`]). Nothing is
/// started for a query the cache holds.
pub fn embed_ahead(query: &str) {
    let (_, query) = when::request_date(query);
    let key = query_key(query);
    if key.is_empty() || QUERY_CACHE.lock().unwrap().contains_key(&key) {
        return;
    }
    crate::log_org::spawn(async move {
        embed_query(&key).await;
    });
}

/// How many fact searches ranked without a vector they would have had given longer (their query's, or the unindexed
/// tail's): a search's answer that may lack one is not kept to be answered again ([`unembedded`]).
static UNEMBEDDED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// [`UNEMBEDDED`]'s count: read before and after a search, an answer is whole when it didn't move.
pub fn unembedded() -> u64 {
    UNEMBEDDED.load(std::sync::atomic::Ordering::SeqCst)
}

fn ranked_unembedded() {
    UNEMBEDDED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// How much longer than its own tries a search waits for an embedding of its text that something else started.
const JOINED_SLACK: std::time::Duration = std::time::Duration::from_millis(200);

/// When a search's query last failed to embed ([`embed_query`]).
static QUERY_EMBED_FAILED: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);

/// How long after a query fails to embed searches rank by keyword alone without trying ([`embed_query`]).
const QUERY_EMBED_REST: std::time::Duration = std::time::Duration::from_secs(10);

/// [`embed_tail`], or None where the embedder fails ([`keyword_only`]): the tail is matched by its words.
pub async fn embed_tail_or_none(
    store: &Store,
    scope: &Scope,
    texts: &[String],
) -> Option<Vec<Vec<f32>>> {
    if !texts.is_empty() && model_coming() {
        return None;
    }
    embed_tail(store, scope, texts)
        .await
        .map_err(|e| keyword_only(&e))
        .ok()
}

/// [`embed_tail_or_none`] for a search, which waits for it as long as for its query's two tries: the embedding runs
/// on its own task, so one that takes longer is matched by its words now and still fills the tail cache for the
/// next search.
pub async fn embed_tail_for_search(
    store: &Store,
    scope: &Scope,
    texts: &[String],
) -> Option<Vec<Vec<f32>>> {
    let wait = query_embed_try() * 2;
    let (store, scope, texts) = (store.clone(), scope.clone(), texts.to_vec());
    let n = texts.len();
    let job =
        crate::log_org::spawn(async move { embed_tail_or_none(&store, &scope, &texts).await });
    match tokio::time::timeout(wait, job).await {
        Ok(v) => v.ok().flatten(),
        Err(_) => {
            static SAID: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
            let mut at = SAID.lock().unwrap();
            if at.is_none_or(|t| t.elapsed() >= embed::LOAD_REST) {
                *at = Some(std::time::Instant::now());
                eprintln!(
                    "search: {n} unindexed texts weren't embedded in {} ms: matched by their words this time (their \
                     embedding goes on, for the next search)",
                    wait.as_millis()
                );
            }
            None
        }
    }
}

/// Unit-length embeddings of `texts`, from the process's provider (`crate::search::embed`).
pub async fn embed(texts: Vec<String>) -> Result<Vec<Vec<f32>>> {
    crate::search::embed::embed(texts).await
}

pub fn vec_field() -> Field {
    Field::new(
        "vec",
        DataType::FixedSizeList(
            Arc::new(Field::new("item", DataType::Float32, true)),
            dims(),
        ),
        false,
    )
}
/// Separates the parts of a key column; not expected inside entity, predicate or value.
const SEP: char = '\u{1f}';

/// A fact key, as stored in the `ekey` / `vkey` columns.
#[derive(Clone, Copy)]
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
    pub(crate) fn text(&self) -> String {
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

/// Default index location: `AMPUP_MEMORY_INDEX_URI` (a local path, `gs://…` or `s3://…`), else
/// `~/.cache/memstore/index`. A store can override it (see `Store::with_index_base`).
pub fn default_index_base() -> String {
    crate::settings::INDEX_URI.given().unwrap_or_else(|| {
        format!(
            "{}/.cache/memstore/index",
            std::env::var("HOME").unwrap_or_else(|_| ".".into())
        )
    })
}

/// The facts index's directory name under the scope's index location.
pub fn dir_name() -> String {
    // v8: open/closed parts with the fact's quote, embedding, typed columns (filterable), unit,
    // citation, time basis and tags, plus a files marker. v9: a keyword index per field (value, subject,
    // quote, predicate; see FTS_FIELDS) instead of one over the joined text. v10: the fact's date as a
    // keyword field too (`2023-03-21 march 2023`). Older layouts are ignored (the
    // next `update` rebuilds the index from the facts table).
    // The default local model keeps the original path, so existing indexes stay valid; any other
    // embedding provider or model gets its own (see `crate::search::embed`).
    format!("{LAYOUT}{}", crate::search::embed::provider().layout_tag())
}

const LAYOUT: &str = "v10";

fn base_uri(base: &str, scope: &Scope) -> String {
    format!(
        "{}/{}/{}",
        base.trim_end_matches('/'),
        scope.namespace(),
        dir_name()
    )
}

/// Where the scope's facts index lives in the store's index location.
pub fn dir_uri(store: &Store, scope: &Scope) -> String {
    base_uri(store.index_base(), scope)
}

/// What an index is built with: its layout, embedding model, chunking (passages) and keyword (BM25)
/// settings. Each configuration has a directory of its own under the scope's index location
/// ([`IndexConfig::dir`]), so a change builds a second index beside the first and never edits it; the
/// first stays readable, by a store configured as it was, until it is dropped (`memstore index drop`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexConfig {
    /// `facts` or `passages`.
    pub kind: String,
    pub layout: String,
    /// The embedding provider and model, with its width.
    pub embedding: String,
    pub dims: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_overlap: Option<usize>,
    /// The keyword index's tokenizer settings (Lance's inverted index, BM25-ranked), as JSON.
    pub bm25: String,
    /// The directory it lives in.
    pub dir: String,
}

/// The keyword index's settings, as JSON.
pub fn bm25_settings() -> String {
    serde_json::to_string(&fts_params(true)).unwrap_or_default()
}

/// How a fact field's keyword index tokenizes: lower case, stemmed, ASCII-folded, and stop words kept; positions in the
/// value and quote, which no query reads: an index without them would be another layout. Every field tokenizes alike,
/// as a combined-fields (BM25F) query needs.
fn fts_params(positions: bool) -> InvertedIndexParams {
    InvertedIndexParams::default()
        .remove_stop_words(false)
        .with_position(positions)
}

/// Text as the keyword index reads it: a number's thousands separators dropped (`2,106` is `2106`), so the
/// query and the fact spell it alike.
pub fn normalize_text(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let digit = |i: usize| c.get(i).is_some_and(char::is_ascii_digit);
    let mut out = String::with_capacity(s.len());
    for (i, ch) in c.iter().enumerate() {
        // `1,234` and `12,345,678`: a comma after a digit with exactly three digits after it.
        if *ch == ',' && i > 0 && digit(i - 1) && (1..=3).all(|j| digit(i + j)) && !digit(i + 4) {
            continue;
        }
        out.push(*ch);
    }
    out
}

/// A fact's date as words, for keyword search: `2023-03-21 march 2023`. Empty when it has none.
fn date_text(valid_from: i64) -> String {
    match chrono::DateTime::from_timestamp_micros(valid_from).filter(|_| valid_from > 0) {
        Some(d) => format!(
            "{} {} {}",
            d.format("%Y-%m-%d"),
            d.format("%B").to_string().to_lowercase(),
            d.format("%Y")
        ),
        None => String::new(),
    }
}

/// A fact's subject as words: its entity id with the type prefix and `_` read as spaces
/// (`project:helio_start` is `project helio start`).
fn subject_text(entity: &str) -> String {
    normalize_text(&entity.replace([':', '_'], " "))
}

/// What the facts index is built with.
pub fn config() -> IndexConfig {
    IndexConfig {
        kind: "facts".into(),
        layout: LAYOUT.into(),
        embedding: crate::search::embed::provider().describe(),
        dims: dims(),
        chunk_bytes: None,
        chunk_overlap: None,
        bm25: bm25_settings(),
        dir: dir_name(),
    }
}

/// One update of an index, as its manifest (`manifest.lance` in the index's directory) records it: the
/// ledger heads it covers, each part's dataset version after it, and the configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    /// When it was recorded (µs since the epoch).
    pub at: i64,
    /// Per branch, the heads read before the update read the table's files: every commit reachable from
    /// them has its rows in the index. (Rows of commits still in flight then may be there too; reads show
    /// only committed rows a reader's branch or snapshot reaches.)
    pub heads: BTreeMap<String, Vec<String>>,
    pub versions: BTreeMap<String, u64>,
    pub config: IndexConfig,
}

/// The index versions a pinned read uses (a workspace snapshot's), per kind of index: the update it was
/// taken with, or none when the snapshot had no index of that kind covering at most its commits, so every
/// row comes from the tables.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexPin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<Coverage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passages: Option<Coverage>,
}

fn manifest_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![Field::new("row", DataType::Utf8, false)]))
}

/// Every update recorded in the manifest of the index in `dir`, oldest first; none without a manifest.
pub async fn coverage(dir: &str) -> Result<Vec<Coverage>> {
    let ds = match crate::search::open_ds(&format!("{dir}/manifest.lance")).await {
        Ok(d) => d,
        Err(lance::Error::DatasetNotFound { .. }) => return Ok(vec![]),
        Err(e) => return Err(e).context("open index manifest"),
    };
    let batches: Vec<RecordBatch> = ds.scan().try_into_stream().await?.try_collect().await?;
    let mut out: Vec<Coverage> = vec![];
    for b in &batches {
        for row in crate::strings(b, "row") {
            out.push(serde_json::from_str(&row)?);
        }
    }
    out.sort_by_key(|c| c.at);
    Ok(out)
}

/// Record an update in the manifest of the index in `dir`, unless the newest record already says the same.
pub async fn record_coverage(
    dir: &str,
    heads: BTreeMap<String, Vec<String>>,
    versions: BTreeMap<String, u64>,
    config: IndexConfig,
) -> Result<()> {
    // An index of nothing, of a scope with no commits yet: nothing to record (and no directory to make).
    if heads.is_empty() && versions.is_empty() {
        return Ok(());
    }
    tidy_manifest(&format!("{dir}/manifest.lance")).await;
    if coverage(dir)
        .await?
        .last()
        .is_some_and(|c| c.heads == heads && c.versions == versions && c.config == config)
    {
        return Ok(());
    }
    let c = Coverage {
        at: crate::now_micros(),
        heads,
        versions,
        config,
    };
    let row = RecordBatch::try_new(
        manifest_schema(),
        vec![Arc::new(StringArray::from(vec![serde_json::to_string(
            &c,
        )?]))],
    )?;
    let uri = format!("{dir}/manifest.lance");
    let reader = RecordBatchIterator::new([Ok(row)], manifest_schema());
    match crate::search::open_ds(&uri).await {
        Ok(mut d) => d.append(reader, None).await?,
        Err(lance::Error::DatasetNotFound { .. }) => {
            let params = WriteParams {
                mode: WriteMode::Create,
                session: Some(session()),
                store_params: Some(whole::params()),
                ..Default::default()
            };
            Dataset::write(reader, uri.as_str(), Some(params)).await?;
        }
        Err(e) => return Err(e).context("open index manifest"),
    }
    Ok(())
}

/// Files of an index manifest past which they are written again as one ([`tidy_manifest`]).
const MANIFEST_FILES: usize = 32;

/// Joins the files of the index manifest at `uri` once there are more than [`MANIFEST_FILES`], every record kept.
/// Each update appends its record as a file of its own, and every round reads them all ([`coverage`]): an org's three
/// indexes had come to 11,856 files, each a request to object storage, every five minutes with nothing to index.
/// A server that sees the manifest's version move looks at the parts' own before it opens anything ([`recheck`]). A
/// failure is logged and left for the next update: the records can still be read.
async fn tidy_manifest(uri: &str) {
    let tidied = async {
        let mut ds = match open_ds(uri).await {
            Ok(d) => d,
            Err(lance::Error::DatasetNotFound { .. }) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        drop_log_versions(&ds).await;
        let files = ds.fragments().len();
        if files <= MANIFEST_FILES {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let options = lance::dataset::optimize::CompactionOptions {
            num_threads: Some(1),
            ..Default::default()
        };
        lance::dataset::optimize::compact_files(&mut ds, options, None).await?;
        eprintln!(
            "memstore: joined the {files} files of {uri} into {} in {} ms",
            ds.fragments().len(),
            started.elapsed().as_millis()
        );
        anyhow::Ok(())
    };
    if let Err(e) = tidied.await {
        eprintln!("memstore: the files of {uri} not joined: {e:#}");
    }
}

/// Joins the files of an index's marks (`files.lance`, at `uri`) once there are more than [`MAX_FRAGMENTS`], every mark
/// kept. Each update adds a file of them, and they are read whole at every update and by each server that opens the
/// index, a request or more a file. Called before an update adds its own, by the holder of the scope's index turn. Not
/// joined is only logged: the next update tries again.
pub(crate) async fn join_marks(store: &Store, scope: &Scope, uri: &str) -> Result<()> {
    let ds = match open_ds(uri).await {
        Ok(d) if d.fragments().len() > MAX_FRAGMENTS => d,
        Ok(_) | Err(lance::Error::DatasetNotFound { .. }) => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("open {uri}")),
    };
    dropping::may_write(store, scope).await?;
    let (files, started) = (ds.fragments().len(), std::time::Instant::now());
    let joined = async {
        // The joined file is in no version before it, which is one way a server tells that the index it holds wasn't
        // deleted ([`deleted_since`]): the id first, which tells it from then on.
        let mut ds = identified(ds).await?;
        let options = lance::dataset::optimize::CompactionOptions {
            num_threads: Some(1),
            ..Default::default()
        };
        lance::dataset::optimize::compact_files(&mut ds, options, None).await?;
        anyhow::Ok(ds.fragments().len())
    };
    match joined.await {
        Ok(now) => eprintln!(
            "memstore: joined the {files} files of {uri} into {now} in {} ms",
            started.elapsed().as_millis()
        ),
        Err(e) => eprintln!("memstore: the files of {uri} not joined: {e:#}"),
    }
    Ok(())
}

/// Deletes the versions of an index's manifest or progress record (`staged.lance`) made more than
/// [`keep_versions_secs`] ago, and the files only they used, at most once in that time per dataset. Every update leaves
/// one or two behind, which nothing reads again. Called before the write that replaces the newest version, which is
/// always kept: a reader part way through it still finds its files.
async fn drop_log_versions(ds: &Dataset) {
    let keep = keep_versions_secs();
    if !look_at_versions(ds.uri(), keep) {
        return;
    }
    let policy = lance::dataset::cleanup::CleanupPolicy {
        before_timestamp: Some(chrono::Utc::now() - chrono::Duration::seconds(keep as i64)),
        error_if_tagged_old_versions: false,
        ..Default::default()
    };
    match ds.cleanup_with_policy(policy).await {
        Ok(s) if s.old_versions > 0 => eprintln!(
            "memstore: dropped {} old versions of {} ({} MB)",
            s.old_versions,
            ds.uri(),
            s.bytes_removed >> 20
        ),
        Ok(_) => {}
        Err(e) => eprintln!("memstore: old versions of {} not dropped: {e:#}", ds.uri()),
    }
}

/// The newest update in `records` that covers nothing a snapshot doesn't reach: every head it records is in
/// `reach`, the commits reachable from the snapshot's heads.
pub fn newest_within(records: &[Coverage], reach: &HashSet<String>) -> Option<Coverage> {
    records
        .iter()
        .rev()
        .find(|c| c.heads.values().flatten().all(|h| reach.contains(h)))
        .cloned()
}

/// Keep the dataset versions `c` names from being cleaned up, by tagging each with `tag` (a snapshot id).
pub async fn tag_versions(dir: &str, c: &Coverage, tag: &str) -> Result<()> {
    for (part, v) in &c.versions {
        let ds = crate::search::open_ds(&format!("{dir}/{part}.lance")).await?;
        if let Err(e) = ds.tags().create(tag, *v).await
            && !e.to_string().contains("already exists")
        {
            return Err(e).with_context(|| format!("tag {dir}/{part}.lance version {v}"));
        }
    }
    Ok(())
}

/// A part of an index as a pinned read sees it: the dataset at the version `c` names, opened at that version (one
/// manifest read, where opening the newest and checking out this one took two: on production a pinned passage index
/// took 0.8-1.1 s to open, its three parts one after another).
pub async fn checkout(dir: &str, c: &Coverage, part: &str) -> Result<Option<Dataset>> {
    let Some(v) = c.versions.get(part) else {
        return Ok(None);
    };
    let ds = open_ds_at(&format!("{dir}/{part}.lance"), Some(*v))
        .await
        .with_context(|| {
            format!("open {dir}/{part}.lance at version {v} (gone, or no such version)")
        })?;
    Ok(Some(ds))
}

/// Refuse a pinned index built with another configuration than this store reads with (another embedding
/// model's vectors can't be searched with this one's).
pub fn check_config(c: &Coverage, now: &IndexConfig) -> Result<()> {
    anyhow::ensure!(
        c.config.dir == now.dir,
        "the snapshot's {} index was built as {} and this server reads {}: serve it with that configuration",
        now.kind,
        c.config.dir,
        now.dir
    );
    Ok(())
}

/// A scope's index is two Lance datasets of fact rows, split by whether the row's validity
/// window is still open, plus `files`, the list of data-file keys fully indexed. "Current"
/// queries search only `open`, so a hub entity's hundreds of superseded versions (in `closed`)
/// can neither crowd out its current fact nor force a full-table prefilter. Beside them, an
/// update in progress records how far it got (`staged`, see [`Progress`]); reads never look at it.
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
        // Where the fact comes from and how its time is known.
        Field::new("unit", DataType::Utf8, true),
        Field::new("cite", DataType::Utf8, true),
        Field::new("time_basis", DataType::Utf8, true),
        Field::new("tags", DataType::Utf8, true),
        // The keyword-searched fields (FTS_FIELDS).
        s("t_value"),
        s("t_subject"),
        s("t_quote"),
        s("t_pred"),
        s("t_date"),
    ]))
}

pub fn files_schema() -> Arc<Schema> {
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

/// A fact's keyword fields' texts, in [`FTS_FIELDS`] order: what the index holds in `t_value`, `t_subject`,
/// `t_quote`, `t_pred` and `t_date`, and what a row held in memory is scored by ([`bm25f`]).
fn fts_texts(
    entity: &str,
    predicate: &str,
    value: &str,
    quote: Option<&str>,
    valid_from: i64,
) -> [String; 5] {
    [
        normalize_text(value),
        subject_text(entity),
        normalize_text(quote.unwrap_or_default()),
        predicate.replace('_', " "),
        date_text(valid_from),
    ]
}

/// Facts table rows of one Iceberg data file, as Lance rows, and how many of their texts had a vector to reuse.
/// `reuse` holds vectors already computed for fact texts; only other texts are embedded (or found in the
/// embedding cache, `embed_cache`).
async fn to_lance(
    store: &Store,
    scope: &Scope,
    data_file: &str,
    b: &RecordBatch,
    reuse: &Reuse,
) -> Result<(RecordBatch, usize)> {
    let col = |n: &str| crate::strings(b, n);
    let (ent, pred, val) = (col("entity"), col("predicate"), col("value"));
    let n = b.num_rows();
    let text: Vec<String> = (0..n)
        .map(|i| fact_text(&ent[i], &pred[i], &val[i]))
        .collect();
    let (quote, valid_from) = (
        crate::optional_strings(b, "quote"),
        crate::timestamps(b, "valid_from"),
    );
    // Per keyword field (FTS_FIELDS), its text in each row.
    let mut fields: [Vec<String>; 5] = Default::default();
    for i in 0..n {
        let texts = fts_texts(
            &ent[i],
            &pred[i],
            &val[i],
            quote[i].as_deref(),
            valid_from[i].unwrap_or(0),
        );
        for (field, text) in fields.iter_mut().zip(texts) {
            field.push(text);
        }
    }
    let [t_value, t_subject, t_quote, t_pred, t_date] = fields;
    let ekey: Vec<String> = (0..n)
        .map(|i| Key::Entity(&ent[i], &pred[i]).text())
        .collect();
    let vkey: Vec<String> = (0..n)
        .map(|i| Key::Value(&pred[i], &val[i]).text())
        .collect();
    let known = reuse.vectors(&text).await;
    let missing: Vec<String> = text
        .iter()
        .filter(|t| !known.contains_key(*t))
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let fresh = hot::for_index(store, scope, missing.clone()).await?;
    let vecs: Vec<Vec<f32>> = text
        .iter()
        .map(|t| known.get(t).or_else(|| fresh.get(t)).unwrap().clone())
        .collect();
    let vec: ArrayRef = Arc::new(FixedSizeListArray::try_new(
        Arc::new(Field::new("item", DataType::Float32, true)),
        dims(),
        Arc::new(Float32Array::from(vecs.concat())),
        None,
    )?);
    let ts = |n: &str| -> ArrayRef { Arc::new(Int64Array::from(crate::timestamps(b, n))) };
    let st = |v: Vec<String>| -> ArrayRef { Arc::new(StringArray::from(v)) };
    let batch = RecordBatch::try_new(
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
            Arc::new(StringArray::from(crate::optional_strings(b, "unit"))),
            Arc::new(StringArray::from(crate::optional_strings(b, "cite"))),
            Arc::new(StringArray::from(crate::optional_strings(b, "time_basis"))),
            Arc::new(StringArray::from(crate::optional_strings(b, "tags"))),
            st(t_value),
            st(t_subject),
            st(t_quote),
            st(t_pred),
            st(t_date),
        ],
    )?;
    Ok((batch, known.len()))
}

async fn open_part(base: &str, scope: &Scope, part: Part) -> Result<Option<Dataset>> {
    crate::cell::check_namespace(&scope.namespace())?;
    match crate::search::open_ds(&part.uri(base, scope)).await {
        Ok(d) => Ok(Some(d)),
        Err(lance::Error::DatasetNotFound { .. }) => Ok(None),
        Err(e) => Err(e).context("open search index"),
    }
}

/// The index's datasets and the file keys it fully holds. The handles live for the whole
/// process so their sessions keep index caches; after the staleness window the latest versions of
/// `files` and of the index manifest are checked, and everything is re-opened when an `update` wrote
/// or a tidy rewrote the parts (see [`recheck`]).
struct OpenIndex {
    checked: std::time::Instant,
    /// When these handles were opened (`checked` moves on each re-check that finds them current).
    loaded: std::time::Instant,
    /// `files`, the part written last: what an update wrote, or whether the index was built again, shows in it.
    files: Option<Dataset>,
    /// The version of the index manifest (`manifest.lance`) when the handles were last found current.
    manifest_version: Option<Written>,
    open: Option<Dataset>,
    closed: Option<Dataset>,
    held: Arc<HashSet<String>>,
    /// Hashes of the (entity, predicate) keys with more than one row in `open` and `closed` (see
    /// [`OpenIndex::multi_keys`]), read on first use.
    multi: Arc<tokio::sync::OnceCell<Arc<HashSet<u64>>>>,
}

static OPEN: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Arc<OpenIndex>>>> =
    std::sync::LazyLock::new(Default::default);

impl OpenIndex {
    /// No index: every row is read from the table.
    fn none() -> Self {
        OpenIndex {
            checked: std::time::Instant::now(),
            loaded: std::time::Instant::now(),
            files: None,
            manifest_version: None,
            open: None,
            closed: None,
            held: Arc::default(),
            multi: Arc::default(),
        }
    }

    /// Of the table's `current` files, those whose index rows a read uses: the ones `files` marks. Rows of
    /// a file an update has written but not marked yet (it was interrupted, or is still running) aren't
    /// served; the file is read directly, with the rest of the tail.
    fn trusted(&self, mut current: HashSet<String>) -> HashSet<String> {
        current.retain(|k| self.held.contains(k));
        current
    }

    /// Hashes of the keys (`ekey`) with more than one row in the index: of the keys it holds, the only ones
    /// a newer version can supersede. A key with one row and none unindexed has one version. Read once per
    /// index version; a hash collision only marks a key that has one row as having more.
    async fn multi_keys(&self) -> Result<Arc<HashSet<u64>>> {
        let keys = self
            .multi
            .get_or_try_init(|| async {
                let (mut seen, mut multi) = (HashSet::new(), HashSet::new());
                for ds in [&self.open, &self.closed].into_iter().flatten() {
                    let batches: Vec<RecordBatch> = ds
                        .scan()
                        .project(&["ekey"])?
                        .try_into_stream()
                        .await?
                        .try_collect()
                        .await?;
                    for b in &batches {
                        let a = b.column(0).as_string::<i32>();
                        for i in 0..a.len() {
                            let h = key_hash(a.value(i));
                            if !seen.insert(h) {
                                multi.insert(h);
                            }
                        }
                    }
                }
                anyhow::Ok(Arc::new(multi))
            })
            .await?;
        Ok(keys.clone())
    }
}

fn key_hash(ekey: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ekey.hash(&mut h);
    h.finish()
}

/// The dataset version of each part of the scope's facts index that reads use now; empty without an index.
pub async fn current_versions(store: &Store, scope: &Scope) -> Result<BTreeMap<String, u64>> {
    let o = open_cached(store, scope).await?;
    let mut out = BTreeMap::new();
    for (name, d) in [
        ("files", &o.files),
        ("open", &o.open),
        ("closed", &o.closed),
    ] {
        if let Some(d) = d {
            out.insert(name.to_string(), d.version().version);
        }
    }
    Ok(out)
}

/// The index a read uses: the current one, or for a pinned read the versions its snapshot recorded (or
/// none, when it recorded none).
async fn index_for(store: &Store, scope: &Scope, pin: Option<&IndexPin>) -> Result<Arc<OpenIndex>> {
    let Some(pin) = pin else {
        return open_cached(store, scope).await;
    };
    let Some(c) = &pin.facts else {
        return Ok(Arc::new(OpenIndex::none()));
    };
    check_config(c, &config())?;
    let dir = base_uri(store.index_base(), scope);
    // Pinned versions never change: opened once per process.
    let key = format!("{dir}/@{}", serde_json::to_string(&c.versions)?);
    if let Some(o) = OPEN.lock().unwrap().get(&key).cloned() {
        return Ok(o);
    }
    let _t = Stage::IndexOpen.start();
    let files = checkout(&dir, c, "files").await?;
    let held = match &files {
        Some(f) => covered(f).await?,
        None => HashSet::new(),
    };
    let o = Arc::new(OpenIndex {
        checked: std::time::Instant::now(),
        loaded: std::time::Instant::now(),
        files,
        manifest_version: None,
        open: checkout(&dir, c, "open").await?,
        closed: checkout(&dir, c, "closed").await?,
        held: Arc::new(held),
        multi: Arc::default(),
    });
    OPEN.lock().unwrap().insert(key, o.clone());
    Ok(o)
}

/// `vectors`: also load the parts' vector partitions that `before` (the version reads use now) doesn't have
/// ([`warm_vectors`]), only in a background re-check, while reads still use `before`; a reader waiting for the open
/// leaves them to its own search.
async fn load_index(
    base: &str,
    scope: &Scope,
    vectors: bool,
    before: Option<&OpenIndex>,
) -> Result<OpenIndex> {
    // Read before the parts: a record that lands after them is seen as a change at the next check.
    let manifest_version = manifest_version(&base_uri(base, scope)).await?;
    let (open, closed, files) = tokio::try_join!(
        open_part(base, scope, Part::Open),
        open_part(base, scope, Part::Closed),
        open_part(base, scope, Part::Files)
    )?;
    let held = match &files {
        Some(f) => covered(f).await?,
        None => HashSet::new(),
    };
    // `files` is written last, so without it the first build is still under way: `open` may exist with
    // no full-text index yet. Nothing is trusted from the parts until it lands; the facts are read directly.
    let (open, closed) = match &files {
        Some(_) => (open, closed),
        None => (None, None),
    };
    let t0 = std::time::Instant::now();
    let parts = [
        (&open, before.and_then(|b| b.open.as_ref())),
        (&closed, before.and_then(|b| b.closed.as_ref())),
    ];
    futures::future::join_all(
        parts
            .into_iter()
            .filter_map(|(ds, was)| Some((ds.as_ref()?, was)))
            .map(|(ds, was)| async move {
                tokio::join!(warm_keywords(ds), async {
                    if vectors {
                        warm_vectors(ds, was).await
                    }
                })
            }),
    )
    .await;
    if t0.elapsed() > std::time::Duration::from_secs(1) {
        eprintln!(
            "memstore: indexes of {} loaded in {} ms before reads use them",
            scope.namespace(),
            t0.elapsed().as_millis()
        );
    }
    Ok(OpenIndex {
        checked: std::time::Instant::now(),
        loaded: std::time::Instant::now(),
        files,
        manifest_version,
        open,
        closed,
        held: Arc::new(held),
        multi: Arc::default(),
    })
}

/// Load a part's keyword postings into the index cache, as one read of every file at once. A keyword search loads the
/// postings it needs a term, field and file at a time, so on a part an update or merge just rewrote a long query waited
/// for one object-storage round trip after another (a production deployment's facts: 10 to 30 s); loaded here, while
/// reads still use the index they have, it takes 20 to 40 ms. Parts already loaded return at once. Best effort: what
/// doesn't load is loaded by the searches that need it.
async fn warm_keywords(ds: &Dataset) {
    let names: Vec<&str> = FTS_FIELDS.iter().map(|(col, _, _)| *col).collect();
    warm_keyword_indexes(ds, &names).await;
}

/// Load the vector index partitions of a part's new version into the index cache before reads use it, as
/// [`warm_keywords`] does its postings. An update or
/// merge replaces a part's vector segments every few minutes on a busy memory, and the first searches after it read
/// the new segment's partitions from object storage one probe at a time: a vector list took 2-7 s where the keyword
/// list beside it took 40-90 ms (staging, Dec 2026). Here they are read in a few large reads while reads still use the
/// version they have (`before`), which a re-check replaces only once this is done.
///
/// Only the segments `before` doesn't have ([`new_vector_segments`]: an update's delta, a merge of deltas), since
/// those it has the searches loaded already. A full index cache doesn't stop them: it used to, and a server whose
/// cache stays full (staging's 2 GiB) then had every delta loaded by a search, while the segments a delta replaces
/// leave the cache as its version is published ([`drop_replaced`]) and make the room. New segments over more than a
/// quarter of the part's rows (a rebuild, the night's merge) still wait for room ([`warm_new_vectors`]): loaded into a
/// full cache they would evict what searches hold now. Best effort: what doesn't load is loaded by the searches that
/// need it.
pub(crate) async fn warm_vectors(ds: &Dataset, before: Option<&Dataset>) {
    let Some(new) = new_vector_segments(ds, before).await else {
        return;
    };
    if new.ids.is_empty() {
        return;
    }
    if !warm_new_vectors(index_cache_full(), new.rows, new.of) {
        eprintln!(
            "memstore: vector index of {}: {} new segments over {} of {} rows left to load on use: the index cache is full",
            ds.uri(),
            new.ids.len(),
            new.rows,
            new.of
        );
        return;
    }
    let t0 = std::time::Instant::now();
    match ds.prewarm_index_segments("vec", &new.ids).await {
        Ok(()) => eprintln!(
            "memstore: vector index of {}: {} new segments over {} of {} rows loaded in {} ms before searches use them",
            ds.uri(),
            new.ids.len(),
            new.rows,
            new.of,
            t0.elapsed().as_millis()
        ),
        Err(e) => eprintln!(
            "memstore: vector index of {} left to load on use: {e}",
            ds.uri()
        ),
    }
}

/// A part's vector index segments that the version searches used before it doesn't have ([`new_vector_segments`]).
struct NewSegments {
    ids: Vec<uuid::Uuid>,
    /// The live rows they cover.
    rows: u64,
    /// The part's live rows.
    of: u64,
}

/// The vector index segments of `ds` that `before` doesn't have (all of them without one), and the rows they cover;
/// none without a vector index or when its segments can't be listed.
async fn new_vector_segments(ds: &Dataset, before: Option<&Dataset>) -> Option<NewSegments> {
    let indices = ds.load_indices().await.ok()?;
    let had: HashSet<uuid::Uuid> = match before {
        Some(b) => b
            .load_indices()
            .await
            .map(|ix| {
                ix.iter()
                    .filter(|i| i.name == "vec")
                    .map(|i| i.uuid)
                    .collect()
            })
            .unwrap_or_default(),
        None => HashSet::new(),
    };
    let live = live_rows(ds);
    let mut new = NewSegments {
        ids: vec![],
        rows: 0,
        of: live.values().sum(),
    };
    for i in indices
        .iter()
        .filter(|i| i.name == "vec" && !had.contains(&i.uuid))
    {
        new.ids.push(i.uuid);
        new.rows += i
            .fragment_bitmap
            .as_ref()
            .map_or(0, |b| b.iter().filter_map(|f| live.get(&f)).sum::<u64>());
    }
    Some(new)
}

/// One vector query for `q` on a part, for row ids only, so its vector index is in the index cache before a search needs
/// it. A query reads every partition ([`NPROBES`]), so an index larger than the cache is left to its searches: it can't
/// be held, and each warm-up read all of it from object storage to evict it again, and what other scopes' searches held
/// with it (staging, Dec 2026: 3.7 GB through a 576 MB cache about every 5 minutes).
pub(crate) async fn probe_to_warm(ds: &Dataset, q: &Float32Array) -> Result<()> {
    if rows::nearest_flat(ds, "vec", q, 1, None).await?.is_some() {
        return Ok(());
    }
    if vectors_fit(ds) {
        let mut scan = ds.scan();
        probe(scan.nearest("vec", q, 1)?);
        rows::ids(scan).await?;
    }
    rerank::build_later(ds, "vec");
    Ok(())
}

/// Whether the index cache could hold all of a part's vector index: its live rows' codes alone, as [`vec_kind`] makes
/// them, against the cache's capacity. Says which part doesn't fit, once a process.
fn vectors_fit(ds: &Dataset) -> bool {
    static SAID: std::sync::LazyLock<std::sync::Mutex<HashSet<String>>> =
        std::sync::LazyLock::new(Default::default);
    let Some((_, capacity, _, _)) = index_cache_churn() else {
        return true;
    };
    let bits = match vec_kind() {
        VecKind::Sq => 8,
        VecKind::Rq(bits) => u64::from(bits),
    };
    let rows: u64 = live_rows(ds).values().sum();
    let bytes = rows * u64::from(dims().unsigned_abs()) * bits / 8;
    let fits = bytes <= capacity as u64;
    if !fits && SAID.lock().unwrap().insert(ds.uri().to_string()) {
        eprintln!(
            "memstore: vector index of {}: {rows} rows ({} MB) don't fit the index cache's {} MB: not loaded ahead of \
             searches",
            ds.uri(),
            bytes >> 20,
            capacity >> 20
        );
    }
    fits
}

/// Whether a new version's vector segments over `rows` of its part's `of` live rows are loaded before reads use it
/// ([`warm_vectors`]): while the index cache has room, and once it is full while they cover a quarter of the rows at
/// most, as an update's delta does.
fn warm_new_vectors(cache_full: bool, rows: u64, of: u64) -> bool {
    !cache_full || rows.saturating_mul(4) <= of
}

/// Each fragment's live rows (its rows less those deleted), by its id.
fn live_rows(ds: &Dataset) -> HashMap<u32, u64> {
    ds.fragments()
        .iter()
        .map(|f| {
            let gone = f
                .deletion_file
                .as_ref()
                .and_then(|d| d.num_deleted_rows)
                .unwrap_or(0);
            let n = f.physical_rows.unwrap_or(0).saturating_sub(gone);
            (f.id as u32, n as u64)
        })
        .collect()
}

/// [`warm_keywords`] for the keyword indexes `names` of `ds` (a passage index has one, `passages_text`).
pub(crate) async fn warm_keyword_indexes(ds: &Dataset, names: &[&str]) {
    use lance_index::traits::{FtsPrewarmMode, FtsPrewarmOptions, PrewarmOptions};
    let options =
        PrewarmOptions::Fts(FtsPrewarmOptions::new().with_mode(FtsPrewarmMode::BestEffort));
    let warmed = futures::future::join_all(
        names
            .iter()
            .map(|name| ds.prewarm_index_with_options(name, &options)),
    )
    .await;
    for (name, r) in names.iter().zip(warmed) {
        if let Err(e) = r {
            eprintln!(
                "memstore: keyword index {name} of {} left to load on use: {e}",
                ds.uri()
            );
        }
    }
}

/// The scope's current index, opened once per process. Past the store's staleness window the next read
/// still gets it at once and starts a check for a newer one in the background (one at a time per index),
/// as cached tables are refreshed: opening `files` is a few object-store round trips, which every read
/// would otherwise wait for. A reader waits only for the first open, or once the copy was last found current
/// longer ago than [`serves_held`] allows, and then for the check under way ([`recheck`] runs one at a time).
/// This process's own updates drop the copy, so it reads them at once.
async fn open_cached(store: &Store, scope: &Scope) -> Result<Arc<OpenIndex>> {
    sweep_copies_later(store);
    let base = store.index_base();
    let uri = base_uri(base, scope);
    let cached = OPEN.lock().unwrap().get(&uri).cloned();
    if let Some(o) = &cached {
        let age = o.checked.elapsed();
        if age < store.max_staleness() {
            return Ok(o.clone());
        }
        if RECHECKING.lock().unwrap().insert(uri.clone()) {
            let (base, scope, o) = (base.to_string(), scope.clone(), o.clone());
            tokio::spawn(async move {
                let _t = Stage::IndexReopenBackground.start();
                if let Err(e) = recheck(&base, &scope, Some(o), true).await {
                    eprintln!(
                        "memstore: checking the search index of {scope} failed (searching the one open): {e:#}"
                    );
                }
                RECHECKING.lock().unwrap().remove(&base_uri(&base, &scope));
            });
        }
        if age < serves_held(store) {
            return Ok(o.clone());
        }
    }
    let _t = match cached.is_some() {
        true => Stage::IndexReopen.start(),
        false => Stage::IndexOpen.start(),
    };
    recheck(base, scope, cached, false).await
}

/// How long since an index version a server holds was last found current a read may still use it without waiting
/// for a look at the newest ([`open_cached`], `passages::open_cached`): the hard staleness limit, or
/// [`SERVE_HELD_SECS`] if longer, which stays under half of how long a replaced version's
/// files are kept ([`keep_versions_secs`], [`drop_old_versions`]) so what it reads is still there.
/// Until then the read gets the held version at once and a check runs in the background, which publishes a newer
/// version only once its new vector segments are loaded ([`warm_vectors`]). A reader that waited instead, after a
/// minute without searches, opened the new version itself and loaded its vector segments as it searched (0.5-7 s).
/// Nothing written since is missed: episodes the held version doesn't cover are searched from the unindexed tail, as
/// between any two updates, and who may read each episode is checked as it is read now.
pub(crate) fn serves_held(store: &Store) -> std::time::Duration {
    let held = SERVE_HELD_SECS.min(keep_versions_secs() / 2);
    store
        .hard_staleness()
        .max(std::time::Duration::from_secs(held))
}

const SERVE_HELD_SECS: u64 = 600;

/// How long a replaced version of an index part is kept ([`drop_old_versions`]): an hour.
fn keep_versions_secs() -> u64 {
    crate::settings::fixed("index_keep_versions_secs", 3_600)
}

/// Indexes whose re-check is under way (see [`open_cached`]).
static RECHECKING: std::sync::LazyLock<std::sync::Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// One re-check of an index at a time (see [`recheck`]).
static TURNS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    std::sync::LazyLock::new(Default::default);

/// Bumped whenever open indexes are dropped (an update wrote, an index was deleted): a re-check that began
/// before doesn't put back what it read then.
static DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn drop_open(drop: impl Fn(&str) -> bool) {
    let mut open = OPEN.lock().unwrap();
    DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    open.retain(|k, _| !drop(k));
}

/// What tells one version of a dataset from every other: its number, and the name of the transaction file Lance wrote
/// it with, which holds a random id. The number alone doesn't: a dataset deleted and written again at the same path
/// starts at 1 again. Read with the version's manifest, so it costs no request, and every version ever written has it.
pub(crate) type Written = (u64, Option<String>);

pub(crate) fn written(ds: &Dataset) -> Written {
    (ds.version().version, ds.manifest().transaction_file.clone())
}

/// Whether two handles of a part (or none) are of the same version of the same dataset.
pub(crate) fn same_version(a: &Option<Dataset>, b: &Option<Dataset>) -> bool {
    a.as_ref().map(written) == b.as_ref().map(written)
}

/// The key, in the schema of an index's `files`, of the id the index was given when `files` was first written
/// ([`append_rows`]): every version of it since has the same one, and one built again after a delete another.
const BUILD: &str = "memstore:build";

/// The key, beside [`BUILD`], of the version ([`written_as`]) of a `files` first written without an id that was given
/// one ([`identified`]). None on one written with its id.
const GIVEN_OVER: &str = "memstore:given-over";

/// The id ([`BUILD`]) of the index `files` is of, if it has one.
pub(crate) fn build_of(files: &Dataset) -> Option<String> {
    files.schema().metadata.get(BUILD).cloned()
}

fn written_as(ds: &Dataset) -> String {
    let (version, by) = written(ds);
    format!("{version} {}", by.unwrap_or_default())
}

/// `files` with an id ([`BUILD`]), given now if it was written without one, before anything is deleted from it:
/// until then every version of it shares a data file with those before, so a server holding one can tell it is the
/// same index's, and from then on the id does. The caller holds the scope's index turn.
pub(crate) async fn identified(mut files: Dataset) -> Result<Dataset> {
    if !files.schema().metadata.contains_key(BUILD) {
        let over = written_as(&files);
        let id = uuid::Uuid::new_v4().to_string();
        files
            .update_schema_metadata([(BUILD, id.as_str()), (GIVEN_OVER, over.as_str())])
            .await?;
    }
    Ok(files)
}

/// Whether the part `held` was opened from (an index's `files`, or a person's turns) was deleted since, whether or not
/// another (`now`) was written at its path. Said of one that wasn't only where nothing is left to tell by, never the
/// other way round.
///
/// Told by the index's id ([`BUILD`]). `held` may be from before its index was given one ([`identified`]): the version
/// the id was given over says so. Otherwise a version no newer than `held`'s is another's, and a newer one that shares
/// a data file with it is the same's; one that shares none is the same's only if `held`'s version is still there as it
/// was, the only case that costs a read.
pub(crate) async fn deleted_since(held: &Dataset, now: &Option<Dataset>) -> Result<bool> {
    let Some(now) = now else {
        return Ok(true);
    };
    if now.uri() != held.uri() || written(now) == written(held) {
        return Ok(false);
    }
    match (build_of(held), build_of(now)) {
        (None, None) => {}
        (None, Some(_)) => match now.schema().metadata.get(GIVEN_OVER) {
            // Written with its id, so not the index `held` is of.
            None => return Ok(true),
            Some(over) if *over == written_as(held) => return Ok(false),
            Some(_) => {}
        },
        (was, is) => return Ok(was != is),
    }
    if now.version().version <= held.version().version {
        return Ok(true);
    }
    let files = |d: &Dataset| -> HashSet<String> {
        let m = d.manifest();
        let files = m.fragments.iter().flat_map(|f| &f.files);
        files.map(|f| f.path.clone()).collect()
    };
    if !files(held).is_disjoint(&files(now)) {
        return Ok(false);
    }
    match now.checkout_version(held.version().version).await {
        Ok(then) => Ok(written(&then) != written(held)),
        Err(lance::Error::DatasetNotFound { .. } | lance::Error::NotFound { .. }) => Ok(true),
        Err(e) => Err(e).context("read an index part's older version"),
    }
}

/// Lets go of all this process holds of the indexes of `ns`, which another process deleted: a re-check found that
/// `held`'s parts are of one deleted since. As the process that deletes them does ([`drop_files`]); but the caches only
/// once, not again for the scope's other index (`held` is then of a session since replaced).
pub(crate) fn let_go_deleted(base: &str, ns: &str, held: &[&Option<Dataset>]) {
    // One at a time: the re-checks of a scope's two indexes, which may find it at once.
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let one = ONE.lock().unwrap();
    if in_current_session(held) {
        eprintln!(
            "memstore: an index held open was deleted by another process: every index is opened again"
        );
        *TAIL_CACHE.lock().unwrap() = Default::default();
        passages::forget_texts();
        forget_cached();
    }
    drop(one);
    if let Err(e) = rerank::forget_under(&format!("{}/{ns}", base.trim_end_matches('/'))) {
        eprintln!("memstore: local vectors of a deleted index not removed: {e:#}");
    }
}

/// The latest version of the manifest of the index in `dir` ([`record_coverage`]); none without one.
pub(crate) async fn manifest_version(dir: &str) -> Result<Option<Written>> {
    match open_ds(&format!("{dir}/manifest.lance")).await {
        Ok(d) => Ok(Some(written(&d))),
        Err(lance::Error::DatasetNotFound { .. }) => Ok(None),
        Err(e) => Err(e).context("open index manifest"),
    }
}

/// Whether `open` or `closed` has a newer version than `o` holds (or appeared, or went).
async fn parts_moved(base: &str, scope: &Scope, o: &OpenIndex) -> Result<bool> {
    for (held, part) in [(&o.open, Part::Open), (&o.closed, Part::Closed)] {
        if !same_version(held, &open_part(base, scope, part).await?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `e` is a read of an index file, or a whole index, that is no longer there: the version the handle
/// holds was dropped ([`drop_old_versions`]) or the index deleted, by another process.
pub(crate) fn missing_file(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<lance::Error>(),
            Some(lance::Error::NotFound { .. } | lance::Error::DatasetNotFound { .. })
        ) || c
            .downcast_ref::<std::io::Error>()
            .is_some_and(|i| i.kind() == std::io::ErrorKind::NotFound)
    }) || format!("{e:#}").contains("Not found: ")
}

/// Handles opened this recently are kept even when a read of them finds a file missing: then the newest version
/// is the one missing files, and opening it again for every read would only add load.
const RELOAD_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// Drop the held handles `matches` names (the current index of a scope, never a pinned one), unless opened in
/// the last [`RELOAD_AFTER`], so the next read opens the index as it is now. Returns whether any went.
fn drop_stale(why: &str, matches: impl Fn(&str, &OpenIndex) -> bool) -> bool {
    let mut open = OPEN.lock().unwrap();
    let before = open.len();
    open.retain(|k, o| !(!k.contains("/@") && matches(k, o) && o.loaded.elapsed() >= RELOAD_AFTER));
    let dropped = open.len() < before;
    if dropped {
        DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        eprintln!("memstore: {why}: opening the search index again");
    }
    dropped
}

/// After a read of the scope's current index failed with `e`: when a file it read is no longer there, the held
/// handles are dropped and the next read opens the index as it is now. Returns whether the read is worth trying
/// again: no handles opened in the last [`RELOAD_AFTER`] are held (they were dropped, here or by the read's own
/// fallbacks).
pub(crate) fn reload_if_missing(store: &Store, scope: &Scope, e: &anyhow::Error) -> bool {
    if !missing_file(e) {
        return false;
    }
    let uri = base_uri(store.index_base(), scope);
    drop_stale(&format!("{scope}: {}", e.root_cause()), |k, _| k == uri);
    !OPEN.lock().unwrap().contains_key(&uri)
}

/// Whether a read of `index`, the scope's current index as this process held it, that failed with `e` is worth trying
/// again: a file it read is no longer there, and the index is opened again ([`reload_if_missing`]), or was since by
/// another read that met the same.
fn worth_again(store: &Store, scope: &Scope, index: &Arc<OpenIndex>, e: &anyhow::Error) -> bool {
    let uri = base_uri(store.index_base(), scope);
    reload_if_missing(store, scope, e)
        || missing_file(e)
            && !OPEN
                .lock()
                .unwrap()
                .get(&uri)
                .is_some_and(|o| Arc::ptr_eq(o, index))
}

/// [`reload_if_missing`] for a read of the part `ds` that failed and that a search did without (its keyword
/// counts or scorer).
fn reload_part_if_missing(ds: &Dataset, e: &anyhow::Error) {
    if missing_file(e) {
        drop_stale(&format!("{}: {}", ds.uri(), e.root_cause()), |_, o| {
            [&o.open, &o.closed]
                .into_iter()
                .flatten()
                .any(|d| d.uri() == ds.uri())
        });
    }
}

/// The scope's index as it is now: `cached`'s handles when no part has changed since, else opened again. `files`
/// moves with every update that wrote; the index manifest with every update or tidy that finished
/// ([`record_coverage`], [`tidy_night`]), and when it moved the other parts' versions are compared too. A tidy
/// (merges, compaction, copies dropped) rewrites `open` and `closed` and leaves `files` as it was: a server that
/// looked at `files` alone kept the versions from before it, and once old versions were dropped an hour later
/// ([`drop_old_versions`]) every search of the scope failed on index files no longer there, for hours.
/// One at a time per index: one that waited for its turn takes what the one before it opened, if that one
/// finished after it asked, rather than open the same version again. Opening a new version loads its keyword
/// postings first ([`warm_keywords`]), and readers past the hard staleness limit each ran a check of their
/// own: on a production deployment one day, with agent sessions searching it ~20 times a minute, 70 such loads overlapped,
/// took a median 68 s and up to 20 minutes, and every search of the org waited on one until its caller gave
/// up.
async fn recheck(
    base: &str,
    scope: &Scope,
    cached: Option<Arc<OpenIndex>>,
    background: bool,
) -> Result<Arc<OpenIndex>> {
    let uri = base_uri(base, scope);
    let asked = std::time::Instant::now();
    let turn = TURNS
        .lock()
        .unwrap()
        .entry(uri.clone())
        .or_default()
        .clone();
    let _turn = turn.lock().await;
    let current = OPEN.lock().unwrap().get(&uri).cloned();
    if let Some(o) = &current
        && o.checked >= asked
    {
        return Ok(o.clone());
    }
    let cached = current.or(cached);
    let mut dropped = DROPPED.load(std::sync::atomic::Ordering::SeqCst);
    // Being deleted, or a delete of it stopped partway: nothing is read from it, the facts are read directly.
    let deleting = dropping::marked(base, &scope.namespace()).await?;
    // The manifest version the handles are found current at, when they are.
    let unchanged = match &cached {
        Some(_) if deleting => None,
        Some(o) => {
            // The manifest first, as in `load_index`.
            let manifest = manifest_version(&uri).await?;
            let files = open_part(base, scope, Part::Files).await?;
            // Handles from a session since replaced (an index was deleted meanwhile) are opened again.
            let same = same_version(&files, &o.files)
                && in_current_session(&[&o.files, &o.open, &o.closed])
                && (manifest == o.manifest_version || !parts_moved(base, scope, o).await?);
            same.then_some(manifest)
        }
        None => None,
    };
    let reloaded = cached.is_none() || unchanged.is_none();
    let mut cached = cached;
    if let Some(o) = cached.as_ref().filter(|_| unchanged.is_none())
        && let Some(files) = &o.files
    {
        let now = match deleting {
            true => None,
            false => open_part(base, scope, Part::Files).await?,
        };
        if deleted_since(files, &now).await? {
            let_go_deleted(base, &scope.namespace(), &[&o.files, &o.open, &o.closed]);
            dropped = DROPPED.load(std::sync::atomic::Ordering::SeqCst);
            cached = None;
        }
    }
    let fresh = Arc::new(match (cached, unchanged) {
        (Some(o), Some(manifest_version)) => OpenIndex {
            checked: std::time::Instant::now(),
            loaded: o.loaded,
            files: o.files.clone(),
            manifest_version,
            open: o.open.clone(),
            closed: o.closed.clone(),
            held: o.held.clone(),
            multi: o.multi.clone(),
        },
        (cached, _) => match deleting {
            true => OpenIndex {
                checked: std::time::Instant::now(),
                loaded: std::time::Instant::now(),
                files: None,
                manifest_version: None,
                open: None,
                closed: None,
                held: Arc::default(),
                multi: Arc::default(),
            },
            false => load_index(base, scope, background, cached.as_deref()).await?,
        },
    });
    let published = {
        let mut open = OPEN.lock().unwrap();
        let current = DROPPED.load(std::sync::atomic::Ordering::SeqCst) == dropped;
        if current {
            open.insert(uri, fresh.clone());
        }
        current
    };
    if published && reloaded {
        drop_replaced(&[&fresh.open, &fresh.closed]).await;
    }
    Ok(fresh)
}

/// Once `parts` are the ones searches open (a re-check published them), drops what the index cache holds of the
/// vector and keyword segments they replaced ([`cache::IndexCache::drop_replaced`]). Runs in the index's turn, so one
/// part's moves are seen in order.
pub(crate) async fn drop_replaced(parts: &[&Option<Dataset>]) {
    let Some(index) = INDEX_CACHE.read().unwrap().clone() else {
        return;
    };
    let parts: Vec<Dataset> = parts.iter().filter_map(|d| (*d).clone()).collect();
    for ds in &parts {
        index.drop_replaced(ds).await;
    }
}

/// File keys a dataset holds rows for.
pub async fn covered(ds: &Dataset) -> Result<HashSet<String>> {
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

pub fn in_list(keys: &[String]) -> String {
    let list = keys
        .iter()
        .map(|k| format!("'{}'", k.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(",");
    format!("data_file IN ({list})")
}

/// The one Lance session every index dataset in this process opens with, so its index and metadata caches
/// are bounded once: `AMPUP_MEMORY_INDEX_CACHE_BYTES` (default 1 GiB), and 256 MiB of metadata. Opened on its own, each
/// dataset got a session of its own, of up to 6 GiB and 1 GiB: with every scope's index held open, a server's memory
/// had no bound, and an 8 GiB pod was OOM-killed once a production deployment's indexes grew. The index cache keeps
/// half its room for what was just read ([`cache`]).
pub(crate) fn session() -> Arc<lance::session::Session> {
    turns::own_session().unwrap_or_else(|| SESSION.read().unwrap().clone())
}

/// What an object store that index files were opened through has counted since last asked: read requests and their bytes.
type Counter = Box<dyn Fn() -> (u64, u64) + Send>;

/// The counters of the object stores index files were opened through ([`open_ds`]). A counter outlives its store: a
/// worker closes its indexes after each round, before anyone asks what the round read.
static STORES: std::sync::Mutex<Vec<(std::sync::Weak<lance::io::ObjectStore>, Counter)>> =
    std::sync::Mutex::new(vec![]);

/// Keeps the counter of the object store `ds` was opened through, for [`index_reads`].
async fn count_reads(ds: &Dataset) {
    let Ok(store) = ds.object_store(None).await else {
        return;
    };
    let mut stores = STORES.lock().unwrap();
    if stores
        .iter()
        .any(|(s, _)| s.as_ptr() == Arc::as_ptr(&store))
    {
        return;
    }
    let tracker = store.io_tracker().clone();
    let counter = move || {
        let s = tracker.incremental_stats();
        (s.read_iops, s.read_bytes)
    };
    stores.push((Arc::downgrade(&store), Box::new(counter)));
}

/// The read requests of the search indexes' files since last asked, and their bytes, as Lance counts them (a listing
/// is one), less those answered from a copy of the file ([`whole`]).
pub(crate) fn index_reads() -> (u64, u64) {
    let mut stores = STORES.lock().unwrap();
    // Asked before its counter is read: a store that closes in between is read once more next time.
    let open: Vec<bool> = stores.iter().map(|(s, _)| s.strong_count() > 0).collect();
    let read = stores.iter().map(|(_, count)| count());
    let read = read.fold((0, 0), |(n, bytes), r| (n + r.0, bytes + r.1));
    let mut open = open.into_iter();
    stores.retain(|_| open.next().unwrap_or(true));
    let saved = whole::saved();
    (
        read.0.saturating_add_signed(-saved.0),
        read.1.saturating_add_signed(-saved.1),
    )
}

/// What the object stores of the search indexes' files have counted since [`index_reads`] was last asked: it changes
/// with every request they are sent or answer.
pub(crate) fn index_requests() -> u64 {
    let stores = STORES.lock().unwrap();
    let open = stores.iter().filter_map(|(s, _)| s.upgrade());
    open.map(|s| requests(s.io_tracker())).sum()
}

fn requests(of: &IOTracker) -> u64 {
    let s = of.stats();
    s.read_iops + s.write_iops
}

tokio::task_local! {
    /// Who counts the requests of the index write this task makes. A task doesn't hand it to those it spawns: no write
    /// opens a dataset, or takes its newest version, in one. Lance's read through the dataset they were given.
    static COUNTED: OwnRequests;
}

/// The requests of one index write, apart from every other read and write of the indexes in this process: a counter for
/// each dataset the write opens or takes at its newest version ([`at_newest`]), which Lance's tasks send theirs through
/// too. What a write reads through a file that was held open before it isn't counted.
#[derive(Clone, Default)]
pub(crate) struct OwnRequests(Arc<std::sync::Mutex<Vec<IOTracker>>>);

impl OwnRequests {
    /// `write`, whose requests these are.
    pub(crate) async fn of<F: std::future::Future>(&self, write: F) -> F::Output {
        COUNTED.scope(self.clone(), write).await
    }

    /// How many so far; those of the whole process while the write has opened nothing.
    pub(crate) fn sent(&self) -> u64 {
        let own = self.0.lock().unwrap();
        match own.is_empty() {
            true => index_requests(),
            false => own.iter().map(requests).sum(),
        }
    }
}

/// `ds`, its requests from now on counted as those of the index write this task makes, if it makes one.
async fn counted(ds: Dataset) -> lance::Result<Dataset> {
    let Ok(own) = COUNTED.try_with(OwnRequests::clone) else {
        return Ok(ds);
    };
    let (ds, counter) = match ds.object_store(None).await?.has_direct_local_paths() {
        // Files on disk are read past any wrapper, and counted by their store: it gets one of its own.
        true => {
            let store = Arc::new(lance::io::ObjectStore::local());
            let counter = store.io_tracker().clone();
            let ds = ds.with_object_store(store, None);
            count_reads(&ds).await;
            (ds, counter)
        }
        false => {
            let counter = IOTracker::default();
            let wrapper: Arc<dyn lance::io::WrappingObjectStore> = Arc::new(counter.clone());
            (ds.with_object_store_wrappers([wrapper]), counter)
        }
    };
    own.0.lock().unwrap().push(counter);
    Ok(ds)
}

/// Everything this process shares between index updates, made again: the Lance session and its caches, and the
/// object stores (their HTTP clients, and Lance's limiter of requests a bucket) the index files are read through.
/// After an update that stopped getting on ([`crate::silence`]): something else may still hold what it waited for.
pub fn start_anew() {
    whole::new_stores();
    forget_cached();
}

/// [`index_reads`] by index part and kind of file, the most first ([`whole::by_file`]); none of an index on a local
/// path, whose files Lance opens itself.
pub(crate) fn index_reads_by_file() -> Vec<(String, u64)> {
    whole::by_file()
}

static SESSION: std::sync::LazyLock<std::sync::RwLock<Arc<lance::session::Session>>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(new_session()));

/// The shared session's index cache, for the memory log ([`memory_report`]).
static INDEX_CACHE: std::sync::RwLock<Option<Arc<cache::IndexCache>>> =
    std::sync::RwLock::new(None);

fn new_session() -> Arc<lance::session::Session> {
    // The turn indexes' part of both is theirs, so neither side's entries push out the other's.
    let ((cache, metadata), turns) = (session_budget(), turns::budget());
    let index = Arc::new(cache::IndexCache::new(cache - turns.0, CACHE_HOT));
    *INDEX_CACHE.write().unwrap() = Some(index.clone());
    Arc::new(lance::session::Session::with_index_cache_backend(
        index,
        metadata - turns.1,
        Default::default(),
    ))
}

/// The share of the index cache's room kept for entries read again ([`cache`]).
const CACHE_HOT: f64 = 0.5;

/// The shared session's bounds, the turn indexes' part of them included ([`turns::budget`])
/// (`AMPUP_MEMORY_INDEX_CACHE_BYTES`): 1 GiB of index cache and 256 MiB of metadata, or a tenth and a fortieth of the
/// container's memory if those are less (`crate::metrics::sized`).
pub fn session_budget() -> (usize, usize) {
    (
        crate::settings::INDEX_CACHE_BYTES
            .given()
            .unwrap_or_else(|| crate::metrics::sized(1 << 30, 0.1)),
        crate::metrics::sized(256 << 20, 0.025),
    )
}

/// The vectors an index update may reuse: those of the rows it is about to clear (files rewritten, re-added or
/// gone), by text, read from the index as it was before the clear. A rewrite mostly carries the same texts, and
/// embedding is the slow part of an update. Only where each text's row is is held (a hash of the text and the
/// row's id, under 40 bytes a row); each chunk of the update takes the vectors it needs as it is written.
/// Holding the vectors themselves OOM-killed the 8 GiB server, and capping them at 1 GiB had a production
/// facts index, 432k rows, embed 285k of them again after each nightly rewrite: 20 minutes of model calls, the
/// index's turn held throughout.
pub(crate) struct Reuse {
    /// The parts as they were before the clear: their rows stay readable there for the whole update (old
    /// versions go only once an update is done, `drop_old_versions`).
    parts: Vec<Dataset>,
    /// Per text (the first 16 bytes of its SHA-256), its part and row id.
    at: HashMap<[u8; 16], (usize, u64)>,
    /// Which of `parts` is the facts' vectors kept through an erasure ([`keep_fact_vectors`]), whose rows are a
    /// text's full hash and its vector rather than the text, and the version of it read.
    kept: Option<(usize, Written)>,
}

impl Reuse {
    /// Where the texts of `parts`' rows of the files `clear` are, before they are cleared.
    pub(crate) async fn of(parts: Vec<Dataset>, clear: &[String]) -> Result<Reuse> {
        let mut at = HashMap::new();
        if !clear.is_empty() {
            for (p, d) in parts.iter().enumerate() {
                for keys in clear.chunks(500) {
                    Self::find(p, d, &in_list(keys), None, &mut at).await?;
                }
            }
        }
        Ok(Reuse {
            parts,
            at,
            kept: None,
        })
    }

    /// Where `part`'s rows matching each of `filters` hold `texts`: nothing is held of the other rows.
    pub(crate) async fn matching(
        part: Dataset,
        filters: &[String],
        texts: &HashSet<&String>,
    ) -> Result<Reuse> {
        let only: HashSet<[u8; 16]> = texts.iter().map(|t| text_hash(t)).collect();
        let mut at = HashMap::new();
        for f in filters {
            Self::find(0, &part, f, Some(&only), &mut at).await?;
        }
        Ok(Reuse {
            parts: vec![part],
            at,
            kept: None,
        })
    }

    /// Adds to `at` where the texts (of `only`, if given) of the rows of `d`, part `p`, that `filter` matches are.
    async fn find(
        p: usize,
        d: &Dataset,
        filter: &str,
        only: Option<&HashSet<[u8; 16]>>,
        at: &mut HashMap<[u8; 16], (usize, u64)>,
    ) -> Result<()> {
        let mut scan = d.scan();
        scan.filter(filter)?.project(&["text"])?.with_row_id();
        let mut batches = scan.try_into_stream().await?;
        while let Some(b) = batches.try_next().await? {
            let t = b
                .column_by_name("text")
                .context("no text")?
                .as_string::<i32>();
            let ids = b
                .column_by_name("_rowid")
                .context("no _rowid")?
                .as_primitive::<arrow_array::types::UInt64Type>();
            for i in 0..b.num_rows() {
                let h = text_hash(t.value(i));
                if only.is_none_or(|o| o.contains(&h)) {
                    at.entry(h).or_insert((p, ids.value(i)));
                }
            }
        }
        Ok(())
    }

    /// And the vectors kept of scope's facts through an erasure ([`keep_fact_vectors`]), for the texts the parts
    /// don't hold: an erasure drops the whole index, so the update after it finds nothing else to reuse.
    pub(crate) async fn with_kept(mut self, base: &str, scope: &Scope) -> Result<Reuse> {
        let ds = match open_ds(&kept_uri(base, &scope.namespace())).await {
            Ok(d) => d,
            Err(lance::Error::DatasetNotFound { .. }) => return Ok(self),
            Err(e) => {
                eprintln!(
                    "memstore: index of {}: kept vectors not read ({e}); embedding those texts",
                    scope.namespace()
                );
                return Ok(self);
            }
        };
        let p = self.parts.len();
        let mut scan = ds.scan();
        scan.project(&["key"])?.with_row_id();
        let mut batches = scan.try_into_stream().await?;
        while let Some(b) = batches.try_next().await? {
            let keys = b
                .column_by_name("key")
                .context("no key")?
                .as_fixed_size_binary();
            let ids = b
                .column_by_name("_rowid")
                .context("no _rowid")?
                .as_primitive::<arrow_array::types::UInt64Type>();
            for i in 0..b.num_rows() {
                let h: [u8; 16] = keys.value(i)[..16].try_into()?;
                self.at.entry(h).or_insert((p, ids.value(i)));
            }
        }
        self.kept = Some((p, written(&ds)));
        self.parts.push(ds);
        Ok(self)
    }

    /// The version of the kept vectors it read, if it read them.
    pub(crate) fn kept_version(&self) -> Option<Written> {
        self.kept.as_ref().map(|(_, v)| v.clone())
    }

    /// The vectors it holds of `texts`, by text. A read that fails leaves its texts out (they are embedded): reuse
    /// saves model calls, it never fails an update.
    pub(crate) async fn vectors<'a>(
        &self,
        texts: impl IntoIterator<Item = &'a String>,
    ) -> HashMap<String, Vec<f32>> {
        let mut wanted: Vec<Vec<(u64, String)>> = vec![vec![]; self.parts.len()];
        let mut seen = HashSet::new();
        for t in texts {
            if seen.insert(t)
                && let Some(&(p, id)) = self.at.get(&text_hash(t))
            {
                wanted[p].push((id, t.clone()));
            }
        }
        // In row order, a run of nearby rows a take, several takes at once: a take of rows spread over the part
        // waits on one object-store read after another (5,000 of a production deployment's from GCS: 13 s alone, 4 s as 16 at once).
        let mut takes: Vec<(usize, Vec<(u64, String)>)> = vec![];
        for (p, mut rows) in wanted.into_iter().enumerate() {
            rows.sort_unstable_by_key(|r| r.0);
            while !rows.is_empty() {
                let rest = rows.split_off(rows.len().min(512));
                takes.push((p, std::mem::replace(&mut rows, rest)));
            }
        }
        use futures::StreamExt;
        let taken: Vec<_> = futures::stream::iter(takes)
            .map(|(p, rows)| {
                let d = self.parts[p].clone();
                let kept = self.kept.as_ref().is_some_and(|(k, _)| *k == p);
                (kept, d, rows)
            })
            .map(|(kept, d, rows)| async move {
                let ids: Vec<u64> = rows.iter().map(|r| r.0).collect();
                let got = d
                    .take_rows(
                        &ids,
                        lance::dataset::ProjectionRequest::from_columns(
                            [if kept { "key" } else { "text" }, "vec"],
                            d.schema(),
                        ),
                    )
                    .await;
                (kept, d, rows, got)
            })
            .buffer_unordered(16)
            .collect()
            .await;
        let mut out = HashMap::new();
        for (kept, d, rows, got) in taken {
            let b = match got {
                Ok(b) if b.num_rows() == rows.len() => b,
                Ok(b) => {
                    eprintln!(
                        "memstore: {}: took {} rows for {} known vectors; embedding those texts",
                        d.uri(),
                        b.num_rows(),
                        rows.len()
                    );
                    continue;
                }
                Err(e) => {
                    eprintln!(
                        "memstore: {}: known vectors not read ({e}); embedding those texts",
                        d.uri()
                    );
                    continue;
                }
            };
            let v = b.column(1).as_fixed_size_list();
            for (i, (_, text)) in rows.iter().enumerate() {
                // A hash shared by two texts: the other's vector is no use. A kept vector has the text's whole
                // hash instead of the text.
                let same = match kept {
                    true => b.column(0).as_fixed_size_binary().value(i) == kept_key(text),
                    false => b.column(0).as_string::<i32>().value(i) == text.as_str(),
                };
                if same {
                    let row = v.value(i);
                    let f = row.as_primitive::<arrow_array::types::Float32Type>();
                    out.insert(text.clone(), f.values().to_vec());
                }
            }
        }
        out
    }
}

pub(crate) fn text_hash(text: &str) -> [u8; 16] {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())[..16].try_into().unwrap()
}

/// The most bytes of embeddings searched without a vector index that reads keep
/// (see `rows::nearest_flat`): 1 GiB, or a tenth of the container's memory if that is less.
pub fn flat_budget() -> usize {
    static BUDGET: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| crate::metrics::sized(1 << 30, 0.1));
    *BUDGET
}

/// `params` with the memory a full keyword-index build may use bounded to a tenth of the container's memory.
/// Lance otherwise lets each build worker hold 2 GiB before it writes a partition. A build-time setting only:
/// the index's stored settings, and with them its directory, don't change.
pub(crate) fn fts_build(params: InvertedIndexParams) -> InvertedIndexParams {
    match crate::metrics::memory_limit() {
        Some(limit) => params.memory_limit_mb((limit / 10) >> 20),
        None => params,
    }
}

/// Whether every handle in `parts` was opened in the shared session as it is now. A handle opened before
/// [`new_caches`] replaced the session holds the old one, and with it everything the old one cached (up to the
/// whole index cache), for as long as the handle is held. A re-check that took its handles before an index was
/// deleted and compared them after found another scope's index unchanged, carried them on and published them: the
/// old session stayed alive behind them, and the next delete's race could carry them again, so each delete could
/// leave one more full index cache that nothing counted or freed. Re-checks open such handles again.
pub(crate) fn in_current_session(parts: &[&Option<Dataset>]) -> bool {
    let now = session();
    parts
        .iter()
        .filter_map(|d| d.as_ref())
        .all(|d| Arc::ptr_eq(&d.session(), &now))
}

/// Replace the shared session with an empty one: an index deleted for good (forgotten memory among it) must
/// leave memory with it, and one rebuilt at the same path restarts its versions, which the old caches would
/// answer for. Lance has no cache clear; datasets opened since get the new session.
fn new_caches() {
    *SESSION.write().unwrap() = new_session();
    cache::forget_seen();
}

/// Lets go of every entry the shared Lance session caches (index entries and file metadata), in place: the session
/// and every open handle stay, and whatever is read next loads what it needs again. For a process that only writes
/// indexes and answers no searches (a worker): each index update writes new segments, files and versions, and what it
/// loaded of the ones they replace was kept, never read again, until the cache filled (a production worker's grew
/// from 0.4 to 1.2 GB in six hours with nothing evicted). It only ever drops what is held: no read is answered from
/// it. The bytes the two caches held before, as they count them.
pub async fn clear_lance_caches() -> usize {
    whole::forget();
    let session = session();
    let index = INDEX_CACHE.read().unwrap().clone();
    let metadata = session.file_metadata_cache();
    let held = index.as_ref().map_or(0, |c| c.churn().0) + metadata.size_bytes().await;
    if let Some(index) = index {
        lance::cache::CacheBackend::clear(&*index).await;
    }
    metadata.clear().await;
    held
}

/// What the search side holds in memory, for the server's memory log: the shared Lance session's caches,
/// open fact and passage indexes, decoded index rows, flat-scanned embeddings and query vectors.
pub fn memory_report() -> String {
    let (passage_open, passage_rows) = passages::held();
    let passage_bytes = passages::held_bytes();
    let (flat_parts, flat_bytes) = rows::flat_held();
    let ((tail_eps, tail_bytes), (stems, stem_bytes), titles) = passages::tail_held();
    let (tail_vecs, tail_vec_bytes) = {
        let t = TAIL_CACHE.lock().unwrap();
        (t.0.len(), t.1)
    };
    let lance = session().size_bytes() as usize;
    let (turn_authors, turn_bytes) = turns::held();
    let (fact_vecs, fact_vec_bytes) = (FACT_VECS.len(), FACT_VECS.bytes());
    let (keyed, keyed_bytes) = (KEYED_ROWS.len(), KEYED_ROWS.bytes());
    let (whole_rows, whole_bytes) = KEYED_ROWS.resident();
    crate::metrics::LANCE_CACHE_BYTES.set(lance as i64);
    for (holder, bytes) in [
        ("lance caches", lance),
        ("turn indexes", turn_bytes),
        ("fact vectors", fact_vec_bytes),
        ("keyed rows", keyed_bytes),
        ("fact rows held whole", whole_bytes),
        ("passage rows", passage_bytes.0),
        ("passage texts", passage_bytes.1),
        ("passage occurrences", passage_bytes.2),
        ("flat vectors", flat_bytes),
        ("tail vectors", tail_vec_bytes),
        ("tail chunks", tail_bytes),
        ("tail stems", stem_bytes),
    ] {
        crate::metrics::sized_part(holder, bytes);
    }
    // The index cache's own count beside the session's measured size (index and metadata caches together): the
    // weight it holds against its capacity, by kind, and of it what vector partitions hold that Lance doesn't count
    // (their structures, and an IVF_SQ partition's room it couldn't give back).
    let index = INDEX_CACHE
        .read()
        .unwrap()
        .as_ref()
        .map(|c| c.held())
        .map_or(String::new(), |h| {
            let [vector, state, fts, scalar, other] = h.by_kind.map(|b| b >> 20);
            format!(
                " (index {} of {} MB in {} entries: vector {vector} MB ({} partitions, largest {} MB, {} MB of it \
                 not counted by Lance), vector states {state} MB, fts {fts} MB, scalar {scalar} MB, other {other} MB; \
                 {} entries ({} MB) evicted since start, {} of replaced vector and keyword segments dropped)",
                h.weight >> 20,
                h.capacity >> 20,
                h.entries,
                h.partitions,
                h.largest_partition >> 20,
                h.partitions_unseen >> 20,
                h.evicted,
                h.evicted_bytes >> 20,
                h.dropped_replaced
            )
        });
    format!(
        "lance caches {} MB{index}, turn indexes {turn_authors} people ({} MB), open indexes {} fact + {passage_open} passage, index rows {fact_vecs} fact ({} MB) \
         + {keyed} keyed ({} MB) + {passage_rows} passage ({} MB rows, {} MB texts, {} MB occurrences), held whole \
         {whole_rows} fact rows {} MB, flat vectors {flat_parts} parts {} MB, tail vectors {tail_vecs} ({} MB), tail \
         chunks {tail_eps} episodes ({} MB), tail stems {stems} ({} MB), titles {titles}, query vectors {}",
        lance >> 20,
        turn_bytes >> 20,
        OPEN.lock().unwrap().len(),
        fact_vec_bytes >> 20,
        keyed_bytes >> 20,
        passage_bytes.0 >> 20,
        passage_bytes.1 >> 20,
        passage_bytes.2 >> 20,
        whole_bytes >> 20,
        flat_bytes >> 20,
        tail_vec_bytes >> 20,
        tail_bytes >> 20,
        stem_bytes >> 20,
        QUERY_CACHE.lock().unwrap().len(),
    )
}

/// Open the index dataset at `uri` in the shared [`session`]. Every index read and write opens through here
/// (a write first, to append or find there is none), so another cell's index is refused here
/// ([`crate::cell::check_uri`]) and never read or written.
pub(crate) async fn open_ds(uri: &str) -> lance::Result<Dataset> {
    open_ds_at(uri, None).await
}

/// [`open_ds`] at `version`, read straight from that version's manifest: not the newest one's, then this one's.
async fn open_ds_at(uri: &str, version: Option<u64>) -> lance::Result<Dataset> {
    crate::cell::check_uri(uri).map_err(|e| lance::Error::invalid_input_source(Box::new(e)))?;
    let b = lance::dataset::builder::DatasetBuilder::from_uri(uri)
        .with_session(session())
        .with_store_params(whole::params());
    let ds = match version {
        Some(v) => b.with_version(v),
        None => b,
    }
    .load()
    .await?;
    count_reads(&ds).await;
    counted(ds).await
}

/// Whether an index write failed for a reason trying again can clear: a storage request that broke off or
/// timed out. Neither Lance nor object_store retries an upload part whose connection fails with an error
/// they can't classify (a TLS record error mid-PUT, `BadRecordMac`, is one), so one such part used to fail
/// a whole update. A missing object or a refused one is not transient. A commit another writer's preempted
/// (a Lance "retryable commit conflict": that commit changed the same files or indexes first) is, run again
/// from the newest version ([`at_newest`]): a server updates a scope's index one update at a time, but
/// `memstore index` by hand can still commit beside it, and the nightly reindex lost to one was left to the
/// next refresh.
fn transient(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{AlreadyExists, InvalidInput, NotFound, PermissionDenied};
    let mut io = false;
    for c in e.chain() {
        if let Some(l) = c.downcast_ref::<lance::Error>() {
            if matches!(l, lance::Error::RetryableCommitConflict { .. }) {
                return true;
            }
            io |= matches!(l, lance::Error::IO { .. } | lance::Error::Timeout { .. });
        }
        if let Some(i) = c.downcast_ref::<std::io::Error>() {
            if matches!(
                i.kind(),
                NotFound | PermissionDenied | AlreadyExists | InvalidInput
            ) {
                return false;
            }
            io = true;
        }
    }
    io
}

/// Run an index write (`what`, for the log) again while it fails transiently ([`transient`]), up to
/// 5 more times, waiting 2 s, then twice as long each time up to a minute.
/// Each write it runs commits whole or not at all (a Lance commit), so running one again is safe.
pub(crate) async fn retrying<T, F, Fut>(what: &str, mut write: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let retries = crate::settings::fixed("index_retries", 5);
    let mut wait = std::time::Duration::from_secs(2);
    let mut attempt = 0;
    loop {
        crate::silence::step(what);
        match crate::loops::index_work(write()).await {
            Ok(v) => return Ok(v),
            Err(e) if attempt < retries && transient(&e) => {
                attempt += 1;
                eprintln!(
                    "memstore: {what} failed ({}); trying again in {}s ({attempt} of {retries})",
                    e.root_cause(),
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(std::time::Duration::from_secs(60));
            }
            Err(e) => return Err(e),
        }
    }
}

/// `ds` checked out at its newest version, where a write [`retrying`] runs starts: after another writer's
/// commit preempted the last try, the version that try read is no longer one a commit can follow.
pub(crate) async fn at_newest(ds: Dataset) -> Result<Dataset> {
    let mut ds = counted(ds).await?;
    ds.checkout_latest().await?;
    Ok(ds)
}

/// Append `batches` to the Lance dataset at `uri`, creating it if there is none, trying again on a
/// transient failure ([`retrying`]). An append whose commit landed though its reply was lost isn't made
/// twice: a dataset that moved past the version the attempt started from took it.
pub(crate) async fn append_rows(
    uri: &str,
    batches: Vec<RecordBatch>,
    schema: Arc<Schema>,
) -> Result<Option<Dataset>> {
    let open = || async {
        match crate::search::open_ds(uri).await {
            Ok(d) => Ok(Some(d)),
            Err(lance::Error::DatasetNotFound { .. }) => Ok(None),
            Err(e) => Err(anyhow::Error::from(e).context(format!("open {uri}"))),
        }
    };
    if batches.iter().all(|b| b.num_rows() == 0) {
        return open().await;
    }
    // The version the first attempt started from.
    let before = std::sync::Mutex::new(None::<Option<u64>>);
    retrying(&format!("append to {uri}"), || {
        let (batches, schema, before) = (batches.clone(), schema.clone(), &before);
        async move {
            let ds = open().await?;
            let version = ds.as_ref().map(|d| d.version().version);
            if *before.lock().unwrap().get_or_insert(version) != version {
                return Ok(ds);
            }
            let reader = RecordBatchIterator::new(batches.into_iter().map(Ok), schema.clone());
            Ok(Some(match ds {
                Some(mut d) => {
                    d.append(reader, None).await?;
                    d
                }
                None => {
                    let params = WriteParams {
                        mode: WriteMode::Create,
                        session: Some(session()),
                        store_params: Some(whole::params()),
                        ..Default::default()
                    };
                    let reader = RecordBatchIterator::new(reader, given_id(&schema));
                    Dataset::write(reader, uri, Some(params)).await?
                }
            }))
        }
    })
    .await
}

/// `schema` as a dataset is first written with it: an index's `files` with a new id ([`BUILD`]).
fn given_id(schema: &Arc<Schema>) -> Arc<Schema> {
    if *schema != files_schema() {
        return schema.clone();
    }
    let id = (BUILD.to_string(), uuid::Uuid::new_v4().to_string());
    Arc::new(schema.as_ref().clone().with_metadata([id].into()))
}

/// Rows an index is built over at once; more are indexed in segments of about this many ([`build_in_steps`]).
const STEP_ROWS: usize = 250_000;

/// Build (or rebuild) the index `name` on `cols` of `ds`, trying again on a transient failure; an index
/// that already covers every fragment (built by an update that was interrupted after it) is kept.
pub(crate) async fn build_index(
    ds: &mut Dataset,
    cols: &[&str],
    index_type: IndexType,
    name: &str,
    params: &dyn lance_index::IndexParams,
) -> Result<()> {
    let indices = ds.load_indices().await?;
    let mine: Vec<_> = indices.iter().filter(|i| i.name == name).collect();
    let covered = |id: u64| {
        u32::try_from(id).is_ok_and(|id| {
            mine.iter()
                .any(|i| i.fragment_bitmap.as_ref().is_some_and(|b| b.contains(id)))
        })
    };
    // A vector index of a kind `vec_index` never builds is rebuilt, not extended. One of another kind it builds
    // (IVF_SQ while IVF_RQ is wanted, or the other way) is extended as it is: changing kind reads every row's vector
    // again, which only the nightly window does ([`convert_vectors`]).
    let stale = !mine.is_empty()
        && matches!(index_type, IndexType::Vector)
        && !ds
            .index_statistics(name)
            .await
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .is_some_and(|s| VEC_INDEX_KINDS.iter().any(|k| s["index_type"] == *k));
    if !stale && !mine.is_empty() && ds.fragments().iter().all(|f| covered(f.id)) {
        return Ok(());
    }
    let uri = ds.uri().to_string();
    if stale {
        eprintln!(
            "memstore: rebuilding index {name} of {uri} as {}",
            vec_kind()
        );
    }
    // Many rows to a scalar index at once (an update that wrote a part's every row again, a new part of a big
    // scope) is indexed in steps. Lance sorts the rows an update indexes in one pass whose merge can't spill:
    // a deployment's passage occurrences, all 1.66M written again, needed more than its 450 MB pool, and failing
    // every round, the update never finished.
    let uncovered: Vec<(u32, usize)> = ds
        .fragments()
        .iter()
        .filter(|f| !covered(f.id))
        .map(|f| (f.id as u32, f.num_rows().unwrap_or(0)))
        .collect();
    if !stale
        && !matches!(index_type, IndexType::Vector | IndexType::Inverted)
        && uncovered.iter().map(|f| f.1).sum::<usize>() > STEP_ROWS
    {
        return build_in_steps(ds, cols, index_type, name, params, &uncovered, STEP_ROWS).await;
    }
    if !stale && !mine.is_empty() {
        // Index only the new rows, into a delta beside the existing index. A rebuild trains on every row:
        // for a production deployment's passages (1.2 GiB of vectors) that OOM-killed the 8 GiB server each update.
        // Deltas accumulate, one per update, until `tidy` merges them.
        return retrying(&format!("index {name} of {uri} (new rows)"), || {
            let ds = ds.clone();
            async move {
                let mut ds = at_newest(ds).await?;
                ds.optimize_indices(
                    &lance_index::optimize::OptimizeOptions::append()
                        .index_names(vec![name.into()]),
                )
                .await?;
                Ok(ds)
            }
        })
        .await
        .map(|d| *ds = d);
    }
    retrying(&format!("index {name} of {uri}"), || {
        let ds = ds.clone();
        async move {
            let mut ds = at_newest(ds).await?;
            ds.create_index(cols, index_type, Some(name.into()), params, true)
                .await?;
            Ok(ds)
        }
    })
    .await
    .map(|d| *ds = d)
}

/// Index `uncovered` (fragment, rows) in segments of about `step` rows each, one commit a segment, so no sort
/// takes more than `step` rows and a failure keeps the segments before it. A segment of the index that covers no
/// fragment left (its rows all written again) goes with the first commit; [`tidy`] merges the segments later.
async fn build_in_steps(
    ds: &mut Dataset,
    cols: &[&str],
    index_type: IndexType,
    name: &str,
    params: &dyn lance_index::IndexParams,
    uncovered: &[(u32, usize)],
    step: usize,
) -> Result<()> {
    let mut groups: Vec<Vec<u32>> = vec![];
    let mut rows = 0;
    for &(id, n) in uncovered {
        if groups.is_empty() || (rows + n > step && rows > 0) {
            groups.push(vec![]);
            rows = 0;
        }
        groups.last_mut().unwrap().push(id);
        rows += n;
    }
    let uri = ds.uri().to_string();
    let total: usize = uncovered.iter().map(|f| f.1).sum();
    let t0 = std::time::Instant::now();
    for (i, group) in groups.iter().enumerate() {
        let what = format!("index {name} of {uri} (step {} of {})", i + 1, groups.len());
        let d = retrying(&what, || {
            let (ds, group) = (ds.clone(), group.clone());
            async move {
                let mut ds = at_newest(ds).await?;
                let segment = ds
                    .create_index_builder(cols, index_type, params)
                    .name(name.into())
                    // Beside the index's segments, not in their place: which go is the commit's to say.
                    .replace(true)
                    .fragments(group)
                    .execute_uncommitted()
                    .await?;
                ds.commit_existing_index_segments(name, cols[0], vec![segment])
                    .await?;
                Ok(ds)
            }
        })
        .await?;
        *ds = d;
    }
    eprintln!(
        "memstore: index {name} of {uri}: {total} rows indexed in {} steps of at most {step} rows, in {} ms",
        groups.len(),
        t0.elapsed().as_millis()
    );
    Ok(())
}

/// How much [`tidy`] may rewrite: an update's, only what the updates since the last night added; the nightly
/// window's, everything.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tidy {
    Update,
    Night,
}

/// Files of an index part past which they are compacted ([`tidy`]).
const MAX_FRAGMENTS: usize = 32;
/// A compaction not done after this long is given up, for the next one to do: several times what the longest takes
/// (some minutes). One that truly needs longer would be given up each time, and its night's line says "failed".
const COMPACT_SECS: u64 = 1_800;

/// A compaction given up after that long.
#[derive(Debug)]
pub struct TooLong(std::time::Duration);

impl std::fmt::Display for TooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not done after {} s: given up", self.0.as_secs())
    }
}

impl std::error::Error for TooLong {}

/// Segments a keyword or scalar index may have, the settled one counted, before its newest are merged ([`tidy`]).
const MAX_DELTAS: usize = 4;
/// As [`MAX_DELTAS`], of the vector index.
const MAX_VECTOR_SEGMENTS: usize = 2;

/// Keeps an index part quick to search as updates add to it. Every update appends a few small files and a
/// delta to each of its indexes, and a search reads all of them (a production deployment's passages: 20 deltas over 247
/// files, 15 s a search). Past [`MAX_FRAGMENTS`] files (32) they are compacted into few, and an
/// index past [`MAX_DELTAS`] deltas (4) has its deltas merged. A merge keeps the vector index's
/// partitions (no training, unlike a rebuild) and compaction runs one task at a time, so neither needs the
/// memory a rebuild does.
///
/// The vector index keeps one delta beside its settled segment ([`MAX_VECTOR_SEGMENTS`], 2): a
/// second is merged into the first at once. A search probes every partition of every segment, and each partition a segment has is a cache entry
/// carrying room for 1,024 chunks however few rows it holds (`cache::unseen_bytes`, about 250 KB, since given back as
/// a partition is kept: `cache::fit`): a delta
/// of a few dozen rows over 644 partitions weighed 160 MB in the index cache, and four of them, as an index
/// waited to merge, 640 MB beside the settled segment, each read from object storage partition by partition on
/// its first search. Merging the deltas rewrites only their own rows (the settled segment is left alone), a few
/// seconds at most.
///
/// An update's tidy leaves each index's settled segment ([`settled_segments`]: the largest, which the last night's
/// merged everything into) and the files it covers alone: it merges the newer deltas into one beside it and
/// compacts only files no settled segment covers. Merging the settled segment too rewrote the whole index every few updates (a production deployment's vector
/// index of 405k facts: 1.2 GB, of its passages 1.4 GB, for a dozen new rows), and compaction then took every
/// file the merged index covered, rows and indexes rewritten again (8 GB of passages). The nightly window's
/// tidy ([`tidy_night`]) merges every index into one and compacts all its files once there are too many.
/// Returns (indexes merged, whether files were compacted).
pub(crate) async fn tidy(ds: &mut Dataset, how: Tidy) -> Result<(usize, bool)> {
    tidy_with(ds, how, true).await
}

/// [`tidy`], whose night converts the vector index to the wanted kind ([`convert_vectors`]) only when `convert`:
/// a part no search reads is left the kind it is.
pub(crate) async fn tidy_with(ds: &mut Dataset, how: Tidy, convert: bool) -> Result<(usize, bool)> {
    let uri = ds.uri().to_string();
    let mut compacted = false;
    let settled_at = settled_segments(ds).await?;
    let indices = ds.load_indices().await?;
    let settled: HashSet<u32> = match how {
        Tidy::Update => indices
            .iter()
            .filter(|i| {
                settled_at
                    .get(&i.name)
                    .is_some_and(|(_, uuid)| *uuid == i.uuid)
            })
            .filter_map(|i| i.fragment_bitmap.as_ref())
            .flat_map(|b| b.iter())
            .collect(),
        Tidy::Night => HashSet::new(),
    };
    let fragments = ds.fragments().len();
    let loose = ds
        .fragments()
        .iter()
        .filter(|f| !settled.contains(&(f.id as u32)))
        .count();
    // At night, files with many deleted rows are compacted too (a file a fifth gone is still read whole).
    let deleted = how == Tidy::Night
        && ds.fragments().iter().any(|f| {
            let gone = f
                .deletion_file
                .as_ref()
                .and_then(|d| d.num_deleted_rows)
                .unwrap_or(0);
            f.physical_rows.is_some_and(|n| n > 0 && gone * 10 > n)
        });
    // At night the merges come first: compaction can then join files every index covers alike.
    let mut merged = 0;
    if how == Tidy::Night {
        for (name, n) in segments(ds).await?.into_iter().filter(|(_, n)| *n > 1) {
            merge(ds, &uri, &name, n, n).await?;
            merged += 1;
        }
    }
    if loose > MAX_FRAGMENTS || (deleted && fragments > 1) {
        let t0 = std::time::Instant::now();
        let excluded: Vec<u32> = settled.iter().copied().collect();
        retrying(&format!("compact {uri}"), || {
            let ds = ds.clone();
            let excluded_fragment_ids = excluded.clone();
            async move {
                let mut ds = at_newest(ds).await?;
                // Read no further ahead than a few batches: Lance's default reads ahead 32 MB per I/O thread, 2 GiB
                // against object storage (64 threads), and a part's rows with their vectors are some KB each, so a
                // compaction held up to 2 GiB of read-ahead while it wrote (a production deployment's facts, 470k rows:
                // 2.2 GB more in use for the nightly compaction). As the other scans of index rows with vectors do.
                let options = lance::dataset::optimize::CompactionOptions {
                    num_threads: Some(1),
                    excluded_fragment_ids,
                    batch_size: Some(1024),
                    io_buffer_size: Some(64 << 20),
                    // One file at a time: the files opened ahead share that buffer. By default every one of them is
                    // opened at once, and where a carry had put a column of a large file in a file of its own, what
                    // was read ahead took the buffer whole while the batch under way still waited for a page of that
                    // column, which then never came.
                    fragment_readahead: Some(1),
                    ..Default::default()
                };
                let work = lance::dataset::optimize::compact_files(&mut ds, options, None);
                // Whatever it waits for, it ends: index updates wait behind it, every org's. Its caller keeps the
                // index's turn until what it had sent can no longer land, so a delete of the index comes after that.
                let limit = std::time::Duration::from_secs(crate::settings::fixed(
                    "compact_secs",
                    COMPACT_SECS,
                ));
                match tokio::time::timeout(limit, work).await {
                    Ok(done) => done?,
                    Err(_) => {
                        start_anew();
                        tokio::time::sleep(crate::writer::late()).await;
                        return Err(TooLong(limit).into());
                    }
                };
                Ok(ds)
            }
        })
        .await
        .map(|d| *ds = d)?;
        compacted = true;
        eprintln!(
            "memstore: compacted {uri}: {fragments} files to {} in {} ms ({} settled files left as they were)",
            ds.fragments().len(),
            t0.elapsed().as_millis(),
            settled.len()
        );
    }
    // Last, once the files are compacted (a vector index built before a compaction is rewritten by it), a vector index
    // of another kind than the one wanted is built again as that kind.
    if how == Tidy::Night && convert && convert_vectors(ds).await {
        merged += 1;
    }
    if how == Tidy::Update {
        let settled_at = settled_segments(ds).await?;
        for (name, n) in segments(ds).await? {
            let most = if name == "vec" {
                MAX_VECTOR_SEGMENTS
            } else {
                MAX_DELTAS
            };
            // Lance merges only the newest segments. With the settled one first, the deltas after it once there are
            // too many; with segments before it (theirs mostly rows cleared since), all of them, once.
            match settled_at.get(&name).map_or(0, |(at, _)| *at) {
                0 if n > most => merge(ds, &uri, &name, n, n - 1).await?,
                0 => continue,
                at => {
                    eprintln!(
                        "memstore: index {name} of {uri}: its largest segment is listed {} of {n}, after segments of \
                         few live rows; merging all into one",
                        at + 1
                    );
                    merge(ds, &uri, &name, n, n).await?
                }
            }
            merged += 1;
        }
    }
    // The local copies of fragments a compaction replaced, or that the update's deletes emptied, go now
    // ([`rerank::drop_stale`]), not at the part's next search.
    drop_stale_copies(ds).await;
    Ok((merged, compacted))
}

/// [`rerank::drop_stale`] of `ds`'s vectors: after a commit that replaced or dropped fragments. Logged, never failing
/// the commit's caller (the next build of the part's copies removes them).
pub(crate) async fn drop_stale_copies(ds: &Dataset) {
    match rerank::drop_stale(ds, "vec").await {
        Ok(0) => {}
        Ok(n) => eprintln!(
            "memstore: local vectors of {}: {n} copies of replaced fragments removed",
            ds.uri()
        ),
        Err(e) => eprintln!(
            "memstore: local vectors of {}: copies of replaced fragments not removed: {e:#}",
            ds.uri()
        ),
    }
}

/// Starts a sweep of this process's local vector copies ([`rerank::keep_namespaces`]) in the background when one is
/// due: those of a namespace the catalog no longer holds, or of an org being purged, go. Called at index reads, so a
/// process sweeps at its first one and every few minutes after.
pub(crate) fn sweep_copies_later(store: &Store) {
    if !rerank::sweep_due() {
        return;
    }
    let store = store.clone();
    tokio::spawn(async move {
        let swept = async {
            let live = live_namespaces(&store).await?;
            rerank::keep_namespaces(store.index_base(), &live)
        }
        .await;
        match swept {
            Ok(0) => {}
            Ok(n) => {
                eprintln!("memstore: local vectors of {n} parts no longer held removed")
            }
            Err(e) => {
                rerank::sweep_failed();
                eprintln!("memstore: local vectors not swept: {e:#}");
            }
        }
    });
}

/// The namespaces the catalog holds, but those of an org being purged (deleted in the directory, its memory not
/// yet gone): what local vector copies may be kept of.
async fn live_namespaces(store: &Store) -> Result<HashSet<String>> {
    let mut live: HashSet<String> = store
        .catalog()
        .list_namespaces(None)
        .await?
        .into_iter()
        .map(|n| n.to_url_string())
        .collect();
    let dir = crate::people::directory::Directory::load(store).await?;
    for org in dir.purging.iter().filter(|o| !dir.orgs.contains_key(*o)) {
        let Ok(own) = Scope::org(org).map(|s| s.namespace()) else {
            continue;
        };
        let teams = format!("{own}__team_");
        live.retain(|ns| *ns != own && !ns.starts_with(&teams));
    }
    Ok(live)
}

/// Per index, the segment an update's tidy leaves alone, as (its place in the listing, its uuid): the one covering
/// the most live rows, which the last night merged everything into. Not simply the first listed: when an index's
/// rows are cleared and written again (its table's files rewritten), the old segment stays first, covering a few
/// rows, and every row is in a delta after it. A production deployment's passages sat so a day: a 1.95 GB vector
/// segment over 140 live rows that every search still loaded into the index cache beside the 2.2 GB live one, and
/// each update's merge of "all but the first" rewrote the live one (2.2 GB of vectors and 0.2 GB of postings
/// every 20 to 40 minutes, each copy loaded again by every server) while compaction took its files as loose.
async fn settled_segments(ds: &Dataset) -> Result<HashMap<String, (usize, uuid::Uuid)>> {
    let rows = live_rows(ds);
    let mut place: HashMap<&str, usize> = HashMap::new();
    let mut best: HashMap<String, (usize, uuid::Uuid, u64)> = HashMap::new();
    let indices = ds.load_indices().await?;
    for i in indices.iter() {
        let at = place.entry(i.name.as_str()).or_default();
        let covered: u64 = i
            .fragment_bitmap
            .as_ref()
            .map_or(0, |b| b.iter().filter_map(|f| rows.get(&f)).sum());
        let e = best.entry(i.name.clone()).or_insert((*at, i.uuid, covered));
        if covered > e.2 {
            *e = (*at, i.uuid, covered);
        }
        *at += 1;
    }
    Ok(best
        .into_iter()
        .map(|(name, (at, uuid, _))| (name, (at, uuid)))
        .collect())
}

/// The nightly window's tidy of a scope's facts index: rows written twice dropped, every index merged into
/// one and the files compacted once there are too many ([`Tidy::Night`]). Searches move to it as they do to
/// an update's work, with the next change to the files the index holds. Left alone while an interrupted
/// update's rows wait (the next update rolls back to its last recorded chunk). Returns (indexes merged,
/// parts compacted, rows dropped).
pub async fn tidy_night(store: &Store, scope: &Scope) -> Result<(usize, usize, usize)> {
    dropping::may_write(store, scope).await?;
    let base = store.index_base();
    let (mut merged, mut compacted, mut dropped) = (0, 0, 0);
    if !Progress::load(&base_uri(base, scope))
        .await?
        .files()
        .is_empty()
    {
        return Ok((merged, compacted, dropped));
    }
    for part in [Part::Open, Part::Closed] {
        let Some(mut ds) = open_part(base, scope, part).await? else {
            continue;
        };
        dropped += drop_duplicates(&mut ds, FACT_KEY).await?;
        let (m, c) = tidy(&mut ds, Tidy::Night).await?;
        merged += m + usize::from(split_lopsided(&mut ds).await?);
        compacted += usize::from(c);
    }
    if merged + compacted + dropped > 0 {
        drop_open(|k| k == base_uri(base, scope));
        let mut versions = BTreeMap::new();
        for (part, name) in [(Part::Open, "open"), (Part::Closed, "closed")] {
            if let Some(d) = open_part(base, scope, part).await? {
                versions.insert(name.to_string(), d.version().version);
            }
        }
        record_tidied(&base_uri(base, scope), versions).await?;
    }
    Ok((merged, compacted, dropped))
}

/// Record in the manifest of the index in `dir` the versions a tidy left its parts at (`versions`, the rest as
/// the newest record has them), under the newest record's heads: the rows cover the same commits. Servers holding
/// the index open take the manifest's move as their cue to open the new versions ([`recheck`]), and old versions
/// are kept by when the records name them ([`drop_old_versions`]).
pub(crate) async fn record_tidied(dir: &str, versions: BTreeMap<String, u64>) -> Result<()> {
    let Some(last) = coverage(dir).await?.pop() else {
        return Ok(());
    };
    let mut all = last.versions.clone();
    all.extend(versions);
    record_coverage(dir, last.heads, all, last.config).await
}

/// How many segments each index of `ds` has.
async fn segments(ds: &Dataset) -> Result<BTreeMap<String, usize>> {
    let mut segments: BTreeMap<String, usize> = BTreeMap::new();
    for i in ds.load_indices().await?.iter() {
        *segments.entry(i.name.clone()).or_default() += 1;
    }
    Ok(segments)
}

/// Merge the newest `take` of index `name`'s `n` segments into one.
async fn merge(ds: &mut Dataset, uri: &str, name: &str, n: usize, take: usize) -> Result<()> {
    let t0 = std::time::Instant::now();
    retrying(&format!("merge index {name} of {uri}"), || {
        let ds = ds.clone();
        let name = name.to_string();
        async move {
            let mut ds = at_newest(ds).await?;
            ds.optimize_indices(
                &lance_index::optimize::OptimizeOptions::merge(take).index_names(vec![name]),
            )
            .await?;
            Ok(ds)
        }
    })
    .await
    .map(|d| *ds = d)?;
    eprintln!(
        "memstore: merged index {name} of {uri}: {take} of {n} segments in {} ms",
        t0.elapsed().as_millis()
    );
    Ok(())
}

/// Builds the part's vector index again as the kind wanted ([`vec_kind`]) when it is another (IVF_SQ while
/// `AMPUP_MEMORY_INDEX_RQ_BITS` asks for IVF_RQ, IVF_RQ of other bits, or IVF_RQ once it is unset), the nightly
/// window's last step of [`tidy`]. It keeps the index's IVF centroids, so nothing is trained: each row's vector is read
/// once, assigned to its partition as before and quantized anew. Lance writes the new index beside the old one and
/// swaps them in one commit, so searches use the old index until the new one is whole, and a build that fails leaves
/// the old one serving: the night's other work goes on, and the next night tries again. The new index covers the
/// part's rows as they are, so rows deleted from it are not in it. Returns whether it built one.
///
/// Its peak memory hardly grows with the rows: 3.0 GB for 115k rows and 3.7 GB for 500k (12 cores; Lance transforms
/// a batch of rows per core at once), against 4.1 GB for training IVF_SQ on the 500k from scratch.
pub(crate) async fn convert_vectors(ds: &mut Dataset) -> bool {
    let want = vec_kind();
    let uri = ds.uri().to_string();
    let have = match vec_model(ds).await {
        Ok(Some((have, _))) => have,
        Ok(None) => return false,
        Err(e) => {
            eprintln!("memstore: reading index vec of {uri} failed (left as it was): {e:#}");
            return false;
        }
    };
    if have == Some(want) || have.is_none() {
        return false;
    }
    let t0 = std::time::Instant::now();
    let done = retrying(&format!("convert index vec of {uri}"), || {
        let ds = ds.clone();
        async move {
            let mut ds = at_newest(ds).await?;
            // An attempt whose reply was lost may have built it already.
            let Some((have, centroids)) = vec_model(&ds).await? else {
                return Ok(ds);
            };
            if have == Some(want) {
                return Ok(ds);
            }
            let ivf = lance_index::vector::ivf::IvfBuildParams::try_with_centroids(
                centroids.len(),
                Arc::new(centroids),
            )?;
            ds.create_index(
                &["vec"],
                IndexType::Vector,
                Some("vec".into()),
                &vec_params(want, ivf),
                true,
            )
            .await?;
            Ok(ds)
        }
    })
    .await;
    match done {
        Ok(d) => *ds = d,
        Err(e) => {
            eprintln!(
                "memstore: building index vec of {uri} again as {want} failed (left as it was): {e:#}"
            );
            return false;
        }
    }
    eprintln!(
        "memstore: built index vec of {uri} again as {want} (was {}) in {} ms",
        have.map_or("?".to_string(), |k| k.to_string()),
        t0.elapsed().as_millis()
    );
    true
}

/// The kind of `ds`'s vector index (None: one [`vec_params`] doesn't build) and its IVF centroids, as its first
/// segment has them (every segment of an index shares them); None without a vector index.
async fn vec_model(
    ds: &Dataset,
) -> Result<Option<(Option<VecKind>, arrow_array::FixedSizeListArray)>> {
    use lance::index::DatasetIndexInternalExt;
    use lance_index::vector::quantizer::Quantizer;
    let indices = ds.load_indices().await?;
    let Some(i) = indices.iter().find(|i| i.name == "vec") else {
        return Ok(None);
    };
    let index = ds
        .open_vector_index("vec", &i.uuid, &lance_index::metrics::NoOpMetricsCollector)
        .await?;
    let Some(centroids) = index.ivf_model().centroids.clone() else {
        return Ok(None);
    };
    let kind = match index.quantizer() {
        Quantizer::Scalar(_) => Some(VecKind::Sq),
        Quantizer::Rabit(q) => Some(VecKind::Rq(q.num_bits())),
        _ => None,
    };
    Ok(Some((kind, centroids)))
}

/// Splits the vector index's oversized IVF partitions, the nightly window's last step for a facts index
/// ([`tidy_night`]). A vector index keeps the centroids it was trained with when its part was small: every row
/// added since went to the nearest of them, and a merge keeps them. A production deployment's org facts (941k rows)
/// held 681k rows in one of 69 partitions, a team's 485k of 498k in one: a search probes every partition, so each
/// is one entry of the index cache, and that one weighed 1.05 GB (0.75 GB). Training the index again
/// (`create_index`) reads every row's vector and trains new centroids on a sample of them; a split reads only the
/// oversized partitions' rows and their neighbours'.
///
/// Lance's own optimize, with no count of segments to merge, splits each partition past 4 times its target
/// (8,192 rows for IVF_SQ, 4,096 for IVF_RQ) into partitions of about the target: new centroids for it trained on 256 of its rows
/// each, then its rows and its 64 nearest partitions' read again 32 MB of vectors at a time and assigned anew.
/// The SQ codes don't change and every partition is still probed, so a search finds the same rows at the same
/// distances (rows tied at one distance may come in another order). On 940k rows with 610k in one partition, one
/// pass took 24 s and peaked at 3.3-4.0 GB, most of it that partition read whole. An IVF_RQ index's moved rows are
/// quantized anew against their new centroids: on 116k rows with 96k in one partition, one pass took 3.3 s, peaked at
/// 0.68 GB and raised recall@15 from 0.917 to 0.967. The rows a split takes from the nearest partitions can leave
/// one of the new partitions oversized in turn, so it goes again, up to [`SPLIT_PASSES`] times. Partitions that
/// aren't oversized are left as they are (that optimize would otherwise join small ones): it runs only while the
/// largest partition holds more rows than Lance's own threshold (32,768 for IVF_SQ and 16,384 for IVF_RQ). A split that
/// fails is logged, not returned: the index stays as it was until the next night. Returns whether it split.
pub(crate) async fn split_lopsided(ds: &mut Dataset) -> Result<bool> {
    // Lance splits a partition past 4 times its kind's target: 8,192 rows for IVF_SQ, 4,096 for IVF_RQ.
    let target = match vec_model(ds).await?.and_then(|(kind, _)| kind) {
        Some(VecKind::Rq(_)) => IndexType::IvfRq,
        _ => IndexType::IvfSq,
    };
    let most = lance_index::MAX_PARTITION_SIZE_FACTOR * target.target_partition_size();
    let uri = ds.uri().to_string();
    let mut split = false;
    for pass in 1..=SPLIT_PASSES {
        let Some(before) = partition_rows(ds)
            .await?
            .filter(|(largest, ..)| *largest > most)
        else {
            break;
        };
        let t0 = std::time::Instant::now();
        let done = retrying(&format!("split index vec of {uri}"), || {
            let ds = ds.clone();
            async move {
                let mut ds = at_newest(ds).await?;
                // An attempt whose reply was lost may have split it already.
                if partition_rows(&ds)
                    .await?
                    .is_some_and(|(largest, ..)| largest > most)
                {
                    ds.optimize_indices(
                        &lance_index::optimize::OptimizeOptions::new()
                            .index_names(vec!["vec".into()]),
                    )
                    .await?;
                }
                Ok(ds)
            }
        })
        .await;
        // A failed split leaves the index as it was: the night's other work (the merges already committed, the
        // passages' tidy) goes on, and the next night tries again.
        match done {
            Ok(d) => *ds = d,
            Err(e) => {
                eprintln!("memstore: splitting index vec of {uri} failed (left as it was): {e:#}");
                break;
            }
        }
        split = true;
        let after = partition_rows(ds).await?.unwrap_or_default();
        eprintln!(
            "memstore: split index vec of {uri} (pass {pass}): largest partition {} of {} rows over {} partitions, \
             now {} of {} over {}, in {} ms",
            before.0,
            before.1,
            before.2,
            after.0,
            after.1,
            after.2,
            t0.elapsed().as_millis()
        );
    }
    Ok(split)
}
/// Most splits of a vector index's partitions a night ([`split_lopsided`]).
const SPLIT_PASSES: usize = 4;

/// The vector index's largest IVF partition, rows and partitions (the most of any segment's), as its segments'
/// metadata lists them; None without one.
async fn partition_rows(ds: &Dataset) -> Result<Option<(usize, usize, usize)>> {
    use lance::index::DatasetIndexInternalExt;
    let mut found = None;
    for i in ds.load_indices().await?.iter().filter(|i| i.name == "vec") {
        let index = ds
            .open_vector_index("vec", &i.uuid, &lance_index::metrics::NoOpMetricsCollector)
            .await?;
        let partitions = index.ivf_model().num_partitions();
        let sizes = (0..partitions).map(|p| index.partition_size(p));
        let (largest, rows) = sizes.fold((0, 0), |(l, r), n| (l.max(n), r + n));
        let (l, r, p) = found.get_or_insert((0, 0, 0));
        (*l, *r, *p) = (largest.max(*l), rows.max(*r), partitions.max(*p));
    }
    Ok(found)
}

/// The columns that tell one fact row of the index from another, and one passage row.
pub(crate) const FACT_KEY: &[&str] = &["data_file", "commit_id", "fact_id"];
pub(crate) const PASSAGE_KEY: &[&str] = &["data_file", "episode_id", "chunk"];

/// Drops every row of `ds` but the first that shares `key` with another: a copy written twice. Two updates
/// of one index that once ran at once both wrote the files new to them, and a production facts index
/// held 743k rows for 413k facts, every posting list nearly twice as long and a search's candidates spent on
/// copies. A passage update also once wrote an episode's passages for each of its rows in a file (an episode
/// written again is another row), and the nightly rewrite puts every row in one file: one production reindex wrote
/// 157k copies a night. Read once, the keys hashed (16 bytes a row), and the copies deleted by row id in
/// ranges. Returns how many went.
pub(crate) async fn drop_duplicates(ds: &mut Dataset, key: &[&str]) -> Result<usize> {
    use sha2::{Digest, Sha256};
    let mut scan = ds.scan();
    scan.with_row_id().project(key)?;
    let mut batches = scan.try_into_stream().await?;
    // Per key, the lowest row id seen; every other row of it is a copy.
    let mut first: HashMap<[u8; 16], u64> = HashMap::new();
    let mut copies: Vec<u64> = vec![];
    while let Some(b) = batches.try_next().await? {
        let ids = b
            .column_by_name("_rowid")
            .context("no _rowid")?
            .as_primitive::<arrow_array::types::UInt64Type>();
        let cols: Vec<&ArrayRef> = key
            .iter()
            .map(|k| b.column_by_name(k).context("no key column"))
            .collect::<Result<_>>()?;
        for i in 0..b.num_rows() {
            let mut h = Sha256::new();
            for c in &cols {
                match c.data_type() {
                    DataType::Int32 => h.update(
                        c.as_primitive::<arrow_array::types::Int32Type>()
                            .value(i)
                            .to_le_bytes(),
                    ),
                    _ => h.update(c.as_string::<i32>().value(i).as_bytes()),
                }
                h.update([0u8]);
            }
            let k: [u8; 16] = h.finalize()[..16].try_into()?;
            let id = ids.value(i);
            match first.entry(k) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(id);
                }
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    copies.push(id.max(*e.get()));
                    if id < *e.get() {
                        e.insert(id);
                    }
                }
            }
        }
    }
    if copies.is_empty() {
        return Ok(0);
    }
    let (n, uri) = (copies.len(), ds.uri().to_string());
    // Row ids are where the rows are in the version read, so no retry from a newer one: a write beside
    // this one (none on a server, which updates an index one update at a time) leaves the copies to the
    // next check.
    delete_row_ids(ds, copies)
        .await
        .with_context(|| format!("drop copies in {uri}"))?;
    eprintln!(
        "memstore: dropped {n} rows of {uri} written twice ({} rows left)",
        ds.count_rows(None).await?
    );
    Ok(n)
}

/// Deletes the versions of an index part that stopped being current more than
/// [`keep_versions_secs`] ago (an hour), and the files only they used: every update leaves one
/// behind, with the index files a compaction or merge replaced (a production facts index: 942 versions, 94
/// GB of index files over 2 GB of rows). Every update and tidy that changes a part records its new version in the
/// index manifest (in `dir`), and a server holding the index open opens the new versions once the manifest moves
/// on: it looks each staleness window a read comes in, and no read uses handles last found current longer ago than
/// [`serves_held`] (ten minutes at most, under half of this) without looking ([`recheck`]). So every version a
/// record of the last hour names, or the one before them did, is kept, with every version made since the oldest of
/// them. A snapshot's versions are tagged (`tag_versions`) and kept whatever their age. A reader that still meets a
/// dropped file opens the index again ([`reload_if_missing`]).
///
/// At most once in a third of that time per part ([`look_at_versions`]): to know which files go, Lance reads every
/// version there is, those it keeps too, so an index updated every few minutes read an hour's versions each time to
/// drop a few.
pub(crate) async fn drop_old_versions(ds: &Dataset, dir: &str, part: &str) {
    if look_at_versions(ds.uri(), keep_versions_secs() / 3) {
        drop_versions(ds, dir, part).await;
    }
}

/// Whether to look at the old versions of the dataset at `uri`: this process last did `every` seconds ago or longer,
/// or never. If so, this look counts from now.
fn look_at_versions(uri: &str, every: u64) -> bool {
    static LAST: std::sync::LazyLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> =
        std::sync::LazyLock::new(Default::default);
    let mut last = LAST.lock().unwrap();
    if last.get(uri).is_some_and(|t| t.elapsed().as_secs() < every) {
        return false;
    }
    last.insert(uri.to_string(), std::time::Instant::now());
    true
}

/// [`drop_old_versions`], now.
async fn drop_versions(ds: &Dataset, dir: &str, part: &str) {
    let keep = chrono::Duration::seconds(keep_versions_secs() as i64);
    let cutoff = (chrono::Utc::now() - keep).timestamp_micros();
    let records = match coverage(dir).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("memstore: old versions of {} kept: {e:#}", ds.uri());
            return;
        }
    };
    // The records readers may still be pinned to: those of the last hour, and the one current before them.
    let then = records
        .iter()
        .filter(|r| r.at < cutoff)
        .max_by_key(|r| r.at)
        .map(|r| r.at);
    let Some(oldest_read) = records
        .iter()
        .filter(|r| r.at >= cutoff || Some(r.at) == then)
        .filter_map(|r| r.versions.get(part).copied())
        .min()
    else {
        return;
    };
    let policy = lance::dataset::cleanup::CleanupPolicy {
        before_version: Some(oldest_read),
        // Tagged (a snapshot's) versions are kept and the rest go, rather than the whole cleanup refused.
        error_if_tagged_old_versions: false,
        ..Default::default()
    };
    match ds.cleanup_with_policy(policy).await {
        Ok(s) if s.old_versions > 0 => eprintln!(
            "memstore: dropped {} old versions of {} ({} MB)",
            s.old_versions,
            ds.uri(),
            s.bytes_removed >> 20
        ),
        Ok(_) => {}
        // Left for the next update: what failed to go is still unused.
        Err(e) => eprintln!("memstore: old versions of {} not dropped: {e:#}", ds.uri()),
    }
}

/// [`drop_old_versions`] after an update that had nothing to write, at most once an hour per part: an index
/// no longer updated would otherwise keep what it left behind before old versions were dropped (a
/// production facts index: 942 versions, 94 GB), and listing a part's files every round costs as much as an idle
/// update.
pub(crate) async fn drop_old_versions_idle(ds: &Dataset, dir: &str, part: &str) {
    if look_at_versions(ds.uri(), keep_versions_secs()) {
        drop_versions(ds, dir, part).await;
    }
}

async fn append_part(
    base: &str,
    scope: &Scope,
    part: Part,
    batches: Vec<RecordBatch>,
    schema: Arc<Schema>,
) -> Result<Option<Dataset>> {
    append_rows(&part.uri(base, scope), batches, schema).await
}

/// How far an index update got (`staged.lance`, beside the index's parts): per data file not marked yet,
/// how many of its rows are written (in the order the table reads them), and each part's version once they
/// were. An update writes a chunk of rows at a time ([`chunk_rows`]), commits it, then records it here, so
/// one that is interrupted (a failed upload, a killed process, a pod rolled out) is picked up by the next
/// after its last recorded chunk instead of reading and embedding everything again; with every row written,
/// the next goes straight to the indexes. Emptied once the update marks its files.
pub(crate) struct Progress {
    uri: String,
    written: HashMap<String, usize>,
    versions: BTreeMap<String, u64>,
}

fn progress_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("data_file", DataType::Utf8, false),
        Field::new("rows", DataType::Int64, false),
        // Each part's version after the chunk, as JSON.
        Field::new("versions", DataType::Utf8, false),
    ]))
}

/// What an update records in its progress, with the keys of both sides at 0 rows, once it has carried the index's
/// rows of the files a table rewrite replaced to the files that hold those rows now (`passages::carry`,
/// [`carry_facts`]); never a data file's key.
pub(crate) const CARRIED: &str = "carried";

/// Rows a chunk of an update writes.
pub(crate) fn chunk_rows() -> usize {
    crate::settings::fixed("index_chunk_rows", 5_000)
}

impl Progress {
    /// The progress recorded in the index directory `dir`; none without a `staged.lance`.
    pub(crate) async fn load(dir: &str) -> Result<Progress> {
        let mut p = Progress {
            uri: format!("{dir}/staged.lance"),
            written: HashMap::new(),
            versions: BTreeMap::new(),
        };
        let ds = match crate::search::open_ds(&p.uri).await {
            Ok(d) => d,
            Err(lance::Error::DatasetNotFound { .. }) => return Ok(p),
            Err(e) => return Err(e).with_context(|| format!("open {}", p.uri)),
        };
        let batches: Vec<RecordBatch> = ds.scan().try_into_stream().await?.try_collect().await?;
        for b in &batches {
            let (files, versions) = (
                crate::strings(b, "data_file"),
                crate::strings(b, "versions"),
            );
            let rows = b
                .column_by_name("rows")
                .context("staged.lance has no rows column")?
                .as_primitive::<arrow_array::types::Int64Type>();
            for i in 0..b.num_rows() {
                let n = p.written.entry(files[i].clone()).or_default();
                *n = (*n).max(rows.value(i) as usize);
                for (part, v) in serde_json::from_str::<BTreeMap<String, u64>>(&versions[i])? {
                    let at = p.versions.entry(part).or_default();
                    *at = (*at).max(v);
                }
            }
        }
        Ok(p)
    }

    /// Rows of `file` written by recorded chunks.
    pub(crate) fn written(&self, file: &str) -> usize {
        self.written.get(file).copied().unwrap_or(0)
    }

    /// Files with rows written by recorded chunks.
    pub(crate) fn files(&self) -> HashSet<String> {
        self.written.keys().cloned().collect()
    }

    /// Whether a recorded step carried the index's rows across a table rewrite ([`CARRIED`]).
    pub(crate) fn carried(&self) -> bool {
        self.written(CARRIED) > 0
    }

    /// Move each file's count to what `through` says without recording it: a chunk with nothing to write, its rows
    /// carried. The next recorded chunk records it with its own; an update stopped first looks at those rows again.
    pub(crate) fn skip(&mut self, through: &[(String, usize)]) {
        for (file, n) in through {
            self.written.insert(file.clone(), *n);
        }
    }

    /// Undo a chunk that was committed to some of the parts (`(name, uri)`) but not recorded: each part that
    /// gained fragments since the last recorded chunk goes back to the version recorded with it (made only
    /// of whole chunks, so of each file's first `written` rows). Without a recorded chunk there is nothing to
    /// undo: the update clears every file it is about to write.
    pub(crate) async fn roll_back(&self, parts: &[(&str, String)]) -> Result<()> {
        if self.written.is_empty() {
            return Ok(());
        }
        let newest = |d: &Dataset| d.fragments().iter().map(|f| f.id).max();
        for (name, uri) in parts {
            let Ok(ds) = crate::search::open_ds(uri).await else {
                continue;
            };
            let at = match self.versions.get(*name) {
                Some(v) => Some(ds.checkout_version(*v).await?),
                None => None,
            };
            if newest(&ds) <= at.as_ref().and_then(newest) {
                continue;
            }
            eprintln!("memstore: {uri}: undoing a chunk an interrupted update didn't record");
            retrying(&format!("roll back {uri}"), || {
                let (mut ds, at) = (ds.clone(), at.clone());
                async move {
                    match at {
                        // Made by that chunk: nothing in it was recorded.
                        None => {
                            ds.delete("true").await?;
                        }
                        Some(mut at) => at.restore().await?,
                    }
                    Ok(())
                }
            })
            .await?;
        }
        Ok(())
    }

    /// Record a committed chunk: `through` is how many rows of each of its files are written now, and
    /// `parts` the parts it wrote, whose versions are recorded with it.
    pub(crate) async fn record(
        &mut self,
        through: &[(String, usize)],
        parts: &[(&str, String)],
    ) -> Result<()> {
        for (name, uri) in parts {
            // An empty part may not exist yet. An unreadable version, though, would
            // let rollback undo recorded rows (including a carry whose source is gone).
            match crate::search::open_ds(uri).await {
                Ok(d) => {
                    self.versions.insert(name.to_string(), d.version().version);
                }
                Err(lance::Error::DatasetNotFound { .. }) if !self.versions.contains_key(*name) => {
                }
                Err(e) => return Err(e).with_context(|| format!("record progress of {uri}")),
            }
        }
        let versions = serde_json::to_string(&self.versions)?;
        let row = RecordBatch::try_new(
            progress_schema(),
            vec![
                Arc::new(StringArray::from_iter_values(through.iter().map(|t| &t.0))),
                Arc::new(Int64Array::from_iter_values(
                    through.iter().map(|t| t.1 as i64),
                )),
                Arc::new(StringArray::from_iter_values(
                    through.iter().map(|_| &versions),
                )),
            ],
        )?;
        append_rows(&self.uri, vec![row], progress_schema()).await?;
        for (file, n) in through {
            self.written.insert(file.clone(), *n);
        }
        Ok(())
    }

    /// Empty it, once the update has marked its files. Left behind (the update stopped in between), it
    /// names only marked files, which the next update ignores.
    pub(crate) async fn clear(&self) -> Result<()> {
        if let Ok(d) = crate::search::open_ds(&self.uri).await {
            drop_log_versions(&d).await;
            retrying(&format!("clear {}", self.uri), || {
                let d = d.clone();
                async move { Ok(at_newest(d).await?.delete("true").await?) }
            })
            .await?;
        }
        Ok(())
    }
}

/// Split files' rows (`(file, batches)`, skipping each one's first `written(file)` rows) into chunks of at
/// most `rows` rows, in order: each chunk a list of (file, some of its rows).
pub(crate) fn chunks<'a>(
    files: impl IntoIterator<Item = (&'a String, &'a [RecordBatch])>,
    written: impl Fn(&str) -> usize,
    rows: usize,
) -> Vec<Vec<(String, RecordBatch)>> {
    let (mut out, mut chunk, mut n) = (vec![], vec![], 0);
    for (file, batches) in files {
        let mut skip = written(file);
        for b in batches {
            let mut at = skip.min(b.num_rows());
            skip -= at;
            while at < b.num_rows() {
                let take = (rows - n).min(b.num_rows() - at);
                chunk.push((file.clone(), b.slice(at, take)));
                (at, n) = (at + take, n + take);
                if n == rows {
                    out.push(std::mem::take(&mut chunk));
                    n = 0;
                }
            }
        }
    }
    if !chunk.is_empty() {
        out.push(chunk);
    }
    out
}

/// How many rows of each file a chunk brings each file's count to, given the rows `written` before it.
pub(crate) fn through(
    chunk: &[(String, RecordBatch)],
    written: impl Fn(&str) -> usize,
) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = vec![];
    for (file, b) in chunk {
        match out.last_mut() {
            Some((f, n)) if f == file => *n += b.num_rows(),
            _ => out.push((file.clone(), written(file) + b.num_rows())),
        }
    }
    out
}

/// Whether `scope`'s fact index has a build to finish: rows an interrupted update wrote wait for the files they are of
/// to be marked ([`Progress`]), or the facts table holds at least a chunk ([`chunk_rows`]) of rows in files the index
/// doesn't mark (dropped by an erasure, or its files replaced by a rewrite). Until it is done, searches scan the rows
/// it lacks (31 to 65 s a search on a staging org of 650k facts), so housekeeping that holds the scope's index turn a
/// long while (a prune) waits for it. Reads the progress, the index's marks and the table's metadata, not its rows.
pub async fn build_waiting(store: &Store, scope: &Scope) -> Result<bool> {
    let base = store.index_base();
    let held = match open_part(base, scope, Part::Files).await? {
        Some(f) => covered(&f).await?,
        None => HashSet::new(),
    };
    // Progress naming only marked files is what an update left after marking them: nothing waits there.
    let progress = Progress::load(&base_uri(base, scope)).await?;
    if progress
        .files()
        .iter()
        .any(|k| k != CARRIED && !held.contains(k))
    {
        return Ok(true);
    }
    let Some(rows) = store.fact_file_rows(scope).await? else {
        return Ok(false);
    };
    let lacking: u64 = rows
        .iter()
        .filter(|(k, _)| !held.contains(*k))
        .map(|(_, n)| *n)
        .sum();
    Ok(lacking >= chunk_rows() as u64)
}

/// The indexes of a scope's fact index parts, by part, name and id: an index built again has a new id.
pub async fn index_segments(
    store: &Store,
    scope: &Scope,
) -> Result<std::collections::BTreeSet<(String, String, String)>> {
    let mut out = std::collections::BTreeSet::new();
    for (name, part) in [("open", Part::Open), ("closed", Part::Closed)] {
        if let Some(ds) = open_part(store.index_base(), scope, part).await? {
            for i in ds.load_indices().await?.iter() {
                out.insert((name.to_string(), i.name.clone(), i.uuid.to_string()));
            }
        }
    }
    Ok(out)
}

/// The index's columns a row's identity is read from ([`fact_identities`]), with its data file.
const FACT_IDENTITY: [&str; 19] = [
    "data_file",
    "commit_id",
    "fact_id",
    "entity",
    "predicate",
    "value",
    "sources",
    "quote",
    "entity_type",
    "value_type",
    "value_ref",
    "unit",
    "cite",
    "time_basis",
    "tags",
    "valid_from",
    "valid_to",
    "value_ts",
    "value_num",
];

/// Each row of `b` (a facts table batch, `sources` "source_episodes", or an index batch, "sources") by everything an
/// index row is made from ([`to_lance`]) but its data file: the fact, the commit that wrote it, its sources, times
/// and typed columns. A rewrite (a compaction, a merge of the facts' tail) copies rows as they are into new files,
/// so the same row has the same identity there; a row anything changed (its sources, its end) has another.
fn fact_identities(b: &RecordBatch, sources: &str) -> Vec<[u8; 16]> {
    use sha2::{Digest, Sha256};
    let texts = [
        "commit_id",
        "fact_id",
        "entity",
        "predicate",
        "value",
        sources,
        "quote",
        "entity_type",
        "value_type",
        "value_ref",
        "unit",
        "cite",
        "time_basis",
        "tags",
    ]
    .map(|c| crate::optional_strings(b, c));
    let times = ["valid_from", "valid_to", "value_ts"].map(|c| crate::optional_micros(b, c));
    let num = crate::optional_f64(b, "value_num");
    (0..b.num_rows())
        .map(|i| {
            let mut h = Sha256::new();
            for col in &texts {
                match &col[i] {
                    Some(t) => {
                        h.update([1]);
                        h.update((t.len() as u64).to_le_bytes());
                        h.update(t.as_bytes());
                    }
                    None => h.update([0]),
                }
            }
            for v in times
                .iter()
                .map(|c| c[i])
                .chain([num[i].map(|n| n.to_bits() as i64)])
            {
                match v {
                    Some(v) => {
                        h.update([1]);
                        h.update(v.to_le_bytes());
                    }
                    None => h.update([0]),
                }
            }
            h.finalize()[..16].try_into().unwrap()
        })
        .collect()
}

/// The rows of the files the index doesn't hold (`files`), by identity ([`fact_identities`]), with the file (its
/// place in `files`) holding each: those an update may carry index rows to ([`carry_facts`]). A row held twice (in
/// two files or in one) is left out: it is written from the table, once for each, as before.
fn fact_carry_targets(files: &[(String, Arc<Vec<RecordBatch>>)]) -> HashMap<[u8; 16], usize> {
    let (mut out, mut twice) = (HashMap::new(), HashSet::new());
    for (f, (_, batches)) in files.iter().enumerate() {
        // A slice at a time: the texts it decodes are let go before the next.
        for b in batches.iter() {
            for at in (0..b.num_rows()).step_by(8192) {
                let slice = b.slice(at, 8192.min(b.num_rows() - at));
                for row in fact_identities(&slice, "source_episodes") {
                    if out.insert(row, f).is_some() {
                        twice.insert(row);
                    }
                }
            }
        }
    }
    for row in twice {
        out.remove(&row);
    }
    out
}

/// Carry a part's index rows of the files a table rewrite replaced (`stale`: marked, and no longer the table's)
/// to the new files now holding the same table rows (`targets`, [`fact_carry_targets`]), instead of writing those
/// rows again from the table. A compaction copies every row as it is into a few new files, so every file is new
/// to the index, which used to read every row, take its vector back and write it again, every fact counting as
/// unindexed (searched in the tail) until it was done.
///
/// Only a row equal in every column it is indexed by to a row of a new file is carried, once: a row a rewrite left
/// out (an erasure's, a retraction's) or changed is in no target, so it keeps its replaced file's key, is cleared
/// with that file, and the changed one is written from the table. A carried row stays where it is: only its file
/// key is written again ([`rekey_facts_in_place`]), so the part's indexes (vector, text, keys) still cover it and
/// none is built again, as one was when carried rows were appended as new ones (for a large part, more memory than
/// the update had). Reads trust the rows once the update marks the new files, as rows it wrote. Rows an interrupted
/// carry already left under a new file's key are carried where they are, or moved under a replaced file's key to be
/// cleared with it. Nothing is carried into a part that is gone (dropped meanwhile). Returns the rows carried, by
/// identity, with their file.
async fn carry_facts(
    live: &str,
    stale: &[String],
    fresh: Arc<Vec<String>>,
    targets: Arc<HashMap<[u8; 16], usize>>,
) -> Result<HashMap<[u8; 16], usize>> {
    let state = Arc::new(std::sync::Mutex::new(FactsCarried::default()));
    // Each attempt starts again from the part as it is now: one whose commit went through though its reply was
    // lost left its rows under their new keys, which the next carries where they are; one whose commit lost to
    // another writer's left them as they were.
    retrying(&format!("carry rows into {live}"), || {
        let (targets, fresh, state) = (targets.clone(), fresh.clone(), state.clone());
        async move {
            let ds = match open_ds(live).await {
                Ok(d) => d,
                Err(lance::Error::DatasetNotFound { .. }) => return Ok(()),
                Err(e) => return Err(anyhow::Error::from(e).context(format!("open {live}"))),
            };
            *state.lock().unwrap() = FactsCarried::default();
            Ok(rekey_facts_in_place(ds, stale, &targets, &fresh, &state).await?)
        }
    })
    .await?;
    Ok(std::mem::take(&mut state.lock().unwrap().rows))
}

/// What [`carry_facts`] carried: the rows by identity with their file's place in `fresh`, and how many keys it
/// wrote again.
#[derive(Default)]
struct FactsCarried {
    rows: HashMap<[u8; 16], usize>,
    changed: usize,
}

/// Write again, in place, the file key of each live row of `ds` under a replaced (`stale`) or new (`fresh`) file:
/// a carried row's to its new file's, any other row's under a new file to the first replaced file's (cleared with
/// it), the rest left. One `DataReplacement` commit: fragments and row ids stay, so every index keeps covering them.
async fn rekey_facts_in_place(
    ds: Dataset,
    stale: &[String],
    targets: &HashMap<[u8; 16], usize>,
    fresh: &[String],
    state: &std::sync::Mutex<FactsCarried>,
) -> lance::Result<()> {
    use futures::StreamExt;
    // Where the live rows to look at are: fragment, then offset in it.
    let mut at: HashMap<u32, Vec<u32>> = HashMap::new();
    let keys: Vec<String> = stale.iter().chain(fresh.iter()).cloned().collect();
    for keys in keys.chunks(500) {
        let mut scan = ds.scan();
        scan.filter(&in_list(keys))?
            .project(&["data_file"])?
            .with_row_address();
        let mut rows = scan.try_into_stream().await?;
        while let Some(b) = rows.try_next().await? {
            let addr = b
                .column_by_name("_rowaddr")
                .ok_or_else(|| lance::Error::invalid_input("no row address"))?
                .as_primitive::<arrow_array::types::UInt64Type>();
            for a in addr.values() {
                at.entry((a >> 32) as u32).or_default().push(*a as u32);
            }
        }
    }
    if at.is_empty() {
        return Ok(());
    }
    let place: HashMap<&str, usize> = fresh
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    let key = ds.schema().project(&["data_file"])?;
    let read = ds.schema().project(&FACT_IDENTITY)?;
    let key_schema = Arc::new(arrow_schema::Schema::from(&key));
    let mut replacements = vec![];
    for fragment in ds.get_fragments() {
        let Some(offsets) = at.get_mut(&(fragment.id() as u32)) else {
            continue;
        };
        offsets.sort_unstable();
        let offsets = &*offsets;
        let n = fragment.physical_rows().await? as u64;
        let mut start = 0u32;
        // Index rows with their texts are some KB each (the vectors aren't read): a batch at a time.
        let keys = fragment
            .read_physical_slice(0..n, &read, 1024)
            .await?
            .buffered(1)
            .map(|b| {
                let b = b?;
                let first = start;
                start += b.num_rows() as u32;
                let live: Vec<bool> = (first..start)
                    .map(|i| offsets.binary_search(&i).is_ok())
                    .collect();
                let keys = rekey_facts(&b, &live, stale, targets, fresh, &place, state);
                RecordBatch::try_new(key_schema.clone(), vec![Arc::new(keys)])
                    .map_err(lance::Error::from)
            });
        let changed = state.lock().unwrap().changed;
        let written = fragment.write_columns(keys, &key).await?;
        // A fragment whose rows all keep their key (carried where they are) is left as it is.
        if state.lock().unwrap().changed > changed {
            replacements.push(written);
        }
    }
    if replacements.is_empty() {
        return Ok(());
    }
    let read_version = ds.version().version;
    lance::dataset::CommitBuilder::new(Arc::new(ds))
        .execute(lance::dataset::transaction::Transaction::new(
            read_version,
            lance::dataset::transaction::Operation::DataReplacement { replacements },
            None,
        ))
        .await?;
    Ok(())
}

/// The file key each row of `b` (a fragment's rows, `live` saying which aren't deleted) has once carried: a live row
/// under a replaced or new file's key that is a target carries to its file's key, each target once (a row already
/// under a new key only to its own file's); a live row under a new file's key that isn't carried goes under the
/// first replaced file's key, to be cleared with it; every other row keeps its key.
fn rekey_facts(
    b: &RecordBatch,
    live: &[bool],
    stale: &[String],
    targets: &HashMap<[u8; 16], usize>,
    fresh: &[String],
    place: &HashMap<&str, usize>,
    state: &std::sync::Mutex<FactsCarried>,
) -> StringArray {
    let mut state = state.lock().unwrap();
    let files = crate::strings(b, "data_file");
    let ids = fact_identities(b, "sources");
    let keys = files
        .iter()
        .zip(&ids)
        .zip(live)
        .map(|((file, row), &live)| {
            let at = place.get(file.as_str()).copied();
            if !live || (at.is_none() && !stale.iter().any(|k| k == file.as_str())) {
                return file.to_string();
            }
            let target = targets
                .get(row)
                .copied()
                .filter(|&f| at.is_none_or(|g| g == f))
                .filter(|&f| state.rows.insert(*row, f).is_none());
            match (target, at) {
                (Some(f), at) => {
                    state.changed += at.is_none() as usize;
                    fresh[f].clone()
                }
                (None, Some(_)) => {
                    state.changed += 1;
                    stale[0].clone()
                }
                (None, None) => file.to_string(),
            }
        });
    StringArray::from_iter_values(keys.collect::<Vec<_>>())
}

/// The rows (by identity, with their file's place in `fresh`) the parts hold under the files `fresh`: what an
/// update that carried rows to them ([`carry_facts`]) and then stopped left there, for the next to leave alone.
async fn facts_present(parts: &[Dataset], fresh: &[String]) -> Result<HashMap<[u8; 16], usize>> {
    let at: HashMap<&str, usize> = fresh
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    let mut out = HashMap::new();
    for ds in parts {
        for keys in fresh.chunks(500) {
            let mut scan = ds.scan();
            scan.filter(&in_list(keys))?.project(&FACT_IDENTITY)?;
            let mut batches = scan.try_into_stream().await?;
            while let Some(b) = batches.try_next().await? {
                let files = crate::strings(&b, "data_file");
                for (row, file) in fact_identities(&b, "sources").into_iter().zip(&files) {
                    if let Some(&f) = at.get(file.as_str()) {
                        out.insert(row, f);
                    }
                }
            }
        }
    }
    Ok(out)
}

/// The vectors a facts index update may reuse: those of the rows it clears ([`Reuse::of`]), and those an erasure
/// kept ([`keep_fact_vectors`]).
async fn reuse_facts(
    before: &[Dataset],
    clear: &[String],
    base: &str,
    scope: &Scope,
) -> Result<Reuse> {
    Reuse::of(before.to_vec(), clear)
        .await?
        .with_kept(base, scope)
        .await
}

/// Bring a scope's index up to date: drop rows of files no longer current, write the facts
/// table's unindexed data files into `open`/`closed` a chunk at a time ([`Progress`]), rebuild the
/// text and key indexes, then mark the files in `files` (the commit point of an index update).
/// Reads trust rows only of files `files` marks, so rows of an update in progress, or of one that
/// was interrupted, are never served. Returns (rows written, files marked).
pub async fn update(store: &Store, scope: &Scope) -> Result<(usize, usize)> {
    // A fenced store (a server's background work) stops between steps once it may no longer write.
    dropping::may_write(store, scope).await?;
    crate::workspace::check_index(store, scope).await?;
    // Named in a memory jump's line while it runs ([`crate::running`]), each step as it starts.
    let running = crate::running::running(format!("fact index of {scope}: update"));
    // The heads before the files are read: every commit reachable from them has its rows in those files.
    let heads = store.branch_heads(scope).await?;
    let base = store.index_base();
    let held = match open_part(base, scope, Part::Files).await? {
        Some(f) => covered(&f).await?,
        None => HashSet::new(),
    };
    let (current, files) = store.fact_files(scope, &held).await?;
    let parts =
        [("open", Part::Open), ("closed", Part::Closed)].map(|(n, p)| (n, p.uri(base, scope)));
    let mut progress = Progress::load(&base_uri(base, scope)).await?;
    progress.roll_back(&parts).await?;
    let resumed: usize = files.iter().map(|(k, _)| progress.written(k)).sum();
    if resumed > 0 {
        eprintln!(
            "memstore: index of {}: resuming an interrupted update, {resumed} rows already written",
            scope.namespace()
        );
    }
    // Files the index marks that a table rewrite replaced (a compaction, a merge of the tail; or a file that gained
    // deletes): their rows are carried to the files that hold the same rows now ([`carry_facts`]) rather than
    // written again, when no earlier update is to be resumed.
    let replaced: Vec<String> = held
        .iter()
        .filter(|k| !current.contains(*k))
        .cloned()
        .collect();
    let carrying = progress.files().is_empty() && !replaced.is_empty() && !files.is_empty();
    // Rows of files that are gone or gained deletes must leave the index. Rows of files about
    // to be added are cleared too, unless a recorded chunk wrote them (or carried rows to them), so an update
    // that was interrupted before it recorded any is redone without duplicates; a carry clears those itself, or
    // carries them where they are ([`carry_facts`]).
    let mut clear: Vec<String> = held
        .iter()
        .chain(&progress.files())
        .filter(|k| !current.contains(*k))
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let stale = clear.len();
    clear.extend(
        files
            .iter()
            .filter(|(k, _)| !carrying && progress.written(k) == 0 && !progress.carried())
            .map(|(k, _)| k.clone()),
    );
    // The parts as they were before the clear below: what rows are carried from, and where the vectors of the rows
    // about to be cleared are (`Reuse`: a rewritten or re-added file mostly carries the same facts). Only needed
    // when there are files to write.
    let (mut open_before, mut closed_before) = (None, None);
    if !files.is_empty() {
        open_before = open_part(base, scope, Part::Open).await?;
        closed_before = open_part(base, scope, Part::Closed).await?;
    }
    let before: Vec<Dataset> = open_before.iter().chain(&closed_before).cloned().collect();
    // Carrying, most rows need no vector: found only once a chunk has rows to write. The vectors an erasure kept
    // (`keep_fact_vectors`) serve the texts the parts don't hold.
    let mut reuse = match carrying {
        true => None,
        false => Some(reuse_facts(&before, &clear, base, scope).await?),
    };
    let fresh: Vec<String> = files.iter().map(|(k, _)| k.clone()).collect();
    let place: HashMap<&str, usize> = fresh
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    // The rows whose index rows are carried, by identity, with their file's place in `fresh`.
    let mut carried: HashMap<[u8; 16], usize> = HashMap::new();
    if carrying {
        let t = std::time::Instant::now();
        let (targets, fresh) = (
            Arc::new(fact_carry_targets(&files)),
            Arc::new(fresh.clone()),
        );
        dropping::may_write(store, scope).await?;
        let mut failed = None;
        // In each part as it is (a part that isn't there has nothing to carry).
        for part in [Part::Open, Part::Closed] {
            match carry_facts(
                &part.uri(base, scope),
                &replaced,
                fresh.clone(),
                targets.clone(),
            )
            .await
            {
                Ok(c) => carried.extend(c),
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        // The index dropped while its rows were carried (an erasure: its marks are gone), whether the carry got
        // through or not: whatever was carried is deleted with the parts it would have made again, and the update
        // stops; the next builds the index from the table.
        if open_part(base, scope, Part::Files).await?.is_none() {
            for part in [Part::Open, Part::Closed] {
                remove_dir(&part.uri(base, scope)).await?;
            }
            anyhow::bail!(
                "index of {}: dropped while its rows were carried; what was carried is deleted, and the next update \
                 builds it again",
                scope.namespace()
            );
        }
        if let Some(e) = failed {
            return Err(e);
        }
        // Both sides recorded, as a passage carry does: a later chunk's rollback can bring the replaced files' rows back
        // after their marks are gone, and another rewrite can replace the new files before this update marks them.
        // Either way the next update clears what this one carried (files it records and the table no longer holds).
        let sides: Vec<String> = replaced.iter().chain(fresh.iter()).cloned().collect();
        passages::record_carry(&mut progress, &parts, &sides, carried.len()).await?;
        eprintln!(
            "memstore: index of {}: carried {} of {} rows from {} replaced files to {} new ones in {} ms",
            scope.namespace(),
            carried.len(),
            files
                .iter()
                .flat_map(|(_, b)| b.iter())
                .map(|b| b.num_rows())
                .sum::<usize>(),
            replaced.len(),
            fresh.len(),
            t.elapsed().as_millis()
        );
    }
    if !clear.is_empty() {
        dropping::may_write(store, scope).await?;
        for part in PARTS {
            if let Some(d) = open_part(base, scope, part).await? {
                retrying(&format!("clear {}", part.uri(base, scope)), || {
                    let d = d.clone();
                    let filter = in_list(&clear);
                    async move {
                        let mut d = at_newest(d).await?;
                        if matches!(part, Part::Files) {
                            d = identified(d).await?;
                        }
                        Ok(d.delete(&filter).await?)
                    }
                })
                .await?;
            }
        }
    }
    // Rows written twice (two updates that once ran at once both wrote a file): the index holds more rows
    // than the table's metadata counts for the files it covers and the rows an interrupted update wrote,
    // and the copies go. The counts are free each round; only a surplus reads the keys.
    if let Some(rows) = store.fact_file_rows(scope).await? {
        let bound: Option<u64> = held
            .iter()
            .filter(|k| current.contains(*k))
            .map(|k| rows.get(k).copied())
            .sum::<Option<u64>>()
            .map(|n| n + resumed as u64 + progress.written(CARRIED) as u64);
        let mut indexed = 0;
        for part in [Part::Open, Part::Closed] {
            if let Some(d) = open_part(base, scope, part).await? {
                indexed += d.count_rows(None).await? as u64;
            }
        }
        // A surplus a look found no copies in (the table's counts can be short) isn't looked into again for a
        // day: the keys of a large index take a while to read.
        static NONE_FOUND: std::sync::LazyLock<
            std::sync::Mutex<HashMap<String, std::time::Instant>>,
        > = std::sync::LazyLock::new(Default::default);
        let dir = base_uri(base, scope);
        let looked = NONE_FOUND
            .lock()
            .unwrap()
            .get(&dir)
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(86_400));
        if let Some(bound) = bound
            && indexed > bound
            && !looked
        {
            eprintln!(
                "memstore: index of {}: {indexed} rows for at most {bound} facts, looking for rows written twice",
                scope.namespace()
            );
            running.step(format!("fact index of {scope}: rows written twice"));
            dropping::may_write(store, scope).await?;
            let mut dropped = 0;
            for part in [Part::Open, Part::Closed] {
                if let Some(mut d) = open_part(base, scope, part).await? {
                    dropped += drop_duplicates(&mut d, FACT_KEY).await?;
                }
            }
            if dropped == 0 {
                NONE_FOUND
                    .lock()
                    .unwrap()
                    .insert(dir.clone(), std::time::Instant::now());
            } else {
                drop_open(|k| k == dir);
            }
        }
    }
    if files.is_empty() && stale == 0 {
        running.step(format!("fact index of {scope}: old versions"));
        let now = clear_unlisted(store, scope).await?;
        record_facts_coverage(store, scope, heads).await?;
        let dir = base_uri(base, scope);
        for (ds, name) in now.iter().zip(["open", "closed", "files"]) {
            if let Some(ds) = ds {
                drop_old_versions_idle(ds, &dir, name).await;
            }
        }
        return Ok((0, 0));
    }
    running.step(format!("fact index of {scope}: write"));
    let total: usize = files
        .iter()
        .flat_map(|(_, b)| b.iter())
        .map(|b| b.num_rows())
        .sum();
    if !carrying && progress.carried() {
        carried = facts_present(&before, &fresh).await?;
    }
    let (mut n_rows, mut reused) = (0, 0);
    for chunk in chunks(
        files.iter().map(|(k, b)| (k, b.as_slice())),
        |k| progress.written(k),
        chunk_rows(),
    ) {
        // Split on the stored `valid_to` alone. A closure (`fact_closures`) or a newer version ends a
        // fact only for readers who can see that evidence, and current reads skip `closed`, so moving
        // such a row there would hide it from everyone else too. Those rows stay in `open`, and reads
        // apply closures and supersession per reader.
        let (mut open_rows, mut closed_rows) = (vec![], vec![]);
        for (file, b) in &chunk {
            // The rows whose index rows were carried are left out.
            let b = match carried.is_empty() {
                true => b.clone(),
                false => {
                    let f = place[file.as_str()];
                    let keep = arrow_array::BooleanArray::from_iter(
                        fact_identities(b, "source_episodes")
                            .iter()
                            .map(|row| Some(carried.get(row) != Some(&f))),
                    );
                    arrow_select::filter::filter_record_batch(b, &keep)?
                }
            };
            if b.num_rows() == 0 {
                continue;
            }
            if reuse.is_none() {
                reuse = Some(reuse_facts(&before, &clear, base, scope).await?);
            }
            let (l, n) = to_lance(store, scope, file, &b, reuse.as_ref().unwrap()).await?;
            reused += n;
            let is_open = arrow_array::BooleanArray::from_iter(
                (0..l.num_rows()).map(|i| Some(l.column(7).is_null(i))),
            );
            let not_open = arrow_arith::boolean::not(&is_open)?;
            open_rows.push(arrow_select::filter::filter_record_batch(&l, &is_open)?);
            closed_rows.push(arrow_select::filter::filter_record_batch(&l, &not_open)?);
            n_rows += b.num_rows();
        }
        // Every row carried: nothing to write.
        if open_rows.is_empty() {
            progress.skip(&through(&chunk, |k| progress.written(k)));
            continue;
        }
        dropping::may_write(store, scope).await?;
        append_part(base, scope, Part::Open, open_rows, lance_schema()).await?;
        append_part(base, scope, Part::Closed, closed_rows, lance_schema()).await?;
        let through = through(&chunk, |k| progress.written(k));
        progress.record(&through, &parts).await?;
        eprintln!(
            "memstore: index of {}: wrote {} of {total} rows ({reused} with the vectors they had)",
            scope.namespace(),
            resumed + n_rows
        );
    }
    dropping::may_write(store, scope).await?;
    running.step(format!("fact index of {scope}: indexes"));
    let open = open_part(base, scope, Part::Open).await?;
    let closed = open_part(base, scope, Part::Closed).await?;
    for (ds, time_cols) in [(open, false), (closed, true)] {
        let Some(mut ds) = ds else { continue };
        // New rows go into delta indexes beside the existing ones (`build_index`); a scope with no index yet
        // gets a full build.
        for (col, _, _) in FTS_FIELDS {
            build_index(
                &mut ds,
                &[col],
                IndexType::Inverted,
                col,
                &fts_build(fts_params(matches!(col, "t_value" | "t_quote"))),
            )
            .await?;
        }
        // Small parts are searched by a flat scan of their embeddings; past VEC_INDEX_ROWS that
        // scan dominates search time, so the part gets a vector index (see `vec_index`).
        let rows = ds.count_rows(None).await?;
        if rows >= VEC_INDEX_ROWS {
            build_index(
                &mut ds,
                &["vec"],
                IndexType::Vector,
                "vec",
                &vec_index(rows),
            )
            .await?;
        }
        // Key lookups and filters: BTree for ids, numbers and times, Bitmap for the few
        // distinct types and predicates.
        let mut btree = vec![
            "fact_id",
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
                build_index(
                    &mut ds,
                    &[col],
                    index_type,
                    col,
                    &ScalarIndexParams::for_builtin(kind.clone()),
                )
                .await?;
            }
        }
        tidy(&mut ds, Tidy::Update).await?;
    }
    let marks = RecordBatch::try_new(
        files_schema(),
        vec![Arc::new(StringArray::from_iter_values(
            files.iter().map(|(k, _)| k.as_str()),
        ))],
    )?;
    running.step(format!("fact index of {scope}: marks and old versions"));
    join_marks(store, scope, &Part::Files.uri(base, scope)).await?;
    // The mark is the commit: not once a delete of this index began, however long the steps before it took.
    dropping::may_write(store, scope).await?;
    append_part(base, scope, Part::Files, vec![marks], files_schema()).await?;
    progress.clear().await?;
    let now = clear_unlisted(store, scope).await?;
    let dir = base_uri(base, scope);
    drop_open(|k| k == dir);
    record_facts_coverage(store, scope, heads).await?;
    // The index holds every fact again: the vectors an erasure kept for it go, unless another erasure kept more since
    // (it dropped this index again, and the next update reads them).
    if let Some(v) = reuse.as_ref().and_then(Reuse::kept_version) {
        let uri = kept_uri(base, &scope.namespace());
        if open_ds(&uri).await.is_ok_and(|d| written(&d) == v) {
            delete_tree(&uri).await?;
        }
    }
    for (ds, name) in now.iter().zip(["open", "closed", "files"]) {
        if let Some(ds) = ds {
            drop_old_versions(ds, &dir, name).await;
        }
    }
    Ok((n_rows, files.len()))
}

/// Delete the rows of data files the table doesn't have ([`unlisted`]). Returns the parts as they are then: `open`,
/// `closed` and `files`.
async fn clear_unlisted(store: &Store, scope: &Scope) -> Result<[Option<Dataset>; 3]> {
    let base = store.index_base();
    let [open, closed] = [Part::Open, Part::Closed].map(|p| p.uri(base, scope));
    let now = async || {
        anyhow::Ok([
            open_part(base, scope, Part::Open).await?,
            open_part(base, scope, Part::Closed).await?,
            open_part(base, scope, Part::Files).await?,
        ])
    };
    let parts = now().await?;
    let at = (&*base_uri(base, scope), &parts[2]);
    let rows = [(&*open, &parts[0]), (&*closed, &parts[1])];
    let found = unlisted::find(store, scope, at, &rows, crate::FACTS).await?;
    if found.is_empty() {
        return Ok(parts);
    }
    for u in found {
        passages::clear_keys(&u.uri, false, &u.files).await?;
    }
    now().await
}

/// Record in the facts index's manifest that it covers `heads`, with its parts' versions.
async fn record_facts_coverage(
    store: &Store,
    scope: &Scope,
    heads: BTreeMap<String, Vec<String>>,
) -> Result<()> {
    let base = store.index_base();
    let mut versions = BTreeMap::new();
    for (part, name) in [
        (Part::Open, "open"),
        (Part::Closed, "closed"),
        (Part::Files, "files"),
    ] {
        if let Some(d) = open_part(base, scope, part).await? {
            versions.insert(name.to_string(), d.version().version);
        }
    }
    record_coverage(&base_uri(base, scope), heads, versions, config()).await
}

/// A fact column a filter can test. Not its end: a row has only the one it was written with ([`crate::Vis::valid_to`]).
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
    /// The (entity, predicate) key column (see [`Key::Entity`]), BTree-indexed.
    EKey,
    /// The fact's tags as `,a,b,`: a tag is matched whole with `Contains(Tags, ",tag,")`.
    Tags,
    /// The fact's id, BTree-indexed.
    FactId,
    /// The episodes a fact cites as `a,b` (not indexed): an episode is matched with `Contains(Sources, id)`.
    Sources,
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
            Col::EKey => "`ekey`",
            Col::Tags => "`tags`",
            Col::FactId => "`fact_id`",
            Col::Sources => "`sources`",
        }
    }

    fn of(self, f: &Fact) -> Option<Lit> {
        match self {
            Col::Entity => Some(Lit::Str(f.entity.to_string())),
            Col::EntityType => f.entity_type.as_deref().map(|t| Lit::Str(t.into())),
            Col::Predicate => Some(Lit::Str(f.predicate.to_string())),
            Col::Value => Some(Lit::Str(f.value.clone())),
            Col::ValueNum => f.value_num().map(Lit::Num),
            Col::ValueTs => f.value_ts().map(Lit::Int),
            Col::ValueRef => f.value_ref.as_deref().map(|r| Lit::Str(r.into())),
            Col::ValidFrom => Some(Lit::Int(f.valid_from)),
            Col::EKey => Some(Lit::Str(Key::Entity(&f.entity, &f.predicate).text())),
            Col::Tags => crate::tags_column(&f.tags).map(Lit::Str),
            Col::FactId => Some(Lit::Str(f.fact_id.to_string())),
            Col::Sources => Some(Lit::Str(f.source_episodes.join(","))),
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
    /// The fact cites one of these episodes (an episode type's, say). Checked in memory only: its SQL
    /// is `true`, so the index prefilters nothing for it and the fetch loop grows until enough match.
    Cites(Cited),
}

/// The episodes a [`Filter::Cites`] names, under a label for what they are (`slack_thread`). The label is the
/// filter's identity: it prints as the label alone, so a search's cursor still names the same search after
/// an episode of the type arrives, and printing it doesn't spell out every id.
#[derive(Clone, PartialEq)]
pub struct Cited {
    pub label: String,
    pub ids: std::sync::Arc<std::collections::BTreeSet<String>>,
}

impl std::fmt::Debug for Cited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cited({:?})", self.label)
    }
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
            // NOT of a check SQL can't make would be stricter than the in-memory one: prefilter nothing.
            Filter::Not(f) if !f.sql_exact() => "true".into(),
            Filter::Not(f) => format!("NOT ({})", f.to_sql()),
            Filter::Cites(_) => "true".into(),
        }
    }

    /// Whether [`Filter::to_sql`] says exactly what the in-memory check does (not only something looser).
    fn sql_exact(&self) -> bool {
        match self {
            // LIKE treats `_` and `%` as wildcards, and SQL's lower() needn't agree with Rust's past ASCII.
            Filter::Cites(_) | Filter::Contains(..) => false,
            Filter::And(fs) | Filter::Or(fs) => fs.iter().all(Filter::sql_exact),
            Filter::Not(f) => f.sql_exact(),
            _ => true,
        }
    }

    pub fn matches(&self, f: &Fact) -> bool {
        self.matches_with(&|c| c.of(f))
    }

    /// Whether a row matches, its columns given by `col` (none for a null one), as [`Filter::matches`]
    /// checks a fact.
    pub fn matches_with(&self, col: &dyn Fn(Col) -> Option<Lit>) -> bool {
        self.eval(col) == Some(true)
    }

    /// SQL semantics: a comparison with a null column is unknown (None), and NOT unknown is too.
    fn eval(&self, col: &dyn Fn(Col) -> Option<Lit>) -> Option<bool> {
        use std::cmp::Ordering::*;
        match self {
            Filter::Eq(c, l) => Some(col(*c)?.cmp(l)? == Equal),
            Filter::In(c, ls) => {
                let v = col(*c)?;
                Some(ls.iter().any(|l| v.cmp(l) == Some(Equal)))
            }
            Filter::Cmp(c, op, l) => {
                let o = col(*c)?.cmp(l)?;
                Some(match op {
                    Op::Ne => o != Equal,
                    Op::Lt => o == Less,
                    Op::Le => o != Greater,
                    Op::Gt => o == Greater,
                    Op::Ge => o != Less,
                })
            }
            Filter::Null(c) => Some(col(*c).is_none()),
            Filter::NotNull(c) => Some(col(*c).is_some()),
            Filter::Contains(c, s) => match col(*c)? {
                Lit::Str(v) => Some(v.to_lowercase().contains(&s.to_lowercase())),
                _ => None,
            },
            Filter::And(fs) => {
                let mut unknown = false;
                for x in fs {
                    match x.eval(col) {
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
                    match x.eval(col) {
                        Some(true) => return Some(true),
                        None => unknown = true,
                        Some(false) => {}
                    }
                }
                (!unknown).then_some(false)
            }
            Filter::Not(x) => x.eval(col).map(|b| !b),
            Filter::Cites(c) => match col(Col::Sources)? {
                Lit::Str(v) => Some(v.split(',').any(|e| c.ids.contains(e))),
                _ => None,
            },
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
    "unit",
    "cite",
    "time_basis",
    "tags",
];

/// A fact row of an index part, decoded: its data file, commit, the fact and its embedding. The data file and commit
/// are held once per batch decoded, and the fact is shared with the facts table's decoded rows when they hold the same
/// row ([`crate::fact_rows::share`]), so a row is four pointers: what a part held whole keeps of each row
/// ([`rows::RowCache::hold`]), and what a copy of one handed to a read costs.
#[derive(Clone)]
struct FactRow {
    file: crate::SharedStr,
    commit: crate::SharedStr,
    fact: Arc<Fact>,
    /// Shared with [`FACT_VECS`], never copied.
    vec: Option<Arc<Vec<f32>>>,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Option<FactRow>>() == 32);

struct PreparedRow {
    // Keep the allocation alive: a later row must never reuse this cache key's address.
    _row: Arc<FactRow>,
    matched: Option<usize>,
    keyword_distance: Option<Option<f32>>,
}

/// One ranking pass's preparation, shared across its lists. Fact IDs alone are not row identities:
/// different physical rows with the same ID may carry different commits or contents.
#[derive(Default)]
struct PreparedCandidates(HashMap<usize, PreparedRow>);

impl PreparedCandidates {
    fn for_list(
        &mut self,
        row: &Arc<FactRow>,
        query: &[f32],
        keyword: bool,
        distance: Option<f32>,
        known: Option<f32>,
        prepare: impl FnOnce(&Fact, &str) -> Option<usize>,
    ) -> Option<(usize, Option<f32>)> {
        let cached = self
            .0
            .entry(Arc::as_ptr(row) as usize)
            .or_insert_with(|| PreparedRow {
                _row: row.clone(),
                matched: prepare(&row.fact, &row.commit),
                keyword_distance: None,
            });
        let matched = cached.matched?;
        let distance = if keyword {
            *cached.keyword_distance.get_or_insert_with(|| {
                // From the part's vector index when it was asked ([`index_distances`]); else from the stored
                // embedding. No query vector (empty: the embedder failed), no distance.
                if known.is_some() {
                    return known;
                }
                row.vec.as_ref().filter(|_| !query.is_empty()).map(|e| {
                    e.iter()
                        .zip(query.iter())
                        .map(|(a, b)| (a - b) * (a - b))
                        .sum()
                })
            })
        } else {
            distance
        };
        Some((matched, distance))
    }
}

#[cfg(test)]
mod candidate_tests;

/// The embeddings of index rows (see [`rows`]) a search's keyword lists named: a keyword hit is scored by vector from
/// its stored embedding. The rest of such a row comes from [`KEYED_ROWS`], so only this one column is read from
/// storage for it (a take reads each column apart: on a production deployment a take of every column cost about what
/// one without the embedding did). 6 KB each at 1536 dimensions, so at most a few hundred MB
/// (these rows at 6 KB, or 3% of the container's memory if that is less: [`rows_cap`]).
const FACT_ROWS_MAX: usize = 100_000;

static FACT_VECS: std::sync::LazyLock<rows::RowCache<Vec<f32>>> = std::sync::LazyLock::new(|| {
    let (rows, bytes) = rows_cap(FACT_ROWS_MAX, 6 << 10, 0.03);
    rows::RowCache::new(rows, bytes, |v| std::mem::size_of_val(v.as_slice()) + 72)
});

/// Whether a search's keyword hits in an index part are scored by vector from the part's vector index rather than
/// from their stored embeddings: only a part with a vector index.
/// Reading 300 hits' embeddings from object storage took 0.3-0.8 s of a search on a fresh staging pod; the index holds
/// every row's vector (one byte a dimension) in memory, and a search over just those rows takes tens of ms. Its
/// distances are within about 0.003 of the exact ones, and are what the vector list ranks by already.
async fn vectors_by_index(ds: &Dataset) -> bool {
    let Some(field) = ds.schema().field("vec").map(|f| f.id) else {
        return false;
    };
    ds.load_indices()
        .await
        .is_ok_and(|ix| ix.iter().any(|i| i.fields.contains(&field)))
}

/// The squared distance from `q` of each row `ids` of index part `ds`, by its vector index ([`vectors_by_index`]):
/// a vector search over just those rows. A row it doesn't answer for is scored from its stored embedding.
async fn index_distances(
    ds: &Dataset,
    ids: &HashSet<u64>,
    q: &Float32Array,
) -> Result<(HashMap<u64, f32>, usize)> {
    if ids.is_empty() {
        return Ok((HashMap::new(), 0));
    }
    let list = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    let by_index = async {
        let mut scan = ds.scan();
        scan.filter(&format!("_rowid IN ({list})"))?.prefilter(true);
        probe(scan.nearest("vec", q, ids.len())?);
        rows::ids(scan).await
    };
    let mut out: HashMap<u64, f32> = match by_index.await {
        Ok(mut found) => {
            // The index's estimates replaced by the stored vectors' distances, as the vector list's are.
            rerank::exact(ds, "vec", q, &mut found, None).await;
            found
                .into_iter()
                .filter_map(|(id, d)| d.map(|d| (id, d)))
                .collect()
        }
        Err(e) => {
            eprintln!("memstore: keyword hits scored from their embeddings (vector index: {e:#})");
            HashMap::new()
        }
    };
    let missing: Vec<u64> = ids
        .iter()
        .filter(|id| !out.contains_key(id))
        .copied()
        .collect();
    let read = missing.len();
    if !missing.is_empty() {
        let (vecs, _) = FACT_VECS
            .get_counted(ds, &missing, &["vec"], decode_vecs)
            .await?;
        for (id, v) in missing.into_iter().zip(vecs) {
            let d = v
                .iter()
                .zip(q.values().iter())
                .map(|(a, b)| (a - b) * (a - b))
                .sum();
            out.insert(id, d);
        }
    }
    Ok((out, read))
}

fn decode_vecs(b: &RecordBatch) -> Result<Vec<Vec<f32>>> {
    let vs = b
        .column_by_name("vec")
        .map(|c| c.as_fixed_size_list().clone())
        .ok_or_else(|| anyhow::anyhow!("no vec in an index take"))?;
    Ok((0..b.num_rows())
        .map(|i| {
            vs.value(i)
                .as_primitive::<arrow_array::types::Float32Type>()
                .values()
                .to_vec()
        })
        .collect())
}

/// The bytes a decoded fact row takes in memory, about (its fact's strings and lists, the fact, and the row itself; its
/// data file and commit are each held once for many rows). A fact shared with the facts table's decoded rows is
/// counted here in full, and not there ([`crate::fact_rows`]), so that it counts once.
fn row_bytes(r: &FactRow) -> usize {
    held_row_bytes(r)
        + r.vec.as_ref().map_or(0, |v| v.capacity() * 4)
        // The row's Arc and its map entry.
        + 16 + 32
}

/// [`row_bytes`] of a row held whole ([`rows::RowCache::hold`]): kept in place, with no embedding.
fn held_row_bytes(r: &FactRow) -> usize {
    std::mem::size_of::<Option<FactRow>>() + crate::fact_rows::fact_heap_bytes(&r.fact)
}

/// The most bytes of index rows held whole in memory ([`KEYED_ROWS`], `rows::RowCache::hold`):
/// 1 GiB, or a tenth of the container's memory if that is less. Rows without their embedding, about 1 KB each: a
/// production deployment's 530k facts take about half a GB.
fn resident_budget() -> usize {
    static BUDGET: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| crate::metrics::sized(1 << 30, 0.1));
    *BUDGET
}

/// Hold `ds`'s rows (without their embedding) in memory, in the background: see [`KEYED_ROWS`].
fn hold_rows(ds: &Dataset) {
    KEYED_ROWS.hold_later(
        ds,
        FACT_COLUMNS,
        decode_rows,
        held_row_bytes,
        |r| &r.fact.source_episodes[..],
        resident_budget(),
    );
}

fn decode_rows(b: &RecordBatch) -> Result<Vec<FactRow>> {
    // Each data file once for the batch: a row's is its whole key (path and delete files).
    let mut files: HashMap<String, crate::SharedStr> = HashMap::new();
    let file: Vec<crate::SharedStr> = crate::strings(b, "data_file")
        .into_iter()
        .map(|f| match files.get(&f) {
            Some(held) => held.clone(),
            None => {
                let held = crate::SharedStr::from(f.as_str());
                files.insert(f, held.clone());
                held
            }
        })
        .collect();
    let vecs = b
        .column_by_name("vec")
        .map(|c| c.as_fixed_size_list().clone());
    let (rows, _) = crate::fact_rows::share(crate::decode_facts(b, "sources"));
    // Each commit once for the batch, as `share` holds them.
    let mut commits: HashMap<*const u8, crate::SharedStr> = HashMap::new();
    Ok(rows
        .into_iter()
        .enumerate()
        .map(|(i, (commit, fact))| FactRow {
            file: file[i].clone(),
            commit: commits
                .entry(commit.as_ptr())
                .or_insert_with(|| crate::SharedStr::from(&*commit))
                .clone(),
            fact,
            vec: vecs.as_ref().map(|vs| {
                Arc::new(
                    vs.value(i)
                        .as_primitive::<arrow_array::types::Float32Type>()
                        .values()
                        .to_vec(),
                )
            }),
        })
        .collect())
}

/// Fact rows read by an entity's, a key's or some facts' ids ([`keyed`] scans, [`key_lookup`]), and a search's
/// candidates (the rows a ranked list names, [`ranked`]), without the embedding: a search's groups read every fact of
/// their entities, thousands for a big deal, and the embedding, which only ranking uses, is most of a row (a few KB
/// of about 4). About 1 KB each, so at most a few hundred MB (these rows at 1 KB, or 2% of the container's
/// memory if that is less: [`rows_cap`]).
///
/// Each index part a read reaches is also held whole ([`hold_rows`], within [`resident_budget`]): its fragments read
/// once, in order, in the background, and then every row of the part is answered from memory. A search's rows are a
/// few hundred scattered over the whole index, so a cache of the rows read before missed nearly all of them: on a
/// production deployment (530k facts) a search took 500-600 rows from storage in 0.5-3 s, more on a busy server.
/// These are raw index rows, as they are in storage, before any reader's visibility: every read still filters them by
/// the current files and the reader exactly as before (`current`, [`crate::Vis::allows`]). A fragment that leaves the
/// part (compacted, rewritten) is dropped from memory, and rows deleted from a held fragment are dropped from it, at the
/// next hold; deleting an index clears it all ([`forget_cached`]).
const KEYED_ROWS_MAX: usize = 200_000;

static KEYED_ROWS: std::sync::LazyLock<rows::RowCache<FactRow>> = std::sync::LazyLock::new(|| {
    let (rows, bytes) = rows_cap(KEYED_ROWS_MAX, 1 << 10, 0.02);
    rows::RowCache::new(rows, bytes, row_bytes)
});

/// The rows `ids` of index part `ds` without their embeddings (see [`KEYED_ROWS`]), by id.
async fn keyed_rows(ds: &Dataset, ids: Vec<u64>) -> Result<HashMap<u64, Arc<FactRow>>> {
    Ok(keyed_rows_counted(ds, ids).await?.0)
}

/// [`keyed_rows`], with how many rows it took from the part's files (the rest came from memory).
async fn keyed_rows_counted(
    ds: &Dataset,
    ids: Vec<u64>,
) -> Result<(HashMap<u64, Arc<FactRow>>, usize)> {
    hold_rows(ds);
    if ids.is_empty() {
        return Ok((HashMap::new(), 0));
    }
    let (rows, taken) = KEYED_ROWS
        .get_counted(ds, &ids, FACT_COLUMNS, decode_rows)
        .await?;
    Ok((ids.into_iter().zip(rows).collect(), taken))
}

/// The rows `ids` of index part `ds` with their embeddings, by id: the row from [`KEYED_ROWS`], the embedding from
/// [`FACT_VECS`], each read from storage only when missing there.
async fn fact_rows(ds: &Dataset, ids: Vec<u64>) -> Result<HashMap<u64, Arc<FactRow>>> {
    Ok(fact_rows_counted(ds, ids).await?.0)
}

/// [`fact_rows`], with how many rows and how many embeddings it took from the part's files.
async fn fact_rows_counted(
    ds: &Dataset,
    ids: Vec<u64>,
) -> Result<(HashMap<u64, Arc<FactRow>>, (usize, usize))> {
    if ids.is_empty() {
        return Ok((HashMap::new(), (0, 0)));
    }
    let ((keyed, rows_taken), (vecs, vecs_taken)) = tokio::try_join!(
        keyed_rows_counted(ds, ids.clone()),
        FACT_VECS.get_counted(ds, &ids, &["vec"], decode_vecs)
    )?;
    let out = ids
        .into_iter()
        .zip(vecs)
        .map(|(id, v)| {
            let r = &keyed[&id];
            let row = FactRow {
                file: r.file.clone(),
                commit: r.commit.clone(),
                fact: r.fact.clone(),
                vec: Some(v),
            };
            (id, Arc::new(row))
        })
        .collect();
    Ok((out, (rows_taken, vecs_taken)))
}

/// Whether a scan with `filter` reads few rows, which its scalar indexes find: an entity's, a key's, or
/// some facts' by id. Its rows come from the row cache; any other scan reads its rows directly.
fn keyed(filter: &Filter) -> bool {
    match filter {
        Filter::Eq(Col::Entity | Col::EKey | Col::FactId, _)
        | Filter::In(Col::Entity | Col::EKey | Col::FactId, _) => true,
        Filter::And(fs) => fs.iter().any(keyed),
        _ => false,
    }
}

/// The episodes a row must cite to match `filter`: its own [`Filter::Cites`], or one of the conditions it ands
/// together. None where citing isn't required of every match (under an `Or` or a `Not`).
fn cites_of(filter: &Filter) -> Option<&Cited> {
    match filter {
        Filter::Cites(c) => Some(c),
        Filter::And(fs) => fs.iter().find_map(cites_of),
        _ => None,
    }
}

/// `step` over each [`crate::cpu::STEP_ROWS`] rows of `batches` (facts batches, as the table cache holds them), each
/// of its outputs handed to `each`. The steps run off the async workers, one after another ([`crate::cpu::run`]), and
/// each one's outputs are handed to `each` here before the next starts: what is held is one step's outputs, never
/// every row decoded, and a caller dropped meanwhile (its request gone) stops after the step under way. The unindexed
/// tail of a scope is all of its facts while its index is missing or rebuilt (615k on one org); a tail of one step's
/// rows or fewer, the usual, is gone over here at once.
async fn each_step<T: Send + 'static>(
    batches: Vec<RecordBatch>,
    step: impl Fn(&RecordBatch, std::ops::Range<usize>) -> Vec<T> + Send + Sync + 'static,
    mut each: impl FnMut(T),
) {
    let rows = crate::cpu::STEP_ROWS;
    let total: usize = batches.iter().map(RecordBatch::num_rows).sum();
    if total <= rows {
        for b in &batches {
            step(b, 0..b.num_rows()).into_iter().for_each(&mut each);
        }
        return;
    }
    // Said when a caller goes away before the scan ends: how far it got.
    struct Abandoned {
        total: usize,
        done: usize,
        started: std::time::Instant,
    }
    impl Drop for Abandoned {
        fn drop(&mut self) {
            if self.done < self.total {
                eprintln!(
                    "memstore: a scan of {} unindexed fact rows stopped after {} rows ({} ms): its caller went away",
                    self.total,
                    self.done,
                    self.started.elapsed().as_millis()
                );
            }
        }
    }
    let mut progress = Abandoned {
        total,
        done: 0,
        started: std::time::Instant::now(),
    };
    let step = Arc::new(step);
    for b in batches {
        let n = b.num_rows();
        for start in (0..n).step_by(rows) {
            let end = (start + rows).min(n);
            let (b, step) = (b.clone(), step.clone());
            let out = crate::cpu::run(move || step(&b, start..end)).await;
            out.into_iter().for_each(&mut each);
            progress.done += end - start;
        }
    }
}

/// [`each_step`] over the rows of `batches` (`ns`'s facts batches, as the table cache holds them) that `pick` picks,
/// each handed to `each` as (commit id, fact, what `pick` gave for it). A batch whose rows the store holds decoded
/// ([`Store::decoded_of`]: once any whole read of the scope took them, every one) is gone over in place and only the
/// rows picked are copied out; any other batch is decoded a step's rows at a time, as before. Right after a rewrite of
/// the facts table (an erasure) every row is unindexed, and each read decoded all of them for itself: a large org's
/// dozens of reads at once queued for the CPU for minutes, each holding what it had found meanwhile.
async fn each_picked<U: Send + 'static>(
    store: &Store,
    ns: &str,
    batches: Vec<RecordBatch>,
    pick: impl Fn(&Fact) -> Option<U> + Send + Sync + 'static,
    each: impl FnMut((String, Fact, U)),
) {
    let held = store.decoded_of(ns, &batches);
    let step = move |b: &RecordBatch, range: std::ops::Range<usize>| {
        // A batch the cache let go of some columns of is read from the rows it keeps: a slice of one has neither.
        let rows = held
            .get(&crate::resident::batch_id(b))
            .cloned()
            .or_else(|| crate::fact_rows::shed_rows(b));
        match rows {
            Some(rows) => rows[range]
                .iter()
                .filter_map(|(c, f)| pick(f).map(|u| (c.to_string(), Fact::clone(f), u)))
                .collect(),
            None => crate::decode_facts(&b.slice(range.start, range.len()), "source_episodes")
                .into_iter()
                .filter_map(|(c, f)| pick(&f).map(|u| (c, f, u)))
                .collect(),
        }
    };
    each_step(batches, step, each).await
}

/// Every fact row matching `filter`, as (commit id, fact), before visibility filtering: from the
/// index (the filter as a prefilter, served by its scalar indexes) for files it holds that are
/// still current, and from the unindexed tail in memory. With `history`, superseded rows (the
/// closed part) are read too.
pub async fn scan(
    store: &Store,
    scope: &Scope,
    filter: &Filter,
    history: bool,
) -> Result<Vec<(String, Fact)>> {
    scan_into(
        store,
        scope,
        filter,
        history,
        |out: &mut Vec<_>, commit, f| out.push((commit, f)),
    )
    .await
}

/// [`scan`], adding each row with `add` as it is read instead of collecting them all: a reader that keeps a little
/// of each row holds one batch of rows at a time, not every row the filter matches. All the rows or an error: a read
/// that met an index file no longer there starts over, once, with the index opened again ([`worth_again`]).
pub async fn scan_into<T: Default>(
    store: &Store,
    scope: &Scope,
    filter: &Filter,
    history: bool,
    mut add: impl FnMut(&mut T, String, Fact),
) -> Result<T> {
    let mut out = T::default();
    let index = open_cached(store, scope).await?;
    let each = |commit, f| add(&mut out, commit, f);
    match scan_in(store, scope, &index, filter, history, each).await {
        Err(e) if worth_again(store, scope, &index, &e) => {}
        r => return r.map(|()| out),
    }
    let mut out = T::default();
    let index = open_cached(store, scope).await?;
    let each = |commit, f| add(&mut out, commit, f);
    scan_in(store, scope, &index, filter, history, each).await?;
    Ok(out)
}

async fn scan_in(
    store: &Store,
    scope: &Scope,
    index: &OpenIndex,
    filter: &Filter,
    history: bool,
    mut each: impl FnMut(String, Fact),
) -> Result<()> {
    crate::phases::mark("fact index open");
    let (current, tail) = store.fact_files(scope, &index.held).await?;
    let current = index.trusted(current);
    crate::phases::mark("fact files listed");
    let sql = filter.to_sql();
    // Many keys are looked up in a set: every unindexed row is checked against them.
    let many: Option<(Col, HashSet<String>)> = match filter {
        Filter::In(c, ls) if ls.len() > 8 => ls
            .iter()
            .map(|l| match l {
                Lit::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect::<Option<_>>()
            .map(|set| (*c, set)),
        _ => None,
    };
    let parts = [Some(&index.open), history.then_some(&index.closed)];
    for ds in parts.into_iter().flatten().flatten() {
        if keyed(filter) {
            let mut scan = ds.scan();
            scan.filter(&sql)?;
            let ids: Vec<u64> = rows::ids(scan)
                .await?
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            let rows = keyed_rows(ds, ids.clone()).await?;
            for id in &ids {
                let r = &rows[id];
                if current.contains(&*r.file) && filter.matches(&r.fact) {
                    each(r.commit.to_string(), Fact::clone(&r.fact));
                }
            }
            continue;
        }
        if let Some(cited) = cites_of(filter) {
            // The part's rows are held whole once read ([`hold_rows`]): the citing ones are looked up in memory by the
            // episodes they cite, not found by a scan of the part's `sources` or a pass over every row held.
            let ids: HashSet<&str> = cited.ids.iter().map(String::as_str).collect();
            if let Some(rows) = KEYED_ROWS.whole_by_key(ds, &ids, |r| &r.fact.source_episodes[..]) {
                crate::phases::mark("cited rows held");
                for (_, r) in &rows {
                    if current.contains(&*r.file) && filter.matches(&r.fact) {
                        each(r.commit.to_string(), Fact::clone(&r.fact));
                    }
                }
                continue;
            }
            // SQL can't say "cites one of these episodes" (its `sources` is a list in a string), so the prefilter
            // passes every row and each would be decoded whole to be checked: every fact of a large org, 20-30 s for
            // a person's own facts (`browse facts` with `source`). Only `sources` is read instead, the citing rows
            // picked out here, and just those taken (from memory, as [`keyed`] scans' are).
            let mut scan = ds.scan();
            scan.filter(&sql)?.project(&["sources"])?.with_row_id();
            let mut batches = scan.try_into_stream().await?;
            let mut ids = vec![];
            while let Some(b) = batches.try_next().await? {
                let (Some(sources), Some(row)) = (
                    b.column_by_name("sources")
                        .map(|c| c.as_string::<i32>().clone()),
                    b.column_by_name("_rowid").and_then(|c| {
                        c.as_any()
                            .downcast_ref::<arrow_array::UInt64Array>()
                            .cloned()
                    }),
                ) else {
                    anyhow::bail!("a scan of sources returned no sources or row ids");
                };
                for i in 0..b.num_rows() {
                    if !sources.is_null(i)
                        && sources.value(i).split(',').any(|e| cited.ids.contains(e))
                    {
                        ids.push(row.value(i));
                    }
                }
            }
            crate::phases::mark("sources scanned");
            let rows = keyed_rows(ds, ids.clone()).await?;
            crate::phases::mark("cited rows taken");
            for id in &ids {
                let r = &rows[id];
                if current.contains(&*r.file) && filter.matches(&r.fact) {
                    each(r.commit.to_string(), Fact::clone(&r.fact));
                }
            }
            continue;
        }
        let mut batches = ds
            .scan()
            .filter(&sql)?
            .project(FACT_COLUMNS)?
            .try_into_stream()
            .await?;
        while let Some(b) = batches.try_next().await? {
            let file = crate::strings(&b, "data_file");
            for (i, (commit, f)) in crate::decode_facts(&b, "sources").into_iter().enumerate() {
                if current.contains(&file[i]) && filter.matches(&f) {
                    each(commit, f);
                }
            }
        }
    }
    let batches: Vec<RecordBatch> = tail
        .iter()
        .flat_map(|(_, rows)| rows.iter().cloned())
        .collect();
    drop(tail);
    let filter = filter.clone();
    each_picked(
        store,
        &scope.namespace(),
        batches,
        move |f| {
            let matches = |f: &Fact| match &many {
                Some((c, set)) => matches!(c.of(f), Some(Lit::Str(v)) if set.contains(&v)),
                None => filter.matches(f),
            };
            ((history || f.valid_to.is_none()) && matches(f)).then_some(())
        },
        |(commit, f, ())| each(commit, f),
    )
    .await;
    crate::phases::mark("fact tail read");
    Ok(())
}

/// The facts table's current files as a number: what reads of `scope`'s facts would read now, the index
/// standing in for the files it holds. Something kept from an earlier read holds while this stays the same
/// (and so does the visibility state it was read under).
pub async fn files_stamp(store: &Store, scope: &Scope) -> Result<u64> {
    use std::hash::{Hash, Hasher};
    let index = open_cached(store, scope).await?;
    let (current, _) = store.fact_files(scope, &index.held).await?;
    let mut keys: Vec<&String> = current.iter().collect();
    keys.sort_unstable();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    scope.namespace().hash(&mut h);
    keys.hash(&mut h);
    Ok(h.finish())
}

/// An (entity, predicate) pair: the key a one-valued attribute's versions share.
pub type VersionKey = (String, String);

/// For each key, the newest version `who` can see that began by `t`, as (valid_from, fact_id).
/// That version is the attribute's value at `t` (if it is still valid then); every older version
/// is superseded by it. Visibility is the reader's own: a newer version they can't see doesn't
/// count, so it never hides the one they can. Whether the newer version is still valid at `t`
/// doesn't matter: once a value is replaced, the old one doesn't come back when the new one
/// ends. History is read (superseded rows live in the closed part): when the keys of one predicate
/// are more than a chunk and their entities are all of type `ty`, in one scan of that type's
/// versions of the predicate; the other keys, by the key index, a chunk of keys per scan.
/// How a version ranks among its key's ([`crate::Vis::rank`]): approved by a live decision, then not waiting
/// behind a value it disputes, then newest.
pub type VersionRank = (bool, bool, i64, FactId);

pub async fn newest_versions(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    who: &Principal,
    keys: &std::collections::BTreeSet<VersionKey>,
    t: i64,
    ty: Option<&str>,
) -> Result<HashMap<VersionKey, VersionRank>> {
    const CHUNK: usize = 500;
    // Only keys with another version can have a newer one: more than one row in the index, or rows it
    // doesn't hold yet. The rest have one version, which nothing supersedes.
    let mut index = open_cached(store, scope).await?;
    let multi = match index.multi_keys().await {
        Err(e) if worth_again(store, scope, &index, &e) => {
            index = open_cached(store, scope).await?;
            index.multi_keys().await?
        }
        r => r?,
    };
    let (_, tail) = store.fact_files(scope, &index.held).await?;
    // Of the keys asked, those with rows the index doesn't hold, found off the async workers ([`each_step`]): the
    // tail is every fact while the index is missing.
    let asked: Arc<HashSet<u64>> = Arc::new(
        keys.iter()
            .map(|(e, p)| key_hash(&Key::Entity(e, p).text()))
            .collect(),
    );
    let mut unindexed = HashSet::new();
    let batches: Vec<RecordBatch> = tail
        .iter()
        .flat_map(|(_, rows)| rows.iter().cloned())
        .collect();
    drop(tail);
    let step = move |b: &RecordBatch, range: std::ops::Range<usize>| {
        let b = b.slice(range.start, range.len());
        let (e, p) = (
            crate::strings(&b, "entity"),
            crate::strings(&b, "predicate"),
        );
        (0..b.num_rows())
            .map(|i| key_hash(&Key::Entity(&e[i], &p[i]).text()))
            .filter(|h| asked.contains(h))
            .collect()
    };
    each_step(batches, step, |h| {
        unindexed.insert(h);
    })
    .await;
    let mut by_pred: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for (e, p) in keys {
        let h = key_hash(&Key::Entity(e, p).text());
        if multi.contains(&h) || unindexed.contains(&h) {
            by_pred.entry(p.as_str()).or_default().push(e.as_str());
        }
    }
    let mut filters = vec![];
    let mut rest = vec![];
    for (pred, of) in by_pred {
        match ty {
            Some(ty) if of.len() > CHUNK => filters.push(Filter::And(vec![
                Filter::Eq(Col::Predicate, Lit::Str(pred.to_string())),
                of_type(ty),
            ])),
            _ => rest.extend(of.into_iter().map(|e| Key::Entity(e, pred).text())),
        }
    }
    for chunk in rest.chunks(CHUNK) {
        filters.push(Filter::In(
            Col::EKey,
            chunk.iter().map(|k| Lit::Str(k.clone())).collect(),
        ));
    }
    let mut out: HashMap<VersionKey, VersionRank> = HashMap::new();
    for filter in filters {
        for (commit, f) in scan(store, scope, &filter, true).await? {
            // A version a merge set aside by `t` lost to the kept side's value: it supersedes nothing.
            if f.valid_from > t || !vis.allows(&commit, &f, who, None) || vis.lost_merge(&f, who, t)
            {
                continue;
            }
            // The type scan reads entities no key names.
            let v = {
                let (approved, current, from, id) = vis.rank(&f, t);
                (approved, current, from, id.clone())
            };
            let key = (String::from(f.entity), f.predicate.to_string());
            if !keys.contains(&key) {
                continue;
            }

            let n = out.entry(key).or_insert(v.clone());
            if v > *n {
                *n = v;
            }
        }
    }
    Ok(out)
}

/// Facts of entities of type `ty` by either name for it: the type the schema gave the entity, or the type its id
/// starts with (`ty:…`). Where a schema types an entity apart from its id (an undeclared type in open mode, say),
/// a reader asking by the id's type still finds it. The id's prefix is a range (`ty:` up to `ty;`, `;` following
/// `:`), so SQL and the in-memory check agree and the entity index serves it.
pub fn of_named_type(ty: &str) -> Filter {
    Filter::Or(vec![
        Filter::Eq(Col::EntityType, Lit::Str(ty.to_string())),
        Filter::And(vec![
            Filter::Cmp(Col::Entity, Op::Ge, Lit::Str(format!("{ty}:"))),
            Filter::Cmp(Col::Entity, Op::Lt, Lit::Str(format!("{ty};"))),
        ]),
    ])
}

/// Facts of entities of type `ty`, and of any written before their scope had a schema (no type).
pub fn of_type(ty: &str) -> Filter {
    Filter::Or(vec![
        Filter::Eq(Col::EntityType, Lit::Str(ty.to_string())),
        Filter::Null(Col::EntityType),
    ])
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
    /// Where the fact came from: `extract:<model>` for the engine's extraction, else `posted` (an agent, a
    /// script, an import); never the poster's identity.
    pub written_by: Option<String>,
    /// The scale recency gave the fact's scores before ranking (see [`recency_bias`]).
    pub recency: f32,
    pub from_tail: bool,
    /// Whether the fact is in the time the query names (see [`when::window`]): stated in it, or naming one of
    /// its years. False when the query names no time.
    pub in_window: bool,
    /// With [`Rank::group`], the facts that came with this one (see `group_hits`), best first.
    pub group: Vec<Fact>,
    /// Where the fact's words came from, as the episodes it cites say ([`crate::Vis::fact_origin`]).
    pub origin: Option<crate::origin::Origin>,
    /// How its score was made, for an explanation: set while ranking, never read by it.
    pub parts: Parts,
}

/// How a hit's score was made ([`Hit::score`]), as the ranking computed it: `(keyword + meaning) * origin * time`,
/// plus 1 when `time_first`. Recency, when on, is already in both sides ([`Hit::recency`]).
#[derive(Debug, Clone, Default)]
pub struct Parts {
    /// How the two sides were fused: `blend` (`ALPHA` of min-max normalized meaning, the rest of normalized keyword)
    /// or `rrf` (reciprocal-rank fusion, with fewer than 3 hits on a side, the classic ranking, or the graph ranking
    /// with its own k). Empty: not scored.
    pub fusion: &'static str,
    /// The keyword side's part of the score.
    pub keyword: f32,
    /// The meaning side's part of the score.
    pub meaning: f32,
    /// Cosine similarity to the query, when the fact was among the nearest.
    pub similarity: Option<f32>,
    /// The scale its origin gave the score: `AGENT_SCALE` for what only an agent wrote, else 1.
    pub origin: f32,
    /// The scale the time the query names gave it: `TIME_DAMP` for a value naming only other times,
    /// else 1.
    pub time: f32,
    /// Ranked ahead of every fact outside the time the query names.
    pub time_first: bool,
    /// With [`Rank::graph`], its part from the walk's list (see [`graph`]): `1 / (k + its rank there)`, scaled by
    /// its origin; 0 when the walk didn't find it.
    pub walk: f32,
    /// With [`Rank::graph`] and a query that names an entity: 0 for that entity's facts, 1 for those of what is one
    /// link from it. None for the rest, and when the query names none.
    pub graph_distance: Option<u8>,
    /// What the distance rerank added to its score to keep the groups apart when scopes' hits are merged by score
    /// (see [`graph`]): `score - lift` is its merged score.
    pub lift: f32,
}

/// A fact the search found and the caller may read that isn't among the hits, and why ([`search_why`]). A fact the
/// caller may not read is never a candidate, so never one of these.
#[derive(Debug, Clone)]
pub struct Miss {
    pub hit: Hit,
    pub cut: Cut,
}

/// Why a candidate isn't a hit.
#[derive(Debug, Clone, PartialEq)]
pub enum Cut {
    /// It ranked below the hits returned.
    Below,
    /// A newer version of the same one-valued attribute, which the caller may read, replaced it (that fact's id).
    Superseded(FactId),
    /// An older record of what happened under one name: the newest [`NEWEST_RECORDS`] are kept.
    OlderRecord,
    /// It says what a better-ranked hit says, which was shown instead (that hit's id).
    Duplicate(FactId),
    /// A claim of absence that what arrived since contradicts ([`crate::absence`]).
    Contradicted,
    /// The decisions model, asked how directly it answers the query, said it doesn't (below the search's relevance
    /// floor), or wasn't asked about it while it rated the rows ahead of it: a search shows only what it vouched for.
    NotRelevant,
}

impl Cut {
    pub fn name(&self) -> &'static str {
        match self {
            Cut::Below => "below",
            Cut::Superseded(_) => "superseded",
            Cut::OlderRecord => "older_record",
            Cut::Duplicate(_) => "duplicate",
            Cut::Contradicted => "contradicted",
            Cut::NotRelevant => "not_relevant",
        }
    }

    /// The fact it names: the newer version, or the hit shown instead.
    pub fn by(&self) -> Option<&FactId> {
        match self {
            Cut::Superseded(id) | Cut::Duplicate(id) => Some(id),
            _ => None,
        }
    }
}

/// Near misses an explained search returns at most: the best ranked of those cut below the hits, then the others.
pub const MISSES_BELOW: usize = 6;
pub const MISSES: usize = 12;

/// Facts a grouped hit brings at most (see [`Rank::group`]).
pub const GROUP: usize = 4;

pub fn terms(s: &str) -> HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// `s`'s words as the full-text index holds them: its own analyzer (lower case, English stemming, stop words
/// removed, ASCII folding), so a match here is a match there.
pub fn stems(s: &str) -> HashSet<String> {
    use lance_index::scalar::inverted::tokenizer::document_tokenizer::LanceTokenizer;
    use lance_tokenizer::TokenStream;
    thread_local! {
        static ANALYZER: std::cell::RefCell<Option<Box<dyn LanceTokenizer>>> =
            const { std::cell::RefCell::new(None) };
    }
    ANALYZER.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            *cell = InvertedIndexParams::default().build().ok();
        }
        // The default analyzer always builds; were it not to, plain words are the next best thing.
        let Some(t) = cell.as_mut() else {
            return terms(s);
        };
        let mut out = HashSet::new();
        let mut stream = t.token_stream_for_doc(s);
        while stream.advance() {
            out.insert(stream.token().text.clone());
        }
        out
    })
}

/// Words that carry no topic: question words, articles, auxiliaries, and pure digits (date parts
/// like 2026 / 04 / 02 match half the corpus; time is answered by valid-time, not by text).
pub fn informative(t: &str) -> bool {
    !STOP.contains(&t) && !t.bytes().all(|b| b.is_ascii_digit())
}

const STOP: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "can", "did", "do", "does", "for", "from",
    "has", "have", "how", "i", "in", "is", "it", "its", "of", "on", "or", "our", "that", "the",
    "this", "to", "was", "we", "were", "what", "when", "where", "which", "who", "whom", "why",
    "will", "with", "you",
];

/// A fact search's keyword terms, in the query's order and repeats kept (phrases are read off neighbours):
/// its words as the index reads them ([`normalize_text`], lower case), less stop words and stray letters.
/// Numbers stay: a year, a version or an amount is often the most specific word asked.
pub fn fact_terms(query: &str) -> Vec<String> {
    normalize_text(query)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .filter(|t| {
            let number = t.bytes().all(|b| b.is_ascii_digit());
            !STOP.contains(&t.as_str()) && (t.chars().count() > 1 || number)
        })
        .collect()
}

tokio::task_local! {
    /// What a search's caller found its query names, as entity ids (`naming`): read in place of what the query names by
    /// URL or `owner/repo#N` alone ([`named_entities`]).
    static NAMED: Vec<String>;
}

/// `f`, its fact searches reading `named` as the entities the query names ([`named`]): the search's own lookup of what
/// the query names (a bare `#413`, a ticket's key) found them, which its words alone don't spell out. Read within the
/// task only: a search spawned elsewhere reads the query as [`named_entities`] does.
pub async fn naming<F: std::future::Future>(named: Vec<String>, f: F) -> F::Output {
    NAMED.scope(named, f).await
}

/// The entities `query` names, as the graph walk starts from them and a search puts their facts first: what the
/// search's caller found it names ([`naming`]), else (it found none) what it names by URL or `owner/repo#N`
/// ([`named_entities`]).
pub fn named(query: &str) -> Vec<String> {
    NAMED
        .try_with(|n| n.clone())
        .ok()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| named_entities(query))
}

/// The pull requests a query names by URL or `owner/repo#N`, and the issues it names by URL, spelled as their facts'
/// subjects are (`issue:owner/repo#N`, and `issue:owner_repo_N` as extraction may spell one): the GitHub
/// ingester's `pr:A79-ai/agentapp#14348` (`sources/github_prs.rs`), and extraction's from a chat that links one,
/// `pr:a79_ai_agentapp_14348`.
pub fn named_entities(query: &str) -> Vec<String> {
    let mut out = vec![];
    for w in query.split_whitespace() {
        let w = w.trim_matches(|c: char| "<>()[]{}\"'`,.;:!?".contains(c));
        let w = w.split_once("://").map_or(w, |(_, rest)| rest);
        let w = w.strip_prefix("www.").unwrap_or(w);
        if let Some(gl) = gitlab_named(w) {
            out.extend(gl);
            continue;
        }
        let (kind, repo, n) = match w.split(['/', '?', '#']).collect::<Vec<_>>().as_slice() {
            ["github.com", owner, repo, "pull", n, ..] => ("pr", format!("{owner}/{repo}"), *n),
            ["github.com", owner, repo, "issues", n, ..] => {
                ("issue", format!("{owner}/{repo}"), *n)
            }
            _ => match w.split_once('#') {
                // A GitHub owner has no dot, a repo may (`vercel/next.js#1`): `example.com/a#1` names no repo.
                Some((repo, n))
                    if repo.split('/').filter(|p| !p.is_empty()).count() == 2
                        && !repo.split('/').next().unwrap_or_default().contains('.') =>
                {
                    ("pr", repo.to_string(), n)
                }
                _ => continue,
            },
        };
        if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) {
            out.push(format!("{kind}:{repo}#{n}"));
            out.push(format!(
                "{kind}:{}_{n}",
                repo.to_lowercase().replace(['-', '/', '.'], "_")
            ));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// A GitLab merge request or issue a word names, spelled as the GitLab connector's subjects are
/// (`pr:<group/…/project>!<iid>`, `issue:<group/…/project>#<iid>`): its URL on any instance
/// (`<host>/<group/…/project>/-/merge_requests/<iid>`, `…/-/issues/<iid>`), or `<group/…/project>!<iid>`.
fn gitlab_named(w: &str) -> Option<Vec<String>> {
    let digits = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    let path = w.split(['?', '#']).next().unwrap_or_default();
    if let Some((before, after)) = path.split_once("/-/") {
        let (_host, project) = before.split_once('/')?;
        let mut parts = after.split('/');
        let (kind, n) = (parts.next()?, parts.next()?);
        if !project.contains('/') || !digits(n) {
            return None;
        }
        return match kind {
            "merge_requests" => Some(vec![format!("pr:{project}!{n}")]),
            "issues" => Some(vec![format!("issue:{project}#{n}")]),
            _ => None,
        };
    }
    let (project, n) = w.rsplit_once('!')?;
    (project.split('/').filter(|p| !p.is_empty()).count() >= 2
        && !project.split('/').next().unwrap_or_default().contains('.')
        && digits(n))
    .then(|| vec![format!("pr:{project}!{n}")])
}

/// Distinct terms a fact search's keyword list searches at most: of a longer query, the ones the fewest
/// facts hold ([`fewest`]).
const MAX_TERMS: usize = 64;

/// The rows a fact search's keyword list may reach, as a multiple of the facts its index
/// holds: its terms' rows, summed over the terms and the fields ([`fewest`]).
/// On the relevance set (126 judged queries as asked, and the same inside long prompts as the hook trims
/// them), 2 and 1.5 changed no ranking of a query as asked, and 1.5 raised the trimmed prompts' R@8 from
/// 0.290 to 0.295 and MRR from 0.361 to 0.376; 1 lowered R@8 to 0.286, and 0.5 to 0.245. On a production deployment's facts,
/// 1.5 cut a trimmed prompt's list from 0.55-0.87 s to 0.45-0.6 s on an idle machine.
const TERM_ROWS: f64 = 1.5;

/// The keyword terms a list over `cols` of `ds` searches, of `terms`: the rarest first by the rows holding them
/// ([`term_rows`]), at most `max`, and past the rarest only while the rows they reach together stay within
/// `budget` times the rows `ds` holds; None when that is every one of them. A fact search's keyword list
/// scores every row holding any of its terms (Lance's combined-fields search prunes none), so its time is in
/// the rows its terms reach, about half a second per index's worth on a production deployment's facts (441k) on an idle
/// machine: a session's whole first prompt, which the memstore plugin's hook searched for (95 distinct words
/// at the median in a production qa_log, cut at 256), took 6-10 s a list there, and a burst of agent sessions held
/// every core of the pod with them, so that searches of the org waited until their callers gave up. Cut to
/// its 64 rarest words, such a list reaches a fourteenth of the index at the median (40 ms). Cut to
/// its first and last characters by the hook instead, a prompt keeps its common words, each in 5-12%
/// of a production deployment's facts ("step", "agent", "issue"; "2026" is in every fact's date), and its list reached 1.3
/// times the index at the median and 2.7 at most: 0.55-1.2 s idle, 1.3-2.6 s on the busy pod. The commonest
/// words weigh least in BM25 and cost most; the rarest (names, paths, ids) are what a keyword match is for.
/// When the counts can't be read, the first `max` terms are searched.
pub(crate) async fn fewest(
    ds: Option<&Dataset>,
    cols: &[&str],
    terms: &[String],
    max: usize,
    budget: f64,
) -> Option<HashSet<String>> {
    let mut seen = HashSet::new();
    let distinct: Vec<String> = terms.iter().filter(|t| seen.insert(*t)).cloned().collect();
    let first = || (distinct.len() > max).then(|| distinct.iter().take(max).cloned().collect());
    if distinct.len() <= max && budget.is_infinite() {
        return None;
    }
    let Some(ds) = ds else {
        return first();
    };
    let counted = async {
        anyhow::Ok((
            term_rows(ds, cols, &distinct).await?,
            ds.count_rows(None).await?,
        ))
    };
    let (rows, held) = match counted.await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("memstore: a query's terms read in order (no term counts: {e:#})");
            reload_part_if_missing(ds, &e);
            return first();
        }
    };
    // Of a query longer than `max`, a term no row holds finds nothing and is left out, rather than take the
    // place of one that finds something; a shorter query keeps it (it costs nothing).
    let long = distinct.len() > max;
    let mut by_rows: Vec<(usize, usize)> = rows
        .into_iter()
        .enumerate()
        .filter(|(_, n)| *n > 0 || !long)
        .map(|(i, n)| (n, i))
        .collect();
    by_rows.sort_unstable();
    let budget = budget * held as f64;
    let mut reached = 0;
    let kept: HashSet<String> = by_rows
        .into_iter()
        .take(max)
        .take_while(|(n, _)| {
            reached += n;
            reached as f64 <= budget || reached == *n
        })
        .map(|(_, i)| distinct[i].clone())
        .collect();
    (kept.len() < distinct.len()).then_some(kept)
}

/// How many rows of `ds` each of `terms` is in, summed over the keyword-indexed columns `cols` and each one's
/// index segments: the postings a keyword query scores for it. Read from the index's posting lengths, which a
/// reader loads with its postings ([`warm_keywords`]).
async fn term_rows(ds: &Dataset, cols: &[&str], terms: &[String]) -> Result<Vec<usize>> {
    use lance::index::{DatasetIndexExt, DatasetIndexInternalExt};
    use lance_index::scalar::inverted::InvertedIndex;
    use lance_tokenizer::TokenStream;
    let mut rows = vec![0usize; terms.len()];
    let indices = ds.load_indices().await?;
    let mut found = false;
    for col in cols {
        let Some(field) = ds.schema().field(col) else {
            continue;
        };
        for meta in indices.iter().filter(|m| m.fields == [field.id]) {
            let index = ds
                .open_generic_index(col, &meta.uuid, &lance_index::metrics::NoOpMetricsCollector)
                .await?;
            let Some(inverted) = index.as_any().downcast_ref::<InvertedIndex>() else {
                continue;
            };
            found = true;
            // Each term as the index holds it (its analyzer stems it); one it reads as no token is in no row.
            let mut analyzer = inverted.tokenizer();
            let tokens: Vec<Option<String>> = terms
                .iter()
                .map(|t| {
                    let mut stream = analyzer.token_stream_for_search(t);
                    stream.advance().then(|| stream.token().text.clone())
                })
                .collect();
            let asked: Vec<String> = tokens.iter().flatten().cloned().collect();
            let (_, _, docs) = inverted.bm25_stats_for_terms(&asked, None).await?;
            let mut docs = docs.into_iter();
            for (n, t) in rows.iter_mut().zip(&tokens) {
                if t.is_some() {
                    *n += docs.next().unwrap_or(0);
                }
            }
        }
    }
    // No keyword index to count by is no count at all, not every term in no row.
    anyhow::ensure!(found, "no keyword index on {}", cols.join(", "));
    Ok(rows)
}

/// The keyword query a fact search runs: BM25F over the fields ([`FTS_FIELDS`]) with any of the terms; none without a
/// term. A [`Rank::classic`] search's is over the subject, predicate and value alike, as BM25 over their text together
/// did before the current ranking. No all-terms or phrase query beside it: on the relevance set (126 queries) no mean
/// dropped without the first, and phrase matches pushed facts that repeat the query's words ahead of the ones that
/// answer it.
fn keyword_query(
    terms: &[String],
    classic: bool,
    keep: Option<&HashSet<String>>,
) -> Result<Option<CombinedFieldsQuery>> {
    use lance_index::scalar::inverted::query::Operator;
    // The distinct terms in order, those `keep` names ([`fewest`]), else the first [`MAX_TERMS`]: a query is
    // any caller's text, up to a whole request body.
    let kept = |t: &str| keep.is_none_or(|k| k.contains(t));
    let mut seen = HashSet::new();
    let distinct: Vec<&str> = terms
        .iter()
        .map(String::as_str)
        .filter(|t| kept(t) && seen.insert(*t))
        .take(MAX_TERMS)
        .collect();
    if distinct.is_empty() {
        return Ok(None);
    }
    let fields: Vec<(&str, f32)> = FTS_FIELDS
        .iter()
        .map(|(col, name, w)| match classic {
            true => (*col, f32::from(["VALUE", "SUBJECT", "PRED"].contains(name))),
            false => (*col, *w),
        })
        .filter(|(_, w)| *w > 0.0)
        .collect();
    let least = fields.iter().map(|f| f.1).fold(f32::INFINITY, f32::min);
    let q = CombinedFieldsQuery::try_new(
        distinct.join(" "),
        fields.iter().map(|f| f.0.to_string()).collect(),
    )?
    .try_with_boosts(fields.iter().map(|f| f.1 / least).collect())?
    .with_operator(Operator::Or);
    Ok(Some(q))
}

/// `q` as a scan's full-text search takes it.
fn fts(q: &CombinedFieldsQuery) -> FullTextSearchQuery {
    FullTextSearchQuery::new_query(
        lance_index::scalar::inverted::query::FtsQuery::CombinedFields(q.clone()),
    )
}

/// Top-`k` facts matching `query` that the principal may see on `branch`, valid at `valid_at`
/// (None = any time). Newer facts rank a little higher, as of `valid_at` when it is a time, else now.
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
    let rank = Rank {
        as_of: Some(
            valid_at
                .filter(|&t| t < i64::MAX)
                .unwrap_or_else(crate::now_micros),
        ),
        diverse: false,
        group: 0,
        classic: false,
        graph: false,
    };
    session.search(store, who, query, k, valid_at, rank).await
}

/// Load what a scope's first search reads, so it isn't one reader's wait: the ledger and the scope's tables
/// (the visibility state), the embedding model, and the fact and passage indexes with their index files: one
/// query of each, for row ids only, so no row is read for anyone.
pub async fn warm(store: &Store, scope: &Scope) -> Result<()> {
    warming(store, scope, Warm::Probe).await
}

/// Startup for a serving replica. A keyword-only fallback would leave the vector
/// indexes cold and defer the first embedding to an agent's request.
pub async fn warm_for_serving(store: &Store, scope: &Scope) -> Result<()> {
    warming(store, scope, Warm::Serving).await
}

/// [`warm`] without the index probes and the passages' warm-up: main's state is pinned, newer index versions are
/// opened (the passage index's too, [`passages::keep_current`]) and the tail is embedded, but no index file beyond a new
/// version's own is read into the index cache. For a keep-warm round against a
/// full cache, where what the probes load evicts what searches hold.
pub async fn warm_unprobed(store: &Store, scope: &Scope) -> Result<()> {
    warming(store, scope, Warm::Refresh).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Warm {
    Serving,
    Probe,
    Refresh,
}

impl Warm {
    /// Whether the scope's unindexed text is embedded ahead of a search: as a server starts, with the local model
    /// (which costs nothing), and while the scope is searched. One that is only written to waits for its index update,
    /// and a first search embeds what it still lacks.
    fn wants_tail(self, scope: &Scope) -> bool {
        self == Self::Serving
            || matches!(embed::provider(), embed::Provider::Local { .. })
            || hot::searched_lately(scope)
    }

    async fn tail(self, store: &Store, scope: &Scope, texts: &[String]) -> Result<()> {
        if self == Self::Serving {
            crate::log_org::with(scope.org_name(), embed_tail(store, scope, texts)).await?;
        } else {
            crate::log_org::with(scope.org_name(), embed_tail_or_none(store, scope, texts)).await;
        }
        Ok(())
    }
}

async fn warming(store: &Store, scope: &Scope, mode: Warm) -> Result<()> {
    let before = index_cache_churn();
    let warmed = warm_inner(store, scope, mode).await;
    // A warm against a full index cache evicts what other reads hold to load what it reads: said, at most once a
    // minute, so the memory log shows the churn.
    if let (Some((_, _, n0, b0)), Some((weight, capacity, n1, b1))) = (before, index_cache_churn())
        && n1 > n0
    {
        static SAID: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        let mut said = SAID.lock().unwrap();
        if said.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(60)) {
            *said = Some(std::time::Instant::now());
            eprintln!(
                "warm {scope}: the index cache is full ({} of {} MB): {} entries ({} MB) were evicted while it ran",
                weight >> 20,
                capacity >> 20,
                n1 - n0,
                (b1 - b0) >> 20
            );
        }
    }
    warmed
}

/// The shared index cache's weight and capacity, and the entries (and bytes) it evicted since the process started:
/// cheap, for a round of work to see what it evicted.
pub fn index_cache_churn() -> Option<(usize, usize, u64, u64)> {
    INDEX_CACHE.read().unwrap().as_ref().map(|c| c.churn())
}

/// Whether the shared index cache is full: within a twentieth of its capacity, so anything more read into it
/// evicts something held.
pub fn index_cache_full() -> bool {
    index_cache_churn().is_some_and(|(weight, capacity, _, _)| weight >= capacity - capacity / 20)
}

async fn warm_inner(store: &Store, scope: &Scope, mode: Warm) -> Result<()> {
    match warm_once(store, scope, mode).await {
        // Handles to versions since dropped are opened again, and the touch tried once more.
        Err(e)
            if reload_if_missing(store, scope, &e)
                | passages::reload_if_missing(store, scope, &e) =>
        {
            warm_once(store, scope, mode).await
        }
        r => r,
    }
}

async fn warm_once(store: &Store, scope: &Scope, mode: Warm) -> Result<()> {
    let running = crate::running::running(format!("warm {scope}: main's state"));
    store.pin(scope, crate::MAIN).await?;
    // A loop's touch steps aside between its parts while an interactive read is under way (`crate::priority`).
    crate::priority::pause_for_reads().await;
    running.step(format!("warm {scope}: fact index and tail"));
    let query = "warm up";
    // Refreshes and standalone installs can still warm keywords when offline.
    let q = if mode == Warm::Serving {
        Some(crate::log_org::with(scope.org_name(), embed_text(query)).await?)
    } else {
        crate::log_org::with(scope.org_name(), embed_query(query)).await
    }
    .map(Float32Array::from);
    let index = open_cached(store, scope).await?;
    let (_, tail) = store.fact_files(scope, &index.held).await?;
    // And the unindexed tail's embeddings, which a search otherwise computes while its caller waits: 81 tail facts
    // took 4.5 s of a 5.3 s search on one production deployment. Only text the tail cache lacks is embedded.
    if q.is_some() && mode.wants_tail(scope) {
        let texts: Vec<String> = tail
            .iter()
            .flat_map(|(_, rows)| rows.iter())
            .flat_map(|b| crate::decode_facts(b, "source_episodes"))
            .map(|(_, f)| fact_text(&f.entity, &f.predicate, &f.value))
            .collect();
        if !texts.is_empty() && texts.len() <= TAIL_EMBED_MAX {
            mode.tail(store, scope, &texts).await?;
        }
    }
    if mode == Warm::Refresh {
        // The passage index too is kept current, as `open_cached` keeps the facts' above.
        crate::priority::pause_for_reads().await;
        running.step(format!("warm {scope}: passage index"));
        return passages::keep_current(store, scope).await;
    }
    let keyword = keyword_query(&fact_terms(query), false, None)?;
    for ds in [&index.open, &index.closed].into_iter().flatten() {
        if let Some(k) = &keyword {
            let mut scan = ds.scan();
            scan.full_text_search(fts(k).limit(Some(1)))?;
            rows::ids(scan).await?;
        }
        if let Some(q) = &q {
            probe_to_warm(ds, q).await?;
        }
    }
    crate::priority::pause_for_reads().await;
    running.step(format!("warm {scope}: passages"));
    passages::warm_with(store, scope, query, q.as_ref(), mode).await?;
    // The parts' rows, held in memory in the background once the index files the first searches need are in, so
    // reading them doesn't hold those up.
    for ds in [&index.open, &index.closed].into_iter().flatten() {
        hold_rows(ds);
    }
    Ok(())
}

/// Index rows fetched per search part start at this multiple of `k`, and grow by 4x while too
/// few of them are visible to the principal (a selective filter or a narrow ACL), up to
/// MAX_FETCH, so a principal who may see few facts still gets their top `k`.
pub const FETCH_MULTIPLE: usize = 20;
pub const MAX_FETCH: usize = 20_000;
/// Fact search ranks a pool of this many index rows per ranked list, however many hits are asked for, so
/// a search's first hits are the same at every `k` (growing only while too few are visible).
pub const FACT_POOL: usize = 300;

/// [`search`] against an already-pinned visibility state, optionally restricted by `filter`
/// (applied before ranking), ordered by `rank`.
///
/// The hits are one fixed sequence for a pinned state, whatever `k`, so a page past an offset never repeats a hit
/// an earlier page returned: the hits a pool of [`FACT_POOL`] index rows per ranked list ranks ([`ranked`]), all
/// of them once folded (near-duplicates as one, groups); then, while that holds fewer than `k` and more rows exist,
/// the hits of a pool 4 times as deep that aren't already shown, as a hit or in a group; and so on to
/// [`MAX_FETCH`]. A deeper pool ranks differently (scores are normalized over the pool), so its hits are appended,
/// never re-ranked into what an earlier page saw.
#[allow(clippy::too_many_arguments)]
pub async fn search_with(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    pin: Option<&IndexPin>,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
    filter: Option<&Filter>,
    rank: Rank,
) -> Result<Vec<Hit>> {
    let (hits, _) = search_why(
        store, scope, vis, pin, who, query, k, valid_at, filter, rank, false,
    )
    .await?;
    Ok(hits)
}

/// [`search_with`], and with `explain` the candidates it found that aren't hits and why ([`Miss`]): at most
/// [`MISSES`], the best ranked first. The hits are the same with `explain` or without: collecting the misses only
/// reads what ranking computed.
#[allow(clippy::too_many_arguments)]
pub async fn search_why(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    pin: Option<&IndexPin>,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
    filter: Option<&Filter>,
    rank: Rank,
    explain: bool,
) -> Result<(Vec<Hit>, Vec<Miss>)> {
    let once = || {
        search_why_named(
            store, scope, vis, pin, who, query, k, valid_at, filter, rank, explain,
        )
    };
    match once().await {
        // Handles to versions since dropped are opened again, and the search run once more.
        Err(e) if pin.is_none() && reload_if_missing(store, scope, &e) => once().await,
        r => r,
    }
}

/// The graph walk alone, from the entities `origins` ([`graph::walk`]): their facts and those one link from them, ranked against
/// `query`, best first. For a caller that finds where the walk starts itself, by another search than fact search's.
#[allow(clippy::too_many_arguments)]
pub async fn search_walk(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    pin: Option<&IndexPin>,
    who: &Principal,
    query: &str,
    origins: &[String],
    k: usize,
    valid_at: Option<i64>,
    filter: Option<&Filter>,
    rank: Rank,
) -> Result<Vec<Hit>> {
    let once = || {
        graph::walk(
            store, scope, vis, pin, who, query, origins, k, valid_at, filter, rank,
        )
    };
    match once().await {
        // Handles to versions since dropped are opened again, and the search run once more.
        Err(e) if pin.is_none() && reload_if_missing(store, scope, &e) => once().await,
        r => r,
    }
}

/// [`search_why_once`], with the facts about what the query names by identifier ([`named_entities`]) first: every
/// pull request of a repo shares its URL's words, so the rankings alone put any of them ahead of the one asked.
/// They are found by a search filtered to those entities, so a reader sees only those it may.
#[allow(clippy::too_many_arguments)]
async fn search_why_named(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    pin: Option<&IndexPin>,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
    filter: Option<&Filter>,
    rank: Rank,
    explain: bool,
) -> Result<(Vec<Hit>, Vec<Miss>)> {
    // The graph ranking finds what the query names itself, as its center (see `graph`).
    if rank.graph && !rank.classic {
        return graph::search_why_graph(
            store, scope, vis, pin, who, query, k, valid_at, filter, rank, explain,
        )
        .await;
    }
    let (ranked, missed) = search_why_once(
        store, scope, vis, pin, who, query, k, valid_at, filter, rank, explain,
    )
    .await?;
    let named = named(query);
    // A classic ranking ranks as it did before, this lookup included.
    if named.is_empty() || rank.classic {
        return Ok((ranked, missed));
    }
    let by_id = Filter::and(filter.cloned().into_iter().chain([Filter::In(
        Col::Entity,
        named.into_iter().map(Lit::Str).collect(),
    )]));
    let (mut exact, _) = search_why_once(
        store,
        scope,
        vis,
        pin,
        who,
        query,
        k,
        valid_at,
        Some(&by_id),
        rank,
        false,
    )
    .await?;
    // Scored above every ranked hit, so a merge of scopes by score keeps them first.
    let top = ranked.iter().map(|h| h.score).fold(0.0_f32, f32::max);
    for h in &mut exact {
        h.score += top + 1.0;
    }
    let pinned: HashSet<String> = exact.iter().map(|h| h.fact.entity.to_string()).collect();
    exact.extend(
        ranked
            .into_iter()
            .filter(|h| !pinned.contains(h.fact.entity.as_str())),
    );
    exact.truncate(k);
    // What the lookup put first was found, not missed.
    let missed = missed
        .into_iter()
        .filter(|m| !pinned.contains(m.hit.fact.entity.as_str()))
        .collect();
    Ok((exact, missed))
}

#[allow(clippy::too_many_arguments)]
async fn search_why_once(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    pin: Option<&IndexPin>,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
    filter: Option<&Filter>,
    rank: Rank,
    explain: bool,
) -> Result<(Vec<Hit>, Vec<Miss>)> {
    // A classic ranking's pool grows with `k`, as its lists did before the current ranking.
    let mut pool = match rank.classic {
        true => k * FETCH_MULTIPLE,
        false => FACT_POOL,
    }
    .max(1);
    let mut out: Vec<Hit> = vec![];
    let mut shown: HashSet<FactId> = HashSet::new();
    let mut misses: Vec<Miss> = vec![];
    loop {
        // Enough of this pool's hits to find what's left of `k` past those already shown.
        let want = k + shown.len();
        let (hits, deeper, missed) = ranked(
            store, scope, vis, pin, who, query, want, valid_at, filter, rank, pool, explain,
        )
        .await?;
        misses.extend(missed);
        for mut h in hits {
            if out.len() >= k {
                break;
            }
            if !shown.insert(h.fact.fact_id.clone()) {
                continue;
            }
            h.group.retain(|f| shown.insert(f.fact_id.clone()));
            out.push(h);
        }
        if out.len() >= k || !deeper || pool >= MAX_FETCH {
            break;
        }
        pool = (pool * 4).min(MAX_FETCH);
    }
    if !explain {
        return Ok((out, vec![]));
    }
    // What any pool missed that no pool showed, each once, as the first pool to miss it said.
    let shown: HashSet<&FactId> = out
        .iter()
        .flat_map(|h| std::iter::once(&h.fact).chain(&h.group))
        .map(|f| &f.fact_id)
        .collect();
    let mut seen = HashSet::new();
    misses.retain(|m| {
        !shown.contains(&m.hit.fact.fact_id) && seen.insert(m.hit.fact.fact_id.clone())
    });
    Ok((out, bounded(misses)))
}

/// At most [`MISSES`] misses, best ranked first: the first [`MISSES_BELOW`] of those cut below the hits, and the others
/// (superseded, folded, older records), a superseded one (never scored) after those that were.
pub fn bounded(mut misses: Vec<Miss>) -> Vec<Miss> {
    misses.sort_by(|a, b| {
        let unscored = |m: &Miss| m.hit.parts.fusion.is_empty();
        unscored(a)
            .cmp(&unscored(b))
            .then(b.hit.score.total_cmp(&a.hit.score))
            .then(a.hit.fact.fact_id.cmp(&b.hit.fact.fact_id))
    });
    let mut below = 0;
    misses.retain(|m| {
        let keep = m.cut != Cut::Below || below < MISSES_BELOW;
        below += usize::from(m.cut == Cut::Below);
        keep
    });
    misses.truncate(MISSES);
    misses
}

/// How many of a query's words (`q_stems`, as the full-text index holds them) a fact's text holds.
/// A hit a person stated or a system observed, as an agent's restatement of it is matched against ([`covered_by`]).
struct Firm {
    id: FactId,
    /// Its predicate's and value's stemmed words.
    words: HashSet<String>,
    /// How many of the query's words it holds ([`stems_matched`]).
    terms_matched: usize,
}

/// The firm hit that says what an agent's hit says, which is then shown in its place: one holding nearly all
/// (`cover`) of the agent's value's stemmed words. Never for a value of few words (a bare "2" or "yes" isn't cut by
/// any fact that happens to hold it); never for a value that names another thing (`is_ref`: `repo:acme/webapp` is
/// an id, not words, and two ids sharing most of their parts name two things); and never by a hit holding fewer of
/// the query's words (`terms_matched`), so what the query asked for isn't hidden behind what it didn't.
fn covered_by<'a>(
    value: &str,
    is_ref: bool,
    terms_matched: usize,
    firm: &'a [Firm],
    cover: f32,
) -> Option<&'a FactId> {
    if is_ref {
        return None;
    }
    let mine = stems(value);
    if mine.len() < 4 {
        return None;
    }
    firm.iter()
        .find(|f| {
            f.terms_matched >= terms_matched
                && mine.iter().filter(|w| f.words.contains(*w)).count() as f32
                    >= cover * mine.len() as f32
        })
        .map(|f| &f.id)
}

fn stems_matched(fact: &Fact, q_stems: &HashSet<String>) -> usize {
    stems(&format!(
        "{} {}",
        fact_text(&fact.entity, &fact.predicate, &fact.value),
        fact.quote.as_deref().unwrap_or_default()
    ))
    .intersection(q_stems)
    .count()
}

/// A fact search taking this many ms logs its phases, as a passage search does.
const SLOW_FACT_MS: u128 = 1_000;

/// A fact search's phases, logged when it ends slow however it ends: each phase's end in ms since the start, and
/// each ranked list's own time (the vector list reads its index's partitions, from object storage when cold).
struct SlowLog {
    scope: String,
    t0: std::time::Instant,
    /// How busy the process was over the search ([`crate::running::Usage`]).
    usage: crate::running::Usage,
    took: std::sync::Mutex<Vec<(&'static str, f64)>>,
    lists: std::sync::Mutex<Vec<String>>,
    /// The query's distinct keyword terms: a keyword list's time grows with them.
    terms: std::sync::atomic::AtomicUsize,
    /// Of those, how many were searched ([`fewest`]); 0: all of them.
    searched: std::sync::atomic::AtomicUsize,
}

impl SlowLog {
    fn mark(&self, what: &'static str) {
        self.took
            .lock()
            .unwrap()
            .push((what, self.t0.elapsed().as_secs_f64() * 1000.0));
    }
}

impl Drop for SlowLog {
    fn drop(&mut self) {
        if self.t0.elapsed().as_millis() < SLOW_FACT_MS {
            return;
        }
        let phases: Vec<String> = self
            .took
            .get_mut()
            .unwrap()
            .iter()
            .map(|(w, ms)| format!("{w} {ms:.0}"))
            .collect();
        let searched = match self.searched.load(std::sync::atomic::Ordering::Relaxed) {
            0 => String::new(),
            n => format!(", the {n} fewest facts hold searched"),
        };
        eprintln!(
            "slow fact search in {}: {} ms (ms since start: {}; lists: {}; {} keyword terms{searched}; {})",
            self.scope,
            self.t0.elapsed().as_millis(),
            phases.join(", "),
            self.lists.lock().map(|l| l.join(", ")).unwrap_or_default(),
            self.terms.load(std::sync::atomic::Ordering::Relaxed),
            self.usage.since(self.t0.elapsed().as_millis() as u64),
        );
    }
}

/// The hits a pool of `pool` index rows per ranked list finds, best first, folded, at most `k`; and whether a
/// ranked list was cut at `pool` rows (a deeper pool may find more). The first `n` hits are the same at every
/// `k` ≥ `n`.
#[allow(clippy::too_many_arguments)]
async fn ranked(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    pin: Option<&IndexPin>,
    who: &Principal,
    query: &str,
    k: usize,
    valid_at: Option<i64>,
    filter: Option<&Filter>,
    rank: Rank,
    pool: usize,
    explain: bool,
) -> Result<(Vec<Hit>, bool, Vec<Miss>)> {
    // A request's own date (`[2028-01-01] Email …`) is when it was asked, not what it is about.
    let (asked_on, query) = when::request_date(query);
    if query.trim().is_empty() {
        return Ok((vec![], false, vec![]));
    }
    let slow = SlowLog {
        scope: scope.to_string(),
        t0: std::time::Instant::now(),
        usage: crate::running::Usage::now(),
        took: Default::default(),
        lists: Default::default(),
        terms: Default::default(),
        searched: Default::default(),
    };
    // The time the query names, its relative words ("last year") read as of the day it was asked, else the
    // search's date (`as_of`), else today. The classic ranking ignores it.
    let today = asked_on
        .or_else(|| {
            rank.as_of
                .filter(|&t| t > 0 && t < i64::MAX)
                .and_then(chrono::DateTime::from_timestamp_micros)
                .map(|d| d.date_naive())
        })
        .unwrap_or_else(|| chrono::Utc::now().date_naive());
    let window = when::window(query, today).filter(|_| !rank.classic);
    let mut ordered = fact_terms(query);
    // The years of the time the query names are the time term's to rank by: as words they match every fact of
    // any date that writes the same digits. (Dropping a month's day numbers too was no better.)
    if window.is_some() {
        ordered.retain(|t| {
            let year = t.len() == 4
                && t.bytes().all(|b| b.is_ascii_digit())
                && t.parse::<u32>().is_ok_and(|y| (1990..=2100).contains(&y));
            !year
        });
    }
    let q_terms: HashSet<String> = ordered.iter().cloned().collect();
    slow.terms
        .store(q_terms.len(), std::sync::atomic::Ordering::Relaxed);
    // The query's words as the full-text index holds them (stemmed, stop words out), to tell which facts the
    // keyword ranking matched for a reason: `exports` and `owned` match a query for `export owner`.
    let q_stems: HashSet<String> = stems(&ordered.join(" "));
    // Shared by `consider` and the fetch loop, which checks how many visible hits it has.
    let hits: std::sync::Mutex<HashMap<FactId, Hit>> = Default::default();
    let prepare = |fact: &Fact, commit: &str| {
        if !vis.allows(commit, fact, who, valid_at) || filter.is_some_and(|flt| !flt.matches(fact))
        {
            return None;
        }
        Some(stems_matched(fact, &q_stems))
    };
    // A fact the principal may see, found by a keyword ranking (with its score there) or by
    // vector (with its distance), or both. Preparation is shared across lists for the same physical row.
    let consider = |fact: std::borrow::Cow<'_, Fact>,
                    commit: &str,
                    matched: usize,
                    kw: Option<f32>,
                    distance: Option<f32>,
                    from_tail: bool| {
        let kw = kw.filter(|_| matched > 0);
        if kw.is_none() && distance.is_none() {
            return;
        }
        let mut hits = hits.lock().unwrap();
        // The engine's extraction by model; anyone else only as "posted": a reader learns where a fact
        // came from, not who (an email, a service key's name) wrote it.
        let h = hits.entry(fact.fact_id.clone()).or_insert_with(|| Hit {
            written_by: vis.actor(commit).map(|a| match a.starts_with("extract:") {
                true => a.to_string(),
                false => "posted".to_string(),
            }),
            fact: vis.annotate(fact.into_owned(), who),
            terms_matched: matched,
            bm25: 0.0,
            distance: None,
            score: 0.0,
            recency: 1.0,
            from_tail,
            in_window: false,
            group: vec![],
            origin: None,
            parts: Parts::default(),
        });
        if let Some(b) = kw {
            h.bm25 = h.bm25.max(b);
        }
        if let Some(d) = distance {
            h.distance = Some(h.distance.map_or(d, |x| x.min(d)));
        }
    };

    // The query's embedding is all a vector list waits for. Everything a keyword list needs (the index, its files,
    // the unindexed tail's vectors, the terms to search), the keyword lists themselves and their rows are read
    // while it is computed: on a production deployment the embedding took 0.3-1 s of a search, and the keyword
    // lists with their rows another 0.1-1 s after it. Each completion is recorded on its own, so a slow search
    // still says which it waited for.
    // `tail` is every current file the index doesn't hold, read directly below. Index rows are
    // trusted only for files that are still current with the same deletes.
    // Borrowed by the reads below that run at once; logged when the search ends.
    let slow = &slow;
    let user_sql = filter.map(Filter::to_sql);
    // Open rows are searched without a prefilter. Closed rows (the small part) are prefiltered
    // to those still valid at `valid_at`; at the end of time (`i64::MAX`, "current") none can
    // be, so that part is skipped.
    let parts_of = |index: &OpenIndex| -> Vec<(Dataset, Option<String>)> {
        [
            index.open.as_ref().map(|d| (d.clone(), user_sql.clone())),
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
                    (d.clone(), both)
                }),
        ]
        .into_iter()
        .flatten()
        .collect()
    };
    let fetch = pool;
    // Whether candidates only vector lists found are scored by keyword too (below), from their own text.
    let rescore = !rank.classic;
    // Every ranked list of every part, in the order its rows are taken: per part the keyword ranking and the
    // vector one (true: by keyword); with a time named, also the best keyword and nearest matches stated in it, so the
    // facts of that time are candidates however many others match better. A vector list is listed only with a query
    // vector (below).
    let lists_of = |parts: &[(Dataset, Option<String>)], keyword: bool| {
        let mut out: Vec<(usize, bool, Option<String>)> = vec![];
        let kinds = || keyword.then_some(true).into_iter().chain([false]);
        for (part, (_, filter)) in parts.iter().enumerate() {
            out.extend(kinds().map(|k| (part, k, filter.clone())));
            if let Some(w) = &window {
                let only = format!("valid_from >= {} AND valid_from < {}", w.from, w.to);
                let only = match filter {
                    Some(f) => format!("({f}) AND ({only})"),
                    None => only,
                };
                out.extend(kinds().map(|k| (part, k, Some(only.clone()))));
            }
        }
        out
    };
    // One list's row ids, by the `keyword` query, else by the query vector `q`.
    let list = async |ds: &Dataset,
                      part: usize,
                      filter: Option<String>,
                      keyword: Option<&CombinedFieldsQuery>,
                      q: Option<&Float32Array>|
           -> Result<Vec<(u64, Option<f32>)>> {
        let t = std::time::Instant::now();
        let _t = match keyword {
            Some(_) => Stage::Keyword.start(),
            None => Stage::Vector.start(),
        };
        // Over-fetch: visibility filtering happens after ranking. The keyword limit must be on
        // the query, which makes the index return the BM25 top-k; a scanner limit would
        // truncate an unranked match stream instead.
        let mut scan = ds.scan();
        if let Some(f) = &filter {
            scan.filter(f)?.prefilter(true);
        }
        let flat = match (keyword, q) {
            (None, Some(q)) => {
                probe(scan.nearest("vec", q, rerank::fetch(fetch))?);
                // A part with no vector index is searched by its embeddings held in memory.
                rows::nearest_flat(ds, "vec", q, fetch, filter.as_deref()).await?
            }
            (Some(k), _) => {
                scan.full_text_search(fts(k).limit(Some(fetch as i64)))?;
                None
            }
            (None, None) => anyhow::bail!("a vector list without a query vector"),
        };
        let how = match (keyword, flat.is_some()) {
            (Some(_), _) => "keyword",
            (None, true) => "flat",
            (None, false) => "vector",
        };
        let indexed = flat.is_none();
        let mut ids = match flat {
            Some(ids) => ids,
            None => rows::ids(scan).await?,
        };
        let unheld = rows::keep_held(ds, &mut ids);
        // The index's candidates scored again by their stored vectors, the nearest `fetch` kept.
        let reranked = match (keyword, q) {
            (None, Some(q)) if indexed => rerank::exact(ds, "vec", q, &mut ids, Some(fetch)).await,
            _ => Default::default(),
        };
        if let Ok(mut l) = slow.lists.lock() {
            l.push(format!(
                "part {part} {how} {} ms {} rows{}{reranked}",
                t.elapsed().as_millis(),
                ids.len(),
                match unheld {
                    0 => String::new(),
                    n => format!(" ({n} in fragments the part no longer has, dropped)"),
                }
            ));
        }
        Ok(ids)
    };
    // What the vector side needs from the keyword side: the parts and whether there is a keyword ranking, once the
    // index is open; then the ids the keyword lists named in each part, whose rows are read there (with their
    // embedding). A side that fails drops its sender, and the other stops waiting on it.
    let (setup_tx, setup_rx) =
        tokio::sync::oneshot::channel::<(Vec<(Dataset, Option<String>)>, bool, Vec<bool>)>();
    // Per part, the ids the keyword lists named, and the any-terms query's scorer (the rows only vector lists found
    // are scored by keyword with it, below).
    type Scorer = Option<Arc<std::sync::Mutex<bm25f::KeywordScorer>>>;
    let (named_tx, named_rx) = tokio::sync::oneshot::channel::<Vec<(HashSet<u64>, Scorer)>>();
    let (vector_side, found) = tokio::join!(
        async {
            // None without an embedder (the local model not fetched, and offline): keyword lists alone.
            let embedding = Stage::Embed.start();
            hot::searched(scope);
            let v = embed_query(query).await;
            drop(embedding);
            if v.is_none() {
                ranked_unembedded();
            }
            slow.mark("embed");
            let q_vec = v.map(Float32Array::from);
            let (Some(q), Ok((parts, by_word, by_index))) = (q_vec.as_ref(), setup_rx.await) else {
                return Ok::<_, anyhow::Error>((q_vec, vec![], vec![], vec![]));
            };
            // The vector lists as soon as both the vector and the index are in, beside the keyword lists.
            let wanted = lists_of(&parts, by_word);
            // The vector lists, and beside them the keyword hits' distances in each part whose vector index scores
            // them ([`vectors_by_index`]), once the keyword lists name them.
            let lists = futures::future::try_join_all(wanted.iter().filter(|l| !l.1).map(
                |(part, _, filter)| list(&parts[*part].0, *part, filter.clone(), None, Some(q)),
            ));
            let by_keyword = async {
                let named = named_rx.await.ok()?;
                let distances = futures::future::join_all(parts.iter().enumerate().map(
                    |(part, (ds, _))| {
                        let (named, by_index) = (&named[part].0, by_index[part]);
                        async move {
                            if !by_index {
                                return Ok(None);
                            }
                            let t = std::time::Instant::now();
                            let (d, read) = index_distances(ds, named, q).await?;
                            if let Ok(mut l) = slow.lists.lock() {
                                l.push(format!(
                                    "part {part} keyword distances {} ms by the vector index, {read} of {} embeddings read",
                                    t.elapsed().as_millis(),
                                    named.len()
                                ));
                            }
                            anyhow::Ok(Some(d))
                        }
                    },
                ))
                .await;
                Some((named, distances))
            };
            let (by_vector, by_keyword) = tokio::join!(lists, by_keyword);
            let by_vector: Vec<Vec<(u64, Option<f32>)>> = by_vector?;
            slow.mark("vector lists");
            // The rows only vector lists name, read without the embedding, a tenth of the bytes, from the cache
            // that keeps rows that way ([`KEYED_ROWS`]): on a production deployment most of a search's time was its
            // rows read from storage, 1 to 5 s, the embeddings most of their bytes.
            let Some((named, distances)) = by_keyword else {
                return Ok((q_vec, by_vector, vec![], vec![]));
            };
            let distances: Vec<Option<HashMap<u64, f32>>> =
                distances.into_iter().collect::<Result<_>>()?;
            let vector_rows = futures::future::try_join_all(parts.iter().enumerate().map(
                |(part, (ds, _))| {
                    let ids: Vec<u64> = wanted
                        .iter()
                        .filter(|l| !l.1)
                        .zip(&by_vector)
                        .filter(|(l, _)| l.0 == part)
                        .flat_map(|(_, ids)| ids.iter().map(|(id, _)| *id))
                        .filter(|id| !named[part].0.contains(id))
                        .collect::<HashSet<u64>>()
                        .into_iter()
                        .collect();
                    let scorer = named[part].1.clone();
                    let by_index = by_index[part];
                    async move {
                        let t = std::time::Instant::now();
                        let _t = Stage::RowReads.start();
                        let asked = ids.len();
                        let (mut rows, taken) = keyed_rows_counted(ds, ids).await?;
                        // Their keyword scores, from their text: those the any-terms query matches are scored by
                        // keyword below, and by vector from their embedding as every keyword hit is, so their
                        // embeddings are read too.
                        let mut scores: Option<HashMap<u64, Option<f32>>> = None;
                        if let Some(scorer) = scorer {
                            let mut scorer = scorer.lock().unwrap();
                            let scores = scores.insert(HashMap::new());
                            for (id, row) in &rows {
                                let f = &row.fact;
                                let texts =
                                    fts_texts(&f.entity, &f.predicate, &f.value, f.quote.as_deref(), f.valid_from);
                                scores.insert(*id, scorer.score(&texts));
                            }
                        }
                        let scored: Vec<u64> = scores
                            .iter()
                            .flatten()
                            .filter_map(|(id, x)| x.map(|_| *id))
                            .collect();
                        // Scored by vector from the distance their list gave, where the part's vector index
                        // scores keyword hits too ([`vectors_by_index`]); else from their embeddings.
                        let scored = match by_index {
                            true => vec![],
                            false => scored,
                        };
                        let embedded = scored.len();
                        let (with, (taken_with, vecs_with)) = fact_rows_counted(ds, scored).await?;
                        rows.extend(with);
                        if let Ok(mut l) = slow.lists.lock() {
                            l.push(format!(
                                "part {part} vector rows {} ms {taken} of {asked} taken from storage, \
                                 {taken_with} of {embedded} matched by keyword with the embedding, {vecs_with} embeddings{}",
                                t.elapsed().as_millis(),
                                if scores.is_none() { ", no keyword scorer" } else { "" },
                            ));
                        }
                        anyhow::Ok((rows, scores))
                    }
                },
            ))
            .await?;
            slow.mark("vector rows");
            Ok((q_vec, by_vector, vector_rows, distances))
        },
        async {
            let index = index_for(store, scope, pin).await?;
            slow.mark("index");
            let (current, tail) = store.fact_files(scope, &index.held).await?;
            slow.mark("files");
            // The unindexed tail's embeddings (below), started now rather than after the index lists: the tail
            // cache usually holds them (`warm`), and when it doesn't they cost the query's embedding wait at most.
            // A tail too large to embed is found by keyword only, and gone over at the end, off the async workers
            // ([`each_picked`]): never all decoded at once here.
            let tail_rows: usize = tail
                .iter()
                .flat_map(|(_, rows)| rows.iter())
                .map(RecordBatch::num_rows)
                .sum();
            let (tail_facts, big_tail): (Vec<(String, Fact)>, Vec<RecordBatch>) =
                match tail_rows > TAIL_EMBED_MAX {
                    false => (
                        tail.iter()
                            .flat_map(|(_, rows)| rows.iter())
                            .flat_map(|b| crate::decode_facts(b, "source_episodes"))
                            .collect(),
                        vec![],
                    ),
                    true => (
                        vec![],
                        tail.iter()
                            .flat_map(|(_, rows)| rows.iter().cloned())
                            .collect(),
                    ),
                };
            drop(tail);
            let tail_vecs = match tail_facts.len() {
                0 => None,
                n if n > TAIL_EMBED_MAX => None,
                _ => {
                    let texts: Vec<String> = tail_facts
                        .iter()
                        .map(|(_, f)| fact_text(&f.entity, &f.predicate, &f.value))
                        .collect();
                    let v = embed_tail_for_search(store, scope, &texts).await;
                    if v.is_none() {
                        ranked_unembedded();
                    }
                    v
                }
            };
            slow.mark("tail embedded");
            let cols: Vec<&str> = FTS_FIELDS.iter().map(|f| f.0).collect();
            let keep = fewest(index.open.as_ref(), &cols, &ordered, MAX_TERMS, TERM_ROWS).await;
            if let Some(k) = &keep {
                slow.searched
                    .store(k.len(), std::sync::atomic::Ordering::Relaxed);
            }
            let keyword = keyword_query(&ordered, rank.classic, keep.as_ref())?;
            // The keyword lists, all at once, then their rows: only a keyword list's rows need their embedding (a
            // keyword hit is scored by vector from it, `for_list`), so they are read with it, each part's in one
            // read (see `fact_rows`), except where the part's vector index scores them ([`vectors_by_index`]).
            let parts = parts_of(&index);
            let wanted = lists_of(&parts, keyword.is_some());
            // Whether each part's vector index scores its keyword hits, decided once for both sides.
            let by_index: Vec<bool> =
                futures::future::join_all(parts.iter().map(|(ds, _)| vectors_by_index(ds))).await;
            let _ = setup_tx.send((parts.clone(), keyword.is_some(), by_index.clone()));
            // Each part's any-terms query's scorer, read beside the lists: the rows only vector lists found are scored
            // by it from their text, the scores the query would give them (no second keyword query, and no list of
            // every match). None where it can't be read exactly; those rows ask the index (below).
            let scorers = async {
                let Some(any_terms) = keyword.as_ref().filter(|_| rescore) else {
                    return vec![None; parts.len()];
                };
                futures::future::join_all(parts.iter().map(async |(ds, _)| {
                    match bm25f::KeywordScorer::of(ds, any_terms).await {
                        Ok(s) => s.map(|s| Arc::new(std::sync::Mutex::new(s))),
                        Err(e) => {
                            eprintln!(
                                "memstore: keyword scores asked of the index (no scorer: {e:#})"
                            );
                            reload_part_if_missing(ds, &e);
                            None
                        }
                    }
                }))
                .await
            };
            let (by_keyword, scorers) = tokio::join!(
                futures::future::try_join_all(wanted.iter().filter(|l| l.1).map(
                    |(part, _, filter)| {
                        list(
                            &parts[*part].0,
                            *part,
                            filter.clone(),
                            keyword.as_ref(),
                            None,
                        )
                    },
                )),
                scorers
            );
            let by_keyword: Vec<Vec<(u64, Option<f32>)>> = by_keyword?;
            slow.mark("keyword lists");
            let _ = named_tx.send(
                (0..parts.len())
                    .map(|part| {
                        let named = wanted
                            .iter()
                            .filter(|l| l.1)
                            .zip(&by_keyword)
                            .filter(|(l, _)| l.0 == part)
                            .flat_map(|(_, ids)| ids.iter().map(|(id, _)| *id))
                            .collect();
                        (named, scorers[part].clone())
                    })
                    .collect(),
            );
            let keyword_rows = futures::future::try_join_all(parts.iter().enumerate().map(
                |(part, (ds, _))| {
                    let ids: Vec<u64> = wanted
                        .iter()
                        .filter(|l| l.1)
                        .zip(&by_keyword)
                        .filter(|(l, _)| l.0 == part)
                        .flat_map(|(_, ids)| ids.iter().map(|(id, _)| *id))
                        .collect();
                    let by_index = by_index[part];
                    async move {
                        let t = std::time::Instant::now();
                        let _t = Stage::RowReads.start();
                        let asked = ids.len();
                        // Without their embeddings where the part's vector index scores them ([`vectors_by_index`]).
                        let (rows, (taken, vecs)) = match by_index {
                            true => (keyed_rows_counted(ds, ids).await.map(|(r, t)| (r, (t, 0))))?,
                            false => fact_rows_counted(ds, ids).await?,
                        };
                        if let Ok(mut l) = slow.lists.lock() {
                            l.push(format!(
                                "part {part} keyword rows {} ms {taken} of {asked} taken from storage, {vecs} embeddings",
                                t.elapsed().as_millis(),
                            ));
                        }
                        anyhow::Ok(rows)
                    }
                },
            ))
            .await?;
            slow.mark("keyword rows");
            Ok::<_, anyhow::Error>((
                index,
                current,
                tail_facts,
                big_tail,
                tail_vecs,
                keyword,
                by_keyword,
                keyword_rows,
                scorers,
            ))
        }
    );
    let (
        index,
        current,
        tail_facts,
        big_tail,
        tail_vecs,
        keyword,
        by_keyword,
        mut fetched,
        scorers,
    ) = found?;
    let (q_vec, by_vector, vector_rows, distances) = vector_side?;
    // Per part, the keyword scores of the rows only vector lists found (None where the any-terms query doesn't match).
    let mut scores: Vec<Option<HashMap<u64, Option<f32>>>> = vec![None; fetched.len()];
    for (part, (rows, s)) in vector_rows.into_iter().enumerate() {
        fetched[part].extend(rows);
        scores[part] = s;
    }
    slow.mark("rows");
    let current = index.trusted(current);
    let parts = parts_of(&index);
    let wanted = lists_of(&parts, keyword.is_some());
    // Supersession: under now/as_of, a hit on a one-valued attribute is dropped when the reader
    // can see a newer version of it (see `newest_versions`). Decided per reader at read time,
    // never in the index, so a version one principal can't see never hides one they can.
    let one = |f: &Fact| {
        valid_at.is_some()
            && vis.schema.as_ref().is_some_and(|s| {
                s.card(f.entity_type.as_deref(), &f.predicate) == crate::query::schema::Card::One
            })
    };
    let mut newest: HashMap<VersionKey, VersionRank> = HashMap::new();
    let mut looked_up: std::collections::BTreeSet<VersionKey> = Default::default();
    let rank_at = valid_at.unwrap_or(i64::MAX);
    let superseded = |f: &Fact, newest: &HashMap<VersionKey, VersionRank>| {
        one(f)
            && newest
                .get(&(f.entity.to_string(), f.predicate.to_string()))
                .is_some_and(|(a, c, from, id)| (*a, *c, *from, id) > vis.rank(f, rank_at))
    };
    // Looks up the keys of one-valued hits not looked up yet; returns how many hits are current.
    let settle = async |newest: &mut HashMap<VersionKey, VersionRank>,
                        looked_up: &mut std::collections::BTreeSet<VersionKey>|
           -> Result<usize> {
        let todo: std::collections::BTreeSet<VersionKey> = hits
            .lock()
            .unwrap()
            .values()
            .filter(|h| one(&h.fact))
            .map(|h| (h.fact.entity.to_string(), h.fact.predicate.to_string()))
            .filter(|key| !looked_up.contains(key))
            .collect();
        if !todo.is_empty() {
            let t = valid_at.unwrap_or(i64::MAX);
            newest.extend(newest_versions(store, scope, vis, who, &todo, t, None).await?);
            looked_up.extend(todo);
        }
        Ok(hits
            .lock()
            .unwrap()
            .values()
            .filter(|h| !superseded(&h.fact, newest))
            .count())
    };
    // Index rows as candidates: each with its keyword score (`_score`, when the batch is a keyword ranking)
    // or its distance (`_distance`). Keyword hits are scored by vector too (by the part's vector index, or from their
    // stored embedding: [`vectors_by_index`]), so
    // every candidate has both signals: otherwise a fact that only keywords find (outside the nearest pool,
    // say behind hundreds of near-duplicates of one entity) is outvoted by any fact both lists happen to hold.
    let q: &[f32] = q_vec.as_ref().map_or(&[], |v| v.values().as_ref());
    // Never share preparation across requests: visibility and matches depend on the principal and query.
    let prepared: std::sync::Mutex<PreparedCandidates> = Default::default();
    // Each read row's distance from the query by its part's vector index, where that scores keyword hits
    // ([`vectors_by_index`]): the keyword hits', and the vector lists' own (scored by keyword too, below).
    let mut known: HashMap<usize, f32> = HashMap::new();
    for (part, d) in distances.iter().enumerate() {
        let Some(d) = d else { continue };
        let rows = &fetched[part];
        let listed = wanted
            .iter()
            .filter(|l| !l.1)
            .zip(by_vector.iter())
            .filter(|(l, _)| l.0 == part)
            .flat_map(|(_, ids)| ids.iter().filter_map(|(id, x)| x.map(|x| (*id, x))));
        for (id, x) in d.iter().map(|(id, x)| (*id, *x)).chain(listed) {
            if let Some(r) = rows.get(&id) {
                known.entry(Arc::as_ptr(r) as usize).or_insert(x);
            }
        }
    }
    // A list's rows, each with its score in the keyword ranking (`by_word`) or its distance in the vector one.
    let take = |rows: &[(Arc<FactRow>, Option<f32>)], by_word: bool| {
        let mut prepared = prepared.lock().unwrap();
        for (row, x) in rows {
            if !current.contains(&*row.file) {
                continue;
            }
            let known = known.get(&(Arc::as_ptr(row) as usize)).copied();
            let Some((matched, d)) = prepared.for_list(row, q, by_word, *x, known, prepare) else {
                continue;
            };
            let kw = x.filter(|_| by_word);
            consider(
                std::borrow::Cow::Borrowed(&row.fact),
                &row.commit,
                matched,
                kw,
                d,
                false,
            );
        }
    };
    // Whether some ranked list was cut at `fetch` rows (more candidates exist past it).
    let mut saturated = false;
    // Every list in its place, its rows taken in that order.
    let (mut by_keyword, mut by_vector) = (by_keyword.into_iter(), by_vector.into_iter());
    let lists: Vec<_> = wanted
        .iter()
        .filter_map(|(part, by_word, _)| {
            let ids = match by_word {
                true => by_keyword.next(),
                false => by_vector.next(),
            }?;
            Some((*part, *by_word, ids))
        })
        .collect();
    for (part, by_word, ids) in &lists {
        saturated |= ids.len() >= fetch;
        let rows = &fetched[*part];
        let listed: Vec<(Arc<FactRow>, Option<f32>)> =
            ids.iter().map(|(id, x)| (rows[id].clone(), *x)).collect();
        take(&listed, *by_word);
    }
    // Candidates the any-terms keyword ranking didn't reach (the vector list found them) that share a word
    // with the query: their keyword score too, so both signals rank every candidate. Their scores were computed from
    // their text with the part's scorer (`scores`), by the rows the vector lists read them from; a part without one (a
    // classic ranking, an index that doesn't cover the part whole) asks the index (a keyword search over just them).
    let unscored: Vec<Lit> = hits
        .lock()
        .unwrap()
        .values()
        .filter(|h| h.bm25 == 0.0 && h.terms_matched > 0 && !h.from_tail)
        .map(|h| Lit::Str(h.fact.fact_id.to_string()))
        .collect();
    if let Some(any_terms) = &keyword
        && !unscored.is_empty()
        && !rank.classic
    {
        let wanted_ids: HashSet<FactId> = unscored
            .iter()
            .filter_map(|l| match l {
                Lit::Str(s) => Some(FactId::from(s)),
                _ => None,
            })
            .collect();
        let only = Filter::In(Col::FactId, unscored.clone()).to_sql();
        let scored =
            futures::future::try_join_all(parts.iter().enumerate().map(|(part, (ds, _))| {
                let (only, n) = (&only, unscored.len());
                let (scored, fetched, wanted_ids) = (&scores[part], &fetched[part], &wanted_ids);
                let scorer = &scorers[part];
                async move {
                    // Every row the lists read of those facts (scored by vector by the part's vector index, or from
                    // its embedding, read with the row: [`vectors_by_index`]), with its score: computed already for the vector
                    // lists' rows, from its text for the others. Best first, ties by row id, as the index lists them.
                    if let Some(scorer) = scorer {
                        let mut scorer = scorer.lock().unwrap();
                        let mut rows: Vec<(u64, Arc<FactRow>, f32)> = fetched
                            .iter()
                            .filter(|(_, r)| wanted_ids.contains(&r.fact.fact_id))
                            .filter_map(|(id, r)| {
                                let x = match scored.as_ref().and_then(|s| s.get(id)) {
                                    Some(x) => (*x)?,
                                    None => {
                                        let f = &r.fact;
                                        scorer.score(&fts_texts(
                                            &f.entity,
                                            &f.predicate,
                                            &f.value,
                                            f.quote.as_deref(),
                                            f.valid_from,
                                        ))?
                                    }
                                };
                                Some((*id, r.clone(), x))
                            })
                            .collect();
                        rows.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(&b.0)));
                        return anyhow::Ok(
                            rows.into_iter()
                                .map(|(_, r, x)| (r, Some(x)))
                                .collect::<Vec<_>>(),
                        );
                    }
                    let mut scan = ds.scan();
                    scan.filter(only)?.prefilter(true);
                    scan.full_text_search(fts(any_terms).limit(Some(n as i64)))?;
                    let ids = rows::ids(scan).await?;
                    let rows = fact_rows(ds, ids.iter().map(|(id, _)| *id).collect()).await?;
                    anyhow::Ok(
                        ids.iter()
                            .map(|(id, x)| (rows[id].clone(), *x))
                            .collect::<Vec<_>>(),
                    )
                }
            }))
            .await?;
        for rows in &scored {
            take(rows, true);
        }
    }
    slow.mark("rescored");

    // The unindexed tail: newer, rewritten or newly-deleted-from data files, scanned directly.
    // Its facts were embedded with the query, unless there are more than TAIL_EMBED_MAX of them (after a
    // compaction, say), when they are found by keyword only until the next index update.
    let tail_vecs = match &q_vec {
        Some(q) => tail_vecs.map(|v| (v, q)),
        None => None,
    };
    for (i, (commit, fact)) in tail_facts.into_iter().enumerate() {
        // Squared L2, as Lance reports `_distance`, so tail and index rows rank on one scale.
        let d = tail_vecs.as_ref().map(|(v, q)| {
            v[i].iter()
                .zip(q.values().iter())
                .map(|(a, b)| (a - b) * (a - b))
                .sum::<f32>()
        });
        if let Some(matched) = prepare(&fact, &commit) {
            consider(
                std::borrow::Cow::Owned(fact),
                &commit,
                matched,
                Some(0.0),
                d,
                true,
            );
        }
    }
    // A tail too large to embed (every fact, while the index is missing): by keyword only, so only its facts sharing a
    // word with the query count. Those are picked off the async workers ([`each_picked`]), with the filter, and only
    // they are checked against what this reader may see, here, as `prepare` checks them.
    if !big_tail.is_empty() {
        let (q_stems, only) = (Arc::new(q_stems.clone()), filter.cloned());
        let pick = move |fact: &Fact| {
            if only.as_ref().is_some_and(|flt| !flt.matches(fact)) {
                return None;
            }
            let matched = stems_matched(fact, &q_stems);
            (matched > 0).then_some(matched)
        };
        each_picked(
            store,
            &scope.namespace(),
            big_tail,
            pick,
            |(commit, fact, matched)| {
                if vis.allows(&commit, &fact, who, valid_at) {
                    consider(
                        std::borrow::Cow::Owned(fact),
                        &commit,
                        matched,
                        Some(0.0),
                        None,
                        true,
                    );
                }
            },
        )
        .await;
    }
    slow.mark("tail");
    settle(&mut newest, &mut looked_up).await?;
    slow.mark("settled");

    // Keyword ranking is by BM25 (IDF-weighted: a rare word counts for more than a common one).
    // Rows from the unindexed tail have no BM25 yet; they get the share of the query's
    // informative terms they contain, times the best indexed score, so a fresh exact match
    // ranks with the best hits.
    // ponytail: the tail estimate ignores IDF; keep index-wide term stats if fresh rows misrank.
    let (mut out, replaced): (Vec<Hit>, Vec<Hit>) = hits
        .into_inner()
        .unwrap()
        .into_values()
        .partition(|h| !superseded(&h.fact, &newest));
    // An explanation's: each version the reader may read that a newer one they may read replaced, never scored.
    let mut missed: Vec<Miss> = vec![];
    if explain {
        for mut h in replaced {
            h.parts.similarity = h.distance.map(|d| (1.0 - d / 2.0).max(0.0));
            let by = newest
                .get(&(h.fact.entity.to_string(), h.fact.predicate.to_string()))
                .map(|(_, _, _, id)| id.clone())
                .unwrap_or_default();
            missed.push(Miss {
                hit: h,
                cut: Cut::Superseded(by),
            });
        }
    }
    let top = out
        .iter()
        .filter(|h| !h.from_tail)
        .map(|h| h.bm25)
        .fold(1.0_f32, f32::max);
    let n_terms = q_terms.len().max(1) as f32;
    for h in out.iter_mut().filter(|h| h.from_tail) {
        h.bm25 = top * h.terms_matched as f32 / n_terms;
    }
    // Fuse the keyword and vector signals. Each is a fact's keyword score (BM25F, see [`keyword_query`]) and
    // its cosine similarity (1 - d/2 for unit vectors at squared L2 distance d), optionally scaled by recency
    // (the classic ranking's alone: the time a query names is the time term, below).
    for h in out.iter_mut() {
        h.recency = match rank.classic {
            true => recency_bias(h.fact.valid_from, rank.as_of),
            false => 1.0,
        };
    }
    let kw = |h: &Hit| h.bm25 * h.recency;
    let sim = |h: &Hit| h.distance.map(|d| (1.0 - d / 2.0).max(0.0) * h.recency);
    let tiebreak = |a: &Hit, b: &Hit| {
        b.terms_matched
            .cmp(&a.terms_matched)
            .then(a.fact.fact_id.cmp(&b.fact.fact_id))
    };
    let n_kw = out.iter().filter(|h| h.bm25 > 0.0).count();
    let n_sem = out.iter().filter(|h| h.distance.is_some()).count();
    // A convex combination of the min-max normalized scores, [`ALPHA`] of meaning and the rest keyword (a side
    // a fact lacks counts 0); with fewer than 3 hits in a list its scores say little, and reciprocal-rank
    // fusion (k = 60) ranks instead.
    // The graph ranking fuses by reciprocal rank always, with Graphiti's k (`graph::k`), so that a third list, the
    // walk's, can be merged the same way (see `graph`).
    let by_graph = rank.graph && !rank.classic;
    if n_kw >= 3 && n_sem >= 3 && !rank.classic && !by_graph {
        let span = |v: &mut dyn Iterator<Item = f32>| {
            v.fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), x| {
                (lo.min(x), hi.max(x))
            })
        };
        let (klo, khi) = span(&mut out.iter().filter(|h| h.bm25 > 0.0).map(kw));
        let (slo, shi) = span(&mut out.iter().filter_map(sim));
        let norm = |x: f32, lo: f32, hi: f32| if hi > lo { (x - lo) / (hi - lo) } else { 1.0 };
        for h in out.iter_mut() {
            let k = if h.bm25 > 0.0 {
                norm(kw(h), klo, khi)
            } else {
                0.0
            };
            let s = sim(h).map_or(0.0, |x| norm(x, slo, shi));
            h.score = ALPHA * s + (1.0 - ALPHA) * k;
            h.parts.fusion = "blend";
            h.parts.keyword = (1.0 - ALPHA) * k;
            h.parts.meaning = ALPHA * s;
        }
    } else {
        let rrf_k = match by_graph {
            true => graph::K,
            false => RRF_K,
        };
        out.sort_by(|a, b| kw(b).total_cmp(&kw(a)).then(tiebreak(a, b)));
        for (r, h) in out.iter_mut().filter(|h| h.bm25 > 0.0).enumerate() {
            h.score += 1.0 / (rrf_k + r as f32);
            h.parts.keyword = 1.0 / (rrf_k + r as f32);
        }
        let sem = |h: &Hit| sim(h).unwrap_or(f32::NEG_INFINITY);
        out.sort_by(|a, b| sem(b).total_cmp(&sem(a)).then(tiebreak(a, b)));
        for (r, h) in out.iter_mut().filter(|h| h.distance.is_some()).enumerate() {
            h.score += 1.0 / (rrf_k + r as f32);
            h.parts.meaning = 1.0 / (rrf_k + r as f32);
        }
        for h in out.iter_mut() {
            h.parts.fusion = "rrf";
        }
    }
    for h in out.iter_mut() {
        h.parts.similarity = h.distance.map(|d| (1.0 - d / 2.0).max(0.0));
        h.parts.origin = 1.0;
        h.parts.time = 1.0;
    }
    // What only an agent wrote ranks below what was observed or stated about as well matched (`AGENT_SCALE`). The
    // classic ranking is the ranking as it was, so it is left alone.
    for h in out.iter_mut() {
        h.origin = vis.fact_origin(&h.fact);
        if h.origin == Some(crate::origin::Origin::Agent) && !rank.classic {
            h.score *= AGENT_SCALE;
            h.parts.origin = AGENT_SCALE;
        }
    }
    // The time the query names: a fact stated in it, or whose value names one of its years, is in time; one
    // whose value names only other years counts [`TIME_DAMP`] as much. In-time facts then rank first,
    // keeping their order.
    if let Some(w) = &window {
        for h in out.iter_mut() {
            // The time the value itself states (a date, a month, a year), if any.
            let stated = when::stated(&h.fact.value);
            let named = stated.as_ref().is_some_and(|s| s.overlaps(w));
            h.in_window = w.contains(h.fact.valid_from) || named;
            if stated.is_some() && !named {
                h.score *= TIME_DAMP;
                h.parts.time *= TIME_DAMP;
            }
        }
        // In time first, each side in score order.
        for h in out.iter_mut().filter(|h| h.in_window) {
            h.score += 1.0;
            h.parts.time_first = true;
        }
    }
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then(kw(b).total_cmp(&kw(a)))
            .then(tiebreak(a, b))
    });
    // An explanation's: every scored candidate, in rank order, and why those not shown were cut where ranking said.
    let scored: Vec<Hit> = match explain {
        true => out.clone(),
        false => vec![],
    };
    let mut cut: HashMap<FactId, Cut> = HashMap::new();
    // Records of what happened under one name are one running story: the newest tell where it stands now, and an
    // older one its words matched would serve a state since moved on. Of each name's, the newest
    // `NEWEST_RECORDS` hits stay, in rank order.
    let mut newest_records: HashMap<&str, Vec<i64>> = HashMap::new();
    for h in out
        .iter()
        .filter(|h| h.fact.predicate == crate::WHAT_HAPPENED)
    {
        newest_records
            .entry(h.fact.entity.as_str())
            .or_default()
            .push(h.fact.valid_from);
    }
    let cutoff: HashMap<String, i64> = newest_records
        .into_iter()
        .filter_map(|(e, mut at)| {
            at.sort_unstable_by(|a, b| b.cmp(a));
            at.get(NEWEST_RECORDS - 1).map(|&t| (e.to_string(), t))
        })
        .collect();
    out.retain(|h| {
        let keep = h.fact.predicate != crate::WHAT_HAPPENED
            || cutoff
                .get(h.fact.entity.as_str())
                .is_none_or(|&t| h.fact.valid_from >= t);
        if explain && !keep {
            cut.insert(h.fact.fact_id.clone(), Cut::OlderRecord);
        }
        keep
    });
    // A dream's names of a thing (`_name`, `_alias`) are for finding it by another name (`match`, a passage search's
    // name variants), not what it holds: never a hit, nor a group's member (below), where they would push out what
    // the thing's facts say.
    out.retain(|h| !crate::dream_name(&h.fact));
    // What only an agent wrote, where a fact a person stated or a system observed says it too: the same thing in
    // other words under another name (a session's record restating what the person's kept note holds). Shown once,
    // as theirs; the agent's copy, labelled "an agent concluded", would only cast doubt on it. Covered when nearly
    // all its words (stemmed, [`COVER`]) are in the other's; a value of few words never is, so a bare "2" or "yes"
    // isn't cut by any fact that happens to hold it.
    if !rank.classic {
        use crate::origin::Origin;
        let words = |f: &Fact| stems(&format!("{} {}", f.predicate, f.value));
        let firm: Vec<Firm> = out
            .iter()
            .filter(|h| h.origin.is_some_and(|o| o > Origin::Agent))
            .map(|h| Firm {
                id: h.fact.fact_id.clone(),
                words: words(&h.fact),
                terms_matched: h.terms_matched,
            })
            .collect();
        if !firm.is_empty() {
            out.retain(|h| {
                if h.origin != Some(Origin::Agent) {
                    return true;
                }
                let by = covered_by(
                    &h.fact.value,
                    h.fact.value_ref.is_some(),
                    h.terms_matched,
                    &firm,
                    COVER,
                );
                match by {
                    Some(id) => {
                        if explain {
                            cut.insert(h.fact.fact_id.clone(), Cut::Duplicate(id.clone()));
                        }
                        false
                    }
                    None => true,
                }
            });
        }
    }
    // Near-duplicates: facts about the same entity that say the same thing (the same value but for case,
    // spacing and punctuation) show once, the best ranked; the others come with it in a group, or not at all.
    let same = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let mut kept: Vec<Hit> = Vec::with_capacity(out.len());
    // The hits each kept hit folded in by a dream's link (other words, so other facts): should the kept hit be shown
    // only in another hit's group, they are hits again in its place, never lost with it.
    let mut folded: Vec<Vec<Hit>> = vec![];
    // How many of each kept hit's sources are its own (a fold adds the folded facts' sources after them).
    let mut own: Vec<usize> = vec![];
    if !rank.classic {
        // So do facts a dream linked as duplicates, where this reader may read the link: each joins its group, and
        // the one shown cites the others' sources too (both citations kept).
        let linked = vis.duplicates(who);
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        for h in out {
            let by_value = (h.fact.entity.to_string(), same(&h.fact.value));
            // A group is keyed by its lead's id, beside the (entity, value) keys of the facts that say the same.
            let by_link = linked
                .get(&h.fact.fact_id)
                .map(|g| (String::new(), g.to_string()));
            let (at, link) = match seen.get(&by_value) {
                Some(i) => (Some(*i), false),
                None => match by_link.as_ref().and_then(|k| seen.get(k)) {
                    Some(&i) => {
                        let mut shown = kept[i].fact.source_episodes.to_vec();
                        for e in h.fact.source_episodes.iter() {
                            if !shown.contains(e) {
                                shown.push(e.clone());
                            }
                        }
                        kept[i].fact.source_episodes = shown.into();
                        (Some(i), true)
                    }
                    None => (None, false),
                },
            };
            let at = match at {
                Some(i) => {
                    if explain {
                        cut.insert(
                            h.fact.fact_id.clone(),
                            Cut::Duplicate(kept[i].fact.fact_id.clone()),
                        );
                    }
                    kept[i].group.push(h.fact.clone());
                    if link {
                        folded[i].push(h);
                    }
                    i
                }
                None => {
                    own.push(h.fact.source_episodes.len());
                    kept.push(h);
                    folded.push(vec![]);
                    kept.len() - 1
                }
            };
            seen.entry(by_value).or_insert(at);
            if let Some(k) = by_link {
                seen.entry(k).or_insert(at);
            }
        }
    } else {
        folded = out.iter().map(|_| vec![]).collect();
        own = out.iter().map(|h| h.fact.source_episodes.len()).collect();
        kept = out;
    }
    if rank.group == 0 {
        for h in kept.iter_mut() {
            h.group.clear();
        }
        kept.truncate(k);
        missed.extend(misses_of(scored, &kept, cut));
        return Ok((kept, saturated, missed));
    }
    // Groups: each hit brings the other facts about its entity from its source episodes, then the other
    // items of its list (same entity and predicate), best ranked first, up to `rank.group`; a fact shown in
    // a group isn't shown again, and a group is one of the `k`. Each group takes at most `rank.group` other
    // hits, so the `k`-th group's hit is among the first (group + 1) * k: their entities are every group's,
    // and a group is the same at every `k` that shows it.
    //
    // A group needs only its own entity's facts, so the facts of an entity are read when a hit about it is first
    // to lead a group, with those of the next hits' entities (`GROUP_READ_AHEAD`): a search reads the facts of
    // about as many entities as it shows groups, not of every entity among the first (group + 1) * k hits, and its
    // groups are the same.
    let groupable: HashSet<String> = kept
        .iter()
        .take((rank.group + 1) * k + 10)
        .map(|h| h.fact.entity.to_string())
        .collect();
    let mut about: HashMap<String, Vec<Fact>> = HashMap::new();
    let mut read: HashSet<String> = HashSet::new();
    let mut grouping = Grouping::default();
    let read_about = async |entities: Vec<String>,
                            about: &mut HashMap<String, Vec<Fact>>,
                            grouping: &mut Grouping|
           -> Result<()> {
        let t = std::time::Instant::now();
        grouping.reads += 1;
        grouping.entities += entities.len();
        let lits = entities.into_iter().map(Lit::Str).collect();
        let rows = scan(store, scope, &Filter::In(Col::Entity, lits), false).await?;
        grouping.scan_ms += t.elapsed().as_secs_f64() * 1000.0;
        grouping.rows += rows.len();
        for (commit, f) in rows {
            let key = (f.entity.to_string(), f.predicate.to_string());
            if crate::dream_name(&f)
                || !vis.allows(&commit, &f, who, valid_at)
                || filter.is_some_and(|flt| !flt.matches(&f))
                || (one(&f) && (!looked_up.contains(&key) || superseded(&f, &newest)))
            {
                continue;
            }
            about
                .entry(f.entity.to_string())
                .or_default()
                .push(vis.annotate(f, who));
        }
        grouping.ms += t.elapsed().as_secs_f64() * 1000.0;
        Ok(())
    };
    let rank_of: HashMap<FactId, usize> = kept
        .iter()
        .enumerate()
        .map(|(i, h)| (h.fact.fact_id.clone(), i))
        .collect();
    let mut shown: HashSet<FactId> = HashSet::new();
    let mut groups: Vec<Hit> = vec![];
    let mut queue: std::collections::VecDeque<(Hit, Vec<Hit>, usize)> = kept
        .into_iter()
        .zip(folded)
        .zip(own)
        .map(|((h, f), n)| (h, f, n))
        .collect();
    while let Some((mut h, linked, own)) = queue.pop_front() {
        if groups.len() >= k {
            break;
        }
        if !shown.contains(&h.fact.fact_id)
            && groupable.contains(h.fact.entity.as_str())
            && !read.contains(h.fact.entity.as_str())
        {
            let ahead = k - groups.len() + GROUP_READ_AHEAD;
            let mut next: Vec<String> = vec![];
            for e in
                std::iter::once(&h.fact.entity).chain(queue.iter().map(|(q, _, _)| &q.fact.entity))
            {
                if next.len() >= ahead {
                    break;
                }
                if groupable.contains(e.as_str()) && read.insert(e.to_string()) {
                    next.push(e.to_string());
                }
            }
            read_about(next, &mut about, &mut grouping).await?;
        }
        if !shown.insert(h.fact.fact_id.clone()) {
            // Shown already, in a better hit's group: what a dream's link folded into it would go unseen with it, so
            // the first of them is a hit here instead (it leads its own group), the others folded into it.
            let mut rest: Vec<Hit> = linked
                .into_iter()
                .filter(|d| !shown.contains(&d.fact.fact_id))
                .collect();
            if !rest.is_empty() {
                let mut first = rest.remove(0);
                first.group = rest.iter().map(|d| d.fact.clone()).collect();
                let n = first.fact.source_episodes.len();
                queue.push_front((first, rest, n));
            }
            continue;
        }
        // What a dream's link folded in comes with the hit without taking a slot of its group: the hit cites it,
        // and it doesn't push out what else the thing holds.
        let free: HashSet<FactId> = linked.iter().map(|d| d.fact.fact_id.clone()).collect();
        let dups = std::mem::take(&mut h.group);
        // The facts its own sources cite join it first, not those of what it folded in.
        let sources: HashSet<&str> = h
            .fact
            .source_episodes
            .iter()
            .take(own)
            .map(|s| s.as_str())
            .collect();
        let mut more: Vec<(u8, usize, &Fact)> = about
            .get(h.fact.entity.as_str())
            .into_iter()
            .flatten()
            .filter(|f| f.fact_id != h.fact.fact_id && !shown.contains(&f.fact_id))
            .filter_map(|f| {
                let cited = f
                    .source_episodes
                    .iter()
                    .any(|e| sources.contains(e.as_str()));
                let listed = f.predicate == h.fact.predicate;
                let tier = match (cited, listed) {
                    (true, true) => 0,
                    (true, false) => 1,
                    (false, true) => 2,
                    (false, false) => return None,
                };
                let at = rank_of.get(&f.fact_id).copied();
                Some((tier, at.unwrap_or(usize::MAX), f))
            })
            .collect();
        more.sort_by(|a, b| {
            (a.0, a.1)
                .cmp(&(b.0, b.1))
                .then(b.2.valid_from.cmp(&a.2.valid_from))
                .then(a.2.fact_id.cmp(&b.2.fact_id))
        });
        let mut group: Vec<Fact> = vec![];
        let mut slots = 0;
        for f in dups
            .into_iter()
            .chain(more.into_iter().map(|(_, _, f)| f.clone()))
        {
            let linked = free.contains(&f.fact_id);
            if slots >= rank.group && !linked {
                continue;
            }
            if shown.insert(f.fact_id.clone()) {
                slots += usize::from(!linked);
                group.push(f);
            }
        }
        h.group = group;
        groups.push(h);
    }
    slow.mark("grouped");
    if let Ok(mut l) = slow.lists.lock() {
        l.push(format!(
            "groups {} entities in {} reads, {} rows, {:.0} ms ({:.0} ms reading them)",
            grouping.entities, grouping.reads, grouping.rows, grouping.ms, grouping.scan_ms
        ));
    }
    missed.extend(misses_of(scored, &groups, cut));
    Ok((groups, saturated, missed))
}

/// What reading the facts for a search's groups took: how many entities' facts, in how many reads, how many rows.
#[derive(Default)]
struct Grouping {
    entities: usize,
    reads: usize,
    rows: usize,
    ms: f64,
    scan_ms: f64,
}

/// Besides the entity of the hit about to lead a group, the facts of this many more of the next hits' entities are
/// read with it (beyond one per group still to show), so a hit shown already in a group, or a second hit about one
/// entity, rarely needs a read of its own.
const GROUP_READ_AHEAD: usize = 10;

/// The scored candidates (in rank order) that `shown` doesn't hold as a hit or in a hit's group, each with why: as
/// `cut` says, else it ranked below. A dream's names of a thing are never one (they are never hits).
fn misses_of(scored: Vec<Hit>, shown: &[Hit], mut cut: HashMap<FactId, Cut>) -> Vec<Miss> {
    let shown: HashSet<&FactId> = shown
        .iter()
        .flat_map(|h| std::iter::once(&h.fact).chain(&h.group))
        .map(|f| &f.fact_id)
        .collect();
    scored
        .into_iter()
        .filter(|h| !shown.contains(&h.fact.fact_id) && !crate::dream_name(&h.fact))
        .map(|mut h| {
            h.group.clear();
            let cut = cut.remove(&h.fact.fact_id).unwrap_or(Cut::Below);
            Miss { hit: h, cut }
        })
        .collect()
}

/// Every fact row with this key, as (commit id, fact), before visibility filtering: from the
/// index's BTree key index for files it holds that are still current, and by scanning the
/// unindexed tail for the rest.
pub async fn key_lookup(store: &Store, scope: &Scope, key: Key<'_>) -> Result<Vec<(String, Fact)>> {
    let index = open_cached(store, scope).await?;
    match key_lookup_in(store, scope, &index, key).await {
        Err(e) if worth_again(store, scope, &index, &e) => {
            let index = open_cached(store, scope).await?;
            key_lookup_in(store, scope, &index, key).await
        }
        r => r,
    }
}

async fn key_lookup_in(
    store: &Store,
    scope: &Scope,
    index: &OpenIndex,
    key: Key<'_>,
) -> Result<Vec<(String, Fact)>> {
    let (current, tail) = store.fact_files(scope, &index.held).await?;
    let current = index.trusted(current);
    let mut out = vec![];
    let literal = key.text().replace('\'', "''");
    for ds in [&index.open, &index.closed].into_iter().flatten() {
        // The key index finds the row ids; the rows come from the row cache.
        let mut scan = ds.scan();
        scan.filter(&format!("{} = '{literal}'", key.column()))?;
        let ids: Vec<u64> = rows::ids(scan)
            .await?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let rows = keyed_rows(ds, ids.clone()).await?;
        for id in &ids {
            let r = &rows[id];
            // Re-check the real fields: a value containing the separator could otherwise
            // make one key column value collide with another key's.
            if current.contains(&*r.file) && key.matches(&r.fact) {
                out.push((r.commit.to_string(), Fact::clone(&r.fact)));
            }
        }
    }
    for (_, rows) in &tail {
        for b in rows.iter() {
            // Match on the raw columns first; decode only the matching rows.
            // As the table cache holds them, as stored or coded ([`crate::Text`]).
            let col = |n: &str| crate::text(b, n).expect(n);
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

/// Bytes every index of namespace `ns` takes under the store's index location (0: none).
pub async fn namespace_index_bytes(store: &Store, ns: &str) -> Result<u64> {
    anyhow::ensure!(
        !ns.is_empty() && !ns.contains('/') && !ns.contains(".."),
        "bad namespace {ns:?}"
    );
    bytes_under(&format!(
        "{}/{ns}",
        store.index_base().trim_end_matches('/')
    ))
    .await
}

/// Bytes of every file under `dir` (a local path, `file://…`, `gs://…` or `s3://…`); 0 when there is none.
pub async fn bytes_under(dir: &str) -> Result<u64> {
    let local = dir.strip_prefix("file://").unwrap_or(dir);
    if !local.contains("://") {
        fn walk(p: &std::path::Path) -> u64 {
            match std::fs::read_dir(p) {
                Err(_) => 0,
                Ok(rd) => rd
                    .flatten()
                    .map(|e| match e.metadata() {
                        Ok(m) if m.is_dir() => walk(&e.path()),
                        Ok(m) => m.len(),
                        Err(_) => 0,
                    })
                    .sum(),
            }
        }
        return Ok(walk(std::path::Path::new(local)));
    }
    let (os, path) = lance::io::ObjectStore::from_uri(dir).await?;
    let mut n = 0;
    let mut files = os.read_dir_all(&path, None);
    while let Some(f) = files.try_next().await? {
        n += f.size;
    }
    Ok(n)
}

/// The names of the directories directly under `dir`, sorted; none when it doesn't exist.
pub async fn subdirs(dir: &str) -> Result<Vec<String>> {
    let local = dir.strip_prefix("file://").unwrap_or(dir);
    let mut out: Vec<String> = if !local.contains("://") {
        match std::fs::read_dir(local) {
            Err(_) => vec![],
            Ok(rd) => rd
                .flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().to_str().map(String::from))
                .collect(),
        }
    } else {
        let (os, path) = lance::io::ObjectStore::from_uri(dir).await?;
        os.read_dir(path).await.unwrap_or_default()
    };
    out.sort();
    Ok(out)
}

/// Delete `dir` and everything under it, and forget this process's open handles there.
pub async fn remove_dir(dir: &str) -> Result<()> {
    // Rows of the deleted indexes (forgotten memory among them) leave memory with them.
    forget_cached();
    let removed = delete_tree(dir).await;
    // Again once the files are gone: a read during the delete may have opened and cached them meanwhile.
    forget_cached();
    removed
}

/// Delete `dir` and everything under it; nothing there is fine, nor is a file another process deleted first.
async fn delete_tree(dir: &str) -> Result<()> {
    let local = dir.strip_prefix("file://").unwrap_or(dir);
    if local.contains("://") {
        return dropping::delete_objects(dir).await;
    }
    match std::fs::remove_dir_all(local) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("delete index {local}"))
        }
        _ => Ok(()),
    }
}

/// Forget what this process holds of every index: open handles, cached rows and vectors, and the Lance
/// caches (all of them: one deleted index is rare, and the next reads load the rest again). Lance can't clear a cache, so the session is replaced, and every open handle is dropped
/// with it (they reopen in the new session), so only one bounded session is ever in use.
fn forget_cached() {
    drop_open(|_| true);
    FACT_VECS.clear();
    KEYED_ROWS.clear();
    rows::clear_flat();
    passages::forget_open("");
    unlisted::forget();
    turns::let_go(|_| true);
    whole::forget();
    new_caches();
}

fn check_ns(ns: &str) -> Result<()> {
    anyhow::ensure!(
        !ns.is_empty() && !ns.contains('/') && !ns.contains(".."),
        "bad namespace {ns:?}"
    );
    Ok(())
}

/// Delete every index of namespace `ns` under the store's index location (fact and passage indexes, every
/// layout and embedding model), forget this process's open handles and cached vectors, and remove its local copies
/// of the vectors (`rerank`); with `keep_vectors`, all but the vectors [`keep_fact_vectors`] kept of its facts, which
/// hold no text and only the vectors of texts the facts table still holds. An error unless a listing afterwards holds
/// none of their files ([`dropping::Dropping`] tries again). Indexes are derived data: the next `update` rebuilds them
/// from the tables. Used when memory is deleted for good (`memstore org delete`, `memstore users forget`, every
/// erasure), since a Lance dataset keeps deleted rows in older versions until it is compacted and cleaned up.
async fn drop_files(store: &Store, ns: &str, keep_vectors: bool) -> Result<()> {
    check_ns(ns)?;
    let dir = format!("{}/{ns}", store.index_base().trim_end_matches('/'));
    let kept = kept_name();
    let left = async || {
        let mut all = entries(&dir).await?;
        all.retain(|(name, _)| !(keep_vectors && *name == kept));
        anyhow::Ok(all)
    };
    *TAIL_CACHE.lock().unwrap() = Default::default();
    forget_cached();
    let removed = async {
        // One that can't be deleted doesn't keep the others.
        let mut failed = Ok(());
        for (name, file) in left().await? {
            let r = match file {
                true => delete_file(&format!("{dir}/{name}")).await,
                false => delete_tree(&format!("{dir}/{name}")).await,
            };
            failed = failed.and(r);
        }
        failed?;
        let still = left().await?;
        anyhow::ensure!(
            still.is_empty(),
            "{dir} still holds {} entries",
            still.len()
        );
        Ok(())
    }
    .await;
    // Again once the files are gone: a read during the delete may have opened and cached them meanwhile.
    forget_cached();
    // This process's local copies of its vectors (`rerank`) too, once nothing can read the index to copy it again,
    // whether the index went or not.
    rerank::forget_under(&dir)?;
    removed
}

/// The files and directories directly under `dir`, by name, each with whether it is a file; none when it doesn't
/// exist.
async fn entries(dir: &str) -> Result<Vec<(String, bool)>> {
    let local = dir.strip_prefix("file://").unwrap_or(dir);
    if !local.contains("://") {
        return match std::fs::read_dir(local) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e).with_context(|| format!("list {local}")),
            Ok(rd) => rd
                .map(|e| {
                    let e = e?;
                    Ok((
                        e.file_name().to_string_lossy().into_owned(),
                        !e.file_type()?.is_dir(),
                    ))
                })
                .collect::<std::io::Result<_>>()
                .with_context(|| format!("list {local}")),
        };
    }
    let (os, path) = lance::io::ObjectStore::from_uri(dir).await?;
    let listed = os.list_with_delimiter(Some(&path)).await?;
    let dirs = listed.common_prefixes.iter().map(|p| (p, false));
    let files = listed.objects.iter().map(|o| (&o.location, true));
    Ok(dirs
        .chain(files)
        .filter_map(|(p, file)| Some((p.filename()?.to_string(), file)))
        .collect())
}

/// Write the small file at `uri` whole: a reader finds it as it was or as it is now.
async fn write_whole(uri: &str, bytes: Vec<u8>) -> Result<()> {
    let local = uri.strip_prefix("file://").unwrap_or(uri);
    if !local.contains("://") {
        let path = std::path::Path::new(local);
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let new = path.with_extension(format!("{}.new", uuid::Uuid::new_v4().simple()));
        std::fs::write(&new, bytes).with_context(|| format!("write {}", new.display()))?;
        return std::fs::rename(&new, path).with_context(|| format!("write {local}"));
    }
    let (os, path) = lance::io::ObjectStore::from_uri(uri).await?;
    os.put(&path, &bytes)
        .await
        .with_context(|| format!("write {uri}"))?;
    Ok(())
}

/// The small file at `uri`; none when it isn't there.
async fn read_whole(uri: &str) -> Result<Option<Vec<u8>>> {
    let local = uri.strip_prefix("file://").unwrap_or(uri);
    if !local.contains("://") {
        return match std::fs::read(local) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            r => r.map(Some).with_context(|| format!("read {local}")),
        };
    }
    let (os, path) = lance::io::ObjectStore::from_uri(uri).await?;
    match os.read_one_all(&path).await {
        Ok(b) => Ok(Some(b.to_vec())),
        Err(lance::Error::NotFound { .. }) => Ok(None),
        Err(e) if e.to_string().to_lowercase().contains("not found") => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {uri}")),
    }
}

/// Delete the file at `uri`; none there is fine.
async fn delete_file(uri: &str) -> Result<()> {
    let local = uri.strip_prefix("file://").unwrap_or(uri);
    if !local.contains("://") {
        return match std::fs::remove_file(local) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("delete {local}"))
            }
            _ => Ok(()),
        };
    }
    let (os, path) = lance::io::ObjectStore::from_uri(uri).await?;
    match os.delete(&path).await {
        Err(e) if !e.to_string().to_lowercase().contains("not found") => {
            Err(e).with_context(|| format!("delete {uri}"))
        }
        _ => Ok(()),
    }
}

/// Where an erasure keeps the vectors of a namespace's facts for the index update after it
/// ([`keep_fact_vectors`]), beside its indexes and named for the index's configuration (embedding model and
/// width), so a vector is only ever reused by an index of the same model.
fn kept_name() -> String {
    format!("kept-vectors-{}.lance", dir_name())
}

fn kept_uri(base: &str, ns: &str) -> String {
    format!("{}/{ns}/{}", base.trim_end_matches('/'), kept_name())
}

/// A kept vector's key: the whole SHA-256 of the text it embeds (its first 16 bytes are [`text_hash`]).
fn kept_key(text: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes()).into()
}

fn kept_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("key", DataType::FixedSizeBinary(32), false),
        Field::new(
            "vec",
            DataType::FixedSizeList(
                Arc::new(Field::new("item", DataType::Float32, true)),
                dims(),
            ),
            false,
        ),
    ]))
}

/// Rows a file of kept vectors holds (as many as an index update writes at once, [`chunk_rows`]'s default): what is
/// held in memory while it is written, and what a compaction rewrites when a row of it goes.
const KEPT_FILE_ROWS: usize = 5_000;

/// Keep the vectors of `ns`'s facts through an erasure, before it drops the namespace's indexes
/// ([`dropping::Dropping`]): the update after an erasure builds the index again from the facts
/// table, and with nothing left to reuse it embedded every fact again (a staging org of 615k facts, deleting a few
/// sources every two minutes: an hour of model calls after each, searches unindexed meanwhile). Only the vectors of
/// the texts of facts that stay (in the facts table, citing none of the episodes `gone`) are kept, by the text's
/// hash, never the text: the vectors already kept are pruned to those (the rows that go are compacted away and
/// every older version deleted, so no file holds them), and the ones the fact index holds that aren't kept yet are
/// added. Reads hold only hashes (16 bytes a text), never the vectors, and a file of vectors at a time is written. Anything that fails deletes the kept vectors instead (the next update embeds again, as before); only a
/// failure to delete them fails the erasure.
pub async fn keep_fact_vectors(store: &Store, ns: &str, gone: &HashSet<String>) -> Result<()> {
    anyhow::ensure!(
        !ns.is_empty() && !ns.contains('/') && !ns.contains(".."),
        "bad namespace {ns:?}"
    );
    let uri = kept_uri(store.index_base(), ns);
    let t = std::time::Instant::now();
    match keep_vectors_in(store, ns, &uri, gone).await {
        Ok(None) => Ok(()),
        Ok(Some((kept, added, dropped))) => {
            eprintln!(
                "memstore: index of {ns}: kept {kept} fact vectors through the erasure ({added} added, {dropped} \
                 dropped) in {} ms",
                t.elapsed().as_millis()
            );
            Ok(())
        }
        Err(e) => {
            eprintln!(
                "memstore: index of {ns}: fact vectors not kept through the erasure ({e:#}); the next update \
                 embeds them again"
            );
            delete_tree(&uri)
                .await
                .context("delete the vectors kept through an erasure")
        }
    }
}

/// [`keep_fact_vectors`]: the vectors kept, added and dropped; None when there was nothing to keep.
async fn keep_vectors_in(
    store: &Store,
    ns: &str,
    uri: &str,
    gone: &HashSet<String>,
) -> Result<Option<(usize, usize, usize)>> {
    let dir = format!(
        "{}/{ns}/{}",
        store.index_base().trim_end_matches('/'),
        dir_name()
    );
    let mut parts = vec![];
    for name in ["open", "closed"] {
        match open_ds(&format!("{dir}/{name}.lance")).await {
            Ok(d) => parts.push(d),
            Err(lance::Error::DatasetNotFound { .. }) => {}
            Err(e) => return Err(e.into()),
        }
    }
    let kept = match open_ds(uri).await {
        Ok(d) => Some(d),
        Err(lance::Error::DatasetNotFound { .. }) => None,
        Err(e) => return Err(e.into()),
    };
    if parts.is_empty() && kept.is_none() {
        return Ok(None);
    }
    let live = fact_text_hashes(store, ns, gone).await?;
    // What is kept already, pruned to the texts the facts table holds (a copy goes too).
    let (mut have, mut dropped) = (HashSet::new(), 0);
    if let Some(mut ds) = kept {
        let mut gone = vec![];
        let mut scan = ds.scan();
        scan.project(&["key"])?.with_row_id();
        let mut batches = scan.try_into_stream().await?;
        while let Some(b) = batches.try_next().await? {
            let keys = b
                .column_by_name("key")
                .context("no key")?
                .as_fixed_size_binary();
            let ids = b
                .column_by_name("_rowid")
                .context("no _rowid")?
                .as_primitive::<arrow_array::types::UInt64Type>();
            for i in 0..b.num_rows() {
                let h: [u8; 16] = keys.value(i)[..16].try_into()?;
                if !(live.contains(&h) && have.insert(h)) {
                    gone.push(ids.value(i));
                }
            }
        }
        if !gone.is_empty() {
            dropped = gone.len();
            delete_row_ids(&mut ds, gone).await?;
        }
        // The files holding rows that went are written again without them, and every older version (with the files
        // only it used) is deleted: no file holds a vector of a text the facts no longer have. Also when this pass
        // deleted nothing: an erasure stopped between its delete and here left them, and this one finishes it.
        if ds.fragments().iter().any(|f| f.deletion_file.is_some()) {
            let options = lance::dataset::optimize::CompactionOptions {
                target_rows_per_fragment: KEPT_FILE_ROWS,
                materialize_deletions_threshold: 0.0,
                num_threads: Some(1),
                ..Default::default()
            };
            lance::dataset::optimize::compact_files(&mut ds, options, None).await?;
            anyhow::ensure!(
                ds.fragments().iter().all(|f| f.deletion_file.is_none()),
                "{uri}: a file still holds deleted rows after its compaction"
            );
        }
        let policy = lance::dataset::cleanup::CleanupPolicy {
            before_version: Some(ds.version().version),
            delete_unverified: true,
            error_if_tagged_old_versions: false,
            ..Default::default()
        };
        ds.cleanup_with_policy(policy).await?;
    }
    // The index's vectors not kept yet: their rows found by text hash, then taken a run of nearby rows at a time
    // and appended a file at a time.
    let mut added = 0;
    for part in &parts {
        let mut wanted: Vec<u64> = vec![];
        let mut scan = part.scan();
        scan.project(&["text"])?.with_row_id();
        let mut batches = scan.try_into_stream().await?;
        while let Some(b) = batches.try_next().await? {
            let t = b
                .column_by_name("text")
                .context("no text")?
                .as_string::<i32>();
            let ids = b
                .column_by_name("_rowid")
                .context("no _rowid")?
                .as_primitive::<arrow_array::types::UInt64Type>();
            for i in 0..b.num_rows() {
                let h = text_hash(t.value(i));
                if live.contains(&h) && have.insert(h) {
                    wanted.push(ids.value(i));
                }
            }
        }
        wanted.sort_unstable();
        for file in wanted.chunks(KEPT_FILE_ROWS) {
            use futures::StreamExt;
            // A file's runs taken several at once (a take waits on its object-store reads), in order.
            let runs: Vec<(Dataset, Vec<u64>)> = file
                .chunks(512)
                .map(|run| (part.clone(), run.to_vec()))
                .collect();
            let batches: Vec<RecordBatch> = futures::stream::iter(runs)
                .map(|(part, run)| async move {
                    let b = part
                        .take_rows(
                            &run,
                            lance::dataset::ProjectionRequest::from_columns(
                                ["text", "vec"],
                                part.schema(),
                            ),
                        )
                        .await?;
                    anyhow::ensure!(
                        b.num_rows() == run.len(),
                        "took {} rows of {} for vectors to keep",
                        b.num_rows(),
                        run.len()
                    );
                    let t = b.column(0).as_string::<i32>();
                    let keys = arrow_array::FixedSizeBinaryArray::try_from_iter(
                        (0..b.num_rows()).map(|i| kept_key(t.value(i))),
                    )?;
                    Ok(RecordBatch::try_new(
                        kept_schema(),
                        vec![Arc::new(keys), b.column(1).clone()],
                    )?)
                })
                .buffered(8)
                .try_collect()
                .await?;
            append_rows(uri, batches, kept_schema()).await?;
            added += file.len();
        }
    }
    Ok(Some((have.len(), added, dropped)))
}

/// The [`text_hash`] of every fact text the facts table of `ns` holds now (as the index embeds it, [`fact_text`])
/// but those of facts citing an episode in `gone` (the erasure takes them, whatever table it rewrites first), read a
/// data file at a time.
async fn fact_text_hashes(
    store: &Store,
    ns: &str,
    gone: &HashSet<String>,
) -> Result<HashSet<[u8; 16]>> {
    let table = store.table(ns, crate::FACTS).await?;
    let mut out = HashSet::new();
    if table.metadata().current_snapshot().is_none() {
        return Ok(out);
    }
    let scan = || {
        Ok(table
            .scan()
            .select(["entity", "predicate", "value", "source_episodes"])
            .build()?)
    };
    for task in crate::planned_whole(&table, scan).await? {
        for b in crate::read_task(&table, task).await? {
            let (e, p, v, src) = (
                crate::strings(&b, "entity"),
                crate::strings(&b, "predicate"),
                crate::strings(&b, "value"),
                crate::strings(&b, "source_episodes"),
            );
            for i in 0..b.num_rows() {
                if !src[i].split(',').any(|ep| gone.contains(ep.trim())) {
                    out.insert(text_hash(&fact_text(&e[i], &p[i], &v[i])));
                }
            }
        }
    }
    Ok(out)
}

/// Delete the rows `ids` (row ids of `ds`'s version, any order) from `ds`, by ranges of consecutive ids.
async fn delete_row_ids(ds: &mut Dataset, mut ids: Vec<u64>) -> Result<()> {
    ids.sort_unstable();
    let mut ranges: Vec<(u64, u64)> = vec![];
    for id in &ids {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 == *id => *end = *id,
            _ => ranges.push((*id, *id)),
        }
    }
    let uri = ds.uri().to_string();
    for part in ranges.chunks(256) {
        let filter = part
            .iter()
            .map(|(a, b)| format!("(_rowid >= {a} AND _rowid <= {b})"))
            .collect::<Vec<_>>()
            .join(" OR ");
        ds.delete(&filter)
            .await
            .with_context(|| format!("delete rows of {uri}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod index_tests {
    use super::*;
    use arrow_array::{FixedSizeListArray, StringArray, types::Float32Type};

    fn rows(from: usize, n: usize) -> (Arc<Schema>, RecordBatch) {
        let schema = Arc::new(Schema::new(vec![
            Field::new("text", DataType::Utf8, false),
            Field::new(
                "vec",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 8),
                false,
            ),
        ]));
        let text =
            StringArray::from_iter_values((from..from + n).map(|i| format!("note {i} word{i}")));
        let vec = FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(
            (from..from + n).map(|i| Some((0..8).map(move |d| Some(((i * 7 + d) % 13) as f32)))),
            8,
        );
        let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(text), Arc::new(vec)]).unwrap();
        (schema, b)
    }

    /// The memory log counts a buffer once however many batches share it: a batch and a slice of it hold
    /// what the batch alone does, and a second batch adds its own.
    #[test]
    fn shared_buffers_count_once() {
        let (_, a) = rows(0, 300);
        let (_, b) = rows(300, 300);
        let alone = crate::distinct_bytes([&a].into_iter(), &mut HashSet::new());
        assert!(alone > 300 * 8 * 4, "{alone}");
        let slice = a.slice(10, 20);
        let with_slice = crate::distinct_bytes([&a, &slice].into_iter(), &mut HashSet::new());
        assert_eq!(with_slice, alone);
        let both = crate::distinct_bytes([&a, &b].into_iter(), &mut HashSet::new());
        assert!(both > alone);
    }

    /// Every index dataset opens in the one session, so one pair of bounded caches holds what all of them
    /// load: two datasets, written and reopened, share it, and what their indexes loaded stays in its bound.
    #[tokio::test]
    async fn every_index_dataset_shares_one_bounded_session() {
        let dir = std::env::temp_dir().join(format!("memstore-session-{}", uuid::Uuid::new_v4()));
        let mut opened = vec![];
        for name in ["a", "b"] {
            let uri = dir.join(format!("{name}.lance")).display().to_string();
            let (schema, b) = rows(0, 300);
            let mut ds = append_rows(&uri, vec![b], schema).await.unwrap().unwrap();
            build_index(
                &mut ds,
                &["text"],
                IndexType::Inverted,
                "text",
                &InvertedIndexParams::default(),
            )
            .await
            .unwrap();
            let ds = open_ds(&uri).await.unwrap();
            let mut scan = ds.scan();
            scan.full_text_search(lance_index::scalar::FullTextSearchQuery::new(
                "word7".into(),
            ))
            .unwrap();
            scan.try_into_batch().await.unwrap();
            opened.push(ds);
        }
        assert!(Arc::ptr_eq(&opened[0].session(), &opened[1].session()));
        assert!(Arc::ptr_eq(&opened[0].session(), &session()));
        assert!(session().size_bytes() <= (1 << 30) + (256 << 20));

        // Deleted for good, then rebuilt at the same path with other rows: the old caches answer nothing.
        // (In this test, not one of its own: a removal swaps the session other tests would compare.)
        // A handle still held then (a re-check under way) is from the replaced session: a re-check opens it again.
        let held = Some(opened[1].clone());
        assert!(in_current_session(&[&held]));
        drop(opened);
        let before = session();
        remove_dir(&dir.display().to_string()).await.unwrap();
        assert!(!Arc::ptr_eq(&before, &session()), "the caches were kept");
        assert!(
            !in_current_session(&[&held, &None]),
            "a handle from the replaced session passes as current"
        );
        drop((held, before));
        let uri = dir.join("a.lance").display().to_string();
        let (schema, b) = rows(1000, 10);
        let ds = append_rows(&uri, vec![b], schema).await.unwrap().unwrap();
        assert_eq!(ds.count_rows(None).await.unwrap(), 10);
        let reopened = open_ds(&uri).await.unwrap();
        assert!(in_current_session(&[&Some(reopened.clone())]));
        let mut scan = reopened.scan();
        scan.full_text_search(lance_index::scalar::FullTextSearchQuery::new(
            "word7".into(),
        ))
        .unwrap();
        assert!(
            !matches!(scan.try_into_batch().await, Ok(b) if b.num_rows() > 0),
            "a deleted row was served"
        );
    }

    /// A second update indexes only the new rows, beside the existing indexes, instead of training on every
    /// row again; the new rows are found by both indexes, and an update with nothing new does nothing.
    #[tokio::test]
    async fn an_index_takes_new_rows_without_a_rebuild() {
        let dir = std::env::temp_dir().join(format!("memstore-index-{}", uuid::Uuid::new_v4()));
        let uri = dir.join("p.lance").display().to_string();
        let (schema, b) = rows(0, 300);
        let mut ds = append_rows(&uri, vec![b], schema.clone())
            .await
            .unwrap()
            .unwrap();
        let ivf = vec_index(16);
        let fts = InvertedIndexParams::default();
        build_index(&mut ds, &["vec"], IndexType::Vector, "vec", &ivf)
            .await
            .unwrap();
        build_index(&mut ds, &["text"], IndexType::Inverted, "text", &fts)
            .await
            .unwrap();
        let first: HashSet<_> = ds
            .load_indices()
            .await
            .unwrap()
            .iter()
            .map(|i| i.uuid)
            .collect();

        let (_, b) = rows(300, 50);
        let mut ds = append_rows(&uri, vec![b], schema).await.unwrap().unwrap();
        build_index(&mut ds, &["vec"], IndexType::Vector, "vec", &ivf)
            .await
            .unwrap();
        build_index(&mut ds, &["text"], IndexType::Inverted, "text", &fts)
            .await
            .unwrap();

        // The first indexes are still there: the new rows went into deltas, nothing was rebuilt.
        let now = ds.load_indices().await.unwrap();
        assert!(
            first.iter().all(|u| now.iter().any(|i| i.uuid == *u)),
            "an index was rebuilt"
        );
        let hits = ds
            .scan()
            .full_text_search(lance_index::scalar::FullTextSearchQuery::new(
                "word321".into(),
            ))
            .unwrap()
            .try_into_batch()
            .await
            .unwrap();
        assert_eq!(hits.num_rows(), 1, "a new row is found by the text index");
        let q = arrow_array::Float32Array::from_iter_values(
            (0..8).map(|d| ((321 * 7 + d) % 13) as f32),
        );
        let near = ds
            .scan()
            .nearest("vec", &q, 1)
            .unwrap()
            .try_into_batch()
            .await
            .unwrap();
        assert_eq!(near.num_rows(), 1);

        let v = ds.version().version;
        build_index(&mut ds, &["vec"], IndexType::Vector, "vec", &ivf)
            .await
            .unwrap();
        assert_eq!(ds.version().version, v, "nothing new, nothing written");
    }
}
