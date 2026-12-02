//! Every row of a scope's facts table, decoded once per data file and shared by whoever reads them all.
//!
//! A read of every fact (a Studio listing, an unfiltered facts list, an admin's conflict check, dreaming,
//! aggregation, an extraction held for its owners) decoded every row of the table into a copy of its own: a GB on a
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

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use arrow_array::{Array, RecordBatch};

use crate::{Fact, Store, decode_facts};

/// One row of the facts table as stored: the commit that wrote it, and its fact as written (no reader's view of it).
pub type DecodedFact = (Arc<str>, Arc<Fact>);

/// Every fact decoded from a row of the facts table or of the search index and held by someone now, by a hash of what
/// tells one row from another (its commit, id and end), held weakly ([`share`]). A dead entry still pins its fact's
/// allocation (not its strings, about 400 bytes), so they are swept: once there are twice as many entries as were live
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
        (c.as_str(), f.fact_id.as_str(), f.valid_to).hash(&mut h);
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

/// One batch decoded: its columns (held weakly, so their addresses are never reused while this is kept), its rows,
/// and roughly how many bytes those hold.
struct Chunk {
    columns: Vec<Weak<dyn Array>>,
    rows: Arc<Vec<DecodedFact>>,
    bytes: usize,
}

impl Chunk {
    /// Whether the batch it was decoded from is still held by someone (the table cache, a reader).
    fn live(&self) -> bool {
        self.columns.first().is_some_and(|c| c.strong_count() > 0)
    }
}

/// A namespace's decoded rows: each batch's, by the addresses of its columns, and the last snapshot answered for
/// (held weakly) with what it was answered.
#[derive(Default)]
struct Decoded {
    chunks: HashMap<Vec<usize>, Chunk>,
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

/// The most bytes of decoded facts held, all scopes together (`AMPUP_MEMORY_DECODED_FACTS_BYTES`; default 2 GiB, or
/// 15% of the memory limit when that is less; 0 no cap).
pub fn budget() -> usize {
    std::env::var("AMPUP_MEMORY_DECODED_FACTS_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| crate::metrics::sized(2 << 30, 0.15))
}

impl Held {
    /// Forget `ns`'s decoded rows.
    pub(crate) fn evict(&self, ns: &str) {
        self.by_ns.lock().unwrap().remove(ns);
    }

    /// Drops the batches no one holds any more, then, past the budget ([`budget`]), the decoded rows of the scopes read
    /// least recently, never `keep`'s (the one being read): a scope bigger than the budget alone is kept and logged.
    fn trim(&self, keep: &str) {
        let budget = budget();
        let mut by = self.by_ns.lock().unwrap();
        prune(&mut by);
        let mut total: usize = by.values().map(Decoded::bytes).sum();
        if budget == 0 || total <= budget {
            return;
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
        }
        if total > budget {
            eprintln!(
                "memstore: decoded facts over their budget ({} MB) with only {keep}'s left ({} MB)",
                budget >> 20,
                total >> 20
            );
        }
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
        crate::metrics::sized_part("decoded facts", bytes - shared.min(bytes));
        crate::metrics::sized_part("shared facts pool", pool_bytes);
        format!(
            "decoded facts {scopes} scopes {rows} rows ~{} MB (~{} MB of it the search index's rows too, sized there), \
             shared facts pool {pooled} ({} MB)",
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
}

/// A batch's identity: the address of each of its columns, shared by every read of the same data file.
fn identity(b: &RecordBatch) -> Vec<usize> {
    b.columns()
        .iter()
        .map(|c| Arc::as_ptr(c) as *const () as usize)
        .collect()
}

/// Roughly how many bytes a decoded fact holds: its allocation (with the Arc's counts) and each of its strings and
/// lists, each rounded up to the allocator's 16-byte size classes.
fn fact_bytes(f: &Fact) -> usize {
    let heap = |n: usize| if n == 0 { 0 } else { n.div_ceil(16) * 16 };
    let text = |s: &String| heap(s.capacity());
    let opt = |o: &Option<String>| o.as_ref().map_or(0, text);
    let list = |l: &Vec<String>| heap(l.capacity() * 24) + l.iter().map(text).sum::<usize>();
    heap(std::mem::size_of::<Fact>() + 16)
        + text(&f.fact_id)
        + text(&f.entity)
        + text(&f.predicate)
        + text(&f.value)
        + list(&f.source_episodes)
        + list(&f.tags)
        + opt(&f.quote)
        + opt(&f.entity_type)
        + opt(&f.value_type)
        + opt(&f.value_ref)
        + opt(&f.unit)
        + opt(&f.cite)
        + opt(&f.time_basis)
        // The row: its commit and fact pointers.
        + std::mem::size_of::<DecodedFact>()
}

/// `b` decoded, each commit id held once per batch and each fact shared with the search index's copy ([`share`]).
fn decode(b: &RecordBatch) -> Chunk {
    let (rows, commit_bytes) = share(decode_facts(b, "source_episodes"));
    // Every 20th fact sized, as the answer log's decoded rows are.
    let (mut n, mut sampled) = (0, 0);
    for (_, f) in rows.iter().step_by(20) {
        n += 1;
        sampled += fact_bytes(f);
    }
    let bytes = (sampled * rows.len()).checked_div(n).unwrap_or(0) + commit_bytes;
    Chunk {
        columns: b.columns().iter().map(Arc::downgrade).collect(),
        rows: Arc::new(rows),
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
        let ids: Vec<Vec<usize>> = rows.iter().map(identity).collect();
        let mut known: HashMap<Vec<usize>, Arc<Vec<DecodedFact>>> = {
            let by = held.by_ns.lock().unwrap();
            by.get(ns)
                .map(|d| {
                    ids.iter()
                        .filter_map(|id| d.chunks.get(id).map(|c| (id.clone(), c.rows.clone())))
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
        let fresh: Vec<(Vec<usize>, Chunk)> =
            crate::running::cpu(unknown >= crate::running::CPU_ROWS, || {
                rows.iter()
                    .zip(&ids)
                    .filter(|(_, id)| !known.contains_key(*id))
                    .map(|(b, id)| (id.clone(), decode(b)))
                    .collect()
            });
        for (id, c) in &fresh {
            known.insert(id.clone(), c.rows.clone());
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
            let mut kept: HashMap<Vec<usize>, Chunk> = HashMap::new();
            let mut fresh: HashMap<Vec<usize>, Chunk> = fresh.into_iter().collect();
            for id in &ids {
                if let Some(c) = fresh.remove(id).or_else(|| d.chunks.remove(id)) {
                    kept.insert(id.clone(), c);
                }
            }
            d.chunks = kept;
            d.last = Some((Arc::downgrade(rows), decoded.clone()));
            d.used = held.clock.fetch_add(1, Ordering::Relaxed);
        }
        if unknown > 0 {
            held.trim(ns);
        }
        decoded
    }
}
