//! Table compaction, in `serve`'s nightly maintenance window (`maintenance`): every table of every scope, and of
//! the system namespace, merged once it holds too many data files. The directory is also compacted during the day,
//! past `AMPUP_MEMORY_DIRECTORY_COMPACT_FILES` (100) data files ([`watch_directory`]): every directory change is a
//! file, and every read of a change another server made plans them all. So is the ledger's tail, past
//! `AMPUP_MEMORY_LEDGER_TAIL_FILES` (100) data files ([`watch_ledger_tail`]). So is each scope's facts' tail, and its trace
//! spans' and calls', past `AMPUP_MEMORY_FACTS_TAIL_FILES` (100) data files ([`watch_facts_tail`]): only the small
//! files appended since the night, the large ones kept as they are. So are a scope's tables that no read's state is made from (the
//! extraction records, summary requests and feedback, [`watch_scopes`]), past `AMPUP_MEMORY_DAY_COMPACT_FILES` (200).
//!
//! Every commit appends a data file and a manifest to each table it writes, and a cold read reads them all: the
//! ledger at each server's start (thousands of files made a start take minutes), a scope's summaries at every brief
//! read (one org's grew to 4,800 files, and a cold brief read took 90 s), a scope's facts and episodes at every
//! first read of the scope. A compaction ([`crate::Store::compact_in`], as `memstore compact-ledger` does the
//! ledger) rewrites a table into as few files as it takes (512 MB each) in one compare-and-set swap, writers'
//! commits landing meanwhile carried over, the rows counted and checksummed as read, carried over and written,
//! then the replaced snapshots expired and their files deleted. It keeps every row, but a scope's summaries' older
//! runs no reader is served (a branch's newest, a workspace snapshot's and the last hour's, for cursors, are kept).
//!
//! - only the writer lease's holder, through its fenced store, so two servers never compact at once and one that
//!   lost the lease commits nothing; the system tables once a night by the default cell, a scope's in its turn;
//! - when a table holds more data files than its threshold, or (the ledger and the summaries) its last compaction
//!   is older than a day (read as of the window's close) and there are files to merge:
//!   - the ledger: `AMPUP_MEMORY_LEDGER_COMPACT_FILES` (500), `_EVERY` (24h), up to `_MAX_FILES` (100,000) and
//!     `_MAX_BYTES` (256 MiB, [`MAX_BYTES`]);
//!   - each scope's summaries: `AMPUP_MEMORY_AGGREGATES_COMPACT_FILES` (200), `_EVERY` (24h), up to `_MAX_FILES` (20,000);
//!   - every other table (facts, episodes, quotes, closures, extractions, schemas, retention, retractions, the
//!     answer log, feedback, summary requests, workspace snapshots; the directory and its snapshots, installations,
//!     key usage, the audit log and the usage book): `AMPUP_MEMORY_COMPACT_FILES` (200), by files alone unless
//!     `AMPUP_MEMORY_COMPACT_EVERY` is set, up to `AMPUP_MEMORY_COMPACT_MAX_FILES` (20,000) and `AMPUP_MEMORY_COMPACT_MAX_BYTES`
//!     (256 MiB of data files, [`MAX_BYTES`]: a rewrite's time grows with them). The audit log's rows are
//!     kept whole: merged, never dropped;
//!   - past a ceiling it is left alone and logged (`"result":"needs_cli"`; the ledger's sets
//!     `memstore_ledger_compaction_cli_needed`): `memstore compact-ledger [--aggregates <scope>]` once;
//! - a run interrupted (the server killed, the lease lost) after its swap is finished by the next night's look at
//!   the table (`"result":"swept"`), and one killed before it committed nothing (its files go with a sweep an hour
//!   later);
//! - `AMPUP_MEMORY_LEDGER_COMPACT=off`, `AMPUP_MEMORY_AGGREGATES_COMPACT=off` and `AMPUP_MEMORY_COMPACT=off` turn each off (the
//!   ledger's metrics are still kept, every maintenance round).
//!
//! Each run logs one line, counts only (`ledger compaction: {...}`, `aggregates compaction: {...}` and `table
//! compaction: {...}`, the last two with the scope and the table), and appends an audit row of kind `maintenance`
//! (the operator's view).

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::offboard::{Erasure, LedgerStatus};
use crate::{Scope, Store};

use super::State;

/// When the window compacts a table: `AMPUP_MEMORY_LEDGER_COMPACT*` (the ledger), `AMPUP_MEMORY_AGGREGATES_COMPACT*` (each
/// scope's summaries), `AMPUP_MEMORY_COMPACT*` (every other table).
#[derive(Clone, Debug)]
pub struct Config {
    pub on: bool,
    /// Compact once the table holds more data files than this...
    pub files: u64,
    /// ...or its last compaction is older than this (and there are files to merge). None: by files alone.
    pub every: Option<Duration>,
    /// Never in the window past this many data files: `memstore compact-ledger` once.
    pub max_files: u64,
    /// Nor past this many bytes of data files (a rewrite's time grows with them). None: no limit.
    pub max_bytes: Option<u64>,
}

/// The most bytes of data files a compaction rewrites, unless `_MAX_BYTES` says otherwise: 256 MiB. A rewrite once
/// held the table's rows in memory, and the ceiling was set for that: data files are written with zstd, about 4.5x
/// smaller than the rows they hold, so 256 MiB of them is about 1 GiB of rows. It reads and writes them a batch at a
/// time now (`offboard`), so the ceiling bounds how long one rewrite runs and reads back, not what it holds.
const MAX_BYTES: u64 = 256 << 20;

