//! The search indexes' vector and bitmap files, read by the block.
//!
//! Lance reads a vector segment's codes (its `auxiliary.idx`) one partition at a time, whatever the file's size, and
//! each partition's row ids and factors, a few KB, with requests of their own. An update's delta holds a few rows to a
//! few thousand, spread over the hundreds of partitions of the index it adds to: merging two of them
//! ([`super::tidy`]) was 835 requests to object storage for 290 partitions, and loading the merged one before searches
//! use it 83, of files of some 40 KB. A settled segment of 300,000 rows took some 1,450 to load, nearly all of them for
//! its small columns, and 8,000 for a merge of it. So the object store the indexes are read through
//! ([`params`]) reads a file's block ([`BLOCK`]; a smaller file is one) whole the second time it is asked for a small
//! part of it, and answers the rest of the reads from that copy.
//!
//! So it does a bitmap index's one file ([`BY_BLOCK`]): a compaction gives each value's rows their new addresses one
//! value at a time, a request each, 12,000 of them one after another for a file of under 1 MB.
//!
//! A copy is no cache to size: it is held for the merge or the warm-up at hand, [`HELD_FOR`] at most (looked at as the
//! next such file is read), all of them together at most [`HELD_BYTES`], past which the one longest unused goes. They
//! go with Lance's own caches when those are let go ([`forget`]), as an index deleted must be. A segment's file is
//! written once, under an id of its own, so a copy is never out of date.
use std::{
    collections::HashMap,
    ops::Range,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicI64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures::{StreamExt, stream::BoxStream};
use lance::io::{ObjectStoreParams, WrappingObjectStore};
use object_store::{
    CopyOptions, GetOptions, GetRange, GetResult, GetResultPayload, ListResult, MultipartUpload,
    ObjectMeta, ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions,
    Result, list::PaginatedListStore, path::Path,
};

/// The files read by the block: a vector segment's codes, and a bitmap index's values.
const BY_BLOCK: [&str; 2] = ["auxiliary.idx", "bitmap_page_lookup.lance"];
/// A block, from a multiple of this on. A day's updates merge into one delta until the night's merge, and at some
/// hundred bytes a row it stays within one for tens of thousands of new rows.
const BLOCK: u64 = 4 << 20;
/// A read of this much is no small part: it is made as asked.
const LARGE: u64 = BLOCK / 4;
/// How long a copy is held.
const HELD_FOR: Duration = Duration::from_secs(60);
/// What all copies may come to.
const HELD_BYTES: u64 = 32 << 20;

/// A block's bytes and its file's metadata, empty until its first reader has them.
type Held = Arc<tokio::sync::OnceCell<(Bytes, ObjectMeta)>>;

struct Block {
    seen: Instant,
    used: Instant,
    /// Its size, which the first read of its file told.
    size: u64,
    /// Whether it is being, or was, read whole: its size then counts toward [`HELD_BYTES`].
    whole: bool,
    copy: Held,
}

type Blocks = HashMap<(Arc<str>, Path, u64), Block>;

/// The blocks of such files read in the last [`HELD_FOR`], by store, path and where they start.
static BLOCKS: LazyLock<Mutex<Blocks>> = LazyLock::new(Default::default);

/// Requests (and bytes) the stores counted that object storage didn't get, since [`saved`] was last asked.
static SAVED: (AtomicI64, AtomicI64) = (AtomicI64::new(0), AtomicI64::new(0));

/// The read requests sent to object storage since [`by_file`] was last asked, by index part and kind of file.
static SENT: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

/// What a file of an index is to the count of reads: its dataset, and a segment's file by its name (a keyword index's
/// `part_7_docs.lance` as `part_docs`), any other by its folder (`data`, `_versions`).
fn kind(at: &Path) -> String {
    let parts: Vec<_> = at.parts().collect();
    let parts: Vec<&str> = parts.iter().map(|p| p.as_ref()).collect();
    let (file, dirs) = parts.split_last().unwrap_or((&"", &[]));
    let set = dirs.iter().rposition(|p| p.ends_with(".lance"));
    let name = set.map_or("other", |i| dirs[i].trim_end_matches(".lance"));
    let what = match set.and_then(|i| dirs.get(i + 1)) {
        Some(&"_indices") => file
            .trim_end_matches(".lance")
            .split('_')
            .filter(|w| w.parse::<u64>().is_err())
            .collect::<Vec<_>>()
            .join("_"),
        Some(dir) => dir.to_string(),
        None => "other".into(),
    };
    format!("{name} {what}")
}

fn sent(at: &Path) {
    *SENT.lock().unwrap().entry(kind(at)).or_default() += 1;
}

/// The read requests since last asked, the most first: which of an index's files a server reads.
pub(super) fn by_file() -> Vec<(String, u64)> {
    let mut by: Vec<_> = std::mem::take(&mut *SENT.lock().unwrap())
        .into_iter()
        .collect();
    by.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    by
}

/// Lets go of every copy; one still being read is dropped by its readers.
pub(super) fn forget() {
    BLOCKS.lock().unwrap().clear();
}

/// The read requests answered from a copy since last asked, and by how many bytes the parts asked for were more than
/// what was read: Lance counts the requests made of a store before this one sees them.
pub(super) fn saved() -> (i64, i64) {
    (SAVED.0.swap(0, Relaxed), SAVED.1.swap(0, Relaxed))
}

/// The wrapper the index files' stores are made with ([`params`]).
static WRAP: LazyLock<Mutex<Arc<Wrap>>> = LazyLock::new(|| Mutex::new(Arc::new(Wrap(0))));

/// What the index datasets are opened with. One wrapper for the process: Lance tells stores, and the limiters of
/// requests they share, apart by it.
pub(super) fn params() -> ObjectStoreParams {
    ObjectStoreParams {
        object_store_wrapper: Some(WRAP.lock().unwrap().clone()),
        ..Default::default()
    }
}

/// With which making of the stores it is ([`new_stores`]).
#[derive(Debug)]
struct Wrap(u64);

/// Datasets opened from now on get stores and limiters of their own, shared with none opened before.
pub(super) fn new_stores() {
    let mut wrap = WRAP.lock().unwrap();
    *wrap = Arc::new(Wrap(wrap.0 + 1));
}

impl WrappingObjectStore for Wrap {
    fn wrap(&self, prefix: &str, store: Arc<dyn ObjectStore>) -> Arc<dyn ObjectStore> {
        Arc::new(Whole {
            store,
            prefix: prefix.into(),
        })
    }

    fn wrap_paginated(
        &self,
        _: &str,
        lister: Arc<dyn PaginatedListStore>,
    ) -> Option<Arc<dyn PaginatedListStore>> {
        Some(lister)
    }
}

#[derive(Debug)]
struct Whole {
    store: Arc<dyn ObjectStore>,
    prefix: Arc<str>,
}

impl std::fmt::Display for Whole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.store.fmt(f)
    }
}

