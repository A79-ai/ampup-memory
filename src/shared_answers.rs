//! Answers shared between servers and kept across restarts: a worked-out answer (one of Home's parts, say) stored
//! under a key that names the memory state it was worked out at durably, so any server that finds the same state
//! may answer it at once instead of reading every table again.
//!
//! - **The store** ([`SharedAnswers`]): `get`, `put` with a time to live, and `purge` of a scope's answers. Which
//!   one a process uses is set by `AMPUP_MEMORY_SHARED_ANSWERS` ([`handle`]): `off` (the default: none), `memory`
//!   (this process alone, [`InProcess`]) or `object` (the object store memory is kept in; installed by the server
//!   that has one, [`install`]).
//! - **The key** ([`key`]): `v1/<namespace>/<part>/<class>/<state>`. `<state>` is the SHA-256 of a label of every
//!   table the part reads ([`PART_TABLES`], [`Snapshots::read`]: its Iceberg snapshot id, or for the ledger, which
//!   every scope commits to, the scope's own rows in it) and of the hour, so it is the same on every server at the
//!   same memory state, different after any write to the scope, and the same after other scopes' commits
//!   ([`scope_state_label`]). Every removal (a forget, a delete, a retraction, a
//!   narrowed ACL, a retention policy, an erasure, an offboarding) writes or rewrites a table, so an answer worked
//!   out before a removal is never found under the key of the state after it. `<class>` is a hash of who the answer
//!   is for ([`class_for`]): never a name in an object's path.
//! - **Who shares an answer** ([`class_for`], [`sharing`]): one reader alone unless
//!   `AMPUP_MEMORY_SHARED_ANSWERS_CLASSES` is on ([`classes_on`]). Then a part that reads its reader only through what
//!   the ACLs let them read is shared by every reader who holds the same of the ACL entries the states it reads name
//!   (and one that doesn't read its reader at all by everyone): who reads the same, gets the same answer.
//! - **Read before** ([`Snapshots::read`]): the snapshot ids are read before the state the answer is worked out from
//!   is pinned, as [`crate::kept_answers::Mark`] is. A table only moves forward, so the answer then holds at least
//!   what its key names: ids older than the answer are safe (it may show a little more than its state), ids newer
//!   than the answer would be a leak (an answer from before a removal under the state after it). Never put an
//!   answer under ids read after it was worked out.
//! - **Aging out**: an episode past the scope's retention policy is gone with no table written. An answer is put
//!   with an expiry no later than its visibility state holds ([`expiry_for`]), worked out once and stored as it is
//!   (an absolute time, so a put made later doesn't push it on), and a store never answers one past its expiry.
//! - **Deletion**: a store holds copies of what memory showed. Every removal path purges the scope's answers
//!   ([`SharedAnswers::purge`], the prefix [`namespace_prefix`]), and every answer lives at most [`TTL`]. The
//!   purge hangs on the one place every removal is counted ([`crate::on_loss`], told by `memstore_core`'s loss
//!   count: a forget of an episode, a note's sentence or a fact, a retraction, a narrowed ACL, a version retired, a
//!   retention policy, an erasure, a purge of a namespace, an offboarding, an org deleted, the ledger rewritten,
//!   and every loss a build of main's state finds, aged out or made by another server): [`purge_on_loss`]. An
//!   answer worked out before a loss and put after its purge would be kept: [`put_unless_lost`] puts only while
//!   the scope's loss count hasn't moved since it was read, and purges again when it moved meanwhile.
//! - **The object store** ([`ObjectAnswers`]): one object per answer under `_answers/<key>` beside the catalog's
//!   system tables (where the writer lease, uploads and reports are kept: the bucket memory is already in, or the
//!   directory `serve --local` keeps it in), its expiry in its first line; a purge deletes the namespace's prefix,
//!   and [`ObjectAnswers::sweep`] deletes every answer older than [`TTL`] that no read came to.
//!
//! No caller reads or puts answers yet (Home's wiring does): the store a server installs ([`ObjectAnswers`]) and
//! the purges are in place.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Principal, Scope, Store};

/// The environment variable that picks the store: `off` (default), `memory` or `object`.
pub const ENV: &str = "AMPUP_MEMORY_SHARED_ANSWERS";

/// The longest an answer is kept: the backstop for a removal path that misses its purge.
pub const TTL: Duration = Duration::from_secs(24 * 3600);

/// The key's version: a change to what the key hashes, or to an answer's form, takes a new one.
pub const VERSION: &str = "v1";

/// A store of answers shared between servers.
#[async_trait::async_trait]
pub trait SharedAnswers: Send + Sync {
    /// The answer stored under `key`, unless there is none or it is past its time to live.
    async fn get(&self, key: &str) -> Result<Option<Bytes>>;
    /// Stores `bytes` under `key` until `until` (µs since the epoch, [`expiry_for`]), and never past [`TTL`] from
    /// now: an expiry already past stores nothing. The expiry is stored as given, never worked out again from the
    /// time of the write.
    async fn put(&self, key: &str, bytes: Bytes, until: i64) -> Result<()>;
    /// Removes every answer of scope namespace `namespace` (every key under [`namespace_prefix`]).
    async fn purge(&self, namespace: &str) -> Result<()>;
    /// Removes every answer of each scope namespace `which` holds true of: an org's and its teams' (`<ns>__…`), or
    /// every namespace's.
    async fn purge_where(&self, which: &(dyn for<'n> Fn(&'n str) -> bool + Sync)) -> Result<()>;
}

