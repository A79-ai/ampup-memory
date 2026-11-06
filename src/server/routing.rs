//! Advice routed for an agent that won't wait on it. An agent calling `start_session` or `get_advice` itself (not
//! a hook, which waits in a copy no one waits on) gets its answer within [`wait`]: the advice step runs as a job of
//! its own, keyed by its session, and one still routing at the end of the wait goes on. The session's next advice
//! call (any question) hands its outcome on, so the routing's pick is never lost to a rephrased question.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::sessions::Served;

/// An advice step's outcome, once it ends: what it served, or why it failed.
type Outcome = Option<Result<Arc<Served>, String>>;

/// An advice step: when it started, and its outcome once it ends.
type Job = (Instant, tokio::sync::watch::Receiver<Outcome>);

/// Advice steps by (namespace, session id): those still routing, and those ended whose outcome no call has taken.
static JOBS: LazyLock<Mutex<HashMap<(String, String), Job>>> = LazyLock::new(Default::default);

/// How long an outcome no call takes is kept: an agent that never asks again leaves nothing behind.
const KEEP: Duration = Duration::from_secs(3_600);

/// How long an agent's advice call waits for its routing: `MEMSTORE_ADVICE_WAIT_MS` (default 1,000).
pub fn wait() -> Duration {
    let ms = std::env::var("MEMSTORE_ADVICE_WAIT_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(1_000);
    Duration::from_millis(ms)
}

/// Runs `job`, session `key`'s advice step, on its own: its outcome if it ends within [`wait`], else
/// [`Served::Pending`] while it goes on (the session's next call takes its outcome, [`take`]).
pub async fn within(
    key: (String, String),
    job: impl Future<Output = anyhow::Result<Served>> + Send + 'static,
) -> anyhow::Result<Arc<Served>> {
    let (tx, rx) = tokio::sync::watch::channel(None);
    {
        let mut jobs = JOBS.lock().unwrap();
        jobs.retain(|_, (at, _)| at.elapsed() < KEEP);
        jobs.insert(key.clone(), (Instant::now(), rx));
    }
    // Run on its own task as part of the lookup it was started in (`crate::advice_lookups`).
    let job = crate::advice_lookups::carry(job);
    tokio::spawn(async move {
        let outcome = job.await.map(Arc::new).map_err(|e| format!("{e:#}"));
        if let Err(e) = &outcome {
            eprintln!("advice: a session's advice step failed after its caller went on: {e}");
        }
        let _ = tx.send(Some(outcome));
    });
    take(&key).await.unwrap_or(Ok(Arc::new(Served::Pending)))
}

/// The outcome of session `key`'s advice step that no call has taken yet, waiting up to [`wait`] for one still
/// routing ([`Served::Pending`] if it goes on); none when the session has none.
pub async fn take(key: &(String, String)) -> Option<anyhow::Result<Arc<Served>>> {
    let mut rx = JOBS.lock().unwrap().get(key)?.1.clone();
    let ended = tokio::time::timeout(wait(), rx.wait_for(Option::is_some))
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|o| o.clone());
    Some(match ended {
        Some(outcome) => {
            JOBS.lock().unwrap().remove(key);
            outcome.map_err(anyhow::Error::msg)
        }
        None => Ok(Arc::new(Served::Pending)),
    })
}
