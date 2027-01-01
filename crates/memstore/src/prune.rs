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
//! - `copied_passage`: a passage (a chunk of an episode's text, as the passage index holds it) that one source holds
//!   word for word and another holds too, for exactly the same readers, with the same source kind and subjects: a
//!   skill or advice document, a system prompt or a tool's schema copied into many sessions' notes, or one
//!   conversation in two sessions' notes. Of each such text only the newest source's rows stay in the index
//!   ([`copies`]); the episodes are left whole (`get_episode`, what cites them), only search stops serving the same
//!   words once per copy. While the prune stands an index update leaves the chunk out of any file it writes again
//!   ([`crate::search::passages::pruned_copies`]). Once no current row holds a pruned chunk's text for its readers
//!   (the one that did was forgotten, deleted, retired, or is read by others since), the next pass writes the chunk
//!   back from its own episode ([`crate::search::passages::restore_rows`]); a chunk whose own episode is gone never
//!   comes back.
//!
//!   A record names a chunk by its number and its text's key, and says how episodes were cut then. Cut another way, the
//!   chunk of that number is another text, which the record doesn't stand for: an update indexes it, and the next
//!   pass takes it out of the record, writing it first where an update had left it out ([`check_cut`]). One of an
//!   episode no one may read stays named, and out, until someone may.
//!
//! - `repeated_passage`: the same, within one source: a passage the source holds word for word in another of its
//!   episodes, or twice in one, for exactly the same readers, source kind and subjects. A note sent again and again
//!   (a session note a newer version holds, kept because a fact cites it), or a document re-sent whole each time it
//!   grows, holds most of its text once per send. Of each text only the newest episode's first row stays; the
//!   episodes are left whole, and the rows go and come back exactly as copies do.
//!
//! - `older_version_passage`: a passage of an older version of a document that the document's newest version holds
//!   word for word, when the two are read by exactly the same people (with the same source kind and subjects).
//!   Search shows each reader the newest version they may read, so no reader of such an older version is shown it
//!   now: its rows only ever served a search bounded to before the newer version. The versions stay whole (the
//!   engine keeps them, and things cite them). Once the older version may be shown to someone again (every newer
//!   version read by exactly its people forgotten or deleted), the next pass writes its passages back.
//!
//! Never pruned: facts, notes people wrote or asked to be remembered, documents' versions themselves (the engine
//! keeps those), the engine's own records, anything cited, and content whose only copy a reader could read would go.
//!
//! [`plan`] says what a pass would prune, by class, with sizes and ids and no text of the memory; `memstore dream
//! <scope> --prune --dry-run` prints one. The server's sweep ([`sweep`]) plans each scope once a day, and where pruning
//! is on ([`Mode`], the scope's `prune` setting) applies the plan ([`apply`]):
//!
//! - Each pruned version is retired as a newer version retires an older one ([`Store::supersede`]): hidden from every
//!   reader (search, `get_episode`, Home), its facts none (nothing cites it), and its passages taken out of the index
//!   at once ([`crate::search::passages::drop_episodes`]). Its body stays where nothing serves it from, and is
//!   never deleted by a prune: a replay of an earlier time reads the version that was current then. Within
//!   [`undo_window`] it can be written again, current as before ([`undo`]).
//! - Each pass records what it pruned for one set of readers as a dream decision (`dream/prune/…`, its body ids and
//!   sizes only, read by no reader: [`crate::dream::WEIGHED_ACL`]), listed with the dream's other decisions for the
//!   org's admins, who can undo it within the window. A version an undone decision named is never pruned again.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    AGGREGATES, AclTarget, CLOSURES, EPISODES, Episode, FACTS, FEEDBACK, FORGOTTEN, MAIN, QA_LOG,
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
/// How soon the sweep looks again at a scope whose fact index had a build to finish ([`crate::search::build_waiting`]).
const BUILD_RECHECK: Duration = Duration::from_secs(5 * 60);
/// The longest the sweep leaves a scope for its fact index build: a build that keeps failing, or that erasures keep
/// starting over, doesn't put the prune off for good.
const BUILD_WAIT_MAX: Duration = Duration::from_secs(6 * 3600);

/// Where a prune records what it retired for one set of readers: `dream/prune/<key>`, a hash of the versions and
/// when (never an episode's id: a key naming one counts as citing it, [`cited`]).
pub const PRUNED: &str = crate::search::passages::PRUNE_KEY;
/// The source of a prune's records (an engine source, [`crate::dream::SOURCE`]'s).
pub const RECORD_SOURCE: &str = crate::search::passages::PRUNE_SOURCE;
/// Where the sweep records when it last started a plan of a scope: one document, written again at each plan's start
/// (its `occurred_at`), read by no reader ([`crate::dream::WEIGHED_ACL`]). A restart reads it, so a scope is planned
/// once a day whatever the process ([`PLAN_EVERY`]), as the fact dream's gate reads its own last commit. Not under
/// [`PRUNED`]: it is no decision to list or undo.
pub const PLANNED: &str = "dream/prune-planned";
/// Versions one record names at most.
const PER_RECORD: usize = 500;
/// Copied passages one record names at most.
const COPIES_PER_RECORD: usize = 5_000;
/// Prune records written again in one commit ([`restore_copies`]), each at most a few hundred kB.
const RECORDS_AT_ONCE: usize = 16;
/// Passages written back at a time: whole notes' texts, and their vectors, are held meanwhile.
const BACK_AT_ONCE: usize = 256;
/// How long writing passages back keeps the scope's index turn before it lets others have it, and for how long it then
/// does: one who waits looks every [`crate::server::writer::BEAT`].
const HOLD: Duration = Duration::from_secs(20);
const GIVE_WAY: Duration = Duration::from_secs(12);
/// The class of a passage another source holds word for word for the same readers ([`copies`]).
pub const COPIED: &str = crate::search::passages::COPIES;
/// The class of a passage its own source holds word for word again (in another of its episodes, or twice in one),
/// for the same readers ([`copies`]).
pub const REPEATED: &str = crate::search::passages::REPEATS;
/// The class of a passage of an older version of a document that its newest version, read by exactly the same people,
/// holds word for word ([`copies`]).
pub const OLDER: &str = crate::search::passages::OLDER_VERSIONS;

/// What the server's sweep does: `AMPUP_MEMORY_PRUNE`, `on` (the default: plan and prune), `dry-run` (plan and log
/// only, but for when it planned: [`PLANNED`]) or `off`. A scope's `prune` setting turns pruning on or off for it whatever this says, but for `off`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    DryRun,
    On,
}

impl Mode {
    pub fn from_env() -> Self {
        match crate::settings::PRUNE.get() {
            "off" => Mode::Off,
            "dry-run" => Mode::DryRun,
            _ => Mode::On,
        }
    }
}

/// How long a prune can be undone: 30 days. A pruned version's body is kept, read by
/// no reader, after it too: only a forget or a deletion erases it.
pub fn undo_window() -> Duration {
    Duration::from_secs(crate::settings::fixed("prune_undo_secs", 30 * 86_400))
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
    /// Who reads it (and its keeper): never printed.
    #[serde(skip)]
    pub readers: Vec<String>,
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
    /// Passages another row holds word for word for the same readers ([`copies`]): another source's
    /// (`copied_passage`), its own source's (`repeated_passage`), or its document's newest version's
    /// (`older_version_passage`).
    pub copies: Vec<Copy>,
    /// Pruned passages to write back: no current row holds their text for their readers any more.
    pub restore: Vec<Restore>,
    /// Passages to write that an update left out for a record that names their chunk with another text: it was cut
    /// another way when it was pruned ([`Checked`]).
    pub left_out: Vec<Restore>,
    /// The records to write again as this chunking has them.
    pub recut: BTreeMap<String, Recut>,
    /// Passages a standing prune names that the index still holds (an apply stopped between its record and its
    /// drop): dropped again, under the record that names them.
    pub redrop: Vec<(String, i32)>,
    /// Rows of copied texts left in the index, by why: `undone` (named by an undone prune).
    pub copies_kept: BTreeMap<String, usize>,
    pub elapsed_ms: u128,
}

