//! What a rewrite of the episodes table (the nightly compaction) says of the passage index, so that searches go on
//! with the index while its rows are still under the files the rewrite replaced.
//!
//! A rewrite copies every row as it is into a few new files, none of which the index marks until an update carries
//! its rows to them ([`super::carry`]). Just before it commits, holding the scope's index turn, it leaves a
//! [`Record`] in the index's directory: the files it wrote and the rows in them the index didn't hold yet. A search
//! that meets one of those files, unmarked, takes the others of its rows from the index, under whichever file they are
//! there ([`Covered`]), and reads only the rows named beside it.
//!
//! The record says what is indexed, never what may be shown: each row is still checked against the request's own
//! visibility state, as any index row is. Without a record, or with one that can't be read or that isn't of this table
//! and this index, the files are read directly, as any unmarked file is.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::RecordBatch;

use super::{EpisodeRow, Row, kept_rows, row_of};
use crate::search::dropping;
use crate::{Scope, Store, search};

/// The most unindexed rows a record names. Past it the index is too far behind for the rewrite to be worth it now.
pub(crate) const MOST_UNINDEXED: usize = 20_000;

/// A record's shape: one of another is not read.
const FORMAT: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(crate) struct Record {
    pub format: u32,
    /// The data files the rewrite wrote.
    pub files: Vec<String>,
    /// A replaced file the index marked. An index built again (after an erasure) marks none of those: a record left
    /// over from before it says nothing of it.
    pub marked: String,
    /// The rows ([`Row`], in hex) the index didn't hold.
    pub unindexed: Vec<String>,
}

impl Record {
    pub(crate) fn new(files: Vec<String>, marked: String, unindexed: &HashSet<Row>) -> Record {
        let mut r = Record {
            format: FORMAT,
            files,
            marked,
            unindexed: vec![],
        };
        r.leave(unindexed);
        r
    }

    fn leave(&mut self, unindexed: &HashSet<Row>) {
        self.unindexed = unindexed.iter().map(|r| crate::auth::hex(r)).collect();
        self.unindexed.sort_unstable();
    }

    fn rows(&self) -> Result<HashSet<Row>> {
        self.unindexed
            .iter()
            .map(|h| {
                let mut r = Row::default();
                anyhow::ensure!(h.len() == 32 && h.is_ascii(), "a row that is no row");
                for (i, b) in r.iter_mut().enumerate() {
                    *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16)?;
                }
                Ok(r)
            })
            .collect()
    }
}

/// The rewrite that wrote the data file `key`, by its directory (`data/rewrite-<id>/`); none for a commit's file, or one
/// with a delete file.
pub(crate) fn id_of(key: &str) -> Option<&str> {
    if key.contains('|') {
        return None;
    }
    let (_, rest) = key.rsplit_once("/data/rewrite-")?;
    let (id, _) = rest.split_once('/')?;
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

fn folder(dir: &str) -> String {
    format!("{dir}/rewritten")
}

fn uri(dir: &str, id: &str) -> String {
    format!("{}/{id}.json", folder(dir))
}

/// Leave `record` of the rewrite `id` in the index directory `dir`. The caller holds the scope's index turn.
pub(crate) async fn save(
    (store, scope): (&Store, &Scope),
    dir: &str,
    id: &str,
    record: &Record,
) -> Result<()> {
    dropping::may_write(store, scope).await?;
    search::write_whole(&uri(dir, id), serde_json::to_vec(record)?).await?;
    // Asked again: a purge removes the records without waiting for the turn, and this one may have landed after.
    if let Err(e) = dropping::may_write(store, scope).await {
        remove(dir, id).await?;
        return Err(e);
    }
    Ok(())
}

/// The record of the rewrite `id`, if there is one; an error when it can't be read.
async fn load(dir: &str, id: &str) -> Result<Option<Record>> {
    let uri = uri(dir, id);
    let Some(bytes) = search::read_whole(&uri).await? else {
        return Ok(None);
    };
    let r: Record = serde_json::from_slice(&bytes).with_context(|| format!("read {uri}"))?;
    anyhow::ensure!(r.format == FORMAT, "{uri} is of another version");
    Ok(Some(r))
}

pub(crate) async fn remove(dir: &str, id: &str) -> Result<()> {
    search::delete_file(&uri(dir, id)).await
}

/// Remove every record in the indexes of namespace `ns`, which are being deleted.
pub(crate) async fn remove_all(store: &Store, ns: &str) -> Result<()> {
    let of_ns = format!("{}/{ns}", store.index_base().trim_end_matches('/'));
    for (name, file) in search::entries(&of_ns).await? {
        if !file {
            search::delete_tree(&folder(&format!("{of_ns}/{name}"))).await?;
        }
    }
    Ok(())
}

/// Remove the records of rewrites none of whose files is `live`. The caller holds the scope's index turn.
pub(crate) async fn tidy(dir: &str, live: &HashSet<&str>) -> Result<()> {
    for (name, _) in search::entries(&folder(dir)).await? {
        if let Some(id) = name.strip_suffix(".json").filter(|id| !live.contains(id)) {
            remove(dir, id).await?;
        }
    }
    Ok(())
}

/// The record of the rewrite `id` when it is of these: `files` are the table's of that rewrite, `held` what the index
/// marks.
async fn of(
    dir: &str,
    id: &str,
    files: &HashSet<&str>,
    held: &HashSet<String>,
) -> Result<Option<Record>> {
    let Some(r) = load(dir, id).await? else {
        return Ok(None);
    };
    anyhow::ensure!(
        r.files.iter().map(String::as_str).collect::<HashSet<_>>() == *files,
        "the record of rewrite {id} is of other files than the table's"
    );
    anyhow::ensure!(
        held.contains(&r.marked),
        "the record of rewrite {id} is of an index since built again"
    );
    Ok(Some(r))
}

type Files = HashMap<String, Arc<Vec<RecordBatch>>>;

/// The files of `files` that rewrites wrote and `held` doesn't mark, by rewrite, each with every file it wrote.
fn unmarked<'a>(files: &'a Files, held: &HashSet<String>) -> HashMap<&'a str, HashSet<&'a str>> {
    let mut by: HashMap<&str, HashSet<&str>> = HashMap::new();
    for k in files.keys() {
        if let Some(id) = id_of(k) {
            by.entry(id).or_default().insert(k);
        }
    }
    by.retain(|_, fs| fs.iter().any(|f| !held.contains(*f)));
    by
}

