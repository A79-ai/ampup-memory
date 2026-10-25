//! Offboarding: an org deleted with its memory (`memstore org delete`), a person forgotten
//! (`memstore users forget`), and an org's memory exported (`memstore org export`).
//!
//! Deleting means the bytes are gone from the customer's storage, not hidden. The Iceberg crate this
//! engine uses (iceberg-rust 0.10) can append and expire snapshots, but has no row delete, overwrite or
//! rewrite action, and no orphan-file removal. So:
//!
//! - An org's memory is dropped table by table with `purge_table` (its data files, manifests, manifest
//!   lists and metadata), after its data and episode-body directories are deleted, and then everything
//!   left under the table's location is deleted too (orphans of failed writes). Its search index goes
//!   with it.
//! - Forgetting a person rewrites each table that holds their rows ([`Store::rewrite_table`]): the
//!   table is renamed aside, a new table with the same schema and location is created and given the
//!   rows to keep, rows other writers committed to the old table meanwhile are carried over, and the old
//!   table is purged. Purging drops every old snapshot and file, so nothing of the removed rows is left
//!   in any snapshot ("expired" in the strongest sense). Their episodes' bodies are deleted, and the
//!   scope's search indexes are deleted (they are rebuilt from the tables).
//!
//! Every step can be run again: a delete or forget that stopped halfway is finished by running it again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::{BooleanArray, RecordBatch};
use futures::TryStreamExt;
use iceberg::transaction::{ApplyTransactionAction, Transaction};
use iceberg::{NamespaceIdent, TableCreation, TableIdent};
use serde_json::{Value, json};

use crate::people::directory::{Actor, Directory, Event, Forgotten, Refused, user_id};
use crate::{
    AGG_REQUESTS, AGGREGATES, CLOSURES, DEFAULT_ORG, EPISODES, FACTS, FEEDBACK, KEY_USAGE, LEDGER,
    Ledger, MAIN, QA_LOG, QUOTES, RETENTION, RETRACTIONS, SYSTEM_NS, Scope, Store, body_path,
    optional_strings, read_files, read_planned, read_since, strings, timestamps,
};

/// A table renamed aside while it is rewritten is `<name>__old_<id>`: no table name of the engine holds `__`.
pub(crate) const OLD_TAG: &str = "__old_";
/// A rewritten table carries this property, naming the old table, until all its rows are in...
pub(crate) const REWRITE_PROP: &str = "memstore.rewrite-of";
/// ...and this one once they are, so a recovery tells a finished rewrite from a table made by something else.
const REWRITTEN_PROP: &str = "memstore.rewritten-from";

/// What a rewrite did.
struct Rewritten {
    removed: usize,
    files_before: usize,
    snapshots_before: usize,
    files_after: usize,
    kept: Digest,
    late: Digest,
    after: Digest,
}

/// What [`Store::compact_table`] did: the old table's data files and snapshots, the new table's data files,
/// and the rows read from the old table (`before`), committed to it while the new one was built (`late`),
/// and in the new one (`after`: always `before` plus `late`).
#[derive(Debug)]
pub struct Compacted {
    pub files_before: usize,
    pub snapshots_before: usize,
    pub files_after: usize,
    pub before: Digest,
    pub late: Digest,
    pub after: Digest,
}

/// A count of rows and a checksum of their contents that ignores their order and their files: the sum of a
/// hash of each row's values. A row lost, added, duplicated or changed changes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Digest {
    pub rows: usize,
    pub sum: u128,
}

impl Digest {
    pub fn of<'a>(batches: impl IntoIterator<Item = &'a RecordBatch>) -> Result<Self> {
        use sha2::Digest as _;
        let mut d = Digest::default();
        for b in batches {
            let mut rows = vec![sha2::Sha256::new(); b.num_rows()];
            for (field, col) in b.schema().fields().iter().zip(b.columns()) {
                for (i, h) in rows.iter_mut().enumerate() {
                    h.update(field.name().as_bytes());
                    match cell(col.as_ref(), i)? {
                        None => h.update([0u8]),
                        Some(v) => {
                            h.update([1u8]);
                            h.update((v.len() as u64).to_le_bytes());
                            h.update(&v);
                        }
                    }
                }
            }
            for h in rows {
                let out = h.finalize();
                let mut first = [0u8; 16];
                first.copy_from_slice(&out[..16]);
                d.sum = d.sum.wrapping_add(u128::from_le_bytes(first));
                d.rows += 1;
            }
        }
        Ok(d)
    }

    pub fn plus(self, other: Digest) -> Digest {
        Digest {
            rows: self.rows + other.rows,
            sum: self.sum.wrapping_add(other.sum),
        }
    }
}

impl std::fmt::Display for Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} rows, checksum {:032x}", self.rows, self.sum)
    }
}

/// Row `i` of `col` as bytes; None if null.
fn cell(col: &dyn arrow_array::Array, i: usize) -> Result<Option<Vec<u8>>> {
    use arrow_array::cast::AsArray;
    use arrow_array::types::{
        Date32Type, Float64Type, Int32Type, Int64Type, TimestampMicrosecondType,
    };
    use arrow_schema::{DataType, TimeUnit};
    if col.is_null(i) {
        return Ok(None);
    }
    Ok(Some(match col.data_type() {
        DataType::Utf8 => col.as_string::<i32>().value(i).as_bytes().to_vec(),
        DataType::LargeUtf8 => col.as_string::<i64>().value(i).as_bytes().to_vec(),
        DataType::Boolean => vec![col.as_boolean().value(i) as u8],
        DataType::Int32 => col
            .as_primitive::<Int32Type>()
            .value(i)
            .to_le_bytes()
            .to_vec(),
        DataType::Int64 => col
            .as_primitive::<Int64Type>()
            .value(i)
            .to_le_bytes()
            .to_vec(),
        DataType::Float64 => col
            .as_primitive::<Float64Type>()
            .value(i)
            .to_le_bytes()
            .to_vec(),
        DataType::Date32 => col
            .as_primitive::<Date32Type>()
            .value(i)
            .to_le_bytes()
            .to_vec(),
        DataType::Timestamp(TimeUnit::Microsecond, _) => col
            .as_primitive::<TimestampMicrosecondType>()
            .value(i)
            .to_le_bytes()
            .to_vec(),
        other => anyhow::bail!("no checksum for a column of type {other}"),
    }))
}

/// Every row.
fn keep_all(b: &RecordBatch) -> Result<BooleanArray> {
    Ok(BooleanArray::from(vec![true; b.num_rows()]))
}

fn refused(msg: String) -> anyhow::Error {
    Refused(msg).into()
}

/// Whether `actor` may delete, forget or export in `org`: the operator anywhere; an org's admins in their
/// own org, signed in as a person (never a service or file key).
fn may_manage(dir: &Directory, actor: &Actor, org: &str, what: &str) -> Result<()> {
    if actor.superuser {
        return Ok(());
    }
    let me = &actor.user;
    if actor.via.key.is_some() || actor.via.file_key.is_some() {
        return Err(refused(format!("{me} is a service key: it may not {what}")));
    }
    if !dir.is_admin(me, &actor.via, org) {
        return Err(refused(format!(
            "{me} may not {what} in org {org} (only its admins may)"
        )));
    }
    Ok(())
}

