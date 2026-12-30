//! Small vector files of the search indexes, read whole.
//!
//! Lance reads a vector segment's codes (its `auxiliary.idx`) one partition at a time, whatever the file's size. An
//! update's delta holds a few rows to a few thousand, spread over the hundreds of partitions of the index it adds to:
//! merging two of them ([`super::tidy`]) was 835 requests to object storage for 290 partitions, and loading the merged
//! one before searches use it 83, of files of some 40 KB. So the object store the indexes are read through
//! ([`params`]) reads such a file whole the second time it is asked for a part of it, and answers the rest of the reads
//! from that copy.
//!
//! A copy is no cache to size: it is held for the merge or the warm-up at hand, [`HELD_FOR`] at most (looked at as the
//! next such file is read), all of them together at most [`HELD_BYTES`], past which files are read a part at a time as
//! before. They go with Lance's own caches when those are let go ([`forget`]), as an index deleted must be. A segment's
//! file is written once, under an id of its own, so a copy is never out of date.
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
    ObjectMeta, ObjectStore, ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload,
    PutResult, RenameOptions, Result, list::PaginatedListStore, path::Path,
};

/// The largest file read whole. A day's updates merge into one delta until the night's merge, and at some hundred bytes
/// a row it stays under this for tens of thousands of new rows.
const WHOLE: u64 = 4 << 20;
/// How long a copy is held.
const HELD_FOR: Duration = Duration::from_secs(60);
/// What all copies may come to.
const HELD_BYTES: u64 = 32 << 20;

/// A file's bytes and metadata, empty until its first reader has them.
type Held = Arc<tokio::sync::OnceCell<(Bytes, ObjectMeta)>>;

struct File {
    seen: Instant,
    /// Its size, which the first read of it told.
    size: u64,
    /// Whether it is being, or was, read whole: its size then counts toward [`HELD_BYTES`].
    whole: bool,
    copy: Held,
}

type Files = HashMap<(Arc<str>, Path), File>;

/// The vector files read in the last [`HELD_FOR`], by store and path.
static FILES: LazyLock<Mutex<Files>> = LazyLock::new(Default::default);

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
    FILES.lock().unwrap().clear();
}

/// The read requests answered from a copy since last asked, and by how many bytes the parts asked for were more than
/// what was read: Lance counts the requests made of a store before this one sees them.
pub(super) fn saved() -> (i64, i64) {
    (SAVED.0.swap(0, Relaxed), SAVED.1.swap(0, Relaxed))
}

/// What the index datasets are opened with. One wrapper for the process: Lance tells stores apart by it.
pub(super) fn params() -> ObjectStoreParams {
    static WRAP: LazyLock<Arc<Wrap>> = LazyLock::new(|| Arc::new(Wrap));
    ObjectStoreParams {
        object_store_wrapper: Some(WRAP.clone()),
        ..Default::default()
    }
}

#[derive(Debug)]
struct Wrap;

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

/// The range a plain read asks for, of a vector segment's codes; none for any other read (a conditional one, a file's
/// end, its metadata alone).
fn part_of(at: &Path, o: &GetOptions) -> Option<Range<u64>> {
    let plain = !o.head
        && o.version.is_none()
        && o.if_match.is_none()
        && o.if_none_match.is_none()
        && o.if_modified_since.is_none()
        && o.if_unmodified_since.is_none();
    match &o.range {
        Some(GetRange::Bounded(r)) if plain && at.filename() == Some("auxiliary.idx") => {
            Some(r.clone())
        }
        _ => None,
    }
}

impl Whole {
    /// The copy to answer a read of `at` from (empty until the first to ask has read it); none for a file not seen yet,
    /// too large, or one there is no room for.
    fn copy(&self, at: &Path) -> Option<Held> {
        let mut files = FILES.lock().unwrap();
        files.retain(|_, f| f.seen.elapsed() < HELD_FOR);
        let held: u64 = files.values().filter(|f| f.whole).map(|f| f.size).sum();
        let f = files.get_mut(&(self.prefix.clone(), at.clone()))?;
        if !f.whole {
            if f.size > WHOLE || held + f.size > HELD_BYTES {
                return None;
            }
            f.whole = true;
        }
        Some(f.copy.clone())
    }
}

#[async_trait::async_trait]
impl ObjectStore for Whole {
    async fn get_opts(&self, at: &Path, options: GetOptions) -> Result<GetResult> {
        let Some(part) = part_of(at, &options) else {
            if !options.head {
                sent(at);
            }
            return self.store.get_opts(at, options).await;
        };
        let Some(copy) = self.copy(at) else {
            sent(at);
            let got = self.store.get_opts(at, options).await?;
            FILES
                .lock()
                .unwrap()
                .entry((self.prefix.clone(), at.clone()))
                .or_insert_with(|| File {
                    seen: Instant::now(),
                    size: got.meta.size,
                    whole: false,
                    copy: Default::default(),
                });
            return Ok(got);
        };
        let mut read = 0;
        let (bytes, meta) = copy
            .get_or_try_init(|| async {
                sent(at);
                let got = self.store.get(at).await?;
                let meta = got.meta.clone();
                let bytes = got.bytes().await?;
                read = bytes.len() as i64;
                Ok::<_, object_store::Error>((bytes, meta))
            })
            .await?;
        let end = part.end.min(bytes.len() as u64);
        if part.start >= end {
            // Past its end, or of nothing: the store's own answer.
            sent(at);
            return self.store.get_opts(at, options).await;
        }
        SAVED.0.fetch_add(i64::from(read == 0), Relaxed);
        SAVED.1.fetch_add((end - part.start) as i64 - read, Relaxed);
        let bytes = bytes.slice(part.start as usize..end as usize);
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
