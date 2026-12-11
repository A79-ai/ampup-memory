//! What the caller's own sessions taught the memory as they land: `/browse` op `landing`, for a page that watches a
//! first index (or any run of sessions) arrive. Each of the caller's sessions that reached the store at or after
//! `since`, newest first, with whether extraction has read it yet and the facts it left, and the notes the server
//! kept from what the person typed since then.
//!
//! The page asks again every few seconds and gets the whole picture each time, never a diff: what it already shows
//! is matched by id (`session`, `fact_id`), so a repeated or a lost poll changes nothing, a closed tab picks up where
//! the store is, and nothing needs a cursor the server keeps. A session counts as read only once the read is on main
//! as the caller sees it ([`crate::Store::episode_reads`]), the same commit as its facts: a session is never shown
//! read while the facts that read made are still beyond the caller.
//!
//! Only the caller's own: their own sessions' records and their own kept notes, as they may read them.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Value, json};

use crate::browse::{Ep, bad};
use crate::search::{Cited, Filter};
use crate::{FAILED_TRY, Principal, Session, Store};

/// Sessions a call lists unless it asks for fewer: a first index sends a month, a few dozen for most people.
const SESSIONS: usize = 60;
/// The most sessions one call lists.
const MAX_SESSIONS: usize = 200;
/// The most kept notes one call lists.
const KEPT: usize = 50;

/// One session of the caller's as it landed.
struct Landed<'a> {
    id: &'a str,
    /// Its episodes the store holds: its record, and its conversation kept as it went.
    episodes: Vec<&'a Ep>,
    received_at: i64,
    occurred_at: i64,
}

/// Each reader's `landing`, by memory state ([`crate::kept_answers`]): a page watching an index land asks it every few
/// seconds and Get started on every open, and working it out reads every episode's source, the extraction records of
/// the caller's sessions and the facts citing them (a second or more on a large memory). Kept by the reader exactly
/// (who, and every group they read as), `since` and `limit`; a return visit is answered at once while the next is
/// worked out, never past a loss (a forgotten or deleted session, an erasure). A server that starts, and one that lost
/// something, works it out again for the readers written down as asking it (`home_readers` in [`crate::server`]).
static LANDED: std::sync::LazyLock<crate::kept_answers::Kept<Value>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new(200)
            .however_old()
            .sized("landing", crate::kept_answers::value_bytes)
    });

/// Answers `landing`: `since` (microseconds; default: all), `limit` (sessions). Kept ([`LANDED`]) for main as it is
/// now; a read of a branch or of a past state works it out itself.
pub async fn run(store: &Store, session: &Session, who: &Principal, req: &Value) -> Result<Value> {
    let (since, limit) = asked(req)?;
    let Some(at) = crate::browse::main_at(store, session).await else {
        return landed(store, session, who, since, limit).await;
    };
    let key = format!("{}\n{since}\n{limit}", crate::kept_answers::reader_key(who));
    let (store2, session2, who2) = (store.clone(), session.clone(), who.clone());
    let kept = LANDED
        .get(
            &session.scope().namespace(),
            &key,
            at,
            true,
            || async move { landed(&store2, &session2, &who2, since, limit).await },
        )
        .await?;
    let mut answer = (*kept).clone();
    // When it was answered, not when it was worked out.
    answer["now"] = json!(crate::now_micros());
    Ok(answer)
}

/// `since` and `limit` as asked.
fn asked(req: &Value) -> Result<(i64, usize)> {
    let since = match &req["since"] {
        Value::Null => 0,
        v => v
            .as_i64()
            .filter(|t| *t >= 0)
            .ok_or_else(|| bad("since is a time in microseconds since the epoch"))?,
    };
    let limit = match &req["limit"] {
        Value::Null => SESSIONS,
        v => v
            .as_u64()
            .filter(|n| *n >= 1)
            .map_or(Err(bad("limit is a positive integer")), |n| {
                Ok((n as usize).min(MAX_SESSIONS))
            })?,
    };
    Ok((since, limit))
}

