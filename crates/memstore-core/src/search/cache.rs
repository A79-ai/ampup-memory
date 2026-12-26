//! The index cache every index dataset shares (see [`super::session`]): Lance's own (`quick_cache`), with room for
//! what was just read. Lance keeps 97% of it for entries read more than once and takes a new one into the other 3%,
//! which the next reads overwrite before it is read again; a key seen twice goes to the 97% on its next load. With
//! the cache full, as a busy server's is, a keyword search loaded its postings from object storage twice before
//! keeping them (a production facts index: a 4-term search took 16 s, 5 s, then 50 ms), and again for each new file an
//! index update or merge wrote. A keyword search loads a term's postings one part at a time, so a long query paid
//! one storage round trip per term, field and part: 10 to 30 s searches. Half of it (`CACHE_HOT`) is kept for entries
//! read again; the rest holds new ones until their second read.
//!
//! An entry weighs what Lance says it holds plus what it holds that Lance doesn't count ([`unseen_bytes`]), and a
//! vector partition gives back what it holds twice before it is kept ([`fit`]): an IVF_SQ one the room it reserved,
//! and every one its own copy of its index's schema ([`shared_schema`]).
//!
//! A vector or keyword segment an index update or tidy replaced is dropped once readers have moved past it
//! ([`IndexCache::drop_replaced`]), rather than left until the cap pushes it out.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

use arrow_array::{RecordBatch, UInt8Array, UInt64Array};
use arrow_schema::{Schema, SchemaRef};
use async_trait::async_trait;
use futures::Future;
use lance::cache::{CacheBackend, CacheCodec, CacheEntry, Context, InternalCacheKey};
use lance::index::vector::ivf::v2::PartitionEntry;
use lance_index::scalar::inverted::{InvertedIndex, InvertedIndexCacheKeys};
use lance_index::scalar::registry::{ScalarIndexCacheKey, StoreBoundScalarIndexCacheEntry};
use lance_index::vector::bq::builder::RabitQuantizer;
use lance_index::vector::flat::index::FlatIndex;
use lance_index::vector::quantizer::QuantizerStorage;
use lance_index::vector::sq::ScalarQuantizer;
use lance_index::vector::storage::VectorStore;

#[derive(Clone)]
struct Entry {
    entry: CacheEntry,
    size_bytes: usize,
    /// Its kind ([`KINDS`]), for the counts of what is evicted.
    kind: u8,
    /// Of `size_bytes`, what it holds that Lance doesn't count ([`unseen_bytes`], or less once [`fit`]).
    unseen: usize,
}

/// An entry's weight: its declared size and its key, as Lance's own backends count it.
#[derive(Clone)]
struct Weigh;

fn key_bytes() -> usize {
    std::mem::size_of::<InternalCacheKey>()
}

impl quick_cache::Weighter<InternalCacheKey, Entry> for Weigh {
    fn weight(&self, _key: &InternalCacheKey, v: &Entry) -> u64 {
        // Never 0: quick_cache never evicts an entry of no weight.
        key_bytes().saturating_add(v.size_bytes).max(1) as u64
    }
}

/// What an IVF_SQ vector index's partition holds beyond the size Lance gives it, as Lance loads it:
/// its quantized rows are kept in chunks, with room made for 1,024 of them (and their offsets) however few rows
/// the partition has (one chunk, as a partition is read), and Lance counts only the chunks. That is a 256 KiB
/// allocation a partition, so about 100 MB for an index of 170k rows (412 partitions) and 300 MB for one of 1.4M
/// (1,186), whether its segment holds every row or a delta of a dozen. Uncounted, a delta's partitions weighed next
/// to nothing: the cache kept every delta an update had written since its last eviction, each 100 to 300 MB of
/// memory nobody saw (a local store of 170k passages: 100 MB more per index update, 400 MB after four, with the
/// cache's own size unchanged). Counted, it was 1.5 GB of a production deployment's 4.5 GiB index cache spent on
/// room no row used, so a partition gives it back as it is kept ([`fit`]); this is the weight of one that couldn't.
fn unseen_bytes(entry: &CacheEntry) -> usize {
    partition(entry).unwrap_or(0)
}

/// The chunk Lance keeps (`SQStorageChunk`, private): the batch, the dimension, the row ids and the codes.
const SQ_CHUNK: usize = std::mem::size_of::<RecordBatch>()
    + std::mem::size_of::<usize>()
    + std::mem::size_of::<UInt64Array>()
    + std::mem::size_of::<UInt8Array>();

