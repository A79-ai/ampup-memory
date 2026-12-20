//! Per-caller rate limits: a token bucket for each service key (by its hash) and each signed-in person
//! (by the identity the server verified), never for anything a caller merely says.
//!
//! `AMPUP_MEMORY_RATE_LIMIT` (e.g. `60/min`, or `60/min:120` for a burst of 120; unset or `off`: none) holds
//! every caller; ingest keys get `AMPUP_MEMORY_INGEST_RATE_LIMIT` instead (unset: ten times the first). A
//! bucket holds `burst` requests and refills at the rate; a request that finds it empty is answered 429
//! with `Retry-After`.
//!
//! A batch costs what its requests one at a time would: a `/search` of 100 rows takes 100 tokens (at most a
//! full bucket, so any batch the route takes can get through once the bucket refills).
//!
//! `AMPUP_MEMORY_HOOK_START_RATE` (default `6/min:20`; `off`: none) holds the sessions memstore's hook client starts
//! for each person: a burst of twenty, then six a minute. A start past it is answered at once that it isn't recorded
//! (a tool answer with `not_recorded` and `retry_after_secs` in its `_meta`), nothing read or written: that agent's
//! session goes without memory. People at work start a few sessions a minute at most; a script running dozens of
//! headless agents under one person's sign-in starts dozens.
//!
//! The buckets live in this server's memory: each replica limits on its own, so behind a load balancer
//! with N replicas a caller gets up to N times the limit.
//!
//! Apart from the rate, how much a server takes on at once (`off` lifts a cap):
//! - `AMPUP_MEMORY_MAX_CONNECTIONS` (default 4096): open connections per port. Past it a new connection is answered
//!   503 and closed.
//! - `AMPUP_MEMORY_MAX_IN_FLIGHT` (default 1024): requests being answered at once per port. Past it a request is
//!   answered 503 with `Retry-After`, before its body is read. The probes (`/ready`, `/health`, `/healthz`) are
//!   always answered.
//! - `AMPUP_MEMORY_MAX_IN_FLIGHT_PER_CALLER` (default 64): requests one caller (the same key or person as the rate)
//!   has under way at once, of which memstore's hook client's (`/mcp/hook` and its other calls) may hold five eighths:
//!   a person's agents can't crowd out their console and MCP calls, and what one person has under way stays the cap.
//!   Past it a request is answered 429 with `Retry-After`, before its body is read.
//! - `AMPUP_MEMORY_MAX_SEARCHES` (default: the CPUs this server may use, at least 2): searches (`search_memory`,
//!   `/search`) answered at once, and all but one of them at most one caller's. The rest wait their turn, in the
//!   order they came, rather than all scan at once and each take many times as long: a caller's burst of twenty
//!   searches no longer holds up everyone else's. Within those turns, a search's CPU-bound steps (a scan of facts no
//!   index holds yet, as while an index is rebuilt) run off the async workers, at most one fewer than the CPUs at once
//!   and never more than this cap (`memstore_core::cpu`), so they leave a core to every other request.
//! - `AMPUP_MEMORY_MAX_HOOKS` (default: two for each CPU this server may use, at least four): requests of memstore's
//!   hook client answered at once on this server (`/mcp/hook`, and its calls elsewhere by its `User-Agent`), and all
//!   but one of them at most one caller's. Past it a hook request waits at most a quarter second for a turn, then is
//!   answered busy (503 with `Retry-After`; on `/mcp`, a tool answer saying so): a burst of one person's agents gets
//!   no advice for a while rather than slowing everyone's console and MCP reads, which never wait for these turns. A
//!   turn is CPU: a hook whose pin waits gives its turn back meanwhile ([`turn_free_while_pinning`]).
//! - `AMPUP_MEMORY_HEADER_TIMEOUT_SECS` (default 660): how long a connection may take to send a request's headers,
//!   idle ones included. Longer than load balancers keep idle connections to a backend (600 s), so the balancer
//!   always closes first; a server reached directly can take less.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

