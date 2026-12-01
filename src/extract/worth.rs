//! Whether what was written down from a session is worth keeping: a decisions model ([`crate::decide`]) reads each
//! fact a session's record gave, and each note written for something its sessions repeated, and only what it
//! judges worth a person's memory is kept.
//!
//! A session's record says a great deal that is true for an hour: a pull request is open, a check is running, a
//! commit isn't pushed. Read as facts they are a changelog nobody asked for, and they are what a person meets
//! first when they index their past sessions. Of 163 facts a first index of 14 real sessions gave (read one by
//! one, 2026-11-30), 46% were worth keeping, 35% were such statuses and 12% were what a research task had looked
//! up about other companies. Asked the three questions below, a decisions model kept 85% right at [`DURABLE_AT`]
//! (three in four of the good ones), dropped fifteen of the nineteen looked-up ones without a good one at
//! [`OWN_AT`], and marked a founders' ownership split, alone, above [`PRIVATE_AT`].
//!
//! The model only judges; nothing is rewritten. With no decisions model on the route extraction takes
//! ([`crate::decide::Decider::on_extraction_route`]), or when it fails, everything is kept as before: a fact
//! is never lost to a judge that couldn't be asked. `AMPUP_MEMORY_EXTRACT_JUDGE=off` turns it off.

use serde_json::json;

use crate::Fact;
use crate::decide::{Decider, Question};

/// It will still hold, and matter, later.
const DURABLE: &str = "It is very likely that this statement will still be true and worth knowing a month from \
    now: it records a decision and its reason, why something happened, a rule or constraint that must hold, how a \
    problem was fixed, or how something is done or works. It is NOT merely a status that was true only when \
    written, such as a pull request being open, merged or stacked, a check running or passing, a commit hash, \
    something not yet pushed or deployed, a count of tests, a disk or budget figure, or a plan for the next step.";
/// It is theirs, not something anyone could look up.
const OWN: &str = "This statement is about the person's own work: their code, systems, repositories, tools, \
    team, products, customers or projects, or a preference or decision of theirs. It is NOT general knowledge \
    about an outside company, a public figure, a market, or a published paper that anyone could look up.";
/// It tells what is private.
const PRIVATE: &str = "This statement reveals private money or ownership matters of a named person or company \
    (salary or pay, equity or ownership shares, a cap table), or health, or a credential.";
/// A note about a repeat spares a later session real work.
const SPARES: &str = "This note would spare a later work session real effort: it states something about the \
    person's own code, systems or procedures that is not obvious and will still hold after the next edit. It is \
    NOT about the assistant's own tools (a task list, a plan update, a status call), and not a restating of what \
    a tool printed.";

/// [`DURABLE`] at least this likely, to keep a fact.
const DURABLE_AT: f64 = 0.5;
/// [`OWN`] at least this likely.
const OWN_AT: f64 = 0.3;
/// [`PRIVATE`] this likely or more drops it.
const PRIVATE_AT: f64 = 0.85;
/// [`SPARES`] at least this likely, to keep a note.
const SPARES_AT: f64 = 0.5;

/// What the model is told it is reading.
const STATE: &str = "Statements an AI coding agent wrote down from one of a person's past work sessions. Each is \
    being considered for that person's long-term memory, to be shown to them and recalled in later sessions.";

/// The decisions model that judges, if there is one and judging isn't off.
fn judge() -> Option<Decider> {
    if std::env::var("AMPUP_MEMORY_EXTRACT_JUDGE").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        )
    }) {
        return None;
    }
    match Decider::on_extraction_route() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("extract: no decisions model to judge a session's facts ({e:#}): all kept");
            None
        }
    }
}

/// A fact as one line: what it is about, then what it says.
fn line(f: &Fact) -> String {
    let about = f
        .entity
        .split_once(':')
        .map_or(f.entity.as_str(), |(_, n)| n);
    format!(
        "{}: {}",
        about.replace('_', " "),
        f.value.replace('\n', " ")
    )
}

/// Why a fact isn't kept, in a word, for the log.
#[derive(Default)]
struct Dropped {
    status: usize,
    looked_up: usize,
    private: usize,
}

/// Of the `facts` a session's record (`episode`) gave, those worth keeping. All of them where there is no
/// decisions model, or it couldn't be asked.
pub async fn keeping(episode: &str, facts: Vec<Fact>) -> Vec<Fact> {
    if facts.is_empty() {
        return facts;
    }
    let Some(d) = judge() else {
        return facts;
    };
    let questions = facts
        .iter()
        .enumerate()
        .flat_map(|(i, f)| {
            let said = line(f);
            [("d", DURABLE), ("o", OWN), ("p", PRIVATE)].map(|(k, q)| {
                (
                    format!("{k}{i}"),
                    Question::Likely(format!("{q} The statement: {said}")),
                )
            })
        })
        .collect();
    let answers = match d.decide(&json!(STATE), questions).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!(
                "extract {episode}: the decisions model couldn't judge its facts ({e:#}): all kept"
            );
            return facts;
        }
    };
    let likely = |k: &str, i: usize| answers.get(&format!("{k}{i}")).map(|a| a.likely());
    let total = facts.len();
    let mut dropped = Dropped::default();
    let kept: Vec<Fact> = facts
        .into_iter()
        .enumerate()
        .filter(|(i, _)| {
            // A question it didn't answer says nothing against the fact.
            if likely("p", *i).is_some_and(|p| p >= PRIVATE_AT) {
                dropped.private += 1;
                false
            } else if likely("o", *i).is_some_and(|p| p < OWN_AT) {
                dropped.looked_up += 1;
                false
            } else if likely("d", *i).is_some_and(|p| p < DURABLE_AT) {
                dropped.status += 1;
                false
            } else {
                true
            }
        })
        .map(|(_, f)| f)
        .collect();
    if kept.len() < total {
        eprintln!(
            "extract {episode}: kept {} of {total} facts of this session's record as worth keeping ({} true only \
             when written, {} looked up, {} private)",
            kept.len(),
            dropped.status,
            dropped.looked_up,
            dropped.private
        );
    }
    kept
}

/// Which of `notes` (each a title and its text) written for what sessions repeated are worth showing: all of
/// them where there is no decisions model, or it couldn't be asked.
pub async fn notes_worth(notes: &[(String, String)]) -> Vec<bool> {
    let all = vec![true; notes.len()];
    if notes.is_empty() {
        return all;
    }
    let Some(d) = judge() else {
        return all;
    };
    let questions = notes
        .iter()
        .enumerate()
        .map(|(i, (title, text))| {
            (
                format!("n{i}"),
                Question::Likely(format!(
                    "{SPARES} The note: {title}. {}",
                    text.replace('\n', " ")
                )),
            )
        })
        .collect();
    match d.decide(&json!(STATE), questions).await {
        Ok(a) => (0..notes.len())
            .map(|i| {
                a.get(&format!("n{i}"))
                    .is_none_or(|a| a.likely() >= SPARES_AT)
            })
            .collect(),
        Err(e) => {
            eprintln!("index notes: the decisions model couldn't judge them ({e:#}): all kept");
            all
        }
    }
}
