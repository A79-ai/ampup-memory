//! Whether a note's lessons stop the corrections they were learned from: each lesson's recurrence.
//!
//! A note is learned from what people had to tell an agent ("name every org", "don't push before I say so"). If the
//! note works, people stop having to say it. So for each ended session a note was served in, or withheld from for the
//! holdout ([`crate::sessions`]), the decisions model reads the person's later messages in it (every request after
//! the first) and says, lesson by lesson, whether the person had to tell the agent that lesson again. A lesson that
//! comes back where the note was served isn't working; a note whose lessons come back less often where it was served
//! than where it was withheld is shown to work, by the person's own words rather than a reading of the whole session.
//!
//! Each learning round ([`crate::advice_loop::round`]) checks the newest ended sessions not checked yet, at most
//! `AMPUP_MEMORY_ADVICE_RECUR_SESSIONS` (default 40, 0 turns it off), each once. A lesson counts as said again when
//! the model is at least `AMPUP_MEMORY_ADVICE_RECUR_MIN` sure (default 0.7). Team notes go to the decisions model
//! ([`crate::decide::Decider::from_env`]); a person's own notes only on the extraction's route
//! ([`crate::decide::Decider::on_extraction_route`]), as everything they keep for themselves. Personal notes are never
//! withheld, so they have only the served side: a lesson of theirs said again in two sessions it was served in is
//! one to rewrite.
//!
//! The counts live in one engine document of the scope ([`DOC`]), which no caller reads; the advice trail
//! ([`crate::advice::trail`]) and lessons show them, as `recurrence`. Reported only: what is served doesn't follow it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use memstore_core::genai_trace::{Prompt, with_prompt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::decide::{Decider, Question};
use crate::qa_log::Logged;
use crate::{Episode, MAIN, Scope, Store};

/// A note's lessons: (item id, text).
type Lessons = Vec<(String, String)>;

/// The scope's counts.
const DOC: &str = "advice-recurrence";
const SOURCE: &str = "advice:recurrence";
/// No sign-in names an address under `.invalid`: only the engine reads it.
const ACL: &str = "user:advice-recurrence@memstore.invalid";
const ACTOR: &str = "advice:recurrence";
/// Sessions older than this aren't checked, and their checks are forgotten.
const WINDOW_DAYS: i64 = 90;
/// The most lessons of one note asked about, and the later messages of one session read (each cut to
/// [`MESSAGE_CHARS`]).
const MAX_LESSONS: usize = 12;
const MAX_MESSAGES: usize = 20;
const MESSAGE_CHARS: usize = 800;
/// The sessions a lesson's entry names it came back in, newest kept.
const SAID_IN: usize = 5;

const RECUR_ASK: &str = "The state is the messages a user sent an AI agent during one session, after their first \
request. Did the user, in any of these messages, have to tell or correct the agent about the following lesson: ask \
for what it says, point out the agent skipped or got it wrong, or undo a step it warns against? Not when a message \
only touches the same topic without directing or correcting the agent on this point. The lesson: ";

/// How often a note's sessions on one side had a lesson of it said again.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Side {
    pub sessions: usize,
    pub recurred: usize,
}

/// One lesson's counts. Its text isn't kept: the note holds it, and a note forgotten takes it along.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Lesson {
    pub served: Side,
    pub withheld: Side,
    /// The sessions it was said again in where the note was served, newest last.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub said_in: Vec<String>,
}

/// One note's counts: sessions, and per lesson (by its item id).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Note {
    pub served: Side,
    pub withheld: Side,
    pub lessons: BTreeMap<String, Lesson>,
}

#[derive(Default, Serialize, Deserialize)]
struct Book {
    /// Session (answer id) → when it was checked (µs).
    checked: BTreeMap<String, i64>,
    /// Note ([`note_ref`]) → its counts.
    notes: BTreeMap<String, Note>,
}

/// A note as the counts name it: a team note by its key, a person's own by a digest of them and its key (`mine:`
/// keys repeat across people), so the counts name no one once their notes are gone.
pub fn note_ref(owner: Option<&str>, key: &str) -> String {
    use sha2::Digest;
    match owner {
        Some(o) if key.starts_with(crate::advice::MINE_KEY) => {
            let who = format!("{}\u{0}{key}", crate::auth::acl::norm_id(o));
            format!(
                "{}{}",
                crate::advice::MINE_KEY,
                crate::auth::hex(&sha2::Sha256::digest(who.as_bytes()))
            )
        }
        _ => key.to_string(),
    }
}

