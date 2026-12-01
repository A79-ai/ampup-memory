//! claude.ai's data export (Settings > Privacy > Export data). Since late 2026 the email links a zip per kind of
//! data (`conversations-000.zip` holds `conversations.json`); before, one zip held `conversations.json` beside
//! `users.json` and `projects.json`. Either zip, a folder holding them (zipped or unpacked), or the
//! `conversations.json` itself is read.
//!
//! `conversations.json` is one JSON array of conversations (`uuid`, `name`, `created_at`, `updated_at`,
//! `chat_messages`). Each message has a `sender` (`human`, `assistant`), `created_at`, its `content` blocks
//! (`text`, `thinking`, `tool_use`, `tool_result`, `voice_note`, …; `text` alone in older exports) and the
//! `attachments` and `files` it carried. An edited message or a retried answer starts a branch
//! (`parent_message_uuid`, the all-zero uuid at a root), and the export doesn't say which branch was last seen, so
//! the thread imported is the one that ends at the newest message, from it up to its root. Older exports have no
//! parent links: their messages are taken in time order. Of the blocks, what was said is kept (text, a voice
//! note's transcript); Claude's reasoning, its tool calls and their results, and context the app injected are
//! left out. Attachments are kept as references by name; the export holds none of their files.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Result, bail};
use serde_json::Value;

use super::{Conversation, Found, Item, Turn, base, files_in, read_json, time};

pub fn read(path: &Path) -> Result<Found> {
    let files = files_in(path, &|n| base(n) == "conversations.json")?;
    if files.is_empty() {
        bail!(
            "{} holds no conversations.json: give the zip (or zips) claude.ai's export email links, the folder they \
             are in, or the conversations.json in one",
            path.display()
        );
    }
    let mut found = Found::default();
    let mut seen = HashSet::new();
    for (name, bytes) in files {
        let v = read_json(&bytes, &name)?;
        let Some(list) = v.as_array() else {
            bail!("{name} isn't a list of conversations");
        };
        for c in list {
            match conversation(c, &mut found) {
                Some(conv) if seen.insert(conv.source.clone()) => {
                    found.items.push(Item::Conversation(conv))
                }
                Some(_) => {}
                None => found.skip("with nothing said in them"),
            }
        }
    }
    Ok(found)
}

fn conversation(c: &Value, found: &mut Found) -> Option<Conversation> {
    let id = c["uuid"].as_str().filter(|s| !s.is_empty())?;
    let messages: Vec<&Value> = c["chat_messages"].as_array()?.iter().collect();
    let at = |m: &Value| m["created_at"].as_str().and_then(time::parse);
    let thread: Vec<&Value> = if messages
        .iter()
        .any(|m| m["parent_message_uuid"].as_str().is_some())
    {
        // The branch that ends at the newest message, up to its root.
        let by_id: HashMap<&str, &Value> = messages
            .iter()
            .filter_map(|m| Some((m["uuid"].as_str()?, *m)))
            .collect();
        let newest = messages
            .iter()
            .enumerate()
            .max_by_key(|(i, m)| (at(m).unwrap_or(i64::MIN), *i))
            .map(|(_, m)| *m)?;
        let mut path = vec![newest];
        let mut seen = HashSet::new();
        let mut cur = newest;
        while let Some(p) = cur["parent_message_uuid"].as_str()
            && seen.insert(p)
            && let Some(parent) = by_id.get(p)
        {
            path.push(parent);
            cur = parent;
        }
        path.reverse();
        path
    } else {
        let mut all = messages.clone();
        all.sort_by_key(|m| at(m).unwrap_or(i64::MIN));
        all
    };
    let mut turns = Vec::new();
    for m in thread {
        let who = match m["sender"].as_str() {
            Some("human") => "User",
            Some("assistant") => "Claude",
            _ => continue,
        };
        let mut text = said(m);
        for list in ["attachments", "files"] {
            for a in m[list].as_array().into_iter().flatten() {
                let name = a["file_name"]
                    .as_str()
                    .filter(|n| !n.is_empty())
                    .unwrap_or("a file");
                text.push_str(&format!("\n[attached: {name}]"));
                found.attachments += 1;
            }
        }
        if text.trim().is_empty() {
            continue;
        }
        turns.push(Turn {
            who: who.to_string(),
            at: at(m),
            text: text.trim().to_string(),
        });
    }
    if turns.is_empty() {
        return None;
    }
    let title = c["name"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("Untitled conversation")
        .to_string();
    Some(Conversation {
        source: format!("claude:{id}"),
        title,
        app: "Claude",
        turns,
        created: c["created_at"].as_str().and_then(time::parse),
        updated: c["updated_at"].as_str().and_then(time::parse),
        about: vec![],
    })
}

/// What a message says: its text blocks and voice notes' transcripts; its `text` only where it has no blocks (in
/// exports with blocks, `text` also holds placeholders for the blocks that aren't text).
fn said(m: &Value) -> String {
    let blocks = m["content"].as_array().filter(|b| !b.is_empty());
    if blocks.is_none() {
        return m["text"].as_str().unwrap_or_default().to_string();
    }
    let mut out: Vec<&str> = Vec::new();
    for b in blocks.into_iter().flatten() {
        match b["type"].as_str() {
            Some("text") | Some("voice_note") => {
                if let Some(t) = b["text"].as_str().filter(|t| !t.trim().is_empty()) {
                    out.push(t);
                }
            }
            _ => {}
        }
    }
    out.join("\n\n")
}
