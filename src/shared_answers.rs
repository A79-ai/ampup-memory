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
//!   is for ([`reader_class`]): never a name in an object's path.
//! - **Read before** ([`Snapshots::read`]): the snapshot ids are read before the state the answer is worked out from
//!   is pinned, as [`crate::kept_answers::Mark`] is. A table only moves forward, so the answer then holds at least
//!   what its key names: ids older than the answer are safe (it may show a little more than its state), ids newer
//!   than the answer would be a leak (an answer from before a removal under the state after it). Never put an
//!   answer under ids read after it was worked out.
//! - **Aging out**: an episode past the scope's retention policy is gone with no table written. An answer is put
//!   with a time to live no longer than its visibility state holds ([`ttl_for`]), and a store never answers one
//!   past its time to live.
//! - **Deletion**: a store holds copies of what memory showed. Every removal path purges the scope's answers
//!   ([`SharedAnswers::purge`], the prefix [`namespace_prefix`]), and every answer lives at most [`TTL`].
//!
//! No caller uses this yet: the contract the shared store, Home's wiring and the reader classes are built on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use bytes::Bytes;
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
    /// Stores `bytes` under `key` for at most `ttl` (and never past [`TTL`]).
    async fn put(&self, key: &str, bytes: Bytes, ttl: Duration) -> Result<()>;
    /// Removes every answer of scope namespace `namespace` (every key under [`namespace_prefix`]).
    async fn purge(&self, namespace: &str) -> Result<()>;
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

/// This process's store of shared answers: none when [`ENV`] is off. `memory` is [`InProcess`]. `object` is the
/// store a server installs at start ([`install`]); until one is, there is none.
pub fn handle() -> Option<Arc<dyn SharedAnswers>> {
    HANDLE
        .get_or_init(|| match Mode::from_env() {
            Mode::Off => None,
            Mode::Memory => Some(Arc::new(InProcess::new(IN_PROCESS_MAX))),
            Mode::Object => {
                eprintln!(
                    "shared answers: {ENV}=object, but the object store is not built yet: off"
                );
                None
            }
        })
        .clone()
}

/// Installs this process's store (the object store, made where the memory's storage is known), before the first
/// [`handle`]. An error once a store is set, or [`handle`] was read first.
pub fn install(store: Arc<dyn SharedAnswers>) -> Result<()> {
    HANDLE
        .set(Some(store))
        .map_err(|_| anyhow!("the shared answers store is set already"))
}

/// The answers [`InProcess`] keeps at most when [`handle`] makes it.
const IN_PROCESS_MAX: usize = 2_000;

/// Answers kept in this process alone: what a server without a shared store has, and a stand-in for one.
pub struct InProcess {
    held: Mutex<HashMap<String, (Bytes, Instant)>>,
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
            Some((b, until)) if Instant::now() < *until => Ok(Some(b.clone())),
            Some(_) => {
                held.remove(key);
                Ok(None)
            }
            None => Ok(None),
        }
    }

    async fn put(&self, key: &str, bytes: Bytes, ttl: Duration) -> Result<()> {
        let until = Instant::now() + ttl.min(TTL);
        let mut held = self.held.lock().unwrap();
        if held.len() >= self.max && !held.contains_key(key) {
            let now = Instant::now();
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
/// - `proposals` (`/admin list_proposals {built: true}`): the governance table and the ledger (in [`VIS`]), the facts
///   (each proposal's facts), every branch's state (the same tables), the directory;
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

/// Who an answer is for, as a string the key hashes: for now the reader exactly, as a kept answer's key names them
/// ([`crate::kept_answers::reader_key`]: who, and every group they read as), so no answer is shared between readers.
/// A caller whose answer also turns on how the reader signed in or what the directory lets them read (Home's admin
/// parts) appends that, as Home's own key does.
pub fn reader_class(who: &Principal) -> String {
    crate::kept_answers::reader_key(who)
}

/// How long an answer worked out from visibility state `vis` may be kept: at most [`TTL`], and never past when the
/// next of its episodes ages out ([`crate::Vis::fresh_until`]), which writes no table to move the key. Zero: keep
/// none.
pub fn ttl_for(vis: &crate::Vis) -> Duration {
    match vis.fresh_until() {
        None => TTL,
        Some(until) => {
            let left = until.saturating_sub(crate::now_micros()).max(0) as u64;
            Duration::from_micros(left).min(TTL)
        }
    }
}
