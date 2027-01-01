//! A session's whole transcript, sent as it grows (`memstore::transcripts` keeps it): what the session note and the
//! end's trace leave out, each tool call's input and its result, so a later pass can check what was noted against
//! what actually ran. Sent where the scope keeps them (asked once, then remembered for [`OFF_FOR`] where it doesn't),
//! never with `AMPUP_MEMORY_CAPTURE=off`, for Claude Code, Codex and Gemini CLI, whose transcripts carry the tool calls.
//!
//! Before a compaction, at a Stop (at most every [`SEND_EVERY`]; what the last Stop left goes as long after it,
//! [`send_trailing`]), when the person asks for a checkpoint ([`checkpoint`]) and at the session's end, the hook sends what the transcript gained since the last part the
//! memory took (a marker keeps how far that was; without one, the memory says where its last part starts), in parts of
//! at most [`PART_MAX`]: a part the memory didn't take is sent again, from the same entry, by the next hook, and
//! replaces any earlier send of it. Each part is running text, one turn to a paragraph: each prompt, each answer, each
//! tool call with its input and each tool result, each input or result whole up to [`BLOCK_MAX`] (past that its first
//! and last [`BLOCK_END`]), a turn longer than [`UNIT_MAX`] going on in the next paragraph, an entry longer than a
//! part cut to fit one ([`fitted`]). Never thinking, nor a server tool's encrypted content; secret-looking words
//! redacted. Nor what memstore itself holds ([`left_out`]): its tools' answers and what its hooks added are each a
//! reference to the episodes and facts they named, so no copy of them outlives the original or its access rules. A
//! session keeps at most [`SESSION_MAX`]; past that the transcript says it stops there, and the rest isn't sent.
//!
//! Where the memory keeps none for this caller (the scope's setting off; a key, a reader or a session's branch where
//! it is on; a server from before transcripts), the hook marks it and doesn't ask again for [`OFF_FOR`], saying so
//! once.
//!
//! What the memory couldn't take now waits in the outbox, one item a part (its session, server and first entry), a
//! longer one replacing a shorter and never the other way round. The marker says how far the memory took the
//! transcript whichever way it went: an item it covers is dropped unsent ([`turn`]), one that is taken moves it on
//! ([`send_queued`]), and both ways hold the session's [`Lock`]. A part queued before the memory could say what it
//! holds of the session (no marker) asks that first, so nothing the person forgot goes again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use serde_json::{Value, json};

use super::{
    Client, Gone, Harness, Unreached, cwd_of, ended, marker, message_of, normalized, outbox_file,
    queued, read_item, redact, repo_name, session_of, signed_out, transcript_entries,
    transcript_of, tried_soon, typed_text, warn, worth_retrying,
};

/// A tool call's input or result kept whole up to this many bytes; past it, its first and last [`BLOCK_END`].
const BLOCK_MAX: usize = 64 * 1024;
const BLOCK_END: usize = 32 * 1024;
/// Most bytes of one paragraph: under `get_episode`'s 12 KB page, so a page never cuts a turn.
const UNIT_MAX: usize = 10_000;
/// A line longer than this goes on on the next line.
const WRAP: usize = 4_000;
/// Most bytes of one part (the server takes 4 MB).
const PART_MAX: usize = 2 << 20;
/// Most bytes of one session's transcript.
const SESSION_MAX: usize = 32 << 20;
/// Most bytes of one entry's turns: a part's, less room for its heading and its end.
const ENTRY_MAX: usize = PART_MAX - (16 << 10);
/// How long a scope that keeps none is not asked again.
const OFF_FOR: Duration = Duration::from_secs(6 * 3600);
/// A send larger than this asks first whether the scope keeps them.
const CHECK_OVER: usize = 256 << 10;
/// How often at most Stops send a session's transcript: each send is a commit of its own on the server. Zero sends at
/// every Stop. Short, so what the memory holds of a session is a checkpoint of it after each turn, which another agent
/// resumes from (`resume`): a turn that ends sooner than this after the last send goes this long after it
/// ([`send_trailing`]).
const SEND_EVERY: Duration = Duration::from_secs(30);
/// A session sent from again after this long asks the memory whether another agent took its work up meanwhile.
const CAME_BACK: Duration = Duration::from_secs(600);
/// Most episodes, or facts, a reference to what memstore said names.
const NAMED_MAX: usize = 40;

/// memstore's own tools, by their own names: an MCP host calls them `mcp__<server>__<tool>` (Claude Code, Codex), or
/// by the name alone (Gemini CLI).
const MEMORY_TOOLS: [&str; 22] = [
    "search_memory",
    "search_sessions",
    "resume_session",
    "get_episode",
    "get_brief",
    "list_briefs",
    "start_session",
    "get_advice",
    "end_session",
    "remember_memory",
    "forget_memory",
    "query_memory",
    "ask_memory",
    "get_entity",
    "list_facts",
    "list_advice",
    "feedback_memory",
    "close_memory",
    "log_answer",
    "record_run",
    "reward_run",
    "skills",
];

/// How each part of what memstore's hooks add to a session begins (recalled facts, advice, the notes a session
/// starts with, under this name or the one before it), on a line of its own; and how a session handed on from another
/// agent begins ([`RESUMED`], which `resume` prints into the prompt that asked for it).
const INJECTED: [&str; 5] = [
    RESUMED,
    "From the team memory (",
    "Advice from the team memory (",
    "What this user told you before (",
    "What the team shares (",
];

/// How the handoff of a session resumed from another agent begins, as the memory writes it (`resume_session`,
/// `POST /turns/resume`): the session it came from stays the one copy of its turns.
pub(super) const RESUMED: &str = "Session resumed from AmpUp Memory (";

/// The heading of the paragraph that stands for what memstore's hooks added: a tool's result, as a later pass reads
/// a transcript, never the person's words.
const HOOKS_HEAD: &str = "Result of AmpUp Memory's hooks";
const ANSWER: &str = "AmpUp Memory's answer";
const ADDED: &str = "what AmpUp Memory's hooks added";
/// What a note's own words stand as wherever else a session keeps them: the note holds them, so its forget leaves
/// no copy.
const NOTE_WORDS: &str = "what to remember";
/// What the words a forget finds a note by stand as: a session that forgot a note keeps no copy of it either.
const FORGET_WORDS: &str = "what to forget";

