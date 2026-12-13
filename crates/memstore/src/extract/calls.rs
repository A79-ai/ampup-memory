//! Recorded calls: a recorder's transcript, with its summary where it has one (Granola, Gong, Fireflies, Fathom, a
//! meeting recorder's calls and meetings). The longest episodes there are, and the ones written again most: a note
//! is sent again each time its recorder changes it, and Granola, installed once for an org, sends every attendee's
//! own note of a meeting. So they are read for less than other episodes:
//!
//! - Settled ([`Waiting`]): the server's rounds read a call once its version has stood unchanged for [`settle`]
//!   (`AMPUP_MEMORY_CALL_SETTLE_MINUTES`, default 30). Versions that arrive meanwhile replace each other unread. A
//!   run of its own (`memstore extract`, a test's) reads every call at once.
//! - Once per meeting ([`meeting_key`], [`same_meeting`]): a note is left unread while another note of the same
//!   meeting has been read and everyone who may read this one may read that one ([`crate::Store::to_extract_once_on`]).
//!   Worked out at every selection, so a note left unread is read once the note read for it is gone.
//! - Without thinking ([`reading`]): the model answers without thinking first, as `AMPUP_MEMORY_EXTRACT_THINKING=off`
//!   asks of every read.
//! - Without filler ([`without_filler`]): turns that are only noises or audio checks aren't shown to the model. They
//!   stay in the stored transcript.
//! - Batched ([`Part`]): where the model's API takes batches (OpenRouter's, Anthropic's), a round of their own reads
//!   them through it at half the price ([`super::Extractor::for_calls`]), so a batch's minutes never hold up the rest
//!   of a scope's extraction (`AMPUP_MEMORY_CALL_BATCH=off` reads them with the rest).
//!
//! A calendar's event is the call type's too, but planned, not recorded: none of this applies to it.

use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use crate::Episode;
use crate::episode_types::{Cite, Unit};

/// Whether `ep` is a recorded call ([`recorded_source`]).
pub(crate) fn recorded(ep: &Episode) -> bool {
    recorded_source(&ep.source)
}

/// Whether an episode from `source` is a recorded call: the call type's, and not a calendar's event.
pub(crate) fn recorded_source(source: &str) -> bool {
    crate::episode_types::name_of_source(source) == Some("sales_call")
        && !source.starts_with("calendar:")
}

/// How long a call's version must stand unchanged before it is read (`AMPUP_MEMORY_CALL_SETTLE_MINUTES`, default 30;
/// 0 reads it at once).
pub(crate) fn settle() -> Duration {
    let minutes = std::env::var("AMPUP_MEMORY_CALL_SETTLE_MINUTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30);
    Duration::from_secs(minutes * 60)
}

/// Which episodes a server's round reads ([`in_part`]): its recorded calls only once settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// Everything: the calls have no round of their own.
    All,
    /// Recorded calls alone, through a batch ([`super::Extractor::for_calls`]).
    Calls,
    /// Everything else: the calls are the other round's.
    Rest,
}

tokio::task_local! {
    /// The part a server's round reads ([`in_part`]); none set (a run of its own), everything at once.
    static PART: Part;
    /// Set while a recorded call is read: its requests ask the model not to think.
    static READING: ();
}

/// `round`, a server's, reading only `part` of what is waiting.
pub async fn in_part<F: std::future::Future>(part: Part, round: F) -> F::Output {
    PART.scope(part, round).await
}

/// `read`, of `ep`: as a recorded call's read where it is one ([`reading`]).
pub(crate) async fn read_of<F: std::future::Future>(ep: &Episode, read: F) -> F::Output {
    match recorded(ep) {
        true => READING.scope((), read).await,
        false => read.await,
    }
}

/// Whether this task is reading a recorded call: its requests then ask the model not to think.
pub(crate) fn reading() -> bool {
    READING.try_with(|_| ()).is_ok()
}

/// What a selection left for later, by why: calls still settling (and when the first is due) and settled calls a
/// round of their own reads ([`Part::Rest`]). Taken where the selection starts, so its part is the round's.
pub(crate) struct Waiting {
    part: Option<Part>,
    settle_us: i64,
    now: i64,
    due: AtomicI64,
    theirs: AtomicUsize,
}

impl Waiting {
    pub(crate) fn new() -> Self {
        Waiting {
            part: PART.try_with(|p| *p).ok(),
            settle_us: settle().as_micros() as i64,
            now: crate::now_micros(),
            due: AtomicI64::new(i64::MAX),
            theirs: AtomicUsize::new(0),
        }
    }

