//! Notes as facts. A note (what a person asked to be remembered, what the server kept from what they said, what
//! the team shares once enough people said the same) is an episode with its ACL; each is also a fact
//! ([`crate::note_fact`]) citing that episode alone. A fact is read only by who may read every episode it cites, so
//! the note's ACL is the fact's: a person's note stays theirs, a shared one is everyone's in its scope, and a
//! forget, an offboarding or a retention rule that takes the note takes its fact. Nothing files notes by path:
//! the Explorer lists them as the facts the reader may read (`crate::browse`), and search finds them as it finds
//! any fact.
//!
//! A note's fact is written with it, in the same commit ([`facts_of`]); [`backfill`] writes the fact of every note
//! written before, or by a path that didn't.

use std::collections::{BTreeSet, HashMap};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::{Episode, Fact, Scope, Store};

/// The most of a note its fact holds, in characters: a note is a sentence or a few, not a document.
const TEXT_MAX: usize = 4000;
/// Who writes the facts of notes written before.
const ACTOR: &str = "memstore:notes";
/// How often a scope's notes are checked for one without its fact, in this process.
const BACKFILL_EVERY: Duration = Duration::from_secs(6 * 3600);
/// The most facts one commit of a backfill writes.
const BACKFILL_CHUNK: usize = 200;

/// Whether `source` is a note's: a person's (kept by the server, or remembered under a plain source; a hook's
/// session note, a transcript, a session's record or a run's trace each name more than one segment) or the team's
/// shared ones.
pub fn is_note(source: &str) -> bool {
    crate::profile::author_of(source).is_some_and(|(author, rest)| {
        if author == crate::keep::SHARER {
            return rest == "shared";
        }
        crate::keep::is_kept(rest) || (!rest.contains(':') && crate::profile::is_note(rest))
    })
}

/// Whether `source` is one of the team's shared notes.
pub fn is_shared(source: &str) -> bool {
    crate::profile::author_of(source)
        .is_some_and(|(author, rest)| author == crate::keep::SHARER && rest == "shared")
}

/// Whether the writer of note `source` may still have it in `scope`: not disabled, not removed from its org, and the
/// org not being deleted. The team's shared notes are the org's.
fn still_theirs(dir: &crate::people::directory::Directory, scope: &Scope, source: &str) -> bool {
    if let Some(org) = scope.org_name()
        && (dir.purging.contains(org) || dir.purged.contains(org))
    {
        return false;
    }
    let Some((author, _)) = crate::profile::author_of(source) else {
        return false;
    };
    if author == crate::keep::SHARER {
        return true;
    }
    let id = crate::people::directory::user_id(author);
    if dir.disabled.get(&id) == Some(&true) {
        return false;
    }
    match scope.org_name() {
        Some(org) => dir.orgs.get(org).is_some_and(|o| !o.removed(&id)),
        None => true,
    }
}

/// The fact of note `id` with `source` and `body`, said at `at`: none for what isn't a note, or says nothing.
pub fn fact_of(id: &str, source: &str, body: &[u8], at: i64) -> Option<Fact> {
    if !is_note(source) {
        return None;
    }
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut value: String = text.chars().take(TEXT_MAX).collect();
    if text.chars().count() > TEXT_MAX {
        value.push('…');
    }
    let mut tags = vec![crate::NOTE.to_string()];
    if is_shared(source) {
        tags.push("team".into());
    }
    Some(crate::note_fact(id, &value, at, tags))
}

/// The facts of the notes among `eps`, to commit with them: a version of a document (starter memory) is none.
pub fn facts_of(eps: &[Episode]) -> Vec<Fact> {
    eps.iter()
        .filter(|e| e.document.is_none())
        .filter_map(|e| fact_of(&e.episode_id, &e.source, &e.body, e.occurred_at))
        .collect()
}

/// When each scope's notes were last checked, in this process.
static CHECKED: LazyLock<Mutex<HashMap<Scope, Instant>>> = LazyLock::new(Default::default);

