//! The live feed: what each open agent session is doing right now, for whoever reads the memory it runs in, while
//! its org's `live_feed` setting is on ([`Directory::shows_live_feed`]). Always on for `serve --local`, whose one
//! caller (the person who runs it on this machine) is the only one who reads it and can change no setting.
//!
//! A session's hooks send a heartbeat as its agent works (`POST /sessions/live`): the tool it ran and on what (a
//! file's path or a command's first word), and the subagent that ran it. Only the session's owner keeps one here: a
//! heartbeat for a session that isn't the caller's own ([`crate::sessions::find`]) is refused, and who started it,
//! its harness, its repository and when it started are read from its own record, never from the heartbeat. Readers
//! read the entries of the memory they read (`/browse {"op": "live"}`): a team's sessions reach no other team's
//! readers, and an org's reach no other org.
//!
//! Held in this server's memory alone, never written to the store. An entry is shown for [`FRESH`] after its last
//! heartbeat, then dropped. It goes at once when its session ends, its person is forgotten, its team or org is
//! deleted or emptied, or a heartbeat or a read finds the feed off. Those done by another process are caught too: a
//! read shows nothing kept before the directory's [`crate::people::directory::Org::since_in`] for the memory, and
//! nothing of a person the org has forgotten. Each replica keeps its own table: on a deployment of several, a read
//! shows the sessions whose heartbeats reached the server it reached.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};

use crate::auth::acl::norm_id;
use crate::people::directory::Directory;
use crate::runs::Refused;
use crate::{Principal, Scope, Store, now_micros};

/// How long an entry is shown after its last heartbeat. The hooks send one at most every 10 s while the agent works.
pub const FRESH: Duration = Duration::from_secs(120);
/// Most entries one memory holds at once. Past it, the one whose last heartbeat is oldest goes.
const MAX_PER_SCOPE: usize = 2_000;
/// The longest tool name or subagent id kept, in characters.
const MAX_NAME: usize = 64;
/// The longest target kept (a file's path or a command's first word), in characters.
const MAX_TARGET: usize = 200;

/// The live sessions this server has heard from: by memory, then by who started each and its id.
#[derive(Default)]
pub struct Table {
    sessions: Mutex<HashMap<Scope, Sessions>>,
    /// `serve --local`'s: the feed is on.
    local: bool,
}

/// One memory's live sessions, by who started each (normalized) and its id.
type Sessions = HashMap<(String, String), Entry>;

struct Entry {
    harness: Option<String>,
    repo: Option<String>,
    /// When the session started (µs), from its record.
    started_at: i64,
    /// When this entry was made (µs): nothing kept before the memory's `since_in` is shown.
    kept_at: i64,
    tool: String,
    target: Option<String>,
    agent: Option<String>,
    /// When its last heartbeat came (µs).
    at: i64,
    seen: Instant,
}

/// The memory read has no live feed now: a refusal (403), not a failure.
#[derive(Debug)]
pub struct Off(pub String);

impl std::fmt::Display for Off {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Off {}

impl Table {
    /// The table of a server, `serve --local` (`local`) or not.
    pub fn new(local: bool) -> Self {
        Table {
            sessions: Default::default(),
            local,
        }
    }

    /// Whether `org`'s feed is on here.
    fn on(&self, dir: &Directory, org: &str) -> bool {
        self.local || dir.shows_live_feed(org)
    }

