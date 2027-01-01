//! Session transcripts: what a coding agent session actually ran and saw, kept for its author and their org's admins.
//!
//! A session's note (`<harness>:<repo>:<session>`) holds what was asked, what the agent said and the files it
//! changed; its end's trace holds each tool call with the start of its result. Neither keeps what the tools
//! returned, which is what a later pass checks a note against. Where the scope keeps transcripts
//! (`Settings::transcripts`, else the server's `AMPUP_MEMORY_TRANSCRIPTS`; on by default), the plugin's hooks
//! (`memstore_client::hook`) send each session's transcript as it grows, in parts: `POST /transcripts {harness,
//! repo, session_id, from, text}` (and, of the session itself, `resumes`, `checkout` and `stopped`: [`about`]), `text` the entries the transcript gained from entry `from` on (prompts, answers,
//! each tool call with its input and its result; never thinking), secret-looking words redacted on the machine and
//! again here. `{check: true}` asks whether the scope keeps them and how far the caller's parts of a session go.
//! Where the scope keeps none, the route says so to any caller ([`kept_in`]); only where it keeps them is a caller
//! who may not keep one (a key, a reader, a session's branch) refused.
//!
//! What memstore itself holds is never copied into one: its tools' answers and the context its hooks added are left
//! out, each replaced by a reference to the episodes and facts it named (`memstore_client::hook::without_memory`, on
//! the machine and again here), so nothing outlives the original's forget, retention or offboarding, or its
//! reader's access to it.
//!
//! Each part is an episode of its author's own, which the memory's reads give them alone: source
//! `<signature>memstore:transcript:<harness>:<repo>:<session>` (what follows `memstore:transcript:` is the session
//! note's own source, and no note may take a `memstore:` source), a version of document
//! `transcripts/<harness>/<session>/<from, 8 digits>`, so a session's parts list in order under
//! `transcripts/<harness>/<session>/` and a part sent again from the same entry replaces the one before it for
//! readers. Its body is running text, one turn to a paragraph, so `get_episode` reads it a page of turns at a time.
//! It is left out of passage search, extraction, a person's profile and the notes a session starts with, and
//! nothing that reads for the team reads it. The org's admins (and the operator) read their members' through `/admin`
//! alone, never with a key: `transcripts` lists them ([`list`]), `transcript` reads one's text a page at a time
//! ([`read`]), and `conversation` with `full` reads the one a logged session ran in ([`of_session`]: its harness and
//! the harness's id for the conversation, `thread`). Each such read is a `read` row in the org's audit naming whose
//! transcript it was (`audit::TRANSCRIPT_READS`). An org keeps them from its admins with `transcripts_admins` (or
//! `activity`) false. They read a part as its author does: the newest version, none of a part forgotten or aged
//! out. Forgetting it (`forget_memory`), a retention policy (one of its own,
//! `memstore:transcript:=30d`, keeps transcripts alone 30 days), offboarding its author and deleting the org remove
//! it as any of their episodes, and the operator's export leaves out what was forgotten; forgetting one version of a
//! part forgets every version of it ([`forgotten`]), and a part its author forgot, or that aged out, is never kept
//! again: sent again from the same entry it is refused, and a hook that lost its marker sends only what comes after
//! it ([`held`]). A part whose sender says how far it goes (`to`, the entry after its last) ends with a line saying so
//! ([`ending`]), and one that comes late (a hook's retry), reaching no further than the one kept from the same entry,
//! doesn't replace it: the answer's `to` says how far the memory has it.
//!
//! An org made for people to publish their traces in (`Settings::open_traces`, the operator's to turn on) also lets
//! each of its members read every member's: [`open_list`] and [`open_read`], through `/browse`. Read only, without
//! whose each is, and with email addresses and home directories' names masked ([`unnamed`]). What a trace says may
//! still tell who wrote it. Its author takes a whole one back with `/forget {trace}` ([`own_parts`]).
//!
//! An org whose `pii` setting is on has personal identifiers replaced in it, as in all it stores.

use std::collections::HashSet;

use anyhow::Result;
use serde_json::{Value, json};

use crate::held_titles::TRACES;
use crate::{Episode, MAIN, Principal, Scope, Store};

/// What a transcript's source holds after its signature, before the session note's own source.
pub const SOURCE: &str = crate::TRANSCRIPT_SOURCE;
/// Where a transcript's parts are kept in versions: `transcripts/<harness>/<session>/<from>`.
pub const PREFIX: &str = "transcripts/";
/// Where the messages appended to a session ([`crate::turns_append`]) stand after its parts, past any entry a part may
/// start at: their block from number `n` on is at `APPENDED + n` ([`parsed`]).
pub(crate) const APPENDED: u64 = 9_000_000_000;
/// The harnesses whose transcripts the hooks read tool calls from.
pub(crate) const HARNESSES: [&str; 11] = [
    "claude-code",
    "codex",
    "gemini",
    "droid",
    "qwen",
    "hermes",
    "cline",
    "opencode",
    "amp",
    "kilo",
    "antigravity",
];
/// Longest part kept, in bytes (the hooks send at most 2 MB).
const MAX_TEXT: usize = 4 << 20;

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

pub(crate) fn refuse(m: impl Into<String>) -> anyhow::Error {
    Refused(m.into()).into()
}

/// The author of a session transcript's part, from its source (`mcp:remember_memory:<author>:memstore:transcript:…`):
/// a service key's `key:<org>/<name>`, else everything up to the next `:`. None for any other source.
pub fn author_of(source: &str) -> Option<&str> {
    crate::transcript_source(source).map(|(author, _)| author)
}

/// Whether `source` is a session transcript's.
pub fn is_transcript(source: &str) -> bool {
    author_of(source).is_some()
}

/// Which of the episodes `ids` are parts of `author`'s transcripts, by the sources their rows hold: a forgotten
/// part's ACL no longer names its author, its source still does. Only the rows of `ids` are read.
async fn theirs(
    store: &Store,
    session: &crate::Session,
    author: &str,
    ids: &[&str],
) -> Result<HashSet<String>> {
    session
        .sourced_by(store, ids, |s| author_of(s) == Some(author))
        .await
}

/// Every version of document `key` there is, whoever may read it, newest first.
fn versions<'a>(vis: &'a crate::Vis, key: &str) -> Vec<&'a str> {
    vis.versions_of(key).collect()
}

/// When `author` forgets episode `id` (`forget_memory`): where it is a version of a part of one of their sessions'
/// transcripts, every other version of that part goes with it (in the same commit, [`Store::forget_with`]), so none
/// an earlier send kept (and a send with more replaced) is read again. The other versions not yet forgotten, as
/// `vis` holds them; [`is_theirs`] says which of them are the author's own to forget.
pub fn other_versions(vis: &crate::Vis, id: &str) -> Vec<String> {
    let Some(doc) = vis.document_of(id).filter(|d| d.starts_with(PREFIX)) else {
        return vec![];
    };
    versions(vis, doc)
        .into_iter()
        .filter(|v| {
            *v != id
                && !vis
                    .acls
                    .get(*v)
                    .is_some_and(|a| a.iter().all(|e| e == crate::FORGOTTEN))
        })
        .map(String::from)
        .collect()
}

