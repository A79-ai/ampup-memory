//! Messages appended to a person's own session, for any app: `POST /turns` numbers and keeps them, `POST /turns/forget`
//! forgets one, or everything kept of the conversation.
//!
//! **The record** is of the same kind as a transcript's parts ([`crate::transcripts`]): episodes of the author's own,
//! under the same source, so what keeps, hides, ages out, exports and erases those does the same with these, and only
//! their author reads them. A session's messages are numbered from 1 with no gap, and kept in blocks of [`BLOCK`] by
//! number alone: document `transcripts/<app>/<session>/t<first number, 10 digits>`. An append writes its block's
//! messages so far as a new version, so whoever writes a block again only ever writes it fuller. A part sent to
//! `/transcripts` is named by digits alone, so neither route writes over the other's, and one session may hold both.
//!
//! A block's body is running text: a paragraph that says what it is, with what the server needs to go on from it
//! ([`Head`]), then a paragraph to a message, one of a forgotten message too, so paragraph `n` is always the block's
//! `n`th message.
//!
//! **Numbers** are given against the record as it is when the commit lands ([`Store::commit_checked`]): of two servers
//! appending to one session at once one lands, and the other reads again and numbers after it. Forgetting goes the same
//! way, so an append never lands over a forget it didn't see.
//!
//! **Sent again**, a message is known by its id (its digest is kept, not the id): one among the last [`KNOWN`] at least
//! gets the number it has, and one its author forgot is never kept again.
//!
//! **Deleted** by the session's source, what had arrived by then goes, a message still waiting to be kept too; what arrives
//! after it is kept.
//!
//! **Forgotten**, a message's text is in no version of its block anyone reads, by the commit that says so, and a fact
//! that cites one of them goes with it. A whole session's forget is one commit that leaves a [`marker`] no one reads:
//! by it no reader sees any message or part of the session, not even what lands after it
//! ([`memstore_core::SESSION_FORGOTTEN`]), both this route and `/transcripts` refuse what is sent of it from then on,
//! and a purge deletes its text. What the hooks keep of the same conversation goes by the marker too ([`Kept`]): the
//! server's sessions in it ([`crate::sessions`]), their conversation, record and row, and the hook's note. They answer
//! what is sent later as forgotten and keep none of it, and still advise. The marker is its author's: another person's
//! session of the same id is as it was.
//!
//! **Where an append is stored** is [`Record::read`]'s and [`Record::land`]'s to say, and nothing else's here.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use futures::StreamExt;
use memstore_core::{Checked, loads};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Digest;

use crate::people::directory::{Directory, user_id};
use crate::transcripts::{PREFIX, SOURCE, author_of, id_ok, refuse, repo_ok};
use crate::{Episode, FORGOTTEN, MAIN, Principal, Scope, Session, Store};

/// Numbers a block has room for.
pub const BLOCK: u64 = 200;
/// The messages before a block it knows the ids of: with its own, what a message sent again is looked for among.
const KNOWN: usize = 200;
const MAX_MESSAGES: usize = 200;
const MAX_MESSAGE: usize = 256 << 10;
const MAX_APPEND: usize = 2 << 20;
/// Bytes of messages one session keeps.
const MAX_SESSION: u64 = 32 << 20;
/// Longest message id, tool name or app name, in characters.
const MAX_NAME: usize = 256;
/// How often an append that found the session changed under it is worked out again.
const TRIES: u32 = 8;
/// The same of a forget, which waits less between tries: one gets through while others go on sending.
const FORGET_TRIES: u32 = 40;
/// How long an append waits for its turn, at its session and where the catalog limits a table's updates.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(20);
/// After how long an append sends nothing more: it had its turn, and others kept landing first.
const GIVES_UP: std::time::Duration = std::time::Duration::from_secs(30);
const ROLES: [&str; 3] = ["user", "assistant", "tool"];

/// The session kept changing under this write, and nothing was kept: to be sent again.
#[derive(Debug)]
pub struct Busy;
impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("others are writing to this memory: nothing was kept, send it again")
    }
}
impl std::error::Error for Busy {}

/// The document of the block whose first number is `first`; of 0, what says the session was forgotten.
fn document(app: &str, session: &str, first: u64) -> String {
    format!("{PREFIX}{app}/{session}/t{first:010}")
}

/// A block's document's first number, and none for a part's.
fn first_of(doc: &str) -> Option<u64> {
    doc.rsplit('/').next()?.strip_prefix('t')?.parse().ok()
}

fn block_of(seq: u64) -> u64 {
    (seq - 1) / BLOCK * BLOCK + 1
}

/// The document that says a session's author forgot it whole: it takes no message and no part from then on.
fn marker(app: &str, session: &str) -> String {
    format!(
        "{PREFIX}{app}/{session}{}",
        memstore_core::SESSION_FORGOTTEN
    )
}

fn digest(id: &str) -> String {
    crate::auth::hex(&sha2::Sha256::digest(id.as_bytes()))[..16].to_string()
}

/// What a block says of itself and of the session before it.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Head {
    first: u64,
    /// Bytes of the session's messages before this block.
    #[serde(default)]
    bytes: u64,
    /// The ids of the messages just before this block, in order.
    #[serde(default)]
    before: Vec<String>,
    /// The session's forgotten messages known when this was written: id and number.
    #[serde(default)]
    gone: Vec<(String, u64)>,
    /// The block's own messages: id, when, role.
    #[serde(default)]
    messages: Vec<(String, i64, String)>,
}

struct Block {
    head: Head,
    /// Each message's paragraph; None where it was forgotten.
    said: Vec<Option<String>>,
}

/// A block's message as it is read.
pub(crate) struct Message {
    pub seq: u64,
    pub role: &'static str,
    pub at: i64,
    pub text: String,
}

