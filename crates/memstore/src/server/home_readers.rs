//! Who opened Studio's Home lately, written down ([`crate::recent_readers`]) so a server that just started works
//! their Home out before it says it is ready ([`prime_readers`], from the warm-up): their first visit after a deploy
//! is answered from it at once, as a return visit is.
//!
//! - **Written down.** Each Home ask on main notes its reader ([`seen`]): who they are and how they signed in, as the
//!   ask had them ([`ReadsAs`]): not their groups, worked out again when they are read. Only a person's own sign-in (or
//!   a local server's one caller), never a superuser's, and only when the groups the ask held are those a warm-up
//!   would work out for them: a key's, a platform's or a recorder's is never written, nor an operator's (whose reads
//!   are no org's to record), nor anything that signs someone in. A super admin's own sign-in is written as theirs,
//!   saying they signed in as one; a warm-up reads all of the scope as them ([`principal_of`]) only while the server
//!   it runs on lists them as one too, and otherwise as the person they sign in as there. Written by this server every
//!   [`flush_every`] at most, at shutdown, and a reader already written only once [`WRITTEN_FOR`] has passed: not a
//!   write per read. How many reads it didn't write down, and why, it logs with each write. Every write ([`store_readers`]) merges with what other servers wrote, keeps only
//!   readers who still read the scope (left, disabled or aged-out ones go), and checks the file again after it.
//! - **Their reads.** Beside each reader, the other Studio reads they made on main that answer from a kept answer
//!   (the listings, the Team page's counts by source and a schema type's records with their facts, the advice list
//!   and page, the lessons, what each source taught, the Skills list, Get started's landing, and an admin's Traces,
//!   its Overview and Not answered), as they asked them ([`read`], [`admin_read`], [`replayable`]), in fixed shapes
//!   alone: never a name, a key, a cursor or a path into memory. What the sources taught asked by prefixes that name a repo or a channel (the console's Sources
//!   page) is held by this server alone ([`named_sources`]), never written, and made again only after a loss. An admin's read is made again through `/admin`, as they are signed in there, which checks
//!   again that they may make it. The dream's decisions and the conflicts count need no record: Home's parts read
//!   them through the same kept answers, under the same reader, so a primed Home primes them.
//! - **Primed.** At start, each scope's readers who still read it as they did (the directory still gives them the
//!   scope, they aren't disabled) have their Home, their count and list of proposals and those reads worked out, as they ask
//!   them, [`prime_at_once`] readers at a time: every reader's Home first, then their other reads, and their listings
//!   of one type's entities (the costliest) last. After all of it, in the background (`/ready` never waits for them),
//!   one at a time, their reads of the whole answer log (Traces' Overview, [`prime_whole_log`]), at most
//!   [`WHOLE_LOG_PRIMES`] on a server. A scope with readers has its skills' summaries read beside them.
//!   The scopes the server is for (its served scope, and on an org's own cell that org and its teams, one with
//!   readers written down even when nothing was written to it lately) are warmed first and primed as soon as their
//!   Home is, before `/ready`, up to its bound. Every other scope's priming shares
//!   one deadline ([`prime_deadline`]): at most [`prime_budget`] after the warm-up began, and never past half the
//!   warm-up's bound on `/ready`; what is left goes on in the background. Those not written down any more (they
//!   left, or are disabled) are taken out of the file then.
//! - **Made again ahead.** While a reader's Home is worked out ahead (they asked for it, or were primed, in the last
//!   half hour: [`home::watched_users`]), their reads beside it (but those of the whole answer log, kept however old
//!   and worked out again as they are read), and their Home's week, are made again every few
//!   minutes ([`reads_ahead`]), from the file as above, one reader at a time across the server and behind the reads
//!   someone waits on, and kept as worked out ahead ([`crate::kept_answers::ahead`]): a visit is answered from them
//!   without starting any work in the background. Their numbers then lag what was added since by at most the loop's
//!   round (a few minutes); nothing taken away is ever answered.
//! - **Kept watched.** While the file lists a reader who still reads the scope as they did, their Home is kept
//!   watched ([`keep_warm`], [`home::listed`]): past the half hour above, it is worked out again only when their ask
//!   couldn't be answered from the one kept, or it grew old, not every few minutes; their other reads are left to
//!   their kept answers, until memory loses something: every answer kept before a loss is gone, and their other
//!   reads are made again at once ([`after_loss`]), as the warm-up makes them, not at their next visit. One the file
//!   no longer lists is let go.
//! - **Never another's.** A Home worked out here is kept under its reader's key (who they are, every group they read
//!   as now, how they signed in, and their standing as the directory says now), as every Home worked out ahead is:
//!   only an ask whose own key is the same is answered from it. Their other reads are made as the reader, through
//!   the request's own code, and kept by it under that reader's key as when they ask. A reader whose sign-in, groups
//!   or standing changed since they were written down has another key, so their ask works its answer out as if none
//!   was primed.

use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};

use super::*;
use crate::recent_readers::RecentReader;

/// How long after a reader was written this server writes them again (their last read moved on).
const WRITTEN_FOR: Duration = Duration::from_secs(3600);

/// How often this server writes the readers it saw (`AMPUP_MEMORY_HOME_READERS_SECS`, default 60).
fn flush_every() -> Duration {
    Duration::from_secs(
        std::env::var("AMPUP_MEMORY_HOME_READERS_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|s| *s > 0)
            .unwrap_or(60),
    )
}

/// How many readers' Homes the warm-up works out at once (`AMPUP_MEMORY_PRIME_AT_ONCE`, default 2; 0: none). Each
/// one's parts hold what they work out while they are worked out: four at once on a large org's server took a GB or
/// more each over what the warm-up holds after (each then had its own copy of the answer log's sessions, for its
/// lessons, its advice and its activity, which it now shares: [`crate::qa_log::list`]), and a 12 GiB server past its
/// limit before it was ready. However many readers there are, only this many are worked out at a time: the rest wait
/// their turn.
fn prime_at_once() -> usize {
    std::env::var("AMPUP_MEMORY_PRIME_AT_ONCE")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(2)
}

/// How long the warm-up works readers' Homes out, every scope's together (`AMPUP_MEMORY_PRIME_SECS`, default 60).
/// Those not done by then go on in the background, and later scopes' readers aren't primed.
fn prime_budget() -> Duration {
    Duration::from_secs(
        std::env::var("AMPUP_MEMORY_PRIME_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(60),
    )
}

/// When the warm-up that began at `began` stops priming: [`prime_budget`] after it, and no later than half of
/// `ready_within` (the warm-up's bound on `/ready`), so the scopes warmed after priming still have their time.
pub(super) fn prime_deadline(began: Instant, ready_within: Duration) -> tokio::time::Instant {
    tokio::time::Instant::from_std(began + prime_budget().min(ready_within / 2))
}

/// How a reader read, as written down: their sign-in alone, never a credential. Not the groups they read as, nor
/// whether they read as a superuser: [`reader_of`] works their groups out again from the closures and the org as they
/// are when it reads them ([`principal_of`]), and no superuser is written down at all. Every field of the sign-in is
/// kept because each is part of the key a Home is kept under (`{via:?}` in its standing), and the directory's check
/// of what they read turns on its kind, orgs, groups, provider and email: without one, nothing primed would ever
/// match their ask.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadsAs {
    sign_in: SignedIn,
}

/// A person's sign-in ([`SignIn`]) without anything a key, a platform or a recorder signs in with: those aren't
/// written down.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedIn {
    person: bool,
    orgs: Option<std::collections::BTreeSet<String>>,
    groups: Vec<String>,
    verified_email: bool,
    auth0: bool,
    auth0_org: Option<String>,
    mfa: bool,
    unverified: Option<String>,
    local_admin: Option<String>,
    read_only: bool,
    /// They signed in as a super admin (`AMPUP_MEMORY_SUPER_ADMINS`). Read back only while the server reading it lists
    /// them as one too ([`SignedIn::sign_in`]): what is written here never makes anyone one. Not written when false, so
    /// everyone else's sign-in reads as before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    super_admin: bool,
}

impl SignedIn {
    /// `via` as written down: none for a sign-in that isn't a person's own (a key, a platform's or its tenant's, a
    /// provisioner's, a recorder's, an operator's), or a local server's one caller.
    fn of(via: &SignIn) -> Option<SignedIn> {
        let SignIn {
            person,
            orgs,
            groups,
            verified_email,
            key,
            auth0,
            auth0_org,
            mfa,
            unverified,
            operator,
            super_admin,
            recorded,
            local_admin,
            provisioner,
            platform,
            tenant,
            read_only,
            held,
        } = via.clone();
        if key.is_some()
            || held.is_some()
            || provisioner.is_some()
            || platform.is_some()
            || tenant.is_some()
            || recorded
            || operator
            || !(person || local_admin.is_some())
        {
            return None;
        }
        Some(SignedIn {
            person,
            orgs,
            groups,
            verified_email,
            auth0,
            auth0_org,
            mfa,
            unverified,
            local_admin,
            read_only,
            super_admin,
        })
    }

    /// `user`'s sign-in as written down, a super admin's only while this server lists `user` as one.
    fn sign_in(&self, user: &str) -> SignIn {
        SignIn {
            person: self.person,
            orgs: self.orgs.clone(),
            groups: self.groups.clone(),
            verified_email: self.verified_email,
            key: None,
            auth0: self.auth0,
            auth0_org: self.auth0_org.clone(),
            mfa: self.mfa,
            unverified: self.unverified.clone(),
            operator: false,
            super_admin: self.super_admin && auth::listed_super_admin(user),
            recorded: false,
            local_admin: self.local_admin.clone(),
            provisioner: None,
            platform: None,
            tenant: None,
            read_only: self.read_only,
            held: None,
        }
    }
}

