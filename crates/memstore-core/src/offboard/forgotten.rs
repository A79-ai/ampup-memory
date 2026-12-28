//! What an org's authors forgot themselves and storage still holds, counted for its operator: how many records, how many
//! bytes and of what kind, never which, whose or what they say. Nothing is written, and no stored text is opened: the
//! tables say who forgot what and when, and one listing of the texts says how large each is.
//!
//! A record is counted as its author's to erase ([`Count::forgotten`]) when all of these hold: no one may read it, as
//! its newest row on main says; the commit that made it so is by the person its source names as its author; and its text
//! is still stored. Where they don't all hold, or can't be told, it is counted as kept, by why ([`Count::kept`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context, Result};
use arrow_array::RecordBatch;
use futures::TryStreamExt;
use iceberg::{NamespaceIdent, TableIdent};
use serde::Serialize;
use serde_json::{Value, json};

use super::texts::{Listed, listed, operator_of};
use super::{gone_answers, ids_in, refused};
use crate::people::directory::{Actor, Directory, Invalid, user_id};
use crate::{
    DEFAULT_ORG, EPISODES, FACTS, FORGET_ACTOR, FORGOTTEN, FORGOTTEN_SENTENCE, FactId, LEDGER,
    Ledger, QA_LOG, QUOTES, RETENTION, RETRACTIONS, SESSION_SOURCE, SYSTEM_NS, Store,
    optional_strings, own_source, split_list, strings, timestamps, transcript_source,
};

/// What was forgotten less long ago than this is counted apart ([`Count::last_7_days`]).
const RECENT: Duration = Duration::from_secs(7 * 86_400);

/// What the numbers leave out, said with them.
const NOT_COUNTED: [&str; 2] = [
    "profile versions that name a forgotten record: only their text says so, and no text is opened",
    "records no one may read while an owner's approval is waited for: their rows don't say so, so any there are \
     stand under forgotten or kept",
];

/// A number of records, and the bytes of their stored texts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Sum {
    pub records: usize,
    pub bytes: u64,
}

impl Sum {
    fn add(&mut self, bytes: u64) {
        self.records += 1;
        self.bytes += bytes;
    }
}

/// What a record is, by its source and document alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    MessageBlock,
    TranscriptPart,
    SessionRecord,
    /// The same words, sent as OpenTelemetry spans.
    TraceCopy,
    Note,
    Other,
}

/// Why a record no one may read is not counted as its author's to erase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kept {
    /// It says that a conversation was forgotten, and nothing of it.
    SessionMark,
    /// A note the server wrote from what its author typed: its text keeps the same one from being written again.
    ServerNote,
    /// A block of messages with no later version anyone reads: its text alone says which messages were forgotten.
    LastBlock,
    /// A copy sent as spans, which names no author, not forgotten together with a record that is counted.
    TraceCopy,
    /// The server hid it, not its author.
    ByServer,
    /// Someone else did.
    ByOther,
    /// Its rows don't agree on who hid it, or on whose it is.
    Unclear,
}

/// What [`count`] found in one scope.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Count {
    pub forgotten: Sum,
    pub kinds: BTreeMap<Kind, Sum>,
    /// Of [`Count::forgotten`], those forgotten less than 7 days ago.
    pub last_7_days: Sum,
    /// When the first of [`Count::forgotten`] was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest: Option<String>,
    pub kept: BTreeMap<Kept, Sum>,
    /// Records no one may read whose text is not stored.
    pub no_text: usize,
    /// Single facts their sayers forgot whose row is still stored, and those of the last 7 days.
    pub facts: usize,
    pub facts_last_7_days: usize,
    /// The sentences saved so that a forgotten fact isn't served again from other words that hold it.
    pub sentences: usize,
    /// Rows of the answer log that cite what is counted, or that a later row of the same session stands in for.
    pub log_rows: usize,
    /// Stored texts the listing named, and tables read: what the count cost.
    pub texts_listed: usize,
    pub tables_read: usize,
}

/// A record no one may read, as its committed rows on main say.
struct Hidden {
    id: String,
    source: String,
    document: Option<String>,
    /// The commit that hid it, who made it, and when.
    commit: String,
    by: String,
    at: i64,
    /// Whether its rows agree on that commit and on their source.
    clear: bool,
}

