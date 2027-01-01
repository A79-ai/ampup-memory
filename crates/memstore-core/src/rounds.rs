//! Background work goes on after one item's failure, a panic included. [`tried`] and [`caught`] make a panic in the
//! work on one item (a scope, an episode, a session) that item's failed round: logged as an error, counted
//! ([`PANICS`]), and handed back as an error for the loop to treat as any other. [`restarted`] starts a whole loop
//! again.
//!
//! What is logged names the job and the item, never the panic's message, which can quote what was being read.
//!
//! A std mutex locked while the panic unwinds is poisoned, and every later `lock().unwrap()` panics: work that reads
//! content doesn't run under one a loop shares (`parking_lot`'s has no such state).

use std::fmt::Display;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures::FutureExt;
use prometheus::{IntCounterVec, Opts};

/// Panics in background work caught and counted as a failed round, by job. Served as
/// `memstore_background_panics_total`.
pub static PANICS: std::sync::LazyLock<IntCounterVec> = std::sync::LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "memstore_background_panics_total",
            "Panics in background work, each counted as a failed round",
        ),
        &["job"],
    )
    .unwrap()
});

/// The error a panic becomes: fixed words, as the panic's message can quote content.
#[derive(Debug)]
pub struct Panicked;

impl Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the work panicked")
    }
}

impl std::error::Error for Panicked {}

/// How long after a panic a loop starts again ([`restarted`]): well within what waits on one (the writer lease).
const AGAIN: Duration = Duration::from_secs(5);

/// `work`, `job`'s for `of` (a scope, an episode's id, a step), its panic an error. A round of the loop runs meanwhile
/// ([`crate::loops`]).
pub fn caught<T>(
    job: &'static str,
    of: impl Display,
    work: impl Future<Output = T>,
) -> impl Future<Output = Result<T, Panicked>> {
    // Boxed now: a piece in a piece otherwise takes twice the stack of the one in it, at each level.
    let work = Box::pin(work);
    async move {
        let _piece = crate::loops::piece(&of);
        whole(job, of, work).await
    }
}

/// [`caught`], for a whole loop: with its sleeps between two rounds.
pub async fn whole<T>(
    job: &'static str,
    of: impl Display,
    work: impl Future<Output = T>,
) -> Result<T, Panicked> {
    // Boxed, as each wrapper of a large future doubles it ([`crate::log_org::spawn`]).
    AssertUnwindSafe(Box::pin(work))
        .catch_unwind()
        .await
        .map_err(|_| {
            PANICS.with_label_values(&[job]).inc();
            eprintln!("ERROR background {job}: {of}: the work panicked");
            Panicked
        })
}

/// [`caught`], for work that can fail: a panic is one more way.
pub async fn tried<T>(
    job: &'static str,
    of: impl Display,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    caught(job, of, work).await?
}

/// Runs `job`'s loop, and starts it again after a panic; it ends when the loop returns.
pub async fn restarted<F: Future<Output = ()>>(job: &'static str, mut start: impl FnMut() -> F) {
    while whole(job, "its loop, started again", start())
        .await
        .is_err()
    {
        tokio::time::sleep(AGAIN).await;
    }
}
