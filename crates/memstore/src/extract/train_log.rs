//! The training log (`AMPUP_MEMORY_TRAIN_LOG`): every model call memstore makes for a scope, kept whole (the prompt, the
//! reply, what the call cost, what it was for and what it read) with the outcome the caller's own checks gave it, so
//! a smaller model can later be trained on what the big one did, and scored on what its replies came to. Off unless a
//! location is named: the log holds the text of the episodes and runs the calls read, so it is the operator's
//! decision, per deployment, to keep one. [`crate::train_data`] sweeps it of what the memory has since forgotten and
//! exports it as training examples.
//!
//! - **One directory per request.** `<root>/v1/<org>/<role>/<first byte>/<id>/`, where `<id>` is the SHA-256 of the
//!   scope, backend, model and request body as sent (the model-call cache's key, with the scope): the same request
//!   asked again in the same scope, or answered from the cache, is the same directory, written once, and the same
//!   words read in another scope are a record of that scope's own. `record.json` holds the `prompt`
//!   and the request's `params`, the `reply` text, how it `finish`ed, whether its caller could `usable` it, the tokens
//!   and latency, `cached` (the model-call cache answered it), the `role` (what the call was for) and `refs` (what it
//!   read: the episode with its source, ACL and time, or the runs and the situation a note was written from).
//! - **What a request holds, once.** A chat call's `params` are what else it asked of the API (thinking,
//!   temperature); a decisions model's request is its own `prompt` (its state and questions), kept there alone. A
//!   routing call ([`Ctx::routing`]) names each line it asked about by the line's key, its text (a line of an index
//!   thousands of calls show alike) left out, and says so (`prompt_kept: "line keys"`, else `"whole"`): the
//!   question it routed, every line's key and score and the pick are what an audit of routing reads, and the export
//!   leaves such a record out, as its prompt isn't what was sent.
//! - **Outcomes are further files in it.** The caller's checks run after the reply: how many facts the quote rule
//!   kept, what the reconcile step decided, whether a note had its sections, which line the router named. Each is its
//!   own `verdict.<ms>.json`, never a rewrite of the record, so any number of processes share a location.
//! - **Markers say what a call read.** `<root>/v1/<org>/_by/<scope hash>/<kind>/<ref>/<role>.<id>` is a small object
//!   per episode (`kind` `episode`, holding the ACL it had) or run (`run`) a call read, so a forgotten episode's
//!   calls are found without reading the log: [`purge_ref`] removes them, and the sweep in `crate::train_data` finds
//!   the ones whose episode or run is gone by another path (offboarding, retention, a retraction).
//!   A call that read no episode or run is marked `untracked` with the day it was made, and the sweep removes it after
//!   30 days. One that shows what a session's person said ([`said_in`]: the question routed, a run read at a moment of
//!   it) is marked with that session too, as a run of the session's scope, so what is forgotten of the session takes
//!   it; a question a server is asked outside any session isn't logged ([`asked`]). A record is written only once all
//!   its markers are.
//! - **Per org.** An org's records sit under its own prefix, so one tenant's data is one prefix to read, hand over or
//!   delete ([`purge_org`]). A call that names no scope, or an org whose name isn't a plain one (lower-case letters,
//!   digits and `_`, as every org's is), isn't kept: it has no tenant's prefix to go under.
//! - **Advice routing.** A server queues routing records and their verdicts together, each with its session: once it is
//!   marked, and before it is written, what was forgotten of the session since is looked up. Offline tools, learning
//!   and extraction still finish their writes inline so replay and deletion see the records immediately.
//!
//! The location is a directory or an object-store URI, as `AMPUP_MEMORY_MODEL_CACHE`'s is.

pub(crate) mod queue;

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result};
use futures::TryStreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{Episode, Scope};

/// What a path covers; a change to a record's shape that a reader must tell gets a new one.
const RECIPE: &str = "v1";
/// The longest a write may take: the call is waiting on it.
const WRITE_SECS: u64 = 5;
/// Where the markers of what calls read are, under an org.
const BY: &str = "_by";

struct Sink {
    files: crate::whole_files::Folder,
    location: String,
    warned: AtomicBool,
}

static SINK: LazyLock<Option<Sink>> = LazyLock::new(|| {
    let location = crate::settings::TRAIN_LOG.given()?;
    if location.eq_ignore_ascii_case("off") {
        return None;
    }
    match crate::whole_files::Folder::open(&location) {
        Ok(files) => {
            eprintln!("training log: {location}/{RECIPE}");
            Some(Sink {
                files,
                location,
                warned: AtomicBool::new(false),
            })
        }
        Err(e) => {
            eprintln!("training log: none ({e:#}); model calls aren't logged");
            None
        }
    }
});

impl Sink {
    /// Whether the object is there now: written, or already (a record is immutable).
    async fn put(&self, path: &str, body: Vec<u8>) -> bool {
        // A record is immutable: where one exists the request was logged before.
        let put = self.files.put(path, body, false);
        let r = tokio::time::timeout(std::time::Duration::from_secs(WRITE_SECS), put).await;
        let err = match r {
            Ok(Ok(())) => return true,
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => format!("no answer in {WRITE_SECS}s"),
        };
        if !self.warned.swap(true, Ordering::Relaxed) {
            eprintln!(
                "training log {}: can't write {path} ({err}); carrying on without (further failures aren't logged)",
                self.location
            );
        }
        false
    }
}

/// Deletes what writes that never finished left in the log ([`crate::whole_files::Folder::clear`]): with each sweep,
/// and with each purge, which can't tell whose it is and takes all of it.
pub async fn clear() -> Result<()> {
    sink()?.files.clear().await;
    Ok(())
}

/// Whether calls are being logged.
pub fn enabled() -> bool {
    SINK.is_some()
}

