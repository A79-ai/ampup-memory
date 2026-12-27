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
//! Each session also has a task line: what it was asked to do, in a few words ("Fixing login bug WEB-1842"), written
//! by the routing model from its first request ([`Table::name_task`]), only while the feed is on. Readers see the
//! line, never the request: the request is its person's.
//!
//! A session's first request is also checked against the others open in its memory ([`Table::overlaps`]): one in
//! the same repository that names the same issue, or whose task line the request matches, is told to its agent in a
//! line, so two agents don't do the same work unknowingly. Only what the feed already shows that caller.
//!
//! Held in this server's memory alone, never written to the store. An entry is shown for [`FRESH`] after its last
//! heartbeat, then dropped. It goes at once when its session ends, its person is forgotten, its team or org is
//! deleted or emptied, or a heartbeat or a read finds the feed off. Those done by another process are caught too: a
//! read shows nothing kept before the directory's [`crate::people::directory::Org::since_in`] for the memory, and
//! nothing of a person the org has forgotten. Each replica keeps its own table: on a deployment of several, a read
//! shows the sessions whose heartbeats reached the server it reached.

use std::collections::{BTreeSet, HashMap};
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
/// The longest task line kept, in characters.
const MAX_TASK: usize = 100;
/// The most sessions an overlap notice names ([`Table::overlaps`]).
const MAX_OVERLAPS: usize = 3;
/// How long a session's agent is remembered to have been told of another on the same work: past it, it may be told
/// again. And the most sessions remembered so.
const TOLD_FOR: Duration = Duration::from_secs(3600);
const MAX_TOLD: usize = 20_000;
/// Words of a task line or request that say nothing of what the work is ([`work_words`]).
const PLAIN_WORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "into", "onto", "that", "this", "these", "those", "when",
    "where", "what", "which", "while", "then", "than", "also", "some", "all", "any", "our", "your",
    "its", "via", "per", "about", "add", "fix", "make", "update", "change", "remove", "move",
    "use", "get", "set", "new", "please", "can", "could", "should", "would", "need", "want",
    "help", "look", "see", "check", "work", "working", "code", "file", "files", "bug", "issue",
    "ticket", "task",
];
/// Prefixes shaped like an issue key that name a standard or a version, never a piece of work (`UTF-8`, `SHA-256`).
const NOT_ISSUES: &[&str] = &[
    "UTF", "SHA", "MD", "GPT", "ISO", "RFC", "HTTP", "TLS", "SSL", "IPV", "ES", "PEP",
];
/// The most of a session's first request the routing model reads for its task line, in characters.
const REQUEST_CHARS: usize = 2_000;
/// What the routing model is asked for a task line: `{request}` is the session's first request, redacted.
const TASK_PROMPT: &str = "A coding agent was just given the request below. Teammates see a live feed of everyone's \
agents, and other agents read it to know who is working on what. Say what this agent is working on, in one line of \
at most 10 words that starts with a verb ending in -ing, such as \"Fixing login bug WEB-1842\" or \"Adding rate \
limits to the billing API\". Keep an issue or ticket id, and the feature, service or file it names. Leave out \
people's names, secrets, URLs, numbers that aren't ids, and anything personal. If the request asks for nothing to \
be done, answer none. Answer with the line alone.\n\nThe request:\n{request}";

/// The live sessions this server has heard from: by memory, then by who started each and its id.
#[derive(Default)]
pub struct Table {
    sessions: Mutex<HashMap<Scope, Sessions>>,
    /// The sessions each session's agent was already told work on the same as it ([`Table::overlaps`]), by its
    /// person and id: their keys as readers see them (`key_of`), never told twice. Kept [`TOLD_FOR`].
    told: Mutex<HashMap<(String, String), Told>>,
    /// `serve --local`'s: the feed is on.
    local: bool,
}

/// One memory's live sessions, by who started each (normalized) and its id.
type Sessions = HashMap<(String, String), Entry>;

/// When a session's agent was last told of others on the same work, and their keys (`key_of`).
type Told = (Instant, BTreeSet<String>);