impl Config {
    /// The ledger's: `AMPUP_MEMORY_LEDGER_COMPACT*`. Its ceiling is a day's commits and more: every write is a ledger
    /// commit and a file, a busy deployment's day is thousands (dev: 1,200 to 6,000), and a ceiling under that
    /// (2,000, set when it was compacted hourly) had the window leave it alone every night from then on, 37,000
    /// files that a server's start took minutes to read. [`MAX_BYTES`] at most, as every other table (dev's 69,000
    /// rows are 105 MB).
    pub fn from_env() -> Result<Self> {
        Self::read(
            "AMPUP_MEMORY_LEDGER_COMPACT",
            500,
            Some(24 * 3600),
            100_000,
            Some(MAX_BYTES),
        )
    }

    /// Each scope's summaries': `AMPUP_MEMORY_AGGREGATES_COMPACT*`. Fewer files before a compaction than the
    /// ledger's (a brief read loads them all, and the table is small), and a higher ceiling: one org's had
    /// 4,800 files and 1.2 GB, which one run in the window merges in minutes.
    pub fn aggregates_from_env() -> Result<Self> {
        Self::read(
            "AMPUP_MEMORY_AGGREGATES_COMPACT",
            200,
            Some(24 * 3600),
            20_000,
            None,
        )
    }

    /// Every other table's, a scope's or the system's: `AMPUP_MEMORY_COMPACT*`. By files alone unless
    /// `AMPUP_MEMORY_COMPACT_EVERY` is set: a rewrite of a scope's facts or episodes makes every file new to its search
    /// indexes, which are then rebuilt, so it isn't done every night for a few files. At most
    /// `AMPUP_MEMORY_COMPACT_MAX_BYTES` ([`MAX_BYTES`]) of data files.
    pub fn tables_from_env() -> Result<Self> {
        Self::read("AMPUP_MEMORY_COMPACT", 200, None, 20_000, Some(MAX_BYTES))
    }

    fn read(
        name: &str,
        files: u64,
        every: Option<u64>,
        max_files: u64,
        max_bytes: Option<u64>,
    ) -> Result<Self> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let count = |k: &str, default: u64| -> Result<u64> {
            var(k).map_or(Ok(default), |v| {
                v.trim()
                    .parse::<u64>()
                    .with_context(|| format!("{k} is a number, got {v:?}"))
            })
        };
        let on = match var(name).as_deref().map(str::trim) {
            None | Some("on") => true,
            Some("off") => false,
            Some(v) => anyhow::bail!("{name} is on or off, got {v:?}"),
        };
        let every =
            match var(&format!("{name}_EVERY")) {
                None => every.map(Duration::from_secs),
                Some(v) => Some(duration(&v).with_context(|| {
                    format!("{name}_EVERY is like 24h, 90m or 3600s, got {v:?}")
                })?),
            };
        let max_bytes = match var(&format!("{name}_MAX_BYTES")) {
            None => max_bytes,
            Some(_) => Some(count(&format!("{name}_MAX_BYTES"), 0)?),
        };
        let c = Config {
            on,
            files: count(&format!("{name}_FILES"), files)?,
            every,
            max_files: count(&format!("{name}_MAX_FILES"), max_files)?,
            max_bytes,
        };
        anyhow::ensure!(
            c.max_files >= c.files,
            "{name}_MAX_FILES ({}) is below {name}_FILES ({}): the window would never compact",
            c.max_files,
            c.files
        );
        Ok(c)
    }
}

/// `24h`, `90m`, `45s`, `2d`, or a number of seconds.
pub(crate) fn duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let (n, per) = match s.char_indices().last() {
        Some((i, 'd')) => (&s[..i], 86_400),
        Some((i, 'h')) => (&s[..i], 3_600),
        Some((i, 'm')) => (&s[..i], 60),
        Some((i, 's')) => (&s[..i], 1),
        _ => (s, 1),
    };
    let n: u64 = n.trim().parse()?;
    anyhow::ensure!(n > 0, "a duration above 0");
    Ok(Duration::from_secs(n * per))
}

/// What the window does with a table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    Nothing,
    /// A rewrite committed and wasn't swept, or a pass that never landed is an hour old: sweep it.
    Sweep,
    /// Compact: past the file count, or the last compaction is too old.
    Compact(&'static str),
    /// Past the most the window compacts: the CLI, once.
    TooBig,
}

pub fn plan(c: &Config, s: &LedgerStatus, now_ms: i64) -> Plan {
    if s.unswept || s.stale_pending > 0 {
        return Plan::Sweep;
    }
    // Nothing to merge: no more files than a compaction would leave (one per 512 MB), however long ago. So a
    // compacted table is never rewritten again until commits have added files, whatever the settings.
    if s.data_files <= s.data_files_after().max(1) {
        return Plan::Nothing;
    }
    let by_files = s.data_files > c.files;
    let by_age = c.every.is_some_and(|every| {
        s.compacted_at_ms
            .is_none_or(|at| now_ms - at > every.as_millis() as i64)
    });
    if !(by_files || by_age) {
        return Plan::Nothing;
    }
    if s.data_files > c.max_files || c.max_bytes.is_some_and(|max| s.bytes > max) {
        return Plan::TooBig;
    }
    Plan::Compact(if by_files { "files" } else { "age" })
}

/// One maintenance round's look at the ledger, on every server: its status read for the metrics, nothing
/// written. A compaction runs only in the nightly window ([`run`]).
pub(super) async fn observe(st: &Arc<State>, c: &Config) {
    let store = st.store.read().unwrap().clone();
    let status = match store.ledger_status().await {
        Ok(Some(s)) => s,
        Ok(None) => return,
        Err(e) => {
            eprintln!(
                "ledger compaction: the ledger's status is unreadable: {}",
                super::writer::redacted(&e)
            );
            return;
        }
    };
    crate::metrics::LEDGER_DATA_FILES.set(status.data_files as i64);
    if let Some(at) = status.compacted_at_ms {
        crate::metrics::LEDGER_COMPACTED_AT.set(at / 1000);
    }
    let plan = plan(c, &status, chrono::Utc::now().timestamp_millis());
    crate::metrics::LEDGER_COMPACTION_CLI_NEEDED.set(i64::from(plan == Plan::TooBig));
}

