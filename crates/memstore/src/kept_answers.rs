//! Answers kept per reader and memory state, for the reads that go through every fact or record a reader may read
//! to show a page: the review lists (conflicts, proposals, the dream's decisions), the lessons and their count,
//! the entity graph and the entities listed by type.
//!
//! - At the same memory state ([`At`]), a reader's answer is the same: it is kept, and answered again at once.
//! - The state is main's visibility state itself (its build, [`crate::Vis::build`], beside its heads) and the facts
//!   table's snapshot as this server reads them (and the answer log's rows, for an answer that reads them: [`Log`]): an answer read before the facts table, or the tables the
//!   visibility state is built from (an episode's record, an ACL, a decision), caught up with a commit is worked
//!   out again once they have. Heads alone don't say it: a state built while the episodes table lagged the ledger
//!   has a commit's heads without its episodes.
//! - Once main moved on, a reader's last answer is answered at once while the new state's is worked out in the
//!   background for the next read, but only while memory lost nothing since it was worked out, and for at most
//!   [`STALE`], or [`SUMMARY_STALE`] for a page's summary ([`Kept::summary`]: a return visit within the hour is
//!   answered at once), or however long ago it was for a Studio page's read ([`Kept::however_old`]: what was only
//!   added since, episodes, facts, closures, quotes, decisions or sessions logged, never keeps its reader waiting,
//!   on a page visited every few hours as on one visited every minute). Lost nothing: main's [`crate::Vis::removals`] is the same, so is the scope's loss count
//!   ([`crate::losses`], counted by every forget, delete, retraction, narrowed ACL, retired version, retention
//!   policy, purge and offboarding made here, and by every loss a build of main's state finds, what aged out
//!   included), so is the facts table's generation (it moves when an erasure or a forget rewrites facts away),
//!   and so is everything else the answer pins. Otherwise the answer is worked out again on that read, so it
//!   never shows what was taken away.
//! - The loss count and the facts table are read before the state the answer reads is pinned ([`Mark`]): a
//!   removal that ends while an answer is worked out leaves that answer behind.
//! - An answer kept here is one reader's: its key names the reader exactly (who, and every group they read as), so
//!   no reader is ever answered what was worked out for another, wider or narrower.
//! - A change this server makes to what these read (a conflict resolved, a proposal decided, a dream decision
//!   undone or applied, an owner set) drops the scope's answers ([`changed`]): its maker's next read is worked out
//!   on it. An asker's own end that doesn't count of a session the log showed as counting takes that session only
//!   from the answers that leave such sessions out (the activity, Home): it drops only those
//!   ([`ended_not_counting`], [`Kept::leaves_out_uncounted`]). Another server's change reaches this one's readers as any write does: within [`STALE`], or on the
//!   read after the next for an answer kept however old ([`Kept::however_old`]), or, for an answer worked out ahead,
//!   once the loop works it out again (within [`AHEAD_FRESH`], see below).
//! - An answer over a window that ends now (the last 30 days, [`At::windowed`]) is answered as it is for
//!   [`WINDOW_FRESH`] at the same state; past it, it is answered while the next is worked out in the background, as
//!   when main moved on: its window never ends more than its kind's [`STALE`] (or [`SUMMARY_STALE`]) before now.
//! - The answers worked out again in the background while an older one is answered take turns across the server,
//!   one at a time, each waiting while a read someone waits on is under way ([`REFRESHES_AT_ONCE`]).
//! - Worked out ahead: a server's loop may make a reader's reads again before they ask ([`ahead`]), each kept answer
//!   they read then worked out at main's state as it is (not answered from an earlier one). For [`AHEAD_FRESH`] after,
//!   a read that finds main moved on since is answered it as above (never past a loss) without working its next out:
//!   the loop works it out again before then. A visit to a page kept so starts no work in the background.
//! - An answer is worked out once at a time: a read that finds the reader's being worked out waits for it rather
//!   than working it out again, if it is at the same state, or (a read that may lag) at one an answer kept from
//!   would be served at, as above. The work runs on its own, so a request that
//!   stops waiting (a page closed, a read answered without it) doesn't stop it: the next read finds it kept. Searches
//!   are the exception ([`Kept::stopped_unwatched`]): one no read waits for any more stops.
//! - An answer served from an earlier state than the one asked for (while the next is worked out) is noted
//!   ([`not_sharable`]): what is built from it can say that it isn't the asked state's ([`sharable`]).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use tokio::sync::watch;

/// `work`, run on a task of its own, with the asker's reads of main served as theirs are past quotes, closures and
/// decisions ([`crate::lagging_past_endings`], Studio's Home), so the work doesn't wait for the build they skipped.
fn past_endings<F: Future>(
    work: F,
) -> tokio::task::futures::TaskLocalFuture<std::cell::Cell<bool>, F> {
    crate::lagging_past_endings(crate::lags_past_endings(), work)
}

/// How long an answer's work may take before [`timed_work`] says where it went.
pub(crate) const SLOW_WORK: Duration = Duration::from_secs(1);

/// `job`, an answer's work run in the background, with its steps timed ([`crate::phases`]): the reads that wait on it
/// see only how long they waited, so work taking [`SLOW_WORK`] or longer logs its own steps (a wait for a listing's
/// turn among them). `why`: a read waiting on it, or a refresh while a kept answer is served.
async fn timed_work<T>(ns: &str, why: &str, job: impl Future<Output = Result<T>>) -> Result<T> {
    let began = Instant::now();
    // Boxed: the work is large, and a spawned task's future is built on the stack before it is moved to the heap.
    let (got, timed) = crate::phases::timed(Box::pin(job)).await;
    let took = began.elapsed();
    if took >= SLOW_WORK {
        eprintln!(
            "kept answer in {ns} worked out in {} ms ({why}{}): {}",
            took.as_millis(),
            if got.is_err() { ", failed" } else { "" },
            timed.marks
        );
    }
    got
}

/// Resolves once no read waits on `tx`'s outcome: only the running entry's receiver is left ([`Running::done`]), or
/// none once `listed` says the entry is no longer the one under way (a newer read's work replaced it). Looked
/// at a few times a second; the work stops at its next await (a search's, after the batch of rows under way).
async fn unwatched<T>(tx: &watch::Sender<Option<T>>, listed: impl Fn() -> bool) {
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        // The work's own entry among those under way holds a receiver while it is listed; once a newer read's work
        // took its place, every receiver left is a read's.
        if tx.receiver_count() <= listed() as usize {
            return;
        }
    }
}

