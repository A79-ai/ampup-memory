//! What an org's authors forgot themselves and storage still holds.
//!
//! Counted for its operator ([`count`]): how many records, how many bytes and of what kind, never which, whose or what
//! they say. Nothing is written, and no stored text is opened: the tables say who forgot what and when, and one listing of
//! the texts says how large each is.
//!
//! Erased by a purge, where `AMPUP_MEMORY_PURGE_FORGOTTEN` is on ([`Store::forgotten_due`]): the text goes, with all that is
//! drawn from it. The row that says who forgot the record and when stays, as it is what keeps the record out if it is
//! sent again, and names nothing of what the record was ([`Emptied`]).
//!
//! A record is counted as its author's to erase ([`Count::forgotten`]) when all of these hold: no one may read it, as
//! its newest row on main says; the commit that made it so is by the person its source names as its author; it is shown to
//! be a forget, not a new version that waits for an owner's approval ([`shown`]); and its text is still stored. Where they
//! don't all hold, or can't be told, it is counted as kept, by why ([`Count::kept`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use arrow_array::{ArrayRef, RecordBatch, StringArray};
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
const NOT_COUNTED: [&str; 1] = [
    "profile versions that name a forgotten record: only their text says so, and no text is opened",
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
    /// A new version of it waits for an owner's approval.
    Waiting,
    /// It was hidden otherwise than by a forget: sent for no one to read, or withdrawn.
    Hidden,
    /// Nothing says whether its author forgot it or a new version waits, in a memory with owners, now or once.
    OwnedScope,
    /// Nor whether the memory ever had owners.
    CantTell,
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
    /// The conversation its row says it is of ([`shown`]).
    conversation: Option<String>,
    /// Whether a purge emptied its row, the only one it has.
    emptied: bool,
}

/// What stays of a record whose text a purge takes: the row `commit` wrote, by which its author forgot it, saying so in
/// what it is about ([`mark`]).
#[derive(Clone, Debug)]
pub(super) struct Emptied {
    pub(super) commit: String,
    /// What the row says the record's source is from then on, its document and subjects gone with the old one: a note's
    /// source, its document and its subjects are its writer's own words. None for one of a conversation, whose row says
    /// only which conversation and which messages, and stays as it is.
    source: Option<String>,
}

/// What follows the author in the source of a record whose text a purge took ([`Emptied`]), before the record's own id:
/// no two records have one source, so none is taken for a version of another.
const ERASED: &str = "memstore:erased:";

/// What the row of such a record says it is about: the commit that wrote that very row. The store makes a commit's id as
/// it writes, so nobody can send a record that says its own, and a later row that copies what this one says has another.
fn mark(commit: &str) -> String {
    format!("{ERASED}{commit}")
}

/// Whether `about` may be such a row's: [`erased`] tells, by the row.
pub(crate) fn may_be_erased(about: &[String]) -> bool {
    about.len() == 1 && about[0].starts_with(ERASED)
}

/// The rows of `episodes` whose record had its text taken, looked at in place.
pub(crate) fn erased(episodes: &RecordBatch) -> impl Iterator<Item = usize> + '_ {
    let columns = crate::text_of(episodes, "about").zip(crate::text_of(episodes, "commit_id"));
    columns.into_iter().flat_map(|(about, commit)| {
        (0..episodes.num_rows()).filter(move |&i| {
            !about.is_null(i) && about.value(i).strip_prefix(ERASED) == Some(commit.value(i))
        })
    })
}

/// Whether a memory had owners who review what others may read ([`crate::governance`]), when a record was hidden.
enum Owners {
    /// Not until this time, by its table alone: made then, and never written.
    Never(i64),
    Had,
    Unknown,
}

