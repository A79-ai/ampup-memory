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

use crate::search::{self, informative, terms};
use crate::{Principal, Scope, Store, Vis};

const LAYOUT: &str = "passages-v1";
/// Chunks are about this many bytes, cut at a paragraph, sentence or word boundary.
const CHUNK_BYTES: usize = 1500;
/// Consecutive chunks share about this much text, so a sentence cut in two is whole in one.
const OVERLAP_BYTES: usize = 150;
/// IN lists longer than this are checked in memory only, not sent to the index as a prefilter.
const MAX_PREFILTER_IDS: usize = 1000;
/// Most rows a search without text reads from the index (newest first after filtering).
const MAX_SCAN_ROWS: usize = 20_000;
/// Unindexed episodes' chunks, by episode id, so repeated searches don't re-read bodies.
static TAIL: std::sync::LazyLock<Mutex<HashMap<String, Arc<Vec<String>>>>> =
    std::sync::LazyLock::new(Default::default);
const TAIL_MAX: usize = 20_000;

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
    pub source_kinds: Vec<String>,
    pub occurred_from: Option<i64>,
    pub occurred_to: Option<i64>,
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
            && (self.source_kinds.is_empty() || self.source_kinds.contains(&p.source_kind))
            && self.occurred_from.is_none_or(|t| p.occurred_at >= t)
            && self.occurred_to.is_none_or(|t| p.occurred_at <= t)
    }
}

/// Split text into chunks of about [`CHUNK_BYTES`], preferring paragraph, then sentence, then
/// line, then word boundaries in the second half of each window, with [`OVERLAP_BYTES`] overlap.
pub fn chunks(body: &str) -> Vec<String> {
    let body = body.trim();
    let n = body.len();
    let mut out = vec![];
    let mut start = 0;
    while start < n {
        let mut end = floor_boundary(body, (start + CHUNK_BYTES).min(n));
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
        let piece = body[start..end].trim();
        if !piece.is_empty() {
            out.push(piece.to_string());
        }
        if end >= n {
            break;
        }
        // Start the next chunk a little before this one ended, at the start of a word.
        let mut next = ceil_boundary(body, end.saturating_sub(OVERLAP_BYTES).max(start + 1));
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

fn uri(base: &str, scope: &Scope, part: &str) -> String {
    // Named by the embedder too (see `search::embedder_id`), except the built-in model's.
    let emb = match search::embedder_id().as_str() {
        "local" => String::new(),
        id => format!("-{id}"),
    };
    format!(
        "{}/{}/{LAYOUT}{emb}/{part}.lance",
        base.trim_end_matches('/'),
        scope.namespace()
    )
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
    match Dataset::open(uri).await {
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
    let mut ds = open(uri).await?;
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
            ds = Some(Dataset::write(reader, uri, Some(params)).await?);
        }
    }
    Ok(ds)
}

/// An episodes table row, as the index needs it.
struct EpisodeRow {
    commit: String,
    id: String,
    source: String,
    occurred_at: i64,
    about: Vec<String>,
}

fn episode_rows(b: &RecordBatch) -> Vec<EpisodeRow> {
    let (commit, id, source) = (
        crate::strings(b, "commit_id"),
        crate::strings(b, "episode_id"),
        crate::strings(b, "source"),
    );
    let at = crate::timestamps(b, "occurred_at");
    // Rows written before episodes had `about` read it as empty.
    let about = crate::optional_strings(b, "about");
    (0..b.num_rows())
        .map(|i| EpisodeRow {
            commit: commit[i].clone(),
            id: id[i].clone(),
            source: source[i].clone(),
            occurred_at: at[i].unwrap_or_default(),
            about: crate::split_list(about[i].as_deref().unwrap_or("")),
        })
        .collect()
}

fn source_kind(source: &str) -> String {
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
        search::DIMS,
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

/// Index rows as (data file, passage).
fn decode(b: &RecordBatch) -> Vec<(String, Passage)> {
    let s = |n: &str| crate::strings(b, n);
    let (file, id, source, kind, text) = (
        s("data_file"),
        s("episode_id"),
        s("source"),
        s("source_kind"),
        s("text"),
    );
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
                file[i].clone(),
                Passage {
                    episode_id: id[i].clone(),
                    chunk: chunk.value(i),
                    source: source[i].clone(),
                    source_kind: kind[i].clone(),
                    occurred_at: at.value(i),
                    about: ids,
                    text: text[i].clone(),
                },
            )
        })
        .collect()
}