impl Config {
    /// The directory's between windows: `AMPUP_MEMORY_DIRECTORY_COMPACT*` ([`watch_directory`]).
    /// Off when every table's compaction is (`AMPUP_MEMORY_COMPACT=off`).
    pub fn directory_from_env() -> Result<Self> {
        let mut c = Self::read(
            "AMPUP_MEMORY_DIRECTORY_COMPACT",
            100,
            None,
            20_000,
            Some(MAX_BYTES),
        )?;
        c.on &= Self::tables_from_env()?.on;
        Ok(c)
    }
}

/// The directory compacted during the day too, not only in the nightly window. Every directory change (an org
/// made, a key, a limit) is a commit of one file, and every server's next read of the directory after another's
/// change plans the whole table, one manifest per file; so a day of sign-ups (three changes each) made every change
/// slower than the one before. Every `AMPUP_MEMORY_DIRECTORY_COMPACT_SECS` (default 60; 0: never) the writer lease's
/// holder, through its fenced store, looks at the directory's files (one table load) and compacts it once it holds
/// more than `AMPUP_MEMORY_DIRECTORY_COMPACT_FILES` (100), as the window would: one compare-and-set swap, changes
/// committed meanwhile carried over, every row kept. The table is small (a row per change), so a rewrite takes about
/// a second, and a directory change racing it re-reads and re-plans as it does after any other server's change. Off with `AMPUP_MEMORY_DIRECTORY_COMPACT=off`, `AMPUP_MEMORY_COMPACT=off` or
/// `AMPUP_MEMORY_MAINTAIN_SECS=0`; a `serve`-role server leaves it to its cell's worker, as every background rewrite.
pub(super) fn watch_directory(st: &Arc<State>, c: Config) -> Result<()> {
    let every = std::env::var("AMPUP_MEMORY_DIRECTORY_COMPACT_SECS")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| {
            v.trim().parse::<u64>().with_context(|| {
                format!("AMPUP_MEMORY_DIRECTORY_COMPACT_SECS is a number, got {v:?}")
            })
        })
        .transpose()?
        .unwrap_or(60);
    if !c.on || every == 0 || !crate::cell::is_default() {
        return Ok(());
    }
    let st2 = st.clone();
    st.background("directory_compaction", async move {
        let st = st2;
        let table = crate::offboard::DIRECTORY_TABLE;
        let ident = iceberg::TableIdent::new(
            iceberg::NamespaceIdent::new(crate::SYSTEM_NS.into()),
            table.into(),
        );
        // Asked whether it exists only until it does (it is never dropped): no catalog read a minute for it after.
        let mut exists = false;
        loop {
            tokio::time::sleep(Duration::from_secs(every)).await;
            if !st.writer.holds() {
                continue;
            }
            // Named in a memory jump's line while it runs ([`crate::running`]).
            let _round = crate::running::running("directory_compaction round");
            let store = st.writing_store();
            if !exists {
                match store.has_table(&ident).await {
                    Ok(true) => exists = true,
                    Ok(false) => continue,
                    Err(e) => {
                        eprintln!("directory compaction: {}", super::writer::redacted(&e));
                        continue;
                    }
                }
            }
            let t = Target { scope: None, table };
            let now = chrono::Utc::now().timestamp_millis();
            // A run logs its own line and audit row; not due, it says nothing.
            if let Err(e) = run(&store, t, &c, now, None).await {
                eprintln!("directory compaction: {}", super::writer::redacted(&e));
            }
        }
    });
    Ok(())
}

/// The ledger's tail merged during the day, as a scope's facts' is ([`watch_facts_tail`]). Every commit to any scope
/// appends a file to the ledger, a busy deployment's day thousands (staging: some 300 after the night's compaction,
/// 7,000 by evening), and every full read of it reads them all: a server's start, and a reload on every server after
/// an org's delete rewrote it (30 to 60 s each, which a request reading memory waited for). Every
/// `AMPUP_MEMORY_LEDGER_TAIL_SECS` (default 600; 0: never), the first time [`first_round`] after the warm-up, outside
/// the maintenance window, the writer lease's holder in the default cell (the system tables are its) merges the
/// ledger's files under `AMPUP_MEMORY_LEDGER_TAIL_BASE_BYTES` (1 MiB) into one once it holds more than
/// `AMPUP_MEMORY_LEDGER_TAIL_FILES` (100) ([`crate::Store::compact_tail_in`]): the same compare-and-set swap as the
/// night's, commits landing meanwhile carried over, every row kept (a purged team's rows still go at night). The
/// files at or over the base size are never read: a pass merges a few hours' commits at most, and every other
/// server's next read of the ledger reads only the merged file, its rows of the others held as they were. Off with
/// `AMPUP_MEMORY_LEDGER_COMPACT=off`, `AMPUP_MEMORY_COMPACT=off` or `AMPUP_MEMORY_MAINTAIN_SECS=0`; a `serve`-role
/// server leaves it to its cell's worker. Each run logs a `ledger compaction: {...}` line with `"trigger":"tail"`
/// and appends an audit row.
pub(super) fn watch_ledger_tail(
    st: &Arc<State>,
    c: &Config,
    window: super::maintenance::Window,
) -> Result<()> {
    let every = env_count("AMPUP_MEMORY_LEDGER_TAIL_SECS", 600)?;
    let files = env_count("AMPUP_MEMORY_LEDGER_TAIL_FILES", 100)?;
    let base_bytes = env_count("AMPUP_MEMORY_LEDGER_TAIL_BASE_BYTES", 1 << 20)?;
    if every == 0 || !c.on || !Config::tables_from_env()?.on || !crate::cell::is_default() {
        return Ok(());
    }
    let first_wait = first_round(every)?;
    let st2 = st.clone();
    st.background("ledger_tail_compaction", async move {
        let st = st2;
        let open = || window.open_at(chrono::Utc::now(), None).is_some();
        warmed_up(&st).await;
        let mut wait = first_wait;
        loop {
            tokio::time::sleep(wait).await;
            wait = Duration::from_secs(every);
            if !st.writer.holds() || open() {
                continue;
            }
            // Named in a memory jump's line while it runs ([`crate::running`]).
            let _round = crate::running::running("ledger_tail_compaction round");
            let store = st.writing_store();
            // A run logs its own line and audit row; not due, it says nothing.
            let _ = tail(&store, None, crate::LEDGER, files, base_bytes).await;
        }
    });
    Ok(())
}

