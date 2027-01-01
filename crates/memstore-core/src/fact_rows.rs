//! Every row of a scope's facts table, decoded once per data file and shared by whoever reads them all.
//!
//! A read of every fact (a Studio listing, an unfiltered facts list, an admin's conflict check, dreaming,
//! team sharing, an extraction held for its owners) decoded every row of the table into a copy of its own: a GB on a
//! large org (939k facts), several at once when several such reads ran side by side. The rows are decoded here
//! instead, per namespace and by data file, as the table cache holds them ([`Store::rows`]): a new snapshot of the
//! table decodes only the files it added, and the files it no longer has are dropped with their rows. Each reader
//! takes the rows it may read from them as [`Arc`]s, filtering as it always did ([`crate::Session::read_decoded`]),
//! so a read holds a pointer per fact rather than a copy of each.
//!
//! What is kept is the table's rows as stored, the same for every reader: nothing a reader's access changes (an end
//! only some readers see, a quote) is kept here. A batch is only ever answered for when the caller presents that
//! same batch (by the address of each of its columns, each held weakly so no address is reused while it is kept),
//! so rows rewritten since (an erasure, a retention pass, a compaction) are never answered from an older decode.
//!
//! They are held within a budget of their own ([`budget`]), never the table cache's: a decode never makes the table
//! cache drop a scope's tables. Past it, the scopes read least recently lose their decoded rows first, never the one
//! being read.
//!
//! The search index holds a copy of the same rows (`search::rows`: every row of its parts held whole), decoded from
//! the index's own files. Both decodes pass their facts through one pool ([`share`]): a fact decoded while an equal
//! one is held by either is that one, so a row held by both is held once. The pool only ever hands a decoder a fact
//! equal to the one it just decoded itself, never answers a read, and keeps nothing alive (its entries are weak):
//! each holder keeps its own invalidation, and every reader its own filters, exactly as before.
//!
//! Once every batch of a data file is decoded, the table cache's copy of them lets go of their quote and cite (a
//! large org's were 135 of its 383 MB of cached facts), read from the decoded rows instead ([`Store::shed_facts`]):
//! each such batch's rows are kept for as long as the batch is (by its schema, which only it holds: [`shed_rows`]),
//! so it never outlives them, and every read of one gets the rows a read of the whole batch would ([`decode_facts`],
//! [`crate::decode_facts_where`], [`restored`]). The other columns stay, for the readers that read them in place
//! (the publication check, the cited-episode scans, the tallies). Past the budget, a scope's batches get their
//! quote and cite back before its decoded rows go ([`Store::unshed_facts`]). A file rewritten (an erasure, a
//! retention pass, a compaction) is a new file key read into new batches, never answered from an older decode.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use arrow_array::{Array, ArrayRef, RecordBatch, RecordBatchOptions, StringArray};
use arrow_schema::{DataType, Schema, SchemaRef};

use crate::resident::{batch_id, is_shed};
use crate::{Fact, Store, decode_facts};

/// The columns a cached facts batch lets go of once decoded ([`Store::shed_facts`]): read only by a whole read of a
/// row ([`decode_facts`]) and the search index's build (handed [`restored`] batches), never in place.
const SHED: [&str; 2] = ["quote", "cite"];

/// A facts batch the table cache keeps without its [`SHED`] columns: its decoded rows, for as long as the batch is
/// held by anyone.
struct Shed {
    /// The batch's own schema, held weakly: the entry goes once no batch holds it, and its address (the entry's key)
    /// is never reused while the entry is kept.
    schema: Weak<Schema>,
    /// The batch's identity ([`batch_id`]): a batch made from it (a filter, a slice) shares its schema, not this.
    id: usize,
    rows: Arc<Vec<DecodedFact>>,
    /// The batch's schema with every column, as stored.
    full: SchemaRef,
}