/// The arguments of tool `name` (under any server's name) that hold a note's words, and what they stand as:
/// `remember_memory`'s note, or the words `forget_memory` finds notes by and the sentence of one it forgets.
fn note_words_args(name: &str) -> Option<(&'static [&'static str], &'static str)> {
    let is = |tool: &str| {
        name == tool
            || name
                .strip_suffix(tool)
                .is_some_and(|server| server.ends_with("__"))
    };
    match () {
        _ if is("remember_memory") => Some((&["body"], NOTE_WORDS)),
        _ if is("forget_memory") => Some((&["matching", "sentence"], FORGET_WORDS)),
        _ => None,
    }
}

/// Tool `name`'s call `input`, with a note's words left out where it writes or forgets one ([`note_words_args`]).
pub(super) fn note_input(name: &str, input: &Value) -> Value {
    let mut input = input.clone();
    let (args, what) = note_words_args(name).unwrap_or_default();
    for arg in args {
        if input[arg].is_string() {
            input[arg] = json!(Named::default().reference(what).trim());
        }
    }
    input
}

/// What the words of a typed `/ampup-memory:remember <words>` (Cursor's `/ampup-memory-remember`) or
/// `/ampup-memory:forget <words>` stand as, with the command as typed; none for other text.
fn typed_note_words(text: &str) -> Option<(&str, &'static str)> {
    let t = text.trim_start();
    let command = t.split_whitespace().next().unwrap_or_default();
    let name = command.trim_start_matches(['/', '$']);
    let what = match () {
        _ if name.ends_with("ampup-memory:remember") || name.ends_with("ampup-memory-remember") => {
            NOTE_WORDS
        }
        _ if name.ends_with("ampup-memory:forget") => FORGET_WORDS,
        _ => return None,
    };
    (!t[command.len()..].trim().is_empty()).then_some((command, what))
}

/// `text` with the words of a typed remember or forget left out ([`typed_note_words`]).
pub fn without_note_words(text: &str) -> std::borrow::Cow<'_, str> {
    match typed_note_words(text) {
        Some((command, what)) => {
            format!("{command} {}", Named::default().reference(what).trim()).into()
        }
        None => text.into(),
    }
}

/// A result of one of memstore's tools as a session's trace keeps it: a reference to what it named.
pub fn memory_answer(text: &str) -> String {
    let mut named = Named::default();
    named.add(text);
    named.reference(ANSWER).trim().to_string()
}

/// Whether `name` is one of memstore's own tools ([`MEMORY_TOOLS`]), under any server's name.
pub fn memory_tool(name: &str) -> bool {
    MEMORY_TOOLS.iter().any(|t| {
        name == *t
            || name
                .strip_suffix(t)
                .is_some_and(|server| server.ends_with("__"))
    })
}

/// What a turn's heading (`<who> called <tool> (call n)`) stands as, where it is a call that writes or forgets a note
/// ([`note_words_args`]).
fn note_call(turn: &str) -> Option<&'static str> {
    turn.split_once(" called ")
        .and_then(|(_, r)| r.rsplit_once(" (call "))
        .and_then(|(tool, _)| note_words_args(tool))
        .map(|(_, what)| what)
}

/// Whether a turn's heading (`Result of <tool> (call n)`, `Error from <tool> (call n)`) is a result of one of
/// memstore's tools.
fn memory_result(turn: &str) -> bool {
    turn.strip_prefix("Result of ")
        .or_else(|| turn.strip_prefix("Error from "))
        .and_then(|r| r.rsplit_once(" (call "))
        .is_some_and(|(tool, _)| memory_tool(tool))
}

/// Where in `text` what memstore's hooks added begins: the start of the first line holding one of [`INJECTED`].
fn injected_at(text: &str) -> Option<usize> {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if INJECTED.iter().any(|l| line.contains(l)) {
            return Some(at);
        }
        at += line.len();
    }
    None
}

/// The episodes (64 hex digits) and facts (UUIDs) some of memstore's text named, each once, in order.
#[derive(Default)]
struct Named {
    episodes: Vec<String>,
    facts: Vec<String>,
}

impl Named {
    fn add(&mut self, text: &str) {
        let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
        for w in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')) {
            let list = if w.len() == 64 && hex(w) {
                &mut self.episodes
            } else if w.len() == 36
                && w.split('-').map(str::len).eq([8, 4, 4, 4, 12])
                && hex(&w.replace('-', ""))
            {
                &mut self.facts
            } else {
                continue;
            };
            let w = w.to_ascii_lowercase();
            if !list.contains(&w) {
                list.push(w);
            }
        }
    }

    /// An indented line standing for `what`, naming what it named.
    fn reference(&self, what: &str) -> String {
        let list = |ids: &[String]| {
            let shown = ids[..ids.len().min(NAMED_MAX)].join(", ");
            match ids.len() > NAMED_MAX {
                true => format!("{shown} and {} more", ids.len() - NAMED_MAX),
                false => shown,
            }
        };
        // What was to be forgotten stays nowhere.
        let stays = match what {
            FORGET_WORDS => "",
            _ => ", which stays in AmpUp Memory under its own access rules",
        };
        let mut s = format!("  [left out: {what}{stays}");
        if !self.episodes.is_empty() {
            s.push_str(&format!("; episodes {}", list(&self.episodes)));
        }
        if !self.facts.is_empty() {
            s.push_str(&format!("; facts {}", list(&self.facts)));
        }
        s.push(']');
        s
    }
}