/// Where a process keeps shared answers, from [`ENV`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Memory,
    Object,
}

impl Mode {
    /// The mode [`ENV`] names: off when unset; an unknown value is off too, said once in the log.
    pub fn from_env() -> Mode {
        match std::env::var(ENV)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "off" => Mode::Off,
            "memory" => Mode::Memory,
            "object" => Mode::Object,
            other => {
                eprintln!("shared answers: {ENV}={other:?} is not off, memory or object: off");
                Mode::Off
            }
        }
    }
}

static HANDLE: OnceLock<Option<Arc<dyn SharedAnswers>>> = OnceLock::new();

/// This process's [`Mode`], read from [`ENV`] once.
pub fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(Mode::from_env)
}

/// This process's store of shared answers: none when [`ENV`] is off. `memory` is [`InProcess`]. `object` is the
/// store a server installs at start ([`install`], an [`ObjectAnswers`]); until one is, there is none (and a read
/// meanwhile doesn't settle that there never is).
pub fn handle() -> Option<Arc<dyn SharedAnswers>> {
    if mode() == Mode::Object {
        return HANDLE.get().cloned().flatten();
    }
    HANDLE
        .get_or_init(|| match mode() {
            Mode::Off | Mode::Object => None,
            Mode::Memory => {
                hold_runtime();
                crate::on_loss(purge_on_loss);
                Some(Arc::new(InProcess::new(IN_PROCESS_MAX)))
            }
        })
        .clone()
}

/// Installs this process's store (the object store, made where the memory's storage is known), before the first
/// [`handle`] in a mode other than `object`: from then on every loss counted purges it ([`purge_on_loss`]). An
/// error once a store is set.
pub fn install(store: Arc<dyn SharedAnswers>) -> Result<()> {
    HANDLE
        .set(Some(store))
        .map_err(|_| anyhow!("the shared answers store is set already"))?;
    hold_runtime();
    crate::on_loss(purge_on_loss);
    Ok(())
}

/// The runtime the store was set on: purges of losses counted off any runtime (a removal on a thread of its own)
/// run on it.
static RUNTIME: OnceLock<tokio::runtime::Handle> = OnceLock::new();

/// Keeps the runtime this is called on as [`RUNTIME`], when there is one.
fn hold_runtime() {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let _ = RUNTIME.set(rt);
    }
}

/// Installs an [`ObjectAnswers`] over `store` (a command's, which isn't renewed) when [`mode`] is `object`: what
/// the command removes is purged from the answers servers share ([`settled`] waits for it). Said in the log when
/// it can't be (a store is set already).
pub fn install_object_for(store: &Store) {
    if mode() != Mode::Object {
        return;
    }
    let store = Arc::new(store.clone());
    if let Err(e) = install(Arc::new(ObjectAnswers::new(move || store.clone()))) {
        eprintln!("shared answers: {e:#}");
    }
}

