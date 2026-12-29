//! Files in a table's `data/` and `metadata/` that nothing the table holds names: what a save that stopped, or whose
//! commit was refused, wrote. No read reaches them. They are counted, never opened, and deleted only where
//! `AMPUP_MEMORY_DELETE_UNNAMED_FILES` is on ([`Store::delete_unnamed`]).
//!
//! A table is read strictly: every manifest list and manifest its snapshots name, and any that can't be read, or a
//! listing that lacks a file the table names, leaves the table uncounted rather than half counted. Files are
//! compared by their path in the table's location. A file that looks unnamed is looked for again in the table as it is
//! after the listing, so one a commit named meanwhile isn't counted. A manifest list whose snapshot has just expired is
//! counted until its grace is over and it is deleted ([`crate::expire_history`]).
//!
//! What stops a save still under way from naming a file as it is deleted is the catalog, not the file's age. A save's
//! commit is accepted only on the snapshot it was made on, so the delete first commits a snapshot with nothing new in it,
//! which also says that the table's files were cleared ([`FILES_CLEARED_PROP`]), and reads what the table names after
//! that. A save that landed before has its files named, and one that comes after is refused, sees the mark, and writes
//! its rows again to new files. A server whose saves don't look for the mark is protected by the age alone, so every
//! server must look before this is switched on.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt};
use iceberg::table::Table;
use iceberg::transaction::{ApplyTransactionAction, Transaction};
use iceberg::{NamespaceIdent, TableIdent};

use super::{
    ENDED_PREFIX, MAX_SWAP_RETRIES, OLD_TAG, PENDING_PREFIX, REWRITE_PROP, REWRITTEN_PROP,
    SWEEP_PROP, namespace_folder, referenced, swap_manifest, swap_uuid,
};
use crate::platform::located;
use crate::{FILES_CLEARED_PROP, Store};

/// How long a file has been there before the nightly count takes it for left over: a save under way is younger.
pub const LEFT_AFTER: std::time::Duration = std::time::Duration::from_secs(7 * 86_400);

/// The most the answer of a forget or a purge waits for the count, however many orgs it covered: little beside what its
/// callers wait for an answer (the SDKs 60 s in all).
const ANSWER_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// On a table that held such files when a forget or a purge began: when that was (ms since the epoch), until none from
/// before then is left ([`Store::cleared_due`]).
const DUE_PROP: &str = "memstore.unnamed-due";

/// On the snapshot a delete makes first: which delete made it.
const CLEARING_PROP: &str = "memstore.clearing-files";

/// Over a quarter of a table's data files unnamed may be a mix-up of names. From more than this many of them on, that
/// stops a delete; a table of a file or two is over a quarter with one stray, and is left to the other checks
/// ([`Store::delete_of`]).
const FEW: usize = 20;
const TOO_MANY: &str = "over a quarter of its data files are unnamed";

/// How many files are deleted between two looks at the writer lease.
const BATCH: usize = 50;

/// Whether the nightly window deletes these files.
pub fn deletes() -> bool {
    crate::settings::DELETE_UNNAMED_FILES.get()
}

/// Whether that window ever opens: a date is given for none otherwise.
fn window_opens() -> bool {
    crate::settings::MAINTAIN_SECS.get() > 0
        && (crate::settings::MAINTAIN_WINDOW.given()).is_none_or(|w| w.trim() != "off")
}

/// What [`Store::count_unnamed`] found, counts only.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Unnamed {
    /// Tables counted.
    pub tables: usize,
    /// Tables not counted, by why: nothing of theirs is below.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub not_counted: BTreeMap<&'static str, usize>,
    /// Unnamed files written before the time asked for, by kind.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<&'static str, usize>,
    pub bytes: u64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub bytes_by_kind: BTreeMap<&'static str, u64>,
    /// Files written since that the table didn't name when first looked at: saves under way are among them.
    pub younger: usize,
    /// Tables where more than a quarter of the data files are unnamed.
    pub over_a_quarter: usize,
    /// The files [`Store::delete_unnamed`] would take, whether or not it is on: at most these, as it looks at each
    /// table and its catalog again first.
    pub would_delete: WouldDelete,
    /// Those it would take but for the tables with too many unnamed ([`FEW`]), which it leaves whole.
    pub left_over_a_quarter: LeftWhole,
}

