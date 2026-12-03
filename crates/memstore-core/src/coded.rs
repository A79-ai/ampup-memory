//! Text columns whose values repeat down a table's rows, held in the table cache with each value once per batch.
//!
//! Every row of a summary run names every episode of the run's batch, comma-joined (`aggregates.episodes`), so a
//! run's rows (one per item, element and flag) each carried the same list: on a large org that one column was most
//! of the cached summaries (489 of 529 MB, 92,786 rows), and the run's aggregator and the element keys repeat too.
//! An extraction record names its commit, its episode (each read writes a row per extractor, side by side) and its
//! extractor (one model name on nearly every row): 210 of 249 MB of a large org's cached records (1.2M rows). The
//! cache now holds such a column of a batch read from storage as a dictionary (each distinct value once, and a
//! 4-byte key a row) when that is smaller ([`code`]), and its readers read it through [`Text`], which reads either.
//!
//! Only the cache's copy is coded, as a load installs it: a rewrite, an erasure, a compaction and their checksums
//! read the table's files from storage, as stored. Every row says what it said: a reader is handed the same values,
//! in the same rows, and filters them exactly as before.

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::builder::StringBuilder;
use arrow_array::cast::AsArray;
use arrow_array::types::Int32Type;
use arrow_array::{
    Array, DictionaryArray, Int32Array, RecordBatch, RecordBatchOptions, StringArray,
};

/// The columns coded in the cache, by table. Each reader of them reads through [`Text`] ([`crate::strings`],
/// [`crate::optional_strings`], [`crate::text`]): one that reads a column as a `StringArray` would find none.
const CODED: [(&str, &[&str]); 2] = [
    (crate::AGGREGATES, &["episodes", "aggregator", "key"]),
    (
        crate::EXTRACTIONS,
        &["commit_id", "episode_id", "extractor"],
    ),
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

/// Column `col` of `b` as text; None if it has no such column, or it holds no text.
pub fn text<'a>(b: &'a RecordBatch, col: &str) -> Option<Text<'a>> {
    b.column_by_name(col).and_then(|c| Text::of(c.as_ref()))
}

/// The batches of `files` a load read from storage (not those it kept from `kept`, the entry it began from), with
/// table `name`'s [`CODED`] columns coded where that is smaller.
pub(crate) fn code(
    name: &str,
    files: &mut HashMap<String, Arc<Vec<RecordBatch>>>,
    kept: Option<&HashMap<String, Arc<Vec<RecordBatch>>>>,
) {
    let Some((_, cols)) = CODED.iter().find(|(t, _)| *t == name) else {
        return;
    };
    for (key, batches) in files.iter_mut() {
        if kept
            .and_then(|k| k.get(key))
            .is_some_and(|k| Arc::ptr_eq(k, batches))
        {
            continue;
        }
        let coded: Vec<Option<RecordBatch>> = batches.iter().map(|b| code_batch(b, cols)).collect();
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

/// `b` with each of `cols` it holds as stored coded, where that is smaller; None if none was.
fn code_batch(b: &RecordBatch, cols: &[&str]) -> Option<RecordBatch> {
    let schema = b.schema();
    let mut fields: Vec<arrow_schema::Field> =
        schema.fields().iter().map(|f| f.as_ref().clone()).collect();
    let mut columns = b.columns().to_vec();
    let mut changed = false;
    for (i, f) in schema.fields().iter().enumerate() {
        if !cols.contains(&f.name().as_str()) {
            continue;
        }
        let Some(coded) = b.column(i).as_string_opt::<i32>().and_then(code_column) else {
            continue;
        };
        fields[i] = f.as_ref().clone().with_data_type(coded.data_type().clone());
        columns[i] = Arc::new(coded);
        changed = true;
    }
    if !changed {
        return None;
    }
    RecordBatch::try_new_with_options(
        Arc::new(arrow_schema::Schema::new_with_metadata(
            fields,
            schema.metadata().clone(),
        )),
        columns,
        &RecordBatchOptions::new().with_row_count(Some(b.num_rows())),
    )
    .ok()
}

/// `s` with each distinct value once and a key a row; None unless that is smaller, or if it holds a null (the coded
/// columns never do). A run's rows lie together, so a row is first compared with the one before it, and only a new
/// value looked up.
fn code_column(s: &StringArray) -> Option<DictionaryArray<Int32Type>> {
    if s.null_count() > 0 {
        return None;
    }
    let mut at: HashMap<&str, i32> = HashMap::new();
    let mut values: Vec<&str> = vec![];
    let mut keys: Vec<i32> = Vec::with_capacity(s.len());
    let mut last: Option<(&str, i32)> = None;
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
    let bytes: usize = values.iter().map(|v| v.len()).sum();
    let plain = s.value_data().len() + 4 * (s.len() + 1);
    let coded = bytes + 4 * (values.len() + 1) + 4 * s.len();
    if values.is_empty() || coded >= plain {
        return None;
    }
    let mut b = StringBuilder::with_capacity(values.len(), bytes);
    for v in values {
        b.append_value(v);
    }
    DictionaryArray::try_new(Int32Array::from(keys), Arc::new(b.finish())).ok()
}
