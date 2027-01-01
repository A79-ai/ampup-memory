//! Passage search: the text of episodes (emails, notes, call summaries, CRM records), chunked
//! and indexed next to the facts index, so a question can be answered from what was said and
//! not only from what was extracted. Each chunk carries its episode's source, time and the
//! entities the episode is about, which filters narrow to before ranking; a chunk is visible
//! exactly when its episode is (committed, and the reader is in its ACL).
//!
//! Like the facts index this one covers whole episodes data files: its rows are trusted only
//! for files still current, and episodes in newer files are chunked and searched from memory.
//! It has its own layout version, so changing it never forces the facts index to re-embed.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use arrow_array::builder::{ListBuilder, StringBuilder};
use arrow_array::{
    Array, ArrayRef, FixedSizeListArray, Float32Array, Int32Array, Int64Array, RecordBatch,
    StringArray, cast::AsArray,
};
use arrow_schema::{DataType, Field, Schema};
use futures::{StreamExt, TryStreamExt};
use lance::Dataset;
use lance::index::DatasetIndexExt;
use lance_index::IndexType;
use lance_index::scalar::inverted::query::{MatchQuery, Operator};
use lance_index::scalar::{
    BuiltinIndexType, FullTextSearchQuery, InvertedIndexParams, ScalarIndexParams,
};

use crate::search::{self, informative, terms};
use crate::stage_timing::{SEARCH_ROWS_READ, SEARCHES_OF_OLDER_INDEX, Search as Stage};
use crate::{Principal, Scope, Store, Vis};

#[path = "rewritten.rs"]
pub(crate) mod rewritten;
#[path = "passages_v2.rs"]
pub mod v2;

const LAYOUT: &str = "passages-v1";
/// Chunks are about this many bytes, cut at a paragraph, sentence or word boundary.
const CHUNK_BYTES: usize = 1500;
/// Consecutive chunks share about this much text, so a sentence cut in two is whole in one.
const OVERLAP_BYTES: usize = 150;
/// IN lists longer than this are checked in memory only, not sent to the index as a prefilter.
const MAX_PREFILTER_IDS: usize = 5000;
/// ...and at most one in this many of the scope's episodes: a reader who sees most of a scope is filtered
/// after the scan (on CRMArena's 4,227 episodes, every reader's 4,227 ids went into both scans' filter).
const PREFILTER_SHARE: usize = 4;
/// A passage search this slow logs its phases, in milliseconds.
const SLOW_SEARCH_MS: u128 = 1_000;
/// Of the deduplicated layout, a filter that keeps at most this many occurrences, or this share of
/// them if that is more, is given to the index as the texts those occurrences name; one that keeps more is applied
/// after ranking. At 20,000 rows alone, a production deployment's 1.5M occurrences let a date filter of more than about
/// 1.3 days through to after ranking, where 99% of each round's candidates failed it and the search widened three or
/// four times (30 s at the median, 110 s at worst). A filter over 5% leaves at least about one candidate in twenty to
/// it.
const PREFILTER_ROWS: f32 = 20_000.0;
const PREFILTER_ROWS_SHARE: f32 = 0.05;
/// ...but the share never past this many occurrences: a list of that
/// many keys, and the row set made of them, is held for the search's length, and 5% of a far larger index would be
/// hundreds of thousands.
const PREFILTER_MAX_ROWS: f32 = 100_000.0;
/// A search whose filter is applied after ranking, and less than this share of whose first round's rows its reader
/// could see, isn't widened to a round of more than [`WIDEN_MAX_ROWS`] rows.
const WIDEN_MIN_SHARE: f32 = 0.01;
const WIDEN_MAX_ROWS: usize = 10_000;
/// Fallbacks to filtering after ranking since the last line saying so, and when that was (seconds since the epoch):
/// one line a minute at most, as a search with only `as_of` may fall back every time.
static AFTER_UNLOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AFTER_LOGGED_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Searches of the deduplicated layout whose filter went to the index as their texts' keys, and those whose filter
/// was applied after ranking instead, since the process started.
static FILTER_PREFILTERED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FILTER_AFTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many searches of the deduplicated layout gave their filter to the index as text keys, and how many applied it
/// after ranking, since the process started: (prefiltered, after).
pub fn filter_paths() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (FILTER_PREFILTERED.load(Relaxed), FILTER_AFTER.load(Relaxed))
}
/// A search hit shows about this much of its chunk: enough to judge it, short enough that
/// twenty fit in one answer. Reading the passage by id gives the whole text.
pub const SNIPPET_BYTES: usize = 400;
/// Reading by id returns at most this much of an episode: all of it, or the chunks around one.
pub const READ_BYTES: usize = 8000;
/// Passage ids are this many characters of the episode id, then `#` and the chunk.
const SHORT_ID: usize = 16;
const TITLE_CHARS: usize = 100;
/// Episode titles by episode id, so repeated searches don't re-read bodies.
static TITLES: std::sync::LazyLock<Mutex<HashMap<String, String>>> =
    std::sync::LazyLock::new(Default::default);
/// Most rows a search without text reads from the index (newest first after filtering).
const MAX_SCAN_ROWS: usize = 20_000;
/// Unindexed episodes' chunks, by chunking and episode id, so repeated searches don't re-read bodies.
static TAIL: std::sync::LazyLock<Mutex<TailCache>> = std::sync::LazyLock::new(Default::default);
const TAIL_MAX: usize = 20_000;
/// Most bytes of chunks [`TAIL`] holds before it starts over: a few searches' worth of [`TAIL_BYTES`].
const TAIL_MAX_BYTES: usize = 128 << 20;
/// Bodies one search reads at once for its unindexed tail.
const TAIL_READS_AT_ONCE: usize = 32;
/// One turn per scope at reading its unindexed tail's bodies: a search that arrives while another reads them waits,
/// then finds them cached, instead of reading (and holding) the same bodies beside it.
static TAIL_TURNS: std::sync::LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    std::sync::LazyLock::new(Default::default);

/// [`TAIL`]'s chunks and the bytes they hold.
#[derive(Default)]
struct TailCache {
    by: HashMap<String, Arc<Vec<String>>>,
    bytes: usize,
}

impl TailCache {
    fn size(key: &str, chunks: &[String]) -> usize {
        key.len() + chunks.iter().map(|c| c.len() + 24).sum::<usize>()
    }

    /// Keeps `chunks` under `key`, starting over first when that would take the cache past its bounds.
    fn insert(&mut self, key: String, chunks: Arc<Vec<String>>) {
        let size = Self::size(&key, &chunks);
        if self.by.len() >= TAIL_MAX || self.bytes + size > TAIL_MAX_BYTES {
            self.by.clear();
            self.bytes = 0;
        }
        self.bytes += size;
        if let Some(old) = self.by.insert(key.clone(), chunks) {
            self.bytes -= Self::size(&key, &old);
        }
    }

    /// Drops the chunks of episodes `gone` (keys are `{bytes}/{overlap}/{episode id}`).
    fn drop_episodes(&mut self, gone: &HashSet<&str>) {
        self.by
            .retain(|k, _| !gone.contains(k.splitn(3, '/').nth(2).unwrap_or(k)));
        self.bytes = self.by.iter().map(|(k, v)| Self::size(k, v)).sum();
    }
}

/// How much of the unindexed tail one search takes: the newest 2,000 episodes the reader may see, up to 32 MB of their
/// text ([`TAIL_BYTES`]), and it stops reading bodies after 10 s ([`TAIL_WAIT`]). The tail is what the index
/// update hasn't reached yet, normally a few hundred episodes at most; but right after the episodes table is
/// rewritten (compaction) every episode is in a file the index hasn't marked yet, and a production scope's search
/// then read all 296,000 bodies, holding them until the last was in: over 1 GB, 5 minutes, and its server killed
/// for memory. 32 MB is about 24,000 chunks, whose stems ([`TAIL_STEMS`], ~7 KB a chunk with its text) fit in that
/// cache's bytes.
const TAIL_EPISODES: usize = 2_000;
const TAIL_BYTES: usize = 32 << 20;
const TAIL_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The tail's chunks as the full-text index would hold them (stemmed, stop words out), by the chunk's text, and the
/// bytes they hold: stemming every unindexed chunk again for each search took ~1.2 s on 16,000 chunks.
#[allow(clippy::type_complexity)]
static TAIL_STEMS: std::sync::LazyLock<Mutex<(HashMap<String, Arc<HashSet<String>>>, usize)>> =
    std::sync::LazyLock::new(Default::default);
/// Most chunks [`TAIL_STEMS`] holds before it starts over.
const TAIL_STEMS_MAX: usize = 100_000;
/// Most bytes [`TAIL_STEMS`] holds before it starts over: each entry keeps its chunk's text and its words again.
const TAIL_STEMS_MAX_BYTES: usize = 256 << 20;

fn stems_size(text: &str, stems: &HashSet<String>) -> usize {
    text.len() + stems.iter().map(|w| w.len() + 32).sum::<usize>()
}

fn tail_stems(text: &str) -> Arc<HashSet<String>> {
    if let Some(s) = TAIL_STEMS.lock().unwrap().0.get(text) {
        return s.clone();
    }
    let s = Arc::new(search::stems(text));
    let size = stems_size(text, &s);
    let mut guard = TAIL_STEMS.lock().unwrap();
    let (cache, bytes) = &mut *guard;
    if cache.len() >= TAIL_STEMS_MAX || *bytes + size > TAIL_STEMS_MAX_BYTES {
        cache.clear();
        *bytes = 0;
    }
    if let Some(old) = cache.insert(text.to_string(), s.clone()) {
        *bytes -= stems_size(text, &old);
    }
    *bytes += size;
    s
}

/// A candidate passage with its keyword score and vector distance, when it has them.
type Ranked = (Passage, Option<f32>, Option<f32>);

/// One chunk of an episode's text.
#[derive(Clone, Debug, PartialEq)]
pub struct Passage {
    pub episode_id: String,
    pub chunk: i32,
    pub source: String,
    /// The source up to its first `:` (`email`, `crm`, `slack`).
    pub source_kind: String,
    pub occurred_at: i64,
    pub about: Vec<String>,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct PassageHit {
    pub passage: Passage,
    /// Reciprocal-rank fusion of the keyword and vector rankings; 0 for a search without text.
    pub score: f32,
}

/// What a passage must match. Empty means anything.
#[derive(Clone, Debug, Default)]
pub struct PassageFilter {
    /// The passage's episode is about at least one of these entities.
    pub about: Option<BTreeSet<String>>,
    /// The passage is of one of these episodes. It only narrows: what the reader may not see stays unseen.
    pub episodes: Option<BTreeSet<String>>,
    pub source_kinds: Vec<String>,
    pub occurred_from: Option<i64>,
    pub occurred_to: Option<i64>,
    /// Not a condition: where this filter is applied after ranking (it keeps too many occurrences to give the
    /// index), the rows each list of the first round asks for, at least `k` × [`search::FETCH_MULTIPLE`]. For a
    /// caller that knows few of the best ranked rows pass it, so the search starts wide instead of widening round by
    /// round. None: `k` × [`search::FETCH_MULTIPLE`], as any search.
    pub after_ranking_fetch: Option<usize>,
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

impl PassageFilter {
    /// The filter as a Lance prefilter; parts it can't express are left to [`Self::matches`].
    fn to_sql(&self) -> Option<String> {
        let mut parts = vec![];
        if let Some(ids) = &self.about
            && ids.len() <= MAX_PREFILTER_IDS
        {
            let list: Vec<String> = ids.iter().map(|i| lit(i)).collect();
            parts.push(format!("array_has_any(`about`, [{}])", list.join(", ")));
        }
        if let Some(ids) = &self.episodes
            && !ids.is_empty()
            && ids.len() <= MAX_PREFILTER_IDS
        {
            let list: Vec<String> = ids.iter().map(|i| lit(i)).collect();
            parts.push(format!("`episode_id` IN ({})", list.join(", ")));
        }
        if !self.source_kinds.is_empty() {
            let list: Vec<String> = self.source_kinds.iter().map(|k| lit(k)).collect();
            parts.push(format!("`source_kind` IN ({})", list.join(", ")));
        }
        if let Some(t) = self.occurred_from {
            parts.push(format!("`occurred_at` >= {t}"));
        }
        if let Some(t) = self.occurred_to {
            parts.push(format!("`occurred_at` <= {t}"));
        }
        (!parts.is_empty()).then(|| {
            parts
                .iter()
                .map(|p| format!("({p})"))
                .collect::<Vec<_>>()
                .join(" AND ")
        })
    }

