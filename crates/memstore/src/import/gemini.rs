//! Gemini Apps activity from Google Takeout. Gemini's conversations are in Takeout's **My Activity**, filtered to
//! Gemini Apps (Takeout's own "Gemini" product holds Gems, not conversations), at
//! `Takeout/My Activity/Gemini Apps/MyActivity.json`, the folder and file names in the account's language. Takeout
//! writes HTML unless JSON is chosen, and only JSON is workable: the HTML gives each prompt's time in local,
//! locale-formatted words and no link to its chat.
//!
//! The JSON is one record per prompt and answer (`title` "Prompted …", `time`, `safeHtmlItem` the answer as HTML,
//! `attachedFiles`, `imageFile`), newest first. There is no conversation id as such: a record's chat is the link in
//! `details` (`https://gemini.google.com/app/<id>`), so records sharing a link are one conversation
//! (`gemini:<id>`), in time order. A record with no link stands alone (`gemini:<its time>`). Records of other
//! activity (a cleared history, feedback) are left out. Attached files are kept as references by name.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, bail};
use serde_json::Value;

use super::{Conversation, Found, Item, NOTHING_SAID, Reason, Turn, files_in, read_json, time};

/// Whether `name` is in a folder of Gemini Apps activity (`…/Gemini Apps/MyActivity.json`, or its translation:
/// the folder's name starts with "Gemini" in every language Takeout writes).
fn in_gemini_folder(name: &str, ext: &str) -> bool {
    let mut segs: Vec<&str> = name.split('/').collect();
    let Some(file) = segs.pop() else {
        return false;
    };
    file.to_ascii_lowercase().ends_with(ext)
        && segs
            .last()
            .is_some_and(|d| d.to_ascii_lowercase().starts_with("gemini"))
}

