//! Index rows of data files the table doesn't have.
//!
//! An index row belongs to the data file it was made from. Its update marks that file once every row of it is written,
//! and records it in its progress ([`super::Progress`]) until then. Rows of a file that is in neither and that the
//! table doesn't have either are no update's to finish or to clear: each update deletes the ones it finds.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use anyhow::{Context, Result};
use arrow_array::RecordBatch;
use futures::TryStreamExt;
use lance::Dataset;

use super::{Progress, covered, dropping};
use crate::{Scope, Store};

/// Per part, the files of its rows seen to belong to marked data files: they are not read again, so an update that has
/// nothing to do reads none. Named by path, never used twice, unlike a fragment's number, which starts anew in an index
/// built again.
static LOOKED: LazyLock<Mutex<HashMap<String, HashSet<String>>>> = LazyLock::new(Default::default);

/// Forget what was looked at: the indexes were deleted.
pub(super) fn forget() {
    LOOKED.lock().unwrap().clear();
}

/// A part and the data files it holds rows of that nothing lists.
pub(super) struct Unlisted {
    pub(super) uri: String,
    pub(super) files: Vec<String>,
}

/// The rows to delete from each of `parts` of the index in `dir`, by data file: those of a file that `marks`, the
/// index's progress and the scope's `table` as the catalog has it now all lack. The table is read last, so a file
/// recorded or saved meanwhile is in one of them. The caller holds the scope's index turn, has written all it will, and
/// opened `parts` and `marks` after that.
pub(super) async fn find(
    store: &Store,
    scope: &Scope,
    (dir, marks): (&str, &Option<Dataset>),
    parts: &[(&str, &Option<Dataset>)],
    table: &str,
) -> Result<Vec<Unlisted>> {
    let mut out: Vec<Unlisted> = vec![];
    let mut marked = None;
    for (uri, ds) in parts {
        let Some(ds) = ds else {
            continue;
        };
        let mut names = HashSet::new();
        let mut new = vec![];
        {
            let looked = LOOKED.lock().unwrap();
            let seen = looked.get(*uri);
            for f in ds.fragments().iter() {
                let files: Vec<&str> = f.files.iter().map(|d| d.path.as_str()).collect();
                let name = files.join("|");
                if !seen.is_some_and(|s| s.contains(&name)) {
                    new.push(f.clone());
                }
                names.insert(name);
            }
        }
        if new.is_empty() {
            continue;
        }
        if marked.is_none() {
            marked = Some(match marks {
                Some(m) => covered(m).await?,
                None => HashSet::new(),
            });
        }
        let marked = marked.as_ref().unwrap();
        let mut scan = ds.scan();
        scan.with_fragments(new).project(&["data_file"])?;
        let mut batches = scan.try_into_stream().await?;
        let mut files: HashSet<String> = HashSet::new();
        while let Some(b) = batches.try_next().await? {
            other_files(&b, marked, &mut files)?;
        }
        if files.is_empty() {
            LOOKED.lock().unwrap().insert(uri.to_string(), names);
            continue;
        }
        out.push(Unlisted {
            uri: uri.to_string(),
            files: files.into_iter().collect(),
        });
    }
    if out.is_empty() {
        return Ok(out);
    }
    let recorded = Progress::load(dir).await?.files();
    let current = store.file_keys_now(&scope.namespace(), table).await?;
    for u in &mut out {
        u.files
            .retain(|f| !recorded.contains(f) && !current.contains(f));
    }
    out.retain(|u| !u.files.is_empty());
    if !out.is_empty() {
        dropping::may_write(store, scope).await?;
    }
    for u in &out {
        eprintln!(
            "memstore: {}: clearing the rows of {} files the table doesn't have",
            u.uri,
            u.files.len()
        );
    }
    Ok(out)
}

/// Adds the data files `b`'s rows are of, but those `marked`.
fn other_files(b: &RecordBatch, marked: &HashSet<String>, out: &mut HashSet<String>) -> Result<()> {
    use arrow_array::cast::AsArray;
    let col = b.column_by_name("data_file").context("no data_file")?;
    let col = col.as_string::<i32>();
    // The rows of a file were written one after another.
    let mut last = None;
    for f in col.iter().flatten() {
        if last != Some(f) {
            last = Some(f);
            if !marked.contains(f) && !out.contains(f) {
                out.insert(f.to_string());
            }
        }
    }
    Ok(())
}
