//! Text columns whose values repeat down a table's rows, held in the table cache with each value once per batch.
//!
//! Every row of a summary run names every episode of the run's batch, comma-joined (`aggregates.episodes`), so a
//! run's rows (one per item, element and flag) each carried the same list: on a large org that one column was most
//! of the cached summaries (489 of 529 MB, 92,786 rows), and the run's aggregator and the element keys repeat too.
//! An extraction record names its commit, its episode (each read writes a row per extractor) and its extractor (one
//! model name on nearly every row): 210 of 249 MB of a large org's cached records (1.2M rows). The cache now holds
//! such a column of a batch read from storage as a dictionary (each distinct value once, and a 4-byte key a row)
//! when that is smaller ([`code`]), and its readers read it through [`Text`], which reads either.
//!
//! A fact row names its commit and the episodes it was read from, and a commit's facts lie together, so a batch's
//! rows repeat them; its subject, predicate and types repeat too. On a large org (783k facts) those six columns were
//! 150 of the 306 MB of cached facts, and 32 MB held coded.
//!
//! The same holds elsewhere. An episode row names its commit (an ingest's episodes share one), its source (a
//! document's versions share it) and its ACL (1,253 distinct lists across 254k episodes of a large org); a ledger row
//! its scope, branch and actor (82, 22 and 327 distinct values across 238k rows); a summary row its commit, goal,
//! subject, kind, value and audience (a run's rows share them); a fact row how its time is known (a few values). On
//! a large org those columns were 79 MB of the cached tables as read, and 23 MB held coded. A batch whose column
//! holds a null (older facts have no time basis) keeps that column as stored.
//!
//! The extraction records go further ([`HELD`]): each file is held as one batch, coded across the whole file, since
//! an episode's records lie far apart in it; and the columns no reader of the cached records reads (when a record
//! was written, what its read cost) are not held.
//!
//! Every table's batches read from storage are also held at the size of their data ([`fit`]). The Parquet reader
//! grows a text column's values as it decodes them, doubling, so a batch was held with about a quarter more than its
//! text again: a large org's cached facts kept 66 MB of buffers for their 50 MB of values, and its answer log, until
//! its rows are decoded, 526 MB for 343. Each buffer is let shrink to its length once, as the load installs it.
//!
//! Only the cache's copy is coded, as a load installs it: a rewrite, an erasure, a compaction and their checksums
//! read the table's files from storage, as stored, every column. Every row says what it said: a reader is handed the
//! same values, in the same rows and order, and filters them exactly as before.

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::builder::StringBuilder;
use arrow_array::cast::AsArray;
use arrow_array::types::Int32Type;
use arrow_array::{
    Array, ArrayRef, DictionaryArray, Int32Array, RecordBatch, RecordBatchOptions, StringArray,
};

/// How the cache holds a table's batches read from storage: which text columns it codes, which columns it doesn't
/// hold at all, and whether a file's batches are held as one.
struct Held {
    table: &'static str,
    /// Coded where that is smaller ([`code_parts`]). Each reader of them reads through [`Text`]
    /// ([`crate::strings`], [`crate::optional_strings`], [`crate::text`]): one that reads a column as a
    /// `StringArray` would find none.
    coded: &'static [&'static str],
    /// Not held: no reader of the cached rows reads them (a reader asking finds no such column). They stay in
    /// storage, where a rewrite, an erasure and a compaction read them. Never the first column, a batch's identity.
    unheld: &'static [&'static str],
    /// A file's batches held as one batch, its coded columns coded across the whole file: a value that recurs
    /// far apart in the file is held once, not once in each 1,024-row batch the reader decodes it into.
    whole: bool,
}

