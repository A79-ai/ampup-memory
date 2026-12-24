//! The duplicate-work notice: as a task starts (a session's first request, and each later message its hooks ask with),
//! the other agent sessions running now in the same memory and repository that look like the same work, told to its
//! agent in a line each, so two agents don't do the same work unknowingly: their people can check with each other
//! first.
//!
//! - **Running sessions** are the session log's ([`crate::sessions::list_where`]), as Traces has them: a session not
//!   ended, nor discarded, with a row written in the last [`ACTIVE_FOR`] (a harness that never ran its end hook leaves
//!   one open), and not a program's (`claude -p`, an SDK run: [`crate::sessions::automated`]).
//! - **Whose reach whom.** Only the sessions of the memory the asking session runs in: a team's never reach another
//!   team's agents, nor an org's another org's, and none of a person the org has forgotten, nor from before the memory
//!   was last emptied. On every org, with no setting; none in a person's own memory. A server that serves one caller
//!   (`serve --local`) tells it of its own sessions alone, never of a person its app names (`x-memstore-user`).
//! - **What is told.** Whose it is (or that it is the asker's own other session), its harness, how long ago it started
//!   and was last active, and why it looks like the same work: an issue id both requests name, or most of the words
//!   that say what the shorter of them asks ([`same_work`]). Never the other's request, nor its id.
//! - **Once.** An agent is told of each other session once in [`TOLD_FOR`], as this server remembers it.

use std::collections::{BTreeSet, HashMap};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::people::directory::user_id;
use crate::{Principal, Scope, Store, now_micros};

/// How recently a running session must have had a row written to count as running (µs).
const ACTIVE_FOR: i64 = 2 * 3_600 * 1_000_000;
/// The most sessions one notice names.
const MAX_TOLD_OF: usize = 3;
/// How long an agent is remembered to have been told of another session: past it, it may be told again. And the most
/// asking sessions remembered so.
const TOLD_FOR: Duration = Duration::from_secs(3_600);
const MAX_TOLD: usize = 20_000;
/// Words of a request that say nothing of what the work is ([`work_words`]).
const PLAIN_WORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "into", "onto", "that", "this", "these", "those", "when",
    "where", "what", "which", "while", "then", "than", "also", "some", "all", "any", "our", "your",
    "its", "via", "per", "about", "add", "fix", "make", "update", "change", "remove", "move",
    "use", "get", "set", "new", "please", "can", "could", "should", "would", "need", "want",
    "help", "look", "see", "check", "work", "working", "code", "file", "files", "bug", "issue",
    "ticket", "task",
];
/// Prefixes shaped like an issue key that name a standard or a version, never a piece of work (`UTF-8`, `SHA-256`).
const NOT_ISSUES: &[&str] = &[
    "UTF", "SHA", "MD", "GPT", "ISO", "RFC", "HTTP", "TLS", "SSL", "IPV", "ES", "PEP",
];

/// Who was told of which sessions: the asking session (its person and id) → when last, and the others' (person, id).
type Told = HashMap<(String, String), (Instant, BTreeSet<(String, String)>)>;
static TOLD: LazyLock<Mutex<Told>> = LazyLock::new(Default::default);

