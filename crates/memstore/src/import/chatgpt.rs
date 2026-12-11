//! ChatGPT's data export (Settings > Data controls > Export data): a zip holding `conversations.json` (a large
//! account's in shards, `conversations-000.json` …), `chat.html`, and the files people attached or images made.
//!
//! A conversation is a tree: `mapping` holds every message node (`{id, message, parent, children}`), and an edit or
//! a regenerated answer starts a branch. The thread the person last saw is the path from `current_node` up through
//! `parent` to the root, so that path, in order, is the conversation imported. Of its messages, the person's and
//! ChatGPT's answers to them are kept: system and tool messages, ChatGPT's calls to its tools and its hidden
//! reasoning are left out, except what it saved to its memory of the person (`recipient: "bio"`), which is said
//! as such. Images and files are kept as references by name.

use std::path::Path;

use anyhow::{Result, bail};
use serde_json::Value;

use super::{Conversation, Found, Item, Turn, base, files_in, read_json, time};

pub fn read(path: &Path) -> Result<Found> {
    let files = files_in(path, &|n| is_conversations(base(n)))?;
    if files.is_empty() {
        bail!(
            "{} holds no conversations.json: give the zip ChatGPT emailed (Settings > Data controls > Export data), \
             the folder it was unpacked in, or the conversations.json in it",
            path.display()
        );
    }
    let mut found = Found::default();
    let mut seen = std::collections::HashSet::new();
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

/// `conversations.json`, or one of its shards (`conversations-000.json`).
fn is_conversations(name: &str) -> bool {
    name == "conversations.json"
        || name
            .strip_prefix("conversations-")
            .and_then(|r| r.strip_suffix(".json"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn conversation(c: &Value, found: &mut Found) -> Option<Conversation> {
    let id = c["conversation_id"]
        .as_str()
        .or(c["id"].as_str())
        .filter(|s| !s.is_empty())?;
    let mapping = c["mapping"].as_object()?;
    // The thread last seen: from current_node up to the root. Without one (or one that names no node), from the
    // newest leaf: a node no other names as its parent (exports since 2026 carry `parent` alone, no `children`).
    let start = c["current_node"]
        .as_str()
        .filter(|n| mapping.contains_key(*n))
        .or_else(|| {
            let parents: std::collections::HashSet<&str> = mapping
                .values()
                .filter_map(|n| n["parent"].as_str())
                .collect();
            mapping
                .iter()
                .filter(|(k, _)| !parents.contains(k.as_str()))
                .max_by(|x, y| {
                    let t = |n: &Value| n["message"]["create_time"].as_f64().unwrap_or(0.0);
                    t(x.1).total_cmp(&t(y.1)).then_with(|| x.0.cmp(y.0))
                })
                .map(|(k, _)| k.as_str())
        })?;
    let mut path = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut node = start;
    loop {
        if !seen.insert(node) {
            break;
        }
        path.push(node);
        match mapping[node]["parent"].as_str() {
            Some(p) if mapping.contains_key(p) => node = p,
            _ => break,
        }
    }
    path.reverse();
    let mut turns = Vec::new();
    for node in path {
        let m = &mapping[node]["message"];
        if m.is_null() {
            continue;
        }
        if let Some(t) = turn(m, found) {
            turns.push(t);
        }
    }
    if turns.is_empty() {
        return None;
    }
    let title = c["title"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("Untitled conversation")
        .to_string();
    Some(Conversation {
        source: format!("chatgpt:{id}"),
        title,
        app: "ChatGPT",
        turns,
        created: time::from_epoch_secs(&c["create_time"]),
        updated: time::from_epoch_secs(&c["update_time"]),
        about: vec![],
    })
}

fn turn(m: &Value, found: &mut Found) -> Option<Turn> {
    let meta = &m["metadata"];
    if meta["is_visually_hidden_from_conversation"] == true || m["weight"].as_f64() == Some(0.0) {
        return None;
    }
    let role = m["author"]["role"].as_str()?;
    let recipient = m["recipient"].as_str().unwrap_or("all");
    let who = match (role, recipient) {
        ("user", _) => "User",
        ("assistant", "all") => "ChatGPT",
        // What ChatGPT saved to its memory of the person: said as such.
        ("assistant", "bio") => "ChatGPT (saved to its memory)",
        _ => return None,
    };
    let content = &m["content"];
    let mut text = match content["content_type"].as_str().unwrap_or("text") {
        "text" | "multimodal_text" => parts(&content["parts"], found),
        // Its hidden reasoning, tool calls and their output, the custom instructions: not the conversation.
        _ => String::new(),
    };
    if let Some(att) = meta["attachments"].as_array() {
        for a in att {
            let name = a["name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .unwrap_or("a file");
            text.push_str(&format!("\n[attached: {name}]"));
            found.attachments += 1;
        }
    }
    let text = strip_cites(text.trim());
    if text.trim().is_empty() {
        return None;
    }
    Some(Turn {
        who: who.to_string(),
        at: time::from_epoch_secs(&m["create_time"]),
        text,
    })
}

/// A message's `parts`: text as it is, a spoken message's transcript, an image as a reference.
fn parts(parts: &Value, found: &mut Found) -> String {
    let mut out: Vec<String> = Vec::new();
    for p in parts.as_array().into_iter().flatten() {
        match p {
            Value::String(s) => out.push(s.clone()),
            Value::Object(o) => match o.get("content_type").and_then(Value::as_str) {
                Some("text") | Some("audio_transcription") => {
                    if let Some(t) = o.get("text").and_then(Value::as_str) {
                        out.push(t.to_string());
                    }
                }
                Some("image_asset_pointer") => {
                    let generated = o
                        .get("metadata")
                        .and_then(|m| m.get("dalle"))
                        .is_some_and(|d| !d.is_null());
                    out.push(
                        if generated {
                            "[image generated]"
                        } else {
                            "[image]"
                        }
                        .to_string(),
                    );
                    found.attachments += 1;
                }
                _ => {}
            },
            _ => {}
        }
    }
    out.join("\n")
}

/// Text without the citation markers ChatGPT's answers carry: `【11†source】`, and the private-use-character
/// spans newer answers mark citations and entities with (`\u{e200}cite\u{e202}turn0search0\u{e201}`).
fn strip_cites(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{e200}' => {
                for d in chars.by_ref() {
                    if d == '\u{e201}' {
                        break;
                    }
                }
                trim_before_punctuation(&mut out, chars.peek().copied());
            }
            '【' => {
                let rest: String = chars.clone().take(40).collect();
                match rest.find('】') {
                    Some(end) if rest[..end].contains('†') => {
                        for _ in 0..rest[..end].chars().count() + 1 {
                            chars.next();
                        }
                        trim_before_punctuation(&mut out, chars.peek().copied());
                    }
                    _ => out.push(c),
                }
            }
            c if ('\u{e000}'..='\u{f8ff}').contains(&c) => {}
            c => out.push(c),
        }
    }
    out
}

/// Where a citation was dropped just before punctuation (`Lisbon <cite>, add`), the space it leaves goes too.
fn trim_before_punctuation(out: &mut String, next: Option<char>) {
    if next.is_some_and(|c| matches!(c, ',' | '.' | ';' | ':' | '!' | '?' | ')')) {
        while out.ends_with(' ') {
            out.pop();
        }
    }
}