/// What an IVF_SQ partition's lists of `chunks` chunks and their offsets take.
const fn sq_lists(chunks: usize) -> usize {
    chunks * SQ_CHUNK + (chunks + 1) * std::mem::size_of::<u32>()
}

/// Gives back what a vector partition `entry` holds twice, while this caller holds it alone (as a partition just
/// loaded is), and says what it then holds that Lance doesn't count.
/// - Its schema: Lance builds each partition it loads a schema of its own from its index file's
///   (`IvfQuantizationStorage::load_partition`), a few KB of fields and metadata that every partition of the index
///   repeats and no size counts. Its storage is rebuilt on the copy the cache's other partitions of that index share
///   ([`shared_schema`]), from the same arrays, so no row is copied. A production server's cache held 57k IVF_RQ
///   partitions, most of a few rows (an index update's delta), and 235 MB of their schemas, which grew with every
///   index update while the cache filled.
/// - An IVF_SQ partition's lists: room for 1,024 chunks however few it holds ([`unseen_bytes`]). Its storage is
///   replaced by a copy of itself, whose lists are allocated at their length; the chunks share their arrays with the
///   original, so no row is copied, and the original's lists are freed here. Its lists then take a few hundred bytes.
///
/// Either way it then holds what no size of Lance's counts ([`PARTITION_HELD`]), which it weighs.
///
/// Shared (Lance inserts a partition it already holds again, after a filtered search lists its rows), it is left as
/// it is, and weighs what it reserved unless the cache holds this same partition already ([`IndexCache`]'s
/// insert): never less than it holds.
fn fit(entry: &mut CacheEntry) -> usize {
    let Some(e) = Arc::get_mut(entry) else {
        return unseen_bytes(entry);
    };
    if let Some(p) = e.downcast_mut::<PartitionEntry<FlatIndex, RabitQuantizer>>() {
        if let Some(storage) = on_shared_schema(&p.storage) {
            p.storage = storage;
        }
        return PARTITION_HELD;
    }
    let Some(p) = e.downcast_mut::<PartitionEntry<FlatIndex, ScalarQuantizer>>() else {
        return unseen_bytes(entry);
    };
    // Rebuilt or not, the copy is what gives the lists' room back.
    p.storage = on_shared_schema(&p.storage)
        .as_ref()
        .unwrap_or(&p.storage)
        .clone();
    let chunks = p.storage.to_batches().map_or(1, |b| b.count());
    sq_lists(chunks) + PARTITION_HELD
}

/// `storage` rebuilt on the schema the cache's partitions of its index share, if it holds a copy of its own: its one
/// batch of rows, the same arrays under the shared schema, made into storage as Lance makes a partition it reads.
/// Its row ids were remapped as it was read, so nothing remaps them again. `None` leaves it as it is: its schema is
/// the shared one already, or it holds more than one batch, or Lance refuses it.
fn on_shared_schema<S: QuantizerStorage>(storage: &S) -> Option<S> {
    let schema = shared_schema(storage.schema());
    if Arc::ptr_eq(&schema, storage.schema()) {
        return None;
    }
    let mut batches = storage.to_batches().ok()?;
    let batch = batches.next()?;
    if batches.next().is_some() {
        return None;
    }
    let batch = batch.with_schema(schema).ok()?;
    S::try_from_batch(batch, storage.metadata(), storage.distance_type(), None).ok()
}

/// The schemas the cached vector partitions share: one copy of each, by its hash, held only while a partition holds
/// it. A partition's own copy is the one shared when none is held.
static SCHEMAS: Mutex<Schemas> = Mutex::new(Schemas {
    by_hash: None,
    prune_at: 64,
});

struct Schemas {
    by_hash: Option<HashMap<u64, Weak<Schema>>>,
    /// The count past which the copies no partition holds any more are dropped.
    prune_at: usize,
}

/// The copy of `schema` the cached partitions share: `schema` itself if none is held (an equal one under the same
/// hash), which is then the one shared.
fn shared_schema(schema: &SchemaRef) -> SchemaRef {
    let mut hasher = std::hash::DefaultHasher::new();
    schema.hash(&mut hasher);
    let hash = hasher.finish();
    let mut held = SCHEMAS.lock().unwrap();
    let Schemas { by_hash, prune_at } = &mut *held;
    let by_hash = by_hash.get_or_insert_with(HashMap::new);
    if let Some(s) = by_hash.get(&hash).and_then(Weak::upgrade)
        && s == *schema
    {
        return s;
    }
    if by_hash.len() >= *prune_at {
        by_hash.retain(|_, s| s.strong_count() > 0);
        *prune_at = (by_hash.len() * 2).max(64);
    }
    by_hash.insert(hash, Arc::downgrade(schema));
    schema.clone()
}