/// A reader this server saw, by scope namespace and then by who they are and how they read.
struct Seen {
    scope: Scope,
    reader: RecentReader,
    /// When this server last wrote them; none: not yet.
    written: Option<Instant>,
}

static SEEN: LazyLock<Mutex<HashMap<String, HashMap<String, Seen>>>> =
    LazyLock::new(Default::default);

/// Whether the writer ([`flush`]) runs.
static FLUSHING: std::sync::Once = std::sync::Once::new();

/// A Home ask on `scope`'s main by `who`, signed in by `via`: noted, to be written down ([`flush`]).
pub(super) fn seen(
    state: &Arc<State>,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
) {
    note(state, scope, who, via, superuser, None);
    // Kept watched from the file after this ask's watch is up.
    start_keep_warm(state, scope);
}

/// Another Studio read `req` on `scope`'s main by `who`: noted beside them when it answers from a kept answer and
/// names no one else ([`replayable`]; a type's listing only of a type the scope's schema, `schema`, defines), so a new
/// server works it out for them too.
pub(super) fn read(
    state: &Arc<State>,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
    req: &Value,
    schema: Option<&crate::query::schema::Schema>,
) {
    // An `/admin` read is recorded by `/admin` alone ([`admin_read`]), whatever a scope's read was asked as.
    if let Some(q) = replayable(req)
        && !admin_op(&q)
        && typed_in(&q, schema)
    {
        note(state, scope, who, via, superuser, Some(q));
    } else if let Some(q) = named_sources(req)
        && let Some((id, _)) = reader_id(state, scope, who, via, superuser, false)
    {
        note_named(scope, &id, q);
    }
}

/// What the sources taught, asked by prefixes of which one names more than a connector's kind (a repo, a channel:
/// `github:acme/app`), as the console's Sources page asks it once the org's connectors answered: never written down
/// ([`replayable`]), so a server that just started works it out on its first ask. Held by this server alone
/// ([`NAMED`]), to be made again right after a loss ([`after_loss`]) as the reads written down are.
fn named_sources(req: &Value) -> Option<Value> {
    let o = req.as_object()?;
    if o.get("op")? != "sources"
        || !o
            .keys()
            .all(|k| ["op", "top", "prefixes"].contains(&k.as_str()))
        || !o.get("top").is_none_or(|t| t.is_null() || t.is_u64())
    {
        return None;
    }
    let prefixes = o.get("prefixes")?.as_array()?;
    let fits = |p: &Value| p.as_str().is_some_and(|p| !p.is_empty() && p.len() <= 256);
    (!prefixes.is_empty()
        && prefixes.len() <= MAX_KIND_PREFIXES
        && prefixes.iter().all(fits)
        && !prefixes
            .iter()
            .all(|p| p.as_str().is_some_and(connector_kind)))
    .then(|| req.clone())
}

/// The reads [`named_sources`] passes, by scope namespace and then by reader ([`reader_id`]), newest first: held in
/// this server's memory alone, never written down. A server that starts holds none. One whose remade answer finds
/// nothing under a prefix it names (the repo or channel forgotten, deleted, or no longer the reader's) is let go then
/// ([`remake_named`]), so no name outlives a loss of what it named.
static NAMED: LazyLock<Mutex<HashMap<String, Held>>> = LazyLock::new(Default::default);

/// A scope's reads in [`NAMED`], by reader ([`reader_id`]).
type Held = HashMap<String, Vec<Value>>;

/// At most this many of a reader's reads in [`NAMED`] (the console asks one: its connectors' prefixes as they are).
const MAX_NAMED: usize = 2;

/// At most this many readers of a scope in [`NAMED`]: past it, a new reader's read isn't held.
const MAX_NAMED_READERS: usize = 64;

/// `q` held for reader `id` of `scope` ([`NAMED`]).
fn note_named(scope: &Scope, id: &str, q: Value) {
    let mut all = NAMED.lock().unwrap();
    let readers = all.entry(scope.namespace()).or_default();
    if !readers.contains_key(id) && readers.len() >= MAX_NAMED_READERS {
        return;
    }
    let reads = readers.entry(id.to_string()).or_default();
    reads.retain(|r| *r != q);
    reads.insert(0, q);
    reads.truncate(MAX_NAMED);
}

/// Makes reader `id`'s held reads ([`NAMED`]) of `scope` again as `who`, at main's state as it is now: how many were
/// made. One whose answer has no episode under a prefix that names more than a connector's kind is let go.
async fn remake_named(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    reads: &[Value],
) -> usize {
    let mut made = 0;
    for q in reads {
        crate::priority::pause_for_reads().await;
        let answer = match crate::workspace::read_session(store, scope, None, None).await {
            Ok(session) => crate::learned_from::run(store, &session, who, q).await,
            Err(e) => Err(e),
        };
        let gone = match answer {
            Ok(v) => {
                made += 1;
                v["sources"].as_array().is_some_and(|all| {
                    all.iter().any(|t| {
                        t["episodes"] == 0
                            && t["source"].as_str().is_some_and(|p| !connector_kind(p))
                    })
                })
            }
            Err(e) => {
                eprintln!("after a loss: a read of {scope} not made again: {e:#}");
                false
            }
        };
        if gone
            && let Some(held) = NAMED
                .lock()
                .unwrap()
                .get_mut(&scope.namespace())
                .and_then(|r| r.get_mut(id))
        {
            held.retain(|r| r != q);
        }
    }
    made
}

/// A read of org `org`'s memory through `/admin` by `who` (as `/admin` signs them in, before any scope is chosen):
/// noted beside them as a read of the org's scope when it is one a warm-up makes again ([`replayable`]: the lists of
/// Traces and Not answered, and the Overview's contributors). `org` is the org's own name, an alias the request named already taken as it.
pub(super) fn admin_read(
    state: &Arc<State>,
    org: &str,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
    req: &Value,
) {
    let Ok(scope) = Scope::org(org) else {
        return;
    };
    if let Some(q) = replayable(req)
        && admin_op(&q)
    {
        note(state, &scope, who, via, superuser, Some(q));
    }
}

/// Whether `q` ([`replayable`]) is read through `/admin`, as its reader is signed in before a scope is chosen
/// ([`signed_in_as`]), rather than through a read of the scope ([`principal_of`]).
fn admin_op(q: &Value) -> bool {
    q["op"] == "activity" || q["op"] == "contributors"
}

/// Whether `q` ([`replayable`]) reads the scope's whole answer log, and so takes seconds to work out where the other
/// reads take a fraction of one (12-27 s for a busy org's 30 days): Traces' Overview, its contributors and everyone's
/// sessions. Primed by the warm-up after every other read, in the background ([`prime_whole_log`]), at most
/// [`WHOLE_LOG_PRIMES`] of them on a server, and never made again by the loop ([`reads_ahead`]): each is kept however old
/// ([`crate::kept_answers::Kept::however_old`]), so once primed a visit is answered from it at once while the next is
/// worked out, and the loop would only work the whole log out again every few minutes.
fn whole_log(q: &Value) -> bool {
    q["op"] == "contributors" || q["op"] == "agent_sessions"
}

/// How many reads of the whole answer log ([`whole_log`]) a server's warm-up makes again, every scope's and both kinds
/// together: half of the 16 answers each kind keeps across the server, so those primed leave room for what is read,
/// and never push one another out. Only those made count: one refused (an admin since demoted) takes no turn.
const WHOLE_LOG_PRIMES: usize = 8;

/// How many reads of the whole answer log this server's warm-up made again ([`WHOLE_LOG_PRIMES`]).
static WHOLE_LOG_PRIMED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A reader the warm-up primes ([`prime_readers`]): who they are, how they signed in, and their reads in the order it
/// makes them: the first, the listings of a type, and those of the whole answer log ([`whole_log`]).
type Split = (Principal, SignIn, Vec<Value>, Vec<Value>, Vec<Value>);

/// The reads of the whole answer log ([`whole_log`]) of `scope`'s readers whose Home the warm-up primed (`primed`, of
/// `readers`), made again as each of them once every other read of theirs was: in the background (`/ready` never waits
/// for them), one at a time, each after the reads someone waits on and not while memory is short, until
/// [`WHOLE_LOG_PRIMES`] were made on this server. Logs how many and how long, never who.
async fn prime_whole_log(
    state: Arc<State>,
    scope: Scope,
    readers: Arc<Vec<Split>>,
    primed: Vec<usize>,
) {
    let t = Instant::now();
    let (mut made, mut asked) = (0, 0);
    for i in primed {
        let (who, via, _, _, whole) = &readers[i];
        for q in whole {
            asked += 1;
            if crate::running::shed("home_prime")
                || WHOLE_LOG_PRIMED.load(std::sync::atomic::Ordering::Relaxed) >= WHOLE_LOG_PRIMES
            {
                continue;
            }
            // One heavy background job at a time (`crate::priority::heavy_turn`).
            let _turn = crate::priority::heavy_turn().await;
            let _running = crate::running::running(format!("prime {scope}: a reader's Overview"));
            let store = state.store.read().unwrap().clone();
            let every_session = every_session(&store, &scope, who, via, false).await;
            let reader = crate::browse::Reader { who, every_session };
            let reads = std::slice::from_ref(q);
            match crate::kept_answers::ahead(replay_reads(
                &state, &store, &scope, reader, via, reads,
            ))
            .await
            {
                // Counted only when made: a read refused now (an admin since demoted) takes no one's turn.
                Ok(n) => {
                    made += n;
                    WHOLE_LOG_PRIMED.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                }
                Err(e) => eprintln!("warm-up: a reader's Overview of {scope} not primed: {e:#}"),
            }
        }
    }
    eprintln!(
        "warm-up: primed {made} of {asked} reads of the whole answer log by recent readers of {scope} in the background in {} ms",
        t.elapsed().as_millis()
    );
}

