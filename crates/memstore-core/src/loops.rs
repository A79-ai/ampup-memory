//! Background loops that stop getting on are seen, whatever they wait for: every named piece of background work
//! ([`crate::loads::by`], which each of a server's loops is started through) is watched while a round of it runs, so a
//! new loop is without being listed anywhere.
//!
//! A round runs while the loop's task holds a [`crate::running::Running`] or is in a piece of work whose panic would be
//! caught ([`crate::rounds::caught`]); between two it only sleeps, for as long as it likes. What counts in a round is
//! the time without a sign of life, never how long the round takes: a round over many orgs, or one org's backlog, may
//! go on for hours. Each step named, table loaded, file read or written, commit tried and model request sent or answered
//! is a sign ([`moved`]), as is a wait that a deadline ends or for a turn that others are given
//! ([`crate::priority::heavy_turn`]). Work done in a task of its own counts through [`carry`], [`Signs`] or
//! [`index_work`]. Scopes gone over side by side are one round: once the others are done, the one that never ends is all
//! that is left of it.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

use prometheus::{IntCounterVec, IntGaugeVec, Opts};

/// How long the round under way of each loop has shown no sign of life; 0 while none runs.
pub static SILENT: LazyLock<IntGaugeVec> = LazyLock::new(|| {
    IntGaugeVec::new(
        Opts::new(
            "memstore_background_silent_seconds",
            "Seconds a background loop's round under way has shown no sign of life (0: none runs), by loop",
        ),
        &["loop"],
    )
    .unwrap()
});

/// Rounds found without a sign of life for too long ([`stuck`]), by loop.
pub static STUCK: LazyLock<IntCounterVec> = LazyLock::new(|| {
    IntCounterVec::new(
        Opts::new(
            "memstore_background_stuck_total",
            "Background rounds that showed no sign of life for too long, by loop",
        ),
        &["loop"],
    )
    .unwrap()
});

/// One piece of background work.
pub(crate) struct Loop {
    name: &'static str,
    now: Mutex<Now>,
}

struct Now {
    /// What the task holds as running, oldest first: its round, and in it what it works on.
    open: BTreeMap<u64, (String, Instant)>,
    moved: Instant,
    /// The last step named, by it or by what it called.
    step: String,
    /// Said to be stuck already: once a round.
    said: bool,
}

tokio::task_local! {
    static LOOP: Arc<Loop>;
}

static ALL: Mutex<Vec<Weak<Loop>>> = Mutex::new(Vec::new());

/// `work` (boxed by its caller), watched as `name`'s: a part of what this task is watched for already, when it is.
pub(crate) async fn watched<F: Future>(name: &'static str, work: F) -> F::Output {
    if name == "request" || LOOP.try_with(|_| ()).is_ok() {
        return work.await;
    }
    let this = Arc::new(Loop::new(name));
    {
        let mut all = ALL.lock().unwrap();
        all.retain(|l| l.strong_count() > 0);
        all.push(Arc::downgrade(&this));
    }
    LOOP.scope(this, work).await
}

/// `fut`, spawned by this task, which waits for it: watched as part of the loop this one works for (if any).
pub fn carry<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    let fut = Box::pin(fut);
    let this = LOOP.try_with(Arc::clone).ok();
    async move {
        match this {
            Some(l) => LOOP.scope(l, fut).await,
            None => fut.await,
        }
    }
}

/// The loop this task works for (if any) got on.
pub fn moved() {
    let _ = LOOP.try_with(|l| l.now.lock().unwrap().moved = Instant::now());
}

/// [`moved`], to the step `what`.
pub(crate) fn step(what: &str) {
    let _ = LOOP.try_with(|l| {
        let mut now = l.now.lock().unwrap();
        (now.moved, now.step) = (Instant::now(), what.to_string());
    });
}

/// `work`, which is done in tasks of their own that this one waits for: the loop this one works for got on each time
/// `seen` changes, looked at every few seconds. Outside a loop, just `work`.
async fn follows<F: Future, T: PartialEq>(work: F, seen: impl Fn() -> T) -> F::Output {
    if LOOP.try_with(|_| ()).is_err() {
        return work.await;
    }
    let mut work = std::pin::pin!(work);
    let mut last = seen();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), &mut work).await {
            Ok(done) => return done,
            Err(_) => {
                let now = seen();
                if now != last {
                    moved();
                    last = now;
                }
            }
        }
    }
}

/// `work`, a write of a search index: the requests it makes for the index's files, sent by tasks of Lance's, are its
/// signs. Those of other work are not ([`crate::search::OwnRequests`]).
pub(crate) async fn index_work<F: Future>(work: F) -> F::Output {
    let own = crate::search::OwnRequests::default();
    follows(own.of(work), || own.sent()).await
}