/// Requests per second, and how many may come at once.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limit {
    pub per_sec: f64,
    pub burst: f64,
}

impl Limit {
    /// `<n>/<s|sec|second|m|min|minute|h|hour>[:<burst>]`; `off` (or empty): none. The burst defaults to n.
    pub fn parse(spec: &str) -> Result<Option<Limit>> {
        let spec = spec.trim();
        if spec.is_empty() || spec.eq_ignore_ascii_case("off") {
            return Ok(None);
        }
        let bad = || format!("rate limit {spec:?}: like 60/min, 5/s or 60/min:120 (burst), or off");
        let (rate, burst) = match spec.split_once(':') {
            Some((r, b)) => (r, Some(b.trim().parse::<u32>().ok().with_context(bad)?)),
            None => (spec, None),
        };
        let (n, unit) = rate.split_once('/').with_context(bad)?;
        let n: u32 = n.trim().parse().ok().with_context(bad)?;
        let secs = match unit.trim() {
            "s" | "sec" | "second" => 1.0,
            "m" | "min" | "minute" => 60.0,
            "h" | "hour" => 3600.0,
            _ => anyhow::bail!(bad()),
        };
        let burst = burst.unwrap_or(n);
        anyhow::ensure!(n > 0 && burst > 0, bad());
        Ok(Some(Limit {
            per_sec: f64::from(n) / secs,
            burst: f64::from(burst),
        }))
    }

    fn times(self, k: f64) -> Limit {
        Limit {
            per_sec: self.per_sec * k,
            burst: self.burst * k,
        }
    }
}

/// Which limit a caller is held to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    Default,
    Ingest,
    /// Sessions memstore's hook client starts (`AMPUP_MEMORY_HOOK_START_RATE`).
    HookStart,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Default => "default",
            Class::Ingest => "ingest",
            Class::HookStart => "hook_start",
        }
    }
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

/// Buckets kept before idle (full) ones are dropped: a dropped bucket comes back full, so dropping a
/// full one changes nothing.
const PRUNE_AT: usize = 10_000;

/// The buckets, by limit and caller, and the size at which idle ones are next dropped.
type Buckets = (HashMap<(Class, String), Bucket>, usize);

pub struct Limiter {
    default: Option<Limit>,
    ingest: Option<Limit>,
    starts: Option<Limit>,
    /// Hook session starts past a person's rate since the last report ([`Limiter::hooks_report`]).
    starts_refused: std::sync::atomic::AtomicUsize,
    buckets: Mutex<Buckets>,
    caps: Caps,
    /// Requests each caller has under way, by the same id as its bucket.
    under_way: Arc<Mutex<HashMap<String, usize>>>,
    searches: Turns,
    /// Hook requests answered at once on this server (`AMPUP_MEMORY_MAX_HOOKS`), each caller's share of them, and
    /// how many found none free.
    hooks: Turns,
    hooks_shed: std::sync::atomic::AtomicUsize,
    /// Of those, how many had waited for their pin without a turn first ([`Limiter::turn_back`]).
    hooks_shed_after_pin: std::sync::atomic::AtomicUsize,
}

/// How much a server takes on at once: see the module's notes. None: no cap.
#[derive(Clone, Copy, Debug)]
pub struct Caps {
    pub connections: Option<usize>,
    pub in_flight: Option<usize>,
    pub per_caller: Option<usize>,
    pub header_timeout: Option<Duration>,
    pub searches: Option<usize>,
    pub hooks: Option<usize>,
}

impl Default for Caps {
    fn default() -> Self {
        Caps {
            connections: Some(4096),
            in_flight: Some(1024),
            per_caller: Some(64),
            header_timeout: Some(Duration::from_secs(660)),
            searches: Some(cpus().max(2)),
            hooks: Some((HOOKS_PER_CPU * cpus()).max(4)),
        }
    }
}

/// The CPUs this server may use (a container's CPU limit, rounded down).
fn cpus() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get())
}