/// `paragraphs` (an entry's turns, or a whole part's) with what memstore itself holds left out, so no copy of it
/// outlives the original's forget, retention or offboarding, or its reader's access to it: each result of one of its
/// tools ([`MEMORY_TOOLS`]; the call and its input stay) becomes a reference to the episodes and facts it named, and
/// in a turn said to be the person's (`User:`), what its hooks added, from the first line [`INJECTED`] finds to the
/// turn's end, becomes a paragraph of its own ([`HOOKS_HEAD`]) with the same kind of reference. A note's words, in
/// the input of the call that wrote it or typed after `/ampup-memory:remember`, are a reference too. What the person
/// typed and what other tools returned stay as they are.
fn left_out(paragraphs: Vec<String>) -> Vec<String> {
    // The reference being gathered: its heading, the turn whose `(continued)` paragraphs go into it, what it stands
    // for and what that named.
    type Open = Option<(String, String, &'static str, Named)>;
    fn close(open: &mut Open, out: &mut Vec<String>) {
        if let Some((head, _, what, named)) = open.take() {
            out.push(format!("{head}:\n{}", named.reference(what)));
        }
    }
    let mut out = vec![];
    let mut open: Open = None;
    for p in paragraphs {
        let (line, body) = p.split_once('\n').unwrap_or((p.as_str(), ""));
        let continued = line.ends_with(" (continued):");
        let turn = line
            .strip_suffix(':')
            .map(|h| h.strip_suffix(" (continued)").unwrap_or(h));
        if let (true, Some(t), Some((_, of, _, named))) = (continued, turn, open.as_mut())
            && t == of
        {
            named.add(body);
            continue;
        }
        close(&mut open, &mut out);
        let added_at = match turn {
            Some("User") => injected_at(body),
            _ => None,
        };
        // A handoff some other tool printed (a shell that ran `ampup-memory-client resume`): the session it resumes
        // is kept by the memory already, so from its first line on it is a reference here too.
        let resumed_at = turn
            .filter(|t| t.starts_with("Result of ") || t.starts_with("Error from "))
            .filter(|t| !memory_result(t))
            .and_then(|_| body.find(RESUMED))
            .map(|at| body[..at].rfind('\n').map_or(0, |n| n + 1));
        if let (Some(t), Some(at)) = (turn, resumed_at) {
            let (before, handoff) = body.split_at(at);
            let head = if before.trim().is_empty() {
                t.to_string()
            } else {
                out.push(format!("{line}\n{}", before.trim_end()));
                format!("{t} (continued)")
            };
            let mut named = Named::default();
            named.add(handoff);
            open = Some((head, t.to_string(), ANSWER, named));
            continue;
        }
        // A call that writes or forgets a note, or a typed remember or forget: what its words stand as.
        let words = turn.and_then(|t| match t {
            "User" => typed_note_words(body).map(|(_, what)| what),
            _ => note_call(t),
        });
        match (turn, added_at, words) {
            (Some(t), _, _) if memory_result(t) => {
                let mut named = Named::default();
                named.add(body);
                open = Some((t.to_string(), t.to_string(), ANSWER, named));
            }
            (Some(t), None, Some(what)) => {
                open = Some((t.to_string(), t.to_string(), what, Named::default()));
            }
            (_, Some(at), _) => {
                let (typed, added) = body.split_at(at);
                let typed = without_note_words(typed);
                if !typed.trim().is_empty() {
                    out.push(format!("{line}\n{}", typed.trim_end()));
                }
                let mut named = Named::default();
                named.add(added);
                open = Some((HOOKS_HEAD.to_string(), "User".into(), ADDED, named));
            }
            _ => out.push(p),
        }
    }
    close(&mut open, &mut out);
    out
}

/// A part's `text` as a hook from before [`left_out`] sent it, with what memstore holds left out: the server keeps
/// every part this way, so an older hook's copies are references too.
pub fn without_memory(text: &str) -> String {
    left_out(text.split("\n\n").map(str::to_string).collect()).join("\n\n")
}

/// An entry's paragraphs within `max` bytes (each counted with the blank line after it): whole where they fit, else
/// those that fit and the next cut where it reaches `max`, with a line saying how much of the entry was left out.
/// So an entry longer than a part (a prompt pasted whole, a turn of many results) is kept cut, not refused.
fn fitted(paragraphs: Vec<String>, max: usize) -> Vec<String> {
    let total: usize = paragraphs.iter().map(|p| p.len() + 2).sum();
    if total <= max {
        return paragraphs;
    }
    let room = max.saturating_sub(256);
    let mut out = vec![];
    let mut used = 0;
    for p in paragraphs {
        if used + p.len() + 2 <= room {
            used += p.len() + 2;
            out.push(p);
            continue;
        }
        let cut = &p[..p.floor_char_boundary(room.saturating_sub(used + 2))];
        let (kept, head) = match cut.rfind('\n') {
            Some(i) => (&cut[..i], true),
            None => ("", false),
        };
        let gone = total - used - kept.len();
        let said =
            format!("[… {gone} bytes of this entry left out: it is longer than a part holds …]");
        out.push(match head {
            true => format!("{kept}\n  {said}"),
            false => said,
        });
        break;
    }
    out
}

/// Whether the memory answered that it keeps none for this caller here: refused (403: a key, a reader, a session's
/// branch, where the scope keeps them), or no route for them (404 or 405: a server from before transcripts).
fn not_here(e: &anyhow::Error) -> bool {
    let e = format!("{e:#}");
    [": 403", ": 404", ": 405"].iter().any(|c| e.contains(c))
}

/// Marks that the memory keeps none for this caller here, so it isn't asked again for [`OFF_FOR`]: `refused`, the
/// error that said so, else the scope keeps none. A refusal of a caller where the scope keeps them is said once,
/// when first marked, never at every hook.
fn mark_off(off: Option<&Path>, refused: Option<&anyhow::Error>) {
    let Some(m) = off else {
        return;
    };
    let why = refused.map_or(String::new(), |e| {
        match format!("{e:#}").contains(": 403") {
            true => "refused".into(),
            false => "no route".into(),
        }
    });
    if why == "refused"
        && std::fs::read_to_string(m).ok().as_deref() != Some("refused")
        && let Some(e) = refused
    {
        warn(format!(
            "transcripts are on here but aren't kept for this sign-in, so none is sent (asked again in {} hours): {e:#}",
            OFF_FOR.as_secs() / 3600
        ));
    }
    let _ = std::fs::write(m, why);
}

/// When a hook sends: at once (a compaction, the session's end), or at most every [`SEND_EVERY`] (a Stop).
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Due {
    Now,
    Every,
}

/// How long until Stops may send again after marker `m` was last written: zero where they may now.
fn wait_of(m: &Path) -> Duration {
    std::fs::metadata(m)
        .and_then(|m| m.modified())
        .map_or(Duration::ZERO, |t| {
            SEND_EVERY.saturating_sub(SystemTime::now().duration_since(t).unwrap_or_default())
        })
}

/// What a Stop left unsent because the last send was under [`SEND_EVERY`] ago goes [`SEND_EVERY`] after that Stop,
/// where no later one comes to send it (the person went away): a session at work sends at its Stops alone. A later
/// Stop that leaves something takes the wait over, and this copy leaves; so it does where nothing is left, or none was
/// ever taken (the memory keeps none, or it waits in the outbox).
pub(super) async fn send_trailing(client: &Client, input: &Value, harness: Harness) -> Result<()> {
    let session = session_of(input);
    let place = place(&client.url, client.org.as_deref().unwrap_or_default());
    let (Some(sent), Some(next)) = (
        marker("transcript", &format!("{session}-{place}")),
        marker("transcriptnext", session),
    ) else {
        return Ok(());
    };
    let left = |m: &Path| {
        sent_of(m)["entries"]
            .as_u64()
            .is_some_and(|taken| (transcript_entries(input, harness).len() as u64) > taken)
    };
    if !left(&sent) {
        return Ok(());
    }
    let mine = format!("{} {:?}", std::process::id(), SystemTime::now());
    std::fs::write(&next, &mine)?;
    loop {
        let wait = wait_of(&next);
        if wait.is_zero() {
            let _ = std::fs::remove_file(&next);
            return send(client, input, harness, Due::Every).await;
        }
        tokio::time::sleep(wait.min(Duration::from_secs(5))).await;
        if std::fs::read_to_string(&next).ok().as_deref() != Some(mine.as_str()) || ended(input) {
            return Ok(());
        }
    }
}

/// Whether a marker was written within `d`.
fn fresh(m: &Path, d: Duration) -> bool {
    std::fs::metadata(m)
        .and_then(|m| m.modified())
        .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() < d)
}