/// A number from the environment, `default` when unset.
fn env_count(k: &str, default: u64) -> Result<u64> {
    match std::env::var(k).ok().filter(|v| !v.trim().is_empty()) {
        None => Ok(default),
        Some(v) => v
            .trim()
            .parse::<u64>()
            .with_context(|| format!("{k} is a number, got {v:?}")),
    }
}

/// How long after the server's warm-up a daytime round runs first ([`watch_facts_tail`], [`watch_scopes`]):
/// `AMPUP_MEMORY_DAY_COMPACT_FIRST_SECS` (90), at most `every`; then every `every` seconds. A first round only a whole
/// `every` after the start never ran on a worker restarted more often than that (staging deployed about every 10
/// minutes on a busy evening; a pod that keeps restarting would be the same): its tables grew all day.
fn first_round(every: u64) -> Result<Duration> {
    Ok(Duration::from_secs(
        env_count("AMPUP_MEMORY_DAY_COMPACT_FIRST_SECS", 90)?.min(every),
    ))
}

/// Until the server's warm-up is done: the same gate as the maintenance rounds' first one, so a round doesn't
/// read the tables the warm-up is reading.
async fn warmed_up(st: &State) {
    while !st.ready.load(std::sync::atomic::Ordering::Acquire) {
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// A scope's facts compacted during the day too, the tail only (and its trace tables' the same way, [`TAIL_TABLES`],
/// with no index to update). Each extraction commit appends a small data file to
/// the scope's facts, a busy scope some fifty an hour, and a cold read plans every one; the nightly window compacts
/// them all again, but by evening a read planned hundreds. A whole rewrite by day would make every file new to the
/// search index, the large ones included, so this merges only the files appended since: every
/// `AMPUP_MEMORY_FACTS_TAIL_SECS` (default 900; 0: never), the first time [`first_round`] after the warm-up, outside
/// the maintenance window, the writer lease's holder goes over the scopes written since it last looked and, in each whose facts hold more than
/// `AMPUP_MEMORY_FACTS_TAIL_FILES` (100) data files, merges those under `AMPUP_MEMORY_FACTS_TAIL_BASE_BYTES` (1 MiB)
/// into one ([`crate::Store::compact_tail`]: the files at or over it are left as they are, never read), then
/// updates the scope's fact index, which writes only the merged rows (their vectors reused). The base size is small
/// on purpose: a merged file grows past it after a few passes and is left alone from then on, so a pass re-merges
/// and re-indexes a few hours' rows at most, never a mid-size scope's whole table; the night folds those files
/// back into one. It holds the server's
/// index turn and a heavy job's turn (`crate::priority::heavy_turn`) throughout, as the window's reindex does: an index update never reads a file the swap deletes.
/// Scopes are taken 2 s apart, and a throttled catalog ends the round. Off with `AMPUP_MEMORY_COMPACT=off` or
/// `AMPUP_MEMORY_MAINTAIN_SECS=0`; a `serve`-role server leaves it to its cell's worker. Each run logs a `table
/// compaction: {...}` line with `"trigger":"tail"` and appends an audit row.
pub(super) fn watch_facts_tail(st: &Arc<State>, window: super::maintenance::Window) -> Result<()> {
    let every = env_count("AMPUP_MEMORY_FACTS_TAIL_SECS", 900)?;
    let files = env_count("AMPUP_MEMORY_FACTS_TAIL_FILES", 100)?;
    let base_bytes = env_count("AMPUP_MEMORY_FACTS_TAIL_BASE_BYTES", 1 << 20)?;
    if every == 0 || !Config::tables_from_env()?.on {
        return Ok(());
    }
    let first_wait = first_round(every)?;
    let st2 = st.clone();
    st.background("facts_tail_compaction", async move {
        let st = st2;
        let mut walk = super::ScopeWalk::default();
        let open = || window.open_at(chrono::Utc::now(), None).is_some();
        warmed_up(&st).await;
        let mut wait = first_wait;
        loop {
            tokio::time::sleep(wait).await;
            wait = Duration::from_secs(every);
            if !st.writer.holds() || open() {
                continue;
            }
            // Named in a memory jump's line while it runs ([`crate::running`]), each scope as it starts.
            let round = crate::running::running("facts_tail_compaction round");
            let store = st.writing_store();
            let mut first = true;
            for scope in walk.next(&st, &store).await {
                if !std::mem::take(&mut first) {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                if !st.writer.holds() || open() {
                    break;
                }
                round.step(format!("facts_tail_compaction {scope}"));
                let mut settled = true;
                let mut throttled = false;
                for table in TAIL_TABLES {
                    let r = crate::log_org::with(
                        scope.org_name(),
                        tail(&store, Some(&scope), table, files, base_bytes),
                    )
                    .await;
                    match r {
                        Ok(true) => {}
                        Ok(false) => settled = false,
                        Err(e) if crate::is_transient(&e) => {
                            eprintln!(
                                "tail compaction: the catalog is throttling, the round ends at {scope}: {}",
                                super::writer::redacted(&e)
                            );
                            throttled = true;
                            break;
                        }
                        Err(_) => settled = false,
                    }
                }
                if throttled {
                    break;
                }
                if settled {
                    walk.settled(&scope);
                }
            }
        }
    });
    Ok(())
}

/// The tables [`watch_facts_tail`] merges the tail of: the facts, and a scope's traces' spans and calls. Every
/// export to `/v1/traces` appends a small file to each trace table, a busy trace org some two hundred and fifty an
/// hour, and a trace's late spans (a root that ends after its calls) are placed by a read of every one (thousands by
/// the afternoon: 25 to 45 s, against a sender's timeout).
const TAIL_TABLES: [&str; 3] = [
    crate::FACTS,
    crate::otel_spans::OTEL_SPANS,
    crate::otel_calls::OTEL_CALLS,
];

/// One scope's look at `table` for [`watch_facts_tail`] (the system's for None, [`watch_ledger_tail`]): its tail
/// merged when it holds more than `files` data files, then (the facts) its fact index updated. True when nothing is
/// left to do there until it changes; an error (logged here) is returned for the round to tell a throttled catalog.
async fn tail(
    store: &Store,
    scope: Option<&Scope>,
    table: &str,
    files: u64,
    base_bytes: u64,
) -> Result<bool> {
    let t = Target { scope, table };
    // Only a scope's facts are indexed: the trace tables and the ledger need neither the index turn nor an update.
    let indexed_scope = scope.filter(|_| table == crate::FACTS);
    let facts = indexed_scope.is_some();
    let failed = |e: anyhow::Error| {
        let mut line =
            json!({"trigger": "tail", "result": "failed", "error": super::writer::redacted(&e)});
        t.label(&mut line);
        eprintln!("{}: {line}", t.kind().0);
        e
    };
    let before = match store.status_in(scope, table).await {
        Ok(Some(s)) => s,
        Ok(None) => return Ok(true),
        Err(e) => return Err(failed(e)),
    };
    if before.data_files <= files {
        return Ok(true);
    }
    let waited = Instant::now();
    // The server's index turn, and the scope's across servers, for the swap and the update after it.
    let deadline = chrono::Utc::now() + chrono::Duration::minutes(5);
    let _indexing = match facts {
        true => match super::Indexing::wait(deadline).await {
            Some(i) => Some(i),
            None => return Ok(false),
        },
        false => None,
    };
    let turn = match indexed_scope {
        Some(scope) => Some(
            super::writer::Turn::acquire(store, &format!("index:{scope}"), deadline)
                .await
                .map_err(failed)?,
        ),
        None => None,
    };
    let indexed = match &turn {
        Some(turn) => turn.store(store),
        None => store.clone(),
    };
    // One heavy background job at a time (`crate::priority::heavy_turn`): the merge holds the tail's rows and the
    // index update their vectors, beside a full visibility build or a keep-warm touch otherwise.
    let _heavy = crate::priority::heavy_turn().await;
    // The wait for the turns is logged apart: a server killed holding the scope's lease is waited out.
    let wait = waited.elapsed();
    let started = Instant::now();
    let result = indexed
        .compact_tail_in(scope, table, base_bytes, files as usize)
        .await;
    let took = started.elapsed();
    let reindex = match (&result, indexed_scope) {
        (Ok(Some(_)), Some(scope)) => {
            let at = Instant::now();
            Some(match crate::search::update(&indexed, scope).await {
                Ok((rows, _)) => json!({"result": "ok", "fact_rows": rows,
                                        "duration_ms": at.elapsed().as_millis() as u64}),
                Err(e) => json!({"result": "failed", "error": super::writer::redacted(&e),
                                 "duration_ms": at.elapsed().as_millis() as u64}),
            })
        }
        _ => None,
    };
    if let Some(turn) = turn {
        turn.finish(&indexed).await;
    }
    // Fewer files outside the base than it takes: nothing written, nothing to say.
    if matches!(result, Ok(None)) {
        return Ok(true);
    }
    let after = store.status_in(scope, table).await.ok().flatten();
    let mut line = json!({
        "trigger": "tail",
        "data_files_before": before.data_files,
        "rows_before": before.rows,
        "bytes_before": before.bytes,
        "duration_ms": took.as_millis() as u64,
        "turn_wait_ms": wait.as_millis() as u64,
    });
    t.label(&mut line);
    let o = line.as_object_mut().unwrap();
    if let Some(a) = &after {
        o.insert("data_files_after".into(), json!(a.data_files));
        o.insert("rows_after".into(), json!(a.rows));
        o.insert("bytes_after".into(), json!(a.bytes));
    }
    let outcome = match &result {
        Ok(Some(c)) => {
            o.insert("base_files".into(), json!(c.base_files));
            o.insert("base_rows".into(), json!(c.base_rows));
            o.insert("files_merged".into(), json!(c.files_before));
            o.insert("rows_merged".into(), json!(c.before.rows));
            o.insert("rows_carried_over".into(), json!(c.late.rows));
            o.insert("swap_tries".into(), json!(c.swap_tries));
            o.insert("restarts".into(), json!(c.restarts));
            "ok"
        }
        Ok(None) => "not_due",
        Err(e) => {
            o.insert("error".into(), json!(super::writer::redacted(e)));
            "failed"
        }
    };
    o.insert("result".into(), json!(outcome));
    if let Some(r) = reindex {
        o.insert("reindex".into(), r);
    }
    let n = |k: &str| line.get(k).and_then(Value::as_u64).unwrap_or(0);
    let reindex_ms = line
        .pointer("/reindex/duration_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let counts = [
        ("rows", n("rows_after")),
        ("rows_merged", n("rows_merged")),
        ("rows_carried_over", n("rows_carried_over")),
        ("data_files_before", n("data_files_before")),
        ("data_files_after", n("data_files_after")),
        ("bytes_before", n("bytes_before")),
        ("bytes_after", n("bytes_after")),
        ("duration_ms", n("duration_ms")),
        ("reindex_ms", reindex_ms),
    ];
    audit(store, t.kind().1, outcome, &counts, &mut line).await;
    eprintln!("{}: {line}", t.kind().0);
    result.map(|_| true)
}

impl Config {
    /// A scope's tables between windows: `AMPUP_MEMORY_DAY_COMPACT*` ([`watch_scopes`]). Fewer bytes at most than the
    /// window's (64 MiB of zstd files, about 256 MB of rows): a rewrite by day runs beside the day's reads. Off when
    /// every table's compaction is.
    pub fn day_from_env() -> Result<Self> {
        let mut c = Self::read(
            "AMPUP_MEMORY_DAY_COMPACT",
            200,
            None,
            20_000,
            Some(64 << 20),
        )?;
        c.on &= Self::tables_from_env()?.on;
        Ok(c)
    }
}

/// The scope tables a rewrite by day may take ([`watch_scopes`]), the default of
/// `AMPUP_MEMORY_DAY_COMPACT_TABLES`. Only tables no read's state is made from: a rewrite gives every row a new
/// file, which the others can't take as "nothing changed":
/// - the facts and the episodes: the search indexes cover whole files, so a rewrite is followed by a reindex
///   (20 minutes on a large org), which the window does (by day only the facts' small files are merged, apart:
///   [`watch_facts_tail`]);
/// - the episodes, quotes, schemas, closures, retractions, retention and decisions: each server builds the scope's
///   visibility from them again, in full;
/// - the answer log: an answer kept past a write that read the log ([`crate::kept_answers::Log`]) is worked out
///   again before it is served, as after a removal;
/// - the summaries: their compaction drops the older runs.
const DAY_TABLES: [&str; 3] = [crate::EXTRACTIONS, crate::AGG_REQUESTS, crate::FEEDBACK];

/// The tables `AMPUP_MEMORY_DAY_COMPACT_TABLES` names (comma-separated, `none` for none), or [`DAY_TABLES`]; only those.
fn day_tables() -> Result<Vec<&'static str>> {
    let Some(v) = std::env::var("AMPUP_MEMORY_DAY_COMPACT_TABLES")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        return Ok(DAY_TABLES.to_vec());
    };
    if v.trim() == "none" {
        return Ok(vec![]);
    }
    v.split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| {
            DAY_TABLES.iter().copied().find(|d| *d == t).ok_or_else(|| {
                anyhow::anyhow!(
                    "AMPUP_MEMORY_DAY_COMPACT_TABLES names {t:?}, which is compacted only in the window: by day only {}",
                    DAY_TABLES.join(", ")
                )
            })
        })
        .collect()
}

