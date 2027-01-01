//! Catalog table loads, counted by who asked (a request, or a server's background loop), by table and by
//! namespace, and said once a minute ([`report`]). A hosted catalog meters these reads per project (BigLake's
//! Iceberg REST catalog: 3,000 a minute), and every server sharing the project spends the same quota, so a
//! server's log says what it spent and on what.
//!
//! A caller names itself with [`by`]; what it starts in the background (a cached table's refresh) keeps its
//! name ([`later`]). A load nobody named counts as `other`.
//!
//! When the catalog says its quota is spent (429), every server loop's load here waits a few seconds before it
//! asks ([`throttled`]): a request's loads go on, so what someone is waiting for gets the quota that is left,
//! rather than every loop asking again at once and spending the next minute's.
//!
//! A catalog may also limit how often one table's metadata changes (BigLake: 5 updates per table per 10 s, a 429 "Too
//! many requests updating the table" past it). Commits, drops and purges of a table are held to 4 per 10 s per process
//! on `gcp` ([`UPDATES_PER_WINDOW`]; no limit elsewhere), and once the catalog has refused one for that, the table's
//! next update waits the window out ([`pace_update`]), so a forget or an org delete, which commits to one table several
//! times in a row, is spaced out rather than refused.
//!
//! The requests that read object storage are counted too, by caller and kind of file, and said once a minute
//! ([`report_reads`]): a bucket bills by the request.
//!
//! Loops' table reads can also be held to a rate, `AMPUP_MEMORY_BACKGROUND_CATALOG_READS_PER_MIN` a minute per
//! process (default 0, no limit): where several servers share one quota, a rolling deploy's new servers warming
//! every recent scope at once, beside the old ones, otherwise spend it before anything says 429. A loop takes its
//! turn ([`turn`]) before it takes a table's load lock, never while holding one, so a request that needs the
//! table never queues behind the wait. Requests, and what a starting server needs before it takes sign-ins
//! (caller `start`), never wait for it.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use iceberg::table::Table;
use iceberg::{Catalog, NamespaceIdent, TableCommit, TableCreation, TableIdent};

tokio::task_local! {
    static CALLER: &'static str;
    static LATER: bool;
    static COMMITTING: ();
    static PACED: ();
    /// Its table updates are held to the small part of a table's rate that appended messages may take, until when it may
    /// still send one of the ledger's ([`appending`]).
    static APPENDING: Option<Instant>;
}

/// `fut`, its catalog loads counted as `caller`'s.
pub fn by<F: Future>(caller: &'static str, fut: F) -> impl Future<Output = F::Output> {
    // Its model calls outside a named unit of work are traced in rounds ([`crate::genai_trace::rounds`]), which boxes
    // `fut` now. Not an `async fn`: that would carry `fut` unboxed until its first poll and box it on that poll's
    // stack, copies of it and all.
    // Watched for a round that stops getting on ([`crate::loops`]).
    CALLER.scope(
        caller,
        crate::loops::watched(caller, crate::genai_trace::rounds(fut)),
    )
}

/// `fut`, its catalog loads counted as [`caller`]'s (read now, before it is spawned) but made in the background:
/// a cached table's refresh no one waits for, which waits out a pause ([`throttled`]) even when a request
/// started it.
pub fn later<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    CALLER.scope(caller(), LATER.scope(true, fut))
}

/// `fut`, a group commit's work ([`crate::Store`]'s commit leader), its loads counted as `caller`'s (its callers': a
/// request when any of them is one) and never paced or paused as a loop's are: every writer queued behind it waits
/// for it, whoever leads.
pub async fn committing<F: Future>(caller: &'static str, fut: F) -> F::Output {
    CALLER.scope(caller, COMMITTING.scope((), fut)).await
}

