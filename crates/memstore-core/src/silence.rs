//! Background work that stops getting on is given up, so one org's search index update that waits for something that
//! never comes doesn't keep every other org's waiting behind it.
//!
//! What counts is the time without a sign of life, not the time the work takes: a large org's first index takes far
//! longer than any limit here. Every step it names ([`crate::running::Running::step`]), index write it starts,
//! embedding request it sends or gets answered, table file it reads and object it deletes is a sign ([`moved`]), and
//! so is every request of the search indexes' files ([`crate::search::index_requests`]), which one long build or
//! merge goes on making.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use prometheus::{IntCounterVec, IntGaugeVec, Opts};

/// Without any sign of life for this long, the work is given up. The longest an update is silent by design is one
/// embedding request (two minutes) or a vector index's training, which reads its rows and then only computes: one
/// step of it ([`crate::search`] builds over 250,000 rows at once) takes about five minutes in all on a large index.
const SILENT_SECS: u64 = 1_800;
/// Without a step of its own for this long, the work is given up though index files are being read: on a server that
/// also answers searches those reads may be the searches'.
const NO_STEP_SECS: u64 = 3 * 3_600;

/// How long the work under way has shown no sign of life, by what it is; 0 while none runs.
pub static SILENT: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    let g = IntGaugeVec::new(
        Opts::new(
            "memstore_index_update_silent_seconds",
            "Seconds the search index work under way has shown no sign of life, by part of the round (0: none runs)",
        ),
        &["part"],
    )
    .unwrap();
    PARTS.iter().for_each(|p| g.with_label_values(&[p]).set(0));
    g
});

/// Work given up, by what it was.
pub static GIVEN_UP: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let c = IntCounterVec::new(
        Opts::new(
            "memstore_index_updates_given_up_total",
            "Search index work given up after showing no sign of life for too long, by part of the round",
        ),
        &["part"],
    )
    .unwrap();
    PARTS.iter().for_each(|p| {
        c.with_label_values(&[p]);
    });
    c
});

/// The parts of an index round that are watched: the orgs to go over, an org's update, the deletes that stopped
/// partway, and what the round clears up at its end.
const PARTS: [&str; 4] = ["orgs", "update", "deletes", "end"];

/// The last sign of life and the last step named, and whether the work is being given up.
struct Seen(Mutex<(Instant, String)>, AtomicBool);

tokio::task_local! {
    static SEEN: Arc<Seen>;
}

/// The watched work this task does (if any) got on.
pub fn moved() {
    crate::loops::moved();
    let _ = SEEN.try_with(|s| s.0.lock().unwrap().0 = Instant::now());
}

/// [`moved`], to the step `what`.
pub fn step(what: &str) {
    crate::loops::step(what);
    let _ = SEEN.try_with(|s| *s.0.lock().unwrap() = (Instant::now(), what.to_string()));
}

/// Whether the work this task does is being dropped for its silence: a turn it holds is then kept from everyone for
/// as long as what was already sent to storage may still land ([`crate::writer::Turn`]).
pub(crate) fn giving_up() -> bool {
    SEEN.try_with(|s| s.1.load(Ordering::Relaxed))
        .unwrap_or(false)
}

/// Work given up ([`watched`]).
#[derive(Debug)]
pub struct GivenUp {
    silent: Duration,
    at: String,
}

impl std::fmt::Display for GivenUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "given up: no sign of life for {} s",
            self.silent.as_secs()
        )?;
        match self.at.as_str() {
            "" => Ok(()),
            at => write!(f, ", at \"{at}\""),
        }
    }
}

impl std::error::Error for GivenUp {}

/// The gauge of a part goes back to 0 however its work ends.
struct Shown(&'static str);

impl Drop for Shown {
    fn drop(&mut self) {
        SILENT.with_label_values(&[self.0]).set(0);
    }
}

/// `work`, the part `part` ([`PARTS`]) of an index round, dropped once it has shown no sign of life for
/// [`SILENT_SECS`]. Dropping it lets go of the locks and permits it holds itself; what the process shares may still be
/// held by something else, so whoever gives up goes on with fresh ones ([`crate::search::start_anew`]).
pub async fn watched<T>(part: &'static str, work: impl Future<Output = T>) -> Result<T, GivenUp> {
    let silent_for = Duration::from_secs(crate::settings::fixed("index_silent_secs", SILENT_SECS));
    let no_step_for = Duration::from_secs(NO_STEP_SECS).max(silent_for);
    let look = (silent_for / 10).clamp(Duration::from_millis(100), Duration::from_secs(10));
    let seen = Arc::new(Seen(
        Mutex::new((Instant::now(), String::new())),
        AtomicBool::new(false),
    ));
    let _shown = Shown(part);
    let mut work = Box::pin(SEEN.scope(seen.clone(), work));
    let mut requests = crate::search::index_requests();
    let (mut requested, mut looked) = (Instant::now(), Instant::now());
    loop {
        tokio::select! {
            biased;
            done = &mut work => return Ok(done),
            () = tokio::time::sleep(look) => {}
        }
        // The task itself computed until now (this look comes late), or index files were read or written.
        let now = crate::search::index_requests();
        if now != requests || looked.elapsed() > look * 2 {
            (requests, requested) = (now, Instant::now());
        }
        looked = Instant::now();
        // Watched here, by what this work alone shows: the loop it is part of isn't stuck meanwhile.
        crate::loops::moved();
        let (moved, at) = seen.0.lock().unwrap().clone();
        let silent = moved.max(requested).elapsed();
        SILENT
            .with_label_values(&[part])
            .set(silent.as_secs() as i64);
        let silent = match moved.elapsed() {
            no_step if no_step >= no_step_for => no_step,
            _ if silent >= silent_for => silent,
            _ => continue,
        };
        GIVEN_UP.with_label_values(&[part]).inc();
        seen.1.store(true, Ordering::Relaxed);
        drop(work);
        return Err(GivenUp { silent, at });
    }
}
