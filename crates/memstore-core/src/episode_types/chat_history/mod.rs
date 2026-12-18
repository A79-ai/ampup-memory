//! A person's conversation with an AI assistant, from the history its app exports (ChatGPT, claude.ai, Gemini):
//! one conversation per episode, its source the app's and the conversation's id (`chatgpt:<id>`, `claude:<uuid>`,
//! `gemini:<id>`), or any other app's name and id (`chat:<app>:<id>`). The body is its title, a few lines about it,
//! then its turns, each opening a paragraph with who said it, bold or not, and when if known:
//!
//! ```text
//! # Marathon plan
//!
//! ChatGPT conversation, 2025-03-14
//!
//! **User** (2025-03-14 10:05 UTC): I'm training for a marathon in June.
//!
//! **ChatGPT** (2025-03-14 10:06 UTC): Here is a 16-week plan…
//! ```
//!
//! The person's turns (`User`, or `You`) are what they said: stated, theirs. Everything the assistant wrote (the app's
//! name, `Assistant`, or what the app says it saved to its memory of them) is an agent's: a fact citing it is an
//! agent's ([`crate::origin`]), and extraction reads only the person's turns ([`person_text`]), as it reads only
//! what a person typed of a coding session, so what the assistant suggested never becomes something the person
//! said or believes. A paragraph that opens with any other name (`**Step 1**: …` in a reply) is part of the turn
//! it is in. Its catalog is the one notes and sessions are read with.

use anyhow::Result;

use super::{Cite, EpisodeType, Format, Header, Unit, first_line};
use crate::Episode;

pub struct ChatHistory;

/// The source prefixes, and the name each app's turns go under in its export.
const APPS: [(&str, &str); 3] = [
    ("chatgpt:", "ChatGPT"),
    ("claude:", "Claude"),
    ("gemini:", "Gemini"),
];

/// The prefix of any other app's conversations, `chat:<app>:<id>`: its turns go under the app's name or `Assistant`.
const ANY_APP: &str = "chat:";

/// The names the person's own turns go under.
const PERSON: [&str; 2] = ["User", "You"];

impl EpisodeType for ChatHistory {
    fn name(&self) -> &'static str {
        "chat_history"
    }
    fn format(&self) -> Format {
        Format::Messages
    }
    fn source_prefixes(&self) -> &'static [&'static str] {
        &["chatgpt:", "claude:", "gemini:", ANY_APP]
    }
    fn catalog_json(&self) -> &'static str {
        include_str!("../../../../memstore/schemas/engineering.json")
    }
    fn instructions(&self) -> &'static str {
        "A person's conversation with an AI assistant, their turns only. Write what it shows that stays true about \
         the person and their life and work, each citing the turn it comes from: never what the assistant said, \
         suggested or concluded."
    }
    /// Its turns; a body with none (a corpus that names its sources so, in another shape) is read as running text,
    /// as a document is.
    fn units(&self, ep: &Episode) -> Result<Vec<Unit>> {
        let text = String::from_utf8_lossy(&ep.body);
        let turns = turns(&text, app(&ep.source));
        if turns.is_empty() {
            return super::doc::Doc.units(ep);
        }
        Ok(turns
            .into_iter()
            .enumerate()
            .map(|(i, t)| Unit {
                index: i,
                speaker: Some(t.who.clone()),
                cite: Cite::Message {
                    // Its place in the conversation: turns a minute apart share a time.
                    ts: i.to_string(),
                    bot: !t.person,
                    author: t.who,
                    permalink: None,
                },
                text: t.text,
            })
            .collect())
    }
    /// The person's turns alone: what the assistant said, suggested or concluded is never read as theirs, by a
    /// schema's extraction as by the goal-blind prompt ([`person_text`]). A body with no turns is read whole.
    fn read_units(&self, ep: &Episode) -> Result<Vec<Unit>> {
        let mut units = self.units(ep)?;
        units.retain(|u| !matches!(u.cite, Cite::Message { bot: true, .. }));
        Ok(units)
    }
    /// Its title (the `#` line it opens with), else its first turn's first line.
    fn header(&self, ep: &Episode) -> Header {
        let text = String::from_utf8_lossy(&ep.body);
        let title = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .filter(|l| l.starts_with('#'))
            .and_then(|l| first_line(l.trim_start_matches('#'), 80))
            .or_else(|| {
                turns(&text, app(&ep.source))
                    .into_iter()
                    .next()
                    .and_then(|t| first_line(&t.text, 80))
            });
        Header {
            title,
            ..Header::default()
        }
    }
}