/// A passage another row holds word for word for the same readers.
#[derive(Clone, Debug, Serialize)]
pub struct Copy {
    pub class: &'static str,
    pub episode: String,
    pub chunk: i32,
    /// The row kept: the newest source's.
    pub held_by: String,
    pub held_chunk: i32,
    pub bytes: usize,
    /// The text's key (its hash), never the text.
    #[serde(skip)]
    pub key: [u8; 16],
    #[serde(skip)]
    pub readers: Vec<String>,
}

/// A pruned passage to write back, and the record that took it out.
#[derive(Clone, Debug, Serialize)]
pub struct Restore {
    pub episode: String,
    pub chunk: i32,
    pub record: String,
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
        let mut classes = classes;
        let mut by: BTreeMap<&str, Vec<&Copy>> = BTreeMap::new();
        for c in &self.copies {
            by.entry(c.class).or_default().push(c);
        }
        for (class, copies) in by {
            let episodes: HashSet<&str> = copies.iter().map(|c| c.episode.as_str()).collect();
            let texts: HashSet<&[u8; 16]> = copies.iter().map(|c| &c.key).collect();
            classes.insert(
                class.to_string(),
                json!({"passages": copies.len(), "episodes": episodes.len(), "texts": texts.len(),
                       "bytes": copies.iter().map(|c| c.bytes).sum::<usize>()}),
            );
        }
        let copy_samples: Vec<String> = self
            .copies
            .iter()
            .step_by((self.copies.len() / SAMPLES).max(1))
            .take(SAMPLES)
            .map(|c| format!("{}:{}<{}", short(&c.episode), c.chunk, short(&c.held_by)))
            .collect();
        json!({"scope": self.scope, "notes": self.notes, "versioned": self.versioned, "prune": classes,
               "kept": self.kept, "copies_kept": self.copies_kept, "restore": self.restore.len(),
               "redrop": self.redrop.len(), "left_out": self.left_out.len(), "recut": self.recut.len(),
               "recut_rows": self.recut.values().map(|r| r.gone.len()).sum::<usize>(),
               "samples": samples, "copy_samples": copy_samples, "elapsed_ms": self.elapsed_ms})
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
    if ids.is_empty() {
        return Ok(out);
    }
    for (table, col) in [
        (FACTS, "source_episodes"),
        (CLOSURES, "episode_id"),
        (AGGREGATES, "episodes"),
        (QA_LOG, "episodes"),
        (FEEDBACK, "episodes"),
        (crate::scripts::SCRIPTS, "episodes"),
        (crate::otel_calls::OTEL_CALLS, "episodes"),
        (crate::otel_feedback::OTEL_FEEDBACK, "episodes"),
        (crate::otel_lists::OTEL_LISTS, "episodes"),
        (crate::otel_scores::OTEL_SCORES, "episodes"),
    ] {
        // One row a traced call: too many to hold for this one question.
        if table == crate::otel_calls::OTEL_CALLS {
            for e in store.trace_cites(scope, table, ids).await? {
                out.entry(e).or_insert_with(|| format!("cited_{table}"));
            }
            continue;
        }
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
    let spans = crate::otel_spans::OTEL_SPANS;
    for e in store.trace_cites(scope, spans, ids).await? {
        out.entry(e).or_insert_with(|| format!("cited_{spans}"));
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
    // What this pass retires holds nothing for the copies: its rows leave the index with it.
    let retiring: HashSet<String> = plan.candidates.iter().map(|c| c.episode.clone()).collect();
    copies(store, scope, &vis, &retiring, &mut plan).await?;
    plan.elapsed_ms = started.elapsed().as_millis();
    Ok(plan)
}

/// Who reads `id` now, sorted, if it may stand in for a copy or be one: current, read by someone, and not a version of
/// a document (the engine keeps those itself).
fn copy_readers<'a>(vis: &'a crate::Vis, id: &str) -> Option<Vec<&'a str>> {
    let acl = vis.acls.get(id)?;
    if acl.is_empty()
        || acl.iter().all(|a| a == FORGOTTEN)
        || vis.is_retracted(id)
        || vis.document_of(id).is_some()
        || vis.superseded().contains_key(id)
    {
        return None;
    }
    Some(sorted(acl))
}

/// Each document's versions, newest first: which version hides an older one from all its readers.
struct Versions<'a> {
    vis: &'a crate::Vis,
    of: HashMap<&'a str, Vec<&'a str>>,
    retiring: &'a HashSet<String>,
}

impl<'a> Versions<'a> {
    fn new(vis: &'a crate::Vis, retiring: &'a HashSet<String>) -> Self {
        Versions {
            vis,
            of: vis.document_versions("").into_iter().collect(),
            retiring,
        }
    }

    /// Whether `id` is current for someone: read by someone, not deleted, retired or about to be.
    fn live(&self, id: &str) -> bool {
        self.vis
            .acls
            .get(id)
            .is_some_and(|a| !a.is_empty() && !a.iter().all(|a| a == FORGOTTEN))
            && !self.vis.is_retracted(id)
            && !self.vis.superseded().contains_key(id)
            && !self.retiring.contains(id)
    }

    /// The newer versions of `id`'s document, newest first, that are live; None for an episode that is no version.
    fn newer(&self, id: &str) -> Option<impl Iterator<Item = &'a str> + '_> {
        let versions = self.of.get(self.vis.document_of(id)?)?;
        let at = versions.iter().position(|v| *v == id)?;
        Some(versions[..at].iter().copied().filter(|v| self.live(v)))
    }

    /// The version that hides live `id` from every one of its readers, for a prune: its document's newest live
    /// version, when that is newer and read by exactly the same people. None otherwise.
    fn newest_over(&self, id: &str) -> Option<&'a str> {
        let newest = self.newer(id)?.next()?;
        (self.live(id) && same_readers(self.vis, id, newest)).then_some(newest)
    }

    /// Whether some live newer version of `id`'s document is read by exactly its people: none of them is shown `id`.
    fn hidden(&self, id: &str) -> bool {
        self.newer(id)
            .is_some_and(|mut n| n.any(|v| same_readers(self.vis, id, v)))
    }
}

fn same_readers(vis: &crate::Vis, a: &str, b: &str) -> bool {
    match (vis.acls.get(a), vis.acls.get(b)) {
        (Some(a), Some(b)) => sorted(a) == sorted(b),
        _ => false,
    }
}

