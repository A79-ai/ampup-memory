//! What each process counted, for the one that sends telemetry.
//!
//! Only the process holding the deployment's credential sends telemetry, but every process counts: a worker's
//! extraction tokens and commits, a cell's searches and ingests, each one's requests. Each writes what it counted to
//! `<memory_system>/_reports/<holder>.json` (beside the writer lease, reached the same way) every minute: its usage
//! book and its alert readings. The sender adds them up: usage from every report, a stopped process's too (its hours
//! are still the deployment's), and readings from those written in the last few minutes. A report is deleted once its
//! newest hour is past [`crate::usage::KEEP_DAYS`].
//!
//! Beside them, `_delivered.json`: each hour's usage (per org, for a hosted deployment) as the control plane last
//! took it, so the sender sends a row again only when it changed (a report written after the hour closed, a
//! restart). And `_org_limits.json`: what the control plane last stopped for each org (`crate::limits::PlanStop`),
//! which only the sender hears: written by it, read by every process each round. And `_stopped.jsonl.gz`: the reports
//! of stopped processes together, for a process that starts to read at once ([`together`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::State;
use crate::usage::{Bucket, HourOrg, Usage};

/// The directory beside the writer lease's.
const DIR: &str = "_reports";
const DELIVERED: &str = "_delivered.json";
const ORG_LIMITS: &str = "_org_limits.json";
const COUNTED: &str = "_counted.json";
const STOPPED: &str = "_stopped.jsonl.gz";
/// The stopped processes' reports a starting process had to read one at a time past which it writes [`STOPPED`] again.
const APART: usize = 25;

/// A row the control plane took: its hour, and its org (none: the whole deployment's).
pub type RowKey = (DateTime<Utc>, Option<String>);
/// A report written longer ago than this is a stopped process's: its usage counts, its readings don't.
const FRESH: TimeDelta = TimeDelta::minutes(3);
/// How often the place is found again (its credentials taken again; sooner where they run out sooner, as the
/// lease's do), and, on a store whose listing doesn't date its objects, stopped processes' reports read again.
const AGAIN: Duration = Duration::from_secs(300);

/// One process's counts as it last wrote them.
#[derive(Serialize, Deserialize)]
pub struct Report {
    pub holder: String,
    pub cell: String,
    pub role: String,
    /// Whether it took requests as it wrote this: ready, and not shutting down. A process writes reports while it
    /// still warms up too. False from an older process, which doesn't say.
    #[serde(default)]
    pub serving: bool,
    pub written_at: DateTime<Utc>,
    /// Totals since the process started.
    pub readings: crate::alerts::Readings,
    /// Its hours in the last [`crate::usage::KEEP_DAYS`], every org's added up: what an older sender reads.
    pub usage: Vec<(DateTime<Utc>, Bucket)>,
    /// Its hours per org. None: an older process's report, whose hours have no org.
    #[serde(default)]
    pub usage_by_org: Option<Vec<(HourOrg, Bucket)>>,
    /// The model tokens it spent for each org, this month and last ([`crate::limits`]): an org's month is every
    /// process's added up.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub org_tokens: crate::limits::Book,
    /// The facts and bytes its cell's orgs hold, as it last measured them ([`measure_cell`]): written by a process
    /// of a cell other than the default one, whose orgs the sender can't open, for the sender's gauges
    /// ([`crate::usage::with_cells`]). None from the default cell, an older process, or before its first measure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored: Option<crate::usage::Measured>,
    /// How the advice in its cell's orgs' sessions worked out, as it last counted it ([`measure_cell`]): written,
    /// as `stored` is, by a process of a cell other than the default one, for the sender's advice
    /// ([`crate::telemetry::advice`]). None from the default cell, an older process, before its first count, or when
    /// it doesn't read (the rest of the report still does).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "leniently"
    )]
    pub advice: Option<crate::telemetry::CellAdvice>,
}

/// A field that doesn't read as `T` reads as None, so the report around it still does.
fn leniently<'de, D, T>(d: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(v).ok())
}

/// The advice in this cell's orgs' sessions, as [`measure_cell`] last counted it.
static CELL_ADVICE: std::sync::Mutex<Option<crate::telemetry::CellAdvice>> =
    std::sync::Mutex::new(None);

impl Report {
    pub fn fresh(&self, now: DateTime<Utc>) -> bool {
        now - self.written_at < FRESH
    }
}

