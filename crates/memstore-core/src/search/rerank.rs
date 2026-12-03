//! Exact distances for a vector index's candidates, from a copy of the part's vectors on local disk.
//!
//! A compact vector index (IVF_RQ at 1 or 2 bits a dimension, see [`super::vec_kind`]) holds a part in a fraction of
//! IVF_SQ's index cache, but ranks its candidates by an estimated distance. With `AMPUP_MEMORY_INDEX_RERANK=<n>` a
//! search asks the index for `n` times the rows it wants, scores those again by their distance from the query's
//! vector at half precision, and keeps the nearest. The half-precision vectors are a file per data fragment on local
//! disk (`AMPUP_MEMORY_INDEX_RERANK_DIR`, default the temporary directory), read a row at a time: a candidate costs
//! one 2-bytes-a-dimension read, from the page cache once read before. They are not held in process memory, and the
//! kernel drops their pages first when memory is short.
//!
//! Only the order of the candidates the index (with the search's own filter) returned changes, and how many of them
//! are kept: a row is never added. A row deleted or filtered out (retracted, closed, not the reader's) is not a
//! candidate, so no copy can bring it back. A fragment's rows never move (a row id is its fragment and offset; an
//! update writes new rows elsewhere), so its copy never goes stale: a fragment whose vector values could differ (an
//! overlay of the vector column) has a different file name. Rows of fragments the vector index doesn't cover keep
//! Lance's distance, which is exact already (a flat search of the stored vectors). A covered fragment with no copy
//! yet (after a restart, or newly indexed) keeps the index's estimates until its copy is built in the background, a
//! batch at a time, one part at a time per process: reading those rows from the table instead is the object-storage
//! read (about 1 s for 600 rows) that Lance's own refine makes for every candidate.
//!
//! Off (0) by default.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use arrow_array::{Array, Float32Array, RecordBatch, UInt64Array, cast::AsArray};
use futures::TryStreamExt;
use lance::Dataset;
use lance::index::DatasetIndexExt;
use lance::table::format::Fragment;

type F16 = <arrow_array::types::Float16Type as arrow_array::ArrowPrimitiveType>::Native;

/// How many times the rows asked for a vector search fetches from an index before scoring them again from the local
/// copy (`AMPUP_MEMORY_INDEX_RERANK`); 0, the default, is off.
pub fn factor() -> usize {
    static FACTOR: std::sync::LazyLock<usize> =
        std::sync::LazyLock::new(|| super::index_knob("RERANK", 0));
    *FACTOR
}

/// The rows a vector search on an indexed part asks its index for, to keep `k` of them.
pub fn fetch(k: usize) -> usize {
    k * factor().max(1)
}

/// Where the copies are kept (`AMPUP_MEMORY_INDEX_RERANK_DIR`): a directory per part, a file per fragment.
fn dir() -> &'static Path {
    static DIR: std::sync::LazyLock<PathBuf> = std::sync::LazyLock::new(|| {
        std::env::var_os("AMPUP_MEMORY_INDEX_RERANK_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("ampup-memory-vectors"))
    });
    &DIR
}

/// What one rerank did: candidates scored from the local copy, and those left on the index's estimate (their
/// fragment has no copy yet).
#[derive(Default, Clone, Copy, Debug)]
pub struct Reranked {
    pub local: usize,
    pub estimated: usize,
}

impl Reranked {
    /// Adds another rerank's counts.
    pub fn add(&mut self, other: Reranked) {
        self.local += other.local;
        self.estimated += other.estimated;
    }
}

impl std::fmt::Display for Reranked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.local + self.estimated == 0 {
            return Ok(());
        }
        write!(f, ", reranked {} from local vectors", self.local)?;
        if self.estimated > 0 {
            write!(
                f,
                ", {} on the index's estimate (no copy yet)",
                self.estimated
            )?;
        }
        Ok(())
    }
}