pub fn read(path: &Path) -> Result<Found> {
    let single = path.is_file()
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let files = files_in(path, &|n| in_gemini_folder(n, ".json"))?;
    let files: Vec<_> = files
        .into_iter()
        .filter(|(n, _)| single || in_gemini_folder(n, ".json"))
        .collect();
    if files.is_empty() {
        let html = !path.is_file() || !single;
        let has_html = html && !files_in(path, &|n| in_gemini_folder(n, ".html"))?.is_empty();
        if has_html {
            bail!(
                "this Takeout has Gemini Apps activity as HTML only, which can't be imported faithfully (its times are \
                 local, locale-formatted words, and it doesn't say which prompts were one chat). Export it again \
                 from takeout.google.com: choose My Activity, \"All activity data included\" > only Gemini Apps, \
                 and under \"Multiple formats\" set Activity records to JSON"
            );
        }
        bail!(
            "{} holds no Gemini Apps activity (My Activity/Gemini Apps/MyActivity.json): export it from \
             takeout.google.com (My Activity, only Gemini Apps, Activity records as JSON) and give the zip, its \
             folder, or that file",
            path.display()
        );
    }
    let mut found = Found::default();
    // Chat id (or a lone record's time) → (prompt time, prompt, answer).
    let mut chats: BTreeMap<String, Vec<(i64, String, String)>> = BTreeMap::new();
    for (name, bytes) in files {
        let v = read_json(&bytes, &name)?;
        let Some(list) = v.as_array() else {
            bail!("{name} isn't a list of activity records");
        };
        for r in list {
            let Some(at) = r["time"].as_str().and_then(time::parse) else {
                found.skip(Reason {
                    one: "record with no time",
                    many: "records with no time",
                });
                continue;
            };
            let title = r["title"].as_str().unwrap_or_default();
            let answer: Vec<String> = r["safeHtmlItem"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|h| h["html"].as_str())
                .map(html_text)
                .filter(|t| !t.trim().is_empty())
                .collect();
            let prompt = title.strip_prefix("Prompted ");
            if prompt.is_none() && answer.is_empty() {
                // Other activity: a cleared history, feedback given, a feature used.
                found.skip(Reason {
                    one: "record of other activity (not a prompt)",
                    many: "records of other activity (not a prompt)",
                });
                continue;
            }
            let mut prompt = prompt.unwrap_or(title).trim().to_string();
            let mut files: Vec<String> = r["attachedFiles"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            if let Some(i) = r["imageFile"].as_str() {
                files.push(i.to_string());
            }
            for f in files {
                prompt.push_str(&format!("\n[attached: {f}]"));
                found.attachments += 1;
            }
            let chat = r["details"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|d| d["url"].as_str().or(d["name"].as_str()))
                .find_map(chat_id)
                .unwrap_or_else(|| r["time"].as_str().unwrap_or_default().to_string());
            chats
                .entry(chat)
                .or_default()
                .push((at, prompt, answer.join("\n\n")));
        }
    }
    for (chat, mut records) in chats {
        records.sort_by_key(|x| x.0);
        // The same prompt and answer logged twice (an edit or redo can log near-copies; exact ones are one).
        records.dedup();
        // Titled by its first prompt, without the files attached to it.
        let first = records[0]
            .1
            .split("\n[attached: ")
            .next()
            .unwrap_or_default();
        let title = super::one_line(first, 80);
        let mut turns = Vec::new();
        for (at, prompt, answer) in records {
            if !prompt.trim().is_empty() {
                turns.push(Turn {
                    who: "User".into(),
                    at: Some(at),
                    text: prompt,
                });
            }
            if !answer.trim().is_empty() {
                turns.push(Turn {
                    who: "Gemini".into(),
                    at: Some(at),
                    text: answer,
                });
            }
        }
        if turns.is_empty() {
            found.skip(NOTHING_SAID);
            continue;
        }
        found.items.push(Item::Conversation(Conversation {
            source: format!("gemini:{chat}"),
            title: if title.is_empty() {
                "Gemini conversation".into()
            } else {
                title
            },
            app: "Gemini",
            turns,
            created: None,
            updated: None,
            about: vec![],
        }));
    }
    Ok(found)
}

/// The chat a record's link names: `https://gemini.google.com/app/<id>` (or `/gem/<gem>/<id>`).
fn chat_id(url: &str) -> Option<String> {
    let rest = url.split("gemini.google.com/").nth(1)?;
    let rest = rest.split(['?', '#']).next()?;
    let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        ["app", "c", id, ..] | ["app", id, ..] | ["gem", _, id, ..] => Some(id.to_string()),
        _ => None,
    }
}

/// An answer's HTML as text: tags dropped, paragraphs, line breaks and list items as new lines, entities decoded.
fn html_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        out.push_str(&entities(&rest[..i]));
        let Some(j) = rest[i..].find('>') else {
            rest = &rest[i..];
            break;
        };
        let tag = rest[i + 1..i + j].trim().to_ascii_lowercase();
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect();
        match name.as_str() {
            "br" => out.push('\n'),
            "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "pre" | "table" | "ul"
            | "ol" | "blockquote" => {
                if !out.ends_with("\n\n") {
                    out.push_str(if out.ends_with('\n') { "\n" } else { "\n\n" });
                }
            }
            "li" if !tag.starts_with('/') => out.push_str("\n- "),
            "tr" if !tag.starts_with('/') => out.push('\n'),
            "td" | "th" if !tag.starts_with('/') => out.push_str(" | "),
            _ => {}
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(&entities(rest));
    let lines: Vec<&str> = out.lines().map(str::trim_end).collect();
    let mut text = lines.join("\n");
    while text.contains("\n\n\n") {
        text = text.replace("\n\n\n", "\n\n");
    }
    text.trim().to_string()
}

fn entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let end = after.find(';').filter(|e| *e <= 10);
        let decoded = end.and_then(|e| {
            let name = &after[..e];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                n if n.starts_with("#x") || n.starts_with("#X") => u32::from_str_radix(&n[2..], 16)
                    .ok()
                    .and_then(char::from_u32),
                n if n.starts_with('#') => n[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            c.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &after[e + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}