struct Entry {
    harness: Option<String>,
    repo: Option<String>,
    /// The conversation it runs in: none is shown once its person forgot it.
    of: Option<String>,
    /// When the session started (µs), from its record.
    started_at: i64,
    /// When this entry was made (µs): nothing kept before the memory's `since_in` is shown.
    kept_at: i64,
    /// What it was asked to do, in a few words ([`Table::name_task`]).
    task: Option<String>,
    /// The tool its last heartbeat named: none before its first.
    tool: Option<String>,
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
            told: Default::default(),
            local,
        }
    }

    /// Whether the feed holds and shows the sessions of a caller signed in `via`: everyone's where it is on, but on
    /// `serve --local` its own caller's alone. A person an app on that machine names in `x-memstore-user` is kept
    /// out of it both ways, as their notes are kept from that caller.
    pub fn holds(&self, via: &crate::people::directory::SignIn) -> bool {
        !self.local || via.local_admin.is_some()
    }

    /// Whether `org`'s feed is on here (always on `serve --local`).
    pub fn on(&self, dir: &Directory, org: &str) -> bool {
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
        // One of a conversation its person forgot whole sends no more.
        let vis = store.lagging_visibility(scope, crate::MAIN).await?;
        let forgot =
            |e: &Entry| (e.of.as_deref()).is_some_and(|c| vis.forgot_conversation(c, who.user()));
        let forgotten = || json!({"live_feed": false, "forgotten": true});
        // Kept already, and still fresh: the key names its owner, so only they reach it.
        if let Some(e) = self
            .sessions
            .lock()
            .unwrap()
            .get_mut(scope)
            .and_then(|s| s.get_mut(&key))
            .filter(|e| e.seen.elapsed() < FRESH && !forgot(e))
        {
            (e.tool, e.target, e.agent, e.at, e.seen) =
                (Some(tool), target, agent, now, Instant::now());
            return Ok(json!({"live_feed": true}));
        }
        let mut entry = self.opened(store, scope, who, id).await?;
        if forgot(&entry) {
            self.end(scope, who, id);
            return Ok(forgotten());
        }
        (entry.tool, entry.target, entry.agent) = (Some(tool), target, agent);
        self.keep(scope, key, entry);
        Ok(json!({"live_feed": true}))
    }

    /// Gives `who`'s session `id` in `scope` its task line, from `request`, its first (as the session keeps it,
    /// redacted): what it was asked to do in a few words, which readers see in place of the request. One short call
    /// to the routing model ([`crate::extract::Extractor::route_from_env`], which reads every request already), made
    /// only while the org's feed is on; none where no routing model runs, or where it answers that nothing was asked.
    /// Kept as a heartbeat is, for the session's owner alone, and only while it is open.
    pub async fn name_task(
        &self,
        store: &Store,
        scope: &Scope,
        who: &Principal,
        id: &str,
        request: &str,
    ) -> Result<()> {
        if !self.shows(store, scope).await? {
            return Ok(());
        }
        let Some(model) = crate::extract::Extractor::route_from_env()? else {
            return Ok(());
        };
        let request: String = crate::hook::redact(request.trim())
            .chars()
            .take(REQUEST_CHARS)
            .collect();
        let said = model
            .complete_with(&TASK_PROMPT.replace("{request}", &request), 40)
            .await?;
        let Some(task) = task_line(&said) else {
            return Ok(());
        };
        // The call took a while: the feed may be off by now.
        if !self.shows(store, scope).await? {
            return Ok(());
        }
        let key = (norm_id(who.user()), id.to_string());
        if let Some(e) = self
            .sessions
            .lock()
            .unwrap()
            .get_mut(scope)
            .and_then(|s| s.get_mut(&key))
            .filter(|e| e.seen.elapsed() < FRESH)
        {
            (e.task, e.seen) = (Some(task), Instant::now());
            return Ok(());
        }
        let mut entry = match self.opened(store, scope, who, id).await {
            Ok(e) => e,
            // Ended (or no longer the caller's) while its line was written: nothing to show.
            Err(e) if e.downcast_ref::<Refused>().is_some() => return Ok(()),
            Err(e) => return Err(e),
        };
        entry.task = Some(task);
        self.keep(scope, key, entry);
        Ok(())
    }

    /// Whether `scope` has a live feed here: an org's memory whose org shows it.
    pub async fn shows(&self, store: &Store, scope: &Scope) -> Result<bool> {
        Ok(match scope.org_name() {
            Some(org) => self.on(&store.directory().await?.dir, org),
            None => false,
        })
    }

    /// A new entry for `who`'s session `id` in `scope`, from its own record: refused for a session that isn't
    /// theirs, or that has ended.
    async fn opened(
        &self,
        store: &Store,
        scope: &Scope,
        who: &Principal,
        id: &str,
    ) -> Result<Entry> {
        let l = crate::sessions::find(store, scope, who, id).await?;
        let part = l.session.as_ref();
        if part.is_some_and(|s| s.ended_at.is_some()) {
            return Err(Refused(format!("session {id} has ended")).into());
        }
        let now = now_micros();
        Ok(Entry {
            harness: part.and_then(|s| s.harness.as_deref().map(String::from)),
            repo: part.and_then(|s| s.repo.as_deref().map(String::from)),
            of: crate::qa_log::conversation_of(&l),
            started_at: l.asked_at,
            kept_at: now,
            task: None,
            tool: None,
            target: None,
            agent: None,
            at: now,
            seen: Instant::now(),
        })
    }

    /// Keeps `entry` under `key` in `scope`, making room past [`MAX_PER_SCOPE`]. Merged into one kept there meanwhile:
    /// a heartbeat and a task line of a new entry each read the session's record before they keep it, and the later
    /// must not drop the other's (its step, or its line).
    fn keep(&self, scope: &Scope, key: (String, String), entry: Entry) {
        let mut t = self.sessions.lock().unwrap();
        let s = t.entry(scope.clone()).or_default();
        s.retain(|_, e| e.seen.elapsed() < FRESH);
        if let Some(e) = s.get_mut(&key) {
            if entry.task.is_some() {
                e.task = entry.task;
            }
            if entry.tool.is_some() {
                (e.tool, e.target, e.agent, e.at) =
                    (entry.tool, entry.target, entry.agent, entry.at);
            }
            e.seen = Instant::now();
            return;
        }
        if s.len() >= MAX_PER_SCOPE
            && !s.contains_key(&key)
            && let Some(oldest) = s.iter().min_by_key(|(_, e)| e.seen).map(|(k, _)| k.clone())
        {
            s.remove(&oldest);
        }
        s.insert(key, entry);
    }

    /// The sessions open in `scope` on the same work as `who`'s session `id`, whose first request is `request`, for its
    /// agent: a line each, at most [`MAX_OVERLAPS`], other people's before `who`'s own, each newest first, and none
    /// `id`'s agent was told of already ([`TOLD_FOR`]). One is in the same repository as `id` (its record says) and
    /// has a task line that names an issue the request names, or whose words the request has ([`same_work`]). From
    /// what [`Table::read`] shows `who` alone, so never a session `who` may not see in the feed; none while it is off,
    /// or where `id` names no repository.
    pub async fn overlaps(
        &self,
        store: &Store,
        scope: &Scope,
        who: &Principal,
        id: &str,
        request: &str,
    ) -> Result<Vec<String>> {
        if !self.shows(store, scope).await? {
            return Ok(vec![]);
        }
        let l = crate::sessions::find(store, scope, who, id).await?;
        let Some(repo) = l
            .session
            .as_ref()
            .and_then(|s| s.repo.as_deref())
            .map(|r| r.trim().to_lowercase())
            .filter(|r| !r.is_empty())
        else {
            return Ok(vec![]);
        };
        let feed = match self.read(store, scope, who).await {
            Ok(feed) => feed,
            Err(e) if e.downcast_ref::<Off>().is_some() => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        let request = crate::hook::redact(request);
        let now = now_micros();
        let asker = (norm_id(who.user()), id.to_string());
        let told = self
            .told
            .lock()
            .unwrap()
            .get(&asker)
            .filter(|(at, _)| at.elapsed() < TOLD_FOR)
            .map(|(_, keys)| keys.clone())
            .unwrap_or_default();
        // Someone else's first, then the caller's own other sessions: each newest first, as the feed has them.
        let mut rows: Vec<&Value> = feed["sessions"]
            .as_array()
            .map(|a| a.iter().collect())
            .unwrap_or_default();
        rows.sort_by_key(|r| r["mine"].as_bool() == Some(true));
        let lines: Vec<(String, String)> = rows
            .into_iter()
            .filter(|r| r["session_id"].as_str() != Some(id))
            .filter(|r| r["key"].as_str().is_some_and(|k| !told.contains(k)))
            .filter(|r| r["repo"].as_str().map(|x| x.trim().to_lowercase()) == Some(repo.clone()))
            .filter_map(|r| {
                let task = r["task"].as_str()?;
                let why = same_work(&request, task)?;
                let whose = match r["mine"].as_bool() {
                    Some(true) => "You, in another session".to_string(),
                    _ => r["person"].as_str().unwrap_or("someone").to_string(),
                };
                let harness = r["harness"]
                    .as_str()
                    .map(|h| format!(" ({h})"))
                    .unwrap_or_default();
                let last = match r["last"]["tool"].as_str() {
                    Some(tool) => {
                        let on = r["last"]["target"]
                            .as_str()
                            .map(|t| format!(" {t}"))
                            .unwrap_or_default();
                        format!(
                            "; last {tool}{on} {} ago",
                            ago(now, r["at"].as_i64().unwrap_or(now))
                        )
                    }
                    None => String::new(),
                };
                Some((
                    r["key"].as_str().unwrap_or_default().to_string(),
                    format!(
                        "{whose}{harness}, started {} ago: {task}{last} ({why})",
                        ago(now, r["started_at"].as_i64().unwrap_or(now))
                    ),
                ))
            })
            .take(MAX_OVERLAPS)
            .collect();
        if !lines.is_empty() {
            let mut t = self.told.lock().unwrap();
            t.retain(|_, (at, _)| at.elapsed() < TOLD_FOR);
            if t.len() >= MAX_TOLD
                && !t.contains_key(&asker)
                && let Some(oldest) = t
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(k, _)| k.clone())
            {
                t.remove(&oldest);
            }
            let (at, keys) = t
                .entry(asker)
                .or_insert_with(|| (Instant::now(), BTreeSet::new()));
            *at = Instant::now();
            keys.extend(lines.iter().map(|(k, _)| k.clone()));
        }
        Ok(lines.into_iter().map(|(_, line)| line).collect())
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
        let vis = store.lagging_visibility(scope, crate::MAIN).await?;
        let mut rows: Vec<(i64, Value)> = vec![];
        if let Some(s) = self.sessions.lock().unwrap().get_mut(scope) {
            s.retain(|(person, _), e| {
                e.seen.elapsed() < FRESH
                    && since.is_some_and(|t| e.kept_at >= t)
                    && !held.is_some_and(|o| o.forgotten.contains(person))
                    && !(e.of.as_deref()).is_some_and(|c| vis.forgot_conversation(c, person))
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
                    "task": e.task,
                    "last": e.tool.as_ref().map(|tool| json!({"tool": tool, "target": e.target, "agent_id": e.agent})),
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
        let mut rows: Vec<Value> = rows.into_iter().map(|(_, r)| r).collect();
        mark_same_work(&mut rows);
        Ok(json!({
            "org": org,
            "scope": scope.to_string(),
            "fresh_secs": FRESH.as_secs(),
            "sessions": rows,
        }))
    }

    /// Drops `who`'s session `id` in `scope`: it has ended.
    pub fn end(&self, scope: &Scope, who: &Principal, id: &str) {
        let key = (norm_id(who.user()), id.to_string());
        if let Some(s) = self.sessions.lock().unwrap().get_mut(scope) {
            s.remove(&key);
        }
        self.told.lock().unwrap().remove(&key);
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

/// The issue ids `text` names: keys such as `ENG-142` (uppercase, as trackers write them) and numbers such as `#88`.
fn issue_ids(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '#'))
        .filter_map(|t| {
            let t = t.trim_matches('-');
            if let Some(n) = t.strip_prefix('#') {
                return (!n.is_empty() && n.len() <= 7 && n.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| t.to_string());
            }
            let mut parts = t.split('-');
            let key = parts.next()?;
            let rest: Vec<&str> = parts.collect();
            let keyed = (2..=10).contains(&key.len())
                && key.starts_with(|c: char| c.is_ascii_uppercase())
                && key
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && !NOT_ISSUES.contains(&key.trim_end_matches(|c: char| c.is_ascii_digit()));
            let numbered = !rest.is_empty()
                && rest
                    .iter()
                    .all(|p| (1..=7).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()));
            (keyed && numbered).then(|| t.to_string())
        })
        .collect()
}

/// The words of `text` that say what the work is, each cut to its stem: no issue ids, no [`PLAIN_WORDS`], none under
/// three letters.
fn work_words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() >= 3 && !w.chars().all(|c| c.is_ascii_digit()))
        .filter(|w| !PLAIN_WORDS.contains(&w.as_str()))
        .map(|w| {
            for end in ["ing", "ed", "es", "s"] {
                if let Some(stem) = w.strip_suffix(end)
                    && stem.chars().count() >= 3
                {
                    return stem.to_string();
                }
            }
            w
        })
        .filter(|w| !PLAIN_WORDS.contains(&w.as_str()))
        .collect()
}

