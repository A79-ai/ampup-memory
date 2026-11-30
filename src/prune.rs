//! Pruning: the dream step that finds what memory holds twice and is no one's content in its own right, so search,
//! `get_episode` and the index carry each thing once.
//!
//! What counts, kept narrow on purpose (a class is added only once its data shows it is noise):
//!
//! - `superseded_version`: an older version of a coding agent's session note. A harness's hook remembers its
//!   session's note (`<harness>:<repo>:<session>`, [`hook_note`]) again whole each time the session grows: what was
//!   asked, what the agent said and the files it wrote, from the start. Each send is an episode of its own, so a long
//!   session leaves every earlier note beside the last one (one session on a production-like deployment left 81, the
//!   last 1,259 passages long), and search serves the same turns once per version. An older version is pruned only
//!   when a newer current version of the same source, read by exactly the same people, holds every paragraph of it
//!   ([`held_in`]: the newer note's header lists more files changed, so its first paragraph may extend the older's),
//!   and nothing cites it ([`cited`]: a fact, a closure, a summary, a logged answer, feedback, a learned script, or a
//!   record whose document key names it). The newest version, and any version a newer one doesn't hold whole (a
//!   shortened long session keeps its start and end only), stay.
//!
//! Never pruned: facts, notes people wrote or asked to be remembered, documents' versions (the engine keeps those
//! itself), the engine's own records, anything cited, and content whose only copy a reader could read would go.
//!
//! This module plans: [`plan`] says what a pass would prune, by class, with sizes and ids and no text of the memory.
//! The server's sweep ([`sweep`]) runs a plan once a day per scope and logs it (`AMPUP_MEMORY_PRUNE`: `dry-run`,
//! the default, or `off`); `memstore dream <scope> --prune --dry-run` prints one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    AGGREGATES, CLOSURES, EPISODES, Episode, FACTS, FEEDBACK, FORGOTTEN, MAIN, QA_LOG,
    REMEMBER_SOURCE, Scope, Store,
};

/// The class of an older version of a session note that a newer one holds whole.
pub const SUPERSEDED: &str = "superseded_version";
/// Paragraphs of an older version a newer one may hold other than as a paragraph of its own (a turn the newer
/// note's paragraphs split differently), each found by a search of the newer body; past this, it isn't held.
const LOOSE_PARAGRAPHS: usize = 8;
/// Versions of one note a group keeps in memory to compare older ones with: the newest, and those it doesn't hold.
const KEEPERS: usize = 4;
/// Notes read at once.
const READS: usize = 8;
/// Ids a plan's log line names, as samples.
const SAMPLES: usize = 10;
/// How often the server's sweep plans a scope.
const PLAN_EVERY: Duration = Duration::from_secs(24 * 3600);

/// What the server's sweep does: `AMPUP_MEMORY_PRUNE`, `dry-run` (the default: plan and log) or `off`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    DryRun,
}

impl Mode {
    pub fn from_env() -> Result<Self> {
        match std::env::var("AMPUP_MEMORY_PRUNE")
            .as_deref()
            .map(str::trim)
        {
            Err(_) | Ok("") | Ok("dry-run") => Ok(Mode::DryRun),
            Ok("off") => Ok(Mode::Off),
            Ok(other) => anyhow::bail!("AMPUP_MEMORY_PRUNE is dry-run or off, not {other:?}"),
        }
    }
}

/// One thing a pass would prune.
#[derive(Clone, Debug, Serialize)]
pub struct Candidate {
    pub class: &'static str,
    pub episode: String,
    /// The current episode that holds what this one does, for every reader of it.
    pub held_by: String,
    pub bytes: usize,
    /// The passages the index holds of it.
    pub passages: usize,
}