/// This process's name among the reports: its host's and a random one, never another's.
pub fn holder() -> &'static str {
    static HOLDER: LazyLock<String> = LazyLock::new(|| {
        let host: String = std::env::var("HOSTNAME")
            .unwrap_or_else(|_| "local".into())
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        format!(
            "{host}-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        )
    });
    &HOLDER
}

struct Place {
    op: opendal::Operator,
    /// When the place is found again: after [`AGAIN`], or before its credentials run out.
    until: Instant,
}

static PLACE: LazyLock<tokio::sync::Mutex<Option<Place>>> = LazyLock::new(Default::default);

/// The reports' place, found again every [`AGAIN`] and after a failure ([`forget`]); none when the catalog
/// can't keep it.
async fn place(state: &State) -> Result<Option<opendal::Operator>> {
    let store = state.store.read().unwrap().clone();
    place_in(&store).await
}

/// [`place`], for `store`'s catalog.
async fn place_in(store: &crate::Store) -> Result<Option<opendal::Operator>> {
    let mut p = PLACE.lock().await;
    if let Some(p) = p.as_ref().filter(|p| Instant::now() < p.until) {
        return Ok(Some(p.op.clone()));
    }
    let found = tokio::time::timeout(Duration::from_secs(30), super::writer::beside(store, DIR))
        .await
        .context("finding the reports' place took over 30s")??;
    // No place: no process reads another's counts, so each holds an org to its month's allowance by its own spend
    // alone, and N processes let it spend up to N times it. Said while any org has limits, once an hour.
    if found.is_none() && crate::limits::any() {
        static SAID: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        let mut said = SAID.lock().unwrap();
        if said.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
            *said = Some(Instant::now());
            eprintln!(
                "ALERT reports: this catalog keeps no reports, so orgs' model tokens are counted per process: each process holds an org to its allowance by its own spend alone (with several, the org may spend that many times it)"
            );
        }
    }
    *p = found.clone().map(|(op, until)| Place {
        op,
        until: until.min(Instant::now() + AGAIN),
    });
    Ok(found.map(|(op, _)| op))
}

/// Forget the place after a failure: it is found again (fresh credentials) next time.
pub async fn forget() {
    *PLACE.lock().await = None;
}

/// Write this process's report every `every`, for as long as it runs, and read the others' model tokens per org
/// ([`crate::limits`]) as often: at once too, so a process just started counts what its predecessors spent.
pub async fn run(state: Arc<State>, every: Duration) {
    let dirs = crate::alerts::written_dirs(None);
    let mut failing = false;
    let mut first = true;
    let mut others_failing = false;
    loop {
        if !std::mem::take(&mut first) {
            tokio::time::sleep(every).await;
        }
        let store = state.store.read().unwrap().clone();
        match others_in(&store).await {
            Ok(rs) => {
                crate::limits::set_others(rs.iter().map(|r| r.org_tokens.clone()));
                others_failing = false;
            }
            Err(e) => {
                if !std::mem::replace(&mut others_failing, true) {
                    eprintln!(
                        "reports: other processes' model tokens not read (kept as last read; retrying): {}",
                        super::writer::redacted(&e)
                    );
                }
            }
        }
        read_org_limits(&store).await;
        let book = crate::usage::METER.book(Utc::now());
        let report = Report {
            holder: holder().to_string(),
            cell: super::cell::me().to_string(),
            role: format!("{:?}", state.role).to_ascii_lowercase(),
            serving: *state.ready.borrow() && !*state.closing.borrow(),
            written_at: Utc::now(),
            readings: super::alert_readings(&state, &dirs),
            usage: crate::usage::collapsed(&book),
            usage_by_org: Some(book),
            org_tokens: crate::limits::book(),
            stored: crate::usage::METER
                .last_measured()
                .filter(|_| !super::cell::is_default()),
            advice: CELL_ADVICE
                .lock()
                .unwrap()
                .clone()
                .filter(|_| !super::cell::is_default()),
        };
        match write(&store, &report).await {
            Ok(()) => {
                if failing {
                    eprintln!("reports: written again");
                }
                failing = false;
            }
            Err(e) => {
                if !failing {
                    eprintln!(
                        "reports: this process's counts not written (retrying): {}",
                        super::writer::redacted(&e)
                    );
                }
                failing = true;
                forget().await;
            }
        }
    }
}

/// Write `report`; a store that refused it is asked once more with the place found again (fresh credentials).
async fn write(store: &crate::Store, report: &Report) -> Result<()> {
    match write_once(store, report).await {
        Err(e) if super::writer::answered(&e) => {
            forget().await;
            write_once(store, report).await
        }
        r => r,
    }
}

