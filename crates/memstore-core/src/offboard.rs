//! Offboarding: an org deleted with its memory (`memstore org delete`), a person forgotten
//! (`memstore users forget`), what was ingested from some sources deleted (`/admin {"op": "forget_source"}`), and an
//! org's memory exported (`memstore org export`).
//!
//! Deleting means the bytes are gone from the customer's storage, not hidden. The Iceberg crate this
//! engine uses (iceberg-rust 0.10) can append and expire snapshots, but has no row delete, overwrite or
//! rewrite action, and no orphan-file removal. So:
//!
//! - An org's or a team's memory goes table by table. While the catalog still lists the table, every file in its
//!   location is deleted (orphans of failed writes too) but its metadata files, which hold no row's values; then the
//!   table is dropped, and those go. So a delete that stops leaves a table the next run finds. Its search index goes
//!   with it.
//! - Forgetting a person rewrites each table that holds their rows ([`Store::rewrite_table`]) in place:
//!   the rows to keep are written to new data files and one compare-and-set commit replaces every data
//!   file of the table with them (rows other writers commit meanwhile are read and carried over before it
//!   lands); then every older snapshot is expired and every file only those referenced is deleted, so
//!   nothing of the removed rows is left in any snapshot, or in any file a snapshot named. A file no snapshot
//!   ever named, which a save that stopped can leave, is no part of that: it is counted ([`unnamed`]) and said in
//!   the answer. No catalog rename is needed (BigLake's
//!   Iceberg REST catalog has none). Their episodes' bodies are deleted, and the scope's search indexes
//!   are deleted (they are rebuilt from the tables, reusing the vectors of the facts that stay, which are kept
//!   through the deletion by their text's hash and without the text: `search::keep_fact_vectors`).
//!
//! Every step can be run again: a delete or forget that stopped halfway is finished by running it again.

pub mod forgotten;
pub mod texts;
pub mod unnamed;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::{BooleanArray, RecordBatch};
use futures::TryStreamExt;
use iceberg::transaction::{ApplyTransactionAction, Transaction};
use iceberg::{NamespaceIdent, TableIdent};
use serde_json::{Value, json};

use crate::people::directory::{
    Actor, Busy, Directory, Event, FORGET, Forgotten, Invalid, Refused, user_id,
};
use crate::search::dropping::{self, Dropping, Unfinished};
use crate::stored_bodies::StoredBodies;
use crate::team_purge::{For, TeamPurge, while_held};
use crate::writer::{Turn, Unavailable};
use crate::{
    AGG_REQUESTS, AGGREGATES, CLOSURES, DEFAULT_ORG, DIRECTORY, DIRECTORY_SNAPSHOT, EPISODES,
    EXTRACTIONS, FACTS, FEEDBACK, Fenced, INSTALLATIONS, KEY_USAGE, LEDGER, Ledger, MAIN, QA_LOG,
    QUOTES, RETENTION, RETRACTIONS, SCHEMAS, SYSTEM_NS, Scope, Store, USAGE_HOURS, body_path,
    optional_strings, read_files, strings, timestamps,
};

/// A table renamed aside while it is rewritten is `<name>__old_<id>`: no table name of the engine holds `__`.
pub(crate) const OLD_TAG: &str = "__old_";
/// A table rewritten by an older version's rename-based rewrite carries this property, naming the old table,
/// until all its rows are in...
pub(crate) const REWRITE_PROP: &str = "memstore.rewrite-of";
/// ...and this one once they are, so a recovery tells a finished rewrite from a table made by something else.
const REWRITTEN_PROP: &str = "memstore.rewritten-from";
/// A table rewritten in place carries this property, naming the rewrite's sweep file ([`SweepFile`]), until every
/// snapshot it replaced is expired and every file only they referenced is deleted.
const SWEEP_PROP: &str = "memstore.sweep-from";
/// The snapshot a rewrite commits carries this summary property (an id of the run), so a commit whose answer was
/// lost is recognised.
const REWRITE_ID_PROP: &str = "memstore.rewrite-id";
/// ...and this one, the rows its pass dropped.
const ROWS_REMOVED_PROP: &str = "memstore.rows-removed";
/// ...and, when it dropped none and read no delete file, this one: the sequence number since which the table lost
/// no row ([`kept_since_at_commit`]). A reader that saw the table at that sequence or later keeps the facts
/// generation across the files it replaced ([`rows_kept_since`]): kept answers aren't worked out again for a merge.
const ROWS_KEPT_SINCE_PROP: &str = "memstore.rows-kept-since";
/// A rewrite pass names itself on its table with this property (`<prefix><id>` = when it started, ms) before it
/// writes anything, and its commit takes it off: one left behind is a pass that never landed.
const PENDING_PREFIX: &str = "memstore.rewrite-pending.";
/// ...which a sweep changes to this one (`<prefix><id>` = when it ended the pass, ms) as it ends such a pass
/// ([`Store::end_passes`]): nothing of the pass can land from then on. It stays until the pass's files are deleted, so
/// a sweep stopped before that is finished by the next, whoever runs it.
const ENDED_PREFIX: &str = "memstore.rewrite-ended.";
/// The snapshot that ends passes, which holds nothing new, carries this summary property: how many it ended.
const ENDED_PROP: &str = "memstore.passes-ended";
/// How long after a check that couldn't tell whether the catalog can end a rewrite a sweep asks again
/// ([`Store::ends_rewrites`]).
const ENDS_ASK_AGAIN: std::time::Duration = std::time::Duration::from_secs(600);
/// The snapshot that changes a mark ([`Store::change_mark`]), which holds nothing new either: the mark's name.
const MARK_PROP: &str = "memstore.mark-changed";
/// A pass named for longer than this never landed and isn't running: a sweep deletes its files.
const PENDING_STALE_MS: i64 = 60 * 60 * 1000;
/// How often a pass tries its commit again before it gives up.
const MAX_SWAP_RETRIES: u32 = 200;
/// How many nights in a row the episodes' rewrite was put off ([`PutOff`]), and the last of them: `<n>/<night>`.
const PUT_OFF_PROP: &str = "memstore.rewrite-put-off";
/// A table rewritten in place carries this property: when its last rewrite committed (ms since the epoch). Set by
/// the commit that swaps the files, so `serve`'s ledger compaction knows how long ago the last one was.
pub const COMPACTED_AT_PROP: &str = "memstore.compacted-at";
/// A scope's episodes table carries this property: when `serve`'s nightly maintenance window last finished with
/// the scope (ms since the epoch), so the next night takes the scopes least recently maintained first.
pub const MAINTAINED_AT_PROP: &str = "memstore.maintained-at";
/// Every table of a scope, in the order `serve`'s nightly window rewrites them: what cites an episode (facts and
/// what hangs off them, summaries, logged answers, feedback) before the episodes themselves, so a pass that stops
/// halfway finds the same episodes again the next night, as an erasure does ([`Store::erase_in`]).
pub const SCOPE_TABLES: [&str; 23] = [
    EXTRACTIONS,
    FACTS,
    QUOTES,
    CLOSURES,
    AGGREGATES,
    AGG_REQUESTS,
    QA_LOG,
    FEEDBACK,
    crate::scripts::SCRIPTS,
    crate::otel_calls::OTEL_CALLS,
    crate::otel_spans::OTEL_SPANS,
    crate::otel_feedback::OTEL_FEEDBACK,
    crate::otel_lists::OTEL_LISTS,
    crate::otel_scores::OTEL_SCORES,
    crate::otel_scores::OTEL_MONITORS,
    SCHEMAS,
    RETENTION,
    RETRACTIONS,
    crate::workspace::SNAPSHOTS,
    crate::pins::PINS,
    crate::governance::TABLE,
    crate::usage_days::USAGE_DAYS,
    EPISODES,
];
/// The system ledger's table name, in `memory_system`.
pub const LEDGER_TABLE: &str = LEDGER;
/// The directory's table name, in `memory_system`.
pub const DIRECTORY_TABLE: &str = DIRECTORY;
/// Every table of the system namespace (`memory_system`), the ledger first.
pub const SYSTEM_TABLES: [&str; 7] = [
    LEDGER,
    DIRECTORY,
    DIRECTORY_SNAPSHOT,
    INSTALLATIONS,
    KEY_USAGE,
    crate::audit::AUDIT,
    USAGE_HOURS,
];
/// How often a pass is started again from a fresh read after another rewrite of the table landed first (a forget
/// racing a compaction): each try either lands or gives up with nothing of it committed.
const MEANWHILE_TRIES: u32 = 5;

/// A rewrite pass gave up because another rewrite of the table committed after its read: nothing of the pass was
/// committed and its files are gone (or named for a later sweep), so a pass from a fresh read is safe.
#[derive(Debug)]
struct RewrittenMeanwhile(String);

/// `e`, met by a pass of `ident` that has committed nothing: a file of the table that is gone was replaced by another
/// rewrite, whose sweep deletes what it replaced at once.
fn meanwhile(ident: &TableIdent, e: anyhow::Error) -> anyhow::Error {
    match crate::retry::is_swept(&e) {
        true => e.context(RewrittenMeanwhile(ident.to_string())),
        false => e,
    }
}

impl std::fmt::Display for RewrittenMeanwhile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} was rewritten by something else meanwhile (run one rewrite at a time): nothing was changed",
            self.0
        )
    }
}

impl std::error::Error for RewrittenMeanwhile {}

/// Nothing was rewritten: the index couldn't be told of it in time ([`Cover`]), and searches would have lost what it
/// holds of the rows until it caught up.
#[derive(Debug)]
pub struct PutOff(String);

impl std::fmt::Display for PutOff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "put off: {}", self.0)
    }
}

impl std::error::Error for PutOff {}

/// A rewrite committed, and the table read back doesn't hold what it should: the files it replaced were kept, and an
/// erasure run again may find nothing to take out, and leave them. Someone has to look.
#[derive(Debug)]
pub struct KeptReplaced(String);

impl std::fmt::Display for KeptReplaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KeptReplaced {}

/// How a rewrite of the episodes that drops nothing keeps them found by searches: before its commit, under the
/// scope's index turn, it leaves the index a record of what it did ([`crate::search::passages::rewritten`]).
struct Cover {
    /// How long it waits for the turn.
    wait: std::time::Duration,
    /// The turn, once the record is left, and since when: let go as soon as the commit is settled.
    held: Option<(Turn, std::time::Instant)>,
}

/// The longest a rewrite holds the index turn before it sends its commit: well within what a forget or a purge
/// waits for it.
const COVER_HOLD: std::time::Duration = std::time::Duration::from_secs(20);

impl Cover {
    async fn let_go(&mut self) {
        if let Some((turn, since)) = self.held.take() {
            turn.finish().await;
            eprintln!(
                "memstore: the index turn was held {} ms for a table rewrite's commit",
                since.elapsed().as_millis()
            );
        }
    }
}

/// Where a rewrite's progress goes: `compact-ledger` prints it, everything else drops it.
pub type Progress<'a> = &'a (dyn Fn(&str) + Send + Sync);

/// A [`Progress`] that drops every step.
pub fn quiet(_: &str) {}

/// A table (the system ledger, say) as its current snapshot lists it
/// ([`Store::ledger_status`]): counts only.
#[derive(Clone, Debug, Default)]
pub struct LedgerStatus {
    /// Live data files: what a cold read reads, one per ledger commit since the last compaction.
    pub data_files: u64,
    pub rows: u64,
    /// Bytes of those data files.
    pub bytes: u64,
    pub snapshots: usize,
    /// Manifests the current snapshot lists.
    pub manifests: usize,
    /// Metadata files the table's metadata names: the current one and its log.
    pub metadata_logs: usize,
    /// When the last compaction (or forget) of the ledger committed, if known.
    pub compacted_at_ms: Option<i64>,
    /// A rewrite committed and its sweep didn't finish (killed after its swap).
    pub unswept: bool,
    /// Rewrite passes named on the table that haven't landed: running, killed before their swap, or ended by a sweep...
    pub pending: usize,
    /// ...of which this many are over an hour old, or ended: a sweep deletes their files.
    pub stale_pending: usize,
}

impl LedgerStatus {
    /// Metadata files the table references: manifests, a manifest list per snapshot, and its metadata files.
    pub fn metadata_files(&self) -> usize {
        self.manifests + self.snapshots + self.metadata_logs
    }

    /// The data files a compaction leaves: the rows go to files of up to 512 MB each.
    pub fn data_files_after(&self) -> u64 {
        if self.rows == 0 {
            return 0;
        }
        self.bytes.div_ceil(512 * 1024 * 1024).max(1)
    }
}

/// How a rewrite's commit went ([`Store::replace_files`]).
enum Replaced {
    Landed,
    /// Refused for sure (409): nothing of that try is referenced. The table as it is now.
    Refused(iceberg::table::Table),
    /// Its answer was lost and a reload doesn't show it: it may still land. The table as it is now.
    Unsure(iceberg::table::Table),
}

/// What a rewrite's commit replaced, written next to the table's metadata before the commit and named by
/// [`SWEEP_PROP`]: the snapshots to expire and their manifest lists (the catalog may prune old metadata files).
///
/// The manifests and data files it replaced are listed too, not only found through the manifest lists: a trim of
/// the table's history ([`crate::expire_history`], on any later commit) may expire the replaced snapshots and delete
/// their manifest lists before a sweep stopped by a kill runs again.
#[derive(serde::Serialize, serde::Deserialize)]
struct SweepFile {
    format: u8,
    snapshots: Vec<i64>,
    lists: Vec<String>,
    #[serde(default)]
    manifests: Vec<String>,
    #[serde(default)]
    data: Vec<String>,
}

/// How many nights in a row [`PUT_OFF_PROP`] says, and the last of them.
fn put_off(props: &HashMap<String, String>) -> (u32, Option<i64>) {
    props
        .get(PUT_OFF_PROP)
        .and_then(|v| v.split_once('/'))
        .map_or((0, None), |(n, night)| {
            (n.parse().unwrap_or(0), night.parse().ok())
        })
}

/// Where the rewrite pass `id` of `table` writes its data files.
fn rewrite_dir(table: &iceberg::table::Table, id: &str) -> String {
    format!(
        "{}/data/rewrite-{id}",
        table.metadata().location().trim_end_matches('/')
    )
}

/// What a rewrite did.
struct Rewritten {
    removed: usize,
    files_before: usize,
    snapshots_before: usize,
    files_after: usize,
    kept: Digest,
    late: Digest,
    after: Digest,
    /// Rows carried over as they were committed meanwhile that `keep` drops: another pass removes them.
    late_dropped: usize,
    /// Another rewrite landed on this one before the rows carried over were read: another pass checks them.
    replaced: bool,
    /// Passes started again from a fresh read because another rewrite landed first.
    restarts: u32,
    /// Commit tries of the swap (1: the first landed; each more one lost to a writer's commit).
    swap_tries: u32,
    /// A tail compaction's base, kept as it was: its data files and rows (0 for a whole rewrite).
    base_files: usize,
    base_rows: u64,
}

/// A tail compaction ([`Store::compact_tail`]): the data files of at least `min_base_bytes` (by manifest) are
/// the base, kept as they are; the rest are merged, if there are at least `min_files` of them.
#[derive(Clone, Copy, Debug)]
struct Tail {
    min_base_bytes: u64,
    min_files: usize,
}

/// How a tail compaction splits a table's current snapshot: the manifests kept as they are, with what their live
/// data files add up to (rows, files, bytes) and their paths, and the paths of the data files merged.
struct Split {
    manifests: Vec<iceberg::spec::ManifestFile>,
    totals: (u64, u64, u64),
    base: HashSet<String>,
    tail: HashSet<String>,
}

/// What [`Store::compact_table`] did: the old table's data files and snapshots, the new table's data files,
/// and the rows read from the old table (`before`), committed to it while the new one was built (`late`),
/// and in the new one (`after`: always `before` plus `late`).
#[derive(Debug)]
pub struct Compacted {
    /// Rows left out (the ledger's compaction drops purged teams').
    pub removed: usize,
    pub files_before: usize,
    pub snapshots_before: usize,
    pub files_after: usize,
    pub before: Digest,
    pub late: Digest,
    pub after: Digest,
    /// Passes started again from a fresh read because another rewrite of the table landed first.
    pub restarts: u32,
    /// Commit tries of the swap: each one past the first lost to a writer's commit and caught up.
    pub swap_tries: u32,
    /// A tail compaction's base ([`Store::compact_tail`]), left as it was and never read: its data files and rows.
    /// The digests count only the rows merged and carried over. 0 for a whole rewrite.
    pub base_files: usize,
    pub base_rows: u64,
}

