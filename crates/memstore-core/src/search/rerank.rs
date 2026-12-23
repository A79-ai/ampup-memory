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
//! The copies are embeddings of a scope's memory, so they go when it does, in the process that deletes it. Each part's
//! directory holds its URI (`uri`), so the parts under a location are found without opening anything. When a scope's
//! index is dropped (its memory deleted or erased, [`super::drop_namespace_index`], or one layout of it dropped) its
//! parts' copies go at once ([`forget_under`]); when a part's files are rewritten or dropped (compaction, a delete
//! that empties a file) the replaced fragments' copies go after the commit ([`drop_stale`]); a part found dropped or
//! rebuilt from nothing by another process loses all of its ([`forget_part`]). A build under way when a removal runs
//! puts nothing in place after it. A process that stopped before it could remove them, or a deletion another
//! process made, leaves copies of a namespace the catalog no longer holds (or of an org being purged): those go with
//! the next sweep ([`keep_namespaces`], at a process's first index read and then every few minutes). Removals and
//! the sweep run whether the rerank is on or not (a process turned off may hold copies an earlier run left).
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
    part_of(uri).join(format!("{}-{:016x}.f16", f.id, fnv(&refs)))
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
        let (f, m) = r.map_err(crate::crash::stopped)?;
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
    // Read before anything of the part is: a removal from here on keeps every copy this build makes out of place.
    let started = *REMOVALS.lock().unwrap();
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
        if !copy_fragment(ds, f, column, d, n, &path, started).await? {
            // Copies were removed meanwhile (the scope's memory may be gone): nothing more of this version.
            return Ok((files, rows, bytes, 0));
        }
        (files, rows, bytes) = (files + 1, rows + n, bytes + size);
    }
    // Copies of fragments this version no longer holds (compacted away, or with new vector values). A fragment newer
    // than this version's newest (a newer version's append) is left for that version.
    let newest = ds.manifest().fragments.iter().map(|f| f.id).max();
    let mut removed = 0;
    if let (Some(newest), Some(part)) = (newest, wanted.iter().next().and_then(|p| p.parent())) {
        removed = remove_stale(part, &wanted, Some(newest), committed_at(ds))?;
    }
    Ok((files, rows, bytes, removed))
}

/// The version of `ds` was committed at, by its writer's clock.
fn committed_at(ds: &Dataset) -> std::time::SystemTime {
    std::time::UNIX_EPOCH + std::time::Duration::from_nanos(ds.manifest().timestamp_nanos as u64)
}

/// How far apart the clocks of a version's writer and this machine may be, for [`remove_stale`].
const CLOCK_SKEW: std::time::Duration = std::time::Duration::from_secs(60);