impl Block {
    fn starting(first: u64) -> Block {
        Block {
            head: Head {
                first,
                ..Default::default()
            },
            said: vec![],
        }
    }

    fn parse(body: &[u8]) -> Option<Block> {
        let text = String::from_utf8_lossy(body);
        let mut paragraphs = text.split("\n\n");
        let head: Head =
            serde_json::from_str(paragraphs.next()?.split_once('\n')?.1.trim()).ok()?;
        let gone: HashSet<u64> = head.gone.iter().map(|(_, n)| *n).collect();
        let said: Vec<Option<String>> = paragraphs
            .zip(head.first..)
            .map(|(p, n)| (!gone.contains(&n)).then(|| p.to_string()))
            .collect();
        (said.len() == head.messages.len()).then_some(Block { head, said })
    }

    fn body(&self, app: &str, session: &str) -> String {
        let mut out = format!(
            "Session {session} of {app}: its messages from {} on, as they were sent to /turns.\n  {}",
            self.head.first,
            json!(self.head)
        );
        for p in &self.said {
            out.push_str("\n\n");
            out.push_str(
                p.as_deref()
                    .unwrap_or("Forgotten:\n  [its author forgot this message]"),
            );
        }
        out
    }

    /// The number after its last.
    fn next(&self) -> u64 {
        self.head.first + self.said.len() as u64
    }

    fn bytes(&self) -> u64 {
        self.said.iter().flatten().map(|p| p.len() as u64).sum()
    }

    /// Takes the text of message `seq` out.
    fn forget(&mut self, seq: u64) {
        let i = (seq - self.head.first) as usize;
        self.said[i] = None;
        self.know_gone(self.head.messages[i].0.clone(), seq);
    }

    fn know_gone(&mut self, id: String, seq: u64) {
        if !self.head.gone.iter().any(|(_, n)| *n == seq) {
            self.head.gone.push((id, seq));
        }
    }

    /// The block after this one, which is full, or of which only the first number is known.
    fn after(&self) -> Block {
        let mut before = self.head.before.clone();
        before.extend(self.head.messages.iter().map(|m| m.0.clone()));
        Block {
            head: Head {
                first: self.head.first + BLOCK,
                bytes: self.head.bytes + self.bytes(),
                before: before.split_off(before.len().saturating_sub(KNOWN)),
                gone: self.head.gone.clone(),
                messages: vec![],
            },
            said: vec![],
        }
    }

    /// The messages it knows the numbers of, by id, and whether each was forgotten.
    fn known(&self) -> HashMap<String, (u64, bool)> {
        let start = self.head.first - self.head.before.len() as u64;
        let mut out: HashMap<String, (u64, bool)> = self
            .head
            .before
            .iter()
            .chain(self.head.messages.iter().map(|m| &m.0))
            .cloned()
            .zip((start..).map(|n| (n, false)))
            .collect();
        out.extend(
            self.head
                .gone
                .iter()
                .map(|(id, n)| (id.clone(), (*n, true))),
        );
        out
    }
}

/// The messages of a block's `body`, but those forgotten, and when its earliest was, forgotten or not: an append or a
/// forget dates the block's document anew.
pub(crate) fn messages_in(body: &[u8]) -> (Vec<Message>, Option<i64>) {
    let Some(b) = Block::parse(body) else {
        return (vec![], None);
    };
    let head = b.head;
    let began = head.messages.iter().map(|m| m.1).min();
    let messages = b
        .said
        .into_iter()
        .zip(head.messages)
        .zip(head.first..)
        .filter_map(|((p, (_, at, role)), seq)| {
            let p = p?;
            let role = ROLES.into_iter().find(|r| *r == role)?;
            let (line, said) = p.split_once('\n').unwrap_or((&p, ""));
            let said: Vec<&str> = said
                .split('\n')
                .map(|l| l.strip_prefix("  ").unwrap_or(l))
                .collect();
            // A tool's heading says which tool.
            let heading = line.trim_end_matches(':');
            let text = match (heading, said.join("\n")) {
                ("User" | "Assistant", t) => t,
                (h, t) if t.is_empty() => h.to_string(),
                (h, t) => format!("{h}\n{t}"),
            };
            Some(Message {
                seq,
                role,
                at,
                text,
            })
        })
        .collect();
    (messages, began)
}

/// When each of the blocks `ids` began ([`messages_in`]), of those whose text can be read.
pub(crate) async fn began(
    store: &Store,
    scope: &Scope,
    ids: Vec<String>,
) -> Result<HashMap<String, i64>> {
    let mut out = HashMap::new();
    let mut bodies = Box::pin(store.episode_body_stream(scope, ids, 4).await?);
    while let Some((id, body)) = bodies.next().await {
        if let Some(at) = body.and_then(|b| messages_in(&b).1) {
            out.insert(id, at);
        }
    }
    Ok(out)
}

/// The paragraph after a block's first that holds message `seq`.
pub(crate) fn unit_of(seq: u64) -> u64 {
    seq - block_of(seq) + 1
}

/// `text` as one paragraph: what follows its first line indented, no line of it empty.
fn paragraph(text: &str) -> String {
    let mut lines = text.split('\n').map(|l| l.trim_end_matches('\r'));
    let mut out = lines.next().unwrap_or_default().to_string();
    for l in lines {
        out.push('\n');
        if !l.starts_with("  ") {
            out.push_str("  ");
        }
        out.push_str(l);
    }
    out
}

/// A message as it was sent.
struct Sent {
    id: String,
    digest: String,
    role: String,
    tool: Option<String>,
    content: String,
    at: i64,
}

