//! The gate on generic advice: what a team note's writer or editor adds is kept only where it tells an agent
//! something of this organization's own, which a capable agent new to it couldn't know or wouldn't do unprompted.
//!
//! The writer is told to leave generic practice out ([`crate::advice::NOTE_KINDS`]), and it writes it anyway. On one
//! production org, of 86 note items the session judge found agents followed anyway, 65% were good practice any
//! capable agent follows (fetch the PR's checks before merging, look for running servers before removing a worktree)
//! and 16% were the team's own; of 35 items it found helped, 74% were the team's own (a log index and its cluster
//! field, which identity a deploy needs, how the team formats review findings). Dropping such items once the judge
//! has seen them redundant often enough ([`crate::advice`]'s curb) comes late: each rewrite brings new ones.
//!
//! So each item a note's writer or editor adds to Steps, Pitfalls or Verification is asked of the decisions model
//! ([`crate::decide`]) whether it is the organization's own ([`GENERIC_ASK`]), and one it finds unlikely to be is
//! dropped ([`GENERIC_MIN`]). Asked of 120 hand-labelled items, it found 51 of 62 generic ones and 1 of 40 the
//! team's own; asked instead whether an agent would do the item anyway, it found 34 generic ones for the same loss.
//! With the exemption below, it drops 22 of the generic ones and none of the team's own.
//!
//! **A lesson people kept correcting stays.** Agents follow most good practice, so the judge finds such an item
//! redundant; the times they don't are where people correct them, and about half the generic items judged redundant
//! were things several people had corrected agents on. Such an item isn't deleted: where the rules people set in
//! their graded requests (each run's `rule`) say the same as it, from at least [`CORRECTED_PEOPLE`] people
//! ([`corrected_by`]), it is kept, and moving it to the standing rules every task is handed is theirs
//! ([`crate::keep`]). The curb spares such an item the same way.
//!
//! Only a team's notes are gated: a person's own may go only to the decisions model extraction's route takes, and
//! hold their own preferences. With no decisions model, or one that fails or is slow, every item is kept.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use memstore_core::genai_trace::{Prompt, with_prompt};
use serde_json::json;

use crate::decide::{Decider, Question};

/// Whether a team's notes are gated (`AMPUP_MEMORY_ADVICE_GENERIC_GATE`, on unless `off`).
pub(crate) fn on() -> bool {
    !std::env::var("AMPUP_MEMORY_ADVICE_GENERIC_GATE")
        .is_ok_and(|v| v.trim().eq_ignore_ascii_case("off"))
}

/// What the decisions model is asked of each item a note's writer or editor added, the item after it; the situation,
/// its When and the whole note are its state.
pub(crate) const GENERIC_ASK: &str = "The advice in the state was written for an organization's AI agents from their \
past work. Does the item below tell an agent something particular to this organization, that a capable agent new to \
it could not know or would not do unprompted? It does when it names one of the organization's own things (a \
repository, file path, service, database table, account, channel, environment, internal tool or skill, setting, or a \
specific value), or states a choice this team made where other teams choose differently (which tool, which merge \
style, which identity, where things go, who must approve). It doesn't when it is good practice any capable agent \
follows, or how a widely used tool works, even when it quotes a command, a flag or a file name. The item:";

/// How likely the decisions model must find an item the organization's own ([`GENERIC_ASK`]) for it to be kept.
/// Chosen on half of the hand-labelled items and checked on the other half: 26 of 31 generic items dropped there, 1
/// of 19 of the team's own.
pub(crate) const GENERIC_MIN: f64 = 0.25;

/// What the decisions model is asked of each rule a person set that may say what an item does ([`corrected_by`]):
/// the item is the state, the rule follows the question.
/// Of the hand-labelled items the gate found generic that a correction theme of three or more people ties to, asked
/// instead whether the rule asks for the same thing (12 rules sharing two words), 25 were still dropped; asked this, of
/// 24 rules sharing a word, 10 are, while it spares one more of the items no theme ties to.
pub(crate) const SAME_ASK: &str = "The item in the state is advice given to an organization's AI agents. Would an \
agent that followed the item have done what the correction below, which a person gave an agent, asks for, so that the \
person would not have needed to give it? Answer high too when the correction asks for one case of what the item asks. \
The correction:";