/// The range a plain read asks for, of a file read by the block; none for any other read (a conditional one, a file's
/// end, its metadata alone).
fn part_of(at: &Path, o: &GetOptions) -> Option<Range<u64>> {
    let plain = !o.head
        && o.version.is_none()
        && o.if_match.is_none()
        && o.if_none_match.is_none()
        && o.if_modified_since.is_none()
        && o.if_unmodified_since.is_none();
    match &o.range {
        Some(GetRange::Bounded(r))
            if plain && at.filename().is_some_and(|f| BY_BLOCK.contains(&f)) =>
        {
            Some(r.clone())
        }
        _ => None,
    }
}

impl Whole {
    /// The copy of the block of `at` that starts at `from` to answer a read of it from (empty until the first to ask
    /// has read it); none for a block not seen yet.
    fn copy(&self, at: &Path, from: u64) -> Option<Held> {
        let mut blocks = BLOCKS.lock().unwrap();
        blocks.retain(|_, b| b.seen.elapsed() < HELD_FOR);
        let b = blocks.get_mut(&(self.prefix.clone(), at.clone(), from))?;
        b.used = Instant::now();
        b.whole = true;
        let copy = b.copy.clone();
        let mut held: u64 = blocks.values().filter(|b| b.whole).map(|b| b.size).sum();
        while held > HELD_BYTES {
            let oldest = blocks.iter().filter(|(_, b)| b.whole);
            let Some((key, size)) = oldest
                .min_by_key(|(_, b)| b.used)
                .map(|(k, b)| (k.clone(), b.size))
            else {
                break;
            };
            blocks.remove(&key);
            held -= size;
        }
        Some(copy)
    }
}

