//! Answers kept per reader and memory state, for the reads that go through every fact or record a reader may read
//! to show a page: the review lists (conflicts, proposals, the dream's decisions) and the lessons count.
//!
//! - At the same memory state ([`At`]), a reader's answer is the same: it is kept, and answered again at once.
//! - Once main moved on, a reader's last answer is answered at once while the new state's is worked out in the
//!   background for the next read, but only while memory lost nothing since it was worked out (main's
//!   [`crate::Vis::removals`] is the same, and so is everything else the answer pins), and for at most
//!   [`STALE`]. A forget, a delete, a narrowed ACL or an episode aged out changes `removals`: the answer is worked
//!   out again on that read, so it never shows what was taken away.
//! - An answer is one reader's: its key names the reader exactly (who, and every group they read as), so no reader
//!   is ever answered what was worked out for another, wider or narrower.
//! - A change this server makes to what these read (a conflict resolved, a proposal decided, a dream decision
//!   undone or applied, an owner set) drops the scope's answers ([`changed`]): its maker's next read is worked out
//!   on it. Another server's change reaches this one's readers as any write does, within [`STALE`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

/// How old a kept answer may be and still be answered while the memory moved on (it never is past a loss).
pub const STALE: Duration = Duration::from_secs(600);

/// The memory state an answer was worked out at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct At {
    /// The heads of the branch read (sorted, as [`crate::Vis::heads`] has them).
    pub heads: Vec<String>,
    /// Main's [`crate::Vis::removals`]: an answer is never served past a change in it.
    pub removals: u64,
    /// Whatever else the answer read that must not have moved for its last answer to be served (other branches'
    /// heads, for a list of the proposals on them). Empty when nothing else.
    pub pinned: Vec<String>,
}

impl At {
    /// Main's state as `vis` has it, nothing else pinned.
    pub fn of(vis: &crate::Vis) -> At {
        At {
            heads: vis.heads().to_vec(),
            removals: vis.removals,
            pinned: vec![],
        }
    }
}

struct Entry<T> {
    at: At,
    made: Instant,
    /// The scope's [`changed`] count it was worked out under.
    generation: u64,
    answer: Arc<T>,
    refreshing: bool,
}

/// How many times this server changed each scope's reviewed memory: an answer worked out before the last is not
/// answered again.
static GENERATIONS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

fn generation(ns: &str) -> u64 {
    GENERATIONS.lock().unwrap().get(ns).copied().unwrap_or(0)
}

/// This server changed what the kept answers of scope namespace `ns` read: each is worked out again on its next read.
pub fn changed(ns: &str) {
    *GENERATIONS
        .lock()
        .unwrap()
        .entry(ns.to_string())
        .or_default() += 1;
}

/// One kind of kept answer, by scope and reader.
pub struct Kept<T> {
    entries: Mutex<HashMap<String, Entry<T>>>,
    /// Answers kept at most; past it, those older than [`STALE`] go, then the oldest.
    max: usize,
}

impl<T: Send + Sync + 'static> Kept<T> {
    pub fn new(max: usize) -> Self {
        Kept {
            entries: Mutex::new(HashMap::new()),
            max,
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
        let generation = generation(ns);
        {
            let mut kept = self.entries.lock().unwrap();
            if let Some(e) = kept.get_mut(&key)
                && e.generation == generation
            {
                if e.at == at {
                    return Ok(e.answer.clone());
                }
                if lag
                    && e.at.removals == at.removals
                    && e.at.pinned == at.pinned
                    && e.made.elapsed() < STALE
                {
                    if !e.refreshing {
                        e.refreshing = true;
                        let (job, ns) = (work(), ns.to_string());
                        tokio::spawn(async move {
                            match job.await {
                                Ok(answer) => self.keep(&ns, key, at, generation, Arc::new(answer)),
                                Err(err) => {
                                    eprintln!("kept answer in {ns} not refreshed: {err:#}");
                                    if let Some(e) = self.entries.lock().unwrap().get_mut(&key) {
                                        e.refreshing = false;
                                    }
                                }
                            }
                        });
                    }
                    return Ok(e.answer.clone());
                }
            }
        }
        let answer = Arc::new(work().await?);
        self.keep(ns, key, at, generation, answer.clone());
        Ok(answer)
    }

    /// Keeps `answer`, worked out at `at` under `generation`: unless the scope changed here since (the answer may
    /// not hold the change).
    fn keep(&self, ns: &str, key: String, at: At, generation: u64, answer: Arc<T>) {
        if self::generation(ns) != generation {
            if let Some(e) = self.entries.lock().unwrap().get_mut(&key) {
                e.refreshing = false;
            }
            return;
        }
        let mut kept = self.entries.lock().unwrap();
        if kept.len() >= self.max && !kept.contains_key(&key) {
            kept.retain(|_, e| e.made.elapsed() < STALE);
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
                answer,
                refreshing: false,
            },
        );
    }
}

/// A reader as a key: who they are and every group they read as, so two readers share an answer only when they
/// read exactly the same.
pub fn reader_key(who: &crate::Principal) -> String {
    let mut tokens = who.tokens().to_vec();
    tokens.sort();
    format!("{}\n{}", who.user(), tokens.join(","))
}