/// The caller ([`crate::loads::by`]) whose answers' work [`left_by_home_ahead`] waits for.
const HOME_AHEAD: &str = "home_ahead";

/// Answers under way that Home's loop started ([`HOME_AHEAD`]), its parts' own among them.
static UNDER_WAY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Woken when the last of them ends.
static NONE_LEFT: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// One of them, while held.
struct UnderWay;

impl UnderWay {
    /// Counted when this task works for Home's loop.
    fn begin() -> Option<UnderWay> {
        (crate::loads::caller() == HOME_AHEAD).then(|| {
            UNDER_WAY.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            UnderWay
        })
    }
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        if UNDER_WAY.fetch_sub(1, std::sync::atomic::Ordering::AcqRel) == 1 {
            NONE_LEFT.notify_waiters();
        }
    }
}

/// Waits, at most `most`, until no answer Home's loop started is under way. A Home that stops waiting for a part
/// leaves the part's work running, on a task of its own ([`Kept::worked_out`]).
pub async fn left_by_home_ahead(most: Duration) {
    let until = tokio::time::Instant::now() + most;
    loop {
        let none = NONE_LEFT.notified();
        tokio::pin!(none);
        // Registered before the count is read, so an end between the two still wakes it.
        none.as_mut().enable();
        if UNDER_WAY.load(std::sync::atomic::Ordering::Acquire) == 0
            || tokio::time::timeout_at(until, none).await.is_err()
        {
            return;
        }
    }
}

/// How many kept answers are worked out again in the background at once across the server, while an older one is
/// answered ([`Kept::get`]): a visit a while after the last finds every answer its pages read behind main, and
/// their refreshes, all started at once, held the workers that visit's own reads were waiting for (six at once, 1-6 s
/// each, on staging; two at once still slowed a page's listing from 0.1 s to 0.7 s). Each waits its turn, and then
/// while a read someone waits on is under way ([`crate::priority::pause_for_reads`]); the reads asked meanwhile are
/// answered the older answer, as before.
const REFRESHES_AT_ONCE: usize = 1;

/// The turns of [`REFRESHES_AT_ONCE`].
static REFRESH_TURNS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(REFRESHES_AT_ONCE);

/// How old a kept answer may be and still be answered while the memory moved on, its next worked out in the
/// background meanwhile (it never is past a loss): a review list's or a listing's ([`Kept::new`]).
pub const STALE: Duration = Duration::from_secs(600);

/// [`STALE`] for a page's summary ([`Kept::summary`]: Home's, Advice's and Learned's counts and lists), whose numbers
/// may lag what was added since: a return visit within the hour is answered at once.
pub const SUMMARY_STALE: Duration = Duration::from_secs(3600);

/// How long after a loop worked a kept answer out ahead ([`ahead`]), or found it still current, a read that finds main
/// moved on since is answered it without working its next out in the background: the loop works it out again first
/// (every 4 minutes: at most half of this). Never past a loss, as any kept answer.
pub const AHEAD_FRESH: Duration = Duration::from_secs(600);

tokio::task_local! {
    /// Set within [`ahead`].
    static AHEAD: ();
}

/// `fut`, made by a loop ahead of the reads that want its answers: every kept answer it reads is worked out at main's
/// state as it is now (or found current there), rather than answered from an earlier state while the next is worked
/// out in the background, and marked so for [`AHEAD_FRESH`]. What it works out is kept under the same keys as when
/// the reader asks: its reads must be made as the reader, through the request's own code.
pub async fn ahead<F: Future>(fut: F) -> F::Output {
    AHEAD.scope((), fut).await
}

/// Whether this task works answers out ahead ([`ahead`]).
fn is_ahead() -> bool {
    AHEAD.try_with(|_| ()).is_ok()
}

/// `job`, under [`ahead`] when `ahead`: work spawned from an ahead read reads its own kept answers ahead too.
async fn ahead_if<F: Future>(ahead: bool, job: F) -> F::Output {
    match ahead {
        true => AHEAD.scope((), job).await,
        false => job.await,
    }
}

/// How old a kept answer over a window that ends now ([`At::windowed`]) may be and still be answered as it is at the
/// same state: past it, it is answered while the next is worked out in the background, up to its kind's [`STALE`].
pub const WINDOW_FRESH: Duration = Duration::from_secs(600);

tokio::task_local! {
    /// Set within [`sharable`]: whether what the task worked out is the asked state's ([`not_sharable`]).
    static SHARABLE: Arc<std::sync::atomic::AtomicBool>;
}

tokio::task_local! {
    /// Set while an answer is worked out to be kept: whether a part of it was left out because memory was short
    /// ([`part_shed`]).
    static PART_SHED: Arc<std::sync::atomic::AtomicBool>;
}

/// A part of the answer this task is working out was left out because memory was short ([`crate::running::Shed`]):
/// the answer is served, never kept, so a read once memory is back works it out whole. Nothing outside an answer
/// being worked out.
pub fn part_shed() {
    let _ = PART_SHED.try_with(|f| f.store(true, std::sync::atomic::Ordering::Relaxed));
}

/// `fut`'s output, and whether it is that of the state it was asked at: not when anything it read answered from an
/// earlier state while the next was worked out ([`not_sharable`]).
pub async fn sharable<F: Future>(fut: F) -> (F::Output, bool) {
    let ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let out = SHARABLE.scope(ok.clone(), fut).await;
    (out, ok.load(std::sync::atomic::Ordering::Relaxed))
}

/// What this task is working out is not the asked state's ([`sharable`]): it read an answer from an earlier one (a
/// kept answer served while the next is worked out). Nothing outside [`sharable`].
pub fn not_sharable() {
    let _ = SHARABLE.try_with(|ok| ok.store(false, std::sync::atomic::Ordering::Relaxed));
}

tokio::task_local! {
    /// Set within [`of_its_state`]: whether every kept answer the task read was worked out at the memory state asked.
    static OF_ITS_STATE: Arc<std::sync::atomic::AtomicBool>;
}

/// `fut`'s output, and whether every kept answer it read was of the memory state it asked at ([`At::same_memory`]).
/// Narrower than [`sharable`]: an answer whose log only grew, or whose window only aged, is of its state.
pub async fn of_its_state<F: Future>(fut: F) -> (F::Output, bool) {
    let ok = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let out = OF_ITS_STATE.scope(ok.clone(), fut).await;
    (out, ok.load(std::sync::atomic::Ordering::Relaxed))
}