/// One turn: who said it, whether that is the person, and what they said.
struct Turn {
    who: String,
    person: bool,
    text: String,
}

/// The app whose history a source is from (`ChatGPT`; `myapp` for `chat:myapp:<id>`), as its turns are named.
fn app(source: &str) -> Option<&str> {
    APPS.iter()
        .find(|(p, _)| source.starts_with(p))
        .map(|(_, a)| *a)
        .or_else(|| {
            let (app, _) = source.strip_prefix(ANY_APP)?.split_once(':')?;
            (!app.is_empty()).then_some(app)
        })
}

/// Who opens `line`, if it opens a turn: `**Who** (time): text` or `Who: text`, where Who is the person or the
/// assistant (the app's name, alone or followed by more, or `Assistant`). (who, is it the person, the rest.)
fn opens(line: &str, app: Option<&str>) -> Option<(String, bool, String)> {
    let (who, rest) = match line.strip_prefix("**") {
        Some(l) => l.split_once("**")?,
        None => {
            let end = line.find([':', '('])?;
            (line[..end].trim_end(), &line[end..])
        }
    };
    let who = who.trim();
    let rest = rest.trim_start();
    // An optional time in brackets, then the colon.
    let rest = match rest.strip_prefix('(') {
        Some(r) => r.split_once(')')?.1.trim_start(),
        None => rest,
    };
    let said = rest.strip_prefix(':')?.trim_start().to_string();
    let person = PERSON.iter().any(|p| who.eq_ignore_ascii_case(p));
    let assistant = who.eq_ignore_ascii_case("Assistant")
        || app.is_some_and(|a| {
            who.get(..a.len())
                .is_some_and(|h| h.eq_ignore_ascii_case(a))
                && who[a.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_alphanumeric())
        });
    (person || assistant).then(|| (who.to_string(), person, said))
}

/// The turns of a body: each opens a paragraph (after a blank line, or as the body's first line) with who said it
/// ([`opens`]); what comes before the first is the title and what is said about the conversation.
fn turns(text: &str, app: Option<&str>) -> Vec<Turn> {
    let mut out: Vec<Turn> = vec![];
    let mut blank = true;
    for line in text.lines() {
        let opened = blank.then(|| opens(line, app)).flatten();
        blank = line.trim().is_empty();
        match (opened, out.last_mut()) {
            (Some((who, person, said)), _) => out.push(Turn {
                who,
                person,
                text: said,
            }),
            (None, Some(t)) => {
                t.text.push('\n');
                t.text.push_str(line);
            }
            (None, None) => {}
        }
    }
    for t in &mut out {
        t.text = t.text.trim().to_string();
    }
    out.retain(|t| !t.text.is_empty());
    out
}

/// What extraction reads of a chat history: its title, then the person's own turns, each as `User: …`; the
/// assistant's are left out. None for any other episode, and for one with no turns (read whole).
pub fn person_text(ep: &Episode) -> Option<String> {
    let t = super::claimed(ep).filter(|t| t.name() == ChatHistory.name())?;
    let text = String::from_utf8_lossy(&ep.body);
    let turns = turns(&text, app(&ep.source));
    // No turns at all: running text, read whole as a document is.
    if turns.is_empty() {
        return None;
    }
    let said: Vec<String> = turns
        .into_iter()
        .filter(|t| t.person)
        .map(|t| format!("User: {}", t.text))
        .collect();
    // Nothing the person said: nothing to read, the title alone included.
    if said.is_empty() {
        return Some(String::new());
    }
    let title = t.header(ep).title.map(|h| format!("# {h}"));
    Some(
        title
            .into_iter()
            .chain(said)
            .collect::<Vec<_>>()
            .join("\n\n"),
    )
}
