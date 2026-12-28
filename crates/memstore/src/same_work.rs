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
//!   and was last active, and why it looks like the same work: an issue id both requests name, else the decisions
//!   model's reading that the two ask for the same work however they word it ([`judged`]: one call for every other
//!   session it could be told of, never for one it couldn't); where there is no decisions model, or it gives no answer
//!   in time, most of the words that say what the shorter of them asks ([`same_work`]). Never the other's request, nor
//!   its id.
//! - **Once.** An agent is told of each other session once in [`TOLD_FOR`], as this server remembers it, from when the
//!   line goes out with its answer ([`Found::tell`]).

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
/// The most other sessions one ask has the decisions model read, the most recently active: the rest are matched by
/// their words ([`same_work`]).
const MAX_JUDGED: usize = 12;
/// How sure the decisions model must be that two requests are the same work ([`judged`]).
const SAME_AT: f64 = 0.7;
/// The longest the decisions model waits for, and the least time left worth asking it in: with less, the words decide.
const MODEL_WAIT: Duration = Duration::from_millis(1_500);
const MIN_WAIT: Duration = Duration::from_millis(250);
/// What the decisions model is shown of a request, in characters.
const REQUEST_CHARS: usize = 1_500;
/// The decisions model's question, before the other session's request: the state is `{request}`, the asker's.
const SAME_TASK: &str = "`request` is what a person just asked their AI coding agent to do. Another person's agent, in the \
     same repository, is working now on the request below. Are the two the same piece of work, so that doing both \
     would duplicate it? Answer high only when they plainly aim at the same change or the same problem (the same bug, \
     feature, page or file), however differently they are worded. Answer low for different work in the same area, a \
     general question, or a request too vague to tell. The other request:";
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

/// What [`running`] found for one asking session: told once it goes out with the answer ([`Found::tell`]).
#[derive(Default)]
pub struct Found {
    asker: (String, String),
    /// Each other session's (person, id), and its line.
    of: Vec<((String, String), String)>,
}

impl Found {
    /// The lines to hand the agent, its sessions remembered as told of them ([`TOLD_FOR`]).
    pub fn tell(self) -> Vec<String> {
        if self.of.is_empty() {
            return vec![];
        }
        let mut t = TOLD.lock().unwrap();
        t.retain(|_, (at, _)| at.elapsed() < TOLD_FOR);
        if t.len() >= MAX_TOLD
            && !t.contains_key(&self.asker)
            && let Some(oldest) = t
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
        {
            t.remove(&oldest);
        }
        let (at, keys) = t
            .entry(self.asker)
            .or_insert_with(|| (Instant::now(), BTreeSet::new()));
        *at = Instant::now();
        keys.extend(self.of.iter().map(|(k, _)| k.clone()));
        self.of.into_iter().map(|(_, line)| line).collect()
    }
}

/// The sessions running in `scope` on the same work as `who`'s session `id`, whose request is `request`, for its
/// agent: a line each, at most [`MAX_TOLD_OF`], other people's before `who`'s own, each most recently active first,
/// and none `id`'s agent was told of already. One is in the same repository as `id` (their records say) and looks
/// like the same work: an issue id both name, else the decisions model's reading by `until` ([`judged`]), else their
/// words ([`same_work`]). With `own_only`, `who`'s own sessions alone. None in a person's own memory, or where `id`
/// names no repository.
pub async fn running(
    store: &Store,
    scope: &Scope,
    (who, own_only): (&Principal, bool),
    id: &str,
    request: &str,
    until: Option<Instant>,
) -> Result<Found> {
    let Some(org) = scope.org_name() else {
        return Ok(Found::default());
    };
    if request.trim().is_empty() {
        return Ok(Found::default());
    }
    let mine = crate::sessions::find(store, scope, who, id).await?;
    let Some(repo) = repo_of(&mine) else {
        return Ok(Found::default());
    };
    // Still the org's: kept since it (or this team) was made or last emptied, by someone it hasn't forgotten.
    let folded = store.directory().await?;
    let held = folded.dir.orgs.get(org);
    let Some(since) = held.map_or(Some(0), |o| o.since_in(scope)) else {
        return Ok(Found::default());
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
    // Every other session it could be told of, before anything is asked of them: nothing else reaches the model.
    let mut running: Vec<Running> = all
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
            let said = format!(
                "{whose}{harness}, started {} ago, last active {} ago",
                ago(now, l.asked_at),
                ago(now, l.updated_at)
            );
            Some(Running {
                own,
                at: l.updated_at,
                key,
                said,
                request: crate::hook::redact(&l.question),
                why: None,
            })
        })
        .collect();
    running.sort_by_key(|r| std::cmp::Reverse(r.at));
    // An issue id both name decides at once; the rest are asked of the decisions model, else go by their words.
    for r in &mut running {
        r.why = same_issue(&request, &r.request);
    }
    // A request that is no one's ask (an empty start, a harness's own prompt) is the same work as nothing.
    let open: Vec<usize> = (0..running.len())
        .filter(|&i| running[i].why.is_none() && crate::sessions::an_ask(&running[i].request))
        .take(MAX_JUDGED)
        .collect();
    let read: Vec<&str> = open.iter().map(|&i| running[i].request.as_str()).collect();
    let by_model = match read.is_empty() {
        true => None,
        false => judged(scope, &request, &read, until).await,
    };
    if let Some(likely) = &by_model {
        for (&i, p) in open.iter().zip(likely) {
            if *p >= SAME_AT {
                running[i].why = Some("likely the same task".to_string());
            }
        }
    }
    for (i, r) in running.iter_mut().enumerate() {
        let judged = by_model.is_some() && open.contains(&i);
        if r.why.is_none() && !judged {
            r.why = same_work(&request, &r.request);
        }
    }
    let mut found: Vec<Running> = running.into_iter().filter(|r| r.why.is_some()).collect();
    found.sort_by_key(|r| (r.own, std::cmp::Reverse(r.at)));
    found.truncate(MAX_TOLD_OF);
    Ok(Found {
        asker,
        of: found
            .into_iter()
            .map(|r| {
                let why = r.why.unwrap_or_default();
                (r.key, format!("{} ({why})", r.said))
            })
            .collect(),
    })
}