/// `f`, to run on a task of its own for the work this is called in: a kept answer it reads from an earlier memory
/// state is noted for that work ([`of_its_state`]), as one it read itself is. Nothing outside [`of_its_state`].
pub fn carry<F: Future>(f: F) -> impl Future<Output = F::Output> {
    // Boxed, as [`crate::phases::carry`]'s is.
    let f = Box::pin(f);
    let whole = OF_ITS_STATE.try_with(Arc::clone).ok();
    async move {
        match whole {
            Some(whole) => OF_ITS_STATE.scope(whole, f).await,
            None => f.await,
        }
    }
}

/// What this task is working out read a kept answer from an earlier memory state ([`of_its_state`]).
fn from_an_earlier_state() {
    let _ = OF_ITS_STATE.try_with(|ok| ok.store(false, std::sync::atomic::Ordering::Relaxed));
}

/// What is read of a scope before the state an answer reads is pinned: its loss count and its facts table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    /// [`crate::losses`] of the scope.
    losses: u64,
    /// The facts table's snapshot and generation ([`crate::Store::facts_mark`]).
    facts: (i64, u64),
}

impl Mark {
    /// Read before pinning the state: a removal that ends after it moves the loss count, so what is worked out
    /// from a state pinned before the removal ended is never answered after it.
    ///
    /// A process's first build of main's state counts a loss (it can't tell one from none), so a mark read before it
    /// would never match the count again: the first answer worked out on a fresh server, or once its state was let
    /// go, would not be kept, and every read stayed cold until a background refresh ran. That build comes first,
    /// then the mark: the answer reads the state it built, which holds whatever it counted.
    pub async fn read(store: &crate::Store, scope: &crate::Scope) -> Result<Mark> {
        if !store.holds_visibility(scope, crate::MAIN) {
            // A read that fails to build it fails on its own read of the state, as it would have.
            let _ = store.lagging_visibility(scope, crate::MAIN).await;
        }
        let losses = crate::losses(&scope.namespace());
        Ok(Mark {
            losses,
            facts: store.facts_mark(scope).await?,
        })
    }

    /// The sequence number of the facts table's snapshot it names: an answer worked out from the table's cached
    /// rows ([`crate::Store::rows`], refreshed apart from the snapshot named here) holds what it names only when
    /// those rows are of this snapshot or a later one.
    pub fn facts_sequence(&self) -> i64 {
        self.facts.0
    }
}

/// The memory state an answer was worked out at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct At {
    /// The heads of the branch read (sorted, as [`crate::Vis::heads`] has them).
    pub heads: Vec<String>,
    /// The visibility state read ([`crate::Vis::build`]): the same heads can be built into states that hold
    /// different things while the tables they are built from catch up with each other.
    vis: u64,
    mark: Mark,
    /// Main's [`crate::Vis::removals`]: an answer is never served past a change in it.
    pub removals: u64,
    /// Whatever else the answer read that must not have moved for its last answer to be served (other branches'
    /// heads, for a list of the proposals on them). Empty when nothing else.
    pub pinned: Vec<String>,
    /// The scope's answer log as read before the answer was worked out, for an answer that reads it ([`Log`]).
    log: Option<Log>,
    /// Other side tables the answer reads that are only added to except by a removal (the votes), as read before it
    /// was worked out ([`At::reading`]): a batch of one gone since is a loss, as for the answer log.
    tables: Vec<Log>,
    /// Whether the answer is over a window that ends when it is worked out ([`At::windowed`]).
    window: bool,
    /// Where the window the answer counts over begins, for one that begins at a set time ([`At::counted_from`]).
    from: Option<i64>,
}

/// The rows of a scope's answer log (`qa_log`) as this server holds them, held so no batch of them is freed (and its
/// identity taken by another) while an answer worked out from them is kept. The log is only ever added to except by
/// a removal (an offboarding, a retention policy, an erasure, here or on another server), which rewrites the files
/// it removed rows from: a log that still holds every batch an answer's log held lost nothing since.
///
/// Only each batch's first column is held: it is what a batch is known by, and holding it keeps the address from
/// being reused, while the batch's other columns go when the table cache lets go of them ([`crate::resident`]).
#[derive(Clone)]
pub struct Log(Arc<Vec<arrow_array::ArrayRef>>);

impl Log {
    /// The log of `scope` as the next read of it would have it.
    pub async fn read(store: &crate::Store, scope: &crate::Scope) -> Result<Log> {
        Self::read_table(store, scope, crate::QA_LOG).await
    }

    /// Side table `name` of `scope` (one only added to except by a removal, as the log is) as the next read of it
    /// would have it: for [`At::reading`].
    pub async fn read_table(store: &crate::Store, scope: &crate::Scope, name: &str) -> Result<Log> {
        let rows = store.side_rows(&scope.namespace(), name).await?;
        Ok(Log(Arc::new(
            rows.iter()
                .filter(|b| b.num_columns() > 0)
                .map(|b| b.column(0).clone())
                .collect(),
        )))
    }

    /// Each batch's identity: its first column, shared by every read of the same data file.
    fn ids(&self) -> Vec<usize> {
        let mut ids: Vec<usize> = self
            .0
            .iter()
            .map(|c| Arc::as_ptr(c) as *const () as usize)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Whether `now` still holds every batch this held.
    fn kept_in(&self, now: &Log) -> bool {
        if Arc::ptr_eq(&self.0, &now.0) {
            return true;
        }
        let now = now.ids();
        self.ids().iter().all(|b| now.binary_search(b).is_ok())
    }
}

/// The same rows: the same batches, though a refresh of the log may have read them into a new list.
impl PartialEq for Log {
    fn eq(&self, other: &Log) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.ids() == other.ids()
    }
}

impl Eq for Log {}

impl std::fmt::Debug for Log {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Log({} batches)", self.0.len())
    }
}

impl At {
    /// Main's state as `vis` has it, pinned after `mark` was read, nothing else pinned.
    pub fn of(mark: Mark, vis: &crate::Vis) -> At {
        At {
            heads: vis.heads().to_vec(),
            vis: vis.build(),
            mark,
            removals: vis.removals,
            pinned: vec![],
            log: None,
            tables: vec![],
            window: false,
            from: None,
        }
    }

    /// The sequence number of the facts table's snapshot its mark names ([`Mark::facts_sequence`]).
    pub fn facts_sequence(&self) -> i64 {
        self.mark.facts_sequence()
    }

    /// For an answer over a window that ends when it is worked out (the last 30 days): at the same state it is
    /// answered as it is for [`WINDOW_FRESH`], then while the next is worked out, up to its kind's [`STALE`].
    pub fn windowed(self) -> At {
        At {
            window: true,
            ..self
        }
    }