impl Sent {
    /// Its paragraph, with what the memory itself holds, what looks like a secret and (`pii`) personal identifiers
    /// taken out, as of a transcript's part.
    fn said(&self, seq: u64, pii: bool) -> String {
        let heading = match (self.role.as_str(), self.tool.as_deref()) {
            ("user", _) => "User:".to_string(),
            ("tool", t) => format!("Result of {} (call {seq}):", t.unwrap_or("a tool")),
            (_, Some(t)) => format!("Assistant called {t} (call {seq}):"),
            (_, None) => "Assistant:".to_string(),
        };
        let mut raw = heading;
        if !self.content.is_empty() {
            for l in self.content.split('\n') {
                raw.push_str("\n  ");
                raw.push_str(l);
            }
        }
        let clean = crate::hook::redact(&crate::hook::without_memory(&raw));
        let clean = match pii {
            true => crate::pii::redact(&clean).0,
            false => clean,
        };
        paragraph(match clean.trim().is_empty() {
            true => "Assistant:",
            false => &clean,
        })
    }
}

fn sent(args: &Value) -> Result<Vec<Sent>> {
    let Some(list) = args["messages"].as_array().filter(|l| !l.is_empty()) else {
        return Err(refuse(
            "messages is a list of {id, role, content, at?, tool?}",
        ));
    };
    if list.len() > MAX_MESSAGES {
        return Err(refuse(format!("at most {MAX_MESSAGES} messages at once")));
    }
    let now = crate::now_micros();
    let name = |v: &Value| -> Option<String> {
        let s = v.as_str()?.trim();
        (!s.is_empty() && s.chars().count() <= MAX_NAME && !s.chars().any(char::is_control))
            .then(|| s.to_string())
    };
    let mut total = 0;
    let mut out = vec![];
    for (i, m) in list.iter().enumerate() {
        let bad = |what: &str| refuse(format!("messages[{i}]: {what}"));
        let Some(id) = name(&m["id"]) else {
            return Err(bad(&format!(
                "id is the client's own id for the message, at most {MAX_NAME} characters"
            )));
        };
        let role = m["role"].as_str().unwrap_or_default();
        if !ROLES.contains(&role) {
            return Err(bad(&format!("role is one of {}", ROLES.join(", "))));
        }
        let tool = match &m["tool"] {
            Value::Null => None,
            t => Some(name(t).ok_or_else(|| bad("tool is a tool's name"))?),
        };
        let content = match &m["content"] {
            Value::String(s) => s.clone(),
            // A call may say nothing but its tool.
            Value::Null if tool.is_some() => String::new(),
            _ => return Err(bad("content is text")),
        };
        if content.trim().is_empty() && tool.is_none() {
            return Err(bad("content is empty"));
        }
        if content.len() > MAX_MESSAGE {
            return Err(bad(&format!("content is at most {} KB", MAX_MESSAGE >> 10)));
        }
        total += content.len();
        let at = match &m["at"] {
            Value::Null => now,
            Value::String(s) => crate::query::schema::parse_instant(s)
                .map_err(|_| bad("at is a time, as 2026-10-21T09:30:00Z"))?,
            v => v
                .as_i64()
                .ok_or_else(|| bad("at is a time, or microseconds since the epoch"))?,
        };
        out.push(Sent {
            digest: digest(&id),
            id,
            role: role.to_string(),
            tool,
            content,
            at: at.clamp(0, now),
        });
    }
    if total > MAX_APPEND {
        return Err(refuse(format!(
            "at most {} MB of messages at once",
            MAX_APPEND >> 20
        )));
    }
    Ok(out)
}

/// The session a request names.
fn named(args: &Value) -> Result<(String, String)> {
    let text = |k: &str| args[k].as_str().unwrap_or_default().trim().to_string();
    let (app, session) = (text("app"), text("session_id"));
    if !id_ok(&app) || app.len() > 64 {
        return Err(refuse(
            "app is the app's short name (letters, digits, '-', '_' and '.', at most 64)",
        ));
    }
    if !id_ok(&session) {
        return Err(refuse(
            "session_id is an id (letters, digits, '-', '_' and '.', at most 128)",
        ));
    }
    Ok((app, session))
}

/// Whether `user` may still write to `scope`: not disabled, not taken out of its org, and the org still there.
fn may(dir: &Directory, scope: &Scope, user: &str) -> bool {
    let id = user_id(user);
    if dir.disabled.get(&id) == Some(&true) {
        return false;
    }
    let Some(org) = scope.org_name() else {
        return true;
    };
    !dir.purging.contains(org)
        && !dir.purged.contains(org)
        && dir.orgs.get(org).is_none_or(|o| !o.removed(&id))
}

/// Every document of a session, whoever's, with each version's id and whether it is gone: what a write was worked out
/// from.
type Print = Vec<(String, Vec<(String, bool)>)>;

fn print(vis: &crate::Vis, under: &str) -> Print {
    vis.document_versions(under)
        .into_iter()
        .map(|(doc, ids)| {
            let ids = ids.into_iter().map(|id| (id.to_string(), vis.is_gone(id)));
            (doc.to_string(), ids.collect())
        })
        .collect()
}

/// What of a session must be as it was read for a write to land.
#[derive(Clone, Copy, PartialEq)]
enum Same {
    /// The appended messages and what says it was forgotten: a transcript's parts change nothing of a number.
    Appended,
    /// What says it was forgotten: a session is marked once.
    Marker,
    Nothing,
}

/// One person's record of one session, as it is now.
struct Record {
    pinned: Session,
    under: String,
    print: Print,
    /// The author's own versions of each document, newest first.
    docs: Vec<(String, Vec<String>)>,
    /// Those not deleted or aged out, as the table holds them, with no body.
    rows: HashMap<String, Episode>,
    /// Whether its author need not be one who may still write here: a delete the server makes in their name
    /// ([`forget_listed`]), which holds for a person who left too.
    for_author: bool,
}