/// A stable 64-bit hash (FNV-1a): the copies' names outlive the process.
fn fnv(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in *p {
            h ^= *b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The field ids of `column` and its children (a vector column is a list of floats).
fn field_ids(ds: &Dataset, column: &str) -> Option<HashSet<i32>> {
    let f = ds.schema().field(column)?;
    let mut ids = HashSet::from([f.id]);
    let mut stack: Vec<&lance::datatypes::Field> = f.children.iter().collect();
    while let Some(c) = stack.pop() {
        ids.insert(c.id);
        stack.extend(c.children.iter());
    }
    Some(ids)
}

/// The width of `column`'s vectors.
fn dims(ds: &Dataset, column: &str) -> Option<usize> {
    match ds.schema().field(column)?.data_type() {
        arrow_schema::DataType::FixedSizeList(_, n) if n > 0 => Some(n as usize),
        _ => None,
    }
}

/// The file holding fragment `f`'s vectors: named by the part, the fragment and every file supplying its vector
/// column's values, so a fragment whose vectors could differ never reads another's copy.
fn file_of(ds: &Dataset, f: &Fragment, fields: &HashSet<i32>) -> PathBuf {
    let uri = ds.uri();
    let mut parts: Vec<Vec<u8>> = vec![];
    for d in f
        .files
        .iter()
        .filter(|d| d.fields.iter().any(|i| fields.contains(i)))
    {
        parts.push(d.path.as_bytes().to_vec());
    }
    for o in f
        .overlays
        .iter()
        .filter(|o| o.data_file.fields.iter().any(|i| fields.contains(i)))
    {
        parts.push(o.data_file.path.as_bytes().to_vec());
        parts.push(o.committed_version.to_le_bytes().to_vec());
    }
    let refs: Vec<&[u8]> = parts.iter().map(|p| p.as_slice()).collect();
    dir()
        .join(format!("{:016x}", fnv(&[uri.as_bytes()])))
        .join(format!("{}-{:016x}.f16", f.id, fnv(&refs)))
}

/// The fragments of `ds` its vector index on `column` covers, by id; none without one.
async fn covered(ds: &Dataset, fields: &HashSet<i32>) -> Result<HashSet<u64>> {
    let mut out = HashSet::new();
    for i in ds.load_indices().await?.iter() {
        if i.fields.iter().any(|f| fields.contains(f))
            && let Some(b) = &i.fragment_bitmap
        {
            out.extend(b.iter().map(u64::from));
        }
    }
    Ok(out)
}

/// Scores the candidates `ids` (row id, the index's distance) of a vector search on `ds`'s `column` again by their
/// squared L2 distance from `q` at half precision, orders them by (distance, row id) as Lance does, and keeps the
/// first `keep` (all with none). Candidates of a covered fragment with no copy yet keep the index's estimate (reading
/// them from the table would be the object-storage reads this avoids), and its copy is built in the background. Off,
/// with stable row ids (a row id then isn't a place), with nothing to score, or when the copy can't be read (logged:
/// a search never fails on it), the order is the index's.
pub async fn exact(
    ds: &Dataset,
    column: &str,
    q: &Float32Array,
    ids: &mut Vec<(u64, Option<f32>)>,
    keep: Option<usize>,
) -> Reranked {
    let done = rescore(ds, column, q, ids).await.unwrap_or_else(|e| {
        eprintln!("memstore: vector candidates left on the index's estimate: {e:#}");
        Reranked::default()
    });
    if done.local > 0 {
        ids.sort_by(|a, b| {
            a.1.unwrap_or(f32::INFINITY)
                .total_cmp(&b.1.unwrap_or(f32::INFINITY))
                .then(a.0.cmp(&b.0))
        });
    }
    if let Some(k) = keep {
        ids.truncate(k);
    }
    done
}

/// A group of reads in one fragment's copy: the copy, the fragment's physical rows, and the candidates' places in the
/// list and offsets in the fragment.
type Job = (PathBuf, usize, Vec<(usize, u64)>);
/// Candidates read one after another by one blocking task; the groups run at once.
const READ_GROUP: usize = 16;

/// [`exact`]'s distances, in place; the order is left as it was.
async fn rescore(
    ds: &Dataset,
    column: &str,
    q: &Float32Array,
    ids: &mut [(u64, Option<f32>)],
) -> Result<Reranked> {
    let mut done = Reranked::default();
    if factor() == 0 || ids.is_empty() || ds.manifest().uses_stable_row_ids() {
        return Ok(done);
    }
    let (Some(fields), Some(d)) = (field_ids(ds, column), dims(ds, column)) else {
        return Ok(done);
    };
    if q.len() != d {
        return Ok(done);
    }
    let covered = covered(ds, &fields).await?;
    let frags: HashMap<u64, &Fragment> = ds
        .manifest()
        .fragments
        .iter()
        .filter(|f| covered.contains(&f.id))
        .map(|f| (f.id, f))
        .collect();
    // Per fragment the index estimated, its candidates' places in `ids` and offsets in the fragment.
    let mut by_frag: HashMap<u64, Vec<(usize, u64)>> = HashMap::new();
    for (i, (id, _)) in ids.iter().enumerate() {
        if frags.contains_key(&(id >> 32)) {
            by_frag
                .entry(id >> 32)
                .or_default()
                .push((i, id & 0xffff_ffff));
        }
    }
    if by_frag.is_empty() {
        return Ok(done);
    }
    // In groups of [`READ_GROUP`] candidates read at once: rows not in the page cache are a disk read each, and a
    // network disk answers one in about a millisecond, so one after another would add most of a second.
    let mut jobs: Vec<Job> = vec![];
    for (frag, mut places) in by_frag {
        let f = frags[&frag];
        let (path, rows) = (file_of(ds, f, &fields), f.physical_rows.unwrap_or(0));
        places.sort_unstable_by_key(|(_, off)| *off);
        for group in places.chunks(READ_GROUP) {
            jobs.push((path.clone(), rows, group.to_vec()));
        }
    }
    let q: Arc<[f32]> = q.values().to_vec().into();
    let read = futures::future::join_all(jobs.into_iter().map(|(path, rows, places)| {
        let q = q.clone();
        tokio::task::spawn_blocking(move || {
            let n = places.len();
            match score_from_file(&path, rows, d, &q, &places) {
                Ok(Some(found)) => (found, 0),
                Ok(None) => (vec![], n),
                Err(e) => {
                    eprintln!("memstore: local vectors {} not read: {e}", path.display());
                    (vec![], n)
                }
            }
        })
    }))
    .await;
    let (mut found, mut missing) = (vec![], 0);
    for r in read {
        let (f, m) = r?;
        found.extend(f);
        missing += m;
    }
    done.local = found.len();
    done.estimated = missing;
    for (p, dist) in found {
        ids[p].1 = Some(dist);
    }
    if missing > 0 {
        build_later(ds, column);
    }
    Ok(done)
}

/// The squared L2 distances from `q` of the rows at `places`' offsets in the copy at `path`; none when there is no
/// complete copy there (a copy is renamed into place whole, so one of the wrong size is from something else).
fn score_from_file(
    path: &Path,
    rows: usize,
    d: usize,
    q: &[f32],
    places: &[(usize, u64)],
) -> std::io::Result<Option<Vec<(usize, f32)>>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let row_bytes = d * 2;
    if rows == 0 || file.metadata()?.len() != (rows * row_bytes) as u64 {
        return Ok(None);
    }
    let mut buf = vec![0u8; row_bytes];
    let mut out = Vec::with_capacity(places.len());
    for (p, off) in places.iter() {
        if *off as usize >= rows {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(off * row_bytes as u64))?;
        file.read_exact(&mut buf)?;
        let dist: f32 = buf
            .as_chunks::<2>()
            .0
            .iter()
            .zip(q)
            .map(|(h, x)| {
                let v = F16::from_le_bytes(*h).to_f32() - x;
                v * v
            })
            .sum();
        out.push((*p, dist));
    }
    Ok(Some(out))
}

/// Parts whose copies are being built now, by URI.
static BUILDING: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);
/// One part's copy is built at a time per process, so building holds a batch's memory once.
static BUILD_TURN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
/// Rows read per batch while building: 1,024 rows of 1,536 dimensions are 6 MB as read, 3 MB as written.
const BUILD_BATCH: usize = 1024;
/// The most a build's scan reads ahead of what it has written (Lance's default is gigabytes).
const BUILD_IO_BYTES: u64 = 64 << 20;