    /// For an answer counted from `from` (Home's week, from the start of the hour): one counted from another start is
    /// not this answer, but memory lost nothing for it, so it is answered while the next is worked out, as when main
    /// moved on. Its key needn't name the start, so a new hour finds the last hour's answer rather than none.
    pub fn counted_from(self, from: i64) -> At {
        At {
            from: Some(from),
            ..self
        }
    }

    /// The same state, for an answer that also reads side table `table` ([`Log::read_table`], read before the answer
    /// is worked out, after the mark): answered again at once only while it holds the same rows, and while the
    /// next is worked out only while it lost none of them. A removal another server made (a person forgotten there
    /// whose votes were all this scope held of them) counts no loss here, but takes its batches away.
    pub fn reading(mut self, table: Log) -> At {
        self.tables.push(table);
        self
    }

    /// Whether `self` and `now` are one memory state (the same build of main, marks and pins), whatever the answer log
    /// or a window did since.
    fn same_memory(&self, now: &At) -> bool {
        self.heads == now.heads
            && self.vis == now.vis
            && self.mark == now.mark
            && self.removals == now.removals
            && self.pinned == now.pinned
    }

    /// Whether an answer worked out at `self` `age` ago is answered as it is at `now`: the same state, and for an
    /// answer over a window, young enough.
    fn current(&self, now: &At, age: Duration) -> bool {
        self == now && (!now.window || age < WINDOW_FRESH)
    }

    /// As [`At::of`], for an answer that also reads the scope's answer log, `log` as read before it is worked out
    /// (after `mark`): it is answered again at once only at the same log, and while it is worked out again only
    /// when the log lost nothing since ([`Log`]).
    pub fn with_log(mark: Mark, vis: &crate::Vis, log: Log) -> At {
        At {
            log: Some(log),
            ..At::of(mark, vis)
        }
    }

    /// Whether scope namespace `ns` counted no loss here since the mark was read ([`Mark`]).
    pub fn lost_nothing_here(&self, ns: &str) -> bool {
        self.mark.losses == crate::losses(ns)
    }

    /// Whether memory lost nothing between `self` and `now` (the same removals, loss count, facts generation and
    /// pins): only then may an answer worked out at `self` be answered at `now` while `now`'s is worked out.
    pub fn lost_nothing(&self, now: &At) -> bool {
        self.lost(now).is_none()
    }

    /// What [`At::lost_nothing`] found moved between `self` and `now`, as a read's step names it ([`Kept::get`]):
    /// none when nothing did. Where a window begins ([`At::counted_from`]) is never a loss: what was taken away is
    /// told by the removals, the loss count, the facts generation and the tables, whatever the window.
    fn lost(&self, now: &At) -> Option<&'static str> {
        if self.removals != now.removals {
            return Some("kept answer not served: main lost something");
        }
        if self.mark.losses != now.mark.losses {
            return Some("kept answer not served: a loss counted");
        }
        if self.mark.facts.1 != now.mark.facts.1 {
            return Some("kept answer not served: facts rewritten");
        }
        if self.pinned != now.pinned {
            return Some("kept answer not served: its pins moved");
        }
        if self.tables.len() != now.tables.len()
            || self
                .tables
                .iter()
                .zip(&now.tables)
                .any(|(was, now)| !was.kept_in(now))
        {
            return Some("kept answer not served: a table it read lost rows");
        }
        match (&self.log, &now.log) {
            (None, None) => None,
            (Some(was), Some(now)) if was.kept_in(now) => None,
            _ => Some("kept answer not served: the answer log lost rows"),
        }
    }
}

struct Entry<T> {
    at: At,
    made: Instant,
    /// The scope's [`changed`] count it was worked out under.
    generation: u64,
    answer: Arc<T>,
    /// Whether every kept answer it was worked out from was of `at`'s memory state ([`of_its_state`]). One that read
    /// another from an earlier state, while that one's next was worked out, is answered as an answer from an earlier
    /// state is: at once, its next worked out behind it, until one reads every part at `at`.
    whole: bool,
    /// The refresh started on it, waiting its turn or under way: its task holds the mark this points to until it ends,
    /// however it ends (kept, failed, crashed or dropped).
    refreshing: Weak<()>,
    /// When a loop last worked it out ahead or found it current ([`ahead`]): within [`AHEAD_FRESH`] of it, a read
    /// answered it while main moved on leaves its next to the loop.
    renewed: Option<Instant>,
}

/// How many times this server changed each scope's reviewed memory: an answer worked out before the last is not
/// answered again.
static GENERATIONS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

/// How many times this server changed scope namespace `ns`'s reviewed memory ([`changed`]): read before an answer
/// kept with [`Kept::put`] is worked out.
pub fn generation(ns: &str) -> u64 {
    GENERATIONS.lock().unwrap().get(ns).copied().unwrap_or(0)
}

/// This server changed what the kept answers of scope namespace `ns` read (`why`: what changed, never who): each is
/// worked out again on its next read. Logged, so a visit that finds its answers dropped (`changed here since`) can
/// be traced to what dropped them.
pub fn changed(ns: &str, why: &str) {
    *GENERATIONS
        .lock()
        .unwrap()
        .entry(ns.to_string())
        .or_default() += 1;
    eprintln!("kept answers of {ns} worked out again on their next read: {why}");
    // No one listening is no one to tell.
    let _ = CHANGES.send(ns.to_string());
}

/// How many times this server dropped each scope's answers that leave out the sessions that don't count
/// ([`ended_not_counting`]), beside [`GENERATIONS`].
static UNCOUNTED: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

/// [`generation`], for an answer that leaves out the sessions that don't count ([`Kept::leaves_out_uncounted`]):
/// it moves at every [`changed`] and every [`ended_not_counting`] (both only grow, so their sum moves whenever
/// either does). Read before such an answer kept with [`Kept::put`] is worked out.
pub fn generation_leaving_out(ns: &str) -> u64 {
    generation(ns) + UNCOUNTED.lock().unwrap().get(ns).copied().unwrap_or(0)
}

/// This server logged an end that doesn't count (discarded, empty) of a session of scope namespace `ns` that the
/// answer log showed as counting before (`why`: what, never whose): what it takes away is that session from the
/// reads that leave out the sessions that don't count (the activity and Home, built on it), so only the answers
/// kept of them ([`Kept::leaves_out_uncounted`]) are worked out again on their next read. Every other kept answer
/// reads the session as it read it before, ended now, as for any row the log grows by: answered while the next is
/// worked out, never past a loss.
pub fn ended_not_counting(ns: &str, why: &str) {
    *UNCOUNTED.lock().unwrap().entry(ns.to_string()).or_default() += 1;
    eprintln!(
        "kept answers of {ns} that leave out sessions that don't count worked out again on their next read: {why}"
    );
}