/// How many purges are under way or waiting to start ([`purge_on_loss`]).
static PURGES_OPEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Waits, at most `within`, until no purge is under way or waiting: a command's before it exits. Whether none is.
pub async fn settled(within: Duration) -> bool {
    let until = Instant::now() + within;
    loop {
        if PURGES_OPEN.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            return true;
        }
        if Instant::now() >= until {
            eprintln!(
                "shared answers: purges still under way after {}s: what they didn't reach goes within {}h",
                within.as_secs(),
                TTL.as_secs() / 3600
            );
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The namespaces a purge is waiting to start for: a loss while one waits needs no other.
static PURGES_DUE: LazyLock<Mutex<HashSet<(String, bool)>>> = LazyLock::new(Default::default);

/// How many times a failed purge is tried again before the answers are left to their time to live ([`TTL`]).
const PURGE_TRIES: u32 = 4;

/// How long after the memory state it was worked out from was read an answer may still be put ([`put_unless_lost`]):
/// past it, nothing is put, and a put under way is let go.
pub const PUT_WITHIN: Duration = Duration::from_secs(30);

/// How long after a loss its namespace is purged again ([`purge_on_loss`]): another server may read the state from
/// before it for as long as its cached tables may lag (`AMPUP_MEMORY_HARD_STALENESS_MS`, as the store reads it), and
/// put what it worked out from it within [`PUT_WITHIN`] of that read, after the first purge. Twice that: a put let go
/// at its deadline may still land.
pub fn purge_again_after() -> Duration {
    let stale = std::env::var("AMPUP_MEMORY_HARD_STALENESS_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(Duration::from_secs(60), Duration::from_millis);
    stale + 2 * PUT_WITHIN
}

/// The purges due again later ([`purge_again_after`]), by namespace and whether its teams too: when each is due,
/// the latest loss's.
static PURGES_LATER: LazyLock<Mutex<HashMap<(String, bool), Instant>>> =
    LazyLock::new(Default::default);

/// Told of every loss this process counts ([`crate::on_loss`]): purges the answers of namespace `ns` (and of every
/// namespace under it, when `under`; of every namespace, when `ns` is the system's, whose ledger an erasure
/// rewrote) from this process's store, in the background: on the runtime it is counted on, else the one the store
/// was set on ([`RUNTIME`]). A loss counted with neither leaves its answers to their time to live, said in the log.
/// Purged again [`purge_again_after`] later: a server that hasn't seen the loss yet may put an answer from before
/// it after the first purge, which no check on that server can refuse.
pub fn purge_on_loss(ns: &str, under: bool) {
    let Some(rt) = tokio::runtime::Handle::try_current()
        .ok()
        .or_else(|| RUNTIME.get().cloned())
    else {
        if HANDLE.get().cloned().flatten().is_some() {
            eprintln!(
                "shared answers: {ns} lost something off any runtime: its answers are not purged, and go within {}h",
                TTL.as_secs() / 3600
            );
        }
        return;
    };
    purge_now(&rt, ns, under);
    purge_later(&rt, ns, under);
}

/// [`purge_on_loss`]'s second purge, [`purge_again_after`] from the latest loss of `ns`: one pending for the
/// namespace is moved on rather than another started.
fn purge_later(rt: &tokio::runtime::Handle, ns: &str, under: bool) {
    if HANDLE.get().cloned().flatten().is_none() {
        return;
    }
    let due = (ns.to_string(), under);
    let at = Instant::now() + purge_again_after();
    if PURGES_LATER
        .lock()
        .unwrap()
        .insert(due.clone(), at)
        .is_some()
    {
        return;
    }
    let rt2 = rt.clone();
    rt.spawn(async move {
        loop {
            let wait = {
                let mut later = PURGES_LATER.lock().unwrap();
                match later.get(&due) {
                    None => return,
                    Some(at) if Instant::now() >= *at => {
                        later.remove(&due);
                        break;
                    }
                    Some(at) => *at,
                }
            };
            tokio::time::sleep_until(wait.into()).await;
        }
        purge_now(&rt2, &due.0, due.1);
    });
}

/// Purges `ns`'s answers (see [`purge_on_loss`]) now, in the background on `rt`.
fn purge_now(rt: &tokio::runtime::Handle, ns: &str, under: bool) {
    let Some(store) = HANDLE.get().cloned().flatten() else {
        return;
    };
    let due = (ns.to_string(), under);
    if !PURGES_DUE.lock().unwrap().insert(due.clone()) {
        return;
    }
    PURGES_OPEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    rt.spawn(async move {
        /// The purge counted open until it ends, however it ends.
        struct Open;
        impl Drop for Open {
            fn drop(&mut self) {
                PURGES_OPEN.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let _open = Open;
        // Taken off before the purge lists anything: a loss from here on purges again.
        PURGES_DUE.lock().unwrap().remove(&due);
        let (ns, under) = due;
        let team = format!("{ns}__");
        let mut wait = Duration::from_millis(200);
        for attempt in 1..=PURGE_TRIES {
            let purged = if ns == crate::SYSTEM_NS {
                store.purge_where(&|_| true).await
            } else if under {
                store
                    .purge_where(&|n| n == ns || n.starts_with(&team))
                    .await
            } else {
                store.purge(&ns).await
            };
            match purged {
                Ok(()) => return,
                Err(e) if attempt == PURGE_TRIES => eprintln!(
                    "ALERT shared answers: {ns}'s answers not purged after a loss ({attempt} tries): they go within {}h: {e:#}",
                    TTL.as_secs() / 3600
                ),
                Err(_) => {
                    tokio::time::sleep(wait).await;
                    wait *= 4;
                }
            }
        }
    });
}

/// The loss counts an answer of a scope is put against ([`put_unless_lost`]): its own namespace's, and the system's,
/// where an org deleted or a person erased is counted (and every namespace's answers purged, [`purge_on_loss`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Losses {
    scope: u64,
    system: u64,
}

impl Losses {
    /// Scope namespace `ns`'s counts now ([`crate::losses`]).
    pub fn read(ns: &str) -> Losses {
        Losses {
            scope: crate::losses(ns),
            system: crate::losses(crate::SYSTEM_NS),
        }
    }
}

/// Puts `bytes` under `key` in `store` until `until` ([`expiry_for`]), an answer of scope namespace `ns` worked out
/// from a state read at `read_at` and pinned after its loss counts read `losses` ([`Losses::read`]): not at all once
/// either count moved (a loss since, whose purge may be done already) or past [`PUT_WITHIN`] from `read_at` (the
/// delayed purge, [`purge_again_after`], counts on it), and with the namespace purged again when a count moved while
/// the answer was put. An expiry already past puts nothing.
pub async fn put_unless_lost(
    store: &dyn SharedAnswers,
    ns: &str,
    losses: Losses,
    read_at: Instant,
    key: &str,
    bytes: Bytes,
    until: i64,
) -> Result<()> {
    let left = PUT_WITHIN.saturating_sub(read_at.elapsed());
    if until <= crate::now_micros() || Losses::read(ns) != losses || left.is_zero() {
        return Ok(());
    }
    tokio::time::timeout(left, store.put(key, bytes, until))
        .await
        .map_err(|_| {
            anyhow!(
                "not put within {}s of reading its state",
                PUT_WITHIN.as_secs()
            )
        })??;
    if Losses::read(ns) != losses {
        store.purge(ns).await?;
    }
    Ok(())
}

/// The answers [`InProcess`] keeps at most when [`handle`] makes it.
const IN_PROCESS_MAX: usize = 2_000;

/// Answers kept in this process alone: what a server without a shared store has, and a stand-in for one.
pub struct InProcess {
    /// Each answer and its expiry (µs since the epoch).
    held: Mutex<HashMap<String, (Bytes, i64)>>,
    max: usize,
}

impl InProcess {
    /// Keeping at most `max` answers: past it, those past their time to live go, then those nearest to it.
    pub fn new(max: usize) -> InProcess {
        InProcess {
            held: Mutex::new(HashMap::new()),
            max,
        }
    }
}

#[async_trait::async_trait]
impl SharedAnswers for InProcess {
    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        let mut held = self.held.lock().unwrap();
        match held.get(key) {
            Some((b, until)) if crate::now_micros() < *until => Ok(Some(b.clone())),
            Some(_) => {
                held.remove(key);
                Ok(None)
            }
            None => Ok(None),
        }
    }

    async fn put(&self, key: &str, bytes: Bytes, until: i64) -> Result<()> {
        let now = crate::now_micros();
        let until = until.min(now + TTL.as_micros() as i64);
        if until <= now {
            return Ok(());
        }
        let mut held = self.held.lock().unwrap();
        if held.len() >= self.max && !held.contains_key(key) {
            held.retain(|_, (_, u)| now < *u);
            if held.len() >= self.max
                && let Some(first) = held
                    .iter()
                    .min_by_key(|(_, (_, u))| *u)
                    .map(|(k, _)| k.clone())
            {
                held.remove(&first);
            }
        }
        held.insert(key.to_string(), (bytes, until));
        Ok(())
    }

    async fn purge(&self, namespace: &str) -> Result<()> {
        let prefix = namespace_prefix(namespace);
        self.held
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&prefix));
        Ok(())
    }

    async fn purge_where(&self, which: &(dyn for<'n> Fn(&'n str) -> bool + Sync)) -> Result<()> {
        self.held
            .lock()
            .unwrap()
            .retain(|k, _| namespace_of(k).is_none_or(|ns| !which(ns)));
        Ok(())
    }
}