/// Builds, in the background, the copies `ds`'s vector index on `column` lacks; nothing when off or already under way.
/// Called when a search finds a covered fragment with no copy, and when a part is warmed.
pub fn build_later(ds: &Dataset, column: &str) {
    if factor() == 0 || ds.manifest().uses_stable_row_ids() {
        return;
    }
    let uri = ds.uri().to_string();
    if !BUILDING.lock().unwrap().insert(uri.clone()) {
        return;
    }
    let (ds, column) = (ds.clone(), column.to_string());
    tokio::spawn(async move {
        let _turn = BUILD_TURN.acquire().await;
        let t = std::time::Instant::now();
        match build(&ds, &column).await {
            Ok((0, _, _, 0)) => {}
            Ok((files, rows, bytes, removed)) => eprintln!(
                "memstore: local vectors of {uri} for exact rerank: {files} fragments copied ({rows} rows, {} MB) in \
                 {} ms, {removed} stale removed",
                bytes / 1_000_000,
                t.elapsed().as_millis()
            ),
            Err(e) => eprintln!("memstore: local vectors of {uri} not copied: {e:#}"),
        }
        BUILDING.lock().unwrap().remove(&uri);
    });
}

/// Copies every covered fragment of `ds` that has no copy, then removes the part's copies of fragments `ds` has
/// replaced. Says the fragments copied, their rows and bytes, and the copies removed.
pub async fn build(ds: &Dataset, column: &str) -> Result<(usize, usize, u64, usize)> {
    let (Some(fields), Some(d)) = (field_ids(ds, column), dims(ds, column)) else {
        return Ok((0, 0, 0, 0));
    };
    let covered = covered(ds, &fields).await?;
    let (mut files, mut rows, mut bytes) = (0, 0, 0u64);
    let mut wanted: HashSet<PathBuf> = HashSet::new();
    for f in ds.manifest().fragments.iter() {
        if !covered.contains(&f.id) {
            continue;
        }
        let Some(n) = f.physical_rows else { continue };
        let path = file_of(ds, f, &fields);
        wanted.insert(path.clone());
        let size = (n * d * 2) as u64;
        if std::fs::metadata(&path).is_ok_and(|m| m.len() == size) {
            continue;
        }
        copy_fragment(ds, f, column, d, n, &path).await?;
        (files, rows, bytes) = (files + 1, rows + n, bytes + size);
    }
    // Copies of fragments this version no longer holds (compacted away, or with new vector values). A fragment newer
    // than this version's newest (a newer version's append) is left for that version.
    let newest = ds.manifest().fragments.iter().map(|f| f.id).max();
    let mut removed = 0;
    if let (Some(newest), Some(part)) = (newest, wanted.iter().next().and_then(|p| p.parent())) {
        for e in std::fs::read_dir(part)?.flatten() {
            let p = e.path();
            let frag = p
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.split('-').next())
                .and_then(|id| id.parse::<u64>().ok());
            let old = match frag {
                Some(id) => id <= newest && !wanted.contains(&p),
                // A partial copy a build left an hour or more ago (its process ended mid-copy).
                None => {
                    p.extension().is_some_and(|x| x == "partial")
                        && e.metadata()
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                            .is_some_and(|age| age.as_secs() >= 3600)
                }
            };
            if old && std::fs::remove_file(&p).is_ok() {
                removed += 1;
            }
        }
    }
    Ok((files, rows, bytes, removed))
}

