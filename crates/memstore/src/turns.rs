//! A person's own past sessions, turn by turn: found by keyword and read in order, by them alone.
//!
//! The turns are those of the transcripts already kept ([`crate::transcripts`]): each part of a session is an episode of
//! its author's, a turn to a paragraph. Nothing new is stored as the record. [`sync`] keeps an index of them per author
//! (`memstore_core::search::turns`), written where the memory's other indexes are, and [`search`], [`sessions`] and
//! [`read`] answer `POST /turns/search`, `POST /turns/read` and the `search_sessions` tool from it and the parts.
//!
//! **Who reads.** The author, from the caller's own sign-in ([`Reader`]), never from what a request says. A caller who
//! has no sessions of their own here (a key, a viewer, a branch's reader) is no reader, and is answered as a person
//! asking for a session that doesn't exist. The reader is made anew from the user id: whatever else the caller may read
//! of the memory, here they read what is kept to them and signed by them. Only their own index is opened.
//!
//! **What is gone.** A part is read while its author sees it in the memory's visibility, checked for each hit when it is
//! asked, so one forgotten, aged out or deleted stops matching before the index hears of it. The next [`sync`] then
//! takes its rows out of the index's files. A part not in the index yet is read from its text ([`tail`]).
//!
//! **A turn's number** is [`STEP`] times the transcript entry its part starts at, plus its paragraph in the part. The part
//! says both, so a part sent again, longer, gives its turns the numbers they had, and no two parts share one. Numbers
//! rise through a session and leave gaps. The paragraph is the unit `get_episode` counts, so it can read around a hit.
//!
//! A session may also hold messages appended to it ([`crate::turns_append`]), numbered 1, 2, 3 of their own: they come
//! after its parts' turns, and every turn says its `kind`, `turns` or `transcript`, and its `id` names it whole.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::StreamExt;
use serde_json::{Value, json};

use crate::people::directory::user_id;
use crate::search::turns::{self as index, Filter, Open, Turn};
use crate::transcripts::{APPENDED, PREFIX, author_of, ended, parsed};
use crate::{Principal, Scope, Session, Store};

/// Turn numbers a part has room for: more than the paragraphs of the longest part kept.
const STEP: u64 = 1_000_000;
/// Where the index and a read count appended messages from: message 1 is at this plus 1, after every part's turns. The
/// highest is still a number a JSON reader keeps whole (2^53).
const AFTER_PARTS: u64 = APPENDED * STEP;
/// Bytes of a turn the index holds: what is after them isn't searched, and is read all the same.
const INDEXED: usize = 8 << 10;
const TITLE: usize = 120;
const SNIPPET: usize = 240;
/// Most of what isn't indexed yet that one search reads, newest first; past it the answer says `partial`.
const TAIL_PARTS: usize = 64;
const TAIL_BYTES: usize = 16 << 20;
/// Parts' texts read at once: 4 MB each at most.
const READS: usize = 4;
/// Rows one search asks the index for at most, over the rounds it takes to fill its answer.
const MOST_ROWS: usize = 5_000;
/// Bytes of turns' text one read hands out, one turn at least.
const PAGE_BYTES: usize = 1 << 20;
/// Bytes of turns one write to an index holds.
const WRITE_BYTES: usize = 8 << 20;
/// How long one round builds a scope's turn indexes: the rest is the next round's.
const ROUND: Duration = Duration::from_secs(30);

/// Whose sessions are read: a person, by the user id they signed in with.
pub struct Reader(Principal);

impl Reader {
    /// `groups` only for the one caller of a server that identifies no one, whose sessions are kept to them.
    pub fn new(user: &str, groups: &[String]) -> Self {
        Reader(Principal::from_parts(user.into(), groups.to_vec()))
    }

    fn wrote(&self, source: &str) -> bool {
        author_of(source).is_some_and(|a| user_id(a) == user_id(self.0.user()))
    }
}

/// One of the reader's parts, at the version they see now.
struct Part<'a> {
    id: &'a str,
    app: &'a str,
    session: &'a str,
    from: u64,
    at: i64,
}

impl Part<'_> {
    /// Whether it is a block of appended messages, whose `at` is when it was last written, not when it began.
    fn appended(&self) -> bool {
        self.from >= APPENDED
    }
}

/// Every part the reader sees now, by episode id. Whether each is of their own session is its index's to say (theirs
/// holds no other's), or its source's ([`authored`]).
fn current<'a>(pinned: &'a Session, who: &Reader, f: &Filter) -> HashMap<&'a str, Part<'a>> {
    pinned
        .vis()
        .newest_under(PREFIX, &who.0)
        .into_iter()
        .filter_map(|(doc, at, id)| {
            let (app, session, from) = parsed(doc)?;
            let wanted = f.app.as_deref().is_none_or(|a| a == app)
                && f.session.as_deref().is_none_or(|s| s == session);
            wanted.then_some((
                id,
                Part {
                    id,
                    app,
                    session,
                    from,
                    at,
                },
            ))
        })
        .collect()
}

/// Of the parts `ids`, those of the reader's own sessions, with their repos.
async fn authored(
    store: &Store,
    pinned: &Session,
    who: &Reader,
    ids: Vec<String>,
) -> Result<HashMap<String, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(pinned
        .episode_sources(store, &who.0, &ids)
        .await?
        .into_iter()
        .filter(|(_, (source, _))| who.wrote(source))
        .map(|(id, (source, _))| {
            let repo = crate::transcript_source(&source)
                .and_then(|(_, rest)| rest.strip_prefix(crate::transcripts::SOURCE))
                .and_then(|r| r.split(':').nth(1))
                .unwrap_or_default();
            (id, repo.to_string())
        })
        .collect())
}

/// The role and what a turn's text starts with, from its heading (`User`, `Claude`, `Claude called Bash (call 1)`,
/// `Result of Bash (call 1)`): a tool's keeps its heading, which says which tool.
fn role_of(head: &str) -> (&'static str, &str) {
    let tool = head.starts_with("Result of ")
        || head.starts_with("Error from ")
        || (head.contains(" called ") && head.ends_with(')'));
    match head {
        "User" => ("user", ""),
        _ if tool => ("tool", head),
        _ => ("assistant", ""),
    }
}