/// The directory a server logs by: an org's calls are kept only where its settings say `train_log`
/// (`Directory::trains`). Unset (`memstore train-log`, tests, a store with no server), every org's are.
static FOLLOW: std::sync::RwLock<Option<Arc<crate::people::directory::Directory>>> =
    std::sync::RwLock::new(None);

/// Log by `dir` from now on: what it says of each org, and for an org it doesn't hold, nothing.
pub fn follow(dir: crate::people::directory::Directory) {
    *FOLLOW.write().unwrap() = Some(Arc::new(dir));
}

/// A directory that can't be read: what was followed stays, and before any, nobody's calls are kept.
pub fn follow_none() {
    let mut f = FOLLOW.write().unwrap();
    if f.is_none() {
        *f = Some(Arc::new(crate::people::directory::Directory::empty()));
    }
}

/// Whether `scope`'s calls are kept: its org turned the log on, or no server is following a directory.
fn keeps(scope: &Scope) -> bool {
    FOLLOW
        .read()
        .unwrap()
        .as_ref()
        .is_none_or(|dir| dir.trains(scope))
}

tokio::task_local! {
    /// What the model calls made inside it are for.
    static CTX: Ctx;
    /// The session whose person's words the work made inside it shows ([`said_in`]): none where there is none, or it
    /// couldn't be told what of it was forgotten, and the work isn't logged.
    static SAID: Option<Said>;
}

/// A session whose words a call shows, and what of its conversation was forgotten before they were said.
#[derive(Clone)]
struct Said {
    store: crate::Store,
    scope: Scope,
    asker: String,
    id: String,
    /// The conversation it ran in ([`crate::qa_log::conversation_of`]).
    of: Option<String>,
    had: std::collections::BTreeSet<String>,
}

impl Said {
    /// Whether more of the session's conversation is forgotten now, on any server.
    async fn forgot(&self) -> Result<bool> {
        let (store, scope) = (&self.store, &self.scope);
        let of = (self.asker.as_str(), self.id.as_str(), self.of.as_deref());
        let now = crate::sessions::forgotten_of(store, scope, of, true).await?;
        Ok(!now.is_subset(&self.had))
    }

    /// The marker of call `id` (`<role>.<call>`) under this session, and what it says.
    fn marker(&self, org: &str, role: &str, id: &str) -> (String, Vec<u8>) {
        let scope = self.scope.to_string();
        let body = json!({"scope": scope, "at": crate::now_micros()});
        (
            marker(org, &scope, "run", &self.id, role, id),
            body.to_string().into_bytes(),
        )
    }
}

/// Runs `f`, whose model calls show what session `l`'s person said (`l` in `scope`): each is logged with the session,
/// and goes with what is forgotten of it.
pub(crate) async fn said_in<F: Future>(
    store: &crate::Store,
    scope: &Scope,
    l: &crate::qa_log::Logged,
    f: F,
) -> F::Output {
    if !enabled() {
        return f.await;
    }
    // Nothing is read for an org that keeps no log, and nothing logged should it turn one on meanwhile.
    if org_of(scope).is_none() || !keeps(scope) {
        return SAID.scope(None, f).await;
    }
    // Nothing said on in a conversation forgotten whole is kept: what was forgotten "before" is all of it.
    match crate::sessions::forgot_whole_here(store, scope, l).await {
        Ok(false) => {}
        Ok(true) => return SAID.scope(None, f).await,
        Err(e) => {
            eprintln!(
                "training log: calls of a session not kept, its forgets can't be read: {e:#}"
            );
            return SAID.scope(None, f).await;
        }
    }
    let of = crate::qa_log::conversation_of(l);
    let ran = (l.asker.as_str(), l.answer_id.as_str(), of.as_deref());
    let had = crate::sessions::forgotten_of(store, scope, ran, false).await;
    let said = match had {
        Ok(had) => Some(Said {
            store: store.clone(),
            scope: scope.clone(),
            asker: l.asker.clone(),
            id: l.answer_id.to_string(),
            of,
            had,
        }),
        Err(e) => {
            eprintln!(
                "training log: calls of a session not kept, its forgets can't be read: {e:#}"
            );
            None
        }
    };
    SAID.scope(said, f).await
}

/// Runs `f`, a question a server was asked: outside any session ([`said_in`]) its model calls aren't logged, as nothing
/// leads a forget back to what they show.
pub(crate) async fn asked<F: Future>(f: F) -> F::Output {
    match SAID.try_with(|_| ()) {
        Ok(()) => f.await,
        Err(_) => SAID.scope(None, f).await,
    }
}

/// The session the calls made here show the words of ([`said_in`]), with `refs` naming it, and the org to log them
/// under: none where it can't be told what was forgotten of the session, it is of another scope, or a server was asked
/// outside any ([`asked`]).
fn said_here(scope: &Scope, mut refs: Value) -> (Option<Said>, Value, Option<String>) {
    let org = org_of(scope).filter(|_| keeps(scope));
    let Ok(said) = SAID.try_with(Option::clone) else {
        return (None, refs, org);
    };
    let Some(s) = said.filter(|s| s.scope == *scope) else {
        return (None, refs, None);
    };
    refs["session_id"] = json!(s.id);
    (Some(s), refs, org)
}

struct Inner {
    role: &'static str,
    scope: String,
    /// Its org's path segment; none for an org no prefix can be made for (its calls aren't kept).
    org: Option<String>,
    refs: Value,
    /// The ids of the calls made inside it, for the outcome to name.
    calls: Mutex<Vec<String>>,
    queued: Option<queue::Ticket>,
    /// The session whose words the calls show ([`said_in`]).
    said: Option<Said>,
    /// Episodes the work found out it reads beyond `refs` (what a prompt shows of other episodes).
    also: Mutex<Vec<String>>,
    /// The lines a routing call asks about, by key ([`Ctx::routing`]).
    lines: Option<Lines>,
    /// Whether a request this log kept a usable reply to is answered from it ([`Ctx::replays`]).
    replay: bool,
}