/// Some of the files counted.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct Share {
    pub files: usize,
    pub bytes: u64,
}

impl Share {
    fn add(&mut self, l: &Leftover) {
        for f in l.deletable() {
            self.files += 1;
            self.bytes += f.bytes;
        }
    }
}

/// The files the delete would take, in all and by table.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct WouldDelete {
    #[serde(flatten)]
    pub share: Share,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tables: BTreeMap<String, Share>,
}

/// The files of tables left whole, and which tables.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct LeftWhole {
    #[serde(flatten)]
    pub share: Share,
    pub tables: Vec<String>,
}

impl Unnamed {
    fn add(&mut self, f: &File) {
        *self.files.entry(f.kind).or_default() += 1;
        self.bytes += f.bytes;
        *self.bytes_by_kind.entry(f.kind).or_default() += f.bytes;
    }

    /// The files that can hold text of what was saved: data files, manifests (their column bounds), and any of a form
    /// we don't know. Metadata files hold paths and counts only. So do manifest lists, but only while the table isn't
    /// partitioned: a partitioned table's lists hold bounds of its partition columns, so [`kind`] calls them manifests.
    fn can_hold_text(&self) -> usize {
        let files = self.files.iter();
        let text = files.filter(|(k, _)| holds_text(k));
        text.map(|(_, n)| n).sum()
    }

    fn not_counted(&mut self, why: &'static str) {
        *self.not_counted.entry(why).or_default() += 1;
    }
}

fn holds_text(kind: &str) -> bool {
    !matches!(kind, "manifest_list" | "metadata")
}

/// A file nothing names.
struct File {
    /// In its table's location.
    path: String,
    kind: &'static str,
    bytes: u64,
}

impl File {
    /// Only the two forms a save writes: a data file, and a manifest. Any other is counted and left: the catalog may
    /// own a table's metadata files, and those and the manifest lists hold paths and counts, no text. A partitioned
    /// table's lists would, and it is left whole ([`Store::delete_of`]).
    fn deletable(&self) -> bool {
        match self.path.strip_prefix("metadata/") {
            None => self.path.starts_with("data/") && self.path.ends_with(".parquet"),
            Some(m) => m
                .strip_suffix(".avro")
                .and_then(|m| m.rsplit_once("-m"))
                .is_some_and(|(id, n)| {
                    uuid::Uuid::parse_str(id).is_ok()
                        && !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit())
                }),
        }
    }
}

/// What a table's count found, for [`Store::delete_unnamed`]: the files nothing named after the listing.
pub struct Leftover {
    table: Table,
    files: Vec<File>,
    over_a_quarter: bool,
}

impl Leftover {
    fn strays(&self) -> usize {
        self.files.iter().filter(|f| f.kind == "data").count()
    }

    /// Whether so many are unnamed that a mix-up is likelier.
    fn too_many(&self) -> bool {
        self.over_a_quarter && self.strays() > FEW
    }

    /// The files of the forms the delete takes.
    fn deletable(&self) -> impl Iterator<Item = &File> {
        self.files.iter().filter(|f| f.deletable())
    }

    /// Why the delete leaves every file of the table, by what the count found. None: it goes on to its other checks.
    fn left_whole(&self) -> Option<&'static str> {
        let meta = self.table.metadata();
        // No sequence numbers, so a save couldn't tell that its files were cleared.
        if meta.format_version() == iceberg::spec::FormatVersion::V1 {
            return Some("a table of the first format");
        }
        if (meta.partition_specs_iter()).any(|s| !s.is_unpartitioned()) {
            return Some("a partitioned table");
        }
        self.too_many().then_some(TOO_MANY)
    }

    /// Whether the delete has anything to do with it.
    pub fn to_do(&self) -> bool {
        due(&self.table).is_some() || self.deletable().next().is_some()
    }
}

/// What [`Store::delete_unnamed`] did, counts only.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Deleted {
    /// Files deleted, by table and kind.
    pub files: BTreeMap<String, BTreeMap<&'static str, usize>>,
    pub bytes: u64,
    /// Tables these are of that had over a quarter of their data files unnamed, but no more than [`FEW`]: how many.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub few_over_a_quarter: BTreeMap<String, usize>,
    /// Tables with such files left as they were, or not finished, by why.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub not_deleted: BTreeMap<&'static str, usize>,
    /// Tables with nothing left from before the forget or purge that was waiting for it ([`Store::cleared_due`]).
    #[serde(skip)]
    pub due_done: Vec<(TableIdent, i64)>,
}

