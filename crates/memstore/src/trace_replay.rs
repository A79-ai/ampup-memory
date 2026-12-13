//! `POST /traces/replay`: a model call from an application's trace, asked again: its messages (system, user and
//! assistant turns, as its span carries them), model and parameters, edited or not, sent once more to a model, and
//! the new reply beside the original with its tokens, latency and cost. Studio's playground on a model call's span.
//!
//! - `{op: "open", trace_id, span_id}`: the call as its span carries it (`messages`, `model`, `params`), what it
//!   answered then (`original`: its reply, tokens, cost and latency), the models it may be asked on (`models`, and
//!   `default_model`) and the caps (`limits`).
//! - `{op: "run", trace_id, span_id, messages?, model?, params?: {temperature?, max_tokens?}}` (`op` may be left
//!   out): asks it again, as the span carries it or as edited, and answers the new reply (`reply`, `finish`,
//!   `tokens`, `cost`, `latency_ms`, the `model` that answered) beside `original`.
//!
//! Only a caller who reads the span's trace replays it: a span is read where its episode is
//! ([`memstore_core::otel_spans`]), and one they can't read answers as a span never sent does (404), before anything
//! else is looked at. The server checks who asks: a person who reads and writes this memory, signed in as themselves
//! (on `serve --local`, its one caller); never a key, the application's ingest key and the operator's among them.
//!
//! The model is the engine's own, on its configured provider and credentials, never a key the caller gives: the
//! models it may be asked on are those the engine's roles run on ([`offered`]: replay's own,
//! `AMPUP_MEMORY_REPLAY`, then extraction's, routing's, judging's, grading's, learning's, compiling's and
//! dreaming's, each as the org or team names one in its settings), and on OpenRouter the models an agent run may
//! ask for. A span's model is the default where it is one of them, else the first. The call is counted against the
//! org's month and gated by its allowance as the engine's own calls are ([`crate::limits`]), and traced as one: its
//! span is a model call under the request's (`ampup.trace.kind` = `generic`), whose root links to the replayed span
//! (`ampup.link.kind` = `replay_of`).
//!
//! Caps: at most [`MAX_MESSAGES`] messages and [`MAX_CHARS`] characters in all, at most [`MAX_TOKENS`] tokens of
//! reply (the span's own cap, else [`DEFAULT_TOKENS`], by default), a temperature from 0 to 2, and per caller (a
//! person in an org) [`PER_MINUTE`] replays a minute on this server, one at a time. Tool calls and their results in
//! the messages are sent as their text, and no tools are offered: the model answers, it runs nothing.
//!
//! Nothing is stored: not the messages, not the reply.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Map, Value, json};

use crate::extract::Extractor;
use crate::otel_spans::SpanRow;
use crate::people::directory::{Directory, Settings};
use crate::trace_feedback::bad;
use crate::{Principal, Scope, Store};

/// Most messages one replay sends.
pub const MAX_MESSAGES: usize = 100;
/// Most characters of all its messages together.
pub const MAX_CHARS: usize = 100_000;
/// Most tokens of reply one replay asks for, and what it asks where the span names no cap.
pub const MAX_TOKENS: u32 = 4096;
pub const DEFAULT_TOKENS: u32 = 1024;
/// Replays one caller may ask for in a minute on one server.
pub const PER_MINUTE: usize = 10;

/// A replay held back for now, said back to the caller as is: too many (429), or no model to ask (503).
#[derive(Debug)]
pub enum Held {
    TooMany(String),
    NoModel(String),
    /// The model was asked and didn't answer (502): why, as its API said it (no URL of the provider's).
    ModelFailed(String),
}