/// A count of rows and a checksum of their contents that ignores their order and their files: the sum of a
/// hash of each row's values. A row lost, added, duplicated or changed changes it. A null isn't hashed: a scan reads
/// the columns its snapshot was written with, so a column added since reads as null after a rewrite and not at all
/// before it.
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
                    if let Some(v) = cell(col.as_ref(), i)? {
                        h.update(field.name().as_bytes());
                        h.update([1u8]);
                        h.update((v.len() as u64).to_le_bytes());
                        h.update(&v);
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

/// [`Digest::of`] one batch, off the async workers ([`crate::cpu::run`]): a checksum of every cell, seconds of work for
/// a large scope's table, which a rewrite takes twice (as it reads the rows, and again from the files it wrote).
async fn digest_of(b: RecordBatch) -> Result<Digest> {
    crate::cpu::run(move || Digest::of([&b])).await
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

/// Rewrite probe tables are named this, then the second they were made and an id.
const PROBE_PREFIX: &str = "rewrite_probe_";
/// A probe table older than this is one a throttled try left behind, not one under way.
const PROBE_STALE_SECS: i64 = 3600;

/// The rewrite probe's failure at `step`: busy if the catalog refused it for load (tried again later, nothing
/// changed), refused if the catalog can't take that step.
fn busy_or_refused(step: &str, e: anyhow::Error) -> anyhow::Error {
    if crate::is_transient(&e) {
        return e.context(Busy(format!(
            "the catalog is busy (it refused to {step} for load): nothing was changed, try again shortly"
        )));
    }
    refused(format!(
        "this catalog can't {step} ({e:#}): forgetting a person and deleting an org need it, so nothing was \
         changed"
    ))
}

/// Whether `actor` may delete, forget or export in `org`: the operator anywhere; an org's admins in their
/// own org, signed in as a person (never a key: a keys-file key is bound to no org).
fn may_manage(dir: &Directory, actor: &Actor, org: &str, what: &str) -> Result<()> {
    if actor.superuser {
        return Ok(());
    }
    let me = &actor.user;
    // A platform key manages its own tenants' orgs only (forgetting a member it vouched for), nothing else.
    if let Some(p) = &actor.via.platform {
        return match dir
            .orgs
            .get(org)
            .is_some_and(|o| o.platform() == Some(p.as_str()))
        {
            true => Ok(()),
            false => Err(refused(format!(
                "{me} may not {what} in org {org}: it isn't one of its tenants"
            ))),
        };
    }
    if actor.via.key.is_some() {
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
        // Another cell's org: refused, never listed as having nothing (a forget or a purge would find none).
        crate::cell::check_org(org)?;
        let mut out: Vec<String> = self
            .catalog()
            .list_namespaces(None)
            .await?
            .into_iter()
            .map(|n| n.to_url_string())
            .filter(|n| is_of_org(n, org))
            .collect();
        out.sort();
        Ok(out)
    }

    /// Delete a namespace and everything in it for good: each table's files, then the table, then its metadata files;
    /// then the namespace and its search indexes. Missing pieces are skipped, so it can be run again.
    ///
    /// It ends once the catalog has no such namespace: a table made again meanwhile, by a save that began before, goes
    /// too.
    pub async fn purge_namespace(&self, ns: &str) -> Result<usize> {
        self.purge_namespace_of(ns, false).await
    }

    /// [`Store::purge_namespace`]. `live`: of an org that stays, as `clear_org` empties it: what is made in the
    /// namespace once its tables were listed is the org's, and is left.
    async fn purge_namespace_of(&self, ns: &str, live: bool) -> Result<usize> {
        let _losing = crate::Losing::of(ns);
        // Index updates of it stop and stay out until its indexes are gone.
        let mut dropping = Dropping::begin(self, ns, false, dropping::turn_wait()).await?;
        let purged = async {
            let tables = dropping.store().purge_tables(ns, self, live).await?;
            dropping.delete().await?;
            Ok(tables)
        }
        .await;
        match purged {
            Ok(tables) => dropping.finish().await.map(|()| tables),
            Err(e) => {
                dropping.release().await;
                Err(e)
            }
        }
    }

    /// [`Store::purge_namespace`], but for its search indexes.
    /// Under `held`: checked before each step, and a delete under way dropped as it may no longer write.
    ///
    /// A table leaves the catalog only once a listing of its location holds nothing but its metadata files, which hold
    /// no row's values ([`empty_table`]). Any failure before that leaves it listed, so the next run finds it.
    ///
    /// Then the tables are listed again, as a save that began before may have made one again since: until the namespace
    /// is out of the catalog, or, where the org stays (`live`), once.
    async fn purge_tables(&self, ns: &str, held: &Store, live: bool) -> Result<usize> {
        let ident = NamespaceIdent::new(ns.into());
        let mut tables = 0;
        for round in 0..PURGE_ROUNDS {
            if !self.catalog().namespace_exists(&ident).await? {
                return Ok(tables);
            }
            // Another run may have ended this delete meanwhile, and the name been taken again: those are the new one's.
            anyhow::ensure!(
                round == 0 || is_deleted(&Directory::fresh(self).await?, ns),
                "{ns} was made again while it was deleted: what is in it now is left"
            );
            tables += self.purge_listed(ns, held).await?;
            if !self.catalog().list_tables(&ident).await?.is_empty() {
                match live {
                    true => return Ok(tables),
                    false => continue,
                }
            }
            let dropped = while_held(held, self.catalog().drop_namespace(&ident)).await;
            if let Err(e) = dropped
                && self.catalog().namespace_exists(&ident).await?
                && self.catalog().list_tables(&ident).await?.is_empty()
            {
                return Err(e).with_context(|| format!("drop namespace {ns}"));
            }
            if live {
                return Ok(tables);
            }
        }
        anyhow::ensure!(
            !self.catalog().namespace_exists(&ident).await?,
            "{ns} was made again each of the {PURGE_ROUNDS} times it was deleted"
        );
        Ok(tables)
    }

    /// Deletes the tables of `ns` the catalog lists now ([`Store::purge_tables`]): how many.
    async fn purge_listed(&self, ns: &str, held: &Store) -> Result<usize> {
        let mut tables = 0;
        let system = self.system_storage().await?;
        let ledger = &system.ledger;
        let listed = self
            .catalog()
            .list_tables(&NamespaceIdent::new(ns.into()))
            .await?;
        for (n, t) in listed.iter().enumerate() {
            let table = match self.catalog().load_table(t).await {
                Ok(t) => t,
                Err(_) if !self.catalog().table_exists(t).await? => continue,
                Err(e) => {
                    let e = anyhow::Error::from(e);
                    if !crate::retry::is_swept(&e) {
                        return Err(e).with_context(|| format!("load {ns}.{}", t.name()));
                    }
                    self.purge_unloadable(&system, ns, t, held).await?;
                    tables += 1;
                    continue;
                }
            };
            while_held(held, empty_table(&table, ledger))
                .await
                .with_context(|| format!("delete the files of {ns}.{}", t.name()))?;
            let io = table.file_io();
            let loc = table.metadata().location().trim_end_matches('/');
            let at = crate::platform::located(loc, io.config().props());
            let own = files_in(&at, io.config().props()).await?;
            // Never with purge: a catalog's purge reads the manifests, which are gone.
            if let Err(e) = while_held(held, self.catalog().drop_table(t)).await
                && !matches!(self.catalog().table_exists(t).await, Ok(false))
            {
                return Err(e).with_context(|| format!("drop {ns}.{}", t.name()));
            }
            self.forget_cached(ns, t.name());
            // One a rewrite left renamed aside shares its table's location: the last of them takes it.
            let base = |t: &TableIdent| t.name().split(OLD_TAG).next().map(str::to_string);
            if !listed[n + 1..].iter().any(|o| base(o) == base(t)) {
                let named = TableIdent::new(t.namespace().clone(), base(t).unwrap_or_default());
                let rest = self.delete_dropped(io, loc, &at, &own, &named);
                if let Err(e) = while_held(held, rest).await {
                    crate::metrics::PURGED_TABLE_METADATA_LEFT.inc();
                    let org = crate::cell::org_of_namespace(ns).unwrap_or(DEFAULT_ORG);
                    eprintln!(
                        "a purge dropped 1 table of org {org} and didn't delete its last metadata files"
                    );
                    return Err(e).with_context(|| {
                        format!("delete the metadata files of {ns}.{}, dropped", t.name())
                    });
                }
            }
            tables += 1;
        }
        Ok(tables)
    }

    /// Deletes what is left in the location `loc` (`at`, as it is listed) of a table that was dropped: the files `own`
    /// it had just before, and what a write to it has put there since. Never those of a table made again there, as a
    /// catalog may give it the same location: while `named` is in the catalog, only `own`; and a first metadata file
    /// that isn't in `own` is of one being made.
    async fn delete_dropped(
        &self,
        io: &iceberg::io::FileIO,
        loc: &str,
        at: &str,
        own: &[String],
        named: &TableIdent,
    ) -> Result<()> {
        // Listed first: a table writes its rows only once the catalog has it.
        let left = files_in(at, io.config().props()).await?;
        let again = self.catalog().table_exists(named).await?;
        let goes = |p: &&String| {
            let first = is_metadata(p) && p.starts_with("metadata/00000-");
            own.contains(*p) || !again && !first
        };
        let paths: Vec<String> = (left.iter().filter(goes))
            .map(|p| format!("{loc}/{p}"))
            .collect();
        io.delete_stream(futures::stream::iter(paths)).await?;
        Ok(())
    }

    /// Deletes table `t` of `ns`, which the catalog lists and can't load as its metadata file is gone: whatever is in
    /// its folder, then the table, which isn't loaded for it. Only as part of the delete of all of `ns`.
    ///
    /// The folder is the table's fixed place, its name in the namespace's folder ([`namespace_folder`]), and only where
    /// the ledger's own location shows that this catalog puts a table there. Where it isn't known, nothing is deleted
    /// and the table stays: an error that says so.
    async fn purge_unloadable(
        &self,
        system: &crate::SystemStorage,
        ns: &str,
        t: &TableIdent,
        held: &Store,
    ) -> Result<()> {
        let org = crate::cell::org_of_namespace(ns).unwrap_or(DEFAULT_ORG);
        let at = table_folder(&system.ledger, ns, t.name()).with_context(|| {
            format!(
                "{ns}.{} can't be loaded, as its metadata file is gone, and where its other files are isn't known: \
                 nothing of it was deleted",
                t.name()
            )
        })?;
        deletable(&at, &system.ledger)?;
        // One a rewrite left renamed aside has its files where the table of its own name has them, which deletes them.
        let base = t.name().split(OLD_TAG).next().unwrap_or_default();
        let shared = base != t.name()
            && (self.catalog())
                .table_exists(&TableIdent::new(t.namespace().clone(), base.into()))
                .await?;
        let mut files = 0;
        if !shared {
            let io = self.table(SYSTEM_NS, LEDGER).await?.file_io().clone();
            files = files_in(&at, &system.props).await?.len();
            while_held(held, empty_folder(&io, &at, &at, &system.ledger, true))
                .await
                .with_context(|| format!("delete the files of {ns}.{}", t.name()))?;
        }
        if let Err(e) = while_held(held, self.catalog().drop_table(t)).await
            && !matches!(self.catalog().table_exists(t).await, Ok(false))
        {
            return Err(e).with_context(|| format!("drop {ns}.{}", t.name()));
        }
        self.forget_cached(ns, t.name());
        eprintln!(
            "a purge in org {org} dropped 1 table it couldn't load, as its metadata file was gone, and the {files} files \
             in its folder"
        );
        Ok(())
    }

    /// Deletes the files in namespace `ns`'s folder, where this catalog keeps one ([`namespace_folder`]), and lists it
    /// again: an error unless nothing is left. Only for a namespace the catalog, asked before the files are listed and
    /// again just before they are deleted, says it doesn't have, by a caller that keeps anyone from making it meanwhile:
    /// `still` is asked of the directory before the delete too. Where the folder isn't known, or the catalog's credentials don't reach
    /// it, nothing is deleted, and the answer is why.
    pub(crate) async fn clear_folder(
        &self,
        ns: &str,
        still: StillGone<'_>,
    ) -> Result<Option<&'static str>> {
        self.not_in_catalog(ns).await?;
        let system = self.system_storage().await?;
        let unread = |why: &'static str| {
            let org = crate::cell::org_of_namespace(ns).unwrap_or(DEFAULT_ORG);
            eprintln!("a purge in org {org} didn't look in its namespace's folder: {why}");
            Ok(Some(why))
        };
        let Some(folder) = namespace_folder(&system.ledger, ns) else {
            return unread("this catalog's layout isn't known");
        };
        deletable(&folder, &system.ledger)?;
        let left = match files_in(&folder, &system.props).await {
            Ok(files) => files,
            // Credentials lent for a table reach only that table.
            Err(e)
                if !folder.starts_with("file://")
                    && e.downcast_ref::<opendal::Error>()
                        .is_some_and(|e| e.kind() == opendal::ErrorKind::PermissionDenied) =>
            {
                return unread("the catalog's credentials don't reach it");
            }
            Err(e) => return Err(e),
        };
        if left.is_empty() {
            return Ok(None);
        }
        let ledger = self.table(SYSTEM_NS, LEDGER).await?;
        still(&Directory::fresh(self).await?)?;
        self.not_in_catalog(ns).await?;
        ledger
            .file_io()
            .delete_prefix(format!("{folder}/"))
            .await
            .with_context(|| format!("delete what is left in {folder}"))?;
        let left = files_in(&folder, &system.props).await?.len();
        anyhow::ensure!(left == 0, "{folder} still holds {left} files");
        Ok(None)
    }

    async fn not_in_catalog(&self, ns: &str) -> Result<()> {
        let ident = NamespaceIdent::new(ns.into());
        let there = self.catalog().namespace_exists(&ident).await?;
        anyhow::ensure!(!there, "{ns} is in the catalog again");
        Ok(())
    }

    /// Remove every ledger row of `org`'s scopes from the system ledger (after its memory is purged): the
    /// ledger then holds nothing of it either. Returns how many rows went.
    pub async fn forget_ledger(&self, org: &str) -> Result<usize> {
        let _losing = crate::Losing::under(Scope::org(org)?.namespace());
        let own = Scope::org(org)?.namespace();
        let teams = format!("{own}__team_");
        let mut keep = |b: &arrow_array::RecordBatch| -> Result<arrow_array::BooleanArray> {
            Ok(strings(b, "scope")
                .iter()
                .map(|s| Some(*s != own && !s.starts_with(&teams)))
                .collect())
        };
        self.rewrite_table(SYSTEM_NS, crate::LEDGER, &mut keep)
            .await
    }

    /// Remove the marks of `org`'s forgets from the system ledger ([`crate::forgets`]), once the org is deleted.
    async fn forget_marks(&self, org: &str) -> Result<()> {
        let marks = crate::forgets::mark_scope(org);
        self.rewrite_table(SYSTEM_NS, LEDGER, &mut |b| {
            Ok(strings(b, "scope")
                .iter()
                .map(|s| Some(*s != marks))
                .collect())
        })
        .await?;
        Ok(())
    }

    /// Compact the system ledger ([`Store::compact_table`]): every ledger commit appends a data file and a
    /// manifest, and a cold read (each server's first, at boot) reads them all. One commit swaps the files, so
    /// writers and readers never wait: a ledger commit landing meanwhile is carried over (the compaction's
    /// commit is the one retried). None if there is no ledger.
    ///
    /// Rows of a purged team (`purge_team`) recorded before its purge go on the way: none of its memory is left
    /// for them to name, and a team made again under its name starts with none of them.
    pub async fn compact_ledger(&self, progress: Progress<'_>) -> Result<Option<Compacted>> {
        match self.purged_teams_keep().await? {
            None => self.compact_table(SYSTEM_NS, LEDGER, progress).await,
            Some(mut keep) => {
                self.compact_table_keeping(SYSTEM_NS, LEDGER, &mut keep, progress)
                    .await
            }
        }
    }

    /// The ledger rows a compaction keeps of purged teams' (`purge_team`): those of [`Org::ledger_since`] on (a
    /// team made again under the name: from its making). Of one still gone, those recorded after the directory was
    /// read here, so a team made again while the compaction runs keeps its first commits (a write that lagged the
    /// purge past that goes at the next compaction). None when no team was purged.
    ///
    /// [`Org::ledger_since`]: crate::people::directory::Org::ledger_since
    async fn purged_teams_keep(
        &self,
    ) -> Result<Option<impl FnMut(&RecordBatch) -> Result<BooleanArray> + Send + use<>>> {
        let read_at = crate::now_micros();
        let dir = Directory::fresh(self).await?;
        let purged: HashMap<String, i64> = dir
            .orgs
            .iter()
            .flat_map(|(org, o)| {
                o.team_purged.keys().filter_map(move |t| {
                    Scope::team(org, t)
                        .ok()
                        .map(|s| (s.namespace(), o.ledger_since(t).min(read_at)))
                })
            })
            .collect();
        if purged.is_empty() {
            return Ok(None);
        }
        Ok(Some(move |b: &RecordBatch| -> Result<BooleanArray> {
            let at = timestamps(b, "recorded_at");
            Ok(strings(b, "scope")
                .iter()
                .zip(at)
                .map(|(s, at)| {
                    Some(
                        purged
                            .get(s.as_str())
                            .is_none_or(|since| at.is_some_and(|at| at >= *since)),
                    )
                })
                .collect())
        }))
    }

    /// The system ledger's files as its current snapshot lists them ([`Store::table_status`]). None if there is
    /// no ledger.
    pub async fn ledger_status(&self) -> Result<Option<LedgerStatus>> {
        self.table_status(SYSTEM_NS, LEDGER).await
    }

    /// [`Store::sweep_ledger`] for any table of `scope` (a system table for None). Returns how many files were
    /// deleted; 0 if there is no such table.
    pub async fn sweep_table(&self, scope: Option<&Scope>, name: &str) -> Result<usize> {
        let ns = scope.map_or(SYSTEM_NS.to_string(), Scope::namespace);
        let nsi = NamespaceIdent::new(ns.clone());
        let ident = TableIdent::new(nsi.clone(), name.into());
        if !self.catalog().namespace_exists(&nsi).await?
            || !self.catalog().table_exists(&ident).await?
        {
            return Ok(0);
        }
        let n = self.sweep_rewrite(&ident).await?;
        self.forget_cached(&ns, name);
        Ok(n)
    }

    /// A table of `scope`'s (a system table for None) files as its current snapshot lists them
    /// ([`Store::table_status`]). None if there is no such table.
    pub async fn status_in(
        &self,
        scope: Option<&Scope>,
        name: &str,
    ) -> Result<Option<LedgerStatus>> {
        let ns = scope.map_or(SYSTEM_NS.to_string(), Scope::namespace);
        self.table_status(&ns, name).await
    }

    /// The tables of `scope` (the system's for None) by name, in one listing; none if its namespace doesn't exist.
    /// With it, [`Store::status_listed`] and [`Store::trim_listed`] don't ask the catalog whether each exists.
    pub async fn tables_in(&self, scope: Option<&Scope>) -> Result<HashSet<String>> {
        let nsi = NamespaceIdent::new(scope.map_or(SYSTEM_NS.to_string(), Scope::namespace));
        if !self.catalog().namespace_exists(&nsi).await? {
            return Ok(HashSet::new());
        }
        Ok(self
            .catalog()
            .list_tables(&nsi)
            .await?
            .into_iter()
            .map(|t| t.name().to_string())
            .collect())
    }

    /// [`Store::status_in`] of a table [`Store::tables_in`] listed: one load of its metadata and a read of its
    /// manifest list, nothing asked of the catalog besides.
    pub async fn status_listed(&self, scope: Option<&Scope>, name: &str) -> Result<LedgerStatus> {
        let ns = scope.map_or(SYSTEM_NS.to_string(), Scope::namespace);
        let ident = TableIdent::new(NamespaceIdent::new(ns), name.into());
        self.loaded_status(&ident).await
    }

    /// Expire the history of the tables of `scope` (the system's for None) `names` lists, as [`Store::maintain`]
    /// does, past the newest `keep` snapshots, for tables [`Store::tables_in`] listed: one load of each. Returns, per
    /// table, the snapshots before and the table as it is after.
    pub async fn trim_listed(
        &self,
        scope: Option<&Scope>,
        names: &[&str],
        keep: usize,
    ) -> Result<Vec<(usize, iceberg::table::Table)>> {
        let ns = scope.map_or(SYSTEM_NS.to_string(), Scope::namespace);
        let mut out = vec![];
        for name in names {
            let ident = TableIdent::new(NamespaceIdent::new(ns.clone()), (*name).into());
            let table = self.load_fresh(&ident).await?;
            out.push(crate::trim_to(&*self.catalog(), &table, keep).await?);
            self.invalidate(&ns, name);
        }
        Ok(out)
    }

    /// `ns.name`'s files as its current snapshot lists them, from its metadata and manifest list alone (no data
    /// file is read): what a compaction would merge, and whether a rewrite of it was interrupted. None if there
    /// is no such table.
    async fn table_status(&self, ns: &str, name: &str) -> Result<Option<LedgerStatus>> {
        let nsi = NamespaceIdent::new(ns.into());
        let ident = TableIdent::new(nsi.clone(), name.into());
        if !self.catalog().namespace_exists(&nsi).await?
            || !self.catalog().table_exists(&ident).await?
        {
            return Ok(None);
        }
        self.loaded_status(&ident).await.map(Some)
    }

    /// [`Store::table_status`] of a table known to exist.
    async fn loaded_status(&self, ident: &TableIdent) -> Result<LedgerStatus> {
        let table = self.load_fresh(ident).await?;
        let meta = table.metadata();
        let props = meta.properties();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut status = LedgerStatus {
            snapshots: meta.snapshots().count(),
            metadata_logs: meta.metadata_log().len() + 1,
            compacted_at_ms: props
                .get(COMPACTED_AT_PROP)
                .and_then(|v| v.parse().ok())
                // A compaction made before the property was set: its snapshot, while it is kept.
                .or_else(|| {
                    meta.snapshots()
                        .filter(|s| {
                            s.summary()
                                .additional_properties
                                .contains_key(REWRITE_ID_PROP)
                        })
                        .map(|s| s.timestamp_ms())
                        .max()
                }),
            unswept: props.contains_key(SWEEP_PROP),
            pending: props
                .keys()
                .filter(|k| k.starts_with(PENDING_PREFIX) || k.starts_with(ENDED_PREFIX))
                .count(),
            stale_pending: props
                .iter()
                .filter(|(k, v)| {
                    k.starts_with(ENDED_PREFIX)
                        || k.starts_with(PENDING_PREFIX)
                            && v.parse::<i64>()
                                .is_ok_and(|at| now_ms - at > PENDING_STALE_MS)
                })
                .count(),
            ..Default::default()
        };
        let Some(current) = meta.current_snapshot() else {
            return Ok(status);
        };
        let list = crate::manifest_list(&table, current)
            .await?
            .with_context(|| format!("{ident} is encrypted"))?;
        for m in list.entries() {
            status.manifests += 1;
            if m.content == iceberg::spec::ManifestContentType::Data {
                status.data_files += u64::from(m.added_files_count.unwrap_or(0))
                    + u64::from(m.existing_files_count.unwrap_or(0));
                status.rows += m.added_rows_count.unwrap_or(0) + m.existing_rows_count.unwrap_or(0);
            }
        }
        status.bytes = current
            .summary()
            .additional_properties
            .get("total-files-size")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        Ok(status)
    }

    /// Finish a rewrite of the system ledger that stopped after its commit (expire what it replaced, delete the
    /// files only that referenced), and delete the files of passes that never landed and are an hour old
    /// ([`Store::sweep_rewrite`]). Returns how many files were deleted; 0 if there is no ledger.
    pub async fn sweep_ledger(&self) -> Result<usize> {
        let ident = TableIdent::new(NamespaceIdent::new(SYSTEM_NS.into()), LEDGER.into());
        if !self.catalog().table_exists(&ident).await? {
            return Ok(0);
        }
        let n = self.sweep_rewrite(&ident).await?;
        self.forget_cached(SYSTEM_NS, LEDGER);
        Ok(n)
    }

    /// Drop everything this store holds in memory about a table: its rows, the namespace's unindexed facts, and its
    /// visibility states when the table is one they are built from ([`crate::VIS_TABLES`]). Any other table's
    /// rewrite (facts, summaries) leaves them: none of their rows is in a state, and dropping them made the next
    /// read build every state of the namespace again in full.
    pub(crate) fn forget_cached(&self, ns: &str, name: &str) {
        self.invalidate(ns, name);
        self.cache
            .entries
            .lock()
            .unwrap()
            .remove(&format!("{ns}.{name}"));
        self.tail.lock().unwrap().remove(ns);
        if crate::VIS_TABLES.contains(&name) {
            self.vis.lock().unwrap().retain(|(n, _), _| n != ns);
        }
    }

    /// After a tail compaction ([`Store::compact_tail`]), which drops no row: the table is reloaded at the next
    /// read, but its cached rows stay until then, so the reload decodes only the files new to it (the merged one)
    /// and reuses the base it already holds, as every other server's reload does.
    fn forget_merged(&self, ns: &str, name: &str) {
        self.invalidate(ns, name);
        if crate::VIS_TABLES.contains(&name) {
            self.vis.lock().unwrap().retain(|(n, _), _| n != ns);
        }
    }

    /// Rewrite `ns.name` keeping only the rows `keep` marks: the rest are gone from every snapshot and
    /// file. Returns how many rows were removed (0: the table is left as it was).
    ///
    /// In place, with no rename: the rows to keep are written to new data files, and one commit replaces every
    /// data file of the table with them ([`Store::replace_files`]). The commit is a compare-and-set on the
    /// table's snapshot: if a writer committed since the read, it fails, the rows appended meanwhile are read,
    /// filtered and written too, and the commit is tried again, so nothing a writer committed is lost. Readers see
    /// the old table or the new one, never part of either. Then every snapshot the commit replaced is expired and
    /// every file only they referenced (data files, manifests, manifest lists) is deleted
    /// ([`Store::sweep_rewrite`]): the removed rows are gone from storage, not just from the current snapshot.
    pub async fn rewrite_table(
        &self,
        ns: &str,
        name: &str,
        keep: &mut (dyn FnMut(&RecordBatch) -> Result<BooleanArray> + Send),
    ) -> Result<usize> {
        Ok(self
            .rewrite(
                ns,
                name,
                &mut |b, _| keep(b),
                None,
                false,
                None,
                None,
                &quiet,
            )
            .await?
            .map_or(0, |r| r.removed))
    }

    /// Compact only the tail of `scope`'s table `name`: the data files appended since its last compaction, merged
    /// into one, while the base (every manifest whose live data files are each at least `min_base_bytes`) is
    /// carried over as it is, never read or rewritten. During the day a scope's facts gain a small file with each
    /// extraction commit, and a cold read plans them all; a whole rewrite would also make every file, the base
    /// included, new to the search index. The same swap as [`Store::compact_table`]: one compare-and-set commit,
    /// writers' commits landing meanwhile carried over, every row kept, the rows merged counted and checksummed as
    /// read and as written (and the snapshot's merged part read back after the commit), then the replaced snapshots
    /// expired and the files only they referenced deleted. None when there is no such table, or fewer than
    /// `min_files` files outside the base, or the table holds delete files (left to the nightly window).
    pub async fn compact_tail(
        &self,
        scope: &Scope,
        name: &str,
        min_base_bytes: u64,
        min_files: usize,
    ) -> Result<Option<Compacted>> {
        self.compact_tail_in(Some(scope), name, min_base_bytes, min_files)
            .await
    }

    /// [`Store::compact_tail`] of a table of `scope`, or of a system table for None: the ledger gains a file with
    /// every commit, and a full read of it (a server's start, a reload after an org's delete rewrote it) reads
    /// them all. Every row kept: a purged team's ledger rows go with the nightly compaction only.
    pub async fn compact_tail_in(
        &self,
        scope: Option<&Scope>,
        name: &str,
        min_base_bytes: u64,
        min_files: usize,
    ) -> Result<Option<Compacted>> {
        let tail = Tail {
            min_base_bytes,
            min_files: min_files.max(2),
        };
        let r = self
            .rewrite(
                &scope.map_or(SYSTEM_NS.to_string(), Scope::namespace),
                name,
                &mut |b, _| keep_all(b),
                None,
                true,
                Some(tail),
                None,
                &quiet,
            )
            .await?;
        Ok(r.map(|r| Compacted {
            removed: r.removed,
            files_before: r.files_before,
            snapshots_before: r.snapshots_before,
            files_after: r.files_after,
            before: r.kept,
            late: r.late,
            after: r.after,
            restarts: r.restarts,
            swap_tries: r.swap_tries,
            base_files: r.base_files,
            base_rows: r.base_rows,
        }))
    }

    /// Compact `ns.name`: rewrite it ([`Store::rewrite_table`]) keeping every row, into as few data files as the
    /// writer's target size allows (512 MB each), and expire every older snapshot. The rows are counted and
    /// checksummed as read, as committed meanwhile and as written; nothing is committed unless the files written
    /// hold exactly the first two. None if there is no such table.
    async fn compact_table(
        &self,
        ns: &str,
        name: &str,
        progress: Progress<'_>,
    ) -> Result<Option<Compacted>> {
        self.compact_table_keeping(ns, name, &mut keep_all, progress)
            .await
    }

    /// [`Store::compact_table`], leaving out the rows `keep` drops.
    async fn compact_table_keeping(
        &self,
        ns: &str,
        name: &str,
        keep: &mut (dyn FnMut(&RecordBatch) -> Result<BooleanArray> + Send),
        progress: Progress<'_>,
    ) -> Result<Option<Compacted>> {
        let Some(r) = self
            .rewrite(
                ns,
                name,
                &mut |b, _| keep(b),
                None,
                true,
                None,
                None,
                progress,
            )
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(Compacted {
            removed: r.removed,
            files_before: r.files_before,
            snapshots_before: r.snapshots_before,
            files_after: r.files_after,
            before: r.kept,
            late: r.late,
            after: r.after,
            restarts: r.restarts,
            swap_tries: r.swap_tries,
            base_files: r.base_files,
            base_rows: r.base_rows,
        }))
    }

    /// The rows of `ns.name` as the catalog holds them now (`columns` of them; none: all), never this server's cached
    /// ones: loaded and read again when a rewrite takes its files meanwhile.
    pub(crate) async fn rows_now(
        &self,
        ns: &str,
        name: &str,
        columns: Option<&[&str]>,
    ) -> Result<Vec<RecordBatch>> {
        crate::with_reloads(|| async {
            let table = self.table(ns, name).await?;
            match columns {
                Some(_) => crate::scan_rows(&table, columns, None).await,
                None => {
                    let files = read_files(&table, HashMap::new()).await?;
                    Ok(files.values().flat_map(|v| v.iter().cloned()).collect())
                }
            }
        })
        .await
    }

    /// The data files `ns.name` holds now; none where there is no such table.
    async fn files_now(&self, ns: &str, name: &str) -> Result<HashSet<String>> {
        let tasks = self.tasks_now(ns, name).await?;
        Ok(tasks.into_iter().map(|t| t.data_file_path).collect())
    }

    /// [`Store::files_now`], each with its delete files, as an index names them ([`crate::file_key`]).
    pub(crate) async fn file_keys_now(&self, ns: &str, name: &str) -> Result<HashSet<String>> {
        let tasks = self.tasks_now(ns, name).await?;
        Ok(tasks.iter().map(crate::file_key).collect())
    }

    async fn tasks_now(&self, ns: &str, name: &str) -> Result<Vec<iceberg::scan::FileScanTask>> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
        if !self.has_table(&ident).await? {
            return Ok(vec![]);
        }
        crate::with_reloads(|| async {
            let (tasks, _) = crate::plan_full(&self.load_fresh(&ident).await?).await?;
            Ok(tasks)
        })
        .await
    }

    pub(crate) async fn load_fresh(&self, ident: &TableIdent) -> Result<iceberg::table::Table> {
        crate::with_retries(|| async { Ok(self.catalog().load_table(ident).await?) })
            .await
            .with_context(|| format!("load {ident}"))
    }

    /// [`Store::rewrite_table`] (`compact`: also when no row is removed; `tail`: only the tail,
    /// [`Store::compact_tail`]). None when there was nothing to do.
    #[allow(clippy::too_many_arguments)]
    async fn rewrite(
        &self,
        ns: &str,
        name: &str,
        keep: &mut Keep<'_>,
        change: Option<&(Emptying, String)>,
        compact: bool,
        tail: Option<Tail>,
        mut cover: Option<Cover>,
        progress: Progress<'_>,
    ) -> Result<Option<Rewritten>> {
        let nsi = NamespaceIdent::new(ns.into());
        let ident = TableIdent::new(nsi.clone(), name.into());
        if !self.catalog().namespace_exists(&nsi).await? {
            return Ok(None);
        }
        // A rename-based rewrite an older version stopped halfway.
        self.recover_rewrite(ns, name).await?;
        if !self.catalog().table_exists(&ident).await? {
            return Ok(None);
        }
        let started = std::time::Instant::now();
        let step = |what: &str| {
            progress(&format!(
                "[{:>6.1}s] {ns}.{name} {what}",
                started.elapsed().as_secs_f64()
            ))
        };
        let mut out: Option<Rewritten> = None;
        // Rows committed while a pass ran are carried over as they are; if `keep` drops any of them, another pass.
        for pass in 0u32.. {
            // A pass that lost to another rewrite of the table (a forget and a compaction at once) committed
            // nothing: it starts again from a fresh read, which holds what the other one committed.
            let mut restarts = 0u32;
            let r = loop {
                // A rewrite stopped after its commit, before its old files were deleted.
                self.sweep_rewrite(&ident).await?;
                let done = self
                    .rewrite_pass(
                        &ident,
                        keep,
                        change,
                        compact && pass == 0,
                        tail,
                        cover.as_mut(),
                        &step,
                    )
                    .await;
                if let Some(c) = cover.as_mut() {
                    c.let_go().await;
                }
                match done {
                    Err(e) if e.is::<RewrittenMeanwhile>() && restarts + 1 < MEANWHILE_TRIES => {
                        restarts += 1;
                        step(&format!(
                            "read: another rewrite landed first, nothing of this pass was committed; reading \
                             again (try {})",
                            restarts + 1
                        ));
                        tokio::time::sleep(std::time::Duration::from_millis(
                            200 + (uuid::Uuid::new_v4().as_u128() % 800) as u64,
                        ))
                        .await;
                    }
                    r => break r?,
                }
            };
            let Some(mut r) = r else {
                break;
            };
            r.restarts += restarts;
            // Nothing dropped by a tail compaction: the rows cached stay until the reload (`forget_merged`).
            let forget = |s: &Self| match tail {
                Some(_) => s.forget_merged(ns, name),
                None => s.forget_cached(ns, name),
            };
            forget(self);
            // Tests: a run killed right after the commit, before the replaced files are deleted.
            #[cfg(debug_assertions)]
            if crate::settings::test("stop_after_rewrite").is_some_and(|t| t == name) {
                anyhow::bail!(
                    "stopped after committing the rewrite of {ns}.{name} (stop_after_rewrite)"
                );
            }
            step("sweep: expiring the replaced snapshots, deleting the files only they referenced");
            let swept = self.sweep_rewrite(&ident).await?;
            forget(self);
            step(&format!("sweep: deleted {swept} files; done"));
            let again = r.late_dropped > 0 || r.replaced;
            out = Some(match out {
                None => r,
                Some(o) => Rewritten {
                    removed: o.removed + r.removed,
                    restarts: o.restarts + r.restarts,
                    ..o
                },
            });
            if !again {
                break;
            }
            anyhow::ensure!(
                pass < 20,
                "{ns}.{name}: rows to remove kept arriving while it was rewritten (after {pass} passes)"
            );
        }
        Ok(out)
    }

    /// One pass of [`Store::rewrite`]: read every data file of the current snapshot, write the rows `keep` marks
    /// to new data files, read them back, and commit one snapshot that holds them in place of the files read, plus
    /// the manifests writers appended since the read, as they are ([`Store::replace_files`]). A lost race costs
    /// only a reload and another commit, so a busy writer can't keep it from landing. None when nothing is to be
    /// removed (and `compact` is off). The rows carried over are read after the commit: `late_dropped` counts those
    /// `keep` would drop, for another pass.
    ///
    /// The pass names itself on the table first (`memstore.rewrite-pending.<id>`, taken off by the commit that
    /// lands it) and writes its files under `data/rewrite-<id>/`: if it never lands, its files (copies of rows
    /// that were kept, which a later forget may have to remove) are deleted by it, or, if it can't tell whether
    /// its commit landed or it was killed, by a later sweep ([`Store::sweep_rewrite`]).
    ///
    /// With `tail` ([`Store::compact_tail`]), only the data files outside the base are read and replaced: the
    /// base's manifests are carried over as they are, like those appended since the read, but they are neither read
    /// nor counted as carried over, and the check after the commit reads only the snapshot's other files.
    #[allow(clippy::too_many_arguments)]
    async fn rewrite_pass(
        &self,
        ident: &TableIdent,
        keep: &mut Keep<'_>,
        change: Option<&(Emptying, String)>,
        compact: bool,
        tail: Option<Tail>,
        mut cover: Option<&mut Cover>,
        step: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<Option<Rewritten>> {
        use iceberg::spec::{ManifestContentType, ManifestStatus};
        let (change, emptying) = (change.map(|c| &c.0), change.map(|c| c.1.as_str()));
        let table = self.load_fresh(ident).await?;
        let Some(read_at) = table.metadata().current_snapshot().cloned() else {
            return Ok(None);
        };
        let lost = |e| meanwhile(ident, e);
        let Some(list) = crate::manifest_list(&table, &read_at).await.map_err(lost)? else {
            anyhow::bail!("{ident} is encrypted: it can't be rewritten");
        };
        // Every manifest read, the base's too: one of them gone by the swap means another rewrite landed.
        let read: HashSet<String> = list
            .entries()
            .iter()
            .map(|m| m.manifest_path.clone())
            .collect();
        let split = match tail {
            None => None,
            Some(t) => match split_tail(&table, list.entries(), t).await.map_err(lost)? {
                Some(s) => Some(s),
                None => return Ok(None),
            },
        };
        // The files are planned here and read as they are written (`stream_rows`), never held whole.
        let (tasks, planned) = crate::plan_full(&table).await.map_err(lost)?;
        let tasks = match &split {
            None => tasks,
            // The tail's files alone: the base is planned (its files listed), never read.
            Some(s) => {
                if tasks.iter().any(|t| !t.deletes.is_empty()) {
                    return Ok(None);
                }
                let tasks: Vec<_> = tasks
                    .into_iter()
                    .filter(|t| s.tail.contains(&t.data_file_path))
                    .collect();
                anyhow::ensure!(
                    tasks.len() == s.tail.len(),
                    "{ident}: its plan lists {} of the {} files outside its base: nothing was changed",
                    tasks.len(),
                    s.tail.len()
                );
                tasks
            }
        };
        // The files read (a key is a data file's path, then its delete files', `|`-separated).
        let keys: HashSet<String> = tasks.iter().map(crate::file_key).collect();
        let files_before = keys.len();
        let snapshots_before = table.metadata().snapshots().count();
        step(&format!(
            "read: {files_before} data files, {snapshots_before} snapshots{}",
            split.as_ref().map_or(String::new(), |s| format!(
                " (a base of {} files kept as it is)",
                s.base.len()
            ))
        ));
        let read_data: Vec<String> = keys
            .iter()
            .flat_map(|k| k.split('|').map(str::to_string))
            .collect();
        // Rows a delete file took aren't counted in `removed`: such a pass records no kept-since.
        let read_deletes = keys.iter().any(|k| k.contains('|'));
        let read_keys = cover.is_some().then_some(keys);
        if let (Some(c), Some(keys)) = (cover.as_ref(), &read_keys) {
            self.may_cover(ident, keys, c.wait).await?;
        }
        // Which rows of each file `keep` marks, worked out on the first read and reused by any later one.
        let mut masks: Vec<Option<BooleanArray>> = vec![None; tasks.len()];
        // Not a compaction: whether anything goes is found out first, by a read that writes nothing.
        if !compact
            && stream_rows(&table, &tasks, &mut masks, keep, change, None)
                .await
                .map_err(lost)?
                .same()
        {
            return Ok(None);
        }
        let rewrite_id = uuid::Uuid::new_v4().simple().to_string();
        let pending = format!("{PENDING_PREFIX}{rewrite_id}");
        let dir = rewrite_dir(&table, &rewrite_id);
        self.update_props(
            ident,
            &[(
                pending.clone(),
                chrono::Utc::now().timestamp_millis().to_string(),
            )],
            &[],
        )
        .await?;
        let io = table.file_io().clone();
        // Give up on this pass for sure (nothing of it can land): its files and its name go.
        let abandon = async |why: anyhow::Error| -> anyhow::Error {
            let why = lost(why);
            let gone = async {
                io.delete_prefix(format!("{dir}/")).await?;
                self.update_props(ident, &[], std::slice::from_ref(&pending))
                    .await
            };
            match gone.await {
                Ok(()) => why,
                Err(e) => why.context(format!(
                    "(its new files weren't deleted: {e:#}; a later sweep deletes them)"
                )),
            }
        };
        let (written, kept, removed) =
            match write_rows(&table, &tasks, &mut masks, keep, change, &dir).await {
                Ok(w) => w,
                Err(e) => return Err(abandon(e).await),
            };
        drop(masks);
        // Read back: nothing is committed unless the new files hold exactly the rows to keep.
        let back = match digest_files(&table, planned.template.as_ref(), &written).await {
            Ok(d) => d,
            Err(e) => return Err(abandon(e).await),
        };
        if back != kept {
            return Err(abandon(anyhow::anyhow!(
                "the files written for {ident} hold {back}, not the {kept} to keep: nothing was changed"
            ))
            .await);
        }
        step(&format!(
            "write: {} rows in {} files, read back and checked; swapping",
            kept.rows,
            written.len()
        ));
        let props = match self.props_of(ident).await {
            Ok(p) => p,
            Err(e) => return Err(abandon(e).await),
        };
        if !props.contains_key(&pending) {
            // Nothing of it was sent yet, and what it wrote since the sweep's delete no other sweep looks for.
            return Err(abandon(anyhow::anyhow!(
                "{ident}: this rewrite was taken for one that died (not refreshed for an hour) and its files may be \
                 gone: nothing was committed"
            ))
            .await);
        }
        // From here to the commit, the turn: whatever else writes the index, or deletes it, does so before the record
        // is left or after the commit.
        let turned = match (cover.as_mut(), &read_keys) {
            (Some(c), Some(keys)) => match self
                .cover_index(ident, keys, &written, &rewrite_id, c)
                .await
            {
                Ok(store) => store,
                Err(e) => return Err(abandon(e).await),
            },
            _ => None,
        };
        let swap = turned.as_ref().unwrap_or(self);
        let mut now = table;
        // Whether a try's answer was lost (it may land later): then this pass's files are never deleted here.
        let mut unsure = false;
        // Manifests appended since the read, loaded once each (they never change).
        let mut loaded: HashMap<String, iceberg::spec::Manifest> = HashMap::new();
        let mut carried: Vec<iceberg::spec::ManifestFile> = vec![];
        let mut swap_tries = 0u32;
        for attempt in 0u32.. {
            swap_tries = attempt + 1;
            // The table as it is now, and what was appended to it since the read.
            let look = async {
                // Another rewrite committed and isn't swept yet: its sweep first (its mark names what it replaced).
                if now.metadata().properties().contains_key(SWEEP_PROP) {
                    self.sweep_rewrite_but(ident, Some(&rewrite_id)).await?;
                }
                // Refreshed before each try (a pass not refreshed for an hour is taken for one that died), and
                // checked: if a sweep took it for dead, its files may be gone, so nothing is committed.
                // Only while the name is still there: a pass a sweep took for dead never names itself again.
                // An error: fenced (the writer lease lost) or the catalog failing, and nothing of this try was sent.
                let at = chrono::Utc::now().timestamp_millis().to_string();
                let refreshed = self.refresh_pending(ident, &pending, &at).await?;
                now = self.load_fresh(ident).await?;
                // A refresh that landed late puts back the name of a pass a sweep has ended. The sweep names it as
                // ended, deletes its files, then takes that name off: one of the two is seen here.
                let props = now.metadata().properties();
                let named = refreshed && props.get(&pending) == Some(&at);
                let ended = props.contains_key(&format!("{ENDED_PREFIX}{rewrite_id}"));
                let files = written.iter().map(|f| io.exists(f.file_path()));
                if !named || ended || futures::future::try_join_all(files).await?.contains(&false) {
                    anyhow::bail!(
                        "{ident}: this rewrite was taken for one that died (not refreshed for an hour) and its \
                         files may be gone: this try wasn't sent"
                    );
                }
                let current = now
                    .metadata()
                    .current_snapshot()
                    .context("the table lost its snapshots")?;
                let list = crate::manifest_list(&now, current)
                    .await?
                    .context("the table is encrypted")?;
                let paths: HashSet<&String> =
                    list.entries().iter().map(|m| &m.manifest_path).collect();
                carried = list
                    .entries()
                    .iter()
                    .filter(|m| !read.contains(&m.manifest_path))
                    .cloned()
                    .collect();
                // Only appends since the read: every manifest read is still there, and none since deletes a file.
                if !read.iter().all(|m| paths.contains(m))
                    || carried
                        .iter()
                        .any(|m| m.content != ManifestContentType::Data || m.has_deleted_files())
                {
                    return Err(RewrittenMeanwhile(ident.to_string()).into());
                }
                for m in &carried {
                    if !loaded.contains_key(&m.manifest_path) {
                        let manifest = m
                            .load_manifest(now.file_io())
                            .await
                            .with_context(|| format!("read {}", m.manifest_path))?;
                        loaded.insert(m.manifest_path.clone(), manifest);
                    }
                }
                anyhow::Ok(())
            };
            if let Err(e) = look.await {
                // Started again from a fresh read ([`RewrittenMeanwhile`]) only when nothing of this pass can land
                // (its answer was never lost).
                return Err(match unsure {
                    true if e.is::<RewrittenMeanwhile>() => anyhow::anyhow!(
                        "{ident} was rewritten by something else meanwhile, and whether this rewrite's own commit \
                         landed is unknown: its new files were kept for a later sweep"
                    ),
                    true => e.context(
                        "whether an earlier try of this rewrite landed is unknown: its new files were kept",
                    ),
                    false => abandon(e).await,
                });
            }
            let late: Vec<&iceberg::spec::DataFile> = carried
                .iter()
                .flat_map(|m| loaded[&m.manifest_path].entries())
                .filter(|e| e.status() != ManifestStatus::Deleted)
                .map(|e| e.data_file())
                .collect();
            let (base_manifests, base_totals) = split
                .as_ref()
                .map_or((&[][..], (0, 0, 0)), |s| (&s.manifests[..], s.totals));
            // What the new snapshot holds besides the files written: the base's manifests and those appended since
            // the read, as they are.
            let carry: Vec<iceberg::spec::ManifestFile> =
                base_manifests.iter().chain(&carried).cloned().collect();
            let totals = (
                base_totals.0 + late.iter().map(|f| f.record_count()).sum::<u64>(),
                base_totals.1 + late.len() as u64,
                base_totals.2 + late.iter().map(|f| f.file_size_in_bytes()).sum::<u64>(),
            );
            let replaced = (
                read.iter()
                    .filter(|m| !base_manifests.iter().any(|b| &b.manifest_path == *m))
                    .chain(carried.iter().map(|m| &m.manifest_path))
                    .cloned()
                    .collect::<Vec<String>>(),
                read_data
                    .iter()
                    .cloned()
                    .chain(late.iter().map(|f| f.file_path().to_string()))
                    .collect::<Vec<String>>(),
            );
            // A server that lost the writer lease sends nothing; unless an earlier try may still land, this pass's
            // files and name go now rather than with a sweep an hour later.
            let long = cover
                .as_ref()
                .and_then(|c| c.held.as_ref())
                .is_some_and(|(_, since)| since.elapsed() > COVER_HOLD);
            let may = match long && !unsure {
                true => Err(PutOff(format!(
                    "{ident}: its commit took too long to land while it held the index turn"
                ))
                .into()),
                false => swap.check_fence(),
            };
            if let Err(e) = may {
                return Err(match unsure {
                    true => e,
                    false => abandon(e).await,
                });
            }
            let kept_since = (removed == 0 && !read_deletes)
                .then(|| kept_since_at_commit(&now, read_at.sequence_number()));
            let outcome = swap
                .replace_files(
                    &now,
                    &carry,
                    totals,
                    &written,
                    (removed, kept_since),
                    &rewrite_id,
                    attempt,
                    replaced,
                    split.is_none(),
                    emptying,
                )
                .await;
            let fresh = match outcome {
                Ok(Replaced::Landed) => break,
                Ok(Replaced::Refused(fresh)) => fresh,
                Ok(Replaced::Unsure(fresh)) => {
                    unsure = true;
                    fresh
                }
                // Anything else: whether it landed is told by a reload. Not there: it may still land (a request
                // that timed out), so its files stay, for a later sweep.
                Err(e) => match self.load_fresh(ident).await {
                    Ok(t) if has_rewrite(&t, &rewrite_id) => break,
                    _ => {
                        return Err(e.context(
                            "whether the rewrite's commit landed is unknown: its new files were kept for a later \
                             sweep",
                        ));
                    }
                },
            };
            if attempt >= MAX_SWAP_RETRIES {
                let why = anyhow::anyhow!(
                    "{ident} kept changing while it was rewritten: gave up after {attempt} tries, nothing was \
                     changed"
                );
                return Err(match unsure {
                    true => why,
                    false => abandon(why).await,
                });
            }
            if attempt % 10 == 9 {
                step(&format!(
                    "catch-up: writers committed meanwhile; swap try {}",
                    attempt + 2
                ));
            }
            now = fresh;
        }
        if let Some(c) = cover.as_mut() {
            c.let_go().await;
        }
        // The rows carried over, as they are: counted, and checked against `keep`.
        let late: Vec<iceberg::spec::DataFile> = carried
            .iter()
            .flat_map(|m| loaded[&m.manifest_path].entries())
            .filter(|e| e.status() != ManifestStatus::Deleted)
            .map(|e| e.data_file().clone())
            .collect();
        // Read back from the table as committed. None: another rewrite of the table landed since and took this one's
        // snapshot and files, so they can't be read.
        let read_back = async {
            let committed = self.load_fresh(ident).await?;
            let template = match planned.template {
                Some(t) => Some(t),
                None => crate::plan_full(&committed).await?.1.template,
            };
            let late_read = stream_rows(
                &committed,
                &scan_tasks(template.as_ref(), &late)?,
                &mut vec![None; late.len()],
                keep,
                None,
                None,
            )
            .await?;
            let late_digest = late_read.kept.plus(late_read.dropped);
            let late_dropped = late_read.dropped.rows;
            // A compaction reads the snapshot it committed back whole: exactly the rows read plus those carried over.
            let after = kept.plus(late_digest);
            // A tail compaction reads back all of it but the base, which must be there as it was: its manifests, and
            // besides them exactly the files written and those carried over.
            if let Some(s) = &split {
                let ours = committed.metadata().snapshots().find(|snap| {
                    snap.summary().additional_properties.get(REWRITE_ID_PROP) == Some(&rewrite_id)
                });
                let Some(ours) = ours else {
                    return Ok(None);
                };
                let list = crate::manifest_list(&committed, ours)
                    .await?
                    .context("the table is encrypted")?;
                let listed: HashSet<&String> =
                    list.entries().iter().map(|m| &m.manifest_path).collect();
                let mut merged: Vec<iceberg::spec::DataFile> = vec![];
                for m in list.entries() {
                    if s.manifests
                        .iter()
                        .any(|b| b.manifest_path == m.manifest_path)
                    {
                        continue;
                    }
                    let manifest = m
                        .load_manifest(committed.file_io())
                        .await
                        .with_context(|| format!("read {}", m.manifest_path))?;
                    merged.extend(
                        manifest
                            .entries()
                            .iter()
                            .filter(|e| e.status() != ManifestStatus::Deleted)
                            .map(|e| e.data_file().clone()),
                    );
                }
                let paths: HashSet<&str> = merged.iter().map(|f| f.file_path()).collect();
                let expected: HashSet<&str> =
                    written.iter().chain(&late).map(|f| f.file_path()).collect();
                let base_there = s
                    .manifests
                    .iter()
                    .all(|b| listed.contains(&b.manifest_path));
                let part = digest_files(&committed, template.as_ref(), &merged).await?;
                if !base_there || paths != expected || part != after {
                    let why = format!(
                        "the rewritten {ident} holds {part} besides its base (base kept: {base_there}), not the {kept} \
                     read plus the {late_digest} carried over: its replaced snapshots and files were kept, so it can \
                     be rolled back to them"
                    );
                    return Err(self.kept_replaced(ident, &rewrite_id, why).await);
                }
            } else if compact {
                let ours = committed.metadata().snapshots().find(|s| {
                    s.summary().additional_properties.get(REWRITE_ID_PROP) == Some(&rewrite_id)
                });
                let Some(ours) = ours else {
                    return Ok(None);
                };
                // Batch by batch, never the whole table at once.
                let mut batches = committed
                    .scan()
                    .snapshot_id(ours.snapshot_id())
                    .select_all()
                    .build()?
                    .to_arrow()
                    .await?;
                let mut whole = Digest::default();
                while let Some(b) = batches.try_next().await? {
                    whole = whole.plus(digest_of(b).await?);
                }
                drop(batches);
                if whole != after {
                    // Its files stay: the replaced snapshots keep theirs until someone looks.
                    let why = format!(
                        "the rewritten {ident} holds {whole}, not the {kept} read plus the {late_digest} carried over: \
                     its replaced snapshots and files were kept, so it can be rolled back to them"
                    );
                    return Err(self.kept_replaced(ident, &rewrite_id, why).await);
                }
            }
            anyhow::Ok(Some((late_digest, late_dropped)))
        };
        let checked = match read_back.await {
            Err(e)
                if crate::retry::is_swept(&e)
                    && !has_rewrite(&self.load_fresh(ident).await?, &rewrite_id) =>
            {
                None
            }
            r => r?,
        };
        let (late_digest, late_dropped) = checked.unwrap_or_default();
        step(&format!(
            "catch-up: {} rows in {} files committed meanwhile, carried over as they are",
            late_digest.rows,
            late.len()
        ));
        step(&format!(
            "swap: committed {} rows plus {} carried over (swap tries: {})",
            kept.rows, late_digest.rows, swap_tries
        ));
        Ok(Some(Rewritten {
            removed,
            files_before,
            snapshots_before,
            files_after: written.len() + late.len() + split.as_ref().map_or(0, |s| s.base.len()),
            kept,
            late: late_digest,
            after: kept.plus(late_digest),
            late_dropped,
            replaced: checked.is_none(),
            restarts: 0,
            swap_tries,
            base_files: split.as_ref().map_or(0, |s| s.base.len()),
            base_rows: split.as_ref().map_or(0, |s| s.totals.0),
        }))
    }

    /// Before a rewrite of the episodes reads anything: [`PutOff`] when it would be at its commit, going by the index as
    /// it is now, so that a night it can't land costs no read and no write. [`Store::cover_index`] decides.
    async fn may_cover(
        &self,
        ident: &TableIdent,
        read: &HashSet<String>,
        wait: std::time::Duration,
    ) -> Result<()> {
        let ns = ident.namespace().to_url_string();
        let Some(scope) = crate::search::dropping::scope_of(&ns) else {
            return Ok(());
        };
        self.invalidate(&ns, EPISODES);
        let files = self.episode_files(&scope).await?;
        self.to_record(ident, &scope, read, &files).await?;
        // And whether an update is under way now: let go of at once, as the rewrite itself needs no turn.
        if let Some(turn) = self.index_turn(&scope, wait).await? {
            turn.finish().await;
        }
        Ok(())
    }

    /// The scope's index turn, waited for up to `wait`, else [`PutOff`]; none where no lease can be kept.
    async fn index_turn(&self, scope: &Scope, wait: std::time::Duration) -> Result<Option<Turn>> {
        let deadline = chrono::Utc::now() + chrono::Duration::from_std(wait)?;
        match Turn::acquire(self, &format!("index:{scope}"), deadline).await {
            Ok(t) => Ok(Some(t)),
            Err(e) if e.is::<Unavailable>() => Ok(None),
            Err(e) => {
                self.check_fence()?;
                Err(PutOff(format!("the index of {scope} is being written: {e:#}")).into())
            }
        }
    }

    /// What a rewrite of the data files `read` of the episodes (`files`, by key) would leave in its record: the index's
    /// directory, a file of them the index marks (and the version that says so), and their rows it lacks. None where
    /// there is no index to tell; [`PutOff`] when this rewrite can't be told to it.
    async fn to_record(
        &self,
        ident: &TableIdent,
        scope: &Scope,
        read: &HashSet<String>,
        files: &HashMap<String, Arc<Vec<RecordBatch>>>,
    ) -> Result<
        Option<(
            String,
            (String, crate::search::passages::rewritten::At),
            HashSet<crate::search::passages::Row>,
        )>,
    > {
        use crate::search::passages::{self, rewritten};
        if crate::search::dropping::pending(self, &scope.namespace()).await? {
            return Ok(None);
        }
        let dir = passages::read_dir_uri(self, scope).await?;
        let Some((held, at)) = passages::marked(&dir).await? else {
            return Ok(None);
        };
        // Nor while the last one's record is all that finds its rows in the index: a new one would lose them.
        if rewritten::in_force(&dir, files, &held).await? {
            return Err(PutOff(format!(
                "the index of {scope} hasn't caught up with the last rewrite"
            ))
            .into());
        }
        let Some(marked) = read.iter().find(|k| held.contains(*k)).cloned() else {
            return Ok(None);
        };
        let mut unindexed = HashSet::new();
        for k in read.iter().filter(|k| !held.contains(*k)) {
            let Some(batches) = files.get(k) else {
                return Err(
                    PutOff(format!("a file of {ident} the index lacks was not read")).into(),
                );
            };
            unindexed.extend(passages::indexed_rows(batches));
            if unindexed.len() > rewritten::MOST_UNINDEXED {
                return Err(PutOff(format!(
                    "the index of {scope} lacks over {} rows",
                    rewritten::MOST_UNINDEXED
                ))
                .into());
            }
        }
        Ok(Some((dir, (marked, at), unindexed)))
    }

    /// Before the commit of the rewrite `id` of the episodes, from the data files `read` (by key) to `written`: the
    /// record of it for the scope's passage index ([`crate::search::passages::rewritten`]), left under the index turn, which
    /// `cover` then holds. The store to commit with, refused once the turn is lost; none where there is no index to tell.
    async fn cover_index(
        &self,
        ident: &TableIdent,
        read: &HashSet<String>,
        written: &[iceberg::spec::DataFile],
        id: &str,
        cover: &mut Cover,
    ) -> Result<Option<Store>> {
        use crate::search::passages::rewritten;
        let ns = ident.namespace().to_url_string();
        let Some(scope) = crate::search::dropping::scope_of(&ns) else {
            return Ok(None);
        };
        // Read before the turn is taken, so it isn't held for it, and as the table is now.
        self.invalidate(&ns, EPISODES);
        let files = self.episode_files(&scope).await?;
        let Some(turn) = self.index_turn(&scope, cover.wait).await? else {
            return Ok(None);
        };
        let store = turn.store(self);
        cover.held = Some((turn, std::time::Instant::now()));
        let Some((dir, marked, unindexed)) = store.to_record(ident, &scope, read, &files).await?
        else {
            return Ok(None);
        };
        let new = written.iter().map(|f| f.file_path().to_string()).collect();
        let live = files.keys().filter_map(|k| rewritten::id_of(k)).collect();
        rewritten::tidy(&dir, &live).await?;
        let rows = rewritten::rows_in(&dir).await?;
        let record = rewritten::Record::new(new, marked, &unindexed, rows);
        rewritten::save((&store, &scope), &dir, id, &record).await?;
        Ok(Some(store))
    }

    /// How many nights in a row the rewrite of `scope`'s episodes was put off ([`PutOff`]).
    pub async fn nights_put_off(&self, scope: &Scope) -> Result<u32> {
        let ident = TableIdent::new(NamespaceIdent::new(scope.namespace()), EPISODES.into());
        Ok(put_off(&self.props_of(&ident).await?).0)
    }

    /// Record that it was put off in the night `night` (once a night), or with none that it no longer is.
    pub async fn set_put_off(&self, scope: &Scope, night: Option<i64>) -> Result<()> {
        let ident = TableIdent::new(NamespaceIdent::new(scope.namespace()), EPISODES.into());
        let Some(night) = night else {
            return self
                .update_props(&ident, &[], &[PUT_OFF_PROP.to_string()])
                .await;
        };
        let (n, last) = put_off(&self.props_of(&ident).await?);
        if last == Some(night) {
            return Ok(());
        }
        let now = (PUT_OFF_PROP.to_string(), format!("{}/{night}", n + 1));
        self.update_props(&ident, &[now], &[]).await
    }

    /// Commit one snapshot of `table` that holds exactly `files` plus the manifests `carried` (whose data files add
    /// up to `totals`: rows, files, bytes) in place of everything the current one holds, if the table's snapshot is
    /// still `table`'s (a compare-and-set). The same commit takes the pass's pending name off and marks the table
    /// with a sweep file ([`SWEEP_PROP`]) naming every snapshot it replaces, for [`Store::sweep_rewrite`]. The
    /// snapshot names the rewrite ([`REWRITE_ID_PROP`]), the rows it dropped ([`ROWS_REMOVED_PROP`]) and, with
    /// `kept_since`, since when the table lost no row ([`ROWS_KEPT_SINCE_PROP`]). `emptying` names the purge whose rows it
    /// empties, on the table from this commit on ([`Store::emptying_names`]).
    ///
    /// iceberg-rust 0.10 has no overwrite action, and its commit types are private, so this is its fast append run
    /// on a copy of `table` whose current snapshot lists only `carried` (a manifest list written for it): the
    /// snapshot it makes lists `carried` and one new manifest of `files`. The commit's requirement is still the
    /// real snapshot id, which is what makes it a compare-and-set, and its parent and sequence number are the
    /// real ones.
    #[allow(clippy::too_many_arguments)]
    async fn replace_files(
        &self,
        table: &iceberg::table::Table,
        carried: &[iceberg::spec::ManifestFile],
        totals: (u64, u64, u64),
        files: &[iceberg::spec::DataFile],
        (removed, kept_since): (usize, Option<i64>),
        rewrite_id: &str,
        attempt: u32,
        (manifests, data): (Vec<String>, Vec<String>),
        whole: bool,
        emptying: Option<&str>,
    ) -> Result<Replaced> {
        let io = table.file_io();
        let loc = table
            .metadata()
            .location()
            .trim_end_matches('/')
            .to_string();
        // What this commit replaces, in a file of ours (the catalog may prune its old metadata files).
        let sweep = format!("{loc}/metadata/sweep-{rewrite_id}-{attempt}.json");
        let replaced = SweepFile {
            format: match table.metadata().format_version() {
                iceberg::spec::FormatVersion::V1 => 1,
                _ => 2,
            },
            snapshots: table
                .metadata()
                .snapshots()
                .map(|s| s.snapshot_id())
                .collect(),
            lists: table
                .metadata()
                .snapshots()
                .map(|s| s.manifest_list().to_string())
                .collect(),
            manifests,
            data,
        };
        io.new_output(&sweep)?
            .write(serde_json::to_vec(&replaced)?.into())
            .await
            .with_context(|| format!("write {sweep}"))?;
        let list = format!("{loc}/metadata/{}-replace.avro", uuid::Uuid::new_v4());
        let bare = with_manifests(table, &list, carried, totals).await?;
        let commit_uuid = swap_uuid(rewrite_id, attempt)?;
        let tx = Transaction::new(&bare);
        let tx = tx
            .fast_append()
            .with_check_duplicate(false)
            .set_commit_uuid(commit_uuid)
            .add_data_files(files.to_vec())
            .set_snapshot_properties(
                [
                    (REWRITE_ID_PROP.to_string(), rewrite_id.to_string()),
                    (ROWS_REMOVED_PROP.to_string(), removed.to_string()),
                ]
                .into_iter()
                .chain(kept_since.map(|k| (ROWS_KEPT_SINCE_PROP.to_string(), k.to_string())))
                .collect::<HashMap<_, _>>(),
            )
            .apply(tx)?;
        let props = tx
            .update_table_properties()
            .set(SWEEP_PROP.into(), sweep.clone());
        // A tail compaction isn't the table's compaction: a nightly one due by age (the ledger's)
        // still runs.
        let props = match whole {
            true => props.set(
                COMPACTED_AT_PROP.into(),
                chrono::Utc::now().timestamp_millis().to_string(),
            ),
            false => props,
        };
        let props = match emptying {
            Some(name) => props.set(
                name.into(),
                chrono::Utc::now().timestamp_millis().to_string(),
            ),
            None => props,
        };
        let tx = props
            .remove(format!("{PENDING_PREFIX}{rewrite_id}"))
            .apply(tx)?;
        let catalog = self.catalog();
        let pinned = crate::PinnedCatalog::of(&*catalog, bare.clone());
        let result = tx.commit(&pinned).await;
        // Never referenced by any commit (the copy's snapshot isn't sent): it goes whatever happened.
        let _ = io.delete(&list).await;
        let e = match result {
            Ok(_) => return Ok(Replaced::Landed),
            Err(e) => anyhow::Error::from(e),
        };
        let refused = e.chain().any(|c| {
            c.downcast_ref::<iceberg::Error>()
                .is_some_and(|ie| ie.kind() == iceberg::ErrorKind::CatalogCommitConflicts)
        });
        let conflict = crate::is_commit_conflict(&e);
        if !(conflict || crate::is_transient(&e) || crate::commit_state_unknown(&e)) {
            return Err(e).context(format!("replace the files of {}", table.identifier()));
        }
        if !conflict {
            tokio::time::sleep(std::time::Duration::from_millis(
                50 + (uuid::Uuid::new_v4().as_u128() % 100) as u64,
            ))
            .await;
        }
        let now = self.load_fresh(table.identifier()).await?;
        // A commit whose answer was lost: the table has our snapshot.
        if has_rewrite(&now, rewrite_id) {
            return Ok(Replaced::Landed);
        }
        // The commit itself takes the pass's pending name off the table: a refused one may have landed (a request sent
        // twice on its way is refused the second time) unless the name is still there.
        let pending = format!("{PENDING_PREFIX}{rewrite_id}");
        if !refused || !now.metadata().properties().contains_key(&pending) {
            return Ok(Replaced::Unsure(now));
        }
        // Refused for sure (no retry inside the transaction: the copy turns them off): what this try wrote goes,
        // its manifest too (its column bounds hold the rows' values).
        let _ = io.delete(&sweep).await;
        let _ = io.delete(swap_manifest(&loc, commit_uuid)).await;
        Ok(Replaced::Refused(now))
    }

    async fn props_of(&self, ident: &TableIdent) -> Result<HashMap<String, String>> {
        Ok(self
            .load_fresh(ident)
            .await?
            .metadata()
            .properties()
            .clone())
    }

    /// Set and remove properties of `ident` (a commit with no requirement on the snapshot), retried on conflicts.
    async fn update_props(
        &self,
        ident: &TableIdent,
        set: &[(String, String)],
        remove: &[String],
    ) -> Result<()> {
        for attempt in 0u32.. {
            // A fenced store (a server's background work) commits nothing once it lost the writer lease.
            self.check_fence()?;
            let table = self.load_fresh(ident).await?;
            let props = table.metadata().properties();
            let set: Vec<&(String, String)> = set
                .iter()
                .filter(|(k, v)| props.get(k) != Some(v))
                .collect();
            let remove: Vec<String> = remove
                .iter()
                .filter(|k| props.contains_key(*k))
                .cloned()
                .collect();
            if set.is_empty() && remove.is_empty() {
                break;
            }
            let tx = Transaction::new(&table);
            let mut action = tx.update_table_properties();
            for (k, v) in set {
                action = action.set(k.clone(), v.clone());
            }
            for k in remove {
                action = action.remove(k);
            }
            match action.apply(tx)?.commit(&*self.catalog()).await {
                Ok(_) => break,
                Err(e)
                    if attempt < 50
                        && (e.kind() == iceberg::ErrorKind::CatalogCommitConflicts
                            || e.retryable()
                            // Refused for the table's update rate: the next try waits the window out
                            // (`loads::pace_update`), so a few of them span a minute.
                            || (attempt < 6 && crate::loads::commit_throttled(&e))) => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("update the properties of {ident}"));
                }
            }
        }
        Ok(())
    }

    /// Change the mark `key` of `ident` to what `to` makes of it as it is (None: not there), on the very state of the
    /// table that was read. Properties alone carry no requirement: such a commit sent late takes off or puts back a mark
    /// another server has changed since. So a snapshot is made with nothing new in it, in the same commit, and that is
    /// accepted only on the snapshot read ([`Store::end_passes`]). A try whose answer was lost is read for: the mark as
    /// wanted, it is done; else it is tried on the table as it is now, and once one lands no earlier one can.
    async fn change_mark(
        &self,
        ident: &TableIdent,
        key: &str,
        to: impl Fn(Option<&str>) -> Option<String>,
    ) -> Result<()> {
        for attempt in 0u32.. {
            self.check_fence()?;
            let table = self.load_fresh(ident).await?;
            let is = table.metadata().properties().get(key).map(String::as_str);
            let wanted = to(is);
            if wanted.as_deref() == is {
                return Ok(());
            }
            let tx = Transaction::new(&table);
            let tx = tx
                .fast_append()
                .with_check_duplicate(false)
                .set_snapshot_properties(HashMap::from([(MARK_PROP.to_string(), key.to_string())]))
                .apply(tx)?;
            let action = tx.update_table_properties();
            let action = match wanted {
                Some(v) => action.set(key.into(), v),
                None => action.remove(key.into()),
            };
            let catalog = self.catalog();
            let pinned = crate::PinnedCatalog::of(&*catalog, table.clone());
            let e = match action.apply(tx)?.commit(&pinned).await {
                Ok(_) => return Ok(()),
                Err(e) => anyhow::Error::from(e),
            };
            let again = crate::is_commit_conflict(&e)
                || crate::is_transient(&e)
                || crate::commit_state_unknown(&e);
            if attempt >= 50 || !again {
                return Err(e).with_context(|| format!("change {key} of {ident}"));
            }
            tokio::time::sleep(std::time::Duration::from_millis(
                50 + (uuid::Uuid::new_v4().as_u128() % 100) as u64,
            ))
            .await;
        }
        unreachable!()
    }

    /// Take the sweep mark off `ident` where it names the sweep file `ours` says: a later rewrite's stays. Answers
    /// whether it is off. On a catalog that takes no snapshot with nothing new in it it goes as a property alone. Where
    /// that can't be found out now ([`Store::ends_rewrites`]) it stays for the next sweep, unless it `must` go: what it
    /// says to delete is to be kept.
    async fn swept(
        &self,
        ident: &TableIdent,
        ours: impl Fn(&str) -> bool,
        must: bool,
    ) -> Result<bool> {
        // The check's own table, which no other server writes to: the answer is what it is there to find.
        let ends = match ident.name().starts_with(PROBE_PREFIX) {
            true => Some(false),
            false => self.ends_rewrites().await,
        };
        match ends {
            Some(true) => {
                let kept = |is: Option<&str>| is.filter(|is| !ours(is)).map(str::to_string);
                self.change_mark(ident, SWEEP_PROP, kept).await?;
            }
            None if !must => {
                eprintln!("memstore: the sweep mark of {ident} was left for the next sweep");
                return Ok(false);
            }
            _ => {
                let props = self.props_of(ident).await?;
                if props.get(SWEEP_PROP).is_some_and(|s| ours(s)) {
                    // Given up on, it could land later and take off the mark a rewrite since has set.
                    let mark = [SWEEP_PROP.to_string()];
                    crate::loads::until_answered(self.update_props(ident, &[], &mark)).await?;
                }
            }
        }
        Ok(true)
    }

    /// `why` the rewrite `id` of `ident` doesn't hold what it should, as an error: what it replaced is kept, its sweep
    /// mark taken off so no sweep deletes that. Said in the log first, and again if the mark couldn't be.
    async fn kept_replaced(&self, ident: &TableIdent, id: &str, why: String) -> anyhow::Error {
        eprintln!("ALERT memstore: {why}");
        match self.swept(ident, |s| s.contains(id), true).await {
            Ok(_) => KeptReplaced(why).into(),
            Err(e) => {
                let left = format!(
                    "{why}. BUT the mark {SWEEP_PROP} of {ident} is still there, and the next sweep deletes what was \
                     replaced: remove it first ({e:#})"
                );
                eprintln!("ALERT memstore: {left}");
                KeptReplaced(left).into()
            }
        }
    }

    /// Set a pass's pending name `key` to `at`, only if the table still holds it: false (nothing set) once a sweep
    /// took the pass for dead.
    async fn refresh_pending(&self, ident: &TableIdent, key: &str, at: &str) -> Result<bool> {
        for attempt in 0u32.. {
            self.check_fence()?;
            let table = self.load_fresh(ident).await?;
            if !table.metadata().properties().contains_key(key) {
                return Ok(false);
            }
            let tx = Transaction::new(&table);
            match tx
                .update_table_properties()
                .set(key.into(), at.into())
                .apply(tx)?
                .commit(&*self.catalog())
                .await
            {
                Ok(_) => return Ok(true),
                Err(e)
                    if attempt < 50
                        && (e.kind() == iceberg::ErrorKind::CatalogCommitConflicts
                            || e.retryable()
                            // Refused for the table's update rate: the next try waits the window out
                            // (`loads::pace_update`), so a few of them span a minute.
                            || (attempt < 6 && crate::loads::commit_throttled(&e))) => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("refresh the rewrite pass on {ident}"));
                }
            }
        }
        unreachable!()
    }

    /// End the passes `names` gives (each a pending name and the time it holds): each name that still holds that time
    /// becomes an ended one ([`ENDED_PREFIX`]), and, in the same commit, a snapshot is made with nothing new in it. A
    /// pass's commit is accepted only on the snapshot it was made on, so from then on none of theirs can land, however
    /// late it is sent: a property alone would leave the snapshot as it was. An error unless they are known to be ended.
    async fn end_passes(&self, ident: &TableIdent, names: &[(String, String)]) -> Result<()> {
        let r = self.end_passes_once(ident, names).await;
        let (outcome, said) = match &r {
            Ok(0) => return Ok(()),
            Ok(n) => ("ended", format!("{n} ended, by a snapshot of their own")),
            Err(_) => (
                "failed",
                format!("{} not ended, their files kept", names.len()),
            ),
        };
        crate::metrics::REWRITES_ENDED
            .with_label_values(&[outcome])
            .inc();
        eprintln!("memstore: stopped rewrites of {}: {said}", ident.name());
        r.map(|_| ())
    }

    /// How many it ended, a try whose answer was lost included.
    async fn end_passes_once(
        &self,
        ident: &TableIdent,
        names: &[(String, String)],
    ) -> Result<usize> {
        let ended = |k: &str| format!("{ENDED_PREFIX}{}", &k[PENDING_PREFIX.len()..]);
        for attempt in 0u32.. {
            self.check_fence()?;
            let table = self.load_fresh(ident).await?;
            let props = table.metadata().properties();
            let stale: Vec<&String> = names
                .iter()
                .filter(|(k, v)| props.get(k) == Some(v))
                .map(|(k, _)| k)
                .collect();
            if stale.is_empty() {
                let there = |(k, _): &&(String, String)| props.contains_key(&ended(k));
                return Ok(match attempt {
                    0 => 0,
                    _ => names.iter().filter(there).count(),
                });
            }
            let n = stale.len();
            let tx = Transaction::new(&table);
            let tx = tx
                .fast_append()
                .with_check_duplicate(false)
                .set_snapshot_properties(HashMap::from([(ENDED_PROP.to_string(), n.to_string())]))
                .apply(tx)?;
            let at = chrono::Utc::now().timestamp_millis().to_string();
            let mut action = tx.update_table_properties();
            for k in stale {
                action = action.set(ended(k), at.clone()).remove(k.clone());
            }
            let catalog = self.catalog();
            let pinned = crate::PinnedCatalog::of(&*catalog, table.clone());
            match action.apply(tx)?.commit(&pinned).await {
                Ok(_) => return Ok(n),
                Err(e) => {
                    let e = anyhow::Error::from(e);
                    let again = crate::is_commit_conflict(&e)
                        || crate::is_transient(&e)
                        || crate::commit_state_unknown(&e);
                    if attempt >= 50 || !again {
                        return Err(e).with_context(|| {
                            format!("end {n} stopped rewrites of {ident}: their files were kept")
                        });
                    }
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(
                50 + (uuid::Uuid::new_v4().as_u128() % 100) as u64,
            ))
            .await;
        }
        unreachable!()
    }

    /// Finish every rewrite of a table of `ns` that stopped after its commit, and delete the files of passes that
    /// never landed ([`Store::sweep_rewrite`]): run before anything else of a forget or a purge, which may find
    /// nothing left to remove in that table and so never rewrite it again.
    pub(crate) async fn sweep_rewrites(&self, ns: &str) -> Result<usize> {
        let nsi = NamespaceIdent::new(ns.into());
        let mut n = 0;
        if !self.catalog().namespace_exists(&nsi).await? {
            return Ok(n);
        }
        for t in self.catalog().list_tables(&nsi).await? {
            let marked = match self.catalog().load_table(&t).await {
                Ok(table) => table.metadata().properties().keys().any(|k| {
                    k == SWEEP_PROP || k.starts_with(PENDING_PREFIX) || k.starts_with(ENDED_PREFIX)
                }),
                Err(_) if !self.catalog().table_exists(&t).await? => false,
                Err(e) => return Err(e).with_context(|| format!("load {t}")),
            };
            if marked {
                n += self.sweep_rewrite(&t).await?;
                self.forget_cached(ns, t.name());
            }
        }
        Ok(n)
    }

    /// When the nightly maintenance window last finished with `scope` (ms since the epoch), as the scope's
    /// episodes table records it ([`MAINTAINED_AT_PROP`]), so the window takes the least recently maintained
    /// scopes first across restarts. None if never, or if the scope has no episodes table.
    pub async fn maintained_at(&self, scope: &Scope) -> Result<Option<i64>> {
        let nsi = NamespaceIdent::new(scope.namespace());
        let ident = TableIdent::new(nsi.clone(), EPISODES.into());
        if !self.catalog().namespace_exists(&nsi).await?
            || !self.catalog().table_exists(&ident).await?
        {
            return Ok(None);
        }
        Ok(self
            .load_fresh(&ident)
            .await?
            .metadata()
            .properties()
            .get(MAINTAINED_AT_PROP)
            .and_then(|v| v.parse().ok()))
    }

    /// Record that the nightly maintenance window finished with `scope` at `at_ms` ([`Store::maintained_at`]): a
    /// property of its episodes table, no rows. Nothing if it has none.
    pub async fn set_maintained_at(&self, scope: &Scope, at_ms: i64) -> Result<()> {
        let nsi = NamespaceIdent::new(scope.namespace());
        let ident = TableIdent::new(nsi.clone(), EPISODES.into());
        if !self.catalog().namespace_exists(&nsi).await?
            || !self.catalog().table_exists(&ident).await?
        {
            return Ok(());
        }
        self.update_props(
            &ident,
            &[(MAINTAINED_AT_PROP.to_string(), at_ms.to_string())],
            &[],
        )
        .await
    }

    /// Finish a rewrite of `ident` that has committed ([`SWEEP_PROP`] names its sweep file, which lists the
    /// snapshots it replaced): expire them, delete every file they referenced that no snapshot left references (data
    /// files first, then manifests, then manifest lists, so a run stopped halfway is finished by the next one), then
    /// clear the mark. And delete the files of every pass that never landed, named on the table for longer than
    /// [`PENDING_STALE_MS`] (a pass still running is younger). Returns how many files were deleted.
    pub(crate) async fn sweep_rewrite(&self, ident: &TableIdent) -> Result<usize> {
        self.sweep_rewrite_but(ident, None).await
    }

    /// [`Store::sweep_rewrite`], leaving the pass `own` (the caller's, still running) alone.
    ///
    /// Two may sweep one rewrite at once (the process that made it, and a server's maintenance that found its mark), and
    /// another rewrite may land meanwhile: a file gone under this one means the table is loaded and looked at again.
    async fn sweep_rewrite_but(&self, ident: &TableIdent, own: Option<&str>) -> Result<usize> {
        crate::with_reloads(|| self.sweep_rewrite_once(ident, own)).await
    }

    async fn sweep_rewrite_once(&self, ident: &TableIdent, own: Option<&str>) -> Result<usize> {
        let table = self.load_fresh(ident).await?;
        let io = table.file_io().clone();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let stale: Vec<(String, String)> = table
            .metadata()
            .properties()
            .iter()
            .filter(|(k, v)| {
                // A value that doesn't parse is never taken for stale: only a pass's files are at stake.
                k.starts_with(PENDING_PREFIX)
                    && Some(&k[PENDING_PREFIX.len()..]) != own
                    && v.parse::<i64>()
                        .is_ok_and(|at| now_ms - at > PENDING_STALE_MS)
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        // Ended first, so none of them can commit any more ([`Store::end_passes`]). Only a name still as stale as it was
        // read goes: a pass that refreshed it meanwhile is left alone.
        let mut table = table;
        if !stale.is_empty() {
            self.end_passes(ident, &stale).await?;
            table = self.load_fresh(ident).await?;
        }
        // Then the files of every ended pass, whichever sweep ended it, but of one the table names after all; and only
        // then the ended names, so whatever stops this leaves them for the next sweep. Two may do this at once.
        let ended: Vec<String> = table
            .metadata()
            .properties()
            .keys()
            .filter(|k| k.starts_with(ENDED_PREFIX))
            .cloned()
            .collect();
        if !ended.is_empty() {
            let lists = table
                .metadata()
                .snapshots()
                .map(|s| s.manifest_list().to_string())
                .collect();
            let live = referenced(&io, lists, table.metadata().format_version(), false).await?;
            let mark = table.metadata().properties().get(SWEEP_PROP);
            let loc = table.metadata().location().trim_end_matches('/');
            for k in &ended {
                let id = &k[ENDED_PREFIX.len()..];
                let dir = format!("{}/", rewrite_dir(&table, id));
                // What its tries wrote beside the table's own metadata: a pass that stopped as it committed.
                let (mut manifests, mut sweeps) = (vec![], vec![]);
                for attempt in 0..=MAX_SWAP_RETRIES {
                    manifests.push(swap_manifest(loc, swap_uuid(id, attempt)?));
                    sweeps.push(format!("{loc}/metadata/sweep-{id}-{attempt}.json"));
                }
                if live.data.iter().any(|f| f.starts_with(&dir))
                    || manifests.iter().any(|m| live.manifests.contains(m))
                    || mark.is_some_and(|m| sweeps.contains(m))
                {
                    continue;
                }
                // Tried twice: on a local disk, a folder another sweep takes meanwhile is an error the first time.
                if io.delete_prefix(&dir).await.is_err() {
                    io.delete_prefix(&dir).await.with_context(|| {
                        format!("delete the files of the rewrite {id} of {ident}")
                    })?;
                }
                delete_files(&io, manifests.iter().chain(&sweeps).map(String::as_str))
                    .await
                    .with_context(|| {
                        format!("delete the manifests of the rewrite {id} of {ident}")
                    })?;
            }
            self.update_props(ident, &[], &ended).await?;
        }
        let Some(sweep) = table.metadata().properties().get(SWEEP_PROP).cloned() else {
            return Ok(0);
        };
        let bytes = io
            .new_input(&sweep)?
            .read()
            .await
            .with_context(|| format!("read {sweep}, what a rewrite of {ident} replaced"))?;
        let old: SweepFile = match serde_json::from_slice(&bytes) {
            Ok(f) => f,
            // A mark of the first version of this: the table metadata the rewrite replaced.
            Err(_) => {
                let m = iceberg::spec::TableMetadata::read_from(&io, &sweep)
                    .await
                    .with_context(|| format!("read {sweep}, what a rewrite of {ident} replaced"))?;
                SweepFile {
                    format: match m.format_version() {
                        iceberg::spec::FormatVersion::V1 => 1,
                        _ => 2,
                    },
                    snapshots: m.snapshots().map(|s| s.snapshot_id()).collect(),
                    lists: m
                        .snapshots()
                        .map(|s| s.manifest_list().to_string())
                        .collect(),
                    manifests: vec![],
                    data: vec![],
                }
            }
        };
        let replaced: HashSet<i64> = old.snapshots.iter().copied().collect();
        for attempt in 0u32.. {
            let table = self.load_fresh(ident).await?;
            let ids: Vec<i64> = table
                .metadata()
                .snapshots()
                .map(|s| s.snapshot_id())
                .filter(|id| replaced.contains(id))
                .collect();
            if ids.is_empty() {
                break;
            }
            let asked = ids.len();
            self.check_fence()?;
            let tx = Transaction::new(&table);
            let result = tx
                .expire_snapshots()
                .expire_snapshot_ids(ids)
                .expire_older_than_ms(0)
                .apply(tx)?
                .commit(&*self.catalog())
                .await;
            match result {
                Ok(_) => break,
                Err(e)
                    if attempt < 50
                        && (e.kind() == iceberg::ErrorKind::CatalogCommitConflicts
                            || e.retryable()
                            // Refused for the table's update rate: the next try waits the window out
                            // (`loads::pace_update`), so a few of them span a minute.
                            || (attempt < 6 && crate::loads::commit_throttled(&e))) => {}
                Err(e) => {
                    // Another sweep of the same rewrite may have taken them since this one read the table, which a
                    // catalog can refuse as a bad request: fewer left means the next look finishes it, or asks for
                    // what is left.
                    let left = self.load_fresh(ident).await.map_or(asked, |t| {
                        let left = t.metadata().snapshots();
                        left.filter(|s| replaced.contains(&s.snapshot_id())).count()
                    });
                    if left >= asked {
                        return Err(e)
                            .with_context(|| format!("expire the replaced snapshots of {ident}"));
                    }
                }
            }
        }
        let table = self.load_fresh(ident).await?;
        let live_lists: Vec<String> = table
            .metadata()
            .snapshots()
            .map(|s| s.manifest_list().to_string())
            .collect();
        let live = referenced(&io, live_lists, table.metadata().format_version(), false).await?;
        let old_fv = match old.format {
            1 => iceberg::spec::FormatVersion::V1,
            _ => iceberg::spec::FormatVersion::V2,
        };
        let mut gone = referenced(&io, old.lists, old_fv, true).await?;
        gone.manifests.extend(old.manifests);
        gone.data.extend(old.data);
        // What it wrote must be there before what it replaced goes: a file missing is an error, and all it replaced
        // stays, to roll back to.
        if let Some((id, _)) = sweep
            .rsplit('/')
            .next()
            .and_then(|f| f.strip_prefix("sweep-")?.rsplit_once('-'))
        {
            let dir = format!("{}/", rewrite_dir(&table, id));
            for f in live.data.iter().filter(|f| f.starts_with(&dir)) {
                io.new_input(f)?.metadata().await.with_context(|| {
                    format!(
                        "{f}, which a rewrite of {ident} wrote: the files it replaced were kept"
                    )
                })?;
            }
        }
        let mut n = 0;
        for (was, is) in [
            (&gone.data, &live.data),
            (&gone.manifests, &live.manifests),
            (&gone.lists, &live.lists),
        ] {
            let paths: Vec<String> = was.difference(is).cloned().collect();
            n += paths.len();
            delete_files(&io, paths.iter().map(String::as_str)).await?;
        }
        if self.swept(ident, |s| s == sweep, false).await? {
            let _ = io.delete(&sweep).await;
        }
        Ok(n)
    }

    /// Finish what a rename-based rewrite of `ns.name` (made by an older version) that stopped halfway left: a
    /// complete new table (marked as the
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

    /// Whether this catalog can rewrite a table ([`Store::rewrite_table`]) and drop one with purge, tried on a
    /// throwaway table in `memory_system` before forgetting someone or deleting an org changes anything: write two
    /// rows, rewrite the table keeping one (one commit replacing its data file, the old snapshot expired, the old
    /// file deleted), read it back, and drop it with purge. Refused, naming the step the catalog didn't take, if it
    /// can't: otherwise a forget or a delete would stop halfway, after the directory change.
    ///
    /// A catalog that refuses a step for load (BigLake's 429 RESOURCE_EXHAUSTED, a 503) says nothing about what
    /// it can do: that is [`Busy`], tried again later, never refused as a catalog that can't.
    ///
    /// Answers whether it can also end a rewrite that stopped ([`Store::end_passes`]): it takes a snapshot with nothing
    /// new in it, and refuses a commit made on the snapshot before. False (logged and counted, nothing refused) if it
    /// can't or that isn't known: a sweep that has to end one then fails by itself, and deletes nothing.
    pub async fn check_rewrites(&self) -> Result<bool> {
        let nsi = NamespaceIdent::new(SYSTEM_NS.into());
        let id = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let secs = chrono::Utc::now().timestamp();
        let ident = TableIdent::new(nsi.clone(), format!("{PROBE_PREFIX}{secs}_{id}"));
        // A cheap read first: a throttled catalog is answered busy before the probe creates anything its
        // cleanup (throttled too) couldn't drop. It also lists probes left by tries the catalog throttled
        // mid-way, swept once they are older than any probe still under way.
        let tables = match self.catalog().list_tables(&nsi).await {
            Ok(t) => t,
            Err(e) => return Err(busy_or_refused("list tables", e.into())),
        };
        for stale in tables.iter().filter(|t| {
            t.name()
                .strip_prefix(PROBE_PREFIX)
                .and_then(|r| r.split_once('_'))
                .and_then(|(s, _)| s.parse::<i64>().ok())
                .is_some_and(|at| secs - at > PROBE_STALE_SECS)
        }) {
            // Best effort, and stopped at the first that won't go: a throttled catalog isn't asked again for
            // each; the next check sweeps the rest.
            if self.catalog().purge_table(stale).await.is_err()
                && self.catalog().drop_table(stale).await.is_err()
            {
                break;
            }
        }
        let result = self.probe_rewrite(&ident).await;
        // Whatever the probe left goes (best effort: a catalog that can't purge gets a plain drop).
        if let Ok(table) = self.catalog().load_table(&ident).await {
            let loc = table
                .metadata()
                .location()
                .trim_end_matches('/')
                .to_string();
            if self.catalog().purge_table(&ident).await.is_err() {
                let _ = self.catalog().drop_table(&ident).await;
            }
            let _ = table.file_io().delete_prefix(&loc).await;
        }
        self.dir.ends_rewrites.lock().unwrap().0 = result.as_ref().ok().copied().flatten();
        result
            .map(|ends| ends == Some(true))
            .map_err(|(step, e)| busy_or_refused(step, e))
    }

    /// Whether this server's last [`Store::check_rewrites`] found that the catalog can end a rewrite.
    fn can_end_rewrites(&self) -> bool {
        self.dir.ends_rewrites.lock().unwrap().0 == Some(true)
    }

    /// Whether the catalog can end a rewrite, checked now where this server's last check didn't tell, or none was made
    /// since it started. None: it can't be told now, and isn't asked again for [`ENDS_ASK_AGAIN`]: the check tries for
    /// over a minute, for each table of a window. Boxed: the check rewrites a table itself.
    fn ends_rewrites(&self) -> futures::future::BoxFuture<'_, Option<bool>> {
        Box::pin(async move {
            let (known, asked) = *self.dir.ends_rewrites.lock().unwrap();
            if known.is_some() || asked.is_some_and(|at| at.elapsed() < ENDS_ASK_AGAIN) {
                return known;
            }
            if let Err(e) = self.check_rewrites().await {
                eprintln!("memstore: whether this catalog can end a rewrite wasn't told: {e:#}");
            }
            let mut ends = self.dir.ends_rewrites.lock().unwrap();
            ends.1 = Some(std::time::Instant::now());
            ends.0
        })
    }

    async fn probe_rewrite(
        &self,
        ident: &TableIdent,
    ) -> std::result::Result<Option<bool>, (&'static str, anyhow::Error)> {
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
        let column: arrow_array::ArrayRef =
            Arc::new(arrow_array::StringArray::from(vec!["gone", "kept"]));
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
        let before: Vec<String> = read_files(&table, HashMap::new())
            .await
            .map_err(at("read a table"))?
            .into_keys()
            .collect();
        let removed = self
            .rewrite_table(SYSTEM_NS, ident.name(), &mut |b| {
                Ok(strings(b, "x").iter().map(|x| Some(x != "gone")).collect())
            })
            .await
            .map_err(at("rewrite a table in place"))?;
        let table = self
            .catalog()
            .load_table(ident)
            .await
            .map_err(at("rewrite a table in place"))?;
        let rows: Vec<String> = read_files(&table, HashMap::new())
            .await
            .map_err(at("read a rewritten table"))?
            .values()
            .flat_map(|v| v.iter())
            .flat_map(|b| strings(b, "x"))
            .collect();
        if removed != 1 || rows != ["kept"] || table.metadata().snapshots().count() != 1 {
            return Err((
                "rewrite a table in place",
                anyhow::anyhow!(
                    "removed {removed} rows, left {rows:?} in {} snapshots",
                    table.metadata().snapshots().count()
                ),
            ));
        }
        for f in &before {
            if table
                .file_io()
                .exists(f)
                .await
                .map_err(at("delete a rewritten table's old files"))?
            {
                return Err((
                    "delete a rewritten table's old files",
                    anyhow::anyhow!("{f} is still there"),
                ));
            }
        }
        let ends = self.probe_ending(&table).await;
        let outcome = match &ends {
            Ok(()) => "ok",
            Err(e) if crate::is_transient(e) => "unknown",
            Err(_) => "failed",
        };
        crate::metrics::ENDING_CHECKS
            .with_label_values(&[outcome])
            .inc();
        if let Err(e) = &ends {
            eprintln!(
                "memstore: whether this catalog can end a stopped rewrite: {outcome} ({e:#})"
            );
        }
        self.catalog()
            .purge_table(ident)
            .await
            .map_err(at("drop a table with purge"))?;
        Ok(match &ends {
            Err(e) if crate::is_transient(e) => None,
            e => Some(e.is_ok()),
        })
    }

    /// Commits nothing new on `table`, the probe's as rewritten, reads it back, and commits the same again on the
    /// snapshot before: an error unless the first is taken and the second refused.
    async fn probe_ending(&self, table: &iceberg::table::Table) -> Result<()> {
        let catalog = self.catalog();
        let pinned = crate::PinnedCatalog::of(
            &*catalog,
            without_retries(table, serde_json::to_value(table.metadata())?)?,
        );
        let nothing_new = async || {
            let tx = Transaction::new(&pinned.pinned);
            tx.fast_append()
                .with_check_duplicate(false)
                .set_snapshot_properties(HashMap::from([(ENDED_PROP.into(), "0".into())]))
                .apply(tx)?
                .commit(&pinned)
                .await
        };
        let after = nothing_new()
            .await
            .context("commit a snapshot with nothing new in it")?;
        let rows: Vec<String> = read_files(&after, HashMap::new())
            .await
            .context("read a table after a snapshot with nothing new in it")?
            .values()
            .flat_map(|v| v.iter())
            .flat_map(|b| strings(b, "x"))
            .collect();
        anyhow::ensure!(
            rows == ["kept"] && after.metadata().snapshots().count() == 2,
            "a snapshot with nothing new in it left {rows:?} in {} snapshots",
            after.metadata().snapshots().count()
        );
        match nothing_new().await {
            Err(e) if e.kind() == iceberg::ErrorKind::CatalogCommitConflicts => Ok(()),
            Err(e) => Err(e).context("have a commit on the snapshot before refused as a conflict"),
            Ok(_) => anyhow::bail!("it took a commit made on the snapshot before"),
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
        self.forget_in_with(ns, user, false, &HashSet::new()).await
    }

    /// [`Self::forget_in`], and the traces their own keys sent (`copies`, [`crate::otel_spans::own_copies`]), with the
    /// spans and calls read through them; and with `sole_reader` also the episodes no one but `user` may read (every
    /// entry of their ACL names them), whoever wrote them: what a platform ingested for one of its users is theirs.
    pub async fn forget_in_with(
        &self,
        ns: &str,
        user: &str,
        sole_reader: bool,
        copies: &HashSet<String>,
    ) -> Result<Forgotten> {
        let _losing = crate::Losing::of(ns);
        self.sweep_rewrites(ns).await?;
        // What their own machine sent of what their agents used: kept whether or not the scope has an episode.
        self.forget_usage_days(ns, user).await?;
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
                    .map(|a| Some(!crate::people::directory::forgets(a, user)))
                    .collect())
            })
            .await?;
        // That they read the scope's Home lately ([`crate::recent_readers`]), and how they signed in to.
        self.forget_recent_reader(ns, user).await?;
        // So is the feedback they gave.
        let voted = self
            .rewrite_table(ns, FEEDBACK, &mut |b| {
                Ok(strings(b, "giver")
                    .iter()
                    .map(|g| Some(!crate::people::directory::forgets(g, user)))
                    .collect())
            })
            .await?;
        // And the feedback they gave on traces (`crate::otel_feedback`: a say on a trace and no vote on memory, so not
        // counted with their votes).
        self.rewrite_table(ns, crate::otel_feedback::OTEL_FEEDBACK, &mut |b| {
            Ok(strings(b, "author")
                .iter()
                .map(|a| Some(!crate::people::directory::forgets(a, user)))
                .collect())
        })
        .await?;
        // And what they wrote of the test sets and review queues over traces (`crate::otel_lists`): the items they
        // added, expected outputs and notes among them, and the lists they made, each with every row of its items
        // (an item of no list is read by no one).
        let their_lists: HashSet<String> = self
            .side_rows_now(ns, crate::otel_lists::OTEL_LISTS)
            .await?
            .iter()
            .flat_map(|b| {
                let (kinds, lists) = (strings(b, "kind"), strings(b, "list_id"));
                let authors = strings(b, "author");
                (0..b.num_rows())
                    .filter(|&i| {
                        matches!(kinds[i].as_str(), "set" | "queue")
                            && crate::people::directory::forgets(&authors[i], user)
                    })
                    .map(|i| lists[i].clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        self.rewrite_table(ns, crate::otel_lists::OTEL_LISTS, &mut |b| {
            Ok(strings(b, "author")
                .iter()
                .zip(strings(b, "list_id"))
                .map(|(a, l)| {
                    Some(!crate::people::directory::forgets(a, user) && !their_lists.contains(&l))
                })
                .collect())
        })
        .await?;
        // And the trace monitoring they set up as an admin (`crate::otel_scores`): their scoring and alert rules, the
        // webhook they named, and what their rules fired (counted as they read). A rule or webhook is its newest row
        // by name, so every row of a name they wrote goes: what they replaced or deleted doesn't stand again.
        let their_names: HashSet<(String, String)> = self
            .side_rows_now(ns, crate::otel_scores::OTEL_MONITORS)
            .await?
            .iter()
            .flat_map(|b| {
                let (kinds, names, authors) =
                    (strings(b, "kind"), strings(b, "name"), strings(b, "author"));
                (0..b.num_rows())
                    .filter(|&i| crate::people::directory::forgets(&authors[i], user))
                    .map(|i| (kinds[i].clone(), names[i].clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        self.rewrite_table(ns, crate::otel_scores::OTEL_MONITORS, &mut |b| {
            let (kinds, names, authors) =
                (strings(b, "kind"), strings(b, "name"), strings(b, "author"));
            Ok((0..b.num_rows())
                .map(|i| {
                    Some(
                        !crate::people::directory::forgets(&authors[i], user)
                            && !their_names.contains(&(kinds[i].clone(), names[i].clone())),
                    )
                })
                .collect())
        })
        .await?;
        // And the scripts of their own advice space: drawn from their transcripts alone.
        self.rewrite_table(ns, crate::scripts::SCRIPTS, &mut |b| {
            Ok(strings(b, "owner")
                .iter()
                .map(|o| Some(o.is_empty() || !crate::people::directory::forgets(o, user)))
                .collect())
        })
        .await?;
        // The sentences they forgot before any fact held them (`crate::sentence_key`): their words, kept only so no
        // other record of them is served, which go with the rest.
        let me = crate::auth::acl::norm_id(user.trim());
        let sentences = self
            .rewrite_table(ns, QUOTES, &mut |b| {
                Ok(strings(b, "fact_id")
                    .iter()
                    .map(|f| Some(crate::sentence_sayer(f) != Some(me.as_str())))
                    .collect())
            })
            .await?;
        // Ownership they held, the reviews they decided, and the proposals they made are theirs: an owned
        // entity is unowned afterwards (the admin assigns another), and a proposal of theirs goes with the
        // decisions on it.
        self.forget_governance(ns, user).await?;
        // Their own learned advice is theirs too: its source names them (`advice:mine:<id>`).
        // The id as the ACL names them (`norm_id`), compared exactly: ids that differ in case are two people.
        let mine = format!(
            "{}{}",
            crate::PERSONAL_ADVICE_SOURCE,
            crate::auth::acl::norm_id(user.trim())
        );
        let authored = |source: &str| {
            crate::remembered_by(source, user)
                || source == mine
                || crate::otel_spans::is_copy(source, copies)
        };
        // Every entry names them: `user:<id>` as the ACL holds it.
        let only_theirs = |acl: &str| {
            let entries = crate::split_list(acl);
            !entries.is_empty() && entries.iter().all(|e| theirs.contains(e))
        };
        let rows = self.rows_now(ns, EPISODES, None).await?;
        let (mut theirs_ids, mut others) = (HashSet::new(), HashSet::new());
        // The retired recurrence counts, which may name their sessions: gone whoever is forgotten.
        let mut counts = HashSet::new();
        let mut suggested = HashSet::new();
        // Ids with a row only they may read, and ids with a row someone else may read too.
        let (mut sole, mut shared) = (HashSet::new(), HashSet::new());
        for b in &rows {
            for ((id, source), acl) in strings(b, "episode_id")
                .into_iter()
                .zip(strings(b, "source"))
                .zip(strings(b, "acl"))
            {
                if sole_reader {
                    match only_theirs(&acl) {
                        true => sole.insert(id.clone()),
                        false => shared.insert(id.clone()),
                    };
                }
                if source == crate::RECURRENCE_SOURCE {
                    counts.insert(id);
                    continue;
                }
                match authored(&source) {
                    true => theirs_ids.insert(id),
                    false => others.insert(id),
                };
            }
        }
        // What the dream suggested about their notes quotes them, under a source of its own.
        for b in &rows {
            let documents = optional_strings(b, "document");
            let ids = strings(b, "episode_id").into_iter();
            for ((id, source), document) in ids.zip(strings(b, "source")).zip(documents) {
                if source == crate::NOTE_REVIEW_SOURCE
                    && document.is_some_and(|d| d.starts_with(crate::NOTE_SUGGESTIONS))
                {
                    suggested.insert(id);
                }
            }
        }
        let suggested = self.suggested_to(ns, suggested, &theirs).await?;
        // Theirs alone in every row: gone whoever wrote it.
        let sole: HashSet<String> = sole.difference(&shared).cloned().collect();
        counts.extend(suggested);
        let theirs = theirs_ids;
        if theirs.is_empty() && sole.is_empty() && counts.is_empty() {
            return Ok(Forgotten {
                answers: asked,
                feedback: voted,
                quotes: sentences,
                ..Default::default()
            });
        }
        // An id another source shares (an episode written before `remember_memory` ids covered their
        // source, whose body someone else wrote too) stays, with its body; only the rows this person wrote go.
        let mut gone: HashSet<String> = theirs.difference(&others).cloned().collect();
        gone.extend(sole.iter().chain(&counts).cloned());
        let authored_rows =
            |id: &str, source: &str| authored(source) || sole.contains(id) || counts.contains(id);
        let mut out = self
            .erase_in(ns, Erasure::rows(gone, &authored_rows), &quiet)
            .await?;
        out.episodes = theirs.union(&sole).count();
        out.answers += asked;
        out.feedback += voted;
        out.quotes += sentences;
        Ok(out)
    }

    /// Those of `suggestions` ([`crate::NOTE_SUGGESTIONS`]) made to one of `readers`, as each one's text says. One with no
    /// text left names no one, and quotes nothing.
    async fn suggested_to(
        &self,
        ns: &str,
        suggestions: HashSet<String>,
        readers: &[String],
    ) -> Result<HashSet<String>> {
        use futures::{StreamExt, TryStreamExt};
        if suggestions.is_empty() {
            return Ok(suggestions);
        }
        let scope = crate::Scope::of_namespace(ns).context("not a memory's namespace")?;
        let scope = &scope;
        let read = suggestions.into_iter().map(|id| async move {
            let body = self.stored_body(scope, &id).await?;
            let body = body.and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            let whose = body.and_then(|b| b["audience"].as_str().map(String::from));
            anyhow::Ok(whose.filter(|w| readers.contains(w)).map(|_| id))
        });
        let found: Vec<Option<String>> = futures::stream::iter(read)
            .buffer_unordered(16)
            .try_collect()
            .await?;
        Ok(found.into_iter().flatten().collect())
    }

    /// Every governance row of `ns` as (commit id, body), or none when the scope predates the table.
    async fn governance_bodies(&self, ns: &str) -> Result<Vec<(String, String)>> {
        let name = crate::governance::TABLE;
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
        if !self.catalog().table_exists(&ident).await? {
            return Ok(vec![]);
        }
        Ok(self
            .rows_now(ns, name, None)
            .await?
            .iter()
            .flat_map(|b| strings(b, "commit_id").into_iter().zip(strings(b, "body")))
            .collect())
    }

    /// The ids of the review proposals of `ns` citing any of the episodes `gone`; of those `released` names, only by a
    /// commit that had landed as they were picked.
    async fn proposals_citing(
        &self,
        ns: &str,
        gone: &HashSet<String>,
        released: &Released,
    ) -> Result<HashSet<String>> {
        let goes = |commit: &String, e: &String| {
            gone.contains(e) && (released.landed.contains(commit) || !released.ids.contains(e))
        };
        Ok(self
            .governance_bodies(ns)
            .await?
            .iter()
            .filter_map(|(c, b)| crate::governance::names(b).map(|n| (c, n)))
            .filter(|(c, n)| n.is_proposal && n.evidence.iter().any(|e| goes(c, e)))
            .filter_map(|(_, n)| n.proposal)
            .collect())
    }

    /// Leave out of `ns`'s governance rows what names `user`: their decisions, the proposals they made with every
    /// decision on those, and the ownership they hold. An entity they own now loses its whole ownership history
    /// (every owner and removal row of it), not their row alone: with only theirs gone, the owner before them
    /// would be the latest row again and own it once more. The entity is unowned until an admin assigns another.
    /// A row of theirs on an entity since transferred on is just left out: the later row wins as before.
    /// Who owns what now is read as the engine reads it (`governance_state`): the rows whose commit is visible on
    /// main, in the ledger's order, not the table's own clock.
    async fn forget_governance(&self, ns: &str, user: &str) -> Result<()> {
        let them = |u: &str| crate::people::directory::forgets(u, user);
        let bodies = self.governance_bodies(ns).await?;
        if bodies.is_empty() {
            return Ok(());
        }
        let ledger = self.rows_now(SYSTEM_NS, LEDGER, None).await?;
        let ledger = Ledger::from_batches(&ledger, ns);
        let (on_main, times) = (ledger.visible(MAIN), ledger.times());
        let named: Vec<_> = bodies
            .iter()
            .filter_map(|(commit, b)| crate::governance::names(b).map(|n| (commit, n)))
            .collect();
        let theirs: HashSet<String> = named
            .iter()
            .filter(|(_, n)| n.is_proposal && n.user.as_deref().is_some_and(them))
            .filter_map(|(_, n)| n.proposal.clone())
            .collect();
        // Each entity's latest ownership row on main: the entity is theirs when that row makes them its owner.
        let mut latest: HashMap<&str, (i64, bool)> = HashMap::new();
        for (commit, n) in &named {
            if let (Some(entity), Some(at)) = (n.entity.as_deref(), times.get(commit.as_str()))
                && on_main.contains(commit.as_str())
            {
                let e = latest.entry(entity).or_insert((i64::MIN, false));
                if *at >= e.0 {
                    *e = (*at, n.user.as_deref().is_some_and(them));
                }
            }
        }
        let unowned: HashSet<String> = latest
            .into_iter()
            .filter(|(_, (_, owned))| *owned)
            .map(|(e, _)| e.to_string())
            .collect();
        self.rewrite_table(ns, crate::governance::TABLE, &mut |b| {
            Ok(strings(b, "body")
                .iter()
                .map(|body| {
                    Some(!crate::governance::names(body).is_some_and(|n| {
                        n.user.as_deref().is_some_and(them)
                            || n.proposal.is_some_and(|p| theirs.contains(&p))
                            || n.entity.is_some_and(|e| unowned.contains(&e))
                    }))
                })
                .collect())
        })
        .await?;
        Ok(())
    }

    /// Delete for good the episodes retracted in one namespace (deleted at their source, `POST /retract`)
    /// or past its retention policy, or of a session its author forgot whole (`crate::SESSION_FORGOTTEN`): their rows and
    /// bodies, the facts citing them, those facts' backfilled
    /// quotes, the closures they are evidence for, the records of their extraction, and the namespace's search
    /// indexes. The retraction rows
    /// stay (they hold only ids), so a late retry of a purged episode is still retracted, but for one a delete by
    /// prefix took without holding it back (`"hold": false`), which written again is current again. A version a
    /// newer one only superseded (`replaces_source`) isn't deleted and stays, with its facts, to come back if written
    /// again. Nothing to purge, nothing rewritten. The nightly window's scheduled purge goes the same way
    /// ([`Store::purgeable_in`], an [`Erasure`]), with a grace and inside its compactions.
    pub async fn purge_retracted_in(&self, ns: &str) -> Result<Forgotten> {
        self.sweep_rewrites(ns).await?;
        let unfinished = self.unfinished_in(ns).await?;
        let Picked {
            gone,
            sessions,
            names,
            released,
            left,
            unwritten,
            forgot,
        } = self.picked_in(ns, std::time::Duration::ZERO).await?;
        self.mark_names(ns, names).await?;
        let waiting = released.waiting(&left);
        let left = |e| Unfinished::and_left(e, waiting.left_for_later);
        let facts = self
            .purgeable_lens_facts(ns, std::time::Duration::ZERO)
            .await?;
        let nothing = gone.is_empty() && facts.is_empty() && sessions.is_empty() && !unwritten;
        if nothing && forgot.is_empty() {
            crate::platform::clear_unfinished(&unfinished)?;
            // An earlier purge's rows went and its indexes didn't.
            dropping::finish_one(self, ns).await.map_err(left)?;
            return Ok(waiting);
        }
        let mut out = self
            .erase_in(
                ns,
                Erasure::of(gone)
                    .with_facts(facts)
                    .with_sessions(sessions)
                    .with_unwritten(unwritten)
                    .releasing(released)
                    .forgetting(forgot),
                &quiet,
            )
            .await
            .map_err(left)?;
        out.add(&waiting);
        Ok(out)
    }

    /// The team lenses' facts of `ns` a purge deletes, those still stored: the ones retracted by id (a purged
    /// team's, [`Store::retract_lens`]) by a commit at least `grace` old. Their episodes are the org's and stay, so
    /// no purge of episodes would ever take them.
    pub async fn purgeable_lens_facts(
        &self,
        ns: &str,
        grace: std::time::Duration,
    ) -> Result<HashSet<String>> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), FACTS.into());
        if !self.catalog().table_exists(&ident).await? {
            return Ok(HashSet::new());
        }
        let facts = self.table(ns, FACTS).await?;
        // A table from before facts had tags holds no lens's.
        if facts
            .metadata()
            .current_schema()
            .field_by_name("tags")
            .is_none()
        {
            return Ok(HashSet::new());
        }
        let mut lensed = HashSet::new();
        for b in self.rows_now(ns, FACTS, Some(&["fact_id", "tags"])).await? {
            for (id, tags) in strings(&b, "fact_id")
                .into_iter()
                .zip(optional_strings(&b, "tags"))
            {
                if tags.is_some_and(|t| crate::split_list(&t).iter().any(|t| crate::is_lens_tag(t)))
                {
                    lensed.insert(id);
                }
            }
        }
        let retractions = TableIdent::new(NamespaceIdent::new(ns.into()), RETRACTIONS.into());
        if lensed.is_empty() || !self.catalog().table_exists(&retractions).await? {
            return Ok(HashSet::new());
        }
        // Read fresh, as [`Store::purgeable_in`] reads them.
        let ledger = self.rows_now(SYSTEM_NS, LEDGER, None).await?;
        let ledger = Ledger::from_batches(&ledger, ns);
        let (committed, times) = (ledger.visible(MAIN), ledger.times());
        let cutoff = chrono::Utc::now().timestamp_micros() - grace.as_micros() as i64;
        let settled = |c: &str| {
            committed.contains(c) && (grace.is_zero() || times.get(c).is_some_and(|t| *t <= cutoff))
        };
        let rows = self.rows_now(ns, RETRACTIONS, None).await?;
        let (retracted, _) = crate::retracted_writes(&rows, &settled);
        // The erasure matches the ids as stored, text to text ([`Erasure::keep`]).
        lensed.retain(|f: &String| retracted.contains(&crate::FactId::from(f)));
        Ok(lensed)
    }

    /// The episodes of `ns` a purge deletes, those still stored: the ones its sources deleted (a delete, not a
    /// version a newer one superseded) and the ones past its retention policy, each hidden for longer than `grace`.
    /// A deleted one counts once the commit that deleted it is `grace` old; one past retention, once it is past it
    /// `grace` ago both under the policy now and under the policy then (a policy tightened within the grace deletes
    /// nothing it newly hides until it has held that long). With no grace, everything hidden now.
    pub async fn purgeable_in(
        &self,
        ns: &str,
        grace: std::time::Duration,
    ) -> Result<HashSet<String>> {
        Ok(self.picked_in(ns, grace).await?.gone)
    }

    /// [`Store::purgeable_in`], and those of them that may be current once written again ([`Released`]), with what was
    /// stored then.
    async fn picked_in(&self, ns: &str, grace: std::time::Duration) -> Result<Picked> {
        let episodes_ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
        if !self.catalog().table_exists(&episodes_ident).await? {
            return Ok(Default::default());
        }
        let files = self.logged_files(ns).await?;
        // Read fresh, not from a cached snapshot: a retraction committed just now is purged too.
        let ledger_rows = self.rows_now(SYSTEM_NS, LEDGER, None).await?;
        let ledger = Ledger::from_batches(&ledger_rows, ns);
        let committed = ledger.visible(MAIN);
        let times = ledger.times();
        let landed: HashSet<String> = times.keys().map(|c| c.to_string()).collect();
        // A side table a scope predates holds nothing.
        let read = async |name: &str| -> Result<Vec<RecordBatch>> {
            let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
            if !self.catalog().table_exists(&ident).await? {
                return Ok(vec![]);
            }
            self.rows_now(ns, name, None).await
        };
        // Before the episodes: the rows of a purge named by now are among those read next.
        let stopped = match crate::settings::PURGE_FORGOTTEN.get() {
            true => self.emptying_names(ns).await?,
            false => vec![],
        };
        let (retractions, episodes) = (read(RETRACTIONS).await?, read(EPISODES).await?);
        let now = chrono::Utc::now().timestamp_micros();
        let cutoff = now - grace.as_micros() as i64;
        let on_main = |c: &str| committed.contains(c);
        // What was committed at least `grace` ago (with none, everything committed).
        let settled =
            |c: &str| on_main(c) && (grace.is_zero() || times.get(c).is_some_and(|t| *t <= cutoff));
        // A version only a newer one superseded isn't deleted: it stays, to come back if written again.
        let crate::Retracted {
            hidden: mut gone,
            superseded,
            released: mut again,
            ..
        } = crate::retracted(&retractions, &episodes, &settled, &|c| {
            times.get(c).copied()
        });
        gone.retain(|id| !superseded.contains_key(id));
        // One a delete took without holding it back (`released`) and written again since is current again: kept,
        // though the write is newer than the grace.
        if grace > std::time::Duration::ZERO {
            let now = crate::retracted(&retractions, &episodes, &on_main, &|c| {
                times.get(c).copied()
            });
            gone.retain(|id| now.hidden.contains(id));
        }
        // What reached a session after its author forgot it is hidden by that alone, and goes with the rest of it. What
        // says it was forgotten stays.
        let whole = crate::forgotten_sessions(&episodes, &|_, c| settled(c));
        let (sessions, names) = self.forgotten_rows(ns, whole).await?;
        let forgotten = crate::in_forgotten_sessions(&episodes, &settled);
        let forgotten = crate::forgotten_versions(&episodes, &forgotten, &sessions);
        gone.extend(forgotten.iter().cloned());
        let retention = read(RETENTION).await?;
        let (now_policy, then_policy) = (
            crate::newest_retention(&retention, &on_main)?,
            crate::newest_retention(&retention, &settled)?,
        );
        let expired_then = crate::expired(&episodes, &then_policy, cutoff).0;
        let expired: Vec<String> = crate::expired(&episodes, &now_policy, cutoff)
            .0
            .into_iter()
            .filter(|id| expired_then.contains(id))
            .collect();
        // What a delete holds goes whole, past its retention or not. The rest may be written again and be current: one
        // released, and one past its retention, by a new time. Nothing written to a session its author forgot is current.
        again.retain(|id, _| gone.contains(id) && !forgotten.contains(id));
        let mut again: HashSet<String> = again.into_keys().collect();
        again.extend(expired.into_iter().filter(|id| !gone.contains(id)));
        gone.extend(again.iter().cloned());
        let mut due = due(&retractions, &episodes, &now_policy, &times, &again);
        // One whose body was put lately stays whole, for a later purge: a write of it may be under way.
        let mut left = self.young_of(ns, due.keys().cloned().collect()).await?;
        again.retain(|id| !left.contains(id));
        gone.retain(|id| !left.contains(id));
        // A person's profile version that names any of them goes with them (its lines hold their notes' words), as
        // does one an earlier purge should have taken and didn't finish. So does one naming what its author forgot, whose
        // row stays when its text goes: by this purge or, by what the row says, an earlier one.
        let mut forgot = forgotten::Due::default();
        let mut named = gone.clone();
        if crate::settings::PURGE_FORGOTTEN.get() {
            forgot = self
                .forgotten_due(
                    ns,
                    &ledger_rows,
                    &episodes,
                    &retractions,
                    &retention,
                    stopped,
                    cutoff,
                )
                .await?;
            named.extend(forgot.emptied.keys().cloned());
            // One saved again since is its author's again, beside that row.
            let (mut erased, mut live) = (HashSet::new(), HashSet::new());
            for b in &episodes {
                let done: HashSet<usize> = forgotten::erased(b).collect();
                for (i, id) in strings(b, "episode_id").into_iter().enumerate() {
                    match done.contains(&i) {
                        true => erased.insert(id),
                        false => live.insert(id),
                    };
                }
            }
            named.extend(erased.into_iter().filter(|id| !live.contains(id)));
        }
        gone.extend(self.profiles_naming(ns, &episodes, &named).await?);
        for id in episodes.iter().flat_map(crate::session_markers) {
            gone.remove(id);
        }
        // Only those still stored: a purge run again finds the rest of what it left, nothing more.
        let stored: HashSet<String> = episodes
            .iter()
            .flat_map(|b| strings(b, "episode_id"))
            .filter(|id| gone.contains(id))
            .collect();
        gone.retain(|id| !stored.contains(id) && !left.contains(id));
        let unwritten = self.logged_citing(ns, &gone).await?;
        again.retain(|id| stored.contains(id));
        due.extend(forgot.waiting.iter().map(|(id, at)| (id.clone(), *at)));
        left.extend(forgot.waiting.keys().cloned());
        Ok(Picked {
            gone: stored,
            sessions,
            names,
            released: Released {
                ids: again,
                landed,
                files,
                due,
            },
            left,
            unwritten,
            forgot,
        })
    }

    /// Whether a logged answer of `ns` cites any of the episodes `ids`.
    async fn logged_citing(&self, ns: &str, ids: &HashSet<String>) -> Result<bool> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), QA_LOG.into());
        if ids.is_empty() || !self.has_table(&ident).await? {
            return Ok(false);
        }
        let rows = self.rows_now(ns, QA_LOG, Some(&["episodes"])).await?;
        let mut cited = rows.iter().flat_map(|b| strings(b, "episodes"));
        Ok(cited.any(|e| ids_in(&e).any(|e| ids.contains(e))))
    }

    /// Those of the episodes `ids` of `ns` whose body was put less than an hour ago.
    async fn young_of(&self, ns: &str, ids: Vec<String>) -> Result<HashSet<String>> {
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
        let bodies = StoredBodies::of(&self.load_fresh(&ident).await?).await?;
        let now = bodies.now().await?;
        let mut there = bodies.look_at(&ids).await?;
        there.retain(|_, b| b.young(now));
        if !there.is_empty() {
            eprintln!(
                "memstore: purge of {ns}: {} records stay for a later purge, their text put lately",
                there.len()
            );
        }
        Ok(there.into_keys().collect())
    }

    /// The logged sessions of `ns` that ran in one of the conversations `forgotten` whole by their askers: each by its id
    /// and asker, whichever of its rows names the conversation. And [`Picked::names`].
    #[allow(clippy::type_complexity)]
    async fn forgotten_rows(
        &self,
        ns: &str,
        forgotten: crate::ForgottenSessions,
    ) -> Result<(HashSet<(String, String)>, HashSet<(String, String)>)> {
        let mut out = (HashSet::new(), HashSet::new());
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), QA_LOG.into());
        if forgotten.is_empty() || !self.has_table(&ident).await? {
            return Ok(out);
        }
        // A log from before sessions named their conversations has none of them.
        let log = self.table(ns, QA_LOG).await?;
        let columns = ["answer_id", "asker", "harness", "thread"];
        let schema = log.metadata().current_schema();
        if columns.iter().any(|c| schema.field_by_name(c).is_none()) {
            return Ok(out);
        }
        // What says that a session's person asked that nothing be kept, by the session's id, its app and its asker.
        let mut beside = vec![];
        for b in self.rows_now(ns, QA_LOG, Some(&columns)).await? {
            let (ids, askers) = (strings(&b, "answer_id"), strings(&b, "asker"));
            let (apps, of) = (
                optional_strings(&b, "harness"),
                optional_strings(&b, "thread"),
            );
            for (i, (id, asker)) in ids.into_iter().zip(askers).enumerate() {
                if let Some(session) = id.strip_suffix(crate::SAYS_NONE_KEPT) {
                    beside.push((session.to_string(), apps[i].clone(), asker));
                    continue;
                }
                let of = crate::conversation_of(apps[i].as_deref(), of[i].as_deref(), &id);
                let whole = of.and_then(|c| crate::forgotten_as(&forgotten, &c, &asker));
                // Or deleted by its own id, whatever conversation it ran in.
                let deleted = crate::deleted_session(&id);
                let whole = whole.or_else(|| crate::forgotten_as(&forgotten, &deleted, &asker));
                let Some((app, _)) = whole.and_then(|of| of.rsplit_once('/')) else {
                    continue;
                };
                let name = format!("{app}/{}", crate::named_session(&id).unwrap_or(&id));
                if !crate::forgot(&forgotten, &name, &asker) {
                    out.1.insert((name, asker.clone()));
                }
                out.0.insert((id, asker));
            }
        }
        // It names no conversation: it goes with its session's row, or by the session's own mark once that is gone.
        for (id, app, asker) in beside {
            let session = (id, asker);
            let (id, asker) = (&session.0, &session.1);
            let name = crate::named_session(id).unwrap_or(id);
            let name = format!("transcripts/{}/{name}", app.unwrap_or_default());
            if out.0.contains(&session) || crate::forgot(&forgotten, &name, asker) {
                out.0
                    .insert((format!("{id}{}", crate::SAYS_NONE_KEPT), asker.clone()));
            }
        }
        Ok(out)
    }

    /// Forgets each of `names` ([`Picked::names`]) as the conversation it ran in was, committed before its rows go: a
    /// step sent later by its id opens a session under that name, and nothing of it is kept.
    async fn mark_names(&self, ns: &str, names: HashSet<(String, String)>) -> Result<()> {
        let Some(scope) = crate::Scope::of_namespace(ns).filter(|_| !names.is_empty()) else {
            return Ok(());
        };
        let marks: Vec<crate::Episode> = names
            .iter()
            .filter_map(|(name, asker)| {
                let (app, id) = name.strip_prefix("transcripts/")?.split_once('/')?;
                let source = format!(
                    "mcp:remember_memory:{asker}:{}{app}::{id}",
                    crate::TRANSCRIPT_SOURCE
                );
                let mark = crate::Episode::sourced(
                    &source,
                    b"Its author forgot this session.",
                    &[crate::FORGOTTEN],
                );
                let doc = format!("{name}{}", crate::SESSION_FORGOTTEN);
                Some(mark.version_of(&doc).without_text_index())
            })
            .collect();
        self.commit(&scope, "memstore:purge", &marks, &[]).await?;
        Ok(())
    }

    /// The data files the tables whose rows aren't commits of the ledger hold now ([`Released::files`]).
    async fn logged_files(&self, ns: &str) -> Result<HashMap<&'static str, HashSet<String>>> {
        let mut out = HashMap::new();
        for table in CITING_TABLES.into_iter().chain([QA_LOG]) {
            out.insert(table, self.files_now(ns, table).await?);
        }
        Ok(out)
    }

    /// The versions of people's profiles (`crate::is_profile_source`) among `episodes` of `ns`, forgotten or not,
    /// that hold what a purge takes: a profile cites its notes by id, and a line holds the words of one. One goes
    /// when its body names an episode `gone` holds or cites one no longer stored at all (an earlier purge took it,
    /// and a write racing that purge put the version back), and when its body is gone. Only the body says what a
    /// version names, and a purge deletes the bodies before the rows (so a run stopped halfway finds the same
    /// episodes again): a version whose body is gone is one an erasure stopped before its rows went, and nothing
    /// else would ever find it.
    async fn profiles_naming(
        &self,
        ns: &str,
        episodes: &[RecordBatch],
        gone: &HashSet<String>,
    ) -> Result<HashSet<String>> {
        let (mut profiles, mut stored) = (HashSet::new(), HashSet::new());
        for b in episodes {
            for (id, source) in strings(b, "episode_id")
                .into_iter()
                .zip(strings(b, "source"))
            {
                if crate::is_profile_source(&source) && !gone.contains(&id) {
                    profiles.insert(id.clone());
                }
                stored.insert(id);
            }
        }
        let mut out = HashSet::new();
        if profiles.is_empty() {
            return Ok(out);
        }
        let table = self.table(ns, EPISODES).await?;
        let io = table.file_io();
        for id in profiles {
            let path = body_path(&table, &id);
            if !io.exists(&path).await? {
                out.insert(id);
                continue;
            }
            let body = io.new_input(path)?.read().await?;
            let named = String::from_utf8_lossy(&body)
                .split(|c: char| !c.is_ascii_hexdigit())
                .any(|w| w.len() == 64 && gone.contains(w))
                || profile_cites(&body).iter().any(|n| !stored.contains(n));
            if named {
                out.insert(id);
            }
        }
        Ok(out)
    }

    /// The records among the episodes of `ns` that name what an erasure takes: that an episode stated a fact again
    /// ([`crate::corroboration`]), naming an episode `gone` holds or a fact `dropped` holds; of what a note's
    /// writer was served ([`crate::is_served_source`]), naming an episode `gone` holds as their note
    /// (`served/<note>`) or among what was served, which only the body says; and a skill's proposed revision
    /// ([`crate::SKILL_REVIEW_SOURCE`]) or a proposed context ([`crate::CONTEXT_REVIEW_SOURCE`]) naming an episode it rests on that `gone` holds, which only its body says. One of the latter whose body is gone is
    /// one an erasure stopped before its rows went: it goes too.
    async fn records_naming(
        &self,
        ns: &str,
        gone: &HashSet<String>,
        dropped: &HashSet<String>,
    ) -> Result<HashSet<String>> {
        use futures::StreamExt;
        let mut out = HashSet::new();
        if gone.is_empty() && dropped.is_empty() {
            return Ok(out);
        }
        let table = self.table(ns, EPISODES).await?;
        let mut records = vec![];
        for b in &self.rows_now(ns, EPISODES, None).await? {
            let (ids, sources) = (strings(b, "episode_id"), strings(b, "source"));
            for ((id, source), document) in ids
                .into_iter()
                .zip(sources)
                .zip(optional_strings(b, "document"))
            {
                if source.starts_with(crate::conflicts::SOURCE)
                    && document
                        .as_deref()
                        .and_then(crate::corroboration::named)
                        .is_some_and(|(f, e)| dropped.contains(f) || gone.contains(e))
                {
                    out.insert(id);
                    continue;
                }
                if !crate::is_served_source(&source) {
                    // A skill's proposed revision, and a proposed context, name what they rest on in their body alone.
                    if source == crate::SKILL_REVIEW_SOURCE
                        || source == crate::CONTEXT_REVIEW_SOURCE
                    {
                        records.push(id);
                    }
                    continue;
                }
                let note = document
                    .as_deref()
                    .and_then(|d| d.strip_prefix(crate::SERVED_PREFIX));
                match note.is_some_and(|n| gone.contains(n)) {
                    true => out.insert(id),
                    false => {
                        records.push(id);
                        false
                    }
                };
            }
        }
        // A body names episodes alone.
        if gone.is_empty() {
            return Ok(out);
        }
        // Many bodies at once: one at a time, each a round trip to the object store, a scope with many such records
        // spent minutes here.
        let io = table.file_io();
        let named: Vec<Option<String>> = futures::stream::iter(records.into_iter().map(|id| {
            let (io, path) = (io.clone(), body_path(&table, &id));
            async move {
                if !crate::with_retries(|| async { Ok(io.exists(&path).await?) }).await? {
                    return anyhow::Ok(Some(id));
                }
                let body =
                    crate::with_retries(|| async { Ok(io.new_input(path.clone())?.read().await?) })
                        .await?;
                let names = String::from_utf8_lossy(&body)
                    .split(|c: char| !c.is_ascii_hexdigit())
                    .any(|w| w.len() == 64 && gone.contains(w));
                Ok(names.then_some(id))
            }
        }))
        .buffer_unordered(BODY_IO)
        .try_collect()
        .await?;
        out.extend(named.into_iter().flatten());
        Ok(out)
    }

    /// The ids of every episode stored in `ns` whose source one of `targets` names: current, retired by a newer
    /// version, or already retracted, as long as its row is there.
    async fn stored_from(&self, ns: &str, targets: &[crate::AclTarget]) -> Result<HashSet<String>> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
        if !self.catalog().table_exists(&ident).await? {
            return Ok(HashSet::new());
        }
        // The two columns alone, never the whole table's rows.
        let rows = self
            .rows_now(ns, EPISODES, Some(&["episode_id", "source"]))
            .await?;
        let matcher = crate::Targets::new(targets);
        Ok(rows
            .iter()
            .flat_map(|b| {
                strings(b, "episode_id")
                    .into_iter()
                    .zip(strings(b, "source"))
            })
            .filter(|(id, source)| matcher.matches(id, source))
            .map(|(id, _)| id)
            .collect())
    }

    /// How many fact rows of `ns` cite any of `ids`: those an erasure of them deletes.
    async fn facts_citing(&self, ns: &str, ids: &HashSet<String>) -> Result<usize> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), FACTS.into());
        if ids.is_empty() || !self.catalog().table_exists(&ident).await? {
            return Ok(0);
        }
        let rows = self.rows_now(ns, FACTS, Some(&["source_episodes"])).await?;
        Ok(rows
            .iter()
            .flat_map(|b| strings(b, "source_episodes"))
            .filter(|src| src.split(',').any(|e| ids.contains(e.trim())))
            .count())
    }

    /// Delete the episodes `ids` of `scope` for good, and what was drawn from them (an [`Erasure`], as a forget
    /// does): for a row the engine derived that must not outlive what it was drawn from (a person's profile
    /// version committed just as a note it cites was forgotten or deleted).
    pub async fn erase_episodes(&self, scope: &Scope, ids: HashSet<String>) -> Result<Forgotten> {
        self.erase_episodes_with(scope, ids, &quiet).await
    }

    /// [`Store::erase_episodes`], telling `progress` each table's steps as they go: an erasure of thousands of
    /// episodes in a large scope takes minutes.
    pub async fn erase_episodes_with(
        &self,
        scope: &Scope,
        ids: HashSet<String>,
        progress: Progress<'_>,
    ) -> Result<Forgotten> {
        let ns = scope.namespace();
        self.sweep_rewrites(&ns).await?;
        let n = ids.len();
        let mut out = self.erase_in(&ns, Erasure::of(ids), progress).await?;
        out.episodes = n;
        Ok(out)
    }

    /// The nightly window's scheduled purge of `scope` ([`Store::purgeable_in`] with its grace), as an [`Erasure`]
    /// for the window's rewrites to leave out; None when there is nothing to purge, and one that
    /// [`Erasure::takes_nothing`] when all of it waits for a later purge.
    pub async fn purge_plan(
        &self,
        scope: &Scope,
        grace: std::time::Duration,
    ) -> Result<Option<Erasure<'static>>> {
        let ns = scope.namespace();
        let Picked {
            gone,
            sessions,
            names,
            released,
            left,
            unwritten,
            forgot,
        } = self.picked_in(&ns, grace).await?;
        self.mark_names(&ns, names).await?;
        let waiting = released.waiting(&left);
        let facts = self.purgeable_lens_facts(&ns, grace).await?;
        let nothing = gone.is_empty()
            && facts.is_empty()
            && sessions.is_empty()
            && !unwritten
            && forgot.is_empty();
        if nothing && left.is_empty() {
            return Ok(None);
        }
        let mut erasure = Erasure::of(gone)
            .with_facts(facts)
            .with_sessions(sessions)
            .with_unwritten(unwritten)
            .releasing(released)
            .forgetting(forgot);
        erasure.counts.add(&waiting);
        Ok(Some(erasure))
    }

    /// Delete what `erasure` names from one namespace ([`Erasure`]): a table at a time, each rewritten leaving its
    /// rows out, the facts first and the episodes last, so a run stopped halfway finds the same episodes again.
    /// A record written again while it runs is taken by another pass over the tables, [`ERASE_PASSES`] in all; one
    /// still written again in the last keeps its rows, for the next purge to find, and the answer is
    /// [`WrittenAgain`]. Those of [`Erasure::released`]
    /// are new records then, and stay.
    pub(crate) async fn erase_in(
        &self,
        ns: &str,
        mut erasure: Erasure<'_>,
        progress: Progress<'_>,
    ) -> Result<Forgotten> {
        let _losing = crate::Losing::of(ns);
        let mut counts = Forgotten::default();
        let mut episodes = erasure.gone.len();
        let mut index_left = None;
        let unfinished = self.unfinished_in(ns).await?;
        for pass in 1.. {
            for name in ERASED_TABLES {
                let done = self
                    .rewrite_ns(ns, name, false, Some(&mut erasure), progress)
                    .await;
                match done {
                    // The table was rewritten: what was written again meanwhile is still looked for, then this is said.
                    // Every pass shares one wait for the index ([`Erasure::index_wait`]).
                    Err(e) if name == EPISODES && e.is::<Unfinished>() => index_left = Some(e),
                    Err(e) => return Err(e),
                    Ok(_) if name == EPISODES => index_left = None,
                    Ok(_) => {}
                }
            }
            counts.add(&erasure.counts);
            episodes -= erasure.left.len();
            let mut again = self.written_since(ns, &erasure).await?;
            // And whatever has a row now, read from the catalog once every body this pass deletes is gone. Of a record
            // that goes for good (forgotten, or deleted by source), this is one of a pair with the look a commit takes at
            // its bodies ([`Store::check_bodies`]): a commit writes its row and then looks for the body, a pass deletes
            // the body and then looks for rows, so one of the two sees the other. Nothing may delete a body between this
            // look and the answer. A released record is no part of it: what it has since is a new record's, whose body
            // [`Store::delete_released`] leaves, so with nothing else to erase there is no look.
            let released = &erasure.released.ids;
            let for_good =
                erasure.rows.is_some() || erasure.gone.iter().any(|id| !released.contains(id));
            let mut rows = match for_good {
                true => self.rows_taken(ns, &erasure).await?.by_id,
                false => HashMap::new(),
            };
            rows.retain(|id, _| !released.contains(id));
            again.extend(rows.keys().cloned());
            // Another commit's by now: it is left to it, whole.
            if let Some(by) = &erasure.written_by {
                again.retain(|id| {
                    rows.get(id)
                        .is_none_or(|of| of.iter().all(|c| by.contains(c)))
                });
            }
            if again.is_empty() {
                break;
            }
            let rows_stay = again.iter().any(|id| rows.contains_key(id));
            progress(&format!(
                "{ns}: pass {pass}: {} record(s) were written again meanwhile",
                again.len()
            ));
            // Where no row of any is left, one pass more takes what is, however many ran.
            if pass >= ERASE_PASSES + usize::from(!rows_stay) {
                return Err(WrittenAgain(again.len()).into());
            }
            erasure = erasure.again(again);
        }
        if let Some(e) = index_left {
            return Err(Unfinished::and_left(e, counts.left_for_later));
        }
        crate::platform::clear_unfinished(&unfinished)?;
        counts.episodes = episodes;
        Ok(counts)
    }

    /// The folders a write that never finished leaves its bytes in, beside the files of `ns`
    /// ([`crate::platform::clear_unfinished`]). Asked before a purge looks at anything: it clears them last, and may read no
    /// table after its last look for what was written again.
    async fn unfinished_in(&self, ns: &str) -> Result<Vec<std::path::PathBuf>> {
        let mut dirs = vec![];
        // Held here: no more is asked of a catalog whose files are in an object store.
        let ledger = self.table(SYSTEM_NS, LEDGER).await?;
        if crate::platform::unfinished_beside(&ledger).is_none() {
            return Ok(dirs);
        }
        for name in ERASED_TABLES {
            let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
            if self.catalog().table_exists(&ident).await? {
                dirs.extend(crate::platform::unfinished_beside(
                    &self.table(ns, name).await?,
                ));
            }
        }
        Ok(dirs)
    }

    /// The rows of the episodes table of `ns` that `erasure` takes, by episode: the commits that wrote them.
    async fn rows_taken(&self, ns: &str, erasure: &Erasure<'_>) -> Result<Taken> {
        let mut out = Taken::default();
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
        let nothing = erasure.rows.is_none() && erasure.gone.is_empty();
        if nothing || !self.has_table(&ident).await? {
            return Ok(out);
        }
        for b in self
            .rows_now(ns, EPISODES, Some(&["commit_id", "episode_id", "source"]))
            .await?
        {
            let (commits, ids) = (strings(&b, "commit_id"), strings(&b, "episode_id"));
            for ((commit, id), source) in commits.into_iter().zip(ids).zip(strings(&b, "source")) {
                match erasure.takes(&id, &source, &commit) {
                    true => out.by_id.entry(id).or_default().push(commit),
                    // Another's row of the same id.
                    false if erasure.rows.is_some() => {
                        out.shared.insert(id);
                    }
                    false => {}
                }
            }
        }
        Ok(out)
    }

    /// Those of `commits` the ledger holds now.
    pub(crate) async fn landed(&self, commits: &HashSet<String>) -> Result<HashSet<String>> {
        if commits.is_empty() {
            return Ok(HashSet::new());
        }
        Ok(self
            .rows_now(SYSTEM_NS, LEDGER, Some(&["commit_id"]))
            .await?
            .iter()
            .flat_map(|b| strings(b, "commit_id"))
            .filter(|c| commits.contains(c))
            .collect())
    }

    /// Reads, before the first table is rewritten, which rows `erasure` takes. A commit's rows are all written before
    /// it lands, so what a commit landed by now wrote is there for every rewrite that follows.
    async fn begin_erasure(&self, ns: &str, erasure: &mut Erasure<'_>) -> Result<()> {
        let taken = self.rows_taken(ns, erasure).await?;
        let seen: HashSet<String> = taken.by_id.values().flatten().cloned().collect();
        let landed = self.landed(&seen).await?;
        for (id, commits) in taken.by_id {
            for c in commits.into_iter().filter(|c| !landed.contains(c)) {
                erasure.pending.entry(c).or_default().push(id.clone());
            }
        }
        erasure.seen = Some(seen);
        Ok(())
    }

    /// The episodes `erasure` takes whole that something was written of since it began, after the tables before may have
    /// been rewritten: a commit of theirs landed since, or a fact cites one.
    async fn written_since(&self, ns: &str, erasure: &Erasure<'_>) -> Result<HashSet<String>> {
        let mut out = HashSet::new();
        let pending: HashSet<String> = erasure.pending.keys().cloned().collect();
        for c in self.landed(&pending).await? {
            out.extend(erasure.pending[&c].iter().cloned());
        }
        let facts = TableIdent::new(NamespaceIdent::new(ns.into()), FACTS.into());
        if !erasure.gone.is_empty() && self.has_table(&facts).await? {
            for b in self.rows_now(ns, FACTS, Some(&["source_episodes"])).await? {
                for src in strings(&b, "source_episodes") {
                    let cited = src.split(',').map(str::trim);
                    out.extend(
                        cited
                            .filter(|e| erasure.gone.contains(*e))
                            .map(String::from),
                    );
                }
            }
        }
        out.retain(|id| !erasure.released.ids.contains(id));
        Ok(out)
    }

    /// Before the episodes' rewrite: those of `erasure` written again since it began stay, every row and body of each,
    /// so that what was written of them after its table's rewrite is found by them. The next pass or purge takes them.
    async fn keep_written_again(&self, ns: &str, erasure: &mut Erasure<'_>) -> Result<()> {
        let taken = self.rows_taken(ns, erasure).await?;
        let mut kept = self.written_since(ns, erasure).await?;
        if let Some(seen) = &erasure.seen {
            let new = |commits: &Vec<String>| commits.iter().any(|c| !seen.contains(c));
            kept.extend(
                (taken.by_id.iter())
                    .filter(|(_, commits)| new(commits))
                    .map(|(id, _)| id.clone()),
            );
        }
        // One no row is left of has nothing to be found by, and what is written again of a released one is a new record.
        kept.retain(|id| taken.by_id.contains_key(id) && !erasure.released.ids.contains(id));
        erasure.shared = taken.shared;
        erasure.kept = kept;
        Ok(())
    }

    /// One table of `scope` (a system table for None) rewritten in the nightly window: compacted when `compact`
    /// (every row kept), and leaving out what `erasure` deletes. One rewrite does both. None when there was nothing
    /// to do: not compacted, and nothing of the table's to delete.
    pub async fn rewrite_in(
        &self,
        scope: Option<&Scope>,
        name: &str,
        compact: bool,
        erasure: Option<&mut Erasure<'_>>,
        progress: Progress<'_>,
    ) -> Result<Option<Compacted>> {
        self.rewrite_told(scope, name, compact, erasure, None, progress)
            .await
    }

    /// [`Store::rewrite_in`] of a table that searches read with an index: with `cover`, a rewrite of the episodes that
    /// drops nothing tells their passage index of itself as it commits, waiting up to that long for the index to be
    /// free, else nothing is rewritten and the error is [`PutOff`].
    pub async fn rewrite_told(
        &self,
        scope: Option<&Scope>,
        name: &str,
        compact: bool,
        erasure: Option<&mut Erasure<'_>>,
        cover: Option<std::time::Duration>,
        progress: Progress<'_>,
    ) -> Result<Option<Compacted>> {
        let _losing = erasure
            .is_some()
            .then(|| crate::Losing::of(scope.map_or(SYSTEM_NS.to_string(), Scope::namespace)));
        let ns = scope.map_or(SYSTEM_NS.to_string(), Scope::namespace);
        let Some(erasure) = erasure else {
            let cover = cover
                .filter(|_| name == EPISODES)
                .map(|wait| Cover { wait, held: None });
            return self
                .rewrite_ns_with(&ns, name, compact, None, cover, progress, None)
                .await;
        };
        self.rewrite_ns(&ns, name, compact, Some(erasure), progress)
            .await
    }

    /// Delete the bodies of the episodes `ids` of `ns`, those still there. One gone already, or deleted between a
    /// look and the delete, is what this wants: another erasure of the same episode (a profile fold or notes dream
    /// erasing a version it wrote as a note it names was forgotten, a scheduled purge) may delete it first. Only a
    /// body still there after its delete failed fails the erasure.
    async fn delete_bodies(&self, ns: &str, ids: &HashSet<String>) -> Result<()> {
        use futures::StreamExt;
        let episodes = self.table(ns, EPISODES).await?;
        let io = episodes.file_io();
        let ids: Vec<String> = ids.iter().cloned().collect();
        futures::stream::iter(ids.into_iter().map(|id| {
            let (io, path) = (io.clone(), body_path(&episodes, &id));
            async move {
                crate::bodies::forget(&path);
                if let Err(e) = io.delete(&path).await
                    && crate::with_retries(|| async { Ok(io.exists(&path).await?) }).await?
                {
                    return Err(anyhow::Error::from(e))
                        .with_context(|| format!("delete the body of episode {id}"));
                }
                anyhow::Ok(())
            }
        }))
        .buffer_unordered(BODY_IO)
        .try_collect::<Vec<()>>()
        .await?;
        Ok(())
    }

    /// The ids of the episodes of `ns` with a row of a commit that isn't in `landed`: written since those were listed.
    async fn rows_since(&self, ns: &str, landed: &HashSet<String>) -> Result<HashSet<String>> {
        let rows = self
            .rows_now(ns, EPISODES, Some(&["commit_id", "episode_id"]))
            .await?;
        Ok(not_of(&rows, landed))
    }

    /// [`Store::delete_bodies`] of released records, which may be written again meanwhile and then share their body:
    /// the rows are looked at just before each few are deleted, and the body of one with a row since stays. So
    /// does one put less than an hour ago or since it was looked at, a write's whose row may still be coming. Those are
    /// answered: their rows stay too, so a later purge finds them.
    ///
    /// The bodies are looked at before the rows: a write puts its body, then its row, and puts an old body again
    /// before it lands, so what neither look finds was put since, and the delete doesn't take it.
    async fn delete_released(
        &self,
        ns: &str,
        ids: &HashSet<String>,
        landed: &HashSet<String>,
    ) -> Result<HashSet<String>> {
        use futures::{StreamExt, TryStreamExt};
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
        let mut left = HashSet::new();
        // The snapshot the rows were last read at, and what they said.
        let mut read: Option<(Option<i64>, HashSet<String>)> = None;
        let ids: Vec<String> = ids.iter().cloned().collect();
        let mut table = self.load_fresh(&ident).await?;
        let mut stored = StoredBodies::of(&table).await?;
        let now = stored.now().await?;
        // Each batch loads the table once, after its look at the bodies and before the one at the rows.
        //
        // Where the storage refuses to delete a body put since the look, a batch may be large, as no row lands without
        // its body: every write of one puts the body first, and again before its commit where that was half an hour
        // ago ([`Store::check_bodies`], since #743). So the body of a row that lands after the look at the rows was put
        // within the hour, and stays, or is put again: before its delete, which is refused, or after it.
        let batch = match stored.refuses() {
            true => 1000,
            false => BODY_IO,
        };
        for some in ids.chunks(batch) {
            let seen = stored.look_at(some).await?;
            table = self.load_fresh(&ident).await?;
            stored = StoredBodies::of(&table).await?;
            let at = table.metadata().current_snapshot_id();
            if read.as_ref().is_none_or(|(of, _)| *of != at) {
                let rows = match crate::scan_rows(&table, Some(&["commit_id", "episode_id"]), None)
                    .await
                {
                    Ok(rows) => not_of(&rows, landed),
                    // Its files may have been compacted away since it was loaded.
                    Err(_) => self.rows_since(ns, landed).await?,
                };
                read = Some((at, rows));
            }
            let since = &read.as_ref().unwrap().1;
            let some: Vec<String> = some
                .iter()
                .filter(|id| !since.contains(*id))
                .cloned()
                .collect();
            let stored = &stored;
            let went: Vec<Option<String>> = futures::stream::iter(some.into_iter().map(|id| {
                let (body, path) = (seen.get(&id).cloned(), body_path(&table, &id));
                async move {
                    let Some(body) = body else {
                        return anyhow::Ok(None);
                    };
                    let stays = body.young(now) || !stored.delete_seen(&id, &body).await?;
                    if !stays {
                        crate::bodies::forget(&path);
                    }
                    Ok(stays.then_some(id))
                }
            }))
            .buffer_unordered(BODY_IO)
            .try_collect()
            .await?;
            left.extend(went.into_iter().flatten());
        }
        Ok(left)
    }

    /// [`Store::rewrite_in`] of `ns.name`. An erasure's rewrite of the episodes deletes the namespace's search indexes
    /// with them, which hold fact and passage text: no update writes them from before the rewrite until they are gone
    /// ([`crate::search::dropping`]).
    async fn rewrite_ns(
        &self,
        ns: &str,
        name: &str,
        compact: bool,
        erasure: Option<&mut Erasure<'_>>,
        progress: Progress<'_>,
    ) -> Result<Option<Compacted>> {
        let Some(erasure) = erasure else {
            return self
                .rewrite_ns_with(ns, name, compact, None, None, progress, None)
                .await;
        };
        if erasure.seen.is_none() {
            let begun = self.begin_erasure(ns, erasure).await;
            erasure.stopped |= begun.is_err();
            begun?;
        }
        if name != EPISODES {
            let done = self
                .rewrite_ns_with(ns, name, compact, Some(&mut *erasure), None, progress, None)
                .await;
            erasure.stopped |= done.is_err();
            return done;
        }
        // What is left in a table before it is found by the episodes alone.
        anyhow::ensure!(
            !erasure.stopped,
            "{ns}.{name}: left as it is, a table before it was not rewritten"
        );
        progress(&format!("{ns}.{name}: waiting for the index update"));
        let mut dropping = Dropping::begin(self, ns, true, erasure.index_wait).await?;
        let store = dropping.store().clone();
        let mut done = store
            .rewrite_ns_with(
                ns,
                name,
                compact,
                Some(&mut *erasure),
                None,
                progress,
                Some(&mut dropping),
            )
            .await;
        // One whose rows stayed for its text and that a new row is of by now: that row finds it, and the ones from
        // before, which would hide it, go. So too where only the index is left: the table is rewritten by then.
        let rewritten = |e: &anyhow::Error| e.is::<Unfinished>();
        for _ in 0..ERASE_PASSES {
            let more = match &done {
                Err(e) if !rewritten(e) => break,
                _ => store.left_since(ns, erasure).await,
            };
            match more {
                Ok(false) => break,
                Err(e) => done = Err(e),
                Ok(true) => {
                    let again = store
                        .rewrite_ns_with(
                            ns,
                            name,
                            false,
                            Some(&mut *erasure),
                            None,
                            progress,
                            Some(&mut dropping),
                        )
                        .await;
                    done = match (done, again) {
                        (Ok(first), Ok(again)) => Ok(again.or(first)),
                        // It deleted the index.
                        (Err(_), Ok(Some(again))) => Ok(Some(again)),
                        (Err(e), Ok(None)) | (_, Err(e)) => Err(e),
                    };
                }
            }
        }
        erasure.index_wait = dropping.wait();
        let done = match done {
            Ok(done) => dropping.finish().await.map(|()| done),
            Err(e) => {
                dropping.release().await;
                Err(e)
            }
        };
        if done.as_ref().err().is_none_or(rewritten) {
            self.count_left(ns, erasure).await?;
        }
        done
    }

    /// Whether something was written since the pick of a record `erasure` left whole for its text.
    async fn left_since(&self, ns: &str, erasure: &Erasure<'_>) -> Result<bool> {
        if erasure.left.is_empty() {
            return Ok(false);
        }
        let since = self.rows_since(ns, &erasure.released.landed).await?;
        Ok(!erasure.left.is_disjoint(&since))
    }

    /// Counts what `erasure` leaves to a later purge: the records left for their text, and those written again since the
    /// pick that are still not current (an old time sent again).
    async fn count_left(&self, ns: &str, erasure: &mut Erasure<'_>) -> Result<()> {
        if !erasure.released.ids.is_empty() {
            let mut since = self.rows_since(ns, &erasure.released.landed).await?;
            since.retain(|id| erasure.released.ids.contains(id));
            if !since.is_empty() {
                let now = self.picked_in(ns, std::time::Duration::ZERO).await?;
                since.retain(|id| now.gone.contains(id) || now.left.contains(id));
                erasure.left.extend(since);
            }
        }
        let waiting = erasure.released.waiting(&erasure.left);
        erasure.counts.add(&waiting);
        erasure.counts.left_for_later += std::mem::take(&mut erasure.texts_left);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn rewrite_ns_with(
        &self,
        ns: &str,
        name: &str,
        compact: bool,
        mut erasure: Option<&mut Erasure<'_>>,
        cover: Option<Cover>,
        progress: Progress<'_>,
        mut dropping: Option<&mut Dropping>,
    ) -> Result<Option<Compacted>> {
        let erasing = erasure.is_some();
        if erasing {
            progress(&format!("{ns}.{name}: erasing"));
        }
        if let Some(dropping) = dropping.as_mut() {
            let e = erasure.as_mut().unwrap();
            self.keep_written_again(ns, e).await?;
            let (gone, bodies) = (&e.gone, e.bodies());
            progress(&format!("{ns}.{name}: deleting {} bodies", bodies.len()));
            self.delete_bodies(ns, &bodies).await?;
            // On the table from the commit that empties the rows until their texts are gone: a run stopped between the
            // two is told by it ([`Store::forgotten_due`]).
            if !e.emptied.is_empty() && e.name.is_empty() {
                e.name = forgotten::emptying_name();
                e.stopped_names.push(e.name.clone());
            }
            // The vectors of the facts that stay are kept for the update that builds the index again, by their text's
            // hash and without the text.
            progress(&format!("{ns}.{name}: keeping the fact vectors"));
            crate::search::keep_fact_vectors(self, ns, gone).await?;
            // Before the episodes go, and again after. Only the second has to succeed: files left now are left for it.
            if dropping.held()
                && let Err(e) = dropping.delete().await
            {
                eprintln!("memstore: index of {ns}: not all deleted before the rewrite: {e:#}");
            }
        }
        // A logged answer or feedback citing an episode no longer stored at all (logged while an earlier erasure
        // ran) goes too: what is stored is read once the tables before them are rewritten, and what the tables hold
        // before that, as an episode is stored before anything cites it. What cites one stored since stays.
        if erasing
            && (name == QA_LOG || CITING_TABLES.contains(&name))
            && let Some(e) = erasure.as_mut()
            && e.stored.is_none()
        {
            for table in CITING_TABLES {
                e.there.insert(table, self.files_now(ns, table).await?);
            }
            let logged = match self
                .has_table(&TableIdent::new(
                    NamespaceIdent::new(ns.into()),
                    QA_LOG.into(),
                ))
                .await?
            {
                true => {
                    let mut columns = vec!["answer_id", "asker", "recorded_at", "episodes"];
                    // A log from before rows could replace a record has no such column.
                    let log = self.table(ns, QA_LOG).await?;
                    let schema = log.metadata().current_schema();
                    if schema.field_by_name("replaces").is_some() {
                        columns.push("replaces");
                    }
                    self.rows_now(ns, QA_LOG, Some(&columns)).await?
                }
                false => vec![],
            };
            let stored: HashSet<String> = self
                .rows_now(ns, EPISODES, Some(&["episode_id"]))
                .await?
                .iter()
                .flat_map(|b| strings(b, "episode_id"))
                .collect();
            // The answers with a row citing what goes, or one that replaces a record.
            e.gone_answers = gone_answers(&logged, &e.held(), Some(&stored));
            if !e.released.ids.is_empty() {
                e.released_answers = gone_answers(&logged, &e.released.ids, None);
            }
            e.stored = Some(stored);
        }
        // The proposals citing what goes: read before the table is rewritten, so a decision's row goes with
        // its proposal's whatever file either is in.
        if erasing
            && name == crate::governance::TABLE
            && let Some(e) = erasure.as_mut()
        {
            e.gone_proposals = self.proposals_citing(ns, &e.gone, &e.released).await?;
        }
        // The records of restatements and of what a note's writer was served that name what goes: read before the
        // episodes table is rewritten (only a body says what the latter name), their bodies deleted before their rows
        // as the episodes' are, so a run stopped halfway finds them again.
        if erasing
            && name == EPISODES
            && let Some(e) = erasure.as_mut()
            && e.naming.is_none()
        {
            progress(&format!(
                "{ns}.{name}: finding the records that name what goes"
            ));
            let dropped = e.dropped_facts.difference(&e.kept_facts).cloned().collect();
            let naming = self.records_naming(ns, &e.held(), &dropped).await?;
            if !e.released.ids.is_empty() {
                let none = HashSet::new();
                let mut again = self.records_naming(ns, &e.released.ids, &none).await?;
                again.retain(|id| !naming.contains(id) && !e.gone.contains(id));
                e.released_naming = again;
            }
            progress(&format!(
                "{ns}.{name}: {} records name what goes",
                naming.len()
            ));
            self.delete_bodies(ns, &naming).await?;
            e.naming = Some(naming);
        }
        // The released records' bodies, before their rows as well. A record that names one goes by the rows alone: once
        // what it names is gone, no later purge would find it.
        if dropping.is_some()
            && let Some(e) = erasure.as_mut()
            && !e.released.ids.is_empty()
        {
            let (of, naming) = (&e.released, &e.released_naming);
            e.left = self.delete_released(ns, &of.ids, &of.landed).await?;
            let since = self.rows_since(ns, &of.landed).await?;
            let naming = naming.difference(&since).cloned().collect();
            self.delete_bodies(ns, &naming).await?;
        }
        // Tests: a run killed before this table's rewrite (the episodes': after their bodies went, before their rows).
        #[cfg(debug_assertions)]
        if erasing && crate::settings::test("stop_before_rewrite").is_some_and(|t| t == name) {
            anyhow::bail!("stopped before rewriting {ns}.{name} (stop_before_rewrite)");
        }
        let erasing_rows = erasure.as_ref().map(|e| (e.emptying(), e.name.clone()));
        let mut erased = erasure.as_mut().and_then(|e| e.keep(name));
        if !compact && erased.is_none() {
            return Ok(None);
        }
        // The ledger's compaction takes purged teams' rows on the way (`purge_team` leaves them to it).
        let mut purged_teams = match compact && ns == SYSTEM_NS && name == LEDGER {
            true => self.purged_teams_keep().await?,
            false => None,
        };
        let emptying = erasing_rows.filter(|(e, _)| name == EPISODES && !e.is_empty());
        let mut keep = |b: &RecordBatch, file: &str| -> Result<BooleanArray> {
            let mut k = keep_all(b)?;
            if let Some(f) = purged_teams.as_mut() {
                k = arrow_arith::boolean::and(&k, &f(b)?)?;
            }
            if let Some(f) = erased.as_mut() {
                k = arrow_arith::boolean::and(&k, &f(b, file)?)?;
            }
            Ok(k)
        };
        let r = self
            .rewrite(
                ns,
                name,
                &mut keep,
                emptying.as_ref(),
                compact,
                None,
                cover,
                progress,
            )
            .await?;
        drop(erased);
        if let Some(dropping) = dropping {
            // The bodies again, where every row of what it deletes went (not one person's rows of an id others share):
            // one written back meanwhile, by a write that read it before it went (an ACL change of a profile
            // version, say), belongs to no row left.
            if let Some(e) = erasure.as_ref().filter(|e| e.rows.is_none()) {
                self.delete_bodies(ns, &e.bodies()).await?;
            }
            // And the bodies of the records (of conflicts, restatements and what a note's writer was served) that went
            // with what they name.
            if let Some(e) = erasure.as_ref() {
                self.delete_bodies(ns, &e.dropped_records).await?;
            }
            // The texts of what their authors forgot, now that no row names what they are.
            if let Some(e) = erasure.as_mut().filter(|e| !e.emptied.is_empty()) {
                let (of, names) = (e.emptying(), &e.stopped_names);
                // Of the last rewrite alone, as this table's can run again ([`Store::count_left`]).
                e.texts_left = self
                    .finish_emptying(ns, &of, &e.released.landed, names)
                    .await?;
            }
            // Last: left unfinished, a server's next index round finishes it, and nothing else is left.
            dropping.delete().await?;
            if let Some(e) = erasure.as_ref() {
                if !e.kept_rows.is_empty() {
                    eprintln!(
                        "memstore: erasure in {ns}: {} rows of records written again since they were deleted, or \
                         that can't be told from those, stay",
                        e.kept_rows.len()
                    );
                }
                if !e.left.is_empty() {
                    eprintln!(
                        "memstore: erasure in {ns}: {} records stay for a later purge, their text put lately",
                        e.left.len()
                    );
                }
            }
        }
        let Some(r) = r else {
            return Ok(None);
        };
        if let Some(e) = erasure {
            let counted = match name {
                FACTS => Some(&mut e.counts.facts),
                QUOTES => Some(&mut e.counts.quotes),
                CLOSURES => Some(&mut e.counts.closures),
                QA_LOG => Some(&mut e.counts.answers),
                _ => None,
            };
            if let Some(n) = counted {
                *n += r.removed;
            }
        }
        Ok(Some(Compacted {
            removed: r.removed,
            files_before: r.files_before,
            snapshots_before: r.snapshots_before,
            files_after: r.files_after,
            before: r.kept,
            late: r.late,
            after: r.after,
            restarts: r.restarts,
            swap_tries: r.swap_tries,
            base_files: r.base_files,
            base_rows: r.base_rows,
        }))
    }
}

