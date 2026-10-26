//! The system ledger's compaction on `serve`'s maintenance timer.
//!
//! Every ledger commit appends a data file and a manifest to `memory_system.ledger`, and a cold read (each
//! server's first, at start) reads them all: thousands of files make a start take minutes. `memstore
//! compact-ledger` merges them ([`crate::Store::compact_ledger`]: one compare-and-set swap, writers' commits
//! landing meanwhile carried over, then the replaced snapshots expired and their files deleted). Here the server
//! does the same on its maintenance timer, so the count never grows that far again:
//!
//! - only the writer lease's holder, through its fenced store, so two servers never compact at once and one that
//!   lost the lease commits nothing;
//! - when the ledger holds more than `MEMSTORE_LEDGER_COMPACT_FILES` (500) data files, or its last compaction is
//!   older than `MEMSTORE_LEDGER_COMPACT_EVERY` (24h) and there are files to merge;
//! - never more than `MEMSTORE_LEDGER_COMPACT_MAX_FILES` (2000) files in one run: past that it logs (and
//!   `memstore_ledger_compaction_cli_needed` says) that `memstore compact-ledger` is to be run once;
//! - in a task of its own, one at a time, so the rest of the maintenance round never waits on it;
//! - a run interrupted (the server killed, the lease lost) after its swap is finished by the next round's sweep,
//!   and one killed before it committed nothing (its files go with a sweep an hour later);
//! - `MEMSTORE_LEDGER_COMPACT=off` turns it off (the metrics are still kept).
//!
//! Each run logs one line (`ledger compaction: {...}`), counts only, and appends an audit row (kind
//! `maintenance`, the operator's view).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::Store;
use crate::offboard::LedgerStatus;

use super::State;

/// When the timer compacts the ledger: `MEMSTORE_LEDGER_COMPACT*`.
#[derive(Clone, Debug)]
pub struct Config {
    pub on: bool,
    /// Compact once the ledger holds more data files than this...
    pub files: u64,
    /// ...or its last compaction is older than this (and there are files to merge).
    pub every: Duration,
    /// Never on the timer past this many data files: `memstore compact-ledger` once.
    pub max_files: u64,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let count = |k: &str, default: u64| -> Result<u64> {
            var(k).map_or(Ok(default), |v| {
                v.trim()
                    .parse::<u64>()
                    .with_context(|| format!("{k} is a number of data files, got {v:?}"))
            })
        };
        let on = match var("MEMSTORE_LEDGER_COMPACT").as_deref().map(str::trim) {
            None | Some("on") => true,
            Some("off") => false,
            Some(v) => anyhow::bail!("MEMSTORE_LEDGER_COMPACT is on or off, got {v:?}"),
        };
        let every = match var("MEMSTORE_LEDGER_COMPACT_EVERY") {
            None => Duration::from_secs(24 * 3600),
            Some(v) => duration(&v).with_context(|| {
                format!("MEMSTORE_LEDGER_COMPACT_EVERY is like 24h, 90m or 3600s, got {v:?}")
            })?,
        };
        let c = Config {
            on,
            files: count("MEMSTORE_LEDGER_COMPACT_FILES", 500)?,
            every,
            max_files: count("MEMSTORE_LEDGER_COMPACT_MAX_FILES", 2000)?,
        };
        anyhow::ensure!(
            c.max_files >= c.files,
            "MEMSTORE_LEDGER_COMPACT_MAX_FILES ({}) is below MEMSTORE_LEDGER_COMPACT_FILES ({}): the timer would \
             never compact",
            c.max_files,
            c.files
        );
        Ok(c)
    }
}