/// The turns of a part's `text`, as (paragraph, role, text): each paragraph with a heading, and what goes on from it
/// (`(continued)` paragraphs of a long turn, a line saying what was left out).
fn turns_in(text: &str) -> Vec<(u64, &'static str, String)> {
    let mut out: Vec<(u64, &'static str, String)> = vec![];
    let mut open: Option<&str> = None;
    // Counted as the units `get_episode` reads a part by.
    let paragraphs = text.split("\n\n").filter(|p| !p.trim().is_empty());
    for (i, p) in paragraphs.enumerate() {
        let (line, body) = p.split_once('\n').unwrap_or((p, ""));
        let head = line
            .strip_suffix(':')
            .filter(|h| !h.is_empty() && !h.starts_with(' '));
        let body = match head {
            Some(_) => body,
            None => p,
        };
        let body = body
            .lines()
            .map(|l| l.strip_prefix("  ").unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n");
        let body = body.trim_end();
        let name = head.map(|h| h.strip_suffix(" (continued)").unwrap_or(h));
        let goes_on = match (head, name) {
            (Some(h), Some(n)) => h != n && open == Some(n),
            _ => true,
        };
        if goes_on {
            // What stands before a part's first turn is about the part, not a turn.
            if let Some(last) = out.last_mut().filter(|_| !body.is_empty()) {
                last.2.push('\n');
                last.2.push_str(body);
            }
            continue;
        }
        let Some(name) = name else { continue };
        open = Some(name);
        let (role, kept) = role_of(name);
        let text = match (kept, body) {
            ("", b) => b.to_string(),
            (h, "") => h.to_string(),
            (h, b) => format!("{h}\n{b}"),
        };
        out.push((i as u64, role, text));
    }
    out
}

/// What a list says of a part: its title, the first line of its first prompt, and when it began.
struct Opening {
    title: String,
    began: i64,
}

/// A part's turns with their numbers, and how it opens.
fn rows_of(p: &Part, repo: &str, body: &[u8]) -> (Vec<Turn>, Opening) {
    let turn = |seq: u64, role: &str, at: i64, text: String| Turn {
        episode_id: p.id.into(),
        app: p.app.into(),
        session: p.session.into(),
        repo: repo.into(),
        seq: seq as i64,
        role: role.into(),
        at,
        text,
    };
    let (turns, began): (Vec<Turn>, _) = match p.appended() {
        true => {
            let (messages, began) = crate::turns_append::messages_in(body);
            let turns = messages
                .into_iter()
                .map(|m| turn(AFTER_PARTS + m.seq, m.role, m.at, m.text));
            (turns.collect(), began)
        }
        false => {
            // The line that says how far the part goes is its last paragraph: without it, the others keep their numbers.
            let body = String::from_utf8_lossy(body);
            let turns = turns_in(ended(&body, p.from).0)
                .into_iter()
                .map(|(i, role, text)| turn(p.from * STEP + i.min(STEP - 1), role, p.at, text))
                .collect();
            (turns, None)
        }
    };
    let title = turns
        .iter()
        .find(|t| t.role == "user")
        .and_then(|t| t.text.lines().find(|l| !l.trim().is_empty()))
        .map(|l| l.trim().chars().take(TITLE).collect())
        .unwrap_or_default();
    let began = began.unwrap_or(p.at);
    (turns, Opening { title, began })
}

/// The kinds of turn a session holds: those of the parts sent to `/transcripts`, and the messages appended to it.
pub const KINDS: [&str; 2] = ["transcript", "turns"];

/// The kind of the turn at `place`, its number, and the unit `get_episode` reads it as.
fn numbered(place: i64) -> (&'static str, u64, u64) {
    let place = place as u64;
    match place.checked_sub(AFTER_PARTS) {
        Some(seq) if seq > 0 => (KINDS[1], seq, crate::turns_append::unit_of(seq)),
        _ => (KINDS[0], place, place % STEP),
    }
}

fn hit(t: &Turn) -> Value {
    let (kind, seq, unit) = numbered(t.seq);
    json!({
        "id": format!("{kind}:{}/{}#{seq}", t.app, t.session),
        "kind": kind,
        "session_id": t.session,
        "app": t.app,
        "repo": t.repo,
        "seq": seq,
        "role": t.role,
        "at": crate::audit::rfc3339(t.at),
        "episode_id": t.episode_id,
        "unit": unit,
    })
}

/// The reader's `limit` best turns for `query` that their index holds, of the parts in `now`, and which of those parts it
/// holds. The rows that rank best are read once, together, and no other: more are only where some of theirs are of a
/// part no longer there.
async fn indexed(
    store: &Store,
    scope: &Scope,
    who: &Reader,
    now: &HashMap<&str, Part<'_>>,
    (query, filter, limit): (&str, &Filter, usize),
) -> Result<(HashSet<String>, Vec<Turn>)> {
    let none = (HashSet::new(), vec![]);
    if now.is_empty() {
        return Ok(none);
    }
    // A bound every part is within narrows nothing, and costs the index a row id for each turn within it.
    let mut filter = filter.clone();
    filter.since = filter.since.filter(|t| now.values().any(|p| p.at < *t));
    filter.until = filter.until.filter(|t| now.values().any(|p| p.at > *t));
    let filter = &filter;
    let key = &index::author_key(who.0.user());
    let once = |again: bool| async move {
        let Some(open) = Open::get(store, scope, key, now.keys().copied(), again).await? else {
            return anyhow::Ok(None);
        };
        let (mut kept, mut read, mut n) = (vec![], HashSet::new(), limit + 64);
        loop {
            let ranked = index::rank(open.ds(), query, filter, n).await?;
            let all = ranked.len() < n;
            let mut next = ranked.into_iter().filter(|id| !read.contains(id));
            let mut taken = vec![];
            while kept.len() < limit {
                let ids: Vec<u64> = next.by_ref().take(limit - kept.len()).collect();
                if ids.is_empty() {
                    break;
                }
                let rows = index::rows(open.ds(), &ids).await?;
                taken.extend(ids);
                kept.extend(
                    rows.into_iter()
                        .filter(|t| now.contains_key(t.episode_id.as_str())),
                );
            }
            drop(next);
            read.extend(taken);
            if all || kept.len() >= limit || n >= MOST_ROWS {
                break;
            }
            n = (n * 4).min(MOST_ROWS);
        }
        let holds = now.keys().filter(|id| open.has(id));
        let holds = holds.map(|id| id.to_string()).collect();
        open.keep().await;
        Ok(Some((holds, kept)))
    };
    let r = match once(false).await {
        // A sync replaced the version it was reading: the newest has what it holds.
        Err(e) if index::replaced(&e) => once(true).await,
        r => r,
    };
    Ok(r?.unwrap_or(none))
}

/// The row of each of the reader's parts their index holds: its repo, its title, and when it began.
async fn listed(store: &Store, scope: &Scope, who: &Reader) -> Result<HashMap<String, Turn>> {
    let key = &index::author_key(who.0.user());
    let once = |again: bool| async move {
        let Some(open) = Open::get(store, scope, key, [], again).await? else {
            return anyhow::Ok(HashMap::new());
        };
        let parts = index::parts(open.ds()).await?;
        open.keep().await;
        Ok(parts)
    };
    match once(false).await {
        Err(e) if index::replaced(&e) => once(true).await,
        r => r,
    }
}

/// The turns of the reader's parts the index doesn't hold yet, newest part first, handed to `each` a part at a time
/// with how it opens. Whether that was all of them.
async fn tail(
    store: &Store,
    scope: &Scope,
    pinned: &Session,
    who: &Reader,
    mut parts: Vec<&Part<'_>>,
    mut each: impl FnMut(&Part, Vec<Turn>, Opening),
) -> Result<bool> {
    let repos = authored(
        store,
        pinned,
        who,
        parts.iter().map(|p| p.id.to_string()).collect(),
    )
    .await?;
    parts.retain(|p| repos.contains_key(p.id));
    parts.sort_by_key(|p| std::cmp::Reverse((p.at, p.from)));
    let mut all = parts.len() <= TAIL_PARTS;
    parts.truncate(TAIL_PARTS);
    let ids = parts.iter().map(|p| p.id.to_string()).collect();
    let mut bodies = Box::pin(store.episode_body_stream(scope, ids, READS).await?);
    let (mut read, mut left) = (0, parts.into_iter());
    while let (Some((id, body)), Some(p)) = (bodies.next().await, left.next()) {
        let Some(body) = body else { continue };
        read += body.len();
        let (turns, opening) = rows_of(p, &repos[&id], &body);
        each(p, turns, opening);
        if read >= TAIL_BYTES && left.len() > 0 {
            all = false;
            break;
        }
    }
    Ok(all)
}

/// The words of `text` that match one of `want` (the query's words as the index reads them), each as it is written.
fn matched(text: &str, want: &HashSet<String>) -> (HashSet<String>, usize) {
    let (mut words, mut found) = (HashSet::new(), HashSet::new());
    for w in crate::search::terms(text) {
        let mut hit = false;
        for s in crate::search::stems(&w) {
            if want.contains(&s) {
                hit = true;
                found.insert(s);
            }
        }
        if hit {
            words.insert(w);
        }
    }
    (words, found.len())
}

/// `POST /turns/search` with a query: the reader's turns that match its words, best first. None where there is no
/// reader.
pub async fn search(
    store: &Store,
    pinned: &Session,
    who: Option<&Reader>,
    query: &str,
    filter: &Filter,
    limit: usize,
) -> Result<Value> {
    let Some(who) = who else {
        return Ok(json!({"turns": [], "partial": false}));
    };
    let scope = pinned.scope();
    let now = current(pinned, who, filter);
    let (holds, hits) = indexed(store, scope, who, &now, (query, filter, limit)).await?;
    let want = crate::search::stems(query);
    let mut fresh: Vec<(usize, Turn)> = vec![];
    let unindexed = now
        .values()
        .filter(|p| !holds.contains(p.id))
        .filter(|p| {
            // An appended message may be older than its block.
            filter.since.is_none_or(|t| p.at >= t)
                && (p.appended() || filter.until.is_none_or(|t| p.at <= t))
        })
        .collect();
    let all = tail(store, scope, pinned, who, unindexed, |_, turns, _| {
        for mut t in turns {
            if filter.role.as_deref().is_some_and(|r| r != t.role)
                || filter.since.is_some_and(|s| t.at < s)
                || filter.until.is_some_and(|u| t.at > u)
            {
                continue;
            }
            t.text.truncate(t.text.floor_char_boundary(INDEXED));
            let (_, n) = matched(&t.text, &want);
            if n > 0 {
                fresh.push((n, t));
            }
        }
        // What one answer can't show is not kept.
        fresh.sort_by_key(|(n, t)| std::cmp::Reverse((*n, t.at, t.seq)));
        fresh.truncate(limit);
    })
    .await?;
    // Two lists, each best first, whose scores don't compare: by place, the newer turns first where they tie.
    let mut ranked: Vec<(usize, u8, Turn)> = fresh
        .into_iter()
        .enumerate()
        .map(|(i, (_, t))| (i, 0, t))
        .chain(hits.into_iter().enumerate().map(|(i, t)| (i, 1, t)))
        .collect();
    ranked.sort_by_key(|(i, list, _)| (*i, *list));
    ranked.truncate(limit);
    let turns: Vec<Value> = ranked
        .iter()
        .map(|(_, _, t)| {
            let (words, _) = matched(&t.text, &want);
            let mut v = hit(t);
            v["snippet"] = json!(crate::search::passages::snippet(&t.text, &words, SNIPPET));
            v
        })
        .collect();
    Ok(json!({"turns": turns, "partial": !all}))
}

/// `POST /turns/sessions`, and `/turns/search` with no query: the reader's sessions past the first `offset`, the one a
/// part or a message was last sent of first.
pub async fn sessions(
    store: &Store,
    pinned: &Session,
    who: Option<&Reader>,
    filter: &Filter,
    offset: usize,
    limit: usize,
) -> Result<Value> {
    let Some(who) = who else {
        return Ok(json!({"sessions": [], "more": false}));
    };
    let scope = pinned.scope();
    let now = current(pinned, who, filter);
    let held = listed(store, scope, who).await?;
    // A part's repo and title, of those known to be theirs.
    let mut said: HashMap<&str, (String, String)> = HashMap::new();
    // When a part began, of those known.
    let mut began: HashMap<&str, i64> = HashMap::new();
    for (id, t) in held {
        if let Some((id, _)) = now.get_key_value(id.as_str()) {
            said.insert(id, (t.repo, t.text));
            began.insert(id, t.at);
        }
    }
    let unindexed: Vec<&Part> = now.values().filter(|p| !said.contains_key(p.id)).collect();
    let repos = authored(
        store,
        pinned,
        who,
        unindexed.iter().map(|p| p.id.to_string()).collect(),
    )
    .await?;
    for p in &unindexed {
        if let Some(repo) = repos.get(p.id) {
            said.insert(p.id, (repo.clone(), String::new()));
            if !p.appended() {
                began.insert(p.id, p.at);
            }
        }
    }
    let mut by: BTreeMap<(&str, &str), Vec<&Part>> = BTreeMap::new();
    for p in now.values().filter(|p| said.contains_key(p.id)) {
        by.entry((p.app, p.session)).or_default().push(p);
    }
    let mut all: Vec<Vec<&Part>> = by.into_values().collect();
    for parts in &mut all {
        parts.sort_by_key(|p| p.from);
    }
    let last = |parts: &[&Part]| parts.iter().map(|p| p.at).max().unwrap_or_default();
    all.retain(|p| filter.since.is_none_or(|t| last(p) >= t));
    all.sort_by_key(|p| std::cmp::Reverse(last(p)));
    // What a session's list needs of its text: how its first part opens, and its first block, where not indexed yet.
    let unread = |parts: &[&Part<'_>]| -> Vec<String> {
        let block = parts.iter().find(|p| p.appended());
        let mut ids: Vec<&str> = parts
            .first()
            .into_iter()
            .chain(block)
            .map(|p| p.id)
            .collect();
        ids.dedup();
        ids.retain(|id| repos.contains_key(*id));
        ids.into_iter().map(String::from).collect()
    };
    let first = |parts: &[&Part], began: &HashMap<&str, i64>| {
        // A session's first block is its earliest; one not read says nothing of when it began.
        let block = parts.iter().find(|p| p.appended());
        let known = parts.iter().filter(|p| !p.appended()).chain(block);
        let known: Option<Vec<i64>> = known.map(|p| began.get(p.id).copied()).collect();
        known?.into_iter().min()
    };
    let mut titles: HashMap<String, String> = HashMap::new();
    if let Some(until) = filter.until {
        let blocks: Vec<&Part> = all
            .iter()
            .filter(|parts| parts.iter().all(|p| p.at > until))
            .filter_map(|parts| parts.iter().find(|p| p.appended()).copied())
            .filter(|p| !began.contains_key(p.id))
            .collect();
        tail(store, scope, pinned, who, blocks, |p, _, o| {
            began.insert(now[p.id].id, o.began);
            titles.insert(p.id.to_string(), o.title);
        })
        .await?;
        all.retain(|parts| {
            parts.iter().any(|p| p.at <= until) || first(parts, &began).is_some_and(|t| t <= until)
        });
    }
    all.drain(..offset.min(all.len()));
    let more = all.len() > limit;
    all.truncate(limit);
    let shown: HashSet<String> = all.iter().flat_map(|parts| unread(parts)).collect();
    let shown = shown.iter().filter(|id| !titles.contains_key(*id));
    let shown: Vec<&Part> = shown.map(|id| &now[id.as_str()]).collect();
    tail(store, scope, pinned, who, shown, |p, _, o| {
        began.insert(now[p.id].id, o.began);
        titles.insert(p.id.to_string(), o.title);
    })
    .await?;
    let sessions: Vec<Value> = all
        .iter()
        .map(|parts| {
            let title = parts
                .iter()
                .map(|p| titles.get(p.id).unwrap_or(&said[p.id].1))
                .find(|t| !t.is_empty());
            json!({
                "session_id": parts[0].session,
                "app": parts[0].app,
                "repo": said[parts[0].id].0,
                "title": title,
                "first_at": first(parts, &began).map(crate::audit::rfc3339),
                "last_at": crate::audit::rfc3339(last(parts)),
            })
        })
        .collect();
    Ok(json!({"sessions": sessions, "more": more}))
}

/// `POST /turns/read`: the turns of the reader's session, in order from number `from`, at most `limit` and about
/// [`PAGE_BYTES`]; `next_seq` where there are more. Of the app its newest part came from, where `filter` names none and
/// two have the id. Of the turns of `kind`, `from` is a number: those of a session's parts come first, then the messages
/// appended to it, and `next_kind` says which `next_seq` is of. Refused where the session has both and `from` doesn't
/// say of which.
pub async fn read(
    store: &Store,
    pinned: &Session,
    who: Option<&Reader>,
    filter: &Filter,
    from: u64,
    kind: Option<&str>,
    limit: usize,
) -> Result<Value> {
    let answer = |turns: Vec<Value>, next: Option<i64>| {
        let next = next.map(numbered);
        json!({"session_id": filter.session, "turns": turns, "next_seq": next.map(|n| n.1), "next_kind": next.map(|n| n.0)})
    };
    let Some(who) = who else {
        return Ok(answer(vec![], None));
    };
    let now = current(pinned, who, filter);
    let repos = authored(
        store,
        pinned,
        who,
        now.keys().map(|id| id.to_string()).collect(),
    )
    .await?;
    let mut parts: Vec<&Part> = now.values().filter(|p| repos.contains_key(p.id)).collect();
    let Some(app) = parts.iter().max_by_key(|p| (p.at, p.app)).map(|p| p.app) else {
        return Ok(answer(vec![], None));
    };
    parts.retain(|p| p.app == app);
    let appended = parts.iter().filter(|p| p.from >= APPENDED).count();
    let from = match kind {
        Some(k) if k == KINDS[1] => AFTER_PARTS + from.min(STEP * STEP),
        Some(_) => from,
        None if from > 0 && appended > 0 && appended < parts.len() => {
            return Err(crate::transcripts::refuse(format!(
                "this session holds turns of two kinds, each with numbers of its own: say kind ({}) with from_seq",
                KINDS.join(" or ")
            )));
        }
        None if from > 0 && appended > 0 => AFTER_PARTS + from.min(STEP * STEP),
        None => from,
    };
    parts.retain(|p| match p.from.checked_sub(APPENDED) {
        Some(first) => AFTER_PARTS + first + crate::turns_append::BLOCK > from,
        None => (p.from + 1) * STEP > from,
    });
    parts.sort_by_key(|p| p.from);
    let ids = parts.iter().map(|p| p.id.to_string()).collect();
    let mut bodies = Box::pin(store.episode_body_stream(pinned.scope(), ids, 2).await?);
    let (mut turns, mut bytes, mut left) = (vec![], 0, parts.into_iter());
    while let (Some((id, body)), Some(p)) = (bodies.next().await, left.next()) {
        let Some(body) = body else { continue };
        for t in rows_of(p, &repos[&id], &body).0 {
            if (t.seq as u64) < from {
                continue;
            }
            if turns.len() >= limit || (bytes + t.text.len() > PAGE_BYTES && !turns.is_empty()) {
                return Ok(answer(turns, Some(t.seq)));
            }
            bytes += t.text.len();
            let mut v = hit(&t);
            v["text"] = json!(t.text);
            turns.push(v);
        }
    }
    Ok(answer(turns, None))
}

/// Most bytes of a handoff's turns where the caller names none, and the most it may ask for.
const HANDOFF: usize = 24 << 10;
const HANDOFF_MAX: usize = 96 << 10;
/// Most characters a handoff keeps of what the person or the agent said in one turn, and of one tool call or result.
const SAID: usize = 4_000;
const RAN: usize = 600;
/// Most characters of the first ask a handoff opens with.
const ASKED: usize = 600;
/// Sessions looked at, newest first, for one in the repo asked for.
const CANDIDATES: usize = 40;
/// How a handoff's text begins: what the hooks leave out of the transcript of the session it is handed to
/// (`memstore_client::hook::without_memory`), so the session it came from stays the one copy.
pub const HANDOFF_HEAD: &str = "Session resumed from AmpUp Memory (";

/// What to resume: one session, or the newest of the reader's that fits.
#[derive(Default)]
pub struct Resume {
    pub session: Option<String>,
    /// Only a session of this app.
    pub app: Option<String>,
    /// No session of this app: the one asking, which resumes what another agent began.
    pub not_app: Option<String>,
    /// Only a session in this repository, as the hooks name it.
    pub repo: Option<String>,
    /// Where the asker's checkout of `repo` comes from (its origin, as a session's checkout names its own): a
    /// session whose checkout names another origin is in another repository of the same name.
    pub remote: Option<String>,
    /// Not this session: the one asking.
    pub not_session: Option<String>,
    pub bytes: Option<usize>,
    /// The session named and no other: not the one its chain was last taken up in.
    pub exact: bool,
    /// Only where its chain stands (which session holds it), none of its turns.
    pub status: bool,
}

/// `text` within `max` characters: past it, its start and how much was cut.
fn cut(text: &str, max: usize) -> String {
    let n = text.chars().count();
    match n > max {
        true => format!(
            "{}\n[… {} more characters: read the turn for the rest …]",
            text.chars().take(max).collect::<String>().trim_end(),
            n - max
        ),
        false => text.to_string(),
    }
}

/// A repository's name as a part's source holds it (the hooks put `_` for what a source can't hold).
fn repo_key(repo: &str) -> String {
    repo.trim()
        .chars()
        .map(|c| match c {
            ':' | '/' | '\\' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect()
}

/// An origin as two checkouts of one repository name it alike, however each was cloned: no scheme or sign-in, the
/// host in lower case without a port, no `.git` or closing `/`.
fn origin_key(remote: &str) -> String {
    let r = remote.trim();
    let r = r.split_once("://").map_or(r, |(_, rest)| rest);
    let (host, path) = r.split_once('/').unwrap_or((r, ""));
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    // An scp-style `host:path` names a path after its colon, a URL a port.
    let (host, path) = match host.split_once(':') {
        Some((h, p)) if !p.is_empty() && !p.bytes().all(|b| b.is_ascii_digit()) => {
            (h, format!("{p}/{path}"))
        }
        Some((h, _)) => (h, path.to_string()),
        None => (host, path.to_string()),
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    format!("{}/{}", host.to_lowercase(), path.trim_end_matches('/'))
}

/// A wait as a handoff says it: `40 minutes`, `2 h 10 min`, `3 days`.
fn wait_words(secs: i64) -> String {
    let m = (secs + 59) / 60;
    match m {
        ..=90 => format!("{m} minute{}", if m == 1 { "" } else { "s" }),
        91..=2880 => match m % 60 {
            0 => format!("{} h", m / 60),
            r => format!("{} h {r} min", m / 60),
        },
        _ => format!("{} days", (m + 720) / 1440),
    }
}

/// A turn as a handoff shows it: who said it, then its text indented, cut to what a handoff keeps of one.
fn shown(t: &Turn) -> String {
    let (head, body) = match t.role.as_str() {
        "user" => ("User".to_string(), cut(&t.text, SAID)),
        "tool" => {
            let (head, body) = t.text.split_once('\n').unwrap_or((&t.text, ""));
            (head.to_string(), cut(body, RAN))
        }
        _ => ("Agent".to_string(), cut(&t.text, SAID)),
    };
    let body: Vec<String> = body.lines().map(|l| format!("  {l}")).collect();
    match body.is_empty() {
        true => format!("{head}:"),
        false => format!("{head}:\n{}", body.join("\n")),
    }
}

/// A session by its agent and its id there.
type Name = (String, String);

/// The chain a link names.
fn name_of_link(link: &Value) -> Option<Name> {
    name_in(&link["chain"])
}

fn name_in(v: &Value) -> Option<Name> {
    Some((
        v["app"].as_str()?.to_string(),
        v["session_id"].as_str()?.to_string(),
    ))
}

/// Most of a person's sessions in one repository read to find which took a chain up ([`resume`]).
const CHAIN: usize = 200;
/// What parts say of their sessions, by part: a part's id is of its text, so what it says never changes, and a part
/// read once to follow a chain isn't read again by this process. Ids and names only ([`crate::transcripts::about_of`]);
/// asked of parts their reader sees now alone, and emptied when it holds [`ABOUTS_MAX`].
static ABOUTS: LazyLock<Mutex<HashMap<String, Option<Value>>>> = LazyLock::new(Default::default);
const ABOUTS_MAX: usize = 20_000;

/// What each of the parts `ids` says of its session, for those that say anything.
pub(crate) async fn abouts(
    store: &Store,
    scope: &Scope,
    ids: Vec<String>,
) -> Result<HashMap<String, Value>> {
    let mut out: HashMap<String, Value> = HashMap::new();
    let mut unread = vec![];
    {
        let known = ABOUTS.lock().unwrap();
        for id in ids {
            match known.get(&id) {
                Some(Some(a)) => {
                    out.insert(id, a.clone());
                }
                Some(None) => {}
                None => unread.push(id),
            }
        }
    }
    if unread.is_empty() {
        return Ok(out);
    }
    let mut read: Vec<(String, Option<Value>)> = vec![];
    let mut bodies = Box::pin(store.episode_body_stream(scope, unread, READS).await?);
    while let Some((id, body)) = bodies.next().await {
        // A body that couldn't be read is asked for again next time.
        if let Some(b) = body {
            read.push((
                id,
                crate::transcripts::about_of(&String::from_utf8_lossy(&b)),
            ));
        }
    }
    let mut known = ABOUTS.lock().unwrap();
    if known.len() + read.len() > ABOUTS_MAX {
        known.clear();
    }
    for (id, about) in read {
        if let Some(a) = &about {
            out.insert(id.clone(), a.clone());
        }
        known.insert(id, about);
    }
    Ok(out)
}

/// What the newest part a hook sent of a session says of it ([`crate::transcripts::about_of`]): the session it
/// carries on, its checkout, why it stopped.
async fn about_now(store: &Store, pinned: &Session, parts: &[&Part<'_>]) -> Result<Option<Value>> {
    let Some(p) = parts.iter().rev().find(|p| !p.appended()) else {
        return Ok(None);
    };
    let ids = vec![p.id.to_string()];
    let mut bodies = Box::pin(store.episode_body_stream(pinned.scope(), ids, 1).await?);
    Ok(match bodies.next().await {
        Some((_, Some(body))) => crate::transcripts::about_of(&String::from_utf8_lossy(&body)),
        _ => None,
    })
}

/// Those of `parts`, a session's, that are the reader's own, with the session's repo: None where none is.
async fn own_of<'a, 'b>(
    store: &Store,
    pinned: &Session,
    who: &Reader,
    parts: Vec<&'a Part<'b>>,
) -> Result<Option<(Vec<&'a Part<'b>>, String)>> {
    let ids = parts.iter().map(|p| p.id.to_string()).collect();
    let repos = authored(store, pinned, who, ids).await?;
    let parts: Vec<&Part> = parts
        .into_iter()
        .filter(|p| repos.contains_key(p.id))
        .collect();
    let repo = parts.first().map(|p| repos[p.id].clone());
    Ok(repo.map(|r| (parts, r)))
}

/// One of the reader's sessions in a chain: its parts in order, its repo, when it took the chain up (0 for the one
/// it began with) and what it says of itself.
struct Member<'a> {
    parts: Vec<&'a Part<'a>>,
    repo: String,
    at: i64,
    about: Option<Value>,
}

impl Member<'_> {
    fn name(&self) -> Name {
        (
            self.parts[0].app.to_string(),
            self.parts[0].session.to_string(),
        )
    }
    fn last(&self) -> i64 {
        self.parts.iter().map(|p| p.at).max().unwrap_or_default()
    }
}

/// `POST /turns/resume`, and the `resume_session` tool: where one of the reader's sessions stands, to carry it on in
/// another agent. The session named, else their newest that fits `ask` (in the repo, not of the app asking). Its
/// handoff is what it first asked and its last turns, as many as fit `ask.bytes` (the last thing the person said
/// always among them), each cut short: read from the parts kept of it ([`crate::transcripts`]), so it is as current
/// as the hooks' last send, and holds nothing its author forgot. `session_id` is null where there is none to resume.
///
/// A session that carried another on says so in its parts (`resumes`, with the `chain`: the session it all began
/// with), so the sessions of one piece of work in several agents are one chain, named by the id of the first. Whichever
/// of them is named, the one read is the chain's holder: the session that took it up last (unless `ask.exact`), so
/// a third agent carries on from the second, not from where the first left off. One that went on after it was
/// carried on elsewhere is a branch, said to be there and read by its own id with `exact`. Only the reader's own
/// sessions are ever looked at, and a link holds ids alone: a part forgotten or aged out takes its link with it, and
/// the chain goes on through the session it began with, which every link names.
pub async fn resume(
    store: &Store,
    pinned: &Session,
    who: Option<&Reader>,
    ask: &Resume,
) -> Result<Value> {
    let none = |why: &str| json!({"session_id": null, "text": why});
    let nothing = "No session of yours to resume here: none is kept yet (the hooks keep a session after each turn, \
                   where your org keeps transcripts), or none fits what was asked.";
    let Some(who) = who else {
        return Ok(none(nothing));
    };
    let now = current(pinned, who, &Filter::default());
    let mut by: BTreeMap<(&str, &str), Vec<&Part>> = BTreeMap::new();
    for p in now.values() {
        by.entry((p.app, p.session)).or_default().push(p);
    }
    let last = |parts: &[&Part]| parts.iter().map(|p| p.at).max().unwrap_or_default();
    let mut all: Vec<Vec<&Part>> = by.into_values().collect();
    for parts in &mut all {
        parts.sort_by_key(|p| p.from);
    }
    all.sort_by_key(|p| std::cmp::Reverse(last(p)));
    let own = |parts: Vec<_>| own_of(store, pinned, who, parts);
    let asked_for = |p: &Part| {
        let fits = ask.app.as_deref().is_none_or(|a| a == p.app)
            && ask.session.as_deref().is_none_or(|s| s == p.session);
        let other_app = ask.not_app.as_deref().is_some_and(|a| a == p.app);
        let asking = ask.not_session.as_deref().is_some_and(|s| s == p.session);
        // A session named is read whatever app it is of.
        fits && (ask.session.is_some() || !(other_app || asking))
    };
    let want = ask.repo.as_deref().map(repo_key).filter(|r| !r.is_empty());
    let from = ask.remote.as_deref().map(origin_key).filter(|r| r != "/");
    // The newest that is theirs, and in the repo asked for.
    let mut found: Option<(Vec<&Part>, String)> = None;
    for parts in all.iter().filter(|p| asked_for(p[0])).take(CANDIDATES) {
        let Some((parts, repo)) = own(parts.clone()).await? else {
            continue;
        };
        if ask.session.is_none() && want.as_deref().is_some_and(|w| w != repo) {
            continue;
        }
        // Two repositories can share a name: one whose checkout names another origin than the asker's isn't theirs.
        // A session that names none is told by its name alone.
        if let (None, Some(_), Some(from)) = (&ask.session, &want, &from) {
            let newest = parts.iter().rev().find(|p| !p.appended());
            let ids = newest.iter().map(|p| p.id.to_string()).collect();
            let says = abouts(store, pinned.scope(), ids).await?;
            let theirs = newest
                .and_then(|p| says.get(p.id))
                .and_then(|a| a["checkout"]["remote"].as_str())
                .map(origin_key);
            if theirs.is_some_and(|t| &t != from) {
                continue;
            }
        }
        found = Some((parts, repo));
        break;
    }
    let Some((parts, repo)) = found else {
        return Ok(none(nothing));
    };
    // Its chain: the session it began with, and every session of the reader's that took it up since.
    let about = about_now(store, pinned, &parts).await?;
    let link = |about: &Option<Value>| {
        about
            .as_ref()
            .map(|a| a["resumes"].clone())
            .filter(Value::is_object)
    };
    let named: Name = (parts[0].app.to_string(), parts[0].session.to_string());
    let root: Name = link(&about)
        .and_then(|l| name_in(&l["chain"]))
        .unwrap_or_else(|| named.clone());
    let taken = |about: &Option<Value>| link(about).and_then(|l| l["at"].as_i64()).unwrap_or(0);
    let mut members = vec![Member {
        at: taken(&about),
        parts,
        repo,
        about,
    }];
    if !ask.exact {
        // The one it began with is in it by its name; any other by what its newest part says: read of the reader's
        // sessions in this repository, the newest [`CHAIN`] of them (a part's `at` is when it was last sent, so no
        // time tells which began after the chain did).
        let name_of = |p: &[&Part]| -> Name { (p[0].app.to_string(), p[0].session.to_string()) };
        let others: Vec<&Vec<&Part>> = all.iter().filter(|p| name_of(p) != named).collect();
        let ids = others
            .iter()
            .flat_map(|p| p.iter().map(|p| p.id.to_string()))
            .collect();
        let repos = authored(store, pinned, who, ids).await?;
        // Each one's own parts, and the newest a hook sent.
        let here = members[0].repo.clone();
        let mut theirs: Vec<(Vec<&Part>, String)> = vec![];
        for other in others {
            let parts: Vec<&Part> = other
                .iter()
                .copied()
                .filter(|p| repos.contains_key(p.id))
                .collect();
            let Some(repo) = parts.first().map(|p| repos[p.id].clone()) else {
                continue;
            };
            let is_first = name_of(&parts) == root;
            if is_first || (repo == here && theirs.len() < CHAIN) {
                theirs.push((parts, repo));
            }
        }
        let newest: Vec<String> = theirs
            .iter()
            .filter_map(|(parts, _)| parts.iter().rev().find(|p| !p.appended()))
            .map(|p| p.id.to_string())
            .collect();
        let says = abouts(store, pinned.scope(), newest).await?;
        for (parts, repo) in theirs {
            let about = parts
                .iter()
                .rev()
                .find(|p| !p.appended())
                .and_then(|p| says.get(p.id).cloned());
            let in_chain = link(&about)
                .and_then(|l| name_of_link(&l))
                .is_some_and(|c| c == root);
            if name_of(&parts) == root || in_chain {
                let at = if in_chain { taken(&about) } else { 0 };
                members.push(Member {
                    at,
                    parts,
                    repo,
                    about,
                });
            }
        }
    }
    members.sort_by_key(|m| (m.at, m.last()));
    let holder = members.len() - 1;
    let chain_json = |m: &Member| {
        let (app, session) = m.name();
        let mut v =
            json!({"app": app, "session_id": session, "last_at": crate::audit::rfc3339(m.last())});
        if m.at > 0 {
            v["resumed_at"] = json!(crate::audit::rfc3339(m.at));
        }
        // Why its agent stopped it, and when that clears: a session waiting on its usage limit is told from one done.
        for key in ["stopped", "stopped_until"] {
            if let Some(x) = m.about.as_ref().map(|a| &a[key]).filter(|x| !x.is_null()) {
                v[key] = x.clone();
            }
        }
        v
    };
    let chain = json!({"app": root.0, "session_id": root.1});
    let listed: Vec<Value> = members.iter().map(chain_json).collect();
    let head = &members[holder];
    if ask.status {
        let (app, session) = head.name();
        return Ok(json!({
            "session_id": named.1, "app": named.0, "chain": chain, "members": listed,
            "holder": chain_json(head), "holds": head.name() == named,
            "text": match head.name() == named {
                true => format!("{} session {} holds its chain.", named.0, named.1),
                false => format!("{} session {} was carried on in {app} (session {session}).", named.0, named.1),
            },
        }));
    }
    // The session asking is where it was last taken up: nothing newer to hand it.
    let asking = ask
        .not_session
        .as_deref()
        .is_some_and(|s| s == head.parts[0].session)
        && ask
            .not_app
            .as_deref()
            .is_none_or(|a| a == head.parts[0].app);
    if asking && ask.session.as_deref() != Some(head.parts[0].session) {
        let went_on: Vec<String> = members[..holder]
            .iter()
            .filter(|m| m.last() > head.at)
            .map(|m| format!("{} session {}", m.name().0, m.name().1))
            .collect();
        let mut text =
            "This session is where that work was last resumed: there is nothing newer to pick up."
                .to_string();
        if !went_on.is_empty() {
            text.push_str(&format!(
                " A session it came from went on afterwards ({}): to read that one, resume_session with its \
                 session_id and exact true.",
                went_on.join(", ")
            ));
        }
        return Ok(json!({"session_id": null, "chain": chain, "members": listed, "text": text}));
    }
    let (parts, repo) = (&head.parts, head.repo.clone());
    let budget = ask.bytes.unwrap_or(HANDOFF).clamp(2 << 10, HANDOFF_MAX);
    // From its last part back: the turns that fit, and on to the last thing the person said.
    let (mut tail, mut size, mut read) = (Vec::<Turn>::new(), 0, Vec::<&str>::new());
    let mut whole = true;
    for (i, p) in parts.iter().enumerate().rev() {
        let said = tail.iter().any(|t| t.role == "user");
        if size >= budget && (said || read.len() >= 6) {
            whole = false;
            break;
        }
        let ids = vec![p.id.to_string()];
        let mut bodies = Box::pin(store.episode_body_stream(pinned.scope(), ids, 1).await?);
        let Some((_, Some(body))) = bodies.next().await else {
            continue;
        };
        let mut turns = rows_of(p, &repo, &body).0;
        size += turns.iter().map(|t| shown(t).len() + 2).sum::<usize>();
        turns.append(&mut tail);
        tail = turns;
        read.push(p.id);
        whole = i == 0;
    }
    if tail.is_empty() {
        return Ok(none(nothing));
    }
    // How the chain opens: what the session it began with was asked first, else what this one was.
    let first = parts[0];
    let opened = members.iter().find(|m| m.name() == root).unwrap_or(head);
    let began_here = opened.name() == head.name();
    let asked = match began_here && read.contains(&first.id) {
        true => tail
            .iter()
            .find(|t| t.role == "user")
            .map(|t| t.text.clone()),
        false => {
            let p = opened.parts[0];
            let ids = vec![p.id.to_string()];
            let mut bodies = Box::pin(store.episode_body_stream(pinned.scope(), ids, 1).await?);
            match bodies.next().await {
                Some((_, Some(body))) => rows_of(p, &opened.repo, &body)
                    .0
                    .into_iter()
                    .find(|t| t.role == "user")
                    .map(|t| t.text),
                _ => None,
            }
        }
    };
    // The turns shown: from the end back while they fit, and the last thing the person said if that left it out.
    let (mut kept, mut used) = (Vec::<String>::new(), 0);
    let mut from = tail.len();
    for (i, t) in tail.iter().enumerate().rev() {
        let s = shown(t);
        if used + s.len() + 2 > budget && !kept.is_empty() {
            break;
        }
        used += s.len() + 2;
        kept.push(s);
        from = i;
    }
    let said = tail[..from].iter().rposition(|t| t.role == "user");
    let has_said = tail[from..].iter().any(|t| t.role == "user");
    let mut shown_turns = kept.len();
    // Whether what it first asked, which the handoff opens with, is the last thing the person said.
    let opening = began_here
        && read.contains(&first.id)
        && tail.iter().position(|t| t.role == "user") == said;
    let mut gap = false;
    if let (false, Some(i)) = (has_said, said) {
        gap = true;
        kept.push(format!("[… {} turns between are left out …]", from - i - 1));
        if !opening {
            kept.push(shown(&tail[i]));
            shown_turns += 1;
        }
        from = i;
    }
    kept.reverse();
    let whole = whole && from == 0 && !gap;
    let (app, session) = (first.app, first.session);
    let at = last(parts);
    let first_seq = tail.get(from).map(|t| numbered(t.seq).1);
    let document = format!("{PREFIX}{app}/{session}/");
    let ago = |t: i64| crate::sessions::ago(crate::now_micros() - t);
    let mut text = format!(
        "{HANDOFF_HEAD}{app} session {session} in {repo}, last kept {}; chain {}/{}).",
        ago(at),
        root.0,
        root.1
    );
    text.push_str(
        "\nThis is the person's own earlier session with another agent, as AmpUp Memory keeps it: carry it on from \
         where it stops. Don't redo what it shows done, and look at the working tree before relying on what it says \
         of files, which may have changed since.",
    );
    if members.len() > 1 {
        // In the order each took it up. The session it began in is first, and is named again where it took the
        // work back later (it then stands where it last took it up).
        let mut path: Vec<String> = members.iter().map(|m| m.name().0).collect();
        if members[0].name() != root && members.iter().any(|m| m.name() == root) {
            path.insert(0, root.0.clone());
        }
        text.push_str(&format!(
            "\nIt is one piece of work carried from agent to agent ({}), and {} names it in each of them: this is \
             the session it was last taken up in, {}.",
            path.join(", then "),
            root.1,
            ago(head.at)
        ));
    }
    // A session of the chain that went on after this one took it up: a branch, which isn't read here.
    let went_on: Vec<String> = members[..holder]
        .iter()
        .filter(|m| head.at > 0 && m.last() > head.at)
        .map(|m| {
            format!(
                "{} session {} (last kept {})",
                m.name().0,
                m.name().1,
                ago(m.last())
            )
        })
        .collect();
    if !went_on.is_empty() {
        text.push_str(&format!(
            "\nA session it came from went on after that, and its later turns are not in this: {}. To read that \
             one, resume_session with its session_id and exact true.",
            went_on.join("; ")
        ));
    }
    let about = head.about.clone().unwrap_or(Value::Null);
    if about["stopped"] == "usage_limit" {
        let now = crate::now_micros() / 1_000_000;
        let clears = match about["stopped_until"].as_i64().map(|t| t - now) {
            Some(left) if left > 0 => format!(
                " (its agent says that limit clears in about {})",
                wait_words(left)
            ),
            Some(_) => {
                " (that limit has cleared since, so the person can also go on in that agent)"
                    .to_string()
            }
            None => String::new(),
        };
        text.push_str(&format!(
            "\nIts agent stopped it at a usage limit{clears}, in the middle of a turn: the last step may be half \
             done, so check what it left before carrying on."
        ));
    }
    let co = &about["checkout"];
    if let Some(branch) = co["branch"].as_str().or(co["head"].as_str()) {
        let mut line = format!("\nIts checkout was last on {branch}");
        if let (true, Some(h)) = (co["branch"].is_string(), co["head"].as_str()) {
            line.push_str(&format!(" at {}", h.chars().take(12).collect::<String>()));
        }
        if let Some(r) = co["remote"].as_str() {
            line.push_str(&format!(" of {r}"));
        }
        let ahead = co["ahead"].as_u64().unwrap_or(0);
        line.push_str(&match (co["dirty"].as_u64(), ahead) {
            (Some(0), 0) => ", with nothing uncommitted or unpushed.".to_string(),
            // Its uncommitted files weren't counted (its client couldn't without running a program of the checkout).
            (None, 0) => ", with nothing unpushed; its uncommitted files weren't counted.".to_string(),
            (None, _) => format!(
                ", with commits no remote has ({ahead}), and its uncommitted files weren't counted: those are only \
                 on the machine it ran on, so on another machine its last changes may be missing."
            ),
            (Some(dirty), _) => format!(
                ", with uncommitted files ({dirty}) or commits no remote has ({ahead}): those are only on the \
                 machine it ran on, so on another machine its last changes may be missing."
            ),
        });
        text.push_str(&line);
    }
    if let Some(a) = asked.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        text.push_str(&format!(
            "\n\nIt began with:\n  {}",
            cut(a, ASKED).replace('\n', "\n  ")
        ));
    }
    text.push_str(&match whole && began_here {
        true => "\n\nAll of its turns, oldest first:".to_string(),
        false => format!(
            "\n\nIts last {shown_turns} turns, oldest first (what came before is left out):"
        ),
    });
    for k in &kept {
        text.push_str("\n\n");
        text.push_str(k);
    }
    text.push_str(&format!(
        "\n\nThat is where it stopped. A turn cut short, or what came before: search_sessions with session_id \
         {session}, or get_episode with document {document} (its parts read here: {})",
        read.iter().rev().copied().collect::<Vec<_>>().join(", ")
    ));
    Ok(json!({
        "session_id": session,
        "app": app,
        "repo": repo,
        "title": asked.as_deref().and_then(|a| a.lines().find(|l| !l.trim().is_empty()))
            .map(|l| l.trim().chars().take(TITLE).collect::<String>()),
        "last_at": crate::audit::rfc3339(at),
        "turns": shown_turns,
        "from_seq": first_seq,
        "whole": whole && began_here,
        "document": document,
        "episodes": read.iter().rev().collect::<Vec<_>>(),
        "chain": chain,
        "members": listed,
        "checkout": about["checkout"],
        "stopped": about["stopped"],
        "stopped_until": about["stopped_until"],
        "text": text,
    }))
}

/// The parts each author's index was last found to hold, as a digest, by the index's place: one the memory still says
/// the same of isn't opened again by this process. A number an author.
static HELD: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

/// Brings `scope`'s turn indexes up to date with the transcripts it keeps: each author's gains the parts it doesn't
/// hold, newest first, and loses those no longer current (forgotten, aged out, replaced by a longer send), out of its
/// files too; an author with none left loses theirs whole. At `night` each is tidied besides. Whether everything is
/// done: a round stops after [`ROUND`], and the next goes on. The caller holds the scope's index turn.
pub async fn sync(store: &Store, scope: &Scope, night: bool) -> Result<bool> {
    let started = Instant::now();
    let pinned = store.pin(scope, crate::MAIN).await?;
    let kept = crate::transcripts::kept_at(store, scope, pinned.vis()).await?;
    let mut by: BTreeMap<String, Vec<(Part, &str)>> = BTreeMap::new();
    for k in &kept {
        // A key has no sessions of its own to read.
        if k.author.starts_with("key:") {
            continue;
        }
        let of = by.entry(index::author_key(&k.author)).or_default();
        of.extend(k.parts.iter().map(|p| {
            let part = Part {
                id: &p.1,
                app: &k.harness,
                session: &k.session,
                from: p.0,
                at: p.2,
            };
            (part, k.repo.as_str())
        }));
    }
    let root = index::root(store, scope);
    let there: HashSet<String> = index::authors(store, scope).await?.into_iter().collect();
    for key in there.iter().filter(|k| !by.contains_key(*k)) {
        index::remove(store, scope, key).await?;
        HELD.lock().unwrap().remove(&format!("{root}/{key}"));
    }
    let mut done = true;
    for (key, parts) in by {
        if started.elapsed() > ROUND {
            done = false;
            break;
        }
        let digest = digest(&parts);
        let place = format!("{root}/{key}");
        let same = there.contains(&key) && HELD.lock().unwrap().get(&place) == Some(&digest);
        if same && !night {
            continue;
        }
        match index::writing(author(store, scope, &key, parts, started, night)).await {
            Ok(true) => {
                HELD.lock().unwrap().insert(place, digest);
            }
            Ok(false) => done = false,
            // Files of it are gone (its namespace's indexes were dropped meanwhile): built again whole.
            Err(e) if index::replaced(&e) => {
                eprintln!("memstore: a turn index of {scope} is missing files, built again: {e:#}");
                index::remove(store, scope, &key).await?;
                HELD.lock().unwrap().remove(&place);
                done = false;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// [`sync`] until everything is done, holding the scope's index turn, so no server's round writes beside it.
pub async fn sync_now(store: &Store, scope: &Scope) -> Result<()> {
    let wait = chrono::Utc::now() + chrono::Duration::minutes(2);
    let turn = crate::server::writer::Turn::acquire(store, &format!("index:{scope}"), wait).await?;
    let writing = turn.store(store);
    let done = async {
        while !sync(&writing, scope, false).await? {}
        Ok(())
    }
    .await;
    turn.finish().await;
    done
}

fn digest(parts: &[(Part, &str)]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut ids: Vec<&str> = parts.iter().map(|(p, _)| p.id).collect();
    ids.sort_unstable();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ids.hash(&mut h);
    h.finish()
}

/// [`sync`] of one author's index, to hold `parts` (each with its repo). Whether it holds them all.
async fn author(
    store: &Store,
    scope: &Scope,
    key: &str,
    mut parts: Vec<(Part<'_>, &str)>,
    started: Instant,
    night: bool,
) -> Result<bool> {
    let ds = index::open(store, scope, key).await?;
    let held: HashSet<String> = match &ds {
        Some(ds) => index::parts(ds).await?.into_keys().collect(),
        None => HashSet::new(),
    };
    let wanted: HashSet<&str> = parts.iter().map(|(p, _)| p.id).collect();
    let gone: HashSet<String> = held
        .iter()
        .filter(|id| !wanted.contains(id.as_str()))
        .cloned()
        .collect();
    if let Some(ds) = ds.filter(|_| !gone.is_empty()) {
        match gone.len() == held.len() {
            true => index::remove(store, scope, key).await?,
            false => index::drop_parts(store, scope, key, ds, &gone).await?,
        }
    }
    parts.retain(|(p, _)| !held.contains(p.id));
    parts.sort_by_key(|(p, _)| std::cmp::Reverse((p.at, p.from)));
    let ids = parts.iter().map(|(p, _)| p.id.to_string()).collect();
    let mut bodies = Box::pin(store.episode_body_stream(scope, ids, READS).await?);
    let (mut rows, mut bytes, mut all) = (vec![], 0, true);
    let mut left = parts.into_iter();
    while let (Some((_, body)), Some((p, repo))) = (bodies.next().await, left.next()) {
        // Unreadable now: not held, so searches read it from its text and the next round tries again.
        let Some(body) = body else {
            all = false;
            continue;
        };
        let (turns, opening) = rows_of(&p, repo, &body);
        for mut t in turns {
            t.text.truncate(t.text.floor_char_boundary(INDEXED));
            bytes += t.text.len() + 256;
            rows.push(t);
        }
        rows.push(
            Turn {
                episode_id: p.id.into(),
                app: p.app.into(),
                session: p.session.into(),
                repo: repo.into(),
                seq: (p.from * STEP) as i64,
                at: opening.began,
                ..Default::default()
            }
            .part(opening.title),
        );
        if bytes >= WRITE_BYTES {
            index::append(store, scope, key, &rows).await?;
            (rows, bytes) = (vec![], 0);
            if started.elapsed() > ROUND && left.len() > 0 {
                all = false;
                break;
            }
        }
    }
    if !rows.is_empty() {
        index::append(store, scope, key, &rows).await?;
    }
    index::finish(store, scope, key, night).await?;
    Ok(all)
}
