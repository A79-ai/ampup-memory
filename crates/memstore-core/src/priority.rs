//! Reads someone is waiting for go first: a server's background loops (keep-warm, dreaming, table maintenance)
//! step aside while an interactive read is under way, and their table loads take turns from a small pool.
//!
//! On a busy org the loops and the reads share one process's catalog quota, object-store connections and CPU.
//! Keep-warm alone ran 11–21 s a cycle on staging (Nov 2026), its passage and index reads beside a Studio page's
//! and a hook's `get_advice`, and those reads waited on the same resources.
//!
//! - An interactive read (a Studio page's request, `get_advice`, `search_memory`) holds an [`Interactive`] while it
//!   runs.
//! - A loop calls [`pause_for_reads`] between its steps: while an interactive read is under way it waits, at most
//!   1.5 s ([`MOST_WAIT`]) a pause, so a loop is delayed, never stopped (hooks on a busy
//!   org are almost never all done, and keep-warm that never ran would leave every read cold). A pause is taken
//!   only where the loop holds nothing a read could wait on (a table's load lock, a visibility build), so a read is
//!   never queued behind a paused loop.
//! - A loop's table load takes a permit from a pool of 4 ([`LOADS`]) for as long as it loads ([`crate::loads::turn`]),
//!   so a keep-warm touch or a refresh no one waits for never has more than that in flight beside the reads. A
//!   request's loads never take one.
//!
//! - A heavy background job (main's periodic full visibility build, a keep-warm touch, a round of reads made again
//!   ahead) takes a turn ([`heavy_turn`]): one at a time, each started once no group commit is under way, so their
//!   memory peaks follow one another instead of adding up.
//!
//! What a loop does is unchanged: only when.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, Semaphore, SemaphorePermit};

/// Interactive reads under way in this process.
static UNDER_WAY: AtomicUsize = AtomicUsize::new(0);

/// Woken when the last interactive read under way ends.
static QUIET: Notify = Notify::const_new();

/// An interactive read under way, while held: loops pause for it ([`pause_for_reads`]).
#[must_use]
pub struct Interactive(());

impl Interactive {
    pub fn begin() -> Interactive {
        UNDER_WAY.fetch_add(1, Ordering::AcqRel);
        Interactive(())
    }
}

impl Drop for Interactive {
    fn drop(&mut self) {
        if UNDER_WAY.fetch_sub(1, Ordering::AcqRel) == 1 {
            QUIET.notify_waiters();
        }
    }
}

/// How many interactive reads are under way now.
pub fn under_way() -> usize {
    UNDER_WAY.load(Ordering::Acquire)
}

/// The most a loop waits at one pause.
const MOST_WAIT: Duration = Duration::from_millis(1500);

/// Pauses since the last [`report`]: how many waited, and how long in all.
static PAUSED: Mutex<(u64, Duration)> = Mutex::new((0, Duration::ZERO));

/// A loop's pause between its steps: while an interactive read is under way, wait until none is, at most
/// [`MOST_WAIT`]. Returns at once when none is, or when the caller is not a background loop
/// ([`crate::loads::is_loop`]): a request, or a starting server's warm-up, never pauses here. Never called while
/// holding a lock or a shared build a read could be waiting on.
pub async fn pause_for_reads() {
    if under_way() == 0 || !crate::loads::is_loop() {
        return;
    }
    let started = Instant::now();
    let until = tokio::time::Instant::now() + MOST_WAIT;
    loop {
        let quiet = QUIET.notified();
        tokio::pin!(quiet);
        // Registered before the count is read, so an end between the two still wakes it.
        quiet.as_mut().enable();
        if under_way() == 0 {
            break;
        }
        if tokio::time::timeout_at(until, quiet).await.is_err() {
            break;
        }
    }
    let mut p = PAUSED.lock().unwrap();
    p.0 += 1;
    p.1 += started.elapsed();
}

/// Loops' table loads at once.
static LOADS: Semaphore = Semaphore::const_new(4);

/// A loop's turn at a table load from the pool, held while it loads: none for a request's (or a start's) load.
pub async fn load_permit() -> Option<SemaphorePermit<'static>> {
    if !crate::loads::is_loop() {
        return None;
    }
    // Never closed, so acquire can't fail.
    Some(LOADS.acquire().await.unwrap())
}