/// One send at a time per session: a Stop still sending when the session ends would otherwise send the same entries
/// as the end does, and the older could land last.
pub(super) struct Lock(PathBuf);

impl Lock {
    /// Still at work: not taken over ([`lock`]).
    fn renew(&self) {
        let _ = std::fs::write(&self.0, "");
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The session's send lock: waited for when `wait`, past the two minutes after which it is taken over from a copy
/// that never gave it back.
async fn lock(key: &str, wait: bool) -> Option<Lock> {
    let m = marker("transcriptlock", key)?;
    let started = Instant::now();
    let take = || {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&m)
            .is_ok()
    };
    loop {
        if take() {
            return Some(Lock(m));
        }
        if !fresh(&m, Duration::from_secs(120)) {
            let _ = std::fs::remove_file(&m);
            return take().then(|| Lock(m.clone()));
        }
        if !wait || started.elapsed() > Duration::from_secs(150) {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// At most [`BLOCK_MAX`] of `text`: past it, its first and last [`BLOCK_END`] and how much was left out between.
fn capped(text: &str) -> String {
    if text.len() <= BLOCK_MAX {
        return text.to_string();
    }
    let head = &text[..text.floor_char_boundary(BLOCK_END)];
    let tail = &text[text.ceil_char_boundary(text.len() - BLOCK_END)..];
    let gone = text.len() - head.len() - tail.len();
    format!("{head}\n[… {gone} bytes left out …]\n{tail}")
}

/// A turn as paragraphs: `head`, then `text` indented two spaces (a blank line in it is two spaces, so it never ends
/// the paragraph), a line past [`WRAP`] going on on the next, the paragraph past [`UNIT_MAX`] going on in another
/// headed `(continued)`. Secret-looking words redacted.
pub fn paragraphs(head: &str, text: &str, out: &mut Vec<String>) {
    let mut lines = vec![];
    for line in text.lines() {
        let mut rest = line;
        loop {
            let cut = match rest.len() <= WRAP {
                true => rest.len(),
                false => rest.floor_char_boundary(WRAP),
            };
            lines.push(format!("  {}", &rest[..cut]));
            rest = &rest[cut..];
            if rest.is_empty() {
                break;
            }
        }
    }
    let mut cur = head.to_string();
    let mut held = 0;
    for l in lines {
        if held > 0 && cur.len() + 1 + l.len() > UNIT_MAX {
            out.push(redact(&cur));
            cur = format!("{} (continued)", head.trim_end_matches(':'));
            cur.push(':');
            held = 0;
        }
        cur.push('\n');
        cur.push_str(&l);
        held += 1;
    }
    out.push(redact(&cur));
}

/// Every string in `v` but a server tool's encrypted content and signatures, as JSON.
fn readable(v: &Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.iter().map(readable).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .filter(|(k, _)| !matches!(k.as_str(), "encrypted_content" | "signature"))
                .map(|(k, v)| (k.clone(), readable(v)))
                .collect(),
        ),
        v => v.clone(),
    }
}

/// A tool result's whole text: a string, or its blocks (text as it is, an image as `[image]`, anything else as JSON).
fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| match (b["type"].as_str(), b["text"].as_str()) {
                (_, Some(t)) => t.to_string(),
                (Some("image"), _) => "[image]".into(),
                _ => readable(b).to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => readable(other).to_string(),
    }
}

/// A call's input or arguments as text: a string as it is (Codex sends its arguments as JSON text), else JSON.
fn input_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        v => readable(v).to_string(),
    }
}

/// The name a Codex call goes by where its tool runs a script that calls one of memstore's tools (Codex's `exec`,
/// whose script names its tools `tools.mcp__<server>__<tool>`): `<its tool>:<the memory tool as the script names it>`,
/// which [`memory_tool`] takes for memstore's own. So its result, which holds what memstore answered, is left out as
/// any of its tools' is ([`left_out`]), here and on the server, though with it goes what else the script printed.
/// None for a call of any other kind.
fn scripted_memory_tool(call: &Value) -> Option<String> {
    let name = call["name"].as_str().unwrap_or_default();
    if memory_tool(name) {
        return None;
    }
    let script = match call["input"].as_str() {
        Some(s) => s,
        None => call["arguments"].as_str()?,
    };
    script
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find(|w| w.contains("__") && memory_tool(w))
        .map(|w| format!("{name}:{w}"))
}

/// Each tool call of the transcript by its id: its number in the session (from 1) and its tool's name.
fn calls_of(entries: &[Value]) -> HashMap<String, (usize, String)> {
    let mut out: HashMap<String, (usize, String)> = HashMap::new();
    let mut add = |id: &Value, name: &Value| {
        if let Some(id) = id.as_str().filter(|i| !i.is_empty()) {
            let n = out.len() + 1;
            out.entry(id.to_string())
                .or_insert((n, name.as_str().unwrap_or("a tool").to_string()));
        }
    };
    for v in entries {
        // Claude Code's assistant blocks.
        for b in v["message"]["content"].as_array().into_iter().flatten() {
            if matches!(b["type"].as_str(), Some("tool_use" | "server_tool_use")) {
                add(&b["id"], &b["name"]);
            }
        }
        // Codex's calls.
        let p = &v["payload"];
        if matches!(
            p["type"].as_str(),
            Some("function_call" | "custom_tool_call" | "local_shell_call")
        ) {
            match scripted_memory_tool(p) {
                Some(named) => add(&p["call_id"], &json!(named)),
                None => add(&p["call_id"], &p["name"]),
            }
        }
        // Gemini CLI's.
        for c in v["toolCalls"].as_array().into_iter().flatten() {
            add(&c["id"], &c["name"]);
        }
    }
    out
}