/// What a vector partition holds that Lance doesn't count once its schema is shared ([`fit`]), whatever its kind:
/// the structures around its rows (each array's, its buffers', its storage's, the row set a filtered search lists)
/// and the allocator's rounding of its many small allocations. Lance counts the rows' bytes and its own struct, and a
/// partition of a few rows, as an index update's delta mostly holds, weighs 20 to 30 KB, so this was a fifth of
/// each partition kept and never weighed: memory that grew with every partition the cache took in, past the cap
/// and outside every size the memory log reads (a production server's grew by about 100 MB an hour with its cache
/// filling). Measured on a local store by the bytes freed as the cache let its partitions go against their weight:
/// 4.6 KB more a partition for IVF_SQ and 5.9 KB for IVF_RQ, with the schema shared; this is under both.
const PARTITION_HELD: usize = 4 << 10;

/// Whether `entry` is a vector index's partition, and if so what it holds that Lance doesn't count: its structures
/// ([`PARTITION_HELD`]), and an IVF_SQ partition's room for chunks too ([`unseen_bytes`]); an IVF_RQ one
/// (`AMPUP_MEMORY_INDEX_RQ_BITS`) has no such room.
fn partition(entry: &CacheEntry) -> Option<usize> {
    if entry
        .downcast_ref::<PartitionEntry<FlatIndex, ScalarQuantizer>>()
        .is_some()
    {
        Some(sq_lists(1024) + PARTITION_HELD)
    } else if entry
        .downcast_ref::<PartitionEntry<FlatIndex, RabitQuantizer>>()
        .is_some()
    {
        Some(PARTITION_HELD)
    } else {
        None
    }
}

/// The kinds of entry lookups are counted by (`memstore_lance_index_cache_lookups_total`): vector index partitions, a
/// vector index's state, full-text postings and positions, scalar index pages, and the rest. The state is a kind of
/// its own: opening any index by its column alone looks for a vector state first, so a scalar index's open counts a
/// state miss that says nothing of how well vector partitions are held.
const KINDS: [&str; 5] = ["vector", "vector_state", "fts", "scalar", "other"];

/// The kind of entry a lookup is for, by its codec's type (`lance.vector.…`, `lance.fts.…`, `lance.scalar.…`), else
/// by its value where there is one (a vector partition, as [`partition`] knows it): an index into [`KINDS`].
fn kind(codec: Option<&CacheCodec>, entry: Option<&CacheEntry>) -> usize {
    if let Some(c) = codec {
        let t = c.type_id();
        if t == "lance.vector.ivf.IvfState" {
            return 1;
        }
        for (i, prefix) in [
            (0, "lance.vector."),
            (2, "lance.fts."),
            (3, "lance.scalar."),
        ] {
            if t.starts_with(prefix) {
                return i;
            }
        }
    }
    match entry.is_some_and(|e| partition(e).is_some()) {
        true => 0,
        false => 4,
    }
}

/// Each kind's hit and miss counters, resolved once: a lookup is a hot path.
static LOOKUPS: std::sync::LazyLock<[[prometheus::IntCounter; 2]; KINDS.len()]> =
    std::sync::LazyLock::new(|| {
        KINDS.map(|k| {
            ["hit", "miss"].map(|r| {
                crate::metrics::LANCE_CACHE_LOOKUPS
                    .with_label_values(&[k, r])
                    .clone()
            })
        })
    });

/// Counts a lookup of the kind `codec` (or `entry`) names: held, or not.
fn looked_up(codec: Option<&CacheCodec>, entry: Option<&CacheEntry>, hit: bool) {
    LOOKUPS[kind(codec, entry)][usize::from(!hit)].inc();
}

/// Each kind's eviction counters (entries, bytes), resolved once.
static EVICTIONS: std::sync::LazyLock<
    [(prometheus::IntCounter, prometheus::IntCounter); KINDS.len()],
