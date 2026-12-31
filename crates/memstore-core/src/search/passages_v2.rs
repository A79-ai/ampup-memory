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
//! Built beside the first layout (`AMPUP_MEMORY_PASSAGE_DEDUPE`): `build` keeps both up to date and reads the
//! first, `on` reads this one for each scope once its first build is done (its `files` part is written), and the
//! first until then.

use super::*;

const LAYOUT_V2: &str = "passages-v2";
/// An update of this layout writes for at most this long, then
/// leaves the rest to the next: the scope's index turn is held meanwhile, and the first layout's update waits for
/// it, so a first build of a large scope goes a part at a time between them.
const BUDGET_SECS: u64 = 120;

/// Whether this layout is built, and read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Off,
    Build,
    On,
}

/// `AMPUP_MEMORY_PASSAGE_DEDUPE`: `build` (kept up to date beside the first layout, not read), `on` (read once
/// built), else off.
pub fn mode() -> Mode {
    match crate::settings::PASSAGE_DEDUPE.get() {
        "build" => Mode::Build,
        "on" => Mode::On,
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

/// A text's key: the first 16 bytes of its SHA-256, in hex.
pub(super) fn key(text: &str) -> String {
    crate::auth::hex(&search::text_hash(text))
}

fn texts_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("key", DataType::Utf8, false),
        Field::new("text", DataType::Utf8, false),
        search::vec_field(),
    ]))
}

fn occ_schema() -> Arc<Schema> {
    let s = |n: &str| Field::new(n, DataType::Utf8, false);
    Arc::new(Schema::new(vec![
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
        s("key"),
    ]))
}

/// `key IN (...)`; keys are hex.
pub(super) fn key_list(keys: &[String]) -> String {
    let list: Vec<String> = keys.iter().map(|k| lit(k)).collect();
    format!("`key` IN ({})", list.join(", "))
}

/// One occurrence of a text, as reads decode it: its place, its text's key, and the passage without its text.
pub(super) struct Occ {
    pub at: Place,
    pub key: String,
    pub passage: Passage,
}

/// What reads take of an occurrence: its source's kind is its source's to say ([`super::source_kind`]), so that column,
/// kept for filters, isn't read beside it.
pub(super) const OCC_COLUMNS: &[&str] = &[
    "data_file",
    "commit_id",
    "episode_id",
    "source",
    "chunk",
    "occurred_at",
    "about",
    "key",
];

/// Occurrences read from the index, by row id (200,000 at 512 bytes, or 1% of the container's memory if that is
/// less): a few hundred bytes each.
static OCC_ROWS: std::sync::LazyLock<search::rows::RowCache<Occ>> =
    std::sync::LazyLock::new(|| {
        let (rows, bytes) = search::rows_cap(200_000, 512, 0.01);
        search::rows::RowCache::new(rows, bytes, |o| {
            o.at.file.len() + o.key.len() + passage_bytes(&o.passage)
        })
    });

/// Scopes whose last update of this layout stopped at its budget with chunks left (see [`unfinished`]).
static UNFINISHED: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Whether this process's last update of the scope's index of this layout left chunks for the next: the scope has
/// work left though nothing new was committed to it, so a worker goes over it again rather than leaving it settled.
pub fn unfinished(scope: &Scope) -> bool {
    UNFINISHED.lock().unwrap().contains(&scope.namespace())
}

/// Texts read from the index, by row id, as (key, text): as many as the first layout's rows ([`passage_rows_cap`]),
/// which a server reading this layout no longer fills.
static TEXT_ROWS: std::sync::LazyLock<search::rows::RowCache<(String, String)>> =
    std::sync::LazyLock::new(|| {
        let (rows, bytes) = passage_rows_cap();
        search::rows::RowCache::new(rows, bytes, |(k, t)| k.len() + t.len() + 112)
    });