/// Writes fragment `f`'s vectors at half precision to `path`, row offset by row offset (a deleted row's place is
/// zeros: it is never a candidate), reading `BUILD_BATCH` rows at a time; renamed into place once whole.
async fn copy_fragment(
    ds: &Dataset,
    f: &Fragment,
    column: &str,
    d: usize,
    rows: usize,
    path: &Path,
) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let parent = path.parent().context("a copy's directory")?;
    part_dir(parent, ds.uri())?;
    let partial = parent.join(format!("{}.partial", uuid::Uuid::new_v4()));
    let result = async {
        let mut out =
            tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::create(&partial).await?);
        let mut scan = ds.scan();
        scan.with_fragments(vec![f.clone()])
            .project(&[column])?
            .with_row_address()
            .batch_size(BUILD_BATCH)
            .io_buffer_size(BUILD_IO_BYTES)
            .scan_in_order(true);
        let mut stream = scan.try_into_stream().await?;
        let zero = vec![0u8; d * 2];
        let mut next: u64 = 0;
        let mut buf: Vec<u8> = Vec::with_capacity(BUILD_BATCH * d * 2);
        while let Some(b) = stream.try_next().await? {
            buf.clear();
            write_batch(&b, column, d, &zero, &mut next, &mut buf)?;
            out.write_all(&buf).await?;
        }
        if next > rows as u64 {
            anyhow::bail!("fragment {} has rows past its {rows}", f.id);
        }
        for _ in next..rows as u64 {
            out.write_all(&zero).await?;
        }
        out.flush().await?;
        // A part dropped while it was copied keeps no copy ([`forget_under`]).
        if forgotten(ds.uri()) {
            anyhow::bail!("its part was dropped");
        }
        tokio::fs::rename(&partial, path).await?;
        anyhow::Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&partial).await;
    }
    result
}