const HELD: [Held; 5] = [
    Held {
        table: crate::AGGREGATES,
        coded: &[
            "episodes",
            "aggregator",
            "key",
            "commit_id",
            "goal",
            "subject",
            "kind",
            "value",
            "audience",
        ],
        unheld: &[],
        whole: false,
    },
    Held {
        table: crate::EPISODES,
        coded: &["commit_id", "source", "acl"],
        unheld: &[],
        whole: false,
    },
    // The ledger's commit ids and parents are each a row's own: only what names a scope, branch and actor is coded.
    Held {
        table: crate::LEDGER,
        coded: &["scope", "branch", "actor"],
        unheld: &[],
        whole: false,
    },
    // A fact's quote and cite are never coded: once a file's rows are decoded the cache lets go of them
    // ([`crate::fact_rows`]), which it does only to a batch that holds them as stored.
    Held {
        table: crate::FACTS,
        coded: &[
            "commit_id",
            "source_episodes",
            "entity",
            "predicate",
            "entity_type",
            "value_type",
            "time_basis",
        ],
        unheld: &[],
        whole: false,
    },
    // An extraction record's episode recurs once per extractor that read it, each read committed at its own time
    // (the everyday extraction, a backfill, the skills compiler), so in a compacted file its rows lie hundreds of
    // thousands of rows apart: coded a batch at a time, nearly every row's episode was a value of its own (75 of a
    // large org's 124 MB of records, 1.2M rows). Every reader of the cached records ([`crate::Store::episode_reads`],
    // the reads behind [`crate::Store::extracted`], arrivals) reads the commit, episode, extractor and facts alone:
    // when a record was written and what its read cost (the tokens) are not held.
    Held {
        table: crate::EXTRACTIONS,
        coded: &["commit_id", "episode_id", "extractor"],
        unheld: &["recorded_at", "input_tokens", "output_tokens", "cost_usd"],
        whole: true,
    },
];

/// A text column as the table cache holds it: as stored, or coded ([`code`]).
#[derive(Clone, Copy)]
pub enum Text<'a> {
    Plain(&'a StringArray),
    Coded(&'a DictionaryArray<Int32Type>, &'a StringArray),
}

impl<'a> Text<'a> {
    /// `c` as text; None if it holds no text.
    pub fn of(c: &'a dyn Array) -> Option<Text<'a>> {
        if let Some(s) = c.as_string_opt::<i32>() {
            return Some(Text::Plain(s));
        }
        let d = c.as_dictionary_opt::<Int32Type>()?;
        Some(Text::Coded(d, d.values().as_string_opt::<i32>()?))
    }

    pub fn len(&self) -> usize {
        match self {
            Text::Plain(s) => s.len(),
            Text::Coded(d, _) => d.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_null(&self, i: usize) -> bool {
        match self {
            Text::Plain(s) => s.is_null(i),
            Text::Coded(d, _) => d.is_null(i),
        }
    }

    /// Row `i`'s value (an empty string for a null, as a `StringArray` reads it).
    pub fn value(&self, i: usize) -> &'a str {
        match self {
            Text::Plain(s) => s.value(i),
            Text::Coded(_, _) if self.is_null(i) => "",
            Text::Coded(d, v) => v.value(d.keys().value(i) as usize),
        }
    }
}

/// What `f` says of a row's value of `t`, by the row: asked once for each distinct value of a coded column, however many
/// rows hold it, and once a row of one held as stored. `f` must answer the same each time for the same value.
pub(crate) fn by_value<'a>(
    t: Text<'a>,
    mut f: impl FnMut(&'a str) -> bool,
) -> impl FnMut(usize) -> bool {
    let mut said: Vec<Option<bool>> = match t {
        Text::Plain(_) => vec![],
        Text::Coded(_, v) => vec![None; v.len()],
    };
    move |i| match t {
        Text::Coded(d, v) if !d.is_null(i) => {
            let key = d.keys().value(i) as usize;
            *said[key].get_or_insert_with(|| f(v.value(key)))
        }
        _ => f(t.value(i)),
    }
}

/// Column `col` of `b` as text; None if it has no such column, or it holds no text.
pub fn text<'a>(b: &'a RecordBatch, col: &str) -> Option<Text<'a>> {
    b.column_by_name(col).and_then(|c| Text::of(c.as_ref()))
}