/// The scope namespace of key `key` ([`key`]): none for one not of this version's form.
fn namespace_of(key: &str) -> Option<&str> {
    key.strip_prefix(VERSION)?
        .strip_prefix('/')?
        .split_once('/')
        .map(|(ns, _)| ns)
}

/// Where answers are kept, beside the catalog's system tables.
const ANSWERS_DIR: &str = "_answers";
/// How long the place answers are kept is used before it is found again (fresh credentials), at most.
const PLACE_FOR: Duration = Duration::from_secs(600);
/// What an answer's object starts with: this, its expiry (µs since the epoch) and a line's end, then the answer.
const OBJECT_HEAD: &str = "answer-until ";
/// How often [`ObjectAnswers::sweep_every`] deletes the answers past [`TTL`].
pub const SWEEP_EVERY: Duration = Duration::from_secs(3600);

/// Answers kept in the object store memory is kept in: one object per answer, under `_answers/<key>` beside the
/// catalog's system tables ([`crate::server::writer::beside`]: the bucket the writer lease and reports are kept in,
/// or the local directory). Its first line is its expiry; a read past it finds none (and deletes it). A purge
/// deletes the namespace's prefix. Where the catalog keeps no such place, nothing is kept (and nothing found).
pub struct ObjectAnswers {
    /// The server's store now (it is renewed: after a deletion, on new credentials).
    store: Box<dyn Fn() -> Arc<Store> + Send + Sync>,
    /// The place found, for which store (by address), until when.
    place: tokio::sync::Mutex<Option<(usize, opendal::Operator, Instant)>>,
}

impl ObjectAnswers {
    /// Answers kept beside the catalog of whatever store `store` gives at the time.
    pub fn new(store: impl Fn() -> Arc<Store> + Send + Sync + 'static) -> ObjectAnswers {
        ObjectAnswers {
            store: Box::new(store),
            place: Default::default(),
        }
    }

    /// The place answers are kept, found again every [`PLACE_FOR`], before its credentials run out, for a store
    /// renewed, and after a failure; none where the catalog keeps no place beside its tables.
    async fn op(&self) -> Result<Option<opendal::Operator>> {
        let store = (self.store)();
        let id = Arc::as_ptr(&store) as usize;
        let mut p = self.place.lock().await;
        if let Some((i, op, until)) = p.as_ref()
            && *i == id
            && Instant::now() < *until
        {
            return Ok(Some(op.clone()));
        }
        let found = tokio::time::timeout(
            Duration::from_secs(30),
            crate::server::writer::beside(&store, ANSWERS_DIR),
        )
        .await
        .map_err(|_| anyhow!("finding where shared answers are kept took over 30s"))??;
        if found.is_none() {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                eprintln!(
                    "shared answers: this catalog keeps nothing beside its tables: no answer is shared"
                )
            });
        }
        *p = found
            .clone()
            .map(|(op, until)| (id, op, until.min(Instant::now() + PLACE_FOR)));
        Ok(found.map(|(op, _)| op))
    }

    /// After a failure: the place is found again (fresh credentials) next time.
    async fn lose_place(&self) {
        *self.place.lock().await = None;
    }

    /// `r`, the place forgotten when it failed.
    async fn checked<T>(&self, r: opendal::Result<T>) -> Result<T> {
        match r {
            Ok(t) => Ok(t),
            Err(e) => {
                self.lose_place().await;
                Err(e.into())
            }
        }
    }

    /// Deletes every answer older than [`TTL`]: those no read came to past their expiry. An answer's expiry is at
    /// most [`TTL`] after it was written, so none outlives its expiry by more than the sweeps' interval.
    pub async fn sweep(&self) -> Result<usize> {
        let Some(op) = self.op().await? else {
            return Ok(0);
        };
        let listed = op.list_with(&format!("{VERSION}/")).recursive(true).await;
        let entries = match listed {
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => return Ok(0),
            r => self.checked(r).await?,
        };
        let before = opendal::raw::Timestamp::from_second(
            crate::now_micros() / 1_000_000 - TTL.as_secs() as i64,
        )?;
        let mut gone = 0;
        for e in entries {
            if e.path().ends_with('/') {
                continue;
            }
            let written = match e.metadata().last_modified() {
                Some(t) => Some(t),
                None => op.stat(e.path()).await.ok().and_then(|m| m.last_modified()),
            };
            if written.is_some_and(|t| t < before) {
                match op.delete(e.path()).await {
                    Ok(()) => gone += 1,
                    Err(err) if err.kind() == opendal::ErrorKind::NotFound => {}
                    Err(err) => eprintln!("shared answers: {} not swept: {err}", e.path()),
                }
            }
        }
        Ok(gone)
    }

    /// [`ObjectAnswers::sweep`] every `every`, for as long as the process runs.
    pub async fn sweep_every(self: Arc<Self>, every: Duration) {
        loop {
            match self.sweep().await {
                Ok(0) => {}
                Ok(n) => eprintln!("shared answers: swept {n} past their time to live"),
                Err(e) => eprintln!("shared answers: sweep failed: {e:#}"),
            }
            tokio::time::sleep(every).await;
        }
    }
}