/// `rows` with those of `change` emptied, and how many weren't already.
pub(super) fn empty_rows(
    rows: RecordBatch,
    change: &HashMap<String, Emptied>,
) -> Result<(RecordBatch, usize)> {
    let (ids, commits) = (strings(&rows, "episode_id"), strings(&rows, "commit_id"));
    let done: HashSet<usize> = erased(&rows).collect();
    let to: Vec<Option<&Emptied>> = (ids.iter().zip(&commits).enumerate())
        .map(|(i, (id, commit))| {
            let e = change.get(id).filter(|e| e.commit == *commit)?;
            (!done.contains(&i)).then_some(e)
        })
        .collect();
    let changed = to.iter().flatten().count();
    if changed == 0 {
        return Ok((rows, 0));
    }
    let schema = rows.schema();
    let mut columns: Vec<ArrayRef> = rows.columns().to_vec();
    for (i, field) in schema.fields().iter().enumerate() {
        let name = field.name().as_str();
        if !["source", "document", "about"].contains(&name) {
            continue;
        }
        anyhow::ensure!(
            *field.data_type() == arrow_schema::DataType::Utf8,
            "column {name} of the episodes is no text"
        );
        let new = (optional_strings(&rows, name).into_iter().zip(&to)).map(|(was, to)| match to {
            None => was,
            Some(e) if name == "about" => Some(mark(&e.commit)),
            Some(Emptied { source: None, .. }) => was,
            Some(Emptied { source, .. }) if name == "source" => source.clone(),
            Some(_) => None,
        });
        columns[i] = Arc::new(new.collect::<StringArray>());
    }
    Ok((RecordBatch::try_new(schema, columns)?, changed))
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
    conversation: Option<String>,
    about: Option<String>,
}