/// What a routing call asks of each line: `ask` and then the line's text, each question named `line<i>` for the
/// line whose key is `keys[i]`.
struct Lines {
    ask: String,
    keys: Vec<String>,
}

/// What one piece of work asks the model for: its role, its scope and what it reads. Calls made inside [`Ctx::run`]
/// are logged under it, and [`Ctx::verdict`] then says how the work came out.
#[derive(Clone)]
pub struct Ctx(Arc<Inner>);

/// The org a scope belongs to, as a path segment: its name as it is, which a path takes unchanged only for a plain
/// one (every org's is, [`crate::check_name`]); none for any other, so two orgs never share a prefix.
pub(crate) fn org_of(scope: &Scope) -> Option<String> {
    let org = match scope {
        Scope::NamedOrg(o) => o.as_str(),
        Scope::Team(id) => id.split_once('/').map_or(crate::DEFAULT_ORG, |(o, _)| o),
        Scope::Org | Scope::User(_) => crate::DEFAULT_ORG,
    };
    crate::check_name("org", org).ok().map(|_| org.to_string())
}

/// A scope as a path segment: a hash of its name, so no two scopes share one.
fn scope_dir(scope: &str) -> String {
    crate::auth::hex(&Sha256::digest(scope.as_bytes()))[..16].to_string()
}

impl Ctx {
    /// Work in `scope` for `role`, reading `refs` (a JSON object).
    pub fn new(role: &'static str, scope: &Scope, refs: Value) -> Ctx {
        let (said, refs, org) = said_here(scope, refs);
        Ctx(Arc::new(Inner {
            role,
            scope: scope.to_string(),
            org,
            refs,
            calls: Mutex::new(vec![]),
            queued: queue::ticket(role, scope),
            said,
            also: Mutex::new(vec![]),
            lines: None,
            replay: false,
        }))
    }

    /// The same work, its requests answered from this log where it kept a usable reply to the very same request in the
    /// same scope ([`replayed`]): for work a restart would otherwise pay for again (a learn's reflections, which are
    /// kept nowhere else that a reader could reach). A record is kept only while what it read is (its markers), so a
    /// reply read from a forgotten run is never replayed.
    pub fn replays(mut self) -> Ctx {
        if let Some(inner) = Arc::get_mut(&mut self.0) {
            inner.replay = true;
        }
        self
    }

    /// Routing work: a decisions model asked of lines (an index of kinds of task) whether `ask`, followed by each
    /// line's text, fits the question. Its records keep each line by its key, not its text ([`by_line_key`]).
    pub fn routing(
        role: &'static str,
        scope: &Scope,
        refs: Value,
        ask: &str,
        keys: Vec<String>,
    ) -> Ctx {
        let (said, refs, org) = said_here(scope, refs);
        Ctx(Arc::new(Inner {
            role,
            scope: scope.to_string(),
            org,
            refs,
            calls: Mutex::new(vec![]),
            queued: queue::ticket(role, scope),
            said,
            also: Mutex::new(vec![]),
            lines: Some(Lines {
                ask: ask.to_string(),
                keys,
            }),
            replay: false,
        }))
    }

    /// Work on one episode: its id, source, ACL (who may read what the work finds) and time.
    pub fn episode(role: &'static str, scope: &Scope, ep: &Episode) -> Ctx {
        Ctx::new(
            role,
            scope,
            json!({"episode_id": ep.episode_id, "source": ep.source, "acl": ep.acl,
                   "occurred_at": ep.occurred_at}),
        )
    }

    /// Runs `f`, its model calls logged under this context.
    pub async fn run<F: Future>(&self, f: F) -> F::Output {
        // Its calls' spans too ([`memstore_core::genai_trace`]): traced as its role's, in the conversation its refs
        // name, where they name one.
        // Work on an episode is in the conversation of the session the episode records, else the episode's own.
        let episode = self.0.refs["episode_id"]
            .as_str()
            .map(|id| conversation(self.0.refs["source"].as_str().unwrap_or_default(), id));
        let conversation = episode.or_else(|| {
            ["session_id", "answer_id", "job_id"]
                .iter()
                .find_map(|k| self.0.refs[*k].as_str())
                .map(str::to_string)
        });
        memstore_core::genai_trace::within(
            self.0.role,
            conversation.as_deref(),
            CTX.scope(self.clone(), f),
        )
        .await
    }

    /// How the work came out, as the caller's own checks saw it (a JSON object), attached to every call made in it.
    pub async fn verdict(&self, verdict: Value) {
        let (Some(sink), Some(org)) = (SINK.as_ref(), self.0.org.as_deref()) else {
            return;
        };
        let ms = chrono::Utc::now().timestamp_millis();
        if let Some(queue) = &self.0.queued {
            queue.verdict(ms, &verdict);
        }
        let ids = self.0.calls.lock().unwrap().clone();
        for id in ids {
            let at = key(org, self.0.role, &id, &format!("verdict.{ms}.json"));
            sink.put(&at, outcome(&id, self.0.role, &verdict)).await;
        }
    }
}

fn outcome(id: &str, role: &str, verdict: &Value) -> Vec<u8> {
    json!({"v": 1, "id": id, "ts": chrono::Utc::now().to_rfc3339(), "role": role, "verdict": verdict})
        .to_string().into_bytes()
}