impl Store {
    /// The namespaces holding an org's memory, as the catalog lists them: its own, and its teams' (those
    /// of deleted teams too, whose memory stayed behind).
    pub async fn org_namespaces(&self, org: &str) -> Result<Vec<String>> {
        crate::check_name("org", org)?;
        let (own, teams) = match org {
            DEFAULT_ORG => ("memory_org".to_string(), "memory_team_".to_string()),
            _ => (
                format!("memory_org_{org}"),
                format!("memory_org_{org}__team_"),
            ),
        };
        let mut out: Vec<String> = self
            .catalog()
            .list_namespaces(None)
            .await?
            .into_iter()
            .map(|n| n.to_url_string())
            .filter(|n| *n == own || n.starts_with(&teams))
            .collect();
        out.sort();
        Ok(out)
    }

    /// Delete a namespace and everything in it for good: each table's data and episode bodies, then the
    /// table with purge (manifests, snapshots, metadata), then whatever is left under its location; then
    /// the namespace and its search indexes. Missing pieces are skipped, so it can be run again.
    pub async fn purge_namespace(&self, ns: &str) -> Result<usize> {
        let ident = NamespaceIdent::new(ns.into());
        let mut tables = 0;
        if self.catalog().namespace_exists(&ident).await? {
            for t in self.catalog().list_tables(&ident).await? {
                let table = match self.catalog().load_table(&t).await {
                    Ok(t) => t,
                    Err(_) if !self.catalog().table_exists(&t).await? => continue,
                    Err(e) => return Err(e).with_context(|| format!("load {ns}.{}", t.name())),
                };
                let io = table.file_io().clone();
                let loc = table
                    .metadata()
                    .location()
                    .trim_end_matches('/')
                    .to_string();
                // Data and bodies first: the manifests purge reads to find data files stay until it runs.
                for dir in ["data", "bodies"] {
                    io.delete_prefix(format!("{loc}/{dir}"))
                        .await
                        .with_context(|| format!("delete {loc}/{dir}"))?;
                }
                self.catalog()
                    .purge_table(&t)
                    .await
                    .with_context(|| format!("purge {ns}.{}", t.name()))?;
                io.delete_prefix(&loc)
                    .await
                    .with_context(|| format!("delete {loc}"))?;
                self.forget_cached(ns, t.name());
                tables += 1;
            }
            self.catalog()
                .drop_namespace(&ident)
                .await
                .with_context(|| format!("drop namespace {ns}"))?;
        }
        crate::search::drop_namespace_index(self, ns).await?;
        Ok(tables)
    }

    /// Remove every ledger row of `org`'s scopes from the system ledger (after its memory is purged): the
    /// ledger then holds nothing of it either. Returns how many rows went.
    pub async fn forget_ledger(&self, org: &str) -> Result<usize> {
        let own = Scope::org(org)?.namespace();
        let teams = format!("{own}__team_");
        let mut keep = |b: &arrow_array::RecordBatch| -> Result<arrow_array::BooleanArray> {
            Ok(strings(b, "scope")
                .iter()
                .map(|s| Some(*s != own && !s.starts_with(&teams)))
                .collect())
        };
        let n = self
            .rewrite_table(SYSTEM_NS, crate::LEDGER, &mut keep)
            .await?;
        // The rewritten ledger is a new table: its compare-and-set setting came with its properties, but
        // make sure, as every writer does before its first commit.
        if n > 0 {
            self.ensure_ledger_cas().await?;
        }
        Ok(n)
    }

    /// Compact the system ledger ([`Store::compact_table`]): every ledger commit appends a data file and a
    /// manifest, and a cold read (each server's first, at boot) reads them all. Writers' commits wait while
    /// it swaps tables, and readers wait for the new table to hold every row. None if there is no ledger.
    pub async fn compact_ledger(&self) -> Result<Option<Compacted>> {
        // Before anything changes: a catalog that can't rewrite a table would leave the ledger aside.
        self.check_rewrites().await?;
        let out = self.compact_table(SYSTEM_NS, LEDGER).await?;
        if out.is_some() {
            self.ensure_ledger_cas().await?;
        }
        Ok(out)
    }

    /// Drop everything this store holds in memory about a table.
    fn forget_cached(&self, ns: &str, name: &str) {
        self.invalidate(ns, name);
        self.cache
            .entries
            .lock()
            .unwrap()
            .remove(&format!("{ns}.{name}"));
        self.tail.lock().unwrap().remove(ns);
        self.vis.lock().unwrap().retain(|(n, _), _| n != ns);
    }

    /// Rewrite `ns.name` keeping only the rows `keep` marks: the rest are gone from every snapshot and
    /// file. Returns how many rows were removed (0: the table is left as it was).
    ///
    /// The table is renamed aside, a table of the same name, schema and location is created with the
    /// rows to keep, rows writers committed to the old table before the rename are carried over, and the
    /// old table is purged. Between the rename and the create (milliseconds) the table doesn't exist:
    /// reads and writes fail and their callers retry; a write that loses the race is re-applied onto the
    /// new table by its own conflict retry. A rewrite that stopped halfway is undone or finished
    /// ([`Store::recover_rewrite`]) the next time the table is rewritten.
    pub async fn rewrite_table(
        &self,
        ns: &str,
        name: &str,
        keep: &mut (dyn FnMut(&RecordBatch) -> Result<BooleanArray> + Send),
    ) -> Result<usize> {
        Ok(self
            .rewrite(ns, name, keep, false)
            .await?
            .map_or(0, |r| r.removed))
    }

    /// Compact `ns.name`: rewrite it ([`Store::rewrite_table`]) keeping every row, into as few data files as
    /// the writer's target size allows (512 MB each), under a fresh table whose metadata holds none of the old
    /// snapshots. The rows are counted and checksummed as read, as committed meanwhile and as in the new
    /// table; if the new table doesn't hold exactly the first two, it is dropped, the old one is put back and
    /// this fails. None if there is no such table. Only for the ledger: its writers wait while it is
    /// rewritten, and another table's would land rows the sum doesn't count.
    async fn compact_table(&self, ns: &str, name: &str) -> Result<Option<Compacted>> {
        let Some(r) = self.rewrite(ns, name, &mut keep_all, true).await? else {
            return Ok(None);
        };
        Ok(Some(Compacted {
            files_before: r.files_before,
            snapshots_before: r.snapshots_before,
            files_after: r.files_after,
            before: r.kept,
            late: r.late,
            after: r.after,
        }))
    }

    /// `ns.name` as the catalog has it now, if it is still the rewrite of `old_name` this process is making:
    /// another rewrite started meanwhile may have taken it for a stopped one and put the old table back, and
    /// appending to that would add its rows twice.
    async fn ours(&self, ident: &TableIdent, old_name: &str) -> Result<iceberg::table::Table> {
        let t = self.catalog().load_table(ident).await?;
        anyhow::ensure!(
            t.metadata()
                .properties()
                .get(REWRITE_PROP)
                .map(String::as_str)
                == Some(old_name),
            "another rewrite of {ident} took over from this one (run one at a time): stopped"
        );
        Ok(t)
    }