/// Whether `q` names only types `schema` defines: a listing of one type's entities (`ls` at `entities/<type>`) is made
/// again only for a type of the scope's schema, a name of its configuration and never one of memory.
fn typed_in(q: &Value, schema: Option<&crate::query::schema::Schema>) -> bool {
    match q["path"].get(1).and_then(Value::as_str) {
        None => true,
        Some(t) => schema.is_some_and(|s| s.types.contains_key(t)),
    }
}

/// A Studio read (`/browse`, `/lessons`, `/advice/list`, the MCP `list_advice`, the Skills list, `/admin`'s activity,
/// Import's Processing panel) a
/// warm-up may make again as its reader: one that answers from a kept answer, in one of a few fixed shapes, as it was
/// asked. Only these fields, each a number, a boolean or one of a few fixed words, never a name, a key, a cursor or a
/// path into memory (so nothing recorded outlives what it named): the top of the entities (with each type's records
/// by source, `sources`), sessions, sources, notes or skills (`ls`, with its `limit`), one type's entities with their
/// facts (`facts`; the type a word, made again only when the scope's schema defines it, [`typed_in`]), the advice list
/// by its space (the rest only filters what is kept), the advice page over some days, the lessons (their space, days,
/// page, trail entries and how they are shown), what the sources taught (`top`, and `prefixes` only when each is a
/// connector's kind alone, [`connector_kind`]), what reuse, memory (`savings`) and the connectors agents paid for
/// (`connector_answers`) came to over a window, Traces' OpenTelemetry list over its window (`otel_traces`, never one
/// service's), the Skills list (its origin, whether only those
/// proposed), and the org's activity as Traces and Not answered list it (`light`, its window, page size and whether
/// only what wasn't answered: never one person's, one entry, a team's or a later page), Traces' Overview over the
/// window it opens on (the org's `contributors` and everyone's `agent_sessions`, a person's, a program's or both:
/// never one person's, one agent's, a narrowed list or another window), and the Processing panel of the reader's own
/// latest imports (`learn_recent`, its size), and what the reader's own sessions taught as they landed (`landing`, its
/// size). Anything else isn't recorded.
fn replayable(req: &Value) -> Option<Value> {
    let o = req.as_object()?;
    let op = o.get("op")?.as_str()?;
    let words = |k: &str, allowed: &[&str]| {
        o.get(k)
            .is_none_or(|v| v.is_null() || v.as_str().is_some_and(|w| allowed.contains(&w)))
    };
    // Each field this op may carry is one of `fields`, and holds a number, a boolean or nothing; `worded` ones are
    // checked apart.
    let only = |fields: &[&str], worded: &[&str]| {
        o.iter().all(|(k, v)| {
            k == "op"
                || worded.contains(&k.as_str())
                || (fields.contains(&k.as_str())
                    && matches!(v, Value::Null | Value::Bool(_) | Value::Number(_)))
        })
    };
    // A type's name as a schema writes one: a short word, never an entity's key.
    let a_type = |t: &str| {
        !t.is_empty()
            && t.len() <= 64
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    };
    let spaces = ["mine", "team", "all"];
    let ok = match op {
        "ls" => {
            let flag = |k: &str| o.get(k).is_some_and(|v| v == true);
            only(&["limit", "sources", "facts"], &["path"])
                && match o.get("path").and_then(Value::as_array).map(Vec::as_slice) {
                    Some([f]) => {
                        f.as_str().is_some_and(|f| {
                            ["entities", "sessions", "sources", "notes", "skills"].contains(&f)
                                && (f == "entities" || !flag("sources"))
                        }) && !flag("facts")
                    }
                    Some([e, t]) => {
                        e == "entities" && t.as_str().is_some_and(a_type) && !flag("sources")
                    }
                    _ => false,
                }
        }
        "advice" => {
            return Some(
                json!({"op": "advice", "space": match o.get("space").and_then(Value::as_str) {
                    Some(s) if spaces.contains(&s) => s,
                    _ => "all",
                }}),
            );
        }
        "advice_usage" => only(&["days"], &[]),
        // Get started's checklist: what the reader's own sessions taught as they landed (`crate::landing`), by how
        // many it lists alone. Never one from a time (`since`).
        "landing" => only(&["limit"], &[]),
        // Import's Processing panel (`/learn/status {recent}`): its size alone.
        "learn_recent" => only(&["recent"], &[]) && o.get("recent").is_some_and(Value::is_u64),
        // What reuse saved, what memory saved and what agents paid connectors to read: each its window alone.
        "reuse" | "savings" | "connector_answers" => only(&["days"], &[]),
        // Traces' OpenTelemetry list, over its window alone: never one service's.
        "otel_traces" => only(&["days"], &[]),
        "lessons" => {
            only(
                &[
                    "days", "limit", "page", "trail", "probe", "count", "as_usage", "light",
                ],
                &["space", "show"],
            ) && words("space", &spaces)
                && words("show", &["", "team", "mine"])
        }
        // The console's Sources page asks what each kind of connector taught (`hubspot:`, `granola:`): a prefix that is
        // a connector's kind alone, a word and a colon, names nothing in memory. One that names more (a repo, a
        // channel) isn't recorded.
        "sources" => {
            only(&["top"], &["prefixes"])
                && o.get("prefixes").is_none_or(|p| {
                    p.is_null()
                        || p.as_array().is_some_and(|a| {
                            a.len() <= MAX_KIND_PREFIXES
                                && a.iter().all(|k| k.as_str().is_some_and(connector_kind))
                        })
                })
        }
        "skills_list" => {
            only(&["proposed"], &["origin"]) && words("origin", &["repo", "compiled", "imported"])
        }
        // Traces' Overview of the org (not a team's) over the window it opens on, 30 days: who taught the advice that
        // helped others. The org is the scope it is recorded under, never kept in the read.
        "contributors" => {
            let org_wide = o
                .get("team")
                .is_none_or(|t| t.is_null() || t.as_str() == Some(""));
            let first_window = o
                .get("days")
                .is_none_or(|d| d.is_null() || d.as_u64() == Some(30));
            let fields = o
                .keys()
                .all(|k| ["op", "org", "team", "days"].contains(&k.as_str()));
            return (org_wide && first_window && fields)
                .then(|| json!({"op": "contributors", "days": 30}));
        }
        // Everyone's sessions over the window Traces opens on, 30 days, as its Overview reads them (a page of one): a
        // person's, a program's or both. Never one person's, one agent's, a narrowed list or Traces' own list (whose
        // first page is the same kept answer, primed with it).
        "agent_sessions" => {
            if o.get("whose").and_then(Value::as_str) != Some("all")
                || !o
                    .get("days")
                    .is_none_or(|d| d.is_null() || d.as_u64() == Some(30))
                || o.get("limit").and_then(Value::as_u64) != Some(1)
                || !only(&["days", "limit", "automated"], &["whose"])
            {
                return None;
            }
            let mut q = json!({"op": "agent_sessions", "whose": "all", "days": 30, "limit": 1});
            if let Some(a) = o.get("automated").and_then(Value::as_bool) {
                q["automated"] = json!(a);
            }
            return Some(q);
        }
        // The org is the scope it is recorded under, never kept in the read.
        "activity" => {
            if o.get("light") != Some(&Value::Bool(true))
                || !o.iter().all(|(k, v)| {
                    k == "org"
                        || k == "op"
                        || ["light", "since_secs", "limit", "gaps_only"].contains(&k.as_str())
                            && matches!(v, Value::Null | Value::Bool(_) | Value::Number(_))
                })
            {
                return None;
            }
            let mut q = req.clone();
            q.as_object_mut()?.remove("org");
            return Some(q);
        }
        _ => false,
    };
    ok.then(|| req.clone())
}

/// At most this many connector kinds in a recorded `sources` read ([`replayable`]).
const MAX_KIND_PREFIXES: usize = 20;