/// An answer's object: its expiry, then the answer.
fn object_of(until: i64, bytes: &[u8]) -> Vec<u8> {
    let mut out = format!("{OBJECT_HEAD}{until}\n").into_bytes();
    out.extend_from_slice(bytes);
    out
}

/// An object's expiry and answer: none for one not of [`object_of`]'s form.
fn parse_object(b: &Bytes) -> Option<(i64, Bytes)> {
    let end = b.iter().position(|c| *c == b'\n')?;
    let until = std::str::from_utf8(&b[..end])
        .ok()?
        .strip_prefix(OBJECT_HEAD)?
        .parse()
        .ok()?;
    Some((until, b.slice(end + 1..)))
}

#[async_trait::async_trait]
impl SharedAnswers for ObjectAnswers {
    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        let Some(op) = self.op().await? else {
            return Ok(None);
        };
        let read = match op.read(key).await {
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => return Ok(None),
            r => self.checked(r).await?.to_bytes(),
        };
        match parse_object(&read) {
            Some((until, answer)) if crate::now_micros() < until => Ok(Some(answer)),
            _ => {
                // Past its time to live (or not an answer's form): never answered, and not kept either.
                if let Err(e) = op.delete(key).await
                    && e.kind() != opendal::ErrorKind::NotFound
                {
                    eprintln!("shared answers: {key} past its time not deleted: {e}");
                }
                Ok(None)
            }
        }
    }

    async fn put(&self, key: &str, bytes: Bytes, until: i64) -> Result<()> {
        let Some(op) = self.op().await? else {
            return Ok(());
        };
        // The cap on how long an answer lives is taken at the write; the expiry given is kept as it is.
        let now = crate::now_micros();
        let until = until.min(now + TTL.as_micros() as i64);
        if until <= now {
            return Ok(());
        }
        let r = op.write(key, object_of(until, &bytes)).await.map(|_| ());
        self.checked(r).await
    }

    async fn purge(&self, namespace: &str) -> Result<()> {
        let Some(op) = self.op().await? else {
            return Ok(());
        };
        match op
            .delete_with(&namespace_prefix(namespace))
            .recursive(true)
            .await
        {
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => Ok(()),
            r => self.checked(r).await,
        }
    }

    async fn purge_where(&self, which: &(dyn for<'n> Fn(&'n str) -> bool + Sync)) -> Result<()> {
        let Some(op) = self.op().await? else {
            return Ok(());
        };
        let root = format!("{VERSION}/");
        let entries = match op.list(&root).await {
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => return Ok(()),
            r => self.checked(r).await?,
        };
        for e in entries {
            let Some(ns) = e
                .path()
                .strip_prefix(&root)
                .and_then(|r| r.strip_suffix('/'))
                .filter(|ns| !ns.is_empty() && !ns.contains('/'))
            else {
                continue;
            };
            if which(ns) {
                self.purge(ns).await?;
            }
        }
        Ok(())
    }
}

/// The prefix of every key of scope namespace `namespace`, ending in `/` so one namespace's prefix is never
/// another's (`memory_org_a/` is not a prefix of `memory_org_ab/...`).
pub fn namespace_prefix(namespace: &str) -> String {
    format!("{VERSION}/{namespace}/")
}

/// Where a table a part reads lives: the scope's own namespace, or the catalog's system namespace
/// ([`crate::SYSTEM_NS`]: the ledger and the directory, shared by every scope).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum In {
    Scope,
    System,
}

/// A table a part reads: where, and its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Table(pub In, pub &'static str);

impl Table {
    /// The table's namespace when `scope` is read.
    pub fn namespace(&self, scope: &Scope) -> String {
        match self.0 {
            In::Scope => scope.namespace(),
            In::System => crate::SYSTEM_NS.to_string(),
        }
    }
}