/// Hook requests answered at once on this server for each CPU it may use (`AMPUP_MEMORY_MAX_HOOKS`'s default). It
/// bounds a burst, it doesn't promise the rest of the server stays idle: on a deployment of 3.5 CPUs, spans with 5 to
/// 10 requests under way used 1.5 to 2.75 CPUs, and a busy hook on a large memory can take most of a CPU. A team's own
/// traffic had fewer than five under way in 99% of five-minute spans over a week, so a lower cap would shed it; a
/// deployment that sees hooks crowd its pages sets `AMPUP_MEMORY_MAX_HOOKS` to its CPUs or fewer.
const HOOKS_PER_CPU: usize = 2;

/// The sessions memstore's hook client starts for one person (`AMPUP_MEMORY_HOOK_START_RATE`'s default): twenty at
/// once, then six a minute. Over a week of a team's traffic the busiest person at work started 7 in a minute and 15 in
/// ten; a script of three headless agents at a time, 34 in three minutes. Both fit; forty agents in a loop don't.
const HOOK_START_RATE: Limit = Limit {
    per_sec: 6.0 / 60.0,
    burst: 20.0,
};

/// How long a hook request waits for a turn ([`Limiter::hook`]) before it is answered busy: the hook client gives up
/// on a prompt's call in a few seconds, and one held up longer only waits there.
const HOOK_WAIT: Duration = Duration::from_millis(250);

/// How long a hook request answered busy is told to wait (`Retry-After`): long enough that a burst of one person's
/// agents goes quiet for a while, short enough that their next session's hooks find the memory again.
pub const HOOK_RETRY_SECS: u64 = 10;

impl Caps {
    /// From `AMPUP_MEMORY_MAX_CONNECTIONS`, `AMPUP_MEMORY_MAX_IN_FLIGHT`, `AMPUP_MEMORY_MAX_IN_FLIGHT_PER_CALLER` and
    /// `AMPUP_MEMORY_HEADER_TIMEOUT_SECS`, each a positive number (`off`: no cap), else the defaults.
    pub fn from_env() -> Result<Caps> {
        let d = Caps::default();
        let cap = |k: &str, default: Option<usize>| -> Result<Option<usize>> {
            match std::env::var(k).ok().map(|v| v.trim().to_string()) {
                None => Ok(default),
                Some(v) if v.is_empty() => Ok(default),
                Some(v) if v.eq_ignore_ascii_case("off") => Ok(None),
                Some(v) => match v.parse::<usize>() {
                    Ok(n) if n > 0 => Ok(Some(n)),
                    _ => anyhow::bail!("{k} is a positive number, or off"),
                },
            }
        };
        let secs = d.header_timeout.map(|t| t.as_secs() as usize);
        Ok(Caps {
            connections: cap("AMPUP_MEMORY_MAX_CONNECTIONS", d.connections)?,
            in_flight: cap("AMPUP_MEMORY_MAX_IN_FLIGHT", d.in_flight)?,
            per_caller: cap("AMPUP_MEMORY_MAX_IN_FLIGHT_PER_CALLER", d.per_caller)?,
            header_timeout: cap("AMPUP_MEMORY_HEADER_TIMEOUT_SECS", secs)?
                .map(|s| Duration::from_secs(s as u64)),
            searches: cap("AMPUP_MEMORY_MAX_SEARCHES", d.searches)?,
            hooks: cap("AMPUP_MEMORY_MAX_HOOKS", d.hooks)?,
        })
    }
}

/// Turns of searches (`AMPUP_MEMORY_MAX_SEARCHES`) or of hook requests (`AMPUP_MEMORY_MAX_HOOKS`, [`Limiter::hook`]): how
/// many are answered at once on this server, and each caller's share of them.
///
/// Searches answered at once on this server (`AMPUP_MEMORY_MAX_SEARCHES`), and each caller's share of them. A search
/// scans vector and keyword indexes on every core it can get: twenty at once on a few cores each take many times
/// as long as one, and the scans thrash each other's caches. Past the cap a search waits, in the order they came;
/// a caller's own searches wait in its lane (all but one of the turns) before they join that queue, so a caller
/// never has more than that many searches running or queued for a turn: another caller's search waits behind
/// at most that many of each other caller's, and with one caller bursting it starts at once. A search takes its
/// turn once and holds it to its end: none waits for a turn while holding one.
struct Turns {
    /// What waits for a turn, as its log line says it: `search`, `hook`.
    what: &'static str,
    all: Option<Arc<tokio::sync::Semaphore>>,
    cap: usize,
    per_caller: usize,
    lanes: Arc<Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>>,
}