/// Why `task` (another session's line) is the same work as `request`: an issue id both name, else most of the line's
/// own words (two at least, and two in three) said in the request. None when neither.
fn same_work(request: &str, task: &str) -> Option<String> {
    let shared: Vec<String> = issue_ids(request)
        .intersection(&issue_ids(task))
        .cloned()
        .collect();
    if !shared.is_empty() {
        return Some(format!("same issue {}", shared.join(", ")));
    }
    // Its first word is what is being done to it (`Fixing`, `Adding`): the rest is what.
    let what = task.split_once(char::is_whitespace).map_or("", |(_, w)| w);
    let line = work_words(what);
    let said = work_words(request);
    let n = line.intersection(&said).count();
    (n >= 2 && n * 3 >= line.len() * 2).then(|| "a similar task".to_string())
}

/// Marks each of `rows` (one read's) that is on the same work as others of them: `same_work`, a `{key, why}` for each
/// in the same repository whose task line names an issue its line names, or whose line its line says most of
/// ([`same_work`], either way). Only between the rows read, so never a session the reader doesn't see.
fn mark_same_work(rows: &mut [Value]) {
    let lines: Vec<Option<(String, String, String)>> = rows
        .iter()
        .map(|r| {
            Some((
                r["key"].as_str()?.to_string(),
                r["repo"].as_str()?.trim().to_lowercase(),
                r["task"].as_str()?.to_string(),
            ))
        })
        .collect();
    for (i, row) in rows.iter_mut().enumerate() {
        let Some((_, repo, task)) = &lines[i] else {
            continue;
        };
        let same: Vec<Value> = lines
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .filter_map(|(_, l)| l.as_ref())
            .filter(|(_, r, _)| !repo.is_empty() && r == repo)
            .filter_map(|(key, _, other)| {
                let why = same_work(task, other).or_else(|| same_work(other, task))?;
                Some(json!({"key": key, "why": why}))
            })
            .collect();
        if !same.is_empty() {
            row["same_work"] = json!(same);
        }
    }
}