/// Group commits under way in this process: heavy background work starts once none is ([`heavy_turn`]).
static COMMITTING: AtomicUsize = AtomicUsize::new(0);

/// Woken when the last group commit under way ends.
static COMMITS_DONE: Notify = Notify::const_new();

/// A group commit under way, while held: heavy background work waits for it to land ([`heavy_turn`]).
#[must_use]
pub struct Committing(());

impl Committing {
    pub fn begin() -> Committing {
        COMMITTING.fetch_add(1, Ordering::AcqRel);
        Committing(())
    }
}

impl Drop for Committing {
    fn drop(&mut self) {
        if COMMITTING.fetch_sub(1, Ordering::AcqRel) == 1 {
            COMMITS_DONE.notify_waiters();
        }
    }
}

/// Heavy background jobs, one at once: main's periodic full visibility build, a keep-warm touch of a scope, a round of
/// reads made again ahead. Each takes 1 to 2 GB for a few seconds on a large org; on staging (Nov 2026) a full build, a
/// group commit and a round of reads ahead that ran together took a 12 GiB server from 9.7 to 11.2 GB.
static HEAVY: Semaphore = Semaphore::const_new(1);

/// The most a heavy job waits for group commits under way, once it has its turn: a commit lands in seconds, and a
/// stream of them delays the job, never stops it.
const MOST_COMMIT_WAIT: Duration = Duration::from_secs(10);

/// How often a wait for a heavy turn says it still waits.
const HEAVY_LOOK: Duration = Duration::from_secs(60);

/// Turns heavy jobs waited for since the last [`report`]: how many waited, and how long in all.
static HEAVY_WAITED: Mutex<(u64, Duration)> = Mutex::new((0, Duration::ZERO));

/// A heavy background job's turn ([`heavy_turn`]), held while it runs.
#[must_use]
pub struct HeavyTurn(#[allow(dead_code)] SemaphorePermit<'static>);

/// A heavy background job's turn: one such job at a time across the server ([`HEAVY`]), started once no group
/// commit is under way (at most [`MOST_COMMIT_WAIT`] after its turn came), so their memory peaks follow one another
/// instead of adding up. Only background work takes one, never a read someone waits on or a commit, and nothing
/// that holds a turn waits on anything a read holds: what each job does is unchanged, only when.
pub async fn heavy_turn() -> HeavyTurn {
    let started = Instant::now();
    // Never closed, so acquire can't fail.
    let mut turn = std::pin::pin!(HEAVY.acquire());
    let permit = loop {
        match tokio::time::timeout(HEAVY_LOOK, turn.as_mut()).await {
            Ok(permit) => break permit.unwrap(),
            // Another's job runs, for however long it takes: one that got stuck is seen as its own loop's
            // ([`crate::loops`]), not as this one's.
            Err(_) => crate::loops::moved(),
        }
    };
    let until = tokio::time::Instant::now() + MOST_COMMIT_WAIT;
    loop {
        let done = COMMITS_DONE.notified();
        tokio::pin!(done);
        // Registered before the count is read, so an end between the two still wakes it.
        done.as_mut().enable();
        if COMMITTING.load(Ordering::Acquire) == 0 {
            break;
        }
        if tokio::time::timeout_at(until, done).await.is_err() {
            break;
        }
    }
    let waited = started.elapsed();
    if waited >= Duration::from_millis(1) {
        let mut w = HEAVY_WAITED.lock().unwrap();
        w.0 += 1;
        w.1 += waited;
    }
    HeavyTurn(permit)
}

/// The pauses since the last report, as one line (none when there were none). Counting starts again.
pub fn report() -> Option<String> {
    let (n, total) = std::mem::take(&mut *PAUSED.lock().unwrap());
    let (h, waited) = std::mem::take(&mut *HEAVY_WAITED.lock().unwrap());
    let mut out = vec![];
    if n > 0 {
        out.push(format!(
            "background work paused {n} times for interactive reads, {} ms in all",
            total.as_millis()
        ));
    }
    if h > 0 {
        out.push(format!(
            "heavy background jobs waited {h} times for their turn, {} ms in all",
            waited.as_millis()
        ));
    }
    (!out.is_empty()).then(|| out.join("; "))
}
