//! Bounded queue for advice routing. A slot covers the whole call, including
//! its verdict, so overload cannot leave a verdict without its record.
use super::{FOLLOW, SINK, Said, key, said_marked, still_marked};
use crate::Scope;
use prometheus::{IntCounterVec, Opts};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use tokio::sync::{RwLock, Semaphore, oneshot};

const CAPACITY: u32 = 64;
const MAX_BYTES: usize = 512 * 1024;
static SLOTS: Semaphore = Semaphore::const_new(CAPACITY as usize);
static WRITERS: Semaphore = Semaphore::const_new(4);

pub(crate) static WRITES: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "memstore_training_log_queue_total",
            "Advice routing log writes by outcome",
        ),
        &["outcome"],
    )
    .expect("training log counter")
});

fn count(outcome: &str) {
    WRITES.with_label_values(&[outcome]).inc();
}

// Each live scope has a gate. A purge retires it and waits for active writes
// only. Queued jobs and model calls still in progress keep the retired gate.
type Gate = RwLock<bool>;
static GATES: LazyLock<Mutex<HashMap<Scope, Weak<Gate>>>> = LazyLock::new(Default::default);

pub(super) async fn retire(matches: impl Fn(&Scope) -> bool) {
    let gates: Vec<_> = {
        let mut gates = GATES.lock().unwrap();
        let mut retiring = Vec::new();
        gates.retain(|scope, gate| {
            if matches(scope) {
                retiring.extend(gate.upgrade());
                false
            } else {
                gate.strong_count() > 0
            }
        });
        retiring
    };
    for gate in gates {
        *gate.write().await = false;
    }
}

pub(super) struct Ticket {
    scope: Scope,
    since: i64,
    gate: Arc<Gate>,
    verdicts: Mutex<Vec<oneshot::Sender<(i64, serde_json::Value)>>>,
}

fn generation(scope: &Scope) -> Option<i64> {
    let dir = FOLLOW.read().unwrap();
    let dir = dir.as_ref()?;
    let org = scope.org_name()?;
    if !dir.trains(scope) || dir.purging.contains(org) {
        return None;
    }
    dir.orgs.get(org)?.since_in(scope)
}

pub(super) fn ticket(role: &str, scope: &Scope) -> Option<Ticket> {
    if !matches!(role, "advice_decide" | "advice_route" | "advice_moment")
        || !super::enabled()
        || FOLLOW.read().unwrap().is_none()
    {
        return None;
    }
    Some(Ticket::new(scope))
}

impl Ticket {
    fn new(scope: &Scope) -> Self {
        let mut gates = GATES.lock().unwrap();
        let gate = gates.get(scope).and_then(Weak::upgrade).unwrap_or_else(|| {
            gates.retain(|_, gate| gate.strong_count() > 0);
            let gate = Arc::new(Gate::new(true));
            gates.insert(scope.clone(), Arc::downgrade(&gate));
            gate
        });
        Self {
            scope: scope.clone(),
            since: generation(scope).unwrap_or(i64::MAX),
            gate,
            verdicts: Mutex::default(),
        }
    }

    pub(super) fn verdict(&self, ms: i64, verdict: &serde_json::Value) {
        for tx in self.verdicts.lock().unwrap().drain(..) {
            let _ = tx.send((ms, verdict.clone()));
        }
    }

    pub(super) fn submit(
        &self,
        org: &str,
        role: &'static str,
        id: String,
        marker: (String, Vec<u8>),
        record: Vec<u8>,
        said: Option<Said>,
    ) {
        if record.len() + marker.1.len() > MAX_BYTES {
            count("oversize");
            return;
        }
        // Never wait on storage or capacity in a request. At most CAPACITY
        // tasks exist, and Tokio's FIFO semaphore orders those ready to write.
        let Ok(slot) = SLOTS.try_acquire() else {
            count("full");
            return;
        };
        let (tx, rx) = oneshot::channel();
        self.verdicts.lock().unwrap().push(tx);
        let (gate, scope, since, org) = (
            self.gate.clone(),
            self.scope.clone(),
            self.since,
            org.to_owned(),
        );
        tokio::spawn(async move {
            let _slot = slot;
            // A cancelled caller drops its sender. Its completed call can
            // still be recorded, just without a verdict.
            let verdict = rx.await.ok();
            let _writer = WRITERS.acquire().await.expect("writers never closed");
            let live = gate.read().await;
            if !*live || generation(&scope) != Some(since) {
                count("retired");
                return;
            }
            let sink = SINK.as_ref().expect("submitted to an enabled training log");
            #[cfg(debug_assertions)]
            super::held("queued").await;
            let mut marked = vec![];
            if let Some(said) = &said {
                match said_marked(sink, said, &org, role, &id).await {
                    Ok(Some(at)) => marked.push(at),
                    Ok(None) => return count("forgotten"),
                    Err(_) => return count("failed"),
                }
            }
            #[cfg(debug_assertions)]
            super::held("queued_record").await;
            if !sink.put(&marker.0, marker.1).await
                || !sink.put(&key(&org, role, &id, "record.json"), record).await
            {
                count("failed");
                return;
            }
            if let Some((ms, verdict)) = verdict {
                let row = super::outcome(&id, role, &verdict);
                if !sink
                    .put(&key(&org, role, &id, &format!("verdict.{ms}.json")), row)
                    .await
                {
                    count("failed");
                    return;
                }
            }
            #[cfg(debug_assertions)]
            super::held("queued_written").await;
            // A forget since took the marker, and the record goes too.
            count(match still_marked(sink, &marked, &org, role, &id).await {
                true => "written",
                false => "forgotten",
            });
        });
    }
}

/// Wait for the bounded set of accepted jobs during graceful shutdown.
pub(crate) async fn drain() {
    let all = SLOTS.acquire_many(CAPACITY);
    if tokio::time::timeout(std::time::Duration::from_secs(5), all)
        .await
        .is_err()
    {
        eprintln!("training log: shutdown drain exceeded 5s, unfinished records may be lost");
    }
}
