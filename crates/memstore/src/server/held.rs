//! Held writes: what a held key writes waits here, outside the memory, until the local caller approves it.
//!
//! A held key is a reader key of a local server's org (`create_key` with `"held": true`), made for an app the person
//! paired to their memory from elsewhere (a chat app in the cloud, say). What such an app writes is later served to
//! the person's other agents, coding agents that run commands among them, so it never lands unless the person said
//! so:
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
//! 14 days is dropped unread.
//!
//! Each write is checked as it arrives ([`super::held_check`]: rules, then the engine's model), and what looks planted
//! is flagged (`flag` in `held_list`). The local caller may also approve an app's writes automatically (`/admin`
//! `held_auto`; `ampup-memory held auto`), kept in `<dir>/held/auto.json` as `{"all": bool, "apps": [key name, ...]}`.
//! Then each of that app's writes is, checked safe, approved as it arrives, as the local caller's approval would
//! have written it: a note at once (dated then), a session at its end, or once it has been open [`OPEN_AUTO_HOURS`]
//! hours (an app may never end one). What the check flags waits for the person. Turning it on approves what already
//! waits from that app the same way, but for sessions still open under that age. Sessions open that long are found
//! every [`SWEEP_EVERY`] ([`sweep_every`]), and on the next held write of any app's and the next `held_list` or
//! `held_auto`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::held_check::{self, Flag};
use super::{SignIn, State, ToolError, Writes};
use crate::{Principal, Scope, Session, Store};

/// A held note.
const NOTE: &str = "note";
/// A held session.
const SESSION: &str = "session";
/// The setting of which apps' writes are approved automatically, in the queue's directory.
const AUTO_FILE: &str = "auto.json";
/// How long an app's held session may stay open before it is approved automatically, where its app's writes are.
pub(super) const OPEN_AUTO_HOURS: i64 = 6;
/// How often a local server looks for what waits and is due ([`sweep_every`]).
const SWEEP_EVERY: Duration = Duration::from_secs(30);

/// Which apps' writes are approved automatically (`held_auto`): every app's, or those named (held keys' names).
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Auto {
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    pub apps: Vec<String>,
}

impl Auto {
    fn covers(&self, app: &str) -> bool {
        self.all || self.apps.iter().any(|a| a == app)
    }

    fn any(&self) -> bool {
        self.all || !self.apps.is_empty()
    }
}

/// Where a server's held writes wait: one file per item, `<id>.json`.
pub(super) struct Queue {
    dir: PathBuf,
    /// Reads and writes of the files, one at a time: an end may not land between an approval's read and removal.
    lock: std::sync::Mutex<()>,
    /// The items an automatic approval is checking or writing now: another leaves them be.
    busy: std::sync::Mutex<HashSet<String>>,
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
    /// Why it wasn't approved automatically: the safety check found it suspicious ([`held_check`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag: Option<Flag>,
}

/// How many days a held write waits for approval before it is dropped.
const TTL_DAYS: i64 = 14;

impl Item {
    /// A new item of `app`'s, sent now.
    fn new(kind: &str, app: &str, args: Value) -> Item {
        Item {
            id: format!("held_{}", uuid::Uuid::new_v4().simple()),
            kind: kind.into(),
            app: app.into(),
            at: crate::now_micros(),
            args,
            ended_at: None,
            flag: None,
        }
    }

    /// Whether it is approved automatically now, under `auto`: its app's writes are, the check hasn't flagged it, and
    /// it is a note, a session that ended, or one open [`OPEN_AUTO_HOURS`] hours.
    fn due(&self, auto: &Auto, now: i64) -> bool {
        auto.covers(&self.app)
            && self.flag.is_none()
            && (self.kind == NOTE
                || self.ended_at.is_some()
                || now - self.at >= OPEN_AUTO_HOURS * 3_600_000_000)
    }

    /// When it is dropped unapproved, µs since the epoch ([`TTL_DAYS`]).
    fn expires_at(&self) -> i64 {
        self.at.saturating_add(TTL_DAYS * 86_400_000_000)
    }
}

/// The most items one app may have waiting: an app paired from elsewhere can't fill the disk.
const MAX_PER_APP: usize = 200;