    /// [`Store::rewrite_table`] (`compact`: also when no row is removed). None when there was nothing to do.
    async fn rewrite(
        &self,
        ns: &str,
        name: &str,
        keep: &mut (dyn FnMut(&RecordBatch) -> Result<BooleanArray> + Send),
        compact: bool,
    ) -> Result<Option<Rewritten>> {
        let nsi = NamespaceIdent::new(ns.into());
        let ident = TableIdent::new(nsi.clone(), name.into());
        if !self.catalog().namespace_exists(&nsi).await? {
            return Ok(None);
        }
        self.recover_rewrite(ns, name).await?;
        if !self.catalog().table_exists(&ident).await? {
            return Ok(None);
        }
        let started = std::time::Instant::now();
        let step = |what: &str| {
            if compact {
                eprintln!(
                    "compact {ns}.{name}: {what} ({:.1}s)",
                    started.elapsed().as_secs_f64()
                );
            }
        };
        let old = self.table(ns, name).await?;
        let (before, planned) = read_planned(&old, HashMap::new()).await?;
        let since = old.metadata().current_snapshot_id();
        step(&format!("read {} data files", before.len()));
        // What writers appended during that read (a cold read of a big table takes minutes), read now, from the
        // manifests appended since: so only what they commit in the next moment waits for the swap below.
        let old = self.table(ns, name).await?;
        let (before, planned) = read_since(&old, since, before, planned).await?;
        let since = old.metadata().current_snapshot_id();
        let (kept, mut removed) = filter_files(before.values(), keep)?;
        if removed == 0 && !compact {
            return Ok(None);
        }
        let kept_digest = Digest::of(&kept)?;
        step(&format!(
            "{kept_digest} to keep, in {} data files",
            before.len()
        ));
        let old_name = format!(
            "{name}{OLD_TAG}{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let old_ident = TableIdent::new(nsi.clone(), old_name.clone());
        self.catalog()
            .rename_table(&ident, &old_ident)
            .await
            .with_context(|| format!("rename {ns}.{name} aside"))?;
        let mut props = old.metadata().properties().clone();
        props.insert(REWRITE_PROP.into(), old_name.clone());
        props.remove(REWRITTEN_PROP);
        let creation = TableCreation::builder()
            .name(name.into())
            .schema(old.metadata().current_schema().as_ref().clone())
            .location(old.metadata().location().to_string())
            .properties(props)
            .format_version(old.metadata().format_version())
            .build();
        let new = self
            .catalog()
            .create_table(&nsi, creation)
            .await
            .with_context(|| format!("create the rewritten {ns}.{name}"))?;
        step(&format!(
            "renamed aside to {old_name}; writing the new table"
        ));
        append_batches(self, &new, &kept).await?;
        // Whatever writers committed to the old table between our read and the rename.
        let old_now = self.catalog().load_table(&old_ident).await?;
        let (now, _) = read_since(&old_now, since, before.clone(), planned).await?;
        let late: Vec<&Arc<Vec<RecordBatch>>> = now
            .iter()
            .filter(|(k, _)| !before.contains_key(*k))
            .map(|(_, v)| v)
            .collect();
        let (late_kept, late_removed) = filter_files(late.into_iter(), keep)?;
        removed += late_removed;
        let new = self.ours(&ident, &old_name).await?;
        append_batches(self, &new, &late_kept).await?;
        let new = self.ours(&ident, &old_name).await?;
        let late_digest = Digest::of(&late_kept)?;
        step(&format!("carried over {late_digest} committed meanwhile"));
        // A compaction (of the ledger, whose writers and readers wait while it is marked, so nothing else lands
        // in it) checks that the new table holds exactly the rows kept and carried over, or puts the old one
        // back. Other tables take writers' commits as soon as the new one exists, so no such sum holds there.
        let (after, files_after) = if compact {
            let written = read_files(&new, HashMap::new()).await?;
            let after = Digest::of(written.values().flat_map(|v| v.iter()))?;
            if after != kept_digest.plus(late_digest) {
                self.recover_rewrite(ns, name).await?;
                anyhow::bail!(
                    "the rewritten {ns}.{name} holds {after}, not the {kept_digest} read plus the {late_digest} \
                     committed meanwhile: dropped it and put the old table back"
                );
            }
            (after, written.len())
        } else {
            (kept_digest.plus(late_digest), 0)
        };
        let tx = Transaction::new(&new);
        tx.update_table_properties()
            .remove(REWRITE_PROP.into())
            .set(REWRITTEN_PROP.into(), old_name.clone())
            .apply(tx)?
            .commit(&*self.catalog())
            .await
            .with_context(|| format!("finish the rewrite of {ns}.{name}"))?;
        step(&format!("the new table holds {after}; purging {old_name}"));
        self.purge_old(ns, &old_ident).await?;
        self.forget_cached(ns, name);
        step("done");
        Ok(Some(Rewritten {
            removed,
            files_before: before.len(),
            snapshots_before: old_now.metadata().snapshots().count(),
            files_after,
            kept: kept_digest,
            late: late_digest,
            after,
        }))
    }

    /// Finish what a rewrite of `ns.name` that stopped halfway left: a complete new table (marked as the
    /// rewrite of the old one) means the old one is only to be purged; an incomplete one (still marked as
    /// under way) is dropped and the old one put back, so the rewrite starts over from it; no table at all
    /// means the old one is put back. A table of that name that is neither (made by something else while the
    /// old one was aside) is refused and both are left as they are: purging the old one could lose every row.
    async fn recover_rewrite(&self, ns: &str, name: &str) -> Result<()> {
        let nsi = NamespaceIdent::new(ns.into());
        let ident = TableIdent::new(nsi.clone(), name.into());
        let prefix = format!("{name}{OLD_TAG}");
        let olds: Vec<TableIdent> = self
            .catalog()
            .list_tables(&nsi)
            .await?
            .into_iter()
            .filter(|t| t.name().starts_with(&prefix))
            .collect();
        for old in olds {
            if self.catalog().table_exists(&ident).await? {
                let current = self.catalog().load_table(&ident).await?;
                let props = current.metadata().properties();
                let names_old = |k: &str| props.get(k).map(String::as_str) == Some(old.name());
                if names_old(REWRITE_PROP) {
                    // Incomplete: its files are its own (the old table's are untouched), so purge it.
                    self.purge_old(ns, &ident).await?;
                    self.catalog().rename_table(&old, &ident).await?;
                } else if names_old(REWRITTEN_PROP) {
                    self.purge_old(ns, &old).await?;
                } else {
                    anyhow::bail!(
                        "{ns}.{} is aside from a rewrite, but {ns}.{name} is not its rewrite: left both as \
                         they are; compare them and drop the one not to keep",
                        old.name()
                    );
                }
            } else {
                self.catalog().rename_table(&old, &ident).await?;
            }
            self.forget_cached(ns, name);
        }
        Ok(())
    }

    /// Whether this catalog can rewrite a table ([`Store::rewrite_table`]), tried on a throwaway table in
    /// `memory_system` before forgetting someone or deleting an org changes anything: rename a table, create
    /// a table at the location the renamed one still holds, and drop the renamed one with purge so that its
    /// files are deleted (within a few seconds). Refused, naming the step the catalog didn't take, if it
    /// can't: otherwise a forget or a delete would stop halfway, after the directory change.
    pub async fn check_rewrites(&self) -> Result<()> {
        let nsi = NamespaceIdent::new(SYSTEM_NS.into());
        let id = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let ident = TableIdent::new(nsi.clone(), format!("rewrite_probe_{id}"));
        let aside = TableIdent::new(nsi, format!("rewrite_probe_{id}_aside"));
        let result = self.probe_rewrite(&ident, &aside).await;
        // Whatever the probe left goes (best effort: a catalog that can't purge gets a plain drop).
        let mut left = None;
        for t in [&ident, &aside] {
            if let Ok(table) = self.catalog().load_table(t).await {
                left.get_or_insert_with(|| {
                    let loc = table.metadata().location().trim_end_matches('/');
                    (table.file_io().clone(), loc.to_string())
                });
                if self.catalog().purge_table(t).await.is_err() {
                    let _ = self.catalog().drop_table(t).await;
                }
            }
        }
        if let Some((io, loc)) = left {
            let _ = io.delete_prefix(&loc).await;
        }
        result.map_err(|(step, e)| {
            refused(format!(
                "this catalog can't {step} ({e:#}): forgetting a person and deleting an org rewrite tables \
                 that way, so nothing was changed"
            ))
        })
    }

    async fn probe_rewrite(
        &self,
        ident: &TableIdent,
        aside: &TableIdent,
    ) -> std::result::Result<(), (&'static str, anyhow::Error)> {
        fn at<E: Into<anyhow::Error>>(
            step: &'static str,
        ) -> impl Fn(E) -> (&'static str, anyhow::Error) {
            move |e| (step, e.into())
        }
        let fields = crate::schema(&[("x", true, iceberg::spec::PrimitiveType::String)])
            .map_err(at("create a table"))?;
        self.ensure_table(SYSTEM_NS, ident.name(), fields)
            .await
            .map_err(at("create a table"))?;
        let table = self
            .catalog()
            .load_table(ident)
            .await
            .map_err(at("create a table"))?;
        let column: arrow_array::ArrayRef = Arc::new(arrow_array::StringArray::from(vec!["probe"]));
        crate::append(
            &*self.catalog(),
            &table,
            vec![("x", column)],
            crate::OnConflict::Recommit,
        )
        .await
        .map_err(at("append to a table"))?;
        let table = self
            .catalog()
            .load_table(ident)
            .await
            .map_err(at("append to a table"))?;
        let files: Vec<String> = table
            .scan()
            .select_all()
            .build()
            .map_err(at("read a table"))?
            .plan_files()
            .await
            .map_err(at("read a table"))?
            .try_collect::<Vec<_>>()
            .await
            .map_err(at("read a table"))?
            .into_iter()
            .map(|t| t.data_file_path)
            .collect();
        self.catalog()
            .rename_table(ident, aside)
            .await
            .map_err(at("rename a table"))?;
        let creation = TableCreation::builder()
            .name(ident.name().into())
            .schema(table.metadata().current_schema().as_ref().clone())
            .location(table.metadata().location().to_string())
            .format_version(table.metadata().format_version())
            .build();
        let new = self
            .catalog()
            .create_table(&ident.namespace, creation)
            .await
            .map_err(at("create a table at the location another table holds"))?;
        // The new table's own files, which the purge of the old one must leave (it shares their location).
        let column: arrow_array::ArrayRef = Arc::new(arrow_array::StringArray::from(vec!["kept"]));
        crate::append(
            &*self.catalog(),
            &new,
            vec![("x", column)],
            crate::OnConflict::Recommit,
        )
        .await
        .map_err(at("append to a table at the location another table holds"))?;
        let new = self
            .catalog()
            .load_table(ident)
            .await
            .map_err(at("append to a table at the location another table holds"))?;
        let mut kept: Vec<String> = new
            .scan()
            .select_all()
            .build()
            .map_err(at("read a table"))?
            .plan_files()
            .await
            .map_err(at("read a table"))?
            .try_collect::<Vec<_>>()
            .await
            .map_err(at("read a table"))?
            .into_iter()
            .map(|t| t.data_file_path)
            .collect();
        kept.extend(new.metadata_location().map(String::from));
        self.catalog()
            .purge_table(aside)
            .await
            .map_err(at("drop a table with purge"))?;
        // A catalog may take the purge and delete the files later, or never (a soft delete).
        let io = table.file_io();
        let t = std::time::Instant::now();
        loop {
            let mut left = 0;
            for f in &files {
                if io.exists(f).await.map_err(at("drop a table with purge"))? {
                    left += 1;
                }
            }
            if left == 0 {
                for f in &kept {
                    if !io.exists(f).await.map_err(at("drop a table with purge"))? {
                        return Err((
                            "purge a table without deleting the files of the table that took its location",
                            anyhow::anyhow!("{f} is gone"),
                        ));
                    }
                }
                return Ok(());
            }
            if t.elapsed() > std::time::Duration::from_secs(10) {
                return Err((
                    "delete a purged table's files",
                    anyhow::anyhow!("{left} data file(s) still there 10 s after the purge"),
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }

    /// Purge a table a rewrite leaves behind (the old one renamed aside, or an unfinished new one). It shares
    /// its location with the other, so only the files it references go (`purge_table`), never the location.
    async fn purge_old(&self, ns: &str, old: &TableIdent) -> Result<()> {
        let table = self
            .catalog()
            .load_table(old)
            .await
            .with_context(|| format!("load {ns}.{}", old.name()))?;
        let Err(e) = self.catalog().purge_table(old).await else {
            return Ok(());
        };
        // A purge that stopped halfway (the process was killed) has deleted some of the table's files, and a
        // catalog's purge that reads them all first then fails on every later try: delete what is left here.
        delete_table_files(&table)
            .await
            .with_context(|| format!("purge {ns}.{} (after {e})", old.name()))?;
        if self.catalog().table_exists(old).await? {
            self.catalog()
                .drop_table(old)
                .await
                .with_context(|| format!("drop {ns}.{} once its files were deleted", old.name()))?;
        }
        Ok(())
    }

    /// Delete everything `user` wrote into one namespace (`remember_memory` episodes, whose source names
    /// their author), the facts citing any of those episodes, the backfilled quotes of those facts, the
    /// closures those episodes are evidence for, the episodes' bodies and the namespace's search indexes.
    pub async fn forget_in(&self, ns: &str, user: &str) -> Result<Forgotten> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
        if !self.catalog().table_exists(&ident).await? {
            return Ok(Forgotten::default());
        }
        // Summaries made for them (their audience names them), and their asking for one.
        // As readers' tokens hold them (`norm_id`), and as given.
        let theirs = [
            format!("user:{}", crate::auth::acl::norm_id(user.trim())),
            format!("user:{}", user.trim()),
        ];
        let names_them =
            |audience: &str| audience_tokens(audience).iter().any(|t| theirs.contains(t));
        for table in [AGG_REQUESTS, AGGREGATES] {
            self.rewrite_table(ns, table, &mut |b| {
                Ok(optional_strings(b, "audience")
                    .iter()
                    .map(|a| Some(!a.as_deref().is_some_and(names_them)))
                    .collect())
            })
            .await?;
        }
        // What they asked the memory is theirs too.
        let asked = self
            .rewrite_table(ns, QA_LOG, &mut |b| {
                Ok(strings(b, "asker")
                    .iter()
                    .map(|a| Some(user_id(a) != user_id(user)))
                    .collect())
            })
            .await?;
        // So is the feedback they gave.
        let voted = self
            .rewrite_table(ns, FEEDBACK, &mut |b| {
                Ok(strings(b, "giver")
                    .iter()
                    .map(|g| Some(user_id(g) != user_id(user)))
                    .collect())
            })
            .await?;
        let prefix = format!("{}:{}:", crate::REMEMBER_SOURCE, user_id(user));
        let authored = |source: &str| source.to_lowercase().starts_with(&prefix);
        let episodes = self.table(ns, EPISODES).await?;
        let rows = read_files(&episodes, HashMap::new()).await?;
        let (mut theirs, mut others) = (HashSet::new(), HashSet::new());
        for b in rows.values().flat_map(|v| v.iter()) {
            for (id, source) in strings(b, "episode_id")
                .into_iter()
                .zip(strings(b, "source"))
            {
                match authored(&source) {
                    true => theirs.insert(id),
                    false => others.insert(id),
                };
            }
        }
        if theirs.is_empty() {
            return Ok(Forgotten {
                answers: asked,
                feedback: voted,
                ..Default::default()
            });
        }
        // An id another source shares (an episode written before `remember_memory` ids covered their
        // source, whose body someone else wrote too) stays, with its body; only the rows this person wrote go.
        let gone: HashSet<String> = theirs.difference(&others).cloned().collect();
        let mut out = self
            .erase_in(ns, &gone, &|_, source| authored(source))
            .await?;
        out.episodes = theirs.len();
        out.answers += asked;
        out.feedback += voted;
        Ok(out)
    }

    /// Delete for good the episodes retracted in one namespace (deleted at their source, `POST /retract`)
    /// or past its retention policy: their rows and bodies, the facts citing them, those facts' backfilled
    /// quotes, the closures they are evidence for, and the namespace's search indexes. The retraction rows
    /// stay (they hold only ids), so a late retry of a purged episode is still retracted. A version a newer one
    /// only superseded (`replaces_source`) isn't deleted and stays, with its facts, to come back if written
    /// again. Nothing to purge, nothing rewritten.
    pub async fn purge_retracted_in(&self, ns: &str) -> Result<Forgotten> {
        let episodes_ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
        if !self.catalog().table_exists(&episodes_ident).await? {
            return Ok(Forgotten::default());
        }
        // Read fresh, not from a cached snapshot: a retraction committed just now is purged too.
        let ledger = read_files(&self.table(SYSTEM_NS, LEDGER).await?, HashMap::new()).await?;
        let ledger: Vec<RecordBatch> = ledger.values().flat_map(|v| v.iter().cloned()).collect();
        let ledger = Ledger::from_batches(&ledger, ns);
        let committed = ledger.visible(MAIN);
        let times = ledger.times();
        // A side table a scope predates holds nothing.
        let read = async |name: &str| -> Result<Vec<RecordBatch>> {
            let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
            if !self.catalog().table_exists(&ident).await? {
                return Ok(vec![]);
            }
            let files = read_files(&self.table(ns, name).await?, HashMap::new()).await?;
            Ok(files.values().flat_map(|v| v.iter().cloned()).collect())
        };
        let (retractions, episodes) = (read(RETRACTIONS).await?, read(EPISODES).await?);
        let on_main = |c: &str| committed.contains(c);
        // A version only a newer one superseded isn't deleted: it stays, to come back if written again.
        let crate::Retracted {
            hidden: mut retracted,
            superseded,
            ..
        } = crate::retracted(&retractions, &episodes, &on_main, &|c| {
            times.get(c).copied()
        });
        retracted.retain(|id| !superseded.contains_key(id));
        let policy = crate::newest_retention(&read(RETENTION).await?, &on_main)?;
        let now = chrono::Utc::now().timestamp_micros();
        retracted.extend(crate::expired(&episodes, &policy, now).0);
        // Only those still stored: a purge run again finds the rest of what it left, nothing more.
        let gone: HashSet<String> = episodes
            .iter()
            .flat_map(|b| strings(b, "episode_id"))
            .filter(|id| retracted.contains(id))
            .collect();
        if gone.is_empty() {
            return Ok(Forgotten::default());
        }
        let mut out = self.erase_in(ns, &gone, &|id, _| gone.contains(id)).await?;
        out.episodes = gone.len();
        Ok(out)
    }

    /// Delete the episodes `gone` names from one namespace: the facts citing any of them, those facts'
    /// backfilled quotes, the closures they are evidence for, their bodies, the episode rows `drop`
    /// marks (by id and source), and the namespace's search indexes. `episodes` is left at 0.
    async fn erase_in(
        &self,
        ns: &str,
        gone: &HashSet<String>,
        drop: &(dyn Fn(&str, &str) -> bool + Send + Sync),
    ) -> Result<Forgotten> {
        let mut out = Forgotten::default();
        let episodes = self.table(ns, EPISODES).await?;
        // Facts first, the episodes last: run again after stopping halfway, the same episodes are found.
        let mut dropped_facts: HashSet<String> = HashSet::new();
        out.facts = self
            .rewrite_table(ns, FACTS, &mut |b| {
                let ids = strings(b, "fact_id");
                Ok(strings(b, "source_episodes")
                    .iter()
                    .zip(ids)
                    .map(|(src, id)| {
                        let cites = src.split(',').any(|e| gone.contains(e.trim()));
                        if cites {
                            dropped_facts.insert(id);
                        }
                        Some(!cites)
                    })
                    .collect())
            })
            .await?;
        out.quotes = self
            .rewrite_table(ns, QUOTES, &mut |b| {
                Ok(strings(b, "fact_id")
                    .iter()
                    .map(|f| Some(!dropped_facts.contains(f)))
                    .collect())
            })
            .await?;
        out.closures = self
            .rewrite_table(ns, CLOSURES, &mut |b| {
                Ok(strings(b, "episode_id")
                    .iter()
                    .map(|e| Some(!gone.contains(e)))
                    .collect())
            })
            .await?;
        // Aggregates paraphrase every episode of their batch: a row drawn from one of them goes too (the
        // subject's next aggregation rebuilds what is left).
        self.rewrite_table(ns, AGGREGATES, &mut |b| {
            Ok(strings(b, "episodes")
                .iter()
                .map(|eps| Some(!eps.split(',').any(|e| gone.contains(e.trim()))))
                .collect())
        })
        .await?;
        // A logged answer cited facts of its episodes: it goes with them, as does one citing an episode no
        // longer stored at all (logged while an earlier erasure ran).
        let stored: HashSet<String> = read_files(&episodes, HashMap::new())
            .await?
            .values()
            .flat_map(|v| v.iter())
            .flat_map(|b| strings(b, "episode_id"))
            .collect();
        out.answers = self
            .rewrite_table(ns, QA_LOG, &mut |b| {
                Ok(strings(b, "episodes")
                    .iter()
                    .map(|eps| {
                        let mut cited = eps.split(',').map(str::trim).filter(|e| !e.is_empty());
                        Some(!cited.any(|e| gone.contains(e) || !stored.contains(e)))
                    })
                    .collect())
            })
            .await?;
        // Feedback on a fact goes with the fact's episodes.
        self.rewrite_table(ns, FEEDBACK, &mut |b| {
            Ok(strings(b, "episodes")
                .iter()
                .map(|eps| {
                    let mut of = eps.split(',').map(str::trim).filter(|e| !e.is_empty());
                    Some(!of.any(|e| gone.contains(e) || !stored.contains(e)))
                })
                .collect())
        })
        .await?;
        for id in gone {
            let path = body_path(&episodes, id);
            let io = episodes.file_io();
            if io.exists(&path).await? {
                io.delete(&path)
                    .await
                    .with_context(|| format!("delete the body of episode {id}"))?;
            }
        }
        // The indexes hold fact and passage text: deleted before the episodes go (so an index update
        // between the two can't keep them) and after (in case one ran meanwhile).
        crate::search::drop_namespace_index(self, ns).await?;
        self.rewrite_table(ns, EPISODES, &mut |b| {
            Ok(strings(b, "episode_id")
                .iter()
                .zip(strings(b, "source"))
                .map(|(id, source)| Some(!drop(id, &source)))
                .collect())
        })
        .await?;
        crate::search::drop_namespace_index(self, ns).await?;
        Ok(out)
    }
}

/// The rows of `files` `keep` marks, and how many it didn't.
fn filter_files<'a>(
    files: impl Iterator<Item = &'a Arc<Vec<RecordBatch>>>,
    keep: &mut (dyn FnMut(&RecordBatch) -> Result<BooleanArray> + Send),
) -> Result<(Vec<RecordBatch>, usize)> {
    let (mut kept, mut removed) = (vec![], 0);
    for b in files.flat_map(|v| v.iter()) {
        let mask = keep(b)?;
        let k = arrow_select::filter::filter_record_batch(b, &mask)?;
        removed += b.num_rows() - k.num_rows();
        if k.num_rows() > 0 {
            kept.push(k);
        }
    }
    Ok((kept, removed))
}

/// Delete every file `table`'s metadata references (its data files, manifests, manifest lists and metadata
/// files), as a purge does, skipping what is already gone. A purge deletes data files before the manifests that
/// list them, and manifests before the manifest lists, so a manifest list or manifest gone means what it listed
/// is gone too.
async fn delete_table_files(table: &iceberg::table::Table) -> Result<()> {
    let io = table.file_io();
    let gone = |path: String| async move {
        if io.exists(&path).await? {
            io.delete(&path)
                .await
                .with_context(|| format!("delete {path}"))?;
        }
        anyhow::Ok(())
    };
    let meta = table.metadata();
    let mut manifests = HashSet::new();
    let mut lists = vec![];
    for snapshot in meta.snapshots() {
        lists.push(snapshot.manifest_list().to_string());
        if !io.exists(snapshot.manifest_list()).await? {
            continue;
        }
        if let Some(list) = crate::manifest_list(table, snapshot).await? {
            manifests.extend(list.entries().iter().cloned());
        }
    }
    let mut paths = HashSet::new();
    for m in &manifests {
        if !io.exists(&m.manifest_path).await? {
            continue;
        }
        for e in m.load_manifest(io).await?.entries() {
            paths.insert(e.data_file().file_path().to_string());
        }
    }
    for p in paths {
        gone(p).await?;
    }
    for m in manifests {
        gone(m.manifest_path).await?;
    }
    for l in lists {
        gone(l).await?;
    }
    for m in meta.metadata_log() {
        gone(m.metadata_file.clone()).await?;
    }
    if let Some(m) = table.metadata_location() {
        gone(m.to_string()).await?;
    }
    Ok(())
}

/// Append `batches` (rows read from a table of the same schema) to `table`, in one commit.
async fn append_batches(
    store: &Store,
    table: &iceberg::table::Table,
    batches: &[RecordBatch],
) -> Result<()> {
    let Some(first) = batches.first() else {
        return Ok(());
    };
    let all = arrow_select::concat::concat_batches(&first.schema(), batches)?;
    let schema = all.schema();
    let columns = schema
        .fields()
        .iter()
        .zip(all.columns())
        .map(|(f, c)| (f.name().as_str(), c.clone()))
        .collect();
    crate::append(
        &*store.catalog(),
        table,
        columns,
        crate::OnConflict::Recommit,
    )
    .await
}

/// Purge every namespace of `org` (its own and its teams') with its search indexes: (namespaces,
/// tables) purged. Never the default org's.
pub async fn purge_memory(store: &Store, org: &str) -> Result<(usize, usize)> {
    anyhow::ensure!(org != DEFAULT_ORG, "the default org can't be deleted");
    let mut tables = 0;
    let namespaces = store.org_namespaces(org).await?;
    for ns in &namespaces {
        tables += store.purge_namespace(ns).await?;
    }
    Ok((namespaces.len(), tables))
}

/// `memstore org delete`, after the directory change: purge the org's namespaces and its search indexes,
/// remove its rows from the ledger, the audit table and the key usage table, and record the delete in the audit log
/// under no org (the org is gone; only the operator sees it). Can be run again.
pub async fn purge_org(store: &Store, actor: &str, org: &str) -> Result<usize> {
    let (namespaces, tables) = purge_memory(store, org).await?;
    let ledger_rows = store.forget_ledger(org).await?;
    // The org's rows in the system tables: removed, not anonymised (an org's audit is the org's).
    let mut not_org = |b: &RecordBatch| -> Result<BooleanArray> {
        Ok(optional_strings(b, "org")
            .iter()
            .map(|o| Some(o.as_deref() != Some(org)))
            .collect())
    };
    let audit_rows = store
        .rewrite_table(SYSTEM_NS, crate::audit::AUDIT, &mut not_org)
        .await?;
    let usage_rows = store
        .rewrite_table(SYSTEM_NS, KEY_USAGE, &mut not_org)
        .await?;
    let mut e = crate::audit::Entry {
        at: chrono::Utc::now().timestamp_micros(),
        kind: crate::audit::Kind::Change,
        org: None,
        actor: crate::audit::clean(actor),
        scope: None,
        path: None,
        detail: None,
        status: None,
        count: 1,
        reads: 0,
        writes: 0,
        incarnation: None,
    };
    e.detail = Some(format!(
        "delete org {org}: {namespaces} namespaces and {tables} tables purged; {ledger_rows} ledger, {audit_rows} audit and {usage_rows} key usage rows removed"
    ));
    store.append_audit(&[e]).await?;
    Ok(tables)
}

/// `memstore users forget`: take `user` out of the org (or, for the operator with no org named, every
/// org) and its teams, delete what they wrote there, and leave a tombstone in the directory (who forgot
/// whom, when, and how much went; never what). Returns the tombstones' descriptions and the counts.
pub async fn forget_user(
    store: &Store,
    actor: &Actor,
    user: &str,
    org: Option<&str>,
) -> Result<Value> {
    let user = user_id(user);
    if user.is_empty()
        || user
            .chars()
            .any(|c| c == ':' || c == ',' || c.is_whitespace() || c.is_control())
    {
        return Err(refused(format!("{user:?} is not a user id")));
    }
    if !actor.superuser && user == user_id(&actor.user) {
        return Err(refused(format!(
            "{user} can't forget themselves (an admin key or another admin can)"
        )));
    }
    let dir = Directory::load(store).await?;
    let orgs: Vec<String> = match org {
        Some(o) => vec![o.to_string()],
        None if actor.superuser => dir.orgs.keys().cloned().collect(),
        None => return Err(refused("say which org: --org <org>".into())),
    };
    for o in &orgs {
        if crate::check_name("org", o).is_err() {
            return Err(refused(format!("invalid org name {o:?}")));
        }
        may_manage(&dir, actor, o, &format!("forget {user}"))?;
        if !dir.orgs.contains_key(o) {
            return Err(refused(format!("no org {o}")));
        }
    }
    // Before anything changes: a catalog that can't rewrite a table would leave the forget halfway.
    store.check_rewrites().await?;
    let me = actor.user.clone();
    let mut changes = vec![];
    let mut counts = BTreeMap::new();
    for o in &orgs {
        // Out of the org (and so its teams) first: they write nothing more here. Checked again against
        // the directory as it is when the change commits.
        let removal = store
            .append_directory_with(|dir| {
                may_manage(dir, actor, o, &format!("forget {user}"))?;
                let Some(org) = dir.orgs.get(o) else {
                    return Err(refused(format!("no org {o}")));
                };
                let joins = user
                    .rsplit_once('@')
                    .is_some_and(|(_, d)| org.domains.contains_key(d))
                    || !org.groups.is_empty();
                Ok(match org.members.contains_key(&user) || joins {
                    true => vec![Event::new(&me, "member.remove", o).user(&user)],
                    false => vec![],
                })
            })
            .await?;
        changes.extend(removal.iter().map(|e| e.describe()));
        let mut total = Forgotten::default();
        for ns in store.org_namespaces(o).await? {
            total.add(&store.forget_in(&ns, &user).await?);
        }
        let detail = serde_json::to_string(&total)?;
        let tomb = store
            .append_directory_with(|_| {
                Ok(vec![
                    Event::new(&me, "member.forget", o)
                        .user(&user)
                        .detail(&detail),
                ])
            })
            .await?;
        changes.extend(tomb.iter().map(|e| e.describe()));
        counts.insert(o.clone(), total);
    }
    Ok(json!({"changes": changes, "forgotten": counts}))
}

/// `memstore org purge`: delete for good what was retracted in the org (its scope and every team's, deleted
/// teams' left-over memory included), as [`Store::purge_retracted_in`] does, and record in the org's audit
/// how much went (never what). Retraction already hid it from every reader; this takes it out of storage, a
/// table rewrite per table holding such rows, so it runs in batches rather than once per delete. Can be run
/// again. Returns the counts.
pub async fn purge_retracted(store: &Store, actor: &Actor, org: &str) -> Result<Value> {
    if crate::check_name("org", org).is_err() {
        return Err(refused(format!("invalid org name {org:?}")));
    }
    let dir = Directory::load(store).await?;
    may_manage(&dir, actor, org, "purge memory")?;
    if org != DEFAULT_ORG && !dir.orgs.contains_key(org) {
        return Err(refused(format!("no org {org}")));
    }
    let mut total = Forgotten::default();
    for ns in store.org_namespaces(org).await? {
        total.add(&store.purge_retracted_in(&ns).await?);
    }
    let detail = serde_json::to_string(&total)?;
    store
        .append_audit(&[crate::audit::Entry {
            at: chrono::Utc::now().timestamp_micros(),
            kind: crate::audit::Kind::Change,
            org: Some(org.to_string()),
            incarnation: Some(dir.orgs.get(org).map_or(0, |o| o.created_at)),
            actor: crate::audit::clean(&actor.user),
            scope: None,
            path: None,
            detail: Some(format!("purge retracted memory: {detail}")),
            status: None,
            count: 1,
            reads: 0,
            writes: 0,
        }])
        .await?;
    Ok(json!({"org": org, "purged": total}))
}

/// `memstore org retention`: show an org's (or one of its teams') retention policy, or with `rules` set a
/// new one ([`crate::retention::Retention::parse`]; none keeps everything) and record it in the org's
/// audit. Episodes past the policy are gone for every reader at once; `org purge` removes them from
/// storage. Org admins in their org, or the operator.
pub async fn retention(
    store: &Store,
    actor: &Actor,
    org: &str,
    team: Option<&str>,
    rules: Option<&[String]>,
) -> Result<Value> {
    if crate::check_name("org", org).is_err() {
        return Err(refused(format!("invalid org name {org:?}")));
    }
    let dir = Directory::load(store).await?;
    let what = match rules {
        Some(_) => "set retention",
        None => "see retention",
    };
    may_manage(&dir, actor, org, what)?;
    let known = dir.orgs.get(org);
    if org != DEFAULT_ORG && known.is_none() {
        return Err(refused(format!("no org {org}")));
    }
    let scope = match team {
        None => Scope::org(org)?,
        Some(t) => {
            if !known.is_some_and(|o| o.teams.contains_key(t)) {
                return Err(refused(format!("no team {t} in org {org}")));
            }
            Scope::team(org, t)?
        }
    };
    if let Some(rules) = rules {
        let policy = crate::retention::Retention::parse(rules)?;
        store.set_retention(&scope, &actor.user, &policy).await?;
        store
            .append_audit(&[crate::audit::Entry {
                at: chrono::Utc::now().timestamp_micros(),
                kind: crate::audit::Kind::Change,
                org: Some(org.to_string()),
                incarnation: Some(known.map_or(0, |o| o.created_at)),
                actor: crate::audit::clean(&actor.user),
                scope: Some(scope.to_string()),
                path: None,
                detail: Some(format!("retention: {}", policy.describe().join(" "))),
                status: None,
                count: 1,
                reads: 0,
                writes: 0,
            }])
            .await?;
    }
    let policy = store.retention(&scope).await?;
    Ok(json!({"scope": scope.to_string(), "retention": policy.describe()}))
}

/// One file of an export: its path under the export directory and its JSON lines.
pub type ExportFile = (String, Vec<Value>);

/// `memstore org export`: the org's memory as committed facts, the entities they describe, and the
/// episodes with their text. The operator (`reader` unused) takes all of it: the org's scope and every
/// team's, whatever the episodes' ACLs. An org admin (`reader`: who they are signed in as) takes what
/// they may read: the org's scope and the teams they are members of (a team is isolated from the rest of
/// its org, admins included), and only the episodes their ACLs let them see and the facts all of whose
/// sources they can see, as every read path gives it to them. Never a secret, a key or a key's hash:
/// those live in the directory, which isn't exported.
pub async fn export_org(
    store: &Store,
    actor: &Actor,
    reader: Option<&crate::Principal>,
    org: &str,
) -> Result<Vec<ExportFile>> {
    if crate::check_name("org", org).is_err() {
        return Err(refused(format!("invalid org name {org:?}")));
    }
    let dir = Directory::load(store).await?;
    // Rights first: whether an org exists is no business of someone who may not manage it.
    may_manage(&dir, actor, org, "export memory")?;
    let Some(o) = dir.orgs.get(org) else {
        return Err(refused(format!("no org {org}")));
    };
    // Fail closed: only the operator exports without a reader.
    let reader = match (actor.superuser, reader) {
        (true, _) => None,
        (false, Some(r)) => Some(r),
        (false, None) => return Err(refused(format!("{} may not export org {org}", actor.user))),
    };
    let teams: Vec<String> = match reader {
        None => o.teams.keys().cloned().collect(),
        Some(_) => dir
            .access(&actor.user, &actor.via)
            .get(org)
            .map(|a| a.teams.iter().cloned().collect())
            .unwrap_or_default(),
    };
    let mut scopes = vec![("org".to_string(), Scope::org(org)?)];
    for t in teams {
        scopes.push((format!("team-{t}"), Scope::team(org, &t)?));
    }
    let mut out = vec![];
    for (name, scope) in scopes {
        let ns = scope.namespace();
        let facts_ident = TableIdent::new(NamespaceIdent::new(ns.clone()), FACTS.into());
        if !store.catalog().table_exists(&facts_ident).await? {
            continue;
        }
        let vis = store.visibility(&scope, MAIN).await?;
        let (facts, entities) = export_facts(store, &ns, &vis, reader).await?;
        let episodes = export_episodes(store, &ns, &vis, reader).await?;
        out.push((format!("{name}/facts.jsonl"), facts));
        out.push((format!("{name}/entities.jsonl"), entities));
        out.push((format!("{name}/episodes.jsonl"), episodes));
    }
    Ok(out)
}

async fn export_facts(
    store: &Store,
    ns: &str,
    vis: &crate::Vis,
    reader: Option<&crate::Principal>,
) -> Result<(Vec<Value>, Vec<Value>)> {
    let table = store.table(ns, FACTS).await?;
    let rows = read_files(&table, HashMap::new()).await?;
    let mut facts = vec![];
    let mut entities: BTreeMap<String, (Option<String>, usize)> = BTreeMap::new();
    for b in rows.values().flat_map(|v| v.iter()) {
        for (commit, f) in crate::decode_facts(b, "source_episodes") {
            let shown = match reader {
                None => {
                    vis.committed.contains(&commit)
                        && !vis.retracted_facts.contains(&f.fact_id)
                        && !f.source_episodes.iter().any(|e| vis.is_retracted(e))
                }
                Some(who) => vis.allows(&commit, &f, who, None),
            };
            if !shown {
                continue;
            }
            let e = entities.entry(f.entity.clone()).or_default();
            e.1 += 1;
            if e.0.is_none() {
                e.0 = f.entity_type.clone();
            }
            facts.push(json!({
                "fact_id": f.fact_id, "entity": f.entity, "predicate": f.predicate, "value": f.value,
                "valid_from": f.valid_from, "valid_to": f.valid_to, "source_episodes": f.source_episodes,
                "quote": f.quote, "entity_type": f.entity_type, "value_type": f.value_type,
                "value_num": f.value_num, "value_ts": f.value_ts, "value_ref": f.value_ref,
                "unit": f.unit, "cite": crate::cite_json(&f), "time_basis": f.time_basis,
                "commit_id": commit,
            }));
        }
    }
    let entities = entities
        .into_iter()
        .map(|(id, (kind, n))| json!({"entity": id, "entity_type": kind, "facts": n}))
        .collect();
    Ok((facts, entities))
}

async fn export_episodes(
    store: &Store,
    ns: &str,
    vis: &crate::Vis,
    reader: Option<&crate::Principal>,
) -> Result<Vec<Value>> {
    let table = store.table(ns, EPISODES).await?;
    let rows = read_files(&table, HashMap::new()).await?;
    // The newest committed row of each episode (an ACL change adds a row).
    let mut newest: BTreeMap<String, (i64, Value)> = BTreeMap::new();
    for b in rows.values().flat_map(|v| v.iter()) {
        let (commit, id, source) = (
            strings(b, "commit_id"),
            strings(b, "episode_id"),
            strings(b, "source"),
        );
        let (occurred, recorded) = (timestamps(b, "occurred_at"), timestamps(b, "recorded_at"));
        let (acl, about) = (strings(b, "acl"), optional_strings(b, "about"));
        for i in 0..b.num_rows() {
            if !vis.committed.contains(&commit[i])
                || vis.is_retracted(&id[i])
                || reader.is_some_and(|who| !vis.can_see_episode(&id[i], who))
            {
                continue;
            }
            let at = recorded[i].unwrap_or_default();
            if newest.get(&id[i]).is_some_and(|(t, _)| *t > at) {
                continue;
            }
            let v = json!({
                "episode_id": id[i], "source": source[i], "occurred_at": occurred[i],
                "recorded_at": recorded[i], "acl": crate::split_list(&acl[i]),
                "about": about[i].as_deref().map(crate::split_list).unwrap_or_default(),
            });
            newest.insert(id[i].clone(), (at, v));
        }
    }
    let mut out = vec![];
    for (id, (_, mut v)) in newest {
        let body = table
            .file_io()
            .new_input(body_path(&table, &id))?
            .read()
            .await
            .with_context(|| format!("read the body of episode {id}"))?;
        match String::from_utf8(body.to_vec()) {
            Ok(text) => v["body"] = json!(text),
            Err(_) => {
                use base64::Engine;
                v["body_base64"] = json!(base64::engine::general_purpose::STANDARD.encode(&body));
            }
        }
        out.push(v);
    }
    Ok(out)
}

/// The ACL tokens an audience names: a request's `for:[...]`, or a single entry (a per-entry run's). An audience
/// that doesn't parse names no one.
pub fn audience_tokens(audience: &str) -> Vec<String> {
    match audience.strip_prefix("for:") {
        Some(json) => serde_json::from_str(json).unwrap_or_default(),
        None => vec![audience.to_string()],
    }
}