impl std::fmt::Display for Held {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Held::TooMany(m) | Held::NoModel(m) | Held::ModelFailed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Held {}

/// A model a replay may be asked on, and the extractor (provider, credentials) that asks it.
#[derive(Clone)]
pub struct Offered {
    pub model: String,
    /// The engine's role it is offered as (`replay`, `extract`, ...; `agent` for an agent run's models).
    pub role: &'static str,
    pub ex: Extractor,
}

/// The models a replay in `scope` may be asked on ([`Offered`]), each once, replay's own first: each role's model
/// from the environment, then the one `scope`'s team or org names for it. `agent`: the models an agent run may ask
/// for on OpenRouter, offered where replay's own model is on OpenRouter.
pub fn offered(dir: Option<&Directory>, scope: &Scope, agent: &[&str]) -> Vec<Offered> {
    type Pick = fn(&Settings) -> Option<&String>;
    /// A role's name, its extractor from the environment, and the setting an org names its model in.
    type Role = (
        &'static str,
        fn() -> Result<Option<Extractor>>,
        Option<Pick>,
    );
    let roles: [Role; 7] = [
        ("replay", Extractor::replay_from_env, None),
        (
            "extract",
            Extractor::from_env,
            Some(|s| s.extract_model.as_ref()),
        ),
        (
            "route",
            Extractor::route_from_env,
            Some(|s| s.advice_route_model.as_ref()),
        ),
        (
            "judge",
            Extractor::judge_from_env,
            Some(|s| s.judge_model.as_ref()),
        ),
        ("grade", Extractor::grade_from_env, None),
        (
            "advice",
            Extractor::advice_from_env,
            Some(|s| s.advice_model.as_ref()),
        ),
        (
            "compile",
            Extractor::compile_from_env,
            Some(|s| s.compile_model.as_ref()),
        ),
    ];
    let mut out: Vec<Offered> = Vec::new();
    let mut add = |role: &'static str, ex: Extractor| {
        if !ex.is_cli() && !out.iter().any(|o| o.model == ex.model()) {
            out.push(Offered {
                model: ex.model().to_string(),
                role,
                ex,
            });
        }
    };
    for (role, from_env, pick) in roles {
        let Ok(Some(ex)) = from_env() else {
            continue;
        };
        let ex = ex.unbatched();
        if let Some(pick) = pick {
            add(role, ex.scoped(dir, scope, pick));
        }
        if role == "replay" && ex.backend() == "openrouter" {
            add(role, ex.clone());
            for m in agent {
                add("agent", ex.with_model(m));
            }
            continue;
        }
        add(role, ex);
    }
    out
}

/// When a caller's replays in the last minute were asked, and whether one is under way.
type Asked = (Vec<Instant>, bool);

/// Each caller's [`Asked`].
static ASKED: LazyLock<Mutex<HashMap<String, Asked>>> = LazyLock::new(Default::default);

/// Holds `caller`'s turn to replay, or refuses it: one under way already, or [`PER_MINUTE`] asked in the last
/// minute. Given back when dropped.
struct Turn(String);

impl Turn {
    fn take(caller: String) -> Result<Turn> {
        let mut asked = ASKED.lock().unwrap();
        let now = Instant::now();
        asked.retain(|_, (at, busy)| {
            at.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
            *busy || !at.is_empty()
        });
        let (at, busy) = asked.entry(caller.clone()).or_default();
        if *busy {
            return Err(
                Held::TooMany("a replay of yours is under way: one at a time".into()).into(),
            );
        }
        if at.len() >= PER_MINUTE {
            return Err(Held::TooMany(format!(
                "{PER_MINUTE} replays a minute at most: try again in a minute"
            ))
            .into());
        }
        at.push(now);
        *busy = true;
        Ok(Turn(caller))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some((_, busy)) = ASKED.lock().unwrap().get_mut(&self.0) {
            *busy = false;
        }
    }
}

/// A message's role as a replay sends it: `system`, `user` or `assistant`; a tool's result is the user's turn.
fn role_of(m: &Value) -> &'static str {
    let r = m["role"]
        .as_str()
        .or(m["type"].as_str())
        .unwrap_or("user")
        .to_ascii_lowercase();
    match r.as_str() {
        "system" | "developer" => "system",
        "assistant" | "ai" | "model" | "bot" => "assistant",
        _ => "user",
    }
}