> = std::sync::LazyLock::new(|| {
    KINDS.map(|k| {
        (
            crate::metrics::LANCE_CACHE_EVICTIONS
                .with_label_values(&[k])
                .clone(),
            crate::metrics::LANCE_CACHE_EVICTED_BYTES
                .with_label_values(&[k])
                .clone(),
        )
    })
});

/// Entries the cache evicted (to make room, or too large to keep), and their bytes, since the process started:
/// what a round of work evicted is the difference across it ([`super::index_cache_churn`]).
static EVICTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static EVICTED_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Counts what the cache evicts, by kind: churn (a working set larger than the cache, read again and again) shows as
/// evictions rising with misses.
#[derive(Clone)]
struct Evictions;

thread_local! {
    /// The key an insert on this thread is writing, while it does: the cache reports the value it replaces as
    /// evicted, but the key still holds an entry. Lance inserts a vector partition again, the same entry, once a
    /// filtered search has listed its rows (to count their bytes), so every partition a filtered search loaded
    /// counted as evicted once while the cache still held it.
    static INSERTING: std::cell::Cell<Option<InternalCacheKey>> = const { std::cell::Cell::new(None) };
}

impl quick_cache::Lifecycle<InternalCacheKey, Entry> for Evictions {
    type RequestState = ();

    fn begin_request(&self) -> Self::RequestState {}

    fn on_evict(&self, _state: &mut Self::RequestState, key: InternalCacheKey, val: Entry) {
        if INSERTING.get() == Some(key) {
            return;
        }
        let (n, bytes) = &EVICTIONS[usize::from(val.kind).min(KINDS.len() - 1)];
        n.inc();
        bytes.inc_by(val.size_bytes as u64);
        EVICTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        EVICTED_BYTES.fetch_add(val.size_bytes as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) struct IndexCache {
    cache: quick_cache::sync::Cache<
        InternalCacheKey,
        Entry,
        Weigh,
        quick_cache::DefaultHashBuilder,
        Evictions,
    >,
    capacity: usize,
}

impl std::fmt::Debug for IndexCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexCache")
            .field("entries", &self.cache.len())
            .field("capacity", &self.capacity)
            .finish()
    }
}

/// What the index cache holds, for the memory log ([`IndexCache::held`]).
pub(crate) struct Held {
    /// The entries' weight, as the cache counts it against its capacity.
    pub weight: usize,
    pub capacity: usize,
    pub entries: usize,
    /// Vector index partitions held, and what they hold that Lance doesn't count ([`unseen_bytes`], [`fit`]).
    pub partitions: usize,
    pub partitions_unseen: usize,
    /// The largest vector partition held, in bytes: a search pins each partition it scores until it is scored,
    /// held by the cache or not, so one larger than the cache can keep is read and held again by every search.
    pub largest_partition: usize,
    /// The weight held of each kind ([`KINDS`]): vector partitions, vector states, full-text, scalar, the rest.
    pub by_kind: [usize; KINDS.len()],
    /// Entries evicted since the process started, and their bytes.
    pub evicted: u64,
    pub evicted_bytes: u64,
    /// Entries of replaced vector and keyword segments dropped since the process started
    /// ([`IndexCache::drop_replaced`]).
    pub dropped_replaced: u64,
}