/// Why a table wasn't counted, or its files not deleted, where that is no failure to read it.
#[derive(Debug)]
struct NotCounted(&'static str);

impl std::fmt::Display for NotCounted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for NotCounted {}

/// What a table names, by path in its location.
struct Names {
    /// The metadata file it was read from.
    at: Option<String>,
    files: HashSet<String>,
    data: HashSet<String>,
    /// Whether it names a manifest or a manifest list elsewhere.
    elsewhere: bool,
}

async fn names(table: &Table, loc: &str) -> Result<Names> {
    let meta = table.metadata();
    let props = table.file_io().config().props();
    // Its sweep deletes what it replaced, or an older version's rewrite holds the rest of it aside.
    if meta.properties().contains_key(SWEEP_PROP) || meta.properties().contains_key(REWRITE_PROP) {
        return Err(NotCounted("a rewrite waits for its sweep").into());
    }
    let lists = meta
        .snapshots()
        .map(|s| s.manifest_list().to_string())
        .collect();
    let held = referenced(table.file_io(), lists, meta.format_version(), false).await?;
    let inside = |p: &str| {
        located(p, props)
            .strip_prefix(loc)
            .and_then(|p| p.strip_prefix('/'))
            .map(str::to_string)
    };
    let data = held
        .data
        .iter()
        .map(|p| inside(p).ok_or(NotCounted("a data file is outside the table's location")))
        .collect::<Result<HashSet<String>, _>>()?;
    let elsewhere = (held.lists.iter().chain(&held.manifests)).any(|p| inside(p).is_none());
    let files = held
        .lists
        .iter()
        .chain(&held.manifests)
        .map(String::as_str)
        .chain(meta.metadata_log().iter().map(|m| m.metadata_file.as_str()))
        .chain(table.metadata_location())
        .chain(meta.statistics_iter().map(|s| s.statistics_path.as_str()))
        .chain(
            meta.partition_statistics_iter()
                .map(|s| s.statistics_path.as_str()),
        )
        .filter_map(inside)
        .chain(data.iter().cloned())
        .collect();
    Ok(Names {
        at: table.metadata_location().map(str::to_string),
        files,
        data,
        elsewhere,
    })
}

/// The rewrites `table` names as under way, or ended and not swept yet.
fn pass_ids(table: &Table) -> impl Iterator<Item = &str> {
    let props = table.metadata().properties();
    props.keys().filter_map(|k| {
        k.strip_prefix(PENDING_PREFIX)
            .or_else(|| k.strip_prefix(ENDED_PREFIX))
    })
}

/// Their folders.
fn passes(table: &Table) -> impl Iterator<Item = String> {
    pass_ids(table).map(|id| format!("data/rewrite-{id}/"))
}

/// When the forget or purge `table`'s files wait to be deleted for began ([`DUE_PROP`]).
fn due(table: &Table) -> Option<i64> {
    (table.metadata().properties().get(DUE_PROP)?).parse().ok()
}

struct Listed {
    path: String,
    bytes: u64,
    /// When the storage says it was written (ms since the epoch), where a listing says it.
    at: Option<i64>,
}

/// `partitioned`: whether the table ever was. Then its manifest lists hold values of its rows, as manifests do.
fn kind(path: &str, partitioned: bool) -> &'static str {
    match path.strip_prefix("metadata/") {
        None if path.ends_with(".parquet") => "data",
        Some(m)
            if !partitioned
                && (m.ends_with("-replace.avro")
                    || (m.starts_with("snap-") && m.ends_with(".avro"))) =>
        {
            "manifest_list"
        }
        Some(m) if m.ends_with(".avro") => "manifest",
        Some(m) if m.contains(".metadata.json") => "metadata",
        Some(m) if m.starts_with("sweep-") && m.ends_with(".json") => "metadata",
        _ => "other",
    }
}

/// The pause before each second look of a night's count: the catalog's reads are shared with every request.
const NIGHT_PACE: std::time::Duration = std::time::Duration::from_secs(2);