/// The text of a message's content in the dialects spans carry it: a string, OpenAI's parts (`text`), GenAI's
/// (`content`), a tool's call or result as its text.
fn text_of(content: &Value) -> String {
    match content {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|p| match p {
                Value::String(s) => s.clone(),
                p => match p["type"].as_str() {
                    Some("tool_call") => format!(
                        "[tool call {}] {}",
                        p["name"].as_str().unwrap_or_default(),
                        shown(&p["arguments"])
                    ),
                    Some("tool_call_response") => {
                        format!("[tool result] {}", shown(&p["response"]))
                    }
                    _ => p["content"]
                        .as_str()
                        .or(p["text"].as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| shown(p)),
                },
            })
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(o) => o
            .get("text")
            .or(o.get("content"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| content.to_string()),
        v => v.to_string(),
    }
}

fn shown(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v => v.to_string(),
    }
}

/// The messages a span says a call was sent (or answered), as `(role, text)`, in the dialects spans come in: a list
/// of messages (OpenAI's, GenAI's parts, OpenInference's), an object holding one (`{system?, prompt?, messages?}`), or
/// a prompt's text alone.
fn messages_of(v: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    match v {
        Value::Array(ms) => {
            for m in ms {
                let role = role_of(m);
                let mut text = match m.get("parts") {
                    Some(p) => text_of(p),
                    None => text_of(m.get("content").unwrap_or(&m["message"]["content"])),
                };
                // OpenAI's tool calls on an assistant turn, and a tool's result, said as their text.
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    let call = format!(
                        "[tool call {}] {}",
                        c["function"]["name"].as_str().unwrap_or_default(),
                        shown(&c["function"]["arguments"])
                    );
                    text = if text.is_empty() {
                        call
                    } else {
                        format!("{text}\n{call}")
                    };
                }
                let tool = matches!(m["role"].as_str(), Some("tool" | "function" | "ipython"));
                if tool && !text.is_empty() {
                    text = format!("[tool result] {text}");
                }
                if !text.trim().is_empty() {
                    out.push((role.to_string(), text));
                }
            }
        }
        Value::Object(o) if o.contains_key("messages") || o.contains_key("prompt") => {
            if let Some(s) = o.get("system").map(text_of).filter(|s| !s.is_empty()) {
                out.push(("system".into(), s));
            }
            out.extend(messages_of(o.get("messages").unwrap_or(&Value::Null)));
            if let Some(p) = o.get("prompt").map(text_of).filter(|p| !p.is_empty()) {
                out.push(("user".into(), p));
            }
        }
        Value::Null => {}
        v => {
            let t = text_of(v);
            if !t.trim().is_empty() {
                out.push(("user".into(), t));
            }
        }
    }
    out
}

/// A number a span says under the first of `keys` that holds one (an int, a double, or one as text).
fn number(attrs: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| match attrs.get(*k)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    })
}

/// A model call as its span carries it: what it was sent, on which model with which parameters, and what it answered
/// then with its tokens, cost and latency.
struct Call {
    messages: Vec<(String, String)>,
    model: Option<String>,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    original: Value,
    service: String,
    name: String,
}

