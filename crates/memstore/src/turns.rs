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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::StreamExt;
use serde_json::{Value, json};

use crate::people::directory::user_id;
use crate::search::turns::{self as index, Filter, Open, Turn};
use crate::transcripts::{PREFIX, author_of, ended, parsed};
use crate::{Principal, Scope, Session, Store};

/// Turn numbers a part has room for: more than the paragraphs of the longest part kept.
const STEP: u64 = 1_000_000;
/// The last entry a part may start at to have numbers a JSON reader keeps whole (2^53).
const LAST_FROM: u64 = 9_000_000_000;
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

/// Every part the reader sees now, by episode id. Whether each is of their own session is its index's to say (theirs
/// holds no other's), or its source's ([`authored`]).
fn current<'a>(pinned: &'a Session, who: &Reader, f: &Filter) -> HashMap<&'a str, Part<'a>> {
    pinned
        .vis()
        .newest_under(PREFIX, &who.0)
        .into_iter()
        .filter_map(|(doc, at, id)| {
            let (app, session, from) = parsed(doc)?;
            let wanted = from <= LAST_FROM
                && f.app.as_deref().is_none_or(|a| a == app)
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

/// A part's turns with their numbers, and its title: the first line of its first prompt.
fn rows_of(p: &Part, repo: &str, body: &[u8]) -> (Vec<Turn>, String) {
    // The line that says how far the part goes is its last paragraph: without it, the others keep their numbers.
    let body = String::from_utf8_lossy(body);
    let turns: Vec<Turn> = turns_in(ended(&body, p.from).0)
        .into_iter()
        .map(|(i, role, text)| Turn {
            episode_id: p.id.into(),
            app: p.app.into(),
            session: p.session.into(),
            repo: repo.into(),
            seq: (p.from * STEP + i.min(STEP - 1)) as i64,
            role: role.into(),
            at: p.at,
            text,
        })
        .collect();
    let title = turns
        .iter()
        .find(|t| t.role == "user")
        .and_then(|t| t.text.lines().find(|l| !l.trim().is_empty()))
        .map(|l| l.trim().chars().take(TITLE).collect())
        .unwrap_or_default();
    (turns, title)
}

fn hit(t: &Turn) -> Value {
    json!({
        "session_id": t.session,
        "app": t.app,
        "repo": t.repo,
        "seq": t.seq,
        "role": t.role,
        "at": crate::audit::rfc3339(t.at),
        "episode_id": t.episode_id,
        "unit": t.seq as u64 % STEP,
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

/// The row of each of the reader's parts their index holds: its repo and title.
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
/// with its title. Whether that was all of them.
async fn tail(
    store: &Store,
    scope: &Scope,
    pinned: &Session,
    who: &Reader,
    mut parts: Vec<&Part<'_>>,
    mut each: impl FnMut(&Part, Vec<Turn>, String),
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
        let (turns, title) = rows_of(p, &repos[&id], &body);
        each(p, turns, title);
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
            filter.since.is_none_or(|t| p.at >= t) && filter.until.is_none_or(|t| p.at <= t)
        })
        .collect();
    let all = tail(store, scope, pinned, who, unindexed, |_, turns, _| {
        for mut t in turns {
            if filter.role.as_deref().is_some_and(|r| r != t.role) {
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

/// `POST /turns/search` with no query: the reader's sessions, the one a part was last sent of first.
pub async fn sessions(
    store: &Store,
    pinned: &Session,
    who: Option<&Reader>,
    filter: &Filter,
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
    for (id, t) in held {
        if let Some((id, _)) = now.get_key_value(id.as_str()) {
            said.insert(id, (t.repo, t.text));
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
    let first = |parts: &[&Part]| parts.iter().map(|p| p.at).min().unwrap_or_default();
    all.retain(|p| {
        filter.since.is_none_or(|t| last(p) >= t) && filter.until.is_none_or(|t| first(p) <= t)
    });
    all.sort_by_key(|p| std::cmp::Reverse(last(p)));
    let more = all.len() > limit;
    all.truncate(limit);
    // The titles of the sessions shown whose first part isn't indexed yet, from its text.
    let untitled: Vec<&Part> = all
        .iter()
        .filter_map(|p| p.first().copied())
        .filter(|p| repos.contains_key(p.id))
        .collect();
    let mut titles: HashMap<String, String> = HashMap::new();
    tail(store, scope, pinned, who, untitled, |p, _, title| {
        titles.insert(p.id.to_string(), title);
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
                "first_at": crate::audit::rfc3339(first(parts)),
                "last_at": crate::audit::rfc3339(last(parts)),
            })
        })
        .collect();
    Ok(json!({"sessions": sessions, "more": more}))
}

/// `POST /turns/read`: the turns of the reader's session, in order from number `from`, at most `limit` and about
/// [`PAGE_BYTES`]; `next_seq` where there are more. Of the app its newest part came from, where `filter` names none and
/// two have the id.
pub async fn read(
    store: &Store,
    pinned: &Session,
    who: Option<&Reader>,
    filter: &Filter,
    from: u64,
    limit: usize,
) -> Result<Value> {
    let answer = |turns: Vec<Value>, next: Option<i64>| json!({"session_id": filter.session, "turns": turns, "next_seq": next});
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
    parts.retain(|p| p.app == app && (p.from + 1) * STEP > from);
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
        of.extend(k.parts.iter().filter(|p| p.0 <= LAST_FROM).map(|p| {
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
    turn.finish(&writing).await;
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
        let (turns, title) = rows_of(&p, repo, &body);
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
                at: p.at,
                ..Default::default()
            }
            .part(title),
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