/// The rows on main of the episodes `wanted` takes (by id and document).
fn folded(
    episodes: &[RecordBatch],
    commits: &Commits,
    wanted: &dyn Fn(&str, Option<&str>) -> bool,
) -> HashMap<String, Folded> {
    let mut out: HashMap<String, Folded> = HashMap::new();
    // One whose text was taken and that was saved again since is what was saved: the row from before says nothing of it.
    let mut before: HashMap<String, Folded> = HashMap::new();
    for b in episodes {
        let was_erased: HashSet<usize> = erased(b).collect();
        let (commit, ids) = (strings(b, "commit_id"), strings(b, "episode_id"));
        let (sources, acls) = (strings(b, "source"), strings(b, "acl"));
        let (documents, at) = (
            optional_strings(b, "document"),
            timestamps(b, "recorded_at"),
        );
        let (conversations, abouts) = (
            optional_strings(b, "conversation"),
            optional_strings(b, "about"),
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
                conversation: conversations[i].clone(),
                about: abouts[i].clone(),
            };
            if was_erased.contains(&i) {
                before.insert(ids[i].clone(), new());
                continue;
            }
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
                f.conversation = conversations[i].clone();
                f.about = abouts[i].clone();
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
    for (id, f) in before {
        out.entry(id).or_insert(f);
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

/// What [`judged`] goes by besides the rows of what it judges.
struct Facts {
    /// When each hidden record was first stored.
    first: HashMap<String, i64>,
    /// The documents of blocks that have a version someone may read, each with when the last such was first stored.
    later: HashMap<String, i64>,
    /// The commits that say a whole conversation was forgotten.
    marks: HashSet<String>,
    owners: Owners,
}

/// Whether `h`, hidden by its author, is shown to be a forget: None, or why it is kept. A new version of a record that
/// waits for an owner's approval is hidden from the readers it had as a forget hides it ([`Store::revoke_held`]), by
/// whoever sent it. The commits of both say which they are from now on ([`crate::Why`]). Of one that doesn't, these show
/// a forget:
/// - The same commit says that a whole conversation was forgotten: a commit that holds versions back has nothing else.
/// - The row names a conversation: no version sent to be read by others does.
/// - The memory had no owner by then. That holds too for a record its author sent for no one to read, naming the reader a
///   forgotten record has ([`FORGOTTEN`]): from before commits said which they are, it counts as forgotten.
fn shown(h: &Hidden, of: &Facts) -> Option<Kept> {
    // Its row was emptied: it was shown then.
    if h.emptied {
        return None;
    }
    if h.commit.starts_with(crate::FORGOT) {
        return None;
    }
    // What waits has an owner, so the last rule keeps it too. Said here so that it is counted as waiting, and that what
    // shows a forget in an older row never takes it.
    if h.commit.starts_with(crate::HELD_BACK) {
        return Some(Kept::Waiting);
    }
    if h.commit.starts_with(crate::HIDDEN) {
        return Some(Kept::Hidden);
    }
    if h.conversation.is_some() || of.marks.contains(&h.commit) {
        return None;
    }
    match of.owners {
        Owners::Never(since) if h.at > since => None,
        Owners::Had => Some(Kept::OwnedScope),
        _ => Some(Kept::CantTell),
    }
}

/// Those of `hidden` that are their authors' to erase (`None`), or why each is kept.
fn judged<'a>(hidden: &'a [Hidden], of: &Facts) -> Vec<(&'a Hidden, Option<Kept>)> {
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
        let block = h.document.as_deref().filter(|d| is_block(d) && !h.emptied);
        if let Some(d) = block
            && !of.later.get(d).is_some_and(|l| *l > of.first[&h.id])
        {
            return Some(Kept::LastBlock);
        }
        shown(h, of)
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

/// The records of a scope no one may read, and what [`judged`] tells by whose they are.
struct Judged {
    hidden: Vec<Hidden>,
    of: Facts,
    /// What a purge takes as it is: deleted at its source, past its retention, or of a conversation forgotten whole.
    due: HashSet<String>,
    /// The logged sessions of the last.
    sessions: HashSet<(String, String)>,
}

/// What a purge finds of what authors forgot ([`Store::forgotten_due`]).
#[derive(Default)]
pub(super) struct Due {
    pub(super) emptied: HashMap<String, Emptied>,
    /// Those whose text was put lately, left whole for a later purge, and since when each is due.
    pub(super) waiting: HashMap<String, i64>,
    /// The single facts forgotten whose row is stored.
    pub(super) facts: HashSet<String>,
    /// The names of purges that stopped before the texts were gone, all of which this one takes ([`EMPTYING_PREFIX`]).
    pub(super) stopped: Vec<String>,
}

impl Due {
    pub(super) fn is_empty(&self) -> bool {
        self.emptied.is_empty() && self.facts.is_empty()
    }
}

/// The single facts of `retractions` their sayers forgot, each with when it last was, and the commits that did. A
/// sentence forgotten before any fact was drawn from it names none.
fn facts_forgotten(
    retractions: &[RecordBatch],
    commits: &Commits,
) -> (HashMap<FactId, i64>, HashSet<String>) {
    let (mut facts, mut forgets) = (HashMap::new(), HashSet::new());
    for b in retractions {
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
    (facts, forgets)
}

/// The property of the episodes' table that names a purge taking the texts of what authors forgot: put on by the commit
/// that empties their rows, taken off once the texts are gone. So where it is read before the rows are, the rows it is of
/// are among them.
const EMPTYING_PREFIX: &str = "memstore.emptying.";

/// A new such name.
pub(super) fn emptying_name() -> String {
    format!("{EMPTYING_PREFIX}{}", uuid::Uuid::new_v4().simple())
}

impl Store {
    /// The records of `ns` no one may read, by its tables' rows as given.
    async fn hidden_in(
        &self,
        ns: &str,
        ledger: &[RecordBatch],
        episodes: &[RecordBatch],
        retractions: &[RecordBatch],
        retention: &[RecordBatch],
    ) -> Result<Judged> {
        let commits = commits(ledger, ns);
        let on_main = |c: &str| commits.contains_key(c);
        let time = |c: &str| commits.get(c).map(|(_, at)| *at);
        let now = chrono::Utc::now().timestamp_micros();
        let crate::Retracted {
            hidden: mut due,
            superseded,
            ..
        } = crate::retracted(retractions, episodes, &on_main, &time);
        due.retain(|id| !superseded.contains_key(id));
        let whole = crate::forgotten_sessions(episodes, &|_, c| on_main(c));
        let (sessions, _) = self.forgotten_rows(ns, whole).await?;
        let of_sessions = crate::in_forgotten_sessions(episodes, &on_main);
        due.extend(crate::forgotten_versions(episodes, &of_sessions, &sessions));
        let policy = crate::newest_retention(retention, &on_main)?;
        due.extend(crate::expired(episodes, &policy, now).0);
        let marks: HashSet<&str> = episodes.iter().flat_map(crate::session_markers).collect();
        due.retain(|id| !marks.contains(id.as_str()));

        let mut unread: HashSet<String> = HashSet::new();
        let mut rows: HashMap<String, usize> = HashMap::new();
        let mut marking: HashSet<String> = HashSet::new();
        for b in episodes {
            let (ids, acls) = (strings(b, "episode_id"), strings(b, "acl"));
            for ((id, acl), commit) in ids.into_iter().zip(acls).zip(strings(b, "commit_id")) {
                if marks.contains(id.as_str()) {
                    marking.insert(commit);
                }
                *rows.entry(id.clone()).or_default() += 1;
                if only_forgotten(&acl) && !due.contains(&id) {
                    unread.insert(id);
                }
            }
        }
        let mut found = folded(episodes, &commits, &|id, _| unread.contains(id));
        found.retain(|_, f| f.unread);
        let blocks: HashSet<String> = (found.values())
            .filter_map(|f| f.document.clone())
            .filter(|d| is_block(d))
            .collect();
        let versions = folded(episodes, &commits, &|_, d| {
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
        let first: HashMap<String, i64> = (found.iter())
            .map(|(id, f)| (id.clone(), f.first))
            .collect();
        let hidden: Vec<Hidden> = found
            .into_iter()
            .map(|(id, f)| Hidden {
                emptied: rows.get(&id) == Some(&1) && f.about == Some(mark(&f.row_commit)),
                id,
                source: f.source,
                document: f.document,
                clear: f.clear && f.row_commit == f.ledger_commit,
                by: commits[&f.row_commit].0.clone(),
                at: f.ledger_at,
                commit: f.row_commit,
                conversation: f.conversation,
            })
            .collect();
        // Read after the ledger: an owner whose approval any of these waits for was there before it.
        let owners = match hidden.is_empty() {
            true => Owners::Unknown,
            false => self.owners_ever(ns).await?,
        };
        Ok(Judged {
            hidden,
            of: Facts {
                first,
                later,
                marks: marking,
                owners,
            },
            due,
            sessions,
        })
    }

    /// Whether `ns` ever had owners. Its rows can't tell that it had none, as a rewrite may have taken them. The table's
    /// own count of its snapshots does, which nothing takes back: a table with none was never written since it was made, or
    /// last touched. An hour more, as the table's clock and the ledger's are two.
    async fn owners_ever(&self, ns: &str) -> Result<Owners> {
        let ident = TableIdent::new(
            NamespaceIdent::new(ns.into()),
            crate::governance::TABLE.into(),
        );
        if !self.has_table(&ident).await? {
            return Ok(Owners::Unknown);
        }
        let table = self.load_fresh(&ident).await?;
        let m = table.metadata();
        let copied = [super::REWRITE_PROP, super::REWRITTEN_PROP];
        if m.format_version() != iceberg::spec::FormatVersion::V1 // numbers no snapshot
            && m.last_sequence_number() == 0
            && m.snapshots().next().is_none()
            && !copied.iter().any(|p| m.properties().contains_key(*p))
        {
            // Tests: as if the hour had passed.
            #[cfg(debug_assertions)]
            if crate::settings::test("no_owner_for_an_hour").is_some() {
                return Ok(Owners::Never(0));
            }
            return Ok(Owners::Never((m.last_updated_ms() + 3_600_000) * 1000));
        }
        let rows = self
            .rows_now(ns, crate::governance::TABLE, Some(&["body"]))
            .await?;
        let mut bodies = rows.iter().flat_map(|b| strings(b, "body"));
        Ok(match bodies.any(|b| crate::governance::of_owner(&b)) {
            true => Owners::Had,
            false => Owners::Unknown,
        })
    }

    /// What a purge takes of what the authors of `ns` forgot themselves by `cutoff`, by the rows read for it and the names
    /// (`stopped`) on their table before that ([`Store::emptying_names`]). A record whose
    /// text went before is found again only if a stopped purge may have left its text, or if a fact or a logged answer
    /// written since cites it.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn forgotten_due(
        &self,
        ns: &str,
        ledger: &[RecordBatch],
        episodes: &[RecordBatch],
        retractions: &[RecordBatch],
        retention: &[RecordBatch],
        stopped: Vec<String>,
        cutoff: i64,
    ) -> Result<Due> {
        let mut out = Due::default();
        let judged_in = self
            .hidden_in(ns, ledger, episodes, retractions, retention)
            .await?;
        let mut done: HashMap<String, Emptied> = HashMap::new();
        // Whether some record whose row was emptied isn't this purge's to finish.
        let mut others = false;
        for (h, kept) in judged(&judged_in.hidden, &judged_in.of) {
            if kept.is_some() || h.at > cutoff {
                others |= h.emptied;
                continue;
            }
            let source = match kind(h) {
                Kind::Note | Kind::Other => own_source(&h.source).map(|(_, rest)| {
                    let prefix = &h.source[..h.source.len() - rest.len()];
                    format!("{prefix}{ERASED}{}", h.id)
                }),
                _ => None,
            };
            let e = Emptied {
                commit: h.commit.clone(),
                source,
            };
            out.waiting.insert(h.id.clone(), h.at);
            match h.emptied {
                true => done.insert(h.id.clone(), e),
                false => out.emptied.insert(h.id.clone(), e),
            };
        }
        if done.is_empty() {
            // Every record they were of is deleted since, or saved again: nothing is left to finish.
            if !others && !stopped.is_empty() {
                let ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
                self.update_props(&ident, &[], &stopped).await?;
            }
        } else {
            out.stopped = stopped;
            if out.stopped.is_empty() {
                let mut cited: HashSet<String> = HashSet::new();
                for (name, column) in [(FACTS, "source_episodes"), (QA_LOG, "episodes")] {
                    let of = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
                    if !self.has_table(&of).await? {
                        continue;
                    }
                    for b in self.rows_now(ns, name, Some(&[column])).await? {
                        for eps in strings(&b, column) {
                            let of = ids_in(&eps).filter(|e| done.contains_key(*e));
                            cited.extend(of.map(String::from));
                        }
                    }
                }
                done.retain(|id, _| cited.contains(id));
            }
        }
        let finishing: Vec<String> = done.keys().cloned().collect();
        out.emptied.extend(done);
        let young = self
            .young_of(ns, out.emptied.keys().cloned().collect())
            .await?;
        out.emptied.retain(|id, _| !young.contains(id));
        if others || finishing.iter().any(|id| young.contains(id)) {
            out.stopped.clear();
        }
        out.waiting.retain(|id, _| young.contains(id));
        let (facts, _) = facts_forgotten(retractions, &commits(ledger, ns));
        let of = TableIdent::new(NamespaceIdent::new(ns.into()), FACTS.into());
        if facts.values().any(|at| *at <= cutoff) && self.has_table(&of).await? {
            for b in self.rows_now(ns, FACTS, Some(&["fact_id"])).await? {
                // As stored: the erasure matches text to text.
                let there = strings(&b, "fact_id").into_iter();
                out.facts.extend(there.filter(|id| {
                    (facts.get(&FactId::from(id.as_str()))).is_some_and(|at| *at <= cutoff)
                }));
            }
        }
        Ok(out)
    }

    /// The names of purges on the episodes' table of `ns` whose texts may still be stored ([`EMPTYING_PREFIX`]).
    pub(super) async fn emptying_names(&self, ns: &str) -> Result<Vec<String>> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
        let names = self.props_of(&ident).await?.into_keys();
        Ok(names.filter(|k| k.starts_with(EMPTYING_PREFIX)).collect())
    }

    /// Deletes the texts of the records `of`, whose rows say no more what they are, but one with a row of a commit that
    /// isn't in `landed`, or whose text was put lately. Answers how many it leaves; with none, `names` go
    /// ([`EMPTYING_PREFIX`]).
    pub(super) async fn finish_emptying(
        &self,
        ns: &str,
        of: &HashMap<String, Emptied>,
        landed: &HashSet<String>,
        names: &[String],
    ) -> Result<usize> {
        #[cfg(debug_assertions)]
        if crate::settings::test("stop_before_texts").is_some() {
            anyhow::bail!("stopped before the texts of {ns} (stop_before_texts)");
        }
        let ids: HashSet<String> = of.keys().cloned().collect();
        let left = self.delete_released(ns, &ids, landed).await?;
        #[cfg(debug_assertions)]
        if crate::settings::test("stop_after_texts").is_some() {
            anyhow::bail!("stopped after the texts of {ns} (stop_after_texts)");
        }
        if left.is_empty() {
            let ident = TableIdent::new(NamespaceIdent::new(ns.into()), EPISODES.into());
            self.update_props(&ident, &[], names).await?;
        }
        Ok(left.len())
    }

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

        let Judged {
            hidden,
            of,
            due,
            sessions,
        } = self
            .hidden_in(ns, ledger, &episodes, &retractions, &retention)
            .await?;
        drop(episodes);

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
        for (h, kept) in judged(&hidden, &of) {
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

        let (mut facts, forgets) = facts_forgotten(&retractions, &commits);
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