impl Unnamed {
    /// Adds what a table's count came to. False if the count should end: refused for load, or out of time.
    fn take(
        &mut self,
        ident: &TableIdent,
        r: Result<Result<(Unnamed, Leftover)>, tokio::time::error::Elapsed>,
        mut found: impl FnMut(Leftover),
    ) -> bool {
        let e = match r {
            Err(_) => {
                self.not_counted("out of time");
                return false;
            }
            Ok(Ok((t, left))) => {
                match left.left_whole() {
                    None => {
                        self.would_delete.share.add(&left);
                        let mut of = Share::default();
                        of.add(&left);
                        if of.files > 0 {
                            let name = ident.name().to_string();
                            self.would_delete.tables.insert(name, of);
                        }
                    }
                    Some(TOO_MANY) => {
                        self.left_over_a_quarter.share.add(&left);
                        let name = ident.name().to_string();
                        self.left_over_a_quarter.tables.push(name);
                    }
                    Some(_) => {}
                }
                found(left);
                self.tables += 1;
                self.bytes += t.bytes;
                for (k, n) in t.bytes_by_kind {
                    *self.bytes_by_kind.entry(k).or_default() += n;
                }
                self.younger += t.younger;
                self.over_a_quarter += t.over_a_quarter;
                for (k, n) in t.files {
                    *self.files.entry(k).or_default() += n;
                }
                return true;
            }
            Ok(Err(e)) => e,
        };
        if let Some(NotCounted(why)) = e.downcast_ref::<NotCounted>() {
            self.not_counted(why);
            return true;
        }
        if crate::is_transient(&e) {
            self.not_counted("refused for load");
            return false;
        }
        eprintln!("memstore: the unnamed files of {ident} weren't counted: {e:#}");
        self.not_counted("unread");
        true
    }
}

/// Adds `leftover_files` to the `answer` of [`super::forget_user`], [`super::purge_retracted`] or
/// [`super::forget_sources`] begun at `began`: how many files that nothing names and that can hold saved text the
/// tables it covered held then, by org where it covered several. Absent where they couldn't all be counted in time.
/// Where the nightly window deletes them, `leftover_by` too: the day it should have by.
///
/// Called once the delete is done, recorded, and out of the server's caches: it holds back none of that, and a server
/// that stops meanwhile loses only this number. It is in the answer and the log, never in the audit.
pub async fn add_leftovers(
    store: &Store,
    answer: &mut serde_json::Value,
    began: chrono::DateTime<chrono::Utc>,
) {
    let until = std::time::Instant::now() + ANSWER_BUDGET;
    let org = answer["org"].as_str().map(String::from);
    let scope = answer["scope"].as_str().map(crate::Scope::parse);
    if let Some(forgotten) = answer.get_mut("forgotten").and_then(|v| v.as_object_mut()) {
        for (org, counts) in forgotten {
            store.add_org_leftovers(org, counts, began, until).await;
        }
    } else if let (Some(org), Some(counts)) = (org, answer.get_mut("purged")) {
        store.add_org_leftovers(&org, counts, began, until).await;
    } else if let (Some(Ok(scope)), Some(counts)) = (scope, answer.get_mut("deleted")) {
        let n = store
            .leftover_files(&[scope.namespace()], began, until)
            .await;
        said(counts, n, began);
    }
}

/// `n` in the answer's `counts`, and in the log: the number only. With whether they were all put down to be deleted.
fn said(
    counts: &mut serde_json::Value,
    n: Option<(usize, bool)>,
    began: chrono::DateTime<chrono::Utc>,
) {
    match n {
        Some((n, due)) => {
            eprintln!("memstore: files no table names, left after a delete: {n}");
            counts["leftover_files"] = n.into();
            if n > 0 && due {
                // Old enough, and a night's window after that.
                let by = began + LEFT_AFTER + std::time::Duration::from_secs(86_400);
                counts["leftover_by"] = by.format("%Y-%m-%d").to_string().into();
            }
        }
        None => eprintln!("memstore: files no table names, left after a delete: not counted"),
    }
}

impl Store {
    async fn add_org_leftovers(
        &self,
        org: &str,
        counts: &mut serde_json::Value,
        began: chrono::DateTime<chrono::Utc>,
        until: std::time::Instant,
    ) {
        let namespaces = tokio::time::timeout_at(until.into(), self.org_namespaces(org)).await;
        let n = match namespaces {
            Ok(Ok(ns)) => self.leftover_files(&ns, began, until).await,
            _ => None,
        };
        said(counts, n, began);
    }