/// `fut`, to run in a task of its own that this one waits for: its loads and updates count, wait and are held to a rate
/// as this one's are.
pub fn carry<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    let fut = Box::pin(fut);
    let later = LATER.try_with(|l| *l).unwrap_or(false);
    let committing = COMMITTING.try_with(|_| ()).is_ok();
    let appending = APPENDING.try_with(|a| *a).ok().flatten();
    let fut = CALLER.scope(
        caller(),
        LATER.scope(later, APPENDING.scope(appending, fut)),
    );
    async move {
        match committing {
            true => COMMITTING.scope((), fut).await,
            false => fut.await,
        }
    }
}

/// Who this task's loads count for.
pub fn caller() -> &'static str {
    CALLER.try_with(|c| *c).unwrap_or("other")
}

/// Until when a loop's loads wait, after the catalog last said its quota is spent.
static PAUSED: Mutex<Option<Instant>> = Mutex::new(None);

/// Whether this caller is a request, waiting on its loads, or a group commit ([`committing`]): they never wait
/// (what either left to the background does, [`later`]).
pub fn is_request() -> bool {
    let later = LATER.try_with(|l| *l).unwrap_or(false);
    !later && (caller() == "request" || COMMITTING.try_with(|_| ()).is_ok())
}

/// A loop's load waits out the pause the last throttled load started.
async fn wait_turn() {
    if is_request() {
        return;
    }
    let until = *PAUSED.lock().unwrap();
    if let Some(t) = until.filter(|t| *t > Instant::now()) {
        tokio::time::sleep_until(t.into()).await;
    }
}

/// The background loops whose work steps aside for interactive reads ([`crate::priority`]): what no one waits for,
/// and that holds nothing a read waits on between its steps.
const LOOPS: &[&str] = &[
    "keep_warm",
    "dream",
    "maintenance",
    "maintenance_window",
    "directory_compaction",
    // A kept answer worked out again in the background while the older one is answered, and Studio reads made
    // again ahead of their readers' next visit (the server's kept answers).
    "kept_refresh",
    "reads_ahead",
    // The startup job runs after readiness. Its loads and the refreshes it starts share the loop pool.
    "studio_warm",
    "home_prime",
    "home_ahead",
    "home_keep_warm",
];

/// Whether this task is one of the background [`LOOPS`] (its name kept by what it spawned through [`later`]).
pub fn is_loop() -> bool {
    LOOPS.contains(&caller()) && COMMITTING.try_with(|_| ()).is_err()
}

/// A loop's turn to read a table, within the rate: waited for (and out of any pause) before the table's load lock
/// is taken. A request, or a starting server's `start` reads, go at once. A background loop's load also holds a
/// permit of [`crate::priority::load_permit`]'s pool while it loads: the turn returned, dropped once the load is
/// done.
#[must_use]
pub async fn turn() -> Option<tokio::sync::SemaphorePermit<'static>> {
    if is_request() || caller() == "start" {
        return None;
    }
    wait_turn().await;
    loop {
        let wait = RATE.lock().unwrap().take(Instant::now());
        match wait {
            Some(w) => tokio::time::sleep(w).await,
            None => break,
        }
    }
    crate::priority::load_permit().await
}

/// Loops' loads a second ([`RATE`]), as a token bucket holding at most [`BURST_SECS`] of them.
struct Rate {
    per_sec: f64,
    tokens: f64,
    at: Instant,
}

/// The most loops may load at once after an idle while, in seconds of their rate.
const BURST_SECS: f64 = 5.0;

impl Rate {
    fn refill(&mut self, now: Instant) {
        let cap = (self.per_sec * BURST_SECS).max(1.0);
        self.tokens = (self.tokens
            + now.saturating_duration_since(self.at).as_secs_f64() * self.per_sec)
            .min(cap);
        self.at = now;
    }