/// The records whose text goes though a row of each stays, by id ([`Emptied`]).
type Emptying = Arc<HashMap<String, forgotten::Emptied>>;

/// Whether `commit`'s row of `id` is the one that stays, saying that its author forgot it.
fn says_forgotten(emptied: &Emptying, id: &str, commit: &str) -> bool {
    emptied.get(id).is_some_and(|e| e.commit == commit)
}

/// What a purge found to delete ([`Store::picked_in`]).
#[derive(Default)]
struct Picked {
    gone: HashSet<String>,
    /// The logged sessions of conversations their askers forgot whole, by id and asker: every row of each goes.
    sessions: HashSet<(String, String)>,
    /// Those sessions as conversations of their own (`transcripts/<app>/<id>`), and whose: what a client that still
    /// holds the id calls them by once the row that says which conversation it is of has gone ([`Store::mark_names`]).
    names: HashSet<(String, String)>,
    released: Released,
    /// Those that stay whole for a later purge, their text put lately.
    left: HashSet<String>,
    /// Whether a logged answer cites a deleted episode that isn't stored: one deleted before it was written, or an
    /// answer logged as an earlier purge ran.
    unwritten: bool,
    /// What their authors forgot ([`Store::forgotten_due`]).
    forgot: forgotten::Due,
}