/// The `copied_passage`, `repeated_passage` and `older_version_passage` part of a plan: from every row of the passage index by its text's
/// key, each text held more than once for exactly the same readers, source kind and subjects keeps one row, the
/// newest episode's first; every other row of it is a copy (another source's) or a repeat (the kept row's own
/// source's, in another of its episodes or in the same one). Versions of documents are weighed apart: a row of an
/// older version whose text the document's newest version holds, read by exactly the same people, goes. A text no
/// current row holds any more for the readers of a chunk a standing prune took out gets that chunk back (one per text
/// and readers); a chunk of an older version, once some reader may be shown that version again.
async fn copies(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    retiring: &HashSet<String>,
    plan: &mut Plan,
) -> Result<()> {
    use crate::search::passages;
    let t = passages::text_rows(store, scope).await?;
    let (_, blocked) = undone(store, scope, vis).await?;
    // Each episode's readers, source kind and subjects, as a number (`None`: it neither keeps a text nor is a copy).
    let mut classes = Classes::default();
    let class: Vec<Option<u32>> = t
        .episodes
        .iter()
        .map(|e| {
            if retiring.contains(&e.id) {
                return None;
            }
            Some(classes.of(copy_readers(vis, &e.id)?, &e.source_kind, &e.about))
        })
        .collect();
    // Chunks standing prunes took out (still held, when an apply stopped before its drop).
    let mut standing = standing_copies(store, scope, vis).await?;
    check_cut(store, scope, vis, retiring, &t, &mut standing, plan).await?;
    let named: HashSet<(&str, i32)> = standing
        .iter()
        .flat_map(|s| s.rows.iter().map(|(e, c, _)| (e.as_str(), *c)))
        .collect();
    let mut groups: HashMap<([u8; 16], u32), Vec<usize>> = HashMap::new();
    let mut held_named: Vec<(String, i32)> = vec![];
    for (i, r) in t.rows.iter().enumerate() {
        let e = &t.episodes[r.episode as usize].id;
        if named.contains(&(e.as_str(), r.chunk)) {
            held_named.push((e.clone(), r.chunk));
            continue;
        }
        if let Some(c) = class[r.episode as usize] {
            groups.entry((r.key, c)).or_default().push(i);
        }
    }
    // Chunks standing prunes took out whose text no current row holds for their readers: one back per text.
    let wanted: HashSet<&str> = standing
        .iter()
        .flat_map(|s| s.rows.iter().map(|(e, _, _)| e.as_str()))
        .collect();
    let meta = passages::episode_meta(store, scope, &wanted).await?;
    let versions = Versions::new(vis, retiring);
    let mut back: HashSet<([u8; 16], u32)> = HashSet::new();
    for Standing {
        record,
        class,
        rows,
        ..
    } in &standing
    {
        for (e, c, k) in rows {
            if blocked.contains(&(e.clone(), *c)) || retiring.contains(e) {
                continue;
            }
            if class == OLDER {
                // An older version some reader may be shown again gets its own passages back, whoever else holds them.
                if versions.live(e) && !versions.hidden(e) {
                    plan.restore.push(Restore {
                        episode: e.clone(),
                        chunk: *c,
                        record: record.clone(),
                    });
                }
                continue;
            }
            let (Some(key), Some((kind, about))) = (unhex(k), meta.get(e)) else {
                continue;
            };
            let Some(readers) = copy_readers(vis, e) else {
                continue;
            };
            let g = (key, classes.of(readers, kind, about));
            if !groups.contains_key(&g) && back.insert(g) {
                plan.restore.push(Restore {
                    episode: e.clone(),
                    chunk: *c,
                    record: record.clone(),
                });
            }
        }
    }
    // The rest of what standing prunes name and the index still holds goes again (one written back is not).
    let back_rows: HashSet<(&str, i32)> = plan
        .restore
        .iter()
        .map(|r| (r.episode.as_str(), r.chunk))
        .collect();
    plan.redrop = held_named
        .into_iter()
        .filter(|(e, c)| {
            !back_rows.contains(&(e.as_str(), *c)) && !blocked.contains(&(e.clone(), *c))
        })
        .collect();
    for ((key, _), rows) in &groups {
        if rows.len() < 2 {
            continue;
        }
        let keeper = *rows
            .iter()
            .max_by_key(|i| {
                let e = &t.episodes[t.rows[**i].episode as usize];
                (
                    e.occurred_at,
                    e.id.as_str(),
                    std::cmp::Reverse(t.rows[**i].chunk),
                )
            })
            .expect("a group has rows");
        let (k, kr) = (&t.episodes[t.rows[keeper].episode as usize], t.rows[keeper]);
        for i in rows {
            let (e, r) = (&t.episodes[t.rows[*i].episode as usize], t.rows[*i]);
            if *i == keeper {
                continue;
            }
            if blocked.contains(&(e.id.clone(), r.chunk)) {
                *plan.copies_kept.entry("undone".into()).or_default() += 1;
                continue;
            }
            plan.copies.push(Copy {
                class: if e.source == k.source {
                    REPEATED
                } else {
                    COPIED
                },
                episode: e.id.clone(),
                chunk: r.chunk,
                held_by: k.id.clone(),
                held_chunk: kr.chunk,
                bytes: r.bytes as usize,
                key: *key,
                readers: vis.acls[&e.id].clone(),
            });
        }
    }
    older_versions(&t, &versions, &named, &blocked, plan);
    plan.copies
        .sort_by(|a, b| (&a.episode, a.chunk).cmp(&(&b.episode, b.chunk)));
    Ok(())
}

/// The `older_version_passage` part of a plan: each row of an older version of a document whose text the document's
/// newest version holds in a row of its own, both read by exactly the same people, with the same source kind and
/// subjects. Rows a standing prune names, or an undone one named, stay as they are.
fn older_versions(
    t: &crate::search::passages::TextRows,
    versions: &Versions,
    named: &HashSet<(&str, i32)>,
    blocked: &HashSet<(String, i32)>,
    plan: &mut Plan,
) {
    let at: HashMap<&str, usize> = t
        .episodes
        .iter()
        .enumerate()
        .map(|(i, e)| (e.id.as_str(), i))
        .collect();
    // Each older version's newest (an index into the episodes), for those with rows.
    let over: Vec<Option<usize>> = t
        .episodes
        .iter()
        .map(|e| {
            let n = at.get(versions.newest_over(&e.id)?).copied()?;
            let (o, k) = (e, &t.episodes[n]);
            (o.source_kind == k.source_kind && same_subjects(&o.about, &k.about)).then_some(n)
        })
        .collect();
    let newest: HashSet<usize> = over.iter().flatten().copied().collect();
    if newest.is_empty() {
        return;
    }
    let mut held: HashMap<(usize, [u8; 16]), i32> = HashMap::new();
    for r in &t.rows {
        if newest.contains(&(r.episode as usize)) {
            held.entry((r.episode as usize, r.key)).or_insert(r.chunk);
        }
    }
    for r in &t.rows {
        let Some(n) = over[r.episode as usize] else {
            continue;
        };
        let e = &t.episodes[r.episode as usize];
        let Some(chunk) = held.get(&(n, r.key)) else {
            continue;
        };
        if named.contains(&(e.id.as_str(), r.chunk)) {
            continue;
        }
        if blocked.contains(&(e.id.clone(), r.chunk)) {
            *plan.copies_kept.entry("undone".into()).or_default() += 1;
            continue;
        }
        plan.copies.push(Copy {
            class: OLDER,
            episode: e.id.clone(),
            chunk: r.chunk,
            held_by: t.episodes[n].id.clone(),
            held_chunk: *chunk,
            bytes: r.bytes as usize,
            key: r.key,
            readers: versions.vis.acls[&e.id].clone(),
        });
    }
}

fn same_subjects(a: &[String], b: &[String]) -> bool {
    let (mut a, mut b): (Vec<&String>, Vec<&String>) = (a.iter().collect(), b.iter().collect());
    a.sort_unstable();
    a.dedup();
    b.sort_unstable();
    b.dedup();
    a == b
}