/// What a pass would prune, and why it leaves the rest.
#[derive(Debug, Default, Serialize)]
pub struct Plan {
    pub scope: String,
    /// Current versions of hook session notes looked at, and the notes (sources) among them with more than one.
    pub notes: usize,
    pub versioned: usize,
    pub candidates: Vec<Candidate>,
    /// Older versions kept, by why: `cited_<what cites it>`, `readers_differ` (no newer version is read by exactly its readers),
    /// `not_held` (no newer version holds all of it), `unreadable` (a body that couldn't be read).
    pub kept: BTreeMap<String, usize>,
    pub elapsed_ms: u128,
}

impl Plan {
    /// The plan as counts, sizes and sample ids: what a log line may say (no text, no source).
    pub fn summary(&self) -> Value {
        let mut classes: BTreeMap<&str, (usize, usize, usize)> = BTreeMap::new();
        for c in &self.candidates {
            let e = classes.entry(c.class).or_default();
            e.0 += 1;
            e.1 += c.bytes;
            e.2 += c.passages;
        }
        let classes: serde_json::Map<String, Value> = classes
            .into_iter()
            .map(|(k, (n, b, p))| {
                (
                    k.to_string(),
                    json!({"episodes": n, "bytes": b, "passages": p}),
                )
            })
            .collect();
        let samples: Vec<String> = self
            .candidates
            .iter()
            .take(SAMPLES)
            .map(|c| format!("{}<{}", short(&c.episode), short(&c.held_by)))
            .collect();
        json!({"scope": self.scope, "notes": self.notes, "versioned": self.versioned, "prune": classes,
               "kept": self.kept, "samples": samples, "elapsed_ms": self.elapsed_ms})
    }
}

fn short(id: &str) -> &str {
    &id[..id.len().min(16)]
}