async fn write_once(store: &crate::Store, report: &Report) -> Result<()> {
    let Some(op) = place_in(store).await? else {
        return Ok(());
    };
    let body = serde_json::to_vec(report)?;
    op.write(&format!("{}.json", report.holder), body)
        .await
        .context("write the report")?;
    Ok(())
}

/// Every other process's report, as last written. A report is read once and kept until the listing says it was put
/// again: every start leaves one, kept for [`crate::usage::KEEP_DAYS`], and an object store bills every read. Where the
/// listing doesn't date its objects (a local directory), a stopped process's is kept for [`AGAIN`]. One whose newest
/// hour is past `KEEP_DAYS` is deleted. A store that refused a read is asked once more with the place found again (fresh
/// credentials).
pub async fn others(state: &State) -> Result<Vec<Arc<Report>>> {
    let store = state.store.read().unwrap().clone();
    others_in(&store).await
}

/// Whether another server of this cell takes requests now: by a report it wrote as it did, after `since` and in the
/// last two minutes. With `since` when this process started, the last report of a server that crashed just before
/// never counts, however fresh. False when the reports can't be read in `within`, and where there are none.
pub async fn another_serves(state: &State, since: DateTime<Utc>, within: Duration) -> bool {
    let Ok(Ok(others)) = tokio::time::timeout(within, others(state)).await else {
        return false;
    };
    let now = Utc::now();
    others.iter().any(|r| {
        r.serving
            && r.cell == super::cell::me()
            && r.role != "worker"
            && r.written_at > since
            && now - r.written_at < TimeDelta::minutes(2)
    })
}

/// [`others`], for `store`'s catalog.
async fn others_in(store: &crate::Store) -> Result<Vec<Arc<Report>>> {
    match others_once(store).await {
        Err(e) if super::writer::answered(&e) => {
            forget().await;
            others_once(store).await
        }
        r => r,
    }
}

/// A report as it was read.
struct Kept {
    report: Arc<Report>,
    /// When it was put, as it was listed.
    put: Option<String>,
    read: Instant,
}

/// A line of [`STOPPED`]: a report's file, when that file was put as it was listed, and what it holds, as written.
#[derive(Serialize, Deserialize)]
struct Line<'a> {
    name: std::borrow::Cow<'a, str>,
    put: std::borrow::Cow<'a, str>,

    report: std::borrow::Cow<'a, serde_json::value::RawValue>,
}

/// Each line of `packed` ([`STOPPED`]'s bytes) to `take`, one at a time: they are some ten times the file's size.
fn unpack(packed: &[u8], mut take: impl FnMut(&str, Line) -> Result<()>) -> Result<()> {
    use std::io::BufRead;
    let mut lines = std::io::BufReader::new(flate2::read::GzDecoder::new(packed));
    let mut line = String::new();
    while lines.read_line(&mut line)? > 0 {
        take(&line, serde_json::from_str(&line)?)?;
        line.clear();
    }
    Ok(())
}

/// The stopped processes' reports as [`STOPPED`] has them, and its bytes. Every start leaves a report, kept for
/// [`crate::usage::KEEP_DAYS`], and a process that starts reads every one: thousands of requests a start, for each of a
/// deployment's servers. Each is used only while the listing dates its file as it was dated when it was read, as one
/// this process read itself is, so the file never stands for a report since written again or deleted. None when there is
/// no such file; one that doesn't read is said, and the reports are read one at a time.
async fn together(op: &opendal::Operator) -> Option<(Vec<u8>, HashMap<String, Kept>)> {
    let read = async {
        let packed = match op.read(STOPPED).await {
            Ok(b) => b.to_vec(),
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(anyhow::Error::from(e)),
        };
        crate::loads::read_as("reports", packed.len());
        tokio::task::spawn_blocking(move || {
            let mut all = HashMap::new();
            unpack(&packed, |_, l| {
                // One this process can't read is read, and said, as a file of its own.
                if let Ok(report) = serde_json::from_str(l.report.get()) {
                    let k = Kept {
                        report: Arc::new(report),
                        put: Some(l.put.into_owned()),
                        read: Instant::now(),
                    };
                    all.insert(l.name.into_owned(), k);
                }
                Ok(())
            })?;
            Ok(Some((packed, all)))
        })
        .await?
    };
    read.await.unwrap_or_else(|e| {
        eprintln!(
            "reports: {STOPPED} not read, each report read instead: {}",
            super::writer::redacted(&e)
        );
        None
    })
}

