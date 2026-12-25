//! Files in a table's `data/` and `metadata/` that nothing the table holds names: what a save that stopped, or whose
//! commit was refused, wrote. No read reaches them. They are counted, never deleted, and never opened.
//!
//! A table is read strictly: every manifest list and manifest its snapshots name, and any that can't be read, or a
//! listing that lacks a file the table names, leaves the table uncounted rather than half counted. Files are
//! compared by their path in the table's location. A file that looks unnamed is looked for again in the table as it is
//! after the listing, so one a commit named meanwhile isn't counted. A manifest list whose snapshot has just expired is
//! counted until its grace is over and it is deleted ([`crate::expire_history`]).

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt};
use iceberg::table::Table;
use iceberg::{NamespaceIdent, TableIdent};

use super::{ENDED_PREFIX, PENDING_PREFIX, REWRITE_PROP, SWEEP_PROP, referenced};
use crate::Store;
use crate::platform::located;

/// How long a file has been there before the nightly count takes it for left over: a save under way is younger.
pub const LEFT_AFTER: std::time::Duration = std::time::Duration::from_secs(7 * 86_400);

/// The most the answer of a forget or a purge waits for the count, however many orgs it covered: little beside what its
/// callers wait for an answer (the SDKs 60 s in all).
const ANSWER_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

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
    /// Files written since that the table didn't name when first looked at: saves under way are among them.
    pub younger: usize,
    /// Tables where more than a quarter of the data files are unnamed.
    pub over_a_quarter: usize,
}

impl Unnamed {
    /// The files that can hold text of what was saved: data files, manifests (their column bounds), and any of a form
    /// we don't know. Metadata files hold paths and counts only. So do manifest lists, but only while the table isn't
    /// partitioned: a partitioned table's lists hold bounds of its partition columns, so [`kind`] calls them manifests.
    fn can_hold_text(&self) -> usize {
        let files = self.files.iter();
        let text = files.filter(|(k, _)| !matches!(**k, "manifest_list" | "metadata"));
        text.map(|(_, n)| n).sum()
    }

    fn not_counted(&mut self, why: &'static str) {
        *self.not_counted.entry(why).or_default() += 1;
    }
}

/// Why a table wasn't counted, where that is no failure to read it.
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
    })
}

/// The folders of the rewrites `table` names as under way, or ended and not swept yet.
fn passes(table: &Table) -> impl Iterator<Item = String> {
    let props = table.metadata().properties();
    props.keys().filter_map(|k| {
        let id = k
            .strip_prefix(PENDING_PREFIX)
            .or_else(|| k.strip_prefix(ENDED_PREFIX))?;
        Some(format!("data/rewrite-{id}/"))
    })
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
        r: Result<Result<Unnamed>, tokio::time::error::Elapsed>,
    ) -> bool {
        let e = match r {
            Err(_) => {
                self.not_counted("out of time");
                return false;
            }
            Ok(Ok(t)) => {
                self.tables += 1;
                self.bytes += t.bytes;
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
        said(counts, n);
    }
}

/// `n` in the answer's `counts`, and in the log: the number only.
fn said(counts: &mut serde_json::Value, n: Option<usize>) {
    match n {
        Some(n) => {
            eprintln!("memstore: files no table names, left after a delete: {n}");
            counts["leftover_files"] = n.into();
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
        said(counts, n);
    }

    /// Counts the unnamed files of `tables`, each as the night's sweep just left it, that are older than
    /// [`LEFT_AFTER`], a table at a time until `until`. The catalog is asked again only for a table that seems to have
    /// some, at most every [`NIGHT_PACE`]. A table that can't be read is counted as such; a store that refuses for load
    /// ends it.
    pub async fn count_unnamed(&self, tables: &[Table], until: std::time::Instant) -> Unnamed {
        let before = (chrono::Utc::now() - LEFT_AFTER).timestamp_millis();
        let mut out = Unnamed::default();
        let mut left = tables.iter();
        for table in left.by_ref() {
            let r = self.unnamed_of(table, before, NIGHT_PACE);
            if !out.take(
                table.identifier(),
                tokio::time::timeout_at(until.into(), r).await,
            ) {
                break;
            }
        }
        for _ in left {
            out.not_counted("the count had ended");
        }
        out
    }

    /// How many files that nothing names and that can hold saved text were written to the tables of `namespaces` before
    /// `began` (when a forget or a purge started: what it wrote itself is younger). Files of saves under way then are
    /// among them. None if any table couldn't be counted, or not by `until`.
    async fn leftover_files(
        &self,
        namespaces: &[String],
        began: chrono::DateTime<chrono::Utc>,
        until: std::time::Instant,
    ) -> Option<usize> {
        let mut n = 0;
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
                if !r.take(&ident, one) {
                    return None;
                }
            }
            if !r.not_counted.is_empty() {
                return None;
            }
            n += r.can_hold_text();
        }
        Some(n)
    }

    /// `pace`: the pause before a second look.
    async fn unnamed_of(
        &self,
        table: &Table,
        before: i64,
        pace: std::time::Duration,
    ) -> Result<Unnamed> {
        let ident = table.identifier();
        let props = table.file_io().config().props().clone();
        let at = |t: &Table| located(t.metadata().location().trim_end_matches('/'), &props);
        let loc = at(table);
        let first = names(table, &loc).await?;
        let mut passes: Vec<String> = passes(table).collect();
        let op = crate::writer::operator(&loc, &props)?.layer(opendal::layers::RetryLayer::new());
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
        for (path, bytes) in unnamed {
            let kind = kind(path, partitioned);
            data += usize::from(kind == "data");
            *out.files.entry(kind).or_default() += 1;
            out.bytes += bytes;
        }
        let all = listed
            .iter()
            .filter(|l| kind(&l.path, partitioned) == "data")
            .count();
        out.over_a_quarter = usize::from(data * 4 > all);
        Ok(out)
    }
}