    pub fn matches(&self, p: &Passage) -> bool {
        self.about
            .as_ref()
            .is_none_or(|ids| p.about.iter().any(|a| ids.contains(a)))
            && (self.episodes.as_ref()).is_none_or(|ids| ids.contains(&p.episode_id))
            && (self.source_kinds.is_empty() || self.source_kinds.contains(&p.source_kind))
            && self.occurred_from.is_none_or(|t| p.occurred_at >= t)
            && self.occurred_to.is_none_or(|t| p.occurred_at <= t)
    }
}

/// No chunking: each episode is one passage, its whole text, with one keyword document and one vector. Its index is
/// one of its own (`-whole`), built beside a chunked one.
pub const WHOLE: (usize, usize) = (0, 0);

/// Whether `chunking` is [`WHOLE`].
pub fn is_whole(chunking: (usize, usize)) -> bool {
    chunking.0 == 0
}

/// The chunking a store starts with, as (bytes, overlap): [`WHOLE`] by default, [`CHUNK_BYTES`] and
/// [`OVERLAP_BYTES`] with `AMPUP_MEMORY_CHUNKING=on`.
///
/// Chunking is deprecated: an episode indexed whole is found by every word in it, and a thread's question and its
/// answer are one row. A deployment whose whole-episode index isn't built yet keeps reading its chunked one with
/// `AMPUP_MEMORY_CHUNKING=on` while the whole one is built beside it (`docs/guide/configuration.md`).
pub fn default_chunking() -> (usize, usize) {
    match crate::settings::CHUNKING.get() {
        true => (CHUNK_BYTES, OVERLAP_BYTES),
        false => WHOLE,
    }
}

/// Split text into chunks of about [`CHUNK_BYTES`], preferring paragraph, then sentence, then
/// line, then word boundaries in the second half of each window, with [`OVERLAP_BYTES`] overlap.
pub fn chunks(body: &str) -> Vec<String> {
    chunks_with(body, (CHUNK_BYTES, OVERLAP_BYTES))
}

/// [`chunks`] with another chunking: (bytes, overlap).
pub fn chunks_with(body: &str, chunking: (usize, usize)) -> Vec<String> {
    let body = body.trim();
    spans_with(body, chunking)
        .into_iter()
        .map(|(a, z)| body[a..z].to_string())
        .collect()
}

/// The byte ranges of `body` that [`chunks_with`] cuts it into (`body` already trimmed): all of it, as one, when
/// the chunking is [`WHOLE`].
fn spans_with(body: &str, (chunk_bytes, overlap_bytes): (usize, usize)) -> Vec<(usize, usize)> {
    let n = body.len();
    if is_whole((chunk_bytes, overlap_bytes)) {
        return if n == 0 { vec![] } else { vec![(0, n)] };
    }
    let mut out = vec![];
    let mut start = 0;
    while start < n {
        let mut end = floor_boundary(body, (start + chunk_bytes).min(n));
        if end < n {
            let window = &body[start..end];
            let min = window.len() / 2;
            if let Some(cut) = ["\n\n", ". ", "? ", "! ", "\n", " "]
                .iter()
                .find_map(|sep| {
                    window
                        .rfind(sep)
                        .filter(|&i| i >= min)
                        .map(|i| i + sep.len())
                })
            {
                end = start + cut;
            }
        }
        if end <= start {
            end = ceil_boundary(body, start + 1);
        }
        let raw = &body[start..end];
        let piece = raw.trim();
        if !piece.is_empty() {
            let a = start + (raw.len() - raw.trim_start().len());
            out.push((a, a + piece.len()));
        }
        if end >= n {
            break;
        }
        // Start the next chunk a little before this one ended, at the start of a word.
        let mut next = ceil_boundary(body, end.saturating_sub(overlap_bytes).max(start + 1));
        if let Some(i) = body[next..end].find(char::is_whitespace) {
            next = ceil_boundary(body, next + i + 1);
        }
        start = next.max(start + 1);
    }
    out
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i.min(s.len())
}

/// The passage index's directory name under the scope's index location: its layout, then the embedding
/// provider (except the default local model, see `crate::search::embed`) and the chunking (except the
/// default), so each configuration is an index of its own.
pub fn dir_name(store: &Store) -> String {
    let emb = crate::search::embed::provider().layout_tag();
    let (bytes, overlap) = store.chunking();
    let chunk = if (bytes, overlap) == (CHUNK_BYTES, OVERLAP_BYTES) {
        String::new()
    } else if is_whole((bytes, overlap)) {
        "-whole".to_string()
    } else {
        format!("-c{bytes}-{overlap}")
    };
    format!("{LAYOUT}{emb}{chunk}")
}

/// The configuration of the layout an index pin's `versions` are of.
pub fn config_of(
    store: &Store,
    versions: &std::collections::BTreeMap<String, u64>,
) -> search::IndexConfig {
    match versions.contains_key("texts") {
        true => v2::config(store),
        false => config(store),
    }
}

/// The directory of the passage index reads of the scope use now: the deduplicated layout's once it is on and
/// built, else the first's.
pub async fn read_dir_uri(store: &Store, scope: &Scope) -> Result<String> {
    Ok(match v2::reads(store, scope).await? {
        true => v2::dir_uri(store, scope),
        false => dir_uri(store, scope),
    })
}

/// Where the scope's passage index lives in the store's index location.
pub fn dir_uri(store: &Store, scope: &Scope) -> String {
    format!(
        "{}/{}/{}",
        store.index_base().trim_end_matches('/'),
        scope.namespace(),
        dir_name(store)
    )
}

/// What the passage index is built with.
pub fn config(store: &Store) -> search::IndexConfig {
    let (bytes, overlap) = store.chunking();
    search::IndexConfig {
        kind: "passages".into(),
        layout: LAYOUT.into(),
        embedding: crate::search::embed::provider().describe(),
        dims: search::dims(),
        chunk_bytes: (!is_whole((bytes, overlap))).then_some(bytes),
        chunk_overlap: (!is_whole((bytes, overlap))).then_some(overlap),
        bm25: search::bm25_settings(),
        dir: dir_name(store),
    }
}

fn uri(store: &Store, scope: &Scope, part: &str) -> String {
    format!("{}/{part}.lance", dir_uri(store, scope))
}

fn schema() -> Arc<Schema> {
    let s = |n: &str| Field::new(n, DataType::Utf8, false);
    Arc::new(Schema::new(vec![
        // The episodes data file's key (path plus delete files) these rows came from.
        s("data_file"),
        s("commit_id"),
        s("episode_id"),
        Field::new("chunk", DataType::Int32, false),
        s("source"),
        s("source_kind"),
        Field::new("occurred_at", DataType::Int64, false),
        Field::new(
            "about",
            DataType::List(Arc::new(Field::new("item", DataType::Utf8, true))),
            true,
        ),
        s("text"),
        search::vec_field(),
    ]))
}

async fn open(uri: &str) -> Result<Option<Dataset>> {
    match crate::search::open_ds(uri).await {
        Ok(d) => Ok(Some(d)),
        Err(lance::Error::DatasetNotFound { .. }) => Ok(None),
        Err(e) => Err(e).context("open passage index"),
    }
}

async fn append(
    uri: &str,
    batches: Vec<RecordBatch>,
    schema: Arc<Schema>,
) -> Result<Option<Dataset>> {
    search::append_rows(uri, batches, schema).await
}

/// A table row's identity ([`identity`]) in whichever file holds it: its episode and the commit that wrote it.
pub(crate) type Row = [u8; 16];

/// The rows of a data file (its batches) that its passages are written from, as [`passage_rows`], by identity, each with
/// its position among all the file's rows: without a decoded row for each, for a file holding a whole scope.
fn kept_rows(batches: &[RecordBatch]) -> Vec<(Row, usize)> {
    let mut newest: HashMap<[u8; 16], (i64, usize, Row)> = HashMap::new();
    let mut start = 0;
    for b in batches {
        let (id, commit) = (
            crate::strings(b, "episode_id"),
            crate::strings(b, "commit_id"),
        );
        let recorded = crate::timestamps(b, "recorded_at");
        let indexed = crate::optional_bools(b, "index_text");
        for i in (0..b.num_rows()).filter(|i| indexed[*i] != Some(false)) {
            let at = (recorded[i].unwrap_or(i64::MIN), start + i);
            let e = newest.entry(search::text_hash(&id[i])).or_default();
            if e.2 == Row::default() || (e.0, e.1) <= at {
                *e = (at.0, at.1, identity("", &id[i], &commit[i]));
            }
        }
        start += b.num_rows();
    }
    newest.into_values().map(|(_, at, r)| (r, at)).collect()
}

/// The row at position `at` among the rows of `batches`.
fn row_of(batches: &[RecordBatch], mut at: usize) -> Option<EpisodeRow> {
    for b in batches {
        if at < b.num_rows() {
            return rows_of(&b.slice(at, 1), true).pop();
        }
        at -= b.num_rows();
    }
    None
}

/// The data files the index in `dir` marks, and which version of it; none where there is no index.
pub(crate) async fn marked(dir: &str) -> Result<Option<(HashSet<String>, rewritten::At)>> {
    match open(&format!("{dir}/files.lance")).await? {
        Some(f) => Ok(Some((search::covered(&f).await?, rewritten::at(&f)))),
        None => Ok(None),
    }
}

/// The rows of a data file (its batches) that passage search indexes, by identity.
pub(crate) fn indexed_rows(batches: &[RecordBatch]) -> Vec<Row> {
    batches
        .iter()
        .flat_map(episode_rows)
        .map(|r| identity("", &r.id, &r.commit))
        .collect()
}

/// Where the index has a passage: under which data file, and of which of its rows.
struct Place {
    file: String,
    row: Row,
}

/// An episodes table row, as the index needs it.
#[derive(Clone)]
struct EpisodeRow {
    commit: String,
    id: String,
    source: String,
    occurred_at: i64,
    about: Vec<String>,
}

/// Episodes passage search indexes: all but those whose writer turned text indexing off.
fn episode_rows(b: &RecordBatch) -> Vec<EpisodeRow> {
    rows_of(b, false)
}

/// The rows of an episodes batch, with or without those left out of passage search.
fn rows_of(b: &RecordBatch, unindexed: bool) -> Vec<EpisodeRow> {
    rows_at(b, unindexed).into_iter().map(|(_, r)| r).collect()
}

/// [`rows_of`], each row with its position in the batch.
fn rows_at(b: &RecordBatch, unindexed: bool) -> Vec<(usize, EpisodeRow)> {
    let (commit, id, source) = (
        crate::strings(b, "commit_id"),
        crate::strings(b, "episode_id"),
        crate::strings(b, "source"),
    );
    let at = crate::timestamps(b, "occurred_at");
    // Rows written before episodes had `about` read it as empty, and are indexed.
    let about = crate::optional_strings(b, "about");
    let indexed = crate::optional_bools(b, "index_text");
    (0..b.num_rows())
        .filter(|&i| unindexed || indexed[i] != Some(false))
        .map(|i| {
            (
                i,
                EpisodeRow {
                    commit: commit[i].clone(),
                    id: id[i].clone(),
                    source: source[i].clone(),
                    occurred_at: at[i].unwrap_or_default(),
                    about: crate::split_list(about[i].as_deref().unwrap_or("")),
                },
            )
        })
        .collect()
}

/// The rows of an episodes data file (its batches, in the order the table reads them) that its passages are
/// written from, by position among all its rows: each episode's newest indexed row there. An episode written
/// again (ingested with a new ACL, or back after a newer version of its source superseded it) is another row
/// with the same id and body, so the same passages: a file holding several of them, as a rewrite's one file
/// holds every row of the scope (one production scope's: 40,288 rows of 22,263 episodes, one 34 times), would otherwise
/// write each of its passages as many times.
fn passage_rows(batches: &[RecordBatch]) -> HashSet<usize> {
    let mut newest: HashMap<String, (i64, usize)> = HashMap::new();
    let mut start = 0;
    for b in batches {
        let recorded = crate::timestamps(b, "recorded_at");
        for (i, r) in rows_at(b, false) {
            let at = (recorded[i].unwrap_or(i64::MIN), start + i);
            let e = newest.entry(r.id).or_insert(at);
            *e = (*e).max(at);
        }
        start += b.num_rows();
    }
    newest.into_values().map(|(_, at)| at).collect()
}

/// An episodes table row as a table rewrite keeps it: the episode and the commit that wrote it, in the data file
/// `file` (empty: in whichever file holds it). A rewrite (a compaction) copies rows as they are into new files, so
/// the same row has the same identity there.
fn identity(file: &str, episode: &str, commit: &str) -> [u8; 16] {
    let row = search::text_hash(&format!("{episode}\n{commit}"));
    match file.is_empty() {
        true => row,
        false => placed_in(file, &row),
    }
}

/// The identity, in the data file `file`, of the row `row` ([`identity`] in whichever file).
fn placed_in(file: &str, row: &Row) -> [u8; 16] {
    search::text_hash(&format!("{file}\n{}", crate::auth::hex(row)))
}

/// The rows of the files the index doesn't hold (`fresh`) that their passages would be written from (`keep`, by
/// position, and not `retired`), by identity, with the file (its place in `fresh`) holding each. A row two of those
/// files hold is left out: it is written from its body, once for each, as before.
pub(super) fn carry_targets(
    fresh: &[(&String, &Arc<Vec<RecordBatch>>)],
    keep: &HashMap<&String, HashSet<usize>>,
    retired: &HashMap<String, String>,
) -> HashMap<[u8; 16], usize> {
    let (mut out, mut twice) = (HashMap::new(), HashSet::new());
    for (f, (k, batches)) in fresh.iter().enumerate() {
        let kept = &keep[k];
        let mut start = 0;
        for b in batches.iter() {
            let (commit, id) = (
                crate::strings(b, "commit_id"),
                crate::strings(b, "episode_id"),
            );
            for i in 0..b.num_rows() {
                if kept.contains(&(start + i)) && !retired.contains_key(&id[i]) {
                    let row = identity("", &id[i], &commit[i]);
                    if out.insert(row, f).is_some_and(|g| g != f) {
                        twice.insert(row);
                    }
                }
            }
            start += b.num_rows();
        }
    }
    for row in twice {
        out.remove(&row);
    }
    out
}

/// What [`carry`] carried: the rows (by [`identity`] in their new file) and the index rows written for them.
#[derive(Default)]
pub(super) struct Carried {
    pub rows: HashSet<[u8; 16]>,
    pub written: usize,
    /// (new file, episode, chunk) of each index row written, so a row two replaced files both held is written once.
    seen: HashSet<[u8; 16]>,
    /// Rows whose file key is written again: those carried, and those found under a new file's key that aren't.
    changed: usize,
}

/// The segments of the scope's passage index's indexes, as (index, segment id): an update that indexed nothing again
/// leaves them as they were.
pub async fn index_segments(store: &Store, scope: &Scope) -> Result<BTreeSet<(String, String)>> {
    let Some(ds) = open(&uri(store, scope, "passages")).await? else {
        return Ok(BTreeSet::new());
    };
    Ok(ds
        .load_indices()
        .await?
        .iter()
        .map(|i| (i.name.clone(), i.uuid.to_string()))
        .collect())
}

/// Clear rows before their marks. During a carry, clear only unrecorded output first: the
/// replaced files and their marks are the retry source until the carry is recorded.
///
/// `marks` is none where they stay for now: a table rewrite's record holds only while the files it replaced are marked
/// ([`rewritten`]), so those marks go after the new files' land.
async fn clear_files(rows: &str, marks: Option<&str>, files: &[String]) -> Result<()> {
    clear_keys(rows, false, files).await?;
    match marks {
        Some(marks) => clear_keys(marks, true, files).await,
        None => Ok(()),
    }
}

/// Delete the rows of the part `u`, the index's `marks` or rows of texts, under the data files `files`.
pub(super) async fn clear_keys(u: &str, marks: bool, files: &[String]) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    if let Some(d) = open(u).await? {
        for keys in files.chunks(500) {
            search::retrying(&format!("clear {u}"), || {
                let d = d.clone();
                let filter = search::in_list(keys);
                async move {
                    let mut d = search::at_newest(d).await?;
                    if marks {
                        d = search::identified(d).await?;
                    }
                    Ok(d.delete(&filter).await?)
                }
            })
            .await?;
        }
    }
    Ok(())
}

/// [`rewritten::settle`] before an update that carries nothing clears rows: what an earlier one carried stays where it
/// is, and otherwise every row goes.
async fn settle(
    at: (&Store, &Scope),
    dir: &str,
    files: &HashMap<String, Arc<Vec<RecordBatch>>>,
    held: &HashSet<String>,
    progress: &search::Progress,
    (rows, gone): (&str, &[String]),
) -> Result<bool> {
    let new: Vec<&String> = files.keys().filter(|k| !held.contains(*k)).collect();
    if !new.iter().any(|k| rewritten::id_of(k).is_some()) {
        return Ok(false);
    }
    if !progress.carried() {
        return rewritten::settle(at, dir, files, held, gone, None).await;
    }
    let there = present(open(rows).await?.as_ref(), &new).await?;
    let under = |f: &str, r: &Row| there.contains(&placed_in(f, r));
    rewritten::settle(at, dir, files, held, gone, Some(&under)).await
}

/// Remember both sides of the carry until the update commits. A later chunk's rollback can
/// restore the old rows after their marks are gone, and another rewrite can replace the new
/// files before they are marked. Either way the next update must know which rows to clear.
/// Zero advances no file's offset: only individual episodes have been carried.
pub(super) async fn record_carry(
    progress: &mut search::Progress,
    parts: &[(&str, String)],
    files: &[String],
    written: usize,
) -> Result<()> {
    if written > 0 {
        let mut through: Vec<_> = files.iter().map(|k| (k.clone(), 0)).collect();
        through.push((search::CARRIED.to_string(), written));
        progress.record(&through, parts).await?;
    }
    Ok(())
}

/// Carry the index rows of the files a table rewrite replaced (`stale`: marked, and no longer the table's) to the
/// files now holding their table rows, instead of writing those rows again from their bodies. A compaction copies
/// every row as it is into a few new files, so every file is new to the index, which used to read, chunk and write
/// the whole scope again, and until it was done every episode counted as unindexed.
///
/// An index row is carried only for a row of `targets` ([`carry_targets`]): a row of a new file (the same episode
/// and commit, so the same body and passages) that an update would write passages from now. A row the rewrite left
/// out (an erasure's), a retired version, or a row of an episode the new files no longer hold in that version is in
/// no target, so its index rows keep their replaced file's key and are cleared with it, as before. A chunk a prune
/// took out has no row to carry. One whose row is still there is carried: the prune stopped before it took the row out
/// and the next does, or its record means another text of that number ([`pruned_copies`]).
///
/// Rows already under a new file's key (an earlier carry's that stopped before it was recorded, or a chunk's not
/// recorded) are not cleared before a carry, as they were: each is carried where it is if it is a row the carry
/// would carry there, once, and otherwise moved under a replaced file's key, cleared with it. An interrupted carry
/// is so picked up as it was left, not undone into writing every passage again from its body.
///
/// A row is carried in place: only its file key is written again, in one commit for the whole index
/// ([`rekey_in_place`]), still unmarked: reads trust it once the update marks the new files, as rows it wrote. Its
/// text and vector stay where they are, and so do the rows' places, so the index's keyword, vector and scalar indexes
/// still cover every row: nothing is indexed again (only an index on the key itself, which loses the rows written).
/// Carried as new rows, with the old ones deleted, every index covered none of the rows left, and Lance built each
/// again from scratch: for a production deployment's 1.4M passages, after each night's compaction, more memory than
/// its 4 GiB process had. Nothing is carried when the index at `live` is gone (dropped meanwhile): it is never made
/// again here. And when the index is dropped while rows are carried (an erasure: its marks, `marks`, are gone),
/// whatever this wrote is deleted with the dataset it would have made again, and the update stops: the next one
/// builds the index from the tables.
pub(super) async fn carry(
    live: &str,
    marks: &str,
    stale: &[String],
    fresh: &[&String],
    targets: HashMap<[u8; 16], usize>,
) -> Result<Carried> {
    if stale.is_empty() {
        return Ok(Carried::default());
    }
    let (targets, fresh) = (
        Arc::new(targets),
        Arc::new(fresh.iter().map(|k| (*k).clone()).collect::<Vec<String>>()),
    );
    let state = Arc::new(Mutex::new(Carried::default()));
    // Each attempt starts again from the index as it is now: one whose commit went through though its reply was
    // lost left its rows under their new keys, which the next carries where they are; one whose commit lost to
    // another writer's (a conflict) left them as they were.
    let carried = search::retrying(&format!("carry rows into {live}"), || {
        let (targets, fresh, state) = (targets.clone(), fresh.clone(), state.clone());
        async move {
            let ds = match search::open_ds(live).await {
                Ok(d) => d,
                Err(lance::Error::DatasetNotFound { .. }) => return Ok(()),
                Err(e) => return Err(anyhow::Error::from(e).context(format!("open {live}"))),
            };
            *state.lock().unwrap() = Carried::default();
            Ok(rekey_in_place(ds, stale, &targets, &fresh, &state).await?)
        }
    })
    .await;
    if let Err(lance::Error::DatasetNotFound { .. }) = search::open_ds(marks).await {
        search::remove_dir(live).await?;
        anyhow::bail!(
            "{live}: the index was dropped while its rows were carried; what was carried is deleted, and the next \
             update builds it again"
        );
    }
    carried?;
    Ok(std::mem::take(&mut *state.lock().unwrap()))
}

/// Write again the file key of each row of `ds` under a `stale` or `fresh` file that [`rekey`] moves, in the place
/// it has, and commit them together. Only the fragments holding such rows are touched, one at a time: their keys are read
/// (with the episode, commit and chunk that decide where a row goes) and the new key column written beside the
/// fragment's other files, a batch at a time. A Lance column file covers each of the fragment's rows, deleted ones
/// too, which keep their key.
async fn rekey_in_place(
    ds: Dataset,
    stale: &[String],
    targets: &HashMap<[u8; 16], usize>,
    fresh: &[String],
    state: &Mutex<Carried>,
) -> lance::Result<()> {
    // Where the live rows to carry are: fragment, then offset in it.
    let mut at: HashMap<u32, Vec<u32>> = HashMap::new();
    let keys: Vec<String> = stale.iter().chain(fresh.iter()).cloned().collect();
    for keys in keys.chunks(500) {
        let mut scan = ds.scan();
        scan.filter(&search::in_list(keys))?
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
    let key = ds.schema().project(&["data_file"])?;
    let read = ds
        .schema()
        .project(&["data_file", "episode_id", "commit_id", "chunk"])?;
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
        let keys = fragment
            .read_physical_slice(0..n, &read, 4096)
            .await?
            .buffered(1)
            .map(|b| {
                let b = b?;
                let first = start;
                start += b.num_rows() as u32;
                let live: Vec<bool> = (first..start)
                    .map(|i| offsets.binary_search(&i).is_ok())
                    .collect();
                let keys = rekey(&b, &live, stale, targets, fresh, state)
                    .map_err(|e| lance::Error::invalid_input(format!("{e:#}")))?;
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
    // No key to write again: no commit.
    if state.lock().unwrap().changed == 0 {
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

/// The file key each row of `b` (index rows of a fragment holding rows of replaced or new files) has once carried:
/// its new file's for a row [`carry`] carries (a live row, `live`, with a target, under a replaced file's key or
/// already under that new file's), the first replaced file's for any other live row under a new file's key, and its
/// own for the rest.
fn rekey(
    b: &RecordBatch,
    live: &[bool],
    stale: &[String],
    targets: &HashMap<[u8; 16], usize>,
    fresh: &[String],
    state: &Mutex<Carried>,
) -> Result<StringArray> {
    let (file, commit, id) = (
        crate::strings(b, "data_file"),
        crate::strings(b, "commit_id"),
        crate::strings(b, "episode_id"),
    );
    let chunk = b
        .column_by_name("chunk")
        .context("no chunk")?
        .as_primitive::<arrow_array::types::Int32Type>();
    let mut st = state.lock().unwrap();
    let mut out = Vec::with_capacity(b.num_rows());
    for i in 0..b.num_rows() {
        // Under a new file's key already: its place among the new files.
        let at = live[i]
            .then(|| fresh.iter().position(|k| *k == file[i]))
            .flatten();
        let target = live[i]
            .then(|| targets.get(&identity("", &id[i], &commit[i])).copied())
            .flatten();
        let carried = target.filter(|&f| {
            at.is_none_or(|g| g == f)
                && st.seen.insert(search::text_hash(&format!(
                    "{}\n{}\n{}",
                    fresh[f],
                    id[i],
                    chunk.value(i)
                )))
        });
        match (carried, at) {
            (Some(f), _) => {
                st.rows.insert(identity(&fresh[f], &id[i], &commit[i]));
                st.written += 1;
                st.changed += usize::from(at.is_none());
                out.push(fresh[f].clone());
            }
            (None, Some(_)) => {
                st.changed += 1;
                out.push(stale[0].clone());
            }
            (None, None) => out.push(file[i].clone()),
        }
    }
    Ok(StringArray::from(out))
}

/// The rows (by [`identity`] in their file) the index at `ds` holds under the files `fresh`: what an update that
/// carried rows to them ([`carry`]) and then stopped left there, for the next to leave alone.
pub(super) async fn present(ds: Option<&Dataset>, fresh: &[&String]) -> Result<HashSet<[u8; 16]>> {
    let mut out = HashSet::new();
    let Some(ds) = ds else {
        return Ok(out);
    };
    let keys: Vec<String> = fresh.iter().map(|k| (*k).clone()).collect();
    for part in keys.chunks(500) {
        let mut scan = ds.scan();
        scan.filter(&search::in_list(part))?
            .project(&["data_file", "episode_id", "commit_id"])?;
        let mut batches = scan.try_into_stream().await?;
        while let Some(b) = batches.try_next().await? {
            let (file, id, commit) = (
                crate::strings(&b, "data_file"),
                crate::strings(&b, "episode_id"),
                crate::strings(&b, "commit_id"),
            );
            for i in 0..b.num_rows() {
                out.insert(identity(&file[i], &id[i], &commit[i]));
            }
        }
    }
    Ok(out)
}

/// Whether the row `r` of the file `file` had its index rows carried ([`carry`], [`present`]).
fn was_carried(carried: &HashSet<[u8; 16]>, file: &str, r: &EpisodeRow) -> bool {
    !carried.is_empty() && carried.contains(&identity(file, &r.id, &r.commit))
}

/// The kind of source `source` is: what comes before its first `:` (`slack`, `github`, `advice`).
pub fn source_kind(source: &str) -> String {
    source.split(':').next().unwrap_or_default().to_lowercase()
}

fn passage(r: &EpisodeRow, chunk: i32, text: String) -> Passage {
    Passage {
        episode_id: r.id.clone(),
        chunk,
        source: r.source.clone(),
        source_kind: source_kind(&r.source),
        occurred_at: r.occurred_at,
        about: r.about.clone(),
        text,
    }
}

fn to_batch(rows: &[(String, String, Passage)], vecs: Vec<Vec<f32>>) -> Result<RecordBatch> {
    let col = |f: fn(&(String, String, Passage)) -> &str| -> ArrayRef {
        Arc::new(StringArray::from_iter_values(rows.iter().map(f)))
    };
    let mut about = ListBuilder::new(StringBuilder::new());
    for (_, _, p) in rows {
        for a in &p.about {
            about.values().append_value(a);
        }
        about.append(true);
    }
    let vec: ArrayRef = Arc::new(FixedSizeListArray::try_new(
        Arc::new(Field::new("item", DataType::Float32, true)),
        search::dims(),
        Arc::new(Float32Array::from(vecs.concat())),
        None,
    )?);
    Ok(RecordBatch::try_new(
        schema(),
        vec![
            col(|r| &r.0),
            col(|r| &r.1),
            col(|r| &r.2.episode_id),
            Arc::new(Int32Array::from_iter_values(rows.iter().map(|r| r.2.chunk))),
            col(|r| &r.2.source),
            col(|r| &r.2.source_kind),
            Arc::new(Int64Array::from_iter_values(
                rows.iter().map(|r| r.2.occurred_at),
            )),
            Arc::new(about.finish()),
            col(|r| &r.2.text),
            vec,
        ],
    )?)
}

/// The columns [`decode`] reads: a row's text is read apart ([`TEXTS`]), and its source's kind is its source's to say
/// ([`source_kind`]).
const COLUMNS: &[&str] = &[
    "data_file",
    "commit_id",
    "episode_id",
    "source",
    "chunk",
    "occurred_at",
    "about",
];

/// Passage rows read from the index (see `search::rows`), with their data file: a chunk of text each (about
/// 1 KB), so at most some tens of MB: `AMPUP_MEMORY_INDEX_PASSAGE_ROWS` rows, at 2 KB, or 3% of the
/// container's memory if that is less ([`search::rows_cap`]).
fn passage_rows_cap() -> (usize, usize) {
    search::rows_cap(crate::settings::INDEX_PASSAGE_ROWS.get(), 2 << 10, 0.03)
}

/// Rows of the first layout without their text (empty here): a quarter of the room, [`TEXTS`] having the rest.
static ROWS: std::sync::LazyLock<search::rows::RowCache<(Place, Passage)>> =
    std::sync::LazyLock::new(|| {
        let (rows, bytes) = passage_rows_cap();
        search::rows::RowCache::new(rows, bytes / 4, |(at, p)| at.file.len() + passage_bytes(p))
    });

/// The texts of the first layout's rows, by row id: those of the hits returned, and those that decide whether a row
/// shows ([`Asked::text_decides`]).
static TEXTS: std::sync::LazyLock<search::rows::RowCache<String>> =
    std::sync::LazyLock::new(|| {
        let (rows, bytes) = passage_rows_cap();
        // The string's own size, the map entry and its Arc.
        search::rows::RowCache::new(rows, bytes / 4 * 3, |t| t.len() + 88)
    });

/// The texts of rows `ids` of `ds` (of the first layout), in order, with how many were taken from it.
async fn texts_counted(ds: &Dataset, ids: &[u64]) -> Result<(Vec<Arc<String>>, usize)> {
    TEXTS
        .get_counted(ds, ids, &["text"], |b| Ok(crate::strings(b, "text")))
        .await
}

/// The bytes a decoded passage takes in memory, about: its strings, its list and the row itself.
pub(super) fn passage_bytes(p: &Passage) -> usize {
    std::mem::size_of::<Passage>()
        + p.episode_id.len()
        + p.source.len()
        + p.source_kind.len()
        + p.text.len()
        + p.about.iter().map(|a| a.len() + 24).sum::<usize>()
        // The map entry and its Arc.
        + 64
}

/// Index rows as (their place, passage), with the text when `b` has it, else an empty one.
fn decode(b: &RecordBatch) -> Vec<(Place, Passage)> {
    let s = |n: &str| crate::strings(b, n);
    let (file, id, source) = (s("data_file"), s("episode_id"), s("source"));
    let commit = s("commit_id");
    let text = b.column_by_name("text").map(|_| s("text"));
    let chunk = b
        .column_by_name("chunk")
        .unwrap()
        .as_primitive::<arrow_array::types::Int32Type>();
    let at = b
        .column_by_name("occurred_at")
        .unwrap()
        .as_primitive::<arrow_array::types::Int64Type>();
    let about = b.column_by_name("about").unwrap().as_list::<i32>();
    (0..b.num_rows())
        .map(|i| {
            let ids = if about.is_null(i) {
                vec![]
            } else {
                let v = about.value(i);
                let v = v.as_string::<i32>();
                (0..v.len()).map(|j| v.value(j).to_string()).collect()
            };
            (
                Place {
                    file: file[i].clone(),
                    row: identity("", &id[i], &commit[i]),
                },
                Passage {
                    episode_id: id[i].clone(),
                    chunk: chunk.value(i),
                    source: source[i].clone(),
                    source_kind: source_kind(&source[i]),
                    occurred_at: at.value(i),
                    about: ids,
                    text: text.as_ref().map(|t| t[i].clone()).unwrap_or_default(),
                },
            )
        })
        .collect()
}

/// A source with this few texts lacking a vector has them embedded, not looked for in its earlier versions.
const FEW: usize = 8;
/// How many earlier versions of each source an update looks through, newest first, and how many of them at a time.
const EARLIER: usize = 16;
const EARLIER_AT_ONCE: usize = 4;
/// The most episodes looked through at a time, over all sources: those lacking most texts first.
const EARLIER_EPISODES: usize = 2_000;

/// The newest [`EARLIER`] episodes of each source of the files `fresh` that the index holds already (`held`), newest
/// first.
fn earlier_versions(
    files: &HashMap<String, Arc<Vec<RecordBatch>>>,
    held: &HashSet<String>,
    fresh: &[(&String, &Arc<Vec<RecordBatch>>)],
) -> HashMap<String, Vec<String>> {
    let mut of: HashMap<String, Vec<(i64, String)>> = fresh
        .iter()
        .flat_map(|(_, bs)| bs.iter())
        .flat_map(|b| crate::strings(b, "source"))
        .map(|s| (s, vec![]))
        .collect();
    for b in files
        .iter()
        .filter(|(k, _)| held.contains(*k))
        .flat_map(|(_, bs)| bs.iter())
    {
        let (id, source) = (crate::strings(b, "episode_id"), crate::strings(b, "source"));
        let at = crate::timestamps(b, "occurred_at");
        for (i, id) in id.into_iter().enumerate() {
            if let Some(v) = of.get_mut(&source[i]) {
                v.push((at[i].unwrap_or_default(), id));
            }
        }
    }
    of.into_iter()
        .map(|(source, mut v)| {
            v.sort_unstable_by(|a, b| b.cmp(a));
            v.dedup();
            v.truncate(EARLIER);
            (source, v.into_iter().map(|(_, id)| id).collect())
        })
        .collect()
}

/// The vectors `index` holds of the texts of `out` that `known` lacks, from the `earlier` versions of their sources. A
/// document written again as it grows (an agent's conversation, a page) is mostly the text it was: on one production
/// deployment 98% and more of a document of 1,280 passages, embedded whole again at each of its hundreds of versions.
/// A source's older versions are read only while the newer ones gave a quarter or more of what it lacked. A read that
/// fails leaves its texts out (they are embedded).
async fn earlier_vectors(
    index: &Dataset,
    earlier: &HashMap<String, Vec<String>>,
    out: &[(String, String, Passage)],
    known: &HashMap<String, Vec<f32>>,
) -> HashMap<String, Vec<f32>> {
    let mut found: HashMap<String, Vec<f32>> = HashMap::new();
    let mut lacking: HashMap<&str, HashSet<&String>> = HashMap::new();
    for (_, _, p) in out {
        if !known.contains_key(&p.text) {
            lacking.entry(&p.source).or_default().insert(&p.text);
        }
    }
    for from in (0..EARLIER).step_by(EARLIER_AT_ONCE) {
        lacking.retain(|s, t| t.len() > FEW && earlier.get(*s).is_some_and(|v| v.len() > from));
        let mut most: Vec<(&str, usize)> = lacking.iter().map(|(s, t)| (*s, t.len())).collect();
        most.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        most.truncate(EARLIER_EPISODES / EARLIER_AT_ONCE);
        let read: HashSet<&str> = most.iter().map(|(s, _)| *s).collect();
        lacking.retain(|s, _| read.contains(s));
        if lacking.is_empty() {
            break;
        }
        let ids: Vec<String> = most
            .iter()
            .flat_map(|(s, _)| earlier[*s].iter().skip(from).take(EARLIER_AT_ONCE))
            .map(|id| lit(id))
            .collect();
        let filters: Vec<String> = ids
            .chunks(500)
            .map(|c| format!("`episode_id` IN ({})", c.join(", ")))
            .collect();
        let texts: HashSet<&String> = lacking.values().flatten().copied().collect();
        let more = match search::Reuse::matching(index.clone(), &filters, &texts).await {
            Ok(r) => r.vectors(texts).await,
            Err(e) => {
                eprintln!(
                    "memstore: {}: earlier versions not read ({e:#}); embedding their texts",
                    index.uri()
                );
                break;
            }
        };
        lacking.retain(|_, t| {
            let before = t.len();
            t.retain(|t| !more.contains_key(*t));
            (before - t.len()) * 4 >= before
        });
        found.extend(more);
    }
    found
}

/// Bring a scope's passage index up to date: drop rows of episodes files no longer current,
/// chunk the episodes of files it doesn't hold and embed the chunks it has no vector for (a
/// rewritten file keeps its chunks' vectors, and a document's new version those of the text it kept), a part of the episodes at a time as the facts
/// index is written (see `search::Progress`), rebuild the indexes, then mark those files (the
/// commit point of an update). Returns (passages written, files, chunks embedded).
pub async fn update(store: &Store, scope: &Scope) -> Result<(usize, usize, usize)> {
    let r = update_first(store, scope).await?;
    // The deduplicated layout after the first, whose vectors it takes for texts new to it (`v2`).
    if v2::mode() != v2::Mode::Off {
        // Built but not read yet, it never holds up the first: a failure is only logged (and tried again next time).
        match v2::update(store, scope).await {
            Ok(_) => {}
            Err(e) if v2::mode() == v2::Mode::Build => {
                eprintln!("memstore: deduplicated passage index of {scope} not updated: {e:#}")
            }
            Err(e) => return Err(e),
        }
    }
    Ok(r)
}

/// [`update`] of the first layout.
async fn update_first(store: &Store, scope: &Scope) -> Result<(usize, usize, usize)> {
    search::dropping::may_write(store, scope).await?;
    crate::workspace::check_index(store, scope).await?;
    // Named in a memory jump's line while it runs ([`crate::running`]), each step as it starts.
    let running = crate::running::running(format!("passage index of {scope}: update"));
    // The heads before the files are read: every commit reachable from them has its rows in those files.
    let heads = store.branch_heads(scope).await?;
    let (p_uri, f_uri) = (uri(store, scope, "passages"), uri(store, scope, "files"));
    let held = match open(&f_uri).await? {
        Some(f) => search::covered(&f).await?,
        None => HashSet::new(),
    };
    let files = store.episode_files(scope).await?;
    let current: HashSet<&String> = files.keys().collect();
    let fresh: Vec<(&String, &Arc<Vec<RecordBatch>>)> =
        files.iter().filter(|(k, _)| !held.contains(*k)).collect();
    let parts = [("passages", p_uri.clone())];
    let mut progress = search::Progress::load(&dir_uri(store, scope)).await?;
    progress.roll_back(&parts).await?;
    let resumed: usize = fresh.iter().map(|(k, _)| progress.written(k)).sum();
    if resumed > 0 {
        eprintln!(
            "memstore: passage index of {}: resuming an interrupted update, {resumed} episodes already written",
            scope.namespace()
        );
    }
    let staged = progress.files();
    let mut clear: Vec<String> = held
        .iter()
        .chain(&staged)
        .filter(|k| !current.contains(k))
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let stale = clear.len();
    // Rows of files about to be added are cleared too, unless a recorded chunk wrote them (or carried rows to them),
    // so a crashed update is redone cleanly.
    clear.extend(
        fresh
            .iter()
            .filter(|(k, _)| progress.written(k) == 0 && !progress.carried())
            .map(|(k, _)| (*k).clone()),
    );
    // Where the vectors of the rows about to be cleared are (`search::Reuse`): a rewritten file (compaction, a
    // new delete) mostly carries the same chunks. Only needed when there are files to write.
    let mut before = vec![];
    if !fresh.is_empty() {
        before.extend(open(&p_uri).await?);
    }
    let replaced = &clear[..stale];
    let source = before
        .first()
        .filter(|_| staged.is_empty() && !replaced.is_empty());
    // Carrying, most rows need no vector: found only once a chunk has rows to write.
    let mut reuse = match source {
        Some(_) => None,
        None => Some(search::Reuse::of(before.clone(), &clear).await?),
    };
    // A carry clears the rows of the files about to be added itself, or carries them where they are ([`carry`]).
    let dir = dir_uri(store, scope);
    let mut recorded = false;
    if source.is_none() && !clear.is_empty() {
        recorded = settle(
            (store, scope),
            &dir,
            &files,
            &held,
            &progress,
            (&p_uri, &clear),
        )
        .await?;
        let marks = (!recorded).then_some(f_uri.as_str());
        clear_files(&p_uri, marks, &clear).await?;
    }
    // Rows written twice (two updates that once ran at once both wrote a file) are looked for once a process
    // and each night (`tidy_night`): the table counts no passages to tell a surplus by, as the facts index's
    // update does.
    static CHECKED: std::sync::LazyLock<Mutex<HashSet<String>>> =
        std::sync::LazyLock::new(Default::default);
    if CHECKED.lock().unwrap().insert(p_uri.clone())
        && let Some(mut d) = open(&p_uri).await?
    {
        search::dropping::may_write(store, scope).await?;
        if search::drop_duplicates(&mut d, search::PASSAGE_KEY).await? > 0 {
            DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            OPEN.lock().unwrap().remove(&p_uri);
        }
    }
    if fresh.is_empty() && stale == 0 {
        let now = clear_unlisted(store, scope).await?;
        record_coverage(store, scope, heads).await?;
        for (ds, name) in now.iter().zip(["passages", "files"]) {
            if let Some(ds) = ds {
                search::drop_old_versions_idle(ds, &dir_uri(store, scope), name).await;
            }
        }
        return Ok((0, 0, 0));
    }
    let total: usize = fresh
        .iter()
        .flat_map(|(_, b)| b.iter())
        .map(|b| b.num_rows())
        .sum();
    let (mut n_out, mut n_missing, mut n_episodes) = (0, 0, 0);
    // Each file's passages once per episode, and where each file's rows resume (a chunk's rows are each file's
    // next ones), so a resumed update writes from the same rows.
    let keep: HashMap<&String, HashSet<usize>> =
        fresh.iter().map(|(k, b)| (*k, passage_rows(b))).collect();
    // A version a newer one retired (`Store::supersede`, a prune's) is hidden from every reader until written again,
    // and written again it is a row of a newer file: a rewritten file (compaction) that still holds its old row
    // doesn't bring its passages back ([`drop_episodes`] took them out).
    let vis = store.visibility(scope, crate::MAIN).await?;
    let retired = vis.superseded();
    // Chunks a prune took out as copies of what another row holds for the same readers ([`pruned_copies`]: another
    // source's, or another of the same source's) stay out of any file written again, as long as the prune stands.
    let copies = pruned_copies(store, scope, &vis).await?;
    let fresh_keys: Vec<&String> = fresh.iter().map(|(k, _)| *k).collect();
    let mut carried = HashSet::new();
    if source.is_some() {
        running.step(format!(
            "passage index of {scope}: carry from {} replaced files",
            replaced.len()
        ));
        let c = carry(
            &p_uri,
            &f_uri,
            replaced,
            &fresh_keys,
            carry_targets(&fresh, &keep, retired),
        )
        .await?;
        record_carry(&mut progress, &parts, &clear, c.written).await?;
        let under = |f: &str, r: &Row| c.rows.contains(&placed_in(f, r));
        recorded =
            rewritten::settle((store, scope), &dir, &files, &held, replaced, Some(&under)).await?;
        let marks = (!recorded).then_some(f_uri.as_str());
        clear_files(&p_uri, marks, replaced).await?;
        eprintln!(
            "memstore: passage index of {}: carried {} passages of {} episodes from {} replaced files to {} new ones",
            scope.namespace(),
            c.written,
            c.rows.len(),
            replaced.len(),
            fresh.len()
        );
        carried = c.rows;
    } else if progress.carried() {
        carried = present(open(&p_uri).await?.as_ref(), &fresh_keys).await?;
    }
    let mut at: HashMap<&String, usize> = fresh
        .iter()
        .map(|(k, _)| (*k, progress.written(k)))
        .collect();
    let mut earlier = None;
    // An episode makes a few passages: a chunk is a quarter as many episodes as facts.
    for chunk in search::chunks(
        fresh.iter().map(|(k, b)| (*k, b.as_slice())),
        |k| progress.written(k),
        (search::chunk_rows() / 4).max(1),
    ) {
        let mut rows: Vec<(String, EpisodeRow)> = vec![];
        for (k, b) in &chunk {
            let start = at
                .get_mut(k)
                .map_or(0, |n| std::mem::replace(n, *n + b.num_rows()));
            let kept = &keep[k];
            rows.extend(
                rows_at(b, false)
                    .into_iter()
                    .filter(|(i, r)| {
                        kept.contains(&(start + i))
                            && !retired.contains_key(&r.id)
                            && !was_carried(&carried, k, r)
                    })
                    .map(|(_, r)| (k.clone(), r)),
            );
        }
        // Every row carried: nothing to read or write.
        if rows.is_empty() && !carried.is_empty() {
            progress.skip(&search::through(&chunk, |k| progress.written(k)));
            n_episodes += chunk.iter().map(|(_, b)| b.num_rows()).sum::<usize>();
            continue;
        }
        let ids: Vec<String> = rows
            .iter()
            .map(|(_, r)| r.id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let bodies = store.episode_bodies(scope, ids).await?;
        if reuse.is_none() {
            reuse = Some(search::Reuse::of(before.clone(), &clear).await?);
        }
        let reuse = reuse.as_ref().unwrap();
        let mut out: Vec<(String, String, Passage)> = vec![];
        for (file, r) in &rows {
            let Some(body) = bodies.get(&r.id) else {
                continue;
            };
            let pruned = copies.get(&r.id);
            for (i, text) in chunks_with(&String::from_utf8_lossy(body), store.chunking())
                .into_iter()
                .enumerate()
            {
                // Only the text the prune took out: cut another way, the chunk of that number is another text. One of
                // an episode no one may read stays out whatever its text.
                if pruned.is_some_and(|c| {
                    c.iter().any(|(n, _)| *n == i as i32)
                        && (unreadable(&vis, &r.id)
                            || c.contains(&(i as i32, key_start(&search::text_hash(&text)))))
                }) {
                    continue;
                }
                out.push((file.clone(), r.commit.clone(), passage(r, i as i32, text)));
            }
        }
        let mut known = reuse.vectors(out.iter().map(|r| &r.2.text)).await;
        if let Some(index) = before.first() {
            let earlier = earlier.get_or_insert_with(|| earlier_versions(&files, &held, &fresh));
            known.extend(earlier_vectors(index, earlier, &out, &known).await);
        }
        let missing: Vec<String> = out
            .iter()
            .map(|r| &r.2.text)
            .filter(|t| !known.contains_key(*t))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut embedded: HashMap<String, Vec<f32>> = HashMap::new();
        for part in missing.chunks(4096) {
            embedded.extend(search::hot::for_index(store, scope, part.to_vec()).await?);
        }
        let mut batches = vec![];
        for part in out.chunks(4096) {
            let vecs = part
                .iter()
                .map(|r| {
                    let t = &r.2.text;
                    known.get(t).or_else(|| embedded.get(t)).unwrap().clone()
                })
                .collect();
            batches.push(to_batch(part, vecs)?);
        }
        // Reading and embedding take long: asked again right before the write.
        search::dropping::may_write(store, scope).await?;
        append(&p_uri, batches, schema()).await?;
        let through = search::through(&chunk, |k| progress.written(k));
        progress.record(&through, &parts).await?;
        n_out += out.len();
        n_missing += missing.len();
        n_episodes += chunk.iter().map(|(_, b)| b.num_rows()).sum::<usize>();
        eprintln!(
            "memstore: passage index of {}: wrote {} of {total} episodes ({n_out} passages, {n_missing} without a \
             vector in it)",
            scope.namespace(),
            resumed + n_episodes
        );
    }
    running.step(format!("passage index of {scope}: indexes"));
    index_rows(store, scope, &p_uri).await?;
    let marks = RecordBatch::try_new(
        search::files_schema(),
        vec![Arc::new(StringArray::from_iter_values(
            fresh.iter().map(|(k, _)| k.as_str()),
        ))],
    )?;
    search::join_marks(store, scope, &f_uri).await?;
    search::dropping::may_write(store, scope).await?;
    append(&f_uri, vec![marks], search::files_schema()).await?;
    if recorded {
        clear_keys(&f_uri, true, replaced).await?;
    }
    progress.clear().await?;
    let now = clear_unlisted(store, scope).await?;
    supersede(store, scope);
    record_coverage(store, scope, heads).await?;
    for (ds, name) in now.iter().zip(["passages", "files"]) {
        if let Some(ds) = ds {
            search::drop_old_versions(ds, &dir_uri(store, scope), name).await;
        }
    }
    Ok((n_out, fresh.len(), n_missing))
}

/// Delete the rows of data files the table doesn't have ([`search::unlisted`]). Returns the parts as they are then:
/// `passages` and `files`.
async fn clear_unlisted(store: &Store, scope: &Scope) -> Result<[Option<Dataset>; 2]> {
    let (rows, marks) = (uri(store, scope, "passages"), uri(store, scope, "files"));
    let parts = [open(&rows).await?, open(&marks).await?];
    let at = (&*dir_uri(store, scope), &parts[1]);
    let found =
        search::unlisted::find(store, scope, at, &[(&rows, &parts[0])], crate::EPISODES).await?;
    if found.is_empty() {
        return Ok(parts);
    }
    for u in found {
        clear_keys(&u.uri, false, &u.files).await?;
    }
    Ok([open(&rows).await?, open(&marks).await?])
}

/// Index the rows a part's files hold that its indexes don't yet: keyword, vector (once there are enough rows) and
/// the scalar indexes, each a delta beside the one before.
///
/// While the deduplicated layout serves the scope's reads, no search reads this layout's vectors (the deduplicated
/// layout takes them by episode, with no vector index), so its vector index is only extended, never built: one
/// that covers none of the rows left ([`covers_live`]) is dropped instead. After a table rewrite every row is
/// cleared and carried ([`carry`]), and Lance can't extend an index none of whose rows are left: it trained a new
/// one from scratch over every vector, about 4 GB above the steady state for 724k passages, for no search.
async fn index_rows(store: &Store, scope: &Scope, p_uri: &str) -> Result<()> {
    if let Some(mut ds) = open(p_uri).await? {
        search::build_index(
            &mut ds,
            &["text"],
            IndexType::Inverted,
            "passages_text",
            &search::fts_build(InvertedIndexParams::default()),
        )
        .await?;
        let rows = ds.count_rows(None).await?;
        if rows >= search::VEC_INDEX_ROWS {
            let read = !v2::reads(store, scope).await.unwrap_or(false);
            if read || covers_live(&ds, "vec").await? {
                search::build_index(
                    &mut ds,
                    &["vec"],
                    IndexType::Vector,
                    "vec",
                    &search::vec_index(rows),
                )
                .await?;
            } else if ds.load_indices().await?.iter().any(|i| i.name == "vec") {
                drop_index(&mut ds, "vec").await?;
                eprintln!(
                    "memstore: passage index of {}: its vector index covered none of the rows left and no search \
                     reads it (the deduplicated layout serves the scope): dropped, not built again",
                    scope.namespace()
                );
            }
        }
        for (col, kind, index_type) in [
            ("episode_id", BuiltinIndexType::BTree, IndexType::BTree),
            ("occurred_at", BuiltinIndexType::BTree, IndexType::BTree),
            ("source_kind", BuiltinIndexType::Bitmap, IndexType::Bitmap),
            ("about", BuiltinIndexType::LabelList, IndexType::LabelList),
        ] {
            search::build_index(
                &mut ds,
                &[col],
                index_type,
                col,
                &ScalarIndexParams::for_builtin(kind),
            )
            .await?;
        }
        search::tidy(&mut ds, search::Tidy::Update).await?;
    }
    Ok(())
}

/// Whether a segment of the index `name` of `ds` covers a file `ds` holds now. Lance extends an index only from such
/// a segment: one whose files are all gone (or that holds only its definition) is built again over every row.
async fn covers_live(ds: &Dataset, name: &str) -> Result<bool> {
    let live: HashSet<u32> = ds.fragments().iter().map(|f| f.id as u32).collect();
    Ok(ds
        .load_indices()
        .await?
        .iter()
        .filter(|i| i.name == name)
        .any(|i| {
            i.fragment_bitmap
                .as_ref()
                .is_some_and(|b| b.iter().any(|f| live.contains(&f)))
        }))
}

/// Drop the index `name` of `ds`, trying again on a transient failure; nothing when it is gone already (an attempt
/// whose reply was lost).
async fn drop_index(ds: &mut Dataset, name: &str) -> Result<()> {
    let uri = ds.uri().to_string();
    search::retrying(&format!("drop index {name} of {uri}"), || {
        let ds = ds.clone();
        async move {
            let mut ds = search::at_newest(ds).await?;
            if ds.load_indices().await?.iter().any(|i| i.name == name) {
                ds.drop_index(name).await?;
            }
            Ok(ds)
        }
    })
    .await
    .map(|d| *ds = d)
}

/// The nightly window's tidy of a scope's passage index, as [`search::tidy_night`] tidies its facts index.
/// Returns (indexes merged, parts compacted, rows dropped).
pub async fn tidy_night(store: &Store, scope: &Scope) -> Result<(usize, usize, usize)> {
    let r = tidy_night_first(store, scope).await?;
    if v2::mode() != v2::Mode::Off {
        match v2::tidy_night(store, scope).await {
            Ok((m, c, d)) => return Ok((r.0 + m, r.1 + c, r.2 + d)),
            Err(e) if v2::mode() == v2::Mode::Build => {
                eprintln!("memstore: deduplicated passage index of {scope} not tidied: {e:#}")
            }
            Err(e) => return Err(e),
        }
    }
    Ok(r)
}

async fn tidy_night_first(store: &Store, scope: &Scope) -> Result<(usize, usize, usize)> {
    search::dropping::may_write(store, scope).await?;
    if !search::Progress::load(&dir_uri(store, scope))
        .await?
        .files()
        .is_empty()
    {
        return Ok((0, 0, 0));
    }
    let p_uri = uri(store, scope, "passages");
    let Some(mut ds) = open(&p_uri).await? else {
        return Ok((0, 0, 0));
    };
    let dropped = search::drop_duplicates(&mut ds, search::PASSAGE_KEY).await?;
    // Once the deduplicated layout serves the scope's reads, this one is kept only for the vectors that layout takes
    // from it: its vector index is not converted to another kind (`AMPUP_MEMORY_INDEX_RQ_BITS`), a rebuild of every
    // vector it holds (2.2M on a large org) that no search would read.
    let convert = !v2::reads(store, scope).await.unwrap_or(false);
    let (merged, compacted) = search::tidy_with(&mut ds, search::Tidy::Night, convert).await?;
    if merged > 0 || compacted || dropped > 0 {
        supersede(store, scope);
        // Other servers open the new version once the manifest says so (`search::record_tidied`).
        if let Some(d) = open(&p_uri).await? {
            let versions = [("passages".to_string(), d.version().version)].into();
            search::record_tidied(&dir_uri(store, scope), versions).await?;
        }
    }
    Ok((merged, usize::from(compacted), dropped))
}

/// Record in the index's manifest that it now covers `heads` (read before its files were), with each
/// part's version and the configuration; nothing when the newest record already says so.
async fn record_coverage(
    store: &Store,
    scope: &Scope,
    heads: std::collections::BTreeMap<String, Vec<String>>,
) -> Result<()> {
    let mut versions = std::collections::BTreeMap::new();
    for part in ["passages", "files"] {
        if let Some(d) = open(&uri(store, scope, part)).await? {
            versions.insert(part.to_string(), d.version().version);
        }
    }
    search::record_coverage(&dir_uri(store, scope), heads, versions, config(store)).await
}

/// The passages dataset and the files it holds, opened once per process and re-checked after
/// the store's staleness window.
struct OpenIndex {
    checked: std::time::Instant,
    /// When these handles were opened (`checked` moves on each re-check that finds them current).
    loaded: std::time::Instant,
    /// `files`, the part written last, as in the facts index's.
    files: Option<Dataset>,
    /// The version of the index manifest when the handles were last found current (see `search::recheck`).
    manifest_version: Option<search::Written>,
    /// The part searched by keyword and vector: the first layout's passages, or the deduplicated layout's texts.
    passages: Option<Dataset>,
    /// The deduplicated layout's occurrences (`v2`); none for the first layout.
    occurrences: Option<Dataset>,
    /// Whether this is the deduplicated layout.
    v2: bool,
    held: Arc<HashSet<String>>,
    /// What it marked once its rows were open: `held`, unless an update went on meanwhile.
    marks: Arc<HashSet<String>>,
    /// Whether an update of this process wrote a newer version since these handles were opened ([`supersede`]).
    superseded: std::sync::atomic::AtomicBool,
    /// What the records of table rewrites said of the files not `held` ([`OpenIndex::covered`]), for these handles.
    records: Arc<tokio::sync::Mutex<Records>>,
}

#[derive(Default)]
struct Records {
    /// The unmarked rewritten files, sorted, what their records said ([`rewritten::covered`]), and when one couldn't be
    /// used.
    read: Option<(
        Vec<String>,
        Arc<rewritten::Covered>,
        Option<std::time::Instant>,
    )>,
    /// Whether it was logged that one couldn't be used.
    said: bool,
}

/// How long searches go without a rewrite's record that couldn't be used before one looks again.
const RECORD_AGAIN: std::time::Duration = std::time::Duration::from_secs(10);

impl OpenIndex {
    /// What this index holds of the rewritten files among `files` that it doesn't mark, and whether a record of one
    /// couldn't be used. Read once for the same files and handles, by one search for all that ask, and after the handles
    /// were opened: a record names every row an update had taken from them by then.
    async fn covered(
        &self,
        store: &Store,
        scope: &Scope,
        files: &HashMap<String, Arc<Vec<RecordBatch>>>,
    ) -> (Arc<rewritten::Covered>, bool) {
        let mut of: Vec<&String> = files
            .keys()
            .filter(|k| rewritten::id_of(k).is_some() && !self.held.contains(*k))
            .collect();
        if of.is_empty() || self.passages.is_none() || self.marks.is_empty() {
            return Default::default();
        }
        of.sort_unstable();
        let mut records = self.records.lock().await;
        if let Some((files, covered, unusable)) = &records.read
            && files.iter().eq(of.iter().copied())
            && unusable.is_none_or(|at| at.elapsed() < RECORD_AGAIN)
        {
            return (covered.clone(), unusable.is_some());
        }
        let (dir, rows) = match self.v2 {
            true => (v2::dir_uri(store, scope), &self.occurrences),
            false => (dir_uri(store, scope), &self.passages),
        };
        // As these handles have it.
        let rows = match rows {
            Some(d) => d.count_rows(None).await.map_err(anyhow::Error::from),
            None => Ok(0),
        };
        let (covered, unusable) = match rows {
            Ok(rows) => {
                let at = self.files.as_ref().map(rewritten::at).unwrap_or_default();
                rewritten::covered(&dir, files, &self.held, &self.marks, (&at, rows)).await
            }
            Err(e) => (Default::default(), Some(e)),
        };
        if let Some(e) = unusable.as_ref().filter(|_| !records.said) {
            eprintln!(
                "memstore: {dir}: searched without the record of a table rewrite, until it can be used or the index \
                 has caught up: {e:#}"
            );
            records.said = true;
        }
        // One that isn't there never will be: a rewrite leaves its record before its files are the table's.
        let (covered, partial) = (Arc::new(covered), unusable.is_some());
        records.read = Some((
            of.into_iter().cloned().collect(),
            covered.clone(),
            unusable.map(|_| std::time::Instant::now()),
        ));
        (covered, partial)
    }

    /// Whether a newer version may have landed: a read looks for one, in the background when it can
    /// ([`open_cached`]).
    fn due(&self, store: &Store) -> bool {
        self.superseded.load(std::sync::atomic::Ordering::SeqCst)
            || self.checked.elapsed() >= store.max_staleness()
    }
}

/// An update or a tidy of this process wrote a newer version of the scope's passage index. Searches go on with the
/// one open while the new one is opened and loaded in the background ([`open_cached`]). An erasure doesn't come
/// here: it drops the index ([`drop_open_of`]).
pub(crate) fn supersede(store: &Store, scope: &Scope) {
    let open = OPEN.lock().unwrap();
    // A re-check begun before the write doesn't put back what it read then.
    DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if let Some(o) = open.get(&uri(store, scope, "passages")) {
        o.superseded
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Whether what `index` doesn't hold is little enough for a search to read it beside the index: at most
/// [`search::TAIL_EMBED_MAX`] episodes, past which a search leaves their meaning out. A compaction renames the files
/// an older index holds, so all of them would be read beside it.
async fn covers_most(store: &Store, scope: &Scope, index: &OpenIndex) -> Result<bool> {
    let files = store.episode_files(scope).await?;
    let (covered, _) = index.covered(store, scope, &files).await;
    let behind = files
        .iter()
        .filter(|(f, _)| !index.held.contains(*f) && !covered.holds(f))
        .flat_map(|(_, bs)| bs.iter().map(RecordBatch::num_rows))
        .sum::<usize>()
        + covered.rest.len();
    Ok(behind <= search::TAIL_EMBED_MAX)
}

/// Drop this process's open passage index of the scope: something was erased from it.
pub(crate) fn drop_open_of(store: &Store, scope: &Scope) {
    let mut open = OPEN.lock().unwrap();
    DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    open.remove(&uri(store, scope, "passages"));
}

static OPEN: std::sync::LazyLock<Mutex<HashMap<String, Arc<OpenIndex>>>> =
    std::sync::LazyLock::new(Default::default);

/// The passage indexes this process has opened, dropped since or not ([`keep_current`]).
static OPENED: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// The scope's passage index. Past the staleness window, or once an update of this process replaced it
/// ([`supersede`]), a read still gets the one open at once, and a newer one is looked for, opened and loaded in the
/// background, then takes its place: waited for, an open took a search about a second, and every index update caused
/// one. Until then what the older one doesn't hold is read beside it ([`tail`]), and nothing it still holds is shown
/// on its word: each hit is checked against the request's own visibility state (`placed` and `shown` in
/// [`search_once`]), never against the index.
///
/// A read waits for the index when none is open, when the one open was last found current longer ago than
/// [`search::serves_held`] allows, and, once an update of this process replaced it, when too much is missing from it
/// ([`covers_most`]).
async fn open_cached(store: &Store, scope: &Scope) -> Result<Arc<OpenIndex>> {
    search::sweep_copies_later(store);
    let p_uri = uri(store, scope, "passages");
    let cached = OPEN.lock().unwrap().get(&p_uri).cloned();
    if let Some(o) = &cached {
        if !o.due(store) {
            return Ok(o.clone());
        }
        let age = o.checked.elapsed();
        let superseded = o.superseded.load(std::sync::atomic::Ordering::SeqCst);
        let recent = age < store.hard_staleness() && !superseded;
        if age < search::serves_held(store) && (!superseded || covers_most(store, scope, o).await?)
        {
            if !recent {
                SEARCHES_OF_OLDER_INDEX.inc();
            }
            if RECHECKING.lock().unwrap().insert(p_uri.clone()) {
                let (store, scope, o) = (store.clone(), scope.clone(), o.clone());
                tokio::spawn(async move {
                    let _t = Stage::IndexReopenBackground.start();
                    if let Err(e) = recheck(&store, &scope, Some(o), true).await {
                        eprintln!(
                            "memstore: checking the passage index of {scope} failed (searching the one open): {e:#}"
                        );
                    }
                    RECHECKING
                        .lock()
                        .unwrap()
                        .remove(&uri(&store, &scope, "passages"));
                });
            }
            return Ok(o.clone());
        }
    }
    // Opened here before: a reopen, as one past its staleness is.
    let _t = match OPENED.lock().unwrap().contains(&p_uri) {
        true => Stage::IndexReopen.start(),
        false => Stage::IndexOpen.start(),
    };
    recheck(store, scope, cached, false).await
}

/// After a read of the scope's current passage index failed with `e`: when a file it read is no longer there, the
/// held handle is dropped (unless opened in the last 30 s) and the next read opens the index as it is now, as for
/// the facts index (`search::reload_if_missing`). Returns whether the read is worth trying again (no handle
/// opened in the last 30 s is held).
pub(crate) fn reload_if_missing(store: &Store, scope: &Scope, e: &anyhow::Error) -> bool {
    if !search::missing_file(e) {
        return false;
    }
    let p_uri = uri(store, scope, "passages");
    let mut open = OPEN.lock().unwrap();
    let stale = open
        .get(&p_uri)
        .is_some_and(|o| o.loaded.elapsed() >= std::time::Duration::from_secs(30));
    if stale {
        open.remove(&p_uri);
        DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        eprintln!(
            "memstore: {scope}: {}: opening the passage index again",
            e.root_cause()
        );
    }
    !open.contains_key(&p_uri)
}

/// Passage indexes whose re-check is under way.
static RECHECKING: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Bumped whenever open passage indexes are dropped, so a re-check begun before doesn't put back what it
/// read then.
static DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One re-check of a passage index at a time (see [`recheck`]).
static TURNS: std::sync::LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    std::sync::LazyLock::new(Default::default);

/// What the index marks now that its rows are open, when that changed since `files` was opened.
async fn marks_since(files: &Option<Dataset>, uri: &str) -> Result<Option<HashSet<String>>> {
    let now = open(uri).await?;
    match &now {
        _ if search::same_version(files, &now) => Ok(None),
        Some(f) => Ok(Some(search::covered(f).await?)),
        None => Ok(Some(Default::default())),
    }
}

/// The passage index as it is now: `cached`'s handles when neither `files` nor `passages` has changed (the latter
/// looked at when the index manifest moved, as for the facts index: `search::recheck`), else opened again. One at a
/// time per index, as for the facts index (`search::recheck`): one that waited for its turn takes what the one
/// before it opened, if that one finished after it asked, rather than open and load the same version again (its
/// keyword postings take a second or two, and every search of the scope after an idle spell asks at once).
async fn recheck(
    store: &Store,
    scope: &Scope,
    cached: Option<Arc<OpenIndex>>,
    background: bool,
) -> Result<Arc<OpenIndex>> {
    let (p_uri, f_uri) = (uri(store, scope, "passages"), uri(store, scope, "files"));
    let asked = std::time::Instant::now();
    let turn = TURNS
        .lock()
        .unwrap()
        .entry(p_uri.clone())
        .or_default()
        .clone();
    let _turn = turn.lock().await;
    let current = OPEN.lock().unwrap().get(&p_uri).cloned();
    if let Some(o) = &current
        && o.checked >= asked
    {
        return Ok(o.clone());
    }
    let mut cached = current.or(cached);
    let mut dropped = DROPPED.load(std::sync::atomic::Ordering::SeqCst);
    // The deduplicated layout once it is on and built for the scope, else the first.
    let v2 = v2::reads(store, scope).await?;
    crate::phases::mark("passage index: layout");
    let (dir, r_uri, f_uri, o_uri) = match v2 {
        true => (
            v2::dir_uri(store, scope),
            v2::uri(store, scope, "texts"),
            v2::uri(store, scope, "files"),
            Some(v2::uri(store, scope, "occurrences")),
        ),
        false => (dir_uri(store, scope), p_uri.clone(), f_uri, None),
    };
    // The manifest before the parts: a record that lands after them is seen as a change at the next check.
    // Being deleted, or a delete of it stopped partway: nothing is read from it, the episodes are read directly.
    let deleting = search::dropping::pending(store, &scope.namespace()).await?;
    let manifest_version = match deleting {
        true => None,
        false => search::manifest_version(&dir).await?,
    };
    crate::phases::mark("passage index: manifest");
    let mut files = match deleting {
        true => None,
        false => open(&f_uri).await?,
    };
    crate::phases::mark("passage index: files");
    if let Some(o) = cached.as_ref().filter(|o| o.v2 == v2)
        && let Some(held) = &o.files
        && search::deleted_since(held, &files).await?
    {
        search::let_go_deleted(
            store.index_base(),
            &scope.namespace(),
            &[&o.files, &o.passages, &o.occurrences],
        );
        dropped = DROPPED.load(std::sync::atomic::Ordering::SeqCst);
        cached = None;
        // In the session searches use from now on.
        if files.is_some() {
            files = open(&f_uri).await?;
        }
    }
    let same = match &cached {
        // Handles from a session since replaced are opened again, as for the facts index (`search::recheck`).
        Some(o)
            if o.v2 == v2
                && search::same_version(&o.files, &files)
                && search::in_current_session(&[&o.files, &o.passages, &o.occurrences]) =>
        {
            // The parts' versions, read together: each is written before `files`, so neither needs the other first.
            o.manifest_version == manifest_version || {
                let (r, occ) = tokio::try_join!(open(&r_uri), async {
                    match &o_uri {
                        Some(u) => open(u).await,
                        None => Ok(None),
                    }
                })?;
                search::same_version(&r, &o.passages)
                    && (o_uri.is_none() || search::same_version(&occ, &o.occurrences))
            }
        }
        _ => false,
    };
    crate::phases::mark("passage index: checked");
    let fresh = match &cached {
        Some(o) if same => OpenIndex {
            checked: std::time::Instant::now(),
            loaded: o.loaded,
            files,
            manifest_version,
            passages: o.passages.clone(),
            occurrences: o.occurrences.clone(),
            v2,
            held: o.held.clone(),
            marks: o.marks.clone(),
            superseded: Default::default(),
            records: o.records.clone(),
        },
        _ => {
            // The parts, once `files` is read (they are written before it), opened together with its coverage.
            let ((passages, marks), (occurrences, marks_v2), held) = tokio::try_join!(
                // `files` is written last, so without it the first build (of a new scope, or after a forget or a
                // purge dropped the index) is still under way: `passages` may exist with no full-text index yet, and
                // a keyword query on it fails. Nothing is trusted from it until `files` lands; episodes are read
                // directly.
                async {
                    let Some(_) = &files else {
                        return anyhow::Ok((None, None));
                    };
                    let ds = open(&r_uri).await?;
                    let mut marks = Ok(None);
                    // Its keyword postings first, as for the facts index (`search::warm_keywords`): left to the
                    // searches, a cold keyword list read them a term at a time from object storage, 0.6 s at the
                    // median and up to 5.7 s for a trimmed prompt on a production deployment's passages, against 25
                    // ms loaded.
                    if let Some(ds) = &ds {
                        let t0 = std::time::Instant::now();
                        // The vector partitions the open version doesn't have, only in a background re-check
                        // (`search::load_index`).
                        tokio::join!(
                            search::warm_keyword_indexes(ds, &["passages_text"]),
                            async {
                                if background {
                                    search::warm_vectors(
                                        ds,
                                        cached.as_ref().and_then(|o| o.passages.as_ref()),
                                    )
                                    .await
                                }
                            },
                            async {
                                if o_uri.is_none() {
                                    marks = marks_since(&files, &f_uri).await
                                }
                            }
                        );
                        if t0.elapsed() > std::time::Duration::from_secs(1) {
                            eprintln!(
                                "memstore: passage indexes of {scope} loaded in {} ms before reads use them",
                                t0.elapsed().as_millis()
                            );
                        }
                    }
                    Ok((ds, marks?))
                },
                async {
                    match (&files, &o_uri) {
                        (Some(_), Some(u)) => {
                            let ds = open(u).await?;
                            Ok((ds, marks_since(&files, &f_uri).await?))
                        }
                        _ => Ok((None, None)),
                    }
                },
                async {
                    match &files {
                        Some(f) => search::covered(f).await,
                        None => Ok(HashSet::new()),
                    }
                },
            )?;
            crate::phases::mark("passage index: opened");
            let held = Arc::new(held);
            let marks = marks.or(marks_v2).map_or_else(|| held.clone(), Arc::new);
            OpenIndex {
                checked: std::time::Instant::now(),
                loaded: std::time::Instant::now(),
                files,
                manifest_version,
                passages,
                occurrences,
                v2,
                held,
                marks,
                superseded: Default::default(),
                records: Default::default(),
            }
        }
    };
    let fresh = Arc::new(fresh);
    let published = {
        let mut open = OPEN.lock().unwrap();
        let current = DROPPED.load(std::sync::atomic::Ordering::SeqCst) == dropped;
        if current {
            OPENED.lock().unwrap().insert(p_uri.clone());
            open.insert(p_uri, fresh.clone());
        }
        current
    };
    if published && !(cached.is_some() && same) {
        search::drop_replaced(&[&fresh.passages]).await;
    }
    Ok(fresh)
}

/// The passage index this process holds open for `scope` brought up to date, as a read past the staleness window
/// would but waited for here, for a keep-warm round that probes nothing else (`search::warm_unprobed`): left to
/// searches, a scope read every few minutes went past the hard staleness between them, and its next search opened
/// the index again while its caller waited, 0.7-1.1 s on a production deployment whose worker updated the index
/// after each write. The re-check loads what a new version adds, its keyword postings and vector segments
/// (`search::warm_vectors`), and nothing else: a vector query here read every partition of the index, so after each
/// index update all of an index the cache couldn't hold. One this process replaced or dropped is opened again the same
/// way; an index this process never opened is left to its first search.
pub async fn keep_current(store: &Store, scope: &Scope) -> Result<()> {
    let p_uri = uri(store, scope, "passages");
    let cached = OPEN.lock().unwrap().get(&p_uri).cloned();
    match &cached {
        Some(o) if !o.due(store) => return Ok(()),
        None if !OPENED.lock().unwrap().contains(&p_uri) => return Ok(()),
        _ => {}
    }
    let reopening = Stage::IndexReopenBackground.start();
    let fresh = recheck(store, scope, cached.clone(), true).await?;
    drop(reopening);
    if cached.is_none_or(|o| o.loaded != fresh.loaded)
        && let Some(ds) = &fresh.passages
    {
        search::rerank::build_later(ds, "vec");
    }
    Ok(())
}

/// Open the scope's passage index and load its index files: one keyword and one vector query for `text`
/// (embedded as `q`), for row ids only (see `search::warm`).
pub async fn warm(
    store: &Store,
    scope: &Scope,
    text: &str,
    q: Option<&arrow_array::Float32Array>,
) -> Result<()> {
    warm_with(store, scope, text, q, search::Warm::Probe).await
}

pub(super) async fn warm_with(
    store: &Store,
    scope: &Scope,
    text: &str,
    q: Option<&arrow_array::Float32Array>,
    mode: search::Warm,
) -> Result<()> {
    let running = crate::running::running(format!("warm {scope}: passage index"));
    let index = open_cached(store, scope).await?;
    running.step(format!("warm {scope}: episode files"));
    // The unindexed tail's embeddings, as `search::warm` does the facts': a search otherwise embeds them while its
    // caller waits. A search embeds the tail its reader sees when that is at most TAIL_EMBED_MAX passages; all of
    // it is warmed, up to a few times that. Not past TAIL_EMBED_MAX unindexed episodes (each one passage at least):
    // a search wouldn't embed that tail, and reading it means every body the tail cache lacks, which on a staging
    // org with 25,000 unindexed passages took a warm-up 117 s and, beside searches doing the same, its server's
    // memory past its limit.
    let files = match q.filter(|_| mode.wants_tail(scope)) {
        Some(_) => store.episode_files(scope).await?,
        None => HashMap::new(),
    };
    let (covered, _) = index.covered(store, scope, &files).await;
    let unindexed = files
        .iter()
        .filter(|(f, _)| !index.held.contains(*f) && !covered.holds(f))
        .map(|(_, bs)| bs.iter().map(RecordBatch::num_rows).sum::<usize>())
        .sum::<usize>()
        + covered.rest.len();
    if unindexed > 0 && unindexed <= search::TAIL_EMBED_MAX {
        running.step(format!(
            "warm {scope}: {unindexed} unindexed episodes' passages"
        ));
        let texts: Vec<String> = tail(store, scope, &files, &index.held, &covered, &|_| true)
            .await?
            .0
            .into_iter()
            .map(|p| p.text)
            .collect();
        if !texts.is_empty() && texts.len() <= 4 * search::TAIL_EMBED_MAX {
            mode.tail(store, scope, &texts).await?;
        }
    }
    crate::priority::pause_for_reads().await;
    let Some(ds) = &index.passages else {
        return Ok(());
    };
    let mut scan = ds.scan();
    scan.full_text_search(FullTextSearchQuery::new(text.to_string()).limit(Some(1)))?;
    search::rows::ids(scan).await?;
    let Some(q) = q else {
        return Ok(());
    };
    search::probe_to_warm(ds, q).await
}

/// The dataset version of each part of the scope's passage index that reads use now; empty without one.
pub async fn current_versions(
    store: &Store,
    scope: &Scope,
) -> Result<std::collections::BTreeMap<String, u64>> {
    let o = open_cached(store, scope).await?;
    let mut out = std::collections::BTreeMap::new();
    if let Some(d) = &o.files {
        out.insert("files".to_string(), d.version().version);
    }
    let names = match o.v2 {
        true => ["texts", "occurrences"],
        false => ["passages", ""],
    };
    for (name, d) in names.iter().zip([&o.passages, &o.occurrences]) {
        if let Some(d) = d {
            out.insert(name.to_string(), d.version().version);
        }
    }
    if let Some(d) = o.files.as_ref().filter(|_| o.marks == o.held) {
        out.insert(LOOKED.to_string(), build_number(d));
    }
    Ok(out)
}

/// Beside a pin's versions, that `files` still marked the same once the rows were open ([`OpenIndex::marks`]), as the
/// [`build_number`] of their index. Only a pin that says so, of the index it opens, uses the records of table rewrites:
/// versions alone don't tell an index an update was halfway through, nor one built again.
const LOOKED: &str = "looked";

/// The id of the index `files` is of ([`search::build_of`]), as a number.
fn build_number(files: &Dataset) -> u64 {
    let id = search::text_hash(&search::build_of(files).unwrap_or_default());
    u64::from_be_bytes(*id.first_chunk().unwrap())
}

/// The passage index a read uses: the current one, or for a pinned read the version its snapshot recorded
/// (or none, when it recorded none).
async fn index_for(
    store: &Store,
    scope: &Scope,
    pin: Option<&search::IndexPin>,
) -> Result<Arc<OpenIndex>> {
    let Some(pin) = pin else {
        return open_cached(store, scope).await;
    };
    let Some(c) = &pin.passages else {
        return Ok(Arc::new(OpenIndex {
            checked: std::time::Instant::now(),
            loaded: std::time::Instant::now(),
            files: None,
            manifest_version: None,
            passages: None,
            occurrences: None,
            v2: false,
            held: Arc::default(),
            marks: Arc::default(),
            superseded: Default::default(),
            records: Default::default(),
        }));
    };
    // Pinned to the layout its versions are of.
    let v2 = c.versions.contains_key("texts");
    let (dir, ranked) = match v2 {
        true => {
            search::check_config(c, &v2::config(store))?;
            (v2::dir_uri(store, scope), "texts")
        }
        false => {
            search::check_config(c, &config(store))?;
            (dir_uri(store, scope), "passages")
        }
    };
    let key = format!("{dir}/@{}", serde_json::to_string(&c.versions)?);
    if let Some(o) = OPEN.lock().unwrap().get(&key).cloned() {
        return Ok(o);
    }
    let _t = Stage::IndexOpen.start();
    // The parts are opened at once: none needs another, and each is a storage round trip or more.
    let ((files, held), passages, occurrences) = tokio::try_join!(
        async {
            let files = search::checkout(&dir, c, "files").await?;
            let held = match &files {
                Some(f) => search::covered(f).await?,
                None => HashSet::new(),
            };
            anyhow::Ok((files, held))
        },
        search::checkout(&dir, c, ranked),
        async {
            match v2 {
                true => search::checkout(&dir, c, "occurrences").await,
                false => Ok(None),
            }
        },
    )?;
    let held = Arc::new(held);
    // With none, no record is of these handles ([`OpenIndex::covered`]).
    let looked = files.as_ref().map(build_number);
    let marks = match looked.is_some() && c.versions.get(LOOKED) == looked.as_ref() {
        true => held.clone(),
        false => Arc::default(),
    };
    let o = Arc::new(OpenIndex {
        checked: std::time::Instant::now(),
        loaded: std::time::Instant::now(),
        files,
        manifest_version: None,
        passages,
        occurrences,
        v2,
        held,
        marks,
        superseded: Default::default(),
        records: Default::default(),
    });
    OPEN.lock().unwrap().insert(key, o.clone());
    Ok(o)
}

/// Chunks of the episodes in files the index doesn't hold (of those a rewrite's record covers, `covered`, the rows it
/// says the index lacks) that `wanted` keeps (judged by the row alone, without its
/// text), read from the table and the bodies: of the newest episodes, as many as [`TAIL_EPISODES`] and [`TAIL_BYTES`]
/// allow. Bodies are read a few at a time, newest first, each chunked as it arrives and dropped; while the server sheds
/// work for memory ([`crate::running::shed`]) none is read, and only chunks already cached are used. And whether any
/// episode was left out by those limits.
async fn tail(
    store: &Store,
    scope: &Scope,
    files: &HashMap<String, Arc<Vec<RecordBatch>>>,
    held: &HashSet<String>,
    covered: &rewritten::Covered,
    wanted: &(dyn Fn(&Passage) -> bool + Sync),
) -> Result<(Vec<Passage>, bool)> {
    let rows: Vec<EpisodeRow> = files
        .iter()
        .filter(|(k, _)| !held.contains(*k) && !covered.holds(k))
        .flat_map(|(_, bs)| bs.iter().flat_map(episode_rows).collect::<Vec<_>>())
        .chain(covered.rest.iter().cloned())
        .filter(|r| wanted(&passage(r, 0, String::new())))
        .collect();
    if rows.is_empty() {
        return Ok((vec![], false));
    }
    // Each episode once, newest first: the order the budget takes them in.
    let mut newest: HashMap<&str, i64> = HashMap::new();
    for r in &rows {
        let at = newest.entry(r.id.as_str()).or_insert(r.occurred_at);
        *at = (*at).max(r.occurred_at);
    }
    let mut order: Vec<(&str, i64)> = newest.into_iter().collect();
    order.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let total = order.len();
    order.truncate(TAIL_EPISODES);
    // Cached by chunking and episode: stores that chunk differently share the process.
    let (bytes, overlap) = store.chunking();
    let key = |id: &str| format!("{bytes}/{overlap}/{id}");
    // What the cache holds of them, taken once: the cache may start over while the rest are read (this search's
    // own reads can fill it), and what was cached stays this search's.
    let cached = || -> (HashMap<&str, Arc<Vec<String>>>, Vec<String>) {
        let cache = TAIL.lock().unwrap();
        let mut have = HashMap::new();
        let mut missing = vec![];
        for (id, _) in &order {
            match cache.by.get(&key(id)) {
                Some(c) => {
                    have.insert(*id, c.clone());
                }
                None => missing.push(id.to_string()),
            }
        }
        (have, missing)
    };
    let started = std::time::Instant::now();
    let mut turn = None;
    let (mut have, mut to_read) = cached();
    if !to_read.is_empty() {
        let lock = TAIL_TURNS
            .lock()
            .unwrap()
            .entry(scope.namespace())
            .or_default()
            .clone();
        turn = Some(lock.lock_owned().await);
        (have, to_read) = cached();
    }
    // While memory is short, no body is read: the search goes on with what is cached.
    let shed = !to_read.is_empty() && crate::running::shed("passage_tail");
    // Which episodes the stream reads, in its order: each one's body is the stream's next item.
    let reading: HashSet<String> = match shed {
        true => HashSet::new(),
        false => to_read.iter().cloned().collect(),
    };
    let mut reads = match reading.is_empty() {
        true => None,
        false => Some(Box::pin(
            store
                .episode_body_stream(scope, to_read, TAIL_READS_AT_ONCE)
                .await?,
        )),
    };
    let mut kept: HashMap<&str, Arc<Vec<String>>> = HashMap::new();
    let (mut taken, mut read, mut unreadable, mut cut) = (0usize, 0usize, 0usize, None);
    for (id, _) in &order {
        if taken >= TAIL_BYTES {
            cut = Some("its text budget");
            break;
        }
        let chunks = match reads.as_mut().filter(|_| reading.contains(*id)) {
            None => match have.remove(id) {
                Some(c) => c,
                // Neither cached nor read (memory is short): not searched this time.
                None => continue,
            },
            Some(stream) => {
                if crate::running::shed("passage_tail") {
                    cut = Some("memory pressure");
                    break;
                }
                // Read in the order asked, so the next body read is this episode's; a read still waiting (retrying)
                // when the time is up is given up with the rest.
                let left = TAIL_WAIT.saturating_sub(started.elapsed());
                let Ok(next) = tokio::time::timeout(left, stream.next()).await else {
                    cut = Some("its time budget");
                    break;
                };
                let Some((got, body)) = next else {
                    break;
                };
                if got != *id {
                    cut = Some("an out-of-order read");
                    break;
                }
                let Some(body) = body else {
                    unreadable += 1;
                    continue;
                };
                read += 1;
                let chunks = Arc::new(chunks_with(
                    &String::from_utf8_lossy(&body),
                    store.chunking(),
                ));
                drop(body);
                TAIL.lock().unwrap().insert(key(id), chunks.clone());
                chunks
            }
        };
        taken += chunks.iter().map(String::len).sum::<usize>();
        kept.insert(id, chunks);
    }
    // Reads still under way stop here, before the turn goes to the next search.
    drop(reads);
    drop(turn);
    let left_out = cut.is_some() || kept.len() + unreadable < total;
    if left_out {
        let why = cut.unwrap_or(match shed {
            true => "memory pressure",
            false => "its episode budget",
        });
        eprintln!(
            "memstore: unindexed tail of {}: searched {} of {total} episodes the reader may see, newest first ({} MB, \
             {read} bodies read in {} ms), the rest left out by {why}",
            scope.namespace(),
            kept.len(),
            taken >> 20,
            started.elapsed().as_millis()
        );
    }
    let passages = rows
        .iter()
        .flat_map(|r| {
            kept.get(r.id.as_str())
                .map(|cs| {
                    cs.iter()
                        .enumerate()
                        .map(|(i, t)| passage(r, i as i32, t.clone()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .collect();
    Ok((passages, left_out))
}

/// The keyword terms a search for `text` matches: its informative words and `extra` ones (other
/// spellings of names it uses).
pub fn query_terms(text: &str, extra: &[String]) -> HashSet<String> {
    std::iter::once(text)
        .chain(extra.iter().map(String::as_str))
        .flat_map(terms)
        .filter(|t| informative(t))
        .collect()
}

/// Passages the principal may see that match `filter`: ranked by keyword and meaning when there
/// is `text` (`extra` adds keyword terms), ordered by `rank` (recency, diversity over source
/// kinds), newest first otherwise. At most `k`, one hit per episode: its best chunk, or its first
/// without text.
#[allow(clippy::too_many_arguments)]
pub async fn search(
    store: &Store,
    scope: &Scope,
    vis: &Vis,
    pin: Option<&search::IndexPin>,
    who: &Principal,
    text: Option<&str>,
    extra: &[String],
    filter: &PassageFilter,
    k: usize,
    rank: search::Rank,
) -> Result<Vec<PassageHit>> {
    let found = search_ranked(store, scope, vis, pin, who, text, extra, filter, k, rank).await?;
    Ok(found.hits)
}

/// What [`search_ranked`] found.
pub struct Found {
    pub hits: Vec<PassageHit>,
    /// Whether any text it searched was ranked by its words alone: the query, or an unindexed text, had no embedding
    /// (not in time, too many at once, or the embedder failed). What says the same in other words may be missing.
    pub by_words: bool,
    /// Whether unindexed texts the reader may see weren't searched at all, for want of time or memory ([`tail`]).
    pub left_out: bool,
}

/// [`search`], and whether every text it searched was ranked by meaning too.
#[allow(clippy::too_many_arguments)]
pub async fn search_ranked(
    store: &Store,
    scope: &Scope,
    vis: &Vis,
    pin: Option<&search::IndexPin>,
    who: &Principal,
    text: Option<&str>,
    extra: &[String],
    filter: &PassageFilter,
    k: usize,
    rank: search::Rank,
) -> Result<Found> {
    let once = || search_once(store, scope, vis, pin, who, text, extra, filter, k, rank);
    match once().await {
        // A handle to a version since dropped is opened again, and the search run once more.
        Err(e) if pin.is_none() && reload_if_missing(store, scope, &e) => once().await,
        r => r,
    }
}

#[allow(clippy::too_many_arguments)]
async fn search_once(
    store: &Store,
    scope: &Scope,
    vis: &Vis,
    pin: Option<&search::IndexPin>,
    who: &Principal,
    text: Option<&str>,
    extra: &[String],
    filter: &PassageFilter,
    k: usize,
    rank: search::Rank,
) -> Result<Found> {
    // Each phase's end, for the slow-search log below, and how busy the process was meanwhile.
    let t0 = std::time::Instant::now();
    let usage = crate::running::Usage::now();
    let mut took: Vec<(std::borrow::Cow<'static, str>, f64)> = vec![];
    macro_rules! mark {
        ($what:expr) => {
            took.push(($what.into(), t0.elapsed().as_secs_f64() * 1000.0))
        };
    }
    let index = index_for(store, scope, pin).await?;
    mark!("index");
    let files = store.episode_files(scope).await?;
    // Index rows are used only for current files the index marks: an update in progress (or interrupted)
    // writes rows before it marks their files, and those files are read directly, in the tail.
    // Files a table rewrite wrote are read from the index before it marks them, as far as the rewrite's record says.
    let (covered, unusable) = index.covered(store, scope, &files).await;
    mark!("record");
    let held = |at: &Place| {
        (files.contains_key(&at.file) && index.held.contains(&at.file)) || covered.has(&at.row)
    };
    // Of a document kept in versions, only the one current by the filter's end shows. Each check is of one
    // place a text occurs: its episode, source, time and subjects, with that text.
    // What the place says (who may read it, the filter, which version is current) is checked before its text: the
    // unindexed tail reads only the bodies of places that pass it.
    let wanted = |p: &Passage| {
        vis.can_see_episode(&p.episode_id, who)
            && filter.matches(p)
            && vis.is_current(&p.episode_id, who, filter.occurred_to)
    };
    let seen =
        |p: &Passage, text: &str| wanted(p) && !vis.holds_forgotten(&p.episode_id, &p.source, text);
    let visible = |p: &Passage| seen(p, &p.text);
    // An index row's place, every check but its text's own: its file current and held, and `wanted`.
    let placed = |at: &Place, p: &Passage| held(at) && wanted(p);
    // An index row's place the reader sees: placed, and no sentence of its text forgotten by its source.
    let shown = |at: &Place, p: &Passage, text: &str| {
        placed(at, p) && !vis.holds_forgotten(&p.episode_id, &p.source, text)
    };
    let reading_tail = Stage::Tail.start();
    let (tail, left_out) = tail(store, scope, &files, &index.held, &covered, &wanted).await?;
    let left_out = left_out || unusable;
    drop(reading_tail);
    mark!("tail");
    let tail_len = tail.len();
    let mut sql = filter.to_sql();
    // A reader who may see few episodes, and few of the scope's: ask the index for those only, rather than
    // ranking everyone's passages, filtering after, and over-fetching until enough survive. A reader who sees
    // most of them is filtered after: thousands of ids in the scan's filter cost more than they prune.
    let episodes: usize = files
        .values()
        .map(|bs| bs.iter().map(RecordBatch::num_rows).sum::<usize>())
        .sum();
    let narrow = vis
        .narrow_episodes(who, MAX_PREFILTER_IDS)
        .filter(|ids| ids.len() * PREFILTER_SHARE <= episodes);
    let narrow_len = narrow.as_ref().map(Vec::len);
    if let Some(ids) = narrow.as_ref().filter(|ids| !ids.is_empty()) {
        let list: Vec<String> = ids.iter().map(|i| lit(i)).collect();
        let only = format!("`episode_id` IN ({})", list.join(", "));
        sql = Some(match sql {
            Some(f) => format!("({f}) AND ({only})"),
            None => only,
        });
    }
    // They may see nothing indexed at all: the index has nothing to give them.
    let mut nothing = narrow.as_ref().is_some_and(Vec::is_empty);
    let text = text.map(str::trim).filter(|t| !t.is_empty());
    // The deduplicated layout's filter is on its occurrences: the texts searched are those of the occurrences it
    // keeps, when they are few enough to list, else every text, filtered after.
    // How the filter reached the index, for the slow-search line: as this many texts, or after ranking.
    let mut filter_keys: Option<String> = None;
    // Of the deduplicated layout, the texts rows the filter's occurrences name, which alone are searched. Only which
    // rows are candidates: each candidate's places are all checked after (`Cand::pick`), the filter among them.
    let mut among: Option<v2::Among> = None;
    // Whether the deduplicated layout's filter is applied after ranking (too many occurrences to list).
    let mut after_ranking = false;
    let rsql = match (
        index.v2,
        &sql,
        index.occurrences.as_ref(),
        index.passages.as_ref(),
    ) {
        (false, _, _, _) => sql.clone(),
        (true, Some(f), Some(o), Some(t)) if !nothing && text.is_some() => {
            use std::sync::atomic::Ordering::Relaxed;
            // Occurrence rows from the manifest; counted when a fragment's deletions don't say how many.
            let rows = match o.manifest().fragments.iter().map(|f| f.num_rows()).sum() {
                Some(n) => n,
                None => o.count_rows(None).await?,
            };
            let share = (PREFILTER_ROWS_SHARE as f64 * rows as f64).min(PREFILTER_MAX_ROWS as f64);
            let cap = (PREFILTER_ROWS as f64).max(share) as usize;
            let cap = crate::settings::fixed("passage_prefilter_rows", cap);
            match v2::keys_where(o, f, cap).await? {
                Some(keys) => {
                    FILTER_PREFILTERED.fetch_add(1, Relaxed);
                    let a = v2::among(t, &keys).await?;
                    filter_keys = Some(format!("{} texts of {} keys", a.rows.len(), keys.len()));
                    nothing |= a.rows.is_empty();
                    among = Some(a);
                }
                None => {
                    FILTER_AFTER.fetch_add(1, Relaxed);
                    after_ranking = true;
                    filter_keys = Some(format!("after ranking (over {cap} occurrences)"));
                    let unlogged = AFTER_UNLOGGED.fetch_add(1, Relaxed) + 1;
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    let last = AFTER_LOGGED_AT.load(Relaxed);
                    if now >= last + 60
                        && AFTER_LOGGED_AT
                            .compare_exchange(last, now, Relaxed, Relaxed)
                            .is_ok()
                    {
                        AFTER_UNLOGGED.fetch_sub(unlogged, Relaxed);
                        eprintln!(
                            "memstore: passage search in {scope}: its filter keeps more than {cap} occurrences, so \
                             it is applied after ranking ({unlogged} such searches since this was last said)"
                        );
                    }
                }
            }
            None
        }
        _ => None,
    };
    mark!("prefilter");

    let Some(text) = text else {
        let mut out: HashMap<(String, i32), Passage> = HashMap::new();
        if index.v2 {
            if let (Some(t), Some(o)) = (index.passages.as_ref(), index.occurrences.as_ref())
                && !nothing
            {
                newest_occurrences(t, o, sql.as_deref(), k, &shown, &mut out).await?;
            }
        } else if let Some(ds) = index.passages.as_ref().filter(|_| !nothing) {
            let mut scan = ds.scan();
            if let Some(f) = &sql {
                scan.filter(f)?;
            }
            scan.limit(Some(MAX_SCAN_ROWS as i64), None)?;
            let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
            for b in &batches {
                for (at, p) in decode(b) {
                    if held(&at) && visible(&p) {
                        out.insert((p.episode_id.clone(), p.chunk), p);
                    }
                }
            }
        }
        for p in tail.into_iter().filter(|p| visible(p)) {
            out.insert((p.episode_id.clone(), p.chunk), p);
        }
        let mut out: Vec<Passage> = out.into_values().collect();
        out.sort_by(|a, b| {
            b.occurred_at
                .cmp(&a.occurred_at)
                .then(a.episode_id.cmp(&b.episode_id))
                .then(a.chunk.cmp(&b.chunk))
        });
        // each episode once, from its start
        out.dedup_by(|a, b| a.episode_id == b.episode_id);
        out.truncate(k);
        let hits = out.into_iter().map(|passage| PassageHit {
            passage,
            score: 0.0,
        });
        return Ok(Found {
            hits: hits.collect(),
            by_words: false,
            left_out,
        });
    };

    let q_terms = query_terms(text, extra);
    let mut fts: Vec<String> = q_terms.iter().cloned().collect();
    fts.sort_unstable();
    // Of a longer query, the keyword list searches the 256 terms
    // the fewest passages hold ([`search::fewest`]), as a fact search does its 64: on a busy production pod, where
    // agents searched with prompts of 900 words and more, passage lists took 1.4 s at the median and up to
    // 11 s, and a 400-word query's took half as long at 256 terms. Fewer cost relevance: at 64, whole prompts
    // of about 250 words found a relevant episode for 13 of 369 judged queries instead of 18. No budget of the
    // rows reached, as a fact search has: a passage list costs little a row (a trimmed prompt's words, in 4
    // times a production deployment's passages, 20 ms), and one changed which passages it found more than it saved.
    const MAX_TERMS: usize = 256;
    let passages = index.passages.as_ref();
    let keep = search::fewest(passages, &["text"], &fts, MAX_TERMS, f64::INFINITY).await;
    let searched = keep.as_ref().map_or(fts.len(), HashSet::len);
    fts.retain(|t| keep.as_ref().is_none_or(|k| k.contains(t)));
    let fts = fts.join(" ");
    // The unindexed tail the reader sees, embedded with the query rather than after the index lists: the tail cache
    // usually holds it (`warm`), and when it doesn't it costs the query's embedding wait at most.
    let tail: Vec<Passage> = tail.into_iter().filter(|p| visible(p)).collect();
    let tail_embedded = async {
        match tail.len() {
            0 => None,
            n if n > search::TAIL_EMBED_MAX => None,
            _ => {
                let texts: Vec<String> = tail.iter().map(|p| p.text.clone()).collect();
                search::embed_tail_for_search(store, scope, &texts).await
            }
        }
    };
    let mut fetch = k * search::FETCH_MULTIPLE;
    // A caller that knows its filter keeps few of the best ranked rows starts there (`after_ranking_fetch`), where
    // the filter is applied after ranking: the rounds it would widen through first find almost nothing.
    if after_ranking && let Some(first) = filter.after_ranking_fetch {
        fetch = first.max(fetch).min(search::MAX_FETCH);
    }
    let ds = index.passages.as_ref().filter(|_| !nothing);
    // What reading the rows needs besides them ([`Asked`]): ranking and access take their keys and occurrences alone;
    // the texts of the hits returned are read once those are known.
    let occurrence_filter = filter.to_sql();
    let forgotten = |p: &Passage| vis.may_hold_forgotten(&p.episode_id, &p.source);
    let asked = Asked {
        occurrences: occurrence_filter.as_deref(),
        text_decides: &forgotten,
    };
    // The first round's lists and their rows (into the row cache, where the round takes them from), each read as
    // soon as it can be: the keyword one while the query is embedded, the vector one when the embedding is in.
    // On a production deployment the embedding took 0.3-1 s of a search.
    let sql = rsql;
    // What the index searches: the texts `among` names, else the rows `sql` keeps, else all.
    let restrict = |scan: &mut lance::dataset::scanner::Scanner| -> Result<()> {
        if let Some(a) = &among {
            scan.with_row_addr_prefilter(a.mask.clone()).prefilter(true);
        } else if let Some(f) = &sql {
            scan.filter(f)?.prefilter(true);
        }
        Ok(())
    };
    let flat = async |ds: &Dataset, q: &Float32Array, fetch: usize| {
        let among = among.as_ref().map(|a| &a.rows);
        search::rows::nearest_flat_among(ds, "vec", q, fetch, sql.as_deref(), among).await
    };
    let index_ref = &index;
    // What the vector lists' reranks did since the last round's line (`search::rerank`).
    let reranked = std::sync::Mutex::new(search::rerank::Reranked::default());
    let reranked = &reranked;
    let first_list = async |q: Option<&Float32Array>| {
        let Some(ds) = ds.filter(|_| q.is_some() || !fts.is_empty()) else {
            return anyhow::Ok(None);
        };
        let q_t = std::time::Instant::now();
        let timer = list_stage(q.is_some()).start();
        let ids = match q {
            Some(q) => match flat(ds, q, fetch).await? {
                Some(ids) => ids,
                None => {
                    let mut scan = ds.scan();
                    restrict(&mut scan)?;
                    search::probe(scan.nearest("vec", q, search::rerank::fetch(fetch))?);
                    let mut ids = search::rows::ids(scan).await?;
                    let r = search::rerank::exact(ds, "vec", q, &mut ids, Some(fetch)).await;
                    reranked.lock().unwrap().add(r);
                    ids
                }
            },
            None => {
                let mut scan = ds.scan();
                restrict(&mut scan)?;
                scan.full_text_search(
                    FullTextSearchQuery::new(fts.clone()).limit(Some(fetch as i64)),
                )?;
                search::rows::ids(scan).await?
            }
        };
        drop(timer);
        let ms = q_t.elapsed().as_millis();
        let wanted: Vec<u64> = ids.iter().map(|(id, _)| *id).collect();
        let rows_t = std::time::Instant::now();
        let (rows, taken) = candidates(index_ref, ds, &wanted, &placed, asked).await?;
        anyhow::Ok(Some((ids, ms, rows, taken, rows_t.elapsed().as_millis())))
    };
    let embedded_at = std::sync::Mutex::new(None);
    let first_vector = async {
        // None without an embedder (the local model not fetched, and offline): the keyword list alone.
        let embedding = Stage::Embed.start();
        search::hot::searched(scope);
        let q_vec = search::embed_query(text).await.map(Float32Array::from);
        drop(embedding);
        *embedded_at.lock().unwrap() = Some(t0.elapsed().as_secs_f64() * 1000.0);
        let first = match q_vec.as_ref() {
            Some(q) => first_list(Some(q)).await?,
            None => None,
        };
        anyhow::Ok((q_vec, first))
    };
    let (first_vector, tail_embedded, first_keyword) =
        tokio::join!(first_vector, tail_embedded, first_list(None));
    let (q_vec, first_vector) = first_vector?;
    let (mut first_keyword, mut first_vector) = (first_keyword?, first_vector);
    // What each row id of the ranked part stands for, as read so far.
    let mut known: HashMap<u64, Cand> = HashMap::new();
    // Rows taken from the index (not in memory) for the round under way: keys, texts and occurrences.
    let mut taken = Taken::default();
    for first in [&mut first_keyword, &mut first_vector] {
        if let Some((_, _, rows, t, _)) = first.as_mut() {
            known.extend(std::mem::take(rows));
            taken.add(*t);
        }
    }
    if let Some(at) = embedded_at.into_inner().unwrap() {
        took.push(("embed".into(), at));
    }
    mark!("first lists");
    // (bm25, distance) per (episode, chunk), and the passage.
    let mut hits: HashMap<(String, i32), Ranked> = HashMap::new();
    // The texts row of each hit whose text wasn't read ([`Cand::Placed`]).
    let mut unread_texts: HashMap<(String, i32), u64> = HashMap::new();
    // Per round, for the slow search's line: how many it asked for, each query's own time and row count,
    // the rows' fetch, and how many of those rows the caller may see.
    let mut rounds: Vec<String> = vec![];
    // The share of the first round's list rows the reader may see.
    let mut first_share = 1.0;
    if let Some(ds) = ds {
        loop {
            let round_t = std::time::Instant::now();
            let mut saturated = false;
            // The keyword and the vector query run at once; their rows are taken in this order after.
            let mut queries = vec![];
            for by_vector in [false, true] {
                if (!by_vector && fts.is_empty()) || (by_vector && q_vec.is_none()) {
                    continue;
                }
                let mut scan = ds.scan();
                restrict(&mut scan)?;
                if let Some(q) = q_vec.as_ref().filter(|_| by_vector) {
                    search::probe(scan.nearest("vec", q, search::rerank::fetch(fetch))?);
                } else {
                    scan.full_text_search(
                        FullTextSearchQuery::new(fts.clone()).limit(Some(fetch as i64)),
                    )?;
                }
                // Row ids only: the rows come from the row cache (see `search::rows`).
                let (q_vec, flat) = (q_vec.as_ref(), &flat);
                // The first round's lists were read already, beside the query's embedding.
                let read = if by_vector {
                    first_vector.take()
                } else {
                    first_keyword.take()
                };
                queries.push(async move {
                    // A first list's rows were read with it: how long that took is said beside it.
                    if let Some((ids, ms, _, _, rows_ms)) = read {
                        return anyhow::Ok((by_vector, ids, ms, Some(rows_ms)));
                    }
                    let q_t = std::time::Instant::now();
                    let _t = list_stage(by_vector).start();
                    // Without a vector index, the embeddings held in memory are searched.
                    let flat = match q_vec.filter(|_| by_vector) {
                        Some(q) => flat(ds, q, fetch).await?,
                        None => None,
                    };
                    let ids = match (flat, q_vec.filter(|_| by_vector)) {
                        (Some(ids), _) => ids,
                        (None, Some(q)) => {
                            let mut ids = search::rows::ids(scan).await?;
                            let r =
                                search::rerank::exact(ds, "vec", q, &mut ids, Some(fetch)).await;
                            reranked.lock().unwrap().add(r);
                            ids
                        }
                        (None, None) => search::rows::ids(scan).await?,
                    };
                    anyhow::Ok((by_vector, ids, q_t.elapsed().as_millis(), None))
                });
            }
            let lists = futures::future::try_join_all(queries).await?;
            let queried = round_t.elapsed().as_millis();
            let mut round = format!("fetch {fetch}:");
            for (by_vector, l, ms, rows_ms) in &lists {
                let what = if *by_vector { "vector" } else { "keyword" };
                round.push_str(&format!(" {what} {ms} ms {} rows,", l.len()));
                if let Some(r) = rows_ms {
                    round.push_str(&format!(" their rows read in {r} ms,"));
                }
            }
            let r = std::mem::take(&mut *reranked.lock().unwrap());
            if r.local + r.estimated > 0 {
                round.push_str(&format!("{r},"));
            }
            let lists: Vec<_> = lists.into_iter().map(|(v, l, _, _)| (v, l)).collect();
            let ids: Vec<u64> = lists
                .iter()
                .flat_map(|(_, l)| l.iter().map(|(id, _)| *id))
                .collect();
            let unread: Vec<u64> = ids
                .iter()
                .copied()
                .filter(|id| !known.contains_key(id))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let (rows, t) = candidates(&index, ds, &unread, &placed, asked).await?;
            known.extend(rows);
            taken.add(t);
            let fetched = round_t.elapsed().as_millis() - queried;
            let mut seen = 0;
            for (by_vector, list) in lists {
                saturated |= list.len() >= fetch;
                for (id, x) in list {
                    // The place of its text the reader sees, the newest of them.
                    let Some(p) = known.get(&id).and_then(|c| c.pick(&shown)) else {
                        continue;
                    };
                    let p = &p;
                    if matches!(known.get(&id), Some(Cand::Placed(_) | Cand::Bare(_))) {
                        unread_texts.insert((p.episode_id.clone(), p.chunk), id);
                    }
                    seen += 1;
                    let x = x.unwrap_or(0.0);
                    let e = hits.entry((p.episode_id.clone(), p.chunk)).or_insert((
                        p.clone(),
                        None,
                        None,
                    ));
                    if by_vector {
                        e.2 = Some(e.2.map_or(x, |d: f32| d.min(x)));
                    } else {
                        e.1 = Some(e.1.map_or(x, |s: f32| s.max(x)));
                    }
                }
            }
            rounds.push(format!(
                "{round} rows fetched in {fetched} ms ({taken} taken), {seen} of {} visible",
                ids.len()
            ));
            taken = Taken::default();
            mark!("scan");
            if rounds.len() == 1 {
                first_share = seen as f64 / ids.len().max(1) as f64;
            }
            let episodes = hits.keys().map(|(e, _)| e).collect::<HashSet<_>>().len();
            if episodes >= k || !saturated || fetch >= search::MAX_FETCH {
                break;
            }
            let next = (fetch * 4).min(search::MAX_FETCH);
            // A search whose filter is applied after ranking, and under 1% of whose first round's rows the reader
            // could see, isn't widened to a round of more than 10,000
            // rows: on a production deployment, a round of tens of
            // thousands of rows for such a search took 8-28 s and still found few. Only there: a reader who sees few
            // of an unfiltered index's rows still gets every round, as before.
            let lists_n = if q_vec.is_some() && !fts.is_empty() {
                2
            } else {
                1
            };
            let rows = (next * lists_n).saturating_sub(known.len());
            if after_ranking && first_share < WIDEN_MIN_SHARE as f64 && rows > WIDEN_MAX_ROWS {
                rounds.push(format!(
                    "not widened to fetch {next} (about {rows} new rows; {:.2}% of the first round visible)",
                    first_share * 100.0
                ));
                eprintln!(
                    "memstore: passage search in {scope}: not widened to {next} rows a list, {:.2}% of the first \
                     round being visible to its reader ({episodes} of {k} episodes found)",
                    first_share * 100.0
                );
                break;
            }
            fetch = next;
        }
    }

    // A name written as code (`append_ledger_rows`) is several ordinary words to the index, so what says it whole can
    // rank far below what uses the words apart, or not be among the rounds' rows at all. The texts that hold every
    // word of it are asked for apart, and those that say it as it is written are kept ([`says`]). A name of several
    // words (`Pricing Path Clarity Test`) is the same: short texts that repeat one of them rank above it.
    let code = code_names(text);
    let proper = proper_names(text, EXACT_NAMES - code.len());
    let names: Vec<&String> = code.iter().chain(&proper).collect();
    let mut exact = Exact::default();
    for (n, name) in names.iter().enumerate() {
        let Some(ds) = ds else { break };
        let words = search::stems(name);
        if words.is_empty() {
            continue;
        }
        let every = MatchQuery::new(name.to_string())
            .with_column(Some("text".into()))
            .with_operator(Operator::And);
        let mut scan = ds.scan();
        restrict(&mut scan)?;
        scan.full_text_search(
            FullTextSearchQuery::new_query(every.into()).limit(Some(EXACT_FETCH as i64)),
        )?;
        let found = search::rows::ids(scan).await?;
        let ids: Vec<u64> = found.iter().map(|(id, _)| *id).collect();
        let (rows, _) = candidates(&index, ds, &ids, &placed, asked).await?;
        // Only of rows the reader may see are the texts read.
        let kept: Vec<(u64, Option<f32>, Passage)> = found
            .into_iter()
            .filter_map(|(id, x)| Some((id, x, rows.get(&id)?.pick(&shown)?)))
            .collect();
        let ids: Vec<u64> = kept.iter().map(|(id, _, _)| *id).collect();
        let texts: Vec<bool> = if index.v2 {
            let (t, _) = v2::text_rows_counted(ds, &ids).await?;
            t.iter().map(|t| says(&t.1, name)).collect()
        } else {
            let (t, _) = texts_counted(ds, &ids).await?;
            t.iter().map(|t| says(t, name)).collect()
        };
        let mut said: HashSet<String> = HashSet::new();
        for ((id, x, p), _) in kept.into_iter().zip(texts).filter(|(_, says)| *says) {
            if said.insert(p.episode_id.clone()) {
                *exact
                    .of(n < code.len())
                    .entry(p.episode_id.clone())
                    .or_default() += 1;
            }
            let place = (p.episode_id.clone(), p.chunk);
            if matches!(rows.get(&id), Some(Cand::Placed(_) | Cand::Bare(_))) {
                unread_texts.insert(place.clone(), id);
            }
            hits.entry(place).or_insert((p, x, None));
        }
    }
    if !names.is_empty() {
        mark!("exact names");
    }

    // The unindexed tail: matched by its share of the query's terms, and by meaning when small.
    let tail_vecs = match &q_vec {
        Some(q) => tail_embedded.map(|v| (v, q)),
        None => None,
    };
    // Unindexed texts without an embedding, though the rest have one: ranked by their words alone.
    let words_only = q_vec.is_some() && tail_vecs.is_none() && !tail.is_empty();
    let by_words = q_vec.is_none() || words_only;
    // Matched as the index would match it: stemmed, stop words out.
    let q_stems = search::stems(&q_terms.iter().cloned().collect::<Vec<_>>().join(" "));
    let matched = |t: &str| tail_stems(t).intersection(&q_stems).count();
    let top = hits.values().filter_map(|h| h.1).fold(1.0_f32, f32::max);
    let n_terms = q_stems.len().max(1) as f32;
    for (i, p) in tail.into_iter().enumerate() {
        let m = matched(&p.text);
        for (is_code, names) in [(true, &code), (false, &proper)] {
            let n = names.iter().filter(|n| says(&p.text, n)).count();
            if n > 0 {
                let e = exact.of(is_code).entry(p.episode_id.clone()).or_default();
                *e = n.max(*e);
            }
        }
        let d = tail_vecs.as_ref().map(|(v, q)| {
            v[i].iter()
                .zip(q.values().iter())
                .map(|(a, b)| (a - b) * (a - b))
                .sum::<f32>()
        });
        if m == 0 && d.is_none() {
            continue;
        }
        let bm25 = (m > 0).then(|| top * m as f32 / n_terms);
        hits.entry((p.episode_id.clone(), p.chunk))
            .or_insert((p, bm25, d));
    }

    mark!("tail ranked");
    let mut chunks = keyword_chunks(hits.values());
    let mut out = fuse(hits.into_values().collect(), k, rank, &exact);
    mark!("fused");
    // The chunks each hit may show ([`SHOWN_FROM`]), its own first; the one shown is chosen once their texts are read.
    let mut rows: Vec<(usize, Passage)> = vec![];
    for (i, h) in out.iter().enumerate() {
        rows.push((i, h.passage.clone()));
        let others = chunks.remove(&h.passage.episode_id).unwrap_or_default();
        rows.extend(
            others
                .into_iter()
                .filter(|p| p.chunk != h.passage.chunk)
                .map(|p| (i, p)),
        );
    }
    if let Some(ds) = ds {
        let (at, ids): (Vec<usize>, Vec<u64>) = rows
            .iter()
            .enumerate()
            .filter_map(|(i, (_, p))| {
                let place = (p.episode_id.clone(), p.chunk);
                unread_texts.get(&place).map(|id| (i, *id))
            })
            .unzip();
        if !ids.is_empty() {
            let timer = Stage::RowReads.start();
            let (texts, n): (Vec<String>, usize) = if index.v2 {
                let (t, n) = v2::text_rows_counted(ds, &ids).await?;
                (t.iter().map(|t| t.1.clone()).collect(), n)
            } else {
                let (t, n) = texts_counted(ds, &ids).await?;
                (t.iter().map(|t| t.as_ref().clone()).collect(), n)
            };
            drop(timer);
            SEARCH_ROWS_READ
                .with_label_values(&["texts"])
                .inc_by(n as u64);
            for (i, t) in at.into_iter().zip(texts) {
                rows[i].1.text = t;
            }
            mark!(format!("{n} texts of {} hits", ids.len()));
        }
    }
    show_most_asked(&mut out, rows, text);
    if t0.elapsed().as_millis() >= SLOW_SEARCH_MS {
        let phases: Vec<String> = took.iter().map(|(w, ms)| format!("{w} {ms:.0}")).collect();
        eprintln!(
            "slow passage search in {scope}: {} ms (ms since start: {}; {} tail passages, prefilter {:?} ids; \
             filter {}; {searched} of {} keyword terms searched; rounds: {}; {})",
            t0.elapsed().as_millis(),
            phases.join(", "),
            tail_len,
            narrow_len,
            filter_keys.as_deref().unwrap_or("in the index"),
            q_terms.len(),
            rounds.join(" | "),
            usage.since(t0.elapsed().as_millis() as u64),
        );
    }
    Ok(Found {
        hits: out,
        by_words,
        left_out,
    })
}

/// The stage a ranked list is timed as.
fn list_stage(by_vector: bool) -> Stage {
    match by_vector {
        true => Stage::Vector,
        false => Stage::Keyword,
    }
}

/// Names a query is searched for as they are written, at most: those written as code first.
const EXACT_NAMES: usize = 3;

/// Informative words a query has beside its names of several words, from which those names aren't looked for whole.
const OWN_WORDS: usize = 4;

/// Texts read for each: the best ranked of those that hold every word of it.
const EXACT_FETCH: usize = 300;

/// The words of `query` written as code is, each once, at most [`EXACT_NAMES`]: joined by `_` or `::`
/// (`append_ledger_rows`, `Vis::open`), a flag (`--key-file`), or lower case with a capital inside (`sessionStore`, not
/// `GitHub`). A work id ([`is_work_id`]) is one too. Lower case.
fn code_names(query: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for w in query.split_whitespace().filter(|w| !w.contains("://")) {
        let flag = w
            .trim_start_matches(|c: char| !c.is_alphanumeric() && c != '-')
            .starts_with("--");
        let name = w.trim_matches(|c: char| !c.is_alphanumeric());
        let id = is_work_id(name);
        let plain = |c: char| c.is_alphanumeric() || "_-:".contains(c) || id;
        let camel = name.starts_with(char::is_lowercase) && name.contains(char::is_uppercase);
        let code = flag || name.contains('_') || name.contains("::") || camel;
        let name = name.to_lowercase();
        if (code || id) && name.len() >= 4 && name.chars().all(plain) && !out.contains(&name) {
            out.push(name);
        }
    }
    out.truncate(EXACT_NAMES);
    out
}

/// Whether `w` is written as an id people give a piece of work: capitals and digits joined by hyphens, ending in a part
/// with a digit (`MERC-223`, `LS-2025-8841`), a repository's numbered item (`owner/repo#318`), or a file's name
/// (`usage-by-team.csv`). An id a source of its own holds is found by it (a ticket's, a pull request's); this is one
/// that a message only mentions.
fn is_work_id(w: &str) -> bool {
    let digit = |s: &str| s.contains(|c: char| c.is_ascii_digit());
    let ticket = w.starts_with(|c: char| c.is_ascii_uppercase())
        && w.rsplit_once('-').is_some_and(|(_, last)| digit(last))
        && !w.contains(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-'));
    let item = w.split_once('#').is_some_and(|(repo, n)| {
        repo.contains('/') && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
    });
    let file = w.rsplit_once('.').is_some_and(|(stem, ending)| {
        stem.contains(['-', '_'])
            && (2..=5).contains(&ending.len())
            && ending.bytes().all(|b| b.is_ascii_lowercase())
    });
    ticket || item || file
}

/// The names of two or more words in `query`, at most `most`: capitalised words in a row (`Anna Martinez`, `Pricing Path
/// Clarity Test`), with nothing between them but a space, and without the question's own first words (`Has Anna
/// Martinez …`). Lower case.
fn proper_names(query: &str, most: usize) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut run: Vec<&str> = vec![];
    for w in query.split_whitespace().chain([""]) {
        let bare = w.trim_matches(|c: char| !c.is_alphanumeric());
        let word = bare
            .strip_suffix("'s")
            .or(bare.strip_suffix("’s"))
            .unwrap_or(bare);
        let capital = word.starts_with(char::is_uppercase) && !w.contains("://");
        // What stands before a word (an opening bracket) ends the run before it, what stands after it the run with it.
        if !capital || !w.starts_with(char::is_alphanumeric) {
            name_of(&mut run, &mut out);
        }
        if capital {
            run.push(word);
            if !w.ends_with(word) {
                name_of(&mut run, &mut out);
            }
        }
    }
    // A query that says enough besides is a request (`Text Jamie how to file the January receipt …`): what it is about
    // is in its other words, and its capitals are as often how it starts as a name.
    let mut others = search::terms(&query.to_lowercase());
    others.retain(|t| search::informative(t) && !out.iter().any(|n| n.contains(t.as_str())));
    if others.len() >= OWN_WORDS {
        return vec![];
    }
    out.truncate(most);
    out
}

/// Takes the words gathered in `run` as a name, where they are one, and empties it.
fn name_of(run: &mut Vec<&str>, out: &mut Vec<String>) {
    let ask = run
        .iter()
        .take_while(|w| search::stems(w).is_empty())
        .count();
    let name = run[ask..].join(" ").to_lowercase();
    if run.len() - ask >= 2 && !out.contains(&name) {
        out.push(name);
    }
    run.clear();
}

/// The episodes that say a name the query holds, each with how many of them it says.
#[derive(Default)]
struct Exact {
    /// Names written as code ([`code_names`]).
    code: HashMap<String, usize>,
    /// Names of several words ([`proper_names`]).
    proper: HashMap<String, usize>,
}

impl Exact {
    fn of(&mut self, code: bool) -> &mut HashMap<String, usize> {
        match code {
            true => &mut self.code,
            false => &mut self.proper,
        }
    }
}

/// Whether `text` says `name` (lower case) as it is written, whatever its case, and not as part of a longer one.
fn says(text: &str, name: &str) -> bool {
    let text = text.to_lowercase();
    let part = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name).any(|(i, _)| {
        !text[..i].chars().next_back().is_some_and(part)
            && !text[i + name.len()..].chars().next().is_some_and(part)
    })
}

/// What a row of the part searched by keyword and vector stands for: a passage of the first layout (its data
/// file and the passage), or a text of the deduplicated one with every place it occurs, newest first.
enum Cand {
    One(Arc<(Place, Passage)>, Arc<String>),
    /// A passage of the first layout, its text not read: its source's sayer forgot nothing, or another check hides it.
    Bare(Arc<(Place, Passage)>),
    Many(Arc<(String, String)>, Arc<Vec<Arc<v2::Occ>>>),
    /// A text of the deduplicated layout with every place it occurs, its text not read: no
    /// place of the reader's is of a source whose text could keep it from them ([`Asked::text_decides`]).
    Placed(Arc<Vec<Arc<v2::Occ>>>),
    /// A text of the deduplicated layout none of whose places passes this search's checks short of the text
    /// (`placed`): it can't be shown, so its text was never read.
    Hidden,
}

impl Cand {
    /// The passage to show for it: the newest place it occurs that `shown` (data file, passage, text) keeps, with
    /// its text. Each place is checked alone; none stands in for another.
    fn pick(&self, shown: &impl Fn(&Place, &Passage, &str) -> bool) -> Option<Passage> {
        match self {
            Cand::One(r, text) => shown(&r.0, &r.1, text).then(|| Passage {
                text: text.as_ref().clone(),
                ..r.1.clone()
            }),
            // As below: its text decides nothing here.
            Cand::Bare(r) => shown(&r.0, &r.1, "").then(|| r.1.clone()),
            Cand::Many(t, occs) => occs
                .iter()
                .find(|o| shown(&o.at, &o.passage, &t.1))
                .map(|o| Passage {
                    text: t.1.clone(),
                    ..o.passage.clone()
                }),
            // Its text decides nothing here, so the empty one stands for it; the hits returned are given theirs.
            Cand::Placed(occs) => occs
                .iter()
                .find(|o| shown(&o.at, &o.passage, ""))
                .map(|o| o.passage.clone()),
            Cand::Hidden => None,
        }
    }
}

/// What a search asks [`candidates`] for.
#[derive(Clone, Copy)]
struct Asked<'a> {
    /// The occurrences worth reading, as a filter of theirs: every one the search may show passes it.
    occurrences: Option<&'a str>,
    /// Whether a place's text may keep it from the reader (its source's sayer forgot something).
    text_decides: &'a (dyn Fn(&Passage) -> bool + Sync),
}

/// Rows a search took from the index rather than from memory: texts, and occurrences (or the first layout's
/// rows without their text).
#[derive(Clone, Copy, Default)]
struct Taken {
    /// Texts' keys alone (of the deduplicated layout: read before deciding which texts to read).
    keys: usize,
    texts: usize,
    occurrences: usize,
    /// How long each read took, in ms (summed over the reads of a round: its first lists' run at once).
    keys_ms: u128,
    texts_ms: u128,
    occurrences_ms: u128,
}

impl Taken {
    fn add(&mut self, o: Taken) {
        self.keys += o.keys;
        self.texts += o.texts;
        self.occurrences += o.occurrences;
        self.keys_ms += o.keys_ms;
        self.texts_ms += o.texts_ms;
        self.occurrences_ms += o.occurrences_ms;
    }
}

impl std::fmt::Display for Taken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} keys in {} ms, {} texts in {} ms, {} occurrences in {} ms",
            self.keys,
            self.keys_ms,
            self.texts,
            self.texts_ms,
            self.occurrences,
            self.occurrences_ms
        )
    }
}

/// What the rows `ids` of `ds` (the index's part searched by keyword and vector) stand for, and the rows taken
/// from the index to know.
///
/// Of the deduplicated layout, `keep` (a place's data file and passage) is every check of a place but
/// its text's own: a text none of whose places it keeps is [`Cand::Hidden`], its text not read. Either way only
/// [`Cand::pick`] shows a row.
async fn candidates(
    index: &OpenIndex,
    ds: &Dataset,
    ids: &[u64],
    keep: &impl Fn(&Place, &Passage) -> bool,
    asked: Asked<'_>,
) -> Result<(HashMap<u64, Cand>, Taken)> {
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let _t = Stage::RowReads.start();
    let (rows, taken) = candidates_read(index, ds, ids, keep, asked).await?;
    for (part, n) in [
        ("keys", taken.keys),
        ("texts", taken.texts),
        ("occurrences", taken.occurrences),
    ] {
        SEARCH_ROWS_READ.with_label_values(&[part]).inc_by(n as u64);
    }
    Ok((rows, taken))
}

async fn candidates_read(
    index: &OpenIndex,
    ds: &Dataset,
    ids: &[u64],
    keep: &impl Fn(&Place, &Passage) -> bool,
    asked: Asked<'_>,
) -> Result<(HashMap<u64, Cand>, Taken)> {
    if !index.v2 {
        // Every column but the text, and the text only of a row that passes every other check and is of a source whose
        // text may still keep it from the reader. The hits returned are given theirs later.
        let at = std::time::Instant::now();
        let (rows, n_rows) = ROWS
            .get_counted(ds, ids, COLUMNS, |b| Ok(decode(b)))
            .await?;
        let rows_ms = at.elapsed().as_millis();
        let judged: Vec<u64> = ids
            .iter()
            .zip(&rows)
            .filter(|(_, r)| keep(&r.0, &r.1) && (asked.text_decides)(&r.1))
            .map(|(id, _)| *id)
            .collect();
        let at = std::time::Instant::now();
        let (texts, n_texts) = texts_counted(ds, &judged).await?;
        let taken = Taken {
            occurrences: n_rows,
            occurrences_ms: rows_ms,
            texts: n_texts,
            texts_ms: at.elapsed().as_millis(),
            ..Default::default()
        };
        let texts: HashMap<u64, Arc<String>> = judged.into_iter().zip(texts).collect();
        return Ok((
            ids.iter()
                .zip(rows)
                .map(|(id, r)| match texts.get(id).cloned() {
                    Some(text) => (*id, Cand::One(r, text)),
                    None => (*id, Cand::Bare(r)),
                })
                .collect(),
            taken,
        ));
    }
    // Texts in memory already are used as they are. Of the rest the keys are read, then every place each occurs, which
    // is all ranking and access need: a text is read here only when one of its places passes `keep` and is of a source
    // whose text decides whether it shows ([`Asked::text_decides`]). The hits returned are given theirs later.
    let in_memory = v2::texts_in_memory(ds, ids);
    let unread: Vec<u64> = ids
        .iter()
        .copied()
        .filter(|id| !in_memory.contains_key(id))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut by_id: HashMap<u64, Arc<(String, String)>> = in_memory;
    // The keys of the rows whose text is left for the hits returned.
    let mut unread_places: HashMap<u64, String> = HashMap::new();
    let occurrences = async |keys: Vec<String>| match &index.occurrences {
        Some(o) => v2::occurrences_of(o, &keys, asked.occurrences).await,
        None => Ok((HashMap::new(), 0)),
    };
    let distinct = |keys: Vec<String>| -> Vec<String> {
        keys.into_iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    };
    let at = std::time::Instant::now();
    let unread_keys = v2::keys_of_rows(ds, &unread).await?;
    let keys_ms = at.elapsed().as_millis();
    let keys = by_id
        .values()
        .map(|t| t.0.clone())
        .chain(unread_keys.iter().cloned())
        .collect();
    let at = std::time::Instant::now();
    let (occs, n_occs) = occurrences(distinct(keys)).await?;
    let occurrences_ms = at.elapsed().as_millis();
    let any = |key: &str, ok: &dyn Fn(&v2::Occ) -> bool| {
        occs.get(key).is_some_and(|v| v.iter().any(|o| ok(o)))
    };
    let mut read: Vec<u64> = vec![];
    for (id, key) in unread.iter().zip(unread_keys) {
        if any(&key, &|o| {
            keep(&o.at, &o.passage) && (asked.text_decides)(&o.passage)
        }) {
            read.push(*id);
        } else if any(&key, &|o| keep(&o.at, &o.passage)) {
            unread_places.insert(*id, key);
        }
    }
    let at = std::time::Instant::now();
    let (texts, n_texts) = v2::text_rows_counted(ds, &read).await?;
    by_id.extend(read.into_iter().zip(texts));
    let taken = Taken {
        keys: unread.len(),
        texts: n_texts,
        occurrences: n_occs,
        keys_ms,
        texts_ms: at.elapsed().as_millis(),
        occurrences_ms,
    };
    let occs: HashMap<String, Arc<Vec<Arc<v2::Occ>>>> =
        occs.into_iter().map(|(k, v)| (k, Arc::new(v))).collect();
    Ok((
        ids.iter()
            .map(|id| {
                // Hidden: only a row none of whose places passes `keep`.
                let cand = match (by_id.get(id), unread_places.get(id)) {
                    (Some(t), _) => {
                        Cand::Many(t.clone(), occs.get(&t.0).cloned().unwrap_or_default())
                    }
                    (None, Some(key)) => Cand::Placed(occs.get(key).cloned().unwrap_or_default()),
                    (None, None) => Cand::Hidden,
                };
                (*id, cand)
            })
            .collect(),
        taken,
    ))
}

/// A search without text of the deduplicated layout: the occurrences `sql` keeps (at most [`MAX_SCAN_ROWS`]) that
/// `shown` keeps, newest first, the first of each episode, until `k` episodes; into `out` by (episode, chunk).
async fn newest_occurrences(
    texts: &Dataset,
    occ: &Dataset,
    sql: Option<&str>,
    k: usize,
    shown: &impl Fn(&Place, &Passage, &str) -> bool,
    out: &mut HashMap<(String, i32), Passage>,
) -> Result<()> {
    let mut scan = occ.scan();
    if let Some(f) = sql {
        scan.filter(f)?;
    }
    scan.project(v2::OCC_COLUMNS)?
        .limit(Some(MAX_SCAN_ROWS as i64), None)?;
    let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
    // Every check but the text's own (a forgotten sentence of its source), which needs the text.
    let mut rows: Vec<v2::Occ> = batches
        .iter()
        .flat_map(v2::decode_occ)
        .filter(|o| shown(&o.at, &o.passage, ""))
        .collect();
    rows.sort_by(|a, b| {
        b.passage
            .occurred_at
            .cmp(&a.passage.occurred_at)
            .then(a.passage.episode_id.cmp(&b.passage.episode_id))
            .then(a.passage.chunk.cmp(&b.passage.chunk))
    });
    let mut settled: HashSet<String> = HashSet::new();
    for window in rows.chunks(256) {
        if settled.len() >= k {
            break;
        }
        let keys: Vec<String> = window
            .iter()
            .filter(|o| !settled.contains(&o.passage.episode_id))
            .map(|o| o.key.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let text = v2::texts_of(texts, &keys).await?;
        for o in window {
            if settled.contains(&o.passage.episode_id) {
                continue;
            }
            let Some(t) = text.get(&o.key) else {
                continue;
            };
            if shown(&o.at, &o.passage, t) {
                settled.insert(o.passage.episode_id.clone());
                out.insert(
                    (o.passage.episode_id.clone(), o.passage.chunk),
                    Passage {
                        text: t.clone(),
                        ..o.passage.clone()
                    },
                );
            }
        }
    }
    Ok(())
}

/// Reciprocal-rank fusion of the keyword and vector rankings, as for facts, over episodes: each
/// ranks by its best chunk in each, so one long episode can't fill a ranking with its chunks.
/// Each episode shows its best keyword chunk, else its nearest, and of chunks that score the same
/// its first; what a search then shows may be another of its best few ([`show_most_asked`]).
/// Both rankings are of the scores scaled by the episode's recency (`rank.as_of`).
/// Ties go to the stronger keyword match, then the nearer. With `rank.diverse`, the page is then
/// picked greedily with each source kind already on it counting [`search::DIVERSITY_DECAY`] less
/// per hit it has. At most `k`.
/// The episodes that say a name the query writes as code (`exact`, by how many of them) are ranked a third time, among
/// themselves, and that ranking counts as much as the other two together: what best fits the query and says the name
/// comes before anything that doesn't say it.
/// The episodes that say a name of several words come first too, but in the scores the page had without it: most of
/// what is about a person says only their first name, so one text with the full name says nothing about where the
/// answers end, which the scores are read for.
fn fuse(mut chunks: Vec<Ranked>, k: usize, rank: search::Rank, exact: &Exact) -> Vec<PassageHit> {
    // In chunk order, so the same search shows the same chunk every time (they come from a map).
    chunks.sort_by(|a, b| {
        a.0.episode_id
            .cmp(&b.0.episode_id)
            .then(a.0.chunk.cmp(&b.0.chunk))
    });
    // per episode: the chunk to show, its best keyword score and its nearest distance
    let mut eps: HashMap<String, (Passage, Option<f32>, Option<f32>)> = HashMap::new();
    for (p, bm25, d) in chunks {
        let e = eps
            .entry(p.episode_id.clone())
            .or_insert_with(|| (p.clone(), None, None));
        let better = match (bm25, e.1) {
            (Some(b), Some(best)) => b > best,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => d.unwrap_or(f32::INFINITY) < e.2.unwrap_or(f32::INFINITY),
        };
        if better {
            e.0 = p;
        }
        e.1 = match (e.1, bm25) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        e.2 = match (e.2, d) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    // (passage, recency-scaled keyword score, recency-scaled similarity, fused score)
    let mut out: Vec<(Passage, Option<f32>, Option<f32>, f32)> = eps
        .into_values()
        .map(|(p, b, d)| {
            let bias = search::recency_bias(p.occurred_at, rank.as_of);
            let kw = b.map(|b| b * bias);
            let sem = d.map(|d| (1.0 - d / 2.0).max(0.0) * bias);
            (p, kw, sem, 0.0)
        })
        .collect();
    let by_id = |a: &Passage, b: &Passage| a.episode_id.cmp(&b.episode_id);
    out.sort_by(|a, b| {
        b.1.unwrap_or(0.0)
            .total_cmp(&a.1.unwrap_or(0.0))
            .then(by_id(&a.0, &b.0))
    });
    for (r, h) in out.iter_mut().filter(|h| h.1.is_some()).enumerate() {
        h.3 += 1.0 / (search::RRF_K + r as f32);
    }
    out.sort_by(|a, b| {
        b.2.unwrap_or(f32::NEG_INFINITY)
            .total_cmp(&a.2.unwrap_or(f32::NEG_INFINITY))
            .then(by_id(&a.0, &b.0))
    });
    for (r, h) in out.iter_mut().filter(|h| h.2.is_some()).enumerate() {
        h.3 += 1.0 / (search::RRF_K + r as f32);
    }
    if !exact.code.is_empty() {
        let says = |h: &(Passage, Option<f32>, Option<f32>, f32)| {
            exact.code.get(&h.0.episode_id).copied().unwrap_or(0)
        };
        out.sort_by(|a, b| {
            says(b)
                .cmp(&says(a))
                .then(b.3.total_cmp(&a.3))
                .then(by_id(&a.0, &b.0))
        });
        for (r, h) in out.iter_mut().filter(|h| says(h) > 0).enumerate() {
            h.3 += 2.0 / (search::RRF_K + r as f32);
        }
    }
    out.sort_by(|a, b| {
        b.3.total_cmp(&a.3)
            .then(b.1.unwrap_or(0.0).total_cmp(&a.1.unwrap_or(0.0)))
            .then(
                b.2.unwrap_or(f32::NEG_INFINITY)
                    .total_cmp(&a.2.unwrap_or(f32::NEG_INFINITY)),
            )
            .then(by_id(&a.0, &b.0))
    });
    if !exact.proper.is_empty() {
        let scores: Vec<f32> = out.iter().map(|h| h.3).collect();
        out.sort_by_key(|h| {
            std::cmp::Reverse(exact.proper.get(&h.0.episode_id).copied().unwrap_or(0))
        });
        for (h, score) in out.iter_mut().zip(scores) {
            h.3 = score;
        }
    }
    if rank.diverse {
        out = diversify(out, k);
    }
    out.truncate(k);
    out.into_iter()
        .map(|(passage, _, _, score)| PassageHit { passage, score })
        .collect()
}

/// Chunks of one episode a hit's shown text is chosen from ([`show_most_asked`]): its best few by keyword.
const SHOWN_FROM: usize = 3;

/// Each episode's best [`SHOWN_FROM`] chunks by keyword score.
fn keyword_chunks<'a>(hits: impl Iterator<Item = &'a Ranked>) -> HashMap<String, Vec<Passage>> {
    let mut by_episode: HashMap<String, Vec<(f32, &Passage)>> = HashMap::new();
    for (p, bm25, _) in hits {
        if let Some(b) = bm25 {
            by_episode
                .entry(p.episode_id.clone())
                .or_default()
                .push((*b, p));
        }
    }
    by_episode
        .into_iter()
        .filter(|(_, l)| l.len() > 1)
        .map(|(e, mut l)| {
            l.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.chunk.cmp(&b.1.chunk)));
            l.truncate(SHOWN_FROM);
            (e, l.into_iter().map(|(_, p)| p.clone()).collect())
        })
        .collect()
}

/// Shows each hit by the chunk, of those in `rows` (a hit's place in `out`, a chunk of its episode, its own first),
/// that holds the most of the query's informative terms, each counted once. The keyword score that ranks the episode
/// also counts how often a term comes, so alone it shows the part of a long answer that repeats the question's words
/// rather than the sentence that says the fact once. Of chunks that hold as many, the earliest with a person's turn
/// ([`person_speaks`]: what the reply repeats), else the hit's own: a document's first such chunk is often its contents.
fn show_most_asked(out: &mut [PassageHit], rows: Vec<(usize, Passage)>, query: &str) {
    let mut terms = search::terms(query);
    terms.retain(|t| search::informative(t));
    let mut best: HashMap<usize, ((usize, Option<i32>), Passage)> = HashMap::new();
    for (i, p) in rows {
        let text = p.text.to_lowercase();
        let held = terms.iter().filter(|t| text.contains(t.as_str())).count();
        let place = (held, person_speaks(&text).then_some(-p.chunk));
        if best.get(&i).is_none_or(|(most, _)| place > *most) {
            best.insert(i, (place, p));
        }
    }
    for (i, (_, p)) in best {
        out[i].passage = p;
    }
}

/// Whether `text` (in lower case) holds a person's turn of a conversation: a line that starts `user:`, as sessions and
/// chats are kept.
pub fn person_speaks(text: &str) -> bool {
    text.lines().any(|l| l.trim_start().starts_with("user:"))
}

/// The first `k` of `ranked` (best first) picked greedily, each pick the hit with the highest
/// fused score times [`search::DIVERSITY_DECAY`] to the number of hits of its source kind already
/// picked; equal picks keep their rank order. One kind can still fill a page when nothing else
/// comes close.
fn diversify(
    mut ranked: Vec<(Passage, Option<f32>, Option<f32>, f32)>,
    k: usize,
) -> Vec<(Passage, Option<f32>, Option<f32>, f32)> {
    let mut picked = Vec::with_capacity(k.min(ranked.len()));
    let mut seen: HashMap<String, i32> = HashMap::new();
    while picked.len() < k && !ranked.is_empty() {
        let mut best = (0, f32::NEG_INFINITY);
        for (i, h) in ranked.iter().enumerate() {
            let n = seen.get(&h.0.source_kind).copied().unwrap_or(0);
            let s = h.3 * search::DIVERSITY_DECAY.powi(n);
            if s > best.1 {
                best = (i, s);
            }
        }
        let h = ranked.remove(best.0);
        *seen.entry(h.0.source_kind.clone()).or_insert(0) += 1;
        picked.push(h);
    }
    picked
}

/// When the newest episode the reader may see occurred by `by`, over the whole scope (passages or
/// not), so an answer can say how far its memory reaches; an episode dated later (a meeting not
/// held yet) says nothing about that. None when they may see nothing.
pub async fn newest_visible(
    store: &Store,
    scope: &Scope,
    vis: &Vis,
    who: &Principal,
    by: i64,
) -> Result<Option<i64>> {
    /// Per namespace: the set of episode files it was computed from, and (occurred_at, id) of
    /// every episode, newest first.
    type Newest = HashMap<String, (String, Arc<Vec<(i64, String)>>)>;
    static NEWEST: std::sync::LazyLock<Mutex<Newest>> = std::sync::LazyLock::new(Default::default);
    let files = store.episode_files(scope).await?;
    let ns = scope.namespace();
    let mut key: Vec<&String> = files.keys().collect();
    key.sort_unstable();
    let key = key
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let cached = NEWEST
        .lock()
        .unwrap()
        .get(&ns)
        .filter(|(k, _)| *k == key)
        .map(|(_, v)| v.clone());
    let by_time = match cached {
        Some(v) => v,
        None => {
            // every episode, newest first
            let mut rows: Vec<(i64, String)> = files
                .values()
                .flat_map(|bs| {
                    bs.iter().flat_map(|b| {
                        let at = crate::timestamps(b, "occurred_at");
                        crate::strings(b, "episode_id")
                            .into_iter()
                            .zip(at)
                            .map(|(id, t)| (t.unwrap_or_default(), id))
                    })
                })
                .collect();
            rows.sort_unstable_by(|a, b| b.cmp(a));
            let v = Arc::new(rows);
            NEWEST.lock().unwrap().insert(ns, (key, v.clone()));
            v
        }
    };
    Ok(by_time
        .iter()
        .find(|(t, id)| *t <= by && vis.can_see_episode(id, who))
        .map(|(t, _)| *t))
}

/// A passage's id: the start of its episode id, then `#` and the chunk.
pub fn short_id(episode_id: &str, chunk: i32) -> String {
    format!("{}#{chunk}", &episode_id[..episode_id.len().min(SHORT_ID)])
}

/// The stretch of `text` (whitespace folded) of about `max` bytes holding the most of `terms`,
/// marked with … where it was cut; the start of the text when none of them occurs.
pub fn snippet(text: &str, terms: &HashSet<String>, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.len() <= max {
        return flat;
    }
    // (offset, the query terms the word holds) for each word holding any
    let mut at = 0;
    let mut hits: Vec<(usize, HashSet<String>)> = vec![];
    for w in flat.split(' ') {
        let found: HashSet<String> = search::terms(w)
            .into_iter()
            .filter(|t| terms.contains(t))
            .collect();
        if !found.is_empty() {
            hits.push((at, found));
        }
        at += w.len() + 1;
    }
    // the window starting at a hit that holds the most distinct terms, then the most hits
    let mut anchor = 0;
    let mut best = (0, 0);
    for (j, (start, _)) in hits.iter().enumerate() {
        let mut seen: HashSet<&String> = HashSet::new();
        let mut n = 0;
        for (_, ts) in hits[j..]
            .iter()
            .take_while(|(o, _)| *o < start + max * 3 / 4)
        {
            seen.extend(ts);
            n += 1;
        }
        if (seen.len(), n) > best {
            best = (seen.len(), n);
            anchor = *start;
        }
    }
    // a little context before it, from a sentence start when there is one
    let mut start = 0;
    if anchor > max / 4 {
        let lead = floor_boundary(&flat, anchor - max / 4);
        start = match [". ", "? ", "! ", "; "]
            .iter()
            .filter_map(|sep| flat[lead..anchor].rfind(sep).map(|i| lead + i + sep.len()))
            .max()
        {
            Some(s) => s,
            None => flat[lead..]
                .find(' ')
                .map_or(lead, |i| lead + i + 1)
                .min(anchor),
        };
    }
    let mut end = floor_boundary(&flat, (start + max).min(flat.len()));
    if end < flat.len()
        && let Some(i) = flat[start..end].rfind(' ')
    {
        end = start + i;
    }
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        flat[start..end].trim(),
        if end < flat.len() { "…" } else { "" }
    )
}

/// An episode's first line, as its title (an email's subject, a document's name).
pub fn title(body: &str) -> String {
    let first = body.trim().lines().next().unwrap_or_default().trim();
    match first.char_indices().nth(TITLE_CHARS) {
        Some((i, _)) => format!("{}…", &first[..i]),
        None => first.to_string(),
    }
}

/// Titles of these episodes, read from their bodies once per process.
pub async fn titles(
    store: &Store,
    scope: &Scope,
    ids: &[String],
) -> Result<HashMap<String, String>> {
    let missing: Vec<String> = {
        let cache = TITLES.lock().unwrap();
        ids.iter()
            .filter(|id| !cache.contains_key(*id))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    };
    if !missing.is_empty() {
        let bodies = store.episode_bodies(scope, missing).await?;
        let mut cache = TITLES.lock().unwrap();
        if cache.len() + bodies.len() > TAIL_MAX {
            cache.clear();
        }
        for (id, b) in bodies {
            cache.insert(id, title(&String::from_utf8_lossy(&b)));
        }
    }
    let cache = TITLES.lock().unwrap();
    Ok(ids
        .iter()
        .filter_map(|id| cache.get(id).map(|t| (id.clone(), t.clone())))
        .collect())
}

/// The episode an id names (a whole episode id or its start, at least 8 characters), if
/// exactly one committed episode the principal may see starts with it.
pub fn resolve(vis: &Vis, who: &Principal, id: &str) -> Result<Option<String>, String> {
    let id = id.trim();
    if id.len() < 8 {
        return Err(format!(
            "passage id {id:?} is too short: give at least 8 characters"
        ));
    }
    let mut found = vis
        .acls
        .iter()
        .filter(|(e, acl)| e.starts_with(id) && who.can_see(acl))
        .map(|(e, _)| e);
    match (found.next(), found.next()) {
        (Some(e), None) => Ok(Some(e.clone())),
        (None, _) => Ok(None),
        (Some(_), Some(_)) => Err(format!(
            "passage id {id:?} matches several episodes: give more of it"
        )),
    }
}

/// The episode an id names where an episode id is asked for (reading or forgetting one): the id itself when it is a
/// whole episode id the principal may see; else a passage id a search showed (`<episode start>#<chunk>`, the chunk
/// left out) or an episode id's start, as [`resolve`] finds it. Only names the episode: the caller still checks
/// whether the principal may read or forget it. None for an id too short to resolve.
pub fn resolve_episode(vis: &Vis, who: &Principal, id: &str) -> Result<Option<String>, String> {
    let id = id.trim();
    if vis.can_see_episode(id, who) {
        return Ok(Some(id.to_string()));
    }
    let start = match id.rsplit_once('#') {
        Some((e, c)) if c.trim().parse::<i32>().is_ok() => e,
        _ => id,
    };
    if start.trim().len() < 8 {
        return Ok(None);
    }
    resolve(vis, who, start)
}

/// One episode's text as reading by id returns it.
pub struct Read {
    pub episode_id: String,
    pub source: String,
    pub occurred_at: i64,
    pub about: Vec<String>,
    pub text: String,
    /// How many chunks the episode has, and the first and last shown (inclusive).
    pub chunks: usize,
    pub shown: (usize, usize),
}

/// The text of these (visible, resolved) episodes: all of it when it fits in [`READ_BYTES`],
/// else the chunk asked for with its neighbours, or the first chunks.
pub async fn read(
    store: &Store,
    scope: &Scope,
    wanted: &[(String, Option<i32>)],
) -> Result<Vec<Read>> {
    let ids: HashSet<&String> = wanted.iter().map(|(e, _)| e).collect();
    let mut meta: HashMap<String, EpisodeRow> = HashMap::new();
    for bs in store.episode_files(scope).await?.values() {
        for r in bs.iter().flat_map(|b| rows_of(b, true)) {
            if ids.contains(&r.id) {
                meta.insert(r.id.clone(), r);
            }
        }
    }
    let bodies = store
        .episode_bodies(scope, ids.into_iter().cloned().collect())
        .await?;
    let mut out = vec![];
    for (id, chunk) in wanted {
        let (Some(m), Some(body)) = (meta.get(id), bodies.get(id)) else {
            continue;
        };
        let body = String::from_utf8_lossy(body);
        let body = body.trim();
        // An episode indexed whole is still read a part at a time: its parts are the default chunks', which a read
        // names as a chunk did (`#3`), so a long one can be read on from where the first part ended.
        let paging = match is_whole(store.chunking()) {
            true => (CHUNK_BYTES, OVERLAP_BYTES),
            false => store.chunking(),
        };
        let sp = spans_with(body, paging);
        let n = sp.len().max(1);
        let (text, shown) = if body.len() <= READ_BYTES || sp.is_empty() {
            (body.to_string(), (0, n - 1))
        } else {
            let k = chunk.map_or(0, |c| (c.max(0) as usize).min(n - 1));
            let (mut a, mut z) = (k.saturating_sub(1), (k + 1).min(n - 1));
            if chunk.is_none() {
                (a, z) = (0, 0);
                while z + 1 < n && sp[z + 1].1 - sp[0].0 <= READ_BYTES {
                    z += 1;
                }
            }
            (body[sp[a].0..sp[z].1].to_string(), (a, z))
        };
        out.push(Read {
            episode_id: id.clone(),
            source: m.source.clone(),
            occurred_at: m.occurred_at,
            about: m.about.clone(),
            text,
            chunks: n,
            shown,
        });
    }
    Ok(out)
}

/// Forget this process's open passage indexes under `prefix` (their files are being deleted).
/// Open passage indexes and passage rows held (for the memory log).
/// The unindexed tail's caches, for the server's memory log: (episodes, chunk bytes) of [`TAIL`],
/// (chunks, bytes) of [`TAIL_STEMS`] and titles held.
pub fn tail_held() -> ((usize, usize), (usize, usize), usize) {
    let tail = {
        let t = TAIL.lock().unwrap();
        (t.by.len(), t.bytes)
    };
    let stems = {
        let t = TAIL_STEMS.lock().unwrap();
        (t.0.len(), t.1)
    };
    (tail, stems, TITLES.lock().unwrap().len())
}

pub fn held() -> (usize, usize) {
    let (texts, occurrences) = v2::held();
    (OPEN.lock().unwrap().len(), ROWS.len() + texts + occurrences)
}

/// The bytes of passage rows held from the index: the first layout's rows, the deduplicated layout's texts and its
/// occurrences.
pub fn held_bytes() -> (usize, usize, usize) {
    let (texts, occurrences) = v2::held_bytes();
    (ROWS.bytes() + TEXTS.bytes(), texts, occurrences)
}

/// Take every passage of `ids` out of `scope`'s index now: versions a newer one holds whole that a prune retired
/// (`memstore::prune`). Searches stop finding them at once; their files are rewritten without them by the nightly
/// tidy, which compacts a file a tenth of whose rows are gone, and the versions before go with old versions. The
/// update leaves them out of any file it writes again ([`update`]), and one written again is indexed as any new row
/// is. Other servers open the new version once the manifest says so. Returns the rows deleted, of both layouts
/// (the deduplicated one's occurrences, [`v2::drop_episodes`]). The caller holds the scope's index turn.
pub async fn drop_episodes(store: &Store, scope: &Scope, ids: &[String]) -> Result<usize> {
    search::dropping::may_write(store, scope).await?;
    let occurrences = v2::drop_episodes(store, scope, ids).await?;
    let p_uri = uri(store, scope, "passages");
    let Some(ds) = open(&p_uri).await? else {
        return Ok(occurrences);
    };
    let before = ds.count_rows(None).await?;
    let mut last = None;
    for keys in ids.chunks(500) {
        let filter = format!(
            "episode_id IN ({})",
            keys.iter().map(|k| lit(k)).collect::<Vec<_>>().join(", ")
        );
        last = Some(
            search::retrying(&format!("drop episodes from {p_uri}"), || {
                let (d, filter) = (ds.clone(), filter.clone());
                async move {
                    let mut d = search::at_newest(d).await?;
                    d.delete(&filter).await?;
                    Ok(d)
                }
            })
            .await?,
        );
    }
    let Some(d) = last else {
        return Ok(occurrences);
    };
    let dropped = before.saturating_sub(d.count_rows(None).await?);
    // Copies of files the deletes emptied (dropped from the part) go now.
    search::drop_stale_copies(&d).await;
    // What this process holds of them (rows read, unindexed chunks, titles) goes with them.
    {
        let mut open = OPEN.lock().unwrap();
        DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        open.remove(&p_uri);
    }
    ROWS.clear();
    TEXTS.clear();
    let gone: HashSet<&String> = ids.iter().collect();
    TAIL.lock()
        .unwrap()
        .drop_episodes(&ids.iter().map(String::as_str).collect());
    TITLES.lock().unwrap().retain(|k, _| !gone.contains(k));
    if dropped > 0 {
        let versions = [("passages".to_string(), d.version().version)].into();
        search::record_tidied(&dir_uri(store, scope), versions).await?;
    }
    Ok(dropped + occurrences)
}

/// The source of dreaming's prune records (`memstore::prune`).
pub const PRUNE_SOURCE: &str = "dream:prune";
/// Where a prune records what it took out, for one set of readers: `dream/prune/<key>`.
pub const PRUNE_KEY: &str = "dream/prune/";
/// A prune's class for passages a source holds word for word that another source holds for the same readers.
pub const COPIES: &str = "copied_passage";
/// A prune's class for passages a source holds word for word more than once (in two of its episodes, or twice in
/// one), for the same readers.
pub const REPEATS: &str = "repeated_passage";
/// A prune's class for passages of an older version of a document that the document's newest version holds word for
/// word, read by exactly the same people: no reader of the older version is shown it.
pub const OLDER_VERSIONS: &str = "older_version_passage";
/// The prune classes that take passage rows out of the index and leave their episodes whole: their records name
/// rows ([`copy_rows`]), not episodes.
pub const PASSAGE_CLASSES: &[&str] = &[COPIES, REPEATS, OLDER_VERSIONS];

/// Whether a prune record's class takes passage rows out (one of [`PASSAGE_CLASSES`]).
pub fn passage_class(body: &serde_json::Value) -> bool {
    body["class"]
        .as_str()
        .is_some_and(|c| PASSAGE_CLASSES.contains(&c))
}

/// The rows a passage prune's record names ([`PASSAGE_CLASSES`]): `(episode, chunk, text key)`, the key 32 hex
/// characters of the text's hash ([`search::text_hash`]). Empty for a record of another class.
pub fn copy_rows(body: &serde_json::Value) -> Vec<(String, i32, String)> {
    named_rows(body)
        .map(|(e, c, k)| (e.to_string(), c, k.to_string()))
        .collect()
}

/// [`copy_rows`], read in place in the record's body.
fn named_rows(body: &serde_json::Value) -> impl Iterator<Item = (&str, i32, &str)> {
    let rows = match passage_class(body) {
        true => body["rows"].as_array(),
        false => None,
    };
    rows.into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .filter_map(|r| {
            let mut p = r.split(':');
            let (e, c, k) = (p.next()?, p.next()?.parse().ok()?, p.next()?);
            Some((e, c, k))
        })
}

/// Whether `episode` is one no one may read: deleted, or forgotten and not erased yet.
pub fn unreadable(vis: &Vis, episode: &str) -> bool {
    vis.is_retracted(episode)
        || (vis.acls.get(episode)).is_some_and(|a| a.iter().all(|a| a == crate::FORGOTTEN))
}

/// The chunking a record's rows are numbered by ([`Store::chunking`]), as its `chunking` says it. None: written before
/// records said so.
pub fn chunking_of(body: &serde_json::Value) -> Option<(usize, usize)> {
    serde_json::from_value(body["chunking"].clone()).ok()
}

/// The key of each of `chunks` of an episode's `body`, as `store` cuts it; None for one it has no chunk of.
pub fn chunk_keys(
    store: &Store,
    body: &str,
    chunks: impl IntoIterator<Item = i32>,
) -> Vec<Option<[u8; 16]>> {
    let cut = chunks_with(body, store.chunking());
    (chunks.into_iter())
        .map(|c| Some(search::text_hash(cut.get(usize::try_from(c).ok()?)?)))
        .collect()
}

/// A row as a prune's record names it.
pub fn copy_row(episode: &str, chunk: i32, key: &[u8; 16]) -> String {
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    format!("{episode}:{chunk}:{hex}")
}

/// The start of a text's key ([`search::text_hash`]): enough to tell a chunk's text from another of the same number.
fn key_start(key: &[u8; 16]) -> u32 {
    u32::from_be_bytes([key[0], key[1], key[2], key[3]])
}

/// A prune record's chunks, (episode, chunk, [`key_start`] of its text): an episode id of 64 lowercase hex characters
/// (every episode's: the hash of its body) as its 32 bytes, any other as it is. A record names up to 5,000 rows; held
/// as owned strings they were 120 bytes a row, most of what a busy scope's records held.
#[derive(Default)]
struct Chunks {
    hashed: Vec<([u8; 32], i32, u32)>,
    other: Vec<(Box<str>, i32, u32)>,
}

impl Chunks {
    /// The rows a record's body names ([`copy_rows`]).
    fn of(body: &serde_json::Value) -> Self {
        let mut out = Chunks::default();
        for (e, c, k) in named_rows(body) {
            // One whose key can't be read names no text, and takes none out.
            let Some(k) = k.get(..8).and_then(|k| u32::from_str_radix(k, 16).ok()) else {
                continue;
            };
            match hashed_id(e) {
                Some(h) => out.hashed.push((h, c, k)),
                None => out.other.push((e.into(), c, k)),
            }
        }
        out.hashed.shrink_to_fit();
        out.other.shrink_to_fit();
        out
    }

    /// Each (episode, (chunk, key's start)), the episode as the record names it.
    fn each(&self, mut f: impl FnMut(&str, (i32, u32))) {
        let mut buf = [0u8; 64];
        for (h, c, k) in &self.hashed {
            f(hashed_text(h, &mut buf), (*c, *k));
        }
        for (e, c, k) in &self.other {
            f(e, (*c, *k));
        }
    }
}

/// An id of 64 lowercase hex characters as its 32 bytes ([`hashed_text`] gives it back as it was); None for any other.
fn hashed_id(id: &str) -> Option<[u8; 32]> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let b = id.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (o, [hi, lo]) in out.iter_mut().zip(b.as_chunks::<2>().0) {
        *o = (digit(*hi)? << 4) | digit(*lo)?;
    }
    Some(out)
}

/// [`hashed_id`]'s bytes as the 64 lowercase hex characters they were read from, written into `buf`.
fn hashed_text<'a>(h: &[u8; 32], buf: &'a mut [u8; 64]) -> &'a str {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for (i, b) in h.iter().enumerate() {
        buf[2 * i] = HEX[(b >> 4) as usize];
        buf[2 * i + 1] = HEX[(b & 15) as usize];
    }
    std::str::from_utf8(buf).expect("hex is ascii")
}

/// The rows each standing prune record names, by record (records are written once: a new version is another id).
static COPY_RECORDS: std::sync::LazyLock<Mutex<HashMap<String, Chunks>>> =
    std::sync::LazyLock::new(Default::default);

/// The chunks standing passage prunes ([`PASSAGE_CLASSES`]) took out of `scope`'s passage index, by episode, each with
/// the [`key_start`] of the text it was: a chunk of that number with another text isn't one of them. The
/// newest version of each prune record (source [`PRUNE_SOURCE`], document under [`PRUNE_KEY`]) while it applies to
/// anyone (an undo takes it from everyone). An update leaves them out of every file it writes again; a chunk the prune gives back
/// ([`restore_rows`]) leaves the record's next version first.
pub async fn pruned_copies(
    store: &Store,
    scope: &Scope,
    vis: &Vis,
) -> Result<HashMap<String, HashSet<(i32, u32)>>> {
    let records = store
        .current_episodes_seen_where(scope, vis, |source, document| {
            source == PRUNE_SOURCE && document.is_some_and(|d| d.starts_with(PRUNE_KEY))
        })
        .await?;
    let mut newest: HashMap<&str, &crate::Episode> = HashMap::new();
    for e in records.values() {
        let d = e.document.as_deref().unwrap_or_default();
        if newest
            .get(d)
            .is_none_or(|n| (n.occurred_at, n.recorded_at) < (e.occurred_at, e.recorded_at))
        {
            newest.insert(d, e);
        }
    }
    let standing: Vec<String> = newest
        .into_values()
        .filter(|e| !e.acl.is_empty() && !e.acl.iter().all(|a| a == crate::FORGOTTEN))
        .map(|e| e.episode_id.clone())
        .collect();
    let missing: Vec<String> = {
        let held = COPY_RECORDS.lock().unwrap();
        standing
            .iter()
            .filter(|id| !held.contains_key(*id))
            .cloned()
            .collect()
    };
    if !missing.is_empty() {
        // Read a few at a time, each kept as its rows as it arrives: a busy scope's records are a hundred or more
        // bodies of up to 5,000 rows, all of them held at once before.
        let mut bodies = store.episode_body_stream(scope, missing, 16).await?;
        while let Some((id, b)) = bodies.next().await {
            let Some(b) = b else {
                continue;
            };
            let v: serde_json::Value = serde_json::from_slice(&b).unwrap_or_default();
            let rows = Chunks::of(&v);
            COPY_RECORDS.lock().unwrap().insert(id, rows);
        }
    }
    let held = COPY_RECORDS.lock().unwrap();
    let mut out: HashMap<String, HashSet<(i32, u32)>> = HashMap::new();
    for id in &standing {
        // One not read yet is read again next time: until then its chunks are only indexed as any other's.
        let Some(rows) = held.get(id) else {
            eprintln!("memstore: a prune record of {scope} couldn't be read");
            continue;
        };
        rows.each(|e, c| match out.get_mut(e) {
            Some(chunks) => {
                chunks.insert(c);
            }
            None => {
                out.entry(e.to_string()).or_default().insert(c);
            }
        });
    }
    Ok(out)
}

/// An episode whose rows a scope's passage index holds, as [`text_rows`] reads them.
#[derive(Clone, Debug)]
pub struct TextEpisode {
    pub id: String,
    pub source: String,
    pub source_kind: String,
    pub about: Vec<String>,
    pub occurred_at: i64,
}

/// A passage row by its text's key ([`search::text_hash`]), its episode an index into [`TextRows::episodes`].
#[derive(Clone, Copy, Debug)]
pub struct TextRow {
    pub episode: u32,
    pub chunk: i32,
    pub key: [u8; 16],
    pub bytes: u32,
}

#[derive(Debug, Default)]
pub struct TextRows {
    pub episodes: Vec<TextEpisode>,
    pub rows: Vec<TextRow>,
}

/// Every row of `scope`'s passage index (the first layout, which every server writes), by its text's key and not
/// its text: what a prune weighs copies with. A row written twice counts once.
pub async fn text_rows(store: &Store, scope: &Scope) -> Result<TextRows> {
    let mut out = TextRows::default();
    let Some(ds) = open(&uri(store, scope, "passages")).await? else {
        return Ok(out);
    };
    let mut scan = ds.scan();
    scan.project(&[
        "data_file",
        "commit_id",
        "episode_id",
        "chunk",
        "source",
        "source_kind",
        "occurred_at",
        "about",
        "text",
    ])?
    // Read no further ahead than a few batches, as the other whole scans of an index: Lance's default is 2 GiB
    // against object storage, and every row here has its text.
    .batch_size(1024)
    .io_buffer_size(64 << 20);
    let mut batches = scan.try_into_stream().await?;
    let mut ids: HashMap<String, u32> = HashMap::new();
    let mut seen: HashSet<(u32, i32)> = HashSet::new();
    while let Some(b) = batches.try_next().await? {
        for (_, p) in decode(&b) {
            let n = ids.len() as u32;
            let e = *ids.entry(p.episode_id.clone()).or_insert_with(|| {
                out.episodes.push(TextEpisode {
                    id: p.episode_id.clone(),
                    source: p.source.clone(),
                    source_kind: p.source_kind.clone(),
                    about: p.about.clone(),
                    occurred_at: p.occurred_at,
                });
                n
            });
            if seen.insert((e, p.chunk)) {
                out.rows.push(TextRow {
                    episode: e,
                    chunk: p.chunk,
                    key: search::text_hash(&p.text),
                    bytes: p.text.len() as u32,
                });
            }
        }
        crate::priority::pause_for_reads().await;
    }
    Ok(out)
}

/// The source kind and subjects of each of `ids` its passage rows are written with, from the episodes table (the
/// rows of one with none in the index).
pub async fn episode_meta(
    store: &Store,
    scope: &Scope,
    ids: &HashSet<&str>,
) -> Result<HashMap<String, (String, Vec<String>)>> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    for bs in store.episode_files(scope).await?.values() {
        for r in bs.iter().flat_map(episode_rows) {
            if ids.contains(r.id.as_str()) {
                out.insert(r.id, (source_kind(&r.source), r.about));
            }
        }
    }
    Ok(out)
}

/// Take these chunks (episode, chunk) out of `scope`'s passage index now (the first layout's: the deduplicated
/// one holds each text once already): copies of what another source holds for the same readers, which a prune
/// took out (`memstore::prune`). The update leaves them out of any file it writes again while the prune stands
/// ([`pruned_copies`]). Returns the rows deleted. The caller holds the scope's index turn.
pub async fn drop_rows(store: &Store, scope: &Scope, rows: &[(String, i32)]) -> Result<usize> {
    search::dropping::may_write(store, scope).await?;
    let p_uri = uri(store, scope, "passages");
    let Some(ds) = open(&p_uri).await? else {
        return Ok(0);
    };
    let mut by: std::collections::BTreeMap<&str, BTreeSet<i32>> = Default::default();
    for (e, c) in rows {
        by.entry(e.as_str()).or_default().insert(*c);
    }
    let by: Vec<(&str, BTreeSet<i32>)> = by.into_iter().collect();
    let before = ds.count_rows(None).await?;
    let mut last = None;
    for part in by.chunks(200) {
        // The episodes first, which their index finds, then each one's chunks.
        let ids: Vec<String> = part.iter().map(|(e, _)| lit(e)).collect();
        let each = part
            .iter()
            .map(|(e, cs)| {
                let cs: Vec<String> = cs.iter().map(i32::to_string).collect();
                format!("(episode_id = {} AND chunk IN ({}))", lit(e), cs.join(", "))
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let filter = format!("episode_id IN ({}) AND ({each})", ids.join(", "));
        last = Some(
            search::retrying(&format!("drop copies from {p_uri}"), || {
                let (d, filter) = (ds.clone(), filter.clone());
                async move {
                    let mut d = search::at_newest(d).await?;
                    d.delete(&filter).await?;
                    Ok(d)
                }
            })
            .await?,
        );
    }
    let Some(d) = last else {
        return Ok(0);
    };
    let dropped = before.saturating_sub(d.count_rows(None).await?);
    search::drop_stale_copies(&d).await;
    {
        let mut open = OPEN.lock().unwrap();
        DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        open.remove(&p_uri);
    }
    ROWS.clear();
    TEXTS.clear();
    if dropped > 0 {
        let versions = [("passages".to_string(), d.version().version)].into();
        search::record_tidied(&dir_uri(store, scope), versions).await?;
    }
    Ok(dropped)
}

/// Write these chunks (episode, chunk) into `scope`'s passage index again, from their episodes' text as it is now:
/// copies a prune took out whose prune was undone, or whose text no other row holds for their readers any more
/// (the one that did was forgotten, deleted, retired or read by others since). Only an episode current and read by
/// someone, in a file the index covers, is written (one in a file it doesn't is written by the next update); its
/// chunks already there are written once. Returns the rows written. The caller holds the scope's index turn.
pub async fn restore_rows(store: &Store, scope: &Scope, rows: &[(String, i32)]) -> Result<usize> {
    search::dropping::may_write(store, scope).await?;
    let (p_uri, f_uri) = (uri(store, scope, "passages"), uri(store, scope, "files"));
    let Some(f) = open(&f_uri).await? else {
        return Ok(0);
    };
    let held = search::covered(&f).await?;
    let vis = store.fresh_visibility(scope, crate::MAIN).await?;
    let mut wanted: HashMap<&str, BTreeSet<i32>> = HashMap::new();
    for (e, c) in rows {
        // Never the text of one forgotten, deleted or retired: only what its readers read now.
        if vis.acls.contains_key(e) && !unreadable(&vis, e) && !vis.superseded().contains_key(e) {
            wanted.entry(e.as_str()).or_default().insert(*c);
        }
    }
    if wanted.is_empty() {
        return Ok(0);
    }
    // Each episode's newest row in a file the index covers, and that file.
    let mut found: HashMap<String, (i64, String, EpisodeRow)> = HashMap::new();
    for (k, bs) in store.episode_files(scope).await?.iter() {
        if !held.contains(k) {
            continue;
        }
        for b in bs.iter() {
            let recorded = crate::timestamps(b, "recorded_at");
            for (i, r) in rows_at(b, false) {
                if !wanted.contains_key(r.id.as_str()) {
                    continue;
                }
                let at = recorded[i].unwrap_or(i64::MIN);
                if found.get(&r.id).is_none_or(|(t, _, _)| *t <= at) {
                    found.insert(r.id.clone(), (at, k.clone(), r));
                }
            }
        }
    }
    if found.is_empty() {
        return Ok(0);
    }
    let pairs: Vec<(String, i32)> = found
        .keys()
        .flat_map(|e| wanted[e.as_str()].iter().map(|c| (e.clone(), *c)))
        .collect();
    drop_rows(store, scope, &pairs).await?;
    let bodies = store
        .episode_bodies(scope, found.keys().cloned().collect())
        .await?;
    let mut out: Vec<(String, String, Passage)> = vec![];
    for (id, (_, file, r)) in &found {
        let Some(body) = bodies.get(id) else {
            continue;
        };
        let chunks = chunks_with(&String::from_utf8_lossy(body), store.chunking());
        for c in &wanted[id.as_str()] {
            if let Some(text) = chunks.get(*c as usize) {
                out.push((file.clone(), r.commit.clone(), passage(r, *c, text.clone())));
            }
        }
    }
    if out.is_empty() {
        return Ok(0);
    }
    let texts: Vec<String> = out.iter().map(|r| r.2.text.clone()).collect();
    let mut batches = vec![];
    for (part, texts) in out.chunks(4096).zip(texts.chunks(4096)) {
        let vecs = search::embed_cache::embed_cached(texts.to_vec()).await?;
        batches.push(to_batch(part, vecs)?);
    }
    search::dropping::may_write(store, scope).await?;
    append(&p_uri, batches, schema()).await?;
    index_rows(store, scope, &p_uri).await?;
    {
        let mut open = OPEN.lock().unwrap();
        DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        open.remove(&p_uri);
    }
    ROWS.clear();
    TEXTS.clear();
    if let Some(d) = open(&p_uri).await? {
        let versions = [("passages".to_string(), d.version().version)].into();
        search::record_tidied(&dir_uri(store, scope), versions).await?;
    }
    Ok(out.len())
}

/// Lets go of the texts held of new episodes and of their titles, which are read again when next asked for.
pub(super) fn forget_texts() {
    *TAIL.lock().unwrap() = Default::default();
    *TAIL_STEMS.lock().unwrap() = Default::default();
    TITLES.lock().unwrap().clear();
}

pub fn forget_open(prefix: &str) {
    let mut open = OPEN.lock().unwrap();
    DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    open.retain(|k, _| !k.starts_with(prefix));
    // Their rows (forgotten source text among them) leave memory with them.
    ROWS.clear();
    TEXTS.clear();
    v2::clear_rows();
}
