//! An application's AI agent at work, from the OpenTelemetry traces the application sends (`POST /v1/traces`, read
//! by the server's `otel` module): one conversation, or one trace where there is no conversation id, per episode,
//! its source `otel:<service>:<conversation>:<copy>`, the copy naming who sent it and to whom. The body is a title, a line about the run (the service, the model,
//! how many model and tool calls, tokens, cost, time, errors), then its turns, each opening a paragraph with who
//! said it and when:
//!
//! ```text
//! # refund my order
//!
//! Agent trace from support-bot, 2026-12-09. Model gpt-5. 2 model calls, 1 tool call, 1920 tokens, 4.1 s.
//!
//! **User** (10:05:01 UTC): refund my order 4471
//!
//! **Assistant** (10:05:02 UTC): Let me look it up.
//!
//! **Tool lookup_order** (10:05:02 UTC): called with {"id":"4471"}; returned {"days":12}
//! ```
//!
//! The users are the application's, not the memory's members, and the agent's words are a program's: nothing here
//! is a person's own statement. A model doesn't read it ([`EpisodeType::uses_model`]): traces come per request,
//! far more often than anything else memory takes in, and what they teach is read across many of them, not one at a
//! time. They are kept for search, and for whoever the sender named as their readers.

use anyhow::Result;

use super::{Cite, EpisodeType, Format, Header, Unit, first_line};
use crate::Episode;

pub struct AgentTrace;

/// The prefix of every agent trace's source.
pub const PREFIX: &str = "otel:";

impl EpisodeType for AgentTrace {
    fn name(&self) -> &'static str {
        "agent_trace"
    }
    fn format(&self) -> Format {
        Format::Messages
    }
    fn source_prefixes(&self) -> &'static [&'static str] {
        &[PREFIX]
    }
    fn catalog_json(&self) -> &'static str {
        include_str!("../../../../memstore/schemas/engineering.json")
    }
    fn uses_model(&self) -> bool {
        false
    }
    fn instructions(&self) -> &'static str {
        "An application's AI agent answering its users, with the tool calls it made. Write what it shows that stays \
         true about the application, its agent and its tools: never anything about the user."
    }
    /// Its turns; a body with none is read as running text, as a document is.
    fn units(&self, ep: &Episode) -> Result<Vec<Unit>> {
        let text = String::from_utf8_lossy(&ep.body);
        let turns = turns(&text);
        if turns.is_empty() {
            return super::doc::Doc.units(ep);
        }
        Ok(turns
            .into_iter()
            .enumerate()
            .map(|(i, (who, text))| Unit {
                index: i,
                speaker: Some(who.clone()),
                cite: Cite::Message {
                    ts: i.to_string(),
                    bot: who != "User",
                    author: who,
                    permalink: None,
                },
                text,
            })
            .collect())
    }
    /// Its title, the `#` line it opens with.
    fn header(&self, ep: &Episode) -> Header {
        let text = String::from_utf8_lossy(&ep.body);
        let title = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .filter(|l| l.starts_with('#'))
            .and_then(|l| first_line(l.trim_start_matches('#'), 80));
        Header {
            title,
            ..Header::default()
        }
    }
}

/// The turns of a body: each paragraph that opens `**Who** (time): text` starts one, and the paragraphs after it
/// that open no turn are part of it.
fn turns(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for para in text.split("\n\n") {
        let p = para.trim();
        if p.is_empty() {
            continue;
        }
        match opens(p) {
            Some((who, rest)) => out.push((who, rest)),
            None => {
                if let Some((_, t)) = out.last_mut() {
                    t.push_str("\n\n");
                    t.push_str(p);
                }
            }
        }
    }
    out
}

/// `**Who** (time): text` as (Who, text); the time is optional.
fn opens(p: &str) -> Option<(String, String)> {
    let (who, rest) = p.strip_prefix("**")?.split_once("**")?;
    let rest = rest.trim_start();
    let rest = match rest.strip_prefix('(') {
        Some(r) => r.split_once(')')?.1.trim_start(),
        None => rest,
    };
    let rest = rest.strip_prefix(':')?;
    let who = who.trim();
    (!who.is_empty()).then(|| (who.to_string(), rest.trim().to_string()))
}