/// The namespaces [`changed`] dropped the kept answers of, as it drops them.
static CHANGES: LazyLock<tokio::sync::broadcast::Sender<String>> =
    LazyLock::new(|| tokio::sync::broadcast::channel(64).0);

/// The namespaces whose kept answers [`changed`] drops from now on, as it drops them: for what works some of them out
/// again in the background before their readers come back ([`crate::lessons::again_after_changes`]). A receiver that
/// falls behind is told it lagged, not given every namespace.
pub fn changes() -> tokio::sync::broadcast::Receiver<String> {
    CHANGES.subscribe()
}

/// What working out an answer came to: the answer, or the failure's message, whether it was a shed
/// ([`crate::running::Shed`]), so a caller waiting on another's work answers a shed as one, and whether it was stopped
/// because no read waited for it any more ([`Kept::stopped_unwatched`]), so one that joined it then works it out.
/// An answer comes with whether everything it was worked out from was of its state ([`Entry::whole`]).
type Worked<T> = Result<(Arc<T>, bool), (String, bool, bool)>;

/// An answer being worked out, for the reads that want the same.
struct Running<T> {
    at: At,
    generation: u64,
    /// Its outcome once worked out (a failure, said, and whether it was work not started while memory was short:
    /// [`crate::running::Shed`], which its waiters are answered as such).
    done: watch::Receiver<Option<Worked<T>>>,
}

/// One kind of kept answer, by scope and reader.
pub struct Kept<T> {
    /// Shared with what sizes them for the memory log ([`Kept::sized`]).
    entries: Arc<Mutex<HashMap<String, Entry<T>>>>,
    running: Mutex<HashMap<String, Running<T>>>,
    /// Answers kept at most; past it, those older than `stale` go, then the oldest.
    max: usize,
    /// How old an answer may be and still be answered while the memory moved on: [`STALE`] or [`SUMMARY_STALE`].
    stale: Duration,
    /// Whether an answer may be kept: one that isn't is still answered to the reads that waited for it.
    keepable: fn(&T) -> bool,
    /// Whether [`Kept::get`] answers a kept answer that lost nothing however old it is ([`Kept::however_old`]).
    any_age: bool,
    /// Whether its answers leave out the sessions that don't count ([`Kept::leaves_out_uncounted`]).
    leaves_out: bool,
    /// Whether a read's work stops once no read waits for it ([`Kept::stopped_unwatched`]).
    stop_unwatched: bool,
    /// Whether an answer never takes the place of one of a newer state ([`Kept::newest_stays`]).
    newest_stays: bool,
}