    /// Counts the unnamed files of `tables`, each as the night's sweep just left it, that are older than
    /// [`LEFT_AFTER`], a table at a time until `until`. The catalog is asked again only for a table that seems to have
    /// some, at most every [`NIGHT_PACE`]. A table that can't be read is counted as such; a store that refuses for load
    /// ends it. With what it found, for [`Store::delete_unnamed`].
    pub async fn count_unnamed(
        &self,
        tables: &[Table],
        until: std::time::Instant,
    ) -> (Unnamed, Vec<Leftover>) {
        let before = (chrono::Utc::now() - LEFT_AFTER).timestamp_millis();
        let mut out = Unnamed::default();
        let mut found = vec![];
        let mut left = tables.iter();
        for table in left.by_ref() {
            let r = self.unnamed_of(table, before, NIGHT_PACE);
            if !out.take(
                table.identifier(),
                tokio::time::timeout_at(until.into(), r).await,
                |l| found.push(l),
            ) {
                break;
            }
        }
        for _ in left {
            out.not_counted("the count had ended");
        }
        (out, found)
    }

    /// How many files that nothing names and that can hold saved text were written to the tables of `namespaces` before
    /// `began` (when a forget or a purge started: what it wrote itself is younger). Files of saves under way then are
    /// among them. None if any table couldn't be counted, or not by `until`. With whether the nightly window will
    /// delete them all: each such table is marked for it ([`DUE_PROP`]).
    async fn leftover_files(
        &self,
        namespaces: &[String],
        began: chrono::DateTime<chrono::Utc>,
        until: std::time::Instant,
    ) -> Option<(usize, bool)> {
        let mut n = 0;
        let mut due = deletes() && window_opens() && self.can_end_rewrites();
        let mut marks = vec![];
        for ns in namespaces {
            let tables = async {
                let nsi = NamespaceIdent::new(ns.clone());
                match self.catalog().namespace_exists(&nsi).await? {
                    true => self.catalog().list_tables(&nsi).await,
                    false => Ok(vec![]),
                }
            };
            let tables = tokio::time::timeout_at(until.into(), tables)
                .await
                .ok()?
                .ok()?;
            let mut counted = futures::stream::iter(tables)
                .map(|ident| async move {
                    let one = async {
                        let table = self.load_fresh(&ident).await?;
                        self.unnamed_of(&table, began.timestamp_millis(), Default::default())
                            .await
                    };
                    let r = tokio::time::timeout_at(until.into(), one).await;
                    (ident, r)
                })
                .buffer_unordered(4);
            let mut r = Unnamed::default();
            while let Some((ident, one)) = counted.next().await {
                let taken = r.take(&ident, one, |l| {
                    let mut text = l.files.iter().filter(|f| holds_text(f.kind)).peekable();
                    if text.peek().is_some() {
                        due &= !l.too_many() && text.all(File::deletable);
                        marks.push(l.table.identifier().clone());
                    }
                });
                if !taken {
                    return None;
                }
            }
            if !r.not_counted.is_empty() {
                return None;
            }
            n += r.can_hold_text();
        }
        if due {
            for ident in &marks {
                let mark = self.mark_due(ident, began.timestamp_millis());
                match tokio::time::timeout_at(until.into(), mark).await {
                    Ok(Ok(())) => {}
                    e => {
                        due = false;
                        if let Ok(Err(e)) = e {
                            eprintln!("memstore: {ident} not marked for its files' delete: {e:#}");
                        }
                    }
                }
            }
        }
        Some((n, due))
    }

    async fn mark_due(&self, ident: &TableIdent, at: i64) -> Result<()> {
        // A later one covers what an earlier one waits for.
        let later = |is: Option<&str>| {
            let is = is.and_then(|v| v.parse::<i64>().ok());
            Some(is.unwrap_or(at).max(at).to_string())
        };
        self.change_mark(ident, DUE_PROP, later).await
    }