    /// Take a turn: None when taken (or there is no limit), else how long until one is free.
    fn take(&mut self, now: Instant) -> Option<Duration> {
        if self.per_sec <= 0.0 {
            return None;
        }
        self.refill(now);
        if self.tokens < 1.0 {
            return Some(Duration::from_secs_f64((1.0 - self.tokens) / self.per_sec));
        }
        self.tokens -= 1.0;
        None
    }
}

static RATE: LazyLock<Mutex<Rate>> = LazyLock::new(|| {
    let per_min = crate::settings::BACKGROUND_CATALOG_READS_PER_MIN
        .get()
        .max(0.0);
    let per_sec = per_min / 60.0;
    if per_sec > 0.0 {
        eprintln!("memstore: background catalog loads held to {per_min} a minute");
    }
    Mutex::new(Rate {
        per_sec,
        tokens: (per_sec * BURST_SECS).max(1.0),
        at: Instant::now(),
    })
});

/// The catalog said its quota is spent: loops' loads wait what it asked (`Retry-After`), or 5 s, give or take a
/// second, so servers sharing the quota don't all ask again at the same instant.
fn throttled<T>(r: &iceberg::Result<T>) {
    let Err(e) = r else {
        return;
    };
    let e = anyhow::anyhow!("{e:?}");
    if !crate::retry::is_throttled(&e) {
        return;
    }
    let jitter = Duration::from_millis(uuid::Uuid::new_v4().as_u128() as u64 % 2000);
    let until = Instant::now() + crate::retry::wait_hint(&e) + jitter - Duration::from_secs(1);
    let mut paused = PAUSED.lock().unwrap();
    if paused.is_none_or(|t| t < until) {
        if paused.is_none_or(|t| t < Instant::now()) {
            eprintln!(
                "memstore: the catalog's read quota is spent: background loads wait {} ms",
                until.saturating_duration_since(Instant::now()).as_millis()
            );
        }
        *paused = Some(until);
    }
}