impl<T: Send + Sync + 'static> Kept<T> {
    pub fn new(max: usize) -> Self {
        Self::new_if(max, |_| true)
    }

    /// [`Kept::new`], for a page's summary: answered while the memory moved on for up to [`SUMMARY_STALE`].
    pub fn summary(max: usize) -> Self {
        Kept {
            stale: SUMMARY_STALE,
            ..Self::new(max)
        }
    }

    /// [`Kept::new`], keeping only the answers `keepable` passes (a search ranked without its vectors, say).
    pub fn new_if(max: usize, keepable: fn(&T) -> bool) -> Self {
        Kept {
            entries: Default::default(),
            running: Mutex::new(HashMap::new()),
            max,
            stale: STALE,
            keepable,
            any_age: false,
            leaves_out: false,
            stop_unwatched: false,
            newest_stays: false,
        }
    }

    /// These answers, each kept only where the one kept is not of a newer state of main ([`crate::Vis::build`]): work
    /// begun at one state may end after work begun later at the next, and a reader shown the newer is not shown the
    /// older again.
    pub fn newest_stays(self) -> Self {
        Kept {
            newest_stays: true,
            ..self
        }
    }

    /// These answers, keeping only those `keepable` passes, as [`Kept::new_if`].
    pub fn keeping_only(self, keepable: fn(&T) -> bool) -> Self {
        Kept { keepable, ..self }
    }

    /// These answers leave out the sessions that don't count ([`crate::sessions::discarded`]: the activity, and Home
    /// built on it): an end that doesn't count of a session they may have shown drops them ([`ended_not_counting`]),
    /// as every [`changed`] does.
    pub fn leaves_out_uncounted(self) -> Self {
        Kept {
            leaves_out: true,
            ..self
        }
    }

    /// These answers' work, started by a read, stops once no read waits for it any more (each asker gone: a timeout, a
    /// disconnect), rather than running on to be kept for the next read: a search asked again is rarely asked the same,
    /// and a search over a scope whose index is missing computes for a minute on every core it gets.
    pub fn stopped_unwatched(self) -> Self {
        Kept {
            stop_unwatched: true,
            ..self
        }
    }

    /// The scope's [`generation`] these answers are kept under: [`generation_leaving_out`] for answers that leave out
    /// the sessions that don't count.
    fn generation_of(&self, ns: &str) -> u64 {
        match self.leaves_out {
            true => generation_leaving_out(ns),
            false => generation(ns),
        }
    }

    /// These answers, answered by [`Kept::get`] once main moved on while memory lost nothing since, however old,
    /// the next worked out in the background meanwhile: a Studio page's read, visited every few hours, never waits
    /// on what was only added since. A loss makes the next read work its answer out, as for any kept answer;
    /// `stale` still bounds [`Kept::peek`] and says which answers go first when the kept answers are full.
    pub fn however_old(self) -> Self {
        Kept {
            any_age: true,
            ..self
        }
    }

    /// The answer for `reader` (a key naming the reader exactly, and whatever else changes the answer) in scope
    /// namespace `ns` at `at`: kept, or worked out by `work`. `lag`: a lagging answer may be served while the next
    /// is worked out (a read of main as it is now; never a page pinned to a state).
    pub async fn get<F, Fut>(
        &'static self,
        ns: &str,
        reader: &str,
        at: At,
        lag: bool,
        work: F,
    ) -> Result<Arc<T>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let key = format!("{ns}\n{reader}");
        let generation = self.generation_of(ns);
        let ahead = is_ahead();
        // Why the answer is worked out on this read, when it is: a step of the read ([`crate::phases`]).
        let why = {
            let mut kept = self.entries.lock().unwrap();
            match kept.get_mut(&key) {
                None => "kept answer not served: none kept",
                Some(e) if e.generation != generation => {
                    "kept answer not served: changed here since"
                }
                Some(e) => {
                    let age = e.made.elapsed();
                    if e.whole && e.at.current(&at, age) {
                        // A loop's look is no read served.
                        match ahead {
                            true => e.renewed = Some(Instant::now()),
                            false => crate::metrics::KEPT_ANSWERS_SERVED.inc(),
                        }
                        return Ok(e.answer.clone());
                    }
                    let lost = match e.at == at {
                        true => None,
                        false if !lag => Some("kept answer not served: a pinned state moved"),
                        false => e.at.lost(&at),
                    };
                    match lost {
                        Some(why) => why,
                        None if ahead => "kept answer worked out again ahead",
                        None if !self.any_age && age >= self.stale => {
                            "kept answer not served: too old"
                        }
                        None => {
                            // Not this state's answer as it is now: shown while the next is worked out.
                            not_sharable();
                            if !(e.whole && e.at.same_memory(&at)) {
                                from_an_earlier_state();
                            }
                            // Worked out ahead lately: the loop works the next out before it is too old.
                            let renewed = e.renewed.is_some_and(|t| t.elapsed() < AHEAD_FRESH);
                            // A Studio page's answer, kept however old: while memory is short, served without working
                            // the next out ([`crate::running::shed`]); a read after it is over does.
                            if e.refreshing.strong_count() == 0
                                && !renewed
                                && !(self.any_age && crate::running::shed("kept_refresh"))
                            {
                                let mark = Arc::new(());
                                e.refreshing = Arc::downgrade(&mark);
                                // Boxed at once, as in [`Kept::worked_out`].
                                let (job, ns) = (Box::pin(past_endings(work())), ns.to_string());
                                let queued = Instant::now();
                                // Behind the reads people wait on, [`REFRESHES_AT_ONCE`] at a time.
                                tokio::spawn(crate::loads::later(crate::loads::by(
                                    "kept_refresh",
                                    async move {
                                        // Held from before the task first runs, its wait for a turn included.
                                        let _mark = mark;
                                        let _turn = REFRESH_TURNS.acquire().await;
                                        crate::priority::pause_for_reads().await;
                                        // Worked out meanwhile (by a read that couldn't be answered the older one): not
                                        // again.
                                        if let Some(e) = self.entries.lock().unwrap().get(&key)
                                            && (e.made > queued || e.whole && e.at == at)
                                        {
                                            return;
                                        }
                                        let (got, whole) =
                                            of_its_state(timed_work(&ns, "refresh", job)).await;
                                        match got {
                                            Ok(answer) => {
                                                self.keep(
                                                    &ns,
                                                    key,
                                                    at,
                                                    generation,
                                                    Arc::new(answer),
                                                    whole,
                                                    false,
                                                );
                                            }
                                            Err(err) => {
                                                eprintln!(
                                                    "kept answer in {ns} not refreshed: {err:#}"
                                                );
                                            }
                                        }
                                    },
                                )));
                            }
                            crate::metrics::KEPT_ANSWERS_SERVED.inc();
                            return Ok(e.answer.clone());
                        }
                    }
                }
            }
        };
        crate::phases::mark(why);
        self.worked_out(ns, key, at, generation, lag && !ahead, (ahead, false), work)
            .await
    }

    /// The answer for `key` at `at` under `generation`, from the work already under way for it (at `at`, or with `lag`
    /// at a state it may be answered at), else from `work`, started now and kept once done (marked worked out ahead
    /// with `ahead`, [`ahead`]; `renew`: for [`Kept::renew`]).
    #[allow(clippy::too_many_arguments)]
    async fn worked_out<F, Fut>(
        &'static self,
        ns: &str,
        key: String,
        at: At,
        generation: u64,
        lag: bool,
        (ahead, renew): (bool, bool),
        work: F,
    ) -> Result<Arc<T>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let mut work = Some(work);
        // A read that joined work another read started, stopped because no read waited for it any more (the
        // starter gone, and this read joined just as it stopped), works its answer out itself.
        loop {
            let (mut done, joined) = {
                let mut running = self.running.lock().unwrap();
                match running.get(&key) {
                    // Not work that crashed or was dropped: work that ends takes its entry out before it sends its
                    // outcome, so an entry still here whose sender is gone never gets one.
                    Some(r)
                        if r.done.has_changed().is_ok()
                            && r.generation == generation
                            && (r.at == at || lag && r.at.lost_nothing(&at)) =>
                    {
                        if r.at != at {
                            not_sharable();
                            if !r.at.same_memory(&at) {
                                from_an_earlier_state();
                            }
                        }
                        crate::phases::mark("kept answer being worked out: waited for it");
                        (r.done.clone(), true)
                    }
                    _ => {
                        let work = work
                            .take()
                            .expect("work is taken only by the read that starts it");
                        let (tx, rx) = watch::channel(None);
                        running.insert(
                            key.clone(),
                            Running {
                                at: at.clone(),
                                generation,
                                done: rx.clone(),
                            },
                        );
                        // Boxed at once: the work is large (Home's over half a megabyte), and each wrapper around it
                        // ([`ahead_if`], the spawned task) would hold another copy, built on the stack before the task
                        // moves it to the heap; unboxed, priming Home ahead overflowed a worker's stack.
                        let job = Box::pin(past_endings(work()));
                        // Tokio tasks don't inherit the caller. Keep the background load limit on Studio's
                        // page builds, including parts that start another kept answer. Leave live reads alone.
                        let job = if crate::loads::is_loop() {
                            futures::future::Either::Left(crate::loads::later(job))
                        } else {
                            futures::future::Either::Right(job)
                        };
                        let (job, ns) = (ahead_if(ahead, job), ns.to_string());
                        let why = if ahead { "ahead" } else { "read" };
                        let stop_unwatched = self.stop_unwatched && !ahead;
                        let (key, at) = (key.clone(), at.clone());
                        // Counted before it is spawned: a run that ends now finds it.
                        let under_way = UnderWay::begin();
                        tokio::spawn(async move {
                            let _under_way = under_way;
                            let shed = Arc::new(std::sync::atomic::AtomicBool::new(false));
                            let of_state = Arc::new(std::sync::atomic::AtomicBool::new(true));
                            let work = OF_ITS_STATE.scope(
                                of_state.clone(),
                                PART_SHED.scope(shed.clone(), timed_work(&ns, why, job)),
                            );
                            // Whether the entry under way is this work's own, not that of work begun since, which
                            // may be at the same state.
                            let listed = |running: &HashMap<String, Running<T>>| {
                                running
                                    .get(&key)
                                    .is_some_and(|r| r.done.same_channel(&tx.subscribe()))
                            };
                            let mut gone = false;
                            let mut got = match stop_unwatched {
                            false => work.await,
                            true => tokio::select! {
                                got = work => got,
                                () = unwatched(&tx, || listed(&self.running.lock().unwrap())) => {
                                    eprintln!("kept answer in {ns}: no read waits for it any more: stopped");
                                    gone = true;
                                    Err(anyhow!("every read that asked for it went away"))
                                }
                            },
                        }
                        .map(Arc::new);
                            let whole = of_state.load(std::sync::atomic::Ordering::Relaxed);
                            // Not kept when a part was left out for memory ([`part_shed`]).
                            if let Ok(answer) = &mut got
                                && !shed.load(std::sync::atomic::Ordering::Relaxed)
                            {
                                *answer = self.keep(
                                    &ns,
                                    key.clone(),
                                    at.clone(),
                                    generation,
                                    answer.clone(),
                                    // A loop that works an answer out whatever is kept ([`Kept::renew`]) works it out
                                    // again on its own clock.
                                    whole || renew,
                                    ahead,
                                );
                            }
                            let mut running = self.running.lock().unwrap();
                            if listed(&running) {
                                running.remove(&key);
                            }
                            drop(running);
                            let _ = tx.send(Some(got.map(|a| (a, whole)).map_err(|e| {
                                (format!("{e:#}"), e.is::<crate::running::Shed>(), gone)
                            })));
                        });
                        (rx, false)
                    }
                }
            };
            let got = done
                .wait_for(Option::is_some)
                .await
                .map_err(|_| anyhow!("a kept answer's work stopped before it was worked out"))?;
            return match got.as_ref() {
                Some(Ok((answer, whole))) => {
                    if !whole {
                        // Nor is what the caller works out from it.
                        from_an_earlier_state();
                    }
                    Ok(answer.clone())
                }
                Some(Err((_, _, true))) if joined => continue,
                Some(Err((_, true, _))) => Err(crate::running::Shed.into()),
                Some(Err((e, false, _))) => Err(anyhow!("{e}")),
                None => unreachable!("waited for an outcome"),
            };
        }
    }

    /// How many answers are kept and roughly the bytes they hold, each answer sized by `bytes`, for the memory log.
    pub fn held(&self, bytes: impl Fn(&T) -> usize) -> (usize, usize) {
        held_in(&self.entries, bytes)
    }

    /// These answers, named `name` in the server's memory log ([`memory_report`]), each sized by `bytes`.
    pub fn sized(self, name: &'static str, bytes: fn(&T) -> usize) -> Self {
        let entries = Arc::downgrade(&self.entries);
        SIZED.lock().unwrap().push((
            name,
            Arc::new(move || entries.upgrade().map_or((0, 0), |e| held_in(&e, bytes))),
        ));
        self
    }

    /// The answer [`Kept::get`] with `lag` would answer at once for `reader` at `at`, if one is kept: nothing is
    /// worked out or started here. With it, whether it was worked out at `at` itself (not only at a state it may be
    /// answered at while the next is worked out) and how old it is.
    pub fn peek(&self, ns: &str, reader: &str, at: &At) -> Option<(Arc<T>, bool, Duration)> {
        self.peek_within(ns, reader, at, self.stale)
    }

    /// [`Kept::peek`], for an answer that may be up to `age` old while the memory moved on (a summary whose numbers
    /// may lag): never past a loss, as any kept answer.
    pub fn peek_within(
        &self,
        ns: &str,
        reader: &str,
        at: &At,
        age: Duration,
    ) -> Option<(Arc<T>, bool, Duration)> {
        let key = format!("{ns}\n{reader}");
        let kept = self.entries.lock().unwrap();
        let e = kept
            .get(&key)
            .filter(|e| e.generation == self.generation_of(ns))?;
        let made = e.made.elapsed();
        let exact = e.whole && e.at.current(at, made);
        let found = exact || e.at.lost_nothing(at) && made < age;
        if found && !exact {
            not_sharable();
            if !(e.whole && e.at.same_memory(at)) {
                from_an_earlier_state();
            }
        }
        found.then(|| (e.answer.clone(), exact, made))
    }

    /// Whether [`Kept::peek_within`] with `age` could find an answer for `reader` in scope namespace `ns`, told from
    /// what is held here alone, before any state is read: one kept under the scope's [`generation`], at its loss count
    /// as it is now, younger than `age`. Why not, otherwise, as a read's step names it. Passing it is no answer:
    /// [`Kept::peek_within`] still checks the state it was worked out at against main's as it is now.
    pub fn may_peek(&self, ns: &str, reader: &str, age: Duration) -> Result<(), &'static str> {
        let key = format!("{ns}\n{reader}");
        let kept = self.entries.lock().unwrap();
        let Some(e) = kept.get(&key) else {
            return Err("none kept");
        };
        if e.generation != self.generation_of(ns) {
            return Err("changed here since");
        }
        if e.at.mark.losses != crate::losses(ns) {
            return Err("a loss counted");
        }
        if e.made.elapsed() >= age {
            return Err("too old");
        }
        Ok(())
    }

    /// Keeps `answer` for `reader`, worked out at `at` (its mark read before the state it read was pinned) under the
    /// scope's [`generation`] read before it was worked out: as an answer [`Kept::get`] worked out is kept (not when
    /// the scope changed here or lost something since).
    pub fn put(&self, ns: &str, reader: &str, at: At, generation: u64, answer: T) {
        self.keep(
            ns,
            format!("{ns}\n{reader}"),
            at,
            generation,
            Arc::new(answer),
            true,
            false,
        );
    }

    /// The answer for `reader` at `at` worked out again by `work`, whatever is kept (one already being worked out at
    /// `at` is waited for instead), and kept as [`Kept::get`] keeps one: for a loop that works answers out ahead of
    /// the reads that want them.
    pub async fn renew<F, Fut>(
        &'static self,
        ns: &str,
        reader: &str,
        at: At,
        work: F,
    ) -> Result<Arc<T>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let key = format!("{ns}\n{reader}");
        let generation = self.generation_of(ns);
        self.worked_out(ns, key, at, generation, false, (false, true), work)
            .await
    }

    /// Keeps `answer`, worked out at `at` under `generation` (`whole`: all of it at `at`, [`Entry::whole`]; `ahead`: by a loop ahead of the reads, [`ahead`]): unless
    /// the scope changed here since (the answer may not hold the change), or lost something since `at` was marked (it
    /// would never be answered again).
    /// A read checks that of the answer it finds too ([`At::lost`]), so none is given for want of the check here. Its
    /// case: a read after the loss starts its own work beside the one begun before, which ends last; kept, it would
    /// take the place of the answer that may be given, and the next read would wait for another.
    ///
    /// The answer for whoever waited for it: `answer`, or the newer one that stays ([`Kept::newest_stays`]).
    #[allow(clippy::too_many_arguments)]
    fn keep(
        &self,
        ns: &str,
        key: String,
        at: At,
        generation: u64,
        answer: Arc<T>,
        whole: bool,
        ahead: bool,
    ) -> Arc<T> {
        if self.generation_of(ns) != generation
            || crate::losses(ns) != at.mark.losses
            || !(self.keepable)(&answer)
        {
            return answer;
        }
        let mut kept = self.entries.lock().unwrap();
        if self.newest_stays
            && let Some(e) = kept.get(&key)
            && e.at.vis > at.vis
            && e.generation == generation
            && e.at.lost_nothing_here(ns)
        {
            return e.answer.clone();
        }
        if kept.len() >= self.max && !kept.contains_key(&key) {
            kept.retain(|_, e| e.made.elapsed() < self.stale);
            if kept.len() >= self.max
                && let Some(oldest) = kept
                    .iter()
                    .min_by_key(|(_, e)| e.made)
                    .map(|(k, _)| k.clone())
            {
                kept.remove(&oldest);
            }
        }
        kept.insert(
            key,
            Entry {
                at,
                made: Instant::now(),
                generation,
                answer: answer.clone(),
                whole,
                refreshing: Weak::new(),
                renewed: ahead.then(Instant::now),
            },
        );
        answer
    }
}

