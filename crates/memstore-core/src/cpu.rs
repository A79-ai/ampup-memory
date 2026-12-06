//! CPU-bound steps of a request (a scan of facts no index holds yet, a rewrite's checksums) run off the async workers,
//! a few at once.
//!
//! On a worker, a step that computes for seconds between awaits holds that worker, and on a container with a CPU limit
//! a few of them take the whole quota: the scan of an org's 615k unindexed facts took 31-65 s, and with 3-4 at once
//! every other request on the pod (a hook, a list of briefs) waited 1-3 s to be polled again. Here each step runs on a
//! blocking thread, at most [`slots`] of them at once, leaving a core to the workers and the requests they answer.
//!
//! A step is short (a batch of rows), and a caller runs its steps one after another, awaiting each: a caller that goes
//! away (its request dropped on a disconnect or a timeout) stops at the next await, after the step under way at most.

use std::sync::{Arc, LazyLock};

use tokio::sync::Semaphore;

/// How many steps run at once: one fewer than the CPUs this process may use, at least one, and no more than the
/// searches it answers at once (`AMPUP_MEMORY_MAX_SEARCHES`, when it is a number).
pub fn slots() -> usize {
    static SLOTS: LazyLock<usize> = LazyLock::new(|| {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        let searches = std::env::var("AMPUP_MEMORY_MAX_SEARCHES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| *n > 0);
        cpus.saturating_sub(1)
            .min(searches.unwrap_or(usize::MAX))
            .max(1)
    });
    *SLOTS
}

static TURNS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(slots())));

/// Rows one step takes: a few milliseconds of work, so a caller that goes away stops soon, and the steps' overhead
/// (a hand-off to a blocking thread) stays small beside the work.
pub const STEP_ROWS: usize = 8_192;

/// Run `work` on a blocking thread once a slot is free, and give its result. The slot is held until `work` ends, even
/// when the caller is dropped meanwhile. A panic in `work` is the caller's panic.
pub async fn run<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    // Never closed.
    let turn = TURNS.clone().acquire_owned().await.ok();
    match tokio::task::spawn_blocking(move || {
        let _turn = turn;
        work()
    })
    .await
    {
        Ok(v) => v,
        Err(e) => match e.try_into_panic() {
            Ok(p) => std::panic::resume_unwind(p),
            // Only when the runtime shuts down.
            Err(e) => panic!("a CPU step was cancelled: {e}"),
        },
    }
}
