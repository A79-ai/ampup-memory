//! Who opened Studio's Home lately, written down ([`crate::recent_readers`]) so a server that just started works
//! their Home out before it says it is ready ([`prime_readers`], from the warm-up): their first visit after a deploy
//! is answered from it at once, as a return visit is.
//!
//! - **Written down.** Each Home ask on main notes its reader ([`seen`]): who they are, the groups they read as and
//!   how they signed in, as the ask had them. Only a member's own sign-in (or a local server's one caller): a key's,
//!   a platform's or a recorder's is never written, nor an operator's or a super admin's (who read every org, and
//!   whose reads are no org's to record), nor anything that signs someone in. Written by this server
//!   every [`flush_every`] at most, and a reader already written only once [`WRITTEN_FOR`] has passed: not a write
//!   per read. A write merges with what other servers wrote, and keeps only readers who still read the scope.
//! - **Their reads.** Beside each reader, the other Studio reads they made on main that answer from a kept answer
//!   (the listings, the advice list and page, the lessons, what each source taught), as they asked them ([`read`],
//!   [`replayable`]), in fixed shapes alone: never a name, a key, a cursor or a path into memory.
//! - **Primed.** At start, each scope's readers who still read it as they did (the directory still gives them the
//!   scope, they aren't disabled) have their Home, their list of proposals and those reads worked out, as they ask
//!   them, [`prime_at_once`] readers at a time. A scope with readers has its skills' summaries read beside them.
//!   Every scope's priming shares one deadline ([`prime_deadline`]): at most [`prime_budget`] after the warm-up
//!   began, and never past half the warm-up's bound on `/ready`. Those not written down any more (they left, or are
//!   disabled) are taken out of the file then.
//! - **Never another's.** A Home worked out here is kept under its reader's key (who they are, every group they read
//!   as, how they signed in, and their standing as the directory says now), as every Home worked out ahead is: only
//!   an ask whose own key is the same is answered from it. Their other reads are made as the reader, through the
//!   request's own code, and kept by it under that reader's key as when they ask. A reader whose sign-in, groups or standing changed since
//!   they were written down has another key, so their ask works its answer out as if none was primed.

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

/// How many readers' Homes the warm-up works out at once (`AMPUP_MEMORY_PRIME_AT_ONCE`, default 4; 0: none).
fn prime_at_once() -> usize {
    std::env::var("AMPUP_MEMORY_PRIME_AT_ONCE")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(4)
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

/// How a reader read, as written down: what [`reader_of`] makes their principal and sign-in again from. Never a
/// credential.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ReadsAs {
    /// The groups they read as (the org's own included, as their ask had it).
    groups: Vec<String>,
    superuser: bool,
    sign_in: SignedIn,
}

/// A person's sign-in ([`SignIn`]) without anything a key, a platform or a recorder signs in with: those aren't
/// written down.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
}

impl SignedIn {
    /// `via` as written down: none for a sign-in that isn't a member's own (a key, a platform's or its tenant's, a
    /// provisioner's, a recorder's, an operator's, a super admin's), or a local server's one caller.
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
        } = via.clone();
        if key.is_some()
            || provisioner.is_some()
            || platform.is_some()
            || tenant.is_some()
            || recorded
            || operator
            || super_admin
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
        })
    }

    fn sign_in(&self) -> SignIn {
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
            super_admin: false,
            recorded: false,
            local_admin: self.local_admin.clone(),
            provisioner: None,
            platform: None,
            tenant: None,
            read_only: self.read_only,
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
}

/// Another Studio read `req` on `scope`'s main by `who`: noted beside them when it answers from a kept answer and
/// names no one else ([`replayable`]), so a new server works it out for them too.
pub(super) fn read(
    state: &Arc<State>,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
    req: &Value,
) {
    if let Some(q) = replayable(req) {
        note(state, scope, who, via, superuser, Some(q));
    }
}