impl Record {
    async fn read(
        store: &Store,
        scope: &Scope,
        who: &Principal,
        app: &str,
        session: &str,
    ) -> Result<Record> {
        let under = format!("{PREFIX}{app}/{session}/");
        store.fresh_visibility(scope, MAIN).await?;
        let pinned = store.pin(scope, MAIN).await?;
        let print = print(pinned.vis(), &under);
        let ids: Vec<&str> = print
            .iter()
            .flat_map(|(_, v)| v.iter().map(|(id, _)| id.as_str()))
            .collect();
        // Two people may have sessions of one id, whose documents then have one name.
        let mine = pinned
            .sourced_by(store, &ids, |s| {
                author_of(s).is_some_and(|a| user_id(a) == user_id(who.user()))
            })
            .await?;
        let docs = print
            .iter()
            .map(|(doc, v)| {
                let ids = v.iter().map(|(id, _)| id).filter(|id| mine.contains(*id));
                (doc.clone(), ids.cloned().collect::<Vec<_>>())
            })
            .filter(|(_, v)| !v.is_empty())
            .collect();
        let rows = store
            .current_episodes_seen_where(scope, pinned.vis(), |_, doc| {
                doc.is_some_and(|d| d.starts_with(&under))
            })
            .await?
            .into_iter()
            .filter(|(id, _)| mine.contains(id))
            .collect();
        Ok(Record {
            pinned,
            under,
            print,
            docs,
            rows,
            for_author: false,
        })
    }

    fn forgotten(&self) -> bool {
        self.docs.iter().any(|(d, _)| first_of(d) == Some(0))
    }

    /// The first number of the last block.
    fn last(&self) -> Option<u64> {
        self.docs.iter().filter_map(|(d, _)| first_of(d)).max()
    }

    fn versions(&self, first: u64) -> &[String] {
        self.docs
            .iter()
            .find(|(d, _)| first_of(d) == Some(first))
            .map_or(&[], |(_, v)| v)
    }

    /// The block `first` at its newest version. One whose author reads it no more (forgotten by its episode's id, or
    /// aged out) says which messages it held, each forgotten; None where its text is gone from storage with it. One that
    /// can't be read, or not whole (a folder's file while it is written over), is [`Busy`]: taken for gone, the next
    /// message would start a block that knows of none forgotten before it.
    async fn block(&self, store: &Store, scope: &Scope, first: u64) -> Result<Option<Block>> {
        let Some(id) = self.versions(first).first() else {
            return Ok(None);
        };
        let hidden = self.pinned.vis().is_gone(id);
        for attempt in 0..3 {
            if attempt > 0 {
                wait(0).await;
            }
            let body = match store.stored_body(scope, id).await {
                Ok(Some(body)) => body,
                Ok(None) if hidden => return Ok(None),
                Ok(None) => continue,
                Err(e) => {
                    eprintln!("turns: a block of a session can't be read: {e:#}");
                    continue;
                }
            };
            // An episode's id says its source and its body.
            let whole = |e: &Episode| Episode::sourced(&e.source, &body, &[]).episode_id == *id;
            if !self.rows.get(id).is_none_or(whole) {
                continue;
            }
            let Some(mut b) = Block::parse(&body) else {
                continue;
            };
            if hidden {
                for seq in b.head.first..b.next() {
                    b.forget(seq);
                }
            }
            return Ok(Some(b));
        }
        Err(Busy.into())
    }

    /// `b` as the next version of its document, dated `at` but past the version it replaces, which readers would go on
    /// reading otherwise.
    fn version(
        &self,
        b: &Block,
        session: (&str, &str),
        source: &str,
        acl: &[String],
        at: i64,
    ) -> Episode {
        let acl: Vec<&str> = acl.iter().map(String::as_str).collect();
        let (app, session) = session;
        let mut ep = Episode::sourced(source, b.body(app, session).as_bytes(), &acl)
            .version_of(&document(app, session, b.head.first))
            .without_text_index();
        let was = self
            .versions(b.head.first)
            .iter()
            .filter_map(|id| self.rows.get(id))
            .map(|e| e.occurred_at)
            .max();
        ep.occurred_at = was.map_or(at, |was| at.max(was + 1));
        ep
    }

    /// The newest row of block `first` its author still reads: whose source and ACL a rewrite of it takes.
    fn row(&self, first: u64) -> Option<&Episode> {
        self.versions(first)
            .iter()
            .filter_map(|id| self.rows.get(id))
            .find(|e| e.acl.iter().any(|a| a != FORGOTTEN))
    }

    /// The same of any block or part.
    fn any_row(&self) -> Option<&Episode> {
        self.docs
            .iter()
            .rev()
            .flat_map(|(_, v)| v)
            .find_map(|id| self.rows.get(id))
    }

    /// The source its messages are kept under: with `repo`, else as before.
    fn source(&self, signed: &str, app: &str, session: &str, repo: Option<&str>) -> String {
        let before = self
            .any_row()
            .and_then(|e| crate::transcript_source(&e.source))
            .and_then(|(_, own)| own.strip_prefix(SOURCE)?.split(':').nth(1));
        let repo = repo.or(before).unwrap_or_default();
        format!("{signed}{SOURCE}{app}:{repo}:{session}")
    }

    /// The versions of `docs` still read by someone, to be read by no one.
    fn narrowed(&self, docs: impl Fn(&str) -> bool) -> Vec<Episode> {
        self.docs
            .iter()
            .filter(|(d, _)| docs(d))
            .flat_map(|(_, v)| v)
            .filter_map(|id| self.rows.get(id))
            .filter_map(unread)
            .collect()
    }