/// Since when a purge may take each of `ids` still stored: when it was released, or was past its retention.
fn due(
    retractions: &[RecordBatch],
    episodes: &[RecordBatch],
    policy: &crate::retention::Retention,
    times: &HashMap<&str, i64>,
    ids: &HashSet<String>,
) -> HashMap<String, i64> {
    let mut released: HashMap<String, i64> = HashMap::new();
    for b in retractions {
        let commits = strings(b, "commit_id");
        for (id, c) in optional_strings(b, "episode_id").into_iter().zip(&commits) {
            if let (Some(id), Some(at)) = (id, times.get(c.as_str())) {
                let last = released.entry(id).or_insert(*at);
                *last = (*last).max(*at);
            }
        }
    }
    let mut out: HashMap<String, i64> = HashMap::new();
    for b in episodes {
        let (of, sources) = (strings(b, "episode_id"), strings(b, "source"));
        for ((id, source), at) in of
            .into_iter()
            .zip(sources)
            .zip(timestamps(b, "occurred_at"))
        {
            if !ids.contains(&id) {
                continue;
            }
            let aged = policy.max_age_us(&source);
            let aged = aged.map(|age| at.unwrap_or_default().saturating_add(age));
            let since = [released.get(&id).copied(), aged];
            let since = since.into_iter().flatten().min().unwrap_or(i64::MAX);
            let first = out.entry(id).or_insert(since);
            *first = (*first).min(since);
        }
    }
    out
}