/// The model call stored span `row` is, where it is one and carries messages it was sent.
fn call_of(row: &SpanRow) -> Option<Call> {
    let [input, output, system] = crate::trace_sets::io(&row.span);
    let mut messages = messages_of(input.as_ref()?);
    if !messages.iter().any(|(r, _)| r == "system")
        && let Some(s) = system
            .as_ref()
            .map(text_of)
            .filter(|s| !s.trim().is_empty())
    {
        messages.insert(0, ("system".into(), s));
    }
    if !messages.iter().any(|(r, _)| r != "system") {
        return None;
    }
    let v: Value = serde_json::from_str(&row.span).unwrap_or(Value::Null);
    let attrs =
        crate::trace_sets::attributes(v["attributes"].as_array().map_or(&[][..], Vec::as_slice));
    let invocation = attrs
        .get("llm.invocation_parameters")
        .cloned()
        .unwrap_or(Value::Null);
    let text = |k: &str| attrs.get(k).and_then(Value::as_str).map(str::to_string);
    let model = [
        "gen_ai.request.model",
        "gen_ai.response.model",
        "llm.model_name",
        "ai.model.id",
    ]
    .iter()
    .find_map(|k| text(k).filter(|m| !m.is_empty()));
    // A model call: one its span says is (in any dialect), or one naming a model that no dialect calls a tool.
    if crate::trace_scores::is_tool(row, &attrs)
        || (!crate::trace_scores::is_call(row, &attrs) && model.is_none())
    {
        return None;
    }
    let temperature = number(
        &attrs,
        &["gen_ai.request.temperature", "ai.settings.temperature"],
    )
    .or(invocation["temperature"].as_f64());
    let max_tokens = number(
        &attrs,
        &["gen_ai.request.max_tokens", "ai.settings.maxOutputTokens"],
    )
    .map(|n| n as u64)
    .or(invocation["max_tokens"].as_u64())
    .or(invocation["max_completion_tokens"].as_u64());
    let reply = output
        .as_ref()
        .map(messages_of)
        .unwrap_or_default()
        .into_iter()
        .map(|(_, t)| t)
        .collect::<Vec<_>>()
        .join("\n");
    let tokens = |keys: &[&str]| number(&attrs, keys).map(|n| n as u64);
    let original = json!({
        "model": model,
        "reply": reply,
        "finish": attrs.get("gen_ai.response.finish_reasons").map(text_of),
        "tokens": {
            "input": tokens(&["gen_ai.usage.input_tokens", "gen_ai.usage.prompt_tokens", "llm.token_count.prompt"]),
            "output": tokens(&["gen_ai.usage.output_tokens", "gen_ai.usage.completion_tokens", "llm.token_count.completion"]),
        },
        "cost": number(&attrs, &["gen_ai.usage.cost", "llm.cost.total"]),
        "latency_ms": row.duration_ns / 1_000_000,
        "failed": row.status_code == 2,
        "temperature": temperature,
        "max_tokens": max_tokens,
    });
    Some(Call {
        messages,
        model,
        temperature,
        max_tokens,
        original,
        service: row.service.clone(),
        name: row.name.clone(),
    })
}

/// The span a request names that `who` reads, as a model call: Err as for a span never sent where they read none of
/// it, before anything else is looked at.
async fn readable_call(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    req: &Value,
) -> Result<(String, String, Call)> {
    let mut target = crate::trace_feedback::target(req)?;
    if target.kind != "span" {
        return Err(bad(
            "name the model call to replay: trace_id and span_id, as the trace names them",
        ));
    }
    let vis = store.visibility(scope, crate::MAIN).await?;
    let episodes = crate::trace_sets::readable(store, scope, &vis, who, &mut target).await?;
    let rows = store
        .otel_traces_spans(scope, std::slice::from_ref(&target.trace_id))
        .await?;
    let call = rows
        .iter()
        .filter(|r| r.span_id == target.span_id && episodes.contains(&r.episode))
        .find_map(call_of)
        .ok_or_else(|| {
            bad(format!(
                "{} carries no messages it was sent: only a model call is replayed",
                target.named()
            ))
        })?;
    Ok((target.trace_id, target.span_id, call))
}