/// The sessions running in `scope` on the same work as `who`'s session `id`, whose request is `request`, for its
/// agent: a line each, at most [`MAX_TOLD_OF`], other people's before `who`'s own, each most recently active first,
/// and none `id`'s agent was told of already. One is in the same repository as `id` (their records say) and looks
/// like the same work ([`same_work`]). With `own_only`, `who`'s own sessions alone. None in a person's own memory, or
/// where `id` names no repository.
pub async fn running(
    store: &Store,
    scope: &Scope,
    (who, own_only): (&Principal, bool),
    id: &str,
    request: &str,
) -> Result<Vec<String>> {
    let Some(org) = scope.org_name() else {
        return Ok(vec![]);
    };
    if request.trim().is_empty() {
        return Ok(vec![]);
    }
    let mine = crate::sessions::find(store, scope, who, id).await?;
    let Some(repo) = repo_of(&mine) else {
        return Ok(vec![]);
    };
    // Still the org's: kept since it (or this team) was made or last emptied, by someone it hasn't forgotten.
    let folded = store.directory().await?;
    let held = folded.dir.orgs.get(org);
    let Some(since) = held.map_or(Some(0), |o| o.since_in(scope)) else {
        return Ok(vec![]);
    };
    let me = user_id(who.user());
    let asker = (me.clone(), id.to_string());
    let told = TOLD
        .lock()
        .unwrap()
        .get(&asker)
        .filter(|(at, _)| at.elapsed() < TOLD_FOR)
        .map(|(_, keys)| keys.clone())
        .unwrap_or_default();
    let request = crate::hook::redact(request);
    let now = now_micros();
    let all = crate::sessions::list_where(store, scope, |l| {
        l.kind.as_deref() == Some(crate::sessions::KIND)
    })
    .await?;
    let mut found: Vec<(bool, i64, (String, String), String)> = all
        .iter()
        .filter_map(|l| {
            let part = l.session.as_ref()?;
            let person = user_id(&l.asker);
            let key = (person.clone(), l.answer_id.clone());
            let gone = part.ended_at.is_some()
                || crate::sessions::discarded(l)
                || crate::sessions::automated(l)
                || now - l.updated_at > ACTIVE_FOR
                || l.asked_at < since
                || held.is_some_and(|o| o.forgotten.contains(&person))
                || (own_only && person != me);
            if gone || key == asker || told.contains(&key) || repo_of(l)? != repo {
                return None;
            }
            let why = same_work(&request, &crate::hook::redact(&l.question))?;
            let own = person == me;
            let whose = if own {
                "You, in another session".to_string()
            } else {
                person
            };
            let harness = part
                .harness
                .as_deref()
                .map(|h| format!(" ({h})"))
                .unwrap_or_default();
            let line = format!(
                "{whose}{harness}, started {} ago, last active {} ago ({why})",
                ago(now, l.asked_at),
                ago(now, l.updated_at)
            );
            Some((own, l.updated_at, key, line))
        })
        .collect();
    found.sort_by_key(|(own, at, _, _)| (*own, std::cmp::Reverse(*at)));
    found.truncate(MAX_TOLD_OF);
    if !found.is_empty() {
        let mut t = TOLD.lock().unwrap();
        t.retain(|_, (at, _)| at.elapsed() < TOLD_FOR);
        if t.len() >= MAX_TOLD
            && !t.contains_key(&asker)
            && let Some(oldest) = t
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
        {
            t.remove(&oldest);
        }
        let (at, keys) = t
            .entry(asker)
            .or_insert_with(|| (Instant::now(), BTreeSet::new()));
        *at = Instant::now();
        keys.extend(found.iter().map(|(_, _, k, _)| k.clone()));
    }
    Ok(found.into_iter().map(|(_, _, _, line)| line).collect())
}

/// The repository session `l` runs in, lowercased: none where its record names none.
fn repo_of(l: &crate::qa_log::Logged) -> Option<String> {
    l.session
        .as_ref()?
        .repo
        .as_deref()
        .map(|r| r.trim().to_lowercase())
        .filter(|r| !r.is_empty())
}

/// Why `other` (another session's request) is the same work as `request`: an issue id both name, else most of the
/// words that say what the shorter of them asks (half of them, two at least and eight at most) said in both. None
/// when neither.
fn same_work(request: &str, other: &str) -> Option<String> {
    let shared: Vec<String> = issue_ids(request)
        .intersection(&issue_ids(other))
        .cloned()
        .collect();
    if !shared.is_empty() {
        return Some(format!("same issue {}", shared.join(", ")));
    }
    let (a, b) = (work_words(request), work_words(other));
    let need = a.len().min(b.len()).div_ceil(2).clamp(2, 8);
    (a.intersection(&b).count() >= need).then(|| "a similar task".to_string())
}

/// The issue ids `text` names: keys such as `ENG-142` (uppercase, as trackers write them) and numbers such as `#88`.
fn issue_ids(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '#'))
        .filter_map(|t| {
            let t = t.trim_matches('-');
            if let Some(n) = t.strip_prefix('#') {
                return (!n.is_empty() && n.len() <= 7 && n.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| t.to_string());
            }
            let mut parts = t.split('-');
            let key = parts.next()?;
            let rest: Vec<&str> = parts.collect();
            let keyed = (2..=10).contains(&key.len())
                && key.starts_with(|c: char| c.is_ascii_uppercase())
                && key
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && !NOT_ISSUES.contains(&key.trim_end_matches(|c: char| c.is_ascii_digit()));
            let numbered = !rest.is_empty()
                && rest
                    .iter()
                    .all(|p| (1..=7).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()));
            (keyed && numbered).then(|| t.to_string())
        })
        .collect()
}

/// The words of `text` that say what the work is, each cut to its stem: no issue ids, no [`PLAIN_WORDS`], none under
/// three letters.
fn work_words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() >= 3 && !w.chars().all(|c| c.is_ascii_digit()))
        .filter(|w| !PLAIN_WORDS.contains(&w.as_str()))
        .map(|w| {
            for end in ["ing", "ed", "es", "s"] {
                if let Some(stem) = w.strip_suffix(end)
                    && stem.chars().count() >= 3
                {
                    return stem.to_string();
                }
            }
            w
        })
        .filter(|w| !PLAIN_WORDS.contains(&w.as_str()))
        .collect()
}

/// `at` (µs) before `now`, in a few characters.
fn ago(now: i64, at: i64) -> String {
    let secs = (now - at).max(0) / 1_000_000;
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", secs / 60),
        _ => format!("{} h", secs / 3600),
    }
}