    /// Commits `write` and `narrowed`, if what `same` says of the session is still as this record has it.
    async fn land(
        &self,
        store: &Store,
        who: &Principal,
        write: &[Episode],
        narrowed: &[Episode],
        same: Same,
        deleted: Option<(&str, Option<i64>)>,
    ) -> Result<Checked> {
        let scope = self.pinned.scope();
        let holds = |vis: &crate::Vis| {
            let now = match same {
                Same::Nothing => return true,
                _ => print(vis, &self.under),
            };
            let counts = |p: &&(String, _)| match first_of(&p.0) {
                Some(first) => first == 0 || same == Same::Appended,
                None => false,
            };
            now.iter()
                .filter(counts)
                .eq(self.print.iter().filter(counts))
        };
        store
            .commit_checked(
                scope,
                who.user(),
                write,
                narrowed,
                &holds,
                deleted,
                &|dir| self.for_author || may(dir, scope, who.user()),
            )
            .await
    }
}

/// Episode `e` as no one reads it, dated past the row it replaces. None where no one does already.
fn unread(e: &Episode) -> Option<Episode> {
    if e.acl.iter().all(|a| a == FORGOTTEN) {
        return None;
    }
    Some(Episode {
        acl: vec![FORGOTTEN.to_string()],
        recorded_at: Some(crate::now_micros().max(e.recorded_at.unwrap_or(i64::MIN) + 1)),
        ..e.clone()
    })
}

/// A turn at one person's session in this process, so that its own requests wait for each other instead of racing.
async fn turn(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    app: &str,
    session: &str,
) -> crate::sessions::OneWrite {
    let of = format!("turns:{}:{}:{app}/{session}", store.server_id(), who.user());
    crate::sessions::one_write(scope, &of).await
}

/// After a lost race, a moment that grows, not the same for two servers.
async fn wait(attempt: u32) {
    let ms = 10 + (uuid::Uuid::new_v4().as_u128() % 90) as u64 * u64::from(attempt + 1);
    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
}

/// Who writes, and how what they write is kept: signed `signed`, read by `acl`.
pub struct Writer<'a> {
    pub who: &'a Principal,
    pub acl: &'a [String],
    pub signed: &'a str,
}

/// Whether this server takes appended messages (`AMPUP_MEMORY_APPEND_TURNS=1`): off unless set. Each append is a commit
/// of its own to tables every write shares, and a hosted catalog takes few of those (BigLake: 5 a table every 10 s).
pub fn on() -> bool {
    crate::settings::APPEND_TURNS.get()
}

/// `POST /turns`: keeps `args`' messages at the end of the caller's session, each at the next number, but those it has
/// already. Answers the number of each. `{off: true}` where the scope keeps no transcripts, `{forgotten: true}` where
/// the caller forgot the session.
pub async fn append(store: &Store, scope: &Scope, by: &Writer<'_>, args: &Value) -> Result<Value> {
    let folded = store.directory().await?;
    if !folded.dir.keeps_transcripts(scope) {
        return Ok(json!({"stored": 0, "off": true}));
    }
    let (app, session) = named(args)?;
    let repo = match &args["repo"] {
        Value::Null => None,
        r => Some(
            r.as_str()
                .filter(|r| repo_ok(r))
                .ok_or_else(|| refuse("repo is a name, without ':' or '/'"))?,
        ),
    };
    let messages = sent(args)?;
    let pii = folded.dir.redacts_pii(scope);
    let (of, ends) = (
        format!("{}{SOURCE}{app}:", by.signed),
        format!(":{session}"),
    );
    let its = |s: &str| s.starts_with(&of) && s.ends_with(&ends);
    let arrived = store.arrival(scope, its).await?;
    // Those waiting for the session give up in time too: its author's forget waits behind them.
    let started = std::time::Instant::now();
    let _turn = tokio::time::timeout(PATIENCE, turn(store, scope, by.who, &app, &session))
        .await
        .map_err(|_| Busy)?;
    let (mut attempt, mut slot) = (0, None);
    while attempt < TRIES && started.elapsed() < GIVES_UP {
        let record = Record::read(store, scope, by.who, &app, &session).await?;
        let source = record.source(by.signed, &app, &session, repo);
        if record.forgotten() {
            return Ok(json!({"stored": 0, "forgotten": true}));
        }
        let deleted = store.source_deleted_at(scope, &source).await?;
        let taken = arrived.before(&source, deleted);
        let mut last = match record.last() {
            None => Block::starting(1),
            Some(first) => match record.block(store, scope, first).await? {
                Some(b) => b,
                // How far it went isn't known: on from the next, so no number is given twice.
                None => Block::starting(first + BLOCK),
            },
        };
        let mut known = last.known();
        let mut full: Vec<Block> = vec![];
        let (mut answered, mut stored, mut duplicates) = (vec![], 0, 0);
        for m in &messages {
            let v = match known.get(&m.digest) {
                Some((seq, true)) => json!({"id": m.id, "seq": seq, "forgotten": true}),
                Some((seq, false)) => {
                    duplicates += 1;
                    json!({"id": m.id, "seq": seq})
                }
                None if taken => json!({"id": m.id, "forgotten": true}),
                None => {
                    if last.said.len() as u64 >= BLOCK {
                        let next = last.after();
                        full.push(std::mem::replace(&mut last, next));
                    }
                    let seq = last.next();
                    last.said.push(Some(m.said(seq, pii)));
                    last.head
                        .messages
                        .push((m.digest.clone(), m.at, m.role.clone()));
                    known.insert(m.digest.clone(), (seq, false));
                    stored += 1;
                    json!({"id": m.id, "seq": seq})
                }
            };
            answered.push(v);
        }
        if stored > 0 {
            if last.head.bytes + last.bytes() > MAX_SESSION {
                return Err(refuse(format!(
                    "a session keeps at most {} MB: start another",
                    MAX_SESSION >> 20
                )));
            }
            // The first of `full` may be the block as it was, with nothing new in it.
            let was = record.last().map(|f| (f, record.versions(f).first()));
            let now = crate::now_micros();
            let blocks: Vec<Episode> = full
                .iter()
                .chain([&last])
                .map(|b| record.version(b, (&app, &session), &source, by.acl, now))
                .filter(|e| {
                    was.is_none_or(|(f, id)| {
                        id != Some(&e.episode_id)
                            || e.document.as_deref() != Some(&document(&app, &session, f))
                    })
                })
                .collect();
            // Where the catalog limits a table's updates, what is written is worked out once an append may send one.
            if slot.is_none() {
                let patience = PATIENCE.saturating_sub(started.elapsed());
                slot = loads::append_turn(&loads::ledger(), patience)
                    .await
                    .map_err(|_| Busy)?;
                if slot.is_some() {
                    continue;
                }
            }
            let deleted = Some((source.as_str(), deleted));
            let landing = record.land(store, by.who, &blocks, &[], Same::Appended, deleted);
            match loads::appending(started + GIVES_UP, landing).await? {
                Checked::Committed => {}
                Checked::Refused => return Err(gone(by.who)),
                Checked::Changed => {
                    slot = None;
                    wait(attempt).await;
                    attempt += 1;
                    continue;
                }
            }
        }
        let numbers: Vec<u64> = answered
            .iter()
            .filter(|v| v["forgotten"] != true)
            .filter_map(|v| v["seq"].as_u64())
            .collect();
        return Ok(json!({
            "stored": stored,
            "duplicates": duplicates,
            "first_seq": numbers.iter().min(),
            "last_seq": numbers.iter().max(),
            "messages": answered,
        }));
    }
    Err(Busy.into())
}