pub(super) fn decode_occ(b: &RecordBatch) -> Vec<Occ> {
    let s = |n: &str| crate::strings(b, n);
    let (file, id, source, key) = (s("data_file"), s("episode_id"), s("source"), s("key"));
    let commit = s("commit_id");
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
                at: Place {
                    file: file[i].clone(),
                    row: super::identity("", &id[i], &commit[i]),
                },
                key: key[i].clone(),
                passage: Passage {
                    episode_id: id[i].clone(),
                    chunk: chunk.value(i),
                    source: source[i].clone(),
                    source_kind: super::source_kind(&source[i]),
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

/// The bytes of [`held`]'s texts and occurrences.
pub fn held_bytes() -> (usize, usize) {
    (TEXT_ROWS.bytes(), OCC_ROWS.bytes())
}

pub(super) fn clear_rows() {
    TEXT_ROWS.clear();
    OCC_ROWS.clear();
}

/// The texts rows `ids` of `texts`, as (key, text).
pub(super) async fn text_rows(texts: &Dataset, ids: &[u64]) -> Result<Vec<Arc<(String, String)>>> {
    Ok(text_rows_counted(texts, ids).await?.0)
}

/// [`text_rows`], with how many were taken from `texts` (not in memory).
pub(super) async fn text_rows_counted(
    texts: &Dataset,
    ids: &[u64],
) -> Result<(Vec<Arc<(String, String)>>, usize)> {
    TEXT_ROWS
        .get_counted(texts, ids, &["key", "text"], |b| Ok(decode_text(b)))
        .await
}

/// Of the texts rows `ids` of `texts`, those in memory now, by row id, as (key, text); nothing is read.
pub(super) fn texts_in_memory(texts: &Dataset, ids: &[u64]) -> HashMap<u64, Arc<(String, String)>> {
    TEXT_ROWS.in_memory(texts, ids)
}

/// The keys of the texts rows `ids` of `texts`, in order: their keys only, never their texts, and nothing kept.
pub(super) async fn keys_of_rows(texts: &Dataset, ids: &[u64]) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let b = search::rows::take(texts, ids, &["key"]).await?;
    let keys = crate::strings(&b, "key");
    anyhow::ensure!(
        keys.len() == ids.len(),
        "took {} text keys for {} ids",
        keys.len(),
        ids.len()
    );
    Ok(keys)
}

/// The occurrences of these keys in `occ` that `filter` keeps (every one without it), by key, newest first (then by
/// episode and chunk), with how many occurrence rows were taken from `occ` (not in memory). The filter only spares
/// rows no place of which could be shown: what it keeps is checked as any row is.
pub(super) async fn occurrences_of(
    occ: &Dataset,
    keys: &[String],
    filter: Option<&str>,
) -> Result<(HashMap<String, Vec<Arc<Occ>>>, usize)> {
    let mut out: HashMap<String, Vec<Arc<Occ>>> = HashMap::new();
    let parts: Vec<Vec<String>> = keys.chunks(500).map(<[String]>::to_vec).collect();
    use futures::StreamExt;
    let found: Vec<Result<(Vec<Arc<Occ>>, usize)>> = futures::stream::iter(parts)
        .map(|keys| async move {
            let mut scan = occ.scan();
            let of_keys = key_list(&keys);
            scan.filter(&match filter {
                Some(f) => format!("({of_keys}) AND ({f})"),
                None => of_keys,
            })?;
            let ids: Vec<u64> = search::rows::ids(scan)
                .await?
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            OCC_ROWS
                .get_counted(occ, &ids, OCC_COLUMNS, |b| Ok(decode_occ(b)))
                .await
        })
        .buffer_unordered(4)
        .collect()
        .await;
    let mut taken = 0;
    for rows in found {
        let (rows, n) = rows?;
        taken += n;
        for o in rows {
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
    Ok((out, taken))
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
/// more (the texts are then filtered after the scan). The rows are counted first, by the occurrences' indexes, so a
/// filter over `max` reads no keys.
pub(super) async fn keys_where(
    occ: &Dataset,
    filter: &str,
    max: usize,
) -> Result<Option<HashSet<String>>> {
    if occ.count_rows(Some(filter.to_string())).await? > max {
        return Ok(None);
    }
    let mut scan = occ.scan();
    scan.filter(filter)?.project(&["key"])?.limit(
        Some(i64::try_from(max).unwrap_or(i64::MAX).saturating_add(1)),
        None,
    )?;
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

/// The texts rows a search is restricted to: their row ids, and the same as the mask a scan is given.
pub(super) struct Among {
    pub rows: HashSet<u64>,
    pub mask: lance::dataset::scanner::RowAddrMask,
}

/// The rows of `texts` holding these keys, for a search of those texts alone: one scan by the texts' key index, the
/// keys handed to it as an expression rather than a statement to parse.
pub(super) async fn among(texts: &Dataset, keys: &HashSet<String>) -> Result<Among> {
    use datafusion::prelude::{col, lit};
    let rows: HashSet<u64> = if keys.is_empty() {
        HashSet::new()
    } else {
        let mut scan = texts.scan();
        scan.filter_expr(col("key").in_list(keys.iter().map(|k| lit(k.as_str())).collect(), false));
        search::rows::ids(scan)
            .await?
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    };
    let mask = lance::dataset::scanner::RowAddrMask::from_allowed(
        lance::dataset::scanner::RowAddrTreeMap::from_iter(rows.iter().copied()),
    );
    Ok(Among { rows, mask })
}

/// The keys `occ`'s rows of these data files name.
async fn keys_of_files(occ: &Dataset, files: &[String]) -> Result<HashSet<String>> {
    let mut out = HashSet::new();
    for part in files.chunks(500) {
        let mut scan = occ.scan();
        scan.filter(&search::in_list(part))?.project(&["key"])?;
        let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
        out.extend(batches.iter().flat_map(|b| crate::strings(b, "key")));
    }
    Ok(out)
}

/// Delete the texts of `keys` that no occurrence names any more (written or staged). Returns how many went.
async fn drop_orphans(t_uri: &str, o_uri: &str, keys: HashSet<String>) -> Result<usize> {
    if keys.is_empty() {
        return Ok(0);
    }
    let Some(texts) = open(t_uri).await? else {
        return Ok(0);
    };
    let keys: Vec<String> = keys.into_iter().collect();
    let mut named: HashSet<String> = HashSet::new();
    if let Some(o) = open(o_uri).await? {
        for part in keys.chunks(500) {
            let mut scan = o.scan();
            scan.filter(&key_list(part))?.project(&["key"])?;
            let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
            named.extend(batches.iter().flat_map(|b| crate::strings(b, "key")));
        }
    }
    let orphans: Vec<String> = keys.into_iter().filter(|k| !named.contains(k)).collect();
    delete_texts(&texts, t_uri, &orphans).await?;
    Ok(orphans.len())
}

async fn delete_texts(texts: &Dataset, t_uri: &str, keys: &[String]) -> Result<()> {
    for part in keys.chunks(500) {
        search::retrying(&format!("drop texts of {t_uri}"), || {
            let d = texts.clone();
            let filter = key_list(part);
            async move { Ok(search::at_newest(d).await?.delete(&filter).await?) }
        })
        .await?;
    }
    Ok(())
}

/// Delete every text no occurrence names (left by an update interrupted between clearing occurrences and dropping
/// their texts). Returns how many went.
async fn drop_all_orphans(t_uri: &str, o_uri: &str) -> Result<usize> {
    let Some(texts) = open(t_uri).await? else {
        return Ok(0);
    };
    let keys = |d: Dataset| async move {
        let batches: Vec<RecordBatch> = d
            .scan()
            .project(&["key"])?
            .try_into_stream()
            .await?
            .try_collect()
            .await?;
        anyhow::Ok(
            batches
                .iter()
                .flat_map(|b| crate::strings(b, "key"))
                .collect::<HashSet<String>>(),
        )
    };
    let named = match open(o_uri).await? {
        Some(o) => keys(o).await?,
        None => HashSet::new(),
    };
    let orphans: Vec<String> = keys(texts.clone())
        .await?
        .into_iter()
        .filter(|k| !named.contains(k))
        .collect();
    delete_texts(&texts, t_uri, &orphans).await?;
    Ok(orphans.len())
}

/// The vectors the first layout's index holds of `wanted` texts, read from its rows of `episodes`: the first
/// layout is updated before this one, so a text new here was mostly embedded there already.
async fn first_layout_vectors(
    first: Option<&Dataset>,
    episodes: &[String],
    wanted: &HashSet<&String>,
) -> HashMap<String, Vec<f32>> {
    let mut out = HashMap::new();
    let Some(d) = first else {
        return out;
    };
    for part in episodes.chunks(500) {
        let list: Vec<String> = part.iter().map(|e| lit(e)).collect();
        let read = async {
            let mut scan = d.scan();
            scan.filter(&format!("`episode_id` IN ({})", list.join(", ")))?
                .project(&["text", "vec"])?;
            let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
            anyhow::Ok(batches)
        };
        let batches = match read.await {
            Ok(b) => b,
            Err(e) => {
                eprintln!(
                    "memstore: {}: known vectors not read ({e:#}); embedding those texts",
                    d.uri()
                );
                return out;
            }
        };
        for b in &batches {
            let t = b.column(0).as_string::<i32>();
            let v = b.column(1).as_fixed_size_list();
            for i in 0..b.num_rows() {
                let text = t.value(i);
                if wanted.contains(&text.to_string()) && !out.contains_key(text) {
                    let row = v.value(i);
                    let f = row.as_primitive::<arrow_array::types::Float32Type>();
                    out.insert(text.to_string(), f.values().to_vec());
                }
            }
        }
    }
    out
}

fn texts_batch(rows: &[(String, String, Vec<f32>)]) -> Result<RecordBatch> {
    let vec: ArrayRef = Arc::new(FixedSizeListArray::try_new(
        Arc::new(Field::new("item", DataType::Float32, true)),
        search::dims(),
        Arc::new(Float32Array::from(
            rows.iter()
                .flat_map(|r| r.2.iter().copied())
                .collect::<Vec<f32>>(),
        )),
        None,
    )?);
    Ok(RecordBatch::try_new(
        texts_schema(),
        vec![
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| &r.0))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| &r.1))),
            vec,
        ],
    )?)
}