/// Removes the files in the part directory `part` that are copies of fragments up to `newest` not in `wanted`, and
/// partial copies a build left an hour or more ago (its process ended mid-copy); how many went. A fragment newer
/// than `newest` is a newer version's append, left for that version, unless its copy was made before this version
/// (`committed`, less [`CLOCK_SKEW`]) was: then no newer version made it, and it is of the part as it was before it
/// was dropped and written again from nothing (its fragment ids start again), here when no process saw it go. With no
/// fragments at all (`newest` None), every copy goes.
fn remove_stale(
    part: &Path,
    wanted: &HashSet<PathBuf>,
    newest: Option<u64>,
    committed: std::time::SystemTime,
) -> std::io::Result<usize> {
    let entries = match std::fs::read_dir(part) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut removed = 0;
    for e in entries.flatten() {
        let p = e.path();
        let frag = p
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.split('-').next())
            .and_then(|id| id.parse::<u64>().ok());
        let made = || e.metadata().and_then(|m| m.modified()).ok();
        let old = match frag {
            Some(id) if newest.is_none_or(|n| id <= n) => !wanted.contains(&p),
            Some(_) => made().is_some_and(|t| t + CLOCK_SKEW < committed),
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
    Ok(removed)
}

/// Removes the copies of fragments `ds` no longer holds (compacted away, deleted whole, or with new vector values)
/// once a commit replaced them; how many went. Nothing when the part has no copies. Run whether the rerank is on or
/// not.
pub async fn drop_stale(ds: &Dataset, column: &str) -> Result<usize> {
    let Some(fields) = field_ids(ds, column) else {
        return Ok(0);
    };
    let part = part_of(ds.uri());
    if !part.is_dir() {
        return Ok(0);
    }
    let covered = covered(ds, &fields).await?;
    let wanted: HashSet<PathBuf> = ds
        .manifest()
        .fragments
        .iter()
        .filter(|f| covered.contains(&f.id))
        .map(|f| file_of(ds, f, &fields))
        .collect();
    let newest = ds.manifest().fragments.iter().map(|f| f.id).max();
    // Not a removal that stops builds ([`removing`]: one runs after every index update): a copy an older handle's
    // build puts in place meanwhile is of no fragment this version holds, and goes with the next one.
    Ok(remove_stale(&part, &wanted, newest, committed_at(ds))?)
}

/// Writes fragment `f`'s vectors at half precision to `path`, row offset by row offset (a deleted row's place is
/// zeros: it is never a candidate), reading `BUILD_BATCH` rows at a time; renamed into place once whole, unless a
/// removal of copies ran since the build started (`started`, [`REMOVALS`]): then false, and nothing is left.
async fn copy_fragment(
    ds: &Dataset,
    f: &Fragment,
    column: &str,
    d: usize,
    rows: usize,
    path: &Path,
    started: u64,
) -> Result<bool> {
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
        drop(out);
        // Under the removals' lock, so a removal ([`forget_under`], [`forget_part`], a sweep) is either after the copy
        // is in place (and takes it) or before the check (and the copy never lands).
        let n = REMOVALS.lock().unwrap();
        if *n != started {
            return anyhow::Ok(false);
        }
        std::fs::rename(&partial, path)?;
        drop(n);
        anyhow::Ok(true)
    }
    .await;
    if !matches!(result, Ok(true)) {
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

/// Removals of copies so far ([`removing`]): a build puts a copy in place only if none ran since it started (of any
/// part: they are rare), so nothing it read before a scope's memory went outlives the removal. A count, not a list of
/// what went: a location dropped and written again (an index erased and rebuilt, a scope made again) gets copies again
/// from the next build.
static REMOVALS: Mutex<u64> = Mutex::new(0);

/// Runs `remove` as a removal of copies: no build under way puts a copy in place after it.
fn removing<T>(remove: impl FnOnce() -> T) -> T {
    let mut n = REMOVALS.lock().unwrap();
    *n += 1;
    remove()
}

/// The directory holding the copies of the part at `uri`.
fn part_of(uri: &str) -> PathBuf {
    dir().join(format!("{:016x}", fnv(&[uri.as_bytes()])))
}

/// Removes the directory `path` and everything in it; true if it was there.
fn remove_tree(path: &Path) -> std::io::Result<bool> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The part URIs this process holds copies of, by directory; a directory with no URI in it as None.
fn parts() -> std::io::Result<Vec<(PathBuf, Option<String>)>> {
    let entries = match std::fs::read_dir(dir()) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e),
    };
    Ok(entries
        .flatten()
        .map(|e| {
            let uri = std::fs::read_to_string(e.path().join("uri")).ok();
            (e.path(), uri)
        })
        .collect())
}

/// Removes the copies of every part under `location` (a namespace's index directory, when it is dropped: its memory
/// deleted or erased, or one layout of it dropped), and keeps a copy under way from being put in place. Whether or not
/// reranking is on: copies an earlier run made are removed too.
pub fn forget_under(location: &str) -> Result<()> {
    let prefix = format!("{}/", location.trim_end_matches('/'));
    removing(|| {
        for (path, uri) in parts()? {
            if uri.is_some_and(|u| u.starts_with(&prefix)) {
                remove_tree(&path).with_context(|| format!("remove {}", path.display()))?;
            }
        }
        anyhow::Ok(())
    })
}