/// Every facts batch kept without its [`SHED`] columns, by the address of its schema.
static SHED_ROWS: std::sync::LazyLock<Mutex<HashMap<usize, Shed>>> =
    std::sync::LazyLock::new(Default::default);

fn schema_key(b: &RecordBatch) -> usize {
    Arc::as_ptr(&b.schema()) as *const () as usize
}

/// The decoded rows of `b`, a facts batch the table cache let go of its quote and cite of ([`Store::shed_facts`]);
/// None for a batch with every column. A batch made from one (filtered, sliced, projected) is not one: read it whole,
/// or with [`crate::decode_facts_where`]. Rather than read such a batch as if it had no quotes (a quote decides
/// what a reader who forgot its sentence is kept from), this panics.
pub fn shed_rows(b: &RecordBatch) -> Option<Arc<Vec<DecodedFact>>> {
    held(b).map(|(rows, _)| rows)
}

/// [`shed_rows`], with the batch's schema as stored. A miss panics once the registry's lock is let go of, so it is
/// never poisoned.
fn held(b: &RecordBatch) -> Option<(Arc<Vec<DecodedFact>>, SchemaRef)> {
    if !is_shed(b) {
        return None;
    }
    Some(lookup(b).expect(
        "a facts batch without its quote and cite is read only as the table cache holds it",
    ))
}

/// The registry's entry for `b`, a batch without its [`SHED`] columns: its rows and its schema as stored.
fn lookup(b: &RecordBatch) -> Option<(Arc<Vec<DecodedFact>>, SchemaRef)> {
    SHED_ROWS
        .lock()
        .unwrap()
        .get(&schema_key(b))
        .filter(|s| s.id == batch_id(b) && s.rows.len() == b.num_rows())
        .map(|s| (s.rows.clone(), s.full.clone()))
}

/// Drops the entries of the batches no one holds any more.
fn sweep_shed() {
    SHED_ROWS
        .lock()
        .unwrap()
        .retain(|_, s| s.schema.strong_count() > 0);
}

/// `b` with every column ([`SHED`]'s from its decoded rows): the batch as stored, of the same identity. None when it
/// can't be put together (never expected).
fn try_restore(b: &RecordBatch) -> Option<RecordBatch> {
    if !is_shed(b) {
        return Some(b.clone());
    }
    let (rows, full) = lookup(b)?;
    let column = |name: &str| -> ArrayRef {
        if let Some(c) = b.column_by_name(name) {
            return c.clone();
        }
        let of = |f: &Fact| match name {
            "quote" => f.quote.clone(),
            _ => f.cite.clone(),
        };
        Arc::new(rows.iter().map(|(_, f)| of(f)).collect::<StringArray>())
    };
    let columns = full
        .fields()
        .iter()
        .map(|f| column(f.name().as_str()))
        .collect();
    RecordBatch::try_new_with_options(
        full.clone(),
        columns,
        &RecordBatchOptions::new().with_row_count(Some(b.num_rows())),
    )
    .ok()
}

/// [`try_restore`], for a reader of the columns in place: a batch that can't be restored panics, as [`shed_rows`]
/// does, rather than be read as if it had no quotes.
fn restore(b: &RecordBatch) -> RecordBatch {
    try_restore(b)
        .expect("a facts batch without its quote and cite is restored only as the cache holds it")
}

/// `batches` (a data file's, as the table cache holds them) with every column: for a reader that reads the columns
/// in place, as the search index's build does.
pub(crate) fn restored(batches: &Arc<Vec<RecordBatch>>) -> Arc<Vec<RecordBatch>> {
    if !batches.iter().any(is_shed) {
        return batches.clone();
    }
    Arc::new(batches.iter().map(restore).collect())
}