/// Occurrence rows: (data file, commit, passage, key).
fn occ_batch(rows: &[(String, String, Passage, String)]) -> Result<RecordBatch> {
    let col = |f: fn(&(String, String, Passage, String)) -> &str| -> ArrayRef {
        Arc::new(StringArray::from_iter_values(rows.iter().map(f)))
    };
    let mut about = ListBuilder::new(StringBuilder::new());
    for (_, _, p, _) in rows {
        for a in &p.about {
            about.values().append_value(a);
        }
        about.append(true);
    }
    Ok(RecordBatch::try_new(
        occ_schema(),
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
            col(|r| &r.3),
        ],
    )?)
}

/// The keys `texts` holds of these.
async fn keys_held(texts: Option<&Dataset>, keys: &[String]) -> Result<HashSet<String>> {
    let mut out = HashSet::new();
    let Some(t) = texts else {
        return Ok(out);
    };
    for part in keys.chunks(500) {
        let mut scan = t.scan();
        scan.filter(&key_list(part))?.project(&["key"])?;
        let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
        out.extend(batches.iter().flat_map(|b| crate::strings(b, "key")));
    }
    Ok(out)
}

/// Bring the scope's index of this layout up to date, as [`super::update`] does the first's: clear the occurrences
/// of files no longer current, write those of files it doesn't hold (each text it doesn't hold yet written first,
/// with the first layout's vector for it when that has one), drop the texts no occurrence names any more, rebuild
/// the indexes, then mark the files. Writes for at most [`BUDGET_SECS`] and leaves the rest to the next update
/// (nothing marked meanwhile, so reads keep to the first layout until the first build is done). Returns
/// (occurrences written, files marked, texts embedded).
pub async fn update(store: &Store, scope: &Scope) -> Result<(usize, usize, usize)> {
    search::dropping::may_write(store, scope).await?;
    crate::workspace::check_index(store, scope).await?;
    // Named in a memory jump's line while it runs ([`crate::running`]), each step as it starts.
    let running = crate::running::running(format!("deduplicated passage index of {scope}: update"));
    UNFINISHED.lock().unwrap().remove(&scope.namespace());
    let started = std::time::Instant::now();
    let budget = std::time::Duration::from_secs(crate::settings::fixed(
        "passage_dedupe_budget_secs",
        BUDGET_SECS,
    ));
    let heads = store.branch_heads(scope).await?;
    let (t_uri, o_uri, f_uri) = (
        uri(store, scope, "texts"),
        uri(store, scope, "occurrences"),
        uri(store, scope, "files"),
    );
    let dir = dir_uri(store, scope);
    let held = match open(&f_uri).await? {
        Some(f) => search::covered(&f).await?,
        None => HashSet::new(),
    };
    let files = store.episode_files(scope).await?;
    let current: HashSet<&String> = files.keys().collect();
    let fresh: Vec<(&String, &Arc<Vec<RecordBatch>>)> =
        files.iter().filter(|(k, _)| !held.contains(*k)).collect();
    let parts = [("texts", t_uri.clone()), ("occurrences", o_uri.clone())];
    let mut progress = search::Progress::load(&dir).await?;
    progress.roll_back(&parts).await?;
    let resumed: usize = fresh.iter().map(|(k, _)| progress.written(k)).sum();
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
    // Rows of files about to be added are cleared too when no recorded chunk wrote any (rows of a chunk not recorded
    // since one was are undone by the roll back above), so a crashed update is redone cleanly.
    if staged.is_empty() {
        clear.extend(fresh.iter().map(|(k, _)| (*k).clone()));
    }
    let replaced = &clear[..stale];
    let carrying = staged.is_empty() && !replaced.is_empty() && !fresh.is_empty();
    // Collect keys from both sets before either is cleared. Only texts left unnamed after
    // the carry and all new writes are orphans.
    let mut gone = HashSet::new();
    let mut before = None;
    // Whether the marks of the replaced files stay until the new ones land, for a rewrite's record.
    let mut recorded = false;
    if !clear.is_empty()
        && let Some(o) = open(&o_uri).await?
    {
        gone = keys_of_files(&o, &clear).await?;
        // A carry clears the rows of the files about to be added itself, or carries them where they are
        // ([`super::carry`]).
        let now = if carrying {
            before = Some(o);
            &[][..]
        } else {
            &clear[..]
        };
        if !now.is_empty() {
            recorded = super::settle(
                (store, scope),
                &dir,
                &files,
                &held,
                &progress,
                (&o_uri, now),
            )
            .await?;
        }
        let marks = (!recorded).then_some(f_uri.as_str());
        clear_files(&o_uri, marks, now).await?;
    }
    static CHECKED: std::sync::LazyLock<Mutex<HashSet<String>>> =
        std::sync::LazyLock::new(Default::default);
    if CHECKED.lock().unwrap().insert(o_uri.clone()) {
        running.step(format!(
            "deduplicated passage index of {scope}: rows written twice"
        ));
        for (u, key) in [(&o_uri, search::PASSAGE_KEY), (&t_uri, &["key"][..])] {
            if let Some(mut d) = open(u).await? {
                search::dropping::may_write(store, scope).await?;
                search::drop_duplicates(&mut d, key).await?;
            }
        }
    }
    if fresh.is_empty() && stale == 0 {
        running.step(format!(
            "deduplicated passage index of {scope}: old versions"
        ));
        let now = clear_unlisted(store, scope).await?;
        record_coverage(store, scope, heads).await?;
        for (ds, name) in now.iter().zip(["texts", "occurrences", "files"]) {
            if let Some(ds) = ds {
                search::drop_old_versions_idle(ds, &dir, name).await;
            }
        }
        return Ok((0, 0, 0));
    }
    running.step(format!("deduplicated passage index of {scope}: write"));
    let total: usize = fresh
        .iter()
        .flat_map(|(_, b)| b.iter())
        .map(|b| b.num_rows())
        .sum();
    let first = open(&super::uri(store, scope, "passages")).await?;
    let (mut n_out, mut n_embedded, mut n_reused, mut n_episodes) = (0, 0, 0, 0);
    let keep: HashMap<&String, HashSet<usize>> =
        fresh.iter().map(|(k, b)| (*k, passage_rows(b))).collect();
    let mut at: HashMap<&String, usize> = fresh
        .iter()
        .map(|(k, _)| (*k, progress.written(k)))
        .collect();
    let chunks = search::chunks(
        fresh.iter().map(|(k, b)| (*k, b.as_slice())),
        |k| progress.written(k),
        (search::chunk_rows() / 4).max(1),
    );
    // A version a newer one retired is left out, as the first layout leaves it ([`super::drop_episodes`]).
    let vis = store.visibility(scope, crate::MAIN).await?;
    let retired = vis.superseded();
    let fresh_keys: Vec<&String> = fresh.iter().map(|(k, _)| *k).collect();
    let mut carried = HashSet::new();
    if before.is_some() {
        running.step(format!(
            "deduplicated passage index of {scope}: carry from {} replaced files",
            replaced.len()
        ));
        let c = super::carry(
            &o_uri,
            &f_uri,
            replaced,
            &fresh_keys,
            super::carry_targets(&fresh, &keep, retired),
        )
        .await?;
        record_carry(&mut progress, &parts, &clear, c.written).await?;
        let under = |f: &str, r: &super::Row| c.rows.contains(&super::placed_in(f, r));
        recorded =
            super::rewritten::settle((store, scope), &dir, &files, &held, replaced, Some(&under))
                .await?;
        let marks = (!recorded).then_some(f_uri.as_str());
        clear_files(&o_uri, marks, replaced).await?;
        eprintln!(
            "memstore: deduplicated passage index of {}: carried {} occurrences of {} episodes from {} replaced files \
             to {} new ones",
            scope.namespace(),
            c.written,
            c.rows.len(),
            replaced.len(),
            fresh.len()
        );
        carried = c.rows;
    } else if progress.carried() {
        carried = super::present(open(&o_uri).await?.as_ref(), &fresh_keys).await?;
    }
    let n_chunks = chunks.len();
    // Chunks written by this update: one with every row carried costs nothing and doesn't count, so an update
    // always writes at least one chunk that has rows to write.
    let mut worked = 0;
    for (n, chunk) in chunks.into_iter().enumerate() {
        if worked > 0 && started.elapsed() >= budget {
            eprintln!(
                "memstore: deduplicated passage index of {}: {} of {n_chunks} chunks left for the next update",
                scope.namespace(),
                n_chunks - n
            );
            UNFINISHED.lock().unwrap().insert(scope.namespace());
            return Ok((n_out, 0, n_embedded));
        }
        search::dropping::may_write(store, scope).await?;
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
                            && !super::was_carried(&carried, k, r)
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
        let mut out: Vec<(String, String, Passage, String)> = vec![];
        for (file, r) in &rows {
            let Some(body) = bodies.get(&r.id) else {
                continue;
            };
            for (i, text) in chunks_with(&String::from_utf8_lossy(body), store.chunking())
                .into_iter()
                .enumerate()
            {
                let k = key(&text);
                out.push((
                    file.clone(),
                    r.commit.clone(),
                    passage(r, i as i32, text),
                    k,
                ));
            }
        }
        // The texts not held yet, once each.
        let mut new: HashMap<String, &String> = HashMap::new();
        {
            let keys: Vec<String> = out
                .iter()
                .map(|r| r.3.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let have = keys_held(open(&t_uri).await?.as_ref(), &keys).await?;
            for r in &out {
                if !have.contains(&r.3) {
                    new.entry(r.3.clone()).or_insert(&r.2.text);
                }
            }
        }
        let wanted: HashSet<&String> = new.values().copied().collect();
        let episodes: Vec<String> = out
            .iter()
            .filter(|r| new.contains_key(&r.3))
            .map(|r| r.2.episode_id.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let known = first_layout_vectors(first.as_ref(), &episodes, &wanted).await;
        let missing: Vec<String> = wanted
            .iter()
            .filter(|t| !known.contains_key(**t))
            .map(|t| (*t).clone())
            .collect();
        let mut embedded: HashMap<String, Vec<f32>> = HashMap::new();
        for part in missing.chunks(4096) {
            embedded.extend(search::hot::for_index(store, scope, part.to_vec()).await?);
        }
        let new_rows: Vec<(String, String, Vec<f32>)> = new
            .iter()
            .map(|(k, t)| {
                let v = known.get(*t).or_else(|| embedded.get(*t)).unwrap().clone();
                (k.clone(), (*t).clone(), v)
            })
            .collect();
        // Texts first: an occurrence never names a text that isn't there.
        let mut batches = vec![];
        for part in new_rows.chunks(2048) {
            batches.push(texts_batch(part)?);
        }
        // Reading and embedding take long: asked again right before the write.
        search::dropping::may_write(store, scope).await?;
        append(&t_uri, batches, texts_schema()).await?;
        let mut batches = vec![];
        for part in out.chunks(4096) {
            batches.push(occ_batch(part)?);
        }
        append(&o_uri, batches, occ_schema()).await?;
        let through = search::through(&chunk, |k| progress.written(k));
        progress.record(&through, &parts).await?;
        worked += 1;
        n_out += out.len();
        n_embedded += missing.len();
        n_reused += known.len();
        n_episodes += chunk.iter().map(|(_, b)| b.num_rows()).sum::<usize>();
        eprintln!(
            "memstore: deduplicated passage index of {}: wrote {} of {total} episodes ({n_out} occurrences, \
             {} new texts: {n_reused} vectors from the first layout, {n_embedded} embedded)",
            scope.namespace(),
            resumed + n_episodes,
            n_reused + n_embedded,
        );
    }
    running.step(format!(
        "deduplicated passage index of {scope}: texts' indexes"
    ));
    if let Some(mut ds) = open(&t_uri).await? {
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
            search::build_index(
                &mut ds,
                &["vec"],
                IndexType::Vector,
                "vec",
                &search::vec_index(rows),
            )
            .await?;
        }
        search::build_index(
            &mut ds,
            &["key"],
            IndexType::BTree,
            "key",
            &ScalarIndexParams::for_builtin(BuiltinIndexType::BTree),
        )
        .await?;
        running.step(format!(
            "deduplicated passage index of {scope}: texts' compaction"
        ));
        search::tidy(&mut ds, search::Tidy::Update).await?;
    }
    running.step(format!(
        "deduplicated passage index of {scope}: occurrences' indexes"
    ));
    if let Some(mut ds) = open(&o_uri).await? {
        for (col, kind, index_type) in [
            ("data_file", BuiltinIndexType::BTree, IndexType::BTree),
            ("episode_id", BuiltinIndexType::BTree, IndexType::BTree),
            ("occurred_at", BuiltinIndexType::BTree, IndexType::BTree),
            ("key", BuiltinIndexType::BTree, IndexType::BTree),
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
    // Occurrences are all written: the texts the cleared ones named and no other does go.
    running.step(format!(
        "deduplicated passage index of {scope}: orphans, marks and old versions"
    ));
    let dropped = drop_orphans(&t_uri, &o_uri, gone).await?;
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
        super::clear_keys(&f_uri, true, replaced).await?;
    }
    progress.clear().await?;
    let now = clear_unlisted(store, scope).await?;
    super::supersede(store, scope);
    record_coverage(store, scope, heads).await?;
    for (ds, name) in now.iter().zip(["texts", "occurrences", "files"]) {
        if let Some(ds) = ds {
            search::drop_old_versions(ds, &dir, name).await;
        }
    }
    eprintln!(
        "memstore: deduplicated passage index of {}: {} files marked, {n_out} occurrences written, {dropped} texts \
         no occurrence names dropped, in {} s",
        scope.namespace(),
        fresh.len(),
        started.elapsed().as_secs()
    );
    Ok((n_out, fresh.len(), n_embedded))
}

/// Delete the occurrences of data files the table doesn't have ([`search::unlisted`]), and the texts only they named. A
/// text no occurrence ever named goes with the nightly tidy ([`drop_all_orphans`]). Returns the parts as they are then:
/// `texts`, `occurrences` and `files`.
async fn clear_unlisted(store: &Store, scope: &Scope) -> Result<[Option<Dataset>; 3]> {
    let [texts, rows, marks] =
        ["texts", "occurrences", "files"].map(|part| uri(store, scope, part));
    let now = async || anyhow::Ok([open(&texts).await?, open(&rows).await?, open(&marks).await?]);
    let parts = now().await?;
    let at = (&*dir_uri(store, scope), &parts[2]);
    let found =
        search::unlisted::find(store, scope, at, &[(&rows, &parts[1])], crate::EPISODES).await?;
    let (Some(occurrences), false) = (&parts[1], found.is_empty()) else {
        return Ok(parts);
    };
    for u in found {
        let gone = keys_of_files(occurrences, &u.files).await?;
        super::clear_keys(&u.uri, false, &u.files).await?;
        drop_orphans(&texts, &rows, gone).await?;
    }
    now().await
}

/// Take every occurrence of `ids` out of the scope's index of this layout now, and each text no occurrence names
/// any more with its vector, as [`super::drop_episodes`] does the first layout's rows. Returns the occurrences
/// deleted. The caller holds the scope's index turn.
pub async fn drop_episodes(store: &Store, scope: &Scope, ids: &[String]) -> Result<usize> {
    let (t_uri, o_uri) = (uri(store, scope, "texts"), uri(store, scope, "occurrences"));
    let Some(o) = open(&o_uri).await? else {
        return Ok(0);
    };
    let before = o.count_rows(None).await?;
    let mut keys = HashSet::new();
    let mut last = None;
    for part in ids.chunks(500) {
        let filter = format!(
            "episode_id IN ({})",
            part.iter().map(|k| lit(k)).collect::<Vec<_>>().join(", ")
        );
        let mut scan = o.scan();
        scan.filter(&filter)?.project(&["key"])?;
        let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
        keys.extend(batches.iter().flat_map(|b| crate::strings(b, "key")));
        last = Some(
            search::retrying(&format!("drop episodes from {o_uri}"), || {
                let (d, filter) = (o.clone(), filter.clone());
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
    if dropped == 0 {
        return Ok(0);
    }
    // Occurrences first, then their texts: a reader between the two only misses a hit.
    drop_orphans(&t_uri, &o_uri, keys).await?;
    // Copies of the texts' files the deletes emptied go now.
    if let Some(t) = open(&t_uri).await? {
        search::drop_stale_copies(&t).await;
    }
    clear_rows();
    super::drop_open_of(store, scope);
    let mut versions = std::collections::BTreeMap::new();
    for (u, name) in [(&t_uri, "texts"), (&o_uri, "occurrences")] {
        if let Some(d) = open(u).await? {
            versions.insert(name.to_string(), d.version().version);
        }
    }
    search::record_tidied(&dir_uri(store, scope), versions).await?;
    Ok(dropped)
}

/// The nightly tidy of this layout's index: copies dropped, texts no occurrence names dropped, both parts tidied.
pub async fn tidy_night(store: &Store, scope: &Scope) -> Result<(usize, usize, usize)> {
    search::dropping::may_write(store, scope).await?;
    let dir = dir_uri(store, scope);
    if !search::Progress::load(&dir).await?.files().is_empty() {
        return Ok((0, 0, 0));
    }
    let (t_uri, o_uri) = (uri(store, scope, "texts"), uri(store, scope, "occurrences"));
    let (mut merged, mut compacted, mut dropped) = (0, 0, 0);
    if let Some(mut o) = open(&o_uri).await? {
        dropped += search::drop_duplicates(&mut o, search::PASSAGE_KEY).await?;
    }
    if let Some(mut t) = open(&t_uri).await? {
        dropped += search::drop_duplicates(&mut t, &["key"]).await?;
    }
    dropped += drop_all_orphans(&t_uri, &o_uri).await?;
    let mut versions = std::collections::BTreeMap::new();
    for (u, name) in [(&t_uri, "texts"), (&o_uri, "occurrences")] {
        if let Some(mut ds) = open(u).await? {
            let (m, c) = search::tidy(&mut ds, search::Tidy::Night).await?;
            merged += m;
            compacted += usize::from(c);
        }
        if let Some(d) = open(u).await? {
            versions.insert(name.to_string(), d.version().version);
        }
    }
    if merged + compacted + dropped > 0 {
        super::supersede(store, scope);
        search::record_tidied(&dir, versions).await?;
    }
    Ok((merged, compacted, dropped))
}

async fn record_coverage(
    store: &Store,
    scope: &Scope,
    heads: std::collections::BTreeMap<String, Vec<String>>,
) -> Result<()> {
    let mut versions = std::collections::BTreeMap::new();
    for part in ["texts", "occurrences", "files"] {
        if let Some(d) = open(&uri(store, scope, part)).await? {
            versions.insert(part.to_string(), d.version().version);
        }
    }
    search::record_coverage(&dir_uri(store, scope), heads, versions, config(store)).await
}

/// Whether reads of the scope use this layout: it is on, and its first build is done.
pub async fn reads(store: &Store, scope: &Scope) -> Result<bool> {
    Ok(mode() == Mode::On && open(&uri(store, scope, "files")).await?.is_some())
}

/// How many rows of the scope's index of this layout hold `needle` (letters and digits): (texts holding it,
/// occurrences naming those texts). For checks that a text is held once, and gone with its last occurrence.
pub async fn holding(store: &Store, scope: &Scope, needle: &str) -> Result<(usize, usize)> {
    anyhow::ensure!(
        needle.chars().all(|c| c.is_ascii_alphanumeric()),
        "a needle is letters and digits"
    );
    let Some(t) = open(&uri(store, scope, "texts")).await? else {
        return Ok((0, 0));
    };
    let mut scan = t.scan();
    scan.filter(&format!("`text` LIKE '%{needle}%'"))?
        .project(&["key"])?;
    let batches: Vec<RecordBatch> = scan.try_into_stream().await?.try_collect().await?;
    let keys: Vec<String> = batches
        .iter()
        .flat_map(|b| crate::strings(b, "key"))
        .collect();
    let mut occurrences = 0;
    if let Some(o) = open(&uri(store, scope, "occurrences")).await? {
        for part in keys.chunks(500) {
            occurrences += o.count_rows(Some(key_list(part))).await?;
        }
    }
    Ok((keys.len(), occurrences))
}