/// A scope's tables compacted during the day too, not only in the nightly window. Every commit adds a data file to
/// each table it writes, and a cold read plans them all: by the afternoon a busy org's extraction records were back
/// at hundreds of files (1,392 one night), read cold at each server's start. Every `AMPUP_MEMORY_DAY_COMPACT_SECS`
/// (default 900; 0: never), the first time [`first_round`] after the warm-up, the writer lease's holder goes over its
/// cell's scopes written since it last found them settled ([`super::ScopeWalk`]), one at a time and [`DAY_PACE`]
/// apart, and compacts each of [`day_tables`] past
/// `AMPUP_MEMORY_DAY_COMPACT_FILES` (200) data files, as the window would: one compare-and-set swap, writes landing
/// meanwhile carried over, every row kept, and the same log line and audit row; each rewrite takes a heavy job's
/// turn (`crate::priority::heavy_turn`). Never while the window is open
/// (the window does it), never past `AMPUP_MEMORY_DAY_COMPACT_MAX_BYTES` (64 MiB), and a refusal for load (429, 503)
/// ends the round. Off with `AMPUP_MEMORY_DAY_COMPACT=off`, `AMPUP_MEMORY_COMPACT=off` or
/// `AMPUP_MEMORY_DAY_COMPACT_TABLES=none`; a `serve`-role server leaves it to its cell's worker, as every background
/// rewrite.
pub(super) fn watch_scopes(
    st: &Arc<State>,
    c: Config,
    window: super::maintenance::Window,
) -> Result<()> {
    let every = env_count("AMPUP_MEMORY_DAY_COMPACT_SECS", 900)?;
    let tables = day_tables()?;
    if !c.on || every == 0 || tables.is_empty() {
        return Ok(());
    }
    let first_wait = first_round(every)?;
    let st2 = st.clone();
    st.background("day_compaction", async move {
        let st = st2;
        let mut walk = super::ScopeWalk::default();
        warmed_up(&st).await;
        let mut wait = first_wait;
        loop {
            tokio::time::sleep(wait).await;
            wait = Duration::from_secs(every);
            if !st.writer.holds() || window.open_at(chrono::Utc::now(), None).is_some() {
                continue;
            }
            // Named in a memory jump's line while it runs ([`crate::running`]), each scope as it starts.
            let round = crate::running::running("day_compaction round");
            let store = st.writing_store();
            for scope in walk.next(&st, &store).await {
                if !st.writer.holds() {
                    break;
                }
                round.step(format!("day_compaction {scope}"));
                let (settled, throttled) =
                    crate::log_org::with(scope.org_name(), day_turn(&store, &scope, &c, &tables))
                        .await;
                if settled {
                    walk.settled(&scope);
                }
                if throttled {
                    break;
                }
                tokio::time::sleep(DAY_PACE).await;
            }
        }
    });
    Ok(())
}

