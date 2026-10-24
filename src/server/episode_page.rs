//! `get_episode` in parts: a long episode (a 40-minute call is ~40 KB of turns) comes back a page of its units
//! (turns, messages, paragraphs, field changes) at a time, as its episode type splits it, so one tool result
//! never floods a caller's context. A short one comes back whole, as it always did.

use anyhow::Result;
use serde_json::{Value, json};

use super::ToolError;
use crate::episode_types::{self, Cite, Unit};
use crate::{Episode, Principal, Session, Store};

/// A body up to this size comes back whole when no part is asked for; a page holds about this much text.
pub const PAGE_BYTES: usize = 12 * 1024;
/// The most units one call returns, whatever `limit` asks.
const MAX_LIMIT: usize = 200;
/// Units on each side of `around` when no `window` is given.
const WINDOW: usize = 5;

/// What `get_episode` returns for an episode id: the raw body when it is short and no part is asked for, else
/// the asked part (or the first page) as `{episode_id, type, units, from, to, text, next_offset?, note?}`.
/// `whole: true` is the raw body whatever its size.
pub async fn get(
    session: &Session,
    store: &Store,
    who: &Principal,
    args: &Value,
) -> Result<String> {
    let eid = args["episode_id"].as_str().unwrap_or_default();
    let Some(body) = session.episode_body(store, who, eid).await? else {
        return Ok("no such episode (or not visible)".into());
    };
    let paged = ["offset", "limit", "around", "window"]
        .iter()
        .any(|k| !args[*k].is_null());
    if flag_arg(args, "whole") || (!paged && body.len() <= PAGE_BYTES) {
        return Ok(String::from_utf8_lossy(&body).into_owned());
    }
    // The type comes from the source, which only the episode's row holds: read it only when paging.
    let source = source_of(session, store, eid).await?;
    let ep = Episode::new(source.as_deref().unwrap_or_default(), &body, &[]);
    let Some((kind, units)) = source.as_ref().and_then(|_| {
        let t = episode_types::of(&ep)?;
        t.units(&ep)
            .ok()
            .filter(|u| !u.is_empty())
            .map(|u| (t.name(), u))
    }) else {
        // Nothing splits it (the engine's own documents): whole, as before.
        return Ok(String::from_utf8_lossy(&body).into_owned());
    };
    let n = units.len();
    let (from, limit) = match &args["around"] {
        Value::Null => (
            index_arg(args, "offset")?.unwrap_or(0),
            index_arg(args, "limit")?,
        ),
        at => {
            let i = locate(&units, at).ok_or_else(|| {
                ToolError(format!(
                    "around: no unit {at} in this {kind} (its units are numbered 0 to {}; a message may also \
                     be named by its ts)",
                    n - 1
                ))
            })?;
            let w = index_arg(args, "window")?.unwrap_or(WINDOW);
            (i.saturating_sub(w), Some(2 * w + 1))
        }
    };
    if from >= n {
        return Err(ToolError(format!(
            "offset {from}: this {kind} has {n} units, numbered 0 to {}",
            n - 1
        ))
        .into());
    }
    let mut lines = vec![];
    let mut size = 0;
    let mut cut = vec![];
    for u in &units[from..] {
        let mut line = line(u);
        let full = match limit {
            Some(l) => lines.len() >= l.clamp(1, MAX_LIMIT),
            // By size: at least one unit, then as many as fit in a page.
            None => !lines.is_empty() && size + line.len() > PAGE_BYTES,
        };
        if full {
            break;
        }
        // One unit longer than a page (a body its type can't split finely) is cut; `whole` reads it all.
        if line.len() > PAGE_BYTES {
            line.truncate(line.floor_char_boundary(PAGE_BYTES));
            line.push_str(" …");
            cut.push(u.index);
        }
        size += line.len() + 1;
        lines.push(line);
    }
    let to = from + lines.len() - 1;
    let mut v = json!({
        "episode_id": eid, "source": source, "type": kind, "units": n, "from": from, "to": to,
        "text": lines.join("\n"),
    });
    if !cut.is_empty() {
        v["cut"] = json!(cut);
        v["note"] = json!(format!(
            "Units {cut:?} are longer than a page and were cut at {PAGE_BYTES} bytes: call get_episode with \
             whole: true for the full body ({} bytes).",
            body.len()
        ));
        if to + 1 < n {
            v["next_offset"] = json!(to + 1);
        }
    } else if to + 1 < n {
        v["next_offset"] = json!(to + 1);
        v["note"] = json!(format!(
            "Units {from}-{to} of {n} ({kind}). For more, call get_episode with offset {} (and a limit), or \
             around a unit a fact cites (cite.turn, cite.paragraph, a message's ts) with a window.",
            to + 1
        ));
    }
    Ok(serde_json::to_string_pretty(&v).unwrap_or_default())
}

/// A non-negative integer argument, if given: a JSON number, or a number as text (a client holding the tool's
/// schema from before it declared the argument sends `"70"`).
fn index_arg(args: &Value, key: &str) -> Result<Option<usize>> {
    match &args[key] {
        Value::Null => Ok(None),
        v => v
            .as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            .map(|i| Some(i as usize))
            .ok_or_else(|| ToolError(format!("{key} is a whole number, 0 or more")).into()),
    }
}

/// A true/false argument: a JSON boolean, or `"true"` as text, as [`index_arg`] takes a number.
fn flag_arg(args: &Value, key: &str) -> bool {
    match &args[key] {
        Value::Bool(b) => *b,
        Value::String(s) => s.trim().eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// The unit `at` names: its index (a number, or a number as text), else a message's ts.
fn locate(units: &[Unit], at: &Value) -> Option<usize> {
    let by_index = |i: u64| units.iter().position(|u| u.index as u64 == i);
    match at {
        Value::Number(n) => n.as_u64().and_then(by_index),
        Value::String(s) => units
            .iter()
            .position(|u| matches!(&u.cite, Cite::Message { ts, .. } if ts == s))
            .or_else(|| s.trim().parse().ok().and_then(by_index)),
        _ => None,
    }
}

/// One unit as a line: `[12 @03:49] Dana Reyes: text`, `[3 ts 1724100000.12] U04: text`, `[0] text`.
fn line(u: &Unit) -> String {
    let at = match &u.cite {
        Cite::Turn {
            at_ms: Some(ms), ..
        } => format!(" @{:02}:{:02}", ms / 60_000, ms / 1000 % 60),
        Cite::Message { ts, .. } if *ts != u.index.to_string() => format!(" ts {ts}"),
        _ => String::new(),
    };
    match &u.speaker {
        Some(s) => format!("[{}{at}] {s}: {}", u.index, u.text),
        None => format!("[{}{at}] {}", u.index, u.text),
    }
}

/// The source of episode `id` in this session, from its row.
async fn source_of(session: &Session, store: &Store, id: &str) -> Result<Option<String>> {
    for bs in store.episode_files(session.scope()).await?.values() {
        for b in bs.iter() {
            let ids = crate::strings(b, "episode_id");
            if let Some(i) = ids.iter().position(|e| e == id) {
                return Ok(Some(crate::strings(b, "source")[i].clone()));
            }
        }
    }
    Ok(None)
}