/// The messages a request gives (`[{role, content}]`), checked against the caps; None where it gives none.
fn messages_asked(req: &Value) -> Result<Option<Vec<(String, String)>>> {
    let Some(ms) = req.get("messages").filter(|m| !m.is_null()) else {
        return Ok(None);
    };
    let ms = ms
        .as_array()
        .ok_or_else(|| bad("messages is a list of {role, content}"))?;
    let mut out = Vec::with_capacity(ms.len());
    for m in ms {
        let role = match m["role"].as_str() {
            Some(r @ ("system" | "user" | "assistant")) => r,
            _ => return Err(bad("each message's role is system, user or assistant")),
        };
        let content = m["content"]
            .as_str()
            .ok_or_else(|| bad("each message's content is its text"))?;
        out.push((role.to_string(), content.to_string()));
    }
    Ok(Some(out))
}

/// `messages` within the caps, with a turn that isn't the system's.
fn capped(messages: &[(String, String)]) -> Result<()> {
    if messages.len() > MAX_MESSAGES {
        return Err(bad(format!("{MAX_MESSAGES} messages at most")));
    }
    let chars: usize = messages.iter().map(|(_, t)| t.chars().count()).sum();
    if chars > MAX_CHARS {
        return Err(bad(format!(
            "{MAX_CHARS} characters of messages at most, not {chars}"
        )));
    }
    if !messages
        .iter()
        .any(|(r, t)| r != "system" && !t.trim().is_empty())
    {
        return Err(bad("a user or assistant message is sent, at least"));
    }
    Ok(())
}

fn shown_messages(messages: &[(String, String)]) -> Value {
    Value::Array(
        messages
            .iter()
            .map(|(r, t)| json!({"role": r, "content": t}))
            .collect(),
    )
}

/// The models offered, as a reply lists them.
fn shown_models(offered: &[Offered]) -> Value {
    Value::Array(
        offered
            .iter()
            .map(|o| json!({"model": o.model, "role": o.role}))
            .collect(),
    )
}

/// The model a replay of `call` is asked on by default: its own where offered, else the first offered.
fn default_model<'a>(offered: &'a [Offered], call: &Call) -> Option<&'a Offered> {
    call.model
        .as_deref()
        .and_then(|m| offered.iter().find(|o| o.model == m))
        .or(offered.first())
}

/// An error from the model's API as a caller may read it: a fixed line, with the API's status where it answered with
/// an error ([`ApiFailed`](crate::extract::ApiFailed)). Never a word of the error's chain or the API's answer, which
/// may name the provider's URL, host, address or a key; the server's log has those.
fn said(e: &anyhow::Error) -> String {
    if let Some(a) = e.downcast_ref::<crate::extract::ApiFailed>() {
        return a.to_string();
    }
    if e.downcast_ref::<reqwest::Error>()
        .is_some_and(reqwest::Error::is_timeout)
    {
        return "the model didn't answer in time".into();
    }
    if e.downcast_ref::<crate::extract::Refused>().is_some() {
        return "the model gave no reply the engine could read".into();
    }
    "couldn't reach the model".into()
}

/// An error as the server's log says it: the API's own record of it without its URL's query, else the whole chain.
fn logged(e: &anyhow::Error) -> String {
    match e.downcast_ref::<crate::extract::ApiFailed>() {
        Some(a) => a.logged(),
        None => format!("{e:#}"),
    }
}