/// Appends a batch's vectors (from offset `next` on, zeros for the offsets it skips) to `buf` at half precision.
fn write_batch(
    b: &RecordBatch,
    column: &str,
    d: usize,
    zero: &[u8],
    next: &mut u64,
    buf: &mut Vec<u8>,
) -> Result<()> {
    let addr = b
        .column_by_name("_rowaddr")
        .and_then(|c| c.as_any().downcast_ref::<UInt64Array>().cloned())
        .context("a fragment scan without row addresses")?;
    let vs = b
        .column_by_name(column)
        .map(|c| c.as_fixed_size_list().clone())
        .with_context(|| format!("no {column} in a fragment scan"))?;
    let values = vs
        .values()
        .as_primitive::<arrow_array::types::Float32Type>();
    for i in 0..b.num_rows() {
        let off = addr.value(i) & 0xffff_ffff;
        if off < *next {
            anyhow::bail!("a fragment scan out of order");
        }
        while *next < off {
            buf.extend_from_slice(zero);
            *next += 1;
        }
        if vs.is_null(i) {
            buf.extend_from_slice(zero);
        } else {
            let start = vs.value_offset(i) as usize;
            for x in &values.values()[start..start + d] {
                buf.extend_from_slice(&F16::from_f32(*x).to_le_bytes());
            }
        }
        *next += 1;
    }
    Ok(())
}

/// Creates a part's directory, readable by this user alone (the default place is the shared temporary directory),
/// with the part's URI in it (`uri`), so [`forget_under`] finds it.
fn part_dir(dir: &Path, uri: &str) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)?;
    let named = dir.join("uri");
    if !named.exists() {
        std::fs::write(named, uri)?;
    }
    Ok(())
}

/// Locations whose parts were dropped while this process ran ([`forget_under`]).
static FORGOTTEN: std::sync::LazyLock<Mutex<Vec<String>>> =
    std::sync::LazyLock::new(Default::default);

/// Whether the part at `uri` is under a location dropped since the process started.
fn forgotten(uri: &str) -> bool {
    FORGOTTEN
        .lock()
        .unwrap()
        .iter()
        .any(|p| uri.starts_with(p.as_str()))
}

/// Removes the copies of every part under `location` (a namespace's index directory, when it is dropped), and keeps
/// a copy under way there from being put in place. Whether or not reranking is on: copies an earlier run made are
/// removed too.
pub fn forget_under(location: &str) {
    let prefix = format!("{}/", location.trim_end_matches('/'));
    FORGOTTEN.lock().unwrap().push(prefix.clone());
    let Ok(parts) = std::fs::read_dir(dir()) else {
        return;
    };
    for part in parts.flatten() {
        let uri = std::fs::read_to_string(part.path().join("uri")).unwrap_or_default();
        if uri.starts_with(&prefix)
            && let Err(e) = std::fs::remove_dir_all(part.path())
        {
            eprintln!("memstore: local vectors of {uri} not removed: {e}");
        }
    }
}