/// `b` without its [`SHED`] columns, its rows `rows` kept for as long as it is; None when it holds none of them as
/// text, or is without them already.
fn shed(b: &RecordBatch, rows: &Arc<Vec<DecodedFact>>) -> Option<RecordBatch> {
    let schema = b.schema();
    let text = |n: &str| {
        schema
            .field_with_name(n)
            .is_ok_and(|f| f.data_type() == &DataType::Utf8)
    };
    if is_shed(b) || rows.len() != b.num_rows() || !SHED.iter().all(|n| text(n)) {
        return None;
    }
    let keep: Vec<&str> = schema
        .fields()
        .iter()
        .map(|f| f.name().as_str())
        .filter(|n| !SHED.contains(n))
        .collect();
    let out = crate::resident::shed(b, &keep)?;
    SHED_ROWS.lock().unwrap().insert(
        schema_key(&out),
        Shed {
            schema: Arc::downgrade(&out.schema()),
            id: batch_id(&out),
            rows: rows.clone(),
            full: schema,
        },
    );
    Some(out)
}

/// One row of the facts table as stored: the commit that wrote it, and its fact as written (no reader's view of it).
pub type DecodedFact = (Arc<str>, Arc<Fact>);

/// Every fact decoded from a row of the facts table or of the search index and held by someone now, by a hash of what
/// tells one row from another (its commit, id and end), held weakly ([`share`]). A dead entry still pins its fact's
/// allocation (not its strings, 256 bytes), so they are swept: once there are twice as many entries as were live
/// at the last sweep, and at a memory report that finds more than a tenth of them dead.
struct Pool {
    by: HashMap<u64, Weak<Fact>>,
    /// Entries live after the last sweep.
    swept: usize,
}

static POOL: std::sync::LazyLock<Mutex<Pool>> = std::sync::LazyLock::new(|| {
    Mutex::new(Pool {
        by: HashMap::new(),
        swept: 0,
    })
});

impl Pool {
    fn sweep(&mut self) {
        self.by.retain(|_, w| w.strong_count() > 0);
        if self.by.capacity() > 2 * self.by.len() {
            self.by.shrink_to_fit();
        }
        self.swept = self.by.len();
    }
}

/// `decoded` (one batch of rows, of the facts table or of the search index, as [`decode_facts`] gives them) as shared
/// rows: each commit id held once for the batch, and each fact the one another decode already holds when that one is
/// equal to it (the same row, decoded from the table or from the index), else this one, shared in turn. Only a fact
/// equal in every field is shared, so what a reader of either decode sees is what it would have decoded itself.
/// Returns the rows and the bytes of the batch's commit ids.
pub(crate) fn share(decoded: Vec<(String, Fact)>) -> (Vec<DecodedFact>, usize) {
    let mut commits: HashMap<String, Arc<str>> = HashMap::new();
    // Built into a vector of its own size: collected from `decoded` in place, it would keep that one's far larger
    // buffer (a whole fact per row) for these two pointers per row.
    let mut rows: Vec<DecodedFact> = Vec::with_capacity(decoded.len());
    let mut pool = POOL.lock().unwrap();
    for (c, f) in decoded {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (c.as_str(), &f.fact_id, f.valid_to).hash(&mut h);
        let key = h.finish();
        let fact = match pool.by.get(&key).and_then(Weak::upgrade) {
            Some(held) if *held == f => held,
            _ => {
                let fact = Arc::new(f);
                pool.by.insert(key, Arc::downgrade(&fact));
                fact
            }
        };
        let c = match commits.get(&c) {
            Some(c) => c.clone(),
            None => {
                let shared: Arc<str> = Arc::from(c.as_str());
                commits.insert(c, shared.clone());
                shared
            }
        };
        rows.push((c, fact));
    }
    if pool.by.len() > 2 * pool.swept.max(1 << 16) {
        pool.sweep();
    }
    let bytes = commits.keys().map(|c| c.len() + 16).sum();
    (rows, bytes)
}