    /// Whether this round may read `ep` now: what its part takes, and of the calls only those settled. A version
    /// with no time recorded is from before versions carried one: old, settled.
    pub(crate) fn lets(&self, ep: &Episode) -> bool {
        let Some(part) = self.part else {
            return true;
        };
        if !recorded(ep) {
            return part != Part::Calls;
        }
        if let Some(at) = ep.recorded_at.filter(|_| self.settle_us > 0) {
            let due = at.saturating_add(self.settle_us);
            if due > self.now {
                self.due.fetch_min(due, Ordering::Relaxed);
                return false;
            }
        }
        if part == Part::Rest {
            self.theirs.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// When the first call still settling may be read (microseconds since the epoch).
    pub(crate) fn due(&self) -> Option<i64> {
        let d = self.due.load(Ordering::Relaxed);
        (d != i64::MAX).then_some(d)
    }

    /// Settled calls left to the calls' own round.
    pub(crate) fn theirs(&self) -> usize {
        self.theirs.load(Ordering::Relaxed)
    }
}

/// What a recorded call's notes of one meeting share, where a recorder brings one per attendee: Granola's, dated at
/// the meeting's start on the calendar. None for any other episode: each is its own.
pub(crate) fn meeting_key(ep: &Episode) -> Option<String> {
    ep.source
        .starts_with("granola:")
        .then(|| format!("granola:{}", ep.occurred_at))
}

/// Whether two notes of one [`meeting_key`], their bodies read, are of the same meeting: the same title. Two
/// meetings that start together are told apart by it, and a note whose title its owner changed is read on its own.
pub(crate) fn same_meeting(a: &Episode, b: &Episode) -> bool {
    let title = |e: &Episode| {
        serde_json::from_slice::<serde_json::Value>(&e.body)
            .ok()
            .and_then(|v| v["title"].as_str().map(|t| t.trim().to_lowercase()))
            .filter(|t| !t.is_empty())
    };
    matches!((title(a), title(b)), (Some(x), Some(y)) if x == y)
}

/// Words that are only a noise someone made while listening.
const NOISES: [&str; 16] = [
    "mm", "mmm", "mhm", "mmhm", "mmhmm", "hmm", "hm", "huh", "uh", "uhh", "um", "umm", "ah", "oh",
    "er", "erm",
];

/// What people say to get a call working, whole.
const CHECKS: [&str; 18] = [
    "can you hear me",
    "can you hear me now",
    "can you hear me okay",
    "can you hear me ok",
    "can everyone hear me",
    "can you all hear me",
    "can you see my screen",
    "can everyone see my screen",
    "can you all see my screen",
    "you're on mute",
    "you are on mute",
    "i think you're on mute",
    "you're muted",
    "you are muted",
    "you cut out",
    "sorry you cut out",
    "you're breaking up",
    "you are breaking up",
];

/// Whether a turn says nothing: only noises (`mm-hmm`, `uh-huh`), or an audio check (`can you hear me?`). An answer
/// (yes, no, okay, sure) is never filler: it may be someone agreeing.
fn filler(text: &str) -> bool {
    let norm: String = text
        .to_lowercase()
        .chars()
        .map(|c| match c {
            '\u{2019}' => '\'',
            c if c.is_alphanumeric() || c == '\'' => c,
            _ => ' ',
        })
        .collect();
    let words: Vec<&str> = norm.split_whitespace().collect();
    !words.is_empty()
        && (words.iter().all(|w| NOISES.contains(w)) || CHECKS.contains(&words.join(" ").as_str()))
}

/// A call's units without its filler turns ([`filler`]), each keeping its number, so what the model cites is the
/// turn it read. Summary lines are all kept.
pub(crate) fn without_filler(units: Vec<Unit>) -> Vec<Unit> {
    units
        .into_iter()
        .filter(|u| !(matches!(u.cite, Cite::Turn { .. }) && filler(&u.text)))
        .collect()
}

/// A recorder's JSON body with its filler turns taken out, for a read of the whole body ([`super::read_text`]); None
/// for any other body, or one with no filler.
pub(crate) fn body_without_filler(body: &str) -> Option<String> {
    let mut v: serde_json::Value = serde_json::from_str(body).ok()?;
    let turns = v.get_mut("turns")?.as_array_mut()?;
    let before = turns.len();
    turns.retain(|t| !t["text"].as_str().is_some_and(filler));
    (turns.len() < before).then(|| v.to_string())
}
