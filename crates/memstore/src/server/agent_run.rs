//! `POST /agent/run`: a question answered by a model that calls this memory's MCP tools, as an agent would,
//! and the trace of what it called. For the console's Ask, which runs one question on several tool sets (arms)
//! to compare them: the memstore tools, raw episode search, none.
//!
//! The caller names the tools; the model is offered only those of [`READS`] among them, and a call of any other
//! (one it was not offered, a write) is answered as refused, never run. Every tool runs as the caller, read-only
//! (`Writes::No`: `get_advice` opens no session), through the same `tools/call` an agent's MCP client reaches, so
//! its ACLs, metering and limits are those of `/mcp`. The model is the server's own (`AMPUP_MEMORY_EXTRACT`, an
//! OpenAI-compatible backend), one of [`MODELS`]; a run stops at its tool-call cap or its time budget
//! (`AMPUP_MEMORY_AGENT_BUDGET_SECS`, default 45: under the console's 60 s proxy) with what it has.
//!
//! Asked with `at` (an RFC 3339 time), every tool reads the memory as it stood then: the caller's own scope pinned
//! to the commits its ledger had recorded by that time (`crate::workspace::read_session`), as a request's
//! `x-memstore-at` pins it.
//!
//! Asked with `stream: true`, the run is told as it goes, one JSON object a line ([`Event`]s): each tool call as it
//! starts and when it ends, the answer's text as the model writes it, then the reply a run answers otherwise.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};

use bytes::Bytes;
use hyper::body::{Body, Frame};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use super::session_reads::audit_others;
use super::{Reads, State, Writes, audit, mcp};
use crate::Principal;
use crate::extract::Extractor;
use crate::people::directory::SignIn;

/// The tools a run may offer: those that only read.
const READS: [&str; 6] = [
    "search_memory",
    "get_episode",
    "query_memory",
    "get_advice",
    "list_facts",
    "list_advice",
];

/// The models a run may ask for, by name, and the OpenRouter model each is.
pub(super) const MODELS: [(&str, &str); 8] = [
    ("haiku", "anthropic/claude-haiku-5.5"),
    ("sonnet", "anthropic/claude-sonnet-5.5"),
    ("opus", "anthropic/claude-opus-5.5"),
    ("fable", "anthropic/claude-fable-5.2"),
    ("gpt-sol", "openai/gpt-6.2-sol"),
    ("gpt-terra", "openai/gpt-6.1-terra"),
    ("deepseek", "deepseek/deepseek-v4-pro-0813"),
    ("qwen", "qwen/qwen4-max"),
];

/// The most tool calls one run makes, whatever it asks.
const MAX_CALLS: usize = 12;
/// The longest question, and the most earlier turns (and their characters) a run is given.
const QUESTION_CHARS: usize = 4_000;
const HISTORY_TURNS: usize = 10;
const HISTORY_CHARS: usize = 20_000;
/// What the model is shown of one tool's answer, as compact JSON where it is JSON (the trace keeps
/// [`TRACE_CHARS`]): room for a page of search results and a long episode.
const RESULT_CHARS: usize = 20_000;
const TRACE_CHARS: usize = 4_000;