/// Who loaded which table of which namespace: (caller, table, namespace).
type Key = (&'static str, String, String);

/// Loads since the last report, by [`Key`].
static COUNTS: LazyLock<Mutex<HashMap<Key, u64>>> = LazyLock::new(Default::default);

fn count(table: &TableIdent) {
    crate::loops::moved();
    let ns = table.namespace().to_url_string();
    *COUNTS
        .lock()
        .unwrap()
        .entry((caller(), table.name().to_string(), ns))
        .or_default() += 1;
}

/// The loads since the last report, as one line (none when there were none): the total, then the most by caller,
/// by table and by namespace. Counting starts again.
pub fn report() -> Option<String> {
    let counts = std::mem::take(&mut *COUNTS.lock().unwrap());
    let total: u64 = counts.values().sum();
    if total == 0 {
        return None;
    }
    let top = |key: &dyn Fn(&Key) -> String, n: usize| -> String {
        let mut by: HashMap<String, u64> = HashMap::new();
        for (k, v) in &counts {
            *by.entry(key(k)).or_default() += v;
        }
        let mut by: Vec<(String, u64)> = by.into_iter().collect();
        by.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let more = by.len().saturating_sub(n);
        let mut s = by
            .iter()
            .take(n)
            .map(|(k, v)| format!("{k} {v}"))
            .collect::<Vec<_>>()
            .join(", ");
        if more > 0 {
            s += &format!(" and {more} more");
        }
        s
    };
    Some(format!(
        "{total} table loads (by caller: {}; by table: {}; by namespace: {})",
        top(&|k| k.0.to_string(), 12),
        top(&|k| k.1.clone(), 8),
        top(&|k| k.2.clone(), 8),
    ))
}

/// Requests that read files since the last report ([`report_reads`]), and the bytes they answered: by caller, and
/// by table and kind of file ([`file_kind`]).
static READS: LazyLock<Mutex<Reads>> = LazyLock::new(Default::default);

/// Requests and their bytes, by caller and kind of file.
type Reads = HashMap<(&'static str, String), (u64, u64)>;

/// Counts one request that read the file at `path`, for [`caller`]. An object store bills by the request, however few
/// bytes it answers, and one that fails too.
pub(crate) fn read(path: &str, bytes: usize) {
    read_as(file_kind(path), bytes);
}

/// [`read`], of a file that is no table's, named by what it is (`training log`).
pub fn read_as(what: impl Into<String>, bytes: usize) {
    crate::silence::moved();
    let mut reads = READS.lock().unwrap();
    let n = reads.entry((caller(), what.into())).or_default();
    n.0 += 1;
    n.1 += bytes as u64;
}

/// The table a file belongs to and what kind of its files it is (`episodes bodies`, `ledger metadata`), by its path:
/// `<namespace>/<table>/<kind>/..`, with an id of the catalog's own after the table on some.
fn file_kind(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    let Some(at) = parts
        .iter()
        .rposition(|p| ["bodies", "data", "metadata"].contains(p))
    else {
        return "other".into();
    };
    let table = parts[..at]
        .iter()
        .position(|p| p.starts_with("memory_"))
        .and_then(|ns| parts[..at].get(ns + 1))
        .unwrap_or(&"other");
    format!("{table} {}", parts[at])
}

/// The requests that read object storage since the last report, as one line (none when there were none): the tables'
/// files and the engine's own, the most by caller and by kind of file, then the search indexes', which Lance counts
/// without saying whose they are, by kind of file. Counting starts again.
pub fn report_reads() -> Option<String> {
    let reads = std::mem::take(&mut *READS.lock().unwrap());
    let (index, index_bytes) = crate::search::index_reads();
    let index_by = crate::search::index_reads_by_file();
    let (total, bytes) = reads.values().fold((0, 0), |(n, b), r| (n + r.0, b + r.1));
    if total + index == 0 {
        return None;
    }
    let mut by: Vec<_> = reads.into_iter().collect();
    by.sort_by(|a, b| b.1.0.cmp(&a.1.0).then(a.0.cmp(&b.0)));
    let more = by.len().saturating_sub(12);
    let mut top = by
        .iter()
        .take(12)
        .map(|((who, what), (n, b))| format!("{who}: {what} {n}, {} KB", b >> 10))
        .collect::<Vec<_>>()
        .join("; ");
    if more > 0 {
        top += &format!("; and {more} more");
    }
    let index_top = index_by
        .iter()
        .take(12)
        .map(|(what, n)| format!("{what} {n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let index_top = match index_top.is_empty() {
        true => index_top,
        false => format!(" ({index_top})"),
    };
    Some(format!(
        "{total} reads, {} MB ({top}); and {index} of search indexes, {} MB{index_top}",
        bytes >> 20,
        index_bytes >> 20
    ))
}

/// The catalog a [`Store`](crate::Store) reads through: each table load (and existence check, a load too to a
/// REST catalog) counted ([`report`]).
#[derive(Debug)]
pub struct Counted {
    inner: Arc<dyn Catalog>,
}

impl Counted {
    pub fn wrap(inner: Arc<dyn Catalog>) -> Arc<dyn Catalog> {
        Arc::new(Counted { inner })
    }
}

#[async_trait::async_trait]
impl Catalog for Counted {
    async fn list_namespaces(
        &self,
        parent: Option<&NamespaceIdent>,
    ) -> iceberg::Result<Vec<NamespaceIdent>> {
        self.inner.list_namespaces(parent).await
    }
    async fn create_namespace(
        &self,
        ns: &NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<iceberg::Namespace> {
        self.inner.create_namespace(ns, props).await
    }
    async fn get_namespace(&self, ns: &NamespaceIdent) -> iceberg::Result<iceberg::Namespace> {
        self.inner.get_namespace(ns).await
    }
    async fn namespace_exists(&self, ns: &NamespaceIdent) -> iceberg::Result<bool> {
        self.inner.namespace_exists(ns).await.map_err(unread)
    }
    async fn update_namespace(
        &self,
        ns: &NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        self.inner.update_namespace(ns, props).await
    }
    async fn drop_namespace(&self, ns: &NamespaceIdent) -> iceberg::Result<()> {
        self.inner.drop_namespace(ns).await
    }
    async fn list_tables(&self, ns: &NamespaceIdent) -> iceberg::Result<Vec<TableIdent>> {
        self.inner.list_tables(ns).await.map_err(unread)
    }
    async fn create_table(
        &self,
        ns: &NamespaceIdent,
        creation: TableCreation,
    ) -> iceberg::Result<Table> {
        self.inner.create_table(ns, creation).await
    }
    async fn load_table(&self, table: &TableIdent) -> iceberg::Result<Table> {
        wait_turn().await;
        count(table);
        let r = answered(table, || self.inner.load_table(table)).await;
        throttled(&r);
        r
    }
    async fn drop_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        paced(table, self.inner.drop_table(table)).await
    }
    async fn purge_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        paced(table, self.inner.purge_table(table)).await
    }
    async fn table_exists(&self, table: &TableIdent) -> iceberg::Result<bool> {
        wait_turn().await;
        count(table);
        let r = answered(table, || self.inner.table_exists(table)).await;
        throttled(&r);
        r
    }
    async fn rename_table(&self, src: &TableIdent, dest: &TableIdent) -> iceberg::Result<()> {
        self.inner.rename_table(src, dest).await
    }
    async fn register_table(&self, table: &TableIdent, location: String) -> iceberg::Result<Table> {
        self.inner.register_table(table, location).await
    }
    async fn update_table(&self, commit: TableCommit) -> iceberg::Result<Table> {
        let table = commit.identifier().clone();
        let sent = answered_update(&table, self.inner.update_table(commit));
        paced(&table, async { sent.await.map_err(refused_or_unknown) }).await
    }
}

/// How long the catalog has to answer one read of a table's metadata ([`answered`]): far past a slow answer.
const ANSWER_WITHIN: Duration = Duration::from_secs(30);

/// `read`, a read of `table` from the catalog, asked once more when no answer came within [`ANSWER_WITHIN`], then
/// failed. The catalog's HTTP client has no limit of its own, and a table's load holds the table's load lock
/// meanwhile: one request never answered would hold up every later read of the table, and every save, until the
/// server restarted. Reads only: a commit given up on may have landed.
async fn answered<T, F: Future<Output = iceberg::Result<T>>>(
    table: &TableIdent,
    read: impl Fn() -> F,
) -> iceberg::Result<T> {
    for tries_left in [1, 0] {
        if let Ok(r) = tokio::time::timeout(ANSWER_WITHIN, read()).await {
            return r.map_err(unread);
        }
        eprintln!(
            "memstore: the catalog gave no answer about {table} in {} s: {}",
            ANSWER_WITHIN.as_secs(),
            match tries_left {
                0 => "given up",
                _ => "asking again",
            }
        );
    }
    // Worded as a lost connection is, which callers take for transient ([`crate::retry::is_transient`]).
    Err(iceberg::Error::new(
        iceberg::ErrorKind::Unexpected,
        format!("connection error: the catalog gave no answer about {table}"),
    ))
}

/// `e`, of a read from the catalog, worded as a lost connection where the HTTP client got no whole answer, whatever its
/// own words for why: callers take that for transient ([`crate::retry::is_transient`]). Not of an update, which may have
/// landed ([`refused_or_unknown`]).
fn unread(e: iceberg::Error) -> iceberg::Error {
    // Once: a store made from another's catalog wraps it again.
    let said = e.to_string().contains("read: connection error");
    match e.message() == "Failed to execute http request" && !said {
        true => e.with_context("read", "connection error"),
        false => e,
    }
}

/// How long the catalog has to answer one update of a table ([`answered_update`]): far past the slowest.
static UPDATE_WITHIN: LazyLock<Duration> =
    LazyLock::new(|| Duration::from_millis(crate::settings::fixed("update_within_ms", 60_000)));

tokio::task_local! {
    /// [`until_answered`].
    static AWAITED: ();
}

/// `work`, whose updates are waited for until they are answered, however long that takes: where one given up on could
/// land over what is made after it.
pub(crate) async fn until_answered<F: Future>(work: F) -> F::Output {
    AWAITED.scope((), work).await
}

/// What an update says that got no answer in time.
const NO_ANSWER: &str = "the catalog gave no answer: commit state is unknown";

/// `update`, an update of `table` sent once, given up on when no answer came within [`UPDATE_WITHIN`]: every save of the
/// table waits behind it. It may have landed, and may land yet, so it fails as one whose answer was lost: whoever sent it
/// reads the table for it. One made on a snapshot can't land once another has; one that would do harm late waits for its
/// answer ([`until_answered`]).
async fn answered_update<T>(
    table: &TableIdent,
    update: impl Future<Output = iceberg::Result<T>>,
) -> iceberg::Result<T> {
    if AWAITED.try_with(|_| ()).is_ok() {
        return update.await;
    }
    let within = *UPDATE_WITHIN;
    if let Ok(r) = tokio::time::timeout(within, update).await {
        return r;
    }
    eprintln!(
        "memstore: the catalog gave no answer to an update of {table} in {} s: it may have landed",
        within.as_secs()
    );
    Err(iceberg::Error::new(
        iceberg::ErrorKind::Unexpected,
        format!("{NO_ANSWER} ({table})"),
    ))
}

/// What an update says that failed with no clear refusal ([`refused_or_unknown`]).
const NOT_REFUSED: &str = "no clear refusal: commit state is unknown";

/// `e`, of an update that was sent: as it is where the catalog clearly refused it, by the error's kind or the answer's
/// status. Any other, as a connection that closed before the answer came, leaves it open whether the update landed, and
/// says so in the words the library has for that ([`crate::commit_state_unknown`]): whoever sent it looks.
///
/// Some of those never left this process (signing in failed, or the client's own steps before the request): nothing in
/// the error tells them from the rest.
fn refused_or_unknown(e: iceberg::Error) -> iceberg::Error {
    use iceberg::ErrorKind::*;
    let said = e.to_string();
    // The client's first words on an answer it has no kind for ("Unexpected, context: { status: 403 Forbidden, ..."):
    // only there, as what follows is the answer's own text.
    let status = said
        .split_once(", context: { status: ")
        .filter(|(kind, _)| !kind.contains(' '))
        .and_then(|(_, rest)| rest.get(..3)?.parse::<u16>().ok());
    let refused = matches!(
        e.kind(),
        CatalogCommitConflicts | TableNotFound | NamespaceNotFound | PreconditionFailed
    ) || matches!(status, Some(400 | 401 | 403 | 404 | 429));
    match refused || said.contains("commit state is unknown") {
        true => e,
        false => e.with_context("update", NOT_REFUSED),
    }
}

/// Whether an update failed with `e`, which leaves open whether it landed and isn't known to pass
/// ([`refused_or_unknown`]).
pub(crate) fn not_refused(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains(NOT_REFUSED) && !crate::retry::is_transient(e)
}

/// Whether an update failed with `e` for having no answer in time.
pub(crate) fn no_answer(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains(NO_ANSWER)
}

/// `update`, an update of `table`, in its turn ([`pace_update`]) and noted if refused for the rate. Once per
/// update: a store made from another's catalog wraps it again, and the inner wrapper passes it on as it is.
async fn paced<T>(
    table: &TableIdent,
    update: impl Future<Output = iceberg::Result<T>>,
) -> iceberg::Result<T> {
    if PACED.try_with(|_| ()).is_ok() {
        return update.await;
    }
    PACED
        .scope((), async {
            if !pace_update(table).await {
                // Never sent, so as sure as a lost race that it didn't land.
                return Err(iceberg::Error::new(
                    iceberg::ErrorKind::CatalogCommitConflicts,
                    "no turn at the ledger came up in time",
                ));
            }
            crate::loops::moved();
            let r = update.await;
            crate::loops::moved();
            update_throttled(table, &r);
            r
        })
        .await
}

/// The window a catalog limits one table's updates in (BigLake: 5 per 10 s).
const UPDATE_WINDOW: Duration = Duration::from_secs(10);

/// The ledger's key among [`UPDATES`]: every scope's commits go to it.
pub fn ledger() -> String {
    format!("{}.{}", crate::SYSTEM_NS, crate::LEDGER)
}

/// Updates of one table this process may send per [`UPDATE_WINDOW`]: 4 on `gcp` (BigLake allows 5 a table, one left
/// for other servers), else none counted (0).
static UPDATES_PER_WINDOW: LazyLock<usize> = LazyLock::new(|| {
    let gcp = crate::settings::PLATFORM.given().as_deref() == Some("gcp");
    crate::settings::fixed("table_updates_per_10s", if gcp { 4 } else { 0 })
});

/// Per table (`ns.name`): when this process last sent its updates, and until when the next waits because the
/// catalog refused one for the table's update rate.
#[derive(Default)]
struct Updates {
    /// With whether it was an append's ([`appending`]).
    sent: std::collections::VecDeque<(Instant, bool)>,
    held_until: Option<Instant>,
}

static UPDATES: LazyLock<Mutex<HashMap<String, Updates>>> = LazyLock::new(Default::default);

impl Updates {
    /// Until when an update sent at `now`, an append's or not, waits; None when it may go.
    fn full_until(&mut self, now: Instant, limit: usize, append: bool) -> Option<Instant> {
        while self
            .sent
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) >= UPDATE_WINDOW)
        {
            self.sent.pop_front();
        }
        let held = self.held_until.filter(|h| *h > now);
        let full = (limit > 0 && self.sent.len() >= limit)
            .then(|| self.sent.front().map(|(t, _)| *t + UPDATE_WINDOW))
            .flatten();
        let share = (limit > 0 && append)
            .then(|| {
                let own = self.sent.iter().filter(|(_, a)| *a);
                let over = (own.clone().count() + 1).saturating_sub(append_share(limit));
                own.map(|(t, _)| *t + UPDATE_WINDOW).take(over).last()
            })
            .flatten();
        held.max(full).max(share)
    }
}