/// Says the work in progress also reads these episodes (a prompt that shows facts other episodes gave): they are
/// marked like the one it was made for, so forgetting any of them takes the call. A call outside any [`Ctx`] ignores it.
/// The conversation work on an episode is traced in ([`memstore_core::genai_trace`]): the session's id where the
/// episode is a session's record or its conversation so far (`<signed>memstore:session:<id>`), else the episode's
/// own id, the record read.
pub fn conversation(source: &str, episode_id: &str) -> String {
    crate::session_record_source(source)
        .and_then(|(_, own)| own.strip_prefix(crate::SESSION_SOURCE))
        .map(|id| id.strip_suffix(":conversation").unwrap_or(id))
        .filter(|id| !id.is_empty())
        .unwrap_or(episode_id)
        .to_string()
}

pub fn also_read(episodes: impl IntoIterator<Item = String>) {
    let _ = CTX.try_with(|c| c.0.also.lock().unwrap().extend(episodes));
}

/// Where a call's file is kept.
fn key(org: &str, role: &str, id: &str, file: &str) -> String {
    format!("{RECIPE}/{org}/{role}/{}/{id}/{file}", &id[..2])
}

/// Where the marker of `id` (`<role>.<call>`) is: a call read `kind` `id` in `scope`.
fn marker(org: &str, scope: &str, kind: &str, id: &str, role: &str, call: &str) -> String {
    format!(
        "{RECIPE}/{org}/{BY}/{}/{kind}/{id}/{role}.{call}",
        scope_dir(scope)
    )
}

/// An id a marker's path may hold as it is: what an episode's or a run's id is made of.
fn plain(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// A model call as the extractor made it.
pub(crate) struct Call<'a> {
    pub backend: &'a str,
    pub model: &'a str,
    /// The request body as it went to the API (the cache's key hashes the same text).
    pub body: &'a Value,
    pub prompt: &'a str,
    pub max_tokens: u32,
    pub reply: &'a str,
    pub finish: Option<&'a str>,
    pub usable: bool,
    pub cached: bool,
    pub batch: bool,
    pub tokens: (u64, u64),
    pub latency_ms: u64,
}

/// The id of a request in a scope: the model-call cache's key with the scope, so the same words read in another
/// scope are another record, whose markers and purges are that scope's own.
fn id_of(scope: &str, backend: &str, model: &str, body: &str) -> String {
    let mut h = Sha256::new();
    for part in [scope, backend, model, body] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    crate::auth::hex(&h.finalize())
}

/// A routing request (`body`, as a decisions model takes it) with each question about a line named by that line's
/// key: `{"line": <key>}` in place of its instructions, which were `ask` followed by the line's text, and `ask` kept
/// once. The question it routed (the state) and everything else stay as sent. None where a question isn't of that
/// form: the request is then kept whole.
fn by_line_key(body: &Value, ask: &str, keys: &[String]) -> Option<Value> {
    let named = |name: &str, q: &Value| -> Option<Value> {
        let key = keys.get(name.strip_prefix("line")?.parse::<usize>().ok()?)?;
        q["instructions"].as_str()?.strip_prefix(ask)?;
        let mut q = q.clone();
        let o = q.as_object_mut()?;
        o.remove("instructions");
        o.insert("line".into(), json!(key));
        Some(q)
    };
    let mut b = body.clone();
    match &mut b["questions"] {
        Value::Object(qs) => {
            for (name, q) in qs.iter_mut() {
                let by_key = named(name, q)?;
                *q = by_key;
            }
        }
        Value::Array(qs) => {
            for q in qs.iter_mut() {
                let by_key = named(q["name"].as_str()?, q)?;
                *q = by_key;
            }
        }
        _ => return None,
    }
    b.as_object_mut()?.insert("ask".into(), json!(ask));
    Some(b)
}

/// The reply this log kept to the request `body` (as sent to `backend`'s `model`) asked inside the [`Ctx`] under way,
/// where that work replays ([`Ctx::replays`]): a whole reply its caller could use. None anywhere else, where the log
/// keeps none, or when it can't be read in time.
pub(crate) async fn replayed(backend: &str, model: &str, body: &str) -> Option<String> {
    let sink = SINK.as_ref()?;
    let ctx = CTX.try_with(Ctx::clone).ok().filter(|c| c.0.replay)?;
    let org = ctx.0.org.as_deref()?;
    let id = id_of(&ctx.0.scope, backend, model, body);
    let at = key(org, ctx.0.role, &id, "record.json");
    let read = sink.files.op.read(&at);
    let b = tokio::time::timeout(std::time::Duration::from_secs(WRITE_SECS), read)
        .await
        .ok()?;
    crate::loads::read_as("training log replies", b.as_ref().map_or(0, |b| b.len()));
    let v: Value = serde_json::from_slice(&b.ok()?.to_vec()).ok()?;
    let whole = matches!(
        v["finish"].as_str(),
        Some("stop" | "end_turn" | "stop_sequence")
    );
    (v["usable"] == true && whole && v["scope"].as_str() == Some(ctx.0.scope.as_str()))
        .then(|| v["reply"].as_str().map(String::from))
        .flatten()
}