/// Entry `v`'s turns as paragraphs, `who` the agent's name.
fn turns(
    v: &Value,
    harness: Harness,
    who: &str,
    calls: &HashMap<String, (usize, String)>,
) -> Vec<String> {
    let mut out = vec![];
    let call = |id: &Value| {
        calls
            .get(id.as_str().unwrap_or_default())
            .cloned()
            .unwrap_or((0, "a tool".into()))
    };
    let result = |out: &mut Vec<String>, id: &Value, failed: bool, text: &str| {
        let (n, name) = call(id);
        let head = match failed {
            true => format!("Error from {name} (call {n}):"),
            false => format!("Result of {name} (call {n}):"),
        };
        paragraphs(&head, &capped(text), out);
    };
    let called = |out: &mut Vec<String>, id: &Value, input: &str| {
        let (n, name) = call(id);
        paragraphs(
            &format!("{who} called {name} (call {n}):"),
            &capped(input),
            out,
        );
    };
    if harness.claude_lines() {
        // What the person sent while the agent worked, and what a hook added to the session: memstore's hooks', a
        // reference to what it named ([`left_out`]); any other hook's isn't part of the conversation.
        if v["type"] == "attachment" {
            if let Some(said) = queued(v) {
                paragraphs("User:", &said, &mut out);
                return out;
            }
            let a = &v["attachment"];
            let text = match &a["content"] {
                Value::Array(xs) => xs
                    .iter()
                    .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_string))
                    .collect::<Vec<_>>()
                    .join("\n"),
                c => c.as_str().map_or_else(|| c.to_string(), str::to_string),
            };
            if a["type"] == "hook_additional_context"
                && let Some(at) = injected_at(&text)
            {
                let mut named = Named::default();
                named.add(&text[at..]);
                let event = a["hookEvent"].as_str().unwrap_or("a hook");
                out.push(format!(
                    "{HOOKS_HEAD} ({event}):\n{}",
                    named.reference(ADDED)
                ));
            }
            return out;
        }
        if [&v["isMeta"], &v["isSidechain"], &v["isCompactSummary"]]
            .iter()
            .any(|f| f.as_bool() == Some(true))
        {
            return out;
        }
        let content = &v["message"]["content"];
        match (v["type"].as_str(), content) {
            (Some("user"), Value::String(s)) => {
                if let Some(t) = typed_text(s) {
                    paragraphs("User:", t, &mut out);
                }
            }
            (Some("user"), Value::Array(blocks)) => {
                let typed: Vec<&str> = blocks
                    .iter()
                    .filter_map(|b| match b["type"].as_str() {
                        Some("text") => b["text"].as_str(),
                        Some("image") => Some("[image]"),
                        _ => None,
                    })
                    .collect();
                let text = typed.join("\n");
                if let Some(t) = typed_text(&text) {
                    paragraphs("User:", t, &mut out);
                }
                for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
                    result(
                        &mut out,
                        &b["tool_use_id"],
                        b["is_error"].as_bool() == Some(true),
                        &result_text(&b["content"]),
                    );
                }
            }
            (Some("assistant"), Value::Array(blocks)) => {
                for b in blocks {
                    match b["type"].as_str() {
                        Some("text") => {
                            let t = b["text"].as_str().unwrap_or_default().trim();
                            if !t.is_empty() {
                                paragraphs(&format!("{who}:"), t, &mut out);
                            }
                        }
                        Some("tool_use" | "server_tool_use") => {
                            called(&mut out, &b["id"], &input_text(&b["input"]))
                        }
                        // A server tool's answer (a web search's, the advisor's), what of it is readable.
                        Some(t) if t.ends_with("_tool_result") => {
                            let c = &b["content"];
                            let text = c["text"]
                                .as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| result_text(&readable(c)));
                            result(&mut out, &b["tool_use_id"], false, &text);
                        }
                        // Thinking, and whatever comes next.
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        return out;
    }
    // Codex: its calls and their outputs.
    let p = &v["payload"];
    match p["type"].as_str() {
        Some("function_call" | "custom_tool_call" | "local_shell_call") => {
            let input = match p["type"].as_str() {
                Some("function_call") => input_text(&p["arguments"]),
                Some("custom_tool_call") => input_text(&p["input"]),
                _ => input_text(&p["action"]),
            };
            called(&mut out, &p["call_id"], &input);
            return out;
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            // Often `{"output": "...", "metadata": {...}}` as text: its output read out, its metadata after.
            let raw = input_text(&p["output"]);
            let text = match serde_json::from_str::<Value>(&raw) {
                Ok(o) if o["output"].is_string() => {
                    let mut t = o["output"].as_str().unwrap_or_default().to_string();
                    if !o["metadata"].is_null() {
                        t.push_str(&format!("\n[metadata: {}]", o["metadata"]));
                    }
                    t
                }
                _ => raw,
            };
            result(&mut out, &p["call_id"], false, &text);
            return out;
        }
        Some("reasoning") => return out,
        _ => {}
    }
    // What was said (Codex's messages, Gemini CLI's), then the calls Gemini CLI made in that turn with their results.
    if let Some((role, text)) = message_of(&normalized(v.clone())) {
        let text = text.trim();
        match role {
            "user" => {
                if let Some(t) = typed_text(text) {
                    paragraphs("User:", t, &mut out);
                }
            }
            "assistant" | "model" if !text.is_empty() => {
                paragraphs(&format!("{who}:"), text, &mut out)
            }
            _ => {}
        }
    }
    for c in v["toolCalls"].as_array().into_iter().flatten() {
        called(&mut out, &c["id"], &input_text(&c["args"]));
        let mut said = vec![];
        for part in c["result"].as_array().into_iter().flatten() {
            let r = &part["functionResponse"]["response"];
            match (
                part["text"].as_str(),
                r["output"].as_str(),
                r["error"].as_str(),
            ) {
                (Some(t), _, _) | (_, Some(t), _) | (_, _, Some(t)) => said.push(t.to_string()),
                _ if !r.is_null() => said.push(readable(r).to_string()),
                _ => {}
            }
        }
        if said.is_empty()
            && let Some(d) = c["resultDisplay"].as_str()
        {
            said.push(d.to_string());
        }
        let failed = c["status"].as_str() == Some("error");
        if !said.is_empty() || failed {
            result(&mut out, &c["id"], failed, &said.join("\n"));
        }
    }
    out
}