/// Of a table's updates per window, those appended messages may take: a quarter, one at least. Every other write shares
/// the table (the ledger is one for all scopes) and queues for the same rate, and an append that lands also makes a
/// write planned before it start again, so with one in four at least two others land in every window.
fn append_share(limit: usize) -> usize {
    (limit / 4).max(1)
}

/// `fut`, its table updates counted as appended messages' ([`append_share`]). It sends the ledger none after `until`.
pub async fn appending<F: Future>(until: Instant, fut: F) -> F::Output {
    APPENDING.scope(Some(until), fut).await
}

/// Whether this is an append ([`appending`]) whose time is up.
pub(crate) fn out_of_time() -> bool {
    let until = APPENDING.try_with(|a| *a).ok().flatten();
    until.is_some_and(|t| Instant::now() >= t)
}

/// `fut`, a table's upkeep after a commit: never held to what its caller may take ([`appending`]).
pub(crate) async fn upkeep<F: Future>(fut: F) -> F::Output {
    APPENDING.scope(None, fut).await
}

/// The one append's turn at `table` in this process, once the table may take one, so what it writes is worked out then
/// and not a window earlier. None where no rate is set. `Err` when none came up within `patience`.
pub async fn append_turn(
    table: &str,
    patience: Duration,
) -> std::result::Result<Option<tokio::sync::SemaphorePermit<'static>>, tokio::time::error::Elapsed>
{
    static ONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let limit = *UPDATES_PER_WINDOW;
    if limit == 0 {
        return Ok(None);
    }
    tokio::time::timeout(patience, async {
        let turn = ONE.acquire().await.expect("never closed");
        loop {
            let now = Instant::now();
            let until = {
                let mut all = UPDATES.lock().unwrap();
                all.entry(table.to_string())
                    .or_default()
                    .full_until(now, limit, true)
            };
            match until {
                Some(t) => tokio::time::sleep(t - now).await,
                None => return Some(turn),
            }
        }
    })
    .await
}