/// Waits at `point` while a test holds it: while that file is in the directory `AMPUP_MEMORY_TEST` gives as
/// `train_log_hold`. `<point>.at` there says that something waits. Where the file says `stop`, what waits ends there, as
/// a server's stop ends it. Debug builds only.
#[cfg(debug_assertions)]
pub(crate) async fn held(point: &str) {
    let Some(dir) = crate::settings::test("train_log_hold") else {
        return;
    };
    let at = std::path::Path::new(&dir).join(point);
    while at.exists() {
        std::fs::write(at.with_extension("at"), "").expect("the directory a test holds the log by");
        let stop = std::fs::read(&at).is_ok_and(|b| b == b"stop");
        assert!(!stop, "stopped at {point}, as the test asks");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// Logs one call made inside a [`Ctx`]; one made outside any isn't logged.
pub(crate) async fn record(call: Call<'_>) {
    let Some(sink) = SINK.as_ref() else {
        return;
    };
    // A call that names no scope has no tenant's prefix to go under, so it isn't kept.
    let Ok(ctx) = CTX.try_with(Ctx::clone) else {
        return;
    };
    let Some(org) = ctx.0.org.as_deref() else {
        return;
    };
    let body = call.body.to_string();
    let id = id_of(&ctx.0.scope, call.backend, call.model, &body);
    let (role, scope) = (ctx.0.role, ctx.0.scope.as_str());
    let also = ctx.0.also.lock().unwrap().clone();
    let mut refs = ctx.0.refs.clone();
    if !also.is_empty() {
        refs["also_read"] = json!(also);
    }
    // The body without its prompt (its messages, and a system part sent apart for the prompt cache, which
    // `prompt` holds whole): what else was asked of the API (thinking, temperature).
    // A request that is its own prompt (a decisions model's: its state and questions) has nothing else to keep.
    let whole = call.prompt == body;
    let mut params = if whole {
        Value::Null
    } else {
        call.body.clone()
    };
    if let Some(o) = params.as_object_mut() {
        o.remove("messages");
        o.remove("model");
        o.remove("system");
    }
    // A routing call's lines by key: each is a line of an index thousands of calls show alike.
    let lines = ctx
        .0
        .lines
        .as_ref()
        .filter(|_| whole)
        .and_then(|l| by_line_key(call.body, &l.ask, &l.keys));
    let (prompt, kept) = match &lines {
        Some(b) => (b.to_string(), "line keys"),
        None => (call.prompt.to_string(), "whole"),
    };
    let record = json!({
        "v": 1, "id": id, "ts": chrono::Utc::now().to_rfc3339(), "memstore": env!("CARGO_PKG_VERSION"),
        "role": role, "scope": scope, "refs": refs,
        "backend": call.backend, "model": call.model, "batch": call.batch,
        "max_tokens": call.max_tokens, "params": params,
        "prompt": prompt, "prompt_kept": kept, "reply": call.reply,
        "finish": call.finish, "usable": call.usable, "cached": call.cached,
        "tokens_in": call.tokens.0, "tokens_out": call.tokens.1, "latency_ms": call.latency_ms,
    });
    // The markers first: a record whose markers failed to be written could never be found to be forgotten.
    let mut reads: Vec<(&str, String, Value)> = vec![];
    if let Some(e) = refs["episode_id"].as_str() {
        reads.push((
            "episode",
            e.to_string(),
            json!({"scope": scope, "acl": refs["acl"]}),
        ));
    }
    // A run is named by its answer id: a note and a sort read several, a judge one.
    let runs = refs["run_ids"].as_array().into_iter().flatten();
    for r in runs.chain(std::iter::once(&refs["answer_id"])) {
        if let Some(r) = r.as_str() {
            reads.push(("run", r.to_string(), json!({"scope": scope})));
        }
    }
    // What else the prompt showed, readable by everyone who may read the episode it was made for (a fact is shown
    // to a reader only if they may read every episode it cites), so under that episode's ACL.
    for e in &also {
        reads.push((
            "episode",
            e.clone(),
            json!({"scope": scope, "acl": refs["acl"]}),
        ));
    }
    // Each names the session whose words the call shows: a call whose marker under that session is gone goes, and a
    // server that stopped before it removed one leaves it to the sweep ([`SessionMarks`]).
    let session = ctx.0.said.as_ref().map(|s| s.id.clone());
    for (_, _, body) in &mut reads {
        body["session"] = json!(session);
    }
    // A call that read nothing the memory can forget (a router's question, a link of situations) is kept for a
    // while only: it is marked with the day it was made, and the sweep removes it once that day is old enough.
    if reads.is_empty() {
        let day = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let body = json!({"scope": scope, "session": session});
        // Only the untracked case can be queued. Calls tied to a forgettable
        // episode or run must be discoverable by purge_ref immediately, but
        // for a session's, whose forgets the queue looks up as it writes.
        if let Some(queue) = &ctx.0.queued {
            let at = marker(org, scope, "untracked", &day, role, &id);
            queue.submit(
                org,
                role,
                id,
                (at, body.to_string().into_bytes()),
                record.to_string().into_bytes(),
                ctx.0.said.clone(),
            );
            return;
        }
        reads.push(("untracked", day, body));
    }
    ctx.0.calls.lock().unwrap().push(id.clone());
    // The record only once every marker is there: a record that couldn't be found to be forgotten isn't kept.
    #[cfg(debug_assertions)]
    held("call").await;
    let mut marked = vec![];
    if let Some(said) = &ctx.0.said {
        match said_marked(sink, said, org, role, &id).await {
            Ok(Some(at)) => marked.push(at),
            _ => return,
        }
    }
    for (kind, rid, body) in reads {
        let at = marker(org, scope, kind, &rid, role, &id);
        if !plain(&rid) || !sink.put(&at, body.to_string().into_bytes()).await {
            return;
        }
        marked.push(at);
    }
    #[cfg(debug_assertions)]
    held("record").await;
    sink.put(
        &key(org, role, &id, "record.json"),
        record.to_string().into_bytes(),
    )
    .await;
    // A purge that came between a marker and the record found the marker alone: it took that, and the record goes too
    // ([`purge_call`] looks for the record again once the marker is gone, for one put after it first looked). So does
    // one whose marker can't be looked up.
    still_marked(sink, &marked, org, role, &id).await;
}

/// Marks call `id` with the session whose words it shows, before it is written: the marker's path, or none (and no
/// marker) where more of the session was forgotten since they were said. A forget that lands after this look finds the
/// marker.
async fn said_marked(
    sink: &Sink,
    said: &Said,
    org: &str,
    role: &str,
    id: &str,
) -> Result<Option<String>> {
    let (at, body) = said.marker(org, role, id);
    if !plain(&said.id) || !sink.put(&at, body).await {
        anyhow::bail!("not marked");
    }
    let forgot = said.forgot().await;
    if matches!(forgot, Ok(false)) {
        return Ok(Some(at));
    }
    if let Err(e) = sink.files.remove(&at).await {
        eprintln!("training log: the marker of a call that isn't kept was not removed: {e:#}");
    }
    forgot.map(|_| None)
}

/// Whether the markers of call `id`, written since, are all there still: the call is removed where one isn't.
async fn still_marked(sink: &Sink, marked: &[String], org: &str, role: &str, id: &str) -> bool {
    for at in marked {
        if !matches!(sink.files.op.exists(at).await, Ok(true)) {
            let dir = key(org, role, id, "");
            if let Err(e) = sink.files.remove_dir(&dir).await {
                eprintln!(
                    "training log: a call whose marker is gone, or can't be looked up, was not removed: {e:#}"
                );
            }
            return false;
        }
    }
    true
}

/// What a marker says: a call (`role`, `call`) of `org` read `kind` `id` in `scope`.
#[derive(Clone, Debug)]
pub struct Marker {
    pub org: String,
    pub scope: Scope,
    pub kind: String,
    pub id: String,
    pub role: String,
    pub call: String,
    /// The ACL an episode had when the call read it.
    pub acl: Vec<String>,
    /// The session whose words the call shows, where another marker says what else it read ([`SessionMarks`]).
    pub session: Option<String>,
    /// When it was made (micros), where it names a session whose own row may not be written yet ([`said_in`]).
    pub at: Option<i64>,
}

fn sink() -> Result<&'static Sink> {
    SINK.as_ref()
        .context("no training log: AMPUP_MEMORY_TRAIN_LOG isn't set")
}

/// Every object under `prefix`, recursively.
async fn list(sink: &Sink, prefix: &str) -> Result<Vec<String>> {
    let mut out = vec![];
    let mut it = sink
        .files
        .op
        .lister_with(prefix)
        .recursive(true)
        .await
        .with_context(|| format!("list {prefix}"))?;
    while let Some(e) = it.try_next().await? {
        if e.metadata().is_file() {
            out.push(e.path().to_string());
        }
    }
    Ok(out)
}

/// The markers of `org` (every org with `None`), for the sweep, read one at a time as they are listed
/// ([`Markers::next`]). Only the orgs' marker directories are listed, not the calls' records and outcomes beside them,
/// and nothing listed is kept: a log of millions of objects once held every path and then every marker for the whole
/// sweep, which on a large log outlasted the hour between sweeps. With `None`, an org whose every scope is another
/// cell's isn't listed: that cell's servers sweep it.
pub async fn markers(org: Option<&str>) -> Result<Markers> {
    let sink = sink()?;
    let orgs = match org {
        Some(o) => {
            crate::check_name("org", o)?;
            vec![o.to_string()]
        }
        None => {
            // `v1/<org>/`, one level down.
            let top = format!("{RECIPE}/");
            let mut orgs = vec![];
            let mut it = sink
                .files
                .op
                .lister_with(&top)
                .await
                .with_context(|| format!("list {top}"))?;
            while let Some(e) = it.try_next().await? {
                let p: Vec<&str> = e.path().split('/').collect();
                if e.metadata().is_dir()
                    && p.len() == 3
                    && !p[1].is_empty()
                    && crate::server::cell::mine_in(p[1])
                {
                    orgs.push(p[1].to_string());
                }
            }
            orgs
        }
    };
    Ok(Markers {
        sink,
        orgs: orgs.into_iter(),
        listing: None,
        bodies: Default::default(),
    })
}

/// The markers still to read: what [`markers`] lists, an org at a time.
pub struct Markers {
    sink: &'static Sink,
    /// The orgs not yet listed.
    orgs: std::vec::IntoIter<String>,
    /// The listing of the org under way.
    listing: Option<opendal::Lister>,
    /// What markers read before said, by the MD5 the store lists each object with (one that lists none, as a local
    /// directory, has each read). Most say one of a few things, a scope and an ACL, and an object store bills every
    /// read. One with a time of its own (`at`) is like no other, and isn't kept.
    bodies: std::collections::HashMap<String, Value>,
}

impl Markers {
    /// The next marker, or `None` when every org's are read. A marker whose body can't be read or names no scope is
    /// passed over.
    pub async fn next(&mut self) -> Result<Option<Marker>> {
        loop {
            let Some(it) = self.listing.as_mut() else {
                let Some(org) = self.orgs.next() else {
                    return Ok(None);
                };
                let prefix = format!("{RECIPE}/{org}/{BY}/");
                let it = self
                    .sink
                    .files
                    .op
                    .lister_with(&prefix)
                    .recursive(true)
                    .await
                    .with_context(|| format!("list {prefix}"))?;
                self.listing = Some(it);
                continue;
            };
            let Some(e) = it.try_next().await? else {
                self.listing = None;
                continue;
            };
            if !e.metadata().is_file() {
                continue;
            }
            let path = e.path();
            // v1/<org>/_by/<scope>/<kind>/<ref>/<role>.<call>
            let p: Vec<&str> = path.split('/').collect();
            if p.len() != 7 || p[2] != BY {
                continue;
            }
            let Some((role, call)) = p[6].split_once('.') else {
                continue;
            };
            let md5 = e.metadata().content_md5().filter(|m| !m.is_empty());
            let body: Value = match md5.and_then(|m| self.bodies.get(m)) {
                Some(said) => said.clone(),
                None => {
                    let read = self.sink.files.op.read(path).await;
                    crate::loads::read_as(
                        "training log markers",
                        read.as_ref().map_or(0, |b| b.len()),
                    );
                    let body: Value = match read {
                        Ok(b) => serde_json::from_slice(&b.to_vec()).unwrap_or_default(),
                        Err(_) => continue,
                    };
                    if let Some(m) = md5.filter(|_| body["at"].is_null()) {
                        self.bodies.insert(m.to_string(), body.clone());
                    }
                    body
                }
            };
            let Some(scope) = body["scope"].as_str().and_then(|s| Scope::parse(s).ok()) else {
                continue;
            };
            return Ok(Some(Marker {
                org: p[1].to_string(),
                scope,
                kind: p[4].to_string(),
                id: p[5].to_string(),
                role: role.to_string(),
                call: call.to_string(),
                acl: body["acl"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a.as_str().map(String::from))
                    .collect(),
                session: body["session"].as_str().map(String::from),
                at: body["at"].as_i64(),
            }));
        }
    }
}

impl Marker {
    /// Where the call's record is.
    fn record(&self) -> String {
        format!(
            "{RECIPE}/{}/{}/{}/{}/record.json",
            self.org,
            self.role,
            &self.call[..2.min(self.call.len())],
            self.call
        )
    }

    fn path(&self) -> String {
        marker(
            &self.org,
            &self.scope.to_string(),
            &self.kind,
            &self.id,
            &self.role,
            &self.call,
        )
    }
}

/// Removes a call: its directory (record and outcomes) and the marker `m`. The call's other markers, under what else it
/// read, are left for the sweep, which removes a marker whose call is gone.
pub async fn purge_call(m: &Marker) -> Result<()> {
    let sink = sink()?;
    let dir = format!(
        "{RECIPE}/{}/{}/{}/{}/",
        m.org,
        m.role,
        &m.call[..2.min(m.call.len())],
        m.call
    );
    sink.files.remove_dir(&dir).await?;
    #[cfg(debug_assertions)]
    held("purge").await;
    sink.files.remove(&m.path()).await?;
    // Again, for a record put since: one put after this finds its marker gone ([`record`]).
    sink.files.remove_dir(&dir).await?;
    Ok(())
}

/// Whether the call a marker names still has its record.
pub async fn call_exists(m: &Marker) -> Result<bool> {
    Ok(sink()?.files.op.exists(&m.record()).await?)
}

/// Who could read what a call showed when it was made, by its record's `refs`: the ACL, or the audience a dream's call
/// was for (its calls once kept no ACL). None where the record says neither, which is not an ACL of nobody.
pub fn readers(refs: &Value) -> Option<Vec<String>> {
    if let Some(acl) = refs["acl"].as_array() {
        let entries = acl.iter().filter_map(|a| a.as_str().map(String::from));
        return Some(entries.collect());
    }
    refs["audience"].as_str().map(|a| vec![a.to_string()])
}

/// [`readers`] of the call the marker `m` names, read from its record: for a marker that says nobody.
pub async fn call_readers(m: &Marker) -> Result<Vec<String>> {
    let body = sink()?.files.op.read(&m.record()).await?.to_vec();
    let record: Value = serde_json::from_slice(&body)?;
    readers(&record["refs"])
        .ok_or_else(|| anyhow::anyhow!("its record doesn't say who could read it"))
}

/// A path, by its hash: what a pass over many calls keeps of a listing.
fn hash(path: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    path.hash(&mut h);
    h.finish()
}

/// The calls that have their record, each role's listed once, for a pass over many markers: a call has as many markers
/// as things it read, and asking the store about each is a request a marker.
#[derive(Default)]
pub struct Records(std::collections::HashMap<(String, String), Listed>);

/// A role's calls as they were listed, by the hash of their ids.
#[derive(Default)]
struct Listed {
    recorded: std::collections::HashSet<u64>,
    /// Those with other files and no record: an outcome written after its call was removed.
    left: std::collections::HashSet<u64>,
}

impl Records {
    /// [`call_exists`], by the listing. One removed since it was listed is said to be there: its marker goes at the next
    /// pass.
    pub async fn holds(&mut self, m: &Marker) -> Result<bool> {
        let role = (m.org.clone(), m.role.clone());
        if !self.0.contains_key(&role) {
            let prefix = format!("{RECIPE}/{}/{}/", m.org, m.role);
            let mut calls = Listed::default();
            let mut it = sink()?
                .files
                .op
                .lister_with(&prefix)
                .recursive(true)
                .await
                .with_context(|| format!("list {prefix}"))?;
            while let Some(e) = it.try_next().await? {
                // v1/<org>/<role>/<first byte>/<call>/<file>
                let p: Vec<&str> = e.path().split('/').collect();
                if p.len() != 6 || !e.metadata().is_file() {
                    continue;
                }
                match p[5] {
                    "record.json" => calls.recorded.insert(hash(p[4])),
                    _ => calls.left.insert(hash(p[4])),
                };
            }
            calls.left.retain(|c| !calls.recorded.contains(c));
            self.0.insert(role.clone(), calls);
        }
        // One not listed may have been recorded since.
        Ok(self.0[&role].recorded.contains(&hash(&m.call)) || call_exists(m).await?)
    }

    /// Removes the marker `m` of a call [`Records::holds`] found no record of. [`purge_call`] lists the call's directory
    /// twice, and a removed call leaves a marker under each thing it read: only a directory listed with files in it, or
    /// recorded in since, is gone over.
    pub async fn purge_marker(&self, m: &Marker) -> Result<()> {
        let role = (m.org.clone(), m.role.clone());
        let left = (self.0.get(&role)).is_none_or(|l| l.left.contains(&hash(&m.call)));
        if !left {
            sink()?.files.remove(&m.path()).await?;
            #[cfg(debug_assertions)]
            held("purge").await;
            // One put after this finds its marker gone ([`record`]).
            if !call_exists(m).await? {
                return Ok(());
            }
        }
        purge_call(m).await
    }
}

/// The calls marked under each session whose words they show ([`said_in`]), listed once a session, for a pass over many
/// calls (a sweep, an export).
#[derive(Default)]
pub struct SessionMarks(std::collections::HashMap<(Scope, String), std::collections::HashSet<u64>>);

impl SessionMarks {
    /// Whether call `call` of `role` is still marked under session `id` of `scope`. That marker is written before the
    /// call's others and its record, and goes first: with it gone, some of the session was forgotten, and the call is
    /// no one's to read.
    pub async fn holds(&mut self, scope: &Scope, id: &str, role: &str, call: &str) -> Result<bool> {
        let Some(org) = org_of(scope) else {
            return Ok(false);
        };
        let sink = sink()?;
        let at = marker(&org, &scope.to_string(), "run", id, role, call);
        let key = (scope.clone(), id.to_string());
        if !self.0.contains_key(&key) {
            let under = &at[..=at.rfind('/').expect("a marker is in a directory")];
            let listed = list(sink, under).await?;
            let marked = listed.iter().map(|p| hash(p)).collect();
            self.0.insert(key.clone(), marked);
        }
        // One not listed may have been marked since.
        Ok(self.0[&key].contains(&hash(&at)) || sink.files.op.exists(&at).await?)
    }
}

/// Removes every call that read `kind` `id` (an `episode` or a `run`) in `scope`, as soon as the memory forgets
/// it. Returns how many calls went. Without a log, nothing.
pub async fn purge_ref(scope: &Scope, kind: &str, id: &str) -> Result<usize> {
    if !enabled() || !plain(id) {
        return Ok(0);
    }
    let Some(org) = org_of(scope) else {
        return Ok(0);
    };
    let sink = sink()?;
    sink.files.clear().await;
    let prefix = format!(
        "{RECIPE}/{org}/{BY}/{}/{kind}/{id}/",
        scope_dir(&scope.to_string())
    );
    let mut n = 0;
    for path in list(sink, &prefix).await? {
        let Some((role, call)) = path.rsplit('/').next().and_then(|f| f.split_once('.')) else {
            continue;
        };
        let m = Marker {
            org: org.clone(),
            scope: scope.clone(),
            kind: kind.into(),
            id: id.into(),
            role: role.into(),
            call: call.into(),
            acl: vec![],
            session: None,
            at: None,
        };
        purge_call(&m).await?;
        n += 1;
    }
    Ok(n)
}

/// Removes every call that read anything in `scope` (a team purged with its memory): its markers are one prefix,
/// so this lists the scope's calls, never the org's. Returns how many calls went. Without a log, nothing.
pub async fn purge_scope(scope: &Scope) -> Result<usize> {
    if !enabled() {
        return Ok(0);
    }
    let Some(org) = org_of(scope) else {
        return Ok(0);
    };
    let sink = sink()?;
    queue::retire(|s| s == scope).await;
    sink.files.clear().await;
    let prefix = format!("{RECIPE}/{org}/{BY}/{}/", scope_dir(&scope.to_string()));
    let mut n = 0;
    for path in list(sink, &prefix).await? {
        // <kind>/<ref>/<role>.<call> under the scope's prefix
        let p: Vec<&str> = path[prefix.len().min(path.len())..].split('/').collect();
        let [kind, id, file] = p[..] else {
            continue;
        };
        let Some((role, call)) = file.split_once('.') else {
            continue;
        };
        let m = Marker {
            org: org.clone(),
            scope: scope.clone(),
            kind: kind.into(),
            id: id.into(),
            role: role.into(),
            call: call.into(),
            acl: vec![],
            session: None,
            at: None,
        };
        purge_call(&m).await?;
        n += 1;
    }
    Ok(n)
}

/// Removes everything an org's calls logged: one prefix. Without a log, nothing.
pub async fn purge_org(org: &str) -> Result<()> {
    if !enabled() {
        return Ok(());
    }
    crate::check_name("org", org)?;
    queue::retire(|s| s.org_name() == Some(org)).await;
    let files = &sink()?.files;
    files.clear().await;
    files.remove_dir(&format!("{RECIPE}/{org}/")).await?;
    Ok(())
}

/// A call's files as listed: its record, and its outcomes by file name.
type Files = (Option<Value>, Vec<(String, Value)>);

/// A logged call: its record, and its outcomes in the order they were written.
pub struct Logged {
    pub record: Value,
    pub verdicts: Vec<Value>,
}

/// Every call logged for `scope`, with its outcomes.
pub async fn calls(scope: &Scope) -> Result<Vec<Logged>> {
    let Some(org) = org_of(scope) else {
        return Ok(vec![]);
    };
    let sink = sink()?;
    let want = scope.to_string();
    let mut by_dir: std::collections::BTreeMap<String, Files> = Default::default();
    for path in list(sink, &format!("{RECIPE}/{org}/")).await? {
        let p: Vec<&str> = path.split('/').collect();
        // v1/<org>/<role>/<xx>/<id>/<file>
        if p.len() != 6 || p[2] == BY {
            continue;
        }
        let read = sink.files.op.read(&path).await;
        crate::loads::read_as("training log calls", read.as_ref().map_or(0, |b| b.len()));
        let Ok(b) = read else {
            continue;
        };
        let Ok(v) = serde_json::from_slice::<Value>(&b.to_vec()) else {
            continue;
        };
        let e = by_dir.entry(p[..5].join("/")).or_default();
        if p[5] == "record.json" {
            e.0 = Some(v);
        } else if p[5].starts_with("verdict.") {
            e.1.push((p[5].to_string(), v));
        }
    }
    Ok(by_dir
        .into_values()
        .filter_map(|(r, mut v)| {
            let record = r.filter(|r| r["scope"].as_str() == Some(want.as_str()))?;
            v.sort_by(|a, b| a.0.cmp(&b.0));
            Some(Logged {
                record,
                verdicts: v.into_iter().map(|(_, v)| v["verdict"].clone()).collect(),
            })
        })
        .collect())
}