/// Writes [`STOPPED`] again: the lines of `packed` (as it was) that `listed` still has as they were put, and `apart`,
/// the reports read one at a time (name, when put, body). Two processes may write it at once: either's is whole.
async fn put_together(
    op: &opendal::Operator,
    packed: Vec<u8>,
    listed: HashMap<String, String>,
    apart: Vec<(String, String, Vec<u8>)>,
) -> Result<()> {
    let n = apart.len();
    let packed = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut to = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
        let new: std::collections::HashSet<&str> =
            apart.iter().map(|(name, ..)| name.as_str()).collect();
        if !packed.is_empty() {
            unpack(&packed, |line, l| {
                if listed.get(&*l.name).is_some_and(|put| *put == l.put) && !new.contains(&*l.name)
                {
                    to.write_all(line.as_bytes())?;
                }
                Ok(())
            })?;
        }
        for (name, put, body) in &apart {
            let report: Box<serde_json::value::RawValue> = serde_json::from_slice(body)?;
            let line = Line {
                name: name.into(),
                put: put.into(),
                report: std::borrow::Cow::Owned(report),
            };
            serde_json::to_writer(&mut to, &line)?;
            to.write_all(b"\n")?;
        }
        anyhow::Ok(to.finish()?)
    })
    .await??;
    let bytes = packed.len();
    op.write(STOPPED, packed).await?;
    eprintln!(
        "reports: {n} more put together in {STOPPED} ({} KB)",
        bytes >> 10
    );
    Ok(())
}

async fn others_once(store: &crate::Store) -> Result<Vec<Arc<Report>>> {
    match place_in(store).await? {
        Some(op) => others_at(op).await,
        None => Ok(vec![]),
    }
}

async fn others_at(op: opendal::Operator) -> Result<Vec<Arc<Report>>> {
    static KEPT: LazyLock<tokio::sync::Mutex<HashMap<String, Kept>>> =
        LazyLock::new(Default::default);
    /// When a listed object was put, and its tag: none where the listing doesn't say.
    fn put(m: &opendal::Metadata) -> Option<String> {
        let at = m.last_modified()?;
        Some(format!("{at} {}", m.etag().unwrap_or_default()))
    }
    let mut kept = KEPT.lock().await;
    let now = Utc::now();
    // A process that has read none yet starts from the stopped ones' together.
    let mut start = None;
    if kept.is_empty() {
        let (packed, all) = together(&op).await.unwrap_or_default();
        *kept = all;
        start = Some(packed);
    }
    let mut apart = vec![];
    let mut puts = HashMap::new();
    let mine = format!("{}.json", holder());
    let mut out = vec![];
    let mut listed = std::collections::HashSet::new();
    for entry in op.list("/").await.context("list the reports")? {
        let name = entry.name().to_string();
        if !name.ends_with(".json") || name.starts_with('_') || name == mine {
            continue;
        }
        let put = put(entry.metadata());
        if let (Some(put), true) = (&put, start.is_some()) {
            puts.insert(name.clone(), put.clone());
        }
        let held = kept.get(&name).filter(|k| match &put {
            Some(_) => k.put == put,
            None => !k.report.fresh(now) && k.read.elapsed() < AGAIN,
        });
        let r = match held {
            Some(k) => k.report.clone(),
            None => {
                let read = op.read(&name).await;
                crate::loads::read_as("reports", read.as_ref().map_or(0, |b| b.len()));
                let body = match read {
                    Ok(b) => b.to_vec(),
                    // Deleted since it was listed.
                    Err(e) if e.kind() == opendal::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(anyhow::Error::from(e).context(format!("read report {name}")));
                    }
                };
                let report: Arc<Report> = match serde_json::from_slice(&body) {
                    Ok(r) => Arc::new(r),
                    Err(e) => {
                        eprintln!("reports: {name} doesn't read, left out: {e}");
                        continue;
                    }
                };
                if let (Some(put), true, false) = (&put, start.is_some(), report.fresh(now)) {
                    apart.push((name.clone(), put.clone(), body));
                }
                let read = Instant::now();
                let k = Kept {
                    report: report.clone(),
                    put,
                    read,
                };
                kept.insert(name.clone(), k);
                report
            }
        };
        if now - r.written_at > TimeDelta::days(crate::usage::KEEP_DAYS) + TimeDelta::hours(1) {
            if let Err(e) = op.delete(&name).await {
                eprintln!(
                    "reports: {name} past keeping, not deleted: {}",
                    super::writer::redacted(&anyhow::Error::from(e))
                );
            }
            continue;
        }
        listed.insert(name);
        out.push(r);
    }
    kept.retain(|name, _| listed.contains(name));
    drop(kept);
    puts.retain(|name, _| listed.contains(name));
    apart.retain(|(name, ..)| listed.contains(name));
    if let Some(packed) = start.filter(|_| apart.len() > APART) {
        // In the background: what was read is in use already.
        tokio::spawn(async move {
            if let Err(e) = put_together(&op, packed, puts, apart).await {
                eprintln!(
                    "reports: {STOPPED} not written: {}",
                    super::writer::redacted(&e)
                );
            }
        });
    }
    Ok(out)
}

