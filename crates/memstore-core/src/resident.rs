//! What a table's reader decoded of the cached batches, kept in the table cache with them, and the columns only that
//! decode reads let go of.
//!
//! A table read whole by a reader that decodes every row (the answer log's listing) was held twice: as the table
//! cache's Arrow batches, every column, and as the reader's decoded rows, which hold the same text again. A large
//! org's answer log was 613 MB of Arrow beside 380 MB decoded. Now the decode of a batch is kept here, in the cache
//! entry beside the batch ([`Store::decoded`]), and once a batch is decoded it keeps only the columns the table's other
//! readers name (`keep`, and the first, whose address is a batch's identity): the rest is read from the decoded rows. A table with a reader that reads its columns in place for what it decodes
//! elsewhere can't let them go, and isn't decoded here.
//!
//! A decode goes with its batch: it is kept only while the entry holds that batch, carried by a reload only with the
//! batches it keeps ([`carried`]), and dropped with the entry. A file rewritten (an erasure, a retention pass, a
//! compaction) or given new row deletes is a new file key, read into new batches that nothing was decoded from, so no
//! decode of an older copy ever answers for it. Every reader still filters the rows it is handed exactly as before:
//! what is kept is the table as stored, the same for every reader.
//!
//! A batch whose columns were let go of carries [`SHED`] in its schema's metadata. A reader handed one that isn't
//! decoded (its snapshot was read before the cache moved past it: a reload dropped its file, or the budget the
//! scope) is told [`Moved`] and reads the table again, which loads every column of what it has to decode.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arrow_array::{RecordBatch, RecordBatchOptions};

use crate::{CacheEntry, Store};

/// Schema metadata marking a batch that keeps only some of its columns ([`Store::decoded`]).
pub const SHED: &str = "memstore.shed";

/// Whether `b` let go of columns once a reader decoded it.
pub fn is_shed(b: &RecordBatch) -> bool {
    b.schema().metadata().contains_key(SHED)
}

/// A batch's identity: the address of its first column, shared by every read of the same data file, and by the batch
/// with its other columns let go of.
pub fn batch_id(b: &RecordBatch) -> usize {
    match b.num_columns() {
        0 => 0,
        _ => Arc::as_ptr(b.column(0)) as *const () as usize,
    }
}

/// One batch decoded by its table's reader, with roughly the bytes it holds.
#[derive(Clone)]
pub(crate) struct Decoded {
    rows: Arc<dyn Any + Send + Sync>,
    bytes: usize,
}

/// The decoded batches of a cache entry, by [`batch_id`].
pub(crate) type Decodes = Arc<HashMap<usize, Decoded>>;

/// About how many bytes of rows [`Store::decoded`] decodes before it keeps them in the cache and lets the batches they
/// came from go of their other columns. Kept only once the whole table was decoded, a large org's answer log held
/// every column of every batch (454 MB on staging, 115k rows) beside the rows decoded from them (255 MB) until the
/// end: a GB taken for a moment to keep 300 MB. Now the columns go as the decode goes.
const KEEP_EVERY: usize = 16 << 20;

/// The decodes of `from` (the entry held now, the one a load began from) whose batches `files` keeps.
pub(crate) fn carried(
    files: &HashMap<String, Arc<Vec<RecordBatch>>>,
    from: [Option<&CacheEntry>; 2],
) -> Decodes {
    if from.iter().flatten().all(|e| e.decoded.is_empty()) {
        return Decodes::default();
    }
    let mut out = HashMap::new();
    for b in files.values().flat_map(|b| b.iter()) {
        let id = batch_id(b);
        if let Some(d) = from.iter().flatten().find_map(|e| e.decoded.get(&id)) {
            out.insert(id, d.clone());
        }
    }
    Arc::new(out)
}

/// The bytes of what readers decoded of an entry's batches.
pub(crate) fn bytes(e: &CacheEntry) -> usize {
    e.decoded.values().map(|d| d.bytes).sum()
}

/// A batch handed to [`Store::decoded`] kept only some columns and is no longer decoded in the cache: the snapshot it
/// came from was read before the cache moved past it. Read the table again.
#[derive(Debug)]
pub struct Moved;

impl std::fmt::Display for Moved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the cached table moved past the rows read")
    }
}

impl std::error::Error for Moved {}

/// `b` with only its first column and the columns `keep` names, marked [`SHED`]: the same column arrays, so its
/// identity and every kept value are the batch's own. None when it keeps every column already.
pub(crate) fn shed(b: &RecordBatch, keep: &[&str]) -> Option<RecordBatch> {
    if is_shed(b) {
        return None;
    }
    let schema = b.schema();
    let kept: Vec<usize> = (0..b.num_columns())
        .filter(|&i| i == 0 || keep.contains(&schema.field(i).name().as_str()))
        .collect();
    if kept.len() == b.num_columns() {
        return None;
    }
    let mut metadata = schema.metadata().clone();
    metadata.insert(SHED.into(), "1".into());
    let fields: Vec<_> = kept.iter().map(|&i| schema.field(i).clone()).collect();
    RecordBatch::try_new_with_options(
        Arc::new(arrow_schema::Schema::new_with_metadata(fields, metadata)),
        kept.iter().map(|&i| b.column(i).clone()).collect(),
        &RecordBatchOptions::new().with_row_count(Some(b.num_rows())),
    )
    .ok()
}