/// How many answers `entries` holds and roughly their bytes, each sized by `bytes`: the answers are taken out under the
/// lock and sized without it, so a read waits on no walk of them.
fn held_in<T>(
    entries: &Mutex<HashMap<String, Entry<T>>>,
    bytes: impl Fn(&T) -> usize,
) -> (usize, usize) {
    let kept: Vec<(usize, Arc<T>)> = entries
        .lock()
        .unwrap()
        .iter()
        .map(|(key, e)| (key.capacity(), e.answer.clone()))
        .collect();
    let each = |(key, answer): &(usize, Arc<T>)| {
        key + std::mem::size_of::<Entry<T>>() + 16 + std::mem::size_of::<T>() + bytes(answer)
    };
    (kept.len(), kept.iter().map(each).sum())
}

/// What sizes each kind of kept answer named for the memory log ([`Kept::sized`]): its name, and its answers' count
/// and bytes.
type Sizer = Arc<dyn Fn() -> (usize, usize) + Send + Sync>;

/// Every kind of kept answer named for the memory log, as each was first used ([`Kept::sized`]).
static SIZED: Mutex<Vec<(&'static str, Sizer)>> = Mutex::new(Vec::new());

/// The kept answers [`Kept::sized`] named, for the server's memory log: each kind's count and bytes, largest first.
pub fn memory_report() -> String {
    let sizers: Vec<(&'static str, Sizer)> = SIZED.lock().unwrap().clone();
    let mut held: Vec<(&'static str, usize, usize)> = sizers
        .iter()
        .map(|(name, size)| {
            let (n, bytes) = size();
            crate::metrics::sized_part(name, bytes);
            (*name, n, bytes)
        })
        .collect();
    held.sort_by_key(|(_, _, bytes)| std::cmp::Reverse(*bytes));
    let (n, bytes) = held
        .iter()
        .fold((0, 0), |(n, b), (_, kn, kb)| (n + kn, b + kb));
    let each: Vec<String> = held
        .iter()
        .filter(|(_, n, _)| *n > 0)
        .map(|(name, n, bytes)| format!("{name} {n} ({} MB)", bytes >> 20))
        .collect();
    format!("kept answers {n} ({} MB): {}", bytes >> 20, each.join(", "))
}

/// Roughly the heap bytes `v` holds (not the `Value` itself, which its holder holds): its strings, its arrays' slots and
/// its objects' tree nodes, each as the allocator rounds it.
pub fn value_bytes(v: &serde_json::Value) -> usize {
    use serde_json::Value;
    let heap = |n: usize| if n == 0 { 0 } else { n.div_ceil(16) * 16 };
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(s) => heap(s.capacity()),
        Value::Array(a) => {
            heap(a.capacity() * std::mem::size_of::<Value>())
                + a.iter().map(value_bytes).sum::<usize>()
        }
        Value::Object(m) => {
            // A B-tree of up to 11 entries a node (640 bytes a leaf, 768 a branch), about 6 a node when filled in
            // order, as a map made from another's entries is.
            let n = m.len();
            let nodes = match n {
                0 => 0,
                1..=11 => 640,
                _ => n.div_ceil(6) * 640 + n.div_ceil(36) * 768,
            };
            nodes
                + m.iter()
                    .map(|(k, v)| heap(k.capacity()) + value_bytes(v))
                    .sum::<usize>()
        }
    }
}

/// [`value_bytes`] of what an answer holds, if it holds one.
pub fn option_value_bytes(v: &Option<serde_json::Value>) -> usize {
    v.as_ref().map_or(0, value_bytes)
}

/// [`value_bytes`] of a list's values, and its slots.
pub fn values_bytes(v: &Vec<serde_json::Value>) -> usize {
    v.capacity() * std::mem::size_of::<serde_json::Value>()
        + v.iter().map(value_bytes).sum::<usize>()
}

/// Roughly the heap bytes a typed answer's part holds, as the length of its JSON (written to no buffer): near enough
/// for the strings that make up most of it.
pub fn serialized_bytes<T: serde::Serialize + ?Sized>(v: &T) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0 += b.len();
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut n = Count(0);
    let _ = serde_json::to_writer(&mut n, v);
    n.0
}

/// A reader as a key: who they are, every group they read as and the team lenses they read under
/// ([`crate::Principal::lenses`]), so two readers share an answer only when they read exactly the same.
pub fn reader_key(who: &crate::Principal) -> String {
    let mut tokens = who.tokens().to_vec();
    tokens.sort();
    format!(
        "{}\n{}\n{}",
        who.user(),
        tokens.join(","),
        who.lenses().join(",")
    )
}