    /// Keeps a heartbeat of `who`'s session `session_id` in `scope`: `{session_id, tool, target?, agent_id?}`. Answers
    /// whether the org's feed is on (`{"live_feed": false}` keeps nothing, so the hooks stop sending). Refused for a
    /// session that isn't `who`'s own in `scope`, or that has ended.
    pub async fn beat(
        &self,
        store: &Store,
        scope: &Scope,
        who: &Principal,
        args: &Value,
    ) -> Result<Value> {
        let id = args["session_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Refused("session_id is required".into()))?;
        let tool = name(&args["tool"], MAX_NAME)
            .ok_or_else(|| Refused("tool is required: the tool the agent ran".into()))?;
        let target = name(&args["target"], MAX_TARGET);
        let agent = name(&args["agent_id"], MAX_NAME);
        // A person's own memory has no feed: it is an org's.
        let Some(org) = scope.org_name() else {
            return Ok(json!({"live_feed": false}));
        };
        if !self.on(&store.directory().await?.dir, org) {
            self.drop_org(org);
            return Ok(json!({"live_feed": false}));
        }
        let key = (norm_id(who.user()), id.to_string());
        let now = now_micros();
        // Kept already, and still fresh: the key names its owner, so only they reach it.
        if let Some(e) = self
            .sessions
            .lock()
            .unwrap()
            .get_mut(scope)
            .and_then(|s| s.get_mut(&key))
            .filter(|e| e.seen.elapsed() < FRESH)
        {
            (e.tool, e.target, e.agent, e.at, e.seen) = (tool, target, agent, now, Instant::now());
            return Ok(json!({"live_feed": true}));
        }
        // New here: its own record says it is the caller's, and where it runs.
        let l = crate::sessions::find(store, scope, who, id).await?;
        let part = l.session.as_ref();
        if part.is_some_and(|s| s.ended_at.is_some()) {
            return Err(Refused(format!("session {id} has ended")).into());
        }
        let entry = Entry {
            harness: part.and_then(|s| s.harness.as_deref().map(String::from)),
            repo: part.and_then(|s| s.repo.as_deref().map(String::from)),
            started_at: l.asked_at,
            kept_at: now,
            tool,
            target,
            agent,
            at: now,
            seen: Instant::now(),
        };
        let mut t = self.sessions.lock().unwrap();
        let s = t.entry(scope.clone()).or_default();
        s.retain(|_, e| e.seen.elapsed() < FRESH);
        if s.len() >= MAX_PER_SCOPE
            && !s.contains_key(&key)
            && let Some(oldest) = s.iter().min_by_key(|(_, e)| e.seen).map(|(k, _)| k.clone())
        {
            s.remove(&oldest);
        }
        s.insert(key, entry);
        Ok(json!({"live_feed": true}))
    }

    /// The open sessions of `scope`, newest heartbeat first, for `who`, whom the server let read it. Refused ([`Off`])
    /// while its org's feed is off, and in a person's own memory.
    pub async fn read(&self, store: &Store, scope: &Scope, who: &Principal) -> Result<Value> {
        let Some(org) = scope.org_name() else {
            return Err(
                Off("a person's own memory has no live feed: it is an org's".into()).into(),
            );
        };
        let folded = store.directory().await?;
        if !self.on(&folded.dir, org) {
            self.drop_org(org);
            return Err(Off(format!(
                "the live feed is off in {org}: its admins turn it on (set_settings {{\"live_feed\": true}})"
            ))
            .into());
        }
        // Still the org's: kept since it (or this team) was made or last emptied, by someone it hasn't forgotten.
        let held = folded.dir.orgs.get(org);
        let since = held.map_or(Some(0), |o| o.since_in(scope));
        let me = norm_id(who.user());
        let mut rows: Vec<(i64, Value)> = vec![];
        if let Some(s) = self.sessions.lock().unwrap().get_mut(scope) {
            s.retain(|(person, _), e| {
                e.seen.elapsed() < FRESH
                    && since.is_some_and(|t| e.kept_at >= t)
                    && !held.is_some_and(|o| o.forgotten.contains(person))
            });
            for ((person, id), e) in s.iter() {
                let mine = *person == me;
                let mut row = json!({
                    "key": key_of(person, id),
                    "person": person,
                    "mine": mine,
                    "harness": e.harness,
                    "repo": e.repo,
                    "started_at": e.started_at,
                    "last": {"tool": e.tool, "target": e.target, "agent_id": e.agent},
                    "at": e.at,
                });
                // Its id is its owner's: no one else's call names it.
                if mine {
                    row["session_id"] = json!(id);
                }
                rows.push((e.at, row));
            }
        }
        rows.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        Ok(json!({
            "org": org,
            "scope": scope.to_string(),
            "fresh_secs": FRESH.as_secs(),
            "sessions": rows.into_iter().map(|(_, r)| r).collect::<Vec<_>>(),
        }))
    }

    /// Drops `who`'s session `id` in `scope`: it has ended.
    pub fn end(&self, scope: &Scope, who: &Principal, id: &str) {
        if let Some(s) = self.sessions.lock().unwrap().get_mut(scope) {
            s.remove(&(norm_id(who.user()), id.to_string()));
        }
    }

    /// Drops every session of `user` in `org` (every org with `None`): they are forgotten.
    pub fn drop_person(&self, user: &str, org: Option<&str>) {
        let user = norm_id(user);
        for (scope, s) in self.sessions.lock().unwrap().iter_mut() {
            if org.is_none_or(|o| scope.org_name() == Some(o)) {
                s.retain(|(person, _), _| *person != user);
            }
        }
    }

    /// Drops every session of `org`: it was deleted or emptied, or its feed is off.
    pub fn drop_org(&self, org: &str) {
        self.sessions
            .lock()
            .unwrap()
            .retain(|scope, _| scope.org_name() != Some(org));
    }

    /// Drops every session of `scope`: its team was deleted.
    pub fn drop_scope(&self, scope: &Scope) {
        self.sessions.lock().unwrap().remove(scope);
    }
}

/// A name the heartbeat gave, as kept: trimmed, without control characters, at most `max` characters. None if empty.
fn name(v: &Value, max: usize) -> Option<String> {
    let s: String = v
        .as_str()?
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect();
    (!s.is_empty()).then_some(s)
}

/// An entry's key as a reader sees it: stable while the server runs, and naming neither its session nor its person.
fn key_of(person: &str, id: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (person, id).hash(&mut h);
    format!("{:016x}", h.finish())
}