fn gone(who: &Principal) -> anyhow::Error {
    crate::runs::Refused(format!("{} may no longer write here", who.user())).into()
}

/// Whether `who` forgot their session `session` of `app` whole, as `pinned` has it.
pub(crate) async fn forgotten(
    store: &Store,
    pinned: &Session,
    who: &Principal,
    app: &str,
    session: &str,
) -> Result<bool> {
    let doc = marker(app, session);
    let ids: Vec<&str> = pinned
        .vis()
        .document_versions(&doc)
        .into_iter()
        .flat_map(|(_, v)| v)
        .collect();
    let mine = pinned
        .sourced_by(store, &ids, |s| {
            author_of(s).is_some_and(|a| user_id(a) == user_id(who.user()))
        })
        .await?;
    Ok(!mine.is_empty())
}

/// After a part was kept: whether its author had forgotten the session through a server this one hadn't heard from
/// yet, and so whether the part went as it landed.
pub(crate) async fn forgotten_since(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    app: &str,
    session: &str,
) -> Result<bool> {
    let vis = store.fresh_visibility(scope, MAIN).await?;
    if vis.document_versions(&marker(app, session)).is_empty() {
        return Ok(false);
    }
    let pinned = store.pin(scope, MAIN).await?;
    forgotten(store, &pinned, who, app, session).await
}

/// `POST /turns/forget`: forgets message `seq` of the caller's session, or with none everything kept of the conversation:
/// the blocks appended here, the parts sent to `/transcripts`, a Claude Code session's OpenTelemetry copies, and what the
/// hooks keep of it as sessions of the server's own ([`crate::sessions`]: the conversation, the end's record, the row) with
/// their note of it. What was learned from it stays, and what its author asked to be remembered. Committed when it answers: no version of what held a forgotten message is read again, nor a
/// fact that cites one, and neither it nor any message or part of a forgotten session is kept again. `copies_of`: who
/// the OpenTelemetry copies must name to be theirs (none: whoever, on a server with one caller). `{forgotten: false}`
/// where the caller has no such message. A session is forgotten from now on also where nothing of it was found
/// (`{found: false}`): another server may hold it, not stored yet. That is said alike of an id no one has and of
/// somebody else's session, which stays as it is.
pub async fn forget(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    signed: &str,
    copies_of: Option<&str>,
    args: &Value,
) -> Result<Value> {
    let (app, session) = named(args)?;
    // The server's own name for the sessions deleted by their ids (`session_delete`): no harness's.
    if app == memstore_core::DELETED_APP {
        return Err(refuse("app: not a name a harness has"));
    }
    let seq = match &args["seq"] {
        Value::Null => None,
        v => Some(
            v.as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| refuse("seq is a message's number, 1 or more"))?,
        ),
    };
    let what = seq.map_or(What::Session(signed, true), What::Message);
    let found = take(store, scope, who, copies_of, (&app, &session), what).await?;
    let mut v = json!({"app": app, "session_id": session, "forgotten": seq.is_none() || found});
    match seq {
        Some(seq) => v["seq"] = json!(seq),
        None => {
            v["found"] = json!(found);
            v["why"] = json!(match found {
                true => crate::sessions::FORGOTTEN_WHOLE,
                false => crate::sessions::FORGOTTEN_AHEAD,
            });
        }
    }
    Ok(v)
}

/// Forgets conversation `session` of `app` whole for `who`, its author, as [`forget`] does: for a delete of a session
/// the server listed (`session_delete`), made by the author or their org's admin. Whether anything of it was found.
/// Marked either way, and never refused for how many its author marked today: the session is one the server holds,
/// not any id a caller made up.
pub(crate) async fn forget_listed(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    signed: &str,
    copies_of: Option<&str>,
    of: (&str, &str),
) -> Result<bool> {
    let what = What::Session(signed, false);
    take(store, scope, who, copies_of, of, what).await
}