/// Those of a purge's episodes that are current again once written again, and what was stored when they were picked: the
/// ones a delete took without holding them back (`"hold": false`), and the ones past their retention, which a new time
/// brings back. What was written since is a new record, so of these only the rows from before go. Told by commit, or by
/// data file where a row's commit isn't the ledger's, never by time. A row that can't be told (its commit hadn't landed
/// by then, its file was merged since) stays, and is counted.
#[derive(Clone, Default)]
struct Released {
    ids: HashSet<String>,
    /// The commits the ledger held.
    landed: HashSet<String>,
    /// The data files of the answer log and of each of [`CITING_TABLES`]. Listed before the ledger is read: what
    /// cites a record is stored after it, so a row in one of them cites what had been committed by then.
    files: HashMap<&'static str, HashSet<String>>,
    /// Since when a purge may take each of them, and of those that stayed ([`due`]).
    due: HashMap<String, i64>,
}

impl Released {
    /// The count of `left`, and how long the first of them has been due.
    fn waiting(&self, left: &HashSet<String>) -> Forgotten {
        let now = chrono::Utc::now().timestamp_micros();
        let secs = |id| {
            self.due
                .get(id)
                .map_or(0, |at| (now - at).max(0) / 1_000_000)
        };
        Forgotten {
            left_for_later: left.len(),
            oldest_left_secs: left.iter().map(secs).max().unwrap_or_default() as usize,
            ..Default::default()
        }
    }
}