/// The pause between two scopes' turns by day, so a round's catalog reads and rewrites never come as a burst.
const DAY_PACE: Duration = Duration::from_secs(2);

/// One scope's turn by day: whether every table was looked at (the scope is then settled until its next write),
/// and whether the catalog or the store refused for load (the round ends).
async fn day_turn(store: &Store, scope: &Scope, c: &Config, tables: &[&str]) -> (bool, bool) {
    let there = match store.tables_in(Some(scope)).await {
        Ok(t) => t,
        Err(e) => {
            eprintln!(
                "day compaction: {scope}'s tables not listed: {}",
                super::writer::redacted(&e)
            );
            return (false, crate::is_transient(&e));
        }
    };
    let mut settled = true;
    for table in tables.iter().filter(|t| there.contains(**t)) {
        let t = Target {
            scope: Some(scope),
            table,
        };
        // Only a table due takes a heavy job's turn (`crate::priority::heavy_turn`): a rewrite reads and writes it all.
        let now = chrono::Utc::now().timestamp_millis();
        let due = match store.status_listed(t.scope, t.table).await {
            Ok(status) => !matches!(plan(c, &status, now), Plan::Nothing),
            Err(e) => {
                eprintln!(
                    "day compaction: {}: {}",
                    t.name(),
                    super::writer::redacted(&e)
                );
                if crate::is_transient(&e) {
                    return (false, true);
                }
                settled = false;
                continue;
            }
        };
        if !due {
            continue;
        }
        let _heavy = crate::priority::heavy_turn().await;
        // A run logs its own line and audit row.
        if let Err(e) = run(store, t, c, now, None).await {
            eprintln!(
                "day compaction: {}: {}",
                t.name(),
                super::writer::redacted(&e)
            );
            settled = false;
            if crate::is_transient(&e) {
                return (false, true);
            }
        }
    }
    (settled, false)
}

