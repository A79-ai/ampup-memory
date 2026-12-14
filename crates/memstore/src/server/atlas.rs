//! `/admin {op: "atlas_edit"}`: Atlas, a note's text rewritten as its editor asks, on this server's own model
//! account (Sonnet), so a person changing their advice or a skill by hand can say what to change instead of typing
//! it. Atlas only proposes: the text comes back to the editor, who reviews it and saves it (or not) as any edit.
//!
//! The prompt is this server's; the caller sends the text and what to change, each held to a most
//! ([`MAX_TEXT`], [`MAX_ASK`]), and makes at most [`max_per_day`] calls a day (in this server's memory). Metered as
//! an ask, and stopped where asking is.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use anyhow::Result;
use serde_json::{Value, json};

use crate::extract::Extractor;

/// The model Atlas writes with.
const MODEL: &str = "anthropic/claude-sonnet-5.5";

/// The longest text Atlas rewrites, and the longest instruction.
const MAX_TEXT: usize = 40_000;
const MAX_ASK: usize = 2_000;
/// The most characters the summary of a change keeps.
const MAX_SUMMARY: usize = 160;

/// What an edit asks: the text as it stands, what to change, and what the text is.
pub(super) struct Ask {
    text: String,
    instruction: String,
    kind: Kind,
}

#[derive(Clone, Copy)]
enum Kind {
    Advice,
    Skill,
}

impl Ask {
    pub(super) fn parse(v: &Value) -> Result<Ask, String> {
        let text = v["text"]
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .ok_or("text is the markdown to change")?;
        if text.chars().count() > MAX_TEXT {
            return Err(format!("text is at most {MAX_TEXT} characters"));
        }
        let instruction = v["instruction"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or("instruction says what Atlas should change")?;
        if instruction.chars().count() > MAX_ASK {
            return Err(format!("instruction is at most {MAX_ASK} characters"));
        }
        let kind = match v["kind"].as_str().unwrap_or("advice") {
            "advice" => Kind::Advice,
            "skill" => Kind::Skill,
            k => return Err(format!("kind is advice or skill, not {k}")),
        };
        Ok(Ask {
            text: text.to_string(),
            instruction: instruction.to_string(),
            kind,
        })
    }
}

/// Calls a person may make a day: `AMPUP_MEMORY_ATLAS_PER_DAY`, default 200.
fn max_per_day() -> usize {
    std::env::var("AMPUP_MEMORY_ATLAS_PER_DAY")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(200)
}

/// Each person's calls in the last day, in this server's memory.
static CALLS: LazyLock<Mutex<HashMap<String, Vec<std::time::Instant>>>> =
    LazyLock::new(Default::default);

/// Takes one of `user`'s calls of the day, or says why there is none left.
pub(super) fn take(user: &str) -> Result<(), String> {
    let day = std::time::Duration::from_secs(86_400);
    let mut calls = CALLS.lock().unwrap();
    let mine = calls.entry(user.to_string()).or_default();
    mine.retain(|t| t.elapsed() < day);
    let max = max_per_day();
    if mine.len() >= max {
        return Err(format!(
            "{user} has edited with Atlas {max} times today, the most a day: edit by hand, or try again tomorrow"
        ));
    }
    mine.push(std::time::Instant::now());
    Ok(())
}

/// The prompt Atlas is asked, and its template (the prompt with neither text nor request) for its traces.
fn prompt(ask: &Ask) -> (memstore_core::genai_trace::Prompt, String) {
    let what = match ask.kind {
        Kind::Advice => {
            "a piece of advice that coding and work agents read before a kind of task. It is markdown: a \
             `## When` section saying when it applies, then `## Steps` (numbered, each tagged [preference], [fact], \
             [procedure] or the like), and sometimes pitfalls or other sections"
        }
        Kind::Skill => {
            "an agent skill: markdown instructions an agent loads to do a kind of task, possibly with YAML front \
             matter between `---` lines"
        }
    };
    let (text, request) = (&ask.text, &ask.instruction);
    memstore_core::prompt!(
        "atlas.edit",
        [what],
        "You are Atlas, an editor. Below is {what}. Its author asks you to change it.\n\n\
         Make the change asked, and only that: keep every other line exactly as it is, word for word, with its \
         formatting, numbering, tags and front matter. Match the text's voice: short, plain, imperative sentences \
         that say what to do and why. Renumber a list only if you add or remove an item. Don't add commentary, \
         headings or notes about the edit to the text itself. If the request is unclear or asks for nothing that \
         can be changed, return the text unchanged and say why in the summary.\n\n\
         <text>\n{text}\n</text>\n\n\
         <request>\n{request}\n</request>\n\n\
         Answer with one JSON object and nothing else: {{\"text\": the whole changed text, \"summary\": what you \
         changed, in one short sentence in the past tense with no trailing period (\"Rewrote step 2 and added a \
         pitfall about status-only replies\")}}"
    )
}

/// Rewrites the text and answers `{text, summary, model, tokens: {in, out}, cost_usd}`.
pub(super) async fn run(ask: Ask) -> Result<Value> {
    let Some(cx) = Extractor::from_env()? else {
        return Err(super::ToolError("no model is configured on this server".into()).into());
    };
    let cx = cx.with_model(MODEL);
    let max_tokens = (ask.text.len() / 2).clamp(2_000, 16_000);
    let (template, prompt) = prompt(&ask);
    let body = json!({"messages": [{"role": "user", "content": prompt}],
                      "max_tokens": max_tokens, "usage": {"include": true}});
    let v = memstore_core::genai_trace::with_prompt(template, cx.chat(body)).await?;
    let reply = v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default();
    let o = json_object(reply)
        .ok_or_else(|| super::ToolError("Atlas answered no text: try again".into()))?;
    let text = o["text"]
        .as_str()
        .map(|t| t.trim_end())
        .filter(|t| !t.trim().is_empty() && t.chars().count() <= MAX_TEXT * 2)
        .ok_or_else(|| super::ToolError("Atlas answered no text: try again".into()))?;
    let summary: String = o["summary"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .trim_end_matches('.')
        .chars()
        .take(MAX_SUMMARY)
        .collect();
    Ok(json!({
        "text": text,
        "summary": summary,
        "model": MODEL,
        "tokens": {"in": v["usage"]["prompt_tokens"], "out": v["usage"]["completion_tokens"]},
        "cost_usd": v["usage"]["cost"],
    }))
}

/// The JSON object in a model's reply, which may wrap it in prose or a code fence.
fn json_object(reply: &str) -> Option<Value> {
    let (a, b) = (reply.find('{')?, reply.rfind('}')?);
    serde_json::from_str(reply.get(a..=b)?).ok()
}