impl IndexCache {
    /// What it holds now: a walk of its entries (handles, no data copied), for the memory log.
    pub(crate) fn held(&self) -> Held {
        let (mut partitions, mut partitions_unseen, mut largest_partition) = (0, 0, 0);
        let mut by_kind = [0; KINDS.len()];
        for (_, v) in self.cache.iter() {
            if partition(&v.entry).is_some() {
                partitions += 1;
                partitions_unseen += v.unseen;
                largest_partition = largest_partition.max(v.size_bytes);
            }
            by_kind[usize::from(v.kind).min(KINDS.len() - 1)] += key_bytes() + v.size_bytes;
        }
        Held {
            weight: self.cache.weight() as usize,
            capacity: self.capacity,
            entries: self.cache.len(),
            partitions,
            partitions_unseen,
            largest_partition,
            by_kind,
            evicted: EVICTED.load(std::sync::atomic::Ordering::Relaxed),
            evicted_bytes: EVICTED_BYTES.load(std::sync::atomic::Ordering::Relaxed),
            dropped_replaced: DROPPED_REPLACED.load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Its weight and capacity, and the entries (and bytes) evicted since the process started: cheap, no walk.
    pub(crate) fn churn(&self) -> (usize, usize, u64, u64) {
        (
            self.cache.weight() as usize,
            self.capacity,
            EVICTED.load(std::sync::atomic::Ordering::Relaxed),
            EVICTED_BYTES.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Up to `capacity` bytes, `hot` of it (0 to 1) kept for entries read more than once; one shard, as Lance
    /// sizes its index cache.
    pub(crate) fn new(capacity: usize, hot: f64) -> Self {
        let options = quick_cache::OptionsBuilder::new()
            .estimated_items_capacity((capacity / (64 << 10)).clamp(32, 1_000_000))
            .weight_capacity(capacity as u64)
            .shards(1)
            .hot_allocation(hot.clamp(0.0, 1.0))
            .build()
            .expect("the cache's capacities are set");
        IndexCache {
            cache: quick_cache::sync::Cache::with_options(
                options,
                Weigh,
                Default::default(),
                Evictions,
            ),
            capacity,
        }
    }
}

#[async_trait]
impl CacheBackend for IndexCache {
    async fn get(&self, key: &InternalCacheKey, codec: Option<CacheCodec>) -> Option<CacheEntry> {
        let got = self.cache.get(key).map(|v| v.entry);
        // A miss here is loaded and inserted by the caller.
        looked_up(codec.as_ref(), got.as_ref(), got.is_some());
        got
    }

    async fn insert(
        &self,
        key: &InternalCacheKey,
        mut entry: CacheEntry,
        size_bytes: usize,
        codec: Option<CacheCodec>,
    ) {
        // The same partition again (its rows listed): what it held when it was kept.
        let unseen = match self.cache.peek(key) {
            Some(held) if Arc::ptr_eq(&held.entry, &entry) => held.unseen,
            _ => fit(&mut entry),
        };
        let kind = kind(codec.as_ref(), Some(&entry)) as u8;
        INSERTING.set(Some(*key));
        self.cache.insert(
            *key,
            Entry {
                entry,
                size_bytes: size_bytes + unseen,
                kind,
                unseen,
            },
        );
        INSERTING.set(None);
    }

    async fn get_or_insert<'a>(
        &self,
        key: &InternalCacheKey,
        loader: Pin<Box<dyn Future<Output = lance::Result<(CacheEntry, usize)>> + Send + 'a>>,
        codec: Option<CacheCodec>,
    ) -> lance::Result<(CacheEntry, bool)> {
        match self.cache.get_value_or_guard_async(key).await {
            Ok(v) => {
                looked_up(codec.as_ref(), Some(&v.entry), true);
                Ok((v.entry, true))
            }
            Err(guard) => {
                let (mut entry, size_bytes) = loader.await?;
                // Fitted before it is shared: the loader's is the only handle yet.
                let unseen = fit(&mut entry);
                looked_up(codec.as_ref(), Some(&entry), false);
                let _ = guard.insert(Entry {
                    size_bytes: size_bytes + unseen,
                    kind: kind(codec.as_ref(), Some(&entry)) as u8,
                    unseen,
                    entry: entry.clone(),
                });
                Ok((entry, false))
            }
        }
    }

    async fn clear(&self) {
        self.cache.clear();
    }

    async fn num_entries(&self) -> usize {
        self.cache.len()
    }

    async fn size_bytes(&self) -> usize {
        self.cache.weight() as usize
    }

    fn approx_num_entries(&self) -> usize {
        self.cache.len()
    }

    fn approx_size_bytes(&self) -> usize {
        self.cache.weight() as usize
    }

    fn capacity_bytes(&self) -> Option<usize> {
        Some(self.capacity)
    }

    fn deep_size_of_entries(
        &self,
        context: &mut Context,
        size_of_entry: &dyn Fn(&CacheEntry, &mut Context) -> Option<usize>,
    ) -> Option<usize> {
        Some(
            self.cache
                .iter()
                .map(|(_, v)| {
                    key_bytes()
                        + size_of_entry(&v.entry, context).map_or(v.size_bytes, |n| n + v.unseen)
                })
                .sum(),
        )
    }
}

/// What [`IndexCache::drop_replaced`] remembers of an index part: the version it last saw published and the vector
/// and other segments (index UUIDs) it had, and the segments the move before that replaced: vector ones with their
/// partition counts, keyword ones by the key of their index and the keys of their entries ([`InvertedIndexCacheKeys`],
/// a few numbers a partition).
#[derive(Default)]
struct Seen {
    version: u64,
    segments: Vec<uuid::Uuid>,
    others: Vec<uuid::Uuid>,
    replaced: Vec<(uuid::Uuid, usize)>,
    replaced_keyword: Vec<(InternalCacheKey, InvertedIndexCacheKeys)>,
}

static SEEN: std::sync::LazyLock<Mutex<HashMap<String, Seen>>> =
    std::sync::LazyLock::new(Default::default);

/// Forgets the parts seen, with the caches they were in.
pub(super) fn forget_seen() {
    SEEN.lock().unwrap().clear();
}

/// The segments of `ds`: its vector ones (the `vec` index of every part, fact or passage), and the others (keyword
/// and scalar); none if its index list can't be read.
async fn index_segments(ds: &lance::Dataset) -> Option<(Vec<uuid::Uuid>, Vec<uuid::Uuid>)> {
    use lance::index::DatasetIndexExt;
    let indices = ds.load_indices().await.ok()?;
    let (vec, others) = indices.iter().partition::<Vec<_>, _>(|i| i.name == "vec");
    Some((
        vec.iter().map(|i| i.uuid).collect(),
        others.iter().map(|i| i.uuid).collect(),
    ))
}

/// Records the key of every lookup made through it and answers none: a [`LanceCache`] over it derives a key the way
/// the session's own does (its namespaces, the key type's fields), without touching the session's cache.
#[derive(Debug, Default)]
struct KeyRecorder(Mutex<Vec<InternalCacheKey>>);

#[async_trait]
impl CacheBackend for KeyRecorder {
    async fn get(&self, key: &InternalCacheKey, _: Option<CacheCodec>) -> Option<CacheEntry> {
        self.0.lock().unwrap().push(*key);
        None
    }
    async fn insert(&self, _: &InternalCacheKey, _: CacheEntry, _: usize, _: Option<CacheCodec>) {}
    async fn get_or_insert<'a>(
        &self,
        _: &InternalCacheKey,
        loader: Pin<Box<dyn Future<Output = lance::Result<(CacheEntry, usize)>> + Send + 'a>>,
        _: Option<CacheCodec>,
    ) -> lance::Result<(CacheEntry, bool)> {
        loader.await.map(|(e, _)| (e, false))
    }
    async fn clear(&self) {}
    async fn num_entries(&self) -> usize {
        0
    }
    async fn size_bytes(&self) -> usize {
        0
    }
}

/// The key of a vector segment's state (`IvfIndexStateCacheKey`, private to Lance): the segment's UUID, with no
/// fragment-reuse index (memstore never defers index remapping, so it has none), in its dataset's namespace.
struct StateKey(uuid::Uuid);

impl lance::cache::CacheKey for StateKey {
    type ValueType = u8;

    fn key(&self) -> std::borrow::Cow<'_, str> {
        self.0.to_string().into()
    }

    fn type_name() -> &'static str {
        "IvfIndexState"
    }

