//! Advice traces: the conversations in which an agent asked for advice, kept to train an advice model on what the
//! conversation held at each ask and what came of it.
//!
//! The plugin's Stop hook (`memstore_client::hook`) finds, in a Claude Code transcript (the session's and each of
//! its subagents'), every ask for advice: a call to Claude Code's advisor (`server_tool_use` named `advisor`), to
//! memstore's own `get_advice` (an MCP `tool_use` named `…__get_advice`), or advice memstore's hooks handed the agent
//! (`hook_advice`), and sends the transcript once it holds one not sent yet: `POST /advice-traces {session_id, file,
//! lines, calls}`. The lines are the transcript's user and assistant lines with tool calls and results (each capped,
//! secret-looking words redacted on the machine and again here) and the hooks' advice; of any other line only its
//! place in the conversation. Thinking is left out, and an advisor's encrypted reply too (only its status is kept).
//! `{check: true}` asks only whether the scope keeps them.
//!
//! Each transcript is an episode of its author's own, readable by them alone, a version of the document
//! `advice-traces/<session>/<file>` (a later send replaces it), left out of passage search and never extracted.
//! Forgetting it, a retention policy, offboarding its author and deleting the org remove it as any of their
//! episodes. Only the org's admins (and the operator) read them all: `/admin {op: "advice_traces"}` answers one
//! training example per call, the conversation up to and including the call (its `parentUuid` chain), the advice
//! (an advisor's plaintext reply, or `get_advice`'s answer, when there is one) and the agent's next turn.
//!
//! Off unless the operator turns it on for the org (`Settings::advice_traces`); where the org's setting is unset,
//! the server's `MEMSTORE_ADVICE_TRACES` decides (off unless on), which is for a server of one org (a local one):
//! on a server of many it would keep every org's that never set it. A directory that can't be read keeps nothing.
//! An org whose `pii` setting is on has personal identifiers replaced in what is kept, as in all it stores.

use std::collections::HashMap;

use anyhow::Result;
use serde_json::{Value, json};

use crate::people::directory::Directory;
use crate::{Episode, Principal, Scope, Store};

/// What a source holds after its signature: `advice-trace:<session>:<file>`.
const SOURCE: &str = "advice-trace:";
/// Most lines one transcript keeps.
const MAX_LINES: usize = 20_000;
/// Most calls one transcript records.
const MAX_CALLS: usize = 2_000;
/// Longest text of one block kept, in characters (the hook caps a tool result well below this).
const MAX_TEXT: usize = 32_000;
/// Most lines all of a trace's calls' conversations hold together: an export copies each call's conversation.
const MAX_PREFIX_LINES: usize = 400_000;
/// Most bytes all of a trace's calls' conversations hold together, for the same reason: one trace is one page at
/// least.
const MAX_PREFIX_BYTES: usize = 64 << 20;
/// Most bytes of examples one export page answers (at least one trace's, which [`MAX_PREFIX_LINES`] bounds).
const PAGE_BYTES: usize = 32 << 20;
/// Most steps of the agent's next turn an example carries.
const NEXT_STEPS: usize = 30;
/// The kinds of call recorded.
pub const KINDS: [&str; 3] = ["advisor", "get_advice", "hook_advice"];

pub struct Refused(pub String);
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::fmt::Debug for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Refused {}

fn refuse(m: impl Into<String>) -> anyhow::Error {
    Refused(m.into()).into()
}

/// Whether `source` is an advice trace's (`<signature>:advice-trace:<session>:<file>`).
pub fn is_trace(source: &str) -> bool {
    source
        .strip_prefix(crate::REMEMBER_SOURCE)
        .is_some_and(|rest| rest.contains(&format!(":{SOURCE}")))
}

/// Whether `scope` keeps advice traces: its team's or org's setting, else the server's `MEMSTORE_ADVICE_TRACES`.
pub fn keeps(dir: &Directory, scope: &Scope) -> bool {
    match dir.keeps_advice_traces(scope) {
        Some(on) => on,
        None => std::env::var("MEMSTORE_ADVICE_TRACES").is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "on" | "true" | "yes"
            )
        }),
    }
}