/// Whether this process may send the ledger only so many updates a window.
pub(crate) fn ledger_is_rated() -> bool {
    *UPDATES_PER_WINDOW > 0
}

/// Waits until the ledger may take an update, without taking the turn ([`pace_update`] does, as it is sent), so what the
/// update holds is worked out then. Answers whether it waited.
pub(crate) async fn room_at_ledger() -> bool {
    let mut waited = false;
    loop {
        let now = Instant::now();
        let until = {
            let mut all = UPDATES.lock().unwrap();
            let u = all.entry(ledger()).or_default();
            u.full_until(now, *UPDATES_PER_WINDOW, false)
        };
        let Some(free) = until else {
            return waited;
        };
        waited = true;
        tokio::time::sleep(free - now).await;
    }
}

/// Wait until `table` may take another update: past any hold a refusal set, and within the rate. The turn is taken
/// (the update counted) when this returns true; false says that none came up in the time an append has ([`appending`]).
async fn pace_update(table: &TableIdent) -> bool {
    let key = format!("{}.{}", table.namespace().to_url_string(), table.name());
    let limit = *UPDATES_PER_WINDOW;
    let until = APPENDING.try_with(|a| *a).ok().flatten();
    // Its rows, on a table before the ledger, are sent all the same: only the ledger's update makes them count.
    let last = until.filter(|_| key == ledger());
    loop {
        let wait = {
            let now = Instant::now();
            let mut all = UPDATES.lock().unwrap();
            // Tables nobody updated for a window are forgotten, so the map holds only the ones in use.
            if all.len() > 1024 {
                all.retain(|_, u| {
                    u.held_until.is_some_and(|h| h > now)
                        || u.sent.back().is_some_and(|(t, _)| now - *t < UPDATE_WINDOW)
                });
            }
            let u = all.entry(key.clone()).or_default();
            match u.full_until(now, limit, until.is_some()) {
                Some(free) if last.is_some_and(|t| free > t) => return false,
                Some(free) => free - now,
                None => {
                    u.sent.push_back((now, until.is_some()));
                    return true;
                }
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// The catalog refused an update of `table` for load (a 429): its next update waits a window out, whoever asks.
fn update_throttled<T>(table: &TableIdent, r: &iceberg::Result<T>) {
    let Err(e) = r else {
        return;
    };
    if !crate::retry::is_throttled(&anyhow::anyhow!("{e:?}")) {
        return;
    }
    let key = format!("{}.{}", table.namespace().to_url_string(), table.name());
    let until = Instant::now() + UPDATE_WINDOW;
    let mut all = UPDATES.lock().unwrap();
    let u = all.entry(key).or_default();
    if u.held_until.is_none_or(|h| h < until) {
        eprintln!(
            "memstore: the catalog refused an update of {}.{} for its rate: its updates wait {} s",
            table.namespace().to_url_string(),
            table.name(),
            UPDATE_WINDOW.as_secs()
        );
        u.held_until = Some(until);
    }
}

/// Whether a commit was refused for load (a table's update rate or a quota): tried again, it waits its turn
/// ([`pace_update`]).
pub fn commit_throttled(e: &iceberg::Error) -> bool {
    crate::retry::is_throttled(&anyhow::anyhow!("{e:?}"))
}