/// A table the window compacts: a scope's (`scope`), or the system's (None).
#[derive(Clone, Copy, Debug)]
pub(super) struct Target<'a> {
    pub scope: Option<&'a Scope>,
    pub table: &'a str,
}

impl Target<'_> {
    fn is_ledger(&self) -> bool {
        self.scope.is_none() && self.table == crate::offboard::LEDGER_TABLE
    }

    fn is_aggregates(&self) -> bool {
        self.scope.is_some() && self.table == crate::AGGREGATES
    }

    /// What its log lines start with and its audit rows are of: the ledger's and the summaries' as before.
    fn kind(&self) -> (&'static str, &'static str) {
        if self.is_ledger() {
            ("ledger compaction", "ledger_compaction")
        } else if self.is_aggregates() {
            ("aggregates compaction", "aggregates_compaction")
        } else {
            ("table compaction", "table_compaction")
        }
    }

    /// Name it in a log line: the scope and the table (`<namespace>.<table>`), none for the ledger (as before).
    fn label(&self, line: &mut Value) {
        if let Some(s) = self.scope {
            line["scope"] = json!(s.to_string());
        }
        if !self.is_ledger() {
            line["table"] = json!(self.name());
        }
    }

    /// `<namespace>.<table>`.
    fn name(&self) -> String {
        let ns = self
            .scope
            .map_or(crate::SYSTEM_NS.to_string(), Scope::namespace);
        format!("{ns}.{}", self.table)
    }

    /// What `memstore` command compacts it by hand, past what the window takes.
    fn by_hand(&self) -> String {
        match (self.is_ledger(), self.scope) {
            (true, _) => {
                "run `ampup-memory compact-ledger` once; the window keeps it small from then on"
                    .into()
            }
            (false, Some(s)) if self.is_aggregates() => {
                format!("run `ampup-memory compact-ledger --aggregates {s}` once")
            }
            _ => format!(
                "left as it is: over AMPUP_MEMORY_COMPACT_MAX_FILES or AMPUP_MEMORY_COMPACT_MAX_BYTES (raise them for a \
                 night to compact {} once)",
                self.name()
            ),
        }
    }
}

/// The nightly window's look at a table that exists (`maintenance`): swept or compacted as [`plan`] says, with the age trigger
/// read as of `as_of_ms` (the window's close, so a table compacted at this hour last night is due again tonight).
/// Each run logs its own line (`ledger compaction: {...}`, `aggregates compaction: {...}` with the scope, `table
/// compaction: {...}` with the table) and appends an audit row; this returns what the window's line says of it. An
/// error is a status that couldn't be read or a run that failed.
pub(super) async fn run(
    store: &Store,
    t: Target<'_>,
    c: &Config,
    as_of_ms: i64,
    erasure: Option<&mut Erasure<'_>>,
) -> Result<Value> {
    // The window lists a scope's tables once ([`crate::Store::tables_in`]) and runs this only for those there.
    let status = store.status_listed(t.scope, t.table).await?;
    let plan = plan(c, &status, as_of_ms);
    if t.is_ledger() {
        crate::metrics::LEDGER_COMPACTION_CLI_NEEDED.set(i64::from(plan == Plan::TooBig));
    }
    // A scheduled purge leaves its rows out of this table's rewrite: the compaction's when one is due, else one of
    // its own (as `memstore org purge` would), whatever the thresholds say.
    let erasure =
        erasure.filter(|_| t.scope.is_some() && crate::offboard::ERASED_TABLES.contains(&t.table));
    if let Some(e) = erasure {
        let due = c.on && matches!(plan, Plan::Compact(_));
        let trigger = match plan {
            Plan::Compact(trigger) if c.on => trigger,
            _ => "purge",
        };
        return compact(store, t, trigger, &status, due, Some(e)).await;
    }
    if !c.on {
        return Ok(json!({"result": "off", "data_files": status.data_files}));
    }
    match plan {
        Plan::Nothing => Ok(json!({"result": "not_due", "data_files": status.data_files})),
        Plan::TooBig => {
            let mut line = json!({"result": "needs_cli", "data_files": status.data_files,
                                  "bytes": status.bytes, "max_files": c.max_files, "max_bytes": c.max_bytes,
                                  "action": t.by_hand()});
            t.label(&mut line);
            eprintln!("{}: {line}", t.kind().0);
            Ok(line)
        }
        Plan::Sweep => sweep(store, t, &status).await,
        Plan::Compact(trigger) => compact(store, t, trigger, &status, true, None).await,
    }
}