/// Whether `source` is that of a part of one of `author`'s transcripts ([`other_versions`]).
pub fn is_theirs(source: &str, author: &str) -> bool {
    author_of(source) == Some(author)
}

/// The document a session's part from entry `from` is a version of.
pub fn document(harness: &str, session: &str, from: u64) -> String {
    format!("{PREFIX}{harness}/{session}/{from:08}")
}

/// A session's id: letters, digits, `-`, `_` and `.`, not starting with `.`.
pub(crate) fn id_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A repo's name as the hooks give it: no `:` or `/`, which would make the source ambiguous.
pub(crate) fn repo_ok(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= 200
        && !s.contains([':', '/', '\\'])
        && !s.chars().any(char::is_control)
}

/// What a part from entry `from` to entry `to` ends with, a paragraph of its own. Kept in the body, which needs no
/// column of its own, and not in the source: what reads a source takes the session from its end.
fn ending(from: u64, to: u64) -> String {
    format!("\n\nEntries {from} to {to} of the session's transcript.")
}

/// A kept part's text without its [`ending`], and the entry that says it goes to (None: kept from a sender that
/// didn't say).
pub(crate) fn ended(body: &str, from: u64) -> (&str, Option<u64>) {
    let to = body.rsplit_once("\n\n").and_then(|(text, last)| {
        let to = last
            .strip_prefix(&format!("Entries {from} to "))?
            .strip_suffix(" of the session's transcript.")?;
        Some((text, to.parse().ok()?))
    });
    match to {
        Some((text, to)) => (text, Some(to)),
        None => (body, None),
    }
}

/// Whether the part `kept` holds every turn of `sent`, one from the same entry: its turns begin with them. Their
/// first paragraphs, which say what the part is, aren't compared: a hook of another version words them differently.
fn holds(kept: &str, sent: &str) -> bool {
    let turns = |t: &str| {
        t.split_once("\n\n")
            .map_or(t, |(_, t)| t)
            .trim()
            .to_string()
    };
    turns(kept)
        .strip_prefix(&turns(sent))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("\n\n"))
}

/// What opens the line of a part's first paragraph that says where its session stands beside its turns ([`about`]).
pub(crate) const ABOUT: &str = "About this session: ";
/// Why a session's agent stopped it, where its hook could tell: at its usage limit.
pub(crate) const STOPPED: [&str; 1] = ["usage_limit"];

/// A short word of a checkout (a branch, a remote): no control characters, at most `max` characters.
fn word(v: &Value, max: usize) -> Option<String> {
    let t = v.as_str()?.trim();
    (!t.is_empty() && t.chars().count() <= max && !t.chars().any(char::is_control))
        .then(|| t.to_string())
}