/// The signs of work that is done for whoever waits for it, in a task that is no loop's: a commit that carries
/// several callers' rows.
#[derive(Clone)]
pub(crate) struct Signs(Arc<Loop>);

impl Default for Signs {
    fn default() -> Self {
        Signs(Arc::new(Loop::new("shared")))
    }
}

impl Signs {
    /// `work`, whose signs these are.
    pub(crate) fn of<F: Future>(&self, work: F) -> impl Future<Output = F::Output> + use<F> {
        LOOP.scope(self.0.clone(), Box::pin(work))
    }

    /// `wait`, for that work.
    pub(crate) async fn heard<F: Future>(&self, wait: F) -> F::Output {
        follows(wait, || self.moved()).await
    }

    fn moved(&self) -> Instant {
        self.0.now.lock().unwrap().moved
    }
}

/// [`Signs::heard`], for work that may go on under other signs meanwhile: `of` holds those it has now.
pub(crate) async fn heard<F: Future>(of: &Mutex<Signs>, wait: F) -> F::Output {
    follows(wait, || of.lock().unwrap().moved()).await
}

/// Held while a piece of the round of the loop this task works for (if any) runs ([`crate::rounds::caught`]).
pub(crate) struct Piece(Option<(Arc<Loop>, u64)>);

/// A [`Piece`], for `of`.
pub(crate) fn piece(of: &impl std::fmt::Display) -> Piece {
    let Ok(this) = LOOP.try_with(Arc::clone) else {
        return Piece(None);
    };
    let id = crate::running::next();
    this.runs(id, &crate::running::label(of.to_string()));
    Piece(Some((this, id)))
}

impl Drop for Piece {
    fn drop(&mut self) {
        if let Some((l, id)) = &self.0 {
            l.ends(*id);
        }
    }
}

/// `id` runs as `what` from now on ([`crate::running::running`]): the loop it is part of, to say when it ends.
pub(crate) fn begins(id: u64, what: &str) -> Option<Arc<Loop>> {
    let this = LOOP.try_with(Arc::clone).ok()?;
    this.runs(id, what);
    Some(this)
}

impl Loop {
    fn new(name: &'static str) -> Self {
        Loop {
            name,
            now: Mutex::new(Now {
                open: BTreeMap::new(),
                moved: Instant::now(),
                step: String::new(),
                said: false,
            }),
        }
    }

    pub(crate) fn runs(&self, id: u64, what: &str) {
        let mut now = self.now.lock().unwrap();
        now.said &= !now.open.is_empty();
        let at = Instant::now();
        now.moved = at;
        now.open.insert(id, (what.to_string(), at));
    }

    pub(crate) fn ends(&self, id: u64) {
        let mut now = self.now.lock().unwrap();
        now.moved = Instant::now();
        now.open.remove(&id);
    }
}

/// A look at every loop: each one's silence shown ([`SILENT`]), and a line for each round that has shown no sign of
/// life for `limit`, said once: the loop, the last step it named, and what it still works on. How many those were.
pub fn stuck(limit: Duration) -> usize {
    let all: Vec<Arc<Loop>> = ALL
        .lock()
        .unwrap()
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    let mut silent: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut found = 0;
    for l in &all {
        let mut now = l.now.lock().unwrap();
        let quiet = match now.open.is_empty() {
            true => Duration::ZERO,
            false => now.moved.elapsed(),
        };
        let shown = silent.entry(l.name).or_default();
        *shown = quiet.as_secs().max(*shown);
        if quiet < limit || std::mem::replace(&mut now.said, true) {
            continue;
        }
        found += 1;
        STUCK.with_label_values(&[l.name]).inc();
        let open: Vec<String> = now
            .open
            .values()
            .take(8)
            .map(|(what, since)| format!("{what} ({} s)", since.elapsed().as_secs()))
            .collect();
        eprintln!(
            "background {}: no sign of life for {} s, last at \"{}\"; still running: {}",
            l.name,
            quiet.as_secs(),
            now.step,
            open.join("; ")
        );
    }
    // A name whose work ended is shown as idle, not as it last was.
    static SHOWN: Mutex<BTreeMap<&'static str, ()>> = Mutex::new(BTreeMap::new());
    let mut names = SHOWN.lock().unwrap();
    names.extend(silent.keys().map(|n| (*n, ())));
    for n in names.keys() {
        let s = silent.get(n).copied().unwrap_or(0);
        SILENT.with_label_values(&[n]).set(s as i64);
    }
    found
}