/// The tables every visibility state is built from ([`crate::Store::lagging_visibility`]): the ledger (which
/// commits are visible on the branch; labelled by the scope's own rows, as a state is kept while they are the same), the episodes (their ACLs, retention, documents), quotes, schemas, closures,
/// retractions (deletes, forgets, withdrawals), the retention policy and the governance decisions. Every part reads
/// memory through such a state, so every part's key holds them.
pub const VIS: [Table; 8] = [
    Table(In::System, crate::LEDGER),
    Table(In::Scope, crate::EPISODES),
    Table(In::Scope, crate::QUOTES),
    Table(In::Scope, crate::SCHEMAS),
    Table(In::Scope, crate::CLOSURES),
    Table(In::Scope, crate::RETRACTIONS),
    Table(In::Scope, crate::RETENTION),
    Table(In::Scope, crate::governance::TABLE),
];
const FACTS: Table = Table(In::Scope, crate::FACTS);
const AGGREGATES: Table = Table(In::Scope, crate::AGGREGATES);
const EXTRACTIONS: Table = Table(In::Scope, crate::EXTRACTIONS);
const QA_LOG: Table = Table(In::Scope, crate::QA_LOG);
/// One table for every org, labelled by its snapshot id as this server's fold read it: it moves with any org's
/// membership or settings change, which is rare beside commits, and which org's rows a part's answer turns on (its
/// admins, who shares, a superuser's standing) isn't settled per part, so it isn't narrowed to the scope's org.
const DIRECTORY: Table = Table(In::System, crate::DIRECTORY);

/// [`VIS`] and every other table a part that reads facts may reach: the facts, the summaries (`aggregates`), the
/// extraction records, the answer log and the directory. One list for all of them: a table listed and not read
/// costs only how often an answer is found again (each is written through the ledger, already in every key); one
/// read and not listed is a leak.
const VIS_AND_READS: [Table; 13] = [
    VIS[0],
    VIS[1],
    VIS[2],
    VIS[3],
    VIS[4],
    VIS[5],
    VIS[6],
    VIS[7],
    FACTS,
    AGGREGATES,
    EXTRACTIONS,
    QA_LOG,
    DIRECTORY,
];

/// The tables each of Home's parts reads (`/browse {"op": "home"}`, [`crate::server`]'s `home`), by part name as
/// Home names them: what its key must hold. Derived by following each part's op to every table read beneath it
/// (`Store::rows`, `side_rows`, the facts plan, `governance_rows`, the answer log, the directory); where a path was
/// not followed to its end, the table is listed. A table missing here is a leak: the part's answer from before a
/// change to it would be found after.
///
/// Every part reads through a visibility state ([`VIS`]). Beyond it, what each was followed to:
/// - `counts` (`ls /`, the root's counts): the facts (entities, notes), the answer log (the advice listed, through
///   the sessions' evidence), the directory (an org's evidence bar);
/// - `week` (`facts` twice, `advice_usage`, `ls sources`): the facts, the answer log (advice served, sessions'
///   evidence), the directory;
/// - `lessons` (`lessons {count: true}`): the facts (the advice listed), the answer log (sessions, outcomes,
///   recalls), the directory;
/// - `activity` (`/admin activity`): the answer log, read through main's view (the facts), the directory (who is an
///   admin, whether the org shows its people's activity);
/// - `proposals` (`/admin list_proposals {count: true}`): the governance table and the ledger (in [`VIS`]), the facts
///   (each pending proposal's facts), those proposals' branches' states (the same tables), the directory;
/// - `conflicts` (`/admin list_conflicts {mine: true}`): the entities' owners (governance, in [`VIS`]), the facts,
///   the directory;
/// - `dream` (`/admin dream_decisions`): the dream's records and reviews (episodes, their bodies), the facts they
///   rest on, the answer log (each decision's reason), the directory (admins, how many people share);
/// - `branches` (`branches {build: false}`): the ledger's branch heads and each built branch's state, nothing else;
/// - `schema`: main's schema, from its state alone.
///
/// Those that read facts are keyed on [`VIS_AND_READS`]: no path followed reached the summaries or the extraction
/// records, but not every path beneath the fact reads was followed to its end, so both are listed. Listed by none:
/// `aggregate_requests`, `feedback` (search and cards count votes), `pins`, `workspace_snapshots`, and the system's
/// installations, key usage, usage hours and audit log. Every read is of the scope read, or of the system's tables:
/// no part reads another scope.
pub const PART_TABLES: [(&str, &[Table]); 9] = [
    ("counts", &VIS_AND_READS),
    ("week", &VIS_AND_READS),
    ("lessons", &VIS_AND_READS),
    ("branches", &VIS),
    ("activity", &VIS_AND_READS),
    ("proposals", &VIS_AND_READS),
    ("conflicts", &VIS_AND_READS),
    ("dream", &VIS_AND_READS),
    ("schema", &VIS),
];

/// The tables Home's part `part` reads ([`PART_TABLES`]); none for a part not listed (it has no key).
pub fn part_tables(part: &str) -> Option<&'static [Table]> {
    PART_TABLES
        .iter()
        .find(|(p, _)| *p == part)
        .map(|(_, t)| *t)
}

/// What some tables of one scope hold, each named by a label, read at once: one read per request, for all its parts'
/// keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshots {
    /// By `<namespace>.<table>`: the table's label ([`Snapshots::read`]).
    ids: HashMap<String, String>,
}