/// Which episode rows go, by id and source.
type RowsGone<'a> = dyn Fn(&str, &str) -> bool + Send + Sync + 'a;

/// How many passes over the tables an erasure makes for records written again while it runs: a source that never stops
/// sending doesn't keep it running.
const ERASE_PASSES: usize = 3;

/// An erasure stopped at its last pass ([`ERASE_PASSES`]): this many records were still being written again.
#[derive(Debug)]
pub struct WrittenAgain(pub usize);

impl WrittenAgain {
    /// The answer to the delete that stopped.
    pub fn answer(&self) -> Value {
        json!({"error": self.to_string(), "code": "written_again", "finished": false, "left_for_later": self.0})
    }
}

impl std::fmt::Display for WrittenAgain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "not finished: {} record(s) were written again while it ran and are left for the next run. Run it again; if \
             something keeps sending them, stop that first",
            self.0
        )
    }
}

impl std::error::Error for WrittenAgain {}

/// The rows of the episodes table an erasure takes ([`Store::rows_taken`]).
#[derive(Default)]
struct Taken {
    by_id: HashMap<String, Vec<String>>,
    /// Ids with a row that stays.
    shared: HashSet<String>,
}

/// Those of [`ERASED_TABLES`] whose rows name the episodes they are drawn from or read through, each of them stored
/// before the row is.
const CITING_TABLES: [&str; 7] = [
    FEEDBACK,
    crate::scripts::SCRIPTS,
    crate::otel_calls::OTEL_CALLS,
    crate::otel_spans::OTEL_SPANS,
    crate::otel_feedback::OTEL_FEEDBACK,
    crate::otel_lists::OTEL_LISTS,
    crate::otel_scores::OTEL_SCORES,
];

/// The tables an erasure rewrites, in its order: what cites an episode first, the episodes last. The records of what
/// extractors read before the facts they read: stopped between the two, an episode written again is read again.
pub const ERASED_TABLES: [&str; 15] = [
    EXTRACTIONS,
    FACTS,
    QUOTES,
    CLOSURES,
    AGGREGATES,
    QA_LOG,
    FEEDBACK,
    crate::scripts::SCRIPTS,
    crate::otel_calls::OTEL_CALLS,
    crate::otel_spans::OTEL_SPANS,
    crate::otel_feedback::OTEL_FEEDBACK,
    crate::otel_lists::OTEL_LISTS,
    crate::otel_scores::OTEL_SCORES,
    crate::governance::TABLE,
    EPISODES,
];

/// What a deletion takes out of one namespace: the episodes `gone` names and everything drawn from them. The facts
/// citing any of them, those facts' backfilled quotes and the records of conflicts naming them ([`crate::conflicts`]:
/// rows and bodies), the records of restatements naming any of them or those facts ([`crate::corroboration`]) and of
/// what a note's writer was served naming any of them or the note ([`crate::SERVED_SOURCE_TAIL`]), the closures they
/// are evidence for, the summaries drawing on
/// any of them, the logged answers and the feedback citing any of them (or an episode no longer stored at all), the
/// rows of a session from before its person forgot some of it ([`GoneAnswer`]), the
/// review proposals citing any of them as evidence (their rows quote the proposed values) with the decisions on
/// them, the episodes' bodies and the namespace's search indexes, and the episode rows themselves (all of a gone
/// episode's,
/// or those `rows` marks by id and source). A forget, a purge on request and the nightly window's scheduled purge
/// each build one; each table's rewrite then leaves its rows out ([`Store::rewrite_in`]), in [`ERASED_TABLES`]'s
/// order. The retraction and extraction rows stay (they hold only ids).
pub struct Erasure<'a> {
    gone: HashSet<String>,
    /// Facts that go whatever they cite: a team lens's facts retracted with their team
    /// ([`Store::purgeable_lens_facts`]), whose episodes are the org's and stay.
    facts: HashSet<String>,
    /// The logged sessions that go whatever they cite ([`Picked::sessions`]).
    sessions: HashSet<(String, String)>,
    /// Whether there are logged answers citing a deleted episode that isn't stored ([`Picked::unwritten`]).
    unwritten: bool,
    rows: Option<&'a RowsGone<'a>>,
    /// Those of `gone` that may be written again meanwhile.
    released: Released,
    /// [`Erasure::naming`] and [`Erasure::gone_answers`] of those alone.
    released_naming: HashSet<String>,
    /// Those of `released` whose body and rows stay for a later purge ([`Store::delete_released`]).
    left: HashSet<String>,
    released_answers: HashMap<String, GoneAnswer>,
    /// Facts whose row stays as one written since the pick: what names them stays too.
    kept_facts: HashSet<String>,
    /// The rows citing one of `released` that stay.
    kept_rows: HashSet<u64>,
    /// Facts left out so far: their quotes go too, and the records of conflicts naming them.
    dropped_facts: HashSet<String>,
    /// The records of conflicts left out of the episodes table: their bodies go once it is rewritten.
    dropped_records: HashSet<String>,
    /// The records of restatements and of what a note's writer was served naming what goes, read when the episodes
    /// table is rewritten: they go.
    naming: Option<HashSet<String>>,
    /// The episode ids stored when the answer log is rewritten.
    stored: Option<HashSet<String>>,
    /// The data files of each table of [`CITING_TABLES`] just before `stored` was read.
    there: HashMap<&'static str, HashSet<String>>,
    /// The answers of the log with a row citing what goes (or what is no longer stored) or replacing a record, read
    /// before the log is rewritten: every row of each goes, not only the rows citing it, but those that stand in for
    /// all of it ([`GoneAnswer::replaced_by`]). A session's rows from before its end cite nothing, and one left would
    /// read as the session still open, which the sweep would end again, writing its record back.
    gone_answers: HashMap<String, GoneAnswer>,
    /// The review proposals citing a gone episode, read when the governance table is rewritten: they go, with
    /// the decisions on them.
    gone_proposals: HashSet<String>,
    /// Where only what these commits wrote is to go ([`Erasure::written_by`]).
    written_by: Option<HashSet<String>>,
    /// The commits of the rows it takes of the episodes table, read before the first table is rewritten: only rows of
    /// these go.
    seen: Option<HashSet<String>>,
    /// Those of `seen` that had not landed then, with their episodes.
    pending: HashMap<String, Vec<String>>,
    /// The episodes written again since: their rows stay ([`Store::keep_written_again`]).
    kept: HashSet<String>,
    /// Ids with a row that isn't one of `rows`: never taken whole.
    shared: HashSet<String>,
    /// Those of `gone` their authors forgot: the row that says so stays, emptied, and the text goes after it.
    emptied: Emptying,
    /// The names on the episodes' table that go with their texts ([`Store::finish_emptying`]).
    stopped_names: Vec<String>,
    /// The one of those that is this erasure's own.
    name: String,
    /// How many of `emptied` it leaves to a later purge, their text put lately.
    texts_left: usize,
    /// The single facts that go whose saved sentence stays, as it hides the same words said again.
    said: HashSet<String>,
    /// A table's rewrite failed.
    stopped: bool,
    /// How long it may still wait for an index update to stop ([`dropping::turn_wait`]).
    index_wait: chrono::Duration,
    /// What went, as the audit and `org purge` report it (`episodes` as the caller counts them).
    pub counts: Forgotten,
}

impl<'a> Erasure<'a> {
    /// Every row of the episodes `gone` names.
    pub fn of(gone: HashSet<String>) -> Self {
        Erasure {
            gone,
            facts: HashSet::new(),
            sessions: HashSet::new(),
            unwritten: false,
            rows: None,
            released: Released::default(),
            released_naming: HashSet::new(),
            left: HashSet::new(),
            released_answers: HashMap::new(),
            kept_facts: HashSet::new(),
            kept_rows: HashSet::new(),
            dropped_facts: HashSet::new(),
            dropped_records: HashSet::new(),
            naming: None,
            stored: None,
            there: HashMap::new(),
            gone_answers: HashMap::new(),
            gone_proposals: HashSet::new(),
            written_by: None,
            seen: None,
            pending: HashMap::new(),
            kept: HashSet::new(),
            shared: HashSet::new(),
            emptied: Emptying::default(),
            stopped_names: vec![],
            name: String::new(),
            texts_left: 0,
            said: HashSet::new(),
            stopped: false,
            index_wait: dropping::turn_wait(),
            counts: Forgotten::default(),
        }
    }

    /// The next pass, over the episodes `again` names.
    fn again(&self, mut again: HashSet<String>) -> Self {
        again.retain(|id| self.gone.contains(id) || !self.shared.contains(id));
        // One its author forgot that something was written of since is judged afresh, by a later purge.
        again.retain(|id| !self.emptied.contains_key(id));
        Erasure {
            rows: self.rows,
            written_by: self.written_by.clone(),
            index_wait: self.index_wait,
            ..Erasure::of(again)
        }
    }

    /// Whether it takes the row `commit` wrote of episode `id` from `source`.
    fn takes(&self, id: &str, source: &str, commit: &str) -> bool {
        match self.rows {
            Some(f) => f(id, source),
            None => self.gone.contains(id) && !says_forgotten(&self.emptied, id, commit),
        }
    }

    /// And what authors forgot themselves: the text of their records, and the rows of their single facts.
    fn forgetting(mut self, due: forgotten::Due) -> Self {
        self.gone.extend(due.emptied.keys().cloned());
        self.emptied = Arc::new(due.emptied);
        self.stopped_names = due.stopped;
        self.facts.extend(due.facts.iter().cloned());
        self.said = due.facts;
        self
    }

    /// The rows it empties: not of a record written again since it began. Emptied, its older row would harm nothing, as
    /// its newest is the one read; left as it is, it still says who hid the record and when.
    fn emptying(&self) -> Emptying {
        let mut of = self.emptied.clone();
        if of.keys().any(|id| self.kept.contains(id)) {
            Arc::make_mut(&mut of).retain(|id, _| !self.kept.contains(id));
        }
        of
    }

    /// Those of [`Erasure::held`] whose bodies go.
    fn bodies(&self) -> HashSet<String> {
        let mut out = self.held();
        out.retain(|id| !self.kept.contains(id) && !self.emptied.contains_key(id));
        out
    }

    /// Whether all it found waits for a later purge.
    pub fn takes_nothing(&self) -> bool {
        let picked = !self.gone.is_empty() || !self.facts.is_empty() || !self.sessions.is_empty();
        !picked && !self.unwritten
    }

    /// And the logged answers citing a deleted episode that isn't stored, where there are any: an erasure takes those
    /// with the rest ([`gone_answers`]).
    fn with_unwritten(mut self, any: bool) -> Self {
        self.unwritten = any;
        self
    }

    /// A table was not rewritten: the episodes stay.
    pub fn stop(&mut self) {
        self.stopped = true;
    }

    /// How many records it leaves for the next one, written again since it began.
    pub fn left(&self) -> usize {
        self.kept.len()
    }

    /// Only the rows of the episodes table `rows` marks (by id and source) go; what cites `gone` goes whole.
    fn rows(gone: HashSet<String>, rows: &'a RowsGone<'a>) -> Self {
        Erasure {
            rows: Some(rows),
            ..Erasure::of(gone)
        }
    }

    /// The episodes were these `commits`' alone: one another commit writes meanwhile is let go, not taken by a pass more.
    pub(crate) fn written_by(mut self, commits: HashSet<String>) -> Self {
        self.written_by = Some(commits);
        self
    }

    /// And the facts `facts` names, whatever they cite.
    pub fn with_facts(mut self, facts: HashSet<String>) -> Self {
        self.facts = facts;
        self
    }

    /// And every row of the logged sessions `sessions` names.
    fn with_sessions(mut self, sessions: HashSet<(String, String)>) -> Self {
        self.sessions = sessions;
        self
    }

    /// And of those `released` names, only what was stored when they were picked.
    fn releasing(mut self, released: Released) -> Self {
        self.released = released;
        self
    }

    /// The episodes that go whole, whenever a row of theirs was written.
    fn held(&self) -> HashSet<String> {
        self.gone.difference(&self.released.ids).cloned().collect()
    }

    /// How many episodes it deletes.
    pub fn episodes(&self) -> usize {
        self.gone
            .iter()
            .filter(|id| !self.kept.contains(*id) && !self.left.contains(*id))
            .count()
    }

    /// Which rows of `table` stay, as a `keep` for [`Store::rewrite`]; None if it takes nothing from the table.
    fn keep(&mut self, table: &str) -> Option<Box<Keep<'_>>> {
        let (gone, released, left) = (&self.gone, &self.released, &mut self.kept_rows);
        // Whether a row citing `eps`, stored before the pick or not, goes with one of them.
        let goes = move |eps: &str, before: bool| {
            ids_in(eps).any(|e| gone.contains(e) && (before || !released.ids.contains(e)))
        };
        // One that stays though it cites one of them.
        let mut stays = move |table: &str, file: &str, i: usize, eps: &str| {
            use std::hash::{Hash, Hasher};
            if ids_in(eps).any(|e| gone.contains(e)) {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                (table, file, i, eps).hash(&mut h);
                left.insert(h.finish());
            }
        };
        let landed = move |b: &RecordBatch| -> Vec<bool> {
            strings(b, "commit_id")
                .iter()
                .map(|c| released.landed.contains(c))
                .collect()
        };
        let old_file = move |table: &str, file: &str| {
            released.files.get(table).is_some_and(|t| t.contains(file))
        };
        match table {
            FACTS => {
                let (dropped, facts) = (&mut self.dropped_facts, &self.facts);
                let said = &mut self.said;
                let kept = &mut self.kept_facts;
                Some(Box::new(move |b, file| {
                    let (ids, landed) = (strings(b, "fact_id"), landed(b));
                    Ok(strings(b, "source_episodes")
                        .iter()
                        .zip(ids)
                        .enumerate()
                        .map(|(i, (src, id))| {
                            let by_note = goes(src, landed[i]);
                            // With the note it was in, its sentence goes too.
                            if by_note {
                                said.remove(&id);
                            }
                            let cited = facts.contains(&id) || by_note;
                            if cited {
                                dropped.insert(id);
                            } else if ids_in(src).any(|e| gone.contains(e)) {
                                stays(FACTS, file, i, src);
                                kept.insert(id);
                            }
                            Some(!cited)
                        })
                        .collect())
                }))
            }
            QUOTES => {
                let (dropped, kept) = (&self.dropped_facts, &self.kept_facts);
                let said = &self.said;
                Some(Box::new(move |b, _| {
                    Ok(strings(b, "fact_id")
                        .iter()
                        .zip(landed(b))
                        .map(|(f, before)| {
                            Some(
                                !dropped.contains(f)
                                    || (!before && kept.contains(f))
                                    || said.contains(f),
                            )
                        })
                        .collect())
                }))
            }
            // And the record that an extractor read it: the facts it read went, so the same episode written again
            // (one a delete by prefix held nothing back for) is read again.
            CLOSURES | EXTRACTIONS | AGGREGATES => {
                // Summaries paraphrase every episode of their batch: a row drawn from one of them goes too.
                let (name, column) = match table {
                    CLOSURES => (CLOSURES, "episode_id"),
                    EXTRACTIONS => (EXTRACTIONS, "episode_id"),
                    _ => (AGGREGATES, "episodes"),
                };
                Some(Box::new(move |b, file| {
                    Ok(strings(b, column)
                        .iter()
                        .zip(landed(b))
                        .enumerate()
                        .map(|(i, (eps, before))| {
                            let gone = goes(eps, before);
                            if !gone {
                                stays(name, file, i, eps);
                            }
                            Some(!gone)
                        })
                        .collect())
                }))
            }
            // A logged answer cited facts of its episodes, and feedback is on a fact of its episodes: each goes
            // with them, as does one citing an episode no longer stored at all. So does a learned script, which
            // quotes the code of the transcripts it was drawn from.
            QA_LOG => {
                let (answers, again) = (&self.gone_answers, &self.released_answers);
                let sessions = &self.sessions;
                Some(Box::new(move |b, file| {
                    let before = old_file(QA_LOG, file);
                    let (ids, askers) = (strings(b, "answer_id"), strings(b, "asker"));
                    let (eps, by) = (strings(b, "episodes"), optional_strings(b, "replaces"));
                    let mut keeps = |i: usize| {
                        let by = by[i].as_deref().unwrap_or_default();
                        let stands = |of: &HashMap<String, GoneAnswer>| {
                            of.get(&ids[i])
                                .is_none_or(|g| g.replaced_by(&askers[i], &eps[i], by))
                        };
                        // One logged since the log was read may cite what goes too.
                        let forgotten = !sessions.is_empty()
                            && sessions.contains(&(ids[i].clone(), askers[i].clone()));
                        let keep = !forgotten
                            && !goes(&eps[i], before)
                            && stands(answers)
                            && (!before || stands(again));
                        if keep {
                            stays(QA_LOG, file, i, &eps[i]);
                        }
                        keep
                    };
                    Ok((0..b.num_rows()).map(|i| Some(keeps(i))).collect())
                }))
            }
            // And a traced call, a span, feedback on either, or an item of a test set or a review queue, goes with the
            // trace it is read through (a set's or a queue's own row cites none, and stays).
            FEEDBACK
            | crate::scripts::SCRIPTS
            | crate::otel_calls::OTEL_CALLS
            | crate::otel_spans::OTEL_SPANS
            | crate::otel_feedback::OTEL_FEEDBACK
            | crate::otel_lists::OTEL_LISTS
            | crate::otel_scores::OTEL_SCORES => {
                let (stored, there) = (self.stored.as_ref(), self.there.get(table));
                let name = table.to_string();
                Some(Box::new(move |b, file| {
                    // A record is stored before a row cites it, so only a row that was there before what is stored
                    // was read tells of a record no longer stored: a newer one may cite a newer record.
                    let stored = stored.filter(|_| there.is_some_and(|t| t.contains(file)));
                    let before = old_file(&name, file);
                    Ok(strings(b, "episodes")
                        .iter()
                        .enumerate()
                        .map(|(i, eps)| {
                            let gone = goes(eps, before)
                                || stored.is_some_and(|s| ids_in(eps).any(|e| !s.contains(e)));
                            if !gone {
                                stays(&name, file, i, eps);
                            }
                            Some(!gone)
                        })
                        .collect())
                }))
            }
            // A proposal citing a gone episode goes (its rows quote what was proposed from it), and so does
            // every decision on it.
            crate::governance::TABLE => {
                let gone_proposals = &self.gone_proposals;
                Some(Box::new(move |b, _| {
                    Ok(strings(b, "body")
                        .iter()
                        .map(|body| {
                            Some(!crate::governance::names(body).is_some_and(|n| {
                                n.proposal.is_some_and(|p| gone_proposals.contains(&p))
                            }))
                        })
                        .collect())
                }))
            }
            // A record of two facts in conflict goes with either of them, as their quotes do: two bare fact ids
            // outlive nothing they name. So do the records of restatements and of what a note's writer was served
            // that name what goes, read before the rewrite (`Store::records_naming`).
            EPISODES => {
                let (rows, seen, kept) = (self.rows, self.seen.as_ref(), &mut self.kept);
                let facts = &self.kept_facts;
                let (dropped, records) = (&self.dropped_facts, &mut self.dropped_records);
                let (naming, again) = (self.naming.as_ref(), &self.released_naming);
                let left = &self.left;
                let emptied = &self.emptied;
                Some(Box::new(move |b, file| {
                    let (ids, sources) = (strings(b, "episode_id"), strings(b, "source"));
                    let documents = optional_strings(b, "document");
                    let commits = strings(b, "commit_id");
                    let landed = landed(b);
                    Ok(ids
                        .iter()
                        .zip(sources)
                        .zip(documents)
                        .zip(commits)
                        .enumerate()
                        .map(|(i, (((id, source), document), commit))| {
                            let went = |f: &str| dropped.contains(f) && !facts.contains(f);
                            let record = (source.starts_with(crate::conflicts::SOURCE)
                                && document
                                    .as_deref()
                                    .and_then(crate::conflicts::named)
                                    .is_some_and(|(a, b)| went(a) || went(b)))
                                || naming.is_some_and(|n| n.contains(id.as_str()));
                            if record {
                                records.insert(id.clone());
                            }
                            let taken = match rows {
                                Some(f) => f(id, &source),
                                None => {
                                    goes(id, landed[i])
                                        && !left.contains(id)
                                        && !says_forgotten(emptied, id, &commit)
                                }
                            };
                            // One written since the look before this rewrite stays, for the next to find.
                            if taken
                                && !released.ids.contains(id)
                                && seen.is_some_and(|s| !s.contains(&commit))
                            {
                                kept.insert(id.clone());
                            }
                            let gone = record
                                || (landed[i] && again.contains(id))
                                || (taken && !kept.contains(id));
                            if !gone
                                && rows.is_none()
                                && released.ids.contains(id)
                                && !left.contains(id)
                            {
                                stays(EPISODES, file, i, id);
                            }
                            Some(!gone)
                        })
                        .collect())
                }))
            }
            _ => None,
        }
    }
}

/// What goes of an answer of the log ([`Erasure`]): whose it is, the asker of the first row written of it, and every
/// record of it that goes or that a row of theirs replaces.
#[derive(Default)]
struct GoneAnswer {
    asker: String,
    records: HashSet<String>,
}

impl GoneAnswer {
    /// Whether a row of `asker`'s citing `episodes` and replacing `by` stands in for all of it, as the log's readers
    /// have it: a session whose person forgot some of its conversation goes on by such rows alone, and the ones from
    /// before go, with what they say.
    fn replaced_by(&self, asker: &str, episodes: &str, by: &str) -> bool {
        let by: HashSet<&str> = ids_in(by).collect();
        asker == self.asker
            && self.records.iter().all(|e| by.contains(e.as_str()))
            && !ids_in(episodes).any(|e| self.records.contains(e))
    }
}

/// The ids a comma-joined column holds.
fn ids_in(joined: &str) -> impl Iterator<Item = &str> {
    joined.split(',').map(str::trim).filter(|e| !e.is_empty())
}

/// The answers of log `rows` an erasure takes rows of: those with a row citing an episode `gone` holds, or one not in
/// `stored`, and those with a row of their asker's that replaces a record.
fn gone_answers(
    rows: &[RecordBatch],
    gone: &HashSet<String>,
    stored: Option<&HashSet<String>>,
) -> HashMap<String, GoneAnswer> {
    let mut out: HashMap<String, GoneAnswer> = HashMap::new();
    let mut replaced: Vec<(String, String, String)> = vec![];
    for b in rows {
        let (ids, askers) = (strings(b, "answer_id"), strings(b, "asker"));
        let (eps, by) = (strings(b, "episodes"), optional_strings(b, "replaces"));
        for i in 0..b.num_rows() {
            let goes = |e: &&str| gone.contains(*e) || stored.is_some_and(|s| !s.contains(*e));
            for e in ids_in(&eps[i]).filter(goes) {
                let of = out.entry(ids[i].clone()).or_default();
                of.records.insert(e.to_string());
            }
            if let Some(by) = by[i].as_ref().filter(|by| !by.is_empty()) {
                out.entry(ids[i].clone()).or_default();
                replaced.push((ids[i].clone(), askers[i].clone(), by.clone()));
            }
        }
    }
    let mut first: HashMap<String, i64> = HashMap::new();
    for b in rows {
        let (ids, askers) = (strings(b, "answer_id"), strings(b, "asker"));
        for ((id, asker), at) in ids.iter().zip(askers).zip(timestamps(b, "recorded_at")) {
            let Some(of) = out.get_mut(id) else { continue };
            let at = at.unwrap_or_default();
            if first.get(id).is_none_or(|f| at < *f) {
                first.insert(id.clone(), at);
                of.asker = asker;
            }
        }
    }
    for (id, asker, by) in replaced {
        if let Some(of) = out.get_mut(&id).filter(|of| of.asker == asker) {
            of.records.extend(ids_in(&by).map(String::from));
        }
    }
    out
}

/// The notes a profile version's body cites: every string of its JSON that is an episode id (64 hex digits), but in
/// its lines' words (`text`), which may quote anything. Nothing where the body isn't JSON.
fn profile_cites(body: &[u8]) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) if s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()) => {
                out.push(s.clone())
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            Value::Object(o) => o
                .iter()
                .filter(|(k, _)| k.as_str() != "text")
                .for_each(|(_, v)| walk(v, out)),
            _ => {}
        }
    }
    let mut out = vec![];
    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        walk(&v, &mut out);
    }
    out
}

/// Episode bodies an erasure reads or deletes at once.
const BODY_IO: usize = 32;

/// The episodes `rows` name in a commit that isn't among `landed`.
fn not_of(rows: &[RecordBatch], landed: &HashSet<String>) -> HashSet<String> {
    rows.iter()
        .flat_map(|b| {
            strings(b, "commit_id")
                .into_iter()
                .zip(strings(b, "episode_id"))
        })
        .filter(|(commit, _)| !landed.contains(commit))
        .map(|(_, id)| id)
        .collect()
}

/// Which rows of a batch of the data file at a path stay in a rewrite.
type Keep<'a> = dyn FnMut(&RecordBatch, &str) -> Result<BooleanArray> + Send + 'a;

/// A source file of a rewrite of at most this many bytes and [`WHOLE_FILE_ROWS`] rows is read whole, together with
/// its neighbours (a ledger's one-commit files are tiny and many); a bigger one is read a batch at a time.
const WHOLE_FILE_BYTES: u64 = 1 << 20;
const WHOLE_FILE_ROWS: u64 = 8 << 10;

/// The most bytes and rows of small source files a rewrite reads at once. Rows too: files of repetitive text
/// compress many times over, so their bytes on disk say little about their rows in memory.
const WHOLE_GROUP_BYTES: u64 = 16 << 20;
const WHOLE_GROUP_ROWS: u64 = 32 << 10;

/// Whether a rewrite reads `task`'s file whole ([`WHOLE_FILE_BYTES`]).
fn small_file(task: &iceberg::scan::FileScanTask) -> bool {
    task.file_size_in_bytes <= WHOLE_FILE_BYTES
        && task.record_count.is_some_and(|n| n <= WHOLE_FILE_ROWS)
}

/// How many times a rewrite's read-and-write is tried when a try fails on something transient.
const WRITE_TRIES: u32 = 3;

/// What one read of a rewrite's files ([`stream_rows`]) found: the rows kept and the rows dropped.
struct Streamed {
    kept: Digest,
    dropped: Digest,
    /// How many of the rows kept were written otherwise than they were read ([`Emptying`]).
    changed: usize,
}

impl Streamed {
    /// Whether the rows read are the table's as they are.
    fn same(&self) -> bool {
        self.dropped.rows == 0 && self.changed == 0
    }
}

/// Which rows of one file `keep` marks, as its batches come: the mask a first read of it worked out (`stored`), or
/// `keep`'s answer for each batch, kept to be stored once the file is read through.
struct FileMask {
    stored: Option<BooleanArray>,
    built: Vec<BooleanArray>,
    at: usize,
}

impl FileMask {
    fn new(stored: Option<BooleanArray>) -> Self {
        FileMask {
            stored,
            built: vec![],
            at: 0,
        }
    }

    /// The mask of `b`, the file's next batch, nulls taken as false (as a filter takes them).
    fn next(&mut self, b: &RecordBatch, file: &str, keep: &mut Keep<'_>) -> Result<BooleanArray> {
        let n = b.num_rows();
        let mask = match &self.stored {
            Some(m) => {
                anyhow::ensure!(
                    self.at + n <= m.len(),
                    "a file read again holds more rows than it did: nothing was changed"
                );
                m.slice(self.at, n)
            }
            None => {
                let m = keep(b, file)?;
                anyhow::ensure!(m.len() == n, "a keep mask of {} rows for {n}", m.len());
                let m = match arrow_array::Array::null_count(&m) {
                    0 => m,
                    _ => arrow_select::filter::prep_null_mask_filter(&m),
                };
                self.built.push(m.clone());
                m
            }
        };
        self.at += n;
        Ok(mask)
    }

    /// The whole file's mask, once it is read through.
    fn done(self) -> Result<BooleanArray> {
        match self.stored {
            Some(m) => {
                anyhow::ensure!(
                    self.at == m.len(),
                    "a file read again holds fewer rows than it did: nothing was changed"
                );
                Ok(m)
            }
            None => {
                let parts: Vec<&dyn arrow_array::Array> = self
                    .built
                    .iter()
                    .map(|m| m as &dyn arrow_array::Array)
                    .collect();
                Ok(match parts.is_empty() {
                    true => BooleanArray::from(Vec::<bool>::new()),
                    false => {
                        use arrow_array::cast::AsArray;
                        arrow_select::concat::concat(&parts)?.as_boolean().clone()
                    }
                })
            }
        }
    }
}

/// The batches of one scan task's file as they are decoded, never collected.
fn task_batches(
    table: &iceberg::table::Table,
    task: iceberg::scan::FileScanTask,
) -> Result<iceberg::scan::ArrowRecordBatchStream> {
    Ok(table
        .reader_builder()
        .build()
        .read(Box::pin(futures::stream::once(async { Ok(task) })))?
        .stream())
}

/// Read `tasks`' files in their order, filter each batch by `keep` (each file's mask is worked out once, on its first
/// read, and kept in `masks` for any later one, so `keep` sees each row once per pass and every read keeps the same
/// rows) and hand the rows kept to `out`. A file is read a batch at a time, or, when it is small, whole with its
/// small neighbours at once, so what is held is a batch or a few small files, never the table.
async fn stream_rows(
    table: &iceberg::table::Table,
    tasks: &[iceberg::scan::FileScanTask],
    masks: &mut [Option<BooleanArray>],
    keep: &mut Keep<'_>,
    change: Option<&Emptying>,
    mut out: Option<&mut RowWriter>,
) -> Result<Streamed> {
    use futures::StreamExt;
    let mut r = Streamed {
        kept: Digest::default(),
        dropped: Digest::default(),
        changed: 0,
    };
    let mut take = async |mask: &mut FileMask, file: &str, b: RecordBatch| -> Result<()> {
        let m = mask.next(&b, file, keep)?;
        // The rows split and checksummed off the async workers ([`crate::cpu::run`]), the batch going with them.
        let change = change.cloned();
        let (kept, kept_digest, dropped_digest, changed) = crate::cpu::run(move || -> Result<_> {
            let kept = arrow_select::filter::filter_record_batch(&b, &m)?;
            let dropped = match kept.num_rows() < b.num_rows() {
                true => Digest::of([&arrow_select::filter::filter_record_batch(
                    &b,
                    &arrow_arith::boolean::not(&m)?,
                )?])?,
                false => Digest::default(),
            };
            drop(b);
            let (kept, changed) = match change {
                Some(c) => forgotten::empty_rows(kept, &c)?,
                None => (kept, 0),
            };
            let digest = Digest::of([&kept])?;
            Ok((kept, digest, dropped, changed))
        })
        .await?;
        r.changed += changed;
        r.dropped = r.dropped.plus(dropped_digest);
        if kept.num_rows() > 0 {
            r.kept = r.kept.plus(kept_digest);
            if let Some(w) = out.as_deref_mut() {
                w.write(kept).await?;
            }
        }
        Ok(())
    };
    let mut i = 0;
    while i < tasks.len() {
        if !small_file(&tasks[i]) {
            let mut mask = FileMask::new(masks[i].take());
            let mut batches = task_batches(table, tasks[i].clone())?;
            while let Some(b) = batches.try_next().await? {
                take(&mut mask, &tasks[i].data_file_path, b).await?;
            }
            masks[i] = Some(mask.done()?);
            i += 1;
            continue;
        }
        let (mut end, mut bytes, mut rows) = (i, 0, 0);
        while end < tasks.len()
            && end - i < crate::LOAD_CONCURRENCY
            && small_file(&tasks[end])
            && bytes + tasks[end].file_size_in_bytes <= WHOLE_GROUP_BYTES
            && rows + tasks[end].record_count.unwrap_or_default() <= WHOLE_GROUP_ROWS
        {
            bytes += tasks[end].file_size_in_bytes;
            rows += tasks[end].record_count.unwrap_or_default();
            end += 1;
        }
        let read: Vec<Vec<RecordBatch>> = futures::stream::iter(
            tasks[i..end]
                .iter()
                .cloned()
                .map(|t| crate::read_task(table, t)),
        )
        .buffered(crate::LOAD_CONCURRENCY)
        .try_collect()
        .await?;
        for (j, batches) in read.into_iter().enumerate() {
            let mut mask = FileMask::new(masks[i + j].take());
            for b in batches {
                take(&mut mask, &tasks[i + j].data_file_path, b).await?;
            }
            masks[i + j] = Some(mask.done()?);
        }
        i = end;
    }
    Ok(r)
}

/// Write the rows of `tasks`' files that `masks` (or `keep`, for a file it doesn't hold yet) marks as new data files of
/// `table` under `dir`, uncommitted, as they are read ([`stream_rows`]): the files written, the rows kept and how many
/// went. A try that fails on something transient has its files deleted and is made again, from the masks.
async fn write_rows(
    table: &iceberg::table::Table,
    tasks: &[iceberg::scan::FileScanTask],
    masks: &mut [Option<BooleanArray>],
    keep: &mut Keep<'_>,
    change: Option<&Emptying>,
    dir: &str,
) -> Result<(Vec<iceberg::spec::DataFile>, Digest, usize)> {
    for attempt in 0u32.. {
        let mut out = RowWriter::new(table, dir)?;
        let r = match stream_rows(table, tasks, masks, keep, change, Some(&mut out)).await {
            Ok(s) => out
                .close()
                .await
                .map(|written| (written, s.kept, s.dropped.rows)),
            Err(e) => Err(e),
        };
        match r {
            Err(e) if attempt + 1 < WRITE_TRIES && crate::retry::is_transient(&e) => {
                table.file_io().delete_prefix(format!("{dir}/")).await?;
                tokio::time::sleep(crate::retry::backoff(&e, attempt)).await;
            }
            r => return r,
        }
    }
    unreachable!()
}

/// A rewrite's new data files, written a batch at a time through one rolling writer, so they are as few as its
/// target size allows (512 MB each), however the rows came.
struct RowWriter {
    table: iceberg::table::Table,
    schema: arrow_schema::SchemaRef,
    dir: String,
    inner: Option<
        iceberg::writer::base_writer::data_file_writer::DataFileWriter<
            iceberg::writer::file_writer::ParquetWriterBuilder,
            crate::DataDir,
            iceberg::writer::file_writer::location_generator::DefaultFileNameGenerator,
        >,
    >,
}

impl RowWriter {
    fn new(table: &iceberg::table::Table, dir: &str) -> Result<Self> {
        Ok(RowWriter {
            table: table.clone(),
            schema: Arc::new(iceberg::arrow::schema_to_arrow_schema(
                table.metadata().current_schema(),
            )?),
            dir: dir.trim_end_matches('/').to_string(),
            inner: None,
        })
    }

    /// Rows read from the table, matched to its current schema by name.
    async fn write(&mut self, b: RecordBatch) -> Result<()> {
        use iceberg::writer::{IcebergWriter, IcebergWriterBuilder};
        let schema = b.schema();
        let columns = schema
            .fields()
            .iter()
            .zip(b.columns())
            .map(|(f, c)| (f.name().as_str(), c.clone()))
            .collect();
        let batch = crate::table_batch(&self.table, self.schema.clone(), columns)?;
        if self.inner.is_none() {
            self.inner = Some(
                iceberg::writer::base_writer::data_file_writer::DataFileWriterBuilder::new(
                    crate::data_files_writer(&self.table, Some(&self.dir))?,
                )
                .build(None)
                .await?,
            );
        }
        self.inner
            .as_mut()
            .expect("opened above")
            .write(batch)
            .await?;
        Ok(())
    }