fn sessions_per_round() -> usize {
    std::env::var("AMPUP_MEMORY_ADVICE_RECUR_SESSIONS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(40)
}

fn recur_min() -> f64 {
    std::env::var("AMPUP_MEMORY_ADVICE_RECUR_MIN")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0.7)
}

async fn read_book(session: &crate::Session, store: &Store) -> Book {
    match session.engine_document(store, DOC).await {
        Ok(Some(b)) => serde_json::from_slice(&b).unwrap_or_default(),
        _ => Book::default(),
    }
}

/// Every note's counts in `scope`, by [`note_ref`].
pub async fn read(store: &Store, scope: &Scope) -> Result<BTreeMap<String, Note>> {
    let session = store.pin(scope, MAIN).await?;
    Ok(read_book(&session, store).await.notes)
}

/// A note's counts as the trail and lessons show them: each side's sessions and rate, its lessons by item id (the
/// note's items carry their text) with those said again where it was served, and, once each side has [`crate::sessions::proof_sessions`] sessions, `value`: how much less often a
/// lesson came back where it was served than where it was withheld.
pub fn view(n: &Note) -> Value {
    let rate = |s: &Side| (s.sessions > 0).then(|| s.recurred as f64 / s.sessions as f64);
    let proof = crate::sessions::proof_sessions();
    let value = (n.served.sessions >= proof && n.withheld.sessions >= proof)
        .then(|| rate(&n.withheld).unwrap_or(0.0) - rate(&n.served).unwrap_or(0.0));
    let mut lessons: Vec<Value> = n
        .lessons
        .iter()
        .map(|(id, l)| {
            json!({"id": id, "served": l.served, "withheld": l.withheld,
                   "said_again": l.served.recurred >= 2, "said_in": l.said_in})
        })
        .collect();
    lessons.sort_by_key(|l| std::cmp::Reverse(l["served"]["recurred"].as_u64()));
    json!({"served": n.served, "withheld": n.withheld, "served_rate": rate(&n.served),
           "withheld_rate": rate(&n.withheld), "value": value, "lessons": lessons})
}

/// What a round's check did.
#[derive(Debug, Default, Serialize)]
pub struct Checked {
    pub sessions: usize,
    pub recurred: usize,
}

/// Checks the newest ended sessions of `scope` not checked yet ([`sessions_per_round`]) and writes the counts.
/// Never fails its caller's round: what went wrong is logged.
pub async fn check(store: &Store, scope: &Scope) -> Checked {
    match check_in(store, scope).await {
        Ok(c) => {
            if c.sessions > 0 {
                eprintln!(
                    "advice {scope}: {} ended sessions checked for lessons said again, {} with one",
                    c.sessions, c.recurred
                );
            }
            c
        }
        Err(e) => {
            eprintln!("advice {scope}: lessons' recurrence not checked: {e:#}");
            Checked::default()
        }
    }
}