/// Each row of usage as the control plane last took it, by hour and org.
pub async fn delivered(state: &State) -> Result<BTreeMap<RowKey, Usage>> {
    let Some(op) = place(state).await? else {
        return Ok(BTreeMap::new());
    };
    match op.read(DELIVERED).await {
        Ok(b) => {
            let sent: Vec<Usage> =
                serde_json::from_slice(&b.to_vec()).with_context(|| format!("read {DELIVERED}"))?;
            Ok(sent
                .into_iter()
                .map(|u| ((u.hour, u.org.clone()), u))
                .collect())
        }
        Err(e) if e.kind() == opendal::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(anyhow::Error::from(e).context(format!("read {DELIVERED}"))),
    }
}

/// Keep what the control plane took.
pub async fn keep_delivered(state: &State, sent: &BTreeMap<RowKey, Usage>) -> Result<()> {
    let Some(op) = place(state).await? else {
        return Ok(());
    };
    let body = serde_json::to_vec(&sent.values().collect::<Vec<_>>())?;
    op.write(DELIVERED, body)
        .await
        .with_context(|| format!("write {DELIVERED}"))?;
    Ok(())
}

/// Keep what the control plane last stopped for each org, for every process to read ([`read_org_limits`]).
pub async fn keep_org_limits(
    state: &State,
    stops: &BTreeMap<String, crate::limits::PlanStop>,
) -> Result<()> {
    let Some(op) = place(state).await? else {
        return Ok(());
    };
    op.write(ORG_LIMITS, serde_json::to_vec(stops)?)
        .await
        .with_context(|| format!("write {ORG_LIMITS}"))?;
    Ok(())
}

/// Each scope's episodes by type and connector as the last inventory counted them ([`crate::telemetry::Counted`]), this
/// process's or another's. None kept, or not read, everything is counted again.
pub async fn counted(state: &State) -> crate::telemetry::Counted {
    let read = async {
        let Some(op) = place(state).await? else {
            return Ok(Default::default());
        };
        match op.read(COUNTED).await {
            Ok(b) => serde_json::from_slice(&b.to_vec()).with_context(|| format!("read {COUNTED}")),
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => Ok(Default::default()),
            Err(e) => Err(anyhow::Error::from(e).context(format!("read {COUNTED}"))),
        }
    };
    read.await.unwrap_or_else(|e| {
        eprintln!(
            "telemetry: the last inventory's counts not read, every scope is counted again: {}",
            super::writer::redacted(&e)
        );
        Default::default()
    })
}

/// Keep `counts` for the next inventory ([`counted`]). Unkept, the next one counts again.
pub async fn keep_counted(state: &State, counts: &crate::telemetry::Counted) {
    let write = async {
        let Some(op) = place(state).await? else {
            return Ok(());
        };
        op.write(COUNTED, serde_json::to_vec(counts)?)
            .await
            .with_context(|| format!("write {COUNTED}"))?;
        anyhow::Ok(())
    };
    if let Err(e) = write.await {
        eprintln!(
            "telemetry: the inventory's counts not kept: {}",
            super::writer::redacted(&e)
        );
    }
}

/// Read what the control plane last stopped for each org, as the sender kept it, into `crate::limits`. Unread
/// (the place failing), they stand as last read; none kept, none stopped.
async fn read_org_limits(store: &crate::Store) {
    static FAILING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let read = async {
        let Some(op) = place_in(store).await? else {
            return Ok(None);
        };
        match op.read(ORG_LIMITS).await {
            Ok(b) => Ok(Some(
                serde_json::from_slice::<BTreeMap<String, crate::limits::PlanStop>>(&b.to_vec())
                    .with_context(|| format!("read {ORG_LIMITS}"))?,
            )),
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => Ok(Some(BTreeMap::new())),
            Err(e) => Err(anyhow::Error::from(e).context(format!("read {ORG_LIMITS}"))),
        }
    };
    match read.await {
        Ok(stops) => {
            FAILING.store(false, std::sync::atomic::Ordering::Relaxed);
            if let Some(stops) = stops {
                crate::limits::set_plan_stops(stops);
            }
        }
        Err(e) => {
            if !FAILING.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "reports: the orgs' stops not read (kept as last read; retrying): {}",
                    super::writer::redacted(&e)
                );
            }
        }
    }
}