    /// The files written; none when no row was.
    async fn close(self) -> Result<Vec<iceberg::spec::DataFile>> {
        use iceberg::writer::IcebergWriter;
        Ok(match self.inner {
            Some(mut w) => w.close().await?,
            None => vec![],
        })
    }
}

/// The folder of namespace `ns`, where this catalog keeps a folder a namespace: beside the system tables', read off where
/// the ledger is. `<warehouse>/<ns>/<table>` (a local store), the same with one more part after it (a catalog may add
/// one of its own), or `<warehouse>/<prefix><ns>.db/<table>` (Glue). None for any other layout.
fn namespace_folder(ledger: &str, ns: &str) -> Option<String> {
    let parts: Vec<&str> = ledger.trim_end_matches('/').split('/').collect();
    let at = parts.iter().rposition(|p| *p == LEDGER)?;
    let (before, after) = parts.get(at.checked_sub(1)?)?.split_once(SYSTEM_NS)?;
    (at + 2 >= parts.len() && matches!(after, "" | ".db"))
        .then(|| format!("{}/{before}{ns}{after}", parts[..at - 1].join("/")))
}

/// The folder of table `name` of namespace `ns`, where this catalog gives a table one it can be told by: its name, in
/// the namespace's folder. None where the ledger's location has a part of the catalog's own after its name, as then
/// every table's has, and for a name that is no single folder's.
fn table_folder(ledger: &str, ns: &str, name: &str) -> Option<String> {
    let folder = namespace_folder(ledger, ns)?;
    let own = name.split(OLD_TAG).next()?;
    (ledger.trim_end_matches('/').rsplit('/').next() == Some(LEDGER)
        && !matches!(own, "" | "." | "..")
        && !own.contains(['/', '\\']))
    .then(|| format!("{folder}/{own}"))
}

/// Refuses a location that no single table or namespace can have, before anything under it is deleted: a store's root
/// or a bucket, one with a relative part, and one the ledger is in.
/// No test covers the root and bucket cases: check a change to them by hand.
fn deletable(location: &str, ledger: &str) -> Result<()> {
    let at = location.trim_end_matches('/');
    let path = at.split_once("://").map_or(at, |(_, path)| path);
    let parts = path.split('/').filter(|p| !p.is_empty());
    anyhow::ensure!(
        parts.clone().count() >= 2
            && !parts.clone().any(|p| matches!(p, "." | ".."))
            && !format!("{}/", ledger.trim_end_matches('/')).starts_with(&format!("{at}/")),
        "{location:?} isn't one table's own location: nothing there was deleted"
    );
    Ok(())
}

/// The files under `dir`, by their path in it.
async fn files_in(dir: &str, props: &HashMap<String, String>) -> Result<Vec<String>> {
    Ok(entries_in(dir, "/", true, props)
        .await?
        .into_iter()
        .filter(|p| !p.ends_with('/'))
        .collect())
}

/// What is in `path` of `dir`, by its path in `dir`; a folder's ends in `/`.
async fn entries_in(
    dir: &str,
    path: &str,
    recursive: bool,
    props: &HashMap<String, String>,
) -> Result<Vec<String>> {
    // The operator makes a local directory that is missing.
    if let Some(local) = dir.strip_prefix("file://")
        && !std::path::Path::new(local).exists()
    {
        return Ok(vec![]);
    }
    let op = crate::writer::operator(dir, props)?.layer(opendal::layers::RetryLayer::new());
    let listed = op.list_with(path).recursive(recursive).await;
    Ok(listed
        .with_context(|| format!("list {dir}"))?
        .into_iter()
        .map(|e| e.path().trim_start_matches('/').to_string())
        .filter(|p| !p.is_empty() && p != path)
        .collect())
}

/// Whether `path`, in a table's location, is one of its metadata files: its schema, properties and snapshots' counts,
/// and no row's values (a manifest has those, as its columns' bounds).
fn is_metadata(path: &str) -> bool {
    path.strip_prefix("metadata/")
        .is_some_and(|name| !name.contains('/') && name.contains(".metadata.json"))
}

/// Deletes every file in `table`'s location but its metadata files, which loading it again needs, and lists it again:
/// an error unless nothing else is left. Refused, deleting nothing, where another table is in there.
async fn empty_table(table: &iceberg::table::Table, ledger: &str) -> Result<()> {
    let io = table.file_io();
    let loc = table.metadata().location().trim_end_matches('/');
    let at = crate::platform::located(loc, io.config().props());
    empty_folder(io, loc, &at, ledger, false).await
}

/// How long a delete goes on emptying a table that is still written to: an append to a table whose files are gone gives
/// up after about 2 seconds ([`crate::retry::FILES_GONE`]).
const EMPTY_FOR: std::time::Duration = std::time::Duration::from_secs(4);
/// And how long it waits before it empties it again.
const EMPTY_AGAIN: std::time::Duration = std::time::Duration::from_millis(250);
/// How often a delete goes over a namespace's tables, as some are made again, before it says it isn't finished.
const PURGE_ROUNDS: usize = 5;

/// [`empty_table`], by the table's location: `loc` as its files are deleted, `at` as they are listed. With `all`, its
/// metadata files too. Again for [`EMPTY_FOR`] while something is left.
async fn empty_folder(
    io: &iceberg::io::FileIO,
    loc: &str,
    at: &str,
    ledger: &str,
    all: bool,
) -> Result<()> {
    let began = std::time::Instant::now();
    loop {
        let left = empty_once(io, loc, at, ledger, all).await?;
        if left == 0 {
            return Ok(());
        }
        anyhow::ensure!(
            began.elapsed() < EMPTY_FOR,
            "{loc} still holds {left} files"
        );
        tokio::time::sleep(EMPTY_AGAIN).await;
    }
}

/// One pass of [`empty_folder`]: how many files it finds left.
async fn empty_once(
    io: &iceberg::io::FileIO,
    loc: &str,
    at: &str,
    ledger: &str,
    all: bool,
) -> Result<usize> {
    let props = io.config().props();
    deletable(at, ledger)?;
    let mut found = entries_in(at, "/", false, props).await?;
    for dir in found.iter().filter(|p| p.ends_with('/')) {
        // The table's own, by the names the engine and Iceberg give them.
        if ["data/", "bodies/", "metadata/", "readers/", "stats/"].contains(&dir.as_str()) {
            continue;
        }
        let inside = entries_in(at, dir, true, props).await?;
        anyhow::ensure!(
            !inside.iter().any(|p| p.contains(".metadata.json")),
            "another table is in {loc}/{dir}: nothing there was deleted"
        );
    }
    // What holds the most text first.
    found.sort_by_key(|p| !matches!(p.as_str(), "data/" | "bodies/"));
    for p in found.iter().filter(|p| *p != "metadata/") {
        match p.ends_with('/') {
            true => io.delete_prefix(format!("{loc}/{p}")).await?,
            false => io.delete(format!("{loc}/{p}")).await?,
        }
    }
    let rest = entries_in(at, "metadata/", true, props).await?;
    let paths: Vec<String> = rest
        .iter()
        .filter(|p| !p.ends_with('/') && (all || !is_metadata(p)))
        .map(|p| format!("{loc}/{p}"))
        .collect();
    io.delete_stream(futures::stream::iter(paths)).await?;
    let left = files_in(at, props).await?;
    Ok(left.iter().filter(|p| all || !is_metadata(p)).count())
}

/// Whether the tables of a namespace one write needs may be made, by the directory: one check just before the first that
/// is missing is made, and one once they are.
///
/// Not for an org or a team that was deleted: a write that began before would make its tables again, after its delete
/// has gone over them. A name the directory doesn't know, as a local memory's or a person's own, is made as asked. What
/// is made between the two checks stays, empty, until the delete is asked again or the name is taken again.
#[derive(Default)]
pub(crate) struct Making {
    checked: tokio::sync::OnceCell<()>,
}

impl Making {
    pub(crate) async fn begins(&self, store: &Store, ns: &str) -> Result<()> {
        (self.checked)
            .get_or_try_init(|| may_make(store, ns))
            .await
            .map(|_| ())
    }

    pub(crate) async fn ended(&self, store: &Store, ns: &str) -> Result<()> {
        match self.checked.initialized() {
            true => may_make(store, ns).await,
            false => Ok(()),
        }
    }
}

/// Whether `dir` says the org or the team whose namespace `ns` is was deleted, its memory too or about to be, and has
/// none of its name now.
pub(crate) fn is_deleted(dir: &Directory, ns: &str) -> bool {
    let Some(org) = crate::cell::org_of_namespace(ns) else {
        return false;
    };
    let team = ns.split_once("__team_").map(|(_, t)| t);
    match (dir.orgs.get(org), team) {
        (None, _) => dir.purging.contains(org) || dir.purged.contains(org),
        (Some(o), Some(t)) => {
            !o.teams.contains_key(t) && (o.team_is_purged(t) || o.purge_of(t).is_some())
        }
        (Some(_), None) => false,
    }
}

async fn may_make(store: &Store, ns: &str) -> Result<()> {
    if crate::cell::org_of_namespace(ns).is_none_or(|o| o == DEFAULT_ORG) {
        return Ok(());
    }
    let dir = Box::pin(Directory::fresh(store))
        .await
        .map_err(|e| crate::retry::heard(e.context(crate::retry::NOT_CHECKED)))?;
    match is_deleted(&dir, ns) {
        true => Err(crate::retry::heard(anyhow::anyhow!(crate::retry::DELETED))),
        false => Ok(()),
    }
}

/// Delete every file `table`'s metadata references (its data files, manifests, manifest lists and metadata
/// files), as a purge does, skipping what is already gone. A purge deletes data files before the manifests that
/// list them, and manifests before the manifest lists, so a manifest list or manifest gone means what it listed
/// is gone too.
async fn delete_table_files(table: &iceberg::table::Table) -> Result<()> {
    let io = table.file_io();
    // Gone already, or deleted by another process between a look and the delete, is fine: only a file still there
    // after its delete failed fails this.
    let gone = |path: String| async move {
        if let Err(e) = io.delete(&path).await
            && io.exists(&path).await?
        {
            return Err(anyhow::Error::from(e)).with_context(|| format!("delete {path}"));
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

/// Split `table`'s current snapshot (its manifests, `entries`) for a tail compaction: a manifest whose live data
/// files are each at least `t.min_base_bytes` is the base, kept as it is; every other one's files are merged. None
/// when there are fewer than `t.min_files` of those, or the snapshot holds delete files (a whole rewrite at night
/// folds them in).
async fn split_tail(
    table: &iceberg::table::Table,
    entries: &[iceberg::spec::ManifestFile],
    t: Tail,
) -> Result<Option<Split>> {
    use futures::StreamExt;
    use iceberg::spec::{DataContentType, ManifestContentType, ManifestStatus};
    if entries
        .iter()
        .any(|m| m.content != ManifestContentType::Data)
    {
        return Ok(None);
    }
    let io = table.file_io();
    let loaded: Vec<(iceberg::spec::ManifestFile, iceberg::spec::Manifest)> =
        futures::stream::iter(entries.iter().cloned().map(|m| async move {
            let manifest = m
                .load_manifest(io)
                .await
                .with_context(|| format!("read {}", m.manifest_path))?;
            anyhow::Ok((m, manifest))
        }))
        .buffer_unordered(32)
        .try_collect()
        .await?;
    let mut split = Split {
        manifests: vec![],
        totals: (0, 0, 0),
        base: HashSet::new(),
        tail: HashSet::new(),
    };
    for (m, manifest) in loaded {
        let live: Vec<&iceberg::spec::DataFile> = manifest
            .entries()
            .iter()
            .filter(|e| e.status() != ManifestStatus::Deleted)
            .map(|e| e.data_file())
            .collect();
        if live
            .iter()
            .any(|f| f.content_type() != DataContentType::Data)
        {
            return Ok(None);
        }
        let base = !m.has_deleted_files()
            && !live.is_empty()
            && live
                .iter()
                .all(|f| f.file_size_in_bytes() >= t.min_base_bytes);
        let paths = live.iter().map(|f| f.file_path().to_string());
        if base {
            split.totals.0 += live.iter().map(|f| f.record_count()).sum::<u64>();
            split.totals.1 += live.len() as u64;
            split.totals.2 += live.iter().map(|f| f.file_size_in_bytes()).sum::<u64>();
            split.base.extend(paths);
            split.manifests.push(m);
        } else {
            split.tail.extend(paths);
        }
    }
    if split.tail.len() < t.min_files {
        return Ok(None);
    }
    Ok(Some(split))
}

/// `table` as a commit base whose current snapshot lists only `manifests` (a manifest list written for it at `path`),
/// with totals of `totals` (rows, data files, bytes), so a snapshot built on it counts what it holds. Automatic
/// commit retry is off for it: a retry would rebase onto the catalog's table and keep every file.
async fn with_manifests(
    table: &iceberg::table::Table,
    path: &str,
    manifests: &[iceberg::spec::ManifestFile],
    totals: (u64, u64, u64),
) -> Result<iceberg::table::Table> {
    use iceberg::spec::{FormatVersion, ManifestListWriter};
    let meta = table.metadata();
    let current = meta
        .current_snapshot()
        .context("a table with no snapshot has no files to replace")?;
    let out = table.file_io().new_output(path)?.writer().await?;
    let (id, parent, seq) = (
        current.snapshot_id(),
        current.parent_snapshot_id(),
        current.sequence_number(),
    );
    let mut writer = match meta.format_version() {
        FormatVersion::V1 => ManifestListWriter::v1(out, id, parent),
        FormatVersion::V2 => ManifestListWriter::v2(out, id, parent, seq),
        FormatVersion::V3 => anyhow::bail!(
            "{} is a v3 table: rewrites support v1 and v2",
            table.identifier()
        ),
    };
    writer.add_manifests(manifests.iter().cloned())?;
    writer.close().await?;
    let mut json = serde_json::to_value(meta)?;
    for s in json["snapshots"].as_array_mut().into_iter().flatten() {
        if s["snapshot-id"].as_i64() == Some(id) {
            s["manifest-list"] = json!(path);
            if let Some(summary) = s["summary"].as_object_mut() {
                summary.retain(|k, _| !k.starts_with("total-"));
                for (k, v) in [
                    ("total-records", totals.0),
                    ("total-data-files", totals.1),
                    ("total-files-size", totals.2),
                    ("total-delete-files", 0),
                    ("total-position-deletes", 0),
                    ("total-equality-deletes", 0),
                ] {
                    summary.insert(k.into(), json!(v.to_string()));
                }
            }
        }
    }
    without_retries(table, json)
}

/// `table` with `meta` as its metadata, and automatic commit retry off.
fn without_retries(
    table: &iceberg::table::Table,
    mut meta: Value,
) -> Result<iceberg::table::Table> {
    use iceberg::spec::{TableMetadata, TableProperties};
    meta["properties"][TableProperties::PROPERTY_COMMIT_NUM_RETRIES] = json!("0");
    let meta: TableMetadata = serde_json::from_value(meta)?;
    let mut builder = iceberg::table::Table::builder()
        .metadata(meta)
        .identifier(table.identifier().clone())
        .file_io(table.file_io().clone())
        .runtime(iceberg::Runtime::try_current()?);
    if let Some(loc) = table.metadata_location() {
        builder = builder.metadata_location(loc);
    }
    Ok(builder.build()?)
}

/// The newest snapshot of `table` a rewrite committed ([`REWRITE_ID_PROP`]), by sequence number. History keeps it
/// past [`crate::History::keep`] ([`crate::History::expirable`]): [`rows_kept_since`] reads it.
pub(crate) fn newest_rewrite(table: &iceberg::table::Table) -> Option<&iceberg::spec::SnapshotRef> {
    table
        .metadata()
        .snapshots()
        .filter(|s| {
            s.summary()
                .additional_properties
                .contains_key(REWRITE_ID_PROP)
        })
        .max_by_key(|s| s.sequence_number())
}

/// The sequence number a rewrite's snapshot says no row was lost since ([`ROWS_KEPT_SINCE_PROP`]): only on a
/// rewrite that dropped none.
fn kept_since_of(snap: &iceberg::spec::Snapshot) -> Option<i64> {
    let props = &snap.summary().additional_properties;
    if props.get(ROWS_REMOVED_PROP).map(String::as_str) != Some("0") {
        return None;
    }
    props.get(ROWS_KEPT_SINCE_PROP)?.parse().ok()
}

/// What a rewrite that drops no row records on its snapshot ([`ROWS_KEPT_SINCE_PROP`]), committing on `now` after
/// reading the snapshot of sequence number `read_seq`: since when the table lost no row. Only appends land between
/// the read and the commit (the swap checks it), and only a rewrite removes a data file, so: what the newest
/// rewrite before says ([`kept_since_of`]), or that rewrite's own snapshot when it says nothing (it dropped rows, or
/// was made by a binary that doesn't record it), or the read when no rewrite is left in the history.
fn kept_since_at_commit(now: &iceberg::table::Table, read_seq: i64) -> i64 {
    match newest_rewrite(now) {
        Some(r) => kept_since_of(r).unwrap_or(r.sequence_number()),
        None => read_seq,
    }
}

/// Since which sequence number `table` (its current snapshot, as read) lost no row, as its newest rewrite
/// records it ([`ROWS_KEPT_SINCE_PROP`]): a reader that saw the table at that sequence or later, and finds data
/// files gone since, knows they were merged, not erased. None (so: maybe lost) when the newest rewrite dropped rows
/// or says nothing, when another rewrite hasn't finished its sweep ([`SWEEP_PROP`] names it), or when there is no
/// rewrite in the history.
pub(crate) fn rows_kept_since(table: &iceberg::table::Table) -> Option<i64> {
    let r = newest_rewrite(table)?;
    let id = r.summary().additional_properties.get(REWRITE_ID_PROP)?;
    if let Some(sweep) = table.metadata().properties().get(SWEEP_PROP)
        && !sweep.contains(&format!("/sweep-{id}-"))
    {
        return None;
    }
    kept_since_of(r)
}

/// The commit id of try `attempt` of the rewrite `rewrite_id`: told from those two alone, so the sweep that ends a
/// stopped pass finds what its tries wrote outside its folder ([`swap_manifest`]).
fn swap_uuid(rewrite_id: &str, attempt: u32) -> Result<uuid::Uuid> {
    let id = uuid::Uuid::parse_str(rewrite_id)
        .with_context(|| format!("the rewrite id {rewrite_id}"))?;
    Ok(uuid::Uuid::from_u128(id.as_u128() ^ u128::from(attempt)))
}

/// The manifest the commit `commit_uuid` of a rewrite writes: its column bounds hold the rows' values.
fn swap_manifest(loc: &str, commit_uuid: uuid::Uuid) -> String {
    format!("{loc}/metadata/{commit_uuid}-m0.avro")
}

/// Whether `table` has the snapshot of the rewrite `rewrite_id` ([`REWRITE_ID_PROP`]).
fn has_rewrite(table: &iceberg::table::Table, rewrite_id: &str) -> bool {
    table.metadata().snapshots().any(|s| {
        s.summary()
            .additional_properties
            .get(REWRITE_ID_PROP)
            .is_some_and(|id| id == rewrite_id)
    })
}

/// The files some snapshots reference: their manifest lists, the manifests those list, the data (and delete) files
/// those name. `lenient`: a manifest list or manifest that is gone is skipped (a sweep stopped halfway deleted it,
/// after everything it named); else it is an error.
#[derive(Default)]
struct Referenced {
    lists: HashSet<String>,
    manifests: HashSet<String>,
    data: HashSet<String>,
}

async fn referenced(
    io: &iceberg::io::FileIO,
    lists: Vec<String>,
    fv: iceberg::spec::FormatVersion,
    lenient: bool,
) -> Result<Referenced> {
    use futures::StreamExt;
    let mut out = Referenced::default();
    let mut manifests = HashMap::new();
    out.lists = lists.into_iter().collect();
    let reads = futures::stream::iter(out.lists.iter().cloned().map(|list| {
        let io = io.clone();
        async move {
            let bytes = match io
                .new_input(&list)?
                .read()
                .await
                .map_err(anyhow::Error::from)
            {
                Err(e) if lenient && crate::retry::is_swept(&e) => return anyhow::Ok(vec![]),
                r => r.with_context(|| format!("read {list}"))?,
            };
            Ok(iceberg::spec::ManifestList::parse_with_version(&bytes, fv)?
                .consume_entries()
                .into_iter()
                .collect())
        }
    }))
    .buffer_unordered(32);
    let read: Vec<Vec<iceberg::spec::ManifestFile>> = reads.try_collect().await?;
    for m in read.into_iter().flatten() {
        manifests.entry(m.manifest_path.clone()).or_insert(m);
    }
    out.manifests = manifests.keys().cloned().collect();
    let loads = futures::stream::iter(manifests.into_values().map(|m| {
        let io = io.clone();
        async move {
            let manifest = match m.load_manifest(&io).await.map_err(anyhow::Error::from) {
                Err(e) if lenient && crate::retry::is_swept(&e) => return anyhow::Ok(vec![]),
                r => r.with_context(|| format!("read {}", m.manifest_path))?,
            };
            Ok(manifest
                .entries()
                .iter()
                .map(|e| e.data_file().file_path().to_string())
                .collect())
        }
    }))
    .buffer_unordered(32);
    let paths: Vec<Vec<String>> = loads.try_collect().await?;
    out.data = paths.into_iter().flatten().collect();
    Ok(out)
}

/// Delete `paths`, 32 at a time; one already gone is skipped.
async fn delete_files<'a>(
    io: &iceberg::io::FileIO,
    paths: impl Iterator<Item = &'a str>,
) -> Result<()> {
    use futures::StreamExt;
    let paths: Vec<String> = paths.map(String::from).collect();
    futures::stream::iter(paths.into_iter().map(|p| {
        let io = io.clone();
        async move {
            if let Err(e) = io.delete(&p).await
                && io.exists(&p).await?
            {
                return Err(anyhow::Error::from(e).context(format!("delete {p}")));
            }
            anyhow::Ok(())
        }
    }))
    .buffer_unordered(32)
    .try_collect::<Vec<()>>()
    .await?;
    Ok(())
}

/// The [`Digest`] of one scan task's rows, read a batch at a time.
async fn digest_task(
    table: &iceberg::table::Table,
    task: iceberg::scan::FileScanTask,
) -> Result<Digest> {
    crate::with_retries(|| async {
        let mut batches = task_batches(table, task.clone())?;
        let mut d = Digest::default();
        while let Some(b) = batches.try_next().await? {
            d = d.plus(digest_of(b).await?);
        }
        Ok(d)
    })
    .await
}

/// Scan tasks for data files of `table` (none committed yet), as a planned scan task of it (`template`) reads them.
fn scan_tasks(
    template: Option<&iceberg::scan::FileScanTask>,
    files: &[iceberg::spec::DataFile],
) -> Result<Vec<iceberg::scan::FileScanTask>> {
    if files.is_empty() {
        return Ok(vec![]);
    }
    let template = template.context("no scan task of the table to read its new files with")?;
    Ok(files
        .iter()
        .map(|f| iceberg::scan::FileScanTask {
            file_size_in_bytes: f.file_size_in_bytes(),
            start: 0,
            length: f.file_size_in_bytes(),
            record_count: Some(f.record_count()),
            data_file_path: f.file_path().to_string(),
            data_file_format: f.file_format(),
            deletes: vec![],
            partition: Some(f.partition().clone()),
            ..template.clone()
        })
        .collect())
}

/// The [`Digest`] of the rows of data files of `table` (none committed yet, [`scan_tasks`]), read a batch at a time:
/// small files many at once, a big one alone.
async fn digest_files(
    table: &iceberg::table::Table,
    template: Option<&iceberg::scan::FileScanTask>,
    files: &[iceberg::spec::DataFile],
) -> Result<Digest> {
    use futures::StreamExt;
    let (big, small): (Vec<_>, Vec<_>) = scan_tasks(template, files)?
        .into_iter()
        .partition(|t| !small_file(t));
    let mut d = futures::stream::iter(small.into_iter().map(|t| digest_task(table, t)))
        .buffer_unordered(crate::LOAD_CONCURRENCY)
        .try_fold(Digest::default(), |a, b| async move { Ok(a.plus(b)) })
        .await?;
    for t in big {
        d = d.plus(digest_task(table, t).await?);
    }
    Ok(d)
}

/// Whether the namespace `ns` is `org`'s own or one of its teams'.
fn is_of_org(ns: &str, org: &str) -> bool {
    let (own, teams) = match org {
        DEFAULT_ORG => ("memory_org".to_string(), "memory_team_".to_string()),
        _ => (
            format!("memory_org_{org}"),
            format!("memory_org_{org}__team_"),
        ),
    };
    ns == own || ns.starts_with(&teams)
}

/// Purge every namespace of `org` (its own and its teams') with its search indexes: (namespaces,
/// tables) purged, and the error of an index left to the next index round where nothing else is. Never the default
/// org's.
pub async fn purge_memory(
    store: &Store,
    org: &str,
) -> Result<(usize, usize, Option<anyhow::Error>)> {
    purge_memory_of(store, org, false).await
}

/// [`purge_memory`]; `live`, of an org that stays ([`Store::purge_namespace_of`]).
async fn purge_memory_of(
    store: &Store,
    org: &str,
    live: bool,
) -> Result<(usize, usize, Option<anyhow::Error>)> {
    anyhow::ensure!(org != DEFAULT_ORG, "the default org can't be deleted");
    let mut tables = 0;
    let mut stopped = Ok(());
    let namespaces = store.org_namespaces(org).await?;
    for ns in &namespaces {
        match store.purge_namespace_of(ns, live).await {
            Ok(n) => tables += n,
            Err(e) => stopped = first_error(stopped, ns, e),
        }
    }
    // An earlier delete's tables went, and their namespace with them, and its indexes didn't.
    for ns in dropping::all_pending(store).await? {
        if is_of_org(&ns, org)
            && !namespaces.contains(&ns)
            && let Err(e) = dropping::finish_one(store, &ns).await
        {
            stopped = first_error(stopped, &ns, e);
        }
    }
    match stopped {
        Err(e) if !e.is::<Unfinished>() => Err(e),
        left => Ok((namespaces.len(), tables, left.err())),
    }
}

/// One namespace's delete failed (`e`): logged, for the others to go on. Its error is the caller's, unless one before
/// it needs the delete run again: where only an index is left ([`Unfinished`]) nobody has to.
fn first_error(so_far: Result<()>, ns: &str, e: anyhow::Error) -> Result<()> {
    eprintln!("memstore: {ns}: its delete is not finished: {e:#}");
    match so_far {
        Err(before) if !before.is::<Unfinished>() => match (
            before.downcast_ref::<WrittenAgain>(),
            e.downcast_ref::<WrittenAgain>(),
        ) {
            (Some(a), Some(b)) => Err(WrittenAgain(a.0 + b.0).into()),
            // One that stopped partway says so before one that ran to its end.
            (Some(_), None) if !e.is::<Unfinished>() => Err(e),
            _ => Err(before),
        },
        Err(before) => Err(Unfinished::and_left(
            e,
            before
                .downcast_ref::<Unfinished>()
                .map_or(0, |u| u.left_for_later),
        )),
        Ok(()) => Err(e),
    }
}

/// Records in the audit that `what` stopped before it was finished, and what finishes it, before its caller is told.
async fn unfinished<T>(
    store: &Store,
    entry: crate::audit::Entry,
    what: &str,
    r: Result<T>,
) -> Result<T> {
    if let Err(e) = &r {
        let next = match e.downcast_ref::<WrittenAgain>() {
            Some(w) => format!(
                "{} record(s) were written again while it ran and are left for the next run, run it again to finish it",
                w.0
            ),
            None if let Some(u) = e.downcast_ref::<Unfinished>() => {
                let but = match u.left_for_later {
                    0 => String::new(),
                    n => format!(", but for {n} record(s) that wait for a later purge"),
                };
                format!(
                    "what it found to delete is erased from the tables{but}; the old search index is not deleted yet, as \
                     an update of it was still running or a file couldn't be deleted, and a server deletes it at its \
                     next index round"
                )
            }
            None => "stopped partway, run it again to finish it".into(),
        };
        let row = crate::audit::Entry {
            detail: Some(format!("{what}: unfinished ({next})")),
            ..entry
        };
        if let Err(e) = store.append_audit(&[row]).await {
            eprintln!("memstore: {what}: unfinished, and not recorded in the audit: {e:#}");
        }
    }
    r
}

/// An audit row of a delete by `actor` in `org`, its detail still to say.
fn delete_row(actor: &str, org: Option<&str>, incarnation: Option<i64>) -> crate::audit::Entry {
    crate::audit::Entry {
        at: chrono::Utc::now().timestamp_micros(),
        kind: crate::audit::Kind::Change,
        org: org.map(str::to_string),
        actor: crate::audit::clean(actor),
        scope: None,
        path: None,
        detail: None,
        owner: None,
        status: None,
        count: 1,
        reads: 0,
        writes: 0,
        incarnation,
    }
}

/// How a [`clear_org`] ended.
pub struct Clear {
    /// Whether it began: its `org.cleared` is in the directory's log, or may be, as the store didn't say. One that
    /// didn't changed nothing.
    pub begun: bool,
    pub done: Result<Value>,
}

/// `clear_org`: empty `org`'s memory and keep the org. Every namespace of it and its teams goes with its search
/// indexes, and its ledger rows with it: every episode, fact, session, note, piece of advice and lesson. Its members,
/// teams, keys and settings stay in the directory, so the same people sign in to an empty memory (a rehearsal org
/// cleared between runs, a trial org started over). The operator's alone, with the org's name in `confirm`, as a
/// delete is. For an org nobody is using while it runs: what is written to it meanwhile may outlive the clear, and may
/// go with it, also where its sender was told that it was saved.
/// Recorded in the org's audit. Run again, it clears what is there then.
///
/// One at a time, and never beside a delete of the org or a late write being taken back ([`Store::take_late`]): it
/// waits its turn as a delete does ([`finish_org_delete`]). An org deleted meanwhile, or made again under the name,
/// is not cleared.
pub async fn clear_org(store: &Store, actor: &Actor, org: &str, confirm: Option<&str>) -> Clear {
    let mut begun = false;
    let done = clear_in_turn(store, actor, org, confirm, &mut begun).await;
    Clear { begun, done }
}

async fn clear_in_turn(
    store: &Store,
    actor: &Actor,
    org: &str,
    confirm: Option<&str>,
    begun: &mut bool,
) -> Result<Value> {
    if !actor.superuser {
        return Err(refused(format!(
            "{} may not clear org {org}'s memory: only the operator (an admin key or an operator sign-in) may",
            actor.user
        )));
    }
    if crate::check_name("org", org).is_err() {
        return Err(Invalid(format!("invalid org name {org:?}")).into());
    }
    if confirm != Some(org) {
        return Err(Invalid(format!(
            "clearing deletes all of org {org}'s memory for good: confirm with \"confirm\": \"{org}\""
        ))
        .into());
    }
    if org == DEFAULT_ORG {
        return Err(Invalid("the default org's memory can't be cleared".into()).into());
    }
    // Another cell's org: refused here, never cleared halfway from a server that doesn't hold it.
    crate::cell::check_org(org)?;
    // As it is now: by an older copy, an org made again before this was asked would look made again since.
    let dir = Directory::fresh(store).await?;
    let Some(entry) = dir.orgs.get(org) else {
        return Err(refused(format!("no org {org}")));
    };
    let made = entry.created_at;
    // Before anything changes: a catalog that can't rewrite the ledger would leave the clear halfway.
    store.check_rewrites().await?;
    let deadline = chrono::Utc::now() + crate::team_purge::ASKED_WAIT;
    let turn = match Turn::acquire(store, &format!("purge:{}", Scope::org(org)?), deadline).await {
        Ok(t) => Some(t),
        Err(e) if e.is::<Unavailable>() => None,
        Err(e) if e.is::<Fenced>() => return Err(e),
        Err(e) => {
            return Err(e.context(Busy(format!(
                "the memory of org {org} is being deleted or cleared by another request: nothing cleared, try again \
                 in a minute"
            ))));
        }
    };
    let held = turn
        .as_ref()
        .map_or_else(|| store.clone(), |t| t.store(store));
    let done = clear_held(&held, actor, org, made, begun).await;
    if let Some(t) = turn {
        t.finish().await;
    }
    done
}

/// [`clear_org`], its turn taken, of the org of this name made at `made`.
async fn clear_held(
    store: &Store,
    actor: &Actor,
    org: &str,
    made: i64,
    begun: &mut bool,
) -> Result<Value> {
    // First, in the directory: from now on nothing asked or written before it is the org's, so a slow writer that
    // read it before the purge (a keep, a note's facts, a session held on a server) writes none of it after.
    let me = actor.user.clone();
    let teams = std::sync::Mutex::new(None);
    let said = store
        .append_directory_with(|dir| match dir.orgs.get(org) {
            Some(o) if o.created_at == made => {
                *teams.lock().unwrap() = Some(o.teams.keys().cloned().collect::<Vec<_>>());
                // A new op: written at the version an engine from before it stops at, rather than skipping it.
                let mut e = Event::new(&me, "org.cleared", org);
                e.version = crate::people::directory::OPS_VERSION;
                Ok(vec![e])
            }
            Some(_) => Err(refused(format!(
                "org {org} was deleted and made again while the clear waited: nothing cleared"
            ))),
            None => Err(refused(format!("no org {org}"))),
        })
        .await;
    let teams = teams.into_inner().unwrap();
    *begun = match &said {
        Ok(_) => true,
        Err(e) => teams.is_some() && crate::may_have_landed(e),
    };
    said?;
    let teams = teams.unwrap_or_default();
    let purged = purge_memory_of(store, org, true).await;
    let row = delete_row(&actor.user, Some(org), None);
    let what = format!("clear org {org}");
    let (namespaces, tables, left) = unfinished(store, row.clone(), &what, purged).await?;
    let ledger_rows = store.forget_ledger(org).await?;
    // The org and its teams are scopes again, empty, as when they were made.
    store.ensure_scope(&Scope::org(org)?).await?;
    for t in &teams {
        store.ensure_scope(&Scope::team(org, t)?).await?;
    }
    let detail = format!(
        "clear org {org}: {namespaces} namespaces and {tables} tables purged, {ledger_rows} ledger rows removed; members, teams, keys and settings kept"
    );
    store
        .append_audit(&[crate::audit::Entry {
            at: chrono::Utc::now().timestamp_micros(),
            kind: crate::audit::Kind::Change,
            org: Some(org.to_string()),
            actor: crate::audit::clean(&actor.user),
            scope: None,
            path: None,
            detail: Some(detail),
            owner: None,
            status: None,
            count: 1,
            reads: 0,
            writes: 0,
            incarnation: None,
        }])
        .await?;
    unfinished(store, row, &what, left.map_or(Ok(()), Err)).await?;
    Ok(
        serde_json::json!({"org": org, "cleared": true, "namespaces": namespaces, "tables": tables,
                          "ledger_rows": ledger_rows, "teams": teams}),
    )
}

/// A team's namespace with its search index, and its rows in the ledger: `purge_team`, and again when a purged
/// team is made again (whatever a lagging server wrote for the old team after its purge goes first). Returns the
/// tables and ledger rows removed.
pub async fn purge_team_memory(store: &Store, org: &str, team: &str) -> Result<usize> {
    // Its rows in the shared ledger (commit ids, branches, actors: none of its memory) go at the ledger's next
    // compaction ([`Store::compact_ledger`]), not here: rewriting the whole ledger for one team took most of a
    // minute on a busy production-sized catalog.
    // What its lenses wrote lives in the org's scope, tagged for the team: retracted there, so no reader sees it
    // from now on, a team made again under the name (whose tag is the same) included. The org's next purge takes
    // it out of storage ([`Store::purgeable_lens_facts`]).
    let org_scope = Scope::org(org)?;
    store.retract_lens(&org_scope, team, "purge_team").await?;
    // And the record of which episodes they read (`lens:<team>/<lens>@v<n>` in the org's `extractions`): a team
    // made again under the name reads the org's backlog afresh, rather than skipping what the old team read. A
    // team name holds no `/`, so the prefix is this team's alone.
    let prefix = format!("{}{team}/", crate::LENS_ACTOR);
    store
        .rewrite_table(&org_scope.namespace(), EXTRACTIONS, &mut |b| {
            Ok(strings(b, "extractor")
                .iter()
                .map(|by| Some(!by.starts_with(&prefix)))
                .collect())
        })
        .await?;
    store
        .purge_namespace(&Scope::team(org, team)?.namespace())
        .await
}

/// `purge_team`: delete team `team` of `org` and everything it remembered, for good: the team goes from the
/// directory first (with its keys and settings, as `delete_team` takes them), so nobody reads or writes it from then
/// on, then its namespace with its search indexes, and its rows in the ledger. The org's own memory and its other
/// teams are untouched. An org's admins in their own org and the operator, with the team's name in `confirm`; a key
/// may not. A team made again under the same name is a new, empty team: a session or note from before the purge
/// writes nothing into it ([`crate::people::directory::Org::since_in`]). Recorded in the org's audit. Run again
/// after it stopped partway (the team already gone from the directory), it purges what is left.
pub async fn purge_team(
    store: &Store,
    actor: &Actor,
    org: &str,
    team: &str,
    confirm: Option<&str>,
) -> Result<Value> {
    purge_team_if(store, actor, org, team, confirm, false).await
}

/// `finish_team_purge`: [`purge_team`] run again after it stopped partway, only while the name is still purged and not
/// made since ([`crate::people::directory::Org::team_is_purged`]), by the directory its claim commits on. A team made
/// again is never its to delete, nor the memory of one made again and then deleted keeping it: refused, deleting
/// nothing ([`crate::team_purge::NotPurged`]). An op of its own, so a server that doesn't know the condition
/// refuses the request.
pub async fn finish_team_purge(
    store: &Store,
    actor: &Actor,
    org: &str,
    team: &str,
    confirm: Option<&str>,
) -> Result<Value> {
    purge_team_if(store, actor, org, team, confirm, true).await
}

/// `finish_team_purge` as a dry run: whether the name is one it would purge (refused as it would be), and whether a
/// purge of it is still open (`purging`), running or stopped. Changes nothing.
pub async fn team_purge_state(
    store: &Store,
    actor: &Actor,
    org: &str,
    team: &str,
) -> Result<Value> {
    let dir = may_purge_team(store, actor, org, team).await?;
    let o = &dir.orgs[org];
    if !o.team_is_purged(team) {
        return Err(not_purged(org, team));
    }
    Ok(json!({"org": org, "team": team, "dry_run": true, "purging": o.purge_of(team).is_some()}))
}

fn not_purged(org: &str, team: &str) -> anyhow::Error {
    crate::team_purge::NotPurged {
        org: org.into(),
        team: team.into(),
    }
    .into()
}

/// The directory as it is now, where `actor` may purge `team` of `org` by it: one of its orgs.
async fn may_purge_team(store: &Store, actor: &Actor, org: &str, team: &str) -> Result<Directory> {
    if crate::check_name("org", org).is_err() {
        return Err(Invalid(format!("invalid org name {org:?}")).into());
    }
    if crate::check_name("team", team).is_err() {
        return Err(Invalid(format!("invalid team name {team:?}")).into());
    }
    if org == DEFAULT_ORG {
        return Err(Invalid("the default org's teams aren't purged this way".into()).into());
    }
    // Another cell's org: refused here, never purged halfway from a server that doesn't hold it.
    crate::cell::check_org(org)?;
    // As the directory is now, not as this server last folded it: a demotion, or the team made again
    // elsewhere, counts.
    let dir = Directory::fresh(store).await?;
    may_manage(
        &dir,
        actor,
        org,
        &format!("delete team {team} and its memory"),
    )?;
    if !dir.orgs.contains_key(org) {
        return Err(refused(format!("no org {org}")));
    }
    Ok(dir)
}

async fn purge_team_if(
    store: &Store,
    actor: &Actor,
    org: &str,
    team: &str,
    confirm: Option<&str>,
    only_purged: bool,
) -> Result<Value> {
    let dir = may_purge_team(store, actor, org, team).await?;
    if confirm != Some(team) {
        return Err(Invalid(format!(
            "this deletes team {org}/{team} and all of its memory for good: confirm with \"confirm\": \"{team}\""
        ))
        .into());
    }
    let had_team = dir.orgs[org].teams.contains_key(team);
    // Out of the directory and claimed as this purge in one commit: no reader or writer from then on, and no other
    // purge or remake of the name beside this one ([`crate::team_purge`]).
    let purge = TeamPurge::begin(store, &actor.user, org, team, For::Asked, |dir| {
        may_manage(
            dir,
            actor,
            org,
            &format!("delete team {team} and its memory"),
        )?;
        let Some(o) = dir.orgs.get(org) else {
            return Err(refused(format!("no org {org}")));
        };
        if only_purged && !o.team_is_purged(team) {
            return Err(not_purged(org, team));
        }
        if !o.teams.contains_key(team) {
            return Ok(vec![]);
        }
        let change = crate::people::directory::Change::DeleteTeam {
            org: org.to_string(),
            team: team.to_string(),
        };
        crate::people::directory::plan(dir, actor, &change)
    })
    .await?;
    let mut unread = None;
    let purged = match purge.delete().await {
        Ok((tables, index, why)) => {
            unread = why;
            let ended = purge.finish(&actor.user).await;
            ended.and_then(|()| index.map_or(Ok(tables), Err))
        }
        Err(e) => {
            purge.release().await;
            Err(e)
        }
    };
    // Made again while this purge ran: never answered as one to run again, which would delete the new team.
    if purged.as_ref().is_err_and(|e| !e.is::<Unfinished>()) {
        let now = Directory::fresh(store).await;
        if now.is_ok_and(|d| d.orgs.get(org).is_some_and(|o| o.teams.contains_key(team))) {
            let why = "it stopped, as the team was made again while it ran";
            let detail = format!("purge team {org}/{team}: {why}");
            audit_team_purge(store, &actor.user, org, detail).await?;
            return Err(crate::team_purge::MadeAgain {
                org: org.into(),
                team: team.into(),
            }
            .into());
        }
    }
    let row = delete_row(&actor.user, Some(org), None);
    let tables = unfinished(store, row, &format!("purge team {org}/{team}"), purged).await?;
    let detail = format!(
        "purge team {org}/{team}: {tables} tables purged; its ledger rows go at the ledger's next compaction{}{}",
        if had_team {
            ""
        } else {
            " (the team was already gone from the directory)"
        },
        unread.map_or(String::new(), |why| format!(
            "; its folder was not looked in ({why})"
        ))
    );
    audit_team_purge(store, &actor.user, org, detail).await?;
    let mut said = json!({"org": org, "team": team, "purged": true, "tables": tables});
    if let Some(why) = unread {
        said[FOLDER_NOT_CHECKED] = json!(why);
    }
    Ok(said)
}

/// A team's purge in its org's audit, as `by`'s.
pub(crate) async fn audit_team_purge(
    store: &Store,
    by: &str,
    org: &str,
    detail: String,
) -> Result<()> {
    store
        .append_audit(&[crate::audit::Entry {
            detail: Some(detail),
            ..delete_row(by, Some(org), None)
        }])
        .await
}

/// `memstore org delete`, after the directory change: purge the org's namespaces and its search indexes,
/// remove its rows from the ledger, the audit table and the key usage table, drop the settings changes of every
/// deleted org from the directory's log ([`drop_deleted_settings`]), and record the delete in the audit log under
/// no org (the org is gone; only the operator sees it). Can be run again.
pub async fn purge_org(store: &Store, actor: &str, org: &str) -> Result<usize> {
    let purged = purge_memory(store, org).await;
    let row = delete_row(actor, None, None);
    let what = format!("delete org {org}");
    let (namespaces, tables, left) = unfinished(store, row.clone(), &what, purged).await?;
    let ledger_rows = store.forget_ledger(org).await?;
    store.forget_marks(org).await?;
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
    let settings_rows = drop_deleted_settings(store, actor).await?;
    let mut e = crate::audit::Entry {
        at: chrono::Utc::now().timestamp_micros(),
        kind: crate::audit::Kind::Change,
        org: None,
        actor: crate::audit::clean(actor),
        scope: None,
        path: None,
        detail: None,
        owner: None,
        status: None,
        count: 1,
        reads: 0,
        writes: 0,
        incarnation: None,
    };
    e.detail = Some(format!(
        "delete org {org}: {namespaces} namespaces and {tables} tables purged; {ledger_rows} ledger, {audit_rows} audit, {usage_rows} key usage and {settings_rows} settings rows removed"
    ));
    store.append_audit(&[e]).await?;
    unfinished(store, row, &what, left.map_or(Ok(tables), Err)).await
}

/// The end of `delete_org`, its org out of the directory: its memory purged ([`purge_org`]), then the folders of its
/// namespaces emptied of what no table named ([`clear_org_folders`]), then the name free again (`org.purged`). One at a
/// time, under a lease: until it ends nobody can make an org of the name ([`Directory::purging`]), and one that waited
/// for another's to end deletes nothing. Can be run again, and by `delete_org` of a name purged before.
///
/// On a catalog no lease can be kept on the folders aren't looked in. Where they weren't, `org.purged` says why.
///
/// [`Directory::purging`]: crate::people::directory::Directory::purging
pub(crate) async fn finish_org_delete(store: &Store, actor: &str, org: &str) -> Result<Vec<Event>> {
    let deadline = chrono::Utc::now() + crate::team_purge::ASKED_WAIT;
    let turn = match Turn::acquire(store, &format!("purge:{}", Scope::org(org)?), deadline).await {
        Ok(t) => Some(t),
        Err(e) if e.is::<Unavailable>() => None,
        Err(e) if e.is::<Fenced>() => return Err(e),
        Err(e) => {
            return Err(e.context(Busy(format!(
                "the memory of org {org} is still being deleted: try again in a minute"
            ))));
        }
    };
    let held = turn
        .as_ref()
        .map_or_else(|| store.clone(), |t| t.store(store));
    let pending = |dir: &Directory| dir.purging.contains(org) && !dir.orgs.contains_key(org);
    let done = async {
        if !pending(&Directory::fresh(&held).await?) {
            return Ok(vec![]);
        }
        purge_org(&held, actor, org).await?;
        let looked = match turn {
            Some(_) => {
                let still = |dir: &Directory| {
                    anyhow::ensure!(
                        pending(dir),
                        "the delete of org {org} is over: another run ended it"
                    );
                    Ok(())
                };
                clear_org_folders(&held, org, &still).await
            }
            None => Ok(Some("this catalog keeps no lease")),
        };
        let what = format!("delete org {org}");
        let unread = unfinished(&held, delete_row(actor, None, None), &what, looked).await?;
        if let Some(why) = unread {
            let detail = format!("{what}: its folders were not looked in ({why})");
            let row = crate::audit::Entry {
                detail: Some(detail),
                ..delete_row(actor, None, None)
            };
            held.append_audit(&[row]).await?;
        }
        held.append_directory_with(|dir| {
            Ok(match pending(dir) {
                true => {
                    let mut e = Event::new(actor, "org.purged", org);
                    if let Some(why) = unread {
                        e = e.detail(&json!({FOLDER_NOT_CHECKED: why}).to_string());
                    }
                    vec![e]
                }
                false => vec![],
            })
        })
        .await
    }
    .await;
    if let Some(t) = turn {
        t.finish().await;
    }
    done
}

/// Whether the directory still says what is being deleted is gone, and this delete's to end: an error if not.
pub(crate) type StillGone<'a> = &'a (dyn Fn(&Directory) -> Result<()> + Sync);

/// What an org's or a team's delete answers where it couldn't look for files no table names: why.
pub const FOLDER_NOT_CHECKED: &str = "folder_not_checked";

/// Why the delete `e` ends (`org.purged`) didn't look in the org's folders, if it didn't.
pub fn folder_not_checked(e: &Event) -> Option<String> {
    let detail: Value = serde_json::from_str(e.detail.as_deref()?).ok()?;
    let why = (e.op == "org.purged").then(|| detail[FOLDER_NOT_CHECKED].as_str())??;
    Some(why.to_string())
}

/// Empties the folder of each namespace `org` has had, its own and those of every team the directory's log names
/// ([`Store::clear_folder`]): what a write under way as the tables went left there, which no catalog lists. By the exact
/// names, never by what a folder's name begins with. Why it couldn't look, if it couldn't.
async fn clear_org_folders(
    store: &Store,
    org: &str,
    still: StillGone<'_>,
) -> Result<Option<&'static str>> {
    let events = store.directory_events().await?;
    let mut names = BTreeSet::from([Scope::org(org)?.namespace()]);
    for t in events.iter().filter(|e| e.org == org) {
        if let Some(Ok(team)) = t.team.as_deref().map(|t| Scope::team(org, t)) {
            names.insert(team.namespace());
        }
    }
    for ns in &names {
        let looked = while_held(store, store.clear_folder(ns, still)).await?;
        if looked.is_some() {
            return Ok(looked);
        }
    }
    Ok(None)
}

/// Remove from the directory's log every `org.settings` change made before its org's newest `org.delete`: the
/// settings of an org that is gone, among them the context its admins wrote about it and its teams
/// ([`crate::people::directory::Settings::context`]), which would otherwise outlive it in the log and in every
/// snapshot of it. Each deleted org's, so an org deleted before this ran is cleared too; never a change made after
/// its org was created again (the new incarnation's). Returns how many changes were removed.
///
/// The fold of what is left is the same directory: a deleted org is no longer in it, and nothing of its settings
/// outlives it there. The log only loses rows, so every server whose fold counted them sees the count no longer
/// agree and replays the log at its next read ([`Store::directory`]).
///
/// Snapshots go first, by their own rule, so a run stopped after them or after the log is finished by the next:
/// every snapshot folded only up to a change before the newest delete may hold a deleted org's settings in its
/// state, and is dropped; one that folds the delete holds none. Then, if anything was dropped, a new snapshot is
/// taken of the log as it is now, and taken once more if the check against the log finds another server's,
/// folded before the rows went, newer than it. A snapshot is only a shortcut (without one, loading replays the
/// log): one that can't be taken is logged, never a reason to stop the purge.
pub async fn drop_deleted_settings(store: &Store, actor: &str) -> Result<usize> {
    let events = store.directory_events().await?;
    let mut deleted: HashMap<String, i64> = HashMap::new();
    for e in events.iter().filter(|e| e.op == "org.delete") {
        let at = deleted.entry(e.org.clone()).or_insert(e.at);
        *at = (*at).max(e.at);
    }
    let Some(newest) = deleted.values().max().copied() else {
        return Ok(0);
    };
    let snapshots = store
        .rewrite_table(SYSTEM_NS, DIRECTORY_SNAPSHOT, &mut |b| {
            Ok(timestamps(b, "at")
                .into_iter()
                .map(|at| Some(at.is_some_and(|at| at >= newest)))
                .collect())
        })
        .await?;
    let gone = |op: &str, org: &str, at: i64| {
        op == "org.settings" && deleted.get(org).is_some_and(|d| at < *d)
    };
    let removed = if events.iter().any(|e| gone(&e.op, &e.org, e.at)) {
        let mut keep = |b: &RecordBatch| -> Result<BooleanArray> {
            let (at, op, org) = (
                timestamps(b, "at"),
                optional_strings(b, "op"),
                optional_strings(b, "org"),
            );
            Ok((0..b.num_rows())
                .map(|i| match (&op[i], &org[i], at[i]) {
                    (Some(op), Some(org), Some(at)) => Some(!gone(op, org, at)),
                    _ => Some(true),
                })
                .collect())
        };
        store.rewrite_table(SYSTEM_NS, DIRECTORY, &mut keep).await?
    } else {
        0
    };
    if snapshots + removed > 0 {
        for _ in 0..2 {
            if let Err(e) = store.snapshot_directory(actor).await {
                eprintln!(
                    "directory: no snapshot taken after dropping deleted orgs' settings (loading replays the log until the next): {e:#}"
                );
                break;
            }
            match store.check_directory().await {
                Ok(c) if c.problems.is_empty() => break,
                Ok(c) => eprintln!(
                    "directory: the newest snapshot disagrees with the log after dropping deleted orgs' settings, taking another: {}",
                    c.problems.join("; ")
                ),
                Err(e) => {
                    eprintln!(
                        "directory: not checked after dropping deleted orgs' settings: {e:#}"
                    );
                    break;
                }
            }
        }
    }
    Ok(removed)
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
    let mut at = At::Start;
    let done = forget_steps(store, actor, user, org, &mut at).await;
    done.map_err(|e| at.says(&user_id(user), e))
}

/// How far a person's forget came.
enum At {
    /// Nothing changed.
    Start,
    /// Taking them out of the first org.
    Removing,
    /// They are out of this org, and what they wrote there isn't all deleted.
    Out(String),
    /// They are forgotten in one org, and not yet out of the next.
    Between,
}

impl At {
    /// `e`, what the forget of `user` failed with, and what became of it. As it is where nothing changed, and where it
    /// says that itself.
    fn says(self, user: &str, e: anyhow::Error) -> anyhow::Error {
        let again = "Run it again: that is safe, and finishes it";
        let known = e.is::<crate::people::directory::Refused>()
            || e.is::<WrittenAgain>()
            || e.is::<OrgGone>()
            || e.is::<Unfinished>()
            || crate::cell::is_other_cell(&e);
        let why = match self {
            _ if known => return e,
            At::Removing if !e.is::<Busy>() && crate::may_have_landed(&e) => {
                format!("it isn't known whether {user} was taken out of the org. {again}")
            }
            At::Start | At::Removing => return e,
            At::Out(org) => format!(
                "{user} is out of org {org}, but what they wrote there isn't all deleted yet. {again}"
            ),
            At::Between => {
                format!(
                    "{user} is forgotten in some of their orgs, but not in all of them yet. {again}"
                )
            }
        };
        e.context(ForgetStopped(why))
    }
}

/// A person's forget that stopped once something of it was done, or may have been: to be run again.
#[derive(Debug)]
pub struct ForgetStopped(String);

impl std::fmt::Display for ForgetStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ForgetStopped {}

/// A person's forget that stopped as its org was deleted, or made again, while it ran: the new org is another one.
#[derive(Debug)]
pub struct OrgGone {
    org: String,
    user: String,
}

impl OrgGone {
    /// The answer to it.
    pub fn answer(&self) -> Value {
        json!({"error": self.to_string(), "code": "org_gone", "finished": false})
    }
}

impl std::fmt::Display for OrgGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (org, user) = (&self.org, &self.user);
        write!(
            f,
            "org {org} was deleted, or made again, while {user} was being forgotten there, so this forget stopped. What \
             they wrote in the deleted org goes with its delete"
        )
    }
}