/// A session's or a file's id: letters, digits, `-`, `_` and `.`, not starting with `.`.
fn id_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Every string in `v`, redacted and capped, as the hook should already have, and with `pii` its personal
/// identifiers replaced; thinking and an advisor's encrypted reply left out, whatever the hook sent.
fn scrubbed(v: &Value, pii: bool) -> Value {
    match v {
        Value::String(s) => {
            let s: String = s.chars().take(MAX_TEXT).collect();
            let s = crate::hook::redact(&s);
            Value::String(if pii { crate::pii::redact(&s).0 } else { s })
        }
        Value::Array(a) => Value::Array(
            a.iter()
                .filter(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
                .map(|b| scrubbed(b, pii))
                .collect(),
        ),
        Value::Object(o) => Value::Object(
            o.iter()
                // An advisor's encrypted reply is no use to anyone and stays unread: never kept.
                .filter(|(k, _)| k.as_str() != "encrypted_content" && k.as_str() != "signature")
                .map(|(k, v)| (k.clone(), scrubbed(v, pii)))
                .collect(),
        ),
        v => v.clone(),
    }
}

/// `POST /advice-traces`: keeps the caller's transcript `args` as their own episode, signed `signed` and readable
/// by `acl`. Answers what was kept; `{kept: false, off: true}` where the scope doesn't keep them.
pub async fn keep(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    acl: &[String],
    signed: &str,
    args: &Value,
) -> Result<Value> {
    // Unread, nothing is kept: the org may have turned them off.
    let folded = store.directory().await?;
    let dir = &folded.dir;
    if !keeps(dir, scope) {
        return Ok(json!({"kept": false, "off": true}));
    }
    if args["check"].as_bool() == Some(true) {
        return Ok(json!({"kept": false, "off": false}));
    }
    let session = args["session_id"].as_str().unwrap_or_default();
    let file = args["file"].as_str().unwrap_or_default();
    if !id_ok(session) || !id_ok(file) {
        return Err(refuse(
            "session_id and file are ids (letters, digits, '-', '_' and '.')",
        ));
    }
    let (Some(lines), Some(calls)) = (args["lines"].as_array(), args["calls"].as_array()) else {
        return Err(refuse("lines and calls are lists"));
    };
    if lines.is_empty() || lines.len() > MAX_LINES {
        return Err(refuse(format!("lines is a list of 1 to {MAX_LINES}")));
    }
    if calls.is_empty() || calls.len() > MAX_CALLS {
        return Err(refuse(format!("calls is a list of 1 to {MAX_CALLS}")));
    }
    let uuids: std::collections::HashSet<&str> =
        lines.iter().filter_map(|l| l["uuid"].as_str()).collect();
    for (i, c) in calls.iter().enumerate() {
        let kind = c["kind"].as_str().unwrap_or_default();
        if !KINDS.contains(&kind) {
            return Err(refuse(format!(
                "calls[{i}]: kind is one of {}",
                KINDS.join(", ")
            )));
        }
        if c["call_id"].as_str().is_none_or(str::is_empty) {
            return Err(refuse(format!("calls[{i}]: call_id is required")));
        }
        if !c["line_uuid"].as_str().is_some_and(|u| uuids.contains(u)) {
            return Err(refuse(format!(
                "calls[{i}]: line_uuid names none of the lines"
            )));
        }
    }
    // Each call's conversation is copied into its example: bounded here, so no export page grows past reason.
    let by_uuid: HashMap<&str, &Value> = lines
        .iter()
        .filter_map(|l| Some((l["uuid"].as_str()?, l)))
        .collect();
    let size: HashMap<&str, usize> = lines
        .iter()
        .filter_map(|l| Some((l["uuid"].as_str()?, l.to_string().len())))
        .collect();
    let (mut copied, mut copied_bytes) = (0usize, 0usize);
    for c in calls {
        let Some(l) = c["line_uuid"].as_str().and_then(|u| by_uuid.get(u)) else {
            continue;
        };
        for l in chain(&by_uuid, l) {
            copied += 1;
            copied_bytes += l["uuid"]
                .as_str()
                .and_then(|u| size.get(u))
                .copied()
                .unwrap_or(0);
        }
    }
    if copied > MAX_PREFIX_LINES || copied_bytes > MAX_PREFIX_BYTES {
        return Err(refuse(format!(
            "the calls' conversations hold {copied} lines and {copied_bytes} bytes together, at most \
             {MAX_PREFIX_LINES} and {MAX_PREFIX_BYTES}"
        )));
    }
    let pii = dir.redacts_pii(scope);
    let body = json!({
        "kind": "advice_trace",
        "harness": "claude_code",
        "session_id": session,
        "file": file,
        "author": who.user(),
        "calls": scrubbed(&args["calls"], pii),
        "lines": scrubbed(&args["lines"], pii),
    });
    let text = serde_json::to_vec(&body)?;
    let acl: Vec<&str> = acl.iter().map(String::as_str).collect();
    let ep = Episode::sourced(&format!("{signed}{SOURCE}{session}:{file}"), &text, &acl)
        .version_of(&format!("advice-traces/{session}/{file}"))
        .without_text_index();
    store
        .commit(scope, who.user(), std::slice::from_ref(&ep), &[])
        .await?;
    Ok(json!({"kept": true, "episode_id": ep.episode_id, "calls": calls.len()}))
}

/// The lines on the `parentUuid` chain ending at `end`, in order.
fn chain<'a>(by_uuid: &HashMap<&str, &'a Value>, end: &'a Value) -> Vec<&'a Value> {
    let mut out = vec![];
    let mut seen = std::collections::HashSet::new();
    let mut cur = Some(end);
    while let Some(l) = cur {
        let id = l["uuid"].as_str().unwrap_or_default();
        if !seen.insert(id.to_string()) {
            break;
        }
        out.push(l);
        cur = l["parentUuid"]
            .as_str()
            .and_then(|p| by_uuid.get(p).copied());
    }
    out.reverse();
    out
}

/// What the agent did after `start`, until the person spoke again (or it asked again): its text and tool calls.
fn next_turn(kids: &HashMap<&str, Vec<&Value>>, start: &Value) -> Vec<Value> {
    let mut steps = vec![];
    let mut cur = start;
    while steps.len() < NEXT_STEPS {
        let Some(next) = cur["uuid"]
            .as_str()
            .and_then(|u| kids.get(u))
            .and_then(|k| k.first())
        else {
            break;
        };
        cur = next;
        let content = &cur["message"]["content"];
        if cur["type"] == "user" {
            let typed = content.is_string()
                || content
                    .as_array()
                    .is_some_and(|b| b.iter().any(|b| b["type"] == "text"));
            if typed {
                break;
            }
            continue;
        }
        for b in content.as_array().into_iter().flatten() {
            match b["type"].as_str() {
                Some("text") if b["text"].as_str().is_some_and(|t| !t.trim().is_empty()) => {
                    steps.push(json!({"said": b["text"]}))
                }
                Some("tool_use") => steps.push(json!({"tool": b["name"], "input": b["input"]})),
                Some("server_tool_use") if b["name"] == "advisor" => {
                    steps.push(json!({"advisor": b["id"]}));
                    return steps;
                }
                _ => {}
            }
        }
    }
    steps
}

/// The training examples in one trace's body: per call, its conversation up to and including the call, the advice
/// given (when readable) and the agent's next turn.
pub fn examples(body: &Value) -> Vec<Value> {
    let lines: Vec<&Value> = body["lines"].as_array().into_iter().flatten().collect();
    let by_uuid: HashMap<&str, &Value> = lines
        .iter()
        .filter_map(|l| Some((l["uuid"].as_str()?, *l)))
        .collect();
    let mut kids: HashMap<&str, Vec<&Value>> = HashMap::new();
    for l in &lines {
        if let Some(p) = l["parentUuid"].as_str() {
            kids.entry(p).or_default().push(l);
        }
    }
    body["calls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let at = by_uuid.get(c["line_uuid"].as_str()?)?;
            let prefix: Vec<Value> = chain(&by_uuid, at)
                .into_iter()
                .filter(|l| l["type"] == "user" || l["type"] == "assistant")
                .map(|l| json!({"type": l["type"], "message": l["message"]}))
                .collect();
            let after = c["result_uuid"]
                .as_str()
                .and_then(|u| by_uuid.get(u).copied());
            Some(json!({
                "kind": c["kind"],
                "call_id": c["call_id"],
                "session_id": body["session_id"],
                "file": body["file"],
                "author": body["author"],
                "timestamp": c["timestamp"],
                "model": c["model"],
                "advisor_model": c["advisor_model"],
                "status": c["status"],
                "advice": c["advice"],
                "prefix": prefix,
                "next_turn": after.map(|a| next_turn(&kids, a)).unwrap_or_default(),
            }))
        })
        .collect()
}