/// A Studio read (`/browse`, `/lessons`, `/advice/list`, the MCP `list_advice`, the Skills list) a warm-up may make
/// again as its reader: one that answers from a kept answer, in one of a few fixed shapes, as it was asked. Only
/// these fields, each a number, a boolean or one of a few fixed words, never a name, a key, a cursor or a path into
/// memory (so nothing recorded outlives what it named): the top of the entities, sessions, sources, notes or skills
/// (`ls`, with its `limit`), the advice list by its space (the rest only filters what is kept), the advice page over
/// some days, the lessons (their space, days, page and how they are shown), what the sources taught (`top`), and the
/// Skills list (its origin, whether only those proposed). Anything else isn't recorded.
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
    let spaces = ["mine", "team", "all"];
    let ok = match op {
        "ls" => {
            only(&["limit"], &["path"])
                && o.get("path").and_then(Value::as_array).is_some_and(|p| {
                    p.len() == 1
                        && p[0].as_str().is_some_and(|f| {
                            ["entities", "sessions", "sources", "notes", "skills"].contains(&f)
                        })
                })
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
        "lessons" => {
            only(
                &["days", "limit", "page", "probe", "count", "as_usage"],
                &["space", "show"],
            ) && words("space", &spaces)
                && words("show", &["", "team", "mine"])
        }
        "sources" => only(&["top"], &[]),
        "skills_list" => only(&["proposed"], &["origin"]) && words("origin", &["repo", "compiled"]),
        _ => false,
    };
    ok.then(|| req.clone())
}

/// Takes out of `scope`'s file those who no longer read it as written, as the directory says now: never by a
/// directory read lately (one that doesn't show a reader yet would take them out), and from the file as it is now
/// (another server may have written since it was read for priming).
async fn prune(state: &Arc<State>, store: &Store, scope: &Scope) -> Result<()> {
    let dir = crate::people::directory::Directory::fresh(store).await?;
    let now = store.recent_readers(scope).await?;
    let kept: Vec<RecentReader> = now
        .iter()
        .filter(|r| reader_of(state, Some(&dir), scope, r).is_some())
        .cloned()
        .collect();
    if kept.len() < now.len() {
        store.put_recent_readers(scope, kept).await?;
    }
    Ok(())
}

/// Makes `q` ([`replayable`]) again as `reader`, through the request's own code: the Skills list's, or browse's.
async fn replay(
    store: &Store,
    session: &Session,
    reader: crate::browse::Reader<'_>,
    q: &Value,
) -> Result<()> {
    match q["op"].as_str() {
        Some("skills_list") => {
            let origin = match q["origin"].as_str() {
                Some("repo") => Some(crate::skill_review::Origin::Repo),
                Some("compiled") => Some(crate::skill_review::Origin::Compiled),
                _ => None,
            };
            let proposed = q["proposed"].as_bool().unwrap_or(false);
            crate::skill_review::list(store, session, reader.who, origin, proposed).await?;
        }
        _ => {
            Box::pin(crate::browse::run(store, session, reader, q)).await?;
        }
    }
    Ok(())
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
    // A reader of everything (an operator's or a super admin's own sign-in) isn't written down.
    if who.reads_all() {
        return;
    }
    let Some(sign_in) = SignedIn::of(via) else {
        return;
    };
    let reads_as = ReadsAs {
        groups: who.groups().to_vec(),
        superuser,
        sign_in,
    };
    let Ok(value) = serde_json::to_value(&reads_as) else {
        return;
    };
    let id = format!("{}\n{value}", who.user());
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
    FLUSHING.call_once(|| {
        tokio::spawn(crate::loads::by("home_readers", flush(state.clone())));
    });
}