/// Sets of (readers, source kind, subjects), numbered: rows of a text stand in for each other only within one.
#[derive(Default)]
struct Classes(HashMap<(Vec<String>, String, Vec<String>), u32>);

impl Classes {
    fn of(&mut self, readers: Vec<&str>, kind: &str, about: &[String]) -> u32 {
        let mut about: Vec<String> = about.to_vec();
        about.sort_unstable();
        about.dedup();
        let key = (
            readers.into_iter().map(str::to_string).collect(),
            kind.to_string(),
            about,
        );
        let n = self.0.len() as u32;
        *self.0.entry(key).or_insert(n)
    }
}

fn unhex(s: &str) -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    if s.len() != 32 {
        return None;
    }
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// A standing passage prune record (the newest version of its document, applying to someone).
struct Standing {
    record: String,
    class: String,
    /// The rows it names: (episode, chunk, key).
    rows: Vec<(String, i32, String)>,
    /// How the episodes were cut when it was written ([`crate::search::passages::chunking_of`]).
    chunking: Option<(usize, usize)>,
    /// Episodes whose rows weren't looked at then ([`Recut::unchecked`]).
    unchecked: BTreeSet<String>,
}

/// A record to write again, as this chunking has it: the rows it no longer names, and the episodes whose rows it still
/// names without their text looked at. Those no one may read (they stay out of the index) or whose text couldn't be
/// read: looked at once they can be.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Recut {
    pub gone: HashSet<(String, i32)>,
    pub unchecked: BTreeSet<String>,
}

/// Takes out of `standing` the rows that name another text than the chunk of that number has now, and plans what follows.
/// A row names its chunk by number, which says the same text only as long as episodes are cut the same way: cut whole,
/// chunk 0 is the whole note. Such a row stands for nothing. Where the index has no row of the chunk, an update left
/// it out for that name, and it is to be written (`left_out`) whoever holds the text the record meant. Only records
/// that don't say this chunking are looked at, and each is written again saying it (`recut`), so once; of the others,
/// only what was left unchecked.
async fn check_cut(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
    retiring: &HashSet<String>,
    t: &crate::search::passages::TextRows,
    standing: &mut [Standing],
    plan: &mut Plan,
) -> Result<()> {
    use crate::search::passages;
    let now = store.chunking();
    let other = |s: &Standing| s.chunking != Some(now);
    let to_check = |s: &Standing, e: &str| other(s) || s.unchecked.contains(e);
    let named: HashSet<(&str, i32)> = (standing.iter())
        .flat_map(|s| (s.rows.iter()).filter(|(e, _, _)| to_check(s, e)))
        .filter(|(e, _, _)| !passages::unreadable(vis, e))
        .map(|(e, c, _)| (e.as_str(), *c))
        .collect();
    // The chunks the index has say their key themselves; the others' episodes are read, a few at a time.
    let mut has: HashMap<(String, i32), Option<[u8; 16]>> = HashMap::new();
    for r in &t.rows {
        let e = t.episodes[r.episode as usize].id.as_str();
        if named.contains(&(e, r.chunk)) {
            has.insert((e.to_string(), r.chunk), Some(r.key));
        }
    }
    let indexed: HashSet<(String, i32)> = has.keys().cloned().collect();
    let mut to_read: BTreeMap<String, Vec<i32>> = BTreeMap::new();
    for (e, c) in &named {
        // None: cut whole there is no such chunk, or there is no such episode any more.
        if (passages::is_whole(now) && *c != 0) || !vis.acls.contains_key(*e) {
            has.insert((e.to_string(), *c), None);
        } else if !indexed.contains(&(e.to_string(), *c)) {
            to_read.entry(e.to_string()).or_default().push(*c);
        }
    }
    let ids = to_read.keys().cloned().collect();
    let mut bodies = store.episode_body_stream(scope, ids, READS).await?;
    while let Some((e, body)) = bodies.next().await {
        // One that can't be read says nothing: it is looked at again next time.
        let Some(body) = body else { continue };
        let chunks = &to_read[&e];
        let keys = passages::chunk_keys(
            store,
            &String::from_utf8_lossy(&body),
            chunks.iter().copied(),
        );
        for (c, k) in chunks.iter().zip(keys) {
            has.insert((e.clone(), *c), k);
        }
    }
    let mut left_out: HashSet<(String, i32)> = HashSet::new();
    for s in standing.iter_mut() {
        let (other, before) = (other(s), std::mem::take(&mut s.unchecked));
        if !other && before.is_empty() {
            continue;
        }
        let mut next = Recut::default();
        s.rows.retain(|(e, c, k)| {
            if !other && !before.contains(e) {
                return true;
            }
            let at = (e.clone(), *c);
            let Some(key) = has.get(&at) else {
                next.unchecked.insert(e.clone());
                return true;
            };
            if key.is_some() && *key == unhex(k) {
                return true;
            }
            // Never one forgotten, deleted, retired or read by no one: not planned, and asked again at the write
            // ([`crate::search::passages::restore_rows`]), as it may have become one since.
            let live = vis.acls.contains_key(e)
                && !passages::unreadable(vis, e)
                && !vis.superseded().contains_key(e)
                && !retiring.contains(e);
            if key.is_some() && !indexed.contains(&at) && live && left_out.insert(at.clone()) {
                plan.left_out.push(Restore {
                    episode: e.clone(),
                    chunk: *c,
                    record: s.record.clone(),
                });
            }
            next.gone.insert(at);
            false
        });
        if other || !next.gone.is_empty() || next.unchecked != before {
            plan.recut.insert(s.record.clone(), next);
        }
    }
    Ok(())
}

/// Each standing passage prune record.
async fn standing_copies(store: &Store, scope: &Scope, vis: &crate::Vis) -> Result<Vec<Standing>> {
    let mut out = vec![];
    for e in newest_records(store, scope, vis).await? {
        if e.acl.is_empty() || e.acl.iter().all(|a| a == FORGOTTEN) {
            continue;
        }
        let bodies = store
            .episode_bodies(scope, vec![e.episode_id.clone()])
            .await?;
        let Some(v) = bodies
            .get(&e.episode_id)
            .and_then(|b| serde_json::from_slice::<Value>(b).ok())
        else {
            continue;
        };
        let rows = crate::search::passages::copy_rows(&v);
        if !rows.is_empty() {
            let class = v["class"].as_str().unwrap_or_default().to_string();
            out.push(Standing {
                record: e.document.clone().unwrap_or_default(),
                class,
                rows,
                chunking: crate::search::passages::chunking_of(&v),
                unchecked: serde_json::from_value(v["unchecked"].clone()).unwrap_or_default(),
            });
        }
    }
    Ok(out)
}