impl Turns {
    fn new(what: &'static str, cap: Option<usize>) -> Self {
        Turns {
            what,
            all: cap.map(|n| Arc::new(tokio::sync::Semaphore::new(n))),
            cap: cap.unwrap_or_default(),
            per_caller: cap.map_or(0, |n| n.saturating_sub(1).max(1)),
            lanes: Default::default(),
        }
    }

    async fn enter(&self, who: &str) -> Turn {
        let Some(all) = &self.all else {
            return Turn::default();
        };
        let t = Instant::now();
        let lane = {
            let mut lanes = self.lanes.lock().unwrap();
            // Lanes left behind by searches dropped while they waited (their caller went away).
            if lanes.len() >= PRUNE_AT {
                lanes.retain(|_, l| {
                    Arc::strong_count(l) > 1 || l.available_permits() < self.per_caller
                });
            }
            lanes
                .entry(who.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(self.per_caller)))
                .clone()
        };
        // Neither is ever closed.
        let mine = lane.acquire_owned().await.ok();
        let any = all.clone().acquire_owned().await.ok();
        let waited = t.elapsed();
        if waited >= SEARCH_WAIT_SAID {
            // Whose searches ran or waited meanwhile: each caller's searches under way (running or waiting).
            let mut by: Vec<(String, usize)> = self
                .lanes
                .lock()
                .unwrap()
                .iter()
                .map(|(k, l)| (said(k), Arc::strong_count(l) - 1))
                .filter(|(_, n)| *n > 0)
                .collect();
            by.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            let by: Vec<String> = by.into_iter().map(|(k, n)| format!("{k} {n}")).collect();
            eprintln!(
                "{}: waited {} ms for a turn for {} ({} at once on this server, {} a caller; under way by caller: {})",
                self.what,
                waited.as_millis(),
                said(who),
                self.cap,
                self.per_caller,
                by.join(", ")
            );
        }
        Turn {
            any,
            mine,
            lane: Some((who.to_string(), self.lanes.clone(), self.per_caller)),
        }
    }
}

/// A search lane's key as a log line says it: a key by the start of its hash.
fn said(lane: &str) -> String {
    match lane.strip_prefix("key:") {
        Some(h) => format!("key:{}", &h[..h.len().min(12)]),
        None => lane.to_string(),
    }
}

/// A wait for a search's turn this long is logged.
const SEARCH_WAIT_SAID: Duration = Duration::from_secs(1);

/// A turn ([`Turns`]): a search's or a hook's, held until dropped.
#[derive(Default)]
pub struct Turn {
    any: Option<tokio::sync::OwnedSemaphorePermit>,
    mine: Option<tokio::sync::OwnedSemaphorePermit>,
    #[allow(clippy::type_complexity)]
    lane: Option<(
        String,
        Arc<Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>>,
        usize,
    )>,
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.any.take();
        self.mine.take();
        // The caller's lane goes once nothing waits in it or holds a turn from it.
        if let Some((who, lanes, per_caller)) = self.lane.take() {
            let mut lanes = lanes.lock().unwrap();
            if lanes
                .get(&who)
                .is_some_and(|l| Arc::strong_count(l) == 1 && l.available_permits() == per_caller)
            {
                lanes.remove(&who);
            }
        }
    }
}

tokio::task_local! {
    /// The hook turn the request this task answers holds ([`hold`]).
    static HELD: Mutex<Option<Arc<Held>>>;
}