    fn schema() -> lance::cache::CacheKeySchema {
        lance::cache::CacheKeySchema::new("lance.index.ivf-state-key", 1)
    }

    fn write_key(&self, builder: &mut lance::cache::KeyBuilder) {
        builder.write_fixed_bytes(self.0.as_bytes());
        builder.write_none();
    }
}

/// The keys the session caches vector segment `uuid` of the dataset at `uri` under: its state, in the dataset's
/// namespace, and each of its `partitions` partitions (IVF_RQ's and IVF_SQ's), in the segment's (`for_dataset(uri)`,
/// then `for_index(uuid)`, as Lance opens a vector index).
async fn segment_keys(
    uri: &str,
    uuid: &uuid::Uuid,
    partitions: usize,
) -> (InternalCacheKey, Vec<InternalCacheKey>) {
    use lance::index::vector::ivf::v2::IVFPartitionKey;
    let recorder = Arc::new(KeyRecorder::default());
    let dataset = lance::cache::LanceCache::with_backend(recorder.clone()).with_key_prefix(uri);
    dataset.get_with_key(&StateKey(*uuid)).await;
    let segment = dataset.with_key_prefix(&uuid.hyphenated().to_string());
    for p in 0..partitions {
        segment
            .get_with_key(&IVFPartitionKey::<FlatIndex, RabitQuantizer>::new(p))
            .await;
        segment
            .get_with_key(&IVFPartitionKey::<FlatIndex, ScalarQuantizer>::new(p))
            .await;
    }
    let mut keys = std::mem::take(&mut *recorder.0.lock().unwrap());
    let state = keys.remove(0);
    (state, keys)
}