    /// Deletes the files a count found ([`Store::count_unnamed`]) in `tables`, one scope's, a table at a time until
    /// `until`; those a forget or a purge waits for first. A table read or committed to in doubt is left as it is.
    pub async fn delete_unnamed(
        &self,
        tables: &[Table],
        mut found: Vec<Leftover>,
        until: Instant,
    ) -> Deleted {
        let mut out = Deleted::default();
        found.sort_by_key(|l| due(&l.table).unwrap_or(i64::MAX));
        for l in &found {
            let ident = l.table.identifier();
            let mut gone = Unnamed::default();
            if l.deletable().next().is_some() {
                let r = self.delete_of(l, tables, until, &mut gone);
                let e = match tokio::time::timeout_at(until.into(), r).await {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e),
                    Err(_) => Some(NotCounted("out of time").into()),
                };
                let n: usize = gone.files.values().sum();
                if n > 0 {
                    eprintln!(
                        "memstore: deleted {n} files {} didn't name ({} bytes)",
                        ident.name(),
                        gone.bytes
                    );
                    out.files
                        .insert(ident.name().to_string(), gone.files.clone());
                    out.bytes += gone.bytes;
                    if l.over_a_quarter {
                        let few = &mut out.few_over_a_quarter;
                        few.insert(ident.name().to_string(), l.strays());
                    }
                }
                if let Some(e) = e {
                    let why = match e.downcast_ref::<NotCounted>() {
                        Some(NotCounted(why)) => why,
                        None => {
                            eprintln!("memstore: the files {ident} doesn't name were left: {e:#}");
                            "failed"
                        }
                    };
                    *out.not_deleted.entry(why).or_default() += 1;
                }
            }
            let text = l.files.iter().filter(|f| holds_text(f.kind)).count();
            let old = (chrono::Utc::now() - LEFT_AFTER).timestamp_millis();
            // Not while a stopped rewrite's files wait for their sweep.
            if let Some(at) = due(&l.table).filter(|at| *at < old)
                && gone.can_hold_text() == text
                && pass_ids(&l.table).next().is_none()
            {
                out.due_done.push((ident.clone(), at));
            }
        }
        out
    }

    /// `ident` holds nothing more from before `at`, when the forget or purge that waited for it began, and that was
    /// recorded. A later one's mark stays.
    pub async fn cleared_due(&self, ident: &TableIdent, at: i64) -> Result<()> {
        let later = |is: Option<&str>| {
            is.filter(|v| v.parse::<i64>().is_ok_and(|v| v > at))
                .map(str::to_string)
        };
        self.change_mark(ident, DUE_PROP, later).await
    }

    /// `gone`: what was deleted, by the time this stops for any reason.
    async fn delete_of(
        &self,
        l: &Leftover,
        tables: &[Table],
        until: Instant,
        gone: &mut Unnamed,
    ) -> Result<()> {
        let ident = l.table.identifier();
        if let Some(why) = l.left_whole() {
            return Err(NotCounted(why).into());
        }
        let props = l.table.file_io().config().props().clone();
        let at = |t: &Table| located(t.metadata().location().trim_end_matches('/'), &props);
        let loc = at(&l.table);
        let mut others = tables
            .iter()
            .map(|t| (t.identifier().clone(), at(t)))
            .collect();
        self.check_alone(&l.table, &mut others, &at).await?;
        tokio::time::sleep(NIGHT_PACE).await;
        let table = self.clear_files(&l.table, &|t| at(t) == loc).await?;
        // What any snapshot of it names from here on, a save under way can't add to with a file of before.
        let now = names(&table, &loc).await?;
        // And on that state: all of it is where the listing shows files, by the same names, and no other table is there.
        let op = crate::writer::operator(&loc, &props)?.layer(opendal::layers::RetryLayer::new());
        let listed: HashSet<String> = (list(&op, &loc).await?.into_iter())
            .map(|l| l.path)
            .collect();
        let mut rows = now
            .files
            .iter()
            .filter(|p| p.ends_with(".avro") || now.data.contains(*p));
        anyhow::ensure!(
            !now.elsewhere && rows.all(|p| listed.contains(p)),
            NotCounted("a file the table names isn't in the listing")
        );
        self.check_alone(&table, &mut others, &at).await?;
        // A rewrite's files are its sweep's to delete.
        let mut theirs = HashSet::new();
        for id in pass_ids(&table) {
            for attempt in 0..=MAX_SWAP_RETRIES {
                let m = swap_manifest(&loc, swap_uuid(id, attempt)?);
                theirs.insert(m[loc.len() + 1..].to_string());
            }
        }
        let passes: Vec<String> = passes(&table).collect();
        let files: Vec<&File> = l
            .deletable()
            .filter(|f| listed.contains(&f.path))
            .filter(|f| !now.files.contains(&f.path) && !theirs.contains(&f.path))
            .filter(|f| !passes.iter().any(|p| f.path.starts_with(p)))
            .collect();
        for batch in files.chunks(BATCH) {
            self.check_fence()?;
            anyhow::ensure!(Instant::now() < until, NotCounted("out of time"));
            for f in batch {
                op.delete(&f.path)
                    .await
                    .with_context(|| format!("delete {loc}/{}", f.path))?;
                gone.add(f);
                let done = [ident.name(), f.kind];
                crate::metrics::UNNAMED_DELETED
                    .with_label_values(&done)
                    .inc();
            }
        }
        Ok(())
    }

    /// Refused unless `table` is in its namespace's folder, and no other table there keeps its files where it does: one
    /// set aside by an older version's rewrite shares its location, and names files this one doesn't. `others`: where the
    /// tables of its namespace loaded so far are.
    async fn check_alone(
        &self,
        table: &Table,
        others: &mut HashMap<TableIdent, String>,
        at: &(dyn Fn(&Table) -> String + Send + Sync),
    ) -> Result<()> {
        let ident = table.identifier();
        let shared = || NotCounted("another table may share its location");
        let loc = at(table);
        let ledger = self.system_storage().await?.ledger;
        let folder = namespace_folder(&ledger, &ident.namespace().to_url_string());
        let own = (folder.as_deref())
            .and_then(|f| loc.strip_prefix(f)?.strip_prefix('/'))
            .is_some_and(|t| t.split('/').all(|p| !matches!(p, "" | "." | "..")));
        anyhow::ensure!(own, NotCounted("not known to be in its namespace's folder"));
        anyhow::ensure!(
            !table.metadata().properties().contains_key(REWRITTEN_PROP),
            shared()
        );
        for other in self.catalog().list_tables(ident.namespace()).await? {
            if other == *ident {
                continue;
            }
            anyhow::ensure!(!other.name().contains(OLD_TAG), shared());
            if !others.contains_key(&other) {
                let table = self.load_fresh(&other).await?;
                others.insert(other.clone(), at(&table));
            }
            let theirs = &others[&other];
            let (a, b) = (format!("{loc}/"), format!("{theirs}/"));
            anyhow::ensure!(!a.starts_with(&b) && !b.starts_with(&a), shared());
        }
        Ok(())
    }

    /// Commits a snapshot of `table` with nothing new in it and, in the same commit, its number as when the table's
    /// files were cleared ([`FILES_CLEARED_PROP`]). Answers the table as loaded after it: an error unless that
    /// snapshot is known to have landed, on this very table.
    async fn clear_files(
        &self,
        table: &Table,
        same_place: &(dyn Fn(&Table) -> bool + Send + Sync),
    ) -> Result<Table> {
        let ident = table.identifier();
        let id = uuid::Uuid::new_v4().to_string();
        let load = async || {
            let t = self.load_fresh(ident).await?;
            anyhow::ensure!(
                t.metadata().uuid() == table.metadata().uuid() && same_place(&t),
                NotCounted("the table was made again or moved meanwhile")
            );
            anyhow::Ok(t)
        };
        for attempt in 0u64.. {
            self.check_fence()?;
            let now = load().await?;
            let n = now.metadata().last_sequence_number() + 1;
            let tx = Transaction::new(&now);
            let tx = tx
                .fast_append()
                .with_check_duplicate(false)
                .set_snapshot_properties(HashMap::from([(CLEARING_PROP.into(), id.clone())]))
                .apply(tx)?;
            let tx = tx
                .update_table_properties()
                .set(FILES_CLEARED_PROP.into(), n.to_string())
                .apply(tx)?;
            let catalog = self.catalog();
            // On exactly this snapshot: committed to a newer one, the number would be another's.
            let pinned = crate::PinnedCatalog::of(&*catalog, now);
            match tx.commit(&pinned).await.map_err(anyhow::Error::from) {
                Ok(_) => {
                    let after = load().await?;
                    let props = after.metadata().properties();
                    let mark = props
                        .get(FILES_CLEARED_PROP)
                        .and_then(|v| v.parse::<i64>().ok());
                    anyhow::ensure!(
                        crate::tagged(&after, CLEARING_PROP, &id) && mark.is_some_and(|m| m >= n),
                        NotCounted("the table doesn't show that its files were cleared")
                    );
                    return Ok(after);
                }
                Err(e) if crate::is_commit_conflict(&e) && attempt < 10 => {
                    tokio::time::sleep(std::time::Duration::from_millis(100 * (attempt + 1))).await;
                }
                Err(e) => return Err(e).context("commit a snapshot with nothing new in it"),
            }
        }
        unreachable!()
    }

    /// `pace`: the pause before a second look.
    async fn unnamed_of(
        &self,
        table: &Table,
        before: i64,
        pace: std::time::Duration,
    ) -> Result<(Unnamed, Leftover)> {
        let ident = table.identifier();
        let props = table.file_io().config().props().clone();
        let at = |t: &Table| located(t.metadata().location().trim_end_matches('/'), &props);
        let loc = at(table);
        let first = names(table, &loc).await?;
        let mut passes: Vec<String> = passes(table).collect();
        let op = crate::writer::operator(&loc, &props)?.layer(opendal::layers::RetryLayer::new());
        let listed = list(&op, &loc).await?;
        let there: HashSet<&str> = listed.iter().map(|l| l.path.as_str()).collect();
        let mut missing: Vec<&String> = first
            .data
            .iter()
            .filter(|p| !there.contains(p.as_str()))
            .collect();
        let mut out = Unnamed::default();
        let mut unnamed = vec![];
        for l in &listed {
            if first.files.contains(&l.path) || passes.iter().any(|p| l.path.starts_with(p)) {
                continue;
            }
            let (written, bytes) = match l.at {
                Some(at) => (at, l.bytes),
                // A local disk's listing doesn't say.
                None => match op.stat(&l.path).await {
                    Ok(m) => (
                        m.last_modified()
                            .map_or(i64::MAX, |t| t.into_inner().as_millisecond()),
                        m.content_length(),
                    ),
                    Err(e) if e.kind() == opendal::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e).with_context(|| format!("look at {loc}/{}", l.path)),
                },
            };
            match written < before {
                true => unnamed.push((l.path.as_str(), bytes)),
                false => out.younger += 1,
            }
        }
        if !missing.is_empty() || !unnamed.is_empty() {
            // Again, as it is after the listing.
            tokio::time::sleep(pace).await;
            let table = self.load_fresh(ident).await?;
            if table.metadata_location() != first.at.as_deref() || first.at.is_none() {
                anyhow::ensure!(at(&table) == loc, NotCounted("the table moved meanwhile"));
                let now = names(&table, &loc).await?;
                missing.retain(|p| now.data.contains(*p));
                unnamed.retain(|(p, _)| !now.files.contains(*p));
            }
            passes.extend(self::passes(&table));
        }
        // Written another way than it is listed, or a listing cut short: nothing said of this table is sure.
        anyhow::ensure!(
            missing.is_empty(),
            NotCounted("a file the table names isn't in the listing")
        );
        unnamed.retain(|(path, _)| !passes.iter().any(|p| path.starts_with(p)));
        let partitioned = (table.metadata().partition_specs_iter()).any(|s| !s.is_unpartitioned());
        let mut data = 0;
        let mut files = vec![];
        for (path, bytes) in unnamed {
            let kind = kind(path, partitioned);
            data += usize::from(kind == "data");
            let path = path.to_string();
            files.push(File { path, kind, bytes });
            out.add(files.last().expect("just pushed"));
        }
        let all = listed
            .iter()
            .filter(|l| kind(&l.path, partitioned) == "data")
            .count();
        let over_a_quarter = data * 4 > all;
        out.over_a_quarter = usize::from(over_a_quarter);
        let left = Leftover {
            table: table.clone(),
            files,
            over_a_quarter,
        };
        Ok((out, left))
    }
}

/// The files in `loc`'s two folders, which `op` is on.
async fn list(op: &opendal::Operator, loc: &str) -> Result<Vec<Listed>> {
    let mut listed = vec![];
    for dir in ["data/", "metadata/"] {
        let mut l = op.lister_with(dir).recursive(true).await?;
        while let Some(e) = l
            .try_next()
            .await
            .with_context(|| format!("list {loc}/{dir}"))?
        {
            if !e.metadata().is_dir() {
                listed.push(Listed {
                    path: e.path().trim_start_matches('/').to_string(),
                    bytes: e.metadata().content_length(),
                    at: e
                        .metadata()
                        .last_modified()
                        .map(|t| t.into_inner().as_millisecond()),
                });
            }
        }
    }
    Ok(listed)
}