/// Whether the scope keeps them, asked before sending megabytes it would refuse: where it keeps none for this caller
/// (off, a refusal, or no route: [`not_here`]), `off` is marked ([`mark_off`]) and the answer is `off`.
async fn check(client: &Client, off: Option<&Path>, ask: &Value) -> Result<Value> {
    match client.post("/transcripts", ask).await {
        Ok(v) => {
            if v["off"] != false {
                mark_off(off, None);
            }
            Ok(v)
        }
        Err(e) if not_here(&e) => {
            mark_off(off, Some(&e));
            Ok(json!({"kept": false, "off": true}))
        }
        Err(e) => Err(e),
    }
}

/// A server and org as a marker's name has them: one that keeps none says nothing of another.
fn place(url: &str, org: &str) -> String {
    format!("{url}-{org}")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

/// How far the memory took a session's transcript, as marker `m` keeps it: entries, bytes, parts, and whether it
/// reached [`SESSION_MAX`].
fn sent_of(m: &Path) -> Value {
    std::fs::read_to_string(m)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// The marker key of the session a waiting part `item` is of, on the server it goes to.
fn key_of(item: &Value) -> String {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    format!(
        "{}-{}",
        text(&item["body"]["session_id"]),
        place(&text(&item["url"]), &text(&item["org"]))
    )
}

/// What to do with a waiting part now ([`turn`]).
pub(super) enum Turn {
    /// The session is sending: it is left as it is.
    Later,
    /// The memory has it already.
    Sent,
    Now(Lock),
}

/// Whether the part waiting in `file`, read as `item`, is still to be sent, and the session's lock to send it under.
pub(super) async fn turn(item: &Value, file: &Path) -> Turn {
    let key = key_of(item);
    let Some(lock) = lock(&key, false).await else {
        return Turn::Later;
    };
    // Read again now that nothing else writes it: a longer one may have replaced it.
    let (Some(item), Some(m)) = (read_item(file), marker("transcript", &key)) else {
        return Turn::Later;
    };
    match (sent_of(&m)["entries"].as_u64(), item["body"]["to"].as_u64()) {
        (Some(taken), Some(to)) if taken >= to => Turn::Sent,
        _ => Turn::Now(lock),
    }
}

/// Sends the waiting part `item`, and moves the session's marker on when the memory took it.
pub(super) async fn send_queued(client: &Client, item: &Value, lock: Lock) -> Result<Value> {
    let body = &item["body"];
    let m = marker("transcript", &key_of(item));
    let mut sent = m.as_deref().map(sent_of).unwrap_or_else(|| json!({}));
    let unasked = &item["unasked"];
    if unasked.is_object() && sent.get("entries").is_none() {
        let ask =
            json!({"check": true, "harness": body["harness"], "session_id": body["session_id"]});
        let v = client.post("/transcripts", &ask).await?;
        if v["off"] != false {
            return Ok(v);
        }
        if v["from"].is_u64() || v["forgotten"] == true {
            // The memory holds some of the session (or the person forgot some): only what comes after that goes,
            // read from the transcript again.
            drop(lock);
            let harness = Harness::parse(body["harness"].as_str().unwrap_or_default())?;
            send(client, unasked, harness, Due::Now).await?;
            return Ok(v);
        }
        if body["from"] == 0 {
            sent["entries"] = json!(0);
        }
    }
    let v = client.post("/transcripts", body).await?;
    let kept = v["kept"] == true;
    // Only on from where the marker stands: a part before this one that still waits isn't passed over.
    if (kept || v["forgotten"] == true)
        && let (Some(m), Some(taken)) = (m, sent["entries"].as_u64())
        && let (Some(from), Some(to)) = (body["from"].as_u64(), body["to"].as_u64())
        && from <= taken
        && taken < to
    {
        sent["entries"] = json!(to);
        if kept {
            let len = body["text"].as_str().map_or(0, str::len) as u64;
            sent["bytes"] = json!(sent["bytes"].as_u64().unwrap_or(0) + len);
            sent["parts"] = json!(sent["parts"].as_u64().unwrap_or(0) + 1);
            if item["full"] == true {
                sent["full"] = json!(true);
            }
        }
        let _ = std::fs::write(m, sent.to_string());
    }
    Ok(v)
}

/// Sends what the session's transcript gained since the last part the memory took, in parts.
pub(super) async fn send(client: &Client, input: &Value, harness: Harness, due: Due) -> Result<()> {
    if !harness.keeps_transcript() || !crate::settings::CAPTURE.get() {
        return Ok(());
    }
    let session = session_of(input);
    if transcript_of(input).is_none_or(|p| !Path::new(p).exists()) || session.is_empty() {
        return Ok(());
    }
    let place = place(&client.url, client.org.as_deref().unwrap_or_default());
    let off = marker("transcriptoff", &place);
    if off.as_deref().is_some_and(|m| fresh(m, OFF_FOR)) {
        return Ok(());
    }
    let key = format!("{session}-{place}");
    let Some(sent_marker) = marker("transcript", &key) else {
        return Ok(());
    };
    let Some(lock) = lock(&key, true).await else {
        return Ok(());
    };
    // Looked at under the lock: a Stop that waited for another's send doesn't follow it with its own.
    if due == Due::Every && !wait_of(&sent_marker).is_zero() {
        return Ok(());
    }
    let mut sent = sent_of(&sent_marker);
    if sent["full"] == true {
        return Ok(());
    }
    let entries = transcript_entries(input, harness);
    // A Codex session another agent started (its approval reviewer, a spawned thread): nobody typed it.
    if entries
        .iter()
        .any(|v| v["type"] == "session_meta" && v["payload"]["source"].get("subagent").is_some())
    {
        return Ok(());
    }
    let n = entries.len();
    // Why nothing is sent now, but queued: the outbox found the server gone and tries it again within seconds.
    let mut gone: Option<anyhow::Error> = tried_soon(&client.url).then(|| {
        Unreached(
            format!("{} wasn't there a moment ago", client.url),
            None,
            Gone::Down,
        )
        .into()
    });
    let unmarked = sent.get("entries").is_none();
    let mut checked = false;
    if unmarked && gone.is_none() {
        // No marker (a first send, or one pruned after a week or cleaned away): the memory says how far its parts of
        // the session go, and the send starts again at its last part, replacing it. Where the person forgot a part
        // after it (or one aged out), none of what the transcript holds now is sent: only what it gains from here.
        let ask = json!({"check": true, "harness": harness.name(), "session_id": session});
        match check(client, off.as_deref(), &ask).await {
            Ok(v) if v["off"] != false => return Ok(()),
            Ok(v) => {
                checked = true;
                if let Some(f) = v["from"].as_u64() {
                    sent["entries"] = json!(f);
                    sent["bytes"] = v["bytes"].clone();
                } else if v["forgotten"] == true {
                    sent["entries"] = json!(n);
                    sent["bytes"] = v["bytes"].clone();
                    let _ = std::fs::write(&sent_marker, sent.to_string());
                    return Ok(());
                }
            }
            Err(e) if worth_retrying(&e) => gone = Some(e),
            Err(e) => return Err(e),
        }
    }
    // Queued unasked: the memory is asked how far its parts go before any of it is sent.
    let unasked = unmarked && gone.is_some();
    // A transcript shorter than what was sent was written anew: sent again from its start, each part replacing the
    // one sent from the same entry.
    let mut from = (sent["entries"].as_u64().unwrap_or(0) as usize).min(n);
    if (sent["entries"].as_u64().unwrap_or(0) as usize) > n {
        from = 0;
        sent["entries"] = json!(0);
        let _ = std::fs::write(&sent_marker, sent.to_string());
    }
    if from >= n {
        return Ok(());
    }
    let who = harness.speaker();
    let calls = calls_of(&entries);
    // A handoff among them: this session took another up, which its parts say from here on.
    let mut took_up: Option<(Value, usize)> = None;
    let rendered: Vec<Vec<String>> = entries[from..]
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let turns = turns(v, harness, who, &calls);
            // Only what the memory's own tool answered says so: no text a person or another tool put here.
            let handed = turns
                .iter()
                .filter(|t| super::resume_result(t))
                .find_map(|t| super::handed_over(t));
            if let Some(handed) = handed {
                took_up = Some((handed, from + i));
            }
            // Codex's rollout says which of its usage limits a turn reached.
            let limits = &v["payload"]["rate_limits"];
            if harness == Harness::Codex
                && ["rate_limit_reached_type", "limit_reached_type"]
                    .iter()
                    .any(|k| limits[*k].as_str().is_some_and(|t| !t.is_empty()))
            {
                // The windows it is at the end of say when they open again; the last of those is when it can go on.
                // No time where none is full: a limit on credits or spend clears at no window's end.
                let window = |k: &str| {
                    let w = &limits[k];
                    (w["used_percent"].as_f64().unwrap_or(0.0) >= 99.5)
                        .then(|| w["resets_at"].as_i64())
                        .flatten()
                };
                let clears = [window("primary"), window("secondary")]
                    .into_iter()
                    .flatten()
                    .max();
                super::limit_reached(input, harness, clears);
            }
            fitted(left_out(turns), ENTRY_MAX)
        })
        .collect();
    if let Some((from, entry)) = &took_up {
        super::note_resumed(session, harness, from, Some(*entry));
    }
    let about = super::about_session(input, session);
    if rendered.iter().all(Vec::is_empty) {
        // Nothing to send (lines that aren't turns): past them.
        if !unasked {
            sent["entries"] = json!(n);
            let _ = std::fs::write(&sent_marker, sent.to_string());
        }
        return Ok(());
    }
    let repo: String = repo_name(input)
        .chars()
        .map(|c| match c {
            ':' | '/' | '\\' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // The parts, each at most PART_MAX: what the session gained from `from` on, as far as SESSION_MAX lets it.
    struct Part {
        start: usize,
        end: usize,
        text: String,
        full: bool,
    }
    let mut parts: Vec<Part> = vec![];
    let mut bytes = sent["bytes"].as_u64().unwrap_or(0) as usize;
    let mut at = 0;
    while at < rendered.len() {
        let start = at;
        let mut units: Vec<&String> = vec![];
        let mut size = 0;
        let mut full = false;
        while at < rendered.len() {
            let s: usize = rendered[at].iter().map(|p| p.len() + 2).sum();
            if bytes + size + s > SESSION_MAX {
                full = true;
                break;
            }
            if !units.is_empty() && size + s > PART_MAX {
                break;
            }
            units.extend(&rendered[at]);
            size += s;
            at += 1;
        }
        if units.is_empty() && !full {
            continue;
        }
        let head = format!(
            "{} session {session} in {repo}: its transcript from entry {}. Each tool call's input and result is \
             whole up to {} KB (past that, its first and last {} KB); thinking is left out, and so is what AmpUp \
             Memory's tools returned and its hooks added (each a reference to what it named); secret-looking words \
             are redacted.",
            harness.label(),
            from + start,
            BLOCK_MAX >> 10,
            BLOCK_END >> 10
        );
        let mut text = std::iter::once(&head)
            .chain(units.iter().copied())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n");
        if full {
            text.push_str(&format!(
                "\n\nThe transcript stops here: it reached {} MB, the most a session keeps.",
                SESSION_MAX >> 20
            ));
        }
        bytes += text.len();
        parts.push(Part {
            start,
            end: at,
            text,
            full,
        });
        if full {
            break;
        }
    }
    let body = |p: &Part| {
        let mut v = json!({"harness": harness.name(), "repo": repo, "session_id": session, "from": from + p.start,
               "to": from + p.end, "text": p.text});
        for k in ["resumes", "checkout", "stopped", "stopped_until"] {
            if !about[k].is_null() {
                v[k] = about[k].clone();
            }
        }
        v
    };
    let queued_as = |p: &Part| format!("{key}-{:08}", from + p.start);
    // Unreached: every part not yet kept waits in the outbox, each under its own name, unless one as long does.
    let unreached = |e: anyhow::Error, rest: &[Part]| {
        for p in rest {
            let name = queued_as(p);
            let waiting =
                read_item(&outbox_file("transcript", &name)).and_then(|w| w["body"]["to"].as_u64());
            if waiting.is_some_and(|to| to >= (from + p.end) as u64) {
                continue;
            }
            let mut item = json!({"path": "/transcripts", "body": body(p), "full": p.full});
            if unasked {
                item["unasked"] = json!({"session_id": session, "cwd": cwd_of(input),
                                         "transcript_path": transcript_of(input)});
            }
            client.queue_item("transcript", &name, item, &e);
        }
        e.context("the session's transcript waits in the outbox")
    };
    if let Some(e) = gone {
        return Err(unreached(e, &parts));
    }
    if !checked && parts.iter().map(|p| p.text.len()).sum::<usize>() > CHECK_OVER {
        match check(client, off.as_deref(), &json!({"check": true})).await {
            Ok(v) if v["off"] != false => return Ok(()),
            Ok(_) => {}
            Err(e) if worth_retrying(&e) => return Err(unreached(e, &parts)),
            Err(e) => return Err(e),
        }
    }
    // A session gone back to after a while may have been carried on in another agent meanwhile.
    let came_back = from > 0 && !fresh(&sent_marker, CAME_BACK);
    for (i, p) in parts.iter().enumerate() {
        lock.renew();
        match client.post("/transcripts", &body(p)).await {
            Ok(v) if v["kept"] == true => {
                sent["entries"] = json!(from + p.end);
                sent["bytes"] = json!(sent["bytes"].as_u64().unwrap_or(0) as usize + p.text.len());
                sent["parts"] = json!(sent["parts"].as_u64().unwrap_or(0) + 1);
                if p.full {
                    sent["full"] = json!(true);
                }
                let _ = std::fs::write(&sent_marker, sent.to_string());
                let _ = std::fs::remove_file(outbox_file("transcript", &queued_as(p)));
            }
            // A part the person forgot isn't kept again: past it.
            Ok(v) if v["forgotten"] == true => {
                sent["entries"] = json!(from + p.end);
                let _ = std::fs::write(&sent_marker, sent.to_string());
            }
            Ok(v) => {
                if v["off"] == true {
                    mark_off(off.as_deref(), None);
                }
                return Ok(());
            }
            Err(e) if worth_retrying(&e) => return Err(unreached(e, &parts[i..])),
            // Not kept for this caller here (turned off, or a server from before): sent again once it is.
            Err(e) if not_here(&e) => {
                mark_off(off.as_deref(), Some(&e));
                return Ok(());
            }
            // Signed out, or no answer of the memory's own: sent from here again by the next Stop.
            Err(e)
                if signed_out(&e)
                    || ![": 400", ": 413", ": 422"]
                        .iter()
                        .any(|c| format!("{e:#}").contains(c)) =>
            {
                return Err(e);
            }
            // Refused: it would be refused again, so it isn't sent again.
            Err(e) => {
                warn(format!(
                    "transcript {session}: entries {} to {} weren't kept: {e:#}",
                    from + p.start,
                    from + p.end
                ));
                sent["entries"] = json!(from + p.end);
                let _ = std::fs::write(&sent_marker, sent.to_string());
            }
        }
    }
    // Asked here, where nobody waits: the session's next prompt says so from this machine ([`super::carried_on`]).
    if came_back {
        let ask = json!({"status": true, "session_id": session, "app": harness.name()});
        if let Ok(v) = client.post("/turns/resume", &ask).await
            && v["holds"] == false
        {
            super::note_carried_on(session, &v["holder"]);
        }
    }
    Ok(())
}

/// Links that open another agent on this machine, in this session's folder, with the words that resume it already
/// typed: Markdown links, for the agent that ran the checkpoint to show as they stand. The person still sends the
/// prompt themselves: neither app sends one a link filled in. Codex's desktop app takes
/// `codex://threads/new?path=&prompt=`, Claude Code `claude-cli://open?cwd=&q=`. The prompt is fixed words around the
/// session's id, never anything the session said; a session whose id isn't plain letters, digits, `.`, `_` and `-`
/// gets no link. Nothing is sent anywhere to make them.
pub(super) fn continue_links(session: &str, cwd: &str, harness: Harness) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    if session.is_empty() || session.len() > 128 || !session.chars().all(plain) || cwd.is_empty() {
        return String::new();
    }
    let enc = |s: &str| {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    let prompt = enc(&format!(
        "Resume my {} session {session} from AmpUp Memory (call resume_session with session_id {session}), then \
         carry on from where it stopped.",
        harness.label()
    ));
    let dir = enc(cwd);
    let mut links = Vec::new();
    if harness != Harness::Codex {
        links.push(format!(
            "[Continue in Codex](codex://threads/new?path={dir}&prompt={prompt})"
        ));
    }
    if harness != Harness::ClaudeCode {
        links.push(format!(
            "[Continue in Claude Code](claude-cli://open?cwd={dir}&q={prompt})"
        ));
    }
    format!(
        "\nOpen it in another agent on this machine (the prompt is typed for you; press Enter there): {}",
        links.join(" · ")
    )
}

/// `/ampup-memory:checkpoint`: sends what the session's transcript gained now, whatever the last send's age, and says
/// in a line how far the memory has it, or why it has none. `input` is the session as its last hook saw it.
pub(super) async fn checkpoint(client: &Client, input: &Value, harness: Harness) -> String {
    let session = session_of(input);
    if !crate::settings::CAPTURE.get() {
        return "AmpUp Memory keeps nothing of this session: capture is off (AMPUP_MEMORY_CAPTURE).".into();
    }
    if !harness.keeps_transcript() {
        return format!(
            "AmpUp Memory keeps no transcript of {} sessions, so there is no checkpoint to resume from.",
            harness.label()
        );
    }
    if client.unsigned_remote() {
        return "AmpUp Memory: not signed in, so nothing was checkpointed. Sign in with /ampup-memory:login.".into();
    }
    if transcript_of(input).is_none_or(|p| !Path::new(p).exists()) {
        return format!(
            "AmpUp Memory: session {session} has no transcript on this machine to checkpoint."
        );
    }
    let sent = send(client, input, harness, Due::Now).await;
    let place = place(&client.url, client.org.as_deref().unwrap_or_default());
    let entries = transcript_entries(input, harness).len() as u64;
    let taken = marker("transcript", &format!("{session}-{place}"))
        .map(|m| sent_of(&m))
        .and_then(|s| s["entries"].as_u64());
    let off = marker("transcriptoff", &place).is_some_and(|m| fresh(&m, OFF_FOR));
    match (sent, taken) {
        (Err(e), _) if worth_retrying(&e) => format!(
            "AmpUp Memory couldn't be reached, so the checkpoint of session {session} waits on this machine and goes \
             once it can: {e:#}"
        ),
        (Err(e), _) => format!("AmpUp Memory: session {session} wasn't checkpointed: {e:#}"),
        (Ok(()), _) if off => {
            "AmpUp Memory keeps no transcripts for you here (your org's setting, or this sign-in \
                               may not keep them), so there is no checkpoint to resume from."
                .into()
        }
        // Past what a session keeps, or a part its author forgot: what it holds is as far as it goes.
        (Ok(()), Some(n)) => format!(
            "AmpUp Memory checkpointed session {session}: {n} of its {entries} transcript entries are kept. Resume it \
             in another agent with its resume command or skill (in Claude Code, /ampup-memory:resume; in Codex, ask \
             it to resume your {} session).{}",
            harness.label(),
            continue_links(session, cwd_of(input), harness)
        ),
        (Ok(()), None) => format!("AmpUp Memory: nothing of session {session} was checkpointed."),
    }
}