/// Answers one `POST /traces/replay` by `who` in `scope` (the server checked who asks), the models it may be asked
/// on being `offered` ([`offered`]).
pub async fn handle(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    req: &Value,
    offered: &[Offered],
) -> Result<Value> {
    let op = match &req["op"] {
        Value::Null => "run",
        v => v
            .as_str()
            .filter(|o| matches!(*o, "open" | "run"))
            .ok_or_else(|| bad("op is open or run"))?,
    };
    // Who reads the span first: nothing else is looked at for a caller who doesn't.
    let (trace_id, span_id, call) = readable_call(store, scope, who, req).await?;
    let limits = json!({"max_messages": MAX_MESSAGES, "max_chars": MAX_CHARS, "max_tokens": MAX_TOKENS,
                        "per_minute": PER_MINUTE});
    let default = default_model(offered, &call);
    if op == "open" {
        return Ok(json!({
            "trace_id": trace_id,
            "span_id": span_id,
            "service": call.service,
            "name": call.name,
            "model": call.model,
            "messages": shown_messages(&call.messages),
            "params": {
                "temperature": call.temperature,
                "max_tokens": call.max_tokens.map(|n| n.min(MAX_TOKENS as u64)),
            },
            "original": call.original,
            "models": shown_models(offered),
            "default_model": default.map(|o| o.model.clone()),
            "limits": limits,
        }));
    }
    let messages = messages_asked(req)?.unwrap_or_else(|| call.messages.clone());
    capped(&messages)?;
    let params = &req["params"];
    let max_tokens = match &params["max_tokens"] {
        Value::Null => call
            .max_tokens
            .map_or(DEFAULT_TOKENS, |n| n.clamp(1, MAX_TOKENS as u64) as u32),
        v => v
            .as_u64()
            .filter(|n| (1..=MAX_TOKENS as u64).contains(n))
            .ok_or_else(|| bad(format!("params.max_tokens is 1 to {MAX_TOKENS}")))?
            as u32,
    };
    let temperature = match &params["temperature"] {
        Value::Null if params.get("temperature").is_some() => None,
        Value::Null => call.temperature.filter(|t| (0.0..=2.0).contains(t)),
        v => Some(
            v.as_f64()
                .filter(|t| (0.0..=2.0).contains(t))
                .ok_or_else(|| bad("params.temperature is 0 to 2, or null for the model's own"))?,
        ),
    };
    let model = match &req["model"] {
        Value::Null => default,
        v => {
            let m = v.as_str().ok_or_else(|| bad("model is a model's name"))?;
            Some(offered.iter().find(|o| o.model == m).ok_or_else(|| {
                bad(format!(
                    "model is one this server offers ({}), not {m}",
                    offered
                        .iter()
                        .map(|o| o.model.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?)
        }
    };
    let Some(model) = model else {
        return Err(
            Held::NoModel("no model is configured on this server to replay on".into()).into(),
        );
    };
    let _turn = Turn::take(format!(
        "{}\n{}",
        scope.org_name().unwrap_or_default(),
        who.user()
    ))?;
    // Its trace is a replay's: a trace of no view of its own, linked to the call it asked again.
    memstore_core::genai_trace::kind(memstore_core::genai_trace::KIND_GENERIC);
    memstore_core::genai_trace::note("ampup.trace.replay_of", format!("{trace_id}/{span_id}"));
    memstore_core::genai_trace::links_to(
        &trace_id,
        &span_id,
        memstore_core::genai_trace::LINK_REPLAY_OF,
    );
    let asked = memstore_core::genai_trace::with_prompt(
        memstore_core::genai_trace::Prompt::of("trace.replay", &[]),
        model.ex.converse(&messages, max_tokens, temperature),
    )
    .await;
    let r = match asked {
        Ok(r) => r,
        Err(e) if e.downcast_ref::<crate::limits::LimitReached>().is_some() => return Err(e),
        Err(e) => {
            eprintln!(
                "replay of {trace_id}/{span_id} on {}: {}",
                model.model,
                logged(&e)
            );
            return Err(
                Held::ModelFailed(format!("{} didn't answer: {}", model.model, said(&e))).into(),
            );
        }
    };
    Ok(json!({
        "trace_id": trace_id,
        "span_id": span_id,
        "model": r.model,
        "asked_model": model.model,
        "messages": messages.len(),
        "params": {"temperature": temperature, "max_tokens": max_tokens},
        "temperature_dropped": r.temperature_dropped,
        "reply": r.text,
        "finish": r.finish,
        "tokens": {"input": r.input, "output": r.output},
        "cost": r.usd,
        "latency_ms": r.latency_ms,
        "original": call.original,
    }))
}
