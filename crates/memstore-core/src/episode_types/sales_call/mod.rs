//! A recorded sales call. The body is the call's transcript, as JSON from the recorder (turns with speaker,
//! start and text, and the meeting's id, title and participants) or as `[mm:ss] Speaker: text` lines. Facts cite
//! a turn: its number, when it starts and who spoke. The engine writes the meeting's name (its title) and time,
//! who was invited (from the participants) and who attended (from who spoke); the model writes the rest, from
//! `catalog.json`.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{Cite, EngineFact, EpisodeType, Format, Header, Unit, speaker_lines};
use crate::Episode;

pub struct SalesCall;

/// The recorder's JSON: `turns` with `speaker` (or `speaker_id`), `start_ms` (or `start_time` in seconds) and
/// `text`; `meeting` (`meeting:<id>`), `title` and `participants` (`{id, name}`) when known.
#[derive(Deserialize)]
struct Body {
    #[serde(default)]
    meeting: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    participants: Vec<Participant>,
    turns: Vec<Turn>,
}

#[derive(Deserialize)]
struct Participant {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct Turn {
    #[serde(alias = "speaker_id")]
    speaker: String,
    #[serde(default)]
    start_ms: Option<u64>,
    #[serde(default)]
    start_time: Option<f64>,
    text: String,
}

impl EpisodeType for SalesCall {
    fn name(&self) -> &'static str {
        "sales_call"
    }
    fn format(&self) -> Format {
        Format::Transcript
    }
    fn source_prefixes(&self) -> &'static [&'static str] {
        &["meeting:", "gong:", "zoom:", "recall:", "ampup:meeting:"]
    }
    fn catalog_json(&self) -> &'static str {
        include_str!("catalog.json")
    }
    fn items(&self) -> &'static [&'static str] {
        &["commitment", "objection"]
    }
    fn engine_predicates(&self) -> &'static [&'static str] {
        &[
            crate::query::schema::NAME,
            "scheduled_at",
            "invited",
            "attended_by",
        ]
    }
    fn instructions(&self) -> &'static str {
        "A recorded sales call between our reps (internal) and a prospect (external). Write simple statements the \
         call makes, each citing the turn it is said in. Never judge status or progress: that is worked out later \
         from many episodes."
    }
    fn units(&self, ep: &Episode) -> Result<Vec<Unit>> {
        let text = String::from_utf8_lossy(&ep.body);
        if text.trim_start().starts_with('{') {
            let b: Body =
                serde_json::from_str(&text).context("sales_call body: not a transcript")?;
            return Ok(b
                .turns
                .into_iter()
                .enumerate()
                .map(|(i, t)| {
                    let at_ms = t.start_ms.or(t.start_time.map(|s| (s * 1000.0) as u64));
                    Unit {
                        index: i,
                        speaker: Some(t.speaker.clone()),
                        text: t.text,
                        cite: Cite::Turn {
                            turn: i,
                            at_ms,
                            speaker: t.speaker,
                        },
                    }
                })
                .collect());
        }
        Ok(speaker_lines(&text)
            .into_iter()
            .enumerate()
            .map(|(i, (at_ms, who, text))| {
                let speaker = who.unwrap_or_default();
                Unit {
                    index: i,
                    speaker: (!speaker.is_empty()).then(|| speaker.clone()),
                    text,
                    cite: Cite::Turn {
                        turn: i,
                        at_ms,
                        speaker,
                    },
                }
            })
            .collect())
    }
    /// The recorder's title, the meeting the call is the record of, and its participants.
    fn header(&self, ep: &Episode) -> Header {
        let text = String::from_utf8_lossy(&ep.body);
        let Some(b) = text
            .trim_start()
            .starts_with('{')
            .then(|| serde_json::from_str::<Body>(&text).ok())
            .flatten()
        else {
            return Header::default();
        };
        Header {
            title: b.title.filter(|t| !t.trim().is_empty()),
            subject: b.meeting,
            people: b.participants.into_iter().map(|p| (p.id, p.name)).collect(),
        }
    }
    /// Invited: every participant. Attended: a participant who speaks, cited at their first turn. Calendar
    /// participants are only invitees: a no-show is invited and never attends.
    /// Who speaks is [`attendance`]. The meeting's name is the recorder's title and its `scheduled_at` the
    /// episode's time, so it is found by either.
    fn engine_facts(&self, ep: &Episode, units: &[Unit]) -> Result<Vec<EngineFact>> {
        let text = String::from_utf8_lossy(&ep.body);
        if !text.trim_start().starts_with('{') {
            return Ok(vec![]);
        }
        let b: Body = serde_json::from_str(&text).context("sales_call body: not a transcript")?;
        let Some(meeting) = b.meeting else {
            return Ok(vec![]);
        };
        let fact = |predicate: &str, value: String, cite: Cite| EngineFact {
            subject: meeting.clone(),
            predicate: predicate.into(),
            value,
            cite,
        };
        let field = |field: &str| Cite::Field {
            object: meeting.clone(),
            field: field.into(),
            changed_at: None,
        };
        let mut out = vec![];
        if let Some(title) = b.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            out.push(fact(
                crate::query::schema::NAME,
                title.into(),
                field("title"),
            ));
        }
        if let Some(at) = chrono::DateTime::from_timestamp_micros(ep.occurred_at) {
            let at = at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            out.push(fact("scheduled_at", at, field("occurred_at")));
        }
        let spoke = attendance(&b.participants, units);
        for (p, turn) in b.participants.iter().zip(spoke) {
            out.push(fact("invited", p.id.clone(), field("participants")));
            if let Some(u) = turn {
                out.push(fact("attended_by", p.id.clone(), u.cite.clone()));
            }
        }
        Ok(out)
    }
}