/// A hook request's turn ([`hold`]): given back while the request waits on what spends no CPU of its own (its pin:
/// a build of main, a table read), and taken again before its work goes on ([`Limiter::turn_back`]).
pub struct Held {
    /// The id its caller's bucket has: whose lane the turn is taken in.
    who: String,
    turn: Mutex<Option<Turn>>,
}

/// `f`, a request's answer, in which a hook's turn is held ([`hold`]) until the answer and the work it hands on
/// ([`held`]) are done.
///
/// `f` is boxed now: unboxed, this kept the request's whole handler and also moved it into the turn's scope, so a
/// request's first poll laid copies of the handler on a worker's stack, 2.2 MB of a release build's 8 MiB
/// ([`crate::log_org::spawn`] says what that does).
pub fn holding<F: std::future::Future>(f: F) -> impl std::future::Future<Output = F::Output> {
    HELD.scope(Mutex::new(None), Box::pin(f))
}

/// Holds hook turn `t` for the request this task answers ([`holding`]): kept by what this returns, and by the work
/// the request leaves running after its answer that takes it ([`held`]).
pub fn hold(who: &str, t: Turn) -> Arc<Held> {
    let t = Arc::new(Held {
        who: who.to_string(),
        turn: Mutex::new(Some(t)),
    });
    let _ = HELD.try_with(|h| *h.lock().unwrap() = Some(t.clone()));
    t
}

/// `pin`, the request's pin, with the hook turn the request this task answers holds ([`hold`]) given back once the
/// pin has taken [`PIN_KEEPS_TURN`]: the pin waits on what spends no CPU of its own (a build of main, a table read),
/// so hooks waiting on a slow one don't fill the turns and nobody's hook is answered busy for them. The request
/// takes it again ([`Limiter::turn_back`]) before its work goes on. A pin quicker than that keeps it, so a hook
/// doesn't queue twice for its turn on a quick pin.
pub async fn turn_free_while_pinning<F: std::future::Future>(pin: F) -> F::Output {
    let mut pin = std::pin::pin!(pin);
    tokio::select! {
        biased;
        out = &mut pin => return out,
        _ = tokio::time::sleep(PIN_KEEPS_TURN) => {}
    }
    if let Some(h) = held() {
        drop(h.turn.lock().unwrap().take());
    }
    pin.await
}

/// How long a hook's pin may take before its turn is given back meanwhile ([`turn_free_while_pinning`]).
const PIN_KEEPS_TURN: Duration = Duration::from_millis(50);

impl Held {
    /// Whether its turn was given back ([`turn_free_while_pinning`]) and is not taken again yet.
    pub fn given_back(&self) -> bool {
        self.turn.lock().unwrap().is_none()
    }
}

/// The hook turn the request this task answers holds, if any: work it leaves running after its answer (a hook's
/// `get_advice` step past its wait) keeps it until done, so the CPU it spends stays counted.
pub fn held() -> Option<Arc<Held>> {
    HELD.try_with(|h| h.lock().unwrap().clone()).ok().flatten()
}

/// One of a caller's requests under way: counted until dropped.
pub struct UnderWay {
    /// The counts it is held against: its caller's, and a hook request's also its caller's hooks'.
    counts: Vec<String>,
    under_way: Arc<Mutex<HashMap<String, usize>>>,
}

impl Drop for UnderWay {
    fn drop(&mut self) {
        let mut m = self.under_way.lock().unwrap();
        for who in &self.counts {
            if let Some(n) = m.get_mut(who) {
                *n -= 1;
                if *n == 0 {
                    m.remove(who);
                }
            }
        }
    }
}

/// The share of a caller's requests under way (`AMPUP_MEMORY_MAX_IN_FLIGHT_PER_CALLER`) memstore's hook client's
/// (`/mcp/hook` and its other calls) may hold: five eighths, at least one.
const HOOK_SHARE: (usize, usize) = (5, 8);

fn hook_cap(cap: usize) -> usize {
    (cap * HOOK_SHARE.0 / HOOK_SHARE.1).max(1)
}

