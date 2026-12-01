//! Held writes: what a held key writes waits here, outside the memory, until the local caller approves it.
//!
//! A held key is a reader key of a local server's org (`create_key` with `"held": true`), made for an app the person
//! paired to their memory from elsewhere (a chat app in the cloud, say). What such an app writes is later served to
//! the person's other agents, coding agents that run commands among them, so it never lands on its own:
//!
//! - `remember_memory` (and `/remember`) keeps the note in this queue and answers that it waits for approval;
//! - `start_session` opens a held session that writes nothing to the memory (no session row, no kept preferences), and
//!   answers with the advice and notes a reader may read; `get_advice` in it is a read;
//! - `end_session` keeps the session's transcript, outcome and reward with it, in this queue.
//!
//! Nothing here is searched or served: the queue is a directory of files beside the memory (`<dir>/held`), which no
//! read opens. The local caller lists, approves and rejects what waits (`/admin` `held_list`, `held_approve`,
//! `held_reject` on the local port; `ampup-memory held`). Approved, a note is remembered as the local caller
//! would have remembered it, dated when the app sent it, its source naming the app (`app:<key name>:<source>`); a
//! session is recorded as one that ran then, under the app's name. Rejected, it is gone. What waits longer than
//! `AMPUP_MEMORY_HELD_DAYS` (default 14) is dropped unread.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{SignIn, State, ToolError, Writes};
use crate::{Principal, Scope, Session, Store};

/// A held note.
const NOTE: &str = "note";
/// A held session.
const SESSION: &str = "session";

/// Where a server's held writes wait: one file per item, `<id>.json`.
pub(super) struct Queue {
    dir: PathBuf,
    /// Reads and writes of the files, one at a time: an end may not land between an approval's read and removal.
    lock: std::sync::Mutex<()>,
}

/// One held write.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Item {
    /// `held_` and 32 hex digits: a held session's id too, as the app passes it back.
    pub id: String,
    /// [`NOTE`] or [`SESSION`].
    pub kind: String,
    /// The held key's name: the app it was made for.
    pub app: String,
    /// When the app sent it (a session: when it started), µs since the epoch. It is dropped unapproved
    /// [`ttl_us`] after.
    pub at: i64,
    /// A note: `remember_memory`'s arguments. A session: its `context`, and once it ended, its `transcript`,
    /// `outcome`, `reward`, `reason` and `repo`.
    pub args: Value,
    /// A session's end, µs since the epoch; none while it is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
}

/// How long a held write waits for approval before it is dropped: `AMPUP_MEMORY_HELD_DAYS` (default 14), in µs.
fn ttl_us() -> i64 {
    let days = std::env::var("AMPUP_MEMORY_HELD_DAYS")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(14.0);
    (days * 86_400_000_000.0) as i64
}

/// The days [`ttl_us`] is, for answers.
fn ttl_days() -> String {
    let d = ttl_us() as f64 / 86_400_000_000.0;
    format!("{}", (d * 10_000.0).round() / 10_000.0)
}

impl Item {
    /// When it is dropped unapproved, µs since the epoch: [`ttl_us`] as it is set now, so a shorter one drops
    /// what already waits longer.
    fn expires_at(&self) -> i64 {
        self.at.saturating_add(ttl_us())
    }
}

/// The most items one app may have waiting: `AMPUP_MEMORY_HELD_MAX` (default 200). An app paired from elsewhere can't
/// fill the disk.
fn max_per_app() -> usize {
    std::env::var("AMPUP_MEMORY_HELD_MAX")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(200)
}

/// The longest text a held session keeps of each of its fields, in bytes.
const MAX_SESSION_FIELD: usize = 64 << 10;