static BUDGET: LazyLock<Duration> = LazyLock::new(|| {
    Duration::from_secs(
        std::env::var("AMPUP_MEMORY_AGENT_BUDGET_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(45),
    )
});

const SYSTEM: &str = "You answer questions about an organization from its memory, using only the tools you are \
given. Look things up before answering; read a cited episode when a fact alone doesn't settle it. Answer briefly \
and plainly, and cite what you rely on by the ids the tools gave ([e3], an episode id, a fact id). If the tools \
don't hold the answer, say so rather than guess. With no tools, answer from what you know and say that you had \
no memory to look in.\n\n\
When asked how a company, customer or deal is doing (what's up with it, where it stands, what's new), build the \
picture from more than one read: search the name for its account or company and the people, issues and topics \
around it, and search \
again for what happened lately (search_memory with start_date about six weeks back) to find recent meetings, \
tickets, threads and documents. Read the one or two recent episodes that matter most. Then answer with where it \
stands now (customer or prospect, live or not, who owns it), what happened recently with dates, what is open or \
overdue, and the risks. A sales-qualification gap (no economic buyer, say) matters only while the deal is still \
being won: leave it out for a customer that is already live. A summary is about what is going on now: leave out \
what happened more than about six months ago (an old commitment, request or meeting) unless it still holds (a \
status, an owner, a contract) or the user asks about the past. Say when something is past its date.";

/// A run's request, as `/agent/run` takes it.
pub(super) struct Ask {
    question: String,
    tools: Vec<String>,
    model: &'static str,
    max_calls: usize,
    /// Earlier turns of the same chat: (question, answer).
    history: Vec<(String, String)>,
    /// Told as it goes (`stream: true`), not answered once at the end.
    pub stream: bool,
    /// The time its tools read the memory at (RFC 3339), if not now.
    pub at: Option<String>,
}

/// What a streamed run tells as it goes, a JSON object a line, each named by its `event`:
/// - `tool` `{tool, args}`: a tool call starts;
/// - `step` `{step}`: it ended, as the reply's `steps` has it;
/// - `text` `{text}`: more of the model's text, as it writes it;
/// - `reset`: the text so far wasn't the answer (the model went on to call tools): start it again;
/// - `ping`: nothing new yet (a long tool call), sent so the gateways in front don't give up on a quiet reply;
/// - `done` `{..the reply}`: the run's reply, as a run answers it unstreamed; or `error` `{error, status}`.
pub(super) type Events = UnboundedSender<Value>;

impl Ask {
    /// Reads a request body: `{question, tools: [name], model?: a name in [`MODELS`], max_tool_calls?, history?:
    /// [{question, answer}], at?: an RFC 3339 time}`. An error is the caller's to fix (a 400).
    pub fn parse(v: &Value) -> Result<Ask, String> {
        let question = v["question"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string();
        if question.is_empty() {
            return Err("question is required".into());
        }
        // Every turn sends the whole conversation again: what a run is given is capped, so it costs what a
        // question does, not what a request body can hold.
        if question.chars().count() > QUESTION_CHARS {
            return Err(format!("question is {QUESTION_CHARS} characters at most"));
        }
        let tools = match &v["tools"] {
            Value::Null => vec![],
            Value::Array(a) => a
                .iter()
                .map(|t| t.as_str().map(String::from).ok_or("tools are names"))
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err("tools is a list of tool names".into()),
        };
        if let Some(t) = tools.iter().find(|t| !READS.contains(&t.as_str())) {
            return Err(format!(
                "{t} isn't a tool a run may use: {}",
                READS.join(", ")
            ));
        }
        let name = v["model"].as_str().unwrap_or("haiku");
        let model = MODELS
            .iter()
            .find(|(n, id)| *n == name || *id == name)
            .map(|(_, id)| *id)
            .ok_or_else(|| {
                let names: Vec<&str> = MODELS.iter().map(|(n, _)| *n).collect();
                format!("model is one of {}, not {name}", names.join(", "))
            })?;
        let max_calls = match &v["max_tool_calls"] {
            Value::Null => 8,
            n => n
                .as_u64()
                .map(|n| (n as usize).min(MAX_CALLS))
                .ok_or("max_tool_calls is a whole number")?,
        };
        let history: Vec<(String, String)> = v["history"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| Some((t["question"].as_str()?.into(), t["answer"].as_str()?.into())))
            .collect();
        if history.len() > HISTORY_TURNS
            || history
                .iter()
                .map(|(q, a)| q.chars().count() + a.chars().count())
                .sum::<usize>()
                > HISTORY_CHARS
        {
            return Err(format!(
                "history is {HISTORY_TURNS} turns and {HISTORY_CHARS} characters at most"
            ));
        }
        let at = match &v["at"] {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) => {
                chrono::DateTime::parse_from_rfc3339(s.trim()).map_err(|_| {
                    format!("at is an RFC 3339 time, such as 2026-11-03T14:00:00Z, not {s:?}")
                })?;
                Some(s.trim().to_string())
            }
            _ => return Err("at is an RFC 3339 time, such as 2026-11-03T14:00:00Z".into()),
        };
        Ok(Ask {
            at,
            stream: v["stream"].as_bool().unwrap_or(false),
            question,
            tools,
            model,
            max_calls,
            history,
        })
    }
}

/// Runs `ask` as `who` and answers `{answer, stopped, model, steps, tokens, cost, ms}`, telling `events` (a
/// streamed run's) of each tool call and the answer's text as they come.
pub(super) async fn run(
    state: &Arc<State>,
    reads: &Reads,
    who: &Principal,
    via: &SignIn,
    ask: Ask,
    events: Option<&Events>,
) -> Result<Value> {
    // A listener gone (the caller hung up) is no reason to stop here: the handler stops the run.
    let tell = |v: Value| {
        if let Some(e) = events {
            let _ = e.send(v);
        }
    };
    let started = Instant::now();
    let Some(cx) = Extractor::from_env()? else {
        return Err(super::ToolError("no model is configured on this server".into()).into());
    };
    let cx = cx.with_model(ask.model);
    let call = |reads: &Reads, n: u64, method: &str, params: Value| {
        let body =
            json!({"jsonrpc": "2.0", "id": n, "method": method, "params": params}).to_string();
        let reads = reads.clone();
        async move {
            mcp(
                state,
                &reads,
                who,
                (Writes::No, via),
                (None, true, false),
                (false, "memstore-agent", false),
                body.as_bytes(),
            )
            .await
            .unwrap_or(Value::Null)
        }
    };
    // The tools offered: those asked for that this caller is offered too, with the schemas `/mcp` lists.
    let listed = call(reads, 0, "tools/list", json!({})).await;
    let offered: Vec<Value> = listed["result"]["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| ask.tools.iter().any(|n| t["name"] == n.as_str()))
        .map(|t| {
            json!({"type": "function", "function": {
                "name": t["name"], "description": t["description"], "parameters": t["inputSchema"]}})
        })
        .collect();
    let offers = |name: &str| offered.iter().any(|t| t["function"]["name"] == name);

    let mut messages = vec![json!({"role": "system", "content": SYSTEM})];
    for (q, a) in &ask.history {
        messages.push(json!({"role": "user", "content": q}));
        messages.push(json!({"role": "assistant", "content": a}));
    }
    messages.push(json!({"role": "user", "content": ask.question}));

    let (mut steps, mut calls) = (Vec::<Value>::new(), 0usize);
    let (mut tokens_in, mut tokens_out, mut cost) = (0u64, 0u64, None::<f64>);
    let mut answer = String::new();
    let mut stopped = "answered";
    // Each turn either calls tools or answers; one past the cap is told to answer with what it has.
    for turn in 0..=ask.max_calls + 1 {
        let Some(left) = BUDGET.checked_sub(started.elapsed()) else {
            stopped = "time budget";
            break;
        };
        let mut body =
            json!({"messages": messages, "max_tokens": 2000, "usage": {"include": true}});
        if !offered.is_empty() {
            body["tools"] = json!(offered);
            if calls >= ask.max_calls || turn > ask.max_calls {
                body["tool_choice"] = json!("none");
            }
        }
        let asked = async {
            match events {
                Some(_) => {
                    cx.chat_stream(body, |t| tell(json!({"event": "text", "text": t})))
                        .await
                }
                None => cx.chat(body).await,
            }
        };
        // Its template: the system message (the rest of the messages are the conversation).
        let asked = memstore_core::genai_trace::with_prompt(
            memstore_core::genai_trace::Prompt::of("agent.turn", &[SYSTEM]),
            asked,
        );
        let v = match tokio::time::timeout(left, asked).await {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                eprintln!("agent run: the model failed: {e:#}");
                stopped = "model error";
                break;
            }
            Err(_) => {
                stopped = "time budget";
                break;
            }
        };
        tokens_in += v["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
        tokens_out += v["usage"]["completion_tokens"].as_u64().unwrap_or(0);
        if let Some(c) = turn_cost(&v["usage"]) {
            cost = Some(cost.unwrap_or(0.0) + c);
        }
        let msg = &v["choices"][0]["message"];
        let wanted = msg["tool_calls"].as_array().cloned().unwrap_or_default();
        if wanted.is_empty() {
            answer = msg["content"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string();
            break;
        }
        // What it wrote before calling tools wasn't the answer.
        if msg["content"].as_str().is_some_and(|t| !t.is_empty()) {
            tell(json!({"event": "reset"}));
        }
        messages
            .push(json!({"role": "assistant", "content": msg["content"], "tool_calls": wanted}));
        for c in &wanted {
            let name = c["function"]["name"].as_str().unwrap_or_default();
            let mut args: Value = c["function"]["arguments"]
                .as_str()
                .and_then(|a| serde_json::from_str(a).ok())
                .unwrap_or_else(|| json!({}));
            // A brief is read as it is: refreshing one runs the summariser and writes it.
            if let Some(a) = args.as_object_mut() {
                a.remove("refresh");
                // A search's first page judged, as the first-prompt hook asks it: a fact the answer needs moves up
                // though it shares no words with the question (`crate::recall_judge`).
                if name == "search_memory" {
                    a.insert("judge".into(), json!(true));
                }
            }
            let t0 = Instant::now();
            tell(json!({"event": "tool", "tool": name, "args": args}));
            let (text, error, ran) = if !offers(name) {
                (format!("{name} isn't available in this run"), true, false)
            } else if calls >= ask.max_calls {
                (
                    "The tool-call budget is spent: answer with what you have.".to_string(),
                    true,
                    false,
                )
            } else if started.elapsed() >= *BUDGET {
                (
                    "The time budget is spent: answer with what you have.".to_string(),
                    true,
                    false,
                )
            } else {
                calls += 1;
                let left = BUDGET.saturating_sub(started.elapsed());
                let reads = &reads.apart();
                let r = tokio::time::timeout(
                    left,
                    call(
                        reads,
                        calls as u64,
                        "tools/call",
                        json!({"name": name, "arguments": args}),
                    ),
                )
                .await
                .unwrap_or_else(
                    |_| json!({"error": {"message": "The time budget ran out during this call."}}),
                );
                // Before the caller or the model is given any of it: they may hang up.
                audit_others(state, who, via, audit::mcp_path(name), reads).await;
                let text = r["result"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let error =
                    r["result"]["isError"].as_bool().unwrap_or(false) || !r["error"].is_null();
                let text = match r["error"]["message"].as_str() {
                    Some(m) if text.is_empty() => m.to_string(),
                    _ => text,
                };
                (text, error, true)
            };
            let step = json!({
                "tool": name, "args": args, "ran": ran, "error": error,
                "ms": t0.elapsed().as_millis() as u64, "chars": text.chars().count(),
                "text": cut(&text, TRACE_CHARS),
            });
            tell(json!({"event": "step", "step": step}));
            steps.push(step);
            // Read as compact JSON where it is JSON: indentation would spend the model's share on whitespace.
            let shown = serde_json::from_str::<Value>(&text)
                .map(|v| v.to_string())
                .unwrap_or_else(|_| text.clone());
            messages.push(json!({"role": "tool", "tool_call_id": c["id"], "content": cut(&shown, RESULT_CHARS)}));
        }
        if turn == ask.max_calls + 1 {
            stopped = "tool budget";
        }
    }
    Ok(json!({
        "answer": answer,
        "stopped": stopped,
        "model": ask.model,
        "at": ask.at,
        "tools": offered.iter().map(|t| t["function"]["name"].clone()).collect::<Vec<_>>(),
        "steps": steps,
        "tokens": {"in": tokens_in, "out": tokens_out},
        "cost": cost,
        "ms": started.elapsed().as_millis() as u64,
        // What the model was given, for a playground's "Raw context": the conversation as it last saw it (system
        // prompt, earlier turns, the question, its tool calls and what each returned, cut as it got them) and the
        // tools it was offered with their schemas.
        "context": {"messages": messages, "tools": offered},
    }))
}

/// What one model turn cost, from OpenRouter's `usage`: its own charge (`cost`) and, with the provider's key on the
/// account (BYOK, `is_byok`), what the provider charged (`cost_details.upstream_inference_cost`). A BYOK turn's
/// `cost` is only OpenRouter's fee, often 0, so alone it reads as free. None when the backend says neither.
fn turn_cost(usage: &Value) -> Option<f64> {
    let own = usage["cost"].as_f64();
    let upstream = match usage["is_byok"].as_bool() {
        Some(true) => usage["cost_details"]["upstream_inference_cost"].as_f64(),
        _ => None,
    };
    match (own, upstream) {
        (None, None) => None,
        (own, upstream) => Some(own.unwrap_or(0.0) + upstream.unwrap_or(0.0)),
    }
}

/// The first `n` characters of `s`, marked when cut.
fn cut(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}… [cut at {n} characters]", &s[..i]),
        None => s.to_string(),
    }
}

/// How often a streamed run says it is still going while nothing else is said.
const PING: Duration = Duration::from_secs(10);

/// A streamed run's events, on the reply that carries them (an extension of it): the public port's service sends
/// them as the reply's body ([`Lines`]) in place of the empty one the handler answered.
#[derive(Clone)]
pub(super) struct Streamed(Arc<Mutex<Option<UnboundedReceiver<Value>>>>);

impl Streamed {
    /// Events sent on `rx` as they come: a run's here ([`start`]), or another cell's passed on (`cell::forward`).
    pub(super) fn new(rx: UnboundedReceiver<Value>) -> Self {
        Streamed(Arc::new(Mutex::new(Some(rx))))
    }

    /// The events, once: the first caller takes them.
    pub(super) fn take(&self) -> Option<Lines> {
        self.0.lock().unwrap().take().map(Lines)
    }
}

/// A reply's body of events, one JSON object a line, as they come.
pub(super) struct Lines(UnboundedReceiver<Value>);

impl Body for Lines {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0
            .poll_recv(cx)
            .map(|v| v.map(|v| Ok(Frame::data(Bytes::from(format!("{v}\n"))))))
    }
}

/// Starts `ask` (asked with `stream: true`) as `who`, and the events to send as it goes: its tool calls and text,
/// a ping while it is quiet, then `done` with the reply a run answers otherwise, or `error`. It runs as the request
/// it came in would have (its org, for counting its model tokens and its limits, and one state of each scope it
/// reads), and stops when the caller hangs up.
pub(super) fn start(
    state: Arc<State>,
    reads: Reads,
    who: Principal,
    via: SignIn,
    ask: Ask,
) -> Streamed {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let org = crate::log_org::current();
    tokio::spawn(crate::log_org::with(org.as_deref(), async move {
        let (out, limit) = crate::limits::watching(crate::one_state_per_request(async {
            let mut run = Box::pin(run(&state, &reads, &who, &via, ask, Some(&tx)));
            let mut tick = tokio::time::interval(PING);
            tick.tick().await;
            loop {
                tokio::select! {
                    r = &mut run => break Some(r),
                    _ = tick.tick() => if tx.send(json!({"event": "ping"})).is_err() {
                        break None;
                    },
                }
            }
        }))
        .await;
        let last = match out {
            // The caller hung up: nobody to tell.
            None => return,
            Some(Ok(mut v)) => {
                v["event"] = json!("done");
                v
            }
            Some(Err(e)) => match (limit, e.downcast_ref::<super::ToolError>()) {
                (Some(l), _) => {
                    let mut body = l.body();
                    body["event"] = json!("error");
                    body["status"] = json!(super::limit_status(&l).as_u16());
                    body
                }
                (None, Some(m)) => json!({"event": "error", "error": m.0, "status": 503}),
                (None, None) => {
                    eprintln!("agent run failed: {e:#}");
                    crate::report::failure("agent run", &e);
                    json!({"event": "error", "error": "agent run failed", "status": 500})
                }
            },
        };
        let _ = tx.send(last);
    }));
    Streamed::new(rx)
}