/// What a part's sender says of its session beside its turns, as the part keeps it ([`ABOUT`]): the session it
/// carries on (`resumes`: its `app` and `session_id`, `at` when in µs, and `chain`, the session the whole chain began
/// with, whose id names it in every agent), where its checkout stood (`checkout`: `remote`, `branch`, `head`, and how
/// many files were `dirty` and commits `ahead` of the remote) and why its agent stopped it (`stopped`, and
/// `stopped_until`, when its agent said a usage limit clears, in seconds since 1970). Ids and
/// names only, never text of a session, and each left out where it isn't well formed: it is kept in the part's body,
/// so it goes when the part does.
fn about(args: &Value, harness: &str, session: &str, pii: bool) -> Option<Value> {
    let mut out = serde_json::Map::new();
    let named = |v: &Value| {
        let (app, id) = (v["app"].as_str()?, v["session_id"].as_str()?);
        (HARNESSES.contains(&app) && id_ok(id)).then(|| json!({"app": app, "session_id": id}))
    };
    let r = &args["resumes"];
    if let Some(mut link) =
        named(r).filter(|l| !(l["app"] == harness && l["session_id"] == session))
    {
        let now = crate::now_micros();
        link["at"] = json!(
            r["at"]
                .as_i64()
                .filter(|t| *t > 0 && *t <= now)
                .unwrap_or(now)
        );
        link["chain"] = named(&r["chain"])
            .unwrap_or_else(|| json!({"app": link["app"], "session_id": link["session_id"]}));
        out.insert("resumes".into(), link);
    }
    let c = &args["checkout"];
    if c.is_object() {
        let mut co = serde_json::Map::new();
        // As any text a sender wrote: nothing that signs in, no secret-looking word, and no personal identifier
        // where the org has those replaced.
        let clean = |t: String| match pii {
            true => crate::pii::redact(&t).0,
            false => t,
        };
        if let Some(r) = word(&c["remote"], 300) {
            co.insert("remote".into(), json!(clean(crate::hook::remote_name(&r))));
        }
        if let Some(b) = word(&c["branch"], 200) {
            co.insert("branch".into(), json!(clean(crate::hook::redact(&b))));
        }
        if let Some(h) = word(&c["head"], 64).filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit())) {
            co.insert("head".into(), json!(h));
        }
        for k in ["dirty", "ahead"] {
            if let Some(n) = c[k].as_u64() {
                co.insert(k.into(), json!(n));
            }
        }
        if !co.is_empty() {
            out.insert("checkout".into(), Value::Object(co));
        }
    }
    if let Some(why) = args["stopped"].as_str().filter(|w| STOPPED.contains(w)) {
        out.insert("stopped".into(), json!(why));
        // When its agent said that limit clears: a time in seconds, of this century.
        if let Some(t) = args["stopped_until"]
            .as_u64()
            .filter(|t| *t < 4_102_444_800)
        {
            out.insert("stopped_until".into(), json!(t));
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// `body` with `about` as the last line of its first paragraph, which says what the part is and is no turn.
fn with_about(body: &str, about: Option<&Value>) -> String {
    let Some(about) = about else {
        return body.to_string();
    };
    let (head, turns) = body.split_once("\n\n").unwrap_or((body, ""));
    match turns.is_empty() {
        true => format!("{head}\n{ABOUT}{about}"),
        false => format!("{head}\n{ABOUT}{about}\n\n{turns}"),
    }
}

/// What a kept part says of its session beside its turns ([`about`]), if anything.
pub(crate) fn about_of(body: &str) -> Option<Value> {
    let head = body.split_once("\n\n").map_or(body, |(h, _)| h);
    let line = head.lines().rev().find_map(|l| l.strip_prefix(ABOUT))?;
    serde_json::from_str(line).ok()
}

/// `{check: true}` where the scope keeps them: given `harness` and `session_id`, also where the caller's parts of
/// that session stand, `from` the entry its last part starts at and `bytes` what the parts before it hold. A hook
/// that lost its marker sends again from there, replacing that part, instead of sending the session twice. Where
/// a part of theirs after the last they read is gone (forgotten, or aged out), `forgotten: true` and `bytes` what
/// the parts they read hold: the hook sends only what the transcript gains from now on, so none of it comes back.
async fn held(store: &Store, scope: &Scope, who: &Principal, args: &Value) -> Result<Value> {
    let mut v = json!({"kept": false, "off": false});
    let text = |k: &str| args[k].as_str().unwrap_or_default();
    let (harness, session) = (text("harness"), text("session_id"));
    if !HARNESSES.contains(&harness) || !id_ok(session) {
        return Ok(v);
    }
    let pinned = store.pin(scope, MAIN).await?;
    let vis = pinned.vis();
    if crate::turns_append::forgotten(store, &pinned, who, harness, session).await? {
        v["forgotten"] = json!(true);
        v["bytes"] = json!(0);
        return Ok(v);
    }
    let mut parts = vis.document_versions(&format!("{PREFIX}{harness}/{session}/"));
    // Messages appended to the session are no part of what the hook sent.
    parts.retain(|(k, _)| !is_appended(k));
    let read: Vec<&str> = parts
        .iter()
        .filter(|(_, vs)| vs.iter().any(|e| vis.can_see_episode(e, who)))
        .map(|(k, _)| *k)
        .collect();
    // The versions of the parts after the last one they read: any of theirs was forgotten or aged out.
    let after: Vec<&str> = parts
        .iter()
        .filter(|(k, _)| read.last().is_none_or(|last| k > last))
        .flat_map(|(_, vs)| vs.iter().copied())
        .collect();
    let gone = !theirs(store, &pinned, who.user(), &after).await?.is_empty();
    let (counted, from) = match (gone, read.split_last()) {
        (true, _) => (&read[..], None),
        (false, Some((last, before))) => (
            before,
            last.rsplit('/').next().and_then(|t| t.parse::<u64>().ok()),
        ),
        (false, None) => return Ok(v),
    };
    // What the versions they read hold, from the store's sizes of their bodies: none is read.
    let shown: Vec<&str> = counted
        .iter()
        .filter_map(|key| vis.version_at(key, who, None).map(|(_, id)| id))
        .collect();
    let bytes: u64 = pinned.body_sizes(store, who, &shown).await?.values().sum();
    match from {
        Some(from) => v["from"] = json!(from),
        None if gone => v["forgotten"] = json!(true),
        None => return Ok(v),
    }
    v["bytes"] = json!(bytes);
    Ok(v)
}

/// Whether `scope` keeps sessions' transcripts (`Settings::transcripts`). `POST /transcripts` asks it first, so a
/// scope that keeps none answers `{kept: false, off: true}` to whoever asks, a caller who may keep none there too (a
/// service key, a reader, a session's branch): their hook stops asking for a while instead of being refused at every
/// turn for something that was never on.
pub async fn kept_in(store: &Store, scope: &Scope) -> Result<bool> {
    Ok(store.directory().await?.dir.keeps_transcripts(scope))
}

/// `POST /transcripts`: keeps part of the caller's session transcript `args` as their own episode, signed `signed`
/// and readable by `acl`. Answers what was kept, and how far the memory has the transcript from there (`to`, where
/// the part's sender said); `{kept: false, off: true}` where the scope doesn't keep them.
pub async fn keep(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    acl: &[String],
    signed: &str,
    args: &Value,
) -> Result<Value> {
    // Unread, nothing is kept: the scope may have them off.
    let folded = store.directory().await?;
    let dir = &folded.dir;
    if !dir.keeps_transcripts(scope) {
        return Ok(json!({"kept": false, "off": true}));
    }
    if args["check"].as_bool() == Some(true) {
        return held(store, scope, who, args).await;
    }
    let text = |k: &str| args[k].as_str().unwrap_or_default();
    let harness = text("harness");
    if !HARNESSES.contains(&harness) {
        return Err(refuse(format!(
            "harness is one of {}",
            HARNESSES.join(", ")
        )));
    }
    let session = text("session_id");
    if !id_ok(session) {
        return Err(refuse(
            "session_id is an id (letters, digits, '-', '_' and '.')",
        ));
    }
    let repo = text("repo");
    if !repo_ok(repo) {
        return Err(refuse("repo is a name, without ':' or '/'"));
    }
    let Some(from) = args["from"].as_u64() else {
        return Err(refuse(
            "from is the transcript entry the part starts at, 0 or more",
        ));
    };
    // The entry after its last. A hook from before it said so sends none.
    let to = args["to"]
        .as_u64()
        .filter(|to| *to > from && *to <= APPENDED);
    if from >= APPENDED {
        return Err(refuse(format!("from is below {APPENDED}")));
    }
    let part = text("text");
    if part.trim().is_empty() || part.len() > MAX_TEXT {
        return Err(refuse(format!(
            "text is the part, at most {} MB",
            MAX_TEXT >> 20
        )));
    }
    // What memstore itself holds stays under its own access rules: a hook from before it left that out sends its
    // tools' answers and its hooks' context whole, and they become references here.
    let body = crate::hook::redact(&crate::hook::without_memory(part));
    let body = match dir.redacts_pii(scope) {
        true => crate::pii::redact(&body).0,
        false => body,
    };
    // Nothing a sender wrote opens a line as what says where the session stands: only [`about`] does.
    let body = body.replace(&format!("\n{ABOUT}"), "\nAbout the session: ");
    let body = with_about(
        &body,
        about(args, harness, session, dir.redacts_pii(scope)).as_ref(),
    );
    let ends = to.map(|to| ending(from, to)).unwrap_or_default();
    let source = format!("{signed}{SOURCE}{harness}:{repo}:{session}");
    let doc = document(harness, session, from);
    let acl: Vec<&str> = acl.iter().map(String::as_str).collect();
    let ep = Episode::sourced(&source, format!("{body}{ends}").as_bytes(), &acl)
        .version_of(&doc)
        .without_text_index();
    // One at a time, a late part and the hook's next one at once: each is read against what the other kept.
    let _turn = crate::sessions::one_write(scope, &format!("{}:{doc}", who.user())).await;
    let kept = |id: &str, to: Option<u64>| {
        let mut v = json!({"kept": true, "episode_id": id, "document": doc});
        if let Some(to) = to {
            v["to"] = json!(to);
        }
        v
    };
    let forgotten = || json!({"kept": false, "off": false, "forgotten": true, "document": doc});
    // The same part sent again (its answer lost) is no new version: the same source and body are the same id, so
    // no body is read to tell.
    let pinned = store.pin(scope, MAIN).await?;
    // A session they forgot whole takes no part either.
    if crate::turns_append::forgotten(store, &pinned, who, harness, session).await? {
        return Ok(forgotten());
    }
    let vis = pinned.vis();
    match vis.version_at(&doc, who, None) {
        Some((_, id)) if id == ep.episode_id => return Ok(kept(id, to)),
        // One that goes no further than the part kept (a retry that comes late) doesn't replace it. A shorter one
        // whose turns aren't the kept one's is of a transcript written anew, which does.
        Some((_, id)) => {
            if let Some(to) = to
                && let Some(b) = store
                    .episode_bodies(scope, vec![id.to_string()])
                    .await?
                    .remove(id)
            {
                let b = String::from_utf8_lossy(&b);
                let (text, reaches) = ended(&b, from);
                let has_it = match reaches {
                    Some(r) => to == r || (to < r && holds(text, &body)),
                    None => holds(text, &body),
                };
                if has_it {
                    return Ok(kept(id, reaches));
                }
            }
        }
        // A part they forgot (or that aged out) isn't kept again.
        None => {
            if !theirs(store, &pinned, who.user(), &versions(vis, &doc))
                .await?
                .is_empty()
            {
                return Ok(forgotten());
            }
        }
    }
    // Nor one that reaches over a part they forgot, sent then from an entry of its own, or starts within one.
    let gone: Vec<(u64, Vec<&str>)> = vis
        .document_versions(&format!("{PREFIX}{harness}/{session}/"))
        .into_iter()
        .filter(|(k, _)| !is_appended(k) && vis.version_at(k, who, None).is_none())
        .filter_map(|(k, v)| Some((parsed(k)?.2, v)))
        .collect();
    let mut over: Vec<&str> = gone
        .iter()
        .filter(|(at, _)| from < *at && to.is_some_and(|to| *at < to))
        .flat_map(|(_, v)| v.iter().copied())
        .collect();
    let before: std::collections::HashMap<&str, u64> = gone
        .iter()
        .filter(|(at, _)| *at < from)
        .flat_map(|(at, v)| v.iter().map(|id| (*id, *at)))
        .collect();
    if !before.is_empty() {
        let ids = before.keys().map(|id| id.to_string()).collect();
        let bodies = store.episode_bodies(scope, ids).await?;
        over.extend(before.iter().filter_map(|(id, at)| {
            let b = String::from_utf8_lossy(bodies.get(*id)?);
            ended(&b, *at).1.is_some_and(|to| from < to).then_some(*id)
        }));
    }
    if !theirs(store, &pinned, who.user(), &over).await?.is_empty() {
        return Ok(forgotten());
    }
    crate::episode_types::check(&ep).map_err(|e| refuse(format!("{e:#}")))?;
    store
        .commit(scope, who.user(), std::slice::from_ref(&ep), &[])
        .await?;
    // Forgotten through another server since `pinned`: the part went as it landed.
    if crate::turns_append::forgotten_since(store, scope, who, harness, session).await? {
        return Ok(forgotten());
    }
    Ok(kept(&ep.episode_id, to))
}

/// Most bytes of parts' text one admin read hands out ([`read`]): a session keeps up to 32 MB, read a page at a time.
const PAGE_BYTES: usize = 8 << 20;

/// One person's transcript of one session as its admins read it ([`kept`]): each part's version its author reads
/// now, in order, as (the entry it starts at, its episode id, when it was sent in µs).
pub(crate) struct Kept {
    pub author: String,
    pub harness: String,
    pub session: String,
    pub repo: String,
    pub parts: Vec<(u64, String, i64)>,
}

/// Whether `doc` holds messages appended to a session ([`crate::turns_append`]), not a part sent here: its last word
/// starts with `t`, where a part's is digits alone.
pub(crate) fn is_appended(doc: &str) -> bool {
    parsed(doc).is_some_and(|(_, _, from)| from >= APPENDED)
}

/// A part's document's harness, session and entry it starts at; of a block of appended messages, where it stands
/// ([`APPENDED`]).
pub(crate) fn parsed(doc: &str) -> Option<(&str, &str, u64)> {
    let mut it = doc.strip_prefix(PREFIX)?.split('/');
    let (harness, session, from) = (it.next()?, it.next()?, it.next()?);
    let from = match from.strip_prefix('t') {
        Some(n) => APPENDED.checked_add(n.parse().ok()?)?,
        None => from.parse().ok()?,
    };
    Some((harness, session, from))
}

/// Every transcript `scope` keeps, each person's sessions apart (two people may send the same session id), each part
/// at its author's newest version: one forgotten is gone whole, never read at an older version, and one aged out or
/// deleted isn't read at all. Read whoever may read them, from the tables as they are now, so a part its author forgot
/// a moment ago through any server is not handed out: for the `/admin` reads alone, which check who may first.
async fn kept(store: &Store, scope: &Scope) -> Result<Vec<Kept>> {
    let vis = store.fresh_visibility(scope, MAIN).await?;
    kept_at(store, scope, &vis).await
}

/// [`kept`], as `vis` holds them: for the index of their turns ([`crate::turns::sync`]), which answers no one.
pub(crate) async fn kept_at(store: &Store, scope: &Scope, vis: &crate::Vis) -> Result<Vec<Kept>> {
    let rows = store
        .current_episodes_seen_where(scope, vis, |source, doc| {
            doc.is_some_and(|d| d.starts_with(PREFIX)) && is_transcript(source)
        })
        .await?;
    let mut by: std::collections::BTreeMap<(String, String, String), Kept> = Default::default();
    let mut decided: HashSet<(String, &str)> = HashSet::new();
    for (doc, versions) in vis.document_versions(PREFIX) {
        let Some((harness, session, from)) = parsed(doc) else {
            continue;
        };
        // Newest first: each author's first is the version they read, or, forgotten, their part is gone.
        for id in versions {
            let Some(e) = rows.get(id) else {
                continue;
            };
            let Some((author, rest)) = crate::transcript_source(&e.source) else {
                continue;
            };
            if !decided.insert((author.to_string(), doc)) {
                continue;
            }
            if e.acl.iter().all(|a| a == crate::FORGOTTEN) {
                continue;
            }
            let repo = rest
                .strip_prefix(SOURCE)
                .and_then(|r| r.split(':').nth(1))
                .unwrap_or_default();
            by.entry((author.to_string(), harness.to_string(), session.to_string()))
                .or_insert_with(|| Kept {
                    author: author.to_string(),
                    harness: harness.to_string(),
                    session: session.to_string(),
                    repo: repo.to_string(),
                    parts: vec![],
                })
                .parts
                .push((from, id.to_string(), e.occurred_at));
        }
    }
    let mut out: Vec<Kept> = by.into_values().collect();
    for k in &mut out {
        k.parts.sort();
    }
    Ok(out)
}

/// The harness and session id of the transcript of logged session `l` (`<harness>/<session>` under [`PREFIX`]): its
/// hook's harness (an automated run's `claude-code:sdk` is `claude-code`'s) and the harness's own id for the
/// conversation it ran in (`start_session`'s `thread`), which the hook sends its transcript under. Every session one
/// conversation was split into (at a compaction, or after it went idle) has the same. None for a session that named no
/// conversation, or ran in a harness whose transcripts aren't kept.
pub fn of_session(l: &crate::qa_log::Logged) -> Option<(&str, &str)> {
    let s = l.session.as_ref()?;
    let harness = s.harness.as_deref()?.split(':').next()?;
    let thread = s.thread.as_deref().filter(|t| id_ok(t))?;
    HARNESSES.contains(&harness).then_some((harness, thread))
}

/// When `us` (µs since the epoch) was, in RFC 3339.
fn at(us: i64) -> String {
    crate::audit::rfc3339(us)
}

/// What an admin read handed out, for its audit: the parts, and whose they were (none where a list held more than
/// one person's).
pub struct Read {
    pub value: Value,
    pub episodes: Vec<String>,
    pub author: Option<String>,
}

/// `/admin {op: "transcripts"}`: the transcripts `scope` keeps, every member's, newest first, from `offset`, at most
/// `limit`: whose (`author`), its session (`harness`, `session`, `repo`, the `document` its parts list under), how
/// many parts and when the first and last were sent, and the logged sessions (`conversations`, by the id
/// `conversation` takes) that ran in it, from `log`. Only those of `user`, in `harness`, of `session`, or with a part
/// sent at or after `since` (µs), where asked. No part's text.
#[allow(clippy::too_many_arguments)]
pub async fn list(
    store: &Store,
    scope: &Scope,
    log: &[std::sync::Arc<crate::qa_log::Logged>],
    user: Option<&str>,
    harness: Option<&str>,
    session: Option<&str>,
    since: Option<i64>,
    offset: usize,
    limit: usize,
) -> Result<Read> {
    let user = user.map(crate::people::directory::user_id);
    let mut all: Vec<Kept> = kept(store, scope)
        .await?
        .into_iter()
        .filter(|k| {
            user.as_deref()
                .is_none_or(|u| crate::people::directory::user_id(&k.author) == u)
                && harness.is_none_or(|h| k.harness == h)
                && session.is_none_or(|s| k.session == s)
                && !k.parts.is_empty()
        })
        .filter(|k| since.is_none_or(|t| k.parts.iter().any(|p| p.2 >= t)))
        .collect();
    let last = |k: &Kept| k.parts.iter().map(|p| p.2).max().unwrap_or_default();
    all.sort_by_key(|k| std::cmp::Reverse(last(k)));
    // The logged sessions that ran in each, by their asker and the transcript they name.
    let mut ran: std::collections::HashMap<(String, &str, &str), Vec<&str>> = Default::default();
    for l in log {
        if let Some((h, s)) = of_session(l) {
            ran.entry((crate::people::directory::user_id(&l.asker), h, s))
                .or_default()
                .push(&l.answer_id);
        }
    }
    let total = all.len();
    let page: Vec<&Kept> = all.iter().skip(offset).take(limit).collect();
    // A block of appended messages is dated when it was last written: when it began is in its text.
    let blocks = |k: &Kept| {
        k.parts
            .iter()
            .find(|p| p.0 >= APPENDED)
            .map(|p| p.1.clone())
    };
    let blocks = page.iter().filter_map(|k| blocks(k)).collect();
    let began = crate::turns_append::began(store, scope, blocks).await?;
    let mut episodes = vec![];
    let mut authors: HashSet<&str> = HashSet::new();
    let shown: Vec<Value> = page
        .iter()
        .map(|k| {
            episodes.extend(k.parts.iter().map(|p| p.1.clone()));
            authors.insert(&k.author);
            let key = (
                crate::people::directory::user_id(&k.author),
                k.harness.as_str(),
                k.session.as_str(),
            );
            json!({
                "author": k.author,
                "harness": k.harness,
                "session": k.session,
                "repo": k.repo,
                "document": format!("{PREFIX}{}/{}/", k.harness, k.session),
                "parts": k.parts.len(),
                "first_at": at(k
                    .parts
                    .iter()
                    .map(|p| began.get(&p.1).copied().unwrap_or(p.2))
                    .min()
                    .unwrap_or_default()),
                "last_at": at(last(k)),
                "conversations": ran.get(&key).cloned().unwrap_or_default(),
            })
        })
        .collect();
    let next = offset + page.len();
    let author = match authors.len() {
        1 => authors.into_iter().next().map(String::from),
        _ => None,
    };
    Ok(Read {
        value: json!({
            "transcripts": shown,
            "total": total,
            "next_offset": (next < total).then_some(next),
        }),
        episodes,
        author,
    })
}

/// `/admin {op: "transcript"}`, and `conversation` with `full`: the text of `author`'s transcript of `session` in
/// `harness` (where `author` is None, whoever's it is, refused where two people's have that id), its parts in order
/// from the one starting at entry `from` on, about [`PAGE_BYTES`] of them (one at least): `text` the parts' text, a
/// blank line between two, `parts` each with the entry it starts at, its episode and when it was sent, and
/// `next_from` the entry the next page starts at, where there is more. None where none is kept.
pub async fn read(
    store: &Store,
    scope: &Scope,
    author: Option<&str>,
    harness: &str,
    session: &str,
    from: u64,
) -> Result<Option<Read>> {
    let author = author.map(crate::people::directory::user_id);
    let mut found: Vec<Kept> = kept(store, scope)
        .await?
        .into_iter()
        .filter(|k| {
            k.harness == harness
                && k.session == session
                && author
                    .as_deref()
                    .is_none_or(|a| crate::people::directory::user_id(&k.author) == a)
        })
        .collect();
    if found.len() > 1 {
        return Err(refuse(format!(
            "{} people kept a transcript of session {session}: name whose (user)",
            found.len()
        )));
    }
    let Some(k) = found.pop() else {
        return Ok(None);
    };
    page(store, scope, &k, from).await.map(Some)
}

/// `k`'s parts from the one starting at entry `from` on, as [`read`] answers them: those of `k` and no other.
async fn page(store: &Store, scope: &Scope, k: &Kept, from: u64) -> Result<Read> {
    let wanted: Vec<&(u64, String, i64)> = k.parts.iter().filter(|p| p.0 >= from).collect();
    let (mut text, mut parts, mut episodes) = (String::new(), vec![], vec![]);
    let mut next = None;
    // A few at a time, in order, until the page holds about PAGE_BYTES.
    'parts: for batch in wanted.chunks(4) {
        let ids: Vec<String> = batch.iter().map(|p| p.1.clone()).collect();
        let bodies = store.episode_bodies(scope, ids).await?;
        for p in batch {
            if !text.is_empty() && text.len() >= PAGE_BYTES {
                next = Some(p.0);
                break 'parts;
            }
            // Its body gone since (a purge on another server): left out.
            let Some(b) = bodies.get(&p.1) else {
                continue;
            };
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            // Without the line that says how far it goes ([`ending`]), which is for the store alone.
            text.push_str(ended(&String::from_utf8_lossy(b), p.0).0);
            parts.push(
                json!({"from": p.0, "episode_id": p.1, "sent_at": at(p.2), "bytes": b.len()}),
            );
            episodes.push(p.1.clone());
        }
    }
    Ok(Read {
        value: json!({
            "author": k.author,
            "harness": k.harness,
            "session": k.session,
            "repo": k.repo,
            "document": format!("{PREFIX}{}/{}/", k.harness, k.session),
            "parts": parts,
            "text": text,
            "next_from": next,
        }),
        episodes,
        author: Some(k.author.clone()),
    })
}

/// Most of a person's transcripts in one repository looked at to find a chain's sessions ([`chain`]).
const CHAIN: usize = 200;

/// The chain `author`'s session `session` in `harness` is of, where their work was carried from agent to agent
/// (`resume_session`): `app` and `session_id` name it (the session it began in), and `members` are its sessions in
/// the order each took the work up, the last the one that holds it (`holds`). Each with when it took it up
/// (`resumed_at`) and from which session (`from`), why it stopped (`stopped`), its checkout as its last part said it,
/// when its last part was sent, its parts (the entry each starts at and when it was sent: no text) and
/// the logged sessions that ran in it (`conversations`, by the id `conversation` takes). None where it is of no
/// chain. Only that author's own transcripts are looked at (one that another person's session claims is never in
/// theirs), ones forgotten or aged out are not there, and no part's text is answered: its reader is checked by the
/// caller, as for [`read`], and the parts it was read from are the read's `episodes`, for its audit.
pub async fn chain(
    store: &Store,
    scope: &Scope,
    log: &[std::sync::Arc<crate::qa_log::Logged>],
    author: &str,
    harness: &str,
    session: &str,
) -> Result<Option<Read>> {
    use crate::people::directory::user_id;
    let author = user_id(author);
    let mut theirs: Vec<Kept> = kept(store, scope)
        .await?
        .into_iter()
        .filter(|k| user_id(&k.author) == author)
        .collect();
    let Some(me) = theirs
        .iter()
        .position(|k| k.harness == harness && k.session == session)
    else {
        return Ok(None);
    };
    let repo = theirs[me].repo.clone();
    let last = |k: &Kept| k.parts.iter().map(|p| p.2).max().unwrap_or(0);
    theirs.retain(|k| k.repo == repo);
    theirs.sort_by_key(|k| std::cmp::Reverse(last(k)));
    // The newest [`CHAIN`] of them, and the one asked of whatever its age.
    let named = |k: &Kept| k.harness == harness && k.session == session;
    let mut seen = 0;
    theirs.retain(|k| {
        seen += 1;
        seen <= CHAIN || named(k)
    });
    // What each one's newest part a hook sent says of it.
    let newest = |k: &Kept| {
        k.parts
            .iter()
            .filter(|p| p.0 < APPENDED)
            .max_by_key(|p| p.0)
            .map(|p| p.1.clone())
    };
    let ids: Vec<String> = theirs.iter().filter_map(newest).collect();
    let says = crate::turns::abouts(store, scope, ids).await?;
    let about = |k: &Kept| newest(k).and_then(|id| says.get(&id).cloned());
    let name = |v: &Value| {
        Some((
            v["app"].as_str()?.to_string(),
            v["session_id"].as_str()?.to_string(),
        ))
    };
    let chain_of = |k: &Kept| about(k).and_then(|a| name(&a["resumes"]["chain"]));
    let root = theirs
        .iter()
        .find(|k| named(k))
        .and_then(chain_of)
        .unwrap_or((harness.to_string(), session.to_string()));
    let is_root = |k: &Kept| k.harness == root.0 && k.session == root.1;
    let taken = |k: &Kept| {
        about(k)
            .and_then(|a| a["resumes"]["at"].as_i64())
            .unwrap_or(0)
    };
    let mut members: Vec<&Kept> = theirs
        .iter()
        .filter(|k| is_root(k) || chain_of(k).is_some_and(|c| c == root))
        .collect();
    if members.len() < 2 {
        return Ok(None);
    }
    members.sort_by_key(|k| (taken(k), last(k)));
    let holder = members.len() - 1;
    let listed: Vec<Value> = members
        .iter()
        .enumerate()
        .map(|(i, k)| {
            let a = about(k).unwrap_or(Value::Null);
            let mut parts: Vec<&(u64, String, i64)> = k.parts.iter().collect();
            parts.sort_by_key(|p| p.0);
            let conversations: Vec<&str> = log
                .iter()
                .filter(|l| user_id(&l.asker) == author)
                .filter(|l| of_session(l) == Some((k.harness.as_str(), k.session.as_str())))
                .map(|l| l.answer_id.as_str())
                .collect();
            let mut v = json!({
                "app": k.harness,
                "session_id": k.session,
                "holds": i == holder,
                "last_at": at(last(k)),
                "parts": parts.iter().map(|p| json!({"from": p.0, "sent_at": at(p.2)})).collect::<Vec<_>>(),
                "conversations": conversations,
            });
            if taken(k) > 0 {
                v["resumed_at"] = json!(at(taken(k)));
                v["from"] = json!({"app": a["resumes"]["app"], "session_id": a["resumes"]["session_id"]});
            }
            for key in ["stopped", "stopped_until", "checkout"] {
                if !a[key].is_null() {
                    v[key] = a[key].clone();
                }
            }
            v
        })
        .collect();
    // What was read to say so: each member's newest part, for its first lines.
    Ok(Some(Read {
        value: json!({"app": root.0, "session_id": root.1, "repo": repo, "members": listed}),
        episodes: members.iter().filter_map(|k| newest(k)).collect(),
        author: members.first().map(|k| k.author.clone()),
    }))
}

/// Rows of [`open_list`] on a page, unless the request asks for fewer or more, and the most it holds.
const OPEN_PAGE: usize = 50;
const OPEN_PAGE_MAX: usize = 200;
/// The longest title an open trace is listed with, in characters.
const OPEN_TITLE: usize = 200;

/// A trace of an org whose members read each other's: a transcript the hooks sent, or (`sent`) a Claude Code session
/// its person's own trace key sent over OpenTelemetry, its parts the episodes its exports made.
struct Open {
    kept: Kept,
    sent: bool,
}

impl Open {
    fn first_at(&self) -> i64 {
        self.kept
            .parts
            .iter()
            .map(|p| p.2)
            .min()
            .unwrap_or_default()
    }

    fn last_at(&self) -> i64 {
        self.kept
            .parts
            .iter()
            .map(|p| p.2)
            .max()
            .unwrap_or_default()
    }

    /// Names it apart from another person's of the same session id, saying nothing of whose it is.
    fn id(&self) -> String {
        format!(
            "{}/{}/{}",
            self.kept.harness,
            self.kept.session,
            self.first_at()
        )
    }

    /// What its title is held by ([`titles`]).
    fn held_as(&self) -> String {
        let ids = self.kept.parts.iter().map(|p| p.1.as_str());
        match self.sent {
            true => ids.collect::<Vec<_>>().join(","),
            false => ids.take(1).collect(),
        }
    }

    fn json(&self, me: &str, title: Option<String>) -> Value {
        json!({
            "id": self.id(),
            "title": title,
            "harness": self.kept.harness,
            "repo": unnamed(&self.kept.repo),
            "parts": self.kept.parts.len(),
            "first_at": at(self.first_at()),
            "last_at": at(self.last_at()),
            "mine": crate::people::directory::user_id(&self.kept.author) == me,
        })
    }
}

/// `kept` without the messages an app appended ([`is_appended`]), nor a session that holds only those: an org that
/// opens its traces opens what coding agents sent to `/transcripts`, never a person's sessions with an app.
fn of_agents(kept: Vec<Kept>) -> impl Iterator<Item = Kept> {
    kept.into_iter().filter_map(|mut k| {
        k.parts.retain(|p| p.0 < APPENDED);
        (!k.parts.is_empty()).then_some(k)
    })
}

/// Every trace of `scope`, whoever may read it: its transcripts, and the Claude Code sessions its members' own trace
/// keys sent ([`crate::otel::own_session`]), but one the hooks sent a transcript of too: that is its record.
async fn traces(store: &Store, scope: &Scope) -> Result<Vec<Open>> {
    let vis = store.fresh_visibility(scope, MAIN).await?;
    let hooks: Vec<Kept> = of_agents(kept_at(store, scope, &vis).await?).collect();
    let user = crate::people::directory::user_id;
    let have: HashSet<(String, String)> = hooks
        .iter()
        .filter(|k| k.harness == "claude-code" && !k.parts.is_empty())
        .map(|k| (user(&k.author), k.session.clone()))
        .collect();
    let mut out: Vec<Open> = hooks
        .into_iter()
        .filter(|k| !k.parts.is_empty())
        .map(|kept| Open { kept, sent: false })
        .collect();
    let Some(org) = scope.org_name() else {
        return Ok(out);
    };
    let rows = store
        .current_episodes_seen_where(scope, &vis, |source, doc| {
            doc.is_some_and(|d| d.starts_with("otel/")) && crate::otel::is_session_copy(source)
        })
        .await?;
    let mut by: std::collections::BTreeMap<(String, String), Vec<(i64, String)>> =
        Default::default();
    for (id, e) in &rows {
        let doc = e.document.as_deref().unwrap_or_default();
        if vis.is_gone(id) {
            continue;
        }
        if let Some((author, session)) = crate::otel::own_session(org, doc, &e.acl) {
            let key = (author.to_string(), session.to_string());
            if !have.contains(&key) {
                by.entry(key).or_default().push((e.occurred_at, id.clone()));
            }
        }
    }
    out.extend(by.into_iter().map(|((author, session), mut parts)| {
        parts.sort();
        Open {
            kept: Kept {
                author,
                harness: "claude-code".into(),
                session,
                repo: String::new(),
                parts: (0..).zip(parts).map(|(i, (at, id))| (i, id, at)).collect(),
            },
            sent: true,
        }
    }));
    Ok(out)
}

/// What a trace sent over OpenTelemetry says ([`crate::otel::session_text`]), from the spans of its episodes.
async fn sent_text(store: &Store, scope: &Scope, o: &Open) -> Result<Vec<String>> {
    let ids: Vec<String> = o.kept.parts.iter().map(|p| p.1.clone()).collect();
    let spans: Vec<String> = store
        .otel_spans_citing(scope, &ids)
        .await?
        .into_iter()
        .map(|(_, span)| span)
        .collect();
    Ok(crate::otel::session_text(&spans))
}

/// The traces of `scope` its members may read, newest first: every one kept, but one whose every logged
/// session its person ended discarded.
async fn open(store: &Store, scope: &Scope) -> Result<Vec<Open>> {
    let log = crate::sessions::list(store, scope).await?;
    let mut ran: std::collections::HashMap<(String, &str, &str), Vec<&crate::qa_log::Logged>> =
        Default::default();
    for l in log.iter().map(|l| &**l) {
        if let Some((h, s)) = of_session(l) {
            ran.entry((crate::people::directory::user_id(&l.asker), h, s))
                .or_default()
                .push(l);
        }
    }
    let mut out: Vec<Open> = traces(store, scope)
        .await?
        .into_iter()
        .filter(|o| {
            let k = &o.kept;
            let key = (
                crate::people::directory::user_id(&k.author),
                k.harness.as_str(),
                k.session.as_str(),
            );
            let sessions = ran.get(&key).map(Vec::as_slice).unwrap_or_default();
            sessions.is_empty() || !sessions.iter().all(|l| crate::sessions::discarded(l))
        })
        .collect();
    out.sort_by_cached_key(|o| (std::cmp::Reverse(o.last_at()), o.id()));
    Ok(out)
}

/// What each of `traces` is listed under: the first thing its person asked in the first part still kept, masked as its
/// text is. Never from the session's record, which keeps what was asked after the part that says it is forgotten or
/// aged out. None where that part asks nothing. Held by the part's episode ([`TRACES`]), whose text never changes.
async fn titles(store: &Store, scope: &Scope, traces: &[&Open]) -> Result<Vec<Option<String>>> {
    let firsts: Vec<&str> = traces
        .iter()
        .filter(|o| !o.sent)
        .filter_map(|o| o.kept.parts.first().map(|p| p.1.as_str()))
        .collect();
    let mut out = TRACES.of(scope, firsts.iter().copied());
    let missing: Vec<String> = firsts
        .iter()
        .filter(|id| !out.contains_key(**id))
        .map(|id| id.to_string())
        .collect();
    // A few at a time: a part is up to a few MB.
    for ids in missing.chunks(8) {
        let read: Vec<(String, Option<String>)> = store
            .episode_bodies(scope, ids.to_vec())
            .await?
            .into_iter()
            .map(|(id, body)| (id, asked_first(&String::from_utf8_lossy(&body))))
            .collect();
        TRACES.hold(store, scope, read.clone());
        out.extend(read);
    }
    // One sent over OpenTelemetry: by the episodes it has now, as a later export's may hold its first prompt.
    for o in traces.iter().filter(|o| o.sent) {
        let key = o.held_as();
        if out.contains_key(&key) {
            continue;
        }
        let held = TRACES.of(scope, std::iter::once(key.as_str())).remove(&key);
        let title = match held {
            Some(t) => t,
            None => {
                let t = asked_first(&sent_text(store, scope, o).await?.join("\n\n"));
                if t.is_some() {
                    TRACES.hold(store, scope, vec![(key.clone(), t.clone())]);
                }
                t
            }
        };
        out.insert(key, title);
    }
    Ok(traces
        .iter()
        .map(|o| out.get(&o.held_as()).cloned().flatten())
        .collect())
}

/// The first line of the first thing the person asked in a part's text (its `User:` turns, each line of one indented),
/// past what the harness said for them, their own words before what they pasted.
fn asked_first(text: &str) -> Option<String> {
    let mut lines = text.lines();
    while let Some(l) = lines.next() {
        if l != "User:" {
            continue;
        }
        let turn: Vec<&str> = lines
            .by_ref()
            .take_while(|l| l.starts_with("  "))
            .map(str::trim)
            .collect();
        let said = crate::hook::words_first(&turn.join("\n"));
        if let Some(t) = said.lines().next().filter(|t| crate::sessions::an_ask(t)) {
            // Masked before it is cut: half an address is no address to the mask.
            return Some(unnamed(t).chars().take(OPEN_TITLE).collect());
        }
    }
    None
}

/// The one of `all` that `id` names ([`Open::id`]), exactly: never another of the same session id, which may be
/// someone else's. A session's first part sent again while it runs is dated again, so its trace is listed anew.
fn named(all: Vec<Open>, id: &str) -> Option<Open> {
    all.into_iter().find(|o| o.id() == id)
}

/// `/browse {op: "open_traces"}`: the traces every member of the org may read, newest first, from `offset`, at most
/// `limit`; with `mine`, the reader's own alone. The caller has checked that the org opens them to `who`. Its
/// `episodes` are the other people's parts the titles are from.
pub async fn open_list(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Read> {
    let me = crate::people::directory::user_id(who.user());
    let offset = req["offset"].as_u64().unwrap_or(0) as usize;
    let limit = req["limit"]
        .as_u64()
        .map_or(OPEN_PAGE, |n| n as usize)
        .clamp(1, OPEN_PAGE_MAX);
    let mut all = open(store, scope).await?;
    if req["mine"] == true {
        all.retain(|o| crate::people::directory::user_id(&o.kept.author) == me);
    }
    let page: Vec<&Open> = all.iter().skip(offset).take(limit).collect();
    let traces: Vec<Value> = page
        .iter()
        .zip(titles(store, scope, &page).await?)
        .map(|(o, title)| o.json(&me, title))
        .collect();
    let next = offset.saturating_add(traces.len());
    let theirs = page
        .iter()
        .filter(|o| crate::people::directory::user_id(&o.kept.author) != me);
    Ok(Read {
        value: json!({
            "traces": traces,
            "total": all.len(),
            "next_offset": (next < all.len()).then_some(next),
        }),
        episodes: theirs
            .filter_map(|o| Some(o.kept.parts.first()?.1.clone()))
            .collect(),
        author: None,
    })
}

/// `/browse {op: "open_trace", id, from?}`: one of [`open_list`]'s with its text, a page of parts at a time as
/// [`read`] gives it. None where none is named so (any more).
pub async fn open_read(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    req: &Value,
) -> Result<Option<Read>> {
    let id = req["id"].as_str().unwrap_or_default();
    let Some(o) = named(open(store, scope).await?, id) else {
        return Ok(None);
    };
    let from = req["from"].as_u64().unwrap_or(0);
    let k = &o.kept;
    if o.sent {
        let all = sent_text(store, scope, &o).await?;
        let (mut text, mut next) = (String::new(), None);
        for (i, p) in all.iter().enumerate().skip(from as usize) {
            if !text.is_empty() && text.len() + p.len() > PAGE_BYTES {
                next = Some(i);
                break;
            }
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(p);
        }
        let title = asked_first(&all.join("\n\n"));
        let mut v = o.json(&crate::people::directory::user_id(who.user()), title);
        v["text"] = json!(unnamed(&text));
        v["next_from"] = json!(next);
        return Ok(Some(Read {
            value: v,
            episodes: k.parts.iter().map(|p| p.1.clone()).collect(),
            author: Some(k.author.clone()),
        }));
    }
    // Of what it lists alone: looked up again by its session, it would have the messages an app appended too.
    let page = page(store, scope, k, from).await?;
    let title = titles(store, scope, &[&o]).await?.pop().flatten();
    let mut v = o.json(&crate::people::directory::user_id(who.user()), title);
    v["text"] = json!(unnamed(page.value["text"].as_str().unwrap_or_default()));
    v["next_from"] = page.value["next_from"].clone();
    Ok(Some(Read { value: v, ..page }))
}

/// The parts of `who`'s own trace `id` ([`Open::id`]), for `/forget {trace}`, and whether their trace key sent it:
/// never another person's, which reads as none. Theirs whether or not the org opens traces.
pub async fn own_parts(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
) -> Result<(bool, Vec<String>)> {
    let me = crate::people::directory::user_id(who.user());
    let mine: Vec<Open> = traces(store, scope)
        .await?
        .into_iter()
        .filter(|o| crate::people::directory::user_id(&o.kept.author) == me)
        .collect();
    Ok(named(mine, id)
        .map(|o| (o.sent, o.kept.parts.into_iter().map(|p| p.1).collect()))
        .unwrap_or_default())
}

/// `text` without the two things in a trace that name a person by their form: email addresses (`[email]`), and the
/// name of a home directory (`/Users/<name>`, `/home/<name>`, `\\Users\\<name>`, and `-Users-<name>`, as Claude Code
/// names a project's folder), which becomes `user`. A name written any other way stays.
fn unnamed(text: &str) -> String {
    let mut out = text.to_string();
    for home in ["/Users/", "/home/", "\\Users\\", "-Users-", "-home-"] {
        out = homes(&out, home);
    }
    emails(&out)
}

fn homes(text: &str, home: &str) -> String {
    let dashed = home.starts_with('-');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(home) {
        let (before, after) = rest.split_at(i + home.len());
        out.push_str(before);
        // Quoted in JSON, a Windows path has each separator more than once.
        let name = after.trim_start_matches('\\');
        out.push_str(&after[..after.len() - name.len()]);
        let end = name
            .find(|c: char| {
                !(c.is_alphanumeric() || matches!(c, '_' | '.') || (c == '-' && !dashed))
            })
            .unwrap_or(name.len());
        if end > 0 {
            out.push_str("user");
        }
        rest = &name[end..];
    }
    out.push_str(rest);
    out
}

fn emails(text: &str) -> String {
    let local = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('@') {
        let (before, after) = (&rest[..i], &rest[i + 1..]);
        let user = &before[before.trim_end_matches(local).len()..];
        let end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-')))
            .unwrap_or(after.len());
        let domain = after[..end].trim_end_matches(['.', '-']);
        let address = !user.is_empty()
            // A git remote's (`git@host:owner/repo`) names no one.
            && user != "git"
            && domain.rsplit_once('.').is_some_and(|(host, tld)| {
                !host.is_empty() && tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())
            });
        if address {
            out.push_str(&before[..before.len() - user.len()]);
            out.push_str("[email]");
            rest = &after[domain.len()..];
        } else {
            out.push_str(before);
            out.push('@');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}
