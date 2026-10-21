//! An email. The body is the message, as JSON (`message_id`, `from`, `sent_at`, `subject`, `body`) or as text
//! with `From:`, `Date:` and `Message-ID:` headers above a blank line. Facts cite a paragraph of the body.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{Cite, EpisodeType, Format, Unit};
use crate::Episode;

pub struct Email;

#[derive(Deserialize)]
struct Body {
    #[serde(default)]
    message_id: String,
    from: String,
    #[serde(default)]
    sent_at: Option<String>,
    #[serde(default)]
    subject: String,
    body: String,
}

impl EpisodeType for Email {
    fn name(&self) -> &'static str {
        "email"
    }
    fn format(&self) -> Format {
        Format::Email
    }
    fn source_prefixes(&self) -> &'static [&'static str] {
        &["gmail:", "outlook:", "email:"]
    }
    fn catalog_json(&self) -> &'static str {
        include_str!("catalog.json")
    }
    fn items(&self) -> &'static [&'static str] {
        &["commitment", "meeting_plan"]
    }
    fn instructions(&self) -> &'static str {
        "An email between our team and a prospect. Write simple statements it makes, each citing its paragraph: \
         what was sent, proposed, priced or promised. Never judge whether something is done or agreed: that is \
         worked out later from many episodes."
    }
    fn units(&self, ep: &Episode) -> Result<Vec<Unit>> {
        let text = String::from_utf8_lossy(&ep.body);
        let b = if text.trim_start().starts_with('{') {
            serde_json::from_str::<Body>(&text).context("email body: not a message")?
        } else {
            let (head, body) = text.split_once("\n\n").unwrap_or(("", &text));
            let header = |name: &str| {
                head.lines()
                    .find_map(|l| {
                        l.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                    })
                    .map(|(_, v)| v.trim().to_string())
            };
            Body {
                message_id: header("Message-ID").unwrap_or_default(),
                from: header("From").unwrap_or_default(),
                sent_at: header("Date"),
                subject: header("Subject").unwrap_or_default(),
                body: body.to_string(),
            }
        };
        let mut paragraphs: Vec<String> = vec![];
        if !b.subject.is_empty() {
            paragraphs.push(format!("Subject: {}", b.subject));
        }
        paragraphs.extend(
            b.body
                .split("\n\n")
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty()),
        );
        Ok(paragraphs
            .into_iter()
            .enumerate()
            .map(|(i, p)| Unit {
                index: i,
                speaker: Some(b.from.clone()),
                text: p,
                cite: Cite::Email {
                    message_id: b.message_id.clone(),
                    from: b.from.clone(),
                    sent_at: b.sent_at.clone(),
                    paragraph: i,
                },
            })
            .collect())
    }
}