/// Who made each commit on main, and when.
type Commits = HashMap<String, (String, i64)>;

fn commits(ledger: &[RecordBatch], ns: &str) -> Commits {
    let main = Ledger::from_batches(ledger, ns).main_visible();
    let mut out = HashMap::with_capacity(main.len());
    for b in ledger {
        let (id, actor, scope) = (
            strings(b, "commit_id"),
            strings(b, "actor"),
            strings(b, "scope"),
        );
        let at = timestamps(b, "recorded_at");
        for (i, (id, actor)) in id.into_iter().zip(actor).enumerate() {
            if scope[i] == ns && main.contains(&id) {
                out.insert(id, (actor, at[i].unwrap_or_default()));
            }
        }
    }
    out
}

fn only_forgotten(acl: &str) -> bool {
    let acl = split_list(acl);
    !acl.is_empty() && acl.iter().all(|a| a == FORGOTTEN)
}

/// An episode's rows, folded: the newest as readers take it (by the row's own time, the ACLs of one time together) and
/// the newest by the ledger.
struct Folded {
    source: String,
    document: Option<String>,
    first: i64,
    row_at: i64,
    row_commit: String,
    unread: bool,
    ledger_at: i64,
    ledger_commit: String,
    clear: bool,
}

/// The rows on main of the episodes `wanted` takes (by id and document).
fn folded(
    episodes: &[RecordBatch],
    commits: &Commits,
    wanted: &dyn Fn(&str, Option<&str>) -> bool,
) -> HashMap<String, Folded> {
    let mut out: HashMap<String, Folded> = HashMap::new();
    for b in episodes {
        let (commit, ids) = (strings(b, "commit_id"), strings(b, "episode_id"));
        let (sources, acls) = (strings(b, "source"), strings(b, "acl"));
        let (documents, at) = (
            optional_strings(b, "document"),
            timestamps(b, "recorded_at"),
        );
        for i in 0..b.num_rows() {
            let Some((_, ledger_at)) = commits.get(&commit[i]) else {
                continue;
            };
            if !wanted(&ids[i], documents[i].as_deref()) {
                continue;
            }
            let (row_at, unread) = (at[i].unwrap_or(i64::MIN), only_forgotten(&acls[i]));
            let new = || Folded {
                source: sources[i].clone(),
                document: documents[i].clone(),
                first: *ledger_at,
                row_at,
                row_commit: commit[i].clone(),
                unread,
                ledger_at: *ledger_at,
                ledger_commit: commit[i].clone(),
                clear: true,
            };
            let Some(f) = out.get_mut(&ids[i]) else {
                out.insert(ids[i].clone(), new());
                continue;
            };
            f.clear &= f.source == sources[i];
            f.document = f.document.take().or_else(|| documents[i].clone());
            f.first = f.first.min(*ledger_at);
            if row_at > f.row_at {
                (f.row_at, f.unread) = (row_at, unread);
                f.row_commit = commit[i].clone();
            } else if row_at == f.row_at {
                f.unread &= unread;
                f.clear &= f.row_commit == commit[i];
            }
            if *ledger_at > f.ledger_at {
                f.ledger_at = *ledger_at;
                f.ledger_commit = commit[i].clone();
            } else if *ledger_at == f.ledger_at {
                f.clear &= f.ledger_commit == commit[i];
            }
        }
    }
    out
}