/// `24h`, `90m`, `45s`, `2d`, or a number of seconds.
fn duration(s: &str) -> Result<Duration> {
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

/// What a round does with the ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    Nothing,
    /// A rewrite committed and wasn't swept, or a pass that never landed is an hour old: sweep it.
    Sweep,
    /// Compact: past the file count, or the last compaction is too old.
    Compact(&'static str),
    /// Past the most the timer compacts: the CLI, once.
    TooBig,
}

pub fn plan(c: &Config, s: &LedgerStatus, now_ms: i64) -> Plan {
    if s.unswept || s.stale_pending > 0 {
        return Plan::Sweep;
    }
    // Nothing to merge: no more files than a compaction would leave (one per 512 MB), however long ago. So a
    // compacted ledger is never rewritten again until commits have added files, whatever the settings.
    if s.data_files <= s.data_files_after().max(1) {
        return Plan::Nothing;
    }
    let by_files = s.data_files > c.files;
    let by_age = s
        .compacted_at_ms
        .is_none_or(|at| now_ms - at > c.every.as_millis() as i64);
    if !(by_files || by_age) {
        return Plan::Nothing;
    }
    if s.data_files > c.max_files {
        return Plan::TooBig;
    }
    Plan::Compact(if by_files { "files" } else { "age" })
}

/// A compaction (or sweep) of this server's is running.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// When this server last logged that the ledger is too big for the timer (ms), so it says so hourly, not every
/// round.
static TOO_BIG_LOGGED: AtomicI64 = AtomicI64::new(0);

/// One maintenance round's look at the ledger: the metrics on every server; a compaction or sweep, in a task of
/// its own, on the lease's holder only.
pub(super) async fn round(st: &Arc<State>, c: &Config) {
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
    let now_ms = chrono::Utc::now().timestamp_millis();
    let plan = plan(c, &status, now_ms);
    crate::metrics::LEDGER_COMPACTION_CLI_NEEDED.set(i64::from(plan == Plan::TooBig));
    if !c.on || plan == Plan::Nothing || !st.writer.holds() || !super::cell::is_default() {
        return;
    }
    if plan == Plan::TooBig {
        if now_ms - TOO_BIG_LOGGED.load(Ordering::Relaxed) >= 3_600_000 {
            TOO_BIG_LOGGED.store(now_ms, Ordering::Relaxed);
            eprintln!(
                "ledger compaction: {}",
                json!({"result": "needs_cli", "data_files": status.data_files, "max_files": c.max_files,
                       "action": "run `memstore compact-ledger` once; the timer keeps it small from then on"})
            );
        }
        return;
    }
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    // Taken off however the run ends, an abort at shutdown included (even before the task first runs).
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            RUNNING.store(false, Ordering::Release);
        }
    }
    let done = Done;
    let store = st.writing_store();
    st.background(async move {
        let _done = done;
        match plan {
            Plan::Sweep => sweep(&store, &status).await,
            Plan::Compact(trigger) => compact(&store, trigger, &status).await,
            Plan::Nothing | Plan::TooBig => {}
        }
    });
}

async fn sweep(store: &Store, before: &LedgerStatus) {
    let started = Instant::now();
    let result = store.sweep_ledger().await;
    let ms = started.elapsed().as_millis() as u64;
    let (outcome, mut line) = match &result {
        Ok(n) => (
            "swept",
            json!({"result": "swept", "files_deleted": n, "duration_ms": ms,
                   "unswept_compaction": before.unswept, "stale_passes": before.stale_pending}),
        ),
        Err(e) => {
            crate::metrics::LEDGER_COMPACTION_FAILURES.inc();
            (
                "sweep_failed",
                json!({"result": "sweep_failed", "duration_ms": ms, "error": super::writer::redacted(e)}),
            )
        }
    };
    let counts = [
        ("files_deleted", *result.as_ref().unwrap_or(&0) as u64),
        ("duration_ms", ms),
    ];
    audit(store, outcome, &counts, &mut line).await;
    eprintln!("ledger compaction: {line}");
}

async fn compact(store: &Store, trigger: &'static str, before: &LedgerStatus) {
    let started = Instant::now();
    crate::take_ledger_wait();
    let result = store.compact_ledger(&crate::offboard::quiet).await;
    let took = started.elapsed();
    let wait = crate::take_ledger_wait();
    crate::metrics::LEDGER_COMPACTION_SECONDS.observe(took.as_secs_f64());
    let after = store.ledger_status().await.ok().flatten();
    let mut line = json!({
        "trigger": trigger,
        "data_files_before": before.data_files,
        "metadata_files_before": before.metadata_files(),
        "bytes_before": before.bytes,
        "duration_ms": took.as_millis() as u64,
        "writer_wait_max_ms": wait.as_millis() as u64,
    });
    let o = line.as_object_mut().unwrap();
    if let Some(a) = &after {
        o.insert("data_files_after".into(), json!(a.data_files));
        o.insert("metadata_files_after".into(), json!(a.metadata_files()));
        o.insert("bytes_after".into(), json!(a.bytes));
        crate::metrics::LEDGER_DATA_FILES.set(a.data_files as i64);
    }
    let outcome = match &result {
        Ok(Some(c)) => {
            o.insert("rows".into(), json!(c.after.rows));
            o.insert("rows_carried_over".into(), json!(c.late.rows));
            o.insert("swap_tries".into(), json!(c.swap_tries));
            o.insert("restarts".into(), json!(c.restarts));
            if let Some(at) = after.as_ref().and_then(|a| a.compacted_at_ms) {
                crate::metrics::LEDGER_COMPACTED_AT.set(at / 1000);
            }
            "ok"
        }
        Ok(None) => "no_ledger",
        Err(e) => {
            crate::metrics::LEDGER_COMPACTION_FAILURES.inc();
            o.insert("error".into(), json!(super::writer::redacted(e)));
            "failed"
        }
    };
    o.insert("result".into(), json!(outcome));
    let n = |k: &str| line.get(k).and_then(Value::as_u64).unwrap_or(0);
    let counts = [
        ("rows", n("rows")),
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
    audit(store, outcome, &counts, &mut line).await;
    eprintln!("ledger compaction: {line}");
}

/// The run's audit row (the operator's view), through the fenced store: a server that lost the lease writes none.
async fn audit(
    store: &Store,
    outcome: &'static str,
    counts: &[(&'static str, u64)],
    line: &mut Value,
) {
    let row = crate::audit::maintenance("ledger_compaction", outcome, counts);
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