/// The newest version of each prune record of `scope`.
async fn newest_records(store: &Store, scope: &Scope, vis: &crate::Vis) -> Result<Vec<Episode>> {
    let records = store
        .current_episodes_seen_where(scope, vis, |source, document| {
            source == RECORD_SOURCE && document.is_some_and(|d| d.starts_with(PRUNED))
        })
        .await?;
    let mut newest: HashMap<String, Episode> = HashMap::new();
    for e in records.into_values() {
        let d = e.document.clone().unwrap_or_default();
        if newest
            .get(&d)
            .is_none_or(|n| (n.occurred_at, n.recorded_at) < (e.occurred_at, e.recorded_at))
        {
            newest.insert(d, e);
        }
    }
    Ok(newest.into_values().collect())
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
                readers: readers.iter().map(|r| r.to_string()).collect(),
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

/// What [`apply`] retired: records written, versions retired, and the index rows that went with them.
#[derive(Debug, Default, Serialize)]
pub struct Applied {
    pub records: usize,
    pub episodes: usize,
    pub rows: usize,
    /// Copied and repeated passages taken out, in how many records, and the index rows that went with them.
    pub copy_records: usize,
    pub copies: usize,
    pub copy_rows: usize,
    /// The same, by class (`copied_passage`, `repeated_passage`): (records, passages, index rows).
    pub by_class: BTreeMap<&'static str, (usize, usize, usize)>,
    /// Pruned passages written back: no current row held their text for their readers any more.
    pub restored: usize,
    /// Passages written that a record naming another text had kept out, and the records written again.
    pub left_out: usize,
    pub recut: usize,
}

/// Prune what `plan` found in `scope`, under the scope's index turn: each candidate still current, read by the same
/// people as its keeper, cited by nothing and never named by an undone prune, read again now. Per set of readers, a
/// record first (so nothing is pruned without the decision that undoes it), then the versions retired and their
/// passages out of the index.
pub async fn apply(store: &Store, scope: &Scope, plan: &Plan) -> Result<Applied> {
    if plan.candidates.is_empty()
        && plan.copies.is_empty()
        && plan.restore.is_empty()
        && plan.redrop.is_empty()
        && plan.recut.is_empty()
    {
        return Ok(Applied::default());
    }
    let mut out = Applied::default();
    restore_copies(store, scope, plan, &mut out).await?;
    if plan.candidates.is_empty() && plan.copies.is_empty() && plan.redrop.is_empty() {
        return Ok(out);
    }
    let turn = index_turn(store, scope).await?;
    let writing = turn.store(store);
    let done = apply_held(&writing, scope, plan, &mut out).await;
    turn.finish().await;
    done.map(|()| out)
}

/// The turn of `scope`'s index, waited for a minute and a half.
async fn index_turn(store: &Store, scope: &Scope) -> Result<crate::server::writer::Turn> {
    let deadline = chrono::Utc::now() + chrono::Duration::seconds(90);
    crate::server::writer::Turn::acquire(store, &format!("index:{scope}"), deadline).await
}

async fn apply_held(store: &Store, scope: &Scope, plan: &Plan, out: &mut Applied) -> Result<()> {
    let ns = scope.namespace();
    // The calls and spans are read from the catalog each time ([`Store::trace_cites`]).
    for t in [
        EPISODES,
        FACTS,
        CLOSURES,
        AGGREGATES,
        QA_LOG,
        FEEDBACK,
        crate::scripts::SCRIPTS,
        crate::otel_feedback::OTEL_FEEDBACK,
        crate::otel_lists::OTEL_LISTS,
        crate::otel_scores::OTEL_SCORES,
    ] {
        store.invalidate(&ns, t);
    }
    let vis = store.fresh_visibility(scope, MAIN).await?;
    let (blocked, blocked_rows) = undone(store, scope, &vis).await?;
    let current = store
        .current_episodes_seen_where(scope, &vis, |source, document| {
            document.is_none() && hook_note(source)
        })
        .await?;
    let ids: HashSet<String> = plan.candidates.iter().map(|c| c.episode.clone()).collect();
    let cited = cited(store, scope, &ids).await?;
    let read_by =
        |id: &str, readers: &[&str]| current.get(id).is_some_and(|e| sorted(&e.acl) == readers);
    let mut groups: BTreeMap<Vec<&str>, Vec<&Candidate>> = BTreeMap::new();
    for c in &plan.candidates {
        let readers = sorted(&c.readers);
        if blocked.contains(&c.episode)
            || cited.contains_key(&c.episode)
            || !read_by(&c.episode, &readers)
            || !read_by(&c.held_by, &readers)
        {
            continue;
        }
        groups.entry(readers).or_default().push(c);
    }
    for (readers, all) in groups {
        for part in all.chunks(PER_RECORD) {
            let at = crate::now_micros();
            let ids: Vec<String> = part.iter().map(|c| c.episode.clone()).collect();
            let body = json!({
                "kind": "prune", "class": SUPERSEDED, "readers": readers, "episodes": ids,
                "held_by": part.iter().map(|c| c.held_by.as_str()).collect::<Vec<_>>(),
                "bytes": part.iter().map(|c| c.bytes).sum::<usize>(),
                "passages": part.iter().map(|c| c.passages).sum::<usize>(),
                "at": at, "until": at + undo_window().as_micros() as i64,
            });
            let mut record = Episode::sourced(
                RECORD_SOURCE,
                body.to_string().as_bytes(),
                &[crate::dream::WEIGHED_ACL],
            )
            .without_text_index()
            .version_of(&format!("{PRUNED}{}", record_key(&ids, at)));
            record.occurred_at = at;
            store
                .commit_derived(scope, RECORD_SOURCE, &[record], &[], &[], &[])
                .await?;
            let targets: Vec<AclTarget> = ids.iter().cloned().map(AclTarget::Episode).collect();
            store.supersede(scope, RECORD_SOURCE, &targets).await?;
            out.rows += crate::search::passages::drop_episodes(store, scope, &ids).await?;
            out.records += 1;
            out.episodes += ids.len();
        }
    }
    if !plan.redrop.is_empty() {
        // Still named by a standing record (read under the turn): an undo since gave them back.
        let vis = store.fresh_visibility(scope, MAIN).await?;
        let standing: HashSet<(String, i32)> = standing_copies(store, scope, &vis)
            .await?
            .into_iter()
            .flat_map(|s| s.rows.into_iter().map(|(e, c, _)| (e, c)))
            .collect();
        let again: Vec<(String, i32)> = plan
            .redrop
            .iter()
            .filter(|r| standing.contains(*r))
            .cloned()
            .collect();
        out.copy_rows += crate::search::passages::drop_rows(store, scope, &again).await?;
    }
    apply_copies(store, scope, plan, &blocked_rows, out).await?;
    if out.episodes > 0 || out.copies > 0 {
        // What was kept of them goes too (a newer version, or another source, read by the same people, holds it all).
        crate::count_lost(&ns);
        crate::kept_answers::changed(&ns, "a prune");
    }
    Ok(())
}

/// Write back the pruned passages `plan` found no current row holding for their readers, and those a record naming another
/// text kept out, and take them out of the records (a record's next version names the rest), so an update writes them
/// as any other. In turns of the scope's index of [`HOLD`] each, let go in between for [`GIVE_WAY`]: what else waits
/// for it (an update, a delete) goes first. Each turn ends with the records saying what it wrote, so a pass that
/// stops is gone on from by the next.
async fn restore_copies(
    store: &Store,
    scope: &Scope,
    plan: &Plan,
    out: &mut Applied,
) -> Result<()> {
    let mut left: BTreeMap<&str, Vec<&Restore>> = (plan.recut.keys())
        .map(|record| (record.as_str(), vec![]))
        .collect();
    for r in plan.restore.iter().chain(&plan.left_out) {
        left.entry(&r.record).or_default().push(r);
    }
    while !left.is_empty() {
        let turn = index_turn(store, scope).await?;
        let writing = turn.store(store);
        let done = restore_some(&writing, scope, plan, &mut left, out).await;
        turn.finish().await;
        done?;
        if !left.is_empty() {
            let passages = left.values().map(Vec::len).sum::<usize>();
            eprintln!(
                "prune {scope}: {} passages written again, {passages} to go",
                out.restored + out.left_out
            );
            crate::loops::moved();
            tokio::time::sleep(GIVE_WAY).await;
        }
    }
    Ok(())
}

/// One turn of [`restore_copies`]: what it does of `left` is taken out of it. The caller holds the scope's index turn,
/// asked for again before each write.
async fn restore_some(
    store: &Store,
    scope: &Scope,
    plan: &Plan,
    left: &mut BTreeMap<&str, Vec<&Restore>>,
    out: &mut Applied,
) -> Result<()> {
    let began = Instant::now();
    let missed: HashSet<(&str, i32)> = (plan.left_out.iter())
        .map(|r| (r.episode.as_str(), r.chunk))
        .collect();
    let vis = store.fresh_visibility(scope, MAIN).await?;
    // One undone since stands for nothing: it is left as it is.
    let records: HashMap<String, Episode> = (newest_records(store, scope, &vis).await?)
        .into_iter()
        .filter(|e| !e.acl.is_empty() && !e.acl.iter().all(|a| a == FORGOTTEN))
        .map(|e| (e.document.clone().unwrap_or_default(), e))
        .collect();
    left.retain(|record, _| records.contains_key(*record));
    while !left.is_empty() && began.elapsed() < HOLD {
        // Records to write again together, and the rows written back of each.
        let mut part: BTreeMap<&str, HashSet<(&str, i32)>> = BTreeMap::new();
        while began.elapsed() < HOLD {
            let Some(mut next) = left.first_entry() else {
                break;
            };
            if part.len() >= RECORDS_AT_ONCE && !part.contains_key(next.key()) {
                break;
            }
            let rows: Vec<&Restore> = {
                let n = next.get().len().min(BACK_AT_ONCE);
                next.get_mut().drain(..n).collect()
            };
            let wrote = part.entry(*next.key()).or_default();
            wrote.extend(rows.iter().map(|r| (r.episode.as_str(), r.chunk)));
            if next.get().is_empty() {
                next.remove();
            }
            let (kept_out, pruned): (Vec<_>, Vec<_>) = (rows.iter())
                .map(|r| (r.episode.clone(), r.chunk))
                .partition(|(e, c)| missed.contains(&(e.as_str(), *c)));
            for (rows, written) in [(pruned, &mut out.restored), (kept_out, &mut out.left_out)] {
                if !rows.is_empty() {
                    store.check_fence()?;
                    *written += crate::search::passages::restore_rows(store, scope, &rows).await?;
                }
            }
        }
        let ids = part.keys().map(|d| records[*d].episode_id.clone());
        let bodies = store.episode_bodies(scope, ids.collect()).await?;
        let vis = store.fresh_visibility(scope, MAIN).await?;
        let mut again = vec![];
        for (record, wrote) in &part {
            let e = &records[*record];
            let Some(mut body) = bodies
                .get(&e.episode_id)
                .and_then(|b| serde_json::from_slice::<Value>(b).ok())
            else {
                continue;
            };
            // One forgotten since the plan stays named, and so out.
            let stays = |e: &str| crate::search::passages::unreadable(&vis, e);
            let recut = plan.recut.get(*record);
            let to_write: HashSet<(&str, i32)> = (left.get(record).into_iter().flatten())
                .map(|r| (r.episode.as_str(), r.chunk))
                .collect();
            let goes = |e: &str, c: i32| {
                !stays(e)
                    && (wrote.contains(&(e, c))
                        || !to_write.contains(&(e, c))
                            && recut.is_some_and(|r| r.gone.contains(&(e.to_string(), c))))
            };
            let rows: Vec<String> = crate::search::passages::copy_rows(&body)
                .into_iter()
                .filter(|(ep, c, _)| !goes(ep, *c))
                .map(|(ep, c, k)| format!("{ep}:{c}:{k}"))
                .collect();
            let before = body["restored"].as_u64().unwrap_or(0);
            body["restored"] = json!(before + wrote.len() as u64);
            body["rows"] = json!(rows);
            // An episode is known by its body: two records with nothing left to name are still two.
            body["record"] = json!(record);
            if let Some(r) = recut.filter(|_| to_write.is_empty()) {
                let since = (r.gone.iter()).map(|(e, _)| e).filter(|e| stays(e));
                let unchecked: BTreeSet<&String> = r.unchecked.iter().chain(since).collect();
                body["chunking"] = json!(store.chunking());
                body["unchecked"] = json!(unchecked);
                out.recut += 1;
            }
            let acl: Vec<&str> = e.acl.iter().map(String::as_str).collect();
            let mut next = Episode::sourced(RECORD_SOURCE, body.to_string().as_bytes(), &acl)
                .without_text_index()
                .version_of(record);
            next.occurred_at = crate::now_micros().max(e.occurred_at + 1);
            again.push(next);
        }
        if !again.is_empty() {
            store.check_fence()?;
            store
                .commit_derived(scope, RECORD_SOURCE, &again, &[], &[], &[])
                .await?;
        }
        // A record not finished is written again from its next version, which the next turn reads.
        if left.keys().next().is_some_and(|r| part.contains_key(r)) {
            return Ok(());
        }
    }
    Ok(())
}

/// Take out the copied and repeated passages `plan` found, each read again now: its episode and the one kept for it
/// still current and read by exactly the same people, and never named by an undone prune. Per class and set of
/// readers, a record first, then the rows out of the index.
async fn apply_copies(
    store: &Store,
    scope: &Scope,
    plan: &Plan,
    blocked: &HashSet<(String, i32)>,
    out: &mut Applied,
) -> Result<()> {
    if plan.copies.is_empty() {
        return Ok(());
    }
    let vis = store.fresh_visibility(scope, MAIN).await?;
    let none = HashSet::new();
    let versions = Versions::new(&vis, &none);
    let mut groups: BTreeMap<(&'static str, Vec<&str>), Vec<&Copy>> = BTreeMap::new();
    for c in &plan.copies {
        let readers = sorted(&c.readers);
        let same = |id: &str| copy_readers(&vis, id).is_some_and(|r| r == readers);
        let holds = match c.class {
            // Still the newest version over it, read by the same people.
            OLDER => {
                versions.newest_over(&c.episode) == Some(c.held_by.as_str())
                    && vis
                        .acls
                        .get(&c.episode)
                        .is_some_and(|a| sorted(a) == readers)
            }
            _ => same(&c.episode) && same(&c.held_by),
        };
        if blocked.contains(&(c.episode.clone(), c.chunk)) || !holds {
            continue;
        }
        groups.entry((c.class, readers)).or_default().push(c);
    }
    for ((class, readers), all) in groups {
        for part in all.chunks(COPIES_PER_RECORD) {
            let at = crate::now_micros();
            let rows: Vec<String> = part
                .iter()
                .map(|c| crate::search::passages::copy_row(&c.episode, c.chunk, &c.key))
                .collect();
            let texts: HashSet<&[u8; 16]> = part.iter().map(|c| &c.key).collect();
            let episodes: HashSet<&str> = part.iter().map(|c| c.episode.as_str()).collect();
            let body = json!({
                "kind": "prune", "class": class, "readers": readers, "rows": rows,
                "texts": texts.len(), "episodes_holding": episodes.len(),
                "bytes": part.iter().map(|c| c.bytes).sum::<usize>(),
                "passages": part.len(),
                "at": at, "until": at + undo_window().as_micros() as i64,
                "chunking": store.chunking(),
            });
            let mut record = Episode::sourced(
                RECORD_SOURCE,
                body.to_string().as_bytes(),
                &[crate::dream::WEIGHED_ACL],
            )
            .without_text_index()
            .version_of(&format!("{PRUNED}{}", record_key(&rows, at)));
            record.occurred_at = at;
            store
                .commit_derived(scope, RECORD_SOURCE, &[record], &[], &[], &[])
                .await?;
            let pairs: Vec<(String, i32)> =
                part.iter().map(|c| (c.episode.clone(), c.chunk)).collect();
            let dropped = crate::search::passages::drop_rows(store, scope, &pairs).await?;
            out.copy_rows += dropped;
            out.copy_records += 1;
            out.copies += part.len();
            let e = out.by_class.entry(class).or_default();
            e.0 += 1;
            e.1 += part.len();
            e.2 += dropped;
        }
    }
    Ok(())
}

/// Undo a prune by its record's body: each version written back exactly as it was ([`restore`]), or each copied or
/// repeated passage written back into the index from its own episode, under the scope's index turn. Returns how many
/// came back.
pub async fn undo(store: &Store, scope: &Scope, actor: &str, record: &Value) -> Result<usize> {
    if !crate::search::passages::passage_class(record) {
        let ids: Vec<String> = record["episodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        return restore(store, scope, actor, &ids).await;
    }
    let rows: Vec<(String, i32)> = crate::search::passages::copy_rows(record)
        .into_iter()
        .map(|(e, c, _)| (e, c))
        .collect();
    let turn = crate::server::writer::Turn::acquire(
        store,
        &format!("index:{scope}"),
        chrono::Utc::now() + chrono::Duration::seconds(90),
    )
    .await?;
    let writing = turn.store(store);
    let back = crate::search::passages::restore_rows(&writing, scope, &rows).await;
    turn.finish().await;
    let back = back?;
    crate::kept_answers::changed(&scope.namespace(), "a prune undone");
    Ok(back)
}

/// A record's key: 32 hex characters of a hash of the versions it names and when.
fn record_key(ids: &[String], at: i64) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(format!("{}@{at}", ids.join(",")).as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The versions and the copied passages (episode, chunk) an undone prune named: no pass prunes them again. A prune is
/// undone once a person's review says so (written first) or its record applies to no one.
async fn undone(
    store: &Store,
    scope: &Scope,
    vis: &crate::Vis,
) -> Result<(HashSet<String>, HashSet<(String, i32)>)> {
    let reviewed = format!("{}{PRUNED}", crate::dream::REVIEWED);
    let eps = store
        .current_episodes_seen_where(scope, vis, |source, document| {
            let d = document.unwrap_or_default();
            (source == RECORD_SOURCE && d.starts_with(PRUNED))
                || (source == crate::dream::REVIEW_SOURCE && d.starts_with(&reviewed))
        })
        .await?;
    let reviews: Vec<String> = eps
        .values()
        .filter(|e| e.source == crate::dream::REVIEW_SOURCE)
        .map(|e| e.episode_id.clone())
        .collect();
    let mut gone: HashSet<String> = eps
        .values()
        .filter(|e| e.source == RECORD_SOURCE)
        .filter(|e| !e.acl.is_empty() && e.acl.iter().all(|a| a == FORGOTTEN))
        .map(|e| e.episode_id.clone())
        .collect();
    for b in store.episode_bodies(scope, reviews).await?.into_values() {
        let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        if v["action"] == "undo"
            && let Some(d) = v["decision"].as_str()
        {
            gone.insert(d.to_string());
        }
    }
    let gone: Vec<String> = gone.into_iter().collect();
    let (mut out, mut rows) = (HashSet::new(), HashSet::new());
    for part in gone.chunks(256) {
        for b in store
            .episode_bodies(scope, part.to_vec())
            .await?
            .into_values()
        {
            let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
            rows.extend(
                crate::search::passages::copy_rows(&v)
                    .into_iter()
                    .map(|(e, c, _)| (e, c)),
            );
            out.extend(
                v["episodes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string),
            );
        }
    }
    Ok((out, rows))
}

/// Bring back the versions `ids` a prune retired, each exactly as it was (its row and body written again, as `actor`):
/// those still only retired; one deleted or forgotten since stays gone. Fails when the text of one is gone (a prune
/// before pruned text was kept deleted it past [`undo_window`]). Returns how many came back. The next index update indexes them again.
pub async fn restore(store: &Store, scope: &Scope, actor: &str, ids: &[String]) -> Result<usize> {
    let wanted: HashSet<String> = ids.iter().cloned().collect();
    let rows = store.superseded_episodes(scope, &wanted).await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let mut bodies = store
        .episode_bodies(scope, rows.keys().cloned().collect())
        .await?;
    let mut back = vec![];
    for (id, mut e) in rows {
        let Some(b) = bodies.remove(&id) else {
            anyhow::bail!("the text of a pruned version is gone: it is past its undo window");
        };
        e.body = b;
        e.recorded_at = None;
        back.push(e);
    }
    store.commit(scope, actor, &back, &[]).await?;
    crate::kept_answers::changed(&scope.namespace(), "a prune undone");
    Ok(back.len())
}

/// Close the undo of each applied record past [`undo_window`]: the record is written again saying so (`expired`), and
/// stays listed, no longer undoable. The versions it retired stay retired with their bodies, as a newer version's
/// older ones do. Returns the records closed.
pub async fn expire(store: &Store, scope: &Scope) -> Result<usize> {
    let vis = store.fresh_visibility(scope, MAIN).await?;
    let records = store
        .current_episodes_seen_where(scope, &vis, |source, document| {
            source == RECORD_SOURCE && document.is_some_and(|d| d.starts_with(PRUNED))
        })
        .await?;
    // Each record's newest version, applied (read by no reader, not by no one).
    let mut newest: HashMap<&str, &Episode> = HashMap::new();
    for e in records.values() {
        let d = e.document.as_deref().unwrap_or_default();
        if newest.get(d).is_none_or(|n| n.recorded_at < e.recorded_at) {
            newest.insert(d, e);
        }
    }
    let applied: Vec<&Episode> = newest
        .into_values()
        .filter(|e| e.acl.iter().all(|a| a == crate::dream::WEIGHED_ACL) && !e.acl.is_empty())
        .collect();
    let (undone, _) = undone(store, scope, &vis).await?;
    let now = crate::now_micros();
    let mut closed = 0;
    for e in applied {
        let bodies = store
            .episode_bodies(scope, vec![e.episode_id.clone()])
            .await?;
        let Some(mut body) = bodies
            .get(&e.episode_id)
            .and_then(|b| serde_json::from_slice::<Value>(b).ok())
        else {
            continue;
        };
        if body["expired"].is_i64() || body["until"].as_i64().is_none_or(|t| t > now) {
            continue;
        }
        let ids: HashSet<String> = body["episodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|id| !undone.contains(*id))
            .map(str::to_string)
            .collect();
        // Their passages go again too: an apply stopped between retiring them and dropping their rows left those
        // rows in the index (served to no one, as a retired version is not), and nothing else would drop them.
        let retired: Vec<String> = store
            .superseded_episodes(scope, &ids)
            .await?
            .into_keys()
            .collect();
        if !retired.is_empty() {
            let turn = crate::server::writer::Turn::acquire(
                store,
                &format!("index:{scope}"),
                chrono::Utc::now() + chrono::Duration::seconds(90),
            )
            .await?;
            let writing = turn.store(store);
            let dropped = crate::search::passages::drop_episodes(&writing, scope, &retired).await;
            turn.finish().await;
            if dropped? > 0 {
                eprintln!("prune {scope}: index rows an earlier prune left behind dropped");
            }
        }
        body["expired"] = json!(now);
        let mut again = Episode::sourced(
            RECORD_SOURCE,
            body.to_string().as_bytes(),
            &[crate::dream::WEIGHED_ACL],
        )
        .without_text_index()
        .version_of(e.document.as_deref().unwrap_or_default());
        again.occurred_at = now;
        store
            .commit_derived(scope, RECORD_SOURCE, &[again], &[], &[], &[])
            .await?;
        closed += 1;
    }
    Ok(closed)
}

/// Each scope the sweep has looked at in this process: the time its next look counts [`PLAN_EVERY`] from (µs since the
/// epoch: a plan's start, as [`PLANNED`] holds it), and whether a look is running. In front of [`last_planned`]: read
/// once a look is due, not every minute.
static LOOKED: LazyLock<Mutex<HashMap<String, (i64, bool)>>> = LazyLock::new(Default::default);
/// Since when the sweep has left each scope for its fact index build ([`BUILD_WAIT_MAX`]).
static WAITED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);

fn micros(d: Duration) -> i64 {
    d.as_micros() as i64
}

fn utc(at: i64) -> String {
    chrono::DateTime::from_timestamp_micros(at)
        .map(|t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| at.to_string())
}

/// When a plan of `scope` last started, whichever process ran it ([`PLANNED`]); none when none has.
pub async fn last_planned(store: &Store, scope: &Scope) -> Result<Option<i64>> {
    let vis = store.fresh_visibility(scope, MAIN).await?;
    Ok(store
        .current_episodes_seen_where(scope, &vis, |source, document| {
            source == RECORD_SOURCE && document == Some(PLANNED)
        })
        .await?
        .values()
        .map(|e| e.occurred_at)
        .max())
}

/// Record that a plan of `scope` starts `at` ([`PLANNED`]).
async fn mark_planned(store: &Store, scope: &Scope, at: i64) -> Result<()> {
    let body = json!({ "kind": "prune-planned", "at": at });
    let mut record = Episode::sourced(
        RECORD_SOURCE,
        body.to_string().as_bytes(),
        &[crate::dream::WEIGHED_ACL],
    )
    .without_text_index()
    .version_of(PLANNED);
    record.occurred_at = at;
    store
        .commit_derived(scope, RECORD_SOURCE, &[record], &[], &[], &[])
        .await?;
    Ok(())
}

/// The server's step for `scope` (its session sweep, every minute, on the writer): at most once a day a scope, counted
/// from the last plan's start whichever process ran it ([`last_planned`]), a plan in the background, logged as counts
/// and ids, and applied where pruning is on ([`Mode`], the scope's `prune` setting). Never fails the sweep.
pub fn sweep(store: &Store, scope: &Scope) {
    // Off plans nothing, but an earlier prune's undo still closes when its window does.
    let mode = Mode::from_env();
    let key = scope.to_string();
    let looked_at = crate::now_micros();
    {
        let mut looked = LOOKED.lock().unwrap();
        if let Some((at, running)) = looked.get(&key)
            && (*running || looked_at - at < micros(PLAN_EVERY))
        {
            return;
        }
        looked.insert(key.clone(), (looked_at, true));
    }
    let (store, scope) = (store.clone(), scope.clone());
    let org = scope.org_name().map(str::to_string);
    tokio::spawn(crate::log_org::on(org.as_deref(), async move {
        // The time the next look counts from: this one's, unless it read a later plan, deferred, or planned.
        let mut next_from = looked_at;
        let recheck = || crate::now_micros() - micros(PLAN_EVERY - BUILD_RECHECK);
        // Named in a memory jump's line while it runs ([`crate::running`]).
        let _running = crate::running::running(format!("prune {scope}"));
        let run = async {
            // A plan another process (or this one, before a restart) started within the day: none again until a day
            // after it. Unread, none either: looked at again soon.
            let last = match last_planned(&store, &scope).await {
                Ok(last) => last,
                Err(e) => {
                    next_from = recheck();
                    return Err(e.context("reading when it was last planned"));
                }
            };
            if mode != Mode::Off
                && let Some(at) = last
                && looked_at - at < micros(PLAN_EVERY)
            {
                next_from = at;
                eprintln!(
                    "prune {scope}: skipped: last planned at {}, next at {}",
                    utc(at),
                    utc(at + micros(PLAN_EVERY))
                );
                return Ok(());
            }
            let expired = expire(&store, &scope).await?;
            if expired > 0 {
                eprintln!(
                    "prune {scope}: the undo window closed on {expired} records: their versions stay retired"
                );
            }
            if mode == Mode::Off {
                return Ok(());
            }
            let on = crate::people::directory::Directory::behind(&store)
                .await?
                .prunes(&scope, mode == Mode::On);
            // A fact index with a build to finish goes first: an apply holds the scope's index turn throughout (52
            // minutes on a staging org after a restart, its interrupted fact index build waiting all that while and
            // every search scanning the facts it lacked). Pruning saves storage; it can wait for the next look.
            let since = WAITED.lock().unwrap().get(&key).copied();
            if on
                && since.is_none_or(|s| s.elapsed() < BUILD_WAIT_MAX)
                && matches!(crate::search::build_waiting(&store, &scope).await, Ok(true))
            {
                WAITED
                    .lock()
                    .unwrap()
                    .entry(key.clone())
                    .or_insert_with(Instant::now);
                eprintln!(
                    "prune {scope}: left for later: its fact index has a build to finish first"
                );
                // Looked at again once the build has had a while, not in a day.
                next_from = recheck();
                return Ok(());
            }
            WAITED.lock().unwrap().remove(&key);
            // A plan reads every older version of a scope's notes: one heavy job at a time.
            let _turn = crate::priority::heavy_turn().await;
            // Counted from its start, recorded first: a restart, or a plan that fails, plans again only a day on.
            let started = crate::now_micros();
            mark_planned(&store, &scope, started).await?;
            next_from = started;
            eprintln!(
                "prune {scope}: planning (last planned at {}, every {}h)",
                last.map_or_else(|| "never".to_string(), utc),
                PLAN_EVERY.as_secs() / 3600
            );
            let p = plan(&store, &scope).await?;
            if p.versioned > 0
                || !p.copies.is_empty()
                || !p.restore.is_empty()
                || !p.redrop.is_empty()
                || !p.recut.is_empty()
            {
                let what = if on { "plan" } else { "dry run" };
                eprintln!("prune {what} {scope}: {}", p.summary());
            }
            if on {
                let a = apply(&store, &scope, &p).await?;
                if a.episodes > 0 {
                    eprintln!(
                        "prune {scope}: retired {} versions in {} records, {} index rows dropped",
                        a.episodes, a.records, a.rows
                    );
                }
                for (class, (records, passages, rows)) in &a.by_class {
                    eprintln!(
                        "prune {scope}: {class}: took out {passages} passages in {records} records, {rows} index rows \
                         dropped"
                    );
                }
                if a.recut > 0 {
                    eprintln!(
                        "prune {scope}: {} records written again as the index is cut now; {} passages they had kept \
                         out written",
                        a.recut, a.left_out
                    );
                }
                if a.copies > 0 || a.restored > 0 {
                    eprintln!(
                        "prune {scope}: took out {} copied or repeated passages in {} records, {} index rows dropped; {} \
                         written back",
                        a.copies, a.copy_records, a.copy_rows, a.restored
                    );
                }
            }
            anyhow::Ok(())
        };
        if let Err(e) = run.await {
            eprintln!("prune {scope}: failed: {e:#}");
        }
        LOOKED
            .lock()
            .unwrap()
            .insert(key.clone(), (next_from, false));
    }));
}