/// Removes every copy of `ds`'s part (another process dropped it, or rebuilt it from nothing: its fragment ids start
/// again, so a newer fragment's id can't tell an old copy from one of a newer version's); true if there were any.
pub fn forget_part(ds: &Dataset) -> Result<bool> {
    let path = part_of(ds.uri());
    removing(|| remove_tree(&path)).with_context(|| format!("remove {}", path.display()))
}

/// How often a process sweeps the copies of namespaces gone ([`keep_namespaces`]):
/// `AMPUP_MEMORY_INDEX_RERANK_SWEEP_SECS`, 600 by default.
fn sweep_every() -> std::time::Duration {
    static SECS: std::sync::LazyLock<u64> =
        std::sync::LazyLock::new(|| super::index_knob("RERANK_SWEEP_SECS", 600) as u64);
    std::time::Duration::from_secs(*SECS)
}

/// When this process's next sweep is due (none yet: at its first index read).
static NEXT_SWEEP: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Whether a sweep is due and there are copies to sweep; taking it, so the next one is [`sweep_every`] away (a
/// minute, once one fails: [`sweep_failed`]).
pub fn sweep_due() -> bool {
    let mut next = NEXT_SWEEP.lock().unwrap();
    let now = std::time::Instant::now();
    if next.is_some_and(|t| now < t) || !dir().is_dir() {
        return false;
    }
    *next = Some(now + sweep_every());
    true
}

/// A sweep that couldn't finish: the next is tried in a minute.
pub fn sweep_failed() {
    *NEXT_SWEEP.lock().unwrap() =
        Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
}

/// Whether `path` is named as a part's directory is (16 hex digits): the only entries a sweep removes.
fn part_named(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Removes the copies of every part under the index location `base` whose namespace (the directory under `base` its
/// index is in) is not in `live`: its memory was deleted, by a process that stopped before it removed them or by
/// another process. So do a part on local disk that is no longer there (whatever its location), and a part's
/// directory with no URI in it (an earlier layout's, or one a build was stopped making); a part elsewhere on object
/// storage (another store sharing the directory), and anything not named as a part's directory is, are left. Goes on
/// past one it can't remove, and then fails. How many parts' copies went.
pub fn keep_namespaces(base: &str, live: &HashSet<String>) -> Result<usize> {
    let prefix = format!("{}/", base.trim_end_matches('/'));
    let gone_from_disk = |u: &str| {
        let local = u.strip_prefix("file://").unwrap_or(u);
        !local.contains("://") && !Path::new(local).exists()
    };
    let gone: Vec<PathBuf> = parts()
        .with_context(|| format!("list {}", dir().display()))?
        .into_iter()
        .filter(|(p, _)| part_named(p))
        .filter(|(_, uri)| match uri {
            None => true,
            Some(u) => {
                gone_from_disk(u)
                    || u.strip_prefix(&prefix)
                        .and_then(|rest| rest.split('/').next())
                        .is_some_and(|ns| !live.contains(ns))
            }
        })
        .map(|(p, _)| p)
        .collect();
    if gone.is_empty() {
        return Ok(0);
    }
    removing(|| {
        let (mut removed, mut failed) = (0, None);
        for p in gone {
            let r = match p.is_dir() {
                true => remove_tree(&p),
                false => std::fs::remove_file(&p).map(|_| true),
            };
            match r {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(e) => {
                    failed.get_or_insert(
                        anyhow::Error::from(e).context(format!("remove {}", p.display())),
                    );
                }
            }
        }
        match failed {
            Some(e) => Err(e.context(format!("{removed} parts' copies removed before"))),
            None => Ok(removed),
        }
    })
}