/// Whether `id` is a held item's id: `held_` and 32 lower-case hex digits, nothing a path could be made of.
pub(super) fn is_id(id: &str) -> bool {
    id.strip_prefix("held_").is_some_and(|h| {
        h.len() == 32
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

impl Queue {
    pub(super) fn new(dir: PathBuf) -> Self {
        Queue {
            dir,
            lock: Default::default(),
        }
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        anyhow::ensure!(is_id(id), "no held item {id:?}");
        Ok(self.dir.join(format!("{id}.json")))
    }

    fn write(&self, item: &Item) -> Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("create {}", self.dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
        let path = self.path(&item.id)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(item)?)
            .with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))?;
        Ok(())
    }

    fn read(path: &Path) -> Option<Item> {
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// Every item waiting, oldest first; what expired is removed, unread by anyone.
    fn all(&self) -> Vec<Item> {
        let now = crate::now_micros();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return vec![];
        };
        let mut out = vec![];
        for e in entries.flatten() {
            let path = e.path();
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if path.extension().is_none_or(|x| x != "json") || !is_id(name) {
                continue;
            }
            match Self::read(&path) {
                Some(item) if item.expires_at() > now && item.id == name => out.push(item),
                // Expired, or not one of ours: dropped.
                _ => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        out.sort_by(|a, b| (a.at, &a.id).cmp(&(b.at, &b.id)));
        out
    }

    /// Item `id`, if it waits (unexpired).
    fn get(&self, id: &str) -> Result<Item> {
        let path = self.path(id)?;
        match Self::read(&path) {
            Some(item) if item.expires_at() > crate::now_micros() && item.id == id => Ok(item),
            Some(_) => {
                let _ = std::fs::remove_file(&path);
                anyhow::bail!("no held item {id}: it expired unapproved")
            }
            None => anyhow::bail!("no held item {id}"),
        }
    }

    fn remove(&self, id: &str) -> Result<()> {
        let path = self.path(id)?;
        std::fs::remove_file(&path).with_context(|| format!("no held item {id}"))
    }

    /// A new item of `app`'s, refused past its most.
    fn add(&self, kind: &str, app: &str, args: Value) -> Result<Item> {
        let _l = self.lock.lock().unwrap();
        let waiting = self.all().iter().filter(|i| i.app == app).count();
        if waiting >= max_per_app() {
            return Err(ToolError(format!(
                "{app} has {waiting} writes waiting for approval, the most an app may: nothing more is held until the person approves or rejects them"
            ))
            .into());
        }
        let at = crate::now_micros();
        let item = Item {
            id: format!("held_{}", uuid::Uuid::new_v4().simple()),
            kind: kind.into(),
            app: app.into(),
            at,
            args,
            ended_at: None,
        };
        self.write(&item)?;
        Ok(item)
    }
}

fn queue(state: &State) -> Result<&Queue> {
    state
        .held
        .as_ref()
        .ok_or_else(|| ToolError("this server keeps no held writes".into()).into())
}

/// What the app is told of a held write.
fn waiting(what: &str, id: &str) -> String {
    format!(
        "{what} is held for the person's approval (id {id}): it isn't in the memory yet, and no search or advice serves it \
         until they approve it on their own machine (`ampup-memory held approve {id}`). Unapproved, it is dropped after {} days.",
        ttl_days()
    )
}

/// `remember_memory` (or `/remember`) from a held key, `app`: checked as the write it would be, and held.
pub(super) fn note(state: &State, app: &str, args: &Value) -> Result<(String, String)> {
    super::remember_args(args)?;
    let mut kept = serde_json::Map::new();
    for k in ["source", "body", "for"] {
        if let Some(v) = args.get(k).filter(|v| !v.is_null()) {
            kept.insert(k.into(), v.clone());
        }
    }
    if kept
        .get("for")
        .is_some_and(|f| !matches!(f.as_str(), Some("me" | "team")))
    {
        return Err(ToolError("for is \"me\" or \"team\"".into()).into());
    }
    let item = queue(state)?.add(NOTE, app, Value::Object(kept))?;
    Ok((item.id.clone(), waiting("This note", &item.id)))
}

/// The text a held session keeps of `v`, cut to [`MAX_SESSION_FIELD`].
fn field(v: &Value) -> Option<Value> {
    match v {
        Value::String(s) if !s.trim().is_empty() => {
            let mut end = s.len().min(MAX_SESSION_FIELD);
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            Some(json!(&s[..end]))
        }
        Value::Number(_) => Some(v.clone()),
        _ => None,
    }
}

/// `start_session` (or `/sessions`) from a held key, `app`: a held session, which the memory doesn't know of. Its
/// answer is what a reader may read for its context: the notes that bear on it, and its advice.
#[allow(clippy::too_many_arguments)]
pub(super) async fn start(
    state: &Arc<State>,
    session: &Session,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    app: &str,
    args: &Value,
    advises: bool,
) -> Result<Value> {
    let context = args["context"]
        .as_str()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    let mut kept = json!({});
    if let Some(c) = field(&args["context"]) {
        kept["context"] = c;
    }
    let item = queue(state)?.add(SESSION, app, kept)?;
    // Read only: the reader's advice, outside any session (nothing is routed into, or kept of, a held one).
    let advice = match (context, advises) {
        (Some(c), true) => {
            let ask = json!({"question": c});
            match super::get_advice_tool(
                state,
                session,
                store,
                scope,
                who,
                via,
                Writes::No,
                &ask,
                false,
            )
            .await
            {
                Ok(t) => Some(t),
                Err(e) => {
                    eprintln!("held start_session: advice for {app} failed: {e:#}");
                    None
                }
            }
        }
        _ => None,
    };
    let remembered = crate::keep::for_session(session, store, who, state.fixed())
        .await
        .unwrap_or_else(|e| {
            eprintln!("held start_session: reading the remembered notes failed: {e:#}");
            Default::default()
        });
    let (notes, later) = match context {
        Some(c) => {
            let judge = crate::keep::judges(store, scope).await;
            (crate::keep::bearing_on(c, remembered, judge).await, None)
        }
        None => (
            Default::default(),
            Some((remembered.0.len(), remembered.1.len())),
        ),
    };
    let mut out = json!({
        "session_id": item.id,
        "held": format!(
            "This session is held: what it records (its transcript at end_session, and what you remember in it) waits \
             for the person's approval before it joins the memory. Unapproved, it is dropped after {} days.",
            ttl_days()
        ),
        "next": "Pass session_id to get_advice when a new task starts, and to end_session when the conversation is over.",
    });
    if let Some(a) = advice {
        out["advice"] = json!(a);
    }
    let text = crate::keep::with_remembered(
        serde_json::to_string_pretty(&out).unwrap_or_default(),
        notes,
        later,
    );
    Ok(serde_json::from_str(&text).unwrap_or(json!({"text": text})))
}

/// `end_session` (or `/sessions/end`) from a held key, `app`: its transcript, outcome and reward kept with the held
/// session it names, to wait for approval. A session id the queue doesn't have is refused: a held key ends only the
/// sessions it opened.
pub(super) fn end(state: &State, app: &str, args: &Value) -> Result<Value> {
    let q = queue(state)?;
    let id = args["session_id"].as_str().unwrap_or_default().trim();
    let _l = q.lock.lock().unwrap();
    let mut item = match q.get(id) {
        Ok(i) if i.kind == SESSION && i.app == app => i,
        _ => {
            return Err(ToolError(format!(
                "no held session {id:?} of {app}'s: start one with start_session"
            ))
            .into());
        }
    };
    if item.ended_at.is_some() {
        return Err(ToolError(format!("held session {id} has ended already")).into());
    }
    for k in ["transcript", "outcome", "reason", "repo", "task"] {
        if let Some(v) = field(&args[k]) {
            item.args[k] = v;
        }
    }
    if let Some(r) = args["reward"].as_f64().filter(|r| (-1.0..=1.0).contains(r)) {
        item.args["reward"] = json!(r);
    }
    item.ended_at = Some(crate::now_micros());
    q.write(&item)?;
    Ok(json!({
        "session_id": id,
        "ended": true,
        "held": waiting("This session's record", id),
    }))
}

fn rfc3339(us: i64) -> String {
    chrono::DateTime::from_timestamp_micros(us)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// An item as `held_list` shows it.
fn shown(item: &Item) -> Value {
    let mut v = json!({
        "id": item.id,
        "kind": item.kind,
        "app": item.app,
        "at": rfc3339(item.at),
        "expires_at": rfc3339(item.expires_at()),
    });
    if item.kind == SESSION {
        v["state"] = json!(match item.ended_at {
            Some(_) => "ended",
            None => "open",
        });
        if let Some(t) = item.ended_at {
            v["ended_at"] = json!(rfc3339(t));
        }
    }
    if let Some(o) = item.args.as_object() {
        for (k, val) in o {
            v[k] = val.clone();
        }
    }
    v
}

/// The source an approved note is remembered under: the app's, then the one it named.
pub(super) fn tagged_source(app: &str, source: &str) -> String {
    format!("app:{app}:{source}")
}

/// `/admin` `held_list`, `held_approve` and `held_reject`: the local caller's (`via.local_admin`), on its own port.
/// Approving writes the item as the local caller (`who`) would have, dated when the app sent it.
pub(super) async fn admin(
    state: &Arc<State>,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::{Invalid, Refused};
    if via.local_admin.is_none() {
        return Err(Refused(
            "held writes are a local server's: its own caller approves them, on its local port"
                .into(),
        )
        .into());
    }
    let q = state.held.as_ref().ok_or_else(|| {
        Refused("this server keeps no held writes (serve --local keeps them)".into())
    })?;
    let op = req["op"].as_str().unwrap_or_default();
    if op == "held_list" {
        let items = {
            let _l = q.lock.lock().unwrap();
            q.all()
        };
        return Ok(json!({
            "held": items.iter().map(shown).collect::<Vec<_>>(),
            "expire_after_days": ttl_days(),
        }));
    }
    let id = req["id"].as_str().unwrap_or_default().trim();
    if !is_id(id) {
        return Err(Invalid(format!("id: a held item's id (held_...), not {id:?}")).into());
    }
    // Taken out of the queue first: an approval sent twice writes once.
    let item = {
        let _l = q.lock.lock().unwrap();
        let item = q.get(id).map_err(|e| Invalid(format!("{e:#}")))?;
        q.remove(id)?;
        item
    };
    if op == "held_reject" {
        return Ok(json!({"rejected": id, "kind": item.kind, "app": item.app}));
    }
    let scope = &state.scope;
    let done = match item.kind.as_str() {
        NOTE => approve_note(state, store, scope, who, &item).await,
        _ => approve_session(state, store, scope, who, via, &item).await,
    };
    match done {
        Ok(v) => Ok(v),
        Err(e) => {
            // Not written: it waits again, as it was.
            let _l = q.lock.lock().unwrap();
            let _ = q.write(&item);
            Err(e)
        }
    }
}

async fn approve_note(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    item: &Item,
) -> Result<Value> {
    let mut args = item.args.clone();
    let source = args["source"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    args["source"] = json!(tagged_source(&item.app, &source));
    let args = super::remember_for(state, who, &args)?;
    let (episode, readers) = super::commit_note(
        state,
        store,
        scope,
        who,
        &args,
        false,
        Some(item.at),
        vec![],
    )
    .await?;
    Ok(json!({
        "approved": item.id,
        "kind": NOTE,
        "app": item.app,
        "episode_id": episode,
        "visible_to": readers,
    }))
}

async fn approve_session(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    item: &Item,
) -> Result<Value> {
    // A session the memory never had, ending now, dated when it ran: opened under the app's name, its id the held one.
    let mut args = json!({
        "session_id": item.id,
        "harness": item.app,
        "occurred_at": item.at,
        "task": item.args["task"].as_str().or(item.args["context"].as_str()).unwrap_or_default(),
    });
    for k in ["transcript", "outcome", "reward", "reason", "repo"] {
        if !item.args[k].is_null() {
            args[k] = item.args[k].clone();
        }
    }
    let writer = SignIn {
        held: None,
        read_only: false,
        ..via.clone()
    };
    let v = super::end_session(state, store, scope, who, &writer, &args).await?;
    Ok(json!({
        "approved": item.id,
        "kind": SESSION,
        "app": item.app,
        "session_id": v["session_id"],
    }))
}
