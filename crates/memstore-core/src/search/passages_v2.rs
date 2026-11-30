//! The passage index with each distinct text held once (`passages-v2`): agents' sessions copy the same
//! documents into their transcripts again and again, and one text could be hundreds of rows, each with its own
//! vector and keyword postings. Here a text is one row of `texts` (its key, the text, its vector; the keyword and
//! vector indexes are on it), and each place it occurs is a row of `occurrences`, as a passage row was before less
//! its text and vector: the episodes data file, the episode, the chunk, its source, time and subjects, and the
//! text's key.
//!
//! Who sees a text is decided per occurrence, at read time, exactly as a passage row was: a text is shown to a
//! reader only through one occurrence that alone passes every check (its file current and held, its episode
//! visible to them and current, the filter, and no forgotten sentence of its own source), and that occurrence is
//! what the hit cites. The index only proposes candidates; one reader's occurrence never makes another's readable.
//!
//! Occurrences are kept by episodes data file as passage rows were (an update clears the rows of files no longer
//! current and writes those of new ones, [`super::Progress`] resuming an interrupted one), so a table rewrite never
//! touches a vector: its texts stay. A text goes once no occurrence names it, in the update that cleared its last
//! one (and, for one an interrupted update left, the nightly tidy). Texts are written before the occurrences that
//! name them.
//!
//! Kept beside the first layout (`AMPUP_MEMORY_PASSAGE_DEDUPE`): `on` reads this one for each scope once its
//! first build is done (its `files` part is written), and the first until then; otherwise the first is read.

use super::*;

const LAYOUT_V2: &str = "passages-v2";

/// Whether this layout is built, and read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Off,
    Build,
    On,
}

/// `AMPUP_MEMORY_PASSAGE_DEDUPE`: `build` (kept up to date beside the first layout, not read), `on` (read once
/// built), anything else off.
pub fn mode() -> Mode {
    match std::env::var("AMPUP_MEMORY_PASSAGE_DEDUPE")
        .unwrap_or_default()
        .trim()
    {
        "build" => Mode::Build,
        "on" | "1" | "true" => Mode::On,
        _ => Mode::Off,
    }
}

/// The directory name of this layout's index, as [`super::dir_name`] names the first.
pub fn dir_name(store: &Store) -> String {
    super::dir_name(store).replacen(LAYOUT, LAYOUT_V2, 1)
}

pub fn dir_uri(store: &Store, scope: &Scope) -> String {
    format!(
        "{}/{}/{}",
        store.index_base().trim_end_matches('/'),
        scope.namespace(),
        dir_name(store)
    )
}

pub fn config(store: &Store) -> search::IndexConfig {
    let mut c = super::config(store);
    c.layout = LAYOUT_V2.into();
    c.dir = dir_name(store);
    c
}

pub(super) fn uri(store: &Store, scope: &Scope, part: &str) -> String {
    format!("{}/{part}.lance", dir_uri(store, scope))
}

/// `key IN (...)`; keys are hex.
pub(super) fn key_list(keys: &[String]) -> String {
    let list: Vec<String> = keys.iter().map(|k| lit(k)).collect();
    format!("`key` IN ({})", list.join(", "))
}

/// One occurrence of a text, as reads decode it: its data file, its text's key, and the passage without its text.
pub(super) struct Occ {
    pub file: String,
    pub key: String,
    pub passage: Passage,
}

pub(super) const OCC_COLUMNS: &[&str] = &[
    "data_file",
    "episode_id",
    "source",
    "source_kind",
    "chunk",
    "occurred_at",
    "about",
    "key",
];

/// Occurrences read from the index, by row id (`AMPUP_MEMORY_INDEX_PASSAGE_OCC_ROWS`): a few hundred bytes each.
static OCC_ROWS: std::sync::LazyLock<search::rows::RowCache<Occ>> =
    std::sync::LazyLock::new(|| {
        search::rows::RowCache::new(search::index_knob("PASSAGE_OCC_ROWS", 200_000))
    });

/// Texts read from the index, by row id, as (key, text): as many as the first layout's rows
/// (`AMPUP_MEMORY_INDEX_PASSAGE_ROWS`), which a server reading this layout no longer fills.
static TEXT_ROWS: std::sync::LazyLock<search::rows::RowCache<(String, String)>> =
    std::sync::LazyLock::new(|| {
        search::rows::RowCache::new(search::index_knob("PASSAGE_ROWS", ROWS_MAX))
    });