/// Column `col` of `b` as text; None if it has no such column. One that holds no text panics, as reading it as a
/// `StringArray` would: for a reader that takes a missing column for rows written before it existed, never a column
/// of another type for one it may skip.
pub fn text_of<'a>(b: &'a RecordBatch, col: &str) -> Option<Text<'a>> {
    b.column_by_name(col)
        .map(|c| Text::of(c.as_ref()).unwrap_or_else(|| panic!("{col} holds no text")))
}

/// The batches of `files` a load read from storage (not those it kept from `kept`, the entry it began from), each
/// held at the size of its data ([`fit`]), and as table `name`'s [`HELD`] says: its coded columns coded where that is
/// smaller, its unheld columns let go of, and a whole table's file as one batch.
pub(crate) fn code(
    name: &str,
    files: &mut HashMap<String, Arc<Vec<RecordBatch>>>,
    kept: Option<&HashMap<String, Arc<Vec<RecordBatch>>>>,
) {
    let held = HELD.iter().find(|h| h.table == name);
    for (key, batches) in files.iter_mut() {
        if kept
            .and_then(|k| k.get(key))
            .is_some_and(|k| Arc::ptr_eq(k, batches))
        {
            continue;
        }
        fit(batches);
        let Some(held) = held else {
            continue;
        };
        let one = match held.whole && batches.len() > 1 {
            true => whole_file(batches, held),
            false => None,
        };
        if let Some(b) = one {
            *batches = Arc::new(vec![b]);
            continue;
        }
        let coded: Vec<Option<RecordBatch>> = batches.iter().map(|b| code_batch(b, held)).collect();
        if coded.iter().all(Option::is_none) {
            continue;
        }
        *batches = Arc::new(
            batches
                .iter()
                .zip(coded)
                .map(|(b, c)| c.unwrap_or_else(|| b.clone()))
                .collect(),
        );
    }
}

/// `batches`, just read from storage, with every buffer under their columns shrunk to its length: the same batches,
/// columns and values, in the same allocations made smaller (each reallocated in place where the allocator can).
/// First, before any column is coded or joined, while the reader's columns are still held by their batch alone; a
/// buffer anyone else holds is left as it is. A batch is put back together from its own schema, columns and row
/// count, which it already passed, so that can't fail; and a copy kept to fall back to would hold every column a
/// second time, so none would shrink. The columns stay the same `Arc`s (shrunk in place), so a batch's identity (its
/// first column's address) is the one it was read with.
fn fit(batches: &mut Arc<Vec<RecordBatch>>) {
    let Some(batches) = Arc::get_mut(batches) else {
        return;
    };
    *batches = std::mem::take(batches)
        .into_iter()
        .map(|b| {
            let (schema, mut columns, rows) = b.into_parts();
            for c in &mut columns {
                c.shrink_to_fit();
            }
            RecordBatch::try_new_with_options(
                schema,
                columns,
                &RecordBatchOptions::new().with_row_count(Some(rows)),
            )
            .expect("a batch's own schema and columns")
        })
        .collect();
}

/// The columns of `schema` the cache holds, by index: all but `held`'s unheld ones (never the first).
fn held_columns(schema: &arrow_schema::Schema, held: &Held) -> Vec<usize> {
    (0..schema.fields().len())
        .filter(|&i| i == 0 || !held.unheld.contains(&schema.field(i).name().as_str()))
        .collect()
}

/// `b` with `held`'s unheld columns let go of and each of its coded columns held as stored coded, where that is
/// smaller; None if nothing changed.
fn code_batch(b: &RecordBatch, held: &Held) -> Option<RecordBatch> {
    let schema = b.schema();
    let keep = held_columns(&schema, held);
    let mut changed = keep.len() < schema.fields().len();
    let mut fields = vec![];
    let mut columns = vec![];
    for i in keep {
        let f = schema.field(i);
        let coded = match held.coded.contains(&f.name().as_str()) {
            true => b
                .column(i)
                .as_string_opt::<i32>()
                .and_then(|s| code_parts(&[s])),
            false => None,
        };
        match coded {
            Some(c) => {
                fields.push(f.clone().with_data_type(c.data_type().clone()));
                columns.push(Arc::new(c) as ArrayRef);
                changed = true;
            }
            None => {
                fields.push(f.clone());
                columns.push(b.column(i).clone());
            }
        }
    }
    if !changed {
        return None;
    }
    batch(&schema, fields, columns, b.num_rows())
}