/// `at` (µs) before `now`, in a few characters.
fn ago(now: i64, at: i64) -> String {
    let secs = (now - at).max(0) / 1_000_000;
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", secs / 60),
        _ => format!("{} h", secs / 3600),
    }
}

/// The task line in the routing model's answer `said`: its first line, without quotes or a closing stop, redacted, at
/// most [`MAX_TASK`] characters. None for `none` or nothing.
fn task_line(said: &str) -> Option<String> {
    let line = said.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '*' | '“' | '”'))
        .trim_end_matches('.')
        .trim();
    if line.is_empty() || line.eq_ignore_ascii_case("none") {
        return None;
    }
    name(&json!(crate::hook::redact(line)), MAX_TASK)
}

/// The feed `feed` ([`Table::read`]) as an agent reads it (`working_now`): a line per open session, newest first.
pub fn as_text(feed: &Value) -> String {
    let now = now_micros();
    let ago = |at: i64| ago(now, at);
    let sessions = feed["sessions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if sessions.is_empty() {
        return format!(
            "No agent session in {} sent anything in the last {} s.",
            feed["scope"].as_str().unwrap_or_default(),
            feed["fresh_secs"]
        );
    }
    let mut out = format!(
        "Agent sessions working now in {} (newest first; each heard from in the last {} s):",
        feed["scope"].as_str().unwrap_or_default(),
        feed["fresh_secs"]
    );
    for s in sessions {
        let who = match s["mine"].as_bool() {
            Some(true) => "You".to_string(),
            _ => s["person"].as_str().unwrap_or("someone").to_string(),
        };
        let mut line = format!("\n- {who}");
        if let Some(h) = s["harness"].as_str() {
            line.push_str(&format!(" ({h})"));
        }
        if let Some(r) = s["repo"].as_str() {
            line.push_str(&format!(" in {r}"));
        }
        line.push_str(&format!(
            ", started {} ago",
            ago(s["started_at"].as_i64().unwrap_or(now))
        ));
        if let Some(t) = s["task"].as_str() {
            line.push_str(&format!(": {t}"));
        }
        if let Some(tool) = s["last"]["tool"].as_str() {
            let on = s["last"]["target"]
                .as_str()
                .map(|t| format!(" {t}"))
                .unwrap_or_default();
            let by = s["last"]["agent_id"]
                .as_str()
                .map(|a| format!(", subagent {a}"))
                .unwrap_or_default();
            line.push_str(&format!(
                " (last: {tool}{on}{by}, {} ago)",
                ago(s["at"].as_i64().unwrap_or(now))
            ));
        }
        out.push_str(&line);
    }
    out
}

/// An entry's key as a reader sees it: stable while the server runs, and naming neither its session nor its person.
fn key_of(person: &str, id: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (person, id).hash(&mut h);
    format!("{:016x}", h.finish())
}