/// Writes the fact of each note of `scope` that has none: one written before notes were facts, or by a path that
/// didn't write it. A note forgotten (its ACL no one's) or retracted gets none: nothing is written of what a forget
/// took. Once per [`BACKFILL_EVERY`] a scope, in this process. Answers how many were written.
pub async fn backfill(store: &Store, scope: &Scope) -> Result<usize> {
    {
        let checked = CHECKED.lock().unwrap();
        if checked
            .get(scope)
            .is_some_and(|t| t.elapsed() < BACKFILL_EVERY)
        {
            return Ok(0);
        }
    }
    use crate::aggregate::StoreAggregates;
    let view = store.aggregation_view(scope).await?;
    let have: BTreeSet<&str> = view
        .facts
        .iter()
        .filter(|f| crate::is_note_fact(f))
        .flat_map(|f| f.source_episodes.iter().map(String::as_str))
        .collect();
    let missing: Vec<(&str, &str, i64)> = view
        .episodes
        .iter()
        .filter(|e| is_note(&e.source) && !have.contains(e.id.as_str()))
        .filter(|e| !e.acl.is_empty() && !e.acl.iter().any(|a| a == crate::FORGOTTEN))
        .map(|e| (e.id.as_str(), e.source.as_str(), e.occurred_at))
        .collect();
    let mut wrote = 0;
    for chunk in missing.chunks(BACKFILL_CHUNK) {
        let ids = chunk.iter().map(|(id, _, _)| id.to_string()).collect();
        let bodies = store.episode_bodies(scope, ids).await?;
        // Read again just before writing: a person removed from the org (forgotten, offboarded) or disabled since,
        // or the org being deleted, has no fact written of their notes while their erasure runs.
        let dir = store.directory().await?;
        let facts: Vec<Fact> = chunk
            .iter()
            .filter(|(_, source, _)| still_theirs(&dir.dir, scope, source))
            .filter_map(|(id, source, at)| fact_of(id, source, bodies.get(*id)?, *at))
            .collect();
        if facts.is_empty() {
            continue;
        }
        store.commit(scope, ACTOR, &[], &facts).await?;
        wrote += facts.len();
    }
    CHECKED
        .lock()
        .unwrap()
        .insert(scope.clone(), Instant::now());
    if wrote > 0 {
        eprintln!("notes: {scope}: wrote the facts of {wrote} notes written before");
    }
    Ok(wrote)
}

/// What [`renote`] found, and did unless it was a dry run.
#[derive(Debug, Default, serde::Serialize)]
pub struct Renoted {
    /// Old notes (no fact of their own, or written before the cutoff): deleted unless kept again word for word.
    pub old_notes: usize,
    /// Sessions whose person's words are read again.
    pub sessions: usize,
    /// The people they are of.
    pub people: usize,
    /// With `preview`: the person's notes now, and what each session read would keep.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<serde_json::Value>,
}

/// Which of [`renote`]'s sessions to read, and whether to write.
#[derive(Debug, Default)]
pub struct Renote {
    /// Only this person's sessions.
    pub person: Option<String>,
    /// At most this many sessions a person, their first.
    pub limit: Option<usize>,
    /// Write nothing, delete nothing: answer the person's notes now and what each session would keep. Needs a
    /// `person`.
    pub preview: bool,
}

/// How many people's sessions [`renote`] reads at once (each person's in order, oldest first).
const RENOTE_PARALLEL: usize = 4;

