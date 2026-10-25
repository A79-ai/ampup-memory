//! One server at a time does the background writing on a catalog: extraction, summarising, sharing,
//! compiling, learning advice, ending and judging sessions, and search index updates. None of these claims
//! its work in the store (each reads what is left to do and does it), so two servers running them at once
//! pay twice for the same model calls, commit the same facts twice under new ids, and can undo each other's
//! search index updates. Two servers on one catalog is what a rolling deploy is for a few minutes: the new
//! one warms up while the old one serves.
//!
//! The lease lives beside the system tables (`<memory_system>/_writer/`), as objects:
//!
//! - `epoch-<n>`: the n-th holder, created only if absent (a conditional write), so of two servers taking
//!   the lease at once exactly one gets each epoch;
//! - `beat-<n>`: the holder's heartbeat, rewritten every [`BEAT`] by the holder alone, and marked released
//!   when it stops.
//!
//! A server takes epoch n+1 only when epoch n's holder released it or hasn't beaten for [`TTL`]. A holder
//! stops writing as soon as it sees a newer epoch, and once its last heartbeat is [`FENCE`] old (less than
//! [`TTL`], so it has stopped before anyone may take over), however long a heartbeat write hangs. On a
//! rolling deploy the old server holds the lease until it is stopped (SIGTERM releases it), and the new one
//! starts writing within a [`BEAT`] of that.
//!
//! Until the lease's location is known (the catalog answers) a server doesn't write. Only
//! `MEMSTORE_WRITER_LEASE=off` makes a server write without it: for a catalog no other server shares.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::Store;

/// How often the holder beats, and a waiting server looks.
pub const BEAT: Duration = Duration::from_secs(10);
/// A holder that hasn't beaten for this long has lost the lease: another server may take it.
pub const TTL: Duration = Duration::from_secs(60);
/// A holder whose last heartbeat is this old stops writing, before anyone may take over.
pub const FENCE: Duration = Duration::from_secs(40);

#[derive(Serialize, Deserialize)]
struct Beat {
    holder: String,
    /// µs since the epoch, the holder's clock.
    at: i64,
    #[serde(default)]
    released: bool,
}

pub struct Lease {
    /// No lease kept: this server writes alone (`MEMSTORE_WRITER_LEASE=off`).
    alone: bool,
    held: AtomicBool,
    /// When this server's last heartbeat as holder landed (µs since the epoch): it holds the lease only
    /// while that is under [`FENCE`] old.
    beat_ok: AtomicI64,
    /// Released for good: the server is stopping, and never takes the lease again.
    stopped: AtomicBool,
    /// Where the lease lives, once the catalog said.
    op: OnceLock<opendal::Operator>,
    holder: String,
    /// The epoch this server holds.
    mine: tokio::sync::Mutex<Option<u64>>,
}

impl Lease {
    fn new(alone: bool) -> Arc<Lease> {
        let host = std::env::var("HOSTNAME").unwrap_or_default();
        Arc::new(Lease {
            alone,
            held: AtomicBool::new(false),
            beat_ok: AtomicI64::new(0),
            stopped: AtomicBool::new(false),
            op: OnceLock::new(),
            holder: format!(
                "{host}:{}:{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ),
            mine: Default::default(),
        })
    }

    /// No lease: this server is the only writer on its catalog.
    pub fn alone() -> Arc<Lease> {
        Lease::new(true)
    }

    /// A lease to be kept beside the catalog's system tables by [`Lease::run`]; not held until then.
    pub fn kept() -> Arc<Lease> {
        Lease::new(false)
    }

    /// Whether this server does the background writing now. Checked before every round of it.
    pub fn holds(&self) -> bool {
        self.alone
            || (self.held.load(Ordering::Acquire)
                && crate::now_micros() - self.beat_ok.load(Ordering::Acquire)
                    < FENCE.as_micros() as i64)
    }

    /// Keep the lease for as long as the server runs: find where it lives, then take it when it's free and
    /// beat while holding it.
    pub async fn run(self: Arc<Self>, store: impl Fn() -> Store + Send + 'static) {
        if self.alone {
            return;
        }
        let mut wait = Duration::from_secs(1);
        while self.op.get().is_none() {
            match store().system_location().await.and_then(|l| operator(&l)) {
                Ok(op) => {
                    let _ = self.op.set(op);
                }
                Err(e) => {
                    eprintln!(
                        "writer lease: not known yet, nothing written in the background: {e:#}"
                    );
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(BEAT);
                }
            }
        }
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            // A heartbeat that hangs is a failed one: the fence holds whatever the store does.
            let r = match tokio::time::timeout(BEAT, self.tick()).await {
                Ok(r) => r,
                Err(_) => Err(anyhow::anyhow!("the lease took over {}s", BEAT.as_secs())),
            };
            if let Err(e) = r {
                let mut mine = self.mine.lock().await;
                let age = crate::now_micros() - self.beat_ok.load(Ordering::Acquire);
                match *mine {
                    Some(n) if age >= TTL.as_micros() as i64 => {
                        // Someone else may hold it now: take it again only as a newcomer.
                        *mine = None;
                        self.held.store(false, Ordering::Release);
                        eprintln!(
                            "writer lease: epoch {n} lapsed, background writing stopped: {e:#}"
                        );
                    }
                    Some(n) => eprintln!("writer lease: heartbeat of epoch {n} failed: {e:#}"),
                    None => eprintln!("writer lease: {e:#}"),
                }
            }
            tokio::time::sleep(BEAT).await;
        }
    }