/// The pool's entries and roughly the bytes its map takes, for the memory log: swept first when every 64th entry says
/// more than a tenth are dead.
pub(crate) fn pool_report() -> (usize, usize) {
    let mut pool = POOL.lock().unwrap();
    let (mut n, mut dead) = (0, 0);
    for w in pool.by.values().step_by(64) {
        n += 1;
        dead += usize::from(w.strong_count() == 0);
    }
    if dead * 10 > n {
        pool.sweep();
    }
    // A key, a weak pointer and a control byte a slot.
    (pool.by.len(), pool.by.capacity() * 17)
}

/// Every row of one snapshot of a namespace's facts table, decoded, in the snapshot's order.
pub struct FactRows {
    chunks: Vec<Arc<Vec<DecodedFact>>>,
    len: usize,
}

impl FactRows {
    pub fn iter(&self) -> impl Iterator<Item = &DecodedFact> {
        self.chunks.iter().flat_map(|c| c.iter())
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// One batch decoded: its first column (held weakly, so its address, the batch's identity, is never reused while
/// this is kept), its rows, and roughly how many bytes those hold.
struct Chunk {
    anchor: Option<Weak<dyn Array>>,
    rows: Arc<Vec<DecodedFact>>,
    bytes: usize,
}

impl Chunk {
    /// Whether the batch it was decoded from is still held by someone (the table cache, a reader), with every column
    /// or without its quote and cite.
    fn live(&self) -> bool {
        self.anchor.as_ref().is_some_and(|c| c.strong_count() > 0)
    }
}

/// A namespace's decoded rows: each batch's, by the addresses of its columns, and the last snapshot answered for
/// (held weakly) with what it was answered.
#[derive(Default)]
struct Decoded {
    chunks: HashMap<usize, Chunk>,
    last: Option<(Weak<Vec<RecordBatch>>, Arc<FactRows>)>,
    /// When it was last read, on [`Held::clock`]: past the budget the least recent go first.
    used: u64,
}

impl Decoded {
    fn bytes(&self) -> usize {
        self.chunks.values().map(|c| c.bytes).sum()
    }
}

/// The decoded facts of every namespace this store's readers read whole, and each namespace's turn to decode.
#[derive(Default)]
pub(crate) struct Held {
    by_ns: Mutex<HashMap<String, Decoded>>,
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    clock: AtomicU64,
}

/// The most bytes of decoded facts held, all scopes together: 2 GiB, or 15% of the memory limit when that is less.
pub fn budget() -> usize {
    crate::metrics::sized(2 << 30, 0.15)
}

impl Held {
    /// Forget `ns`'s decoded rows.
    pub(crate) fn evict(&self, ns: &str) {
        self.by_ns.lock().unwrap().remove(ns);
    }

    /// Drops the batches no one holds any more, then, past the budget ([`budget`]), the decoded rows of the scopes read
    /// least recently, never `keep`'s (the one being read): a scope bigger than the budget alone is kept and logged.
    /// The scopes whose rows it dropped.
    fn trim(&self, keep: &str) -> Vec<String> {
        let budget = budget();
        let mut by = self.by_ns.lock().unwrap();
        prune(&mut by);
        let mut total: usize = by.values().map(Decoded::bytes).sum();
        let mut dropped = vec![];
        if total <= budget {
            return dropped;
        }
        let mut victims: Vec<(String, u64, usize)> = by
            .iter()
            .filter(|(ns, _)| *ns != keep)
            .map(|(ns, d)| (ns.clone(), d.used, d.bytes()))
            .collect();
        victims.sort_by_key(|(_, used, _)| *used);
        for (ns, _, bytes) in victims {
            if total <= budget {
                break;
            }
            by.remove(&ns);
            total -= bytes;
            eprintln!(
                "memstore: decoded facts over their budget ({} MB): dropped {ns}'s ({} MB) until it is read again",
                budget >> 20,
                bytes >> 20
            );
            dropped.push(ns);
        }
        if total > budget {
            eprintln!(
                "memstore: decoded facts over their budget ({} MB) with only {keep}'s left ({} MB)",
                budget >> 20,
                total >> 20
            );
        }
        dropped
    }

    /// What is held, for the server's memory log. A fact the search index's rows hold too ([`share`]) is sized there,
    /// not here, so it counts once: estimated from every 20th fact, and a fact held by anyone else (a read under way)
    /// counts as shared until they let it go.
    pub(crate) fn report(&self) -> String {
        // The chunks taken out under the lock (a handle on each), then sampled without it.
        let (scopes, chunks) = {
            let mut by = self.by_ns.lock().unwrap();
            prune(&mut by);
            let chunks: Vec<(Arc<Vec<DecodedFact>>, usize)> = by
                .values()
                .flat_map(|d| d.chunks.values().map(|c| (c.rows.clone(), c.bytes)))
                .collect();
            (by.len(), chunks)
        };
        let (mut rows, mut bytes, mut shared) = (0, 0, 0);
        for (held, b) in &chunks {
            let (mut n, mut others) = (0, 0);
            for (_, f) in held.iter().step_by(20) {
                n += 1;
                // Held by someone besides this chunk.
                others += usize::from(Arc::strong_count(f) > 1);
            }
            rows += held.len();
            bytes += b;
            shared += (b * others).checked_div(n).unwrap_or(0);
        }
        let (pooled, pool_bytes) = pool_report();
        let shed = SHED_ROWS.lock().unwrap().len();
        crate::metrics::sized_part("decoded facts", bytes - shared.min(bytes));
        crate::metrics::sized_part("shared facts pool", pool_bytes);
        format!(
            "decoded facts {scopes} scopes {rows} rows ~{} MB (~{} MB of it the search index's rows too, sized there; \
             {shed} cached batches read their quote and cite from them), shared facts pool {pooled} ({} MB)",
            bytes >> 20,
            shared >> 20,
            pool_bytes >> 20
        )
    }
}

/// Drops the batches no one holds any more (the table cache moved past them, and no reader holds them), and the
/// scopes left with none.
fn prune(by: &mut HashMap<String, Decoded>) {
    for d in by.values_mut() {
        d.chunks.retain(|_, c| c.live());
        if d.last
            .as_ref()
            .is_some_and(|(of, _)| of.strong_count() == 0)
        {
            d.last = None;
        }
    }
    by.retain(|_, d| !d.chunks.is_empty());
    sweep_shed();
}

/// Roughly how many bytes a decoded fact holds: its allocation (with the Arc's counts), its own strings, and its share
/// of each string and list it holds with other facts ([`crate::SharedStr::heap_share`], [`list_share`]: summed over the
/// facts holding it, each counts once), each rounded up to the allocator's 16-byte size classes. The search index's
/// rows are sized with it too.
pub fn fact_heap_bytes(f: &Fact) -> usize {
    let heap = |n: usize| if n == 0 { 0 } else { n.div_ceil(16) * 16 };
    let text = |s: &String| heap(s.capacity());
    let opt = |o: Option<&crate::SharedStr>| o.map_or(0, |s| s.heap_share());
    let typed = f.typed.as_ref().map_or(0, |_| {
        heap(std::mem::size_of::<crate::TypedValue>()) + opt(f.unit())
    });
    heap(std::mem::size_of::<Fact>() + 16)
        + f.fact_id.heap_share()
        + f.entity.heap_share()
        + f.predicate.heap_share()
        + text(&f.value)
        + list_share(&f.source_episodes)
        + list_share(&f.tags)
        + opt(f.quote.as_ref())
        + opt(f.entity_type.as_ref())
        + opt(f.value_type.as_ref())
        + opt(f.value_ref.as_ref())
        + opt(f.cite.as_ref())
        + opt(f.time_basis.as_ref())
        + typed
}

/// A shared list's allocation (its counts and pointers) and its items' shares ([`crate::SharedStr::heap_share`]),
/// shared out among the values holding the list, so that summed over every holder it counts once.
pub fn list_share(l: &Arc<[crate::SharedStr]>) -> usize {
    let alloc = (16 + std::mem::size_of_val::<[crate::SharedStr]>(l)).div_ceil(16) * 16;
    let items: usize = l.iter().map(|s| s.heap_share()).sum();
    (alloc + items).div_ceil(Arc::strong_count(l))
}

/// [`fact_heap_bytes`], with the row's commit and fact pointers.
fn fact_bytes(f: &Fact) -> usize {
    fact_heap_bytes(f) + std::mem::size_of::<DecodedFact>()
}

/// `b` decoded, each commit id held once per batch and each fact shared with the search index's copy ([`share`]): a
/// batch without its quote and cite is its rows as decoded before ([`shed_rows`]).
fn decode(b: &RecordBatch) -> Chunk {
    let anchor = (b.num_columns() > 0).then(|| Arc::downgrade(b.column(0)));
    let (rows, commit_bytes) = match shed_rows(b) {
        Some(rows) => {
            let commits: std::collections::HashSet<&str> = rows.iter().map(|(c, _)| &**c).collect();
            let bytes = commits.iter().map(|c| c.len() + 16).sum();
            (rows, bytes)
        }
        None => {
            let (rows, bytes) = share(decode_facts(b, "source_episodes"));
            (Arc::new(rows), bytes)
        }
    };
    // Every 20th fact sized, as the answer log's decoded rows are.
    let (mut n, mut sampled) = (0, 0);
    for (_, f) in rows.iter().step_by(20) {
        n += 1;
        sampled += fact_bytes(f);
    }
    let bytes = (sampled * rows.len()).checked_div(n).unwrap_or(0) + commit_bytes;
    Chunk {
        anchor,
        rows,
        bytes,
    }
}

impl Store {
    /// Every row of `ns`'s facts table as this store holds it now ([`Store::rows`]), decoded and shared
    /// ([`crate::fact_rows`]). Rows as stored, for every reader alike: a read for a reader filters them as
    /// [`crate::Session::read_decoded`] does.
    pub async fn fact_rows(&self, ns: &str) -> anyhow::Result<Arc<FactRows>> {
        let rows = self.rows(ns, crate::FACTS).await?.rows;
        Ok(self.fact_rows_of(ns, &rows).await)
    }

    /// Whether this store holds `ns`'s facts decoded, of batches the table cache still holds: [`Store::fact_rows`] then
    /// reads and decodes only what was written since. Asked of the batches, not of the last snapshot answered for: the
    /// table cache swaps that for one without the quotes as soon as it is decoded ([`Store::shed_facts`]).
    pub fn fact_rows_held(&self, ns: &str) -> bool {
        let by = self.cache.facts.by_ns.lock().unwrap();
        by.get(ns)
            .is_some_and(|d| d.chunks.values().any(Chunk::live))
    }

    /// [`Store::fact_rows`], of the table's snapshot `at_least` or a later one when given ([`Store::rows_at_least`]),
    /// with the sequence number of the snapshot they are of ([`crate::Snapshot::sequence_number`]).
    pub async fn fact_rows_at_least(
        &self,
        ns: &str,
        at_least: Option<i64>,
    ) -> anyhow::Result<(Arc<FactRows>, i64)> {
        let snap = match at_least {
            Some(seq) => self.rows_at_least(ns, crate::FACTS, seq).await?,
            None => self.rows(ns, crate::FACTS).await?,
        };
        let seq = snap.sequence_number();
        Ok((self.fact_rows_of(ns, &snap.rows).await, seq))
    }

    /// `rows`, a snapshot of `ns`'s facts table, decoded: the batches decoded before (by this store, for any reader)
    /// are shared, only those not seen yet are decoded, and those `rows` no longer has are dropped. One decode at a
    /// time per namespace: the readers that ask meanwhile wait for it and share it.
    pub async fn fact_rows_of(&self, ns: &str, rows: &Arc<Vec<RecordBatch>>) -> Arc<FactRows> {
        let held = &self.cache.facts;
        let answered = |d: Option<&mut Decoded>| {
            let d = d?;
            d.used = held.clock.fetch_add(1, Ordering::Relaxed);
            d.last
                .as_ref()
                .filter(|(of, _)| of.upgrade().is_some_and(|of| Arc::ptr_eq(&of, rows)))
                .map(|(_, r)| r.clone())
        };
        if let Some(r) = answered(held.by_ns.lock().unwrap().get_mut(ns)) {
            crate::phases::mark("facts decoded before");
            return r;
        }
        let turn = held
            .turns
            .lock()
            .unwrap()
            .entry(ns.to_string())
            .or_default()
            .clone();
        let _turn = turn.lock().await;
        // The decode ahead may have been of these rows.
        if let Some(r) = answered(held.by_ns.lock().unwrap().get_mut(ns)) {
            crate::phases::mark("facts decoded meanwhile");
            return r;
        }
        let ids: Vec<usize> = rows.iter().map(batch_id).collect();
        let mut known: HashMap<usize, Arc<Vec<DecodedFact>>> = {
            let by = held.by_ns.lock().unwrap();
            by.get(ns)
                .map(|d| {
                    ids.iter()
                        .filter_map(|id| d.chunks.get(id).map(|c| (*id, c.rows.clone())))
                        .collect()
                })
                .unwrap_or_default()
        };
        let unknown: usize = rows
            .iter()
            .zip(&ids)
            .filter(|(_, id)| !known.contains_key(*id))
            .map(|(b, _)| b.num_rows())
            .sum();
        // Named in a memory jump's line while it runs; a decode of many rows is off the async workers.
        let _running = (unknown > 0)
            .then(|| crate::running::running(format!("facts decode {ns}: {unknown} rows")));
        let fresh: Vec<(usize, Chunk)> =
            crate::running::cpu(unknown >= crate::running::CPU_ROWS, || {
                rows.iter()
                    .zip(&ids)
                    .filter(|(_, id)| !known.contains_key(*id))
                    .map(|(b, id)| (*id, decode(b)))
                    .collect()
            });
        for (id, c) in &fresh {
            known.insert(*id, c.rows.clone());
        }
        let chunks: Vec<Arc<Vec<DecodedFact>>> = ids.iter().map(|id| known[id].clone()).collect();
        let len = chunks.iter().map(|c| c.len()).sum();
        let decoded = Arc::new(FactRows { chunks, len });
        crate::phases::mark(match unknown {
            0 => "facts decoded before",
            _ => "facts decoded",
        });
        {
            let mut by = held.by_ns.lock().unwrap();
            let d = by.entry(ns.to_string()).or_default();
            // Only this snapshot's batches are kept: those it no longer has were superseded.
            let mut kept: HashMap<usize, Chunk> = HashMap::new();
            let mut fresh: HashMap<usize, Chunk> = fresh.into_iter().collect();
            for id in &ids {
                if let Some(c) = fresh.remove(id).or_else(|| d.chunks.remove(id)) {
                    kept.insert(*id, c);
                }
            }
            d.chunks = kept;
            d.last = Some((Arc::downgrade(rows), decoded.clone()));
            d.used = held.clock.fetch_add(1, Ordering::Relaxed);
        }
        if unknown > 0 {
            self.shed_facts(ns);
            for dropped in held.trim(ns) {
                self.unshed_facts(&dropped);
            }
        }
        decoded
    }

    /// The rows this store holds decoded ([`Store::fact_rows`]) of each of `batches`, `ns`'s facts batches as the table
    /// cache holds them or as [`restored`] hands them out, by [`batch_id`]; a batch not decoded is left out. A batch's
    /// rows are only ever those decoded from that very batch: its first column, which the decode holds weakly so that
    /// its address is never reused while kept, and as many rows. A rewritten file (an erasure) is new batches, never
    /// answered from the decode of the ones it replaced. Nothing is decoded or kept here.
    pub(crate) fn decoded_of(
        &self,
        ns: &str,
        batches: &[RecordBatch],
    ) -> HashMap<usize, Arc<Vec<DecodedFact>>> {
        let by = self.cache.facts.by_ns.lock().unwrap();
        let Some(d) = by.get(ns) else {
            return HashMap::new();
        };
        batches
            .iter()
            .filter_map(|b| {
                let id = batch_id(b);
                let c = d.chunks.get(&id)?;
                (id != 0 && c.rows.len() == b.num_rows()).then(|| (id, c.rows.clone()))
            })
            .collect()
    }

    /// Lets each data file of `ns`'s cached facts all of whose batches are decoded keep them without their quote and
    /// cite, read from the decoded rows instead ([`shed_rows`]).
    fn shed_facts(&self, ns: &str) {
        let decoded: HashMap<usize, Arc<Vec<DecodedFact>>> =
            match self.cache.facts.by_ns.lock().unwrap().get(ns) {
                Some(d) => d
                    .chunks
                    .iter()
                    .map(|(id, c)| (*id, c.rows.clone()))
                    .collect(),
                None => return,
            };
        let mut entries = self.cache.entries.lock().unwrap();
        let Some(e) = entries.get_mut(&format!("{ns}.{}", crate::FACTS)) else {
            return;
        };
        crate::resident::replace_batches(e, |batches| {
            let rows: Vec<&Arc<Vec<DecodedFact>>> = batches
                .iter()
                .filter_map(|b| decoded.get(&batch_id(b)))
                .collect();
            if rows.len() < batches.len() {
                return None;
            }
            let shed: Vec<Option<RecordBatch>> =
                batches.iter().zip(rows).map(|(b, r)| shed(b, r)).collect();
            if shed.iter().all(Option::is_none) {
                return None;
            }
            Some(
                batches
                    .iter()
                    .zip(shed)
                    .map(|(b, s)| s.unwrap_or_else(|| b.clone()))
                    .collect(),
            )
        });
    }

    /// Gives `ns`'s cached facts batches their quote and cite back ([`restored`]), before their decoded rows go. Put
    /// together outside the table cache's lock (a large scope's take a while), then swapped in for the files the cache
    /// still holds as they were; a file that can't be restored stays as it is, its rows kept with it.
    fn unshed_facts(&self, ns: &str) {
        let key = format!("{ns}.{}", crate::FACTS);
        let shed: Vec<Arc<Vec<RecordBatch>>> = match self.cache.entries.lock().unwrap().get(&key) {
            Some(e) => e
                .files
                .values()
                .filter(|b| b.iter().any(is_shed))
                .cloned()
                .collect(),
            None => return,
        };
        let restored: HashMap<usize, Vec<RecordBatch>> = shed
            .iter()
            .filter_map(|b| {
                let full: Option<Vec<RecordBatch>> = b.iter().map(try_restore).collect();
                Some((Arc::as_ptr(b) as usize, full?))
            })
            .collect();
        let mut entries = self.cache.entries.lock().unwrap();
        let Some(e) = entries.get_mut(&key) else {
            return;
        };
        let mut held: HashMap<usize, Vec<RecordBatch>> = HashMap::new();
        for b in e.files.values() {
            if let Some(full) = restored.get(&(Arc::as_ptr(b) as usize)) {
                held.insert(batch_id(&b[0]), full.clone());
            }
        }
        crate::resident::replace_batches(e, |batches| {
            batches
                .first()
                .and_then(|b| held.remove(&batch_id(b)))
                .filter(|full| full.len() == batches.len())
        });
    }
}