/// The rows of rewritten files that a search takes from the index though it doesn't mark those files.
#[derive(Default)]
pub(super) struct Covered {
    /// The files, by key.
    files: HashSet<String>,
    /// Their rows the index holds, sorted.
    rows: Vec<Row>,
    /// Their other rows, read directly.
    pub rest: Vec<EpisodeRow>,
}

impl Covered {
    pub fn holds(&self, file: &str) -> bool {
        self.files.contains(file)
    }

    /// Whether an index row of the table row `row` stands for a row of these files: it is exactly that row, its episode
    /// (whose text is the id's) in the version the file has it, under whichever file the index has it.
    pub fn has(&self, row: &Row) -> bool {
        self.rows.binary_search(row).is_ok()
    }
}

/// What the records in `dir` say of the unmarked files among `files`, and whether one couldn't be used.
pub(super) async fn covered(dir: &str, files: &Files, held: &HashSet<String>) -> (Covered, bool) {
    let (mut out, mut unusable) = (Covered::default(), false);
    for (id, of_id) in unmarked(files, held) {
        let read = async {
            let Some(r) = of(dir, id, &of_id, held).await? else {
                return Ok(None);
            };
            anyhow::Ok(Some(r.rows()?))
        };
        let unindexed = match read.await {
            Ok(Some(rows)) => rows,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("memstore: {dir}: searched without the record of a table rewrite: {e:#}");
                unusable = true;
                continue;
            }
        };
        let these: Vec<(String, Arc<Vec<RecordBatch>>)> = of_id
            .into_iter()
            .filter(|f| !held.contains(*f))
            .map(|f| (f.to_string(), files[f].clone()))
            .collect();
        let sorted = tokio::task::spawn_blocking(move || {
            let mut c = Covered::default();
            for (f, batches) in these {
                for (row, at) in kept_rows(&batches) {
                    match unindexed.contains(&row) {
                        true => c.rest.extend(row_of(&batches, at)),
                        false => c.rows.push(row),
                    }
                }
                c.files.insert(f);
            }
            c
        })
        .await;
        match sorted {
            Ok(c) => {
                out.files.extend(c.files);
                out.rows.extend(c.rows);
                out.rest.extend(c.rest);
            }
            Err(e) => {
                eprintln!("memstore: {dir}: searched without the record of a table rewrite: {e}");
                unusable = true;
            }
        }
    }
    out.rows.sort_unstable();
    out.rows.shrink_to_fit();
    (out, unusable)
}

/// Whether a record in `dir` tells of files among `files` that the index doesn't mark yet. One that isn't of them, or
/// can't be read, tells of none.
pub(crate) async fn in_force(dir: &str, files: &Files, held: &HashSet<String>) -> Result<bool> {
    for (id, of_id) in unmarked(files, held) {
        if matches!(of(dir, id, &of_id, held).await, Ok(Some(_))) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the index holds a row under a file.
type Under<'a> = dyn Fn(&str, &Row) -> bool + Sync + 'a;

/// Before an update of the index in `dir` deletes the rows it has under replaced files: the records of the unmarked
/// files among `files` come to name every row the index doesn't hold under its new file. `under` is what it holds there,
/// by file; none when those rows go too, and with them the records.
///
/// Whether any record is in force: the marks of the replaced files then stay until the new ones land.
pub(super) async fn settle(
    (store, scope): (&Store, &Scope),
    dir: &str,
    files: &Files,
    held: &HashSet<String>,
    under: Option<&Under<'_>>,
) -> Result<bool> {
    let mut in_force = false;
    for (id, of_id) in unmarked(files, held) {
        let record = match of(dir, id, &of_id, held).await {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("memstore: {dir}: the record of a table rewrite is dropped: {e:#}");
                remove(dir, id).await?;
                continue;
            }
        };
        let missing: Option<HashSet<Row>> = under.map(|under| {
            of_id
                .iter()
                .filter(|f| !held.contains(**f))
                .flat_map(|f| {
                    kept_rows(&files[*f])
                        .into_iter()
                        .filter(|(row, _)| !under(f, row))
                        .map(|(row, _)| row)
                        .collect::<Vec<_>>()
                })
                .collect()
        });
        match missing.filter(|m| m.len() <= MOST_UNINDEXED) {
            Some(missing) => {
                let mut record = record;
                record.leave(&missing);
                save((store, scope), dir, id, &record).await?;
                in_force = true;
            }
            None => remove(dir, id).await?,
        }
    }
    Ok(in_force)
}