impl Limiter {
    pub fn new(default: Option<Limit>, ingest: Option<Limit>) -> Self {
        Limiter {
            default,
            ingest,
            starts: Some(HOOK_START_RATE),
            starts_refused: Default::default(),
            buckets: Mutex::new((HashMap::new(), PRUNE_AT)),
            caps: Caps::default(),
            under_way: Default::default(),
            searches: Turns::new("search", Caps::default().searches),
            hooks: Turns::new("hook", Caps::default().hooks),
            hooks_shed: Default::default(),
            hooks_shed_after_pin: Default::default(),
        }
    }

    /// A turn to search for `who` (the id its bucket has, or who they are), once one is free: see [`Turns`].
    pub async fn search(&self, who: &str) -> Turn {
        self.searches.enter(who).await
    }

    pub fn caps(&self) -> Caps {
        self.caps
    }

    /// A turn for a hook request of `who`'s (the id its bucket has), at most [`HOOK_WAIT`] away: memstore's hook
    /// client's requests hold at most `AMPUP_MEMORY_MAX_HOOKS` of the server at once, all but one of them at most one
    /// caller's, so a burst of one person's agents leaves the server's CPUs to the console and MCP reads (which never
    /// wait for a hook's turn) and leaves a turn to everyone else's hooks. None: none was free in time, and the
    /// request is answered busy at once ([`HOOK_RETRY_SECS`]).
    pub async fn hook(&self, who: &str) -> Option<Turn> {
        if self.hooks.all.is_none() {
            return Some(Turn::default());
        }
        let turn = tokio::time::timeout(HOOK_WAIT, self.hooks.enter(who))
            .await
            .ok();
        if turn.is_none() {
            self.hooks_shed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        turn
    }

    /// Takes back the hook turn `h` gave back ([`turn_free_while_pinning`]), at most [`HOOK_WAIT`] away as any hook's; false: none
    /// was free in time, and the request is answered busy at once, as one that found none at first.
    pub async fn turn_back(&self, h: &Held) -> bool {
        let Some(t) = self.hook(&h.who).await else {
            self.hooks_shed_after_pin
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return false;
        };
        *h.turn.lock().unwrap() = Some(t);
        true
    }

    /// A hook's session start for `who` (the id its bucket has), if it is within their rate
    /// (`AMPUP_MEMORY_HOOK_START_RATE`); else how long until one more is.
    pub fn hook_start(&self, who: &str) -> std::result::Result<(), Duration> {
        let taken = self.take(Class::HookStart, who, 1);
        if taken.is_err() {
            self.starts_refused
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        taken
    }

    /// How many hook requests found no turn ([`Limiter::hook`]) and how many hook session starts went unrecorded past
    /// a person's rate ([`Limiter::hook_start`]) since the last report, as a log line says it; None when none did.
    pub fn hooks_report(&self) -> Option<String> {
        let shed = self
            .hooks_shed
            .swap(0, std::sync::atomic::Ordering::Relaxed);
        let after_pin = self
            .hooks_shed_after_pin
            .swap(0, std::sync::atomic::Ordering::Relaxed);
        let starts = self
            .starts_refused
            .swap(0, std::sync::atomic::Ordering::Relaxed);
        let mut said = vec![];
        if shed > 0 {
            said.push(format!(
                "{shed} hook requests answered 503 busy ({after_pin} of them after their pin; at most {} hooks at once on \
                 this server, {} a caller)",
                self.hooks.cap, self.hooks.per_caller
            ));
        }
        if starts > 0 {
            said.push(format!(
                "{starts} hook session starts not recorded, past a person's rate ({})",
                self.starts.map_or("none".into(), |l| format!(
                    "{:.0}/min, burst {}",
                    l.per_sec * 60.0,
                    l.burst
                ))
            ));
        }
        (!said.is_empty()).then(|| said.join("; "))
    }

    /// Count one more request under way for `who` (the id its bucket has); None when it already has the most
    /// a caller may (`AMPUP_MEMORY_MAX_IN_FLIGHT_PER_CALLER`).
    pub fn begin(&self, who: &str, hook: bool) -> Option<UnderWay> {
        let mut m = self.under_way.lock().unwrap();
        let hooks = format!("{who} hooks");
        if let Some(cap) = self.caps.per_caller {
            if m.get(who).copied().unwrap_or(0) >= cap {
                return None;
            }
            // A caller's hooks may hold [`HOOK_SHARE`] of their cap at most: the rest is always there for the
            // same person's console pages and MCP calls.
            if hook && m.get(&hooks).copied().unwrap_or(0) >= hook_cap(cap) {
                return None;
            }
        }
        let mut counts = vec![who.to_string()];
        if hook {
            counts.push(hooks);
        }
        for c in &counts {
            *m.entry(c.clone()).or_default() += 1;
        }
        Some(UnderWay {
            counts,
            under_way: self.under_way.clone(),
        })
    }

    /// From `AMPUP_MEMORY_RATE_LIMIT` and `AMPUP_MEMORY_INGEST_RATE_LIMIT` (or the specs given in their place).
    pub fn configured(default: Option<String>, ingest: Option<String>) -> Result<Self> {
        let var = |given: Option<String>, k: &str| given.or_else(|| std::env::var(k).ok());
        let default = Limit::parse(&var(default, "AMPUP_MEMORY_RATE_LIMIT").unwrap_or_default())
            .context("AMPUP_MEMORY_RATE_LIMIT")?;
        let ingest = match var(ingest, "AMPUP_MEMORY_INGEST_RATE_LIMIT") {
            Some(s) => Limit::parse(&s).context("AMPUP_MEMORY_INGEST_RATE_LIMIT")?,
            None => default.map(|d| d.times(10.0)),
        };
        if let Some(d) = default {
            eprintln!(
                "rate limit per key and per person, on this replica: {:.2}/s, burst {} (ingest keys: {})",
                d.per_sec,
                d.burst,
                ingest.map_or("none".into(), |i| format!(
                    "{:.2}/s, burst {}",
                    i.per_sec, i.burst
                ))
            );
        }
        let caps = Caps::from_env()?;
        let starts = match std::env::var("AMPUP_MEMORY_HOOK_START_RATE") {
            Ok(s) if !s.trim().is_empty() => {
                Limit::parse(&s).context("AMPUP_MEMORY_HOOK_START_RATE")?
            }
            _ => Some(HOOK_START_RATE),
        };
        Ok(Limiter {
            caps,
            starts,
            searches: Turns::new("search", caps.searches),
            hooks: Turns::new("hook", caps.hooks),
            ..Limiter::new(default, ingest)
        })
    }

    fn limit(&self, class: Class) -> Option<Limit> {
        match class {
            Class::Default => self.default,
            Class::Ingest => self.ingest,
            Class::HookStart => self.starts,
        }
    }

    /// Take `cost` requests (a batch's rows; at least one, at most a full bucket) from `who`'s bucket; if it
    /// holds fewer, how long until it holds them.
    pub fn take(&self, class: Class, who: &str, cost: usize) -> std::result::Result<(), Duration> {
        let Some(limit) = self.limit(class) else {
            return Ok(());
        };
        let now = Instant::now();
        let mut guard = self.buckets.lock().unwrap();
        let (buckets, prune_at) = &mut *guard;
        if buckets.len() >= *prune_at {
            buckets.retain(|(c, _), b| {
                self.limit(*c).is_some_and(|l| {
                    b.tokens + now.duration_since(b.at).as_secs_f64() * l.per_sec < l.burst
                })
            });
            *prune_at = (buckets.len() * 2).max(PRUNE_AT);
        }
        let b = buckets.entry((class, who.to_string())).or_insert(Bucket {
            tokens: limit.burst,
            at: now,
        });
        b.tokens =
            (b.tokens + now.duration_since(b.at).as_secs_f64() * limit.per_sec).min(limit.burst);
        b.at = now;
        let cost = (cost.max(1) as f64).min(limit.burst);
        if b.tokens >= cost {
            b.tokens -= cost;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((cost - b.tokens) / limit.per_sec))
        }
    }
}