/// Puts in place of each data file's batches in `e` what `with` makes of them (None: they stay), and in the
/// snapshot's rows, in their order, each batch as its file's became. `with` keeps each batch's first column, so its
/// identity ([`batch_id`]) is the batch's own.
pub(crate) fn replace_batches(
    e: &mut CacheEntry,
    mut with: impl FnMut(&[RecordBatch]) -> Option<Vec<RecordBatch>>,
) {
    let mut swapped: HashMap<usize, RecordBatch> = HashMap::new();
    for batches in e.files.values_mut() {
        let Some(new) = with(batches.as_slice()) else {
            continue;
        };
        for b in &new {
            swapped.insert(batch_id(b), b.clone());
        }
        *batches = Arc::new(new);
    }
    if !swapped.is_empty() {
        e.snap.rows = Arc::new(
            e.snap
                .rows
                .iter()
                .map(|b| {
                    swapped
                        .get(&batch_id(b))
                        .cloned()
                        .unwrap_or_else(|| b.clone())
                })
                .collect(),
        );
    }
}

impl Store {
    /// Each batch of `rows` (a snapshot of `ns.name`, as [`Store::rows`] or [`Store::side_rows`] gave it), in order,
    /// as `decode` makes it: the decode the table cache keeps with the batch, else decoded now, and kept with it while
    /// the cache holds it. Once a batch is decoded, the cache's copy of it keeps only its first column and the columns
    /// `keep` names (those other readers of the table read from its batches), every [`KEEP_EVERY`] bytes decoded as
    /// the decode goes, and each batch of `rows` is let go of here once decoded: a caller's other columns of the
    /// rows go with them, rather than all at the end (the list of `rows` is copied when another holds it too, never
    /// its columns). `decode` is the
    /// one decoder of `T` this table has (`T` names it: one table, one reader keeping decodes), gives the decoded
    /// rows and roughly their bytes, and is only ever handed a batch with every column. [`Moved`]: a batch of `rows`
    /// kept only some columns and is no longer decoded; read the table again and call this with what it gives.
    pub fn decoded<T: Any + Send + Sync>(
        &self,
        ns: &str,
        name: &str,
        rows: Arc<Vec<RecordBatch>>,
        keep: &[&str],
        decode: impl Fn(&RecordBatch) -> (T, usize),
    ) -> Result<Vec<Arc<T>>, Moved> {
        let key = format!("{ns}.{name}");
        let held = self
            .cache
            .entries
            .lock()
            .unwrap()
            .get(&key)
            .map(|e| e.decoded.clone())
            .unwrap_or_default();
        let (mut fresh, mut fresh_bytes): (Vec<(usize, Decoded)>, usize) = (vec![], 0);
        let mut out = Vec::with_capacity(rows.len());
        for b in Arc::unwrap_or_clone(rows) {
            let id = batch_id(&b);
            if let Some(t) = held
                .get(&id)
                .and_then(|d| d.rows.clone().downcast::<T>().ok())
            {
                out.push(t);
                continue;
            }
            if is_shed(&b) {
                // What was decoded so far stays with its batches, as a decode that ran to the end would keep it.
                if !fresh.is_empty() {
                    self.keep_decoded(&key, fresh, keep);
                }
                return Err(Moved);
            }
            let (t, bytes) = decode(&b);
            drop(b);
            let t = Arc::new(t);
            fresh.push((
                id,
                Decoded {
                    rows: t.clone(),
                    bytes,
                },
            ));
            out.push(t);
            fresh_bytes += bytes;
            if fresh_bytes >= KEEP_EVERY {
                self.keep_decoded(&key, std::mem::take(&mut fresh), keep);
                fresh_bytes = 0;
            }
        }
        if !fresh.is_empty() {
            self.keep_decoded(&key, fresh, keep);
        }
        Ok(out)
    }

    /// Keeps `fresh` decodes with their batches in `key`'s cache entry (those it still holds), then lets every decoded
    /// batch keep only the columns `keep` names (and the first).
    fn keep_decoded(&self, key: &str, fresh: Vec<(usize, Decoded)>, keep: &[&str]) {
        let mut entries = self.cache.entries.lock().unwrap();
        let Some(e) = entries.get_mut(key) else {
            return;
        };
        let held: HashSet<usize> = e
            .files
            .values()
            .flat_map(|b| b.iter())
            .map(batch_id)
            .collect();
        let mut decoded = (*e.decoded).clone();
        for (id, d) in fresh {
            if held.contains(&id) {
                decoded.insert(id, d);
            }
        }
        replace_batches(e, |batches| {
            let shed: Vec<Option<RecordBatch>> = batches
                .iter()
                .map(|b| match decoded.contains_key(&batch_id(b)) {
                    true => shed(b, keep),
                    false => None,
                })
                .collect();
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
        e.decoded = Arc::new(decoded);
    }
}