/// Bring a scope's passage index up to date: drop rows of episodes files no longer current,
/// chunk and embed the episodes of files it doesn't hold, then mark those files (the commit
/// point of an update) and rebuild the indexes. Returns (passages written, files).
pub async fn update(store: &Store, scope: &Scope) -> Result<(usize, usize)> {
    let base = store.index_base();
    let (p_uri, f_uri) = (uri(base, scope, "passages"), uri(base, scope, "files"));
    let held = match open(&f_uri).await? {
        Some(f) => search::covered(&f).await?,
        None => HashSet::new(),
    };
    let files = store.episode_files(scope).await?;
    let current: HashSet<&String> = files.keys().collect();
    let fresh: Vec<(&String, &Arc<Vec<RecordBatch>>)> =
        files.iter().filter(|(k, _)| !held.contains(*k)).collect();
    let mut clear: Vec<String> = held
        .iter()
        .filter(|k| !current.contains(k))
        .cloned()
        .collect();
    let stale = clear.len();
    // Rows of files about to be added are cleared too, so a crashed update is redone cleanly.
    clear.extend(fresh.iter().map(|(k, _)| (*k).clone()));
    for u in [&p_uri, &f_uri] {
        if let Some(mut d) = open(u).await? {
            for keys in clear.chunks(500) {
                d.delete(&search::in_list(keys)).await?;
            }
        }
    }
    if fresh.is_empty() && stale == 0 {
        return Ok((0, 0));
    }
    let rows: Vec<(String, EpisodeRow)> = fresh
        .iter()
        .flat_map(|(k, bs)| {
            bs.iter()
                .flat_map(episode_rows)
                .map(|r| ((*k).clone(), r))
                .collect::<Vec<_>>()
        })
        .collect();
    let ids: Vec<String> = rows
        .iter()
        .map(|(_, r)| r.id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let bodies = store.episode_bodies(scope, ids).await?;
    let mut out: Vec<(String, String, Passage)> = vec![];
    for (file, r) in &rows {
        let Some(body) = bodies.get(&r.id) else {
            continue;
        };
        for (i, text) in chunks(&String::from_utf8_lossy(body))
            .into_iter()
            .enumerate()
        {
            out.push((file.clone(), r.commit.clone(), passage(r, i as i32, text)));
        }
    }
    let mut batches = vec![];
    for part in out.chunks(4096) {
        let vecs = search::embed(part.iter().map(|r| r.2.text.clone()).collect()).await?;
        batches.push(to_batch(part, vecs)?);
    }
    if let Some(mut ds) = append(&p_uri, batches, schema()).await? {
        ds.create_index(
            &["text"],
            IndexType::Inverted,
            Some("passages_text".into()),
            &InvertedIndexParams::default(),
            true,
        )
        .await?;
        let rows = ds.count_rows(None).await?;
        if rows >= search::VEC_INDEX_ROWS {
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
        for (col, kind, index_type) in [
            ("episode_id", BuiltinIndexType::BTree, IndexType::BTree),
            ("occurred_at", BuiltinIndexType::BTree, IndexType::BTree),
            ("source_kind", BuiltinIndexType::Bitmap, IndexType::Bitmap),
            ("about", BuiltinIndexType::LabelList, IndexType::LabelList),
        ] {
            ds.create_index(
                &[col],
                index_type,
                Some(col.into()),
                &ScalarIndexParams::for_builtin(kind),
                true,
            )
            .await?;
        }
    }
    let marks = RecordBatch::try_new(
        search::files_schema(),
        vec![Arc::new(StringArray::from_iter_values(
            fresh.iter().map(|(k, _)| k.as_str()),
        ))],
    )?;
    append(&f_uri, vec![marks], search::files_schema()).await?;
    OPEN.lock().unwrap().remove(&p_uri);
    Ok((out.len(), fresh.len()))
}

/// The passages dataset and the files it holds, opened once per process and re-checked after
/// the store's staleness window.
struct OpenIndex {
    checked: std::time::Instant,
    files_version: Option<u64>,
    passages: Option<Dataset>,
    held: Arc<HashSet<String>>,
}

static OPEN: std::sync::LazyLock<Mutex<HashMap<String, Arc<OpenIndex>>>> =
    std::sync::LazyLock::new(Default::default);

async fn open_cached(store: &Store, scope: &Scope) -> Result<Arc<OpenIndex>> {
    let base = store.index_base();
    let (p_uri, f_uri) = (uri(base, scope, "passages"), uri(base, scope, "files"));
    let cached = OPEN.lock().unwrap().get(&p_uri).cloned();
    if let Some(o) = &cached
        && o.checked.elapsed() < store.max_staleness()
    {
        return Ok(o.clone());
    }
    let files = open(&f_uri).await?;
    let version = files.as_ref().map(|f| f.version().version);
    let fresh = match cached {
        Some(o) if o.files_version == version => OpenIndex {
            checked: std::time::Instant::now(),
            files_version: version,
            passages: o.passages.clone(),
            held: o.held.clone(),
        },
        _ => OpenIndex {
            checked: std::time::Instant::now(),
            files_version: version,
            passages: open(&p_uri).await?,
            held: Arc::new(match &files {
                Some(f) => search::covered(f).await?,
                None => HashSet::new(),
            }),
        },
    };
    let fresh = Arc::new(fresh);
    OPEN.lock().unwrap().insert(p_uri, fresh.clone());
    Ok(fresh)
}

/// Chunks of the episodes in files the index doesn't hold, read from the table and the bodies.
async fn tail(
    store: &Store,
    scope: &Scope,
    files: &HashMap<String, Arc<Vec<RecordBatch>>>,
    held: &HashSet<String>,
) -> Result<Vec<Passage>> {
    let rows: Vec<EpisodeRow> = files
        .iter()
        .filter(|(k, _)| !held.contains(*k))
        .flat_map(|(_, bs)| bs.iter().flat_map(episode_rows).collect::<Vec<_>>())
        .collect();
    let missing: Vec<String> = {
        let cache = TAIL.lock().unwrap();
        rows.iter()
            .filter(|r| !cache.contains_key(&r.id))
            .map(|r| r.id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    };
    if !missing.is_empty() {
        let bodies = store.episode_bodies(scope, missing).await?;
        let mut cache = TAIL.lock().unwrap();
        if cache.len() + bodies.len() > TAIL_MAX {
            cache.clear();
        }
        for (id, b) in bodies {
            cache.insert(id, Arc::new(chunks(&String::from_utf8_lossy(&b))));
        }
    }
    let cache = TAIL.lock().unwrap();
    Ok(rows
        .iter()
        .flat_map(|r| {
            cache
                .get(&r.id)
                .map(|cs| {
                    cs.iter()
                        .enumerate()
                        .map(|(i, t)| passage(r, i as i32, t.clone()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .collect())
}

/// Passages the principal may see that match `filter`: ranked by keyword and meaning when there
/// is `text`, newest first otherwise. At most `k`, one hit per (episode, chunk).
pub(crate) async fn search(
    store: &Store,
    scope: &Scope,
    vis: &Vis,
    who: &Principal,
    text: Option<&str>,
    filter: &PassageFilter,
    k: usize,
) -> Result<Vec<PassageHit>> {
    let index = open_cached(store, scope).await?;
    let files = store.episode_files(scope).await?;
    let visible = |p: &Passage| {
        vis.acls
            .get(&p.episode_id)
            .is_some_and(|acl| who.can_see(acl))
            && filter.matches(p)
    };
    let tail = tail(store, scope, &files, &index.held).await?;
    let sql = filter.to_sql();
    let text = text.map(str::trim).filter(|t| !t.is_empty());

    let Some(text) = text else {
        let mut out: HashMap<(String, i32), Passage> = HashMap::new();
        if let Some(ds) = &index.passages {
            let mut scan = ds.scan();
            if let Some(f) = &sql {
                scan.filter(f)?;
            }
            scan.limit(Some(MAX_SCAN_ROWS as i64), None)?;
            let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
            for b in &batches {
                for (file, p) in decode(b) {
                    if files.contains_key(&file) && visible(&p) {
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
        out.truncate(k);
        return Ok(out
            .into_iter()
            .map(|passage| PassageHit {
                passage,
                score: 0.0,
            })
            .collect());
    };

    let q_terms: HashSet<String> = terms(text).into_iter().filter(|t| informative(t)).collect();
    let mut fts: Vec<&str> = q_terms.iter().map(String::as_str).collect();
    fts.sort_unstable();
    let fts = fts.join(" ");
    let q_vec = Float32Array::from(search::embed(vec![text.to_string()]).await?.remove(0));
    // (bm25, distance) per (episode, chunk), and the passage.
    let mut hits: HashMap<(String, i32), Ranked> = HashMap::new();
    let mut fetch = k * search::FETCH_MULTIPLE;
    if let Some(ds) = &index.passages {
        loop {
            let mut saturated = false;
            for by_vector in [false, true] {
                if !by_vector && q_terms.is_empty() {
                    continue;
                }
                let mut scan = ds.scan();
                if let Some(f) = &sql {
                    scan.filter(f)?.prefilter(true);
                }
                if by_vector {
                    scan.nearest("vec", &q_vec, fetch)?.nprobes(search::NPROBES);
                } else {
                    scan.full_text_search(
                        FullTextSearchQuery::new(fts.clone()).limit(Some(fetch as i64)),
                    )?;
                }
                let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
                saturated |= batches.iter().map(|b| b.num_rows()).sum::<usize>() >= fetch;
                for b in &batches {
                    let col = if by_vector { "_distance" } else { "_score" };
                    let v = b
                        .column_by_name(col)
                        .and_then(|c| c.as_any().downcast_ref::<Float32Array>().cloned());
                    for (i, (file, p)) in decode(b).into_iter().enumerate() {
                        if !files.contains_key(&file) || !visible(&p) {
                            continue;
                        }
                        let x = v.as_ref().map_or(0.0, |s| s.value(i));
                        let e = hits
                            .entry((p.episode_id.clone(), p.chunk))
                            .or_insert((p, None, None));
                        if by_vector {
                            e.2 = Some(e.2.map_or(x, |d: f32| d.min(x)));
                        } else {
                            e.1 = Some(e.1.map_or(x, |s: f32| s.max(x)));
                        }
                    }
                }
            }
            if hits.len() >= k || !saturated || fetch >= search::MAX_FETCH {
                break;
            }
            fetch = (fetch * 4).min(search::MAX_FETCH);
        }
    }

    // The unindexed tail: matched by its share of the query's terms, and by meaning when small.
    let tail: Vec<Passage> = tail.into_iter().filter(|p| visible(p)).collect();
    let tail_vecs = if !tail.is_empty() && tail.len() <= search::TAIL_EMBED_MAX {
        Some(search::embed(tail.iter().map(|p| p.text.clone()).collect()).await?)
    } else {
        None
    };
    let matched = |t: &str| terms(t).intersection(&q_terms).count();
    let top = hits.values().filter_map(|h| h.1).fold(1.0_f32, f32::max);
    let n_terms = q_terms.len().max(1) as f32;
    for (i, p) in tail.into_iter().enumerate() {
        let m = matched(&p.text);
        let d = tail_vecs.as_ref().map(|v| {
            v[i].iter()
                .zip(q_vec.values().iter())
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

    // Reciprocal-rank fusion of the keyword and vector rankings, as for facts.
    let mut out: Vec<(Passage, Option<f32>, Option<f32>, f32)> =
        hits.into_values().map(|(p, b, d)| (p, b, d, 0.0)).collect();
    let tiebreak =
        |a: &Passage, b: &Passage| a.episode_id.cmp(&b.episode_id).then(a.chunk.cmp(&b.chunk));
    out.sort_by(|a, b| {
        b.1.unwrap_or(0.0)
            .total_cmp(&a.1.unwrap_or(0.0))
            .then(tiebreak(&a.0, &b.0))
    });
    for (r, h) in out.iter_mut().filter(|h| h.1.is_some()).enumerate() {
        h.3 += 1.0 / (search::RRF_K + r as f32);
    }
    out.sort_by(|a, b| {
        a.2.unwrap_or(f32::INFINITY)
            .total_cmp(&b.2.unwrap_or(f32::INFINITY))
            .then(tiebreak(&a.0, &b.0))
    });
    for (r, h) in out.iter_mut().filter(|h| h.2.is_some()).enumerate() {
        h.3 += 1.0 / (search::RRF_K + r as f32);
    }
    out.sort_by(|a, b| b.3.total_cmp(&a.3).then(tiebreak(&a.0, &b.0)));
    out.truncate(k);
    Ok(out
        .into_iter()
        .map(|(passage, _, _, score)| PassageHit { passage, score })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_cut_at_boundaries_and_overlap() {
        assert_eq!(chunks("  short note  "), vec!["short note".to_string()]);
        assert!(chunks("   ").is_empty());
        let para = "Dana asked about the security review. ".repeat(30);
        let body = format!("{para}\n\n{para}\n\n{para}");
        let cs = chunks(&body);
        assert!(cs.len() >= 3, "{}", cs.len());
        assert!(cs.iter().all(|c| c.len() <= CHUNK_BYTES));
        // every chunk ends at a sentence or paragraph boundary, not mid-word
        assert!(
            cs[..cs.len() - 1].iter().all(|c| c.ends_with('.')),
            "{cs:?}"
        );
        // consecutive chunks overlap
        let tail_words: Vec<&str> = cs[0].split_whitespace().rev().take(3).collect();
        assert!(tail_words.iter().all(|w| cs[1].contains(w)));
        // no text is lost: every sentence start appears somewhere
        let joined = cs.join(" ");
        assert!(joined.matches("Dana asked").count() >= body.matches("Dana asked").count());
        // multi-byte text never splits a character
        let wide = "é".repeat(4000);
        assert!(chunks(&wide).iter().all(|c| c.chars().all(|ch| ch == 'é')));
    }

    #[test]
    fn filter_sql_and_memory_agree() {
        let f = PassageFilter {
            about: Some(["deal:4'2".to_string()].into()),
            source_kinds: vec!["email".into()],
            occurred_from: Some(10),
            occurred_to: Some(20),
        };
        let sql = f.to_sql().unwrap();
        assert!(
            sql.contains("array_has_any(`about`, ['deal:4''2'])"),
            "{sql}"
        );
        assert!(sql.contains("`source_kind` IN ('email')"));
        let p = |about: &[&str], kind: &str, at: i64| Passage {
            episode_id: "e".into(),
            chunk: 0,
            source: format!("{kind}:x"),
            source_kind: kind.into(),
            occurred_at: at,
            about: about.iter().map(|a| a.to_string()).collect(),
            text: "t".into(),
        };
        assert!(f.matches(&p(&["deal:4'2", "account:7"], "email", 15)));
        assert!(!f.matches(&p(&["account:7"], "email", 15)));
        assert!(!f.matches(&p(&["deal:4'2"], "note", 15)));
        assert!(!f.matches(&p(&["deal:4'2"], "email", 25)));
        assert!(PassageFilter::default().to_sql().is_none());
    }
}