pub(super) fn decode_occ(b: &RecordBatch) -> Vec<Occ> {
    let s = |n: &str| crate::strings(b, n);
    let (file, id, source, kind, key) = (
        s("data_file"),
        s("episode_id"),
        s("source"),
        s("source_kind"),
        s("key"),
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
            Occ {
                file: file[i].clone(),
                key: key[i].clone(),
                passage: Passage {
                    episode_id: id[i].clone(),
                    chunk: chunk.value(i),
                    source: source[i].clone(),
                    source_kind: kind[i].clone(),
                    occurred_at: at.value(i),
                    about: ids,
                    text: String::new(),
                },
            }
        })
        .collect()
}

fn decode_text(b: &RecordBatch) -> Vec<(String, String)> {
    crate::strings(b, "key")
        .into_iter()
        .zip(crate::strings(b, "text"))
        .collect()
}

/// Rows held in memory, for the memory log: (texts, occurrences).
pub fn held() -> (usize, usize) {
    (TEXT_ROWS.len(), OCC_ROWS.len())
}

pub(super) fn clear_rows() {
    TEXT_ROWS.clear();
    OCC_ROWS.clear();
}

/// The texts rows `ids` of `texts`, as (key, text).
pub(super) async fn text_rows(texts: &Dataset, ids: &[u64]) -> Result<Vec<Arc<(String, String)>>> {
    TEXT_ROWS
        .get(texts, ids, &["key", "text"], |b| Ok(decode_text(b)))
        .await
}

/// Every occurrence of these keys in `occ`, by key, newest first (then by episode and chunk).
pub(super) async fn occurrences_of(
    occ: &Dataset,
    keys: &[String],
) -> Result<HashMap<String, Vec<Arc<Occ>>>> {
    let mut out: HashMap<String, Vec<Arc<Occ>>> = HashMap::new();
    let parts: Vec<Vec<String>> = keys.chunks(500).map(<[String]>::to_vec).collect();
    use futures::StreamExt;
    let found: Vec<Result<Vec<Arc<Occ>>>> = futures::stream::iter(parts)
        .map(|keys| async move {
            let mut scan = occ.scan();
            scan.filter(&key_list(&keys))?;
            let ids: Vec<u64> = search::rows::ids(scan)
                .await?
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            OCC_ROWS
                .get(occ, &ids, OCC_COLUMNS, |b| Ok(decode_occ(b)))
                .await
        })
        .buffer_unordered(4)
        .collect()
        .await;
    for rows in found {
        for o in rows? {
            out.entry(o.key.clone()).or_default().push(o);
        }
    }
    for v in out.values_mut() {
        v.sort_by(|a, b| {
            b.passage
                .occurred_at
                .cmp(&a.passage.occurred_at)
                .then(a.passage.episode_id.cmp(&b.passage.episode_id))
                .then(a.passage.chunk.cmp(&b.passage.chunk))
        });
    }
    Ok(out)
}

/// The texts of these keys, by key.
pub(super) async fn texts_of(texts: &Dataset, keys: &[String]) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    for part in keys.chunks(500) {
        let mut scan = texts.scan();
        scan.filter(&key_list(part))?;
        let ids: Vec<u64> = search::rows::ids(scan)
            .await?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        for r in text_rows(texts, &ids).await? {
            out.insert(r.0.clone(), r.1.clone());
        }
    }
    Ok(out)
}

/// The keys of the texts occurrences that `filter` keeps hold, when they are at most `max` rows; None when there are
/// more (the texts are then filtered after the scan).
pub(super) async fn keys_where(
    occ: &Dataset,
    filter: &str,
    max: usize,
) -> Result<Option<HashSet<String>>> {
    let mut scan = occ.scan();
    scan.filter(filter)?
        .project(&["key"])?
        .limit(Some(max as i64 + 1), None)?;
    let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
    let rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
    if rows > max {
        return Ok(None);
    }
    Ok(Some(
        batches
            .iter()
            .flat_map(|b| crate::strings(b, "key"))
            .collect(),
    ))
}

/// Whether reads of the scope use this layout: it is on, and its first build is done.
pub async fn reads(store: &Store, scope: &Scope) -> Result<bool> {
    Ok(mode() == Mode::On && open(&uri(store, scope, "files")).await?.is_some())
}
