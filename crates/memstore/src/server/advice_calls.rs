//! One log line per advice call, whoever made it and however it came in: an agent's own `start_session` and
//! `get_advice` over MCP, and a hook's `/sessions` and `/advice`. Each says the org, the user, the app the call came
//! from (its `User-Agent`'s product, `openai-mcp` for ChatGPT, say), the session, the moment, what the call came to
//! and how long it took, so the log answers "who asks for advice, from which app, and what do they get" without
//! joining anything:
//!
//! `advice call: org=acme user=a@x.com app=openai-mcp via=mcp:get_advice session=… moment=agent outcome=served 4210 ms`

use std::time::Duration;

use hyper::HeaderMap;
use serde_json::Value;

/// The app a request came from: its `User-Agent`'s first product name (`claude-code/2.1` is `claude-code`),
/// lowercased, at most 40 characters of `[a-z0-9._-]`; `-` when it sent none.
pub(super) fn app_of(headers: &HeaderMap) -> String {
    let ua = headers
        .get(hyper::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let product: String = ua
        .split(['/', ' ', '(', ';'])
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(40)
        .collect::<String>()
        .to_ascii_lowercase();
    if product.is_empty() {
        "-".into()
    } else {
        product
    }
}

/// The arguments of `get_advice` only memstore's own hooks may send: an agent's call is offered read-only, and
/// these are the ones that keep or record what it carries (`max_chars` marks a hook's ask, whose question is kept;
/// `turn` asks whether the question starts a new task, [`crate::task_turns`]; `name`, what its harness named the
/// conversation).
pub(super) const HOOK_ONLY: [&str; 8] = [
    "max_chars",
    "event",
    "decide",
    "remembered",
    "keep",
    crate::task_turns::TURN,
    "name",
    "usage",
];

/// The arguments of `end_session` only memstore's own hooks may send: when the session happened (a backfill of past
/// sessions), what its model calls used, and what its harness named the conversation. An agent's own end is dated
/// when it ends and says nothing of its cost or name.
pub(super) const END_HOOK_ONLY: [&str; 3] = ["occurred_at", "usage", "name"];

/// Of [`END_HOOK_ONLY`], what a program may also say when it ends its session over REST (`/sessions/end`): what its
/// model calls used. No MCP host posts there, and a tool that posts there for a model (Dify's) doesn't declare it, so
/// it is never an agent's own word about its cost: an SDK integration reads it from the run's transcript, as the hook
/// client does.
pub(super) const END_PROGRAM_MAY: [&str; 1] = ["usage"];

/// Whether a request came from memstore's hook client by its `User-Agent` (`memstore-hook/<version>`; every release
/// says `0.1.0` there, so the version tells nothing). Not proof on its own: the client's stdio MCP bridge
/// (`ampup-memory-client mcp`, which Cursor, Codex and the others run) sent an agent's own calls with the same
/// `User-Agent` up to client v0.1.51, so on `/mcp` it is an agent's host as often as the hook. See [`hook_end`].
pub(super) fn from_hook(app: &str) -> bool {
    app == "memstore-hook"
}

/// Whether an `end_session` may say what only the hook client may ([`END_HOOK_ONLY`]): on `/mcp/hook` (`hook`), an
/// address no MCP host, the client's own bridge included, is configured with, where the hooks send their ends from
/// the release after client v0.1.51; or, from a client up to v0.1.51, whose hooks sent their ends to `/mcp`, a
/// `memstore-hook` call without `x-memstore-hooks` (`hooked`). Only a plugin's MCP entry sets that header, so the
/// bridges of the Claude Code and Cursor plugins are told apart from the hook; the bridge `hook install` wires into
/// Codex and the others is not, until its client is updated (its bridge then says `ampup-memory-bridge`). Drop the
/// second once clients up to v0.1.51 are out of use. `get_advice`'s [`HOOK_ONLY`] arguments are taken on `/mcp/hook`
/// alone: only memstore-client 0.1.15's hooks sent them to `/mcp`.
pub(super) fn hook_end(app: &str, hook: bool, hooked: bool) -> bool {
    hook || (from_hook(app) && !hooked)
}

/// What an advice call's answer came to, read from what it hands back (a tool's text, or a route's JSON):
/// `pending` (still being looked up), `none` (nothing for this task), `served`, or `error`.
pub(super) fn outcome(answer: Result<&str, ()>) -> &'static str {
    let Ok(t) = answer else { return "error" };
    if t.starts_with(super::ADVICE_PENDING) {
        return "pending";
    }
    if t.starts_with(super::NO_NEW_ADVICE) || t.starts_with("No advice") {
        return "none";
    }
    match serde_json::from_str::<Value>(t) {
        Ok(v) if v.is_object() => {
            if v["advice_pending"].is_string() {
                "pending"
            } else if v["advice"].is_null() || v["advice"] == "" {
                "none"
            } else {
                "served"
            }
        }
        _ => "served",
    }
}