async fn check_in(store: &Store, scope: &Scope) -> Result<Checked> {
    let mut done = Checked::default();
    let max = sessions_per_round();
    if max == 0 {
        return Ok(done);
    }
    let team = Decider::from_env()?;
    let own = Decider::on_extraction_route()?;
    if team.is_none() && own.is_none() {
        return Ok(done);
    }
    let session = store.pin(scope, MAIN).await?;
    let mut book = read_book(&session, store).await;
    let since = crate::now_micros() - WINDOW_DAYS * 86_400 * 1_000_000;
    book.checked.retain(|_, at| *at >= since);
    let all = crate::sessions::list(store, scope).await?;
    let mut due: Vec<std::sync::Arc<Logged>> = all
        .into_iter()
        .filter(|l| l.asked_at >= since && !book.checked.contains_key(&l.answer_id))
        .filter(|l| !crate::sessions::automated(l))
        .filter(|l| {
            l.session.as_ref().is_some_and(|s| {
                s.ended_by.is_some() && !(s.served.is_empty() && s.withheld.is_empty())
            })
        })
        .collect();
    due.sort_by_key(|l| std::cmp::Reverse(l.asked_at));
    due.truncate(max);
    if due.is_empty() {
        return Ok(done);
    }
    // Each session's transcript, and each note version it was served.
    let transcripts: Vec<String> = due
        .iter()
        .filter_map(|l| l.episodes.last().cloned())
        .collect();
    let versions: Vec<String> = due
        .iter()
        .flat_map(|l| {
            l.session
                .iter()
                .flat_map(|s| s.served_versions.values().cloned())
        })
        .collect();
    let mut bodies = crate::sessions::bodies(store, scope, transcripts).await?;
    bodies.extend(store.episode_bodies(scope, versions).await?);
    let mut current: HashMap<String, Option<String>> = HashMap::new();
    for l in &due {
        let s = l.session.as_ref().expect("filtered");
        let said: Vec<String> = l
            .episodes
            .last()
            .and_then(|id| bodies.get(id))
            .map(|b| crate::sessions::requests(&String::from_utf8_lossy(b)))
            .unwrap_or_default()
            .into_iter()
            .skip(1)
            .map(|a| a.said.chars().take(MESSAGE_CHARS).collect())
            .take(MAX_MESSAGES)
            .collect();
        // Each note of the session: whether served, its lessons.
        let mut notes: Vec<(String, bool, Lessons)> = vec![];
        for (key, served) in s
            .served
            .iter()
            .map(|k| (k, true))
            .chain(s.withheld.iter().map(|k| (k, false)))
        {
            let mine = key.starts_with(crate::advice::MINE_KEY);
            if (mine && own.is_none()) || (!mine && team.is_none()) {
                continue;
            }
            let text = match s.served_versions.get(key).and_then(|id| bodies.get(id)) {
                Some(b) => Some(String::from_utf8_lossy(b).into_owned()),
                None => {
                    let doc = crate::advice::Space::served(&l.asker, key);
                    if !current.contains_key(&doc) {
                        let t = session.engine_document(store, &doc).await?;
                        current.insert(
                            doc.clone(),
                            t.map(|b| String::from_utf8_lossy(&b).into_owned()),
                        );
                    }
                    current[&doc].clone()
                }
            };
            let Some(text) = text else { continue };
            let lessons = crate::advice::note_lessons(&text);
            if !lessons.is_empty() {
                notes.push((note_ref(Some(&l.asker), key), served, lessons));
            }
        }
        // Every lesson asked at once, each model on its own; a session with no later message said nothing again.
        let mut again: BTreeSet<(usize, usize)> = BTreeSet::new();
        if !said.is_empty() {
            for (d, mine) in [(&team, false), (&own, true)] {
                let Some(d) = d else { continue };
                let mut qs = vec![];
                for (n, (r, _, lessons)) in notes.iter().enumerate() {
                    if r.starts_with(crate::advice::MINE_KEY) != mine {
                        continue;
                    }
                    for (i, (_, text)) in lessons.iter().take(MAX_LESSONS).enumerate() {
                        qs.push((
                            format!("n{n}i{i}"),
                            Question::Likely(format!("{RECUR_ASK}{text}")),
                        ));
                    }
                }
                if qs.is_empty() {
                    continue;
                }
                // Each question is RECUR_ASK and a lesson: its fixed text is RECUR_ASK.
                let template = Prompt::of("decide.advice_recur", &[RECUR_ASK]);
                let a =
                    with_prompt(template, d.decide(&json!({"later_messages": said}), qs)).await?;
                for (name, ans) in a {
                    if ans.likely() < recur_min() {
                        continue;
                    }
                    if let Some((n, i)) = name
                        .strip_prefix('n')
                        .and_then(|r| r.split_once('i'))
                        .and_then(|(n, i)| Some((n.parse().ok()?, i.parse().ok()?)))
                    {
                        again.insert((n, i));
                    }
                }
            }
        }
        for (n, (r, served, lessons)) in notes.iter().enumerate() {
            let note = book.notes.entry(r.clone()).or_default();
            let recurred = again.iter().any(|(m, _)| *m == n);
            let side = if *served {
                &mut note.served
            } else {
                &mut note.withheld
            };
            side.sessions += 1;
            side.recurred += recurred as usize;
            for (i, (id, _)) in lessons.iter().take(MAX_LESSONS).enumerate() {
                let lesson = note.lessons.entry(id.clone()).or_default();
                let hit = again.contains(&(n, i));
                let side = if *served {
                    &mut lesson.served
                } else {
                    &mut lesson.withheld
                };
                side.sessions += 1;
                side.recurred += hit as usize;
                if hit && *served {
                    lesson.said_in.push(l.answer_id.clone());
                    let over = lesson.said_in.len().saturating_sub(SAID_IN);
                    lesson.said_in.drain(..over);
                }
            }
            done.recurred += recurred as usize;
        }
        book.checked
            .insert(l.answer_id.clone(), crate::now_micros());
        done.sessions += 1;
    }
    let doc = Episode::sourced(SOURCE, &serde_json::to_vec(&book)?, &[ACL])
        .version_of(DOC)
        .without_text_index();
    store.commit(scope, ACTOR, &[doc], &[]).await?;
    Ok(done)
}