impl Snapshots {
    /// The labels of `tables` in `scope`, as this server's next read would read them: a table's snapshot id, as this
    /// server holds it or from the catalog's metadata where it holds none ([`Store::snapshot_id`]: no data file is
    /// read), or `-` where it doesn't exist or has none yet. The ledger, one table for every scope, is labelled by
    /// `scope`'s own rows in it alone ([`Store::scope_ledger_label`]): its snapshot id moves with any scope's commit,
    /// several times a minute, and a key holding it would almost never be found again. Read before the state an
    /// answer is worked out from is pinned (see the module's doc).
    pub async fn read(store: &Store, scope: &Scope, tables: &[Table]) -> Result<Snapshots> {
        let mut tables = tables.to_vec();
        tables.sort();
        tables.dedup();
        let got = futures::future::try_join_all(tables.iter().map(|t| async move {
            let ns = t.namespace(scope);
            let label = match *t {
                Table(In::System, crate::LEDGER) => format!(
                    "rows of {}: {}",
                    scope.namespace(),
                    store.scope_ledger_label(&scope.namespace()).await?
                ),
                _ => store
                    .snapshot_id(&ns, t.1)
                    .await?
                    // A table with no snapshot has a marker no id can be.
                    .map_or_else(|| "-".to_string(), |id| id.to_string()),
            };
            anyhow::Ok((format!("{ns}.{}", t.1), label))
        }))
        .await?;
        Ok(Snapshots {
            ids: got.into_iter().collect(),
        })
    }

    /// The SHA-256 of what `tables` (each with its namespace in `scope`, sorted) hold, as read, after `head`. An
    /// error when one of them was not read: never a label of fewer tables than asked.
    fn state(&self, scope: &Scope, tables: &[Table], head: &str) -> Result<String> {
        let mut names: Vec<String> = tables
            .iter()
            .map(|t| format!("{}.{}", t.namespace(scope), t.1))
            .collect();
        names.sort();
        names.dedup();
        let mut state = Sha256::new();
        state.update(head.as_bytes());
        for name in &names {
            let label = self
                .ids
                .get(name)
                .ok_or_else(|| anyhow!("no snapshot read for {name}"))?;
            state.update(format!("{name}={label}\n").as_bytes());
        }
        Ok(crate::deployment::hex(&state.finalize()))
    }
}

/// A label of what `tables` of `scope` hold, as this server's next read would read them ([`Snapshots::read`]): the
/// same on every server at the same memory state, and another after any write to one of them, a removal included.
/// Other scopes' commits leave it as it is (the ledger is labelled by `scope`'s own rows). Read before the state
/// anything labelled by it is worked out from.
pub async fn scope_state_label(store: &Store, scope: &Scope, tables: &[Table]) -> Result<String> {
    Snapshots::read(store, scope, tables)
        .await?
        .state(scope, tables, "")
}

/// The hour `at` (µs since the epoch) falls in: the key's time, as Home's week is counted back from its start.
pub fn hour_of(at: i64) -> i64 {
    at.div_euclid(3_600_000_000)
}

/// The key of part `part`'s answer for reader class `class` in `scope`, at the state `snapshots` names in hour
/// `hour` ([`hour_of`]): `v1/<namespace>/<part>/<class>/<state>`, `<class>` the SHA-256 of `class` and `<state>`
/// that of each table `tables` names (sorted, with its namespace) and its label ([`Snapshots::read`]), and the hour. An error when
/// `snapshots` lacks one of `tables`: a key is never made without every table the part reads.
pub fn key(
    scope: &Scope,
    part: &str,
    class: &str,
    tables: &[Table],
    snapshots: &Snapshots,
    hour: i64,
) -> Result<String> {
    if part.is_empty() || part.contains('/') {
        return Err(anyhow!("a part's name is a word: {part:?}"));
    }
    let state = snapshots.state(scope, tables, &format!("{VERSION}\n{part}\nhour={hour}\n"))?;
    Ok(format!(
        "{}{part}/{}/{state}",
        namespace_prefix(&scope.namespace()),
        crate::deployment::hex(&Sha256::digest(class.as_bytes())),
    ))
}

/// [`key`] for one of Home's parts, its tables from [`PART_TABLES`]: an error for a part not listed there.
pub fn part_key(
    scope: &Scope,
    part: &str,
    class: &str,
    snapshots: &Snapshots,
    hour: i64,
) -> Result<String> {
    let tables = part_tables(part).ok_or_else(|| anyhow!("no tables listed for part {part:?}"))?;
    key(scope, part, class, tables, snapshots, hour)
}

/// Who an answer is for, as a string the key hashes: the reader exactly, as a kept answer's key names them
/// ([`crate::kept_answers::reader_key`]: who, and every token they read with), so no answer is shared between
/// readers. Written as JSON: a reader's groups come from their IdP and aren't checked as an ACL's entries are, so no
/// separator could tell a group `a,group:b` from groups `a` and `b`. A caller whose answer also turns on how the
/// reader signed in or what the directory lets them read (Home's admin parts) appends that, as Home's own key does.
/// [`class_for`] is the class of one of Home's parts, which may be wider.
pub fn reader_class(who: &Principal) -> String {
    let mut tokens = who.tokens().to_vec();
    tokens.sort();
    json!([who.user(), tokens]).to_string()
}

/// The environment variable that lets readers share answers ([`class_for`]): `on`, or `off` (the default: every
/// answer is one reader's).
pub const CLASSES_ENV: &str = "AMPUP_MEMORY_SHARED_ANSWERS_CLASSES";

/// Whether readers may share answers ([`CLASSES_ENV`]), read once: off unless it says `on` (or `true`, `1`).
pub fn classes_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = std::env::var(CLASSES_ENV).unwrap_or_default();
        match v.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "1" => true,
            "" | "off" | "false" | "0" => false,
            other => {
                eprintln!("shared answers: {CLASSES_ENV}={other:?} is not on or off: off");
                false
            }
        }
    })
}