/// Writes the readers this server saw that are due ([`WRITTEN_FOR`]), every [`flush_every`], for as long as it runs.
async fn flush(state: Arc<State>) {
    loop {
        tokio::time::sleep(flush_every()).await;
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
            match write(&state, &scope, due.iter().map(|(_, r)| r.clone()).collect()).await {
                Ok(kept) => {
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
}

/// `seen` written into `scope`'s readers as other servers left them: each reader once, as last seen, and only those
/// who still read the scope as they did (the directory read now). What it wrote.
async fn write(
    state: &Arc<State>,
    scope: &Scope,
    seen: Vec<RecentReader>,
) -> Result<Vec<RecentReader>> {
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
    let mut readers = merged;
    let dir = match state.fixed() {
        true => None,
        false => Some(crate::people::directory::Directory::fresh(&store).await?),
    };
    readers.retain(|r| reader_of(state, dir.as_ref(), scope, r).is_some());
    let readers = crate::recent_readers::bounded(readers);
    store.put_recent_readers(scope, readers.clone()).await?;
    Ok(readers)
}

/// `r` as this server writes a reader down; none when what was written doesn't read.
fn canonical(mut r: RecentReader) -> Option<RecentReader> {
    let reads_as: ReadsAs = serde_json::from_value(r.reads_as).ok()?;
    r.reads_as = serde_json::to_value(reads_as).ok()?;
    r.reads = r.reads.iter().filter_map(replayable).collect();
    Some(r)
}

/// A reader written down as they read `scope`: their principal, sign-in and whether they are a superuser, when they
/// still read it so (the directory `dir`, read lately, gives them it, and they aren't disabled). None otherwise, or
/// when what was written doesn't read.
fn reader_of(
    state: &State,
    dir: Option<&crate::people::directory::Directory>,
    scope: &Scope,
    r: &RecentReader,
) -> Option<(Principal, SignIn, bool)> {
    let reads_as: ReadsAs = serde_json::from_value(r.reads_as.clone()).ok()?;
    let via = reads_as.sign_in.sign_in();
    let mut ids = vec![r.user.clone()];
    ids.extend(via.unverified.clone());
    if state.closures.any_disabled(&ids) {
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
    let who = Principal::from_parts(r.user.clone(), reads_as.groups);
    Some((who, via, reads_as.superuser))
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
    let written = match store.recent_readers(scope).await {
        Ok(r) if r.is_empty() => return,
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "warm-up: {scope}'s recent Home readers not read (their first asks work it out): {e:#}"
            );
            return;
        }
    };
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
    type Primed = (Principal, SignIn, bool, Vec<Value>);
    let readers: Vec<Primed> = written
        .iter()
        .filter_map(|r| {
            let (who, via, su) = reader_of(state, dir.as_ref(), scope, r)?;
            let reads = r
                .reads
                .iter()
                .filter_map(replayable)
                .take(crate::recent_readers::MAX_READS)
                .collect();
            Some((who, via, su, reads))
        })
        .filter(|(who, via, su, _)| {
            once.insert(format!(
                "{}\n{via:?}\n{su}",
                crate::kept_answers::reader_key(who)
            ))
        })
        .collect();
    let asked: usize = readers.iter().map(|r| r.3.len()).sum();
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
            (crate::skill_review::warm(&store, &scope).await, t.elapsed())
        }))
    };
    let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reads_done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let work = {
        let (done, settled, reads_done) = (done.clone(), settled.clone(), reads_done.clone());
        let (state, scope) = (state.clone(), scope.clone());
        async move {
            use futures::StreamExt;
            futures::stream::iter(readers)
                .for_each_concurrent(at_once, |(who, via, superuser, reads)| {
                    let (state, scope) = (state.clone(), scope.clone());
                    let (done, settled, reads_done) =
                        (done.clone(), settled.clone(), reads_done.clone());
                    async move {
                        let store = state.store.read().unwrap().clone();
                        let every_session =
                            every_session(&store, &scope, &who, &via, superuser).await;
                        let reader = crate::browse::Reader {
                            who: &who,
                            every_session,
                        };
                        let primed = async {
                            let whole =
                                home::prime(&state, &scope, reader, &via, superuser).await?;
                            // Their list of proposals (Review's, and the first page opened from Home), as `/admin`
                            // lists it for them: kept by who they are and every group they read as, as there.
                            if let Some(org) = scope.org_name() {
                                governance::proposals_kept(&store, &scope, &as_member(&who, org))
                                    .await?;
                            }
                            // Their other Studio reads, as they asked them, on main as a request reads it.
                            if !reads.is_empty() {
                                let session =
                                    crate::workspace::read_session(&store, &scope, None, None)
                                        .await?;
                                for q in &reads {
                                    // One that fails (a folder gone since) is left to its next read.
                                    if replay(&store, &session, reader, q).await.is_ok() {
                                        reads_done
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                    }
                                }
                            }
                            anyhow::Ok(whole)
                        };
                        match primed.await {
                            Ok(whole) => {
                                done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                if whole {
                                    settled.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                }
                            }
                            Err(e) => eprintln!("warm-up: a Home of {scope} not primed: {e:#}"),
                        }
                    }
                })
                .await
        }
    };
    // Past the budget the rest go on in the background, and the warm-up goes on to the next scope.
    let work = tokio::spawn(crate::loads::by("home_prime", work));
    let in_time = tokio::time::timeout_at(until, work).await.is_ok();
    let n = |a: &Arc<std::sync::atomic::AtomicUsize>| a.load(std::sync::atomic::Ordering::Relaxed);
    eprintln!(
        "warm-up: primed the Home of {} of {still} recent readers of {scope} ({} with every part, {} of their {asked} other Studio reads, {gone} of {found} written down no longer read it so) in {} ms{}",
        n(&done),
        n(&settled),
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