/// A file's `batches` as one batch, as `held` holds it: its coded columns coded across every batch (one set of
/// values, where that is smaller), the rest of its held columns joined. None when its batches differ in their
/// columns, or a column can't be joined.
fn whole_file(batches: &[RecordBatch], held: &Held) -> Option<RecordBatch> {
    let schema = batches.first()?.schema();
    if batches.iter().any(|b| b.schema() != schema) {
        return None;
    }
    let rows = batches.iter().map(RecordBatch::num_rows).sum();
    let mut fields = vec![];
    let mut columns = vec![];
    for i in held_columns(&schema, held) {
        let f = schema.field(i);
        let parts: Vec<&dyn Array> = batches.iter().map(|b| b.column(i).as_ref()).collect();
        let strings: Option<Vec<&StringArray>> = match held.coded.contains(&f.name().as_str()) {
            true => parts.iter().map(|c| c.as_string_opt::<i32>()).collect(),
            false => None,
        };
        let coded = strings.and_then(|s| code_parts(&s));
        match coded {
            Some(c) => {
                fields.push(f.clone().with_data_type(c.data_type().clone()));
                columns.push(Arc::new(c) as ArrayRef);
            }
            None => {
                fields.push(f.clone());
                columns.push(arrow_select::concat::concat(&parts).ok()?);
            }
        }
    }
    batch(&schema, fields, columns, rows)
}

/// A batch of `columns` under `fields`, with `schema`'s metadata.
fn batch(
    schema: &arrow_schema::Schema,
    fields: Vec<arrow_schema::Field>,
    columns: Vec<ArrayRef>,
    rows: usize,
) -> Option<RecordBatch> {
    RecordBatch::try_new_with_options(
        Arc::new(arrow_schema::Schema::new_with_metadata(
            fields,
            schema.metadata().clone(),
        )),
        columns,
        &RecordBatchOptions::new().with_row_count(Some(rows)),
    )
    .ok()
}

/// `parts`, one after another, as one dictionary column: each distinct value once and a key a row; None unless that
/// is smaller than the parts as stored, or if any holds a null (the coded columns never do). A run's rows lie
/// together, so a row is first compared with the one before it, and only a new value looked up.
fn code_parts(parts: &[&StringArray]) -> Option<DictionaryArray<Int32Type>> {
    if parts.iter().any(|s| s.null_count() > 0) {
        return None;
    }
    let rows: usize = parts.iter().map(|s| s.len()).sum();
    let mut at: HashMap<&str, i32> = HashMap::new();
    let mut values: Vec<&str> = vec![];
    let mut keys: Vec<i32> = Vec::with_capacity(rows);
    let mut last: Option<(&str, i32)> = None;
    for s in parts {
        for i in 0..s.len() {
            let v = s.value(i);
            let k = match last {
                Some((l, k)) if l == v => k,
                _ => *at.entry(v).or_insert_with(|| {
                    values.push(v);
                    values.len() as i32 - 1
                }),
            };
            last = Some((v, k));
            keys.push(k);
        }
    }
    let bytes: usize = values.iter().map(|v| v.len()).sum();
    let plain: usize = parts
        .iter()
        .map(|s| s.value_data().len() + 4 * (s.len() + 1))
        .sum();
    let coded = bytes + 4 * (values.len() + 1) + 4 * rows;
    if values.is_empty() || coded >= plain {
        return None;
    }
    let mut b = StringBuilder::with_capacity(values.len(), bytes);
    for v in values {
        b.append_value(v);
    }
    DictionaryArray::try_new(Int32Array::from(keys), Arc::new(b.finish())).ok()
}