/// Who may share a part's answer ([`sharing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sharing {
    /// Every reader of the scope: the answer reads nothing that turns on its reader.
    Everyone,
    /// Every reader who reads the same of each visibility state the answer reads ([`crate::Vis::reader_entries`]).
    Visible,
    /// The reader alone ([`reader_class`]).
    Reader,
}

/// Who may share the answer of Home's part `part`, found by following each part's op to everything it reads of its
/// reader. The proof for [`Sharing::Visible`]: a part's answer is a function of the states it reads and of its
/// reader, and the reader is read only through the episodes each state lets them read ([`crate::Vis`]'s `seen`, the
/// OR of the ACL index's bitmaps of their tokens). A token no episode of a state names adds nothing to that OR, so
/// the reader's tokens that some episode names ([`crate::auth::AclIndex::matched`], with the token of a reader of
/// everything) decide it: two readers with the same ones read the same episodes, facts and documents of the state,
/// and get the same answer. In particular `*` and `user:<id>`, in every reader's tokens, count only where an ACL of
/// the state names them: a reader no ACL names by their id shares with their colleagues of the same groups, one an
/// ACL names has a class of their own.
///
/// - `schema`: how many types main's schema declares, the same for every reader of the scope ([`Sharing::Everyone`]).
/// - `branches` (`browse {op: "branches"}`): each branch's compiled skills the reader may read, through
///   `Session::documents` (`Vis::version_at`, `Vis::can_see_episode`), only `seen` ([`Sharing::Visible`], of main's
///   state and every other branch's it reads: [`class_for`]).
/// - Every other part reads its reader by who they are, beyond what the ACLs grant ([`Sharing::Reader`]):
///   - `counts`: the sessions folder counts the sessions whose source names the reader as author (`browse::filed`),
///     whatever their ACL (one shared with a team is the author's alone there), and the advice their own space's
///     (`advice::Space::mine`);
///   - `week`: the advice served counts the sessions the reader asked (`advice::usage`, the answer log's `asker`,
///     which no ACL names), and their own notes;
///   - `lessons`: the reader's own lessons and sessions (`lessons::run`, `me`);
///   - `conflicts`: those on the entities the reader owns (`conflict_ops`, the owners against `me`);
///   - `proposals` (those waiting on the reader), `dream` and `activity` (an org's admins): who they are and their
///     standing, as Home's own key has them.
pub fn sharing(part: &str) -> Sharing {
    match part {
        "schema" => Sharing::Everyone,
        "branches" => Sharing::Visible,
        _ => Sharing::Reader,
    }
}

/// The class of Home's part `part` for reader `who` in `scope`, as the key ([`part_key`]) takes it: with
/// [`classes_on`], who may share it ([`sharing`]); else, and for a part each reader has their own of,
/// [`reader_class`] followed by `standing` (what else the answer turns on of the reader: how they signed in,
/// whether they read everyone's sessions, what the directory lets them read, as Home's key has them).
///
/// A [`Sharing::Visible`] class is of the states the answer reads: main's as it is now and every other branch's
/// built here, as `branches` pins them, written as JSON. An ACL entry holds no `,` (`validate_acl_entry`) and a
/// branch's name no `=` or newline (`Store::make_branch`), but JSON keeps the class unambiguous whatever they allow.
/// Worked out before the answer (for the get) and again after it (for the put): put only when both are the same
/// and name every branch the answer counts skills on, so the class is of every state the answer read (a branch's
/// state built while it was worked out moves it). A branch not built here is left out, so a server holding other
/// branches' states than the answer's has another class and shares nothing. One holding an older state of the same
/// branches may count fewer of a reader's tokens, never more: their tokens are then a superset of the answer's
/// reader's on every state it read, so the answer may show them less than they read, never more.
pub async fn class_for(
    store: &Store,
    scope: &Scope,
    part: &str,
    who: &Principal,
    standing: &str,
) -> Result<String> {
    let sharing = match classes_on() {
        true => sharing(part),
        false => Sharing::Reader,
    };
    Ok(match sharing {
        Sharing::Reader => format!("reader\n{}\n{standing}", reader_class(who)),
        Sharing::Everyone => "everyone".to_string(),
        Sharing::Visible => {
            let mut branches: Vec<String> =
                store.branch_heads_held(scope).await?.into_keys().collect();
            branches.retain(|b| b != crate::MAIN);
            branches.sort();
            let main = store.lagging_visibility(scope, crate::MAIN).await?;
            let others = futures::future::try_join_all(
                branches.iter().map(|b| store.pin_if_built(scope, b)),
            )
            .await?;
            let mut states = vec![json!([crate::MAIN, main.reader_entries(who)])];
            for (b, s) in branches.iter().zip(others) {
                // A branch not built is read by no answer: none of its tokens counts.
                if let Some(s) = s {
                    states.push(json!([b, s.vis().reader_entries(who)]));
                }
            }
            format!("visible\n{}", Value::Array(states))
        }
    })
}

/// Until when an answer worked out from visibility state `vis` may be kept (µs since the epoch): at most [`TTL`]
/// from now, and never past when the next of its episodes ages out ([`crate::Vis::fresh_until`]), which writes no
/// table to move the key. Worked out once for every part of one answer and stored as it is: an expiry worked out
/// again at each part's write would slide past the episode's ageing out by however long the earlier writes took.
/// Not later than now: keep none.
pub fn expiry_for(vis: &crate::Vis) -> i64 {
    let cap = crate::now_micros() + TTL.as_micros() as i64;
    vis.fresh_until().map_or(cap, |until| until.min(cap))
}