/// The session a tool's text names (`session_id: <id> (…`), for a `get_advice` that opened one.
pub(super) fn session_named(text: &str) -> Option<String> {
    let rest = text.split("session_id: ").nth(1)?;
    let id = rest.split(|c: char| c.is_whitespace()).next()?;
    (!id.is_empty()).then(|| id.to_string())
}

/// A caller-given value as the log may show it: up to 80 characters of `[A-Za-z0-9._:/-]`, else `-`, so a
/// session id or moment can't forge or split a line.
fn token(v: Option<&str>) -> &str {
    v.filter(|v| {
        !v.is_empty()
            && v.len() <= 80
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
    })
    .unwrap_or("-")
}

/// Logs one MCP request, whatever it asked (`initialize`, `tools/list`, a tool), so a client that connects but
/// never asks for advice (one that only lists the tools, or only searches) still shows, with its app:
///
/// `mcp call: org=acme user=a@x.com app=openai-mcp via=/mcp method=tools/call tool=search_memory outcome=ok 812 ms`
///
/// `outcome` is `ok`, `error` (a JSON-RPC error), `tool-error` (the tool answered `isError`) or `-` (a
/// notification, which has no answer).
///
/// A tool call's time also goes to `memstore_mcp_tool_seconds`, labelled by the tool when the server knows it
/// (`super::MCP_TOOL_MARKS`) and `other` when not, so a caller can't mint series by naming tools.
#[allow(clippy::too_many_arguments)]
pub(super) fn mcp_call(
    metrics: &crate::metrics::Metrics,
    org: Option<&str>,
    user: &str,
    app: &str,
    via: &str,
    body: &[u8],
    answer: Option<&Value>,
    took: Duration,
) {
    let req: Value = serde_json::from_slice(body).unwrap_or_default();
    let method = token(req["method"].as_str());
    let tool = token(
        req["params"]["name"]
            .as_str()
            .filter(|_| method == "tools/call"),
    );
    let outcome = match answer {
        None => "-",
        Some(v) if !v["error"].is_null() => "error",
        Some(v) if v["result"]["isError"] == true => "tool-error",
        Some(_) => "ok",
    };
    if method == "tools/call" && outcome != "-" {
        let known = super::MCP_TOOL_MARKS
            .iter()
            .find(|(name, _)| *name == tool)
            .map_or("other", |(name, _)| name);
        metrics
            .mcp_tool_seconds
            .with_label_values(&[known, outcome])
            .observe(took.as_secs_f64());
    }
    eprintln!(
        "mcp call: org={} user={user} app={app} via={via} method={method} tool={tool} outcome={outcome} {} ms",
        org.unwrap_or("-"),
        took.as_millis()
    );
}

/// Logs one advice call (the module's line).
#[allow(clippy::too_many_arguments)]
pub(super) fn log(
    org: Option<&str>,
    user: &str,
    app: &str,
    via: &str,
    session: Option<&str>,
    moment: &str,
    outcome: &str,
    took: Duration,
) {
    let moment = token(Some(moment));
    eprintln!(
        "advice call: org={} user={user} app={app} via={via} session={} moment={moment} outcome={outcome} {} ms",
        org.unwrap_or("-"),
        token(session),
        took.as_millis()
    );
}