/// On a cell other than the default one, measure what its orgs hold (facts, and bytes of episode and fact files:
/// [`crate::telemetry::stored`]) every `every`, the first soon after start, as this process's gauges, which its
/// report carries to the sender ([`Report::stored`]); and count how the advice in their sessions worked out
/// ([`crate::telemetry::cell_advice`]), which it carries the same way ([`Report::advice`]). The sender's own cell is
/// measured by the sender with its inventory and advice; another cell's orgs it can't open, so without this their
/// storage and advice were never counted. Only the cell's own orgs: a person's own memory is every cell's, and the
/// sender's count holds it.
pub async fn measure_cell(state: Arc<State>, every: Duration) {
    let mut wait = Duration::from_secs(10).min(every);
    loop {
        tokio::time::sleep(wait).await;
        wait = every;
        let store = state.store.read().unwrap().clone();
        let mine = |s: &crate::Scope| s.org_name().is_some_and(memstore_core::cell::holds_org);
        match crate::telemetry::stored(&store, mine).await {
            Ok(by_org) => crate::usage::METER.gauges(by_org),
            Err(e) => eprintln!(
                "reports: cell {}'s stored facts and bytes not measured (kept as last measured): {}",
                super::cell::me(),
                super::writer::redacted(&e)
            ),
        }
        match crate::telemetry::cell_advice(&store, mine).await {
            Ok(a) => *CELL_ADVICE.lock().unwrap() = Some(a),
            Err(e) => eprintln!(
                "reports: cell {}'s advice not counted (kept as last counted): {}",
                super::cell::me(),
                super::writer::redacted(&e)
            ),
        }
    }
}

/// Run `work`, in a process that isn't a server (a dream job's worker), for `org`: its model calls count against
/// the org's month with every server's, and in the deployment's usage, and are held to the org's limits (and the
/// control plane's stops) as a server's are ([`crate::limits`]).
/// Before it, the org's limits are folded from the directory and every process's month read from their reports;
/// while it runs, this process's own counts are written beside theirs (as `role`) every `every`, and the others'
/// read again; and once more when it ends, however it ends. Nothing is written while it spent nothing.
pub async fn standalone<T>(
    store: &crate::Store,
    org: Option<&str>,
    role: &str,
    every: Duration,
    work: impl std::future::Future<Output = T>,
) -> T {
    if let Err(e) = store.directory().await {
        eprintln!(
            "limits: the directory didn't read, so no org's limits are known here: {}",
            super::writer::redacted(&e)
        );
    }
    let round = || async {
        match others_in(store).await {
            Ok(rs) => crate::limits::set_others(rs.iter().map(|r| r.org_tokens.clone())),
            Err(e) => eprintln!(
                "reports: other processes' model tokens not read (kept as last read): {}",
                super::writer::redacted(&e)
            ),
        }
        read_org_limits(store).await;
        let org_tokens = crate::limits::book();
        let book = crate::usage::METER.book(Utc::now());
        if org_tokens.is_empty() && book.is_empty() {
            return;
        }
        let report = Report {
            holder: holder().to_string(),
            cell: super::cell::me().to_string(),
            role: role.to_string(),
            serving: false,
            written_at: Utc::now(),
            readings: Default::default(),
            usage: crate::usage::collapsed(&book),
            usage_by_org: Some(book),
            org_tokens,
            stored: None,
            advice: None,
        };
        if let Err(e) = write(store, &report).await {
            eprintln!(
                "reports: this process's model tokens not written: {}",
                super::writer::redacted(&e)
            );
            forget().await;
        }
    };
    round().await;
    // The reports are written beside the work, not in a branch that would stop polling it (it may hold a catalog
    // lock a write waits for).
    let reporting = async {
        loop {
            tokio::time::sleep(every).await;
            round().await;
        }
    };
    let out = tokio::select! {
        out = crate::log_org::with(org, work) => out,
        _ = reporting => unreachable!("reporting runs until the work ends"),
    };
    round().await;
    out
}
