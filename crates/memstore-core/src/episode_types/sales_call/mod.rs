//! A recorded sales call. The body is the call's transcript, as JSON from the recorder (turns with speaker,
//! start and text, and the meeting's id and participants) or as `[mm:ss] Speaker: text` lines. Facts cite a turn:
//! its number, when it starts and who spoke. The engine writes who was invited (from the participants) and who
//! attended (from who spoke); the model writes the rest, from `catalog.json`.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{Cite, EngineFact, EpisodeType, Format, Header, Unit, speaker_lines};
use crate::Episode;

pub struct SalesCall;

/// The recorder's JSON: `turns` with `speaker` (or `speaker_id`), `start_ms` (or `start_time` in seconds) and
/// `text`; `meeting` (`meeting:<id>`) and `participants` (`{id, name}`) when known.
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
        &["invited", "attended_by"]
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
    fn engine_facts(&self, ep: &Episode, units: &[Unit]) -> Result<Vec<EngineFact>> {
        let text = String::from_utf8_lossy(&ep.body);
        if !text.trim_start().starts_with('{') {
            return Ok(vec![]);
        }
        let b: Body = serde_json::from_str(&text).context("sales_call body: not a transcript")?;
        let Some(meeting) = b.meeting else {
            return Ok(vec![]);
        };
        let mut out = vec![];
        for p in &b.participants {
            out.push(EngineFact {
                subject: meeting.clone(),
                predicate: "invited".into(),
                value: p.id.clone(),
                cite: Cite::Field {
                    object: meeting.clone(),
                    field: "participants".into(),
                    changed_at: None,
                },
            });
            let first = p
                .name
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_lowercase();
            let spoke = units.iter().find(|u| {
                u.speaker.as_deref().is_some_and(|s| {
                    let s = s.to_lowercase();
                    s == p.name.to_lowercase()
                        || s.split_whitespace().next() == Some(first.as_str())
                })
            });
            if let Some(u) = spoke {
                out.push(EngineFact {
                    subject: meeting.clone(),
                    predicate: "attended_by".into(),
                    value: p.id.clone(),
                    cite: u.cite.clone(),
                });
            }
        }
        Ok(out)
    }
}