/// The turn each participant first speaks in, if they speak. A speaker's label is the participants it names most
/// surely ([`names`]). A label that names no one and is one capitalised word ("Theo") is the participant whose
/// name is only their address, still unheard, whose address starts with its initial (tquimby@), when they are the
/// only such participant and it the only such label with that initial.
fn attendance<'a>(people: &[Participant], units: &'a [Unit]) -> Vec<Option<&'a Unit>> {
    let mut first: Vec<Option<&Unit>> = vec![None; people.len()];
    let mut nobody: Vec<(&Unit, char)> = vec![];
    let mut seen = std::collections::HashSet::new();
    for u in units {
        let Some(label) = u.speaker.as_deref().filter(|s| seen.insert(*s)) else {
            continue;
        };
        let sure: Vec<(usize, u8)> = people
            .iter()
            .enumerate()
            .filter_map(|(i, p)| names(label, p).map(|n| (i, n)))
            .collect();
        match sure.iter().map(|(_, n)| *n).max() {
            Some(best) => {
                for (i, n) in sure {
                    if n == best && first[i].is_none() {
                        first[i] = Some(u);
                    }
                }
            }
            None => nobody.extend(initial(label).map(|c| (u, c))),
        }
    }
    for &(u, c) in &nobody {
        let unheard: Vec<usize> = (0..people.len())
            .filter(|&i| {
                first[i].is_none() && !named(&people[i]) && local_part(&people[i]).starts_with(c)
            })
            .collect();
        if let [i] = unheard[..]
            && nobody.iter().filter(|(_, d)| *d == c).count() == 1
        {
            first[i] = Some(u);
        }
    }
    first
}

/// How surely a speaker's label names a participant: 3 by their id, address or name; 1 by their first name. When
/// their name is only their address ([`named`]), also 2 by a full name the address is made from in a common way
/// (first.last, flast, firstl, last.first, lastf, first or last: "Nora Whitfield" is nwhitfield@), and 1 by a
/// first name the address starts with ("Theo" is theo.quimby@). None: not them.
fn names(label: &str, p: &Participant) -> Option<u8> {
    let label = label.trim().to_lowercase();
    if label.is_empty() {
        return None;
    }
    let name = p.name.trim().to_lowercase();
    if label == p.id.to_lowercase() || label == address(p) || label == name {
        return Some(3);
    }
    if !named(p)
        && let Some(words) = name_words(&label)
    {
        let local = local_part(p);
        match words.as_slice() {
            [w] if w.chars().count() >= 3 && local.starts_with(w.as_str()) => return Some(1),
            [f, .., l] => {
                let (f0, l0): (String, String) =
                    (f.chars().take(1).collect(), l.chars().take(1).collect());
                let shapes = [
                    format!("{f}{l}"),
                    format!("{f0}{l}"),
                    format!("{f}{l0}"),
                    format!("{l}{f}"),
                    format!("{l}{f0}"),
                ];
                if shapes.contains(&local) || local == *f || local == *l {
                    return Some(2);
                }
            }
            _ => {}
        }
    }
    let first_word = |s: &str| s.split_whitespace().next().map(str::to_owned);
    (first_word(&label) == first_word(&name)).then_some(1)
}

/// Whether a participant's name says more than their address: not empty, not an address, and not the address's
/// local part, perhaps followed by a surname cut from it ("Nwhitfield", "Tquimby Quimby" for nwhitfield@ and
/// tquimby@ say nothing more). A participant with no address is named.
fn named(p: &Participant) -> bool {
    let local = local_part(p);
    if p.name.contains('@') {
        return false;
    }
    let words: Vec<String> = p
        .name
        .split_whitespace()
        .map(|w| {
            w.chars()
                .filter(char::is_ascii_alphabetic)
                .map(|c| c.to_ascii_lowercase())
                .collect()
        })
        .filter(|w: &String| !w.is_empty())
        .collect();
    let Some((first, rest)) = words.split_first() else {
        return false;
    };
    local.is_empty() || *first != local || !rest.iter().all(|w| local.ends_with(w.as_str()))
}

/// A participant's address, from their id (`contact:jo@acme.com`), in lower case; empty when it holds none.
fn address(p: &Participant) -> String {
    let a = p.id.split_once(':').map_or(p.id.as_str(), |(_, a)| a);
    if a.contains('@') {
        a.to_lowercase()
    } else {
        String::new()
    }
}

/// The letters of a participant's address before the `@` (`nwhitfield`), in lower case; empty without one.
fn local_part(p: &Participant) -> String {
    address(p)
        .split_once('@')
        .map_or(String::new(), |(local, _)| {
            local.chars().filter(char::is_ascii_alphabetic).collect()
        })
}

/// A label's words in lower case, without punctuation; None for an address or a label with a digit in it (a phone
/// number, "Speaker 2").
fn name_words(label: &str) -> Option<Vec<String>> {
    if label.contains('@') || label.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    let words: Vec<String> = label
        .split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphabetic())
                .flat_map(char::to_lowercase)
                .collect()
        })
        .filter(|w: &String| !w.is_empty())
        .collect();
    (!words.is_empty()).then_some(words)
}

/// The initial, in lower case, of a label that is one capitalised word ("Theo").
fn initial(label: &str) -> Option<char> {
    let mut chars = label.trim().chars();
    let c = chars.next().filter(|c| c.is_uppercase())?;
    let rest: Vec<char> = chars.collect();
    (!rest.is_empty() && rest.iter().all(|c| c.is_lowercase()))
        .then(|| c.to_lowercase().next().unwrap_or(c))
}