/// Whether `source` is a harness hook's session note, `mcp:remember_memory:<author>:<harness>:<repo>:<session>`
/// (`memstore_client::hook`'s `remember_session`): the source names the note's harness, its repository and its
/// session. Returns the source (one note's versions share it).
pub fn hook_note(source: &str) -> bool {
    let Some(rest) = source
        .strip_prefix(REMEMBER_SOURCE)
        .and_then(|r| r.strip_prefix(':'))
    else {
        return false;
    };
    // The author: a service key's `key:<org>/<name>`, else an email.
    let rest = match rest.strip_prefix("key:") {
        Some(k) => k.split_once(':').map(|(_, r)| r),
        None => rest.split_once(':').map(|(_, r)| r),
    };
    let Some((harness, rest)) = rest.and_then(|r| r.split_once(':')) else {
        return false;
    };
    let Some((repo, session)) = rest.rsplit_once(':') else {
        return false;
    };
    crate::transcripts::HARNESSES.contains(&harness)
        && !repo.is_empty()
        && session.len() >= 8
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// A body's paragraphs, as a hook's note separates its turns.
fn paragraphs(body: &str) -> impl Iterator<Item = &str> {
    body.split("\n\n").map(str::trim).filter(|p| !p.is_empty())
}

/// Whether `newer` holds every paragraph of `older`: as one of its own, or, for at most [`LOOSE_PARAGRAPHS`], as
/// text inside it. The first paragraph (the note's header, with the files changed so far) is held when the newer
/// one's first paragraph starts with it.
pub fn held_in(older: &str, newer: &str) -> bool {
    let own: HashSet<&str> = paragraphs(newer).collect();
    let first = paragraphs(newer).next().unwrap_or_default();
    let mut loose = 0;
    for (i, p) in paragraphs(older).enumerate() {
        if own.contains(p) || (i == 0 && first.starts_with(p)) {
            continue;
        }
        loose += 1;
        if loose > LOOSE_PARAGRAPHS || !newer.contains(p) {
            return false;
        }
    }
    true
}

/// Of `ids`, those something in `scope` cites, on any branch, committed or not: a fact (`source_episodes`), a
/// closure, a summary, a logged answer, feedback, a learned script, or an episode whose document key names it (a
/// record kept about it, as a restatement's is).
/// Each cited id with the first table that cites it (`document` for a record's key).
pub async fn cited(
    store: &Store,
    scope: &Scope,
    ids: &HashSet<String>,
) -> Result<HashMap<String, String>> {
    let ns = scope.namespace();
    let mut out: HashMap<String, String> = HashMap::new();
    for (table, col) in [
        (FACTS, "source_episodes"),
        (CLOSURES, "episode_id"),
        (AGGREGATES, "episodes"),
        (QA_LOG, "episodes"),
        (FEEDBACK, "episodes"),
        (crate::scripts::SCRIPTS, "episodes"),
    ] {
        for b in store.side_rows(&ns, table).await?.iter() {
            if b.column_by_name(col).is_none() {
                continue;
            }
            // A logged answer's kind says what cited it (a session, a search, a decision's reason).
            let kinds = match b.column_by_name("kind") {
                Some(_) if table == QA_LOG => crate::optional_strings(b, "kind"),
                _ => vec![None; b.num_rows()],
            };
            for (v, kind) in crate::strings(b, col).into_iter().zip(kinds) {
                for e in v.split(',') {
                    let e = e.trim();
                    if ids.contains(e) {
                        out.entry(e.to_string()).or_insert_with(|| match &kind {
                            Some(k) => format!("cited_{table}_{k}"),
                            None => format!("cited_{table}"),
                        });
                    }
                }
            }
        }
    }
    for b in store.rows(&ns, EPISODES).await?.rows.iter() {
        for d in crate::optional_strings(b, "document").into_iter().flatten() {
            for w in d.split(|c: char| !c.is_ascii_hexdigit()) {
                if w.len() == 64 && ids.contains(w) {
                    out.entry(w.to_string())
                        .or_insert_with(|| "cited_record".to_string());
                }
            }
        }
    }
    Ok(out)
}

/// What a pass over `scope` would prune now (see the module's doc).
pub async fn plan(store: &Store, scope: &Scope) -> Result<Plan> {
    let started = Instant::now();
    let vis = store.fresh_visibility(scope, MAIN).await?;
    let current = store
        .current_episodes_seen_where(scope, &vis, |source, document| {
            document.is_none() && hook_note(source)
        })
        .await?;
    let mut by_source: HashMap<&str, Vec<&Episode>> = HashMap::new();
    for e in current.values() {
        // One read by no one is no one's copy, and no keeper of one.
        if e.acl.is_empty() || e.acl.iter().any(|a| a == FORGOTTEN) {
            continue;
        }
        by_source.entry(e.source.as_str()).or_default().push(e);
    }
    let mut plan = Plan {
        scope: scope.to_string(),
        notes: by_source.values().map(Vec::len).sum(),
        ..Plan::default()
    };
    let mut groups: Vec<Vec<Episode>> = by_source
        .into_values()
        .filter(|v| v.len() > 1)
        .map(|v| {
            let mut v: Vec<Episode> = v.into_iter().cloned().collect();
            // Newest first: by when it happened, then by when it was recorded.
            v.sort_by_key(|e| std::cmp::Reverse((e.occurred_at, e.recorded_at)));
            v
        })
        .collect();
    groups.sort_by_key(|g| std::cmp::Reverse(g.len()));
    plan.versioned = groups.len();
    let older: HashSet<String> = groups
        .iter()
        .flat_map(|g| g[1..].iter().map(|e| e.episode_id.clone()))
        .collect();
    let cited = cited(store, scope, &older).await?;
    let chunking = store.chunking();
    let results: Vec<(Vec<Candidate>, Vec<String>)> = futures::stream::iter(groups)
        .map(|g| weigh(store, scope, g, &cited, chunking))
        .buffer_unordered(READS)
        .collect()
        .await;
    for (candidates, kept) in results {
        plan.candidates.extend(candidates);
        for k in kept {
            *plan.kept.entry(k).or_default() += 1;
        }
    }
    plan.candidates
        .sort_by(|a, b| b.passages.cmp(&a.passages).then(a.episode.cmp(&b.episode)));
    plan.elapsed_ms = started.elapsed().as_millis();
    Ok(plan)
}

/// One note's versions, newest first: those older versions a version kept holds whole, and why each other one stays.
async fn weigh(
    store: &Store,
    scope: &Scope,
    versions: Vec<Episode>,
    cited: &HashMap<String, String>,
    chunking: (usize, usize),
) -> (Vec<Candidate>, Vec<String>) {
    let (mut out, mut kept) = (vec![], vec![]);
    let newest = &versions[0];
    let Some(text) = body(store, scope, &newest.episode_id).await else {
        kept.extend(versions[1..].iter().map(|_| "unreadable".to_string()));
        return (out, kept);
    };
    let mut keepers: Vec<(&Episode, String)> = vec![(newest, text)];
    for e in versions.iter().skip(1) {
        if let Some(by) = cited.get(&e.episode_id) {
            kept.push(by.clone());
            continue;
        }
        let readers = sorted(&e.acl);
        let same: Vec<&(&Episode, String)> = keepers
            .iter()
            .filter(|(k, _)| sorted(&k.acl) == readers)
            .collect();
        if same.is_empty() {
            kept.push("readers_differ".to_string());
            continue;
        }
        let Some(text) = body(store, scope, &e.episode_id).await else {
            kept.push("unreadable".to_string());
            continue;
        };
        match same.iter().find(|(_, newer)| held_in(&text, newer)) {
            Some((k, _)) => out.push(Candidate {
                class: SUPERSEDED,
                episode: e.episode_id.clone(),
                held_by: k.episode_id.clone(),
                bytes: text.len(),
                passages: match e.index_text {
                    true => crate::search::passages::chunks_with(&text, chunking).len(),
                    false => 0,
                },
            }),
            None => {
                kept.push("not_held".to_string());
                if keepers.len() < KEEPERS {
                    keepers.push((e, text));
                }
            }
        }
    }
    (out, kept)
}

/// An episode's body as text; None when it can't be read.
async fn body(store: &Store, scope: &Scope, id: &str) -> Option<String> {
    let mut b = store
        .episode_bodies(scope, vec![id.to_string()])
        .await
        .ok()?;
    b.remove(id)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn sorted(acl: &[String]) -> Vec<&str> {
    let mut v: Vec<&str> = acl.iter().map(String::as_str).collect();
    v.sort_unstable();
    v.dedup();
    v
}

static LOOKED: LazyLock<Mutex<HashMap<String, (Instant, bool)>>> = LazyLock::new(Default::default);

/// The server's step for `scope` (its session sweep, every minute): at most once a day a scope, a plan in the
/// background, logged as counts and ids. Never fails the sweep.
pub fn sweep(store: &Store, scope: &Scope) {
    match Mode::from_env() {
        Ok(Mode::DryRun) => {}
        Ok(Mode::Off) => return,
        Err(e) => {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| eprintln!("prune is off: {e:#}"));
            return;
        }
    }
    let key = scope.to_string();
    {
        let mut looked = LOOKED.lock().unwrap();
        if let Some((at, running)) = looked.get(&key)
            && (*running || at.elapsed() < PLAN_EVERY)
        {
            return;
        }
        looked.insert(key.clone(), (Instant::now(), true));
    }
    let (store, scope) = (store.clone(), scope.clone());
    let org = scope.org_name().map(str::to_string);
    tokio::spawn(crate::log_org::with(org.as_deref(), async move {
        let run = async {
            // A plan reads every older version of a scope's notes: one heavy job at a time.
            let _turn = crate::priority::heavy_turn().await;
            plan(&store, &scope).await
        };
        match run.await {
            Ok(p) if p.versioned > 0 => eprintln!("prune dry run {scope}: {}", p.summary()),
            Ok(_) => {}
            Err(e) => eprintln!("prune dry run {scope}: failed: {e:#}"),
        }
        if let Some(l) = LOOKED.lock().unwrap().get_mut(&key) {
            l.1 = false;
        }
    }));
}