/// How likely the decisions model must find a rule says what an item does ([`SAME_ASK`]).
const SAME_MIN: f64 = 0.5;

/// How many people's rules must say what an item does for it to stay, generic or redundant as it may be.
pub(crate) const CORRECTED_PEOPLE: usize = 2;

/// The most rules asked about for one item: those sharing the most words with it.
const CANDIDATES: usize = 24;

/// The longest a learn waits for one request to the decisions model before it keeps the items it asked about.
const WAIT: Duration = Duration::from_secs(30);

/// Words too common in advice and rules to say two of them are about the same thing.
const COMMON: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "into", "when", "then", "than", "not",
    "but", "are", "was", "were", "you", "your", "its", "they", "them", "their", "have", "has",
    "had", "any", "all", "each", "one", "only", "also", "what", "which", "who", "how", "use",
    "used", "using", "run", "runs", "make", "sure", "before", "after", "about", "over", "under",
    "there", "here", "been", "being", "does", "doing", "done", "should", "would", "could", "must",
    "can", "will", "just", "more",
];

/// A text's words of three characters or more (letters, digits, `_`, `.`, `-`), lowercased, without the
/// [`COMMON`] ones.
fn words(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '.' | '-')))
        .map(|w| w.trim_matches(|c: char| matches!(c, '.' | '-' | '_')))
        .filter(|w| w.chars().count() >= 3 && !COMMON.contains(w))
        .map(String::from)
        .collect()
}

/// The rules people set for their future work in their graded requests (`rule`), each with who set it.
pub(crate) struct Corrections {
    rules: Vec<(String, String, HashSet<String>)>,
}

impl Corrections {
    /// From each (who set it, rule).
    pub(crate) fn of<'a>(rules: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Corrections {
            rules: rules
                .into_iter()
                .filter(|(_, r)| !r.trim().is_empty())
                .map(|(who, r)| (who.to_string(), r.to_string(), words(r)))
                .collect(),
        }
    }

    /// The rules sharing a word with `item`, the most shared first, at most [`CANDIDATES`]; none where
    /// fewer than [`CORRECTED_PEOPLE`] people set them, as then none could be enough.
    fn candidates(&self, item: &str) -> Vec<&(String, String, HashSet<String>)> {
        let w = words(item);
        let mut scored: Vec<(usize, usize)> = self
            .rules
            .iter()
            .enumerate()
            .map(|(i, (_, _, rw))| (rw.intersection(&w).count(), i))
            .filter(|(n, _)| *n >= 1)
            .collect();
        scored.sort_by(|a, b| b.cmp(a));
        let out: Vec<_> = scored
            .into_iter()
            .take(CANDIDATES)
            .map(|(_, i)| &self.rules[i])
            .collect();
        let people: HashSet<&str> = out.iter().map(|r| r.0.as_str()).collect();
        match people.len() >= CORRECTED_PEOPLE {
            true => out,
            false => vec![],
        }
    }
}

/// How many people set a rule saying what `item` does ([`SAME_ASK`]); none when the decisions model failed or was
/// slow.
pub(crate) async fn corrected_by(d: &Decider, c: &Corrections, item: &str) -> Option<usize> {
    let candidates = c.candidates(item);
    if candidates.is_empty() {
        return Some(0);
    }
    let state = json!({"item": item.chars().take(1_000).collect::<String>()});
    let questions = candidates
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let rule: String = r.1.chars().take(400).collect();
            (
                format!("rule_{i}"),
                Question::Likely(format!("{SAME_ASK} {rule}")),
            )
        })
        .collect();
    // Each question is SAME_ASK and a rule: its fixed text is SAME_ASK.
    let asked = with_prompt(
        Prompt::of("decide.advice_corrected", &[SAME_ASK]),
        d.decide(&state, questions),
    );
    let a = match tokio::time::timeout(WAIT, asked).await {
        Ok(Ok(a)) => a,
        Ok(Err(e)) => {
            eprintln!("advice: the rules people set weren't matched to an item: {e:#}");
            return None;
        }
        Err(_) => {
            eprintln!(
                "advice: the rules people set weren't matched to an item within {}s",
                WAIT.as_secs()
            );
            return None;
        }
    };
    let people: HashSet<&str> = candidates
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            a.get(&format!("rule_{i}"))
                .is_some_and(|a| a.likely() >= SAME_MIN)
        })
        .map(|(_, r)| r.0.as_str())
        .collect();
    Some(people.len())
}

