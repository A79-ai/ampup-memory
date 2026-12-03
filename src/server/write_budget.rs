//! Writes admitted by bytes. A route that takes memory in (`/ingest`'s records, `/remember`, `/learn`,
//! `/transcripts`, `/sessions/end`) is charged its body's size against one budget for the process before the body
//! is read, and holds that charge until it is answered: its body, what it is parsed into and the episodes made from
//! it all wait for the commit together, so a burst of large writes (a backfill, a flood of session ends) is held to
//! what the budget allows, not to how many requests the callers' in-flight caps let through at once.
//!
//! A write that finds no room waits a moment for some, then is answered 429 with `Retry-After`, unread.
//!
//! The budget is `AMPUP_MEMORY_WRITE_BUDGET_BYTES` (0: none), by default 5% of the memory this process may use
//! ([`crate::metrics::memory_limit`]), at least 256 MiB; 1 GiB where no limit is known.

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Semaphore, SemaphorePermit};

/// Charged in units of this many bytes: the semaphore counts at most `u32::MAX` permits at once.
const UNIT: usize = 64 << 10;
/// How long a write waits for room before it is refused.
const WAIT: Duration = Duration::from_secs(2);
/// What a refused write is asked to wait before it is sent again, in seconds.
const RETRY_AFTER_SECS: u64 = 2;
const FLOOR: usize = 256 << 20;
/// Where no memory limit is known (a laptop's `serve --local`).
const NO_LIMIT: usize = 1 << 30;

struct Budget {
    room: Semaphore,
    units: u32,
}

static BUDGET: LazyLock<Option<Budget>> = LazyLock::new(|| {
    let bytes = match std::env::var("AMPUP_MEMORY_WRITE_BUDGET_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        Some(0) => return None,
        Some(n) => n,
        None => match crate::metrics::memory_limit() {
            Some(limit) => ((limit as f64 * 0.05) as usize).max(FLOOR),
            None => NO_LIMIT,
        },
    };
    let units = bytes.div_ceil(UNIT).clamp(1, u32::MAX as usize) as u32;
    Some(Budget {
        room: Semaphore::new(units as usize),
        units,
    })
});

/// A write's charge, given back when it is dropped (once the request is answered, or its caller goes away).
pub(crate) struct Admitted(#[allow(dead_code)] Option<SemaphorePermit<'static>>);

/// Room for a write of `bytes` (a write larger than the whole budget is charged all of it), waited for up to
/// [`WAIT`]; none when there is still none then.
pub(crate) async fn admit(route: &str, bytes: usize) -> Option<Admitted> {
    let Some(b) = BUDGET.as_ref() else {
        return Some(Admitted(None));
    };
    let units = bytes.div_ceil(UNIT).clamp(1, b.units as usize) as u32;
    if let Ok(p) = b.room.try_acquire_many(units) {
        return Some(Admitted(Some(p)));
    }
    if let Ok(Ok(p)) = tokio::time::timeout(WAIT, b.room.acquire_many(units)).await {
        return Some(Admitted(Some(p)));
    }
    say_full(route, bytes, b);
    None
}

/// Said at most every 10 s: how much is held and what was turned away since.
fn say_full(route: &str, bytes: usize, b: &Budget) {
    static SAID: Mutex<Option<(Instant, u64)>> = Mutex::new(None);
    let mut said = SAID.lock().unwrap();
    let (at, refused) = said.get_or_insert((Instant::now() - Duration::from_secs(60), 0));
    *refused += 1;
    if at.elapsed() < Duration::from_secs(10) {
        return;
    }
    let held = (b.units as usize - b.room.available_permits()) * UNIT;
    eprintln!(
        "write budget full: {} of {} MiB of write bodies under way; {route} of {} KiB refused (429), {} refused since \
         last said",
        held >> 20,
        (b.units as usize * UNIT) >> 20,
        bytes >> 10,
        refused
    );
    *at = Instant::now();
    *refused = 0;
}

/// The write bodies under way (charged against the budget) for the memory log, sized there
/// ([`crate::metrics::sized_part`]).
pub(crate) fn memory_report() -> String {
    let Some(b) = BUDGET.as_ref() else {
        return "write bodies under way: no budget".to_string();
    };
    let held = (b.units as usize - b.room.available_permits()) * UNIT;
    crate::metrics::sized_part("write bodies under way", held);
    format!(
        "write bodies under way {} of {} MB",
        held >> 20,
        (b.units as usize * UNIT) >> 20
    )
}

/// The answer to a write [`admit`] found no room for: the shape of the server's other busy answers.
pub(crate) fn full() -> hyper::Response<http_body_util::Full<hyper::body::Bytes>> {
    let body = serde_json::json!({
        "error": "this server is taking in as much as it can hold at once, retry",
        "retry_after_secs": RETRY_AFTER_SECS,
    });
    hyper::Response::builder()
        .status(hyper::StatusCode::TOO_MANY_REQUESTS)
        .header("content-type", "application/json")
        .header(hyper::header::RETRY_AFTER, RETRY_AFTER_SECS.to_string())
        .body(http_body_util::Full::new(hyper::body::Bytes::from(
            body.to_string(),
        )))
        .unwrap()
}
