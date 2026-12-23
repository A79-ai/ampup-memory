//! `POST /index/notes`: what `ampup-memory-client index` asks a model for, for its Memory Replay, written on this
//! server's own model account, so a person needs no model of their own to get it. `task` says which:
//!
//! - `notes` (the default, which only older clients ask for): a note for each thing the sessions went back for again;
//! - `feedback`: the lessons in the person's own corrections that other teams' agents could use, each citing the
//!   messages it comes from, kept only where the decisions model finds most teams would want it;
//! - `schema`: the fact tables that fit how the agents use each connector, with example rows from real calls, an
//!   email address in them kept to its domain;
//! - `questions`: for each of the connectors' costly calls, what the agent took from its answer, as a type and field
//!   with the question it answered and a quote that shows it;
//! - `check`: for each candidate fact a Memory Replay took from those answers (the question and the fact), whether
//!   it is one, by the same filter extraction keeps facts by ([`crate::extract::worth::facts_factual`]). No chat
//!   model is asked.
//!
//! The caller sends only the repeats (`items`: what its sessions went back for, each with its id and first sample)
//! and a model by name; the prompt is this server's, so no caller runs a prompt of its own on the server's account. At most
//! [`MAX_ITEMS`] repeats and [`MAX_BODY`] characters a call, and [`max_per_day`] calls a person a day (in this server's memory: each replica keeps its own count); metered as an
//! ask, and stopped where asking is (`crate::limits`).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use anyhow::Result;
use serde_json::{Value, json};

use crate::Principal;
use crate::extract::Extractor;

/// The models a call may ask for, by name, and the OpenRouter model each is.
const MODELS: [(&str, &str); 2] = [
    ("haiku", "anthropic/claude-haiku-5.5"),
    ("sonnet", "anthropic/claude-sonnet-5.5"),
];

/// Each repeat's fields the prompt names, and the most characters a text one keeps.
const FIELDS: [(&str, usize); 8] = [
    ("id", 0),
    ("kind", 20),
    ("repo", 200),
    ("key", 500),
    ("sessions", 0),
    ("tokens_spent_again", 0),
    ("steps_after_it", 0),
    ("first_time", 4_000),
];

/// The most characters each field of a note answered keeps.
const NOTE_FIELDS: [(&str, usize); 6] = [
    ("type", 10),
    ("title", 200),
    ("text", 1_000),
    ("would_have_helped", 400),
    ("saves_tokens_estimate", 0),
    ("confidence", 10),
];

/// Repeats one call may ask notes for, messages it may ask feedback lessons of, and connectors it may ask schemas for.
pub(super) const MAX_ITEMS: usize = 40;
const MAX_FEEDBACK: usize = 150;
const MAX_CONNECTORS: usize = 10;
const MAX_QUESTIONS: usize = 60;
const MAX_CHECKS: usize = 120;
/// Candidates a check may ask for each of a person's calls of the day: each is its own decisions request, so a check
/// of [`MAX_CHECKS`] counts as six calls, not one.
const CHECKS_PER_CALL: usize = 20;
/// The repeats' JSON, at most this many characters.
const MAX_BODY: usize = 200_000;

/// What a call asks for.
#[derive(Clone, Copy, PartialEq)]
enum Task {
    Notes,
    Feedback,
    Schema,
    Questions,
    Check,
}

/// What a call asks: the task, its items and the model.
pub(super) struct Ask {
    task: Task,
    items: Vec<Value>,
    model: &'static str,
}