/// What a team note's writer and editor are checked with: the decisions model, the rules people set, the situation
/// the note is for, and what it dropped and kept, counted across the notes of a learn.
pub(crate) struct Gate<'a> {
    pub d: &'a Decider,
    pub corrections: &'a Corrections,
    /// Items dropped as generic.
    pub dropped: AtomicUsize,
    /// Items found generic but kept, as rules of enough people say the same.
    pub corrected: AtomicUsize,
}

impl<'a> Gate<'a> {
    pub(crate) fn new(d: &'a Decider, corrections: &'a Corrections) -> Self {
        Gate {
            d,
            corrections,
            dropped: AtomicUsize::new(0),
            corrected: AtomicUsize::new(0),
        }
    }

    /// Which of `items` (as an agent reads them) to drop from the note `advice` (as an agent is served it) of
    /// `situation` (`category: situation`) whose When is `when`: those the decisions model finds unlikely to be the
    /// organization's own ([`GENERIC_MIN`]) that no [`CORRECTED_PEOPLE`] people's rules say. An item `keep` marks
    /// (one that helped agents in sessions) is never asked. None dropped when the model fails or is slow.
    pub(crate) async fn generic(
        &self,
        situation: &str,
        when: &str,
        advice: &str,
        items: &[String],
        keep: &[bool],
    ) -> Vec<bool> {
        let mut drop = vec![false; items.len()];
        let asked: Vec<usize> = (0..items.len())
            .filter(|i| !keep.get(*i).copied().unwrap_or(false))
            .collect();
        if asked.is_empty() {
            return drop;
        }
        let state = json!({"situation": situation, "when": when,
                           "advice": advice.chars().take(3_000).collect::<String>()});
        let questions = asked
            .iter()
            .map(|i| {
                let item: String = items[*i].chars().take(600).collect();
                (
                    format!("item_{i}"),
                    Question::Likely(format!("{GENERIC_ASK} {item}")),
                )
            })
            .collect();
        // Each question is GENERIC_ASK and an item: its fixed text is GENERIC_ASK.
        let deciding = with_prompt(
            Prompt::of("decide.advice_generic", &[GENERIC_ASK]),
            self.d.decide(&state, questions),
        );
        let a = match tokio::time::timeout(WAIT, deciding).await {
            Ok(Ok(a)) => a,
            Ok(Err(e)) => {
                eprintln!(
                    "advice {situation}: its items weren't checked for generic practice, all kept: {e:#}"
                );
                return drop;
            }
            Err(_) => {
                eprintln!(
                    "advice {situation}: its items weren't checked for generic practice within {}s, all kept",
                    WAIT.as_secs()
                );
                return drop;
            }
        };
        for i in asked {
            let p = a.get(&format!("item_{i}")).map_or(1.0, |a| a.likely());
            if p >= GENERIC_MIN {
                continue;
            }
            match corrected_by(self.d, self.corrections, &items[i]).await {
                Some(n) if n >= CORRECTED_PEOPLE => {
                    eprintln!(
                        "advice {situation}: an item reads as generic practice ({p:.2}), kept: rules {n} people set \
                         say the same"
                    );
                    self.corrected.fetch_add(1, Ordering::Relaxed);
                }
                // Unmatched for a failure: kept, as an item the model didn't answer is.
                None => {}
                Some(_) => {
                    eprintln!(
                        "advice {situation}: an item dropped as generic practice ({p:.2}): {}",
                        items[i].lines().next().unwrap_or_default()
                    );
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                    drop[i] = true;
                }
            }
        }
        drop
    }
}