/// `landing` worked out at `session`'s state.
async fn landed(
    store: &Store,
    session: &Session,
    who: &Principal,
    since: i64,
    limit: usize,
) -> Result<Value> {
    let me = who.user();
    // Only the caller's own session records and kept notes are copied out, told by each row's source as it lies in
    // the table (the loop below keeps exactly these): the memory's other episodes, hundreds of thousands on a large
    // one, are passed over, not listed.
    let theirs = |source: &str| {
        crate::profile::author_of(source).is_some_and(|(author, rest)| {
            author.eq_ignore_ascii_case(me)
                && (crate::keep::is_kept(rest) || rest.starts_with(crate::SESSION_SOURCE))
        })
    };
    let eps = crate::browse::episodes_sourced(store, session, who, theirs).await?;

    // The caller's own session records by session, and their own kept notes, that landed since `since`.
    let mut by_session: BTreeMap<&str, Landed> = BTreeMap::new();
    let mut kept: Vec<&Ep> = vec![];
    for e in &eps {
        let Some((author, rest)) = crate::profile::author_of(&e.source) else {
            continue;
        };
        if !author.eq_ignore_ascii_case(me) {
            continue;
        }
        if crate::keep::is_kept(rest) {
            if e.recorded_at >= since {
                kept.push(e);
            }
            continue;
        }
        let Some(id) = rest
            .strip_prefix(crate::SESSION_SOURCE)
            .map(|r| r.split(':').next().unwrap_or(r))
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let s = by_session.entry(id).or_insert_with(|| Landed {
            id,
            episodes: vec![],
            received_at: i64::MAX,
            occurred_at: i64::MAX,
        });
        s.episodes.push(e);
        s.received_at = s.received_at.min(e.recorded_at);
        s.occurred_at = s.occurred_at.min(e.occurred_at);
    }
    // A session is listed by when it first reached the store; one that landed before `since` isn't this run's.
    let mut landed: Vec<Landed> = by_session
        .into_values()
        .filter(|s| s.received_at >= since)
        .collect();
    let received = landed.len();
    landed.sort_by_key(|s| (std::cmp::Reverse(s.received_at), s.id));
    landed.truncate(limit);
    kept.sort_by_key(|e| std::cmp::Reverse(e.recorded_at));
    kept.truncate(KEPT);

    // Which of those episodes extraction has read, on main as the caller sees it, and the facts that cite them.
    let ids: HashSet<String> = landed
        .iter()
        .flat_map(|s| s.episodes.iter().map(|e| e.id.clone()))
        .chain(kept.iter().map(|e| e.id.clone()))
        .collect();
    // Titled by the first thing asked in the session's record: read beside what extraction read and the facts.
    let records: Vec<String> = landed
        .iter()
        .filter_map(|s| s.episodes.iter().max_by_key(|e| (e.recorded_at, &e.id)))
        .map(|e| e.id.clone())
        .collect();
    let read_and_cited = async {
        let reads = store.episode_reads(session, &ids).await?;
        crate::phases::mark("landing reads read");
        let cited = Filter::Cites(Cited {
            label: "landing".into(),
            ids: Arc::new(ids.iter().cloned().collect::<BTreeSet<_>>()),
        });
        let facts = match ids.is_empty() {
            true => vec![],
            false => session.read_where(store, who, &cited, None).await?,
        };
        crate::phases::mark("landing facts read");
        anyhow::Ok((reads, facts))
    };
    let titles = async {
        let bodies = store.episode_bodies(session.scope(), records).await?;
        crate::phases::mark("landing titles read");
        anyhow::Ok(bodies)
    };
    let ((reads, facts), bodies) = tokio::try_join!(read_and_cited, titles)?;
    let mut facts_of: BTreeMap<&str, Vec<&crate::Fact>> = BTreeMap::new();
    for f in &facts {
        for ep in f.source_episodes.iter() {
            facts_of.entry(ep.as_ref()).or_default().push(f);
        }
    }
    let fact = |f: &crate::Fact| {
        json!({"fact_id": f.fact_id, "entity": f.entity, "entity_type": f.entity_type, "predicate": f.predicate,
               "value": f.value, "valid_from": f.valid_from})
    };

    let mut read_n = 0;
    let sessions: Vec<Value> = landed
        .iter()
        .map(|s| {
            // Read when any of its episodes was, by any extractor, and not only tried and failed.
            let read = s.episodes.iter().any(|e| {
                reads
                    .get(&e.id)
                    .is_some_and(|r| r.iter().any(|(_, n)| *n != FAILED_TRY))
            });
            read_n += usize::from(read);
            let mut seen = BTreeSet::new();
            let taught: Vec<Value> = s
                .episodes
                .iter()
                .flat_map(|e| facts_of.get(e.id.as_str()).into_iter().flatten())
                .filter(|f| seen.insert(&f.fact_id))
                .map(|f| fact(f))
                .collect();
            let title = s
                .episodes
                .iter()
                .max_by_key(|e| (e.recorded_at, &e.id))
                .and_then(|e| bodies.get(&e.id))
                .map(|b| crate::browse::title(&String::from_utf8_lossy(b)))
                .unwrap_or_default();
            json!({"session": s.id, "title": title, "occurred_at": s.occurred_at,
                   "received_at": s.received_at, "read": read, "facts": taught})
        })
        .collect();
    let kept: Vec<Value> = kept
        .iter()
        .flat_map(|e| {
            facts_of
                .get(e.id.as_str())
                .into_iter()
                .flatten()
                .map(move |f| {
                    let mut v = fact(f);
                    v["learned_at"] = json!(e.recorded_at);
                    v["origin"] = json!("stated");
                    v
                })
        })
        .collect();
    Ok(json!({
        "since": since,
        "now": crate::now_micros(),
        "received": received,
        "read": read_n,
        "sessions": sessions,
        "kept": kept,
    }))
}