/// Whether `app` and `session` name a conversation ([`forget`]'s own check), for a caller that checks before it
/// changes anything.
pub(crate) fn names(app: &str, session: &str) -> bool {
    id_ok(app) && app.len() <= 64 && id_ok(session)
}

/// `forget_memory` and `/forget` of episode `id`, a version of block `doc`: forgets every message of the block. Whether
/// it is the caller's.
pub(crate) async fn forget_block(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    copies_of: Option<&str>,
    doc: &str,
) -> Result<bool> {
    let Some((app, session, _)) = crate::transcripts::parsed(doc) else {
        return Ok(false);
    };
    match first_of(doc) {
        None | Some(0) => Ok(false),
        Some(first) => {
            let what = What::Block(first);
            take(store, scope, who, copies_of, (app, session), what).await
        }
    }
}

/// What of a session is forgotten.
#[derive(Clone, Copy)]
enum What<'a> {
    /// All of it, by who signs so; and whether a mark of one nothing was found of counts against its author's marks a
    /// day ([`room_to_mark`]): not one the server makes for a delete of a session it listed ([`forget_listed`]).
    Session(&'a str, bool),
    Message(u64),
    /// Every message of the block from this number on.
    Block(u64),
}

/// Forgets `what` of the caller's session. Whether they have it (or had, and forgot it already); of a whole session,
/// marked either way, whether anything of it was found.
async fn take(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    copies_of: Option<&str>,
    of: (&str, &str),
    what: What<'_>,
) -> Result<bool> {
    let (app, session) = of;
    // A whole session's lands whatever else does, so it waits for no append queued for a turn, only for another such
    // forget of it, which leaves this one nothing to mark.
    let _turn = match what {
        What::Session(..) => turn(store, scope, who, app, &format!("{session}/forgotten")).await,
        _ => turn(store, scope, who, app, session).await,
    };
    let unfinished = |e: anyhow::Error| {
        eprintln!("forget in {scope}: not finished: {e:#}");
        crate::NotFinished::some()
    };
    for _ in 0..FORGET_TRIES {
        let mut record = Record::read(store, scope, who, app, session).await?;
        // One the server makes for a delete of a session it listed is neither counted nor its author's own write.
        let counted = !matches!(what, What::Session(_, false));
        record.for_author = !counted;
        let kept = match what {
            What::Session(..) => {
                Kept::read(store, scope, &record.pinned, who, app, session).await?
            }
            _ => Kept::default(),
        };
        let whole = matches!(what, What::Session(..));
        if record.docs.is_empty() && !whole {
            return Ok(false);
        }
        // Of a session marked before, the mark alone is nothing found.
        let mut found = record.docs.iter().any(|(d, _)| first_of(d) != Some(0))
            || !kept.sessions.is_empty()
            || !kept.rows.is_empty();
        let now = crate::now_micros();
        let mut same = Same::Appended;
        let (write, mut narrowed) = match what {
            // Nothing is left of it but a copy that came since.
            _ if record.forgotten() => {
                same = Same::Nothing;
                (vec![], vec![])
            }
            What::Session(signed, _) => {
                // Whatever lands meanwhile goes too, by what says the session was forgotten.
                same = Same::Marker;
                let says = |name: &str| {
                    let source = record.source(signed, app, name, None);
                    let mut e =
                        Episode::sourced(&source, b"Its author forgot this session.", &[FORGOTTEN])
                            .version_of(&marker(app, name))
                            .without_text_index();
                    e.occurred_at = now;
                    e
                };
                // A session whose row this server still holds is lost with it if it stops, and with the row, which
                // conversation the session ran in: its own id says so too, and its next call opens nothing.
                let held = kept.sessions.iter();
                let held = held.filter_map(|id| crate::sessions::held_as(store, scope, id));
                let write = held.chain([session]).map(says).collect();
                (write, record.narrowed(|_| true))
            }
            What::Message(_) | What::Block(_) => {
                let (first, seqs) = match what {
                    What::Message(n) => (block_of(n), n..n + 1),
                    What::Block(n) => (n, n..n + BLOCK),
                    What::Session(..) => unreachable!(),
                };
                let Some(mut b) = record.block(store, scope, first).await? else {
                    return Ok(false);
                };
                if seqs.start >= b.next() {
                    return Ok(false);
                }
                let mut ids = vec![];
                for seq in seqs.start..seqs.end.min(b.next()) {
                    let i = (seq - first) as usize;
                    if b.said[i].is_some() {
                        ids.push((b.head.messages[i].0.clone(), seq));
                        b.forget(seq);
                    }
                }
                let Some(row) = record.row(first).filter(|_| !ids.is_empty()) else {
                    return Ok(true);
                };
                let mut write = vec![record.version(&b, of, &row.source, &row.acl, now)];
                // The last block says it too: what is sent is looked for there alone.
                let last = record.last().unwrap_or(first);
                if last != first
                    && let Some(mut l) = record.block(store, scope, last).await?
                {
                    for (id, seq) in ids {
                        l.know_gone(id, seq);
                    }
                    let row = record.row(last).unwrap_or(row);
                    write.push(record.version(&l, of, &row.source, &row.acl, now));
                }
                let doc = document(app, session, first);
                (write, record.narrowed(|d| d == doc))
            }
        };
        // The same words sent a second way, as forgetting a transcript's part takes them (`forget_memory`).
        if app == "claude-code" {
            let vis = record.pinned.vis();
            let (copies, _) =
                crate::otel::session_copies(store, scope, vis, copies_of, session).await?;
            let copies: HashSet<String> = copies.into_iter().collect();
            found |= !copies.is_empty();
            let rows = store
                .current_episodes_seen_where(scope, vis, |s, _| crate::otel::is_session_copy(s))
                .await?;
            narrowed.extend(
                rows.values()
                    .filter(|e| copies.contains(&e.episode_id))
                    .filter_map(unread),
            );
        }
        // Each says what conversation it is of from here on, where it was kept before records did: a purge goes by it.
        let of = || Some(kept.of.clone());
        let kept_rows = kept.rows.iter().filter_map(unread);
        narrowed.extend(kept_rows.map(|e| e.in_conversation(of())));
        if write.is_empty() && narrowed.is_empty() {
            // Asked again: what a server that stopped after the last one left to do.
            let settled = kept.settle(store, scope, who, copies_of.is_none()).await;
            settled.map_err(unfinished)?;
            return Ok(found || !whole);
        }
        if !found && counted {
            room_to_mark(store, scope, who).await?;
        }
        match record
            .land(store, who, &write, &narrowed, same, None)
            .await?
        {
            Checked::Committed => {
                let settled = kept.settle(store, scope, who, copies_of.is_none()).await;
                settled.map_err(unfinished)?;
                return Ok(found || !whole);
            }
            Checked::Refused => return Err(gone(who)),
            Checked::Changed => wait(0).await,
        }
    }
    Err(Busy.into())
}