/// A source prefix that is a connector's kind alone (`hubspot:`, `dynamicsCRM:`): a short word and a colon, nothing
/// after it.
fn connector_kind(p: &str) -> bool {
    p.strip_suffix(':').is_some_and(|w| {
        (1..=32).contains(&w.len())
            && w.starts_with(|c: char| c.is_ascii_alphabetic())
            && w.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

/// Takes out of `scope`'s file those who no longer read it as written ([`store_readers`], with the directory read now:
/// never one read lately, which may not show a reader yet), from the file as it is now (another server may have
/// written since it was read for priming).
async fn prune(state: &Arc<State>, store: &Store, scope: &Scope) -> Result<()> {
    let now = store.recent_readers(scope).await?;
    store_readers(state, store, scope, now).await?;
    Ok(())
}

/// Makes `q` ([`replayable`]) again as `reader`, through the request's own code: the Skills list's, `/admin`'s (as
/// `admin`, signed in by `via`, in `scope`'s org: it checks again that they may read it), or browse's.
#[allow(clippy::too_many_arguments)]
async fn replay(
    state: &Arc<State>,
    store: &Store,
    session: &Session,
    scope: &Scope,
    reader: crate::browse::Reader<'_>,
    admin: &Principal,
    via: &SignIn,
    q: &Value,
) -> Result<()> {
    if admin_op(q) {
        let Some(org) = scope.org_name() else {
            anyhow::bail!("an org's read, of no org");
        };
        let mut body = q.clone();
        body["org"] = json!(org);
        Box::pin(directory_change(
            state,
            admin,
            via,
            false,
            body.to_string().as_bytes(),
        ))
        .await?;
        return Ok(());
    }
    if !typed_in(q, session.schema().as_deref()) {
        anyhow::bail!("a type the schema no longer defines");
    }
    match q["op"].as_str() {
        Some("learn_recent") => {
            let n = q["recent"].as_u64().unwrap_or(12) as usize;
            super::learn::prime_panel(store, session, reader.who, n).await?;
        }
        Some("skills_list") => {
            let origin = q["origin"]
                .as_str()
                .and_then(crate::skill_review::Origin::parse);
            let proposed = q["proposed"].as_bool().unwrap_or(false);
            crate::skill_review::list(store, session, reader.who, origin, proposed).await?;
        }
        _ => {
            Box::pin(crate::browse::run(store, session, reader, q)).await?;
        }
    }
    Ok(())
}

/// Who `who` is written down as, reading `scope` signed in by `via` (`admin`: through `/admin`), as [`note`] writes
/// them (`user`, a line, and how they read; with how they read apart): none for one never written down (a superuser,
/// an operator, a key's or a platform's sign-in, one whose groups aren't those a warm-up would work out for them),
/// counted by why.
fn reader_id(
    state: &Arc<State>,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
    admin: bool,
) -> Option<(String, Value)> {
    use std::sync::atomic::Ordering::Relaxed;
    // A superuser, or a reader of everything other than a super admin's own sign-in (an operator's), isn't written
    // down.
    if superuser || (who.reads_all() && !super_admin_reads(via)) {
        NOT_WRITTEN.all.fetch_add(1, Relaxed);
        return None;
    }
    let Some(sign_in) = SignedIn::of(via) else {
        NOT_WRITTEN.not_a_person.fetch_add(1, Relaxed);
        return None;
    };
    // Nor one whose groups aren't those a warm-up would work out for them (a scope the request named itself, say):
    // nothing primed for them could match their ask.
    let derived = match admin {
        true => signed_in_as(state, who.user(), via),
        false => principal_of(state, who.user(), via, scope),
    };
    if crate::kept_answers::reader_key(&derived) != crate::kept_answers::reader_key(who) {
        NOT_WRITTEN.other_key.fetch_add(1, Relaxed);
        return None;
    }
    let value = serde_json::to_value(&ReadsAs { sign_in }).ok()?;
    Some((format!("{}\n{value}", who.user()), value))
}

/// [`seen`] and [`read`]: `who` noted as they read `scope`, with `read` among their reads.
fn note(
    state: &Arc<State>,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
    read: Option<Value>,
) {
    // The writer runs from the first read on, so it says what it left out even when it writes no one.
    FLUSHING.call_once(|| {
        tokio::spawn(crate::loads::by("home_readers", flush(state.clone())));
    });
    let admin = read.as_ref().is_some_and(admin_op);
    let Some((id, value)) = reader_id(state, scope, who, via, superuser, admin) else {
        return;
    };
    let reader = RecentReader {
        user: who.user().to_string(),
        seen: crate::now_micros(),
        reads_as: value,
        reads: read.iter().cloned().collect(),
    };
    {
        let mut all = SEEN.lock().unwrap();
        let readers = all.entry(scope.namespace()).or_default();
        match readers.get_mut(&id) {
            Some(s) => {
                s.reader.seen = reader.seen;
                if let Some(q) = read {
                    // A read not written down yet has them written at the next flush.
                    if !s.reader.reads.contains(&q) {
                        s.written = None;
                    }
                    s.reader.reads.retain(|r| *r != q);
                    s.reader.reads.insert(0, q);
                    s.reader.reads.truncate(crate::recent_readers::MAX_READS);
                }
            }
            None => {
                readers.insert(
                    id,
                    Seen {
                        scope: scope.clone(),
                        reader,
                        written: None,
                    },
                );
            }
        }
    }
}

/// The reads [`note`] didn't write down since the writer last said so, by why: logged with the next write ([`flush`]),
/// as counts alone (never who).
struct NotWritten {
    /// A superuser's, or an operator's (who reads all of the org).
    all: std::sync::atomic::AtomicUsize,
    /// Not a person's own sign-in: a key's, a platform's, a provisioner's, a recorder's.
    not_a_person: std::sync::atomic::AtomicUsize,
    /// Read as other than a warm-up would work them out (a scope the request named itself, groups the closures
    /// don't give them).
    other_key: std::sync::atomic::AtomicUsize,
}

static NOT_WRITTEN: NotWritten = NotWritten {
    all: std::sync::atomic::AtomicUsize::new(0),
    not_a_person: std::sync::atomic::AtomicUsize::new(0),
    other_key: std::sync::atomic::AtomicUsize::new(0),
};

/// Logs the reads [`note`] left out since the last time, when there were any.
fn say_not_written() {
    use std::sync::atomic::Ordering::Relaxed;
    let (all, not_a_person, other_key) = (
        NOT_WRITTEN.all.swap(0, Relaxed),
        NOT_WRITTEN.not_a_person.swap(0, Relaxed),
        NOT_WRITTEN.other_key.swap(0, Relaxed),
    );
    if all + not_a_person + other_key > 0 {
        eprintln!(
            "home readers: {} reads not written down: {all} by a superuser or an operator, {not_a_person} not a person's own sign-in, {other_key} read as other than a warm-up would work them out",
            all + not_a_person + other_key
        );
    }
}

/// Writes the readers this server saw that are due ([`WRITTEN_FOR`]), every [`flush_every`], for as long as it runs.
async fn flush(state: Arc<State>) {
    loop {
        tokio::time::sleep(flush_every()).await;
        say_not_written();
        write_due(&state).await;
    }
}

/// Writes the readers this server saw that are due ([`WRITTEN_FOR`]): every [`flush_every`], and at shutdown.
pub(super) async fn write_due(state: &State) {
    let due: Vec<(Scope, Vec<(String, RecentReader)>)> = {
        let mut all = SEEN.lock().unwrap();
        let since = crate::now_micros() - crate::recent_readers::KEPT_FOR.as_micros() as i64;
        all.retain(|_, readers| {
            readers.retain(|_, s| s.reader.seen >= since);
            !readers.is_empty()
        });
        all.values()
            .filter_map(|readers| {
                let due: Vec<(String, RecentReader)> = readers
                    .iter()
                    .filter(|(_, s)| s.written.is_none_or(|w| w.elapsed() >= WRITTEN_FOR))
                    .map(|(id, s)| (id.clone(), s.reader.clone()))
                    .collect();
                let scope = readers.values().next()?.scope.clone();
                (!due.is_empty()).then_some((scope, due))
            })
            .collect()
    };
    for (scope, due) in due {
        match write(state, &scope, due.iter().map(|(_, r)| r.clone()).collect()).await {
            // The scope is gone (deleted, cleared, purged): nothing of it is held to be written again.
            Ok(None) => {
                SEEN.lock().unwrap().remove(&scope.namespace());
            }
            Ok(Some(kept)) => {
                eprintln!(
                    "home readers of {scope}: {} written down, {} in the file now",
                    due.len(),
                    kept.len()
                );
                let mut all = SEEN.lock().unwrap();
                if let Some(readers) = all.get_mut(&scope.namespace()) {
                    for (id, r) in &due {
                        // One the write left out (they left, are disabled, or were forgotten) is no longer
                        // held here either, so a later write never puts them back.
                        match kept
                            .iter()
                            .any(|k| k.user == r.user && k.reads_as == r.reads_as)
                        {
                            true => {
                                if let Some(s) = readers.get_mut(id) {
                                    s.written = Some(Instant::now());
                                }
                            }
                            false => {
                                readers.remove(id);
                            }
                        }
                    }
                }
            }
            // Tried again at the next flush.
            Err(e) => eprintln!("home readers of {scope} not written: {e:#}"),
        }
    }
}

/// `seen` written into `scope`'s readers as other servers left them: each reader once, as last seen, and only those
/// who still read the scope as they did ([`store_readers`]). What the file holds after; none when the scope is gone.
async fn write(
    state: &State,
    scope: &Scope,
    seen: Vec<RecentReader>,
) -> Result<Option<Vec<RecentReader>>> {
    let store = state.store.read().unwrap().clone();
    // As this server writes them (one written by another version is read as this one would have written it), so
    // the same reader is never written twice.
    let mut readers: Vec<RecentReader> = store
        .recent_readers(scope)
        .await?
        .into_iter()
        .filter_map(canonical)
        .collect();
    // Each reader once, as last seen by any server, with this server's reads before those written already.
    let mut merged: Vec<RecentReader> = vec![];
    for r in readers.drain(..).chain(seen) {
        match merged
            .iter_mut()
            .find(|o| o.user == r.user && o.reads_as == r.reads_as)
        {
            Some(o) => {
                o.seen = o.seen.max(r.seen);
                let older = std::mem::replace(&mut o.reads, r.reads);
                for q in older {
                    if !o.reads.contains(&q) {
                        o.reads.push(q);
                    }
                }
            }
            None => merged.push(r),
        }
    }
    store_readers(state, &store, scope, merged).await
}

/// How many times [`store_readers`] checks a file it wrote again, at most.
const RECHECKS: usize = 3;

/// The directory as it is now (none on a server that serves one scope without it).
async fn directory_now(
    state: &State,
    store: &Store,
) -> Result<Option<crate::people::directory::Directory>> {
    Ok(match state.fixed() {
        true => None,
        false => Some(crate::people::directory::Directory::fresh(store).await?),
    })
}

/// The one way this server writes a scope's readers: `readers`, less those who no longer read the scope so (left,
/// disabled, or let in no more as they signed in, as the directory read now says) and those aged out
/// ([`crate::recent_readers::bounded`]); with none left the file goes. Then the file is checked again against the
/// directory read after the write, and written again without anyone gone meanwhile (a removal, a forget or a disable
/// that landed between the directory's read and the write), until a check finds no one gone: a forget's own last
/// sweep ([`crate::offboard`]) covers what a check made before its removal wrote. What the file holds after; none
/// when the scope is gone (deleted, cleared or purged), and nothing was written.
async fn store_readers(
    state: &State,
    store: &Store,
    scope: &Scope,
    readers: Vec<RecentReader>,
) -> Result<Option<Vec<RecentReader>>> {
    // A type's listing is kept only while the scope's schema defines the type: one it dropped leaves the file here.
    let schema = store.schema(scope, crate::MAIN).await?;
    let still = |dir: Option<&crate::people::directory::Directory>, readers: Vec<RecentReader>| {
        crate::recent_readers::bounded(
            readers
                .into_iter()
                .filter(|r| reader_of(state, dir, scope, r).is_some())
                .map(|mut r| {
                    r.reads.retain(|q| typed_in(q, schema.as_deref()));
                    r
                })
                .collect(),
        )
    };
    let dir = directory_now(state, store).await?;
    let mut written = still(dir.as_ref(), readers);
    if !store.put_recent_readers(scope, written.clone()).await? {
        return Ok(None);
    }
    for _ in 0..RECHECKS {
        let dir = directory_now(state, store).await?;
        let now = store.recent_readers(scope).await?;
        let kept = still(dir.as_ref(), now.clone());
        if kept == now {
            written = kept;
            break;
        }
        if !store.put_recent_readers(scope, kept.clone()).await? {
            return Ok(None);
        }
        written = kept;
    }
    Ok(Some(written))
}

/// `r` as this server writes a reader down; none when what was written doesn't read.
fn canonical(mut r: RecentReader) -> Option<RecentReader> {
    let reads_as: ReadsAs = serde_json::from_value(r.reads_as).ok()?;
    r.reads_as = serde_json::to_value(reads_as).ok()?;
    r.reads = r.reads.iter().filter_map(replayable).collect();
    Some(r)
}

/// Who `user`, signed in by `via`, is as a request signs them in, before any scope is chosen (what `/admin` reads as):
/// the groups worked out as a request works them out (the closures as this server holds them), never as written
/// down. A local server's one caller holds the server's groups.
fn signed_in_as(state: &State, user: &str, via: &SignIn) -> Principal {
    if via.local_admin.is_some() {
        return Principal::from_parts(user.to_string(), state.groups.clone());
    }
    // As the sign-in does: closures hold only for an email the deployment trusts, never one an org's own
    // provider vouches for.
    let org_says_who =
        via.key.is_none() && via.orgs.is_some() && !(via.auth0 && via.verified_email);
    let groups = match org_says_who {
        true => vec![],
        false => state.closures.apply(user, vec![]),
    };
    Principal::from_parts(user.to_string(), groups)
}

/// Who `user`, signed in by `via`, reads `scope` as: [`signed_in_as`], with the org's own group where the directory
/// gave them the scope, as a request's read of the scope holds it, reading all of it for a super admin's own sign-in
/// (`via` says one only while this server lists them as one: [`SignedIn::sign_in`]).
fn principal_of(state: &State, user: &str, via: &SignIn, scope: &Scope) -> Principal {
    let mut who = signed_in_as(state, user, via);
    if !state.fixed()
        && let Some(org) = scope.org_name()
    {
        let all = auth::acl::org_wide(org);
        if !who.groups().contains(&all) {
            who.add_groups([all]);
        }
        if super_admin_reads(via) {
            who = who.reading_all();
        }
    }
    who
}

/// A reader written down as they read `scope`: their principal ([`principal_of`], their groups as they are now) and
/// sign-in, when they still read it so (the directory `dir` gives them it, and neither it nor this server holds them
/// disabled). None otherwise, or when what was written doesn't read. Never a superuser.
fn reader_of(
    state: &State,
    dir: Option<&crate::people::directory::Directory>,
    scope: &Scope,
    r: &RecentReader,
) -> Option<(Principal, SignIn)> {
    let reads_as: ReadsAs = serde_json::from_value(r.reads_as.clone()).ok()?;
    let via = reads_as.sign_in.sign_in(&r.user);
    let mut ids = vec![r.user.clone()];
    ids.extend(via.unverified.clone());
    // The directory's decision where it has one (made through any server), else this server's.
    let disabled = ids.iter().any(|id| {
        let id = auth::acl::disabled_id(id);
        match dir.and_then(|d| d.disabled.get(&id)) {
            Some(d) => *d,
            None => state.closures.any_disabled(std::slice::from_ref(&id)),
        }
    });
    if disabled {
        return None;
    }
    let (org, team) = match scope {
        Scope::Team(id) => match id.split_once('/') {
            Some((o, t)) => (Some(o), Some(t)),
            None => (scope.org_name(), Some(id.as_str())),
        },
        _ => (scope.org_name(), None),
    };
    let reads = match (via.local_admin.is_some(), dir) {
        // A local server's one caller reads the scope it serves, and only on such a server.
        (true, _) => state.fixed() && state.loopback_only && *scope == state.scope,
        (false, Some(dir)) if via.person => dir
            .resolve_reading(&r.user, &via, org, team)
            .is_ok_and(|s| s == *scope),
        _ => false,
    };
    if !reads {
        return None;
    }
    Some((principal_of(state, &r.user, &via, scope), via))
}

/// A reader's reads beside their Home, made as they would make them: their count and list of proposals waiting for
/// review (Home's, and Review's, the first page opened from Home), an admin's list of the dream's decisions, and their
/// other Studio reads ([`replayable`]) on main as a request reads it; with `week`, their Home's week too
/// ([`home::week_ahead`]: the warm-up has just worked it out with their Home). Whether the dream's decisions were
/// listed, and how many of `reads` were made. For the warm-up ([`prime_readers`]) and the loop that makes them again
/// ahead ([`reads_ahead`]), which steps aside between them while a read someone waits on is under way.
async fn beside_home(
    state: &Arc<State>,
    store: &Store,
    scope: &Scope,
    reader: crate::browse::Reader<'_>,
    via: &SignIn,
    reads: &[Value],
    week: bool,
) -> Result<(bool, usize)> {
    let who = reader.who;
    let mut dreams = false;
    // Home's slowest part, kept by the reader as their ask keeps it: one that fails is left to their next ask.
    if week {
        crate::priority::pause_for_reads().await;
        if let Err(e) = home::week_ahead(store, scope, reader).await {
            eprintln!("reads ahead: a week of {scope} not made again: {e:#}");
        }
    }
    // As `/admin` counts and lists them for them: kept by who they are and every group they read as, as there.
    // `/admin` signs a super admin in without reading all, so neither do these.
    if let Some(org) = scope.org_name() {
        let member = as_member(&signed_in_as(state, who.user(), via), org);
        crate::priority::pause_for_reads().await;
        governance::waiting_kept(store, scope, &member).await?;
        crate::priority::pause_for_reads().await;
        governance::proposals_kept(store, scope, &member).await?;
        // Home's dream part may have come from another server's shared answer, so the list itself is made here.
        let admin = signed_in_as(state, who.user(), via);
        crate::priority::pause_for_reads().await;
        dreams = dream_review::prime(store, scope, &admin, via, org).await?;
    }
    Ok((
        dreams,
        replay_reads(state, store, scope, reader, via, reads).await?,
    ))
}

/// Makes each of `reads` ([`replayable`]) again as `reader`, behind the reads someone waits on: how many were made.
async fn replay_reads(
    state: &Arc<State>,
    store: &Store,
    scope: &Scope,
    reader: crate::browse::Reader<'_>,
    via: &SignIn,
    reads: &[Value],
) -> Result<usize> {
    let mut made = 0;
    if reads.is_empty() {
        return Ok(0);
    }
    // As `/admin` signs them in, for its reads.
    let admin = signed_in_as(state, reader.who.user(), via);
    for q in reads {
        crate::priority::pause_for_reads().await;
        // Main pinned as it is now for each read: an answer is kept only when worked out at main's state as it
        // is when the read begins, and a reader's reads take long enough for main to move on between the first
        // and the last (a read at a state it moved past is worked out and not kept).
        let session = crate::workspace::read_session(store, scope, None, None).await?;
        // One that fails (a folder gone since, an admin's read they may no longer make) is left to its next read.
        if replay(state, store, &session, scope, reader, &admin, via, q)
            .await
            .is_ok()
        {
            made += 1;
        }
    }
    Ok(made)
}

/// Whether `q` ([`replayable`]) lists one type's entities (`ls` at `entities/<type>`): primed after every other read.
fn type_listing(q: &Value) -> bool {
    q["op"] == "ls"
        && q["path"]
            .as_array()
            .is_some_and(|p| p.len() == 2 && p[0] == "entities")
}

/// How long apart a scope's watched readers' other Studio reads are made again ahead ([`reads_ahead`]):
/// `AMPUP_MEMORY_READS_AHEAD_SECS`, default 240, at most half of [`crate::kept_answers::AHEAD_FRESH`] (so one late
/// round still leaves the answers fresh enough to answer without working out); 0 never.
fn reads_ahead_every() -> Option<Duration> {
    let most = crate::kept_answers::AHEAD_FRESH / 2;
    let secs = std::env::var("AMPUP_MEMORY_READS_AHEAD_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(240);
    (secs > 0).then(|| Duration::from_secs(secs).min(most))
}

/// How often a scope's readers' file is read to keep its readers watched ([`keep_warm`]):
/// `AMPUP_MEMORY_HOME_KEEP_WARM_SECS`, default 300.
pub(super) fn keep_warm_every() -> Duration {
    Duration::from_secs(
        std::env::var("AMPUP_MEMORY_HOME_KEEP_WARM_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|s| *s > 0)
            .unwrap_or(300),
    )
}

/// The scopes whose loop ([`keep_warm`]) runs, by namespace.
static KEEPING_WARM: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Starts `scope`'s loop that keeps the readers its file lists watched ([`keep_warm`]), unless it runs.
pub(super) fn start_keep_warm(state: &Arc<State>, scope: &Scope) {
    if !KEEPING_WARM.lock().unwrap().insert(scope.namespace()) {
        return;
    }
    let (state, scope) = (state.clone(), scope.clone());
    tokio::spawn(crate::loads::by("home_keep_warm", keep_warm(state, scope)));
}

/// Keeps the readers `scope`'s file lists ([`crate::recent_readers`]: who opened its Home lately) watched, so their
/// Home is worked out ahead whenever an ask of theirs couldn't be answered from the one kept (memory lost something,
/// a change here dropped it, or it grew old), however long since they last asked ([`home::listed`]): every
/// [`keep_warm_every`], from the file as it is then, only those who still read the scope as they did
/// ([`reader_of`], as the warm-up reads them), each as the warm-up would ask as them. Those it no longer lists are let
/// go ([`home::unlisted`]). Ends once the file lists no one and no one is watched; the next ask starts it again.
/// Logs how many when that changes, never who.
///
/// Between its looks it looks every [`LOSS_LOOK`] whether memory lost something ([`crate::losses_told`]): every
/// answer kept for the scope before it is gone then, and the readers' other reads are made again at once, on a task of
/// their own ([`start_after_loss`]), not at their next visit. A loss told while they are made again starts them over.
async fn keep_warm(state: Arc<State>, scope: Scope) {
    let ns = scope.namespace();
    let mut said = None;
    // A loss told before the loop began is the warm-up's: it primes past it.
    let mut told = crate::losses_told(&ns);
    loop {
        match list_readers(&state, &scope).await {
            Ok(n) => {
                if said != Some(n) {
                    eprintln!("home readers of {scope}: {n} kept watched as the file lists them");
                    said = Some(n);
                }
                if n == 0 && !home::any_watched(&ns) {
                    KEEPING_WARM.lock().unwrap().remove(&ns);
                    return;
                }
            }
            Err(e) => eprintln!("home readers of {scope} not read to keep them watched: {e:#}"),
        }
        let next = Instant::now() + keep_warm_every();
        while crate::losses_told(&ns) == told {
            let left = next.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(left.min(LOSS_LOOK)).await;
        }
        if crate::losses_told(&ns) != told {
            told = crate::losses_told(&ns);
            start_after_loss(&state, &scope);
        }
    }
}

/// The scopes whose round after a loss ([`after_loss`]) runs, by namespace.
static AFTER_LOSS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Starts `scope`'s round after a loss ([`after_loss`]) on a task of its own, so [`keep_warm`]'s looks go on while it
/// runs, unless one runs: that one sees the loss, stops, and starts over. Once a round ends with no loss told since it
/// began, the task ends.
fn start_after_loss(state: &Arc<State>, scope: &Scope) {
    let ns = scope.namespace();
    if !AFTER_LOSS.lock().unwrap().insert(ns.clone()) {
        return;
    }
    let (state, scope) = (state.clone(), scope.clone());
    // Its loads step aside for interactive reads, as the loop that makes watched readers' reads again does.
    tokio::spawn(crate::loads::by("reads_ahead", async move {
        loop {
            let told = crate::losses_told(&ns);
            after_loss(&state, &scope, told).await;
            // Looked at under the lock a start takes: a loss told after this look starts a round of its own.
            let mut running = AFTER_LOSS.lock().unwrap();
            if crate::losses_told(&ns) == told {
                running.remove(&ns);
                return;
            }
        }
    }));
}

/// How often [`keep_warm`] looks whether memory lost something between its looks at the readers' file.
const LOSS_LOOK: Duration = Duration::from_secs(5);

/// Memory lost something: [`crate::losses_told`] of `scope` moved to `told` (a forget, a delete, a narrowed ACL, a
/// release, ... made here, or one a build of main's state found). Every answer kept for its readers before it is gone
/// (never answered past a loss: [`crate::kept_answers`]), and each reader's next visit would work theirs out. Their
/// Home is worked out ahead by its own loop ([`home::listed`]); this makes their other reads again now, as the
/// warm-up does after a start ([`prime_readers`]) and from the same file ([`remake`]), under
/// [`crate::kept_answers::ahead`] as the loop that makes watched readers' reads again ([`reads_ahead`]): each worked
/// out at main's state as it is then, never carried from before the loss. Stops at the next loss told, which starts it
/// over ([`start_after_loss`]). Logs how many and how long, never who.
async fn after_loss(state: &Arc<State>, scope: &Scope, told: u64) {
    let ns = scope.namespace();
    let t = Instant::now();
    let lost_again = || crate::losses_told(&ns) != told;
    match crate::kept_answers::ahead(remake(state, scope, &lost_again)).await {
        Ok(r) => eprintln!(
            "after a loss: made {} of {} reads of {} readers of {scope} again in {} ms{}",
            r.made,
            r.asked,
            r.readers,
            t.elapsed().as_millis(),
            match r.stopped {
                Some(why) => format!(" ({why})"),
                None => String::new(),
            }
        ),
        Err(e) => eprintln!("after a loss: {scope}'s readers' reads not made again: {e:#}"),
    }
}

/// What a round of [`remake`] did.
#[derive(Default)]
struct Remade {
    readers: usize,
    asked: usize,
    made: usize,
    /// Why it stopped before the end, if it did.
    stopped: Option<&'static str>,
}

/// One round of [`after_loss`]: the reads of every reader `scope`'s file lists who still reads it as they did
/// ([`reader_of`], with the directory as it is now), as the warm-up makes them: the newest visitor first, every
/// reader's Home's week, review counts and first reads ([`beside_home`]), then the listings of a type's entities, then
/// the reads of the whole answer log, at most [`WHOLE_LOG_PRIMES`] of them. [`AFTER_LOSS_AT_ONCE`] readers' reads at
/// a time across the server ([`AHEAD_TURN`]; the whole log's one reader's), each behind the reads someone waits on,
/// with one heavy background job at a time ([`crate::priority::heavy_turn`]), and not while memory is short
/// ([`crate::running::shed`]): their next visits work them out. Stops once `stop` says so.
async fn remake(
    state: &Arc<State>,
    scope: &Scope,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Remade> {
    let store = state.store.read().unwrap().clone();
    let mut written = store.recent_readers_held(scope).await?;
    written.sort_by_key(|r| std::cmp::Reverse(r.seen));
    sync_closures(state).await?;
    let dir = match state.fixed() {
        true => None,
        false => Some(crate::people::directory::Directory::behind(&store).await?),
    };
    let mut once = HashSet::new();
    // Beside each reader, who they are written down as and the reads this server holds for them alone ([`NAMED`]).
    let mut held = vec![];
    let readers: Vec<Split> = written
        .iter()
        .filter_map(|r| {
            let (who, via) = reader_of(state, dir.as_ref(), scope, r)?;
            if !once.insert(format!(
                "{}\n{via:?}",
                crate::kept_answers::reader_key(&who)
            )) {
                return None;
            }
            let reads: Vec<Value> = r
                .reads
                .iter()
                .filter_map(replayable)
                .take(crate::recent_readers::MAX_READS)
                .collect();
            let (whole, reads): (Vec<Value>, Vec<Value>) = reads.into_iter().partition(whole_log);
            let (last, first) = reads.into_iter().partition(type_listing);
            let id = format!("{}\n{}", r.user, r.reads_as);
            let named = NAMED
                .lock()
                .unwrap()
                .get(&scope.namespace())
                .and_then(|n| n.get(&id).cloned())
                .unwrap_or_default();
            held.push((id, named));
            Some((who, via, first, last, whole))
        })
        .collect();
    let mut r = Remade {
        readers: readers.len(),
        ..Default::default()
    };
    let mut whole_made = 0;
    for pass in 0..3 {
        // Each reader's reads of this pass, the reads held for them alone with their type listings.
        let due: Vec<_> = readers
            .iter()
            .zip(&held)
            .map(|((who, via, first, last, whole), (id, named))| {
                let named: &[Value] = match pass {
                    1 => named,
                    _ => &[],
                };
                (who, via, [first, last, whole][pass], id, named)
            })
            .filter(|(_, _, reads, _, named)| pass == 0 || !reads.is_empty() || !named.is_empty())
            .collect();
        // Several readers at once but for the whole log's reads, the heaviest.
        let at_once = match pass {
            2 => 1,
            _ => AFTER_LOSS_AT_ONCE,
        };
        for chunk in due.chunks(at_once) {
            if pass == 2 && whole_made >= WHOLE_LOG_PRIMES {
                break;
            }
            if stop() {
                r.stopped = Some("memory lost something again: made again from the start");
                return Ok(r);
            }
            if crate::running::shed("reads_ahead") {
                r.stopped = Some("memory is short: their next visits work them out");
                return Ok(r);
            }
            let _heavy = crate::priority::heavy_turn().await;
            let Ok(_turn) = AHEAD_TURN.acquire().await else {
                return Ok(r);
            };
            crate::priority::pause_for_reads().await;
            let store = &store;
            let made = futures::future::join_all(chunk.iter().map(
                |&(who, via, reads, id, named)| async move {
                    // No one written down reads as a superuser.
                    let every_session = every_session(store, scope, who, via, false).await;
                    let reader = crate::browse::Reader { who, every_session };
                    let made = match pass {
                        0 => beside_home(state, store, scope, reader, via, reads, true)
                            .await
                            .map(|(_, n)| n),
                        _ => replay_reads(state, store, scope, reader, via, reads).await,
                    };
                    match named.is_empty() {
                        true => made,
                        false => {
                            let n = remake_named(store, scope, who, id, named).await;
                            made.map(|m| m + n)
                        }
                    }
                },
            ))
            .await;
            for ((_, _, reads, _, named), made) in chunk.iter().zip(made) {
                r.asked += reads.len() + named.len();
                match made {
                    Ok(n) => {
                        r.made += n;
                        crate::metrics::READS_MADE_AFTER_LOSS.inc_by(n as u64);
                        if pass == 2 {
                            whole_made += n;
                        }
                    }
                    Err(e) => eprintln!("after a loss: a reader of {scope} not made again: {e:#}"),
                }
            }
        }
    }
    Ok(r)
}

/// How many readers' reads a round after a loss ([`remake`]) makes again at once, the newest visitors first: one at a
/// time, a large org's readers waited ten minutes for the last of theirs.
const AFTER_LOSS_AT_ONCE: usize = 3;

/// One look of [`keep_warm`]: how many readers the file lists who still read `scope` as they did.
async fn list_readers(state: &Arc<State>, scope: &Scope) -> Result<usize> {
    let store = state.store.read().unwrap().clone();
    let written = store.recent_readers_held(scope).await?;
    sync_closures(state).await?;
    let dir = match state.fixed() {
        true => None,
        false => Some(crate::people::directory::Directory::behind(&store).await?),
    };
    let mut keys = HashSet::new();
    for r in &written {
        let Some((who, via)) = reader_of(state, dir.as_ref(), scope, r) else {
            continue;
        };
        // No one written down reads as a superuser.
        let every_session = every_session(&store, scope, &who, &via, false).await;
        let reader = crate::browse::Reader {
            who: &who,
            every_session,
        };
        keys.insert(home::listed(state, scope, reader, &via, false).await);
    }
    home::unlisted(&scope.namespace(), &keys);
    Ok(keys.len())
}

/// One reader's reads made again ahead at a time across the server ([`reads_ahead`]), whatever the scopes.
static AHEAD_TURN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// The scopes whose loop ([`reads_ahead`]) runs, by namespace.
static READS_AHEAD: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Starts `scope`'s loop that makes its watched readers' reads again ahead ([`reads_ahead`]), unless it runs: for
/// each reader whose Home is worked out ahead ([`home`], from their ask or the warm-up).
pub(super) fn start_reads_ahead(state: &Arc<State>, scope: &Scope) {
    let Some(every) = reads_ahead_every() else {
        return;
    };
    if !READS_AHEAD.lock().unwrap().insert(scope.namespace()) {
        return;
    }
    let (state, scope) = (state.clone(), scope.clone());
    tokio::spawn(crate::loads::by(
        "reads_ahead",
        reads_ahead(state, scope, every),
    ));
}

/// Makes the reads beside the Home of `scope`'s watched readers ([`beside_home`], [`home::watched_users`]) again,
/// ahead of their next visit, every `every` while any is watched: each kept answer they read worked out at main's
/// state as it is then ([`crate::kept_answers::ahead`]), so a visit is answered from them without working any out in
/// the background. One reader's reads at a time across the server, one read at a time, each after the reads someone
/// waits on ([`crate::priority::pause_for_reads`]).
/// Made as the reader, through the request's own code, exactly as the warm-up makes them ([`prime_readers`]): from
/// the readers written down who still read the scope as they did, only those watched. Logs how many and how long,
/// never who.
async fn reads_ahead(state: Arc<State>, scope: Scope, every: Duration) {
    let ns = scope.namespace();
    loop {
        tokio::time::sleep(every).await;
        if home::watched_users(&ns).is_empty() {
            READS_AHEAD.lock().unwrap().remove(&ns);
            // One watched since the look above, whose watch found this loop still running, is this loop's.
            if home::watched_users(&ns).is_empty()
                || !READS_AHEAD.lock().unwrap().insert(ns.clone())
            {
                return;
            }
            continue;
        }
        // Not while memory is short (`crate::running::shed`): the next round makes them.
        if crate::running::shed("reads_ahead") {
            continue;
        }
        // One heavy background job at a time (`crate::priority::heavy_turn`).
        let _turn = crate::priority::heavy_turn().await;
        let t = Instant::now();
        match crate::kept_answers::ahead(make_ahead(&state, &scope)).await {
            Ok((readers, made, asked)) => eprintln!(
                "reads ahead: made {made} of {asked} reads of {readers} watched readers of {scope} again in {} ms",
                t.elapsed().as_millis()
            ),
            Err(e) => eprintln!("reads ahead: {scope}'s readers' reads not made again: {e:#}"),
        }
    }
}

/// One round of [`reads_ahead`]: how many readers, reads made and reads asked.
async fn make_ahead(state: &Arc<State>, scope: &Scope) -> Result<(usize, usize, usize)> {
    let store = state.store.read().unwrap().clone();
    let written = store.recent_readers_held(scope).await?;
    sync_closures(state).await?;
    let dir = match state.fixed() {
        true => None,
        false => Some(crate::people::directory::Directory::behind(&store).await?),
    };
    let mut once = HashSet::new();
    let (mut readers, mut made, mut asked) = (0, 0, 0);
    for r in &written {
        // Watched now: asked for their Home lately, or primed by the warm-up.
        if !home::watched_users(&scope.namespace()).contains(&r.user) {
            continue;
        }
        let Some((who, via)) = reader_of(state, dir.as_ref(), scope, r) else {
            continue;
        };
        if !once.insert(format!(
            "{}\n{via:?}",
            crate::kept_answers::reader_key(&who)
        )) {
            continue;
        }
        // Not the reads of the whole answer log, nor Traces' OpenTelemetry list (which scans every span of its
        // window): primed once, they are kept however old and worked out again as they are read.
        let reads: Vec<Value> = r
            .reads
            .iter()
            .filter_map(replayable)
            .filter(|q| !whole_log(q) && q["op"] != "otel_traces")
            .take(crate::recent_readers::MAX_READS)
            .collect();
        readers += 1;
        asked += reads.len();
        let Ok(_turn) = AHEAD_TURN.acquire().await else {
            break;
        };
        crate::priority::pause_for_reads().await;
        // No one written down reads as a superuser.
        let every_session = every_session(&store, scope, &who, &via, false).await;
        let reader = crate::browse::Reader {
            who: &who,
            every_session,
        };
        match beside_home(state, &store, scope, reader, &via, &reads, true).await {
            Ok((_, n)) => made += n,
            Err(e) => eprintln!("reads ahead: a reader of {scope} not made again: {e:#}"),
        }
    }
    Ok((readers, made, asked))
}

/// Works out the Home and the list of proposals of `scope`'s recent readers ([`crate::recent_readers`]) who still
/// read it as they did, so their first asks on this server are answered at once: [`prime_at_once`] at a time, until
/// `until` ([`prime_deadline`]; the rest go on in the background), and beside them the summaries of its skills
/// ([`crate::skill_review::warm`]). Those who don't read it as written any more are taken out of the file. Logs how
/// many and how long, never who.
pub(super) async fn prime_readers(
    state: &Arc<State>,
    store: &Store,
    scope: &Scope,
    until: tokio::time::Instant,
) {
    let at_once = prime_at_once();
    if at_once == 0 {
        return;
    }
    let t = Instant::now();
    let written = match store.recent_readers_held(scope).await {
        Ok(r) if r.is_empty() => {
            eprintln!("warm-up: no recent Home readers of {scope} written down to prime");
            return;
        }
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "warm-up: {scope}'s recent Home readers not read (their first asks work it out): {e:#}"
            );
            return;
        }
    };
    // Kept watched from the file once primed, whether or not the warm-up has time to prime them.
    start_keep_warm(state, scope);
    // The closures as the directory holds them now, which the readers' groups are worked out from.
    if let Err(e) = sync_closures(state).await {
        eprintln!("warm-up: the closures not read to prime {scope}'s Home readers with: {e:#}");
        return;
    }
    let dir = match state.fixed() {
        true => None,
        false => match crate::people::directory::Directory::behind(store).await {
            Ok(d) => Some(d),
            Err(e) => {
                eprintln!("warm-up: no directory to prime {scope}'s Home readers with: {e:#}");
                return;
            }
        },
    };
    // Each reader once, however many times they were written down.
    let mut once = HashSet::new();
    // With the reads they made, as a warm-up makes them again ([`replayable`]).
    type Primed = (Principal, SignIn, Vec<Value>);
    let readers: Vec<Primed> = written
        .iter()
        .filter_map(|r| {
            let (who, via) = reader_of(state, dir.as_ref(), scope, r)?;
            let reads = r
                .reads
                .iter()
                .filter_map(replayable)
                .take(crate::recent_readers::MAX_READS)
                .collect();
            Some((who, via, reads))
        })
        .filter(|(who, via, _)| {
            once.insert(format!("{}\n{via:?}", crate::kept_answers::reader_key(who)))
        })
        .collect();
    let asked: usize = readers.iter().map(|r| r.2.len()).sum();
    // Which reads those are, by op (`ls 20, lessons 1`): whether a page's read was written down at all.
    let asked_ops = {
        let mut ops: BTreeMap<&str, usize> = BTreeMap::new();
        for q in readers.iter().flat_map(|r| &r.2) {
            *ops.entry(q["op"].as_str().unwrap_or("?")).or_default() += 1;
        }
        ops.iter()
            .map(|(op, n)| format!("{op} {n}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (found, still) = (written.len(), readers.len());
    let gone = written
        .iter()
        .filter(|r| reader_of(state, dir.as_ref(), scope, r).is_none())
        .count();
    // Those who left or are disabled leave the file now, not only when a reader of the scope is written next.
    if gone > 0
        && dir.is_some()
        && let Err(e) = prune(state, store, scope).await
    {
        eprintln!("warm-up: {scope}'s recent Home readers not pruned: {e:#}");
    }
    if tokio::time::Instant::now() >= until {
        eprintln!(
            "warm-up: {still} recent Home readers of {scope} not primed: the warm-up's time for priming is spent"
        );
        return;
    }
    // Someone reads this scope in Studio: its Skills list's summaries are read beside their Home.
    let skills = {
        let (store, scope) = (store.clone(), scope.clone());
        tokio::spawn(crate::loads::by("skills_warm", async move {
            let t = Instant::now();
            // Not while memory is short (`crate::running::shed`): a visit works them out.
            if crate::running::shed("skills_warm") {
                return (Ok(0), t.elapsed());
            }
            (crate::skill_review::warm(&store, &scope).await, t.elapsed())
        }))
    };
    let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reads_done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dreams_done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let work = {
        let (done, settled, reads_done, dreams_done) = (
            done.clone(),
            settled.clone(),
            reads_done.clone(),
            dreams_done.clone(),
        );
        let (state, scope) = (state.clone(), scope.clone());
        async move {
            use futures::StreamExt;
            // Three passes over the readers, each [`prime_at_once`] at a time: every reader's Home first (what each
            // opens first), then their other reads, and the listings of a type's entities last (each a pass over
            // every fact, they were most of a large memory's priming, and a reader's Home waited behind another's
            // dozen of them). Past the deadline each pass goes on in the background, as before.
            // The reads of the whole answer log ([`whole_log`]) apart: made after all of it, without holding `/ready`.
            let readers: Arc<Vec<Split>> = Arc::new(
                readers
                    .into_iter()
                    .map(|(who, via, reads)| {
                        let (whole, reads): (Vec<Value>, Vec<Value>) =
                            reads.into_iter().partition(whole_log);
                        let (last, first) = reads.into_iter().partition(type_listing);
                        (who, via, first, last, whole)
                    })
                    .collect(),
            );
            // Whether each reader's Home was primed: their other reads are made only then, as before.
            let homes: Vec<bool> = futures::stream::iter(0..readers.len())
                .map(|i| {
                    let (state, scope, done, settled, readers) = (
                        state.clone(),
                        scope.clone(),
                        done.clone(),
                        settled.clone(),
                        readers.clone(),
                    );
                    async move {
                        let (who, via, _, _, _) = &readers[i];
                        // Not while memory is short (`crate::running::shed`): their first ask works it out.
                        if crate::running::shed("home_prime") {
                            return false;
                        }
                        // Named in a memory jump's line while it runs; never who.
                        let _running =
                            crate::running::running(format!("prime {scope}: a reader's Home"));
                        let store = state.store.read().unwrap().clone();
                        // No one written down reads as a superuser.
                        let every_session = every_session(&store, &scope, who, via, false).await;
                        let reader = crate::browse::Reader { who, every_session };
                        match home::prime(&state, &scope, reader, via, false).await {
                            Ok(whole) => {
                                done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if whole {
                                    settled.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                                true
                            }
                            Err(e) => {
                                eprintln!("warm-up: a Home of {scope} not primed: {e:#}");
                                false
                            }
                        }
                    }
                })
                .buffered(at_once)
                .collect()
                .await;
            // Those whose Home was primed. Each pass works out again what each reads as (`every_session`), as their
            // ask would then: a reader whose standing changed meanwhile is primed as they stand now.
            let primed: Vec<usize> = (0..readers.len()).filter(|i| homes[*i]).collect();
            // Worked out ahead, as the loop makes them again ([`reads_ahead`]): a visit before its first round is
            // answered from them without working any out again.
            futures::stream::iter(primed.clone())
                .for_each_concurrent(at_once, |i| {
                    let (state, scope, reads_done, dreams_done, readers) = (
                        state.clone(),
                        scope.clone(),
                        reads_done.clone(),
                        dreams_done.clone(),
                        readers.clone(),
                    );
                    async move {
                        let (who, via, first, _, _) = &readers[i];
                        if crate::running::shed("home_prime") {
                            return;
                        }
                        let _running =
                            crate::running::running(format!("prime {scope}: a reader's reads"));
                        let store = state.store.read().unwrap().clone();
                        let every_session = every_session(&store, &scope, who, via, false).await;
                        let reader = crate::browse::Reader { who, every_session };
                        match crate::kept_answers::ahead(beside_home(
                            &state, &store, &scope, reader, via, first, false,
                        ))
                        .await
                        {
                            Ok((dreams, made)) => {
                                if dreams {
                                    dreams_done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                                reads_done.fetch_add(made, std::sync::atomic::Ordering::Relaxed);
                            }
                            Err(e) => {
                                eprintln!("warm-up: a reader's reads of {scope} not primed: {e:#}")
                            }
                        }
                    }
                })
                .await;
            futures::stream::iter(primed.clone())
                .for_each_concurrent(at_once, |i| {
                    let (state, scope, reads_done, readers) = (
                        state.clone(),
                        scope.clone(),
                        reads_done.clone(),
                        readers.clone(),
                    );
                    async move {
                        let (who, via, _, last, _) = &readers[i];
                        if last.is_empty() || crate::running::shed("home_prime") {
                            return;
                        }
                        let _running =
                            crate::running::running(format!("prime {scope}: a reader's listings"));
                        let store = state.store.read().unwrap().clone();
                        let every_session = every_session(&store, &scope, who, via, false).await;
                        let reader = crate::browse::Reader { who, every_session };
                        match crate::kept_answers::ahead(replay_reads(
                            &state, &store, &scope, reader, via, last,
                        ))
                        .await
                        {
                            Ok(made) => {
                                reads_done.fetch_add(made, std::sync::atomic::Ordering::Relaxed);
                            }
                            Err(e) => eprintln!(
                                "warm-up: a reader's listings of {scope} not primed: {e:#}"
                            ),
                        }
                    }
                })
                .await;
            if primed.iter().any(|i| !readers[*i].4.is_empty()) {
                tokio::spawn(crate::loads::by(
                    "home_prime",
                    prime_whole_log(state, scope, readers.clone(), primed),
                ));
            }
        }
    };
    // Past the budget the rest go on in the background, and the warm-up goes on to the next scope.
    // Boxed: every reader's Home is in it, and a spawned future is built on the stack before it is moved to the heap.
    let mut work = tokio::spawn(crate::loads::by("home_prime", Box::pin(work)));
    let in_time = tokio::time::timeout_at(until, &mut work).await.is_ok();
    let n = |a: &Arc<std::sync::atomic::AtomicUsize>| a.load(std::sync::atomic::Ordering::Relaxed);
    // Those past the budget say when they are done too, so the log shows whether they were primed at all.
    if !in_time {
        let scope = scope.clone();
        let (done, settled, reads_done, dreams_done) = (
            done.clone(),
            settled.clone(),
            reads_done.clone(),
            dreams_done.clone(),
        );
        let asked_ops = asked_ops.clone();
        tokio::spawn(async move {
            let _ = work.await;
            let n = |a: &Arc<std::sync::atomic::AtomicUsize>| {
                a.load(std::sync::atomic::Ordering::Relaxed)
            };
            eprintln!(
                "warm-up: primed the Home of {} of {still} recent readers of {scope} in the background ({} with every part, {} admins' dream decisions, {} of their {asked} other Studio reads: {asked_ops}) in {} ms",
                n(&done),
                n(&settled),
                n(&dreams_done),
                n(&reads_done),
                t.elapsed().as_millis(),
            );
        });
    }
    eprintln!(
        "warm-up: primed the Home of {} of {still} recent readers of {scope}, {at_once} at a time ({} with every part, {} admins' dream decisions, {} of their {asked} other Studio reads ({asked_ops}), {gone} of {found} written down no longer read it so) in {} ms{}",
        n(&done),
        n(&settled),
        n(&dreams_done),
        n(&reads_done),
        t.elapsed().as_millis(),
        match in_time {
            true => "",
            false => "; the rest go on in the background",
        }
    );
    match tokio::time::timeout_at(until, skills).await {
        Ok(Ok((Ok(n), took))) => eprintln!(
            "warm-up: read the summaries of {n} skills of {scope} in {} ms",
            took.as_millis()
        ),
        Ok(Ok((Err(e), _))) => {
            eprintln!(
                "warm-up: {scope}'s skills not summarised (their first list reads them): {e:#}"
            )
        }
        Ok(Err(e)) => eprintln!("warm-up: {scope}'s skills not summarised: {e}"),
        Err(_) => {
            eprintln!("warm-up: {scope}'s skills are still being summarised in the background")
        }
    }
}