/// `/admin {op: "advice_traces"}`: the examples of `scope`'s traces, every author's, for its admins; the traces
/// from `offset` on, at most `limit` of them and about [`PAGE_BYTES`] (always one). Of a transcript sent more than
/// once, its newest send.
pub async fn export(store: &Store, scope: &Scope, offset: usize, limit: usize) -> Result<Value> {
    let mut newest: HashMap<String, (i64, String)> = HashMap::new();
    for e in store.current_episodes(scope).await?.into_values() {
        // One whose readers are gone (forgotten, its ACL emptied) is no one's to export, whatever stays of it.
        if !is_trace(&e.source) || e.acl.iter().all(|a| a == crate::FORGOTTEN) {
            continue;
        }
        let n = newest
            .entry(e.source.clone())
            .or_insert((i64::MIN, String::new()));
        if (e.occurred_at, &e.episode_id) > (n.0, &n.1) {
            *n = (e.occurred_at, e.episode_id);
        }
    }
    let mut traces: Vec<(i64, String)> = newest.into_values().collect();
    traces.sort();
    let total = traces.len();
    let ids: Vec<String> = traces
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(_, id)| id)
        .collect();
    let mut out = vec![];
    let (mut read, mut bytes) = (0, 0);
    // A few at a time, so a page stops near its size rather than holding every body it might have read.
    for batch in ids.chunks(4) {
        if bytes >= PAGE_BYTES {
            break;
        }
        let bodies = store.episode_bodies(scope, batch.to_vec()).await?;
        for id in batch {
            if bytes >= PAGE_BYTES {
                break;
            }
            read += 1;
            let Some(b) = bodies.get(id) else { continue };
            let Ok(body) = serde_json::from_slice::<Value>(b) else {
                continue;
            };
            for mut ex in examples(&body) {
                ex["episode_id"] = json!(id);
                bytes += ex.to_string().len();
                out.push(ex);
            }
        }
    }
    let next = offset + read;
    Ok(json!({
        "examples": out,
        "traces": total,
        "next_offset": (next < total).then_some(next),
    }))
}