/// The longest text `held_check` takes, in bytes.
const MAX_CHECK_TEXT: usize = 1 << 20;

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
        let q = Queue {
            dir,
            lock: Default::default(),
            busy: Default::default(),
        };
        if let Err(e) = q.clear() {
            eprintln!(
                "held: {} can't be cleared of unfinished writes: {e}",
                q.dir.display()
            );
        }
        q
    }

    /// Where an item is written before it is put in place.
    fn writing(&self) -> PathBuf {
        self.dir.join(".tmp")
    }

    /// Deletes what a server that stopped while it wrote left: the directory is this one's alone. An older one wrote
    /// beside the items.
    fn clear(&self) -> std::io::Result<()> {
        crate::whole_files::clear_all(&self.writing())?;
        let Ok(files) = std::fs::read_dir(&self.dir) else {
            return Ok(());
        };
        for path in files.flatten().map(|f| f.path()) {
            let name = path.file_name().and_then(|n| n.to_str());
            if name.is_some_and(|n| n.ends_with(".json.tmp")) {
                std::fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    /// The setting of which apps' writes are approved automatically: none where it isn't kept or can't be read.
    fn auto(&self) -> Auto {
        let path = self.dir.join(AUTO_FILE);
        match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                eprintln!(
                    "held: {} can't be read ({e}): nothing is approved automatically",
                    path.display()
                );
                Auto::default()
            }),
            Err(_) => Auto::default(),
        }
    }

    fn save_auto(&self, auto: &Auto) -> Result<()> {
        self.make_dir()?;
        let path = self.dir.join(AUTO_FILE);
        crate::whole_files::put(&self.writing(), &path, &serde_json::to_vec_pretty(auto)?)
            .with_context(|| format!("write {}", path.display()))
    }

    /// Marks `id` as being approved automatically: false where another approval has it.
    fn claim(&self, id: &str) -> bool {
        self.busy.lock().unwrap().insert(id.to_string())
    }

    fn release(&self, id: &str) {
        self.busy.lock().unwrap().remove(id);
    }

    /// Item `id` taken out of the queue, if it still waits: an approval sent twice writes once.
    fn take(&self, id: &str) -> Option<Item> {
        let _l = self.lock.lock().unwrap();
        let item = self.get(id).ok()?;
        self.remove(id).ok()?;
        Some(item)
    }

    /// `checked` flagged by the check, if it still waits as it was checked (an end that landed since is checked
    /// again).
    fn set_flag(&self, checked: &Item, flag: &Flag) {
        let _l = self.lock.lock().unwrap();
        if let Ok(mut item) = self.get(&checked.id)
            && item.args == checked.args
            && item.ended_at == checked.ended_at
        {
            item.flag = Some(flag.clone());
            let _ = self.write(&item);
        }
    }

    fn make_dir(&self) -> Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("create {}", self.dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        anyhow::ensure!(is_id(id), "no held item {id:?}");
        Ok(self.dir.join(format!("{id}.json")))
    }

    fn write(&self, item: &Item) -> Result<()> {
        self.make_dir()?;
        let path = self.path(&item.id)?;
        crate::whole_files::put(&self.writing(), &path, &serde_json::to_vec(item)?)
            .with_context(|| format!("write {}", path.display()))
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

    /// A new item of `app`'s, refused past its most; `flag`ged where the check found it suspicious.
    fn add(&self, kind: &str, app: &str, args: Value, flag: Option<Flag>) -> Result<Item> {
        let _l = self.lock.lock().unwrap();
        let waiting = self.all().iter().filter(|i| i.app == app).count();
        if waiting >= MAX_PER_APP {
            return Err(ToolError(format!(
                "{app} has {waiting} writes waiting for approval, the most an app may: nothing more is held until the person approves or rejects them"
            ))
            .into());
        }
        let item = Item {
            flag,
            ..Item::new(kind, app, args)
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
        TTL_DAYS
    )
}

/// What became of a held key's note.
pub(super) enum Noted {
    /// It waits for approval: its id, and what the app is told.
    Held(String, String),
    /// Its app's writes are approved automatically, and the check found it safe: it is in the memory. Its episode,
    /// who may read it, and what the app is told.
    Kept {
        episode: String,
        readers: Value,
        said: String,
    },
}

/// `remember_memory` (or `/remember`) from a held key, `app`: checked as the write it would be, and held; or, where
/// the person approves `app`'s writes automatically and the check finds it safe, remembered now, as their approval
/// would have remembered it.
pub(super) async fn note(
    state: &Arc<State>,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    app: &str,
    args: &Value,
) -> Result<Noted> {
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
    let q = queue(state)?;
    sweep_later(state, store, who, via);
    let kept = Value::Object(kept);
    let (mut flag, mut checked) = (None, false);
    if q.auto().covers(app) {
        let item = Item::new(NOTE, app, kept.clone());
        flag = held_check::check(NOTE, app, &item.args).await;
        checked = true;
        if flag.is_none() {
            match approve_note(state, store, &state.scope, who, &item).await {
                Ok(v) => {
                    let episode = v["episode_id"].as_str().unwrap_or_default().to_string();
                    let readers = v["visible_to"].clone();
                    let said = format!(
                        "Remembered as episode {episode}: the person approves {app}'s writes automatically, so this \
                         note is in the memory now, visible to {}.",
                        match &readers {
                            Value::String(r) => r.clone(),
                            r => r.to_string(),
                        }
                    );
                    return Ok(Noted::Kept {
                        episode,
                        readers,
                        said,
                    });
                }
                Err(e) if e.downcast_ref::<ToolError>().is_some() => return Err(e),
                Err(e) => {
                    eprintln!("held: {app}'s note wasn't approved automatically ({e:#}): it waits");
                }
            }
        }
    }
    let item = q.add(NOTE, app, kept, flag.clone())?;
    match &flag {
        Some(f) => log_flag(&item, f),
        // Not checked yet: checked now, without the app waiting on it.
        None if !checked => check_later(state, store, who, via, &item),
        None => {}
    }
    Ok(Noted::Held(item.id.clone(), waiting("This note", &item.id)))
}

/// The one line a flag is logged as: which item, whose, by what and why, never its content.
fn log_flag(item: &Item, flag: &Flag) {
    let reason: String = flag
        .reason
        .trim_end_matches('.')
        .chars()
        .take(200)
        .collect();
    eprintln!(
        "held: {} ({} from {}) flagged {} by the {}: {reason}. It waits for the person's approval",
        item.id,
        item.kind,
        item.app,
        flag.verdict,
        match flag.by.as_str() {
            "rules" => "rules",
            _ => "model",
        }
    );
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
    let q = queue(state)?;
    sweep_later(state, store, who, via);
    let auto = q.auto().covers(app);
    let item = q.add(SESSION, app, kept, None)?;
    check_later(state, store, who, via, &item);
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
    // A held session is drawn into no arm (the memory doesn't know of it, and it is never graded): it is handed the
    // team's notes as an advice session is, and nothing is recorded of them.
    let (mut about_you, remembered, _) =
        crate::keep::with_about(session, store, who, state.fixed())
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
    // Their About you first, whatever the task (`crate::about`), only to themselves.
    if !super::themselves(state, via) {
        about_you.clear();
    }
    let notes = (crate::keep::about_first(about_you, notes.0), notes.1);
    let mut out = json!({
        "session_id": item.id,
        "held": match auto {
            true => format!(
                "The person approves {app}'s writes automatically: what this session records (its transcript at \
                 end_session) joins the memory when it ends, or {OPEN_AUTO_HOURS} hours after it started if it isn't \
                 ended, unless a safety check holds it for the person to look at."
            ),
            false => format!(
                "This session is held: what it records (its transcript at end_session, and what you remember in it) \
                 waits for the person's approval before it joins the memory. Unapproved, it is dropped after {} days.",
                TTL_DAYS
            ),
        },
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
/// session it names, to wait for approval; or, where the person approves `app`'s writes automatically and the check
/// finds it safe, recorded now. A session id the queue doesn't have is refused: a held key ends only the sessions it
/// opened.
pub(super) async fn end(
    state: &Arc<State>,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    app: &str,
    args: &Value,
) -> Result<Value> {
    let q = queue(state)?;
    let id = args["session_id"].as_str().unwrap_or_default().trim();
    let item = {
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
        // Checked again as it now is.
        item.flag = None;
        q.write(&item)?;
        item
    };
    if q.auto().covers(app) && q.claim(id) {
        let done = auto_approve(state, store, who, via, &item).await;
        q.release(id);
        match done {
            Ok(Some(true)) => {
                return Ok(json!({
                    "session_id": id,
                    "ended": true,
                    "kept": format!(
                        "This session's record is in the memory: the person approves {app}'s writes automatically."
                    ),
                }));
            }
            Ok(_) => {}
            Err(e) => eprintln!(
                "held: {app}'s session {id} wasn't approved automatically ({e:#}): it waits"
            ),
        }
    } else {
        check_later(state, store, who, via, &item);
    }
    sweep_later(state, store, who, via);
    Ok(json!({
        "session_id": id,
        "ended": true,
        "held": waiting("This session's record", id),
    }))
}

/// Approves queued `item` automatically: checked first, and flagged where the check finds it suspicious
/// (`Some(false)`); else taken out of the queue and written (`Some(true)`), and put back as it was if the write
/// fails. None where it no longer waits (decided meanwhile). The caller holds its [`Queue::claim`].
async fn auto_approve(
    state: &Arc<State>,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    item: &Item,
) -> Result<Option<bool>> {
    let q = queue(state)?;
    if let Some(flag) = held_check::check(&item.kind, &item.app, &item.args).await {
        q.set_flag(item, &flag);
        log_flag(item, &flag);
        return Ok(Some(false));
    }
    approve_checked(state, store, who, via, item).await
}

/// Approves queued `item`, which the check found safe: taken out of the queue and written (`Some(true)`), put back
/// as it was if the write fails. None where it no longer waits as it was checked.
async fn approve_checked(
    state: &Arc<State>,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    item: &Item,
) -> Result<Option<bool>> {
    let q = queue(state)?;
    let Some(taken) = q.take(&item.id) else {
        return Ok(None);
    };
    // Changed since it was checked (an end that landed meanwhile): put back, for the next check to read as it is.
    if taken.args != item.args || taken.ended_at != item.ended_at {
        let _l = q.lock.lock().unwrap();
        q.write(&taken)?;
        return Ok(None);
    }
    match approve(state, store, who, via, &taken).await {
        Ok(_) => Ok(Some(true)),
        Err(e) => {
            let _l = q.lock.lock().unwrap();
            let _ = q.write(&taken);
            Err(e)
        }
    }
}

/// What waits from the apps the person approves automatically, approved as [`auto_approve`] does: every note, and
/// every session that ended or has been open [`OPEN_AUTO_HOURS`] hours. Answers the ids approved and those flagged.
pub(super) async fn sweep(
    state: &Arc<State>,
    store: &Store,
    who: &Principal,
    via: &SignIn,
) -> (Vec<String>, Vec<String>) {
    let (mut approved, mut flagged) = (vec![], vec![]);
    let Some(q) = state.held.as_ref() else {
        return (approved, flagged);
    };
    let auto = q.auto();
    if !auto.any() {
        return (approved, flagged);
    }
    let now = crate::now_micros();
    let due: Vec<Item> = {
        let _l = q.lock.lock().unwrap();
        q.all().into_iter().filter(|i| i.due(&auto, now)).collect()
    };
    for item in due {
        if !q.claim(&item.id) {
            continue;
        }
        let done = auto_approve(state, store, who, via, &item).await;
        q.release(&item.id);
        match done {
            Ok(Some(true)) => approved.push(item.id),
            Ok(Some(false)) => flagged.push(item.id),
            Ok(None) => {}
            Err(e) => eprintln!(
                "held: {} ({} from {}) wasn't approved automatically ({e:#}): it waits",
                item.id, item.kind, item.app
            ),
        }
    }
    (approved, flagged)
}

/// The safety check of `item`, just held, in the background (the app doesn't wait on it): flagged where it is
/// suspicious, so what waits shows why before anyone approves it; approved where it is safe and its app's writes
/// became approved automatically while it was checked (a sweep then left it to this check). Skipped where an
/// approval has it.
fn check_later(state: &Arc<State>, store: &Store, who: &Principal, via: &SignIn, item: &Item) {
    let (state, store, who, via, item) = (
        state.clone(),
        store.clone(),
        who.clone(),
        via.clone(),
        item.clone(),
    );
    crate::log_org::spawn(async move {
        let Some(q) = state.held.as_ref() else {
            return;
        };
        if !q.claim(&item.id) {
            return;
        }
        match held_check::check(&item.kind, &item.app, &item.args).await {
            Some(flag) => {
                q.set_flag(&item, &flag);
                log_flag(&item, &flag);
            }
            None if item.due(&q.auto(), crate::now_micros()) => {
                if let Err(e) = approve_checked(&state, &store, &who, &via, &item).await {
                    eprintln!(
                        "held: {} ({} from {}) wasn't approved automatically ({e:#}): it waits",
                        item.id, item.kind, item.app
                    );
                }
            }
            None => {}
        }
        q.release(&item.id);
    });
}

/// [`sweep`] every [`SWEEP_EVERY`], as the local caller, for as long as the server runs: a session of an app whose
/// writes are approved automatically is approved once it has been open [`OPEN_AUTO_HOURS`] hours, without waiting
/// for another held write or a `held_list`. A local server's alone (`serve --local`, which keeps the queue).
pub(super) async fn sweep_every(state: Arc<State>) {
    // The local caller, as a request on the local port is (`SignIn::local_admin`).
    let groups: Vec<&str> = state.groups.iter().map(String::as_str).collect();
    let who = Principal::new(super::SERVICE_PRINCIPAL, &groups);
    let via = SignIn {
        local_admin: state.scope.org_name().map(String::from),
        ..Default::default()
    };
    loop {
        tokio::time::sleep(SWEEP_EVERY).await;
        if !state.writer.holds() {
            continue;
        }
        // Named in a memory jump's line while it runs ([`crate::running`]).
        let _round = crate::running::running("held sweep round");
        let store = state.store.read().unwrap().clone();
        let org = state.scope.org_name();
        let (approved, _flagged) =
            crate::log_org::with(org, sweep(&state, &store, &who, &via)).await;
        for id in approved {
            eprintln!("held: {id} approved automatically");
        }
    }
}

/// [`sweep`] in the background, where the person approves some app's writes automatically: an app's call doesn't
/// wait on it.
fn sweep_later(state: &Arc<State>, store: &Store, who: &Principal, via: &SignIn) {
    if state.held.as_ref().is_none_or(|q| !q.auto().any()) {
        return;
    }
    let (state, store, who, via) = (state.clone(), store.clone(), who.clone(), via.clone());
    crate::log_org::spawn(async move {
        sweep(&state, &store, &who, &via).await;
    });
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
    if let Some(f) = &item.flag {
        v["flag"] = json!(f);
    }
    v
}

/// The source an approved note is remembered under: the app's, then the one it named.
pub(super) fn tagged_source(app: &str, source: &str) -> String {
    format!("app:{app}:{source}")
}

/// The names of the org's held keys: the apps paired to it.
async fn held_keys(state: &State) -> Result<Vec<String>> {
    let org = state.scope.org_name().unwrap_or_default();
    let mut keys: Vec<String> = super::directory_auth(state, false)
        .await?
        .keys
        .into_iter()
        .filter(|k| k.org == org && k.team.is_none() && k.owner.is_none() && k.held)
        .map(|k| k.name)
        .collect();
    keys.sort();
    Ok(keys)
}

/// The held key `name` names: its own name, or the name with `oauth_` before it (a key a pairing made). A name no
/// held key has is taken where writes of that app wait; else refused.
async fn app_named(state: &State, name: &str) -> Result<String> {
    use crate::people::directory::Invalid;
    let keys = held_keys(state).await?;
    let paired = format!("oauth_{name}");
    if let Some(k) = keys
        .iter()
        .find(|k| *k == name)
        .or_else(|| keys.iter().find(|k| **k == paired))
    {
        return Ok(k.clone());
    }
    if let Some(q) = state.held.as_ref() {
        let _l = q.lock.lock().unwrap();
        if let Some(i) = q
            .all()
            .into_iter()
            .find(|i| i.app == name || i.app == paired)
        {
            return Ok(i.app);
        }
    }
    Err(Invalid(format!(
        "no held key is named {name:?}{}",
        match keys.is_empty() {
            true => String::new(),
            false => format!(" (the held keys: {})", keys.join(", ")),
        }
    ))
    .into())
}

/// `held_auto`: which apps' writes are approved automatically. `app` (a held key's name, or without its `oauth_`)
/// names one app, none every app; `on` turns it on or off, none only shows it. Turning it on approves what already
/// waits from the apps it covers (but sessions open under [`OPEN_AUTO_HOURS`] hours), each checked first.
async fn set_auto(
    state: &Arc<State>,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::Invalid;
    let q = queue(state)?;
    let app = match &req["app"] {
        Value::Null => None,
        Value::String(n) if !n.trim().is_empty() => Some(app_named(state, n.trim()).await?),
        _ => return Err(Invalid("app is a held key's name".into()).into()),
    };
    let on = match &req["on"] {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        _ => return Err(Invalid("on is true or false".into()).into()),
    };
    if let Some(on) = on {
        let _l = q.lock.lock().unwrap();
        let mut auto = q.auto();
        match &app {
            None => auto.all = on,
            Some(a) if on => {
                if !auto.apps.contains(a) {
                    auto.apps.push(a.clone());
                }
            }
            Some(a) => {
                if auto.all {
                    return Err(Invalid(format!(
                        "every app's writes are approved automatically, {a}'s among them: turn that off first \
                         (held_auto without app, on false)"
                    ))
                    .into());
                }
                auto.apps.retain(|x| x != a);
            }
        }
        q.save_auto(&auto)?;
    }
    let mut out = json!({"auto": q.auto(), "open_hours": OPEN_AUTO_HOURS});
    if on == Some(true) {
        let (approved, flagged) = sweep(state, store, who, via).await;
        out["approved"] = json!(approved);
        out["flagged"] = json!(flagged);
    }
    Ok(out)
}

/// Writes `item` into the memory as the local caller (`who`) approving it would.
async fn approve(
    state: &Arc<State>,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    item: &Item,
) -> Result<Value> {
    let scope = &state.scope;
    match item.kind.as_str() {
        NOTE => approve_note(state, store, scope, who, item).await,
        _ => approve_session(state, store, scope, who, via, item).await,
    }
}

/// `/admin` `held_list`, `held_approve`, `held_reject`, `held_auto` and `held_check`: the local caller's (`via.local_admin`), on its
/// own port. Approving writes the item as the local caller (`who`) would have, dated when the app sent it.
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
    let op = req["op"].as_str().unwrap_or_default();
    // The check alone, on a text the caller sends.
    if op == "held_check" {
        let text = match &req["text"] {
            Value::String(t) if t.len() <= MAX_CHECK_TEXT => t,
            Value::String(_) => {
                return Err(Invalid(format!(
                    "text: at most {} KB is checked at once",
                    MAX_CHECK_TEXT >> 10
                ))
                .into());
            }
            _ => return Err(Invalid("text is the text to check".into()).into()),
        };
        return Ok(held_check::check_text(text).await.json());
    }
    let q = state.held.as_ref().ok_or_else(|| {
        Refused("this server keeps no held writes (serve --local keeps them)".into())
    })?;
    if op == "held_auto" {
        return set_auto(state, store, who, via, req).await;
    }
    if op == "held_list" {
        // Sessions of auto-approved apps open long enough are approved here, lazily.
        sweep(state, store, who, via).await;
        let items = {
            let _l = q.lock.lock().unwrap();
            q.all()
        };
        let apps = held_keys(state).await.unwrap_or_else(|e| {
            eprintln!("held_list: the held keys can't be read: {e:#}");
            vec![]
        });
        return Ok(json!({
            "held": items.iter().map(shown).collect::<Vec<_>>(),
            "expire_after_days": TTL_DAYS.to_string(),
            "auto": q.auto(),
            "apps": apps,
            "open_hours": OPEN_AUTO_HOURS,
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
    match approve(state, store, who, via, &item).await {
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