/// Notes again from what people said: reads each person's sessions again, oldest first, keeping what they show they
/// want honoured as a note of theirs with its fact, as each session's end would ([`crate::keep::from_user_but`]),
/// then deletes every note of `scope` with no fact of its own (one written before notes were facts), and with
/// `written_before` (in microseconds) every note written before it whatever its fact (one a backfill gave its fact),
/// that the reading didn't keep again word for word (a note's id is its source and text, and a deleted id stays deleted). The notes
/// to go are not what the reading compares with, so what they said is kept again if the sessions say it. A recorder
/// key's or a program's session is not read, nor one of someone removed, disabled or whose org is going. The team's
/// shared notes come back as [`crate::keep::share`] finds them again. With `dry_run` nothing is written: it answers
/// what it would do. The reading and the deleting run in the background; they log their progress.
pub async fn renote(
    store: &crate::Store,
    scope: &crate::Scope,
    actor: &str,
    written_before: Option<i64>,
    dry_run: bool,
    which: Renote,
) -> anyhow::Result<Renoted> {
    anyhow::ensure!(
        !which.preview || which.person.is_some(),
        "a preview is of one person's sessions: name the person"
    );
    use crate::aggregate::StoreAggregates;
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
    let view = store.aggregation_view(scope).await?;
    let have: BTreeSet<&str> = view
        .facts
        .iter()
        .filter(|f| crate::is_note_fact(f))
        .flat_map(|f| f.source_episodes.iter().map(String::as_str))
        .collect();
    let old: HashSet<String> = view
        .episodes
        .iter()
        .filter(|e| is_note(&e.source))
        .filter(|e| {
            !have.contains(e.id.as_str()) || written_before.is_some_and(|t| e.occurred_at < t)
        })
        .map(|e| e.id.clone())
        .collect();
    // Each session's words: its transcript once it ended (`<signed>memstore:session:<id>`), else the newest of its
    // conversation so far (`…:conversation`), by the signature it was written under; one forgotten is none.
    let mut text_of: HashMap<(String, String), (bool, i64, String)> = HashMap::new();
    for e in &view.episodes {
        if e.acl.is_empty() || e.acl.iter().any(|a| a == crate::FORGOTTEN) {
            continue;
        }
        let Some((author, rest)) = crate::profile::author_of(&e.source) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix(crate::SESSION_SOURCE) else {
            continue;
        };
        let (id, ended) = match rest.strip_suffix(":conversation") {
            Some(id) => (id, false),
            None => (rest, true),
        };
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            continue;
        }
        let key = (author.to_string(), id.to_string());
        let better = match text_of.get(&key) {
            None => true,
            Some((was_ended, at, _)) => (ended, e.occurred_at) > (*was_ended, *at),
        };
        if better {
            text_of.insert(key, (ended, e.occurred_at, e.id.clone()));
        }
    }
    let dir = store.directory().await?;
    let mut by_person: BTreeMap<String, Vec<(i64, crate::qa_log::Logged, String, String)>> =
        BTreeMap::new();
    for l in crate::sessions::list(store, scope).await? {
        if which.person.as_ref().is_some_and(|p| *p != l.asker) {
            continue;
        }
        if l.session.is_none()
            || crate::sessions::recorded(&l)
            || crate::sessions::automated(&l)
            || !crate::sessions::still_theirs(&dir.dir, scope, &l)
        {
            continue;
        }
        // Only what the session's own asker wrote, signed as theirs.
        let Some((_, _, ep)) = text_of.get(&(l.asker.clone(), l.answer_id.clone())) else {
            continue;
        };
        let (signed, ep) = (
            format!("{}:{}:", crate::REMEMBER_SOURCE, l.asker),
            ep.clone(),
        );
        by_person
            .entry(l.asker.clone())
            .or_default()
            .push((l.asked_at, l, signed, ep));
    }
    for sessions in by_person.values_mut() {
        sessions.sort_by_key(|(at, ..)| *at);
        sessions.truncate(which.limit.unwrap_or(usize::MAX));
    }
    // A sample replaces nothing: deleting the old notes waits for every session to be read.
    let partial = which.person.is_some() || which.limit.is_some();
    let mut r = Renoted {
        old_notes: if partial { 0 } else { old.len() },
        sessions: by_person.values().map(Vec::len).sum(),
        people: by_person.len(),
        preview: None,
    };
    if dry_run && !which.preview {
        return Ok(r);
    }
    if which.preview {
        let person = which.person.as_deref().unwrap_or_default();
        let signed = format!("{}:{person}:", crate::REMEMBER_SOURCE);
        let mine: Vec<String> = view
            .episodes
            .iter()
            .filter(|e| e.source.starts_with(&signed) && is_note(&e.source))
            .filter(|e| !e.acl.iter().any(|a| a == crate::FORGOTTEN))
            .map(|e| e.id.clone())
            .collect();
        let bodies = store.episode_bodies(scope, mine.clone()).await?;
        let now: Vec<serde_json::Value> = view
            .episodes
            .iter()
            .filter(|e| bodies.contains_key(&e.id))
            .map(|e| {
                let rest = &e.source[signed.len()..];
                serde_json::json!({"filed": rest, "old": old.contains(&e.id),
                    "text": String::from_utf8_lossy(&bodies[&e.id]).trim()})
            })
            .collect();
        let mut read = vec![];
        for (at, l, signed, ep) in by_person.into_values().flatten() {
            let bodies = store.episode_bodies(scope, vec![ep.clone()]).await?;
            let Some(body) = bodies.get(&ep) else {
                continue;
            };
            let typed = crate::sessions::typed_in(&String::from_utf8_lossy(body), true);
            let said = typed.len();
            let would = std::sync::Mutex::new(vec![]);
            let theirs = |dir: &crate::people::directory::Directory| {
                crate::sessions::still_theirs(dir, scope, &l)
            };
            crate::keep::from_user_but(
                store,
                scope,
                &l.asker,
                &signed,
                typed,
                theirs,
                &old,
                Some(&would),
            )
            .await?;
            read.push(
                serde_json::json!({"session": l.answer_id, "asked_at": at, "messages": said,
                "would_keep": would.into_inner().unwrap()}),
            );
        }
        r.preview = Some(serde_json::json!({"now": now, "sessions": read}));
        return Ok(r);
    }
    let old: HashSet<String> = if partial { HashSet::new() } else { old };
    eprintln!(
        "renote: {scope}: reading {} sessions of {} people again, then deleting {} old notes",
        r.sessions, r.people, r.old_notes
    );
    let (store, scope, actor) = (store.clone(), scope.clone(), actor.to_string());
    tokio::spawn(async move {
        use futures::StreamExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let total = r.sessions;
        let done = AtomicUsize::new(0);
        let again: std::sync::Mutex<HashSet<String>> = Default::default();
        futures::stream::iter(by_person.into_values())
            .for_each_concurrent(RENOTE_PARALLEL, |mut sessions| {
                let (store, scope, done, again, old) = (&store, &scope, &done, &again, &old);
                async move {
                    sessions.sort_by_key(|(at, ..)| *at);
                    for (_, l, signed, ep) in sessions {
                        let read = async {
                            let bodies = store.episode_bodies(scope, vec![ep.clone()]).await?;
                            let Some(body) = bodies.get(&ep) else {
                                return anyhow::Ok(vec![]);
                            };
                            let typed =
                                crate::sessions::typed_in(&String::from_utf8_lossy(body), true);
                            let theirs = |dir: &crate::people::directory::Directory| {
                                crate::sessions::still_theirs(dir, scope, &l)
                            };
                            crate::keep::from_user_but(
                                store, scope, &l.asker, &signed, typed, theirs, old, None,
                            )
                            .await
                        };
                        match read.await {
                            Ok(ids) => again.lock().unwrap().extend(ids),
                            Err(e) => eprintln!("renote: {scope}: a session not read: {e:#}"),
                        }
                        let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                        if d % 25 == 0 || d == total {
                            eprintln!(
                                "renote: {scope}: read {d} of {total} sessions, kept {} notes",
                                again.lock().unwrap().len()
                            );
                        }
                    }
                }
            })
            .await;
        let again = again.into_inner().unwrap();
        let targets: Vec<crate::AclTarget> = old
            .iter()
            .filter(|id| !again.contains(*id))
            .cloned()
            .map(crate::AclTarget::Episode)
            .collect();
        let n = targets.len();
        match store.retract_all(&scope, &actor, &targets).await {
            Ok(_) => eprintln!(
                "renote: {scope}: done: deleted {n} old notes, {} kept again as they were",
                old.len() - n
            ),
            Err(e) => eprintln!("renote: {scope}: the old notes not deleted: {e:#}"),
        }
    });
    Ok(r)
}