    async fn tick(&self) -> Result<()> {
        let op = self.op.get().expect("a lease location");
        let mut mine = self.mine.lock().await;
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        let epochs: Vec<u64> = op
            .list("/")
            .await
            .context("list the writer lease")?
            .iter()
            .filter_map(|e| e.name().strip_prefix("epoch-")?.parse::<u64>().ok())
            .collect();
        let top = epochs.iter().copied().max();
        if let Some(n) = *mine {
            if top.is_some_and(|t| t > n) {
                *mine = None;
                if self.held.swap(false, Ordering::AcqRel) {
                    eprintln!(
                        "writer lease: epoch {} was taken after ours ({n}): background writing stopped",
                        top.unwrap()
                    );
                }
                return Ok(());
            }
            self.beat(n, false).await?;
            if !self.held.swap(true, Ordering::AcqRel) {
                eprintln!("writer lease: heartbeat back (epoch {n}): background writing resumed");
            }
            // Epochs long gone: only the newest few are ever read.
            for old in epochs.iter().filter(|&&e| e + 2 < n) {
                let _ = op.delete(&beat(*old)).await;
                let _ = op.delete(&epoch(*old)).await;
            }
            return Ok(());
        }
        let free = match top {
            None => true,
            Some(n) => self.lapsed(n).await?,
        };
        if !free {
            return Ok(());
        }
        let next = top.map_or(1, |n| n + 1);
        let body = serde_json::to_vec(&Beat {
            holder: self.holder.clone(),
            at: crate::now_micros(),
            released: false,
        })?;
        match op.write_with(&epoch(next), body).if_not_exists(true).await {
            Ok(_) => {}
            Err(e) if e.kind() == opendal::ErrorKind::ConditionNotMatch => return Ok(()),
            Err(e) => return Err(e).context("take the writer lease"),
        }
        *mine = Some(next);
        self.beat(next, false).await?;
        self.held.store(true, Ordering::Release);
        eprintln!(
            "writer lease: epoch {next} is ours ({}): this server does the background writing",
            self.holder
        );
        Ok(())
    }

    /// Whether epoch `n`'s holder let it go: released, or no heartbeat (nor the epoch itself) for [`TTL`].
    /// One that can't be read is held: never two writers on a guess.
    async fn lapsed(&self, n: u64) -> Result<bool> {
        let op = self.op.get().expect("a lease location");
        let read = |path: String| async move {
            match op.read(&path).await {
                Ok(b) => serde_json::from_slice::<Beat>(&b.to_vec())
                    .map(Some)
                    .with_context(|| format!("{path} is unreadable: held")),
                Err(e) if e.kind() == opendal::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(anyhow::Error::from(e).context(format!("read {path}"))),
            }
        };
        let last = match read(beat(n)).await? {
            Some(b) if b.released => return Ok(true),
            Some(b) => Some(b.at),
            None => read(epoch(n)).await?.map(|b| b.at),
        };
        Ok(last.is_some_and(|at| crate::now_micros() - at >= TTL.as_micros() as i64))
    }

    /// Write epoch `n`'s heartbeat. Its time counts toward [`Lease::holds`] only once it has landed, and is
    /// taken before writing: a slow write never extends the fence.
    async fn beat(&self, n: u64, released: bool) -> Result<()> {
        let op = self.op.get().expect("a lease location");
        let at = crate::now_micros();
        let body = serde_json::to_vec(&Beat {
            holder: self.holder.clone(),
            at,
            released,
        })?;
        op.write(&beat(n), body)
            .await
            .context("write the writer heartbeat")?;
        if !released {
            self.beat_ok.fetch_max(at, Ordering::AcqRel);
        }
        Ok(())
    }

    /// Stop writing and let the lease go now (the server is stopping), so the next server need not wait
    /// out [`TTL`].
    pub async fn release(&self) {
        if self.alone {
            return;
        }
        self.stopped.store(true, Ordering::Release);
        self.held.store(false, Ordering::Release);
        // Under the lock: a tick in flight finishes first, and none starts after.
        let mine = self.mine.lock().await.take();
        self.held.store(false, Ordering::Release);
        if let (Some(n), Some(_)) = (mine, self.op.get()) {
            match self.beat(n, true).await {
                Ok(()) => eprintln!("writer lease: epoch {n} released"),
                Err(e) => eprintln!(
                    "writer lease: epoch {n} not released ({e:#}): the next server takes it in {}s",
                    TTL.as_secs()
                ),
            }
        }
    }
}

/// The object store at `<location>/_writer`.
fn operator(location: &str) -> Result<opendal::Operator> {
    let dir = format!("{}/_writer", location.trim_end_matches('/'));
    let local = |path: &str| -> Result<opendal::Operator> {
        // A plain directory: the conditional create is an exclusive open (the default local operator's
        // write-then-rename would replace an epoch another server just made).
        std::fs::create_dir_all(path).with_context(|| format!("create {path}"))?;
        Ok(opendal::Operator::via_iter(
            "fs",
            [("root".to_string(), path.to_string())],
        )?)
    };
    match dir.strip_prefix("file://") {
        Some(path) => local(path),
        None if dir.contains("://") => crate::search::embed_cache::operator(&dir),
        None => local(&dir),
    }
}

fn epoch(n: u64) -> String {
    format!("epoch-{n:020}")
}

fn beat(n: u64) -> String {
    format!("beat-{n:020}")
}