/// Whether `document` is a block of messages (`transcripts/<app>/<session>/t<first number>`), not the mark that its
/// conversation was forgotten.
fn is_block(document: &str) -> bool {
    document.starts_with("transcripts/")
        && !document.ends_with(crate::SESSION_FORGOTTEN)
        && document
            .rsplit('/')
            .next()
            .and_then(|n| n.strip_prefix('t'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A record filed as the copy of a session its spans hold (`memstore::otel`).
fn is_trace_copy(source: &str) -> bool {
    source.starts_with("otel:claude-code:")
}

/// An actor that is the server itself, or something it reads for, never a person or a key.
fn is_server(name: &str) -> bool {
    let first = name.split(':').next().unwrap_or_default();
    matches!(
        first,
        "memstore"
            | "import"
            | "dream"
            | "extract"
            | "compile"
            | "advice"
            | "lens"
            | "acl-feed"
            | "sources"
    )
}

fn kind(h: &Hidden) -> Kind {
    let rest = own_source(&h.source).map(|(_, rest)| rest);
    if is_trace_copy(&h.source) {
        Kind::TraceCopy
    } else if transcript_source(&h.source).is_some() {
        match h.document.as_deref().is_some_and(is_block) {
            true => Kind::MessageBlock,
            false => Kind::TranscriptPart,
        }
    } else if rest.is_some_and(|r| r.starts_with(SESSION_SOURCE)) {
        Kind::SessionRecord
    } else if rest.is_some_and(|r| !r.starts_with("memstore:")) {
        Kind::Note
    } else {
        Kind::Other
    }
}

/// Those of `hidden` that are their authors' to erase (`None`), or why each is kept. `later`: the documents of blocks
/// that have a version someone may read, each with when the last such was first stored; `first`: when each of `hidden`
/// was.
fn judged<'a>(
    hidden: &'a [Hidden],
    first: &HashMap<String, i64>,
    later: &HashMap<String, i64>,
) -> Vec<(&'a Hidden, Option<Kept>)> {
    let why = |h: &Hidden| -> Option<Kept> {
        if h.document
            .as_deref()
            .is_some_and(|d| d.ends_with(crate::SESSION_FORGOTTEN))
        {
            return Some(Kept::SessionMark);
        }
        if !h.clear {
            return Some(Kept::Unclear);
        }
        // Also of a record filed under the server's own name: the server is never an author.
        if is_server(&h.by) {
            return Some(Kept::ByServer);
        }
        if is_trace_copy(&h.source) {
            return Some(Kept::TraceCopy);
        }
        let Some((_, rest)) = own_source(&h.source).filter(|(a, _)| user_id(a) == user_id(&h.by))
        else {
            return Some(Kept::ByOther);
        };
        if rest == crate::origin::KEPT
            || rest
                .strip_prefix(crate::origin::KEPT)
                .is_some_and(|r| r.starts_with(':'))
        {
            return Some(Kept::ServerNote);
        }
        let block = h.document.as_deref().filter(|d| is_block(d));
        if let Some(d) = block
            && !later.get(d).is_some_and(|l| *l > first[&h.id])
        {
            return Some(Kept::LastBlock);
        }
        None
    };
    let mut out: Vec<(&Hidden, Option<Kept>)> = hidden.iter().map(|h| (h, why(h))).collect();
    let taken: HashSet<&str> = out
        .iter()
        .filter(|(_, k)| k.is_none())
        .map(|(h, _)| h.commit.as_str())
        .collect();
    for (h, kept) in &mut out {
        if *kept == Some(Kept::TraceCopy) && taken.contains(h.commit.as_str()) {
            *kept = None;
        }
    }
    out
}

/// `{"op": "count_forgotten"}`: [`Count`] of `org`'s own memory and of each of its teams', none named. The operator's
/// alone.
pub async fn count(store: &Store, actor: &Actor, org: &str) -> Result<Value> {
    if !actor.superuser {
        return Err(refused(format!(
            "{} may not count what was forgotten (only the operator may)",
            actor.user
        )));
    }
    crate::cell::check_org(org)?;
    if crate::check_name("org", org).is_err() {
        return Err(Invalid(format!("invalid org name {org:?}")).into());
    }
    let dir = Directory::load(store).await?;
    if org != DEFAULT_ORG && !dir.orgs.contains_key(org) {
        return Err(refused(format!("no org {org}")));
    }
    // Before any scope's own tables: the rows of each commit it names are written by then.
    let ledger = store.rows_now(SYSTEM_NS, LEDGER, None).await?;
    let mut scopes = vec![];
    for ns in store.org_namespaces(org).await? {
        let team = matches!(crate::Scope::of_namespace(&ns), Some(crate::Scope::Team(_)));
        // Not the namespace: it names the team.
        let found = store
            .count_forgotten(&ns, &ledger)
            .await
            .context("a memory of the org couldn't be counted whole")?;
        let mut v = serde_json::to_value(found)?;
        v["scope"] = json!(if team { "team" } else { "org" });
        scopes.push(v);
    }
    Ok(json!({"org": org, "scopes": scopes, "not_counted": NOT_COUNTED}))
}

impl Store {
    /// [`Count`] of the scope `ns`, by the ledger rows `ledger`. An error where a table or the listing can't be read
    /// whole.
    async fn count_forgotten(&self, ns: &str, ledger: &[RecordBatch]) -> Result<Count> {
        let mut out = Count::default();
        let nsi = NamespaceIdent::new(ns.into());
        let tables: HashSet<String> = (self.catalog().list_tables(&nsi).await?)
            .into_iter()
            .map(|t| t.name().to_string())
            .collect();
        if !tables.contains(EPISODES) {
            return Ok(out);
        }
        let commits = commits(ledger, ns);
        let on_main = |c: &str| commits.contains_key(c);
        let time = |c: &str| commits.get(c).map(|(_, at)| *at);
        let now = chrono::Utc::now().timestamp_micros();
        let recent = now - RECENT.as_micros() as i64;
        let mut read = 0;
        let mut rows = async |name: &str| -> Result<Vec<RecordBatch>> {
            if !tables.contains(name) {
                return Ok(vec![]);
            }
            read += 1;
            self.rows_now(ns, name, None).await
        };
        let (retractions, retention) = (rows(RETRACTIONS).await?, rows(RETENTION).await?);
        let episodes = rows(EPISODES).await?;

        // What a purge takes as it is: deleted at its source, past its retention, or of a conversation forgotten whole.
        let crate::Retracted {
            hidden: mut due,
            superseded,
            ..
        } = crate::retracted(&retractions, &episodes, &on_main, &time);
        due.retain(|id| !superseded.contains_key(id));
        let whole = crate::forgotten_sessions(&episodes, &|_, c| on_main(c));
        let (sessions, _) = self.forgotten_rows(ns, whole).await?;
        let of_sessions = crate::in_forgotten_sessions(&episodes, &on_main);
        due.extend(crate::forgotten_versions(
            &episodes,
            &of_sessions,
            &sessions,
        ));
        let policy = crate::newest_retention(&retention, &on_main)?;
        due.extend(crate::expired(&episodes, &policy, now).0);
        let marks: HashSet<&str> = episodes.iter().flat_map(crate::session_markers).collect();
        due.retain(|id| !marks.contains(id.as_str()));

        let mut unread: HashSet<String> = HashSet::new();
        for b in &episodes {
            for (id, acl) in strings(b, "episode_id").into_iter().zip(strings(b, "acl")) {
                if only_forgotten(&acl) && !due.contains(&id) {
                    unread.insert(id);
                }
            }
        }
        let mut found = folded(&episodes, &commits, &|id, _| unread.contains(id));
        found.retain(|_, f| f.unread);
        let blocks: HashSet<String> = (found.values())
            .filter_map(|f| f.document.clone())
            .filter(|d| is_block(d))
            .collect();
        let versions = folded(&episodes, &commits, &|_, d| {
            d.is_some_and(|d| blocks.contains(d))
        });
        let mut later: HashMap<String, i64> = HashMap::new();
        for (id, f) in versions {
            if !f.unread
                && !due.contains(&id)
                && !superseded.contains_key(&id)
                && let Some(d) = f.document
            {
                let last = later.entry(d).or_insert(f.first);
                *last = (*last).max(f.first);
            }
        }
        drop(episodes);
        let first: HashMap<String, i64> = (found.iter())
            .map(|(id, f)| (id.clone(), f.first))
            .collect();
        let hidden: Vec<Hidden> = found
            .into_iter()
            .map(|(id, f)| Hidden {
                id,
                source: f.source,
                document: f.document,
                clear: f.clear && f.row_commit == f.ledger_commit,
                by: commits[&f.row_commit].0.clone(),
                at: f.ledger_at,
                commit: f.row_commit,
            })
            .collect();

        // The size of each, as one listing says it.
        let ids: HashSet<&str> = hidden.iter().map(|h| h.id.as_str()).collect();
        let mut stored: HashMap<String, u64> = HashMap::new();
        if !ids.is_empty() {
            let ident = TableIdent::new(nsi, EPISODES.into());
            let op = operator_of(&self.load_fresh(&ident).await?)?;
            let mut texts = Box::pin(listed(&op).await?);
            while let Some(t) = texts.try_next().await? {
                let Listed::Text(t) = t else { continue };
                out.texts_listed += 1;
                if ids.contains(t.id.as_str()) {
                    stored.insert(t.id, t.bytes);
                }
            }
        }

        let mut taken: HashSet<String> = HashSet::new();
        let mut oldest: Option<i64> = None;
        for (h, kept) in judged(&hidden, &first, &later) {
            if kept.is_none() {
                taken.insert(h.id.clone());
            }
            let Some(bytes) = stored.get(&h.id).copied() else {
                out.no_text += 1;
                continue;
            };
            if let Some(why) = kept {
                out.kept.entry(why).or_default().add(bytes);
                continue;
            }
            out.forgotten.add(bytes);
            out.kinds.entry(kind(h)).or_default().add(bytes);
            if h.at > recent {
                out.last_7_days.add(bytes);
            }
            oldest = Some(oldest.map_or(h.at, |o| o.min(h.at)));
        }
        out.oldest = oldest.map(crate::audit::rfc3339);

        // The single facts forgotten, by id; a sentence forgotten before any fact was drawn from it names none.
        let mut facts: HashMap<FactId, i64> = HashMap::new();
        let mut forgets: HashSet<String> = HashSet::new();
        for b in &retractions {
            let (commit, fact) = (strings(b, "commit_id"), optional_strings(b, "fact_id"));
            for (commit, fact) in commit.into_iter().zip(fact) {
                let (Some(fact), Some((by, at))) = (fact, commits.get(&commit)) else {
                    continue;
                };
                if !by.starts_with(FORGET_ACTOR) {
                    continue;
                }
                if !fact.starts_with(FORGOTTEN_SENTENCE) {
                    facts.insert(FactId::from(fact.as_str()), *at);
                }
                forgets.insert(commit);
            }
        }
        if !facts.is_empty() && tables.contains(FACTS) {
            read += 1;
            let mut there: HashSet<FactId> = HashSet::new();
            for b in self.rows_now(ns, FACTS, Some(&["fact_id"])).await? {
                there.extend(crate::fact_ids(&b, "fact_id"));
            }
            facts.retain(|id, _| there.contains(id));
            out.facts = facts.len();
            out.facts_last_7_days = facts.values().filter(|at| **at > recent).count();
        }
        if !forgets.is_empty() && tables.contains(QUOTES) {
            read += 1;
            // Their commits alone: a quote is text.
            for b in self.rows_now(ns, QUOTES, Some(&["commit_id"])).await? {
                let of = strings(&b, "commit_id");
                out.sentences += of.iter().filter(|c| forgets.contains(*c)).count();
            }
        }

        if tables.contains(QA_LOG) {
            read += 1;
            let mut columns = vec!["answer_id", "asker", "recorded_at", "episodes"];
            // A log from before rows could replace a record has no such column.
            let log = self.table(ns, QA_LOG).await?;
            let schema = log.metadata().current_schema();
            if schema.field_by_name("replaces").is_some() {
                columns.push("replaces");
            }
            let log = self.rows_now(ns, QA_LOG, Some(&columns)).await?;
            let gone = gone_answers(&log, &taken, None);
            for b in &log {
                let (ids, askers) = (strings(b, "answer_id"), strings(b, "asker"));
                let (cited, by) = (strings(b, "episodes"), optional_strings(b, "replaces"));
                for (i, (id, asker)) in ids.into_iter().zip(askers).enumerate() {
                    let by = by[i].as_deref().unwrap_or_default();
                    // One that cites a counted record stands in for none of it.
                    let goes =
                        (gone.get(&id)).is_some_and(|g| !g.replaced_by(&asker, &cited[i], by));
                    // One that goes as it is.
                    let already = ids_in(&cited[i]).any(|e| due.contains(e));
                    if goes && !already && !sessions.contains(&(id, asker)) {
                        out.log_rows += 1;
                    }
                }
            }
        }
        out.tables_read = read;
        Ok(out)
    }
}