/// Refuses to mark a session nothing was found of where `who` marked as many in the last 24 hours as they may start
/// sessions ([`crate::sessions::max_per_day`]): any id may be asked for, and a mark is never purged. One that something
/// was found of is never refused.
async fn room_to_mark(store: &Store, scope: &Scope, who: &Principal) -> Result<()> {
    let since = crate::now_micros() - 86_400_000_000;
    let most = crate::sessions::max_per_day();
    let snap = store.rows(&scope.namespace(), crate::EPISODES).await?;
    let me = user_id(who.user());
    let mut marked = HashSet::new();
    for b in snap.rows.iter() {
        let at = crate::timestamps(b, "recorded_at");
        let recent: Vec<usize> = (0..b.num_rows())
            .filter(|&i| at[i].is_some_and(|t| t >= since))
            .collect();
        if recent.is_empty() {
            continue;
        }
        let (id, source, document) = (
            crate::strings(b, "episode_id"),
            crate::strings(b, "source"),
            crate::optional_strings(b, "document"),
        );
        marked.extend(
            (recent.into_iter())
                .filter(|&i| {
                    (document[i].as_deref())
                        .is_some_and(|d| d.ends_with(memstore_core::SESSION_FORGOTTEN))
                        && author_of(&source[i]).is_some_and(|a| user_id(a) == me)
                })
                .map(|i| id[i].clone()),
        );
    }
    if marked.len() >= most {
        return Err(crate::runs::Refused(format!(
            "{} has forgotten {} conversations in {scope} today, the most a day for one nothing is found of",
            who.user(),
            marked.len()
        ))
        .into());
    }
    Ok(())
}

/// What the hooks keep of a conversation beside its transcript.
#[derive(Default)]
struct Kept {
    /// The conversation, as its records name it.
    of: String,
    /// The server's sessions of it, by id.
    sessions: HashSet<String>,
    /// The records of those sessions and the hook's notes of the conversation, with what each note's writer was served.
    rows: Vec<Episode>,
    notes: Vec<String>,
}

impl Kept {
    /// `who`'s, of the conversation `session` in `app`, as `pinned` has it.
    async fn read(
        store: &Store,
        scope: &Scope,
        pinned: &Session,
        who: &Principal,
        app: &str,
        session: &str,
    ) -> Result<Kept> {
        let of = format!("{PREFIX}{app}/{session}");
        let sessions = crate::sessions::sessions_in(store, scope, who.user(), &of).await?;
        let note = |s: &str| {
            crate::own_source(s).is_some_and(|(a, own)| {
                user_id(a) == user_id(who.user())
                    && crate::keep::conversation_noted(own) == Some((app, session))
            })
        };
        let vis = pinned.vis();
        let found = store
            .current_episodes_seen_where(scope, vis, |s, _| {
                note(s) || crate::sessions::is_record_of(s, who.user(), &sessions)
            })
            .await?;
        let notes: Vec<String> = found
            .values()
            .filter(|e| note(&e.source))
            .map(|e| e.episode_id.clone())
            .collect();
        let served: HashSet<String> = notes
            .iter()
            .flat_map(|id| crate::echo::versions(vis, id))
            .collect();
        let mut rows: Vec<Episode> = found.into_values().collect();
        if !served.is_empty() {
            let of_note = |s: &str, _: Option<&str>| crate::echo::is_theirs(s, who.user());
            let found = store
                .current_episodes_seen_where(scope, vis, of_note)
                .await?;
            rows.extend(
                found
                    .into_values()
                    .filter(|e| served.contains(&e.episode_id)),
            );
        }
        Ok(Kept {
            of,
            sessions,
            rows,
            notes,
        })
    }

    /// Once it is forgotten: the training log lets go of the calls that read it, and its author's profile of what its
    /// notes gave it. What a server holds of it is written without it ([`crate::sessions`]).
    async fn settle(&self, store: &Store, scope: &Scope, who: &Principal, one: bool) -> Result<()> {
        if self.of.is_empty() {
            return Ok(());
        }
        // An answer kept from a read that listed its sessions is never given again.
        crate::count_lost(&scope.namespace());
        for id in &self.sessions {
            crate::sessions::unlog_session(scope, id, who.user()).await;
        }
        for e in &self.rows {
            let id = &e.episode_id;
            if let Err(e) = crate::extract::train_log::purge_ref(scope, "episode", id).await {
                eprintln!("training log: not purged of episode {id}: {e:#}");
            }
        }
        for id in &self.notes {
            crate::profile::forgotten(store, scope, who.user(), one, id).await?;
        }
        Ok(())
    }
}