/// Another session [`running`] could tell of: whose and when as its line says it, and its request, which it never
/// says.
struct Running {
    own: bool,
    /// Its last activity (µs).
    at: i64,
    key: (String, String),
    said: String,
    request: String,
    why: Option<String>,
}

/// How likely the decisions model finds each of `others` (requests of sessions the asker could be told of) to be the
/// same work as `request`, in one call and by `until` (at most [`MODEL_WAIT`]): none where there is no decisions model,
/// `request` is no one's ask, too little time is left, or the call fails or isn't answered in time, which the log says.
async fn judged(
    scope: &Scope,
    request: &str,
    others: &[&str],
    until: Option<Instant>,
) -> Option<Vec<f64>> {
    if !crate::sessions::an_ask(request) {
        return None;
    }
    let d = match crate::decide::Decider::from_env() {
        Ok(Some(d)) => d,
        Ok(None) => return None,
        Err(e) => {
            eprintln!("same work: {scope}: no decisions model, matched by words: {e:#}");
            return None;
        }
    };
    let now = Instant::now();
    let wait = until.map_or(MODEL_WAIT, |u| {
        u.saturating_duration_since(now).min(MODEL_WAIT)
    });
    if wait < MIN_WAIT {
        return None;
    }
    let state = serde_json::json!({"request": head(request, REQUEST_CHARS)});
    let questions = others
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let ask = format!("{SAME_TASK} {}", head(o, REQUEST_CHARS).replace('\n', " "));
            (
                format!("same_work{i}"),
                crate::decide::Question::Likely(ask),
            )
        })
        .collect();
    // Each question is SAME_TASK and a request: its fixed text is SAME_TASK.
    let asked = memstore_core::genai_trace::with_prompt(
        memstore_core::genai_trace::Prompt::of("decide.same_work", &[SAME_TASK]),
        d.decide(&state, questions),
    );
    match tokio::time::timeout(wait, asked).await {
        Ok(Ok(a)) => Some(
            (0..others.len())
                .map(|i| a.get(&format!("same_work{i}")).map_or(0.0, |x| x.likely()))
                .collect(),
        ),
        Ok(Err(e)) => {
            eprintln!("same work: {scope}: the decisions model failed, matched by words: {e:#}");
            None
        }
        Err(_) => {
            eprintln!("same work: {scope}: no decision in {wait:?}, matched by words");
            None
        }
    }
}

/// The first `n` characters of `s`.
fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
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

/// The issue ids both `request` and `other` (another session's request) name, as the line says them: none where they
/// share none.
fn same_issue(request: &str, other: &str) -> Option<String> {
    let shared: Vec<String> = issue_ids(request)
        .intersection(&issue_ids(other))
        .cloned()
        .collect();
    (!shared.is_empty()).then(|| format!("same issue {}", shared.join(", ")))
}

/// Why `other` (another session's request) is the same work as `request` by their words alone: an issue id both name,
/// else most of the words that say what the shorter of them asks (half of them, two at least and eight at most) said
/// in both. None when neither.
fn same_work(request: &str, other: &str) -> Option<String> {
    if let Some(why) = same_issue(request, other) {
        return Some(why);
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