/// The key the session caches scalar index segment `uuid` of the dataset at `uri` under (`ScalarIndexCacheKey`, in the
/// segment's namespace: `for_dataset(uri)`, then `for_index(uuid)`, as Lance opens a scalar index with no fragment
/// reuse index). A keyword segment's entry is its whole index as loaded: its terms and its documents' lengths.
async fn scalar_index_key(uri: &str, uuid: &uuid::Uuid) -> InternalCacheKey {
    let recorder = Arc::new(KeyRecorder::default());
    lance::cache::LanceCache::with_backend(recorder.clone())
        .with_key_prefix(uri)
        .with_key_prefix(&uuid.hyphenated().to_string())
        .get_unsized_with_key(&ScalarIndexCacheKey)
        .await;
    recorder.0.lock().unwrap()[0]
}

impl IndexCache {
    /// The keys of what keyword segment `uuid` of the dataset at `uri` can hold here besides its index entry, read from
    /// that entry while the cache holds it: `None` if it doesn't, or the segment isn't a keyword index.
    async fn keyword_keys(
        &self,
        uri: &str,
        uuid: &uuid::Uuid,
    ) -> Option<(InternalCacheKey, InvertedIndexCacheKeys)> {
        let key = scalar_index_key(uri, uuid).await;
        let held = self.cache.peek(&key)?;
        let index = held
            .entry
            .downcast_ref::<Arc<StoreBoundScalarIndexCacheEntry>>()?
            .index();
        let keys = index.as_any().downcast_ref::<InvertedIndex>()?.cache_keys();
        Some((key, keys))
    }

    /// Removes each of `keys` the cache holds: (entries, bytes). Millions of keys for a large keyword segment (a few
    /// per term), so the caller runs it off the async threads.
    fn remove_keys(&self, keys: &InvertedIndexCacheKeys) -> (u64, usize) {
        let (mut entries, mut bytes) = (0, 0);
        keys.for_each(|k| {
            if let Some((_, v)) = self.cache.remove(&k) {
                entries += 1;
                bytes += key_bytes() + v.size_bytes;
            }
        });
        (entries, bytes)
    }