impl std::error::Error for OrgGone {}

async fn forget_steps(
    store: &Store,
    actor: &Actor,
    user: &str,
    org: Option<&str>,
    at: &mut At,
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
    // As the catalog has it now: the orgs it lists, or the one named, may have been made on another server just before.
    let dir = Directory::fresh(store).await?;
    let orgs: Vec<String> = match org {
        Some(o) => vec![o.to_string()],
        None if actor.superuser => dir.orgs.keys().cloned().collect(),
        None => return Err(refused("say which org: --org <org>".into())),
    };
    for o in &orgs {
        if crate::check_name("org", o).is_err() {
            return Err(Invalid(format!("invalid org name {o:?}")).into());
        }
        may_manage(&dir, actor, o, &format!("forget {user}"))?;
        // Another cell's org: refused before anything changes in any org, never forgotten halfway.
        crate::cell::check_org(o)?;
        if !dir.orgs.contains_key(o) {
            return Err(refused(format!("no org {o}")));
        }
    }
    // Before anything changes: a catalog that can't rewrite a table would leave the forget halfway.
    store.check_rewrites().await?;
    let me = actor.user.clone();
    let mut changes = vec![];
    let mut counts = BTreeMap::new();
    let mut left = Ok(());
    for o in &orgs {
        if matches!(at, At::Start) {
            *at = At::Removing;
        }
        // Out of the org (and so its teams) first: they write nothing more here. Checked again against
        // the directory as it is when the change commits.
        let removal = store
            .append_directory_with(|dir| {
                may_manage(dir, actor, o, &format!("forget {user}"))?;
                if !dir.orgs.contains_key(o) {
                    return Err(refused(format!("no org {o}")));
                }
                let remove = Event::new(&me, "member.remove", o)
                    .user(&user)
                    .detail(FORGET);
                // Keys imported in their name go with them, member or not (one imported before their
                // removal revoked nothing).
                let revokes = crate::people::directory::import_revokes(
                    dir,
                    &me,
                    std::slice::from_ref(&remove),
                );
                // Whether they are a member or not: a server holding what they wrote, or what a connector writes for them,
                // drops it by this alone.
                let mut out = vec![remove];
                out.extend(revokes);
                Ok(out)
            })
            .await?;
        *at = At::Out(o.clone());
        changes.extend(removal.iter().map(|e| e.describe()));
        // From here on nothing begun before it is saved in their name ([`crate::forgets`]), so what is read below is all
        // there is of theirs.
        #[cfg(debug_assertions)]
        if crate::settings::test("stop_forget").is_some_and(|w| w == "before") {
            anyhow::bail!("stopped before the mark (stop_forget)");
        }
        if let Some(began) = removal.first() {
            Box::pin(store.mark_forget(o, began.at)).await?;
        }
        #[cfg(debug_assertions)]
        if crate::settings::test("stop_forget").is_some_and(|w| w == "after") {
            anyhow::bail!("stopped after the mark (stop_forget)");
        }
        // The rights again before each step that follows, against the directory as it is then: an admin
        // demoted after the removal deletes nothing more and leaves no tombstone. What is left is safe (the
        // person is out of the org, nothing of theirs is half-deleted in a scope: each scope's forget is whole)
        // and the forget can be run again by someone who may.
        let began = removal.first().map_or(0, |e| e.at);
        // False once another run of this forget came to its end: they may be back by now, and nothing is left for this one.
        let still = |dir: &Directory| -> Result<bool> {
            let Some(now) = dir.orgs.get(o).filter(|o| o.created_at < began) else {
                return Err(OrgGone {
                    org: o.clone(),
                    user: user.clone(),
                }
                .into());
            };
            if now.forgot.get(&user).is_some_and(|f| f.ended) {
                return Ok(false);
            }
            may_manage(dir, actor, o, &format!("forget {user}")).map_err(|e| {
                refused(format!(
                    "{e:#}: {user} is out of org {o}, but what they wrote there is not all deleted yet; \
                     an admin of {o} can run the forget again to finish it"
                ))
            })?;
            Ok(true)
        };
        let by_another = format!("another run of the forget of {user} in {o} finished it");
        let mut total = Forgotten::default();
        // A platform's user: what it ingested for them alone is theirs too.
        let sole_reader = actor.via.platform.is_some();
        // The traces their own keys sent, by every key they ever had here: those the removal above revoked, and those
        // revoked before (they left earlier, or this forget is run again), are in the directory's log alone.
        let copies = crate::otel_spans::own_copies(&store.directory_events().await?, o, &user);
        let mut stopped = Ok(());
        let mut over = false;
        for ns in store.org_namespaces(o).await? {
            over = !still(&Directory::fresh(store).await?)?;
            if over {
                break;
            }
            match store.forget_in_with(&ns, &user, sole_reader, &copies).await {
                Ok(n) => total.add(&n),
                Err(e) => {
                    stopped = first_error(stopped, &ns, e);
                    continue;
                }
            }
            // An earlier forget's rows went and its indexes didn't.
            if let Err(e) = dropping::finish_one(store, &ns).await {
                stopped = first_error(stopped, &ns, e);
            }
        }
        if over || !still(&Directory::fresh(store).await?)? {
            *at = At::Between;
            changes.push(by_another);
            counts.insert(o.clone(), total);
            continue;
        }
        let row = delete_row(&actor.user, Some(o), dir.orgs.get(o).map(|o| o.created_at));
        // An index left to the next index round holds nothing else back: the person is forgotten all the same. Records
        // left do: no tombstone yet, as a tenant's user forgotten is the next member of that name, and running it
        // again would look for that one's.
        match unfinished(store, row, "forget a person", stopped).await {
            Err(e) if e.is::<Unfinished>() => left = Err(e),
            other => other?,
        }
        // Last, out of every scope's recent Home readers again: a server that read the directory before the removal
        // may have written them into a scope's file after its forget above (each server checks the directory again
        // after it writes, which covers a write after this).
        for ns in store.org_namespaces(o).await? {
            store.forget_recent_reader(&ns, &user).await?;
            // And usage a machine of theirs was sending while its rows were being deleted (a send after this finds
            // them gone: `local_usage` checks the directory again once it has written).
            store.forget_usage_days(&ns, &user).await?;
        }
        #[cfg(debug_assertions)]
        if crate::settings::test("stop_forget").is_some_and(|w| w == "last") {
            anyhow::bail!("stopped before the tombstone (stop_forget)");
        }
        let detail = serde_json::to_string(&total)?;
        let tomb = store
            .append_directory_with(|dir| {
                if !still(dir)? {
                    return Ok(vec![]);
                }
                Ok(vec![
                    Event::new(&me, "member.forget", o)
                        .user(&user)
                        .detail(&detail),
                ])
            })
            .await?;
        *at = At::Between;
        match tomb.is_empty() {
            true => changes.push(by_another),
            false => changes.extend(tomb.iter().map(|e| e.describe())),
        }
        counts.insert(o.clone(), total);
    }
    left?;
    Ok(json!({"changes": changes, "forgotten": counts}))
}

/// `memstore org purge`: delete for good what was retracted in the org (its scope and every team's, deleted
/// teams' left-over memory included), as [`Store::purge_retracted_in`] does, and record in the org's audit
/// how much went (never what). Retraction already hid it from every reader; this takes it out of storage, a
/// table rewrite per table holding such rows, so it runs in batches rather than once per delete. Can be run
/// again. Returns the counts.
pub async fn purge_retracted(store: &Store, actor: &Actor, org: &str) -> Result<Value> {
    crate::cell::check_org(org)?;
    if crate::check_name("org", org).is_err() {
        return Err(Invalid(format!("invalid org name {org:?}")).into());
    }
    let dir = Directory::load(store).await?;
    may_manage(&dir, actor, org, "purge memory")?;
    if org != DEFAULT_ORG && !dir.orgs.contains_key(org) {
        return Err(refused(format!("no org {org}")));
    }
    let mut total = Forgotten::default();
    let mut stopped = Ok(());
    for ns in store.org_namespaces(org).await? {
        match store.purge_retracted_in(&ns).await {
            Ok(n) => total.add(&n),
            Err(e) => stopped = first_error(stopped, &ns, e),
        }
    }
    let row = delete_row(
        &actor.user,
        Some(org),
        Some(dir.orgs.get(org).map_or(0, |o| o.created_at)),
    );
    let stopped = stopped.map_err(|e| Unfinished::and_left(e, total.left_for_later));
    unfinished(store, row, "purge retracted memory", stopped).await?;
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
            owner: None,
            status: None,
            count: 1,
            reads: 0,
            writes: 0,
        }])
        .await?;
    Ok(json!({"org": org, "purged": total}))
}

/// Whether `actor` may delete what `org` holds ([`forget_sources`]'s check): an org admin in their own org, the operator
/// anywhere. For a caller that must look before it names what to delete.
pub async fn may_delete_in(store: &Store, actor: &Actor, org: &str) -> Result<()> {
    let dir = Directory::load(store).await?;
    may_manage(&dir, actor, org, "delete sources")
}

/// `forget_source`: delete for good every episode of one scope (`org`, or its `team`) that `targets` name by source (an
/// exact source, or a source prefix), as an import undone: the episodes and their bodies, every fact citing any of them
/// and what was drawn from them ([`Erasure`]), the scope's search indexes, and every version of each record (one a
/// newer version only retired too). First they are retracted for every reader in one commit, holding nothing back
/// ([`Store::release_all`]): the same record sent again later is current again, as a corrected import. Then they are
/// erased from storage, as `org purge` erases. Which sources a caller may name (never the server's own) is the
/// server's to check. With `dry_run` nothing changes: it answers what would go. Org admins in their org, the operator
/// anywhere. Recorded in the org's audit: who, what was named and how much went, never what it said. Can be run again:
/// one that stopped partway finds what it left.
pub async fn forget_sources(
    store: &Store,
    actor: &Actor,
    org: &str,
    team: Option<&str>,
    targets: &[crate::AclTarget],
    named: &str,
    dry_run: bool,
) -> Result<Value> {
    crate::cell::check_org(org)?;
    if crate::check_name("org", org).is_err() {
        return Err(Invalid(format!("invalid org name {org:?}")).into());
    }
    // As the catalog has it now: what goes can't be brought back.
    let dir = Directory::fresh(store).await?;
    may_manage(&dir, actor, org, "delete sources")?;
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
    let ns = scope.namespace();
    if dry_run {
        let gone = store.stored_from(&ns, targets).await?;
        let current = store
            .current_episodes(&scope)
            .await?
            .into_keys()
            .filter(|id| gone.contains(id))
            .count();
        let facts = store.facts_citing(&ns, &gone).await?;
        return Ok(
            json!({"scope": scope.to_string(), "named": named, "dry_run": true,
                         "episodes": gone.len(), "current": current, "facts": facts}),
        );
    }
    // Before anything changes: a catalog that can't rewrite a table would leave the delete halfway.
    store.check_rewrites().await?;
    // Each step logged: the erasure takes minutes on a large scope, and only its last table's rewrite changes what a
    // dry run counts.
    let started = std::time::Instant::now();
    let label = scope.to_string();
    let log: Progress<'_> = &move |m: &str| {
        eprintln!(
            "memstore: forget_source in {label} [{:.1}s]: {m}",
            started.elapsed().as_secs_f64()
        )
    };
    // Gone for every reader at once, before the tables are rewritten one by one.
    let retracted = store.release_all(&scope, &actor.user, targets).await?;
    log(&format!("{} episodes retracted", retracted.len()));
    // Every stored version, read after the retraction, so a record sent just before it goes too.
    let gone = store.stored_from(&ns, targets).await?;
    log(&format!("{} stored episodes to erase", gone.len()));
    let erased = match gone.is_empty() {
        // An earlier delete's rows went and its indexes didn't.
        true => dropping::finish_one(store, &ns)
            .await
            .map(|_| Forgotten::default()),
        false => store.erase_episodes_with(&scope, gone, log).await,
    };
    let row = crate::audit::Entry {
        scope: Some(scope.to_string()),
        ..delete_row(
            &actor.user,
            Some(org),
            Some(known.map_or(0, |o| o.created_at)),
        )
    };
    let erased = unfinished(store, row, &format!("delete sources {named}"), erased).await?;
    let detail = format!(
        "delete sources {named}: {} ({} were current)",
        serde_json::to_string(&erased)?,
        retracted.len()
    );
    store
        .append_audit(&[crate::audit::Entry {
            at: chrono::Utc::now().timestamp_micros(),
            kind: crate::audit::Kind::Change,
            org: Some(org.to_string()),
            incarnation: Some(known.map_or(0, |o| o.created_at)),
            actor: crate::audit::clean(&actor.user),
            scope: Some(scope.to_string()),
            path: None,
            detail: Some(detail),
            owner: None,
            status: None,
            count: 1,
            reads: 0,
            writes: 0,
        }])
        .await?;
    Ok(
        json!({"scope": scope.to_string(), "named": named, "current": retracted.len(), "deleted": erased}),
    )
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
    crate::cell::check_org(org)?;
    if crate::check_name("org", org).is_err() {
        return Err(Invalid(format!("invalid org name {org:?}")).into());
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
        let policy =
            crate::retention::Retention::parse(rules).map_err(|e| Invalid(format!("{e:#}")))?;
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
                owner: None,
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
/// team's, whatever the episodes' ACLs, but what was retracted or forgotten (and the facts citing it, or a record no
/// longer stored), which no one reads until a purge deletes it. An org admin (`reader`: who they are signed in as, holding what
/// the org shares with all its members, `group:<org>.all`, as a read the directory resolves gives them) takes
/// what they may read: the org's scope and the teams they are members of (a team is isolated from the rest of
/// its org, admins included), and only the episodes their ACLs let them see and the facts all of whose
/// sources they can see, as every read path gives it to them. Never a secret, a key or a key's hash:
/// those live in the directory, which isn't exported.
pub async fn export_org(
    store: &Store,
    actor: &Actor,
    reader: Option<&crate::Principal>,
    org: &str,
) -> Result<Vec<ExportFile>> {
    crate::cell::check_org(org)?;
    if crate::check_name("org", org).is_err() {
        return Err(Invalid(format!("invalid org name {org:?}")).into());
    }
    let dir = Directory::load(store).await?;
    // Rights first: whether an org exists is no business of someone who may not manage it.
    may_manage(&dir, actor, org, "export memory")?;
    let Some(o) = dir.orgs.get(org) else {
        return Err(refused(format!("no org {org}")));
    };
    // Fail closed: only the operator exports without a reader. An admin reads the org as its members do, holding
    // what it shares with all of them: the directory found them its admin, and a read it resolves adds that, but
    // a person signed in holds nothing of it until then.
    let reader = match (actor.superuser, reader) {
        (true, _) => None,
        (false, Some(r)) => {
            let mut r = r.clone();
            let all = crate::auth::acl::org_wide(org);
            if !r.groups().contains(&all) {
                r.add_groups([all]);
            }
            Some(r)
        }
        (false, None) => return Err(refused(format!("{} may not export org {org}", actor.user))),
    };
    let reader = reader.as_ref();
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
        // Read now, not from this server's cache: what another writer deleted a moment ago stays out.
        let vis = store.fresh_visibility(&scope, MAIN).await?;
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
    let rows = store.rows_now(ns, FACTS, None).await?;
    let mut facts = vec![];
    let mut entities: BTreeMap<String, (Option<String>, usize)> = BTreeMap::new();
    for b in &rows {
        for (commit, f) in crate::decode_facts(b, "source_episodes") {
            let shown = match reader {
                None => {
                    vis.committed.contains(&commit)
                        && !vis.withheld(&f)
                        && !f.source_episodes.iter().any(|e| {
                            !vis.acls.contains_key(&**e) || vis.is_retracted(e) || forgotten(vis, e)
                        })
                }
                Some(who) => vis.allows(&commit, &f, who, None),
            };
            if !shown {
                continue;
            }
            // Ended as a reader sees it: by its own `valid_to`, or by a closure whose episode the export keeps.
            let valid_to = match reader {
                None => vis.valid_to_where(&f, |e| {
                    vis.acls.contains_key(e) && !vis.is_retracted(e) && !forgotten(vis, e)
                }),
                Some(who) => vis.valid_to(&f, who),
            };
            let e = entities.entry(f.entity.to_string()).or_default();
            e.1 += 1;
            if e.0.is_none() {
                e.0 = f.entity_type.as_deref().map(String::from);
            }
            facts.push(json!({
                "fact_id": f.fact_id, "entity": f.entity, "predicate": f.predicate, "value": f.value,
                "valid_from": f.valid_from, "valid_to": valid_to, "source_episodes": f.source_episodes,
                "quote": f.quote, "entity_type": f.entity_type, "value_type": f.value_type,
                "value_num": f.value_num(), "value_ts": f.value_ts(), "value_ref": f.value_ref,
                "unit": f.unit(), "cite": crate::cite_json(&f), "time_basis": f.time_basis,
                // A team lens's facts (`lens-<team>`) are the org's to hand over, marked as the team's reading.
                "tags": f.tags,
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

/// Whether episode `id` was forgotten (`Store::forget`): its newest ACL names no one but [`crate::FORGOTTEN`]. No
/// reader reads it, nor a fact citing it, until a purge deletes it; the operator's export leaves them out too, so
/// what a person forgot (a part of their session's transcript, a note) isn't handed on in the meantime.
fn forgotten(vis: &crate::Vis, id: &str) -> bool {
    vis.acls
        .get(id)
        .is_some_and(|a| !a.is_empty() && a.iter().all(|e| e == crate::FORGOTTEN))
}

async fn export_episodes(
    store: &Store,
    ns: &str,
    vis: &crate::Vis,
    reader: Option<&crate::Principal>,
) -> Result<Vec<Value>> {
    let table = store.table(ns, EPISODES).await?;
    let rows = store.rows_now(ns, EPISODES, None).await?;
    // The newest committed row of each episode (an ACL change adds a row).
    let mut newest: BTreeMap<String, (i64, Value)> = BTreeMap::new();
    for b in &rows {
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
                || forgotten(vis, &id[i])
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