/// A value's shape, for keeping only what a prompt names or an answer may hold: texts cut to a length, numbers,
/// lists held to a length, and objects with their named fields alone.
enum Shape {
    Text(usize),
    Num,
    List(usize, Box<Shape>),
    Obj(Vec<(&'static str, Shape)>),
}

impl Shape {
    fn list(max: usize, of: Shape) -> Shape {
        Shape::List(max, Box::new(of))
    }

    /// `v` as this shape: what doesn't fit it is left out.
    fn keep(&self, v: &Value) -> Option<Value> {
        match (self, v) {
            (Shape::Text(max), Value::String(t)) => {
                Some(json!(t.chars().take(*max).collect::<String>()))
            }
            (Shape::Num, Value::Number(n)) => Some(json!(n)),
            (Shape::List(max, of), Value::Array(a)) => Some(json!(
                a.iter()
                    .filter_map(|x| of.keep(x))
                    .take(*max)
                    .collect::<Vec<_>>()
            )),
            (Shape::Obj(fields), Value::Object(_)) => {
                let mut o = json!({});
                for (k, shape) in fields {
                    if let Some(x) = shape.keep(&v[*k]) {
                        o[*k] = x;
                    }
                }
                Some(o)
            }
            _ => None,
        }
    }
}

/// A feedback candidate as the prompt reads it.
fn feedback_item() -> Shape {
    use Shape::*;
    Obj(vec![
        ("id", Num),
        ("repo", Text(200)),
        ("day", Text(20)),
        ("agent_said", Text(400)),
        ("person_said", Text(1_200)),
    ])
}

/// A connector as the schema prompt reads it: its counts and a few real calls of its costliest tools.
fn connector_item() -> Shape {
    use Shape::*;
    let sample = Obj(vec![("id", Text(12)), ("call", Text(1_200))]);
    let tool = Obj(vec![
        ("tool", Text(100)),
        ("calls", Num),
        ("tokens_returned", Num),
        ("samples", Shape::list(3, sample)),
    ]);
    Obj(vec![
        ("connector", Text(100)),
        ("calls", Num),
        ("sessions", Num),
        ("tools", Shape::list(5, tool)),
    ])
}

/// A costly call as the questions prompt reads it: the call, and what the agent did after it.
fn question_item() -> Shape {
    use Shape::*;
    Obj(vec![
        ("id", Text(12)),
        ("connector", Text(100)),
        ("tool", Text(100)),
        ("tokens", Num),
        ("call", Text(900)),
        ("took", Text(900)),
        ("tools", Shape::list(30, Text(160))),
    ])
}

/// The questions answer's shape.
fn questions_answer() -> Shape {
    use Shape::*;
    let label = Obj(vec![
        ("id", Text(12)),
        ("type", Text(64)),
        ("field", Text(64)),
        ("question", Text(300)),
        ("value", Text(300)),
        ("asked_again", Text(300)),
        ("stability", Text(10)),
        ("quote", Text(300)),
        ("remedy", Text(10)),
        ("better", Text(300)),
        ("behind", Text(300)),
        ("behind_quote", Text(300)),
    ]);
    Obj(vec![("labels", Shape::list(MAX_QUESTIONS, label))])
}

/// A candidate fact the check reads: the question its call answered, and the fact.
fn check_item() -> Shape {
    use Shape::*;
    Obj(vec![
        ("id", Text(12)),
        ("question", Text(300)),
        ("fact", Text(300)),
    ])
}

/// The feedback answer's shape.
fn feedback_answer() -> Shape {
    use Shape::*;
    let source = Obj(vec![("id", Num), ("quote", Text(300))]);
    let lesson = Obj(vec![
        ("title", Text(200)),
        ("when", Text(400)),
        ("do", Text(600)),
        ("why", Text(600)),
        ("general", Text(10)),
        ("sources", Shape::list(10, source)),
    ]);
    Obj(vec![("advice", Shape::list(12, lesson))])
}

/// The schema answer's shape.
fn schema_answer() -> Shape {
    use Shape::*;
    let predicate = Obj(vec![
        ("name", Text(64)),
        ("type", Text(10)),
        ("card", Text(10)),
        ("description", Text(300)),
    ]);
    let table = Obj(vec![
        ("name", Text(64)),
        ("entity", Text(300)),
        ("answers", Shape::list(10, Text(100))),
        ("predicates", Shape::list(20, predicate)),
    ]);
    let value = Obj(vec![("predicate", Text(64)), ("value", Text(400))]);
    let row = Obj(vec![
        ("table", Text(64)),
        ("entity", Text(200)),
        ("from", Text(12)),
        ("values", Shape::list(12, value)),
    ]);
    let connector = Obj(vec![
        ("connector", Text(100)),
        ("skip", Text(400)),
        ("tables", Shape::list(6, table)),
        ("rows", Shape::list(8, row)),
    ]);
    Obj(vec![("connectors", Shape::list(10, connector))])
}

impl Ask {
    pub(super) fn parse(v: &Value) -> Result<Ask, String> {
        let task = match v["task"].as_str().unwrap_or("notes") {
            "notes" => Task::Notes,
            "feedback" => Task::Feedback,
            "schema" => Task::Schema,
            "questions" => Task::Questions,
            "check" => Task::Check,
            t => {
                return Err(format!(
                    "task is notes, feedback, schema, questions or check, not {t}"
                ));
            }
        };
        let items = v["items"]
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or("items is a list of what to write about")?;
        let most = match task {
            Task::Notes => MAX_ITEMS,
            Task::Feedback => MAX_FEEDBACK,
            Task::Schema => MAX_CONNECTORS,
            Task::Questions => MAX_QUESTIONS,
            Task::Check => MAX_CHECKS,
        };
        if items.len() > most {
            return Err(format!("at most {most} items a call"));
        }
        if v["items"].to_string().len() > MAX_BODY {
            return Err(format!("items are at most {MAX_BODY} characters"));
        }
        let name = v["model"].as_str().unwrap_or("sonnet");
        let model = MODELS
            .iter()
            .find(|(n, id)| *n == name || *id == name)
            .map(|(_, id)| *id)
            .ok_or_else(|| format!("model is haiku or sonnet, not {name}"))?;
        if task != Task::Notes {
            let shape = match task {
                Task::Feedback => feedback_item(),
                Task::Questions => question_item(),
                Task::Check => check_item(),
                _ => connector_item(),
            };
            // Only what the prompt names, cut to size, and each item numbered here: nothing else reaches the model.
            let items = items
                .iter()
                .enumerate()
                .filter_map(|(n, i)| {
                    let mut o = shape.keep(i)?;
                    if task == Task::Feedback {
                        o["id"] = json!(n);
                    }
                    Some(o)
                })
                .collect();
            return Ok(Ask { task, items, model });
        }
        // Only the fields the prompt names, as numbers or short texts: nothing else a caller adds reaches the model.
        let items = items
            .iter()
            .enumerate()
            .map(|(n, i)| {
                let mut o = json!({"id": n});
                for (k, max) in FIELDS.iter().skip(1) {
                    match &i[*k] {
                        Value::String(t) if *max > 0 => {
                            o[*k] = json!(t.chars().take(*max).collect::<String>())
                        }
                        Value::Number(x) if *max == 0 => o[*k] = json!(x),
                        _ => {}
                    }
                }
                o
            })
            .collect();
        Ok(Ask { task, items, model })
    }
}

/// Calls a person may make a day: `AMPUP_MEMORY_INDEX_NOTES_PER_DAY`, default 500.
fn max_per_day() -> usize {
    std::env::var("AMPUP_MEMORY_INDEX_NOTES_PER_DAY")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(500)
}

/// Each person's calls in the last day (by person, in any scope → their times), in this server's memory.
static CALLS: LazyLock<Mutex<HashMap<String, Vec<std::time::Instant>>>> =
    LazyLock::new(Default::default);

impl Ask {
    /// The calls of the day it counts as: one, or for a check one per [`CHECKS_PER_CALL`] candidates.
    pub(super) fn calls(&self) -> usize {
        match self.task {
            Task::Check => self.items.len().div_ceil(CHECKS_PER_CALL).max(1),
            _ => 1,
        }
    }
}

/// Takes `n` of `who`'s calls of the day (in any scope), or says why there aren't that many left.
pub(super) fn take(who: &Principal, n: usize) -> Result<(), String> {
    let day = std::time::Duration::from_secs(86_400);
    let mut calls = CALLS.lock().unwrap();
    let mine = calls.entry(who.user().to_string()).or_default();
    mine.retain(|t| t.elapsed() < day);
    let max = max_per_day();
    if mine.len() + n > max {
        return Err(format!(
            "{} has asked this server's model for index's Memory Replay {max} times today, the most a day: run \
             index again tomorrow, or have your own Claude Code write it (--notes-with claude)",
            who.user()
        ));
    }
    let now = std::time::Instant::now();
    mine.extend(std::iter::repeat_n(now, n));
    Ok(())
}

/// `prompt` answered by the model as a JSON object holding the list `key`: the reply and that object. A reply that
/// holds none (cut off, or prose around broken JSON) is asked once more before giving up; its length and why it ended
/// are logged, so a failure says why. Its calls are made from the prompt `name`, whose template is `blank`: the
/// prompt asked of no items (its instructions alone), with the schema.
async fn answer(
    cx: &Extractor,
    (name, blank): (&'static str, String),
    prompt: String,
    schema: Value,
    key: &str,
) -> Result<(Value, Value)> {
    let schema = schema.to_string();
    let (template, prompt) = memstore_core::prompt!(
        name,
        [&blank, &schema],
        "{prompt}\n\nAnswer with one JSON object and nothing else, of this JSON schema: {schema}"
    );
    let body = json!({"messages": [{"role": "user", "content": prompt}], "max_tokens": 8000,
                      "usage": {"include": true}});
    let mut tries = 0;
    loop {
        tries += 1;
        let v = memstore_core::genai_trace::with_prompt(template.clone(), cx.chat(body.clone()))
            .await?;
        let reply = v["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default();
        if let Some(o) = json_object(reply).filter(|o| o[key].is_array()) {
            return Ok((v, o));
        }
        // Its shape only: the reply is written from people's sessions, so its text stays out of the log.
        eprintln!(
            "index {key}: try {tries}: no {key} in the model's reply ({} chars, finish {}, {})",
            reply.chars().count(),
            v["choices"][0]["finish_reason"],
            if reply.contains('{') {
                "has a brace"
            } else {
                "no JSON"
            }
        );
        if tries == 2 {
            anyhow::bail!("the model answered no {key}");
        }
    }
}

/// What a call used, for its answer.
fn used(v: &Value, model: &str) -> Value {
    json!({"model": model, "tokens": {"in": v["usage"]["prompt_tokens"], "out": v["usage"]["completion_tokens"]},
           "cost_usd": v["usage"]["cost"]})
}

/// Every text in `v` with its email addresses kept to their domain ([`crate::hook::index::mask_emails`]).
fn mask_strings(v: &mut Value) {
    match v {
        Value::String(t) => *t = crate::hook::index::mask_emails(t),
        Value::Array(a) => a.iter_mut().for_each(mask_strings),
        Value::Object(o) => o.values_mut().for_each(mask_strings),
        _ => {}
    }
}

/// Answers the call: notes (`{notes, model, tokens: {in, out}, cost_usd}`), or a feedback or schema answer
/// (`{answer, model, tokens, cost_usd}`).
pub(super) async fn run(ask: Ask) -> Result<Value> {
    if ask.task == Task::Check {
        let facts: Vec<(String, String)> = ask
            .items
            .iter()
            .map(|i| {
                (
                    i["question"].as_str().unwrap_or_default().to_string(),
                    i["fact"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        let Some(said) = crate::extract::worth::facts_factual(&facts).await else {
            return Err(super::ToolError(
                "no decisions model is configured on this server to check facts".into(),
            )
            .into());
        };
        let checks: Vec<Value> = ask
            .items
            .iter()
            .zip(said)
            .map(|(i, (keep, choice))| json!({"id": i["id"], "keep": keep, "judged": choice}))
            .collect();
        return Ok(json!({"answer": {"checks": checks}, "model": "decisions",
                         "tokens": {"in": 0, "out": 0}, "cost_usd": null}));
    }
    let Some(cx) = Extractor::from_env()? else {
        return Err(super::ToolError("no model is configured on this server".into()).into());
    };
    let cx = cx.with_model(ask.model);
    match ask.task {
        Task::Notes | Task::Check => {}
        Task::Feedback => {
            let (v, o) = answer(
                &cx,
                (
                    "index_notes.feedback",
                    crate::hook::index::feedback_prompt(&[])?,
                ),
                crate::hook::index::feedback_prompt(&ask.items)?,
                crate::hook::index::feedback_schema(),
                "advice",
            )
            .await?;
            let mut a = feedback_answer().keep(&o).unwrap_or_default();
            // Kept only where the decisions model finds most teams would want their agents to follow it.
            let lessons: Vec<Value> = a["advice"].as_array().cloned().unwrap_or_default();
            let said: Vec<(String, String)> = lessons
                .iter()
                .map(|l| {
                    (
                        l["title"].as_str().unwrap_or_default().to_string(),
                        format!(
                            "{} {}",
                            l["when"].as_str().unwrap_or_default(),
                            l["do"].as_str().unwrap_or_default()
                        ),
                    )
                })
                .collect();
            let general = crate::extract::worth::advice_general(&said).await;
            a["advice"] = json!(
                lessons
                    .into_iter()
                    .zip(general)
                    .filter_map(|(l, keep)| keep.then_some(l))
                    .collect::<Vec<_>>()
            );
            let mut out = used(&v, ask.model);
            out["answer"] = a;
            return Ok(out);
        }
        Task::Questions => {
            let (v, o) = answer(
                &cx,
                (
                    "index_notes.questions",
                    crate::hook::index::questions_prompt(&[])?,
                ),
                crate::hook::index::questions_prompt(&ask.items)?,
                crate::hook::index::questions_schema(),
                "labels",
            )
            .await?;
            let mut a = questions_answer().keep(&o).unwrap_or_default();
            // A client older than the stabilities reads `holds`.
            for l in a["labels"].as_array_mut().into_iter().flatten() {
                l["holds"] = json!(if l["stability"] == "stated" {
                    "days"
                } else {
                    "no"
                });
            }
            mask_strings(&mut a);
            let mut out = used(&v, ask.model);
            out["answer"] = a;
            return Ok(out);
        }
        Task::Schema => {
            let (v, o) = answer(
                &cx,
                (
                    "index_notes.schema",
                    crate::hook::index::schema_prompt(&[])?,
                ),
                crate::hook::index::schema_prompt(&ask.items)?,
                crate::hook::index::schema_schema(),
                "connectors",
            )
            .await?;
            let a = schema_answer().keep(&o).unwrap_or_default();
            // Example rows keep an email's domain, never whose it is.
            let mut a = a;
            mask_strings(&mut a);
            let mut out = used(&v, ask.model);
            out["answer"] = a;
            return Ok(out);
        }
    }
    let (v, o) = answer(
        &cx,
        ("index_notes.notes", notes_prompt(&[])?),
        notes_prompt(&ask.items)?,
        notes_schema(),
        "notes",
    )
    .await?;
    let notes = o["notes"].as_array().cloned().unwrap_or_default();
    // Only notes for repeats asked, each with only a note's fields, cut to size: the answer is notes, nothing else.
    let notes: Vec<Value> = notes
        .iter()
        .filter_map(|n| {
            let id = n["id"]
                .as_u64()
                .filter(|i| (*i as usize) < ask.items.len())?;
            let mut o = json!({"id": id});
            for (k, max) in NOTE_FIELDS {
                match &n[k] {
                    Value::String(t) if max > 0 => {
                        o[k] = json!(t.chars().take(max).collect::<String>())
                    }
                    Value::Number(x) if max == 0 => o[k] = json!(x),
                    _ => {}
                }
            }
            Some(o)
        })
        .collect();
    // Only the notes worth showing: one about the assistant's own tools, or that restates what a tool printed,
    // spares nobody anything ([`crate::extract::worth`]).
    let said: Vec<(String, String)> = notes
        .iter()
        .map(|n| {
            (
                n["title"].as_str().unwrap_or_default().to_string(),
                n["text"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let worth = crate::extract::worth::notes_worth(&said).await;
    let notes: Vec<Value> = notes
        .into_iter()
        .zip(worth)
        .filter_map(|(n, keep)| keep.then_some(n))
        .collect();
    Ok(json!({
        "notes": notes,
        "model": ask.model,
        "tokens": {"in": v["usage"]["prompt_tokens"], "out": v["usage"]["completion_tokens"]},
        "cost_usd": v["usage"]["cost"],
    }))
}

/// The notes' shape: one a repeat, by its id.
fn notes_schema() -> Value {
    json!({
        "type": "object",
        "required": ["notes"],
        "properties": {"notes": {"type": "array", "items": {
            "type": "object",
            "required": ["id", "type", "title", "text", "would_have_helped", "saves_tokens_estimate", "confidence"],
            "properties": {
                "id": {"type": "integer"},
                "type": {"type": "string", "enum": ["advice", "skill", "note", "fact"]},
                "title": {"type": "string"},
                "text": {"type": "string"},
                "would_have_helped": {"type": "string"},
                "saves_tokens_estimate": {"type": "integer"},
                "confidence": {"type": "string", "enum": ["high", "medium", "low"]}
            }
        }}}
    })
}

/// What the model is asked, to write the notes from `asked` (the repeats, each with its id and first sample).
fn notes_prompt(asked: &[Value]) -> Result<String> {
    Ok(format!(
        "These are things a person's coding agent sessions went back for again: a later session of the same \
         repository re-read the same file, re-ran the same command, hit the same error, re-did the same lookup or \
         search, or asked a sub-agent the same thing, after an earlier session already had the answer. Each comes with \
         what the first session saw (its tool call and the start of what it returned; for an error, the steps after it).\n\n\
         For each, write the short note a memory should have kept from the first session so the later ones needn't \
         have paid again: the answer itself where the sample shows it (what the file is for and where to look in it, \
         what the command checks and what its passing output says, the error's cause and the fix that worked, what \
         the lookup said), not advice to remember. `type`: advice (how to do a kind of task, or avoid a trap), skill \
         (a procedure of several steps), fact (one thing true of the code or a tool), note (anything else). `title`: \
         one line. `text`: at most 3 sentences, concrete, naming the file, command or error. `would_have_helped`: one \
         sentence on what the later sessions did that the note would have spared them. `saves_tokens_estimate`: \
         tokens it would have saved them, at most tokens_spent_again plus steps_after_it (for an error, what the later sessions spent getting past it). `confidence`: how sure the sample makes you. \
         Write nothing you can't see in the sample; never repeat a secret. Answer with one note per id.\n\n{}",
        serde_json::to_string_pretty(asked)?
    ))
}

/// The JSON object in a model's reply, which may wrap it in prose or a code fence: the first `{` from which one whole
/// object parses, whatever follows it.
fn json_object(reply: &str) -> Option<Value> {
    reply.match_indices('{').find_map(|(a, _)| {
        serde_json::Deserializer::from_str(&reply[a..])
            .into_iter::<Value>()
            .next()?
            .ok()
            .filter(Value::is_object)
    })
}