#[async_trait::async_trait]
impl ObjectStore for Whole {
    async fn get_opts(&self, at: &Path, options: GetOptions) -> Result<GetResult> {
        let part = part_of(at, &options).filter(|p| {
            p.start < p.end && p.end - p.start < LARGE && p.start / BLOCK == (p.end - 1) / BLOCK
        });
        let Some(part) = part else {
            if !options.head {
                sent(at);
            }
            return self.store.get_opts(at, options).await;
        };
        let from = part.start / BLOCK * BLOCK;
        let Some(copy) = self.copy(at, from) else {
            sent(at);
            let got = self.store.get_opts(at, options).await?;
            let now = Instant::now();
            BLOCKS
                .lock()
                .unwrap()
                .entry((self.prefix.clone(), at.clone(), from))
                .or_insert_with(|| Block {
                    seen: now,
                    used: now,
                    size: got.meta.size.saturating_sub(from).min(BLOCK),
                    whole: false,
                    copy: Default::default(),
                });
            return Ok(got);
        };
        let mut read = 0;
        let (bytes, meta) = copy
            .get_or_try_init(|| async {
                sent(at);
                let block = GetOptions {
                    range: Some(GetRange::Bounded(from..from + BLOCK)),
                    ..Default::default()
                };
                let got = self.store.get_opts(at, block).await?;
                let meta = got.meta.clone();
                let bytes = got.bytes().await?;
                read = bytes.len() as i64;
                Ok::<_, object_store::Error>((bytes, meta))
            })
            .await?;
        let end = part.end.min(from + bytes.len() as u64);
        if part.start >= end {
            // Past its end: the store's own answer.
            sent(at);
            return self.store.get_opts(at, options).await;
        }
        SAVED.0.fetch_add(i64::from(read == 0), Relaxed);
        SAVED.1.fetch_add((end - part.start) as i64 - read, Relaxed);
        let bytes = bytes.slice((part.start - from) as usize..(end - from) as usize);
        Ok(GetResult {
            payload: GetResultPayload::Stream(futures::stream::iter([Ok(bytes)]).boxed()),
            meta: meta.clone(),
            range: part.start..end,
            attributes: Default::default(),
            extensions: Default::default(),
        })
    }

    async fn get_ranges(&self, at: &Path, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        sent(at);
        self.store.get_ranges(at, ranges).await
    }

    async fn put_opts(&self, at: &Path, data: PutPayload, o: PutOptions) -> Result<PutResult> {
        self.store.put_opts(at, data, o).await
    }

    async fn put_multipart_opts(
        &self,
        at: &Path,
        o: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.store.put_multipart_opts(at, o).await
    }

    fn delete_stream(
        &self,
        paths: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.store.delete_stream(paths)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.store.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, Result<ObjectMeta>> {
        self.store.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.store.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, o: CopyOptions) -> Result<()> {
        self.store.copy_opts(from, to, o).await
    }

    async fn rename_opts(&self, from: &Path, to: &Path, o: RenameOptions) -> Result<()> {
        self.store.rename_opts(from, to, o).await
    }
}