    /// Drops what the cache holds of the vector segments `ds` no longer has, once a reader has opened `ds` (an index
    /// part, at a newer version than the last it opened) for the searches that follow.
    ///
    /// Every index update writes a new delta segment and the tidy merges it into the one beside the settled segment,
    /// each under a new UUID, and the nightly tidy rewrites the settled one too. Lance keys what it caches of a
    /// segment by its UUID, so nothing reads a replaced segment's partitions and state again, but the cache can't
    /// tell them from the rest and kept them until the cap pushed them out: a production server's index cache never
    /// evicted, and filled to its cap 6 to 8 hours after each start, mostly with segments long replaced (57k
    /// partitions held for about 1.2 GB of live ones; its vector states alone 65 to 671 MB).
    ///
    /// The keys are derived the way Lance derives them ([`segment_keys`]); a replaced segment's partition count is
    /// read from its state, opened through the version before (still on storage for an hour, `drop_old_versions`),
    /// and only when the cache holds that state: a segment never searched has nothing here. A search still running on
    /// the version before keeps what it holds (removing an entry drops only the cache's handle) and may put a
    /// partition back after this; the segments replaced at the move before are dropped again at the next move, for
    /// that.
    ///
    /// Keyword segments are replaced the same way (an update adds a delta, the tidy merges deltas into a new one, the
    /// nightly tidy rewrites all), and the server's warm-up loads every new one whole, so each replaced one stayed
    /// cached until the cap: a staging server's keyword weight grew 295 -> 347 MB in 30 minutes, with no
    /// evictions. A replaced keyword segment's entries are keyed by its partitions' terms (posting groups and lists,
    /// their metadata and positions) and documents, under its UUID: the keys are derived from its index entry, while
    /// the cache holds it, by Lance itself ([`InvertedIndexCacheKeys`], from the readers' own cache handles), and
    /// dropped with that entry; one whose entry is no longer held is left to the cap. Scalar (non-keyword) segments are
    /// left to the cache's own eviction.
    pub(crate) async fn drop_replaced(self: &Arc<Self>, ds: &lance::Dataset) {
        use lance::index::DatasetIndexInternalExt;
        let uri = ds.uri().to_string();
        let version = ds.version().version;
        let (before, again, again_keyword) = match SEEN.lock().unwrap().get(&uri) {
            Some(s) if s.version == version => return,
            Some(s) => (
                Some((s.version, s.segments.clone(), s.others.clone())),
                s.replaced.clone(),
                s.replaced_keyword.clone(),
            ),
            None => (None, Vec::new(), Vec::new()),
        };
        // Unread, nothing is taken for replaced (and what was seen is kept for the next move).
        let Some((now, now_others)) = index_segments(ds).await else {
            return;
        };
        let mut replaced = Vec::new();
        let mut replaced_keyword = Vec::new();
        if let Some((_, _, others)) = &before {
            for uuid in others.iter().filter(|u| !now_others.contains(u)) {
                if let Some(k) = self.keyword_keys(&uri, uuid).await {
                    replaced_keyword.push(k);
                }
            }
        }
        if let Some((at, segments, _)) = before {
            let gone: Vec<_> = segments.into_iter().filter(|u| !now.contains(u)).collect();
            let mut old = None;
            for uuid in gone {
                let (state, _) = segment_keys(&uri, &uuid, 0).await;
                if self.cache.peek(&state).is_none() {
                    continue;
                }
                if old.is_none() {
                    old = ds.checkout_version(at).await.ok();
                }
                let partitions = match &old {
                    Some(o) => o
                        .open_vector_index(
                            "vec",
                            &uuid,
                            &lance_index::metrics::NoOpMetricsCollector,
                        )
                        .await
                        .map_or(0, |i| i.ivf_model().num_partitions()),
                    None => 0,
                };
                replaced.push((uuid, partitions));
            }
        }
        let (mut states, mut partitions, mut bytes) = (0, 0, 0);
        let segments: Vec<(uuid::Uuid, usize)> = replaced.iter().chain(&again).copied().collect();
        for (uuid, n) in segments {
            let (state, keys) = segment_keys(&uri, &uuid, n).await;
            if let Some((_, v)) = self.cache.remove(&state) {
                states += 1;
                bytes += key_bytes() + v.size_bytes;
            }
            for k in keys {
                if let Some((_, v)) = self.cache.remove(&k) {
                    partitions += 1;
                    bytes += key_bytes() + v.size_bytes;
                }
            }
        }
        if states + partitions > 0 {
            DROPPED_REPLACED.fetch_add(states + partitions, std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "memstore: index cache dropped {} vector segments {uri} no longer has: {states} states and \
                 {partitions} partitions, {} MB",
                replaced.len() + again.len(),
                bytes >> 20
            );
        }
        // Each keyword segment's index entry, then the entries its keys name: computing and removing them all is
        // a few million steps for a large segment, so it runs off the async threads.
        let keyword: Vec<_> = replaced_keyword
            .iter()
            .chain(&again_keyword)
            .cloned()
            .collect();
        if !keyword.is_empty() {
            let t0 = std::time::Instant::now();
            let me = self.clone();
            let (indexes, entries, bytes) = tokio::task::spawn_blocking(move || {
                let (mut indexes, mut entries, mut bytes) = (0u64, 0u64, 0usize);
                for (index, keys) in &keyword {
                    if let Some((_, v)) = me.cache.remove(index) {
                        indexes += 1;
                        bytes += key_bytes() + v.size_bytes;
                    }
                    let (n, b) = me.remove_keys(keys);
                    entries += n;
                    bytes += b;
                }
                (indexes, entries, bytes)
            })
            .await
            .unwrap_or_default();
            if indexes + entries > 0 {
                DROPPED_REPLACED.fetch_add(indexes + entries, std::sync::atomic::Ordering::Relaxed);
                eprintln!(
                    "memstore: index cache dropped {} keyword segments {uri} no longer has: {indexes} indexes and \
                     {entries} postings and documents, {} MB, in {} ms",
                    replaced_keyword.len() + again_keyword.len(),
                    bytes >> 20,
                    t0.elapsed().as_millis()
                );
            }
        }
        SEEN.lock().unwrap().insert(
            uri,
            Seen {
                version,
                segments: now,
                others: now_others,
                replaced,
                replaced_keyword,
            },
        );
    }
}

/// Entries [`IndexCache::drop_replaced`] dropped since the process started: not evictions (`on_evict` doesn't see
/// them, and the churn checks read evictions), counted apart.
static DROPPED_REPLACED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