async fn sweep(store: &Store, t: Target<'_>, before: &LedgerStatus) -> Result<Value> {
    let started = Instant::now();
    let result = store.sweep_table(t.scope, t.table).await;
    let ms = started.elapsed().as_millis() as u64;
    let (outcome, mut line) = match &result {
        Ok(n) => (
            "swept",
            json!({"result": "swept", "files_deleted": n, "duration_ms": ms,
                   "unswept_compaction": before.unswept, "stale_passes": before.stale_pending}),
        ),
        Err(e) => {
            if t.is_ledger() {
                crate::metrics::LEDGER_COMPACTION_FAILURES.inc();
            }
            (
                "sweep_failed",
                json!({"result": "sweep_failed", "duration_ms": ms, "error": super::writer::redacted(e)}),
            )
        }
    };
    t.label(&mut line);
    let counts = [
        ("files_deleted", *result.as_ref().unwrap_or(&0) as u64),
        ("duration_ms", ms),
    ];
    audit(store, t.kind().1, outcome, &counts, &mut line).await;
    eprintln!("{}: {line}", t.kind().0);
    result.map(|_| line)
}

/// A rewrite of the table: compacted when `due`, and leaving out what `erasure` deletes from it.
async fn compact(
    store: &Store,
    t: Target<'_>,
    trigger: &'static str,
    before: &LedgerStatus,
    due: bool,
    erasure: Option<&mut Erasure<'_>>,
) -> Result<Value> {
    let started = Instant::now();
    if t.is_ledger() {
        crate::take_ledger_wait();
    }
    let purging = erasure.is_some();
    let result = store
        .rewrite_in(t.scope, t.table, due, erasure, &crate::offboard::quiet)
        .await;
    // A purge that found nothing of its own here, with no compaction due: nothing was written.
    if !due && matches!(result, Ok(None)) {
        return Ok(json!({"result": "not_due", "data_files": before.data_files}));
    }
    let took = started.elapsed();
    let after = store.status_listed(t.scope, t.table).await.ok();
    let mut line = json!({
        "trigger": trigger,
        "data_files_before": before.data_files,
        "metadata_files_before": before.metadata_files(),
        "bytes_before": before.bytes,
        "duration_ms": took.as_millis() as u64,
    });
    t.label(&mut line);
    let o = line.as_object_mut().unwrap();
    if purging {
        o.insert("purge".into(), json!(true));
    }
    if t.is_ledger() {
        let wait = crate::take_ledger_wait();
        crate::metrics::LEDGER_COMPACTION_SECONDS.observe(took.as_secs_f64());
        o.insert("writer_wait_max_ms".into(), json!(wait.as_millis() as u64));
    }
    if let Some(a) = &after {
        o.insert("data_files_after".into(), json!(a.data_files));
        o.insert("metadata_files_after".into(), json!(a.metadata_files()));
        o.insert("bytes_after".into(), json!(a.bytes));
        if t.is_ledger() {
            crate::metrics::LEDGER_DATA_FILES.set(a.data_files as i64);
        }
    }
    let outcome = match &result {
        Ok(Some(c)) => {
            o.insert("rows".into(), json!(c.after.rows));
            o.insert("rows_dropped".into(), json!(c.removed));
            o.insert("rows_carried_over".into(), json!(c.late.rows));
            o.insert("swap_tries".into(), json!(c.swap_tries));
            o.insert("restarts".into(), json!(c.restarts));
            if t.is_ledger()
                && let Some(at) = after.as_ref().and_then(|a| a.compacted_at_ms)
            {
                crate::metrics::LEDGER_COMPACTED_AT.set(at / 1000);
            }
            "ok"
        }
        Ok(None) => "no_table",
        Err(e) => {
            if t.is_ledger() {
                crate::metrics::LEDGER_COMPACTION_FAILURES.inc();
            }
            o.insert("error".into(), json!(super::writer::redacted(e)));
            "failed"
        }
    };
    o.insert("result".into(), json!(outcome));
    let n = |k: &str| line.get(k).and_then(Value::as_u64).unwrap_or(0);
    let counts = [
        ("rows", n("rows")),
        ("rows_dropped", n("rows_dropped")),
        ("rows_carried_over", n("rows_carried_over")),
        ("data_files_before", n("data_files_before")),
        ("data_files_after", n("data_files_after")),
        ("metadata_files_before", n("metadata_files_before")),
        ("metadata_files_after", n("metadata_files_after")),
        ("bytes_before", n("bytes_before")),
        ("bytes_after", n("bytes_after")),
        ("duration_ms", n("duration_ms")),
        ("writer_wait_max_ms", n("writer_wait_max_ms")),
    ];
    audit(store, t.kind().1, outcome, &counts, &mut line).await;
    eprintln!("{}: {line}", t.kind().0);
    result.map(|_| line)
}

/// The run's audit row (the operator's view), through the fenced store: a server that lost the lease writes none.
async fn audit(
    store: &Store,
    kind: &'static str,
    outcome: &'static str,
    counts: &[(&'static str, u64)],
    line: &mut Value,
) {
    let row = crate::audit::maintenance(kind, outcome, counts);
    let written = match store.check_fence() {
        Ok(()) => store.append_audit(&[row]).await,
        Err(e) => Err(e),
    };
    if let Err(e) = written {
        line.as_object_mut()
            .unwrap()
            .insert("audit_error".into(), json!(super::writer::redacted(&e)));
    }
}
