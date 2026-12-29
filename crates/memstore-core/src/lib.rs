//! Adaptive memory store engine: facts live in Iceberg tables in the customer's catalog,
//! and one ledger table is the commit point (spec v1.1, "Storage and commit model").
//! A row is visible only once the ledger row for its commit has landed, and a fact is
//! visible to a principal only if they can see every episode it was derived from.

/// A log line, naming the org it is about when one is known (`log_org`): `org=<org> ` first. Defined before
/// the modules, so it is every module's `eprintln!`.
macro_rules! eprintln {
    () => { ::std::eprintln!() };
    ($($t:tt)+) => {
        match $crate::log_org::current() {
            Some(org) => ::std::eprintln!("org={org} {}", ::std::format_args!($($t)+)),
            None => ::std::eprintln!($($t)+),
        }
    };
}

#[cfg(not(any(feature = "ort-static", feature = "ort-dynamic")))]
compile_error!(
    "build with `ort-static` (ONNX Runtime linked in) or `ort-dynamic` (loaded at run time)"
);

pub mod audit;
pub mod auth;
#[cfg(feature = "cloud")]
pub mod aws_credentials;
pub mod cell;
pub mod coded;
pub mod conflicts;
pub mod corroboration;
pub mod cpu;
pub mod crash;
pub mod episode_types;
pub mod fact_id;
pub mod fact_rows;
pub mod forgets;
pub mod freshness;
pub mod genai_trace;
pub mod governance;
pub mod limits;
pub mod loads;
pub mod log_org;
pub mod metrics;
pub mod offboard;
pub mod origin;
pub mod people;
pub mod phases;
pub mod pins;
pub mod platform;
pub mod priority;
pub mod query;
pub mod recent_readers;
pub mod resident;
pub mod shared_str;
pub use coded::{Text, text, text_of};
pub mod otel_calls;
pub mod otel_feedback;
pub mod otel_lists;
pub mod otel_scores;
pub mod otel_spans;
pub mod retention;
pub mod retry;
pub mod reuse;
pub mod rounds;
pub mod running;
pub mod scripts;
pub mod search;
pub mod shared;
pub mod stage_timing;
mod stored_bodies;
pub mod team_purge;
pub mod usage;
pub mod usage_days;
pub mod workspace;
pub mod writer;

/// Installs the crypto storage request signing uses (reqsign: GCS's service-account JWTs, S3's SigV4, Azure's
/// shared keys) as the process default. The reqsign revision this build pins resolves crypto through a provider
/// the process installs, and fails each signed request without one. Called before any storage is opened; a
/// second call, or a provider installed already, leaves it as it is.
pub fn install_crypto() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = reqsign_crypto_rustcrypto::RustCryptoProvider::install_default();
    });
}

/// The tool every `remember_memory` episode's source starts with.
pub const REMEMBER_SOURCE: &str = "mcp:remember_memory";
/// Whether `source` is a `remember_memory` note by `user` (`mcp:remember_memory:<user>:…`), their id compared
/// as user ids are ([`people::directory::user_id`]: ASCII letters folded). A note written before ids were
/// compared that way names its author as Unicode case rules lower-cased them, and is theirs too (what
/// forgetting them erased then, it still erases).
pub fn remembered_by(source: &str, user: &str) -> bool {
    let ascii = format!("{REMEMBER_SOURCE}:{}:", people::directory::user_id(user));
    let legacy = format!("{REMEMBER_SOURCE}:{}:", user.trim().to_lowercase());
    source.to_ascii_lowercase().starts_with(&ascii) || source.to_lowercase().starts_with(&legacy)
}

/// The source family of one person's own learned advice, `advice:mine:<user id>`: forgetting the person deletes
/// it, as it does what they wrote ([`REMEMBER_SOURCE`]).
pub const PERSONAL_ADVICE_SOURCE: &str = "advice:mine:";
/// What follows a person in their profile's source (`mcp:remember_memory:<them>:memstore:profile`, the server's
/// fold of their notes, `memstore::profile`): no note may take it. A profile version names the notes it cites by
/// id, so a purge of a note takes every version naming it ([`is_profile_source`]).
pub const PROFILE_SOURCE_TAIL: &str = "memstore:profile";

/// What follows a person in the source of their About you settings (`mcp:remember_memory:<them>:memstore:about`,
/// `memstore::about`): what they wrote about themselves to hand their agents (name, what to call them, their work)
/// and their two switches. No note may take it; it names no other episode, and forgetting the person deletes it with
/// everything else under their name.
pub const ABOUT_SOURCE_TAIL: &str = "memstore:about";

/// What follows a person in the source of their notes dream's records (`mcp:remember_memory:<them>:memstore:dream`,
/// `memstore::notes_dream`): no note may take it. A record names the notes and sessions it rests on by id, and may
/// quote a session, so a purge of any of them takes it, as it takes a profile version ([`is_profile_source`]).
pub const NOTES_DREAM_SOURCE_TAIL: &str = "memstore:dream";

/// The source of the retired counts of how often a lesson was said again (`memstore::advice_recur`). They name
/// sessions without saying whose, so forgetting anyone deletes them.
pub const RECURRENCE_SOURCE: &str = "advice:recurrence";

/// What follows a person in the source of their session transcripts' parts
/// (`mcp:remember_memory:<them>:memstore:transcript:<harness>:<repo>:<session>`, `memstore::transcripts`): no note may
/// take it. A retention rule whose prefix starts with it is for transcripts alone ([`retention::Retention`]).
pub const TRANSCRIPT_SOURCE: &str = "memstore:transcript:";

/// What follows a person in the source of the record of what they were served just before writing a note
/// (`mcp:remember_memory:<them>:memstore:served`, `memstore::echo`), filed as [`SERVED_PREFIX`]`<note>`: no note may
/// take it. A record names the episodes by id, so an erasure of any of them, or of its note, takes it
/// ([`is_served_source`]).
pub const SERVED_SOURCE_TAIL: &str = "memstore:served";

/// Where a note's record of what its writer was served is filed, `served/<note>` ([`SERVED_SOURCE_TAIL`]).
pub const SERVED_PREFIX: &str = "served/";

/// The source of a skill's proposed revision (`memstore::skill_review`): the engine's own record, whose body names
/// the episodes it rests on (the skill's version, the transcripts of the sessions it read), so an erasure of any of
/// them takes it too (the erasure's `records_naming`).
pub const SKILL_REVIEW_SOURCE: &str = "compile:skill-review";
/// The source an org's or team's proposed context is kept under (`memstore::context_review`): the engine's own,
/// naming the runs it rests on in its body alone.
pub const CONTEXT_REVIEW_SOURCE: &str = "compile:context-review";

/// What follows a person in the source of their session records (`mcp:remember_memory:<them>:memstore:session:<id>`,
/// its conversation so far `…:<id>:conversation`, `memstore::sessions`): a session is no note, and no note may take
/// it. A retention rule whose prefix starts with it is for session records alone ([`retention::Retention`]).
pub const SESSION_SOURCE: &str = "memstore:session:";

/// An author's own record's author and what follows them, from its source, where what follows starts with one of
/// `tails`: the author a service key's `key:<org>/<name>`, else everything up to the next `:`.
fn own_record<'a>(source: &'a str, tails: &[&str]) -> Option<(&'a str, &'a str)> {
    let rest = source.strip_prefix(REMEMBER_SOURCE)?.strip_prefix(':')?;
    let skip = if rest.starts_with("key:") { 4 } else { 0 };
    let end = skip + rest[skip..].find(':')?;
    let own = &rest[end + 1..];
    tails
        .iter()
        .any(|t| own.starts_with(t))
        .then_some((&rest[..end], own))
}

/// A person's or a service key's own record's author and what follows them, from its source
/// (`mcp:remember_memory:<them>:<what follows>`). None for a source that is no such record.
pub fn own_source(source: &str) -> Option<(&str, &str)> {
    own_record(source, &[""])
}

/// The source a note's caller gave (`policy:refunds` of `mcp:remember_memory:amy@example.com:policy:refunds`), which
/// answers carry as `source_sent` beside the stored one: a slice of `source`, so it says nothing `source` doesn't.
/// None for a source no caller's note has, and for what the server files under someone's name itself: anything under
/// `memstore:`, what it keeps of what they typed (`keep`), runs, advice traces and the reasons facts were ended.
/// The author ends at the first `:`, as everywhere a source is read ([`own_source`]), so where a keys file or a JWT
/// names a caller by an id holding one, the rest of their id leads the name.
pub fn source_sent(source: &str) -> Option<&str> {
    let (author, sent) = own_source(source)?;
    // A platform's own key is a caller too: `platform:<name>`.
    let sent = match author {
        "platform" => sent.split_once(':')?.1,
        _ => sent,
    };
    let first = sent.split(':').next().unwrap_or_default();
    let servers = matches!(author, "memstore" | "import")
        || matches!(first, "keep" | "run" | "advice-trace" | "close")
        || sent.split(':').any(|p| p == "memstore");
    (!servers && !sent.is_empty()).then_some(sent)
}

/// A session transcript's part's author and what follows them (`memstore:transcript:…`), from its source. None for
/// any other source.
pub fn transcript_source(source: &str) -> Option<(&str, &str)> {
    own_record(source, &[TRANSCRIPT_SOURCE])
}

/// A session record's or a transcript's part's author and what follows them (`memstore:session:…` or
/// `memstore:transcript:…`), from its source: what retention matches past the author. None for any other source.
pub fn session_record_source(source: &str) -> Option<(&str, &str)> {
    own_record(source, &[SESSION_SOURCE, TRANSCRIPT_SOURCE])
}

/// Whether `source` is a session's conversation so far
/// (`mcp:remember_memory:<them>:memstore:session:<id>:conversation`).
/// The server holds one for up to a minute before it writes it, and dates it by when it arrived (`occurred_at`), which
/// a delete by source goes by ([`retracted`]). A session's own record is not one.
fn conversation_source(source: &str) -> bool {
    source.ends_with(":conversation")
        && own_record(source, &[SESSION_SOURCE]).is_some_and(|(_, own)| own != SESSION_SOURCE)
}

/// Whether `document` is a session's conversation so far kept as one document (`sessions/<id>/conversation`), each
/// version the whole of it at the time; not one of a hook's parts of it, which are documents below it.
pub fn whole_conversation(document: &str) -> bool {
    document
        .strip_prefix("sessions/")
        .and_then(|d| d.strip_suffix("/conversation"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// Whether `source` is a record of what a note's writer was served ([`SERVED_SOURCE_TAIL`]).
pub fn is_served_source(source: &str) -> bool {
    own_record(source, &[SERVED_SOURCE_TAIL]).is_some_and(|(_, own)| own == SERVED_SOURCE_TAIL)
}

/// Whether `source` is what the server derives from one person's own notes and sessions and files under their
/// name: their profile's ([`PROFILE_SOURCE_TAIL`]) or their notes dream's records ([`NOTES_DREAM_SOURCE_TAIL`]).
pub fn is_profile_source(source: &str) -> bool {
    source
        .strip_prefix(REMEMBER_SOURCE)
        .and_then(|s| {
            s.strip_suffix(PROFILE_SOURCE_TAIL)
                .or_else(|| s.strip_suffix(NOTES_DREAM_SOURCE_TAIL))
        })
        .is_some_and(|who| who.len() > 2 && who.starts_with(':') && who.ends_with(':'))
}
/// The documents a dream records its duplicate links under, `dream/same/<kept fact>/<duplicate fact>`: one
/// episode each (a `dream:` source), readable by the audience the dream ran for. A reader who may read one is
/// served one of the two facts where search would show both ([`Vis::duplicates`]).
pub const DREAM_SAME: &str = "dream/same/";
/// The tag on every fact a dream writes.
pub const DREAM_TAG: &str = "dream";

/// A name a dream gave a thing (`_name`, `_alias`): it finds the thing by that name (`match`, a passage search's
/// name variants) and says nothing of it, so search never serves it as a hit or a group's member.
pub fn dream_name(f: &Fact) -> bool {
    (f.predicate == query::schema::NAME || f.predicate == query::schema::ALIAS)
        && f.tags.iter().any(|t| t == DREAM_TAG)
}

use people::directory;
use query::schema;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use arrow_array::{
    Array, ArrayRef, BooleanArray, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray,
    cast::AsArray, types::TimestampMicrosecondType,
};
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::scan::FileScanTask;
use iceberg::spec::{
    DataFileFormat, FormatVersion, NestedField, PrimitiveType, Schema, TableProperties, Type,
};
use iceberg::table::Table;
use iceberg::transaction::{AddColumn, ApplyTransactionAction, Transaction};
use iceberg::writer::base_writer::data_file_writer::DataFileWriterBuilder;
use iceberg::writer::file_writer::ParquetWriterBuilder;
use iceberg::writer::file_writer::location_generator::{
    DefaultFileNameGenerator, DefaultLocationGenerator,
};
use iceberg::writer::file_writer::rolling_writer::RollingFileWriterBuilder;
use iceberg::writer::{IcebergWriter, IcebergWriterBuilder};
use iceberg::{Catalog, NamespaceIdent, TableCreation, TableIdent};
use sha2::{Digest, Sha256};

pub const SYSTEM_NS: &str = "memory_system";
pub const LEDGER: &str = "ledger";
pub const FACTS: &str = "facts";
pub const EPISODES: &str = "episodes";
/// Quotes attached to facts after they were written (backfill); facts keep their own `quote`
/// when extraction produced one. Append-only, committed through the ledger like any write.
pub const QUOTES: &str = "fact_quotes";
/// The scope's schema, versioned through the ledger: the latest committed row on a branch wins,
/// so a branch can try a different schema without touching main.
pub const SCHEMAS: &str = "schemas";
/// Explicit ends: a fact stopped being true at a time, with no successor to supersede it (a
/// champion left, a role was removed). Append-only, committed through the ledger like quotes; each
/// row cites the episode that shows the end, and applies only to readers who can see it.
pub const CLOSURES: &str = "fact_closures";
/// Which episodes an extractor has read: one row per (episode, extractor), committed with the facts it
/// produced, so an episode is extracted once per extractor and a crash can't leave facts without their row.
pub const EXTRACTIONS: &str = "extractions";
/// Deletes at the source (a Slack message deleted, a channel or a record removed), committed through the
/// ledger. Each row names an episode id or one exact source; a delete writes one row per episode it
/// matched, and one for the exact id or source it named, which also covers that record arriving after
/// its delete. A retracted episode is gone for every reader, on every branch and at every time, with the
/// facts that cite it. The rows stay until a purge rewrites the tables. A row marked `superseded` is not a
/// delete: `/ingest`'s `replaces_source` retired that version because a newer one replaced it, so it is hidden
/// only until it is written again (see [`retracted`]).
pub const RETRACTIONS: &str = "episode_retractions";

/// What [`Store::to_extract_once_on`] leaves unread while another episode stands for it.
pub struct Once<'a> {
    /// What groups an episode with those that may stand for it; None: nothing does.
    pub key: &'a (dyn Fn(&Episode) -> Option<String> + Send + Sync),
    /// Whether two episodes of one group, their bodies read, say the same thing.
    pub same: &'a (dyn Fn(&Episode, &Episode) -> bool + Send + Sync),
}

/// Pairs [`Once::same`] judged (`<unread id>\n<read id>`), and how: ids name bodies, so a judgement holds for good,
/// and an episode left unread isn't read again at every selection to judge it.
static ONCE_JUDGED: std::sync::LazyLock<Mutex<HashMap<String, bool>>> =
    std::sync::LazyLock::new(Default::default);
/// Most pairs [`ONCE_JUDGED`] holds before it starts again.
const ONCE_JUDGED_MAX: usize = 100_000;

/// Per-subject summaries an earlier version of the engine wrote (item statuses, element scores, flags) and the
/// audiences it was asked for: nothing writes or serves them now, and they are deleted as the episodes, people and
/// orgs they rest on are.
pub const AGGREGATES: &str = "aggregates";
pub const AGG_REQUESTS: &str = "aggregate_requests";
pub const QA_LOG: &str = "qa_log";
pub const FEEDBACK: &str = "feedback";
/// The scope's retention policy ([`retention::Retention`]), versioned through the ledger: main's newest
/// committed row holds on every branch.
pub const RETENTION: &str = "retention";
/// Orgs, teams and who belongs to them (`directory`): one append-only table of changes in the system
/// namespace, folded into the current state on read.
pub const DIRECTORY: &str = "directory";
/// Who owns each connector installation (`people::installations`): registrations and revocations,
/// append-only in the system namespace, folded into the current state on read.
const INSTALLATIONS: &str = "installations";
/// Folded snapshots of the directory (`directory_snapshot`): loading reads the newest plus the changes
/// after it, not the whole log.
const DIRECTORY_SNAPSHOT: &str = "directory_snapshot";
/// When service keys were last used (`memory_system.key_usage`): one row per key per flush, written by
/// servers at most once per key per hour, kept apart from the directory so its log stays small.
const KEY_USAGE: &str = "key_usage";
/// The usage book an older engine kept: nothing reads or writes it now, but the table may still stand.
const USAGE_HOURS: &str = "usage_hours";

/// A scope is a physical namespace, so the catalog's own grants enforce it in every engine.
///
/// One catalog can hold several orgs. The deployment's own org is `default`: its scopes keep the
/// namespaces they always had (`memory_org`, `memory_team_<id>`). Another org's are
/// `memory_org_<org>` and `memory_org_<org>__team_<team>`; such a team's id is `<org>/<team>`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scope {
    /// The default org.
    Org,
    /// A team: `<id>` in the default org, `<org>/<team>` in another.
    Team(String),
    User(String),
    /// An org other than the default one.
    NamedOrg(String),
}

/// The org a catalog's existing scopes belong to.
pub const DEFAULT_ORG: &str = "default";

impl Scope {
    pub fn namespace(&self) -> String {
        match self {
            Scope::Org => "memory_org".into(),
            Scope::NamedOrg(org) => format!("memory_org_{org}"),
            Scope::Team(id) => match id.split_once('/') {
                Some((org, team)) => format!("memory_org_{org}__team_{team}"),
                None => format!("memory_team_{id}"),
            },
            Scope::User(id) => format!("memory_user_{id}"),
        }
    }

    /// The scope whose [`Scope::namespace`] is `ns`. None for any other namespace (the system tables').
    pub(crate) fn of_namespace(ns: &str) -> Option<Self> {
        let scope = match (ns, ns.strip_prefix("memory_org_")) {
            ("memory_org", _) => Scope::Org,
            (_, Some(org)) => match org.split_once("__team_") {
                Some((org, team)) => Scope::Team(format!("{org}/{team}")),
                None => Scope::NamedOrg(org.into()),
            },
            _ => match ns.strip_prefix("memory_team_") {
                Some(team) => Scope::Team(team.into()),
                None => Scope::User(ns.strip_prefix("memory_user_")?.into()),
            },
        };
        (scope.namespace() == ns).then_some(scope)
    }

    /// `org`, `org:<org>`, `team:<id>`, `team:<org>/<team>` or `user:<id>`.
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.split_once(':') {
            None if s == "org" => Scope::Org,
            Some(("org", org)) => Scope::org(org)?,
            Some(("team", id)) => match id.split_once('/') {
                Some((org, team)) => Scope::team(org, team)?,
                None => Scope::Team(id.into()),
            },
            Some(("user", id)) => Scope::User(id.into()),
            _ => anyhow::bail!(
                "scope must be org, org:<org>, team:<id>, team:<org>/<team> or user:<id>, got {s}"
            ),
        })
    }

    /// An org's own scope.
    pub fn org(org: &str) -> Result<Self> {
        check_name("org", org)?;
        Ok(match org {
            DEFAULT_ORG => Scope::Org,
            _ => Scope::NamedOrg(org.into()),
        })
    }

    /// The org a scope belongs to (None for a user's own scope).
    pub fn org_name(&self) -> Option<&str> {
        match self {
            Scope::Org => Some(DEFAULT_ORG),
            Scope::NamedOrg(o) => Some(o),
            Scope::Team(id) => Some(id.split_once('/').map_or(DEFAULT_ORG, |(o, _)| o)),
            Scope::User(_) => None,
        }
    }

    /// A team scope's team name (None for any other scope).
    pub fn team_name(&self) -> Option<&str> {
        match self {
            Scope::Team(id) => Some(id.split_once('/').map_or(id.as_str(), |(_, t)| t)),
            _ => None,
        }
    }

    /// A team's scope in an org.
    pub fn team(org: &str, team: &str) -> Result<Self> {
        check_name("org", org)?;
        check_name("team", team)?;
        Ok(Scope::Team(match org {
            DEFAULT_ORG => team.into(),
            _ => format!("{org}/{team}"),
        }))
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Scope::Org => f.write_str("org"),
            Scope::NamedOrg(org) => write!(f, "org:{org}"),
            Scope::Team(id) => write!(f, "team:{id}"),
            Scope::User(id) => write!(f, "user:{id}"),
        }
    }
}

pub use fact_id::FactId;
pub use fact_rows::{DecodedFact, FactRows};
pub use memstore_client::{check_name, naming, settings};
pub use retry::{is_transient, wait_hint};
pub(crate) use retry::{with_reloads, with_retries};
pub use shared_str::SharedStr;

/// Who is reading. Groups come from the customer's IdP (SCIM); the engine defines none. They are the
/// caller's closure: every team, role, account and channel they hold, already flattened.
#[derive(Clone, Debug)]
pub struct Principal {
    user: String,
    groups: Vec<String>,
    /// The ACL entries this closure can match (`auth::tokens_of`), sorted; with [`auth::READS_ALL`] for a reader of
    /// everything ([`Principal::reading_all`]).
    tokens: Arc<Vec<String>>,
    /// The episodes this closure may read, for the last visibility snapshot it was asked about.
    seen: Arc<Mutex<Option<SeenAt>>>,
    /// The team lenses whose facts this reader reads ([`lens_tag`]), sorted: none for every reader but a team's,
    /// reading its org through the team, or a member of teams reading their org ([`Principal::with_lens`]). A fact
    /// carrying a lens tag is read only under that lens.
    lenses: Arc<[Arc<str>]>,
}

/// A visibility snapshot id and the episodes readable at it.
type SeenAt = (u64, Arc<roaring::RoaringBitmap>);

/// The episodes of each type, by their ordinals in a state's ACL index ([`Vis::kind_ordinals`]).
type KindOrdinals = BTreeMap<&'static str, roaring::RoaringBitmap>;

/// The episodes their author forgot, by who said them ([`origin::sayer_id`]) and by the document each is a version of,
/// as ordinals in a state's ACL index ([`Vis::forgotten_by`]).
#[derive(Default)]
struct ForgottenBy {
    sayer: HashMap<u64, Vec<u32>>,
    document: BTreeMap<String, Vec<u32>>,
}

/// [`ForgottenBy`] with each episode by its id.
type ForgottenNamed<'a> = (
    BTreeMap<u64, BTreeSet<&'a str>>,
    BTreeMap<&'a str, BTreeSet<&'a str>>,
);

impl shared::HeapSize for ForgottenBy {
    fn heap(&self) -> usize {
        self.sayer.heap() + self.document.heap()
    }
}

impl Principal {
    pub fn new(user: &str, groups: &[&str]) -> Self {
        Self::from_parts(user.into(), groups.iter().map(|g| g.to_string()).collect())
    }

    pub fn from_parts(user: String, groups: Vec<String>) -> Self {
        Self::with_tokens(user, groups, false)
    }

    fn with_tokens(user: String, groups: Vec<String>, all: bool) -> Self {
        let mut tokens = auth::tokens_of(&user, &groups);
        if all {
            tokens.push(auth::READS_ALL.to_string());
            tokens.sort_unstable();
        }
        Principal {
            tokens: Arc::new(tokens),
            user,
            groups,
            seen: Default::default(),
            lenses: Arc::new([]),
        }
    }

    /// This reader, reading the facts of the team lens `tag` too ([`lens_tag`]), besides those it read already.
    /// Only for a team's readers reading its org, or a team's members reading their org: the server makes one of
    /// the directory's memberships, never of what a request says.
    pub fn with_lens(mut self, tag: &str) -> Self {
        if !self.lenses.iter().any(|l| &**l == tag) {
            let mut l = self.lenses.to_vec();
            l.push(tag.into());
            l.sort_unstable();
            self.lenses = l.into();
        }
        self
    }

    /// The team lenses whose facts this reader reads ([`Principal::with_lens`]), sorted.
    pub fn lenses(&self) -> &[Arc<str>] {
        &self.lenses
    }

    /// What decides what this reader is answered, for a key of answers kept between readers: their ACL entries,
    /// and each of their lenses as an entry no ACL holds.
    pub fn view_tokens(&self) -> Arc<Vec<String>> {
        if self.lenses.is_empty() {
            return self.tokens.clone();
        }
        let mut t = self.tokens.to_vec();
        t.extend(self.lenses.iter().map(|l| format!("\u{0}lens:{l}")));
        Arc::new(t)
    }

    /// This reader, reading every episode some reader may read, whatever its ACL names, but none that no reader
    /// holds (a forgotten one: [`auth::no_reader`]). Only for the platform's operators, as its support: the server
    /// makes one of an operator's own sign-in in an org it selected, and of nothing a request says.
    pub fn reading_all(self) -> Self {
        Self::with_tokens(self.user, self.groups, true)
    }

    /// Whether this reader reads every episode some reader may ([`Principal::reading_all`]).
    pub fn reads_all(&self) -> bool {
        self.tokens.iter().any(|t| t == auth::READS_ALL)
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn groups(&self) -> &[String] {
        &self.groups
    }

    /// The ACL entries this closure can match: all that decides what it may see.
    pub fn tokens(&self) -> &Arc<Vec<String>> {
        &self.tokens
    }

    /// Adds groups to the closure.
    pub fn add_groups(&mut self, more: impl IntoIterator<Item = String>) {
        self.groups.extend(more);
        let all = self.reads_all();
        let lenses = std::mem::replace(&mut self.lenses, Arc::new([]));
        *self = Self::with_tokens(
            std::mem::take(&mut self.user),
            std::mem::take(&mut self.groups),
            all,
        );
        self.lenses = lenses;
    }

    /// ACL entries are `*`, `user:<id>`, `group:<id>` or `role:<name>` (a Snowflake role, held when the
    /// principal's groups include `role:<name>`). Names compare exactly: Snowflake's quoted identifiers are
    /// case-sensitive, so case folding would let `ALICE` read what was meant for `"alice"`. Writers store
    /// unquoted names upper-case, as Snowflake does.
    pub fn can_see(&self, acl: &[String]) -> bool {
        let all = self.reads_all();
        acl.iter().any(|a| match a.split_once(':') {
            _ if all && !auth::no_reader(a) => true,
            _ if a == "*" => true,
            Some(("user", u)) => auth::norm_id(u) == auth::norm_id(&self.user),
            // held roles share `groups` as `role:<NAME>`; a group entry never matches one
            Some(("group", g)) => self
                .groups
                .iter()
                .any(|mine| auth::norm_id(mine) == auth::norm_id(g) && !mine.starts_with("role:")),
            Some(("role", r)) => self
                .groups
                .iter()
                .any(|mine| mine.strip_prefix("role:") == Some(r)),
            _ => false,
        })
    }
}

/// That `extractor` (a model and prompt, see `extract::Extractor::id`) read `episode_id` and found `facts`
/// facts in it, committed with those facts by [`Store::commit_extracted`]. `facts` is [`FAILED_TRY`] for a
/// try that failed on the episode itself (the model refused it, its body can't be read): after
/// [`EXTRACT_TRIES`] of those the episode is given up on rather than paid for on every run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extraction {
    pub episode_id: String,
    pub extractor: String,
    pub facts: i64,
    /// The input and output tokens the read cost, where it was counted (once per read: one of its rows).
    pub tokens: Option<(i64, i64)>,
    /// What the read cost in US dollars, where it was counted (as `tokens`): billed, or at list price.
    pub usd: Option<f64>,
}

/// `fact_id` stopped being true at `valid_to`, as committed episode `episode_id` shows: a closure
/// committed with other writes by [`Store::commit_extracted`] (see [`Store::close_facts`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Closure {
    pub fact_id: FactId,
    pub valid_to: i64,
    pub episode_id: String,
}

/// Refuses a write to a `held-` branch: what extraction holds for owners, proposed as extraction's own, so only
/// extraction writes there (`governance::Store::stage_extracted`, `restage_held`), never a caller.
fn not_held(branch: &str) -> Result<()> {
    anyhow::ensure!(
        !branch.starts_with(governance::HELD_PREFIX),
        "branch names starting {:?} are AmpUp Memory's own: nothing is written there but by extraction",
        governance::HELD_PREFIX
    );
    Ok(())
}

/// A note as a fact: its one predicate, and the type of the entity a note's fact is about when it names nothing the
/// memory holds (`note:<id>`). A note (what someone asked to be remembered, what the server kept for them, what the
/// team shares) is an episode with its ACL, and each of its facts cites it alone: who reads the facts is who reads
/// the note, and a forget, an offboarding or a retention rule that takes the note takes them with it. A note that
/// names things the memory holds is kept on each of them ([`note_fact_on`]), else on an entity of its own
/// ([`note_fact`]). Engine-written, it fits every schema ([`query::schema::Schema::normalize`]).
pub const NOTE: &str = "note";

/// The fact of note `episode` (its text, from when it was said), about an entity of its own: one note's fact is
/// never another's value for the same key.
pub fn note_fact(episode_id: &str, text: &str, said_at: i64, tags: Vec<String>) -> Fact {
    Fact {
        fact_id: FactId::note(episode_id),
        entity: format!("{NOTE}:{}", &episode_id[..episode_id.len().min(16)]).into(),
        predicate: NOTE.into(),
        value: text.to_string(),
        valid_from: said_at,
        valid_to: None,
        source_episodes: [episode_id.into()].into(),
        quote: None,
        entity_type: Some(NOTE.into()),
        value_type: Some("text".into()),
        time_basis: Some("as_of_source".into()),
        tags: tags.into_iter().map(SharedStr::from).collect(),
        ..Default::default()
    }
}

/// The fact of note `episode` on `entity`, a thing the memory holds that the note names (`topic:ledger_lark`): one
/// of each such entity's, its id naming the note and the entity, so one note's facts are never each other's, nor
/// another note's.
pub fn note_fact_on(
    episode_id: &str,
    entity: &str,
    text: &str,
    said_at: i64,
    tags: Vec<String>,
) -> Fact {
    Fact {
        fact_id: FactId::note_on(episode_id, entity),
        entity: entity.into(),
        entity_type: entity.split_once(':').map(|(t, _)| t.into()),
        ..note_fact(episode_id, text, said_at, tags)
    }
}

/// Whether `f` is a note's fact ([`note_fact`], [`note_fact_on`]): exactly its shape, the one note it cites naming
/// its id and entity (its own `note:<id>`, or the thing the note names, written into its id).
/// Nothing else may write it ([`validate_write`]): no writer's fact is listed as a note, or passes a schema as one.
pub fn is_note_fact(f: &Fact) -> bool {
    // A note's id is never a UUID's (`note:…`).
    f.fact_id
        .non_uuid()
        .is_some_and(|id| is_note_row(id, &f.entity, &f.predicate, &f.source_episodes))
}

/// [`is_note_fact`] of a fact's fields read in place ([`FactRow`]).
pub fn is_note_row<S: AsRef<str>>(
    fact_id: &str,
    entity: &str,
    predicate: &str,
    sources: &[S],
) -> bool {
    match sources {
        [ep] => {
            let ep = ep.as_ref();
            let own = format!("{NOTE}:{ep}");
            predicate == NOTE
                && if fact_id == own {
                    entity == format!("{NOTE}:{}", &ep[..ep.len().min(16)])
                } else {
                    fact_id.strip_prefix(&own).and_then(|r| r.strip_prefix('@')) == Some(entity)
                        && entity.contains(':')
                        && !entity.starts_with("note:")
                }
        }
        _ => false,
    }
}

/// What [`Vis::allows`] and [`Vis::valid_to`] read of a fact, borrowed from where it is held (a facts batch's
/// columns), for a read that goes through every fact without decoding each into a [`Fact`].
pub struct FactRow<'a> {
    pub commit: &'a str,
    pub fact_id: &'a str,
    pub valid_from: i64,
    /// Its stored `valid_to`.
    pub valid_to: Option<i64>,
    pub source_episodes: &'a [&'a str],
    pub value: &'a str,
    /// Its stored quote.
    pub quote: Option<&'a str>,
    /// Its tags as the `tags` column holds them (`,a,b,`: [`tags_column`]), or None for a row of none: what decides
    /// which lens's reader reads it ([`LENS_TAG`]).
    pub tags: Option<&'a str>,
}

/// Whether `f` claims a note's shape: its predicate on a note's entity, or under a note's id.
fn claims_note(f: &Fact) -> bool {
    f.predicate == NOTE && (f.entity.starts_with("note:") || f.fact_id.starts_with("note:"))
}

/// The ACL of a forgotten episode ([`Store::forget`]): an entry no one holds (`.invalid` is a reserved
/// domain), so no one reads it.
pub const FORGOTTEN: &str = "user:forgotten@memstore.invalid";

/// Whether `acl` is that of an episode its author forgot.
fn only_forgotten(acl: &[String]) -> bool {
    acl.iter().all(|a| a == FORGOTTEN)
}

/// The document keys the engine queues work for its own writer under (an admin's advice request): each record a
/// version of a document under one of them, written under entries no reader holds ([`auth::no_reader`]), and read
/// only by the engine, by its key, as it is now (never through a reader's ACL, nor by an answer kept past a loss).
/// Taking one off its queue once done ([`Store::settle_queued`]) takes nothing from any reader: no loss.
pub const ENGINE_QUEUES: [&str; 1] = ["advice-requests/"];

/// Whether a version of document `doc` under `acl` is a record of an engine queue ([`ENGINE_QUEUES`]): its key under
/// one, and every entry of its ACL one no reader holds, not even a reader of everything.
fn queued_record(doc: Option<&str>, acl: &[String]) -> bool {
    doc.is_some_and(|d| ENGINE_QUEUES.iter().any(|q| d.starts_with(q)))
        && !acl.is_empty()
        && acl.iter().all(|a| auth::no_reader(a))
}

/// [`Extraction::facts`] of a failed try.
pub const FAILED_TRY: i64 = -1;
/// Failed tries after which an extractor gives up on an episode.
pub const EXTRACT_TRIES: usize = 3;

/// The kind of fact that records what one text says happened, whole (the situation, what was done, what came of
/// it): extraction writes it where it is turned on, and search serves a name's newest.
pub const WHAT_HAPPENED: &str = "what_happened";

/// A raw source record (chat, call, CRM row...). Its body is stored once, content-addressed,
/// in the customer's bucket (D-2); its metadata row lives in the scope's `episodes` table.
///
/// See also [`Extraction`], the record that an extractor has read one.
#[derive(Clone, Debug, PartialEq)]
pub struct Episode {
    /// sha256 of the body, hex ([`Episode::sourced`]: of the source and the body).
    pub episode_id: String,
    pub source: String,
    pub occurred_at: i64,
    /// Who may see this episode at its source; facts inherit it (D-6).
    pub acl: Vec<String>,
    /// Ids of the entities the episode is about (`deal:42`): what passage search filters on.
    pub about: Vec<String>,
    /// Whether passage search indexes the body. Writers turn it off for records that aren't
    /// prose (a CRM row's JSON); the body is still stored and its facts still cite it.
    pub index_text: bool,
    pub body: Vec<u8>,
    /// When the engine records this row (microseconds since the epoch); `None` is now. Rows rank by it
    /// (the newest ACL wins), so a change feed sets it past the row it replaces.
    pub recorded_at: Option<i64>,
    /// The key of the document this episode is one version of (a wiki page, a policy, compiled
    /// notes), or `None` for a record that has no versions. Of a document's versions a reader sees
    /// one at a time: the newest they may read that occurred by the time asked (see
    /// [`Store::document`]); passage search hides the others.
    pub document: Option<String>,
    /// The conversation of an agent's own that this is a record of (`transcripts/<app>/<its id for it>`), where neither
    /// its document nor its source is of it: gone with the conversation when its author forgets that whole, however
    /// late it lands ([`SESSION_FORGOTTEN`]).
    pub conversation: Option<String>,
}

impl Episode {
    pub fn new(source: &str, body: &[u8], acl: &[&str]) -> Self {
        let episode_id = Sha256::digest(body)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Episode {
            episode_id,
            source: source.into(),
            occurred_at: now_micros(),
            acl: acl.iter().map(|a| a.to_string()).collect(),
            about: vec![],
            index_text: true,
            body: body.to_vec(),
            recorded_at: None,
            document: None,
            conversation: None,
        }
    }

    /// An episode whose id covers its source as well as its body. Records from different sources
    /// with the same text (two "ok" replies) are then different episodes, each keeping its own ACL;
    /// with body-only ids the newer ACL would win for both. The same source and body still give the
    /// same id, so a retried write is the same episode.
    pub fn sourced(source: &str, body: &[u8], acl: &[&str]) -> Self {
        let mut e = Self::new(source, body, acl);
        let mut h = Sha256::new();
        h.update((source.len() as u64).to_be_bytes());
        h.update(source.as_bytes());
        h.update(body);
        e.episode_id = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        e
    }

    /// The same episode, about these entities.
    pub fn with_about(mut self, ids: &[&str]) -> Self {
        self.about = ids.iter().map(|a| a.to_string()).collect();
        self
    }

    /// The same episode, as a version of the document `key`.
    pub fn version_of(mut self, key: &str) -> Self {
        self.document = Some(key.into());
        self
    }

    /// The same episode, a record of its author's conversation `of` ([`conversation_of`]).
    pub fn in_conversation(mut self, of: Option<String>) -> Self {
        self.conversation = of;
        self
    }

    /// The same episode, left out of passage search (its body isn't prose).
    pub fn without_text_index(mut self) -> Self {
        self.index_text = false;
        self
    }
}

/// Which committed episodes a source's ACL change applies to.
#[derive(Clone, Debug, PartialEq)]
pub enum AclTarget {
    /// One episode, by id.
    Episode(String),
    /// Every episode from this source (`slack:C09:1712.345`).
    Source(String),
    /// Every episode whose source starts with this (`slack:C09:`, a whole channel).
    SourcePrefix(String),
    /// Every episode from this source but those kept: the versions a record's newer body replaced. Unlike
    /// [`AclTarget::Source`], it holds only for what exists now, so the record's next version stays.
    SourceExcept { source: String, keep: Vec<String> },
}

impl AclTarget {
    /// Whether it names the episode `episode_id`, from `source`.
    pub fn matches(&self, episode_id: &str, source: &str) -> bool {
        match self {
            AclTarget::Episode(id) => id == episode_id,
            AclTarget::Source(s) => s == source,
            AclTarget::SourcePrefix(p) => source.starts_with(p.as_str()),
            AclTarget::SourceExcept { source: s, keep } => {
                s == source && !keep.iter().any(|k| k == episode_id)
            }
        }
    }
}

/// Several [`AclTarget`]s matched at once: the ids and exact sources they name looked up, the rest compared one by
/// one, so a list of thousands of exact sources costs a lookup per episode rather than a comparison per target.
pub(crate) struct Targets<'a> {
    ids: HashSet<&'a str>,
    sources: HashSet<&'a str>,
    rest: Vec<&'a AclTarget>,
}

impl<'a> Targets<'a> {
    pub(crate) fn new(targets: &'a [AclTarget]) -> Self {
        let mut t = Targets {
            ids: HashSet::new(),
            sources: HashSet::new(),
            rest: vec![],
        };
        for target in targets {
            match target {
                AclTarget::Episode(id) => {
                    t.ids.insert(id.as_str());
                }
                AclTarget::Source(s) => {
                    t.sources.insert(s.as_str());
                }
                _ => t.rest.push(target),
            }
        }
        t
    }

    /// Whether any target names the episode `episode_id` from `source`.
    pub(crate) fn matches(&self, episode_id: &str, source: &str) -> bool {
        self.ids.contains(episode_id)
            || self.sources.contains(source)
            || self.rest.iter().any(|t| t.matches(episode_id, source))
    }

    /// Whether a target names `episode_id` by its id.
    fn names(&self, episode_id: &str) -> bool {
        self.ids.contains(episode_id)
    }

    /// Whether a target that holds only for what exists now (a prefix, a source's other versions) names it.
    fn spans(&self, episode_id: &str, source: &str) -> bool {
        self.rest.iter().any(|t| {
            matches!(
                t,
                AclTarget::SourcePrefix(_) | AclTarget::SourceExcept { .. }
            ) && t.matches(episode_id, source)
        })
    }
}

/// A fact as stored. Servers hold every row of a large scope's facts decoded (the search index's rows and the facts
/// table's, one copy shared: [`fact_rows`]), so its size is what a million rows cost: the fields that repeat across
/// rows (the subject, the predicate, the typed columns, the episodes cited, the tags, and a commit's quotes and cites)
/// are [`SharedStr`]s, one 8-byte pointer each, one allocation for equal values of a batch ([`decode_facts`]), and its
/// lists are shared slices (equal lists of a batch one allocation, an empty one none). The number, date and unit of a
/// typed value, set on a few rows in a hundred, are one boxed [`TypedValue`] (8 bytes, none when unset). That puts the
/// fact at 176 bytes, 192 with its `Arc`'s counts: exactly an allocator size class, so a field more is 32 bytes a row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fact {
    pub fact_id: FactId,
    pub entity: SharedStr,
    pub predicate: SharedStr,
    pub value: String,
    /// Valid time (D-3), microseconds since epoch; `valid_to = None` means still true.
    pub valid_from: i64,
    pub valid_to: Option<i64>,
    pub source_episodes: Arc<[SharedStr]>,
    /// The verbatim span of a source episode that supports the fact, when extraction kept one.
    pub quote: Option<SharedStr>,
    /// Typed columns, filled from the scope's schema on write (see `schema::Schema::normalize`);
    /// all None in a scope without a schema.
    pub entity_type: Option<SharedStr>,
    pub value_type: Option<SharedStr>,
    /// A number's value, a date's and a number's unit ([`Fact::value_num`], [`Fact::value_ts`], [`Fact::unit`]):
    /// None when none of them is set, so two facts with the same values compare equal however they were built.
    pub typed: Option<Box<TypedValue>>,
    /// A ref value: the id of the entity it names.
    pub value_ref: Option<SharedStr>,
    /// Where in its episode the fact comes from: the key moment it cites, as JSON of
    /// [`episode_types::Cite`] (a call's turn and offset, a message, a paragraph, a field).
    pub cite: Option<SharedStr>,
    /// How its valid time is known: `stated` (the source gives the date), `as_of_source` (true as
    /// of when the source happened) or `inferred` (resolved from a relative date such as "next week").
    pub time_basis: Option<SharedStr>,
    /// Labels a writer gives the fact (`billing`, `incident`), lower case: what search filters on (`tags`).
    pub tags: Arc<[SharedStr]>,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Fact>() <= 176);

/// What a reader reads now beside a fact ([`Store::standing_facts`]).
#[derive(Clone, Debug, Default)]
pub struct Standing {
    /// Those that say the same, each with who wrote it (the actor of its commit).
    pub same: Vec<(Fact, Option<String>)>,
    /// When the newest other value of the same entity and predicate began.
    pub other_from: Option<i64>,
}

/// The number, date and unit of a fact's typed value, read and set through [`Fact`]'s accessors. Never all unset: a
/// fact with none of them holds no box ([`Fact::typed`]).
#[derive(Clone, Debug, PartialEq)]
pub struct TypedValue {
    value_num: Option<f64>,
    /// A date or timestamp value, microseconds since the epoch.
    value_ts: Option<i64>,
    /// A number's unit (`%`, `USD`, `reps`), from the schema's predicate on a typed write.
    unit: Option<SharedStr>,
}

impl TypedValue {
    /// The box a fact holds for these: none when none is set.
    fn boxed(self) -> Option<Box<TypedValue>> {
        (self.value_num.is_some() || self.value_ts.is_some() || self.unit.is_some())
            .then(|| Box::new(self))
    }
}

/// Most tags one fact carries.
pub const MAX_TAGS: usize = 10;

/// A tag as stored: lower-case letters, digits, `_` and `-`, at most 32.
pub fn valid_tag(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 32
        && t.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// What a team lens's facts carry: `lens-<team>`. They are written into the org's scope, beside the org's own facts,
/// and read only by readers of that lens ([`Principal::with_lens`]): every other reader, the org's own included, never
/// gets one ([`Vis::allows`]). Only a lens writes one (`lens:` actors); a caller's write carrying one is refused.
pub const LENS_TAG: &str = "lens-";

/// Whether `t` is a team lens's tag ([`LENS_TAG`]).
pub fn is_lens_tag(t: &str) -> bool {
    t.starts_with(LENS_TAG)
}

/// Team `team`'s lens tag, if it makes one ([`valid_tag`]: a team name of up to 27 characters).
pub fn lens_tag(team: &str) -> Option<String> {
    let t = format!("{LENS_TAG}{team}");
    valid_tag(&t).then_some(t)
}

/// The actor of a team lens's writes (`lens:<team>/<id>@v<n>`, [`Store::commit_lens`]).
pub const LENS_ACTOR: &str = "lens:";

/// Refuses facts carrying a [`LENS_TAG`] written by anything but a lens's own write ([`Store::commit_lens`], whatever
/// the actor is named): a caller adding one would hide an org fact from the org's own readers.
fn lens_writer(facts: &[Fact]) -> Result<()> {
    if LENS_WRITE.try_with(|_| ()).is_ok() {
        return Ok(());
    }
    match facts
        .iter()
        .find_map(|f| f.tags.iter().find(|t| is_lens_tag(t)))
    {
        Some(t) => anyhow::bail!(
            "tag {t:?}: tags starting {LENS_TAG:?} are AmpUp Memory's own, written only by a team lens"
        ),
        None => Ok(()),
    }
}

impl Fact {
    /// A number value, parsed on a typed write.
    pub fn value_num(&self) -> Option<f64> {
        self.typed.as_ref().and_then(|t| t.value_num)
    }

    /// A date or timestamp value, microseconds since the epoch.
    pub fn value_ts(&self) -> Option<i64> {
        self.typed.as_ref().and_then(|t| t.value_ts)
    }

    /// A number's unit (`%`, `USD`, `reps`), from the schema's predicate on a typed write.
    pub fn unit(&self) -> Option<&SharedStr> {
        self.typed.as_ref().and_then(|t| t.unit.as_ref())
    }

    fn set_typed(&mut self, set: impl FnOnce(&mut TypedValue)) {
        let mut t = self.typed.take().map_or(
            TypedValue {
                value_num: None,
                value_ts: None,
                unit: None,
            },
            |t| *t,
        );
        set(&mut t);
        self.typed = t.boxed();
    }

    pub fn set_value_num(&mut self, v: Option<f64>) {
        self.set_typed(|t| t.value_num = v);
    }

    pub fn set_value_ts(&mut self, v: Option<i64>) {
        self.set_typed(|t| t.value_ts = v);
    }

    pub fn set_unit(&mut self, v: Option<SharedStr>) {
        self.set_typed(|t| t.unit = v);
    }

    /// Whether a team lens wrote this fact ([`LENS_TAG`]): what a reading of the org's own facts that doesn't go
    /// through [`Vis::allows`] (a summary, a share, a dream's weighing) leaves out.
    pub fn is_lens(&self) -> bool {
        self.tags.iter().any(|t| is_lens_tag(t))
    }
}

/// Whether a reader under `lenses` reads a fact tagged `tags` ([`LENS_TAG`]): one carrying no lens tag, or only
/// theirs.
fn lens_reads<S: AsRef<str>>(tags: &[S], lenses: &[Arc<str>]) -> bool {
    tags.iter()
        .map(|t| t.as_ref())
        .filter(|t| is_lens_tag(t))
        .all(|t| lenses.iter().any(|l| &**l == t))
}

/// Tags as the `tags` column holds them: `,a,b,` (each wrapped in commas, so a tag matches whole), or none.
pub fn tags_column<S: std::borrow::Borrow<str>>(tags: &[S]) -> Option<String> {
    (!tags.is_empty()).then(|| format!(",{},", tags.join(",")))
}

/// A fact's citation as JSON, when it has one.
pub fn cite_json(f: &Fact) -> Option<serde_json::Value> {
    f.cite.as_deref().and_then(|c| serde_json::from_str(c).ok())
}

/// The values `Fact::time_basis` may take.
pub const TIME_BASES: [&str; 3] = ["stated", "as_of_source", "inferred"];

impl Fact {
    /// Whether `other` says what this does, whenever each began: the same entity, predicate, value (and unit), quote
    /// and tags, from the same episodes.
    pub fn says_same(&self, other: &Fact) -> bool {
        let set = |l: &[SharedStr]| l.iter().cloned().collect::<BTreeSet<_>>();
        (&self.entity, &self.predicate, &self.value, &self.quote)
            == (&other.entity, &other.predicate, &other.value, &other.quote)
            && self.unit() == other.unit()
            && set(&self.source_episodes) == set(&other.source_episodes)
            && set(&self.tags) == set(&other.tags)
    }

    pub fn new(entity: &str, predicate: &str, value: &str) -> Self {
        Fact {
            fact_id: FactId::new_random(),
            entity: entity.into(),
            predicate: predicate.into(),
            value: value.into(),
            valid_from: now_micros(),
            valid_to: None,
            quote: None,
            ..Default::default()
        }
    }

    pub fn from_episodes(mut self, episodes: &[&Episode]) -> Self {
        self.source_episodes = episodes
            .iter()
            .map(|e| e.episode_id.as_str().into())
            .collect();
        self
    }
}

pub const MAIN: &str = "main";

#[derive(Clone)]
struct LedgerRow {
    commit_id: String,
    branch: String,
    parents: Vec<String>,
    recorded_at: i64,
}

/// Commit graph of one scope. Every commit names its parents, so what a branch sees is
/// everything reachable from its heads, as in git.
pub struct Ledger {
    rows: Vec<LedgerRow>,
    /// Its commit graph by number ([`Ledger::graph`]), worked out on first use.
    graph: std::sync::OnceLock<Arc<LedgerGraph>>,
    /// The graph of the ledger this one was appended to, and how many of this one's rows it numbers
    /// ([`Store::ledger_held`]): its graph is that one with the rows appended since, not all of them numbered again.
    base: Mutex<Option<(Arc<LedgerGraph>, usize)>>,
    /// What main sees in it ([`Ledger::main_visible`]), worked out on first use: a commit's owner check asks for it
    /// several times (each governance fold, then the check itself), each a walk of every row.
    main: std::sync::OnceLock<Arc<HashSet<String>>>,
    /// Its rows' digest ([`Ledger::fingerprint`]), worked out on first use: a sort and hash of every row, asked at
    /// each attempt of a commit's compare-and-set, where the ledger held is the same one until the scope's moves.
    print: std::sync::OnceLock<[u8; 32]>,
}

/// A ledger's commit graph with each commit numbered ([`Ledger::graph`]): a walk of a branch's history over it copies
/// and hashes no commit id, and each branch's heads are worked out once, not on every ask. A list of proposals walks
/// main's history once per proposal (what it reaches, what it reached when proposed): on a busy memory that is
/// hundreds of thousands of commits each, every time the list is worked out.
#[derive(Clone)]
pub(crate) struct LedgerGraph {
    /// Each commit the ledger names (a row's, or only a row's parent), numbered.
    num: HashMap<Arc<str>, u32>,
    names: Vec<Arc<str>>,
    /// Each commit's parents, as its last row names them (as [`Ledger::reachable`] reads them): none for a commit
    /// only named as a parent.
    parents: Vec<Vec<u32>>,
    /// Each branch's heads, as [`Ledger::heads`] has them.
    heads: HashMap<String, Vec<String>>,
    /// What each branch's rows name as parents: a row on it whose commit none of them names is a head.
    named: HashMap<String, HashSet<u32>>,
}

/// What a walk of a [`LedgerGraph`] reached ([`Ledger::reach`]): [`Ledger::reachable`] as numbers, with the commits it
/// set out from that the ledger doesn't name.
pub(crate) struct Reach {
    bits: Vec<u64>,
    unnamed: HashSet<String>,
}

impl LedgerGraph {
    fn of(rows: &[LedgerRow]) -> Self {
        let mut g = LedgerGraph {
            num: HashMap::with_capacity(rows.len()),
            names: Vec::with_capacity(rows.len()),
            parents: Vec::with_capacity(rows.len()),
            heads: HashMap::new(),
            named: HashMap::new(),
        };
        g.extend(rows);
        g
    }

    /// Adds `rows`, appended after the rows it numbers: numbered as a graph of all of them is, commits in the order
    /// their rows first name them.
    fn extend(&mut self, rows: &[LedgerRow]) {
        let mut row_num = Vec::with_capacity(rows.len());
        for r in rows {
            let n = self.intern(&r.commit_id);
            let ps: Vec<u32> = r.parents.iter().map(|p| self.intern(p)).collect();
            match self.named.get_mut(r.branch.as_str()) {
                Some(named) => named.extend(ps.iter().copied()),
                None => {
                    self.named
                        .insert(r.branch.clone(), ps.iter().copied().collect());
                }
            }
            self.parents[n as usize] = ps;
            row_num.push(n);
        }
        // A branch's heads: those it had that the new rows don't name, then the new rows none names.
        let LedgerGraph {
            num, heads, named, ..
        } = self;
        for b in rows
            .iter()
            .map(|r| r.branch.as_str())
            .collect::<HashSet<_>>()
        {
            if let Some(h) = heads.get_mut(b) {
                h.retain(|id| !named[b].contains(&num[id.as_str()]));
            }
        }
        for (r, n) in rows.iter().zip(row_num) {
            if !heads.contains_key(r.branch.as_str()) {
                heads.insert(r.branch.clone(), vec![]);
            }
            if !named[r.branch.as_str()].contains(&n) {
                heads
                    .get_mut(r.branch.as_str())
                    .expect("inserted")
                    .push(r.commit_id.clone());
            }
        }
    }

    fn intern(&mut self, id: &str) -> u32 {
        if let Some(n) = self.num.get(id) {
            return *n;
        }
        let n = self.names.len() as u32;
        let id: Arc<str> = Arc::from(id);
        self.num.insert(id.clone(), n);
        self.names.push(id);
        self.parents.push(vec![]);
        n
    }

    /// The commit's number, if the ledger names it.
    pub(crate) fn number(&self, id: &str) -> Option<u32> {
        self.num.get(id).copied()
    }

    /// The numbered commits among `ids`, as a [`Reach`] (the rest kept by id): one lookup each, for a set asked
    /// about many times over.
    pub(crate) fn of_ids<'a>(&self, ids: impl IntoIterator<Item = &'a String>) -> Reach {
        let mut out = Reach::empty(self.names.len());
        for id in ids {
            match self.number(id) {
                Some(n) => {
                    out.insert(n);
                }
                None => {
                    out.unnamed.insert(id.clone());
                }
            }
        }
        out
    }

    fn reach(&self, from: &[String]) -> Reach {
        let mut out = Reach::empty(self.names.len());
        let mut stack = vec![];
        for id in from {
            match self.number(id) {
                Some(n) => stack.push(n),
                None => {
                    out.unnamed.insert(id.clone());
                }
            }
        }
        while let Some(n) = stack.pop() {
            // Merges make diamonds: a commit is walked past once.
            if !out.insert(n) {
                continue;
            }
            stack.extend(
                self.parents[n as usize]
                    .iter()
                    .copied()
                    .filter(|p| !out.has(*p)),
            );
        }
        out
    }
}

impl Reach {
    fn empty(names: usize) -> Self {
        Reach {
            bits: vec![0; names.div_ceil(64)],
            unnamed: HashSet::new(),
        }
    }

    /// Whether commit number `n` was reached.
    pub(crate) fn has(&self, n: u32) -> bool {
        self.bits[(n / 64) as usize] & (1 << (n % 64)) != 0
    }

    fn insert(&mut self, n: u32) -> bool {
        let (word, bit) = ((n / 64) as usize, 1u64 << (n % 64));
        let new = self.bits[word] & bit == 0;
        self.bits[word] |= bit;
        new
    }

    /// Whether `id` was reached, in `graph` (the one walked).
    pub(crate) fn contains(&self, graph: &LedgerGraph, id: &str) -> bool {
        match graph.number(id) {
            Some(n) => self.has(n),
            None => self.unnamed.contains(id),
        }
    }

    /// The commits reached and not in `other` (of the same graph).
    pub(crate) fn without<'a>(
        &'a self,
        graph: &'a LedgerGraph,
        other: &'a Reach,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.bits
            .iter()
            .zip(&other.bits)
            .enumerate()
            .flat_map(|(w, (a, b))| {
                let mut left = a & !b;
                std::iter::from_fn(move || {
                    (left != 0).then(|| {
                        let bit = left.trailing_zeros();
                        left &= left - 1;
                        w as u32 * 64 + bit
                    })
                })
            })
            .map(|n| &*graph.names[n as usize])
            .chain(
                self.unnamed
                    .iter()
                    .filter(|id| !other.unnamed.contains(*id))
                    .map(String::as_str),
            )
    }

    /// Every commit reached.
    pub(crate) fn ids<'a>(&'a self, graph: &'a LedgerGraph) -> impl Iterator<Item = &'a str> + 'a {
        self.bits
            .iter()
            .enumerate()
            .flat_map(|(w, a)| {
                let mut left = *a;
                std::iter::from_fn(move || {
                    (left != 0).then(|| {
                        let bit = left.trailing_zeros();
                        left &= left - 1;
                        w as u32 * 64 + bit
                    })
                })
            })
            .map(|n| &*graph.names[n as usize])
            .chain(self.unnamed.iter().map(String::as_str))
    }
}

impl Ledger {
    /// Commits on `branch` that no other commit on `branch` names as a parent.
    /// Concurrent writers can leave several heads; readers see all of them (no lost commits).
    // ponytail: forks stay forked until the next commit names every head as a parent; a
    // strictly linear ledger needs a conditional append (M7 check=concurrent-commits).
    pub fn heads(&self, branch: &str) -> Vec<String> {
        // The graph of the ledger this one was appended to, once worked out, only needs the new rows: every commit
        // asks, on each attempt of its compare-and-set.
        let kept = self.graph.get().is_some() || self.base.lock().unwrap().is_some();
        if kept {
            let g = self.graph();
            let heads = g.heads.get(branch).cloned().unwrap_or_default();
            if governance::governance_oracle() {
                assert_eq!(
                    heads,
                    self.heads_scanned(branch),
                    "governance oracle: heads of {branch}"
                );
            }
            return heads;
        }
        self.heads_scanned(branch)
    }

    /// The heads `branch` had at `t` (µs): of its commits recorded by then, those none of them names as a parent.
    /// Sorted; empty before the branch's first commit.
    pub fn heads_at(&self, branch: &str, t: i64) -> Vec<String> {
        running::cpu(self.big(), || {
            let then = || {
                self.rows
                    .iter()
                    .filter(|r| r.branch == branch && r.recorded_at <= t)
            };
            let named: HashSet<&str> = then()
                .flat_map(|r| r.parents.iter().map(String::as_str))
                .collect();
            let mut heads: Vec<String> = then()
                .filter(|r| !named.contains(r.commit_id.as_str()))
                .map(|r| r.commit_id.clone())
                .collect();
            heads.sort();
            heads.dedup();
            heads
        })
    }

    /// [`Ledger::heads`], from a pass over every row.
    fn heads_scanned(&self, branch: &str) -> Vec<String> {
        // A pass over every row: off the async workers on a large ledger ([`running::cpu`]).
        running::cpu(self.big(), || {
            let on_branch = || self.rows.iter().filter(|r| r.branch == branch);
            let named: HashSet<&str> = on_branch()
                .flat_map(|r| r.parents.iter().map(String::as_str))
                .collect();
            on_branch()
                .filter(|r| !named.contains(r.commit_id.as_str()))
                .map(|r| r.commit_id.clone())
                .collect()
        })
    }

    /// Whether a pass over every row is long enough to keep off the async workers ([`running::cpu`]).
    fn big(&self) -> bool {
        self.rows.len() >= running::CPU_ROWS
    }

    pub(crate) fn reachable(&self, from: &[String]) -> HashSet<String> {
        running::cpu(self.big(), || {
            let parents: HashMap<&str, &[String]> = self
                .rows
                .iter()
                .map(|r| (r.commit_id.as_str(), r.parents.as_slice()))
                .collect();
            let mut seen = HashSet::new();
            let mut stack: Vec<String> = from.to_vec();
            while let Some(c) = stack.pop() {
                // Merges make diamonds; visiting a commit twice would make this exponential.
                if !seen.insert(c.clone()) {
                    continue;
                }
                if let Some(ps) = parents.get(c.as_str()) {
                    stack.extend(ps.iter().filter(|p| !seen.contains(*p)).cloned());
                }
            }
            seen
        })
    }

    /// The commit graph by number, worked out on first use and kept with the ledger: once it is, each branch's heads
    /// are read from it.
    pub(crate) fn graph(&self) -> &LedgerGraph {
        self.graph.get_or_init(|| {
            let Some((base, from)) = self.base.lock().unwrap().take() else {
                return Arc::new(running::cpu(self.big(), || LedgerGraph::of(&self.rows)));
            };
            // The ledger it was appended to is let go of by now, as a rule: its graph is taken, not copied.
            let g = running::cpu(self.big(), || {
                let mut g = Arc::try_unwrap(base).unwrap_or_else(|g| (*g).clone());
                g.extend(&self.rows[from..]);
                g
            });
            if governance::governance_oracle() {
                let full = LedgerGraph::of(&self.rows);
                assert!(
                    g.names == full.names && g.parents == full.parents && g.heads == full.heads,
                    "governance oracle: the commit graph carried across appends differs from one worked out anew"
                );
            }
            Arc::new(g)
        })
    }

    /// [`Ledger::reachable`] as a walk of [`Ledger::graph`].
    pub(crate) fn reach(&self, from: &[String]) -> Reach {
        self.graph().reach(from)
    }

    fn visible(&self, branch: &str) -> HashSet<String> {
        self.reachable(&self.heads(branch))
    }

    /// [`Ledger::visible`] of main, walked once for this ledger.
    pub(crate) fn main_visible(&self) -> Arc<HashSet<String>> {
        self.main
            .get_or_init(|| Arc::new(self.visible(MAIN)))
            .clone()
    }

    /// Keep `visible`, what main sees in this ledger as walked for its readers, for its commits' owner checks too, and
    /// take its digest ([`Ledger::fingerprint`]).
    pub(crate) fn take_check(&self, visible: Arc<HashSet<String>>) {
        let _ = self.main.set(visible);
        running::cpu(self.rows.len() >= running::CPU_ROWS, || self.fingerprint());
    }

    /// `seen`, what main saw in a ledger, made what main sees once `added` rows are appended to it. False when a row
    /// isn't a plain commit on what main saw (a merge bringing in another branch's commits, a row for a commit main
    /// already reached, two rows for one commit): only a full walk tells what main sees then.
    fn extend_main_visible(seen: &mut HashSet<String>, added: &[LedgerRow]) -> bool {
        let ids: HashSet<&str> = added.iter().map(|r| r.commit_id.as_str()).collect();
        if ids.len() < added.len() {
            return false;
        }
        // A table's new files come in no set order; a commit is recorded after its parents.
        let mut added: Vec<&LedgerRow> = added.iter().collect();
        added.sort_by_key(|r| r.recorded_at);
        for r in added {
            if seen.contains(&r.commit_id) {
                return false;
            }
            if r.branch == MAIN {
                if !r.parents.iter().all(|p| seen.contains(p)) {
                    return false;
                }
                seen.insert(r.commit_id.clone());
            }
        }
        true
    }

    /// Each commit's ledger time: past its parents', so a commit is always later than what it was made on.
    fn times(&self) -> HashMap<&str, i64> {
        self.rows
            .iter()
            .map(|r| (r.commit_id.as_str(), r.recorded_at))
            .collect()
    }

    /// The parents of a branch's creation row: main's heads when it was created.
    fn base(&self, branch: &str) -> Option<Vec<String>> {
        let ids: HashSet<&str> = self
            .rows
            .iter()
            .filter(|r| r.branch == branch)
            .map(|r| r.commit_id.as_str())
            .collect();
        self.rows
            .iter()
            .find(|r| r.branch == branch && !r.parents.iter().any(|p| ids.contains(p.as_str())))
            .map(|r| r.parents.clone())
    }
}

/// Logs a read that waited on the catalog for a second or more: why it waited ([`Store::rows`]), how long for the
/// reader ahead of it (`waited`), and how long its own load took, if it made one.
fn slow_table_read(key: &str, why: &str, waited: Duration, loaded: Option<Duration>) {
    let total = waited + loaded.unwrap_or_default();
    if total < Duration::from_secs(1) {
        return;
    }
    eprintln!(
        "slow table read: {key} in {} ms ({why}; {} ms waiting for the load ahead, {})",
        total.as_millis(),
        waited.as_millis(),
        match loaded {
            Some(l) => format!("{} ms loading", l.as_millis()),
            None => "served what it loaded".into(),
        }
    );
}

/// A table as last read: its metadata and decoded rows, kept per data file so a new
/// snapshot only costs reading the files it added.
#[derive(Clone)]
pub struct Snapshot {
    table: Table,
    pub rows: Arc<Vec<RecordBatch>>,
}

impl Snapshot {
    /// The sequence number of the table snapshot these rows are (0 for none): a later one is a later snapshot.
    pub fn sequence_number(&self) -> i64 {
        self.table
            .metadata()
            .current_snapshot()
            .map_or(0, |s| s.sequence_number())
    }
}

#[derive(Clone)]
struct CacheEntry {
    snap: Snapshot,
    /// None once our own write made the entry stale.
    fetched: Option<Instant>,
    snapshot_id: Option<i64>,
    schema_id: i32,
    /// Bumped by each own-write invalidation, so a refresh that started before the write
    /// cannot mark its older rows fresh.
    generation: u64,
    /// When the load that read these rows began: none for those an own write left ([`Store::wrote`]).
    began: Option<Instant>,
    loaded: Instant,
    files: HashMap<String, Arc<Vec<RecordBatch>>>,
    planned: Planned,
    /// The batches of `files` a reader decoded, by their first column's address ([`resident`]): kept with the
    /// batches, so they go with them.
    decoded: resident::Decodes,
}

/// What a cached snapshot's files were planned from, beyond their rows: the manifests its manifest list names,
/// and one of its scan tasks, whose table-wide fields (schema, projection, name mapping) a task for a file
/// appended later copies. With them the next refresh reads only the manifests appended since, not every
/// manifest the table has (one per commit, so a full plan grows with every write).
#[derive(Clone, Default)]
struct Planned {
    manifests: Arc<HashSet<String>>,
    pub(crate) template: Option<FileScanTask>,
}

/// When a shared read began, and what it read or why it failed ([`Store::side_rows_shared`]). The rows are the cache's:
/// not kept from being evicted here.
type SharedRead = (Instant, Result<std::sync::Weak<Vec<RecordBatch>>, String>);

#[derive(Default)]
struct Cache {
    entries: Mutex<HashMap<String, CacheEntry>>,
    /// Per table (`<ns>.<name>`): bumped by each own-write invalidation, never removed, so a load that began
    /// before a write can't be cached as fresh after it, even when the table's entry was dropped meanwhile.
    generations: Mutex<HashMap<String, u64>>,
    /// Per namespace: when it was last read, on [`Cache::clock`] (the cache budget evicts the least recent).
    used: Mutex<HashMap<String, u64>>,
    clock: std::sync::atomic::AtomicU64,
    refreshing: Mutex<HashSet<String>>,
    /// Told each time a background refresh of a facts plan ends ([`Store::facts_replanned`]).
    replanned: tokio::sync::Notify,
    /// Per namespace: the org's [`directory::Org::since`] what is cached of it was read under ([`Store::touch`]).
    orgs: Mutex<HashMap<String, Option<i64>>>,
    /// Per table: held by the reader doing a blocking refresh, so readers that arrive meanwhile wait for
    /// its rows instead of each asking the catalog.
    loading: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Per table: the last shared read of it, held by whoever makes the next ([`Store::side_rows_shared`]).
    shared: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<SharedRead>>>>>,
    /// Per scope: its ledger as last read from the cached ledger table ([`Store::ledger_held`]).
    ledgers: Mutex<HashMap<String, HeldLedger>>,
    /// Per scope: its facts table's rows decoded, shared by the reads of every fact ([`fact_rows`]).
    facts: fact_rows::Held,
}

/// A scope's [`Ledger`], read from one cached snapshot of the ledger table (its rows held, so their batches' addresses
/// are never reused while this is kept), with what was worked out from it since.
struct HeldLedger {
    rows: Arc<Vec<RecordBatch>>,
    /// The [`Store::ledger_since`] it was read with: a team purged or made again reads it again.
    since: i64,
    ledger: Arc<Ledger>,
    /// What main sees in it ([`Ledger::visible`]), once a fold asked ([`Store::main_visible_held`]).
    visible: Option<Arc<HashSet<String>>>,
    /// The last fold of the governance table over the scope's ledger ([`Store::governed_held`]), carried from the
    /// ledger before this one: it holds while the governance rows and those of them main sees are the same.
    governed: Option<Arc<governance::Governed>>,
    /// Whether `governed` was found to hold for this ledger: then only the governance rows are compared.
    governed_here: bool,
}

/// What the memory log sizes of a held ledger: its rows and the governance rows its fold was read with, the
/// ledger, main's view of it and its fold's bytes.
type HeldLedgerParts = (
    Vec<RecordBatch>,
    Arc<Ledger>,
    Option<Arc<HashSet<String>>>,
    usize,
);

/// The bytes a set of commit ids takes, about: every 20th id sized, and each entry's own room.
fn id_set_bytes(set: &HashSet<String>) -> usize {
    let (mut n, mut bytes) = (0, 0);
    for id in set.iter().step_by(20) {
        n += 1;
        bytes += id.len();
    }
    set.len() * (bytes.checked_div(n).unwrap_or(0) + 40)
}

impl Ledger {
    /// The bytes this ledger's decoded rows and what was worked out from them take, about, for the memory log: every
    /// 20th row sized, the commit graph and main's view once each (a graph shared with another ledger, by address in
    /// `seen`, counts once).
    fn approx_bytes(&self, seen: &mut HashSet<usize>) -> usize {
        let (mut n, mut sampled) = (0, 0);
        for r in self.rows.iter().step_by(20) {
            n += 1;
            sampled += r.commit_id.len()
                + r.branch.len()
                + r.parents.iter().map(|p| p.len() + 24).sum::<usize>();
        }
        let rows = self.rows.len()
            * (std::mem::size_of::<LedgerRow>() + sampled.checked_div(n).unwrap_or(0));
        let base = self.base.lock().unwrap().as_ref().map(|(g, _)| g.clone());
        let graphs = self.graph.get().cloned().into_iter().chain(base);
        let mut graph = 0;
        for g in graphs {
            if !seen.insert(Arc::as_ptr(&g) as *const () as usize) {
                continue;
            }
            // Each name once (an `Arc<str>` in `names` and the map's key), its number, its parents.
            let names: usize = g.names.iter().step_by(20).map(|s| s.len()).sum::<usize>() * 20;
            graph += names
                + g.names.len() * 64
                + g.parents.iter().map(|p| p.len() * 4 + 24).sum::<usize>()
                + g.named.values().map(|s| s.len() * 8 + 48).sum::<usize>()
                + g.heads
                    .values()
                    .flatten()
                    .map(|h| h.len() + 24)
                    .sum::<usize>();
        }
        let main = self.main.get().map_or(0, |m| {
            match seen.insert(Arc::as_ptr(m) as *const () as usize) {
                true => id_set_bytes(m),
                false => 0,
            }
        });
        rows + graph + main
    }
}

impl Cache {
    fn loading(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.loading
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_default()
            .clone()
    }
}

/// The capacity of the Arrow buffers under `batches` not already in `seen` (by address), so buffers shared
/// between batches (a slice, a snapshot over its files) count once. Adds what it counts to `seen`.
pub fn distinct_bytes<'a>(
    batches: impl Iterator<Item = &'a RecordBatch>,
    seen: &mut HashSet<usize>,
) -> usize {
    batches
        .flat_map(|b| b.columns().iter())
        .map(|c| distinct_array_bytes(c, seen))
        .sum()
}

/// [`distinct_bytes`] of one column.
fn distinct_array_bytes(c: &ArrayRef, seen: &mut HashSet<usize>) -> usize {
    fn walk(d: &arrow_data::ArrayData, seen: &mut HashSet<usize>) -> usize {
        let mut n = 0;
        let nulls = d.nulls().map(|b| b.buffer());
        for b in d.buffers().iter().chain(nulls) {
            if seen.insert(b.data_ptr().as_ptr() as usize) {
                n += b.capacity();
            }
        }
        n + d.child_data().iter().map(|c| walk(c, seen)).sum::<usize>()
    }
    walk(&c.to_data(), seen)
}

/// The cached tables' distinct Arrow bytes, each table's own (`<ns>.<name>`, with its rows), walking every buffer
/// once ([`distinct_bytes`], sharing `seen`), and, as a line of its own for the memory log, the tables by size with
/// their largest columns: printed when the total moves by a tenth or more since it was last printed, so what the
/// `tables` figure is made of is in the log without repeating it every minute.
fn tables_breakdown(
    tables: &[(String, Vec<RecordBatch>)],
    seen: &mut HashSet<usize>,
) -> (Vec<(String, usize)>, Option<String>) {
    static LAST: Mutex<usize> = Mutex::new(0);
    /// A table's key, bytes, rows and bytes by column, largest first.
    type Sized<'a> = (&'a str, usize, usize, Vec<(String, usize)>);
    let mut by: Vec<Sized> = tables
        .iter()
        .map(|(key, batches)| {
            let mut cols: HashMap<String, usize> = HashMap::new();
            // A snapshot's rows share its files' batches: each batch's rows counted once.
            let mut rows = HashSet::new();
            let mut n = 0;
            for b in batches {
                if b.num_columns() > 0
                    && rows.insert(Arc::as_ptr(b.column(0)) as *const () as usize)
                {
                    n += b.num_rows();
                }
                for (f, c) in b.schema().fields().iter().zip(b.columns()) {
                    *cols.entry(f.name().clone()).or_default() += distinct_array_bytes(c, seen);
                }
            }
            let total = cols.values().sum();
            let mut cols: Vec<(String, usize)> = cols.into_iter().collect();
            cols.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
            (key.as_str(), total, n, cols)
        })
        .collect();
    by.sort_by_key(|(_, n, _, _)| std::cmp::Reverse(*n));
    let sizes = by.iter().map(|(k, n, _, _)| (k.to_string(), *n)).collect();
    let total: usize = by.iter().map(|(_, n, _, _)| n).sum();
    {
        let mut last = LAST.lock().unwrap();
        if total.abs_diff(*last) * 10 < *last || total < 1 << 20 {
            return (sizes, None);
        }
        *last = total;
    }
    let parts: Vec<String> = by
        .iter()
        .take_while(|(_, n, _, _)| *n >= 1 << 20)
        .map(|(key, n, rows, cols)| {
            let cols: Vec<String> = cols
                .iter()
                .take(5)
                .map(|(c, n)| format!("{c} {}", n >> 20))
                .collect();
            format!("{key} {} MB {rows} rows ({})", n >> 20, cols.join(", "))
        })
        .collect();
    let line = format!(
        "memory tables: {} MB in {} tables: {}",
        total >> 20,
        by.len(),
        parts.join("; ")
    );
    (sizes, Some(line))
}

/// The most decoded table rows the cache holds, in bytes: 3 GiB, or a quarter of the container's memory if that is
/// less ([`metrics::sized`]). Past it, whole scopes are dropped, least recently read first, and loaded again when
/// next read.
pub fn cache_budget() -> usize {
    settings::fixed("cache_bytes", metrics::sized(3 << 30, 0.25))
}

impl CacheEntry {
    /// Age of the metadata, ignoring own-write invalidation (the table is still a valid base).
    fn snap_age(&self) -> Duration {
        self.loaded.elapsed()
    }
}

/// What one branch may see: its committed set and the ACL of each committed episode.
pub struct Vis {
    pub committed: shared::LayeredSet<String>,
    /// Shared with the state it was made from ([`Vis::extended`]), as is every part of a state but its heads: one
    /// made from the last copies what changed (a [`shared::Layered`] part, only the entries added since its base),
    /// never what it holds as it was.
    pub acls: shared::Layered<String, Vec<String>>,
    /// The same ACLs as per-entry bitmaps over episode ordinals: who may read what, in one bit test.
    index: shared::Shared<auth::AclIndex>,
    /// Committed backfilled quotes by fact id (the latest one when a fact was backfilled again).
    quotes: shared::Shared<HashMap<FactId, String>>,
    /// The branch's schema: the latest committed one, if any.
    pub schema: Option<Arc<schema::Schema>>,
    /// Every schema committed on the branch, oldest first (the last is [`Vis::schema`]): what extraction from
    /// the schema (its `extract` section) offered at each version.
    pub schemas: Vec<Arc<schema::Schema>>,
    /// Committed closures by fact id, newest recorded first: (when it ended, the episode that
    /// shows it).
    closures: shared::Shared<HashMap<FactId, Vec<(i64, String)>>>,
    /// The committed merge records ([`MERGE_SOURCE`]): a version one closes lost a merge's conflict.
    merges: shared::Shared<HashSet<String>>,
    /// On main, the facts a person's decision approved, each with the window the approval holds
    /// ([`governance::approved_facts`]): see [`Vis::rank`].
    approved: shared::Shared<HashMap<FactId, (i64, i64)>>,
    /// The facts each fact was recorded in conflict with ([`conflicts::PREFIX`]), both ways, whoever reads: a read
    /// serves one only to a reader who may read both facts ([`conflicts::marks`]).
    conflicts: shared::Shared<HashMap<FactId, Vec<FactId>>>,
    /// Which committed episodes are versions of a document.
    documents: shared::Shared<Documents>,
    /// Each committed episode's type (`sales_call`, `slack_thread`, …), origin ([`origin::Origin::of_source`]) and
    /// who said it (a hash of [`origin::sayer`]), as its source names them.
    kinds: shared::Layered<String, (&'static str, origin::Origin, u64)>,
    /// The episodes of each type, as ordinals of `index` ([`Vis::episode_type_counts`]): made the first time a
    /// reader's counts are asked of this state, and carried into the next one with its new episodes added.
    kind_ordinals: Arc<std::sync::OnceLock<KindOrdinals>>,
    /// What was forgotten, made the first time it is asked of this state. The next one shares it, made or not, unless
    /// a forgotten episode was added, written again or taken out.
    forgotten_by: Arc<std::sync::OnceLock<shared::Counted<ForgottenBy>>>,
    /// The episodes that stated each fact again where reconcile kept no fact of theirs ([`corroboration::PREFIX`]),
    /// each with when it happened, whoever reads: a read counts one only for a reader who may read it.
    restated: shared::Shared<HashMap<FactId, Vec<(i64, String)>>>,
    /// Committed retracted episodes: deleted, superseded and not written since, or aged out. They are left out
    /// of `acls` and `index`, so no reader sees them.
    retracted: shared::Shared<HashSet<String>>,
    /// The retracted episodes only a newer version superseded, each with its source: written again, each is
    /// current again ([`retracted`]).
    superseded: shared::Shared<HashMap<String, String>>,
    /// Superseded or released episodes written again since, current again, each with the ledger time it came back.
    revived: shared::Shared<HashMap<String, i64>>,
    /// The retracted episodes a delete by prefix took without holding them back (`"hold": false`), each with its
    /// source: a purge deletes them, and written again, each is current again.
    released: shared::Shared<HashMap<String, String>>,
    /// Facts retracted by id: no reader sees them. (A withdrawn extractor's commits are left out of
    /// `committed` instead, with everything they wrote.)
    pub retracted_facts: shared::Shared<HashSet<FactId>>,
    /// What committed deletes name (`id:` or `source:` and the name).
    retraction_targets: shared::Shared<HashSet<String>>,
    /// When each deleted source was last deleted, by the ledger ([`Retracted::sources`]).
    source_deletes: shared::Shared<HashMap<String, i64>>,
    /// The sessions their authors forgot whole, whose episodes are in `retracted`: a later one goes there as it lands.
    forgotten_sessions: shared::Shared<ForgottenSessions>,
    /// The sentences people forgot ([`Store::forget_fact`]), as [`forgettable`] gives them, each with whose words
    /// they were ([`origin::sayer_id`]): no reader sees a fact quoting one, or a passage holding one, from that person.
    forgotten: shared::Shared<HashMap<u64, Vec<String>>>,
    /// The scope's retention policy. Episodes past it are in `retracted`.
    pub retention: retention::Retention,
    /// When the next kept episode ages out (microseconds): this state is stale from then on.
    fresh_until: Option<i64>,
    /// The heads this state sees from (sorted): the branch's when it was built, or those it was pinned to.
    heads: Vec<String>,
    /// Who made each committed commit (the ledger's actor): `extract:<model>` for the engine's extraction,
    /// the caller for an agent's or a script's write, an import's name.
    pub actors: shared::Layered<String, String>,
    /// Changes whenever this branch's memory loses something a reader could have read (an episode or fact
    /// retracted, forgotten or aged out, an ACL narrowed, a commit withdrawn, the retention or schema
    /// changed), and only then: new writes keep it. What is kept past new writes (a metric's answer) is
    /// kept under it, so it never outlives what it read.
    pub removals: u64,
    /// For each source with a superseded version ([`Vis::superseded`]), the ACLs of its versions readers see
    /// now, one per version however often it was written: whether the version that replaced one is readable by
    /// everyone who could read it.
    source_acls: shared::Shared<HashMap<String, Vec<Vec<String>>>>,
    /// Each superseded episode's newest ACL here: one forgotten or narrowed since the state before is a loss,
    /// though a newer version replaced it.
    replaced_acls: shared::Shared<HashMap<String, Vec<String>>>,
    /// The superseded episodes aged out: what was kept may hold their text, which retention takes away.
    replaced_aged: shared::Shared<HashSet<String>>,
    /// This scope's ledger rows when the state was built ([`ledger_print`]). The ledger is one table for every
    /// scope, so most of its new rows are other scopes' commits: while this scope's rows and its own tables
    /// are the same, the state is the same and is kept, not built again.
    ledger_print: LedgerPrint,
    /// When the tables it was built from were read: a state served while the next is built
    /// ([`Store::visibility_of`]) is never older than [`VIS_LAG_LIMIT`], and holds no write after it.
    built_at: Instant,
    /// When the full build this state was made from read its tables ([`Vis::extended`]): past
    /// [`VIS_FULL_EVERY`], main's state is built in full again, in the background ([`Store::full_build_later`]).
    full_at: Instant,
    /// Whose memory the state is of ([`Store::own_since`]) as it was built: under another, it is served to no one.
    since: OwnSince,
    /// Which build made this state ([`Vis::build`]): never the same for two states built apart.
    build: u64,
    /// The heap bytes this state holds of its own, outside its shared parts, counted while it lives
    /// ([`shared::vis_bytes`]).
    own: shared::Counted<shared::Bytes>,
}

/// From when what is under a namespace is its own ([`Store::own_since`]): the org's [`directory::Org::since`] (none
/// where the directory has no such org), and the [`Store::ledger_since`] of its rows in the shared ledger.
type OwnSince = (Option<i64>, i64);

/// How long each step of a visibility build took, in milliseconds, for the slow-build line.
type BuildSteps = Vec<(&'static str, u128)>;

/// How long main's states are made from the last one ([`Vis::extended`]) before one is built in full again. The full
/// build runs in the background while reads and writes are served states made from the last one
/// ([`Store::full_build_later`]), and is checked against the state it replaces ([`Vis::same_as`]).
const VIS_FULL_EVERY: Duration = Duration::from_secs(600);

/// Whether main's next state must be built in full before it is served: its periodic full build
/// ([`VIS_FULL_EVERY`]) didn't land in the background for as long again. With [`vis_oracle`] on, at once, as
/// every state made from the last one is checked against a full build there anyway.
fn vis_full_overdue(v: &Vis) -> bool {
    v.full_at.elapsed()
        >= match vis_oracle() {
            true => VIS_FULL_EVERY,
            false => 2 * VIS_FULL_EVERY,
        }
}

/// How long after a background full build that didn't land the next is started ([`Store::full_build_later`]).
const FULL_RETRY_AFTER: Duration = Duration::from_secs(60);

/// Clears its key's [`VisRefresh::full_running`] when dropped, however the background full build ends.
struct FullBuildDone(
    Arc<Mutex<HashMap<(String, String), VisRefresh>>>,
    (String, String),
);

impl Drop for FullBuildDone {
    fn drop(&mut self) {
        if let Some(r) = self.0.lock().unwrap().get_mut(&self.1) {
            r.full_running = false;
        }
    }
}

/// How often main's visibility state is rebuilt while writes only add memory.
fn vis_refresh_every() -> Duration {
    Duration::from_millis(settings::fixed("vis_refresh_ms", 5_000))
}

/// The oldest a lagging visibility state is served: past it a read builds the state itself, if background builds
/// keep failing.
const VIS_LAG_LIMIT: Duration = Duration::from_secs(60);

/// A lagging visibility state's background build ([`Store::refresh_vis_later`]).
#[derive(Default)]
struct VisRefresh {
    /// A build is due or running.
    scheduled: bool,
    /// The tables last found to only add memory to a state ([`Vis::only_added`]), and that state, so reads of
    /// the same tables served the same state don't look again. Tied to the state: an older build inserted since
    /// (a waiter that read the tables before a forget) must be checked anew.
    checked: Option<(VisStamp, Arc<Vis>, Arc<Added>)>,
    /// That look while it is made, or what it found, and the one past endings ([`Vis::only_added_past`]): reads of
    /// the same tables and state share one ([`Store::looked`]). Tied to both as `checked` is.
    looking: [Option<Looking>; 2],
    /// Reads served the last state since the build was asked for.
    lagged: u64,
    /// Main's periodic full build runs in the background ([`Store::full_build_later`]): one at a time.
    full_running: bool,
    /// When the last background full build that didn't land started: the next waits [`FULL_RETRY_AFTER`].
    full_tried: Option<Instant>,
}

/// One look at whether only memory was added between a state and the tables read since ([`Vis::only_added`]), shared by
/// the reads that need it at once: on a large org each is a good part of a second of CPU, and a page's reads each made
/// their own. The tables and the state are held weakly: it keeps neither alive, and none made since is taken for them.
struct Looking {
    tables: [std::sync::Weak<Vec<RecordBatch>>; 8],
    state: std::sync::Weak<Vis>,
    found: Arc<Looked>,
}

/// What a look found.
type Looked = tokio::sync::OnceCell<std::result::Result<Arc<Added>, &'static str>>;

impl VisRefresh {
    /// The look at `now` from `state`: the one under way or made, else a new one for the caller and those after it.
    /// One whose additions have begun to age out ([`Added::aged`]) is looked at again.
    fn look(&mut self, now: &VisStamp, state: &Arc<Vis>, endings: bool) -> Arc<Looked> {
        let looking = &mut self.looking[usize::from(endings)];
        if let Some(l) = &*looking
            && std::ptr::eq(l.state.as_ptr(), Arc::as_ptr(state))
            && l.tables
                .iter()
                .zip(now)
                .all(|(w, t)| std::ptr::eq(w.as_ptr(), Arc::as_ptr(t)))
            && !matches!(l.found.get(), Some(Ok(a)) if a.aged())
        {
            return l.found.clone();
        }
        let found = Arc::new(Looked::new());
        *looking = Some(Looking {
            tables: std::array::from_fn(|i| Arc::downgrade(&now[i])),
            state: Arc::downgrade(state),
            found: found.clone(),
        });
        found
    }
}

/// What was committed to main since a lagging state was built ([`Vis::only_added`]): only additions, so each
/// commit and episode here is there for readers, though the state doesn't know it.
#[derive(Default)]
pub struct Added {
    commits: HashSet<String>,
    /// Each new episode readers may read, with its ACL as a build would hold it.
    episodes: HashMap<String, Vec<String>>,
    /// When the first of `episodes` ages out (microseconds): past it, what was added is looked at again.
    fresh_until: Option<i64>,
    /// Episodes the state holds that were written again exactly as it holds them: nothing of them changed.
    rewritten: HashSet<String>,
    /// Episodes the state holds that were written again as it holds them but for their readers, by a row recorded
    /// after every row of them it holds ([`Vis::extended`] alone lets these through): each is read under its new
    /// ACL, as a build reads it. A narrower one takes memory away, so the state made counts a loss.
    reacled: HashSet<String>,
    /// The sessions forgotten since ([`Vis::extended`] alone lets these through): it hides what it holds of them.
    sessions: ForgottenSessions,
}

impl Added {
    /// Whether an episode among it has aged out by now: what was added must be looked at again.
    fn aged(&self) -> bool {
        self.fresh_until.is_some_and(|t| now_micros() >= t)
    }
}

/// The episodes the new commits retire as a newer version's ([`Vis::retirements`]), each with those commits, and
/// the earlier committed retirements of each.
#[derive(Default)]
struct Retirements {
    marks: HashMap<String, Vec<String>>,
    prior: HashMap<String, Vec<String>>,
}

/// Main's state a write is checked against ([`Store::held_state`]), with what was added since it was built and the
/// tables that holds, when it is the last state rather than one built for the tables now.
struct HeldState {
    stamp: VisStamp,
    vis: Arc<Vis>,
    added: Option<(VisStamp, Added)>,
}

/// Why [`Vis::only_added`] refuses when all that may take memory away since the state is an episode written again:
/// no side table, rewrite or merge.
const WRITTEN_AGAIN: &str = "an episode written again";
/// Why a state that lags isn't served past a session forgotten whole ([`SESSION_FORGOTTEN`]).
const SESSION_GONE: &str = "a session forgotten whole";
/// Why a state isn't extended by a row under a source a delete named that no new commit holds: a build says whether
/// the delete took it.
const UNDER_DELETED_SOURCE: &str = "an episode of a deleted source";

/// How long a store remembers an episode it committed to main ([`SentHere`]).
const SENT_HERE_FOR: Duration = Duration::from_secs(600);

/// How many episodes a store remembers committing to main at most ([`SentHere`]).
const SENT_HERE_MAX: usize = 4096;

/// The most episodes a commit may hold for [`SentHere`] to keep them: a note, a record and its echo.
const SENT_HERE_COMMIT: usize = 16;

/// The episodes this store committed to main lately, versions of a document aside, each with what its row said and
/// when: for a copy sent again while main's state can't be used ([`Store::sent_again`]). A removal made here clears
/// its scope; one made anywhere shows in the tables, which the check reads.
#[derive(Default)]
struct SentHere {
    rows: HashMap<(String, String), (RowSays, Instant)>,
}

impl SentHere {
    /// Keeps what a commit of `episodes` to `ns`'s main wrote, versions of a document aside. When full, the stale go
    /// first, then the oldest quarter, so a full map is swept once in a while, not at every commit.
    fn insert(&mut self, ns: &str, episodes: &[Episode]) {
        if self.rows.len() + episodes.len() > SENT_HERE_MAX {
            self.rows.retain(|_, (_, at)| at.elapsed() < SENT_HERE_FOR);
        }
        if self.rows.len() + episodes.len() > SENT_HERE_MAX {
            let mut ages: Vec<(Instant, (String, String))> = self
                .rows
                .iter()
                .map(|(k, (_, at))| (*at, k.clone()))
                .collect();
            ages.sort_unstable_by_key(|(at, _)| *at);
            for (_, k) in ages.into_iter().take(SENT_HERE_MAX / 4 + episodes.len()) {
                self.rows.remove(&k);
            }
        }
        let now = Instant::now();
        for e in episodes.iter().filter(|e| e.document.is_none()) {
            self.rows.insert(
                (ns.to_string(), e.episode_id.clone()),
                (RowSays::of(e), now),
            );
        }
    }

    /// Whether this store committed one of `episodes` to `ns`'s main within [`SENT_HERE_FOR`].
    fn holds_any(&self, ns: &str, episodes: &[Episode]) -> bool {
        episodes.iter().any(|e| {
            self.rows
                .get(&(ns.to_string(), e.episode_id.clone()))
                .is_some_and(|(_, at)| at.elapsed() < SENT_HERE_FOR)
        })
    }

    fn clear(&mut self, ns: &str) {
        self.rows.retain(|(of, _), _| of != ns);
    }
}

/// What [`Store::held_state`] found to check a write against.
enum Held {
    /// No state, and nothing else: none is held.
    None,
    /// A state of main.
    State(Box<HeldState>),
    /// No usable state, but these episodes this store wrote a moment ago just as they are sent again
    /// ([`Store::sent_again`]): held.
    Sent(HashSet<String>),
}

/// What main holds already of a write ([`Store::held_as_is`]).
#[derive(Default)]
pub struct HeldAsIs {
    /// The episodes main holds current, their newest row saying just what the write's would.
    pub same: HashSet<String>,
    /// For each source asked about, every episode of it current on main.
    pub current: HashMap<String, HashSet<String>>,
}

/// A visibility state with what was added since it was built ([`Store::lagging_view`]): for a read that asks
/// whether a commit or an episode exists, which the state alone would answer no for what was recorded since.
pub struct View {
    pub vis: Arc<Vis>,
    added: Arc<Added>,
}

/// A view as something worked out from it read it ([`View::id`]): its state, held without keeping it alive, and what
/// was added since the state was built.
#[derive(Clone)]
pub struct ViewId(std::sync::Weak<Vis>, Arc<Added>, Lineage);

/// What a state's reads rested on that [`Vis::removals`] doesn't vouch for, held without keeping it alive: a newer
/// version superseding an episode, a fact retracted with it, or an episode retracted that only what was added since
/// the state was built held, is no loss to the branch, yet what cited them is read no more. Each part is shared by the states made since while it stays the same ([`Vis::with_parts_of`] and
/// a state extended from the last share it), so the same allocation still held by a newer state is the proof nothing
/// in it changed.
#[derive(Clone)]
struct Lineage {
    build: u64,
    removals: u64,
    retracted: std::sync::Weak<shared::Counted<HashSet<String>>>,
    superseded: std::sync::Weak<shared::Counted<HashMap<String, String>>>,
    retracted_facts: std::sync::Weak<shared::Counted<HashSet<FactId>>>,
}

impl ViewId {
    /// Whether `view` is the view this was taken from: the same state and the same additions read since. Never for a
    /// state freed since (its memory may be another's now): this is only said of states still held.
    pub fn is(&self, view: &View) -> bool {
        self.same_state(view) && Arc::ptr_eq(&self.1, &view.added)
    }

    /// Whether `view` reads all this one did and perhaps more: the same state, with what was added since it was built
    /// only grown (every commit and episode this one knew, `view` knows). A commit or episode this one let be read,
    /// `view` does too; one it didn't may be read now. A removal is never this: it gives another state.
    pub fn grown_into(&self, view: &View) -> bool {
        self.same_state(view)
            && (Arc::ptr_eq(&self.1, &view.added)
                || (self.1.commits.is_subset(&view.added.commits)
                    && self
                        .1
                        .episodes
                        .keys()
                        .all(|e| view.added.episodes.contains_key(e))))
    }

    fn same_state(&self, view: &View) -> bool {
        self.0.upgrade().is_some_and(|v| Arc::ptr_eq(&v, &view.vis))
    }

    /// Whether `view` is of the state this view was (whatever was added since to either).
    pub fn same_state_as(&self, view: &View) -> bool {
        self.same_state(view)
    }

    /// Whether `view` reads every row this view read just as it did, and perhaps more: [`ViewId::grown_into`], or a
    /// newer state of the branch that only added to this one's. What was worked out of this view row by row (which
    /// rows a commit, an episode or a fact lets be read: the QA log's pass) then holds for `view`, but for the rows
    /// this view couldn't read, which are looked at again. Never where anything this view read went:
    /// - a state made after this one ([`Vis::build`]): a reader holding an earlier view is not given what a later one
    ///   read;
    /// - [`Vis::removals`] the same: no episode or fact the state held deleted, released, aged out or forgotten, no
    ///   ACL narrowed, no commit withdrawn, the retention and schema the same, since;
    /// - what that leaves out ([`Vis::lost_since`]): no episode retracted, no newer version superseding one, no fact
    ///   retracted, nor any brought back (the same parts, [`Lineage`]), and nothing added to this view since its
    ///   state was built gone from `view`.
    ///
    /// `Err` says why not, for the log.
    pub fn carries_into(&self, view: &View) -> std::result::Result<(), &'static str> {
        if self.grown_into(view) {
            return Ok(());
        }
        let (was, new) = (&self.2, &*view.vis);
        // A reader that took its view before the state was made again: what the newer one read is not all its own.
        if new.build <= was.build {
            return Err("an older state, or the same one read before");
        }
        if was.removals != new.removals {
            return Err("memory lost something");
        }
        fn same<T>(held: &std::sync::Weak<T>, now: &Arc<T>) -> bool {
            held.upgrade().is_some_and(|h| Arc::ptr_eq(&h, now))
        }
        // An episode retracted that only the view's additions held is no loss to `removals` either.
        if !same(&was.retracted, &new.retracted) {
            return Err("an episode retracted or brought back");
        }
        if !same(&was.superseded, &new.superseded) {
            return Err("a version superseded or brought back");
        }
        if !same(&was.retracted_facts, &new.retracted_facts) {
            return Err("a fact retracted or brought back");
        }
        let added = &*self.1;
        if !added.commits.iter().all(|c| view.is_committed(c)) {
            return Err("a commit it added withdrawn");
        }
        if added
            .episodes
            .keys()
            .any(|e| view.is_gone(e) || view.is_taken(e))
        {
            return Err("an episode it added gone");
        }
        Ok(())
    }
}

impl View {
    /// This view's identity, for what is worked out from it alone and may be used again while it is the view read.
    pub fn id(&self) -> ViewId {
        let lineage = Lineage {
            build: self.vis.build,
            removals: self.vis.removals,
            retracted: Arc::downgrade(&self.vis.retracted),
            superseded: Arc::downgrade(&self.vis.superseded),
            retracted_facts: Arc::downgrade(&self.vis.retracted_facts),
        };
        ViewId(Arc::downgrade(&self.vis), self.added.clone(), lineage)
    }

    /// Whether `commit` is on main: in the state, or committed since.
    pub fn is_committed(&self, commit: &str) -> bool {
        self.vis.committed.contains(commit) || self.added.commits.contains(commit)
    }

    /// [`Vis::is_gone`], but an episode recorded since the state was built is there.
    pub fn is_gone(&self, episode: &str) -> bool {
        !self.added.episodes.contains_key(episode) && self.vis.is_gone(episode)
    }

    /// [`Vis::is_taken`], but an episode recorded since the state was built is there.
    pub fn is_taken(&self, episode: &str) -> bool {
        !self.added.episodes.contains_key(episode) && self.vis.is_taken(episode)
    }

    /// What this view holds that `fresh`, a build of the same tables, took away ([`Vis::lost_since`]), or a commit or
    /// episode it added that `fresh` doesn't hold under the same ACL: the lagging read's promise, checked
    /// ([`vis_oracle`]).
    fn lost_in(&self, fresh: &Vis) -> Option<String> {
        if let Some(why) = fresh.lost_since(&self.vis) {
            return Some(why.to_string());
        }
        if let Some(c) = self
            .added
            .commits
            .iter()
            .find(|c| !fresh.committed.contains(*c))
        {
            return Some(format!("commit {c} added, not committed"));
        }
        self.added.episodes.iter().find_map(|(e, acl)| {
            let same = fresh.acls.get(e).is_some_and(|f| same_readers(f, acl));
            (fresh.is_gone(e) || !same)
                .then(|| format!("episode {e} added, gone or under another ACL"))
        })
    }

    /// An episode's ACL: the state's, or the one it was recorded with since.
    pub fn acl(&self, episode: &str) -> Option<&Vec<String>> {
        self.vis
            .acls
            .get(episode)
            .or_else(|| self.added.episodes.get(episode))
    }
}

tokio::task_local! {
    /// Set while a team lens writes its facts ([`Store::commit_lens`]): the one write that may carry a [`LENS_TAG`].
    static LENS_WRITE: ();
    /// Set while a visibility state is built in the background ([`Store::refresh_vis_later`]): no read waits for it.
    static VIS_BACKGROUND: ();
    /// The state each scope's reads that may lag were served in this request ([`one_state_per_request`]).
    static REQUEST_STATES: Mutex<HashMap<(String, String), (Arc<Vis>, Arc<Added>)>>;
    /// Set ([`behind_own_writes`]) while reads may be served as far behind this server's own writes as behind
    /// another's.
    static BEHIND_OWN_WRITES: bool;
    /// Set ([`lagging_past_endings`]) while reads that may lag are served main's last state past a quote, closure or
    /// decision written since. Set from inside, too, once a request is known to be a read ([`lag_past_endings_here`]).
    static PAST_ENDINGS: std::cell::Cell<bool>;
}

/// `fut`, whose reads of main that may lag ([`Store::pin_lagging`], [`Store::lagging_visibility`]) are served, when
/// `yes`, main's last state though a quote, closure or decision was written or committed since ([`ENDINGS`]), as
/// [`Store::main_lost_nothing`] checks a kept answer: none takes away what a reader may read, so the state shows
/// what they could read just before. Everything else that refuses a lagging state still does: a forget, a delete, a
/// retraction, a narrowed ACL, retention, a schema, a merge it can't place, a rewritten table, aged-out memory, an own
/// write (unless also [`behind_own_writes`]) and [`VIS_LAG_LIMIT`]. For Studio's Home, a summary that may lag such
/// writes by the time the next state is built in the background (scheduled as any lagging read schedules it), where
/// the build would otherwise keep it waiting seconds on a busy memory.
pub fn lagging_past_endings<F: std::future::Future>(
    yes: bool,
    fut: F,
) -> tokio::task::futures::TaskLocalFuture<std::cell::Cell<bool>, F> {
    PAST_ENDINGS.scope(std::cell::Cell::new(yes), fut)
}

/// Whether this task's lagging reads are served past quotes, closures and decisions ([`lagging_past_endings`]).
pub fn lags_past_endings() -> bool {
    PAST_ENDINGS.try_with(std::cell::Cell::get).unwrap_or(false)
}

/// The rest of the [`lagging_past_endings`] future this is called in (a request, once what it asks for is known to
/// only read) is served main's last state past quotes, closures and decisions written since. Outside one, nothing.
pub fn lag_past_endings_here() {
    let _ = PAST_ENDINGS.try_with(|b| b.set(true));
}

/// `fut`, whose reads are served, when `yes`, as far behind this server's own writes as they may be behind another
/// server's: a table's rows and the facts plan as held before an own write made them stale (younger than the hard
/// staleness limit), and main's last state while the next is built when what changed since only adds memory
/// ([`Vis::only_added`]); and whose state is not the request's ([`one_state_per_request`]). Only for a check of an
/// answer kept against its mark ([`losses`], moved by every removal made here when it ends, read now): what is read
/// under it may hold what an own removal took away, and nothing is worked out from it.
pub fn behind_own_writes<F: std::future::Future>(
    yes: bool,
    fut: F,
) -> tokio::task::futures::TaskLocalFuture<bool, F> {
    BEHIND_OWN_WRITES.scope(yes, fut)
}

/// Whether this task's reads may be served behind this server's own writes ([`behind_own_writes`]).
fn may_be_behind_own_writes() -> bool {
    BEHIND_OWN_WRITES.try_with(|b| *b).unwrap_or(false)
}

/// `fut`, a request: its reads of a scope that may be served the last state ([`Store::pin_lagging`],
/// [`Store::lagging_view`]) are all served the state the first of them was, as one pinned session's reads are, so
/// the request waits for a build at most once however many of its steps read the scope. A write it makes to the
/// scope ([`Store::invalidate`], a commit) ends that: its next read is served a state that holds the write.
pub async fn one_state_per_request<F: std::future::Future>(fut: F) -> F::Output {
    REQUEST_STATES.scope(Mutex::default(), fut).await
}

/// The state this request's reads of `key` were served, while it may still be: no older than [`VIS_LAG_LIMIT`]
/// and nothing in it aged out.
fn request_state(key: &(String, String)) -> Option<(Arc<Vis>, Arc<Added>)> {
    let (v, added) = REQUEST_STATES
        .try_with(|m| m.lock().unwrap().get(key).cloned())
        .ok()
        .flatten()?;
    let now = now_micros();
    (v.built_at.elapsed() < VIS_LAG_LIMIT
        && v.fresh_until.is_none_or(|t| now < t)
        && added.fresh_until.is_none_or(|t| now < t))
    .then_some((v, added))
}

/// This request wrote to `ns` (every scope, for the shared ledger): its reads of it are served a state that holds
/// the write ([`one_state_per_request`]).
fn request_wrote(ns: &str) {
    let _ = REQUEST_STATES.try_with(|m| {
        m.lock()
            .unwrap()
            .retain(|(n, _), _| ns != SYSTEM_NS && n != ns)
    });
}

/// This request wrote to `scope` from a task of its own, which [`one_state_per_request`] doesn't reach: its next read
/// of the scope is served a state that holds the write, as after a commit it made itself.
pub fn request_wrote_to(scope: &Scope) {
    request_wrote(&scope.namespace());
}

/// Held for a write to a scope: [`request_wrote`] when it begins and again when it ends, so that no read the request
/// made meanwhile stands for a state after it.
struct RequestWrites(String);

impl RequestWrites {
    fn to(scope: &Scope) -> RequestWrites {
        let ns = scope.namespace();
        request_wrote(&ns);
        RequestWrites(ns)
    }
}

impl Drop for RequestWrites {
    fn drop(&mut self) {
        request_wrote(&self.0);
    }
}

/// Whether each lagged visibility read is checked against a fresh build of the same tables, and fails if it held
/// anything that build took away (debug builds alone, so every test that drives
/// a lagged read checks it).
fn vis_oracle() -> bool {
    cfg!(debug_assertions)
}

/// Whether what main sees in a held ledger, carried from the last one ([`Store::ledger_held`]), is checked against a
/// full walk of the ledger, and the walk's served if they differ (debug builds alone, so every test that
/// reads owners after a commit checks it).
fn owners_oracle() -> bool {
    cfg!(debug_assertions)
}

/// `carried`, what main sees in `ledger` as carried from the last one, checked against a full walk: the walk's, and a
/// line and a count, if they differ.
fn checked_main_visible(ledger: &Ledger, ns: &str, carried: HashSet<String>) -> HashSet<String> {
    let walked = ledger.visible(MAIN);
    if walked == carried {
        return carried;
    }
    metrics::MAIN_VISIBLE_ORACLE_DIVERGENCE.inc();
    eprintln!(
        "owners oracle: what main sees in {ns}, carried from the last ledger, differs from a full walk ({} commits \
         carried only, {} walked only); serving the walk",
        carried.difference(&walked).count(),
        walked.difference(&carried).count()
    );
    walked
}

/// Whether two ACLs name the same readers: as sets, so a repeat in one never stands in for a reader missing from it.
fn same_readers(a: &[String], b: &[String]) -> bool {
    let (a, b): (HashSet<&String>, HashSet<&String>) = (a.iter().collect(), b.iter().collect());
    a == b
}

/// The closures table's place in a [`VisStamp`].
const CLOSED: usize = 4;

/// Why a lagging state isn't served ([`Vis::only_added`]), by the side table written since it was built.
const SIDE_WRITTEN: [&str; 6] = [
    "a quote written",
    "a schema written",
    "a closure written",
    "a retraction written",
    "a retention written",
    "a decision written",
];
const SIDE_COMMITTED: [&str; 6] = [
    "a quote committed",
    "a schema committed",
    "a closure committed",
    "a retraction committed",
    "a retention committed",
    "a decision committed",
];

/// The side tables (by their place in a [`VisStamp`]) whose rows take away nothing a reader may read: quotes,
/// closures and decisions. A closure ends a fact's validity, a decision picks which approved value a read serves,
/// a quote adds a source's words (a forget's quote aside: its commit is told by its actor, [`FORGET_ACTOR`]).
const ENDINGS: [usize; 3] = [2, 4, 7];

/// A batch's identity: its first column, shared by every read of the same data file.
fn batch_id(b: &RecordBatch) -> usize {
    Arc::as_ptr(b.column(0)) as *const () as usize
}

/// The batches of `now` that `was` didn't have, or none when one of `was` is gone (the table rewritten).
fn added_batches<'a>(was: &[RecordBatch], now: &'a [RecordBatch]) -> Option<Vec<&'a RecordBatch>> {
    let now_ids: HashSet<usize> = now.iter().map(batch_id).collect();
    if !was.iter().all(|b| now_ids.contains(&batch_id(b))) {
        return None;
    }
    let was_ids: HashSet<usize> = was.iter().map(batch_id).collect();
    Some(
        now.iter()
            .filter(|b| !was_ids.contains(&batch_id(b)))
            .collect(),
    )
}

/// `now`, the ledger as read after a compaction or a reload, told as `was` and the rows added since, so the state built
/// from `was` can be made up to it ([`Vis::extended`]). None when a row of `was` is gone or says anything else, whatever
/// took it: a build in full reads what is left.
///
/// Rows are matched by value and wherever they lie: a compaction writes them to other files, the cache holds a table's
/// files in no order (a build reads them in none), and holds a text column of a file read from storage coded and one
/// of a row just appended as stored ([`coded`]). Batches both hold are not compared. On the build's blocking thread.
fn ledger_with_rows(was: &[RecordBatch], now: &[RecordBatch]) -> Option<Vec<RecordBatch>> {
    let ids = |of: &[RecordBatch]| of.iter().map(batch_id).collect::<HashSet<usize>>();
    let (was_ids, now_ids) = (ids(was), ids(now));
    let gone: Vec<&RecordBatch> = was
        .iter()
        .filter(|b| !now_ids.contains(&batch_id(b)))
        .collect();
    // The rows of the batches gone, by commit, each to be found again once.
    let mut owed: HashMap<&str, Vec<(&RecordBatch, usize)>> = HashMap::new();
    for b in &gone {
        let commit = text(b, "commit_id")?;
        for i in 0..b.num_rows() {
            owed.entry(commit.value(i)).or_default().push((b, i));
        }
    }
    let mut result = was.to_vec();
    for b in now.iter().filter(|b| !was_ids.contains(&batch_id(b))) {
        let commit = text(b, "commit_id")?;
        let added: BooleanArray = (0..b.num_rows())
            .map(|i| {
                let held = owed.get_mut(commit.value(i)).and_then(|rows| {
                    let at = rows.iter().position(|(o, j)| same_row(o, *j, b, i))?;
                    Some(rows.swap_remove(at))
                });
                Some(held.is_none())
            })
            .collect();
        if added.true_count() > 0 {
            result.push(arrow_select::filter::filter_record_batch(b, &added).ok()?);
        }
    }
    owed.values().all(Vec::is_empty).then_some(result)
}

/// Whether row `i` of `a` and row `j` of `b` say the same in every column either has: a column one of them lacks
/// counts as null there, and text is the same coded or as stored.
fn same_row(a: &RecordBatch, i: usize, b: &RecordBatch, j: usize) -> bool {
    let (of_a, of_b) = (a.schema_ref().fields(), b.schema_ref().fields());
    of_a.iter()
        .chain(of_b.iter().filter(|f| of_a.find(f.name()).is_none()))
        .all(|f| {
            let of = |r: &RecordBatch, i: usize| {
                r.column_by_name(f.name())
                    .filter(|c| !c.is_null(i))
                    .cloned()
            };
            match (of(a, i), of(b, j)) {
                (None, None) => true,
                (Some(x), Some(y)) => match (Text::of(x.as_ref()), Text::of(y.as_ref())) {
                    (Some(x), Some(y)) => x.value(i) == y.value(j),
                    (None, None) => x.slice(i, 1).to_data() == y.slice(j, 1).to_data(),
                    _ => false,
                },
                _ => false,
            }
        })
}

/// Whether a table of `stamp` is read behind the state held for `key`: it holds only batches that state was built
/// from, and fewer.
fn behind_held(
    vis: &Mutex<HashMap<(String, String), CachedVis>>,
    key: &(String, String),
    stamp: &VisStamp,
) -> bool {
    vis.lock().unwrap().get(key).is_some_and(|(held, _)| {
        held.iter()
            .zip(stamp)
            .any(|(held, read)| held.len() > read.len() && added_batches(read, held).is_some())
    })
}

/// The retractions table's place in a [`VisStamp`].
const RETRACTED: usize = 5;

/// The last word of the document that says a person forgot a whole session of theirs: beside the documents that hold
/// it (`transcripts/<app>/<session>/…`), and of the same author. From its commit on no reader sees any of them, nor what
/// reaches the session later: that one commit is the whole forget, with nothing left to do after it.
pub const SESSION_FORGOTTEN: &str = "/t0000000000";
const SESSION_DOCUMENTS: &str = "transcripts/";

/// An episode's last change ([`Store::episodes_changed`]): who committed it, under what source its row is, and when (µs).
pub struct Changed {
    pub actor: String,
    pub source: String,
    pub at: i64,
}

/// The conversation logged session `id` ran in, as its records name it: `transcripts/<app>/<session>`, what the documents
/// of its transcript start with. The app is its `harness` (an automated run's `claude-code:sdk` is `claude-code`'s),
/// left empty where the session names none; the session is the `thread` the harness calls the conversation by, else the
/// name the session was opened by (`<name>.<12 hex digits>`, `memstore::sessions`). None where neither says.
pub fn conversation_of(harness: Option<&str>, thread: Option<&str>, id: &str) -> Option<String> {
    let app = harness.and_then(|h| h.split(':').next());
    let app = app.filter(|a| *a != "named").unwrap_or_default();
    let session = thread
        .filter(|t| !t.is_empty())
        .or_else(|| named_session(id))?;
    Some(format!("{SESSION_DOCUMENTS}{app}/{session}"))
}

/// The app a session deleted by its id is marked forgotten under ([`deleted_session`]): no harness's name.
pub const DELETED_APP: &str = "deleted";

/// What a delete of logged session `id` by its id marks forgotten (`session_delete`): the session itself, whatever
/// conversation it ran in or none, so one a client opened with no `thread` stays deleted when the client sends more of
/// it, and a purge takes its row.
pub fn deleted_session(id: &str) -> String {
    format!("{SESSION_DOCUMENTS}{DELETED_APP}/{id}")
}

/// The name session `id` was opened by, where its person named it (`<name>.<hash of who>`). None for one the server
/// gave.
pub fn named_session(id: &str) -> Option<&str> {
    let (name, hash) = id.rsplit_once('.')?;
    (hash.len() == 12 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(name)
}

/// Whether `author` forgot `conversation` ([`conversation_of`]) whole. One that names no app is any app's of that id.
fn forgot(sessions: &ForgottenSessions, conversation: &str, author: &str) -> bool {
    forgotten_as(sessions, conversation, author).is_some()
}

/// The forgotten conversation of `author`'s that `conversation` is ([`forgot`]), as `sessions` names it.
fn forgotten_as<'a>(
    sessions: &'a ForgottenSessions,
    conversation: &str,
    author: &str,
) -> Option<&'a str> {
    let theirs = |by: &HashSet<String>| by.contains(&directory::user_id(author));
    let (app, session) = conversation.rsplit_once('/')?;
    let of = sessions.get(session)?;
    // Forgotten by someone else alone, it says nothing of theirs.
    if let Some((of, by)) = of.get_key_value(conversation)
        && theirs(by)
    {
        return Some(of);
    }
    if app != SESSION_DOCUMENTS {
        return None;
    }
    of.iter()
        .find(|(_, by)| theirs(by))
        .map(|(k, _)| k.as_str())
}

/// Row `i`'s document.
fn document(b: &RecordBatch, i: usize) -> Option<&str> {
    let c = text_of(b, "document")?;
    (!c.is_null(i)).then(|| c.value(i))
}

/// The conversation row `i` is a record of: the one it names, else the one its document is a transcript of. None for
/// what says one was forgotten, which no one reads anyway.
fn conversation(b: &RecordBatch, i: usize) -> Option<&str> {
    let named = text_of(b, "conversation").filter(|c| !c.is_null(i));
    match named {
        Some(c) => Some(c.value(i)),
        None => {
            let d = document(b, i)?;
            let of_transcript = d.starts_with(SESSION_DOCUMENTS) && !d.ends_with(SESSION_FORGOTTEN);
            Some(d.rsplit_once('/').filter(|_| of_transcript)?.0)
        }
    }
}

/// Whether `document` says a session was forgotten ([`SESSION_FORGOTTEN`]).
fn forgets_session(document: &str) -> bool {
    document.starts_with(SESSION_DOCUMENTS) && document.ends_with(SESSION_FORGOTTEN)
}

/// How the id ends of the log entry that says a session's person asked that nothing they said be kept: after the
/// session's own, which has no colon.
pub const SAYS_NONE_KEPT: &str = ":none-kept";

/// Whether a row of `document` from `source` says `author` forgot `conversation` ([`conversation_of`]) whole.
pub fn forgets_conversation(
    document: &str,
    source: &str,
    conversation: &str,
    author: &str,
) -> bool {
    let of = document.strip_suffix(SESSION_FORGOTTEN);
    let by = transcript_source(source).map(|(by, _)| by);
    let (Some(of), Some(by)) = (of.filter(|_| forgets_session(document)), by) else {
        return false;
    };
    let mut said = ForgottenSessions::new();
    forget_session(&mut said, of, directory::user_id(by));
    forgot(&said, conversation, author)
}

/// Of `b`'s rows, those that say a session was forgotten: they outlive a purge, whatever it was asked to take and
/// however old they are, as a delete's own rows do, so that nothing of the session is read however late it lands.
/// Erasing the person takes them.
pub(crate) fn session_markers(b: &RecordBatch) -> HashSet<&str> {
    let (id, source) = (string_column(b, "episode_id"), string_column(b, "source"));
    (0..b.num_rows())
        .filter(|&i| marks_forgotten(document(b, i), source.value(i)))
        .map(|i| id.value(i))
        .collect()
}

/// Whether a row of `document` from `source` is what says its author forgot a session.
fn marks_forgotten(document: Option<&str>, source: &str) -> bool {
    document.is_some_and(forgets_session) && transcript_source(source).is_some()
}

/// The sessions their authors forgot whole ([`SESSION_FORGOTTEN`]): by the session's own id, under each name it has
/// (`transcripts/<app>/<session>`), who did. A record that names no app is looked for by the id alone, so however many
/// were forgotten, each record costs one look.
type ForgottenSessions = HashMap<String, BTreeMap<String, HashSet<String>>>;

/// Keep in `sessions` that `author` (an id) forgot `session` (`transcripts/<app>/<session>`).
fn forget_session(sessions: &mut ForgottenSessions, session: &str, author: String) {
    let id = session.rsplit_once('/').map_or(session, |(_, id)| id);
    let of = sessions.entry(id.to_string()).or_default();
    of.entry(session.to_string()).or_default().insert(author);
}

/// Each of `sessions` with each who forgot it.
fn each_forgotten(sessions: &ForgottenSessions) -> impl Iterator<Item = (&str, &str)> {
    (sessions.values().flatten()).flat_map(|(s, by)| by.iter().map(move |a| (&**s, &**a)))
}

/// Whether `sessions` hold that `author` (an id) forgot just `session`.
fn holds_forgotten(sessions: &ForgottenSessions, session: &str, author: &str) -> bool {
    let id = session.rsplit_once('/').map_or(session, |(_, id)| id);
    let by = sessions.get(id).and_then(|of| of.get(session));
    by.is_some_and(|by| by.contains(author))
}

/// The sessions `episodes` say were forgotten, by the rows of the commits `committed` passes (with their batch).
fn forgotten_sessions<'a>(
    episodes: impl IntoIterator<Item = &'a RecordBatch>,
    committed: &dyn Fn(&RecordBatch, &str) -> bool,
) -> ForgottenSessions {
    let mut out = ForgottenSessions::new();
    for b in episodes {
        let Some(documents) = text_of(b, "document") else {
            continue;
        };
        let (commit, source) = (string_column(b, "commit_id"), string_column(b, "source"));
        for i in 0..b.num_rows() {
            let d = documents.value(i);
            if forgets_session(d)
                && committed(b, commit.value(i))
                && let Some((session, _)) = d.rsplit_once('/')
                && let Some((author, _)) = transcript_source(source.value(i))
            {
                forget_session(&mut out, session, directory::user_id(author));
            }
        }
    }
    out
}

/// Whether an episode from `source`, a record of `conversation` ([`conversation`]), is of one its author forgot, and so
/// hidden whenever it landed.
fn in_forgotten(sessions: &ForgottenSessions, conversation: Option<&str>, source: &str) -> bool {
    !sessions.is_empty()
        && conversation.is_some_and(|c| {
            own_source(source).is_some_and(|(author, _)| forgot(sessions, c, author))
        })
}

/// The episodes of `sessions` ([`in_forgotten`]).
fn of_sessions(episodes: &[RecordBatch], sessions: &ForgottenSessions) -> HashSet<String> {
    let mut out = HashSet::new();
    if sessions.is_empty() {
        return out;
    }
    for b in episodes {
        let (id, source) = (string_column(b, "episode_id"), string_column(b, "source"));
        for i in 0..b.num_rows() {
            if in_forgotten(sessions, conversation(b, i), source.value(i)) {
                out.insert(id.value(i).to_string());
            }
        }
    }
    out
}

/// The episodes of the sessions their authors forgot whole, by the commits `committed` passes.
pub(crate) fn in_forgotten_sessions(
    episodes: &[RecordBatch],
    committed: &dyn Fn(&str) -> bool,
) -> HashSet<String> {
    of_sessions(
        episodes,
        &forgotten_sessions(episodes, &|_, c| committed(c)),
    )
}

/// Every stored version of what a purge takes of sessions forgotten whole: the episodes `forgotten` of them, all of the
/// same sources, and every record of the logged `sessions` (id and asker). A version from before episodes named their
/// conversation is known by its source alone. What a note's writer was served is of no one conversation.
pub(crate) fn forgotten_versions(
    episodes: &[RecordBatch],
    forgotten: &HashSet<String>,
    sessions: &HashSet<(String, String)>,
) -> HashSet<String> {
    let rows = || {
        episodes.iter().flat_map(|b| {
            let (id, source) = (string_column(b, "episode_id"), string_column(b, "source"));
            (0..b.num_rows()).map(move |i| (id.value(i), source.value(i)))
        })
    };
    let sources: HashSet<&str> = rows()
        .filter(|(id, source)| forgotten.contains(*id) && !is_served_source(source))
        .map(|(_, source)| source)
        .collect();
    let sessions: HashSet<(&str, String)> = (sessions.iter())
        .map(|(id, asker)| (id.as_str(), directory::user_id(asker)))
        .collect();
    let of_session = |source: &str| {
        own_source(source).is_some_and(|(author, own)| {
            let id = own.strip_prefix(SESSION_SOURCE);
            let id = id.or_else(|| own.strip_prefix("session:"));
            let id = id.map(|s| s.strip_suffix(":conversation").unwrap_or(s));
            id.is_some_and(|id| sessions.contains(&(id, directory::user_id(author))))
        })
    };
    rows()
        .filter(|(_, source)| {
            sources.contains(source) || (!sessions.is_empty() && of_session(source))
        })
        .map(|(id, _)| id.to_string())
        .collect()
}

/// Whether all that the side table `now` holds past `was` is rows of commits the ledger `ledger` holds none of yet:
/// rows written ahead of their commit, which can land seconds later (a retirement waits for its owner check
/// between the two). A build reads a retraction only through the commits its ledger holds ([`retracted`],
/// [`retracted_writes`]), so a build of `now` with this ledger gives what one of `was` gives; once the commit lands
/// it is a new commit, whose rows count then ([`SIDE_COMMITTED`]). False when a row of `was` is gone (the table
/// rewritten) or a row's commit can't be read.
fn only_uncommitted_rows(was: &[RecordBatch], now: &[RecordBatch], ledger: &[RecordBatch]) -> bool {
    let Some(added) = added_batches(was, now) else {
        return false;
    };
    let commits_of = |b: &RecordBatch| {
        b.column_by_name("commit_id")
            .and_then(|c| c.as_string_opt::<i32>())
            .cloned()
    };
    let mut pending: HashSet<String> = HashSet::new();
    for b in added {
        let Some(c) = commits_of(b) else {
            return false;
        };
        for i in 0..c.len() {
            if c.is_null(i) {
                return false;
            }
            pending.insert(c.value(i).to_string());
        }
    }
    // Any scope's row counts: this one's alone would do, but a commit named anywhere isn't waited for.
    pending.is_empty()
        || ledger.iter().all(|b| {
            commits_of(b).is_some_and(|c| {
                (0..c.len()).all(|i| c.is_null(i) || !pending.contains(c.value(i)))
            })
        })
}

/// This scope's rows of the ledger, order-blind: how many, and two independent sums of their hashes.
type LedgerPrint = (usize, u64, u64);

/// [`LedgerPrint`] of `ns`'s rows in `batches`: every column of every row a state is built from.
fn ledger_print(batches: &[RecordBatch], ns: &str) -> LedgerPrint {
    use std::hash::{Hash, Hasher};
    let (mut n, mut a, mut b) = (0usize, 0u64, 0u64);
    for batch in batches {
        let text = |c: &str| crate::text(batch, c).expect(c);
        let (scope, id, branch, actor) = (
            text("scope"),
            text("commit_id"),
            text("branch"),
            text("actor"),
        );
        let parents = batch
            .column_by_name("parents")
            .map(|c| c.as_string::<i32>());
        let at = batch
            .column_by_name("recorded_at")
            .expect("recorded_at")
            .as_primitive::<TimestampMicrosecondType>();
        for i in 0..batch.num_rows() {
            if scope.value(i) != ns {
                continue;
            }
            let row = |salt: u8| {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                salt.hash(&mut h);
                id.value(i).hash(&mut h);
                branch.value(i).hash(&mut h);
                actor.value(i).hash(&mut h);
                parents
                    .filter(|p| !p.is_null(i))
                    .map(|p| p.value(i))
                    .hash(&mut h);
                (!at.is_null(i)).then(|| at.value(i)).hash(&mut h);
                h.finish()
            };
            n += 1;
            a = a.wrapping_add(row(0));
            b = b.wrapping_add(row(1));
        }
    }
    (n, a, b)
}

/// The next [`Vis::build`]: each state built gets one never used before.
fn next_build() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The next fresh [`Vis::removals`]: a state with no earlier one to compare with gets one never used before.
fn fresh_removals() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// How many times each scope namespace's memory lost something, as this process knows it: a forget, a delete, a
/// retraction, a narrowed ACL (owner approval needed or not), a version retired, a retention policy, a purge or
/// an offboarding made here (counted when it ends, however it ends), and any loss a build of main's state found
/// ([`Vis::removals`], which covers what aged out and what another process took away). What is kept past new
/// writes is kept under this count, read before the state it reads is pinned, and is never answered once it moved.
static LOSSES: std::sync::LazyLock<Mutex<HashMap<String, u64>>> =
    std::sync::LazyLock::new(Default::default);

/// Scope namespace `ns`'s loss count ([`LOSSES`]). Read it before pinning the state an answer kept by it reads.
pub fn losses(ns: &str) -> u64 {
    *LOSSES.lock().unwrap().entry(ns.to_string()).or_insert(0)
}

/// How many of [`LOSSES`] were told ([`on_loss`]): a removal made here, or one a build of main's state found against
/// the state before it. Not a first build's, which can't tell a loss from none (a process just started, or its state
/// let go), and is counted only so nothing kept before is answered past it.
static TOLD: std::sync::LazyLock<Mutex<HashMap<String, u64>>> =
    std::sync::LazyLock::new(Default::default);

/// Scope namespace `ns`'s told losses ([`TOLD`]): what moves it took something away a reader may have read, so the
/// answers kept before it are gone and a reader's next asks work theirs out. For what works them out ahead of those
/// asks once memory lost something; never for deciding whether a kept answer may be answered ([`losses`] does).
pub fn losses_told(ns: &str) -> u64 {
    TOLD.lock().unwrap().get(ns).copied().unwrap_or(0)
}

/// A function told of each loss ([`on_loss`]): the namespace, and whether every namespace under it lost too.
type OnLoss = fn(&str, bool);

/// What else is told of each loss ([`on_loss`]): each called with every loss counted, after it is counted.
static ON_LOSS: Mutex<Vec<OnLoss>> = Mutex::new(Vec::new());

/// Have `f` told of every loss this process counts from now on ([`LOSSES`]): the namespace, and whether every
/// namespace under it (`<ns>__…`) lost too. What keeps copies of memory outside this crate (what the
/// sources' index holds of the facts table) purges them there, so every path that counts
/// a loss also purges. Each `f` once: a second call with the same one is ignored.
pub fn on_loss(f: OnLoss) {
    let mut told = ON_LOSS.lock().unwrap();
    if !told.iter().any(|g| std::ptr::fn_addr_eq(*g, f)) {
        told.push(f);
    }
}

/// A function told of main's states ([`on_state`]): the namespace, and the state, or none where nothing of the
/// namespace, or of any under it, is held any more.
type OnState = fn(&str, Option<&Vis>);

/// What else is told of main's states ([`on_state`]).
static ON_STATE: Mutex<Vec<OnState>> = Mutex::new(Vec::new());

/// Have `f` told, from now on, of each state of main put in that no longer holds something the one before it held (or
/// that follows none here), and of each namespace this process lets go of. For what keeps copies of episodes by id
/// outside this crate: it lets go of those a state has no more, where [`on_loss`] can only say that some went. Told
/// once the state is served, so a copy checked against [`Store::main_held`] as it is put in is never left behind.
/// Each `f` once: a second call with the same one is ignored.
pub fn on_state(f: OnState) {
    let mut told = ON_STATE.lock().unwrap();
    if !told.iter().any(|g| std::ptr::fn_addr_eq(*g, f)) {
        told.push(f);
    }
}

/// Tell [`on_state`]'s functions.
fn tell_state(ns: &str, vis: Option<&Vis>) {
    let told = ON_STATE.lock().unwrap().clone();
    for f in told {
        f(ns, vis);
    }
}

/// `ns` lost something: and so did every namespace under it (`<ns>__…`, an org's teams), when `under`.
fn lost(ns: &str, under: bool) {
    count_loss(ns, under, true)
}

/// Scope namespace `ns` lost something this process made go that no removal here counts ([`LOSSES`]): rows held
/// for the answer log and dropped rather than written (their asker disabled or removed since).
pub fn count_lost(ns: &str) {
    lost(ns, false)
}

/// [`lost`], telling [`on_loss`] only when `tell`.
fn count_loss(ns: &str, under: bool, tell: bool) {
    let bump = |all: &mut HashMap<String, u64>| {
        *all.entry(ns.to_string()).or_insert(0) += 1;
        if under {
            for (k, n) in all.iter_mut() {
                if k.strip_prefix(ns)
                    .is_some_and(|rest| rest.starts_with("__"))
                {
                    *n += 1;
                }
            }
        }
    };
    bump(&mut LOSSES.lock().unwrap());
    if tell {
        bump(&mut TOLD.lock().unwrap());
    }
    // Told after the count moved: a copy put once its writer read the count unmoved is purged here (see
    // `on_loss`'s caller).
    if tell {
        let told = ON_LOSS.lock().unwrap().clone();
        for f in told {
            f(ns, under);
        }
    }
    if under {
        tell_state(ns, None);
    }
}

/// A removal from a scope namespace under way: its loss is counted when it ends, however it ends (a write made
/// before an error counts too), so a read that pinned memory before it ended is never answered again after.
pub(crate) struct Losing(String, bool);

impl Losing {
    pub(crate) fn of(ns: impl Into<String>) -> Losing {
        Losing(ns.into(), false)
    }

    /// A removal from `ns` and every namespace under it (an org's teams).
    pub(crate) fn under(ns: impl Into<String>) -> Losing {
        Losing(ns.into(), true)
    }
}

impl Drop for Losing {
    fn drop(&mut self) {
        lost(&self.0, self.1);
    }
}

/// What [`Store::retract_fact_ids`] did with each id it was asked for.
#[derive(Debug, Default, serde::Serialize)]
pub struct FactsRetracted {
    /// Retracted now: no reader sees it any more.
    pub retracted: Vec<FactId>,
    /// Retracted before.
    pub already_gone: Vec<FactId>,
    /// No fact on main has the id.
    pub unknown: Vec<FactId>,
}

/// Documents kept in versions: each version's document, and each document's versions, newest
/// first, as (occurred_at, episode id).
/// Successive states share them as they share their other parts ([`shared::Layered`]).
#[derive(Clone, Default)]
struct Documents {
    of: shared::Layered<String, String>,
    versions: shared::Layered<String, Vec<(i64, String)>>,
}

impl shared::HeapSize for Documents {
    /// Its parts are counted where they are made.
    fn heap(&self) -> usize {
        0
    }
}

impl Documents {
    /// An episode written more than once takes its newest row's document and time (by `recorded_at`, then the
    /// later time and document): the data files' order is no write order.
    fn build(batches: &[RecordBatch], committed: &HashSet<String>) -> Self {
        let mut of: HashMap<String, (String, i64)> = HashMap::new();
        let mut newest: HashMap<String, i64> = HashMap::new();
        for b in batches {
            let docs = optional_strings(b, "document");
            if docs.iter().all(Option::is_none) {
                continue;
            }
            let (commit, id) = (strings(b, "commit_id"), strings(b, "episode_id"));
            let (occurred, recorded) = (timestamps(b, "occurred_at"), timestamps(b, "recorded_at"));
            for i in 0..b.num_rows() {
                if let Some(d) = &docs[i]
                    && committed.contains(&commit[i])
                {
                    Self::keep(
                        &mut of,
                        &mut newest,
                        &id[i],
                        d,
                        occurred[i].unwrap_or_default(),
                        recorded[i].unwrap_or(i64::MIN),
                    );
                }
            }
        }
        let mut versions: HashMap<String, Vec<(i64, String)>> = HashMap::new();
        for (id, (d, at)) in &of {
            versions
                .entry(d.clone())
                .or_default()
                .push((*at, id.clone()));
        }
        for v in versions.values_mut() {
            v.sort_by(|a, b| b.cmp(a));
        }
        Documents {
            of: shared::Layered::new(of.into_iter().map(|(id, (d, _))| (id, d)).collect()),
            versions: versions.into(),
        }
    }

    /// Keeps `id`'s row with the newest `recorded` (then the later time, then document) in `of`.
    fn keep(
        of: &mut HashMap<String, (String, i64)>,
        newest: &mut HashMap<String, i64>,
        id: &str,
        document: &str,
        occurred: i64,
        recorded: i64,
    ) {
        let newer = match (newest.get(id), of.get(id)) {
            (Some(&r), Some((d, at))) => (recorded, occurred, document) > (r, *at, d.as_str()),
            _ => true,
        };
        if newer {
            newest.insert(id.to_string(), recorded);
            of.insert(id.to_string(), (document.to_string(), occurred));
        }
    }
}

impl Vis {
    /// Count the heap bytes this state holds of its own ([`Vis::own`]), outside the parts it shares: once it is
    /// made.
    fn counted(&mut self) {
        use shared::HeapSize;
        let bytes = self.heads.heap() + self.schemas.heap();
        self.own = shared::Counted::new(shared::Bytes(bytes));
    }

    /// The heads this state sees from (sorted): two states with the same heads read the same commits.
    pub fn heads(&self) -> &[String] {
        &self.heads
    }

    /// Which build made this state, unique to it: what was worked out from one state holds for the same build, and
    /// for no other. Two states with the same heads can hold different things: the tables a state is built from
    /// are each read as this server last cached them, so one built while the episodes table lagged the ledger
    /// holds a commit without its episodes (a conflict's record, say), which the next build of the same heads has.
    /// A state kept as it is (only other scopes' ledger rows moved) keeps its build.
    pub fn build(&self) -> u64 {
        self.build
    }

    /// When the full build this state was made from read its tables: itself, or the one the states it was made from
    /// ([`Vis::extended`]) go back to. Two states with the same time were made with no full build between them.
    pub fn full_build_at(&self) -> Instant {
        self.full_at
    }

    /// Why this main state, built from the tables `built_from`, must be built again before a read of the tables
    /// `now` is served it; or, when what changed only adds memory, so the state may be served until the next is
    /// built, what was added ([`Added`]). Memory is taken away by a forget or a narrowed ACL (an episode written again), a delete, a
    /// closure, a retention or schema change (a side table), a merge (another branch's commits), or a table
    /// rewritten; anything the state can't tell apart from those counts as one. A retraction or an episode's row written
    /// ahead of its commit takes nothing away until the commit lands ([`only_uncommitted_rows`]).
    fn only_added(
        &self,
        ns: &str,
        built_from: &[Arc<Vec<RecordBatch>>; 8],
        now: &[Arc<Vec<RecordBatch>>; 8],
    ) -> std::result::Result<Added, &'static str> {
        self.only_added_past(ns, built_from, now, false)
    }

    /// [`Vis::only_added`]; with `endings`, a quote, closure or decision written or committed since doesn't count
    /// ([`ENDINGS`]), but a forget committed since does: a forget records the sentence forgotten as a quote, which
    /// hides every fact quoting it ([`Vis::quotes_forgotten`]). For a read served this state as of before them
    /// ([`lagging_past_endings`]): it shows what a reader could read before they landed, never what was taken away.
    fn only_added_past(
        &self,
        ns: &str,
        built_from: &[Arc<Vec<RecordBatch>>; 8],
        now: &[Arc<Vec<RecordBatch>>; 8],
        endings: bool,
    ) -> std::result::Result<Added, &'static str> {
        self.added_since(ns, built_from, now, endings, false, false)
    }

    /// [`Vis::only_added_past`]; with `reacl`, an episode written again with other readers, and nothing else of it
    /// changed, is let through as well ([`Added::reacled`]): for [`Vis::extended`], which reads it under its new
    /// ACL. Never for a state served as it is (its readers are the old ones). With `timed`, a row under a deleted source
    /// is let through when it surely came after the delete ([`UnderDeleted`]): for [`Vis::extended`] too.
    fn added_since(
        &self,
        ns: &str,
        built_from: &[Arc<Vec<RecordBatch>>; 8],
        now: &[Arc<Vec<RecordBatch>>; 8],
        endings: bool,
        reacl: bool,
        timed: bool,
    ) -> std::result::Result<Added, &'static str> {
        let counted = |i: &usize| !(endings && ENDINGS.contains(i));
        // Retraction rows written ahead of their commit take nothing away yet: the commit, when it lands, does.
        if let Some(i) = (2..8).filter(counted).find(|&i| {
            !Arc::ptr_eq(&built_from[i], &now[i])
                && !(i == RETRACTED && only_uncommitted_rows(&built_from[i], &now[i], &now[0]))
        }) {
            return Err(SIDE_WRITTEN[i - 2]);
        }
        // Those let through only grew: one rewritten (rows taken out of it) is a removal like any other.
        if endings
            && ENDINGS
                .iter()
                .any(|&i| added_batches(&built_from[i], &now[i]).is_none())
        {
            return Err("a quote, closure or decision table rewritten");
        }
        let Some(ledger) = added_batches(&built_from[0], &now[0]) else {
            return Err("the ledger rewritten");
        };
        let Some(episodes) = added_batches(&built_from[1], &now[1]) else {
            return Err("the episodes rewritten");
        };
        // This scope's commits to main since, and the commits of each branch a merge among them brings.
        let mut commits: HashSet<&str> = HashSet::new();
        let mut named: Vec<&str> = vec![];
        for b in &ledger {
            let text = |c: &str| crate::text(b, c).expect(c);
            let (scope, id, branch) = (text("scope"), text("commit_id"), text("branch"));
            let actor = text("actor");
            let parents = b.column_by_name("parents").map(|c| c.as_string::<i32>());
            let at = b
                .column_by_name("recorded_at")
                .expect("recorded_at")
                .as_primitive::<TimestampMicrosecondType>();
            for i in 0..b.num_rows() {
                if scope.value(i) != ns {
                    continue;
                }
                // A build leaves it out ([`Ledger::from_batches_since`]).
                if self.since.1 > 0 && (at.is_null(i) || at.value(i) < self.since.1) {
                    return Err("a commit from before the team was made");
                }
                if branch.value(i) != MAIN {
                    continue;
                }
                if endings && actor.value(i).starts_with(FORGET_ACTOR) {
                    return Err("a forget committed");
                }
                commits.insert(id.value(i));
                if let Some(p) = parents.filter(|p| !p.is_null(i)) {
                    named.extend(
                        p.value(i)
                            .split(',')
                            .map(str::trim)
                            .filter(|p| !p.is_empty()),
                    );
                }
            }
        }
        named.retain(|p| !self.committed.contains(*p) && !commits.contains(p));
        if !named.is_empty() {
            // Each of this scope's commits: its branches and parents.
            let mut rows: HashMap<&str, (bool, Vec<&str>, bool)> = HashMap::new();
            for b in now[0].iter() {
                let text = |c: &str| crate::text(b, c).expect(c);
                let (scope, id, branch, actor) = (
                    text("scope"),
                    text("commit_id"),
                    text("branch"),
                    text("actor"),
                );
                let parents = b.column_by_name("parents").map(|c| c.as_string::<i32>());
                for i in 0..b.num_rows() {
                    if scope.value(i) != ns {
                        continue;
                    }
                    let r = rows.entry(id.value(i)).or_default();
                    r.0 |= branch.value(i) == MAIN;
                    r.2 |= WITHDRAWABLE.iter().any(|w| actor.value(i).starts_with(w));
                    if let Some(p) = parents.filter(|p| !p.is_null(i)) {
                        r.1.extend(
                            p.value(i)
                                .split(',')
                                .map(str::trim)
                                .filter(|p| !p.is_empty()),
                        );
                    }
                }
            }
            // Back from what the merges name to main: every commit on the way is another branch's and comes to
            // main with them. One the state doesn't hold that was on main or an engine write (either may have
            // been withdrawn), or isn't in the ledger, can't be told apart from a removal.
            while let Some(c) = named.pop() {
                if self.committed.contains(c) || commits.contains(c) {
                    continue;
                }
                match rows.get(c) {
                    // The engine's derived writes can be withdrawn, which the state's committed set holds and the
                    // walk can't tell: one brought by a merge is built for.
                    Some((false, parents, false)) => {
                        commits.insert(c);
                        named.extend(parents.iter().copied());
                    }
                    _ => return Err("a merge brings a commit the state can't place"),
                }
            }
        }
        // The sessions forgotten since, by a new commit or by a row read after its commit: what is held of them goes.
        let files: HashSet<usize> = episodes.iter().map(|b| batch_id(b)).collect();
        let now_forgotten = forgotten_sessions(now[1].iter(), &|b, c| {
            commits.contains(c) || (files.contains(&batch_id(b)) && self.committed.contains(c))
        });
        let mut sessions = ForgottenSessions::new();
        for (session, by) in each_forgotten(&now_forgotten) {
            if !holds_forgotten(&self.forgotten_sessions, session, by) {
                forget_session(&mut sessions, session, by.to_string());
            }
        }
        if !sessions.is_empty() && !reacl {
            return Err(SESSION_GONE);
        }
        let none_forgotten = self.forgotten_sessions.is_empty() && sessions.is_empty();
        let hides = |b: &RecordBatch, i: usize| {
            if none_forgotten {
                return false;
            }
            let (c, source) = (conversation(b, i), string_column(b, "source"));
            in_forgotten(&self.forgotten_sessions, c, source.value(i))
                || in_forgotten(&sessions, c, source.value(i))
        };
        // An episode readers have written again: a forget, a narrowed ACL or a new version, which its commit may
        // take away. Rows of a new commit are looked for in every file: one written before its commit lands
        // counts with it. Such a row is let through only when its episode is current here and the row says what
        // the state's newest row of it says ([`RowSays`]: readers, time, document, source, subjects), or all of it
        // but the time: a writer sending again what it sent before. Any other difference can take memory away in
        // ways the state alone can't rule out. A new file's row of a commit main doesn't hold (its ledger row comes
        // after it, or never) changes only when its episode ages out ([`retimed`]): a build reads nothing else of it but
        // the conversation it names, where that was forgotten.
        let known = |e: &str| {
            self.acls.contains_key(e)
                || self.retracted.contains(e)
                || self.documents.of.contains_key(e)
        };
        let mut again: Vec<(&RecordBatch, usize)> = vec![];
        let look = |b: &'_ RecordBatch, all: bool| {
            let (commit, id) = (
                string_column(b, "commit_id"),
                string_column(b, "episode_id"),
            );
            (0..b.num_rows())
                .filter(|&i| (all || commits.contains(commit.value(i))) && known(id.value(i)))
                .collect::<Vec<_>>()
        };
        for &b in &episodes {
            again.extend(look(b, true).into_iter().map(|i| (b, i)));
        }
        if !commits.is_empty() {
            for b in now[1].iter() {
                again.extend(look(b, false).into_iter().map(|i| (b, i)));
            }
        }
        let mut under_deleted = UnderDeleted::of(&self.source_deletes, &ledger, &now[0], &|c| {
            commits.contains(c)
        });
        let mut rewritten: HashSet<String> = HashSet::new();
        let mut reacled: HashSet<String> = HashSet::new();
        if !again.is_empty() {
            let id_of = |b: &RecordBatch, i: usize| {
                b.column_by_name("episode_id")
                    .expect("episode_id")
                    .as_string::<i32>()
                    .value(i)
                    .to_string()
            };
            let ids: Vec<String> = again.iter().map(|(b, i)| id_of(b, *i)).collect();
            let on_main = |b: &RecordBatch, i: usize| {
                let c = string_column(b, "commit_id").value(i);
                commits.contains(c) || self.committed.contains(c)
            };
            let mut unread = again.iter().zip(&ids).filter(|((b, i), _)| on_main(b, *i));
            if unread.any(|((b, i), e)| !self.acls.contains_key(e) && !hides(b, *i)) {
                return Err(WRITTEN_AGAIN);
            }
            let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
            let held = newest_rows_at(&built_from[1], &self.committed, &wanted);
            // The sources of versions a newer one replaced: what their readers lose is told apart from the rest
            // ([`Vis::source_acls`]), so a version's readers changed is built for.
            let replaced: HashSet<&String> = self.superseded.values().collect();
            let mut redated: HashSet<&String> = HashSet::new();
            for ((b, i), e) in again.iter().zip(&ids) {
                // A record this state serves, its rows naming no conversation (a server from before they did wrote it),
                // and a row since, its commit on main or not yet, that names one forgotten before: a build hides it.
                let source = string_column(b, "source").value(*i);
                if self.acls.contains_key(e)
                    && in_forgotten(&self.forgotten_sessions, conversation(b, *i), source)
                {
                    return Err(SESSION_GONE);
                }
                if !on_main(b, *i) {
                    continue;
                }
                let says = RowSays::at(b, *i);
                // Sent again under a deleted source: any row of it the delete takes, takes it, whatever this state
                // holds of it. The same text of the same conversation is the same record however often it arrives.
                let commit = string_column(b, "commit_id").value(*i);
                if self.source_deletes.contains_key(source)
                    && !(commits.contains(commit)
                        && under_deleted.stays(commit, source, says.occurred_at))
                {
                    return Err(UNDER_DELETED_SOURCE);
                }
                let held_at = held.get(e).map(|(at, _)| *at);
                match held.get(e).and_then(|(_, h)| h.as_ref()) {
                    Some(h) if *h == says => {}
                    // Of a forgotten session: a build hides it whatever this row says of its readers, and reads of it
                    // only its document's versions.
                    Some(h)
                        if hides(b, *i)
                            && (&h.source, &h.document) == (&says.source, &says.document)
                            && !self.revived.contains_key(e)
                            && !self.superseded.contains_key(e)
                            && !self.released.contains_key(e) => {}
                    // The same record sent again with the time of this send (a hook's note after a retry, the
                    // record of what its writer was served, a connector's record read again): a build holds it
                    // under the same readers, kind and subjects, and differs only in when it ages out
                    // ([`retimed`]) and, for a version of a document, where its time places it among the
                    // document's versions ([`Vis::extended`] places it so). Not a record of a conflict or a
                    // restatement (a restatement counts from its record's time), nor one a newer version or a
                    // delete hid and that came back, whose return a build dates.
                    Some(h)
                        if h.but_time() == says.but_time()
                            && !says.source.starts_with(conflicts::SOURCE)
                            && !self.revived.contains_key(e) =>
                    {
                        redated.insert(e);
                    }
                    // The same record sent with other readers, after every row of it this state holds: a build
                    // reads it under the new ACL, and nothing else of it. A document's version stays where it is
                    // among the document's versions, its time and document being what they were. Only a current
                    // episode, and no merge, record of a conflict or version of a replaced source: what each of
                    // those holds of its readers apart from its ACL is built for.
                    Some(h)
                        if reacl
                            && h.but_acl() == says.but_acl()
                            && held_at.is_some_and(|at| recorded_at(b, *i) > at)
                            && !says.source.starts_with(conflicts::SOURCE)
                            && !says.source.starts_with(MERGE_SOURCE)
                            && !replaced.contains(&says.source)
                            && !self.revived.contains_key(e)
                            && !self.superseded.contains_key(e)
                            && !self.released.contains_key(e)
                            && !self.retracted.contains(e) =>
                    {
                        reacled.insert(e.clone());
                    }
                    _ => return Err(WRITTEN_AGAIN),
                }
            }
            // Both at once: which row is newest says a document's version's time.
            if (redated.iter()).any(|e| reacled.contains(*e) && self.documents.of.contains_key(*e))
            {
                return Err(WRITTEN_AGAIN);
            }
            rewritten.extend(ids.into_iter().filter(|e| !reacled.contains(e)));
        }
        let now_us = now_micros();
        // A record sent again ages from every row of it, as a build ages it: one dated past its retention is hidden
        // by a build, and one that ages out sooner than this state does makes the state stale sooner.
        let retimed = retimed(&again, &self.retention, now_us)?;
        let deleted_sources: HashSet<&str> = self
            .retraction_targets
            .iter()
            .filter_map(|t| t.strip_prefix("source:"))
            .collect();
        let mut added = Added {
            rewritten,
            reacled,
            sessions: sessions.clone(),
            fresh_until: retimed,
            ..Added::default()
        };
        if commits.is_empty() {
            return Ok(added);
        }
        // The new commits' episodes: each a new one (any other is written again, above), there for readers as a
        // build would have it: under its newest ACL (forgotten if that holds no one), and hidden when any row of
        // it is past retention. A new commit's row under a source a delete names came after the delete, so it stays.
        // Each row is looked at once more only when its episode is one of the new commits': the rest of the table
        // costs a lookup a row.
        let mut new_ids: HashSet<&str> = HashSet::new();
        for b in now[1].iter() {
            let (commit, id) = (
                string_column(b, "commit_id"),
                string_column(b, "episode_id"),
            );
            for i in 0..b.num_rows() {
                if commits.contains(commit.value(i)) && !added.rewritten.contains(id.value(i)) {
                    new_ids.insert(id.value(i));
                }
            }
        }
        let mut hidden: HashSet<&str> = HashSet::new();
        let mut rows: Vec<(String, i64, Vec<String>)> = vec![];
        for b in now[1].iter() {
            let text = |c: &str| crate::text(b, c).expect(c);
            let (commit, id, acl, source) = (
                text("commit_id"),
                text("episode_id"),
                text("acl"),
                text("source"),
            );
            let time = |c: &str| {
                b.column_by_name(c)
                    .expect(c)
                    .as_primitive::<TimestampMicrosecondType>()
                    .clone()
            };
            let (occurred, recorded) = (time("occurred_at"), time("recorded_at"));
            for i in 0..b.num_rows() {
                if !new_ids.contains(id.value(i)) {
                    continue;
                }
                // A delete by source takes what was written under it until then ([`retracted`]): a new commit's row
                // came after every delete the state holds (a merge, which could bring an older one, isn't added
                // here), so it stays, but for a session's conversation, which may have arrived before one
                // ([`conversation_source`]). That and any other row under a deleted source is left to a build.
                // With `timed`, the times say.
                let at = (!occurred.is_null(i)).then(|| occurred.value(i));
                let stays = match timed {
                    true => under_deleted.stays(commit.value(i), source.value(i), at),
                    false => {
                        !deleted_sources.contains(source.value(i))
                            || (commits.contains(commit.value(i))
                                && !conversation_source(source.value(i)))
                    }
                };
                if !stays {
                    return Err(UNDER_DELETED_SOURCE);
                }
                let ends = self.retention.max_age_us(source.value(i)).map(|age| {
                    let at = (!occurred.is_null(i)).then(|| occurred.value(i));
                    at.unwrap_or_default().saturating_add(age)
                });
                if ends.is_some_and(|t| t <= now_us) || hides(b, i) {
                    hidden.insert(id.value(i));
                }
                if !commits.contains(commit.value(i)) {
                    continue;
                }
                // One already past its retention is hidden for good: only those still kept make the state stale.
                if let Some(t) = ends.filter(|t| *t > now_us) {
                    added.fresh_until = Some(added.fresh_until.map_or(t, |f| f.min(t)));
                }
                let at = (!recorded.is_null(i)).then(|| recorded.value(i));
                rows.push((
                    id.value(i).to_string(),
                    at.unwrap_or(i64::MIN),
                    split_list(acl.value(i)),
                ));
            }
        }
        if !under_deleted.unlanded() {
            return Err(UNDER_DELETED_SOURCE);
        }
        for (id, acl) in latest_acls(rows) {
            if !hidden.contains(id.as_str()) && !only_forgotten(&acl) {
                added.episodes.insert(id, acl);
            }
        }
        // A side row written before its commit takes effect with it.
        for (i, (t, why)) in now[2..].iter().zip(SIDE_COMMITTED).enumerate() {
            if !counted(&(i + 2)) {
                continue;
            }
            for b in t.iter() {
                let Some(c) = b.column_by_name("commit_id") else {
                    continue;
                };
                let c = c.as_string::<i32>();
                if (0..c.len()).any(|i| commits.contains(c.value(i))) {
                    return Err(why);
                }
            }
        }
        added.commits = commits.into_iter().map(str::to_string).collect();
        Ok(added)
    }

    /// Why this state of a branch other than main, built from the tables `built_from`, must be built again for the
    /// tables `now`; Ok when a build of `now` gives this same state, so it is served as it is. A branch reads main
    /// for what takes memory away (a delete, a retraction, a narrowed ACL, retention: main's word holds on every
    /// branch), so what main did since counts, not only the branch's own commits. It is the same state when:
    /// no side table changed (so no closure, retraction, retention, schema, quote or decision, nor one written
    /// before its commit landed), but for retraction rows whose commit isn't in the ledger yet
    /// ([`only_uncommitted_rows`]); the ledger and episodes were only appended to; none of the scope's new commits
    /// is on this branch; each new commit on main follows only main's commits (no merge brings another branch's
    /// commits to main, where its deletes would hold here); and no new episode row is one of a commit this state
    /// holds (read after its commit), is one this state knows under readers other than those it holds it under (a
    /// row written again can narrow its ACL, which main's newest row governs here), carries a deleted source, or
    /// ages out under retention before this state would. Anything else is built.
    fn branch_unchanged(
        &self,
        ns: &str,
        branch: &str,
        built_from: &[Arc<Vec<RecordBatch>>; 8],
        now: &[Arc<Vec<RecordBatch>>; 8],
    ) -> std::result::Result<(), &'static str> {
        if let Some(i) = (2..8).find(|&i| {
            !Arc::ptr_eq(&built_from[i], &now[i])
                && !(i == RETRACTED && only_uncommitted_rows(&built_from[i], &now[i], &now[0]))
        }) {
            return Err(SIDE_WRITTEN[i - 2]);
        }
        let Some(ledger) = added_batches(&built_from[0], &now[0]) else {
            return Err("the ledger rewritten");
        };
        let Some(episodes) = added_batches(&built_from[1], &now[1]) else {
            return Err("the episodes rewritten");
        };
        // The scope's new commits, and the parents of those on main.
        let mut commits: HashSet<&str> = HashSet::new();
        let mut parents_on_main: Vec<&str> = vec![];
        for b in &ledger {
            let text = |c: &str| crate::text(b, c).expect(c);
            let (scope, id, on) = (text("scope"), text("commit_id"), text("branch"));
            let parents = b.column_by_name("parents").map(|c| c.as_string::<i32>());
            for i in 0..b.num_rows() {
                if scope.value(i) != ns {
                    continue;
                }
                if on.value(i) == branch {
                    return Err("the branch moved");
                }
                commits.insert(id.value(i));
                if on.value(i) == MAIN
                    && let Some(p) = parents.filter(|p| !p.is_null(i))
                {
                    parents_on_main.extend(
                        p.value(i)
                            .split(',')
                            .map(str::trim)
                            .filter(|p| !p.is_empty()),
                    );
                }
            }
        }
        if !parents_on_main.is_empty() {
            let wanted: HashSet<&str> = parents_on_main.into_iter().collect();
            let mut found: HashSet<&str> = HashSet::new();
            for b in now[0].iter() {
                let text = |c: &str| crate::text(b, c).expect(c);
                let (scope, id, on) = (text("scope"), text("commit_id"), text("branch"));
                for i in 0..b.num_rows() {
                    if scope.value(i) == ns && on.value(i) == MAIN && wanted.contains(id.value(i)) {
                        found.insert(id.value(i));
                    }
                }
            }
            if found.len() != wanted.len() {
                return Err("a merge brings another branch's commits to main");
            }
        }
        let known = |e: &str| {
            self.acls.contains_key(e)
                || self.retracted.contains(e)
                || self.documents.of.contains_key(e)
        };
        for b in &episodes {
            let text = |c: &str| crate::text(b, c).expect(c);
            let (id, source) = (text("episode_id"), text("source"));
            let (commit, acl) = (text("commit_id"), text("acl"));
            for i in 0..b.num_rows() {
                // The ledger and the episodes are read apart, so a state can be built from a ledger that holds a
                // commit and episodes that don't hold its rows yet: they arrive later, as new rows of a commit
                // this branch already holds.
                if self.committed.contains(commit.value(i)) {
                    return Err("rows of a commit the branch holds, read after it");
                }
                // A row written again on main governs the branch's readers of it by its ACL alone (its document,
                // kind and time count only on the commits the branch holds, which this one isn't): one naming the
                // readers the branch holds it under (a record sent again) changes nothing here. Its source and
                // its age are looked at below, as a new episode's are.
                if known(id.value(i))
                    && !self
                        .acls
                        .get(id.value(i))
                        .is_some_and(|held| same_readers(held, &split_list(acl.value(i))))
                {
                    return Err("an episode written again");
                }
                // A delete naming a source takes what was written under it until then ([`retracted`]): a build says.
                if self
                    .retraction_targets
                    .contains(&format!("source:{}", source.value(i)))
                {
                    return Err("an episode of a deleted source");
                }
            }
        }
        // A session forgotten since, by a new commit in whichever file its row is, or by a row read after its commit.
        let files: HashSet<usize> = episodes.iter().map(|b| batch_id(b)).collect();
        let since = |b: &RecordBatch, c: &str| commits.contains(c) || files.contains(&batch_id(b));
        if !forgotten_sessions(now[1].iter(), &since).is_empty() {
            return Err(SESSION_GONE);
        }
        // Retention ages every episode, held or not, and the state lasts until the next one ages out.
        let appended: Vec<RecordBatch> = episodes.iter().map(|b| (*b).clone()).collect();
        let (aged, ends) = expired(&appended, &self.retention, now_micros());
        if !aged.is_empty() {
            return Err("an episode written past its retention");
        }
        if ends.is_some_and(|e| self.fresh_until.is_none_or(|f| e < f)) {
            return Err("an episode that ages out sooner");
        }
        // A side row written before its commit takes effect with it.
        for (t, why) in now[2..].iter().zip(SIDE_COMMITTED) {
            for b in t.iter() {
                let Some(c) = b.column_by_name("commit_id") else {
                    continue;
                };
                let c = c.as_string::<i32>();
                if (0..c.len()).any(|i| commits.contains(c.value(i))) {
                    return Err(why);
                }
            }
        }
        Ok(())
    }

    /// The state a build of the tables `now` gives, made from this one (built from `built_from`) without reading
    /// the tables whole again, when all that changed since only adds memory ([`Vis::only_added`]) and brings no
    /// merge: this state's sets with the new commits and their episodes added. A merge can publish a proposal and
    /// so change approvals, which only a build reads; it, and whatever `only_added` refuses, says why a build is
    /// needed instead.
    ///
    /// A closure written or committed since is no reason to build in full: of all a build reads, a closure changes
    /// the closures alone (a fact's end for the readers of its episode; [`Vis::lost_since`] counts none), so they
    /// are read again as a build reads them ([`closures_of`]) when a row was written since or a new commit holds
    /// one, and kept otherwise. The state made here holds the closure, unlike the last state a lagging read is
    /// served: only a read that may be served past endings takes that one ([`Vis::only_added_past`]), and every
    /// other refuses it ([`Vis::only_added`]).
    ///
    /// Nor is a newer version retiring its older ones ([`Store::supersede`], a connector sending a thread again): the
    /// versions retired are taken out of this state as a build takes them out ([`Vis::retired`]). Any other
    /// retraction (a delete, a release, a fact, an extractor), and a retirement that state can't be sure a build
    /// would hold the same way, is built for. A lagging read is never served a state from before a retirement.
    ///
    /// With `reacl`, an episode written again with other readers is read under its new ACL ([`Added::reacled`]),
    /// a loss counted when they changed. Not for a full build made up to the state held
    /// ([`Store::full_landed`]): that state counted the loss already, and the build would count it again.
    fn extended(
        &self,
        ns: &str,
        built_from: &[Arc<Vec<RecordBatch>>; 8],
        now: &[Arc<Vec<RecordBatch>>; 8],
        print: LedgerPrint,
        read_at: Instant,
        reacl: bool,
    ) -> std::result::Result<(Vis, BuildSteps), &'static str> {
        // How long each step took, for the slow-build line.
        let mut steps: Vec<(&'static str, u128)> = Vec::new();
        let mut last = Instant::now();
        let mut step = |name: &'static str| {
            steps.push((name, last.elapsed().as_millis()));
            last = Instant::now();
        };
        // Everything but the closures and the retractions is looked at as `only_added` looks at it: their places left
        // empty in both, so neither a closure row written since nor one written before its commit refuses. The
        // retractions the new commits hold are looked at apart ([`Vis::retirements`]): a newer version's retirement
        // of its older ones is taken away here, and any other retraction is built for.
        let (mut from, mut to) = (built_from.clone(), now.clone());
        let none: Arc<Vec<RecordBatch>> = Arc::default();
        (from[CLOSED], to[CLOSED]) = (none.clone(), none.clone());
        (from[RETRACTED], to[RETRACTED]) = (none.clone(), none);
        // Only normalize the temporary comparison. Cache the actual new stamp.
        if !Arc::ptr_eq(&from[0], &to[0]) && added_batches(&from[0], &to[0]).is_none() {
            let rows = ledger_with_rows(&from[0], &to[0]).ok_or("the ledger rewritten")?;
            to[0] = Arc::new(rows);
            step("ledger matched");
        }
        let added = self.added_since(ns, &from, &to, false, reacl, true)?;
        let retired = self.retirements(&built_from[RETRACTED], &now[RETRACTED], &added.commits)?;
        // The closures change when a row was written since, or a new commit holds one written before it landed.
        let closed = !Arc::ptr_eq(&built_from[CLOSED], &now[CLOSED])
            || (!added.commits.is_empty()
                && now[CLOSED].iter().any(|b| {
                    b.column_by_name("commit_id").is_some_and(|c| {
                        let c = c.as_string::<i32>();
                        (0..c.len()).any(|i| added.commits.contains(c.value(i)))
                    })
                }));
        step("only added");
        let ledger = added_batches(&from[0], &to[0]).ok_or("the ledger rewritten")?;
        let new_batches: HashSet<usize> = added_batches(&built_from[1], &now[1])
            .ok_or("the episodes rewritten")?
            .into_iter()
            .map(batch_id)
            .collect();
        // This scope's new rows on main: every new commit is one, each made on what main held or on another of them.
        let mut new_actors: Vec<(String, String)> = vec![];
        let (mut new_main, mut parents): (HashSet<&str>, HashSet<&str>) = Default::default();
        for b in &ledger {
            let text = |c: &str| crate::text(b, c).expect(c);
            let (scope, id, branch, actor) = (
                text("scope"),
                text("commit_id"),
                text("branch"),
                text("actor"),
            );
            let named = b.column_by_name("parents").map(|c| c.as_string::<i32>());
            for i in 0..b.num_rows() {
                if scope.value(i) != ns || branch.value(i) != MAIN {
                    continue;
                }
                new_main.insert(id.value(i));
                new_actors.push((id.value(i).to_string(), actor.value(i).to_string()));
                if let Some(p) = named.filter(|p| !p.is_null(i)) {
                    parents.extend(
                        p.value(i)
                            .split(',')
                            .map(str::trim)
                            .filter(|p| !p.is_empty()),
                    );
                }
            }
        }
        if added.commits.iter().any(|c| !new_main.contains(c.as_str()))
            || parents
                .iter()
                .any(|p| !self.committed.contains(*p) && !new_main.contains(p))
        {
            return Err("a merge");
        }
        let heads: BTreeSet<String> = self
            .heads
            .iter()
            .map(String::as_str)
            .chain(new_main.iter().copied())
            .filter(|c| !parents.contains(c))
            .map(str::to_string)
            .collect();
        step("ledger");
        let committed = self.committed.with(added.commits.iter().cloned());
        let actors = self.actors.with(new_actors);
        step("committed");
        // Every row a build would look at anew: those of the new files, and the new commits' rows wherever they are.
        // Retention hides an episode by any of its rows, committed or not; one under a source a delete names stays when it
        // surely came after the delete, or its commit hasn't landed ([`UnderDeleted`]).
        let mut under_deleted = UnderDeleted::of(&self.source_deletes, &ledger, &now[0], &|c| {
            added.commits.contains(c)
        });
        let now_us = now_micros();
        let mut hidden: HashSet<String> = HashSet::new();
        // Records sent again but for their time age from their new rows too ([`Vis::only_added`]).
        let mut fresh_until = match (self.fresh_until, added.fresh_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // The committed rows among those, in table order: the new commits' wherever they are, and a new file's rows of
        // a commit main already held (written after it). Each is a new episode's (`only_added` refuses any other,
        // but one written again just as the state holds it, which changes nothing and is passed over).
        // Episode, source, document, occurred_at, recorded_at, ACL.
        type NewRow = (
            String,
            String,
            Option<String>,
            Option<i64>,
            Option<i64>,
            String,
        );
        let mut rows: Vec<NewRow> = vec![];
        for b in now[1].iter() {
            let in_new_file = new_batches.contains(&batch_id(b));
            let text = |c: &str| crate::text(b, c).expect(c);
            let (commit, id, source, acl) = (
                text("commit_id"),
                text("episode_id"),
                text("source"),
                text("acl"),
            );
            let document = b.column_by_name("document").map(|c| c.as_string::<i32>());
            let time = |c: &str| {
                b.column_by_name(c)
                    .expect(c)
                    .as_primitive::<TimestampMicrosecondType>()
                    .clone()
            };
            let (occurred, recorded) = (time("occurred_at"), time("recorded_at"));
            for i in 0..b.num_rows() {
                let of_new_commit = added.commits.contains(commit.value(i));
                if !in_new_file && !of_new_commit {
                    continue;
                }
                let (e, s) = (id.value(i), source.value(i));
                // Written again as the state holds it: nothing of it changed.
                if added.rewritten.contains(e) {
                    continue;
                }
                let at = (!occurred.is_null(i)).then(|| occurred.value(i));
                // Any row a build must decide on is left to it.
                if !under_deleted.stays(commit.value(i), s, at) {
                    return Err(UNDER_DELETED_SOURCE);
                }
                // Of a session forgotten before it landed; one forgotten since is looked for below, all of it.
                if in_forgotten(&self.forgotten_sessions, conversation(b, i), s) {
                    hidden.insert(e.to_string());
                }
                if let Some(age) = self.retention.max_age_us(s) {
                    let end = at.unwrap_or_default().saturating_add(age);
                    if end <= now_us {
                        hidden.insert(e.to_string());
                    } else {
                        fresh_until = Some(fresh_until.map_or(end, |f| f.min(end)));
                    }
                }
                if committed.contains(commit.value(i)) {
                    rows.push((
                        e.to_string(),
                        s.to_string(),
                        document
                            .filter(|d| !d.is_null(i))
                            .map(|d| d.value(i).to_string()),
                        at,
                        (!recorded.is_null(i)).then(|| recorded.value(i)),
                        acl.value(i).to_string(),
                    ));
                }
            }
        }
        if !under_deleted.unlanded() {
            return Err(UNDER_DELETED_SOURCE);
        }
        // A session forgotten since takes what this state holds of it, as well as what landed with the forget.
        let taken = of_sessions(&now[1], &added.sessions);
        let gone: Vec<&String> = taken
            .iter()
            .filter(|e| self.acls.contains_key(*e))
            .collect();
        if taken.iter().any(|e| {
            self.superseded.contains_key(e)
                || self.released.contains_key(e)
                || self.revived.contains_key(e)
        }) || (!taken.is_empty() && !retired.marks.is_empty())
        {
            return Err(SESSION_GONE);
        }
        hidden.extend(taken.iter().cloned());
        let mut forgotten_sessions = self.forgotten_sessions.clone();
        if !added.sessions.is_empty() {
            shared::edit(&mut forgotten_sessions, |f| {
                for (session, by) in each_forgotten(&added.sessions) {
                    forget_session(f, session, by.to_string());
                }
            });
        }
        step("episodes");
        // Each new episode under its newest ACL, as a build holds it (a forgotten one too, which grants no one).
        let mut new_acls = latest_acls(
            rows.iter()
                .map(|r| (r.0.clone(), r.4.unwrap_or(i64::MIN), split_list(&r.5)))
                .collect(),
        );
        new_acls.retain(|e, _| !hidden.contains(e));
        // Documents hold every committed version, hidden or not; the last row naming one says its document. One read
        // under a new ACL is held already, and only its readers changed.
        let (mut versions, mut newest) = (HashMap::new(), HashMap::new());
        for r in rows.iter().filter(|r| !added.reacled.contains(&r.0)) {
            if let Some(d) = &r.2 {
                Documents::keep(
                    &mut versions,
                    &mut newest,
                    &r.0,
                    d,
                    r.3.unwrap_or_default(),
                    r.4.unwrap_or(i64::MIN),
                );
            }
        }
        // Shared with this state unless a version was added or sent again.
        let redated_any = added
            .rewritten
            .iter()
            .any(|e| self.documents.of.contains_key(e));
        let documents = match versions.is_empty() && !redated_any {
            true => self.documents.clone(),
            false => {
                shared::shared(self.documents_after(&versions, &added.rewritten, now, &committed))
            }
        };
        step("documents");
        let replaced_sources: HashSet<&String> = self.superseded.values().collect();
        // Kinds, merges and the ACLs of replaced sources: shared with this state, but for what was added.
        let mut new_kinds = vec![];
        let (mut new_merges, mut new_source_acls) = (vec![], vec![]);
        let mut records: BTreeSet<&str> = BTreeSet::new();
        // A version written more than once counts once, as a build counts it.
        let mut counted: HashSet<&str> = HashSet::new();
        for (e, source, ..) in &rows {
            let Some(acl) = new_acls.get(e) else {
                continue;
            };
            if let Some(t) = episode_types::name_of_source(source) {
                new_kinds.push((
                    e.clone(),
                    (
                        t,
                        origin::Origin::of_source(source),
                        origin::sayer_id(source),
                    ),
                ));
            }
            if source.starts_with(MERGE_SOURCE) {
                new_merges.push(e.clone());
            }
            if source.starts_with(conflicts::SOURCE) {
                records.insert(e);
            }
            if replaced_sources.contains(source) && counted.insert(e) {
                new_source_acls.push((source.clone(), acl.clone()));
            }
        }
        let kinds = self.kinds.with(new_kinds);
        let mut merges = self.merges.clone();
        if !new_merges.is_empty() {
            shared::edit(&mut merges, |m| m.extend(new_merges));
        }
        let mut source_acls = self.source_acls.clone();
        if !new_source_acls.is_empty() {
            shared::edit(&mut source_acls, |s| {
                for (source, acl) in new_source_acls {
                    s.entry(source).or_default().push(acl);
                }
            });
        }
        // A new record of a conflict or a restatement only adds to what is recorded ([`conflicts::recorded`],
        // [`corroboration::recorded`]): its pair, and the earliest record of a restatement.
        step("kinds");
        // Shared with this state unless a record was added.
        let (conflicts, restated) = match records.is_empty() {
            true => (self.conflicts.clone(), self.restated.clone()),
            false => {
                let (mut conflicts, mut restated) =
                    ((**self.conflicts).clone(), (**self.restated).clone());
                for r in records {
                    let Some((key, at)) = versions.get(r) else {
                        continue;
                    };
                    let (key, at) = (key.as_str(), *at);
                    if let Some((a, b)) = conflicts::named(key)
                        && a != b
                    {
                        for (x, y) in [(a, b), (b, a)] {
                            let to = conflicts.entry(FactId::from(x)).or_default();
                            if !to.iter().any(|t| t == y) {
                                to.push(FactId::from(y));
                            }
                        }
                    }
                    if let Some((fact, episode)) = corroboration::named(key) {
                        let to = restated.entry(FactId::from(fact)).or_default();
                        match to.iter_mut().find(|(_, e)| e == episode) {
                            Some(seen) => seen.0 = seen.0.min(at),
                            None => to.push((at, episode.to_string())),
                        }
                    }
                }
                (shared::shared(conflicts), shared::shared(restated))
            }
        };
        step("conflicts");
        // The ACLs and their index, shared with this state unless an episode was added or read under a new ACL
        // ([`Added::reacled`]): one read under a new ACL keeps its ordinal, granted by the new ACL's entries.
        let index = match new_acls.is_empty() {
            true => self.index.clone(),
            false => {
                let (changed, fresh): (Vec<_>, Vec<_>) = new_acls
                    .iter()
                    .partition(|(e, _)| self.index.ordinal(e).is_some());
                match changed.is_empty() {
                    true => shared::shared(self.index.extended(fresh)),
                    false => shared::shared(self.index.reacled(changed).extended(fresh)),
                }
            }
        };
        step("index");
        // Shared with this state unless an episode was added; else this state's (where they were made) with the
        // added ones: `index` keeps every ordinal it had and numbers the added after them.
        let kind_ordinals = match (new_acls.is_empty(), self.kind_ordinals.get()) {
            (true, _) => self.kind_ordinals.clone(),
            (false, None) => Arc::default(),
            (false, Some(before)) => {
                let mut next = before.clone();
                for e in new_acls.keys() {
                    if let (Some((t, ..)), Some(o)) = (kinds.get(e), index.ordinal(e)) {
                        next.entry(*t).or_default().insert(o);
                    }
                }
                Arc::new(std::sync::OnceLock::from(next))
            }
        };
        // Whose each forgotten episode is and which document's: as this state has them, where no row is of one.
        let of_forgotten = rows.iter().map(|r| &r.0).chain(&added.rewritten);
        let forgotten_by = match of_forgotten.into_iter().any(|e| self.is_forgotten(e))
            || new_acls.values().any(|acl| only_forgotten(acl))
        {
            true => Arc::default(),
            false => self.forgotten_by.clone(),
        };
        let acls = self.acls.with(new_acls);
        step("acls");
        let mut retracted = self.retracted.clone();
        if !hidden.is_empty() {
            shared::edit(&mut retracted, |r| r.extend(hidden));
        }
        let closures = match closed {
            true => shared::shared(closures_of(&now[CLOSED], &committed)),
            false => self.closures.clone(),
        };
        step("closures");
        let mut next = Vis {
            committed,
            acls,
            index,
            quotes: self.quotes.clone(),
            schema: self.schema.clone(),
            schemas: self.schemas.clone(),
            closures,
            merges,
            approved: self.approved.clone(),
            conflicts,
            restated,
            documents,
            kinds,
            kind_ordinals,
            forgotten_by,
            retracted,
            superseded: self.superseded.clone(),
            revived: self.revived.clone(),
            released: self.released.clone(),
            retracted_facts: self.retracted_facts.clone(),
            retraction_targets: self.retraction_targets.clone(),
            source_deletes: self.source_deletes.clone(),
            forgotten_sessions,
            forgotten: self.forgotten.clone(),
            retention: self.retention.clone(),
            fresh_until,
            heads: heads.into_iter().collect(),
            actors,
            removals: self.removals,
            source_acls,
            replaced_acls: self.replaced_acls.clone(),
            replaced_aged: self.replaced_aged.clone(),
            ledger_print: print,
            built_at: read_at,
            full_at: self.full_at,
            since: self.since,
            build: next_build(),
            own: Default::default(),
        };
        if !gone.is_empty() {
            next.let_go(&gone);
            if !next.source_acls.is_empty() {
                next.source_acls = shared::shared(next.source_acls_in(&now[1]));
            }
        }
        next.counted();
        // An episode read under a new ACL: a reader it no longer grants loses it, a loss a build counts
        // ([`Vis::lost_since`]), which drops every answer kept as of this state. So is one of a session forgotten.
        if !(added.reacled.is_empty() && gone.is_empty() && added.sessions.is_empty())
            && let Some(why) = next.lost_since(self)
        {
            eprintln!("memstore: {ns} lost something ({why}): its kept metric answers go");
            next.removals = fresh_removals();
        }
        step("rest");
        if !retired.marks.is_empty() {
            next = self.retired(next, ns, now, &new_batches, &added.commits, retired)?;
            step("retired");
        }
        Ok((next, steps))
    }

    /// The retraction rows of the commits `new` (this scope's commits to main since this state was built from
    /// `was`), when each only retires an episode a newer version of its source replaced ([`Store::supersede`]): the
    /// episodes retired, each with the commits that retired it and the earlier committed retirements of it. A
    /// retraction table rewritten, a delete, a release, a fact retracted, an extractor withdrawn, or a row added since
    /// to a commit this state holds is built for, as before ([`SIDE_WRITTEN`], [`SIDE_COMMITTED`]). Rows of commits not
    /// in the ledger yet take nothing away until their commit lands.
    fn retirements(
        &self,
        was: &Arc<Vec<RecordBatch>>,
        now: &Arc<Vec<RecordBatch>>,
        new: &HashSet<String>,
    ) -> std::result::Result<Retirements, &'static str> {
        let (written, committed) = (SIDE_WRITTEN[RETRACTED - 2], SIDE_COMMITTED[RETRACTED - 2]);
        let mut out = Retirements::default();
        let grew = match Arc::ptr_eq(was, now) {
            true => HashSet::new(),
            false => added_batches(was, now)
                .ok_or(written)?
                .into_iter()
                .map(batch_id)
                .collect(),
        };
        if new.is_empty() && grew.is_empty() {
            return Ok(out);
        }
        let mut prior: Vec<(String, String)> = vec![];
        for b in now.iter() {
            let in_new_file = grew.contains(&batch_id(b));
            let commit = string_column(b, "commit_id");
            let col = |c: &str| text(b, c);
            let flag = |c: &str| b.column_by_name(c).map(|a| a.as_boolean().clone());
            let (episode, source, fact, prefix) = (
                col("episode_id"),
                col("source"),
                col("fact_id"),
                col("actor_prefix"),
            );
            let (superseded, released) = (flag("superseded"), flag("released"));
            let set = |t: &Option<Text>, i: usize| t.as_ref().is_some_and(|t| !t.is_null(i));
            let on = |f: &Option<arrow_array::BooleanArray>, i: usize| {
                f.as_ref().is_some_and(|f| !f.is_null(i) && f.value(i))
            };
            for i in 0..b.num_rows() {
                let c = commit.value(i);
                let is_new = new.contains(c);
                if !is_new {
                    if in_new_file && self.committed.contains(c) {
                        return Err(committed);
                    }
                    // A retirement this state holds, of an episode one of the new commits may retire again.
                    if self.committed.contains(c)
                        && set(&episode, i)
                        && !set(&source, i)
                        && (on(&superseded, i) || on(&released, i))
                    {
                        let e = episode.as_ref().expect("episode_id").value(i);
                        prior.push((e.to_string(), c.to_string()));
                    }
                    continue;
                }
                // Only a row naming one episode and nothing else, marked superseded and not released.
                if !set(&episode, i)
                    || set(&source, i)
                    || set(&fact, i)
                    || set(&prefix, i)
                    || !on(&superseded, i)
                    || on(&released, i)
                {
                    return Err(committed);
                }
                let e = episode.as_ref().expect("episode_id").value(i);
                out.marks
                    .entry(e.to_string())
                    .or_default()
                    .push(c.to_string());
            }
        }
        for (e, c) in prior {
            if out.marks.contains_key(&e) {
                out.prior.entry(e).or_default().push(c);
            }
        }
        Ok(out)
    }

    /// `next`, this state made up to the tables `now` with all but the retraction rows of the new commits `new`
    /// applied ([`Vis::extended`]), with the episodes `retired` names retired as a build retires them
    /// ([`retracted`]): out of the ACLs, the index and the kinds (so no reader sees them, nor a fact, quote, passage
    /// or hit of theirs), in the retracted and superseded versions, each with the ACL it had and its source, and
    /// with the ACLs of the versions of the sources that now have one replaced counted again. Only for an episode
    /// current here whose rows are all of commits this state holds (or that never landed), older in the ledger than
    /// every new retirement,
    /// and that is no record of a conflict or a restatement: anything else is built for, as is a retirement that
    /// leaves one of its readers without a newer version (a loss, [`Vis::lost_since`]), so the state made holds
    /// what a build holds and loses nothing a build wouldn't count.
    fn retired(
        &self,
        mut next: Vis,
        ns: &str,
        now: &[Arc<Vec<RecordBatch>>; 8],
        new_batches: &HashSet<usize>,
        new: &HashSet<String>,
        retired: Retirements,
    ) -> std::result::Result<Vis, &'static str> {
        let Retirements { marks, prior } = retired;
        // Said in the build's slow-build line, as the reason it was built in full.
        let refused = |why: &'static str| Err(why);
        // Current here, and retired by these commits alone or, written again since an earlier retirement, current
        // again: a build gives each its newest retirement, these.
        for e in marks.keys() {
            let held = self.acls.contains_key(e)
                && !self.retracted.contains(e)
                && !self.superseded.contains_key(e)
                && !self.released.contains_key(e);
            if !held || prior.contains_key(e) != self.revived.contains_key(e) {
                return refused("a version retired that isn't current");
            }
        }
        // Each retired episode's rows: none new, its source the last committed row's in table order (as a build
        // takes it), and the commits that wrote it.
        let mut source_of: HashMap<&str, &str> = HashMap::new();
        let mut older: HashSet<&str> = prior.values().flatten().map(String::as_str).collect();
        let mut unheld: HashSet<&str> = HashSet::new();
        for b in now[1].iter() {
            let in_new_file = new_batches.contains(&batch_id(b));
            let (commit, id, source) = (
                string_column(b, "commit_id"),
                string_column(b, "episode_id"),
                string_column(b, "source"),
            );
            for i in 0..b.num_rows() {
                let e = id.value(i);
                if !marks.contains_key(e) {
                    continue;
                }
                let c = commit.value(i);
                if in_new_file || new.contains(c) {
                    return refused("a retired version written again");
                }
                // A row of a commit this state doesn't hold: one whose commit never landed (rows are written before
                // their commit, which may fail) counts for no build, but another branch's or a withdrawn one is one
                // a build may read otherwise ([`retracted`] reads withdrawn commits too). Told apart below, by
                // whether the ledger names the commit.
                if !self.committed.contains(c) {
                    unheld.insert(c);
                    continue;
                }
                let s = source.value(i);
                if s.starts_with(conflicts::SOURCE) {
                    return refused("a record of a conflict retired");
                }
                source_of.insert(e, s);
                older.insert(c);
            }
        }
        if marks.keys().any(|e| !source_of.contains_key(e.as_str())) {
            return refused("a version retired that isn't current");
        }
        // Every retirement later in the ledger than every commit of what it retires: so none of them is current
        // again ([`Retracted::revived`]), and it, not an earlier release, says how each is held. Told from every
        // ledger row of the commits, as a commit's time is its row's.
        let retiring: HashSet<&str> = marks.values().flatten().map(String::as_str).collect();
        let (mut latest_older, mut first_retiring) = (i64::MIN, i64::MAX);
        let mut timed: HashSet<&str> = HashSet::new();
        for b in now[0].iter() {
            let (scope, commit) = (string_column(b, "scope"), string_column(b, "commit_id"));
            let at = b
                .column_by_name("recorded_at")
                .expect("recorded_at")
                .as_primitive::<TimestampMicrosecondType>();
            for i in 0..b.num_rows() {
                if scope.value(i) != ns {
                    continue;
                }
                let c = commit.value(i);
                let t = match at.is_null(i) {
                    true => 0,
                    false => at.value(i),
                };
                if let Some(&c) = retiring.get(c) {
                    first_retiring = first_retiring.min(t);
                    timed.insert(c);
                }
                if older.contains(c) {
                    latest_older = latest_older.max(t);
                }
                if unheld.contains(c) {
                    return refused(
                        "a retired version with rows of a commit this state doesn't hold",
                    );
                }
            }
        }
        if timed.len() != retiring.len() || latest_older >= first_retiring {
            return refused("a retirement not past what it retires");
        }
        let gone: Vec<&String> = marks.keys().collect();
        next.let_go(&gone);
        if gone.iter().any(|e| next.revived.contains_key(*e)) {
            shared::edit(&mut next.revived, |r| {
                for e in &gone {
                    r.remove(*e);
                }
            });
        }
        shared::edit(&mut next.retracted, |r| r.extend(marks.keys().cloned()));
        shared::edit(&mut next.superseded, |s| {
            for e in &gone {
                s.insert((*e).clone(), source_of[e.as_str()].to_string());
            }
        });
        shared::edit(&mut next.replaced_acls, |r| {
            for e in &gone {
                r.insert((*e).clone(), self.acls[e.as_str()].clone());
            }
        });
        next.source_acls = shared::shared(next.source_acls_in(&now[1]));
        // A retirement that leaves a reader of the version without a newer one is a loss, which a build counts
        // ([`Vis::lost_since`]): built for, so the state served says so.
        for e in &gone {
            let old = &self.acls[e.as_str()];
            let kept = next
                .source_acls
                .get(source_of[e.as_str()])
                .is_some_and(|now| {
                    !now.is_empty() && now.iter().all(|acl| old.iter().all(|a| acl.contains(a)))
                });
            if !kept {
                return refused("a version retired from some of its readers");
            }
        }
        next.counted();
        Ok(next)
    }

    /// [`Vis::source_acls`] of this state's `episodes`, counted as a build counts them: one per current version, under the
    /// first source with a replaced version a row of it names, in table order.
    fn source_acls_in(&self, episodes: &[RecordBatch]) -> HashMap<String, Vec<Vec<String>>> {
        let replaced: HashSet<&str> = self.superseded.values().map(String::as_str).collect();
        let mut counted: HashSet<&str> = HashSet::new();
        let mut out: HashMap<String, Vec<Vec<String>>> = HashMap::new();
        for b in episodes {
            let (commit, id, source) = (
                string_column(b, "commit_id"),
                string_column(b, "episode_id"),
                string_column(b, "source"),
            );
            for i in 0..b.num_rows() {
                let (e, s) = (id.value(i), source.value(i));
                if !replaced.contains(s) || counted.contains(e) {
                    continue;
                }
                let Some(acl) = self.acls.get(e) else {
                    continue;
                };
                if !self.committed.contains(commit.value(i)) {
                    continue;
                }
                counted.insert(e);
                out.entry(s.to_string()).or_default().push(acl.clone());
            }
        }
        out
    }

    /// Takes episodes `gone`, which this state holds, out of what readers are served.
    fn let_go(&mut self, gone: &[&String]) {
        if gone.iter().any(|e| self.is_forgotten(e)) {
            self.forgotten_by = Arc::default();
        }
        // Their ordinals, before the index forgets them.
        let ordinals: Vec<u32> = gone.iter().filter_map(|e| self.index.ordinal(e)).collect();
        self.acls = self.acls.without(gone.iter().copied());
        self.index = shared::shared(self.index.without(gone.iter().copied()));
        self.kinds = self.kinds.without(gone.iter().copied());
        self.kind_ordinals = match self.kind_ordinals.get() {
            None => Arc::default(),
            Some(by_kind) => {
                let mut by_kind = by_kind.clone();
                for b in by_kind.values_mut() {
                    for o in &ordinals {
                        b.remove(*o);
                    }
                }
                by_kind.retain(|_, b| !b.is_empty());
                Arc::new(std::sync::OnceLock::from(by_kind))
            }
        };
        if gone.iter().any(|e| self.merges.contains(*e)) {
            shared::edit(&mut self.merges, |m| {
                for e in gone {
                    m.remove(*e);
                }
            });
        }
    }

    /// [`Vis::extended`]'s documents: this state's, with the versions `versions` added (episode → document and time),
    /// and those of the episodes `rewritten` (sent again) dated again from their newest committed rows in `now`.
    /// They share this state's, but for the episodes and documents that changed: copied whole only when a document
    /// lost its last version to another (an episode sent again under another document).
    fn documents_after(
        &self,
        versions: &HashMap<String, (String, i64)>,
        rewritten: &HashSet<String>,
        now: &[Arc<Vec<RecordBatch>>; 8],
        committed: &impl shared::Holds,
    ) -> Documents {
        let held = &self.documents;
        // What changed: each episode's document, and each document's versions (newest first).
        let mut of: HashMap<String, String> = HashMap::new();
        let mut touched: HashMap<String, Vec<(i64, String)>> = HashMap::new();
        fn versions_of<'a>(
            touched: &'a mut HashMap<String, Vec<(i64, String)>>,
            held: &Documents,
            d: &str,
        ) -> &'a mut Vec<(i64, String)> {
            touched
                .entry(d.to_string())
                .or_insert_with(|| held.versions.get(d).cloned().unwrap_or_default())
        }
        for (e, (d, at)) in versions {
            of.insert(e.to_string(), d.to_string());
            let v = versions_of(&mut touched, held, d);
            v.push((*at, e.to_string()));
            v.sort_by(|a, b| b.cmp(a));
        }
        // A version sent again but for its time takes the time of its newest committed row, as a build dates it
        // ([`Documents::build`]): its rows are read again, those of the versions sent again alone.
        let redated: HashSet<&str> = rewritten
            .iter()
            .map(String::as_str)
            .filter(|e| of.contains_key(*e) || held.of.contains_key(*e))
            .collect();
        if !redated.is_empty() {
            let (mut dated, mut newest) = (HashMap::new(), HashMap::new());
            for b in now[1].iter() {
                let docs = optional_strings(b, "document");
                if docs.iter().all(Option::is_none) {
                    continue;
                }
                let (commit, id) = (strings(b, "commit_id"), strings(b, "episode_id"));
                let (occurred, recorded) =
                    (timestamps(b, "occurred_at"), timestamps(b, "recorded_at"));
                for i in 0..b.num_rows() {
                    if let Some(d) = &docs[i]
                        && redated.contains(id[i].as_str())
                        && committed.contains(&commit[i])
                    {
                        Documents::keep(
                            &mut dated,
                            &mut newest,
                            &id[i],
                            d,
                            occurred[i].unwrap_or_default(),
                            recorded[i].unwrap_or(i64::MIN),
                        );
                    }
                }
            }
            for (e, (d, at)) in dated {
                let was = of.get(&e).or_else(|| held.of.get(&e)).cloned();
                of.insert(e.clone(), d.clone());
                if let Some(was) = was
                    && (touched.contains_key(&was) || held.versions.contains_key(&was))
                {
                    versions_of(&mut touched, held, &was).retain(|(_, x)| *x != e);
                }
                let v = versions_of(&mut touched, held, &d);
                v.push((at, e));
                v.sort_by(|a, b| b.cmp(a));
            }
        }
        // A document left with no version is no document: rare, and the maps are made anew without it.
        if touched.values().any(Vec::is_empty) {
            let mut all_of: HashMap<String, String> = held
                .of
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            all_of.extend(of);
            let mut all: HashMap<String, Vec<(i64, String)>> = held
                .versions
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (d, v) in touched {
                match v.is_empty() {
                    true => all.remove(&d),
                    false => all.insert(d, v),
                };
            }
            return Documents {
                of: all_of.into(),
                versions: all.into(),
            };
        }
        Documents {
            of: held.of.with(of),
            versions: held.versions.with(touched),
        }
    }

    /// The first way this state differs from `full`, a build of the same tables: what [`Vis::extended`] promises
    /// is that there is none. Orders a build doesn't fix (episode ordinals, a list's order) don't count.
    fn same_as(&self, full: &Vis) -> Option<String> {
        self.same_as_after(full, None)
    }

    /// [`Vis::same_as`], for two states that follow the state whose removals are `prev`: each loss either counts is
    /// a number of its own ([`fresh_removals`]), so what must agree is whether one was counted.
    fn same_as_after(&self, full: &Vis, prev: Option<u64>) -> Option<String> {
        let both_lost = prev.is_some_and(|p| self.removals != p && full.removals != p);
        fn sets<V: Ord + Clone>(m: &HashMap<FactId, Vec<V>>) -> BTreeMap<&FactId, BTreeSet<V>> {
            m.iter()
                .map(|(k, v)| (k, v.iter().cloned().collect()))
                .collect()
        }
        fn sorted(m: &HashMap<String, Vec<Vec<String>>>) -> BTreeMap<&str, Vec<BTreeSet<&String>>> {
            m.iter()
                .map(|(k, v)| {
                    let mut v: Vec<BTreeSet<&String>> =
                        v.iter().map(|a| a.iter().collect()).collect();
                    v.sort();
                    (k.as_str(), v)
                })
                .collect()
        }
        let missing = |a: &Vis, b: &Vis| {
            a.acls
                .iter()
                .find(|(e, x)| b.acls.get(*e).is_none_or(|y| !same_readers(x, y)))
                .map(|(e, x)| format!("{e} {x:?} vs {:?}", b.acls.get(e)))
        };
        if let Some(d) = missing(self, full) {
            return Some(format!("acls: made {d}"));
        }
        if let Some(d) = missing(full, self) {
            return Some(format!("acls: built {d}"));
        }
        if let Some((d, v)) = full
            .documents
            .versions
            .iter()
            .find(|(d, v)| self.documents.versions.get(*d) != Some(*v))
        {
            return Some(format!(
                "document versions: {d} built {v:?} made {:?}",
                self.documents.versions.get(d)
            ));
        }
        let heads = |v: &Vis| v.heads.iter().cloned().collect::<BTreeSet<_>>();
        [
            (self.committed != full.committed, "committed"),
            (self.index.grants() != full.index.grants(), "index"),
            (self.quotes != full.quotes, "quotes"),
            (
                !self
                    .schemas
                    .iter()
                    .map(|s| &**s)
                    .eq(full.schemas.iter().map(|s| &**s)),
                "schemas",
            ),
            (self.closures != full.closures, "closures"),
            (self.merges != full.merges, "merges"),
            (self.approved != full.approved, "approved"),
            (sets(&self.conflicts) != sets(&full.conflicts), "conflicts"),
            (sets(&self.restated) != sets(&full.restated), "restated"),
            (self.documents.of != full.documents.of, "documents"),
            (
                self.documents.versions != full.documents.versions,
                "document versions",
            ),
            (self.kinds != full.kinds, "kinds"),
            (self.retracted != full.retracted, "retracted"),
            (self.superseded != full.superseded, "superseded"),
            (self.revived != full.revived, "revived"),
            (self.released != full.released, "released"),
            (
                self.retracted_facts != full.retracted_facts,
                "retracted facts",
            ),
            (
                self.retraction_targets != full.retraction_targets,
                "retraction targets",
            ),
            (self.source_deletes != full.source_deletes, "source deletes"),
            (
                self.forgotten_sessions != full.forgotten_sessions,
                "forgotten sessions",
            ),
            (self.retention != full.retention, "retention"),
            (self.fresh_until != full.fresh_until, "fresh until"),
            (heads(self) != heads(full), "heads"),
            (self.actors != full.actors, "actors"),
            (self.removals != full.removals && !both_lost, "removals"),
            (
                sorted(&self.source_acls) != sorted(&full.source_acls),
                "source acls",
            ),
            (self.replaced_acls != full.replaced_acls, "replaced acls"),
            (self.replaced_aged != full.replaced_aged, "replaced aged"),
            // Made as it is first asked for: one this state took from the last is what must agree.
            (
                self.forgotten_by.get().is_some()
                    && self.forgotten_named() != full.forgotten_named(),
                "forgotten by",
            ),
        ]
        .into_iter()
        .find_map(|(differs, what)| differs.then(|| what.to_string()))
    }

    /// This state, main's periodic full build ([`Store::full_build_later`]), holding each part that is equal to
    /// `held`'s (the state made from the last one, from the same tables) as `held` holds it: the same entries,
    /// shared rather than a second copy. A request pinned to `held` or a state made from it (an advice learn, for
    /// minutes) keeps its parts alive, and without this both whole states stay in memory until it lets go. Every
    /// part is equal to this state's, so a reader reads exactly what it reads here; a part that differs stays this
    /// state's. The index goes with the episode-type ordinals it numbers. None when no part is taken.
    fn with_parts_of(&self, held: &Vis) -> Option<(Vis, Vec<&'static str>)> {
        let mut taken: Vec<&'static str> = vec![];
        macro_rules! part {
            ($f:ident) => {{
                match self.$f == held.$f {
                    true => {
                        taken.push(stringify!($f));
                        held.$f.clone()
                    }
                    false => self.$f.clone(),
                }
            }};
        }
        let acls_same = self.acls == held.acls;
        let kinds_same = self.kinds == held.kinds;
        let (acls, index, kind_ordinals) = match acls_same
            && self.index.len() == held.index.len()
            && self.index.grants() == held.index.grants()
        {
            true => {
                taken.extend(["acls", "index"]);
                // Its episode-type ordinals are numbered by the index and read from the kinds.
                let kind_ordinals = match kinds_same {
                    true => held.kind_ordinals.clone(),
                    false => Arc::default(),
                };
                (held.acls.clone(), held.index.clone(), kind_ordinals)
            }
            false => (
                match acls_same {
                    true => {
                        taken.push("acls");
                        held.acls.clone()
                    }
                    false => self.acls.clone(),
                },
                self.index.clone(),
                self.kind_ordinals.clone(),
            ),
        };
        let kinds = match kinds_same {
            true => {
                taken.push("kinds");
                held.kinds.clone()
            }
            false => self.kinds.clone(),
        };
        let documents = match self.documents.of == held.documents.of
            && self.documents.versions == held.documents.versions
        {
            true => {
                taken.push("documents");
                held.documents.clone()
            }
            false => self.documents.clone(),
        };
        let mut next = Vis {
            committed: part!(committed),
            acls,
            index,
            quotes: part!(quotes),
            schema: self.schema.clone(),
            schemas: self.schemas.clone(),
            closures: part!(closures),
            merges: part!(merges),
            approved: part!(approved),
            conflicts: part!(conflicts),
            restated: part!(restated),
            documents,
            kinds,
            kind_ordinals,
            // Numbered by the index, whichever it took: made again.
            forgotten_by: Arc::default(),
            retracted: part!(retracted),
            superseded: part!(superseded),
            revived: part!(revived),
            released: part!(released),
            retracted_facts: part!(retracted_facts),
            retraction_targets: part!(retraction_targets),
            source_deletes: part!(source_deletes),
            forgotten_sessions: part!(forgotten_sessions),
            forgotten: part!(forgotten),
            retention: self.retention.clone(),
            fresh_until: self.fresh_until,
            heads: self.heads.clone(),
            actors: part!(actors),
            removals: self.removals,
            source_acls: part!(source_acls),
            replaced_acls: part!(replaced_acls),
            replaced_aged: part!(replaced_aged),
            ledger_print: self.ledger_print,
            built_at: self.built_at,
            full_at: self.full_at,
            since: self.since,
            build: self.build,
            own: Default::default(),
        };
        next.counted();
        (!taken.is_empty()).then_some((next, taken))
    }

    /// Whether this state lost anything a reader could read in `prev`, the state it follows: an episode,
    /// a fact or a commit `prev` held and this one doesn't, an episode's ACL changed (narrowed, or
    /// forgotten), or another retention or schema. Only additions since: false.
    ///
    /// A version a newer one of its source replaced (`replaces_source`) is no loss when every version of that
    /// source readers see now may be read by everyone who could read the old one: what was kept says what the
    /// older version said until someone asks anew. A newer version with a narrower ACL is a loss. Says which
    /// check found the loss.
    ///
    /// What was kept may hold a replaced version's text, so it goes when that version is deleted, forgotten,
    /// narrowed or aged out later.
    ///
    /// A record of an engine queue taken off it ([`Store::settle_queued`]: from entries no reader holds to others
    /// no reader holds) is no loss either: it took nothing from any reader.
    fn lost_since(&self, prev: &Vis) -> Option<&'static str> {
        let replaced = |e: &str, old: Option<&Vec<String>>| {
            let (Some(source), Some(old)) = (self.superseded.get(e), old) else {
                return false;
            };
            if self.replaced_acls.get(e) != Some(old) || self.replaced_aged.contains(e) {
                return false;
            }
            self.source_acls.get(source).is_some_and(|now| {
                !now.is_empty() && now.iter().all(|acl| old.iter().all(|a| acl.contains(a)))
            })
        };
        if self
            .retracted
            .iter()
            // Only one `prev` held: a new episode hidden as it lands (its source deleted, or past retention) was
            // never there to lose.
            .any(|e| {
                !prev.retracted.contains(e)
                    && prev.acls.contains_key(e)
                    && !replaced(e, prev.acls.get(e))
            })
        {
            return Some("an episode retracted, forgotten or aged out");
        }
        // Whatever episodes of it there are: what is logged of it may cite none.
        if each_forgotten(&self.forgotten_sessions)
            .any(|(of, by)| !holds_forgotten(&prev.forgotten_sessions, of, by))
        {
            return Some("a conversation forgotten whole");
        }
        if prev
            .superseded
            .keys()
            .any(|e| !self.superseded.contains_key(e) && self.retracted.contains(e))
        {
            return Some("a replaced version deleted");
        }
        if prev.replaced_acls.iter().any(|(e, acl)| {
            self.superseded.contains_key(e) && self.replaced_acls.get(e) != Some(acl)
        }) {
            return Some("a replaced version forgotten or narrowed");
        }
        if self
            .replaced_aged
            .iter()
            .any(|e| !prev.replaced_aged.contains(e))
        {
            return Some("a replaced version aged out");
        }
        if self
            .retracted_facts
            .iter()
            .any(|f| !prev.retracted_facts.contains(f))
        {
            return Some("a fact retracted");
        }
        if prev.committed.iter().any(|c| !self.committed.contains(c)) {
            return Some("a commit withdrawn");
        }
        // A record of an engine queue taken off it ([`Store::settle_queued`]) is no loss: no reader held an entry of
        // its ACL before, nor holds one after.
        let queued = |e: &str, was: &[String], now: &[String]| {
            queued_record(prev.documents.of.get(e).map(String::as_str), was)
                && queued_record(self.documents.of.get(e).map(String::as_str), now)
        };
        if prev.acls.iter().any(|(e, acl)| match self.acls.get(e) {
            Some(now) => now != acl && !queued(e, acl, now),
            None => !replaced(e, Some(acl)),
        }) {
            return Some("an ACL changed");
        }
        if self.retention != prev.retention {
            return Some("the retention changed");
        }
        if self.schemas.len() != prev.schemas.len() {
            return Some("the schema changed");
        }
        None
    }

    /// Whether an episode is gone for everyone: retracted, erased, or forgotten by its author (re-ACLed to
    /// [`FORGOTTEN`]). What rests on it (a logged answer, a run, feedback) goes with it.
    pub fn is_gone(&self, episode: &str) -> bool {
        self.is_retracted(episode) || self.acls.get(episode).is_none_or(|acl| only_forgotten(acl))
    }

    /// Whether something took the episode away, as opposed to it not being known yet: a delete or a release, its
    /// retention, or its author forgetting it. Not a newer version superseding it, which leaves the record in place.
    /// What rests on a taken episode (a session that kept it, a logged answer citing it) goes whole, not back to an
    /// earlier row of it: that row would bring back what was taken.
    pub fn is_taken(&self, episode: &str) -> bool {
        (self.is_retracted(episode) && !self.superseded.contains_key(episode))
            || self.is_forgotten(episode)
    }

    /// Whether `person` forgot their `conversation` ([`conversation_of`]) whole ([`SESSION_FORGOTTEN`]).
    pub fn forgot_conversation(&self, conversation: &str, person: &str) -> bool {
        forgot(&self.forgotten_sessions, conversation, person)
    }

    /// Whether `person` forgot any conversation whole ([`Vis::forgot_conversation`]).
    pub fn forgot_a_conversation(&self, person: &str) -> bool {
        let person = directory::user_id(person);
        each_forgotten(&self.forgotten_sessions).any(|(_, by)| by == person)
    }

    /// Whether anyone's conversation was forgotten whole ([`Vis::forgot_conversation`]).
    pub fn forgot_conversations(&self) -> bool {
        !self.forgotten_sessions.is_empty()
    }

    /// Whether its author forgot the episode (re-ACLed to [`FORGOTTEN`]).
    pub fn is_forgotten(&self, episode: &str) -> bool {
        self.acls
            .get(episode)
            .is_some_and(|acl| only_forgotten(acl))
    }

    /// The episodes their author forgot ([`Vis::is_forgotten`]) that `sayer` ([`Vis::episode_sayer`]) said.
    pub fn forgotten_by(&self, sayer: u64) -> impl Iterator<Item = &str> {
        let of = self.forgotten_index().sayer.get(&sayer);
        of.into_iter().flatten().filter_map(|&o| self.index.at(o))
    }

    /// The episodes their author forgot, whoever they are, that are versions of a document under `prefix`, each with
    /// that document.
    pub fn forgotten_under(&self, prefix: &str) -> impl Iterator<Item = (&str, &str)> {
        let documents = self.forgotten_index().document.range(prefix.to_string()..);
        documents
            .take_while(move |(d, _)| d.starts_with(prefix))
            .flat_map(|(d, of)| of.iter().map(move |&o| (d.as_str(), o)))
            .filter_map(|(d, o)| Some((d, self.index.at(o)?)))
    }

    /// [`Vis::forgotten_index`], each episode by its id: ordinals are a state's own.
    fn forgotten_named(&self) -> ForgottenNamed<'_> {
        let by = self.forgotten_index();
        let named = |of: &[u32]| of.iter().filter_map(|&o| self.index.at(o)).collect();
        (
            by.sayer.iter().map(|(s, of)| (*s, named(of))).collect(),
            (by.document.iter())
                .map(|(d, of)| (d.as_str(), named(of)))
                .collect(),
        )
    }

    fn forgotten_index(&self) -> &ForgottenBy {
        self.forgotten_by.get_or_init(|| {
            let mut by = ForgottenBy::default();
            for (e, o) in self.index.granted(FORGOTTEN) {
                if !self.is_forgotten(e) {
                    continue;
                }
                if let Some(sayer) = self.episode_sayer(e) {
                    by.sayer.entry(sayer).or_default().push(o);
                }
                if let Some(d) = self.document_of(e) {
                    by.document.entry(d.to_string()).or_default().push(o);
                }
            }
            let of = by.sayer.values_mut().chain(by.document.values_mut());
            of.for_each(Vec::shrink_to_fit);
            shared::Counted::new(by)
        })
    }

    /// Whether this state holds the episode at all, readable or not: one it doesn't may be committed since.
    pub fn knows_episode(&self, episode: &str) -> bool {
        self.acls.contains_key(episode)
    }

    /// Who made a committed commit.
    pub fn actor(&self, commit: &str) -> Option<&str> {
        self.actors.get(commit).map(String::as_str)
    }

    /// Whether a committed retraction removed this episode: a delete, or a newer version that superseded it
    /// (until it is written again).
    pub fn is_retracted(&self, episode: &str) -> bool {
        self.retracted.contains(episode)
    }

    /// The episodes only a newer version superseded, each with its source: hidden, and current again once
    /// written again.
    pub fn superseded(&self) -> &HashMap<String, String> {
        &self.superseded
    }

    /// The version of `document` this reader sees at `at` (microseconds since the epoch; `None` is
    /// now): the newest they may read that occurred by then, as (occurred_at, episode id).
    /// Of a session's conversation kept as one document, none older than one its author forgot
    /// ([`Vis::before_forgotten`]).
    pub fn version_at(
        &self,
        document: &str,
        who: &Principal,
        at: Option<i64>,
    ) -> Option<(i64, &str)> {
        let whole = whole_conversation(document);
        self.documents
            .versions
            .get(document)?
            .iter()
            // Newest first.
            .take_while(|(_, id)| !(whole && self.is_forgotten(id)))
            .find(|(t, id)| at.is_none_or(|at| *t <= at) && self.can_see_episode(id, who))
            .map(|(t, id)| (*t, id.as_str()))
    }

    /// Whether `episode` is a version of a session's conversation kept as one document ([`whole_conversation`]) from
    /// before one its author forgot: each version holds the one before it, so what was forgotten may be in both.
    pub fn before_forgotten(&self, episode: &str) -> bool {
        self.document_of(episode)
            .filter(|d| whole_conversation(d))
            .and_then(|d| self.documents.versions.get(d))
            .is_some_and(|versions| {
                versions
                    .iter()
                    .take_while(|(_, id)| id.as_str() != episode)
                    .any(|(_, id)| self.is_forgotten(id))
            })
    }

    /// Every committed version of each document under `prefix`, whoever may read it, newest first, by document
    /// (sorted): what forgetting one version of a document must take with it, and what a reader no longer reads.
    pub fn document_versions(&self, prefix: &str) -> Vec<(&str, Vec<&str>)> {
        let mut out: Vec<(&str, Vec<&str>)> = self
            .documents
            .versions
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.as_str(), v.iter().map(|(_, id)| id.as_str()).collect()))
            .collect();
        out.sort();
        out
    }

    /// Each document under `prefix` this reader sees a version of now, with that version ([`Vis::version_at`]), as
    /// (document, occurred_at, episode id), in no order.
    pub fn newest_under(&self, prefix: &str, who: &Principal) -> Vec<(&str, i64, &str)> {
        self.documents
            .versions
            .keys()
            .filter(|k| k.starts_with(prefix))
            .filter_map(|k| {
                let (at, id) = self.version_at(k, who, None)?;
                Some((k.as_str(), at, id))
            })
            .collect()
    }

    /// When version `id` of `document` occurred, if it is one.
    pub fn version_occurred(&self, document: &str, id: &str) -> Option<i64> {
        let versions = self.documents.versions.get(document)?;
        versions.iter().find(|(_, v)| v == id).map(|(at, _)| *at)
    }

    /// The document episode `id` is a version of, if any.
    pub fn document_of(&self, id: &str) -> Option<&str> {
        self.documents.of.get(id).map(String::as_str)
    }

    /// Whether search shows this episode at `at`: always, unless it is a version of a document and
    /// another version is the one [`Vis::version_at`] gives then.
    pub fn is_current(&self, episode_id: &str, who: &Principal, at: Option<i64>) -> bool {
        match self.documents.of.get(episode_id) {
            None => true,
            Some(d) => self
                .version_at(d, who, at)
                .is_some_and(|(_, id)| id == episode_id),
        }
    }

    /// The duplicate links this reader may read ([`DREAM_SAME`]): each linked fact with the one fact its group of
    /// duplicates goes by (facts linked to each other directly or through others are one group). Search serves
    /// one fact of a group and keeps the others with it, as it does facts with the same value.
    pub fn duplicates(&self, who: &Principal) -> HashMap<FactId, FactId> {
        let mut parent: HashMap<FactId, FactId> = HashMap::new();
        fn root<'a>(parent: &'a HashMap<FactId, FactId>, mut f: &'a FactId) -> FactId {
            while let Some(p) = parent.get(f).filter(|p| *p != f) {
                f = p;
            }
            f.clone()
        }
        for key in self.documents.versions.keys() {
            let Some((a, b)) = key
                .strip_prefix(DREAM_SAME)
                .and_then(|rest| rest.split_once('/'))
            else {
                continue;
            };
            if a == b || self.version_at(key, who, None).is_none() {
                continue;
            }
            let (a, b) = (FactId::from(a), FactId::from(b));
            for f in [&a, &b] {
                parent.entry(f.clone()).or_insert_with(|| f.clone());
            }
            let (ra, rb) = (root(&parent, &a), root(&parent, &b));
            // The smaller id leads, so the same links give the same groups however they are read.
            let (lead, other) = if ra <= rb { (ra, rb) } else { (rb, ra) };
            parent.insert(other, lead);
        }
        parent
            .keys()
            .map(|f| (f.clone(), root(&parent, f)))
            .collect()
    }

    /// The facts `fact_id` was recorded in conflict with ([`conflicts::PREFIX`]), whoever reads: what a reader is
    /// shown of them is [`conflicts::marks`]'s to decide.
    pub fn conflicts_of(&self, fact_id: &FactId) -> &[FactId] {
        self.conflicts.get(fact_id).map_or(&[], Vec::as_slice)
    }

    /// Every fact recorded in conflict with another, whoever reads: what a list of conflicts reads, rather than
    /// every fact of the scope.
    pub fn conflicted(&self) -> impl Iterator<Item = &FactId> {
        self.conflicts.keys()
    }

    /// The documents under `prefix` this reader sees a version of at `at`, sorted.
    fn documents_under(&self, prefix: &str, who: &Principal, at: Option<i64>) -> Vec<String> {
        let mut keys: Vec<String> = self
            .documents
            .versions
            .keys()
            .filter(|k| k.starts_with(prefix) && self.version_at(k, who, at).is_some())
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    /// The episodes this reader may see. Memoized on the reader for this snapshot, and shared
    /// across readers with the same closure.
    fn seen(&self, who: &Principal) -> Arc<roaring::RoaringBitmap> {
        let mut memo = who.seen.lock().unwrap();
        if let Some((id, b)) = memo.as_ref()
            && *id == self.index.id()
        {
            return b.clone();
        }
        let b = self.index.visible(&who.tokens);
        *memo = Some((self.index.id(), b.clone()));
        b
    }

    /// Every episode the reader may see, when there are at most `max`: a narrow reader's whole visible set,
    /// which search hands to the index as a prefilter instead of ranking everyone's and filtering after.
    /// `None` for a wide reader, who is filtered after ranking.
    pub fn narrow_episodes(&self, who: &Principal, max: usize) -> Option<Vec<String>> {
        self.index.ids_if_narrow(&self.seen(who), max)
    }

    /// Whether the reader may see a committed episode.
    /// An episode's type (`sales_call`, `slack_thread`, …), if this state holds it.
    pub fn episode_type(&self, episode: &str) -> Option<&'static str> {
        self.kinds.get(episode).map(|(t, _, _)| *t)
    }

    /// Where an episode's words came from, as its source says ([`origin::Origin::of_source`]); None for one this
    /// state doesn't hold, or one of the engine's own documents. A bot's message only its body marks
    /// ([`origin::Origin::of_episode`]) reads here as its source's.
    pub fn episode_origin(&self, episode: &str) -> Option<origin::Origin> {
        self.kinds.get(episode).map(|(_, o, _)| *o)
    }

    /// Who said what an episode holds ([`origin::sayer`]), as a number only this state compares; None for one this
    /// state doesn't hold, or one of the engine's own documents.
    /// Whether a reader is kept from `f`: retracted by id, or a copy of a sentence its sayer forgot
    /// ([`Vis::quotes_forgotten`]). For the readers that check facts without [`Vis::allows`] (sharing, dreams).
    pub fn withheld(&self, f: &Fact) -> bool {
        self.retracted_facts.contains(&f.fact_id) || self.quotes_forgotten(f)
    }

    /// Whether `f`, drawn only from one person's words, quotes a sentence they forgot ([`Store::forget_fact`]),
    /// or its value holds one (a note's own fact holds the whole note): a copy of a forgotten fact, extracted again
    /// from another record of the same words, stays hidden like the fact. A fact others' words support too stays.
    pub fn quotes_forgotten(&self, f: &Fact) -> bool {
        self.forgotten_in(&f.fact_id, &f.source_episodes, &f.value, f.quote.as_deref())
    }

    /// Whether a fact citing `episode` may quote a sentence its sayer forgot ([`Vis::quotes_forgotten`]): its sayer
    /// forgot something. A fact citing none such quotes nothing forgotten, whatever it says.
    pub fn may_be_forgotten(&self, episode: &str) -> bool {
        !self.forgotten.is_empty()
            && self
                .episode_sayer(episode)
                .is_some_and(|s| self.forgotten.contains_key(&s))
    }

    /// Whether the sayer of the episodes a fact cites forgot what it says ([`Store::forget_fact`]), as
    /// [`Reading::allows_row`] asks of a row read in place: if so, no reader reads that row in this state.
    pub fn forgets<S: AsRef<str>>(
        &self,
        fact_id: &FactId,
        sources: &[S],
        value: &str,
        quote: Option<&str>,
    ) -> bool {
        self.forgotten_in(fact_id, sources, value, quote)
    }

    /// The facts a committed closure ends for the readers who see its episode ([`Vis::valid_to`]).
    pub fn closed_facts(&self) -> impl Iterator<Item = &FactId> {
        self.closures.keys()
    }

    /// The episode's place in the state's index, whoever reads ([`Reading::sees`] is a reader's).
    pub fn episode_place(&self, episode: &str) -> Option<u32> {
        self.index.ordinal(episode)
    }

    /// Every ACL entry granting an episode of this state, with the places ([`Vis::episode_place`]) of the episodes it
    /// grants. A reader's [`Reading::sees_place`] is the places their entries grant, so places granted by the same
    /// entries are read by the same readers.
    pub fn entry_places(&self) -> impl Iterator<Item = (&str, &roaring::RoaringBitmap)> {
        self.index.entries()
    }

    /// [`Vis::quotes_forgotten`] of a fact's fields.
    fn forgotten_in<S: AsRef<str>>(
        &self,
        fact_id: &FactId,
        sources: &[S],
        value: &str,
        quote: Option<&str>,
    ) -> bool {
        if self.forgotten.is_empty() {
            return false;
        }
        // An episode of no sayer (the engine's own record, a dream's) speaks for no one: skipped. One no reader may
        // see already keeps the fact from them ([`Vis::allows`]).
        let mut by = None;
        for e in sources {
            let Some(s) = self.episode_sayer(e.as_ref()) else {
                continue;
            };
            if by.is_some_and(|b| b != s) {
                return false;
            }
            by = Some(s);
        }
        let Some(theirs) = by.and_then(|b| self.forgotten.get(&b)) else {
            return false;
        };
        let value = forgettable(value);
        let quote = quote
            .or_else(|| self.quotes.get(fact_id).map(String::as_str))
            .map(forgettable)
            .filter(|q| q.len() >= MIN_FORGOTTEN);
        theirs.iter().any(|q| {
            value.contains(q.as_str())
                || quote
                    .as_deref()
                    .is_some_and(|quote| quote.contains(q.as_str()) || q.contains(quote))
        })
    }

    /// Whether `text`, from an episode with `source`, holds a sentence its sayer forgot ([`Store::forget_fact`]):
    /// a passage holding one is left out of search.
    pub fn holds_forgotten(&self, source: &str, text: &str) -> bool {
        if self.forgotten.is_empty() {
            return false;
        }
        let Some(theirs) = self.forgotten.get(&origin::sayer_id(source)) else {
            return false;
        };
        let text = forgettable(text);
        theirs.iter().any(|q| text.contains(q.as_str()))
    }

    /// Whether a text from `source` may hold a sentence its sayer forgot ([`Vis::holds_forgotten`]): its sayer forgot
    /// something. Of any other source no text does, whatever it says, so it is shown without reading it to know.
    pub fn may_hold_forgotten(&self, source: &str) -> bool {
        !self.forgotten.is_empty() && self.forgotten.contains_key(&origin::sayer_id(source))
    }

    pub fn episode_sayer(&self, episode: &str) -> Option<u64> {
        self.kinds.get(episode).map(|(_, _, s)| *s)
    }

    /// The episodes that stated `fact_id` again where reconcile kept no fact of theirs ([`corroboration`]), each with
    /// when it happened, whoever reads.
    pub fn restated(&self, fact_id: &FactId) -> &[(i64, String)] {
        self.restated.get(fact_id).map_or(&[], Vec::as_slice)
    }

    /// The facts `episode` stated again ([`Vis::restated`] the other way round): what it said that memory already
    /// held, by fact id, whoever reads.
    pub fn restated_by(&self, episode: &str) -> Vec<&FactId> {
        self.restated
            .iter()
            .filter(|(_, eps)| eps.iter().any(|(_, e)| e == episode))
            .map(|(f, _)| f)
            .collect()
    }

    /// Where a fact's words came from: the strongest origin of the episodes it cites ([`origin::of_fact`]).
    pub fn fact_origin(&self, f: &Fact) -> Option<origin::Origin> {
        origin::of_fact(f, |e| self.episode_origin(e))
    }

    /// The episodes of type `kind` that `who` may read.
    pub fn episodes_of_type(&self, kind: &str, who: &Principal) -> BTreeSet<String> {
        self.kinds
            .iter()
            .filter(|(e, (t, _, _))| *t == kind && self.can_see_episode(e, who))
            .map(|(e, _)| e.clone())
            .collect()
    }

    /// How many episodes of each type `who` may read.
    /// Counted from each type's episodes ([`Vis::kind_ordinals`]) and the reader's, not episode by episode (251k
    /// lookups on a busy deployment, every session's start).
    pub fn episode_type_counts(&self, who: &Principal) -> BTreeMap<&'static str, usize> {
        let by_kind = self.kind_ordinals.get_or_init(|| {
            let mut by_kind = KindOrdinals::new();
            for (e, (t, _, _)) in self.kinds.iter() {
                if let Some(o) = self.index.ordinal(e) {
                    by_kind.entry(*t).or_default().insert(o);
                }
            }
            by_kind
        });
        let seen = self.seen(who);
        by_kind
            .iter()
            .map(|(t, b)| (*t, b.intersection_len(&seen) as usize))
            .filter(|(_, n)| *n > 0)
            .collect()
    }

    pub fn can_see_episode(&self, episode: &str, who: &Principal) -> bool {
        self.index
            .ordinal(episode)
            .is_some_and(|o| self.seen(who).contains(o))
    }

    /// The fact as this reader sees it: its quote filled in from `fact_quotes` when it was written
    /// without one, and its `valid_to` as [`Vis::valid_to`] gives it.
    /// The fact with its backfilled quote, whoever reads.
    pub fn with_quote(&self, mut f: Fact) -> Fact {
        if f.quote.is_none() {
            f.quote = self.quotes.get(&f.fact_id).map(SharedStr::from);
        }
        f
    }

    pub fn annotate(&self, mut f: Fact, who: &Principal) -> Fact {
        if f.quote.is_none() {
            f.quote = self.quotes.get(&f.fact_id).map(SharedStr::from);
        }
        f.valid_to = self.valid_to(&f, who);
        f
    }

    /// [`Vis::annotate`] of a fact shared with others ([`crate::fact_rows`]): the same fact when this reader's
    /// annotation changes nothing in it, else an annotated copy of its own.
    pub fn annotate_shared(&self, f: &Arc<Fact>, who: &Principal) -> Arc<Fact> {
        self.annotated(f, self.valid_to(f, who))
    }

    /// [`Vis::annotate_shared`] for a reader for whom the fact stops being true at `valid_to`.
    fn annotated(&self, f: &Arc<Fact>, valid_to: Option<i64>) -> Arc<Fact> {
        let quote = match f.quote {
            None => self.quotes.get(&f.fact_id),
            Some(_) => None,
        };
        if quote.is_none() && valid_to == f.valid_to {
            return f.clone();
        }
        let mut own = Fact::clone(f);
        if let Some(q) = quote {
            own.quote = Some(q.into());
        }
        own.valid_to = valid_to;
        Arc::new(own)
    }

    /// When the fact stops being true for this reader: its stored `valid_to`, or an earlier end
    /// from the newest committed closure whose episode the reader can see (a later closure
    /// corrects an earlier one). A closure the reader can't see is ignored for them, so it can
    /// neither end the fact nor override a closure they can see.
    pub fn valid_to(&self, f: &Fact, who: &Principal) -> Option<i64> {
        self.valid_to_where(f, |episode| self.can_see_episode(episode, who))
    }

    /// When the fact stops being true for a reader who sees the episodes `sees` names: as [`Vis::valid_to`], for a
    /// reader who isn't a principal (the operator's export reads every episode it keeps).
    pub fn valid_to_where(&self, f: &Fact, sees: impl Fn(&str) -> bool) -> Option<i64> {
        self.ends_where(&f.fact_id, f.valid_to, sees)
    }

    /// [`Vis::valid_to_where`] of a fact's id and stored `valid_to`.
    fn ends_where(
        &self,
        fact_id: &FactId,
        valid_to: Option<i64>,
        sees: impl Fn(&str) -> bool,
    ) -> Option<i64> {
        let closed = self
            .closures
            .get(fact_id)
            .into_iter()
            .flatten()
            .find(|(_, episode)| sees(episode))
            .map(|(end, _)| *end);
        match (valid_to, closed) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Whether a merge set this version aside, whoever reads: a closure from a merge record ends it (the record is
    /// readable by everyone who reads the version's sources). It never held on main, for anyone.
    pub fn closed_by_merge(&self, fact_id: &FactId) -> bool {
        self.closures
            .get(fact_id)
            .into_iter()
            .flatten()
            .any(|(_, episode)| self.merges.contains(episode))
    }

    /// Whether a person's decision approves `f` at `t` (`i64::MAX` reads as now): decided by then, not expired, and
    /// the fact not ended by then (by its own `valid_to` or any closure, whoever may read why): an ended approved
    /// value ranks as any other, so it never hides a newer one that holds.
    pub fn approved_at(&self, f: &Fact, t: i64) -> bool {
        let t = if t == i64::MAX { now_micros() } else { t };
        self.approved
            .get(&f.fact_id)
            .is_some_and(|(from, until)| *from <= t && t < *until)
            && f.valid_to.is_none_or(|e| e > t)
            && self
                .closures
                .get(&f.fact_id)
                .is_none_or(|c| c.iter().all(|(end, _)| *end > t))
    }

    /// How a version of a one-valued attribute ranks at `t`: the newest wins, save that a version a live decision
    /// approved wins over every version none approves, newer or not (the newest approved one among them), and a
    /// version that only waits ([`Vis::waits`]) loses to every version that doesn't. A reader ranks only the
    /// versions it may read (callers compare what [`Vis::allows`] lets through), so one who can't read the approved
    /// version gets the newest it can.
    pub fn rank<'a>(&self, f: &'a Fact, t: i64) -> (bool, bool, i64, &'a FactId) {
        (
            self.approved_at(f, t),
            !self.waits(f, t),
            f.valid_from,
            &f.fact_id,
        )
    }

    /// Whether `f` waits at `t` behind a value it disputes: only an agent wrote its words ([`origin`]), and it was
    /// recorded in conflict with a fact that was there before it ([`conflicts`]: the record names that one first),
    /// which nothing has ended by `t`. An agent's conclusion is no evidence that what was observed or stated
    /// stopped being true, so its newer value doesn't replace the older at read time: the older stays current, a
    /// read marks the dispute on it, and the person settles it (`resolve_conflict`, which ends one of the two).
    pub fn waits(&self, f: &Fact, t: i64) -> bool {
        let before = self.conflicts_of(&f.fact_id).iter().filter(|o| {
            self.documents
                .versions
                .contains_key(&format!("{}{o}/{}", conflicts::PREFIX, f.fact_id))
        });
        let open = |o: &FactId| {
            !self.retracted_facts.contains(o)
                && self
                    .closures
                    .get(o)
                    .is_none_or(|c| c.iter().all(|(end, _)| *end > t))
        };
        before.into_iter().any(open) && self.fact_origin(f) == Some(origin::Origin::Agent)
    }

    /// Whether, by `t`, a merge set this version aside for the other side's value of its key: a closure the
    /// reader can see comes from a merge record (any of them, so a later ordinary end doesn't undo it). Such a
    /// version never held on main once merged, so it supersedes nothing there (an ordinary end still leaves the
    /// older version superseded).
    pub fn lost_merge(&self, f: &Fact, who: &Principal, t: i64) -> bool {
        self.closures
            .get(&f.fact_id)
            .into_iter()
            .flatten()
            .any(|(end, episode)| {
                *end <= t && self.merges.contains(episode) && self.can_see_episode(episode, who)
            })
    }

    /// Committed on this branch, valid at `valid_at`, cites at least one episode, and the
    /// principal can see every episode it cites (D-6, fail closed).
    pub fn allows(&self, commit: &str, f: &Fact, who: &Principal, valid_at: Option<i64>) -> bool {
        !self.retracted_facts.contains(&f.fact_id)
            && !self.quotes_forgotten(f)
            && self.allows_parts(
                commit,
                Some(f.valid_from),
                self.valid_to(f, who),
                &f.source_episodes,
                lens_reads(&f.tags, who.lenses()),
                who,
                valid_at,
            )
    }

    /// `who`'s reading of this state, for a read that checks every row ([`Reading`]).
    pub fn reading<'a>(&'a self, who: &'a Principal) -> Reading<'a> {
        Reading {
            vis: self,
            seen: self.seen(who),
            lenses: who.lenses(),
            commit: std::cell::RefCell::new(None),
            cited: std::cell::RefCell::new(None),
            reused: std::cell::Cell::new(0),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn allows_parts<S: AsRef<str>>(
        &self,
        commit: &str,
        valid_from: Option<i64>,
        valid_to: Option<i64>,
        sources: &[S],
        lens_ok: bool,
        who: &Principal,
        valid_at: Option<i64>,
    ) -> bool {
        let seen = self.seen(who);
        allows_with(
            self.committed.contains(commit),
            lens_ok,
            valid_from,
            valid_to,
            sources,
            valid_at,
            |id| self.index.ordinal(id).is_some_and(|o| seen.contains(o)),
        )
    }
}

/// What [`Vis::allows`] decides of a fact's parts, beside the fact's own withholding: its commit committed, a lens
/// fact read only under its lens (`lens_ok`: [`lens_reads`]), valid at `valid_at` (any time: None), and citing at
/// least one episode, every one of which the reader `sees` (D-6, fail closed).
fn allows_with<S: AsRef<str>>(
    committed: bool,
    lens_ok: bool,
    valid_from: Option<i64>,
    valid_to: Option<i64>,
    sources: &[S],
    valid_at: Option<i64>,
    mut sees: impl FnMut(&str) -> bool,
) -> bool {
    if !committed || !lens_ok {
        return false;
    }
    if let Some(t) = valid_at
        && (valid_from.unwrap_or(i64::MIN) > t || valid_to.is_some_and(|end| end <= t))
    {
        return false;
    }
    !sources.is_empty() && sources.iter().all(|id| sees(id.as_ref()))
}

/// Episodes a fact cites, whether a reader sees every one, and their places ([`Reading::sees`]).
type CitedSeen = (Vec<String>, bool, Vec<u32>);

/// One reader's reading of a visibility state ([`Vis::reading`]), for a read that checks every row of a table: who
/// they may read is worked out once, not again for each row, and each episode is told by its place in the state's
/// index, which the reading hands back.
pub struct Reading<'a> {
    vis: &'a Vis,
    seen: Arc<roaring::RoaringBitmap>,
    /// The reader's lenses ([`Principal::lenses`]).
    lenses: &'a [Arc<str>],
    /// The last commit asked about and whether it is committed: a batch's rows mostly share one.
    commit: std::cell::RefCell<Option<(String, bool)>>,
    /// The last episodes a fact asked about cited, whether the reader sees every one, and their places: a batch's
    /// facts drawn from one episode come one after another.
    cited: std::cell::RefCell<Option<CitedSeen>>,
    /// How often the last cited episodes were asked about again.
    reused: std::cell::Cell<usize>,
}

impl Reading<'_> {
    /// The episode's place in the state's index, if the reader may read it ([`Vis::can_see_episode`]).
    pub fn sees(&self, episode: &str) -> Option<u32> {
        self.vis
            .index
            .ordinal(episode)
            .filter(|o| self.seen.contains(*o))
    }

    /// Whether the reader may read the episode at `place` in the state's index ([`Vis::episode_place`]).
    pub fn sees_place(&self, place: u32) -> bool {
        self.seen.contains(place)
    }

    /// Whether the reader reads a fact tagged `tags` (as the `tags` column holds them) for its lenses, as
    /// [`Reading::allows_row`] tells: every lens tag among them is one of the reader's lenses.
    pub fn reads_tags(&self, tags: Option<&str>) -> bool {
        lens_reads(
            &tags
                .map(|t| t.split(',').filter(|t| !t.is_empty()).collect::<Vec<_>>())
                .unwrap_or_default(),
            self.lenses,
        )
    }

    /// Whether `commit` is committed in the state.
    pub fn committed(&self, commit: &str) -> bool {
        let mut last = self.commit.borrow_mut();
        match &*last {
            Some((c, ok)) if c == commit => *ok,
            _ => {
                let ok = self.vis.committed.contains(commit);
                *last = Some((commit.to_string(), ok));
                ok
            }
        }
    }

    /// [`Vis::allows`] of a fact read in place, as every reading of all facts reads it, then [`Vis::annotate`]: None
    /// when the reader may not read it now, else when it stops being true for them ([`Vis::valid_to`]), with the
    /// places of the episodes it cites in `places` ([`Reading::sees`]).
    pub fn allows_row(&self, f: &FactRow, places: &mut Vec<u32>) -> Option<Option<i64>> {
        let vis = self.vis;
        let id = FactId::from(f.fact_id);
        if vis.retracted_facts.contains(&id)
            || vis.forgotten_in(&id, f.source_episodes, f.value, f.quote)
        {
            return None;
        }
        let ends = vis.ends_where(&id, f.valid_to, |e| self.sees(e).is_some());
        let sees_all = self.sees_all(f.source_episodes, places);
        let lens_ok = lens_reads(
            &f.tags
                .map(|t| t.split(',').filter(|t| !t.is_empty()).collect::<Vec<_>>())
                .unwrap_or_default(),
            self.lenses,
        );
        allows_with(
            self.committed(f.commit),
            lens_ok,
            Some(f.valid_from),
            ends,
            f.source_episodes,
            None,
            |_| sees_all,
        )
        .then_some(ends)
    }

    /// [`Vis::allows`] of a fact of a committed commit, then [`Vis::annotate_shared`]: the fact as the reader reads
    /// it, None when they may not. `sees_all` is whether they see every episode it cites ([`Reading::sees`]), and
    /// `may_be_forgotten` whether any of those is of someone who forgot something ([`Vis::may_be_forgotten`]), which a
    /// walk of every fact asks once for the facts that cite the same.
    fn shared(
        &self,
        f: &Arc<Fact>,
        sees_all: bool,
        may_be_forgotten: bool,
        valid_at: Option<i64>,
    ) -> Option<Arc<Fact>> {
        let vis = self.vis;
        if !sees_all
            || vis.retracted_facts.contains(&f.fact_id)
            || (may_be_forgotten && vis.quotes_forgotten(f))
        {
            return None;
        }
        let ends = vis.ends_where(&f.fact_id, f.valid_to, |e| self.sees(e).is_some());
        let lens_ok = lens_reads(&f.tags, self.lenses);
        if !allows_with(
            true,
            lens_ok,
            Some(f.valid_from),
            ends,
            &f.source_episodes,
            valid_at,
            |_| sees_all,
        ) {
            return None;
        }
        Some(vis.annotated(f, ends))
    }

    /// Whether the reader sees every episode in `cited`, with their places in `places` when they do.
    fn sees_all(&self, cited: &[&str], places: &mut Vec<u32>) -> bool {
        let mut last = self.cited.borrow_mut();
        places.clear();
        if let Some((ids, all, at)) = &*last
            && ids.len() == cited.len()
            && ids.iter().zip(cited).all(|(a, b)| a == b)
        {
            self.reused.set(self.reused.get() + 1);
            places.extend_from_slice(at);
            return *all;
        }
        let all = cited
            .iter()
            .all(|e| self.sees(e).map(|o| places.push(o)).is_some());
        *last = Some((
            cited.iter().map(|e| e.to_string()).collect(),
            all,
            places.clone(),
        ));
        all
    }

    /// How many facts asked about the same episodes as the fact before them ([`Reading::allows_row`]).
    pub fn reused(&self) -> usize {
        self.reused.get()
    }
}

/// What a stored row of an episode says that readers' memory rests on: its source, when it occurred, its document,
/// its subjects, whether its text is searched, and who may read it. A row written again that says the same as
/// the episode's newest row changes nothing a reader is served.
#[derive(Debug, PartialEq, Eq)]
struct RowSays {
    source: String,
    occurred_at: Option<i64>,
    document: Option<String>,
    about: Vec<String>,
    index_text: bool,
    acl: BTreeSet<String>,
}

impl RowSays {
    fn of(e: &Episode) -> Self {
        RowSays {
            source: e.source.clone(),
            occurred_at: Some(e.occurred_at),
            document: e.document.clone(),
            about: e.about.clone(),
            index_text: e.index_text,
            acl: e.acl.iter().cloned().collect(),
        }
    }

    /// What it says but when it occurred.
    fn but_time(&self) -> (&str, &Option<String>, &[String], bool, &BTreeSet<String>) {
        (
            &self.source,
            &self.document,
            &self.about,
            self.index_text,
            &self.acl,
        )
    }

    /// What it says but who may read it.
    fn but_acl(&self) -> (&str, &Option<i64>, &Option<String>, &[String], bool) {
        (
            &self.source,
            &self.occurred_at,
            &self.document,
            &self.about,
            self.index_text,
        )
    }

    /// Row `i` of an episodes batch (columns older files lack read as a new row of them would).
    fn at(b: &RecordBatch, i: usize) -> Self {
        let text = |c: &str| {
            text_of(b, c)
                .filter(|a| !a.is_null(i))
                .map(|a| a.value(i).to_string())
        };
        let occurred = b
            .column_by_name("occurred_at")
            .map(|a| a.as_primitive::<TimestampMicrosecondType>())
            .filter(|a| !a.is_null(i))
            .map(|a| a.value(i));
        let index_text = b
            .column_by_name("index_text")
            .map(|a| a.as_boolean())
            .filter(|a| !a.is_null(i))
            .is_none_or(|a| a.value(i));
        RowSays {
            source: text("source").unwrap_or_default(),
            occurred_at: occurred,
            document: text("document"),
            about: text("about").as_deref().map(split_list).unwrap_or_default(),
            index_text,
            acl: split_list(&text("acl").unwrap_or_default())
                .into_iter()
                .collect(),
        }
    }
}

/// A source's family, not its ids: `linear:…:<last>`; for what an author wrote ([`REMEMBER_SOURCE`]), its writer
/// too, the author left out: `mcp:…:claude-code:…:<session>` (a hook's note), `mcp:…:memstore:session:…:<session>`
/// (a session's record), `mcp:…:advice-trace:…:<session>`, `mcp:…:served`.
fn source_family(s: &str) -> String {
    let (Some((first, _)), Some((_, last))) = (s.split_once(':'), s.rsplit_once(':')) else {
        return s.chars().take(24).collect();
    };
    if first == s || last == first {
        return s.chars().take(24).collect();
    }
    // After the author: a service key's `key:<org>/<name>`, else an email.
    let written = s
        .strip_prefix(REMEMBER_SOURCE)
        .and_then(|r| r.strip_prefix(':'))
        .and_then(|r| match r.strip_prefix("key:") {
            Some(k) => k.split_once(':').map(|(_, w)| w),
            None => r.split_once(':').map(|(_, w)| w),
        })
        .filter(|w| *w != last);
    let Some(written) = written else {
        return format!("{first}:…:{last}");
    };
    let mut parts = written.split(':');
    let mut kind = parts.next().unwrap_or_default().to_string();
    // The engine's own records name what they are next: `memstore:session:`, `memstore:transcript:`.
    if kind == "memstore"
        && let Some(next) = parts.next()
    {
        kind = format!("{kind}:{next}");
    }
    format!("{first}:…:{kind}:…:{last}")
}

/// Says (at most once a minute a scope) why main doesn't hold an episode sent again but for its time
/// ([`Store::held_but_time`]): what its newest row on main says otherwise, or that it is an older version of its
/// document. Written, it makes the next read build the state in full ([`Vis::only_added`]).
fn say_not_held(ns: &str, e: &Episode, held: &RowSays, newest_version: bool) {
    static SAID: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
        std::sync::LazyLock::new(Mutex::default);
    {
        let mut said = SAID.lock().unwrap();
        if said
            .get(ns)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        said.insert(ns.to_string(), Instant::now());
    }
    let sent = RowSays::of(e);
    let mut differs: Vec<&str> = vec![];
    if held.source != sent.source {
        differs.push("source");
    }
    if held.document != sent.document {
        differs.push("document");
    }
    if held.about != sent.about {
        differs.push("subjects");
    }
    if held.index_text != sent.index_text {
        differs.push("text index");
    }
    if held.acl != sent.acl {
        differs.push(
            match (sent.acl.is_subset(&held.acl), held.acl.is_subset(&sent.acl)) {
                (true, false) => "readers (fewer)",
                (false, true) => "readers (more)",
                _ => "readers",
            },
        );
    }
    if !newest_version {
        differs.push("not its document's newest version");
    }
    eprintln!(
        "held check on {ns} main: {} sent again but not held: {} ({})",
        e.episode_id.chars().take(12).collect::<String>(),
        differs.join(", "),
        source_family(&e.source)
    );
}

/// The newest committed row of each of `ids` in `episodes`, as a build ranks rows (the newest recorded wins; rows
/// recorded at once are one state, their readers joined). Rows recorded at once that differ only in their time
/// (copies of one record sent at once, committed together) say it with no time: the record is held as the build
/// holds it, its time is not one of theirs, so it matches a row sent again but for its time ([`RowSays::but_time`])
/// and never one sent exactly. `None` for one whose rows recorded at once say different things but their readers
/// and time: a build's pick among them isn't one a rewrite can be said to match.
fn newest_rows(
    episodes: &[RecordBatch],
    committed: &impl shared::Holds,
    ids: &HashSet<&str>,
) -> HashMap<String, Option<RowSays>> {
    newest_rows_at(episodes, committed, ids)
        .into_iter()
        .map(|(id, (_, r))| (id, r))
        .collect()
}

/// When row `i` of an episodes batch was recorded (µs; the earliest time for none).
fn recorded_at(b: &RecordBatch, i: usize) -> i64 {
    let recorded = b
        .column_by_name("recorded_at")
        .expect("recorded_at")
        .as_primitive::<TimestampMicrosecondType>();
    match recorded.is_null(i) {
        true => i64::MIN,
        false => recorded.value(i),
    }
}

/// [`newest_rows`], each with when it was recorded.
fn newest_rows_at(
    episodes: &[RecordBatch],
    committed: &impl shared::Holds,
    ids: &HashSet<&str>,
) -> HashMap<String, (i64, Option<RowSays>)> {
    let mut newest: HashMap<String, (i64, Option<RowSays>)> = HashMap::new();
    for b in episodes {
        let text = |c: &str| crate::text(b, c).expect(c);
        let (commit, id) = (text("commit_id"), text("episode_id"));
        let recorded = b
            .column_by_name("recorded_at")
            .expect("recorded_at")
            .as_primitive::<TimestampMicrosecondType>();
        for i in 0..b.num_rows() {
            if !ids.contains(id.value(i)) || !committed.contains(commit.value(i)) {
                continue;
            }
            let at = if recorded.is_null(i) {
                i64::MIN
            } else {
                recorded.value(i)
            };
            let row = RowSays::at(b, i);
            match newest.get_mut(id.value(i)) {
                Some((seen, _)) if *seen > at => {}
                Some((seen, have)) if *seen == at => {
                    *have = have.take().and_then(|mut h| {
                        let mut row = row;
                        let mut acl = std::mem::take(&mut h.acl);
                        acl.append(&mut row.acl);
                        if h.occurred_at != row.occurred_at {
                            (h.occurred_at, row.occurred_at) = (None, None);
                        }
                        (h == row).then_some(RowSays { acl, ..h })
                    });
                }
                _ => {
                    newest.insert(id.value(i).to_string(), (at, Some(row)));
                }
            }
        }
    }
    newest
}

/// A scope's facts plan: the table it is of, the scan tasks of its data files, and what the next plan needs to read
/// only the manifests appended after it ([`Planned`]).
#[derive(Clone)]
struct Plan {
    /// When it was planned; none once an own write made it stale, after which it is never served, only planned on
    /// (but to a read [`behind_own_writes`]).
    at: Option<Instant>,
    /// When it was planned, kept when an own write makes it stale: how far behind a read behind own writes is.
    planned_at: Instant,
    table: Table,
    tasks: Vec<FileScanTask>,
    planned: Planned,
}

impl Plan {
    fn snapshot(&self) -> Option<&iceberg::spec::SnapshotRef> {
        self.table.metadata().current_snapshot()
    }
}
type DecodedFiles = HashMap<String, Arc<Vec<RecordBatch>>>;
/// The tables a visibility state was built from (see `Store::visibility_at`).
type VisStamp = [Arc<Vec<RecordBatch>>; 8];
/// Those tables by name, as [`Store::vis_tables`] reads them: a rewrite of any other table (facts, summaries)
/// leaves every visibility state as it was.
pub(crate) const VIS_TABLES: [&str; 8] = [
    LEDGER,
    EPISODES,
    QUOTES,
    SCHEMAS,
    CLOSURES,
    RETRACTIONS,
    RETENTION,
    governance::TABLE,
];
/// Those tables as read ([`Store::vis_tables`]): ledger, episodes, quotes, schemas, closures, retractions,
/// retention, governance.
type VisTables = (
    Snapshot,
    Snapshot,
    Snapshot,
    Arc<Vec<RecordBatch>>,
    Arc<Vec<RecordBatch>>,
    Arc<Vec<RecordBatch>>,
    Arc<Vec<RecordBatch>>,
    Arc<Vec<RecordBatch>>,
);
type CachedVis = (VisStamp, Arc<Vis>);
/// Branches' states other than main's a store keeps per scope ([`side_state`]).
const MAX_SIDE_STATES: usize = 2;
/// Pinned states a store keeps per scope ([`pinned_state`]): each is built in full, at main's size.
const MAX_PINNED_STATES: usize = 4;
/// Pinned states a store builds at once, whatever the scope ([`Store::pinned_builds`]).
const PINNED_BUILDS: usize = 2;

/// Whether a visibility key's branch is pinned to heads: a page's cursor, a pin or a workspace's snapshot
/// (`<branch>@<pin>`).
fn pinned_state(branch: &str) -> bool {
    branch.contains('@')
}

/// Whether a visibility key's branch is one other than main: a review's, a proposal's or a session's branch, not
/// main and not a pinned page of it.
fn side_state(branch: &str) -> bool {
    branch != MAIN && !branch.contains('@')
}

/// Held while one visibility state is built (see `Store::visibility_at`).
type VisBuild = Arc<tokio::sync::Mutex<()>>;
/// Per visibility key: its build's gate, and how many readers hold it ([`GateHeld`]).
type VisBuilds = Arc<Mutex<HashMap<(String, String), (VisBuild, usize)>>>;

/// A reader's hold on a visibility key's build gate. The gate stays in the map while anyone holds it, so every
/// reader of the key queues on the same gate and one build of it runs at a time; the last holder takes it out of
/// the map, however it ends (built, failed, or dropped by a client that gave up). Keys include every followed
/// cursor's pin, so none may stay behind.
struct GateHeld {
    builds: VisBuilds,
    key: (String, String),
    gate: VisBuild,
}

impl GateHeld {
    fn take(builds: &VisBuilds, key: &(String, String)) -> GateHeld {
        let mut all = builds.lock().unwrap();
        let (gate, holders) = all.entry(key.clone()).or_default();
        *holders += 1;
        GateHeld {
            builds: builds.clone(),
            key: key.clone(),
            gate: gate.clone(),
        }
    }
}

impl Drop for GateHeld {
    fn drop(&mut self) {
        let mut all = self.builds.lock().unwrap();
        if let Some((gate, holders)) = all.get_mut(&self.key)
            && Arc::ptr_eq(gate, &self.gate)
        {
            *holders -= 1;
            if *holders == 0 {
                all.remove(&self.key);
            }
        }
    }
}

/// A read session pinned to one ledger state (spec D-9): every read through it sees exactly
/// the commits (and episode ACLs) that were visible on its branch when it was pinned, however
/// many writers commit meanwhile. Rows removed since (an erasure) do disappear: the session
/// pins which commits count, not deleted data.
#[derive(Clone)]
pub struct Session {
    scope: Scope,
    branch: String,
    vis: Arc<Vis>,
    /// The time a session pinned to a snapshot reads as of (when it was taken): "now" in its queries and
    /// the recency its searches rank by, so the same reads give the same answers later.
    at: Option<i64>,
    /// A pinned session's index versions: its searches rank with the indexes as its snapshot recorded
    /// them, never with a later update's.
    index: Option<Arc<search::IndexPin>>,
}

/// What the first page of a paged answer read, carried by its cursor so every later page reads the same:
/// the branch's heads then (nothing committed after shows), the time it ranked as of, and the index
/// versions it searched.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PagePin {
    #[serde(rename = "h")]
    pub heads: Vec<String>,
    #[serde(rename = "t")]
    pub at: i64,
    /// The index versions it searched (none: a cursor from before index versions were carried).
    #[serde(rename = "i", default, skip_serializing_if = "Option::is_none")]
    pub index: Option<PageIndex>,
}

/// The dataset versions of each index part a page searched; empty for an index that wasn't there.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PageIndex {
    #[serde(rename = "f", default)]
    pub facts: BTreeMap<String, u64>,
    #[serde(rename = "p", default)]
    pub passages: BTreeMap<String, u64>,
}

impl PagePin {
    /// The pin as cursor text (URL-safe base64 of its JSON; it holds no '.').
    pub fn encode(&self) -> String {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(self).unwrap_or_default())
    }

    /// A pin from cursor text; none when it isn't one.
    pub fn decode(text: &str) -> Option<PagePin> {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(text)
            .ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

impl Session {
    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    /// The index versions a pinned session searches with; none for a session on the current indexes.
    pub fn index_pin(&self) -> Option<&search::IndexPin> {
        self.index.as_deref()
    }

    /// What a page read in this session, as of `at`, for its cursor ([`Session::resume`]): its heads, and the
    /// index versions it searches with now (none for a session pinned to a snapshot, whose are fixed).
    pub async fn page_pin(&self, store: &Store, at: i64) -> Result<PagePin> {
        let index = match self.index {
            Some(_) => None,
            None => Some(PageIndex {
                facts: search::current_versions(store, &self.scope).await?,
                passages: search::passages::current_versions(store, &self.scope).await?,
            }),
        };
        Ok(PagePin {
            heads: plain_commits(&self.vis.heads),
            at,
            index,
        })
    }

    /// This session as a cursor's first page read it: pinned to its heads, time and index versions, so a
    /// later page neither repeats nor skips what landed meanwhile, nor ranks with a later index update. A
    /// session already pinned to a snapshot stays as it is.
    pub async fn resume(&self, store: &Store, pin: &PagePin) -> Result<Session> {
        if self.at.is_some() {
            return Ok(self.clone());
        }
        let index = pin.index.as_ref().map(|i| {
            let pinned = |versions: &BTreeMap<String, u64>, config: search::IndexConfig| {
                (!versions.is_empty()).then(|| search::Coverage {
                    at: 0,
                    heads: BTreeMap::new(),
                    versions: versions.clone(),
                    config,
                })
            };
            search::IndexPin {
                facts: pinned(&i.facts, search::config()),
                passages: pinned(&i.passages, search::passages::config_of(store, &i.passages)),
            }
        });
        // One a server from before this made says them whole.
        let heads = plain_commits(&pin.heads);
        if heads == plain_commits(&self.vis.heads) {
            return Ok(Session {
                at: Some(pin.at),
                index: index.map(Arc::new),
                ..self.clone()
            });
        }
        let name = format!(
            "page-{}",
            &auth::hex(&Sha256::digest(heads.join(",").as_bytes()))[..16]
        );
        let heads = store.whole_commits(&self.scope, &heads).await?;
        store
            .pin_at(&self.scope, &self.branch, &name, &heads, pin.at, index)
            .await
    }

    /// Whether this session reads main as it is now (no branch, no snapshot or page pin): where the engine's
    /// own bookkeeping may be written from a read.
    pub fn on_main_now(&self) -> bool {
        self.branch == MAIN && self.at.is_none()
    }

    /// The time this session reads as of: its snapshot's, else now (µs since the epoch).
    pub fn now(&self) -> i64 {
        self.at.unwrap_or_else(now_micros)
    }

    /// The schema of the session's branch, if the scope has one.
    pub fn schema(&self) -> Option<Arc<schema::Schema>> {
        self.vis.schema.clone()
    }

    pub fn vis(&self) -> &Vis {
        &self.vis
    }

    /// The visibility state itself: the same one for every session pinned to the same ledger state.
    pub fn vis_arc(&self) -> &Arc<Vis> {
        &self.vis
    }

    pub async fn read(
        &self,
        store: &Store,
        who: &Principal,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        Ok(self
            .read_shared(store, who, valid_at)
            .await?
            .into_iter()
            .map(Arc::unwrap_or_clone)
            .collect())
    }

    /// [`Session::read`] without a copy of each fact: each is the store's decoded row ([`Store::fact_rows`]),
    /// shared with every other reader, unless this reader's view of it differs ([`Vis::annotate_shared`]).
    pub async fn read_shared(
        &self,
        store: &Store,
        who: &Principal,
        valid_at: Option<i64>,
    ) -> Result<Vec<Arc<Fact>>> {
        let rows = store.fact_rows(&self.scope.namespace()).await?;
        Ok(self.read_decoded(&rows, who, valid_at))
    }

    /// [`Session::read_shared`] of rows already decoded ([`Store::fact_rows`]): those the principal may read, as
    /// they read them.
    pub fn read_decoded(
        &self,
        rows: &FactRows,
        who: &Principal,
        valid_at: Option<i64>,
    ) -> Vec<Arc<Fact>> {
        let reading = self.vis.reading(who);
        // The last commit asked about, by its address (a batch's rows share theirs), and whether it is committed.
        let mut commit_ok: (Option<&Arc<str>>, bool) = (None, false);
        // The last episodes cited, whether the reader sees every one, and whether what a fact citing them says may be
        // forgotten: facts drawn from one episode mostly come one after another.
        let mut cited: (&[SharedStr], bool, bool) = (&[], false, false);
        let mut out = vec![];
        for (commit, f) in rows.iter() {
            if !commit_ok.0.is_some_and(|c| Arc::ptr_eq(c, commit)) {
                commit_ok = (Some(commit), reading.committed(commit));
            }
            if !commit_ok.1 {
                continue;
            }
            if *cited.0 != *f.source_episodes {
                cited = (
                    &f.source_episodes,
                    f.source_episodes.iter().all(|e| reading.sees(e).is_some()),
                    f.source_episodes
                        .iter()
                        .any(|e| self.vis.may_be_forgotten(e)),
                );
            }
            if let Some(f) = reading.shared(f, cited.1, cited.2, valid_at) {
                out.push(f);
            }
        }
        out
    }

    /// [`Session::read`] of the facts table's rows as already read (`rows`: [`Store::rows`] of its facts).
    pub fn read_rows(
        &self,
        rows: &[RecordBatch],
        who: &Principal,
        valid_at: Option<i64>,
    ) -> Vec<Fact> {
        rows.iter()
            .flat_map(|b| decode_facts(b, "source_episodes"))
            .filter(|(commit, f)| self.vis.allows(commit, f, who, valid_at))
            .map(|(_, f)| self.vis.annotate(f, who))
            .collect()
    }

    /// The facts matching `filter` that the principal may see, as [`Session::read`] gives them: read
    /// through the search index (its scalar indexes serve the filter) and the unindexed tail, so a read of
    /// a few entities or facts never decodes every fact in the scope.
    pub async fn read_where(
        &self,
        store: &Store,
        who: &Principal,
        filter: &search::Filter,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        // Superseded rows are read too unless only what is valid now is asked for.
        let history = valid_at != Some(i64::MAX);
        Ok(search::scan(store, &self.scope, filter, history)
            .await?
            .into_iter()
            .filter(|(commit, f)| self.vis.allows(commit, f, who, valid_at))
            .map(|(_, f)| self.vis.annotate(f, who))
            .collect())
    }

    /// [`Session::read_where`] for the facts whose `col` is one of `values`, a chunk of values per scan.
    pub async fn read_in(
        &self,
        store: &Store,
        who: &Principal,
        col: search::Col,
        values: &[String],
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        const CHUNK: usize = 500;
        let mut out = vec![];
        for chunk in values.chunks(CHUNK) {
            let filter = search::Filter::In(
                col,
                chunk.iter().map(|v| search::Lit::Str(v.clone())).collect(),
            );
            out.extend(self.read_where(store, who, &filter, valid_at).await?);
        }
        Ok(out)
    }

    pub async fn lookup(
        &self,
        store: &Store,
        who: &Principal,
        entity: &str,
        predicate: &str,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        self.key(store, who, search::Key::Entity(entity, predicate), valid_at)
            .await
    }

    pub async fn lookup_value(
        &self,
        store: &Store,
        who: &Principal,
        predicate: &str,
        value: &str,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        self.key(store, who, search::Key::Value(predicate, value), valid_at)
            .await
    }

    /// Top-`k` facts matching `query` the reader may see, valid at `valid_at` (None = any time),
    /// ordered by `rank` (see [`search::Rank`]).
    pub async fn search(
        &self,
        store: &Store,
        who: &Principal,
        query: &str,
        k: usize,
        valid_at: Option<i64>,
        rank: search::Rank,
    ) -> Result<Vec<search::Hit>> {
        search::search_with(
            store,
            &self.scope,
            &self.vis,
            self.index.as_deref(),
            who,
            query,
            k,
            valid_at,
            None,
            rank,
        )
        .await
    }

    /// [`Session::search`] restricted to facts matching `filter`, applied before ranking.
    #[allow(clippy::too_many_arguments)]
    pub async fn search_filtered(
        &self,
        store: &Store,
        who: &Principal,
        query: &str,
        k: usize,
        valid_at: Option<i64>,
        filter: &search::Filter,
        rank: search::Rank,
    ) -> Result<Vec<search::Hit>> {
        search::search_with(
            store,
            &self.scope,
            &self.vis,
            self.index.as_deref(),
            who,
            query,
            k,
            valid_at,
            Some(filter),
            rank,
        )
        .await
    }

    /// [`Session::search`] (restricted by `filter`, if any), and with `explain` the candidates the reader may read
    /// that aren't hits, and why ([`search::search_why`]).
    #[allow(clippy::too_many_arguments)]
    pub async fn search_why(
        &self,
        store: &Store,
        who: &Principal,
        query: &str,
        k: usize,
        valid_at: Option<i64>,
        filter: Option<&search::Filter>,
        rank: search::Rank,
        explain: bool,
    ) -> Result<(Vec<search::Hit>, Vec<search::Miss>)> {
        search::search_why(
            store,
            &self.scope,
            &self.vis,
            self.index.as_deref(),
            who,
            query,
            k,
            valid_at,
            filter,
            rank,
            explain,
        )
        .await
    }

    /// The graph walk alone, from the entities `origins` ([`search::search_walk`]): their facts and those one link from them the
    /// principal may read, ranked against `query`.
    #[allow(clippy::too_many_arguments)]
    pub async fn search_walk(
        &self,
        store: &Store,
        who: &Principal,
        query: &str,
        origins: &[String],
        k: usize,
        valid_at: Option<i64>,
        filter: Option<&search::Filter>,
        rank: search::Rank,
    ) -> Result<Vec<search::Hit>> {
        search::search_walk(
            store,
            &self.scope,
            &self.vis,
            self.index.as_deref(),
            who,
            query,
            origins,
            k,
            valid_at,
            filter,
            rank,
        )
        .await
    }

    /// Whether the session sees episode `episode_id` committed and the principal may read it.
    pub fn can_read_episode(&self, episode_id: &str, who: &Principal) -> bool {
        self.vis.can_see_episode(episode_id, who)
    }

    /// An episode's body, if the session sees it committed and the principal may read it.
    pub async fn episode_body(
        &self,
        store: &Store,
        who: &Principal,
        episode_id: &str,
    ) -> Result<Option<Vec<u8>>> {
        if !self.vis.can_see_episode(episode_id, who) {
            return Ok(None);
        }
        let table = &store.rows(&self.scope.namespace(), EPISODES).await?.table;
        let path = body_path(table, episode_id);
        if let Some(body) = bodies::get(&path) {
            return Ok(Some(body));
        }
        let input = table.file_io().new_input(&path)?;
        match input.read().await {
            Ok(body) => {
                bodies::put(&path, &body);
                Ok(Some(body.to_vec()))
            }
            // Deleted since this session's tables were read (a purge, or offboarding, in another process):
            // the episode is gone.
            Err(_) if !input.exists().await? => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// These episodes as the principal may read them: their source, when they happened and their bodies, read
    /// concurrently. What search shows a result's source as. One this session doesn't see committed, that the
    /// principal may not read, or whose body is gone is left out. The rest of each row (ACL, `about`) is empty.
    pub async fn episodes(
        &self,
        store: &Store,
        who: &Principal,
        ids: &[String],
    ) -> Result<HashMap<String, Episode>> {
        let mut found = self.episode_sources(store, who, ids).await?;
        if found.is_empty() {
            return Ok(HashMap::new());
        }
        let bodies = store
            .episode_bodies(&self.scope, found.keys().cloned().collect())
            .await?;
        Ok(bodies
            .into_iter()
            .filter_map(|(id, body)| {
                let (source, occurred_at) = found.remove(&id)?;
                let mut ep = Episode::new(&source, &body, &[]);
                ep.episode_id = id.clone();
                ep.occurred_at = occurred_at;
                Some((id, ep))
            })
            .collect())
    }

    /// These episodes' sources and when they happened, as (source, occurred_at) by id, for those this session sees
    /// committed and the principal may read. No body is read.
    pub async fn episode_sources(
        &self,
        store: &Store,
        who: &Principal,
        ids: &[String],
    ) -> Result<HashMap<String, (String, i64)>> {
        let wanted: HashSet<&str> = ids
            .iter()
            .map(String::as_str)
            .filter(|id| self.vis.can_see_episode(id, who))
            .collect();
        if wanted.is_empty() {
            return Ok(HashMap::new());
        }
        let mut found: HashMap<String, (String, i64)> = HashMap::new();
        for b in store
            .rows(&self.scope.namespace(), EPISODES)
            .await?
            .rows
            .iter()
        {
            let id = b
                .column_by_name("episode_id")
                .expect("episode_id")
                .as_string::<i32>();
            let rows: Vec<usize> = (0..id.len())
                .filter(|&i| wanted.contains(id.value(i)))
                .collect();
            if rows.is_empty() {
                continue;
            }
            let (commit, source) = (strings(b, "commit_id"), strings(b, "source"));
            let at = timestamps(b, "occurred_at");
            for i in rows {
                if self.vis.committed.contains(&commit[i]) {
                    found.insert(
                        id.value(i).to_string(),
                        (source[i].clone(), at[i].unwrap_or_default()),
                    );
                }
            }
        }
        Ok(found)
    }

    /// Which of the episodes `ids` this session sees committed with a row whose source passes `wanted`, whoever may
    /// read them (a forgotten one too: its ACL no longer names its author, its source still does). No body is read,
    /// and only the rows of these ids are decoded.
    pub async fn sourced_by(
        &self,
        store: &Store,
        ids: &[&str],
        wanted: impl Fn(&str) -> bool,
    ) -> Result<HashSet<String>> {
        let ids: HashSet<&str> = ids.iter().copied().collect();
        let mut found = HashSet::new();
        if ids.is_empty() {
            return Ok(found);
        }
        for b in store
            .rows(&self.scope.namespace(), EPISODES)
            .await?
            .rows
            .iter()
        {
            let column = |name: &str| string_column(b, name);
            let id = column("episode_id");
            let rows: Vec<usize> = (0..id.len())
                .filter(|&i| ids.contains(id.value(i)) && !found.contains(id.value(i)))
                .collect();
            if rows.is_empty() {
                continue;
            }
            let (commit, source) = (column("commit_id"), column("source"));
            for i in rows {
                if self.vis.committed.contains(commit.value(i)) && wanted(source.value(i)) {
                    found.insert(id.value(i).to_string());
                }
            }
        }
        Ok(found)
    }

    /// The size in bytes of each body among the episodes `ids` that the principal may read in this session, from
    /// the object store's metadata: no body is read. One whose body is gone is left out.
    pub async fn body_sizes(
        &self,
        store: &Store,
        who: &Principal,
        ids: &[&str],
    ) -> Result<HashMap<String, u64>> {
        let table = store.rows(&self.scope.namespace(), EPISODES).await?.table;
        let stats: Vec<_> = ids
            .iter()
            .filter(|id| self.vis.can_see_episode(id, who))
            .map(|id| {
                let (io, path, id) = (
                    table.file_io().clone(),
                    body_path(&table, id),
                    id.to_string(),
                );
                async move {
                    let input = io.new_input(path)?;
                    let size = match input.metadata().await {
                        Ok(m) => Some(m.size),
                        // Deleted since this session's tables were read (a purge, or offboarding, elsewhere).
                        Err(_) if !input.exists().await? => None,
                        Err(e) => return Err(anyhow::Error::from(e)),
                    };
                    Ok::<_, anyhow::Error>((id, size))
                }
            })
            .collect();
        let sized: Vec<(String, Option<u64>)> = futures::stream::iter(stats)
            .buffer_unordered(16)
            .try_collect()
            .await?;
        Ok(sized
            .into_iter()
            .filter_map(|(id, size)| Some((id, size?)))
            .collect())
    }

    /// The episodes whose source starts with one of `prefixes` that the principal may read in this session, as
    /// (episode id, source, occurred_at), in the table's order: no body is read. A version a newer one of its
    /// source replaced (`replaces_source`) is left out, as everywhere it is hidden.
    pub async fn sourced(
        &self,
        store: &Store,
        who: &Principal,
        prefixes: &[&str],
    ) -> Result<Vec<(String, String, i64)>> {
        let mut out = vec![];
        let mut seen = HashSet::new();
        for b in store
            .rows(&self.scope.namespace(), EPISODES)
            .await?
            .rows
            .iter()
        {
            let source = string_column(b, "source");
            let rows: Vec<usize> = (0..source.len())
                .filter(|&i| prefixes.iter().any(|p| source.value(i).starts_with(p)))
                .collect();
            if rows.is_empty() {
                continue;
            }
            let (id, commit) = (strings(b, "episode_id"), strings(b, "commit_id"));
            let at = timestamps(b, "occurred_at");
            for i in rows {
                if self.vis.committed.contains(&commit[i])
                    && self.vis.can_see_episode(&id[i], who)
                    && seen.insert(id[i].clone())
                {
                    out.push((
                        id[i].clone(),
                        source.value(i).to_string(),
                        at[i].unwrap_or_default(),
                    ));
                }
            }
        }
        Ok(out)
    }

    /// The episodes whose source starts with one of `prefixes` and whose `about` names one of `entities` (case
    /// aside), that the principal may read in this session, as [`Self::sourced`] gives them: a pull request's
    /// tickets, say, as the Linear source writes each ticket about the pull requests attached to it
    /// (`linear:` records about `pr:owner/repo#N`). No body is read.
    pub async fn sourced_about(
        &self,
        store: &Store,
        who: &Principal,
        prefixes: &[&str],
        entities: &[String],
    ) -> Result<Vec<(String, String, i64)>> {
        let entities: Vec<String> = entities.iter().map(|e| e.to_lowercase()).collect();
        let mut out = vec![];
        let mut seen = HashSet::new();
        for b in store
            .rows(&self.scope.namespace(), EPISODES)
            .await?
            .rows
            .iter()
        {
            let source = string_column(b, "source");
            let about = optional_strings(b, "about");
            let rows: Vec<usize> = (0..source.len())
                .filter(|&i| prefixes.iter().any(|p| source.value(i).starts_with(p)))
                .filter(|&i| {
                    about[i].as_deref().is_some_and(|a| {
                        split_list(a)
                            .iter()
                            .any(|x| entities.contains(&x.to_lowercase()))
                    })
                })
                .collect();
            if rows.is_empty() {
                continue;
            }
            let (id, commit) = (strings(b, "episode_id"), strings(b, "commit_id"));
            let at = timestamps(b, "occurred_at");
            for i in rows {
                if self.vis.committed.contains(&commit[i])
                    && self.vis.can_see_episode(&id[i], who)
                    && seen.insert(id[i].clone())
                {
                    out.push((
                        id[i].clone(),
                        source.value(i).to_string(),
                        at[i].unwrap_or_default(),
                    ));
                }
            }
        }
        Ok(out)
    }

    /// The version of document `key` that `who` sees in this session at `at` (microseconds since the
    /// epoch; `None` is now), as (episode id, occurred_at, body); see [`Store::document`].
    pub async fn document(
        &self,
        store: &Store,
        who: &Principal,
        key: &str,
        at: Option<i64>,
    ) -> Result<Option<(String, i64, Vec<u8>)>> {
        let Some((t, id)) = self.vis.version_at(key, who, at) else {
            return Ok(None);
        };
        let id = id.to_string();
        Ok(self
            .episode_body(store, who, &id)
            .await?
            .map(|b| (id, t, b)))
    }

    /// The keys of the documents under `prefix` that `who` sees a version of at `at`, sorted.
    pub fn documents(&self, who: &Principal, prefix: &str, at: Option<i64>) -> Vec<String> {
        self.vis.documents_under(prefix, who, at)
    }

    /// Which version of document `key` [`Session::document`] gives `who` at `at`: its number, counting from 1 the
    /// versions they may read up to it, and when it occurred. Read without any body.
    pub fn version_number(
        &self,
        who: &Principal,
        key: &str,
        at: Option<i64>,
    ) -> Option<(usize, i64)> {
        let mut seen = self
            .vis
            .documents
            .versions
            .get(key)?
            .iter()
            .filter(|(t, id)| at.is_none_or(|at| *t <= at) && self.vis.can_see_episode(id, who));
        let (t, _) = seen.next()?;
        Some((seen.count() + 1, *t))
    }

    /// The episode of each document's newest version under `prefix`, whoever may read it, for the first `limit`
    /// keys in order: for the engine's own work.
    pub fn newest_versions_under(&self, prefix: &str, limit: usize) -> HashSet<String> {
        let mut keys: Vec<&String> = self
            .vis
            .documents
            .versions
            .keys()
            .filter(|k| k.starts_with(prefix))
            .collect();
        keys.sort();
        keys.into_iter()
            .take(limit)
            .filter_map(|k| {
                self.vis.documents.versions[k]
                    .first()
                    .map(|(_, id)| id.clone())
            })
            .collect()
    }

    /// Every version of document `key` that `who` may read in this session, newest first, as (episode id,
    /// occurred_at, body): its history, where [`Session::document`] gives one version.
    pub async fn versions(
        &self,
        store: &Store,
        who: &Principal,
        key: &str,
    ) -> Result<Vec<(String, i64, Vec<u8>)>> {
        let mut out = vec![];
        for (t, id) in self.vis.documents.versions.get(key).into_iter().flatten() {
            if let Some(b) = self.episode_body(store, who, id).await? {
                out.push((id.clone(), *t, b));
            }
        }
        Ok(out)
    }

    /// The keys of the documents under `prefix` with a version that isn't gone, whoever may read them, in order: for
    /// the engine's own reads ([`Session::engine_document`]).
    pub fn engine_documents(&self, prefix: &str) -> Vec<String> {
        let mut keys: Vec<String> = self
            .vis
            .documents
            .versions
            .iter()
            .filter(|(k, vs)| {
                k.starts_with(prefix) && vs.iter().any(|(_, id)| !self.vis.is_gone(id))
            })
            .map(|(k, _)| k.clone())
            .collect();
        keys.sort();
        keys
    }

    /// The newest version of document `key` that isn't gone, whoever may read it: for the engine's own
    /// documents (`advice/map`), which it reads whatever audience it last wrote them for.
    pub async fn engine_document(&self, store: &Store, key: &str) -> Result<Option<Vec<u8>>> {
        let newest = self
            .vis
            .documents
            .versions
            .get(key)
            .into_iter()
            .flatten()
            .find(|(_, id)| !self.vis.is_gone(id));
        let Some((_, id)) = newest else {
            return Ok(None);
        };
        let table = &store.rows(&self.scope.namespace(), EPISODES).await?.table;
        let path = body_path(table, id);
        if let Some(body) = bodies::get(&path) {
            return Ok(Some(body));
        }
        let body = store
            .episode_bodies(&self.scope, vec![id.clone()])
            .await?
            .remove(id);
        if let Some(b) = &body {
            bodies::put(&path, b);
        }
        Ok(body)
    }

    async fn key(
        &self,
        store: &Store,
        who: &Principal,
        key: search::Key<'_>,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        let rows = search::key_lookup(store, &self.scope, key).await?;
        Ok(rows
            .into_iter()
            .filter(|(commit, f)| self.vis.allows(commit, f, who, valid_at))
            .map(|(_, f)| self.vis.annotate(f, who))
            .collect())
    }
}

/// What a branch of a scope already holds ([`Store::committed_rows`]): reloading a corpus skips it.
#[derive(Default, Debug)]
pub struct Committed {
    /// Each committed episode's newest ACL, sorted.
    pub episodes: HashMap<String, Vec<String>>,
    pub fact_ids: HashSet<FactId>,
    /// Each committed fact's entity, predicate, value and sorted evidence.
    pub fact_keys: HashSet<(String, String, String, Vec<String>)>,
    /// (fact id, end, episode id) of each committed closure.
    pub closures: HashSet<(FactId, i64, String)>,
}

impl Committed {
    pub fn fact_key(f: &Fact) -> (String, String, String, Vec<String>) {
        let mut sources: Vec<String> = f.source_episodes.iter().map(String::from).collect();
        sources.sort();
        (
            f.entity.to_string(),
            f.predicate.to_string(),
            f.value.clone(),
            sources,
        )
    }

    /// Whether this fact is committed already: by id, or the same claim from the same evidence.
    pub fn has_fact(&self, f: &Fact) -> bool {
        self.fact_ids.contains(&f.fact_id) || self.fact_keys.contains(&Self::fact_key(f))
    }

    /// Whether this episode is committed already, with this ACL (a changed ACL is a change to load).
    pub fn has_episode(&self, e: &Episode) -> bool {
        let mut acl = e.acl.clone();
        acl.sort();
        self.episodes.get(&e.episode_id) == Some(&acl)
    }
}

/// A forget that is made but not finished, or of which it isn't known whether it was made: to be made again, which is
/// safe and finishes it. What its person is told.
#[derive(Debug)]
pub struct NotFinished(pub String);

impl NotFinished {
    /// Whether it was made can't be told.
    pub fn unknown() -> Self {
        let again = "Forget it again: that is safe, and finishes it";
        Self(format!(
            "it isn't known whether this was forgotten. {again}"
        ))
    }

    /// Some of what goes together is forgotten.
    pub fn some() -> Self {
        let again = "Forget it again: that is safe, and finishes it";
        Self(format!(
            "some of this is forgotten, but not all of it yet. {again}"
        ))
    }
}

impl std::fmt::Display for NotFinished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFinished {}

/// What became of a [`Store::commit_checked`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Checked {
    Committed,
    /// Main isn't what the writer read any more, or never stood still long enough: nothing was committed.
    Changed,
    /// The writer may write no more: nothing was committed.
    Refused,
}

/// The commits of this process whose rows were written and which landed nowhere ([`Store::take_back_texts`]): few, as
/// each lost a race.
static LANDED_NOWHERE: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// How often [`Store::commit_checked`] reads main again when others keep committing to the scope.
const CHECKED_TRIES: usize = 40;

/// Why a commit takes records from every reader, in the start of its id: a forget by their author, a new version that waits
/// for an owner's approval ([`Store::revoke_held`]), or anything else, which its writer needn't say. The records' rows are
/// the same each way. Set by the store alone, never by a request. A commit that hides something and says nothing is from
/// before these, or an older server's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Why {
    #[default]
    Unsaid,
    Forgot,
    Held,
}

impl Why {
    /// The id of a new commit of `episodes`.
    fn new_id<'a>(self, episodes: impl IntoIterator<Item = &'a Episode>) -> String {
        let id = uuid::Uuid::new_v4();
        // Tests: a server from before commits said it.
        #[cfg(debug_assertions)]
        if crate::settings::test("commit_without_why").is_some() {
            return id.to_string();
        }
        let hides = |e: &Episode| !e.acl.is_empty() && only_forgotten(&e.acl);
        match self {
            Why::Unsaid if episodes.into_iter().any(hides) => format!("{HIDDEN}{id}"),
            Why::Unsaid => id.to_string(),
            Why::Forgot => format!("{FORGOT}{id}"),
            Why::Held => format!("{HELD_BACK}{id}"),
        }
    }
}

/// How the id of a commit by which an author forgot their records starts ([`Why`]).
pub(crate) const FORGOT: &str = "forgot-";
/// How that of one starts that holds a new version back from its readers.
pub(crate) const HELD_BACK: &str = "held-";
/// How that of any other starts that writes a record no one may read.
pub(crate) const HIDDEN: &str = "hidden-";

/// The commits `ids` without what they say of why ([`Why`]), in their order then: as readers get them, who aren't told
/// that something was forgotten.
pub fn plain_commits(ids: &[String]) -> Vec<String> {
    let says = [FORGOT, HELD_BACK, HIDDEN];
    let plain = |id: &String| {
        let rest = says.iter().find_map(|s| id.strip_prefix(s));
        rest.unwrap_or(id).to_string()
    };
    let mut out: Vec<String> = ids.iter().map(plain).collect();
    out.sort();
    out
}

/// A commit waiting for the group-commit leader.
struct PendingCommit {
    scope: Scope,
    branch: String,
    actor: String,
    /// Shared with the caller where it asked for that ([`Store::commit_shared`]), copied otherwise.
    episodes: Arc<[Episode]>,
    facts: Vec<Fact>,
    extractions: Vec<Extraction>,
    closures: Vec<Closure>,
    why: Why,
    done: tokio::sync::oneshot::Sender<std::result::Result<String, String>>,
    /// Whose catalog loads its commit counts as ([`crate::loads::caller`]), and whether that caller is a request
    /// someone waits on: the leader runs in a task of its own, which keeps no caller's name.
    caller: &'static str,
    request: bool,
    /// Dropped before it starts if its caller has gone by then ([`Store::commit_shared`]'s, a bulk write its sender
    /// sends again when it hears nothing). Any other commit lands once queued, whoever is left to hear it: a hook's
    /// session end gives up waiting long before a slow commit lands, and counts on it landing.
    leave_if_gone: bool,
    /// When its episodes arrived, where a delete of their source since then takes them ([`Store::commit_arrived`]).
    arrived: Option<Arrival>,
    /// When it began, as the forgets of its org are told from it ([`forgets`]).
    began: Option<i64>,
    /// Its room under the deployment cap, counted once this commit lands and given back if it fails.
    capped: Option<workspace::CapReservation>,
    /// Its room under its workspace's caps, held until it settles.
    _workspace: Option<workspace::WsReservation>,
    /// The committing store's fence ([`Store::fenced`]), checked again just before the batch is written.
    fence: Option<Fence>,
    /// The turns it is made under ([`writer::Turn`]), each held until it ends.
    under: Vec<writer::Commit>,
    /// When it joined the queue: a slow batch's line says how long its commits waited for their turn.
    queued_at: Instant,
    /// The request it is for, if any: its slow line says when the leader began its batch and appended its rows.
    marks: Option<crate::phases::For>,
}

impl PendingCommit {
    /// What it holds of people ([`forgets`]).
    fn names(&self) -> forgets::Names<'_> {
        forgets::Names {
            actor: &self.actor,
            people: &[],
            episodes: &self.episodes,
            facts: &self.facts,
        }
    }

    fn check(&self) -> Option<&Check> {
        match &self.arrived.as_ref()?.0 {
            Since::Check(c) => Some(c),
            Since::Deletes(_) | Since::Unchanged(_) => None,
        }
    }
}

/// Why a commit was left out of its batch.
#[derive(Clone, Copy)]
enum Out {
    /// A delete of its source took it, or its [`Check`] refused it, or one more of its episodes than it did before.
    Taken,
    /// Its [`Check`] couldn't be asked ([`NotChecked`]).
    NotChecked,
    /// What it changes was changed since it was read ([`Store::change_acls_recorded`]).
    Changed,
    /// A person's forget refuses it, for this reason ([`forgets`]).
    Refused(&'static str),
}

/// A batch's commits that come with a [`Check`], by namespace.
#[derive(Default)]
struct Checks<'a> {
    scopes: BTreeMap<String, ScopeChecks<'a>>,
}

struct ScopeChecks<'a> {
    scope: &'a Scope,
    commits: Vec<CheckedCommit<'a>>,
    /// The scope's ledger they were last checked on ([`Ledger::fingerprint`]).
    checked_at: Option<[u8; 32]>,
}

struct CheckedCommit<'a> {
    id: &'a str,
    episodes: &'a [Episode],
    check: &'a Check,
    /// The ids of the episodes its check refused so far.
    refused: HashSet<String>,
    /// The ids of those that may have been written.
    wrote: HashSet<String>,
}

impl<'a> ScopeChecks<'a> {
    fn of(scope: &'a Scope) -> ScopeChecks<'a> {
        ScopeChecks {
            scope,
            commits: vec![],
            checked_at: None,
        }
    }

    fn refuses(&self, id: &str, episode: &str) -> bool {
        (self.commits.iter()).any(|c| c.id == id && c.refused.contains(episode))
    }

    /// The commits with no episode left.
    fn all_refused(&self) -> impl Iterator<Item = String> {
        let none = |c: &&CheckedCommit| {
            let left = |e: &Episode| !c.refused.contains(&e.episode_id);
            !c.episodes.iter().any(left)
        };
        self.commits.iter().filter(none).map(|c| c.id.to_string())
    }
}

/// How often a batch's ledger append asks its [`Check`]s again before what they are of is left for later: every commit
/// of the batch waits for them.
const CHECKS: u32 = 5;

/// A commit of a batch that says when it arrived: its id, its namespace, its episodes and when.
type Arrived<'a> = (&'a str, String, &'a [Episode], &'a Arrival);

#[derive(Default)]
struct Group {
    queue: Vec<PendingCommit>,
    leading: bool,
}

/// Where a group commit's time went ([`Store::commit_batch`]): the tables' appends (all, then the slowest scope's
/// for episodes, facts, extractions and closures), and the ledger's compare-and-set.
#[derive(Default)]
struct CommitTimes {
    appends: Duration,
    tables: [Duration; 4],
    ledger: Duration,
}

impl CommitTimes {
    /// The group's appends, for `/metrics`. A failed group's are left out: it may have stopped at either.
    fn observe(&self, ok: bool) {
        if !ok {
            return;
        }
        for (stage, took) in [
            ("rows_committed", self.appends),
            ("ledger_committed", self.ledger),
        ] {
            stage_timing::WRITE_STAGE_SECONDS
                .with_label_values(&[stage])
                .observe(took.as_secs_f64());
        }
    }

    /// A line for a batch that took [`SLOW_COMMIT`] or more, or whose commits waited that long for their turn:
    /// what it held, how long its longest-queued commit waited, and where the time went.
    fn say(&self, batch: &[PendingCommit], waited: Duration, took: Duration, ok: bool) {
        if took < SLOW_COMMIT && waited < SLOW_COMMIT {
            return;
        }
        let n = |f: fn(&PendingCommit) -> usize| batch.iter().map(f).sum::<usize>();
        let ms = |d: Duration| d.as_millis();
        let scopes: BTreeSet<String> = batch.iter().map(|p| p.scope.namespace()).collect();
        eprintln!(
            "group commit {} in {} ms: {} commits ({} episodes, {} facts, {} extractions, {} closures) to {} \
             scopes, the longest queued {} ms before it; appends {} ms (episodes {}, facts {}, \
             extractions {}, closures {}), ledger {} ms",
            if ok { "landed" } else { "failed" },
            ms(took),
            batch.len(),
            n(|p| p.episodes.len()),
            n(|p| p.facts.len()),
            n(|p| p.extractions.len()),
            n(|p| p.closures.len()),
            scopes.len(),
            ms(waited),
            ms(self.appends),
            ms(self.tables[0]),
            ms(self.tables[1]),
            ms(self.tables[2]),
            ms(self.tables[3]),
            ms(self.ledger),
        );
    }
}

/// `f`, its time kept in `slowest[i]` when longer than what is there.
async fn timed<F: std::future::Future<Output = Result<()>>>(
    slowest: &std::sync::Mutex<[Duration; 4]>,
    i: usize,
    f: F,
) -> Result<()> {
    let at = Instant::now();
    let r = f.await;
    let mut s = slowest.lock().unwrap();
    s[i] = s[i].max(at.elapsed());
    r
}

/// A group commit this slow, or a commit queued this long for one, is logged ([`CommitTimes::say`]).
const SLOW_COMMIT: Duration = Duration::from_secs(2);

/// The group-commit leader's hold on the queue. The leader runs in a task of its own, so a caller that
/// goes away (an HTTP client that disconnects) cancels neither its commit nor the ones queued with it, but for a
/// bulk write still waiting its turn ([`Store::commit_shared`]), dropped when the leader takes it. Disarmed when the leader stops with the queue empty; a leader that stops otherwise (a panic) drops
/// whatever is still queued, so those writers hear it at once rather than waiting for the next commit
/// to lead, and any lock a queued commit holds (the deployment cap's) is released.
struct LeaderGuard {
    group: Arc<Mutex<Group>>,
    armed: bool,
}

impl Drop for LeaderGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let orphans = match self.group.lock() {
            Ok(mut g) => {
                g.leading = false;
                std::mem::take(&mut g.queue)
            }
            Err(_) => vec![],
        };
        drop(orphans);
    }
}

tokio::task_local! {
    /// [`Store::refreshing_after`].
    static REFRESH_AFTER: Duration;
}

#[derive(Clone)]
pub struct Store {
    /// The catalog, in a slot every store sharing this one's caches also holds: a refreshed catalog (fresh
    /// credentials) reaches work that started on an older store, such as a long extraction run.
    catalog: Arc<std::sync::RwLock<Arc<dyn Catalog>>>,
    cache: Arc<Cache>,
    max_staleness: Duration,
    /// Never serve cached rows or plans older than this without blocking on a refresh, even if
    /// background refreshes keep failing ([`hard_staleness`]).
    hard_staleness: Duration,
    /// Per scope: facts table metadata and its planned data files, for at most the staleness
    /// window, so key lookups don't reload the catalog each time.
    plans: Arc<Mutex<HashMap<String, Plan>>>,
    /// Per scope: bumped by each own write to facts, so a plan loaded before the write can't
    /// be cached after it (read-your-writes for lookups).
    plan_generation: Arc<Mutex<HashMap<String, u64>>>,
    /// Per scope: decoded facts data files not covered by the search index, by file key.
    tail: Arc<Mutex<HashMap<String, DecodedFiles>>>,
    /// Per scope: held while its unindexed files are read ([`Store::fact_files`]), so readers that miss them
    /// together wait for one read and take what it decoded rather than each decoding them again.
    tail_reads: VisBuilds,
    vis: Arc<Mutex<HashMap<(String, String), CachedVis>>>,
    /// Per visibility key: held while that state is built, so readers that miss it together wait for one
    /// build and take what it built rather than each building it again.
    vis_builds: VisBuilds,
    /// One build at a time of a branch's state other than main's ([`side_state`]), whichever branch: a review's
    /// or a proposal's branch is built in full, at main's size, so several at once (a burst of writes stales them
    /// all) holds that much memory several times over.
    side_builds: Arc<tokio::sync::Semaphore>,
    /// At most [`PINNED_BUILDS`] pinned states built at once ([`pinned_state`]): each is built in full, at main's size,
    /// and a burst of cursors resumed together asks for one per cursor.
    pinned_builds: Arc<tokio::sync::Semaphore>,
    /// Per visibility key: its background build, while reads are served the last state.
    vis_refresh: Arc<Mutex<HashMap<(String, String), VisRefresh>>>,
    /// Per scope: when memory was last remembered or ingested into it through this store
    /// ([`Store::content_written`]): reads after it wait for a state that holds it.
    written: Arc<Mutex<HashMap<String, Instant>>>,
    /// The episodes this store committed to main lately ([`SentHere`]).
    sent_here: Arc<Mutex<SentHere>>,
    /// The commits of what is checked ([`Check`]) that it wrote and didn't list, by the episode each wrote
    /// ([`Store::drop_left_out`]).
    left_out: Arc<Mutex<LeftOut>>,
    /// Per side table (`<ns>.<name>`: schemas, closures): when it was last found missing (a scope
    /// created before the table existed, not yet evolved by `ensure_scope`), so reads don't ask
    /// the catalog every time.
    no_side_table: Arc<Mutex<HashMap<String, Instant>>>,
    clock_offset_us: i64,
    index_base: String,
    /// How passages are chunked, as (bytes, overlap): [`search::passages::default_chunking`]. Another chunking is
    /// another passage index ([`search::passages`]).
    chunking: (usize, usize),
    /// Shared by this store's clones: one group commit per store, whichever clone writes.
    group: Arc<Mutex<Group>>,
    /// The directory as last folded, and its writes. Shared by the stores a server makes in turn
    /// ([`Store::sharing_directory`]), so a new store neither re-reads the log nor races its own server.
    dir: Arc<DirState>,
    /// Whether this store may still write ([`Store::fenced`]): checked before each commit and each
    /// write to a side table. None: always.
    fence: Option<Fence>,
    /// The commits of the turns this store writes under ([`writer::Turn::store`]).
    turns: Vec<Arc<writer::Commits>>,
    /// How far apart its shared reads are ([`Store::reads_apart`]).
    apart: Duration,
}

/// [`Store::system_storage`].
#[derive(Clone)]
pub struct SystemStorage {
    /// The system tables' directory, e.g. `gs://bucket/warehouse/memory_system`.
    pub system: String,
    /// The ledger table's own directory, under it.
    pub ledger: String,
    /// The ledger's file IO properties: storage credentials and settings (`gcs.oauth2.token`,
    /// `s3.access-key-id`, `adls.sas-token.<account>`, ...). Secrets: never logged.
    pub props: HashMap<String, String>,
}

/// Whether a store may still write: a server's background work writes only while it holds the writer lease.
pub type Fence = Arc<dyn Fn() -> bool + Send + Sync>;

/// A fenced store's write refused: the fence ([`Store::fenced`]) says it may no longer write.
#[derive(Debug)]
pub struct Fenced;

impl std::fmt::Display for Fenced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not written: this server no longer holds the writer lease")
    }
}

impl std::error::Error for Fenced {}

/// What [`Store::directory_probe`] found of the directory table, against the fold this server holds.
enum Probe {
    /// The fold's snapshot is the table's current one: the fold, as of the probe.
    Unchanged(Arc<directory::Folded>),
    /// The table moved on: when the probe's read began, the snapshot of the fold it compared, and the table it read.
    Moved(Instant, i64, Box<Table>),
    /// Nothing to compare: the load reads the table itself.
    Unknown,
}

/// A server's directory fold: when it was loaded, the directory table snapshot it was folded from (none:
/// not known), and the fold.
type HeldFold = (Instant, Option<i64>, Arc<directory::Folded>);

/// The directory as one server holds it.
#[derive(Default)]
struct DirState {
    /// The fold, when it was loaded, and the directory table snapshot it was folded from (none: not
    /// known). Held across a load, so concurrent loads are one load.
    folded: tokio::sync::Mutex<Option<HeldFold>>,
    /// The same fold, set whenever `folded` is: read without waiting on a load under way, so a caller the fold
    /// already serves doesn't wait for another caller's load to finish.
    latest: std::sync::Mutex<Option<HeldFold>>,
    /// Whether a load started for [`Store::directory_behind`] is under way: one at a time.
    refreshing: std::sync::atomic::AtomicBool,
    /// When the read of the load holding `folded` began, while one does: a caller that asked at or before then waits
    /// for it, and one that asked after reads the table's snapshot on its own ([`Store::directory_probe`]).
    loading: std::sync::Mutex<Option<Instant>>,
    /// One read of the directory at a time for those who need a change it doesn't hold yet ([`forgets`]).
    reaching: tokio::sync::Mutex<()>,
    /// Where the log stood at each load of late that found it moved, and when that load was kept, oldest first
    /// ([`Store::stood_at`]).
    stood: std::sync::Mutex<std::collections::VecDeque<(Instant, i64)>>,
    /// The marks forgets left in the ledger ([`forgets`]).
    marks: forgets::Marks,
    /// The last load's transient failure, when, and how long until the catalog is read again
    /// ([`retry::cooldown`]): meanwhile a load returns it at once rather than each request spending the quota.
    failed: std::sync::Mutex<Option<(Instant, Duration, String)>>,
    /// One directory write at a time from this server; other servers are raced with a
    /// compare-and-set on the table's snapshot ([`Store::append_directory_with`]).
    writes: tokio::sync::Mutex<()>,
    /// Changes covered by the newest snapshot this server knows of.
    snapshot_events: std::sync::atomic::AtomicU64,
    /// What [`Store::check_rewrites`] last answered on this server, false until then.
    ends_rewrites: std::sync::atomic::AtomicBool,
    /// Load latency, commit retries, and whether the log holds a change this engine can't read.
    metrics: metrics::DirMetrics,
    /// The key snapshots are sealed with and checked against (`AMPUP_MEMORY_SECRET_KEY`, or the server's own:
    /// [`Store::with_directory_key`]). Taken from the environment on first use if no one set it.
    key: std::sync::OnceLock<Option<auth::secret::SecretKey>>,
}

/// A directory change is re-read, re-planned and tried again at most this many times when other
/// servers keep committing first.
const DIRECTORY_ATTEMPTS: u32 = 50;

/// After this many changes past the newest snapshot, the server that writes the next change also writes
/// a snapshot.
fn snapshot_every() -> u64 {
    settings::fixed("directory_snapshot_every", 500)
}

/// How old a cached read may get before a reader waits for a fresh one, however stale reads may be
/// (`AMPUP_MEMORY_MAX_STALENESS_MS`): six times that, a minute at least. It bounds how long another server's
/// deletion can still be read here.
fn hard_staleness(max: Duration) -> Duration {
    let ms = (max.as_millis() as u64).saturating_mul(6).max(60_000);
    Duration::from_millis(settings::fixed("hard_staleness_ms", ms))
}

impl Store {
    /// Reads may be up to `AMPUP_MEMORY_MAX_STALENESS_MS` (default 1000) behind other writers, and
    /// block on the catalog rather than serve rows older than six times that, a minute at least
    /// ([`Store::hard_staleness`]); this store's own writes are always visible to its next read.
    pub fn new(catalog: Arc<dyn Catalog>) -> Self {
        // Only this cell's memory, whatever the call path (`cell`), each table load counted (`loads`).
        let catalog = loads::Counted::wrap(cell::CellCatalog::wrap(catalog));
        let max_staleness = Duration::from_millis(settings::MAX_STALENESS_MS.get());
        Store {
            catalog: Arc::new(std::sync::RwLock::new(catalog)),
            cache: Arc::default(),
            max_staleness,
            apart: Duration::ZERO,
            hard_staleness: hard_staleness(max_staleness),
            plans: Arc::default(),
            plan_generation: Arc::default(),
            tail: Arc::default(),
            tail_reads: Arc::default(),
            vis: Arc::default(),
            vis_builds: Arc::default(),
            side_builds: Arc::new(tokio::sync::Semaphore::new(1)),
            pinned_builds: Arc::new(tokio::sync::Semaphore::new(PINNED_BUILDS)),
            vis_refresh: Arc::default(),
            written: Arc::default(),
            sent_here: Arc::default(),
            left_out: Arc::default(),
            no_side_table: Arc::default(),
            clock_offset_us: 0,
            index_base: search::default_index_base(),
            chunking: search::passages::default_chunking(),
            group: Arc::default(),
            dir: Arc::default(),
            fence: None,
            turns: vec![],
        }
    }

    /// This store, writing only while `fence` says it may: each commit ([`Store::commit`] and the like) and
    /// each side-table write ([`Store::write_target`]) checks it first, and a commit queued for a group commit
    /// checks it again just before its batch is written. A write it refuses fails with [`Fenced`]. For a
    /// server's background work, which only the writer lease's holder does.
    pub fn fenced(mut self, fence: Fence) -> Self {
        self.fence = Some(fence);
        self
    }

    /// This store, its commits counted in `turn` as well as in the turns it writes under already.
    pub(crate) fn under(mut self, turn: Arc<writer::Commits>) -> Self {
        self.turns.push(turn);
        self
    }

    /// [`Fenced`] if this store may no longer write.
    pub fn check_fence(&self) -> Result<()> {
        match &self.fence {
            Some(f) if !f() => Err(Fenced.into()),
            _ => Ok(()),
        }
    }

    /// Wait until no group commit is in flight on this store's group (the caller bounds the wait): a server
    /// stopping its background writing lets what is already being written land before it hands over.
    pub async fn commits_settled(&self) {
        while self.group.lock().unwrap().leading {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// This store, holding the directory as `other` does (its fold, and its turn to write): for a store
    /// that replaces `other` on the same catalog.
    pub fn sharing_directory(mut self, other: &Store) -> Self {
        self.dir = other.dir.clone();
        self
    }

    /// Which server this store is: the same for a store and every store that replaced it sharing its directory
    /// ([`Store::sharing_directory`]: a server's catalog connection is made again at each refresh), another for each
    /// store made apart, on the same catalog or not. For what a process holds per server, as session rows not yet
    /// written are: one server never sees another's, as with servers in processes of their own.
    pub fn server_id(&self) -> usize {
        Arc::as_ptr(&self.dir) as usize
    }

    /// Seal directory snapshots with `key`, and load only those it sealed without reading the log before
    /// them (none: every snapshot is checked against the log). A store's first use of its directory
    /// fixes this: unless a server set it before, it is `AMPUP_MEMORY_SECRET_KEY`.
    pub fn with_directory_key(self, key: Option<auth::secret::SecretKey>) -> Self {
        let _ = self.dir.key.set(key);
        self
    }

    fn directory_key(&self) -> Option<&auth::secret::SecretKey> {
        self.dir
            .key
            .get_or_init(|| auth::secret::SecretKey::from_env().ok().flatten())
            .as_ref()
    }

    /// The current catalog: the newest one a store sharing these caches came in with.
    pub fn catalog(&self) -> Arc<dyn Catalog> {
        self.catalog.read().unwrap().clone()
    }

    /// This store, reading through `other`'s caches (table rows, fact plans, decoded files,
    /// visibility): for a store that replaces `other` on a fresh catalog connection, so the switch
    /// doesn't send every read back to the catalog. Cached tables are reloaded through this store's
    /// catalog as they pass the staleness window, as always. `other`, and work still running on it
    /// (an extraction run, an index build), goes on through this store's catalog from now on: the old
    /// one's credentials expire.
    pub fn sharing_caches(mut self, other: &Store) -> Self {
        // This store's catalog goes into the slot `other` (and every store before it) reads from.
        let fresh = self.catalog();
        self.catalog = other.catalog.clone();
        *self.catalog.write().unwrap() = fresh;
        self.cache = other.cache.clone();
        self.plans = other.plans.clone();
        self.plan_generation = other.plan_generation.clone();
        self.tail = other.tail.clone();
        self.tail_reads = other.tail_reads.clone();
        self.vis = other.vis.clone();
        self.vis_builds = other.vis_builds.clone();
        self.side_builds = other.side_builds.clone();
        self.pinned_builds = other.pinned_builds.clone();
        self.vis_refresh = other.vis_refresh.clone();
        self.written = other.written.clone();
        self.sent_here = other.sent_here.clone();
        self.left_out = other.left_out.clone();
        self.no_side_table = other.no_side_table.clone();
        self
    }

    /// Reload every cached table and fact plan through this store's catalog, one at a time, while
    /// reads keep getting the cached copies: after [`Store::sharing_caches`], so what is cached
    /// carries this catalog's storage credentials however long the staleness limits are.
    pub async fn rewarm(&self) {
        let keys: Vec<String> = self.cache.entries.lock().unwrap().keys().cloned().collect();
        for key in keys {
            let Some((ns, name)) = key.rsplit_once('.') else {
                continue;
            };
            if !self.cache.refreshing.lock().unwrap().insert(key.clone()) {
                continue;
            }
            if let Err(e) = refresh(&*self.catalog(), &self.cache, ns, name).await {
                eprintln!("memstore: reloading {key} failed (serving the cached copy): {e:#}");
            }
            self.cache.refreshing.lock().unwrap().remove(&key);
        }
        let planned: Vec<String> = self.plans.lock().unwrap().keys().cloned().collect();
        for ns in planned {
            let started = self.plan_generation.lock().unwrap().get(&ns).copied();
            let base = self.plans.lock().unwrap().get(&ns).cloned();
            match load_plan(&*self.catalog(), &ns, base.as_ref(), "background").await {
                Ok(plan) => {
                    let mut plans = self.plans.lock().unwrap();
                    // Not over a plan our own write made stale meanwhile.
                    if self.plan_generation.lock().unwrap().get(&ns).copied() == started {
                        plans.insert(ns, plan);
                    }
                }
                Err(e) => eprintln!("memstore: reloading the plan of {ns} failed: {e:#}"),
            }
        }
    }

    /// Current rows of a table. Served from memory; once older than the staleness window a
    /// background refresh is started and the cached rows are still returned. A read blocks on
    /// the catalog only on a cold cache, after this store's own write (read-your-writes), or
    /// when the cache is older than the hard staleness limit. Readers blocked on one table share
    /// one load.
    pub async fn rows(&self, ns: &str, name: &str) -> Result<Snapshot> {
        self.rows_from(ns, name, None).await
    }

    /// [`Store::rows`], of the table's snapshot with sequence number `seq` or a later one: rows held of an earlier
    /// snapshot are not served, and the read waits for the table's next load, as a read past the hard staleness
    /// limit does. For a read whose answer is kept as of a state that names the table's snapshot (the facts
    /// table's, as its plan has it: [`Store::facts_mark`]), which the rows held may lag: they are refreshed apart
    /// from the plan, and only when they are read.
    pub async fn rows_at_least(&self, ns: &str, name: &str, seq: i64) -> Result<Snapshot> {
        self.rows_from(ns, name, Some(seq)).await
    }

    /// [`Store::rows`], of snapshot `at_least` or a later one when given ([`Store::rows_at_least`]).
    async fn rows_from(&self, ns: &str, name: &str, at_least: Option<i64>) -> Result<Snapshot> {
        let key = format!("{ns}.{name}");
        self.touch(ns);
        let new_enough = |s: &Snapshot| at_least.is_none_or(|seq| s.sequence_number() >= seq);
        if let Some(snap) = self.cached_rows(ns, name, &key)
            && new_enough(&snap)
        {
            return Ok(snap);
        }
        // A read behind own writes takes the rows an own write made stale, as it would those another server's write
        // made stale ([`behind_own_writes`]); the next read that may not be behind loads them.
        if may_be_behind_own_writes()
            && let Some(e) = self.cache.entries.lock().unwrap().get(&key)
            && e.fetched.is_none()
            && e.loaded.elapsed() < self.hard_staleness
            && new_enough(&e.snap)
        {
            return Ok(e.snap.clone());
        }
        // Why this read waits, for its slow line: no rows yet, an own write since they were read, older than the
        // hard limit, or of an earlier snapshot than the one asked for.
        let why = match self.cache.entries.lock().unwrap().get(&key) {
            None => "not cached",
            Some(e) if e.fetched.is_none() => "written here since",
            Some(e) if !new_enough(&e.snap) => "of an earlier snapshot than asked for",
            Some(_) => "past the hard staleness limit",
        };
        // A loop's read waits for its turn before it takes the load's lock, not holding it.
        let _load = loads::turn().await;
        let started = Instant::now();
        let loading = self.cache.loading(&key);
        let _turn = loading.lock().await;
        let waited = started.elapsed();
        // The reader ahead may have just loaded it.
        if let Some(snap) = self.cached_rows(ns, name, &key)
            && new_enough(&snap)
        {
            slow_table_read(&key, why, waited, None);
            return Ok(snap);
        }
        let loading_at = Instant::now();
        let snap = refresh(&*self.catalog(), &self.cache, ns, name).await?;
        slow_table_read(&key, why, waited, Some(loading_at.elapsed()));
        self.trim(ns);
        Ok(snap)
    }

    /// Mark `ns` as just read, for the cache budget.
    fn touch(&self, ns: &str) {
        if ns == SYSTEM_NS {
            return;
        }
        // The org's name is another org's since, or its memory was cleared: nothing read before is served.
        let known = self.dir.latest.lock().unwrap().is_some();
        let org = self.own_since(ns).0;
        let was = known
            .then(|| self.cache.orgs.lock().unwrap().insert(ns.to_string(), org))
            .flatten();
        if was.is_some_and(|was| was != org) {
            // A load of its tables begun before is not kept as fresh either.
            let prefix = format!("{ns}.");
            let mut names: BTreeSet<String> = VIS_TABLES.iter().map(|t| t.to_string()).collect();
            names.insert(FACTS.to_string());
            let cached = self.cache.entries.lock().unwrap();
            names.extend(
                cached
                    .keys()
                    .filter_map(|k| k.strip_prefix(&prefix))
                    .map(String::from),
            );
            drop(cached);
            for name in names {
                self.invalidate(ns, &name);
            }
            self.evict(ns);
        }
        let at = self
            .cache
            .clock
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut used = self.cache.used.lock().unwrap();
        match used.get_mut(ns) {
            Some(t) => *t = at,
            None => {
                used.insert(ns.to_string(), at);
            }
        }
    }

    /// What this store holds in memory, for the server's memory log: per namespace, the distinct Arrow buffer
    /// bytes of its cached tables (decoded files and snapshot rows together, each shared buffer counted once,
    /// so a snapshot that copies its files shows), the decoded fact files held for the index (`tail`), the count of
    /// visibility states cached with an estimate of what every state alive holds ([`shared::vis_bytes`]: each part
    /// counted once however many states share it), and the count of fact plans. The largest namespaces first.
    pub fn memory_report(&self) -> String {
        // The batches held, taken out under the locks (each a handle on its buffers), then walked without them: a walk
        // of every buffer of a large org's tables took 2.5 s on staging, and every table read waits on the cache's
        // lock.
        let tables: Vec<(String, Vec<RecordBatch>)> = self
            .cache
            .entries
            .lock()
            .unwrap()
            .iter()
            .map(|(key, e)| {
                let files = e.files.values().flat_map(|b| b.iter());
                (
                    key.clone(),
                    files.chain(e.snap.rows.iter()).cloned().collect(),
                )
            })
            .collect();
        // The held ledgers: their rows (mostly the cached ledger table's, so counted once with it), the decoded ledger
        // and what was worked out from it, and the governance fold with the governance rows it was read with.
        let ledgers: Vec<HeldLedgerParts> = self
            .cache
            .ledgers
            .lock()
            .unwrap()
            .values()
            .map(|h| {
                let mut rows: Vec<RecordBatch> = h.rows.iter().cloned().collect();
                let mut governed = 0;
                if let Some(g) = &h.governed {
                    rows.extend(g.rows().iter().cloned());
                    governed = g.approx_bytes();
                }
                (rows, h.ledger.clone(), h.visible.clone(), governed)
            })
            .collect();
        let tails: Vec<(String, Vec<RecordBatch>)> = self
            .tail
            .lock()
            .unwrap()
            .iter()
            .map(|(ns, files)| {
                (
                    ns.clone(),
                    files.values().flat_map(|b| b.iter()).cloned().collect(),
                )
            })
            .collect();
        let mut seen = HashSet::new();
        let mut by: HashMap<String, (usize, usize)> = HashMap::new();
        let (sizes, line) = tables_breakdown(&tables, &mut seen);
        if let Some(line) = line {
            eprintln!("{line}");
        }
        for (key, bytes) in sizes {
            let ns = key.rsplit_once('.').map_or(key.as_str(), |(n, _)| n);
            by.entry(ns.to_string()).or_default().0 += bytes;
        }
        for (ns, batches) in &tails {
            by.entry(ns.clone()).or_default().1 += distinct_bytes(batches.iter(), &mut seen);
        }
        let (tables, tail): (usize, usize) =
            by.values().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        let mut graphs = HashSet::new();
        let held_ledgers: usize = ledgers
            .iter()
            .map(|(rows, ledger, visible, governed)| {
                distinct_bytes(rows.iter(), &mut seen)
                    + ledger.approx_bytes(&mut graphs)
                    + visible.as_ref().map_or(0, |v| {
                        match graphs.insert(Arc::as_ptr(v) as *const () as usize) {
                            true => id_set_bytes(v),
                            false => 0,
                        }
                    })
                    + governed
            })
            .sum();
        metrics::sized_part("tables", tables);
        metrics::sized_part("index tail", tail);
        metrics::sized_part("held ledgers", held_ledgers);
        let check_indexes = governance::indexes_bytes();
        metrics::sized_part("publication check indexes", check_indexes);
        // Every visibility state alive, cached or held by a request, each shared part once.
        let vis_bytes = shared::vis_bytes();
        metrics::sized_part("vis states", vis_bytes);
        let mut top: Vec<_> = by.into_iter().collect();
        top.sort_by_key(|(_, (t, x))| std::cmp::Reverse(t + x));
        let top: Vec<String> = top
            .iter()
            .take(4)
            .map(|(ns, (t, x))| format!("{ns} {}+{} MB", t >> 20, x >> 20))
            .collect();
        format!(
            "tables {} MB, index tail {} MB, {}, held ledgers {} ({} MB), publication check indexes {} MB, vis states {} (~{} MB), plans {} (largest: {})",
            tables >> 20,
            tail >> 20,
            self.cache.facts.report(),
            ledgers.len(),
            held_ledgers >> 20,
            check_indexes >> 20,
            self.vis.lock().unwrap().len(),
            vis_bytes >> 20,
            self.plans.lock().unwrap().len(),
            top.join(", ")
        )
    }

    /// The bytes of table rows each namespace holds in the cache, as Arrow and as decoded by their readers
    /// ([`resident`]), the system tables aside.
    fn cached_bytes(&self) -> HashMap<String, usize> {
        let entries = self.cache.entries.lock().unwrap();
        let mut by: HashMap<String, usize> = HashMap::new();
        for (key, e) in entries.iter() {
            let Some((ns, _)) = key.rsplit_once('.') else {
                continue;
            };
            if ns == SYSTEM_NS {
                continue;
            }
            // `snap.rows` shares these batches' buffers: count the files only, and what readers decoded of them
            // (kept with them, [`resident`]).
            let bytes: usize = e
                .files
                .values()
                .flat_map(|b| b.iter())
                .map(|b| b.get_array_memory_size())
                .sum::<usize>()
                + resident::bytes(e);
            *by.entry(ns.to_string()).or_default() += bytes;
        }
        by
    }

    /// Keep the cache within its budget ([`cache_budget`]): drop whole namespaces, least recently read first,
    /// never `keep` (the one being read), so a namespace bigger than the budget is served and logged, not
    /// thrown out and loaded again on every read.
    fn trim(&self, keep: &str) {
        let budget = cache_budget();
        let by = self.cached_bytes();
        let mut total: usize = by.values().sum();
        crate::metrics::CACHE_BYTES.set(total as i64);
        if budget == 0 || total <= budget {
            return;
        }
        let used = self.cache.used.lock().unwrap().clone();
        let mut victims: Vec<(&String, &usize)> = by.iter().filter(|(ns, _)| *ns != keep).collect();
        victims.sort_by_key(|(ns, _)| used.get(*ns).copied().unwrap_or(0));
        for (ns, bytes) in victims {
            if total <= budget {
                break;
            }
            self.evict(ns);
            total -= bytes;
            eprintln!(
                "memstore: cache over its budget ({} MB): dropped {ns} ({} MB) until it is read again",
                budget >> 20,
                bytes >> 20
            );
        }
        if total > budget {
            eprintln!(
                "memstore: cache over its budget ({} MB) with only {keep} left in it ({} MB)",
                budget >> 20,
                total >> 20
            );
        }
        crate::metrics::CACHE_BYTES.set(total as i64);
    }

    /// A fresh store on the same catalog, sharing the directory ([`Store::sharing_directory`]), that holds what this
    /// one holds of every scope but `scope`: its tables' rows, fact plans, decoded files and visibility states. For
    /// after `scope`'s memory was deleted (a team purged): nothing held of it is served again, and what this store
    /// is still loading or building of it (begun before the delete) lands here, in the store it replaces, never in
    /// the new one. Every other scope's next state is still made from its last. Its index stays where this one's is,
    /// chunked as this one chunks.
    pub fn renewed_without(&self, scope: &Scope) -> Store {
        let ns = scope.namespace();
        self.renewed_keeping(&|n| n != ns)
    }

    /// [`Store::renewed_without`] after a delete of `org` (`memstore org delete`, or its memory cleared): what this
    /// store holds of every namespace but the org's and its teams' ([`Store::org_namespaces`]). The system tables the
    /// delete rewrote (the ledger, the audit log, key usage, the directory's) were dropped from this store as each
    /// was rewritten, so they are read again; every other org's tables, plans and visibility states are kept. A
    /// store made anew instead dropped them all, and every server's next read of any org waited for a full reload of
    /// the ledger and the org's tables (37 s on staging, for an export the delete had nothing to do with).
    pub fn renewed_without_org(&self, org: &str) -> Store {
        let own = format!("memory_org_{org}");
        let teams = format!("{own}__team_");
        self.renewed_keeping(&|n| n != own && !n.starts_with(&teams))
    }

    /// A fresh store on the same catalog holding what this one holds of the namespaces `keep` says yes to
    /// ([`Store::renewed_without`]).
    fn renewed_keeping(&self, keep: &(dyn Fn(&str) -> bool + Sync)) -> Store {
        // A cache key is `<namespace>.<table>`: neither has a dot of its own.
        let other = |k: &String| keep(k.split_once('.').map_or(k.as_str(), |(n, _)| n));
        let fresh = Store::new(self.catalog())
            .sharing_directory(self)
            .with_index_base(self.index_base())
            .with_chunking(self.chunking().0, self.chunking().1);
        fresh.cache.entries.lock().unwrap().extend(
            self.cache
                .entries
                .lock()
                .unwrap()
                .iter()
                .filter(|(k, _)| other(k))
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        // Counters that only move forward: carried as they are.
        *fresh.cache.generations.lock().unwrap() = self.cache.generations.lock().unwrap().clone();
        fresh.cache.used.lock().unwrap().extend(
            self.cache
                .used
                .lock()
                .unwrap()
                .iter()
                .filter(|(n, _)| keep(n))
                .map(|(n, at)| (n.clone(), *at)),
        );
        fresh.cache.clock.store(
            self.cache.clock.load(std::sync::atomic::Ordering::Relaxed),
            std::sync::atomic::Ordering::Relaxed,
        );
        let mut orgs = self.cache.orgs.lock().unwrap().clone();
        orgs.retain(|n, _| keep(n));
        *fresh.cache.orgs.lock().unwrap() = orgs;
        let keep = |n: &String| keep(n);
        let mut plans = self.plans.lock().unwrap().clone();
        plans.retain(|n, _| keep(n));
        *fresh.plans.lock().unwrap() = plans;
        *fresh.plan_generation.lock().unwrap() = self.plan_generation.lock().unwrap().clone();
        let mut tail = self.tail.lock().unwrap().clone();
        tail.retain(|n, _| keep(n));
        *fresh.tail.lock().unwrap() = tail;
        let mut vis = self.vis.lock().unwrap().clone();
        vis.retain(|(n, _), _| keep(n));
        *fresh.vis.lock().unwrap() = vis;
        let mut written = self.written.lock().unwrap().clone();
        written.retain(|n, _| keep(n));
        *fresh.written.lock().unwrap() = written;
        let mut none = self.no_side_table.lock().unwrap().clone();
        none.retain(|k, _| other(k));
        *fresh.no_side_table.lock().unwrap() = none;
        fresh
    }

    /// Forget everything cached for `ns`: its tables' rows, its visibility states (and the views on them), its
    /// fact plans and decoded files. The next read loads it again.
    fn evict(&self, ns: &str) {
        let prefix = format!("{ns}.");
        self.cache
            .entries
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&prefix));
        self.vis.lock().unwrap().retain(|(n, _), _| n != ns);
        self.plans.lock().unwrap().remove(ns);
        // Bumped, never removed: a plan load that began before this must not be cached after it.
        *self
            .plan_generation
            .lock()
            .unwrap()
            .entry(ns.to_string())
            .or_default() += 1;
        self.tail.lock().unwrap().remove(ns);
        self.cache.facts.evict(ns);
        self.no_side_table
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&prefix));
        self.cache.used.lock().unwrap().remove(ns);
        tell_state(ns, None);
    }

    /// A table's cached rows, if fresh enough to serve without blocking; past the staleness window
    /// this also starts a background refresh.
    fn cached_rows(&self, ns: &str, name: &str, key: &str) -> Option<Snapshot> {
        let p = self.cache.entries.lock().unwrap().get(key).cloned()?;
        let at = p.fetched?;
        if at.elapsed() >= self.hard_staleness {
            return None;
        }
        if at.elapsed() >= self.refresh_after()
            && self
                .cache
                .refreshing
                .lock()
                .unwrap()
                .insert(key.to_string())
        {
            let (catalog, cache) = (self.catalog(), self.cache.clone());
            let (ns, name) = (ns.to_string(), name.to_string());
            tokio::spawn(loads::later(async move {
                let load = loads::turn().await;
                // One load of a table at a time: a reader that finds the cache past the hard limit meanwhile
                // waits for this one rather than reading the whole table again beside it.
                let loading = cache.loading(&format!("{ns}.{name}"));
                let turn = loading.lock().await;
                let refreshed = refresh(&*catalog, &cache, &ns, &name).await;
                drop((turn, load));
                if let Err(e) = refreshed {
                    eprintln!("memstore: background refresh of {ns}.{name} failed: {e:#}");
                    // Readers keep the cached rows meanwhile: a refresh started by each of them would spend a
                    // throttled catalog's quota faster than retries ever did.
                    tokio::time::sleep(retry::cooldown(&e)).await;
                }
                cache
                    .refreshing
                    .lock()
                    .unwrap()
                    .remove(&format!("{ns}.{name}"));
            }));
        }
        Some(p.snap)
    }

    pub fn max_staleness(&self) -> Duration {
        self.max_staleness
    }

    /// How old a cached table, plan or missing side table may get before a read here refreshes it: the
    /// staleness window, or longer inside [`Store::refreshing_after`].
    fn refresh_after(&self) -> Duration {
        REFRESH_AFTER
            .try_with(|a| (*a).max(self.max_staleness))
            .unwrap_or(self.max_staleness)
    }

    /// `fut`, its reads refreshing what they find cached only once it is `age` old, not at the staleness window:
    /// for a server's loop that only keeps a scope's tables from passing the hard limit (`keep_warm`), so it reloads
    /// each from the catalog every `age` rather than at every touch. A read past the hard limit still waits for a
    /// fresh copy.
    pub async fn refreshing_after<F: std::future::Future>(age: Duration, fut: F) -> F::Output {
        REFRESH_AFTER.scope(age, fut).await
    }

    /// How old a cached read may get before a reader waits for a fresh one ([`hard_staleness`]).
    pub fn hard_staleness(&self) -> Duration {
        self.hard_staleness
    }

    pub fn invalidate(&self, ns: &str, name: &str) {
        request_wrote(ns);
        if name == FACTS {
            *self
                .plan_generation
                .lock()
                .unwrap()
                .entry(ns.into())
                .or_default() += 1;
            // Kept, never served again: the next plan reads only the manifests appended after it.
            if let Some(p) = self.plans.lock().unwrap().get_mut(ns) {
                p.at = None;
            }
        }
        let key = format!("{ns}.{name}");
        // Bumped whether or not the table is cached: a load under way (of a table not cached, or dropped by the
        // budget since) compares against it.
        let generation = {
            let mut g = self.cache.generations.lock().unwrap();
            let n = g.entry(key.clone()).or_default();
            *n += 1;
            *n
        };
        if let Some(e) = self.cache.entries.lock().unwrap().get_mut(&key) {
            e.fetched = None;
            e.generation = generation;
        }
    }

    /// Reload, one at a time, each of `names` in `ns` held here that is `age` old or more, or held only for reuse
    /// ([`Store::held_for_reuse`]) or made stale by an own write: each reads only the files appended since, beside
    /// the copy reads are served meanwhile, as a refresh behind a read does. Only what is held: a table no read
    /// loaded (or the cache budget dropped) is left to its next reader, never loaded here. For a server's loop that
    /// keeps a scope in use from ever making a read wait past the hard staleness limit. How many it reloaded.
    pub async fn refresh_held(&self, ns: &str, names: &[&str], age: Duration) -> usize {
        let due: Vec<(String, &str)> = {
            let entries = self.cache.entries.lock().unwrap();
            names
                .iter()
                .map(|n| (format!("{ns}.{n}"), *n))
                .filter(|(k, _)| {
                    entries
                        .get(k)
                        .is_some_and(|e| e.fetched.is_none_or(|at| at.elapsed() >= age))
                })
                .collect()
        };
        let mut done = 0;
        for (key, name) in due {
            // One refresh of a table at a time, whoever started it: a read's background refresh under way is left to it.
            if !self.cache.refreshing.lock().unwrap().insert(key.clone()) {
                continue;
            }
            // A loop's turn and load permit, held while it loads (`loads::turn`).
            let load = loads::turn().await;
            let loading = self.cache.loading(&key);
            let turn = loading.lock().await;
            // A read may have reloaded it meanwhile.
            let still = self
                .cache
                .entries
                .lock()
                .unwrap()
                .get(&key)
                .is_some_and(|e| e.fetched.is_none_or(|at| at.elapsed() >= age));
            let refreshed = match still {
                true => refresh(&*self.catalog(), &self.cache, ns, name)
                    .await
                    .map(|_| true),
                false => Ok(false),
            };
            drop((turn, load));
            match refreshed {
                Ok(true) => done += 1,
                Ok(false) => {}
                Err(e) => eprintln!(
                    "memstore: refreshing {key} failed (reads serve the held copy until the hard limit): {e:#}"
                ),
            }
            self.cache.refreshing.lock().unwrap().remove(&key);
        }
        done
    }

    /// The rows of `ns.name` held here, kept only for the next read to start from: it loads the table again (reading
    /// only the files appended since, as any reload does) rather than being served them. For a load made ahead of
    /// any reader (a warm-up), so what is written meanwhile through another server is read as it would have been
    /// had nothing been loaded, not up to the staleness limit late.
    pub fn held_for_reuse(&self, ns: &str, name: &str) {
        if let Some(e) = self
            .cache
            .entries
            .lock()
            .unwrap()
            .get_mut(&format!("{ns}.{name}"))
        {
            e.fetched = None;
        }
    }

    /// `ns.name` loaded again now, for a caller that must read what another server wrote a moment ago: its next read
    /// holds every row committed before this call. Unlike [`Store::invalidate`], which marks the held rows stale so
    /// that every reader then waits for the load (a pin's `written here since`), other readers are served the held
    /// rows meanwhile, as behind a background refresh, within the staleness they are always read at. Reads only the
    /// files appended since, after any load under way. Not for an own write, a
    /// forget or a delete: [`Store::wrote`] and [`Store::invalidate`] are. A table not held here is left to its next
    /// read, which loads it anyway (marked as [`Store::invalidate`] marks it, so a load under way isn't taken for
    /// one made after this call: with nothing held, no reader is kept waiting by it).
    pub async fn reload(&self, ns: &str, name: &str) -> Result<()> {
        if !self.holds(ns, name) {
            self.invalidate(ns, name);
            return Ok(());
        }
        let key = format!("{ns}.{name}");
        let _load = loads::turn().await;
        let loading = self.cache.loading(&key);
        let _turn = loading.lock().await;
        refresh(&*self.catalog(), &self.cache, ns, name).await?;
        self.trim(ns);
        Ok(())
    }

    /// Whether this store holds rows of `ns.name` (a read or a warm-up loaded them, and the cache budget kept them),
    /// however old: reading them then waits at most for the files appended since, never for the whole table.
    pub fn holds(&self, ns: &str, name: &str) -> bool {
        self.cache
            .entries
            .lock()
            .unwrap()
            .contains_key(&format!("{ns}.{name}"))
    }

    /// How many own writes to `ns.name` this store has noted ([`Store::invalidate`]): read before an append and
    /// handed to [`Store::wrote`] after it.
    pub fn generation(&self, ns: &str, name: &str) -> u64 {
        self.cache
            .generations
            .lock()
            .unwrap()
            .get(&format!("{ns}.{name}"))
            .copied()
            .unwrap_or(0)
    }

    /// This store's own append to `ns.name` committed as `after`, with [`Store::generation`] read as `before`
    /// just before it: the cached rows move to `after`, reading only the files appended since they were read, so
    /// the next read doesn't wait for the catalog to load the table again. `after` is the catalog's table right
    /// after the commit, so it holds every write committed before it; it is taken for fresh only when no other own
    /// write was noted since `before` (one committed after it, or one committed before it but noted later), and
    /// is otherwise left stale, as [`Store::invalidate`] leaves it, as it is when reading the new files fails.
    pub async fn wrote(&self, ns: &str, name: &str, after: Table, before: u64) {
        // Readers that find the plan stale while it moves wait for the move (the turn `facts_plan` takes to plan) and
        // take the moved plan, rather than each loading the table. Never waited for here: a reader planning now
        // keeps its turn, and the move goes on beside it.
        let loading = (name == FACTS).then(|| self.cache.loading(&format!("plan:{ns}")));
        let _turn = loading.as_ref().and_then(|l| l.try_lock().ok());
        self.invalidate(ns, name);
        // The facts plan moves with the rows: a read after the write doesn't wait for the catalog to plan the table.
        let plan = async {
            if name == FACTS {
                self.plan_wrote(ns, &after, before).await;
            }
        };
        let rows = async {
            let key = format!("{ns}.{name}");
            // Not cached, or cached under another schema (the write evolved it): moving would read every file of the
            // table here, in the writer's turn. The next read loads it, as before.
            let prev = self.cache.entries.lock().unwrap().get(&key).cloned();
            // Nor a table a rewrite has marked (`refresh_once` refuses the ledger's then): the next read waits it out.
            let skipped = match &prev {
                None => Some("not cached"),
                Some(p) if p.schema_id != after.metadata().current_schema_id() => {
                    Some("its schema changed")
                }
                _ if after
                    .metadata()
                    .properties()
                    .contains_key(offboard::REWRITE_PROP) =>
                {
                    Some("a rewrite marked it")
                }
                _ => None,
            };
            if let Some(why) = skipped {
                left_stale(&key, why);
                return;
            }
            if let Err(e) = install(
                &self.cache,
                key.clone(),
                prev,
                after.clone(),
                before + 1,
                None,
            )
            .await
            {
                eprintln!("memstore: caching the rows written to {ns}.{name} failed: {e:#}");
            }
            // Fresh unless another own write was noted since this one began: the next read of the table then waits
            // for its load (a pin's `written here since`).
            let stale = self
                .cache
                .entries
                .lock()
                .unwrap()
                .get(&key)
                .is_none_or(|e| e.fetched.is_none());
            if stale {
                left_stale(&key, "another own write noted since it began");
            }
        };
        tokio::join!(rows, plan);
    }

    /// This store's own append to `ns`'s facts committed as `after` ([`Store::wrote`], which has just made the plan
    /// stale): the plan moves to `after` from the last one, reading only the manifests the snapshots since appended,
    /// and with no catalog load. Fresh under the same rule as the rows: only when no other own write was noted since
    /// `before`. Otherwise, or when `after` can't be planned on from the last plan (no plan held, or a snapshot since
    /// removed or rewrote files), it stays stale and the next read plans: never a full plan in the writer's turn.
    async fn plan_wrote(&self, ns: &str, after: &Table, before: u64) {
        let started = self.plan_generation.lock().unwrap().get(ns).copied();
        let Some(base) = self.plans.lock().unwrap().get(ns).cloned() else {
            return;
        };
        match plan_on(after, &base).await {
            Ok(Some(plan)) => {
                let mut plans = self.plans.lock().unwrap();
                // Nor over a plan a refresh loaded since the write, of a later snapshot: a plan never moves back.
                let seq = |p: &Plan| p.snapshot().map(|s| s.sequence_number());
                let later = plans.get(ns).is_some_and(|held| {
                    held.table.metadata().uuid() == plan.table.metadata().uuid()
                        && seq(held) > seq(&plan)
                });
                if self.plan_generation.lock().unwrap().get(ns).copied() == started
                    && self.generation(ns, FACTS) == before + 1
                    && !later
                {
                    plans.insert(ns.to_string(), plan);
                    metrics::FACTS_PLANS
                        .with_label_values(&["moved", "write"])
                        .inc();
                }
            }
            Ok(None) => {}
            Err(e) => eprintln!("memstore: planning the facts written to {ns} failed: {e:#}"),
        }
    }

    /// [`append`] to `ns.name` by this store, the cached rows moved to what it committed ([`Store::wrote`]).
    async fn append_own(
        &self,
        ns: &str,
        name: &str,
        table: &Table,
        columns: Vec<(&str, ArrayRef)>,
        on_conflict: OnConflict,
    ) -> Result<()> {
        let before = self.generation(ns, name);
        let after = appended(&*self.catalog(), table, columns, on_conflict).await?;
        self.wrote(ns, name, after, before).await;
        Ok(())
    }

    /// A side table just created here: no longer taken for missing ([`Store::side_rows`]).
    pub(crate) fn forget_missing(&self, ns: &str, name: &str) {
        self.no_side_table
            .lock()
            .unwrap()
            .remove(&format!("{ns}.{name}"));
    }

    /// Create the system ledger if missing: every cell's, whatever scopes it holds.
    pub async fn ensure_system(&self) -> Result<()> {
        self.ensure_table(SYSTEM_NS, LEDGER, ledger_schema()?)
            .await?;
        self.ensure_ledger_cas().await
    }

    /// Create the system ledger and the scope's tables if missing.
    ///
    /// The side tables are checked all at once, each retried on a throttled or failed catalog call: a server's
    /// first request for a scope waited on a dozen of them in turn (7 s on BigLake), and every pod restarting at
    /// once spent the catalog's per-minute read quota on them. Facts stays last.
    pub async fn ensure_scope(&self, scope: &Scope) -> Result<()> {
        let ns = scope.namespace();
        with_retries(|| self.ensure_system()).await?;
        let tables = [
            (EPISODES, episodes_schema()?),
            (QUOTES, quotes_schema()?),
            (SCHEMAS, schemas_schema()?),
            (CLOSURES, closures_schema()?),
            (EXTRACTIONS, extractions_schema()?),
            (RETRACTIONS, retractions_schema()?),
            (RETENTION, retention_schema()?),
            (AGGREGATES, aggregates_schema()?),
            (AGG_REQUESTS, agg_requests_schema()?),
            (QA_LOG, qa_log_schema()?),
            (FEEDBACK, feedback_schema()?),
            (governance::TABLE, governance::table_schema()?),
        ];
        // Each boxed: a dozen table checks held inline overflowed a debug build's stack.
        futures::future::try_join_all(tables.iter().map(|(name, schema)| {
            let ns = &ns;
            Box::pin(with_retries(move || {
                Box::pin(self.ensure_table(ns, name, schema.clone()))
            }))
        }))
        .await?;
        {
            let mut absent = self.no_side_table.lock().unwrap();
            absent.remove(&format!("{ns}.{SCHEMAS}"));
            absent.remove(&format!("{ns}.{CLOSURES}"));
            absent.remove(&format!("{ns}.{EXTRACTIONS}"));
            absent.remove(&format!("{ns}.{RETRACTIONS}"));
            absent.remove(&format!("{ns}.{RETENTION}"));
            absent.remove(&format!("{ns}.{AGGREGATES}"));
            absent.remove(&format!("{ns}.{AGG_REQUESTS}"));
            absent.remove(&format!("{ns}.{QA_LOG}"));
            absent.remove(&format!("{ns}.{FEEDBACK}"));
            absent.remove(&format!("{ns}.{}", governance::TABLE));
        }
        let facts = facts_schema()?;
        with_retries(|| Box::pin(self.ensure_table(&ns, FACTS, facts.clone()))).await
    }

    /// Commit `schema` as the scope's schema on `branch` (main, or a branch to try it on). Facts
    /// already written keep the typed columns they were written with; later writes are checked
    /// against the new schema. So on main a change that would read those facts differently
    /// (`Schema::breaking_changes`) needs a higher version and `allow_breaking`; a branch takes
    /// any change, which is where a breaking one is tried before merging. Returns the commit id.
    pub async fn set_schema(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        schema: &schema::Schema,
        allow_breaking: bool,
    ) -> Result<String> {
        not_held(branch)?;
        schema.check()?;
        self.ensure_scope(scope).await?;
        self.check_schema(scope, branch, schema, allow_breaking)
            .await?;
        let ns = scope.namespace();
        let id = uuid::Uuid::new_v4().to_string();
        let table = self.write_target(&ns, SCHEMAS).await?;
        let s = |v: &str| -> ArrayRef { Arc::new(StringArray::from(vec![v])) };
        self.append_own(
            &ns,
            SCHEMAS,
            &table,
            vec![
                ("commit_id", s(&id)),
                ("name", s(&schema.name)),
                ("version", s(&schema.version.to_string())),
                ("body", s(&serde_json::to_string(schema)?)),
                ("recorded_at", ts([Some(now_micros())])),
            ],
            OnConflict::Recommit,
        )
        .await?;
        let branch_name = branch.to_string();
        self.append_ledger(&id, scope, branch, actor, &move |l: &Ledger| {
            Ok(l.heads(&branch_name))
        })
        .await?;
        // Rebuild the cached visibility now, so this store's next write is checked against it.
        self.visibility(scope, branch).await?;
        Ok(id)
    }

    /// Every check [`Store::set_schema`] makes before it commits, committing nothing (a dry run): the
    /// schema is valid, the branch exists, the version doesn't go backwards, and on main a breaking change
    /// has a higher version and `allow_breaking`. Returns the scope's schema on `branch` now, if it has one.
    pub async fn check_schema(
        &self,
        scope: &Scope,
        branch: &str,
        schema: &schema::Schema,
        allow_breaking: bool,
    ) -> Result<Option<Arc<schema::Schema>>> {
        schema.check()?;
        let ns = scope.namespace();
        // A scope nobody has written to has no tables yet: no schema, no branch. Nothing is created here.
        let exists = self.has_episodes(scope).await?;
        if branch != MAIN {
            anyhow::ensure!(
                exists && self.ledger(scope).await?.base(branch).is_some(),
                "no branch {branch:?} in {ns}"
            );
        }
        let old = match exists {
            true => self.schema(scope, branch).await?,
            false => None,
        };
        if let Some(old) = &old {
            anyhow::ensure!(
                schema.version >= old.version,
                "{ns} on {branch} is at schema {} v{}; v{} would go backwards",
                old.name,
                old.version,
                schema.version
            );
            // Branches are where breaking changes are tried (and backfilled); main takes one only
            // with a higher version and an explicit go-ahead.
            let breaks = schema.breaking_changes(old);
            if branch == MAIN && !breaks.is_empty() {
                anyhow::ensure!(
                    allow_breaking && schema.version > old.version,
                    "breaking change to {ns} schema {} v{}: {}. Try it on a branch, or raise \
                     the version and allow breaking changes",
                    old.name,
                    old.version,
                    breaks.join("; ")
                );
            }
        }
        Ok(old)
    }

    /// End facts that stopped being true with no successor to supersede them (a champion left, a
    /// role was removed). Each closure says when the fact ended and cites the episode that shows
    /// it; the episodes and closure rows are committed together on `branch`. A closure applies
    /// only to readers who can see its episode: for anyone else the fact stays as it was. The
    /// fact keeps its row; reads use the earlier of its stored `valid_to` and the closure's.
    /// Returns the commit id.
    pub async fn close_facts(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        closures: &[(&FactId, i64, &Episode)],
    ) -> Result<String> {
        // What this store wrote lately may be taken away: none of it is held as written here ([`SentHere`]).
        self.sent_here.lock().unwrap().clear(&scope.namespace());
        not_held(branch)?;
        let id = self.write_closures(scope, branch, closures).await?;
        let branch_name = branch.to_string();
        self.append_ledger(&id, scope, branch, actor, &move |l: &Ledger| {
            anyhow::ensure!(
                branch_name == MAIN || l.base(&branch_name).is_some(),
                "no branch {branch_name:?}"
            );
            Ok(l.heads(&branch_name))
        })
        .await?;
        self.visibility(scope, branch).await?;
        Ok(id)
    }

    async fn write_closures(
        &self,
        scope: &Scope,
        branch: &str,
        closures: &[(&FactId, i64, &Episode)],
    ) -> Result<String> {
        anyhow::ensure!(!closures.is_empty(), "no closures to write");
        let mut episodes: Vec<Episode> = vec![];
        for (_, _, e) in closures {
            if !episodes.iter().any(|x| x.episode_id == e.episode_id) {
                episodes.push((*e).clone());
            }
        }
        validate_write(&episodes, &[])?;
        episode_types::check_stored(&episodes)?;
        self.ensure_scope(scope).await?;
        self.check_about(scope, branch, &episodes).await?;
        let ns = scope.namespace();
        let ends: Vec<(&FactId, i64)> = closures.iter().map(|(f, t, _)| (*f, *t)).collect();
        self.check_closures(scope, branch, &ends, &[]).await?;
        let commit_id = Why::Unsaid.new_id(&episodes);
        let eps: Vec<(&str, &Episode)> = episodes.iter().map(|e| (commit_id.as_str(), e)).collect();
        self.with_texts(&ns, &eps, self.write_episodes(&ns, &eps))
            .await?;
        let rows: Vec<Closure> = closures
            .iter()
            .map(|(f, t, e)| Closure {
                fact_id: (*f).clone(),
                valid_to: *t,
                episode_id: e.episode_id.clone(),
            })
            .collect();
        let rows: Vec<(&str, &Closure)> = rows.iter().map(|c| (commit_id.as_str(), c)).collect();
        self.write_closure_rows(&ns, &rows).await?;
        Ok(commit_id)
    }

    /// Each closure must end a fact the branch has, after it began, and cite an episode the branch has
    /// or one committed with it.
    async fn check_closures(
        &self,
        scope: &Scope,
        branch: &str,
        ends: &[(&FactId, i64)],
        cited: &[(&str, &[Episode])],
    ) -> Result<()> {
        if ends.is_empty() {
            return Ok(());
        }
        let ns = scope.namespace();
        self.invalidate(&ns, FACTS);
        let (vis, facts) = tokio::try_join!(self.visibility(scope, branch), self.rows(&ns, FACTS))?;
        for (ep, with) in cited {
            anyhow::ensure!(
                vis.acls.contains_key(*ep) || with.iter().any(|e| e.episode_id == *ep),
                "closure cites episode {ep}, which {ns} doesn't have"
            );
        }
        let wanted: HashMap<&FactId, i64> = ends.iter().copied().collect();
        // A decode of every fact: off the async workers when there are many.
        let many = facts.rows.iter().map(RecordBatch::num_rows).sum::<usize>() >= running::CPU_ROWS;
        let (began, lensed) = running::cpu(many, || {
            let (mut began, mut lensed): (HashMap<FactId, i64>, Vec<FactId>) = Default::default();
            for b in facts.rows.iter() {
                for (commit, f) in decode_facts(b, "source_episodes") {
                    if wanted.contains_key(&f.fact_id) && vis.committed.contains(&commit) {
                        if f.is_lens() {
                            lensed.push(f.fact_id.clone());
                        }
                        began.insert(f.fact_id, f.valid_from);
                    }
                }
            }
            (began, lensed)
        });
        // A team lens's fact is the team's reading: the org's own writes (its extraction, a merge, a dream) never end
        // one. They never read one either ([`Vis::allows`] hides them), so this refuses only a reader that skipped it.
        anyhow::ensure!(
            lensed.is_empty() || LENS_WRITE.try_with(|_| ()).is_ok(),
            "closure of a team lens's fact {} by a write that isn't the lens's",
            lensed
                .iter()
                .map(FactId::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
        for (fact, end) in &wanted {
            let from = began
                .get(*fact)
                .with_context(|| format!("no committed fact {fact} in {ns} to close"))?;
            anyhow::ensure!(
                end > from,
                "closure of {fact} must end after the fact began ({end} <= {from})"
            );
        }
        Ok(())
    }

    async fn write_closure_rows(&self, ns: &str, rows: &[(&str, &Closure)]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let table = self.write_target(ns, CLOSURES).await?;
        let strs = |v: Vec<&str>| -> ArrayRef { Arc::new(StringArray::from(v)) };
        self.append_own(
            ns,
            CLOSURES,
            &table,
            vec![
                ("commit_id", strs(rows.iter().map(|r| r.0).collect())),
                ("fact_id", fact_id_array(rows.iter().map(|r| &r.1.fact_id))),
                ("valid_to", ts(rows.iter().map(|r| Some(r.1.valid_to)))),
                (
                    "episode_id",
                    strs(rows.iter().map(|r| r.1.episode_id.as_str()).collect()),
                ),
                (
                    "recorded_at",
                    ts(std::iter::repeat_n(Some(now_micros()), rows.len())),
                ),
            ],
            OnConflict::Recommit,
        )
        .await?;
        Ok(())
    }

    /// The scope's schema on `branch`, if it has one.
    pub async fn schema(&self, scope: &Scope, branch: &str) -> Result<Option<Arc<schema::Schema>>> {
        Ok(self.visibility(scope, branch).await?.schema.clone())
    }

    /// Every schema committed on `branch`, oldest first: the last is [`Store::schema`].
    pub async fn schema_history(
        &self,
        scope: &Scope,
        branch: &str,
    ) -> Result<Vec<Arc<schema::Schema>>> {
        Ok(self.visibility(scope, branch).await?.schemas.clone())
    }

    /// The schema to check a write against: the cached visibility's when there is one (schemas
    /// change rarely, and `set_schema` refreshes this store's cache), else a fresh read.
    pub(crate) async fn write_schema(
        &self,
        scope: &Scope,
        branch: &str,
    ) -> Result<Option<Arc<schema::Schema>>> {
        let cached = self
            .held_vis(&(scope.namespace(), branch.to_string()))
            .map(|(_, v)| v.schema.clone());
        match cached {
            Some(s) => Ok(s),
            None => self.schema(scope, branch).await,
        }
    }

    /// In a typed scope, every id an episode is about must name one of the schema's types. One that doesn't
    /// refuses the write as [`AboutRefused`], naming the episode by its place in `episodes`.
    async fn check_about(&self, scope: &Scope, branch: &str, episodes: &[Episode]) -> Result<()> {
        if episodes.iter().all(|e| e.about.is_empty()) {
            return Ok(());
        }
        if let Some(schema) = self.write_schema(scope, branch).await? {
            for (i, e) in episodes.iter().enumerate() {
                for id in &e.about {
                    if schema.entity_type(id).is_none() {
                        return Err(AboutRefused(format!(
                            "episodes[{i}]: episode {} is about {id:?}, which names no type of schema {}",
                            e.episode_id, schema.name
                        ))
                        .into());
                    }
                }
            }
        }
        Ok(())
    }

    /// Check facts against the branch's schema and fill their typed columns; unchanged when the
    /// scope has no schema. `adds`, when given, is what an extraction offered beyond the scope's schema (an
    /// episode type's catalog): laid over the branch's schema as it is now, additively, so the
    /// stored schema keeps the last word: an addition can't change or retype what it declares.
    async fn typed(
        &self,
        scope: &Scope,
        branch: &str,
        facts: &[Fact],
        adds: Option<&schema::Schema>,
    ) -> Result<Vec<Fact>> {
        let mut out = facts.to_vec();
        let stored = self.write_schema(scope, branch).await?;
        let laid;
        let schema = match adds {
            None => stored.as_deref(),
            Some(a) => {
                laid = schema::overlay(stored.as_deref(), a)
                    .context("what the extraction offered, on the scope's schema")?;
                Some(&laid)
            }
        };
        if let Some(schema) = schema {
            for f in &mut out {
                schema.normalize(f)?;
            }
        }
        Ok(out)
    }

    /// The ledger append is a compare-and-set on the ledger table's snapshot. iceberg-rust's
    /// own commit retry would re-apply a stale append (and its stale parents) onto a newer
    /// snapshot, forking the ledger, so it is turned off for this table; `append_ledger`
    /// retries itself with freshly read heads.
    async fn ensure_ledger_cas(&self) -> Result<()> {
        let table = self.table(SYSTEM_NS, LEDGER).await?;
        let key = TableProperties::PROPERTY_COMMIT_NUM_RETRIES;
        if table.metadata().properties().get(key).map(String::as_str) != Some("0") {
            let tx = Transaction::new(&table);
            tx.update_table_properties()
                .set(key.into(), "0".into())
                .apply(tx)?
                .commit(&*self.catalog())
                .await
                .context("turn off automatic commit retry on the ledger")?;
            self.invalidate(SYSTEM_NS, LEDGER);
        }
        Ok(())
    }

    async fn ensure_table(&self, ns: &str, name: &str, schema: Schema) -> Result<()> {
        let ns_ident = NamespaceIdent::new(ns.into());
        // A table that exists with every column (all but a scope's first request ever, or a new engine's): one
        // catalog call. Anything else goes the long way below, which creates, waits out a rewrite, and evolves.
        let ident = TableIdent::new(ns_ident.clone(), name.into());
        match Box::pin(self.catalog().load_table(&ident)).await {
            Ok(t) => {
                let current = t.metadata().current_schema();
                let mut lacks = (schema.as_struct().fields().iter())
                    .filter(|f| current.field_by_name(&f.name).is_none())
                    .peekable();
                if lacks.peek().is_none()
                    || refused_lately(&t) && lacks.all(|f| may_lack(name, &f.name))
                {
                    return Ok(());
                }
            }
            Err(e) => {
                let e = anyhow::Error::from(e);
                if is_transient(&e) {
                    return Err(e).with_context(|| format!("load {ns}.{name}"));
                }
            }
        }
        // Two processes starting at once both see "missing" and both create: losing that race is
        // fine as long as the object exists afterwards.
        if !self.catalog().namespace_exists(&ns_ident).await?
            && let Err(e) = self
                .catalog()
                .create_namespace(&ns_ident, HashMap::new())
                .await
            && !self.catalog().namespace_exists(&ns_ident).await?
        {
            return Err(e).with_context(|| format!("create namespace {ns}"));
        }
        // A table renamed aside by a rewrite (`offboard`) is missing for a moment: wait for the rewritten
        // one rather than make an empty table in its place.
        let waited = Instant::now();
        while !self.catalog().table_exists(&ident).await?
            && is_aside(&*self.catalog(), &ns_ident, name).await
        {
            anyhow::ensure!(
                waited.elapsed() < REWRITE_WAIT,
                "{ns}.{name} has been renamed aside by a rewrite for {}s",
                REWRITE_WAIT.as_secs()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !self.catalog().table_exists(&ident).await? {
            let creation = TableCreation::builder()
                .name(name.into())
                .schema(schema.clone())
                // Snowflake Horizon accepts external writes on v2 tables only.
                .format_version(FormatVersion::V2)
                .build();
            match self.catalog().create_table(&ns_ident, creation).await {
                Ok(_) => {
                    // One of this name that was deleted before may still be cached: a save would go to it, and be refused.
                    self.forget_cached(ns, name);
                    return Ok(());
                }
                // created concurrently: fall through to the schema check on what is there
                Err(_) if self.catalog().table_exists(&ident).await? => {}
                Err(e) => return Err(e).with_context(|| format!("create table {ns}.{name}")),
            }
        }
        // Additive evolution: add any optional column the engine knows and the table lacks. Two
        // processes on a newer engine both see the column missing and both add it: the loser's commit
        // fails, and it reads the table again, where the column now is.
        let mut evolved = false;
        for attempt in 0.. {
            let table = self.catalog().load_table(&ident).await?;
            let current = table.metadata().current_schema().clone();
            let missing: Vec<_> = schema
                .as_struct()
                .fields()
                .iter()
                .filter(|f| current.field_by_name(&f.name).is_none())
                .collect();
            if missing.is_empty() {
                break;
            }
            evolved = true;
            let can_wait = missing.iter().all(|f| may_lack(name, &f.name));
            let tx = Transaction::new(&table);
            let mut action = tx.update_schema();
            for f in missing {
                anyhow::ensure!(
                    !f.required,
                    "cannot add required column {ns}.{name}.{}",
                    f.name
                );
                action = action.add_column(AddColumn::optional(&f.name, (*f.field_type).clone()));
            }
            match action.apply(tx)?.commit(&*self.catalog()).await {
                Ok(_) => break,
                Err(_) if attempt < 3 => {}
                Err(e) if can_wait => {
                    eprintln!(
                        "ALERT schema: {ns}.{name} can't take the column {}, asked again in {} s; what needs it waits: {e:#}",
                        MAY_LACK.1,
                        ADD_AGAIN.as_secs()
                    );
                    let at = (table.metadata().uuid(), Instant::now());
                    ADD_REFUSED.lock().unwrap().extend([at]);
                    break;
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("evolve schema of {ns}.{name}"));
                }
            }
        }
        if evolved {
            self.invalidate(ns, name);
        }
        Ok(())
    }

    /// Write episodes and facts on `main`, then append the ledger row. Returns the commit id.
    pub async fn commit(
        &self,
        scope: &Scope,
        actor: &str,
        episodes: &[Episode],
        facts: &[Fact],
    ) -> Result<String> {
        self.commit_on(scope, MAIN, actor, episodes, facts).await
    }

    /// Commits `episodes` on main, with `narrowed` (episodes main holds that `actor`, their author, forgets, as
    /// [`Store::current_episodes_seen_where`] gives them, no body, under the ACL they get), in one commit that lands only on a state of main that `holds`
    /// passes: a writer that worked out what to write from what it read is never committed over what another server
    /// wrote since. A commit of anyone else's in the scope doesn't stop it: main is read again and `holds` asked again,
    /// the rows already written. [`Store::commit`] has no such check: it lands on whatever main is.
    ///
    /// `deleted`: a source, and when it was last deleted as the writer read it ([`Store::source_deleted_at`]): a delete of
    /// it since stops the commit too, as what is written may have arrived before that delete.
    ///
    /// `may`: whether the writer may still write, asked of the directory read after the rows are written, so of
    /// someone removed meanwhile nothing is committed that the erasure of what they wrote has gone past.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_checked(
        &self,
        scope: &Scope,
        actor: &str,
        episodes: &[Episode],
        narrowed: &[Episode],
        holds: &(dyn Fn(&Vis) -> bool + Send + Sync),
        deleted: Option<(&str, Option<i64>)>,
        may: &(dyn Fn(&directory::Directory) -> bool + Send + Sync),
    ) -> Result<Checked> {
        let _losing = (!narrowed.is_empty()).then(|| Losing::of(scope.namespace()));
        let _writes = RequestWrites::to(scope);
        self.check_fence()?;
        episode_types::check_stored(episodes)?;
        validate_write(episodes, &[])?;
        validate_write(narrowed, &[])?;
        // Taking memory away goes on in an org that may take no more ([`Store::change_acl_all`]).
        let marks = |e: &Episode| marks_forgotten(e.document.as_deref(), &e.source);
        let adds = narrowed.is_empty() && !episodes.iter().all(marks);
        if adds && let Some(l) = crate::limits::write_gate(scope.org_name()) {
            return Err(l.into());
        }
        let sources: Vec<&str> = episodes.iter().map(|e| e.source.as_str()).collect();
        let (mut capped, mut room) = (None, None);
        if adds {
            capped = workspace::reserve(self, episodes.len()).await?;
            room = workspace::check_write(self, scope, &sources, 0).await?;
        }
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        {
            let mut sent = self.sent_here.lock().unwrap();
            for e in narrowed {
                sent.rows.remove(&(ns.clone(), e.episode_id.clone()));
            }
        }
        let why = match narrowed.is_empty() {
            true => Why::Unsaid,
            false => Why::Forgot,
        };
        let commit = why.new_id(episodes);
        let (mut written, mut erased, mut tries) = (false, false, 0);
        let ended = loop {
            // Its heads first, then the tables: a state that sees from these heads holds every row of their commits,
            // as a commit's rows are written before its ledger row.
            let (mut heads, landed) = {
                let snap = self.ledger_now().await?;
                let ledger = self.ledger_at(&ns, &snap.rows).await;
                let landed = written && ledger.rows.iter().any(|r| r.commit_id == commit);
                (ledger.heads(MAIN), landed)
            };
            // An append whose answer was lost, which a rewrite of the ledger since hid from it.
            if landed {
                break Checked::Committed;
            }
            if tries == CHECKED_TRIES || loads::out_of_time() {
                break Checked::Changed;
            }
            tries += 1;
            heads.sort();
            let vis = self.fresh_visibility(scope, MAIN).await?;
            if vis.heads() != heads.as_slice() {
                continue;
            }
            let mut same = holds(&vis);
            if same && let Some((source, at)) = deleted {
                same = self.source_deleted_at(scope, source).await? == at;
            }
            if !same {
                break Checked::Changed;
            }
            if !written {
                let rows: Vec<(&str, &Episode)> = episodes
                    .iter()
                    .chain(narrowed)
                    .map(|e| (commit.as_str(), e))
                    .collect();
                let table = self.write_target(&ns, EPISODES).await?;
                let put = std::time::SystemTime::now();
                let write = async {
                    let mut there = self.put_again(&table, narrowed).await?;
                    self.write_episodes_but(&ns, &rows, narrowed.len()).await?;
                    if narrowed.is_empty() {
                        return Ok(false);
                    }
                    if bodies_old(put) {
                        there = self.put_again(&table, narrowed).await?;
                    }
                    // An erasure that took one meanwhile took its body before it was put again: that goes too. One that
                    // comes later takes this commit's row and the body with it.
                    Ok(self.take_back(&ns, &commit, &table, &there).await? > 0)
                };
                erased = self.with_texts(&ns, &rows, write).await?;
                written = true;
                #[cfg(debug_assertions)]
                if adds {
                    pause_here("pause_checked").await?;
                }
            }
            let dir = self.directory_loaded_after(Some(Instant::now())).await?;
            let refused = !may(&dir.dir);
            if refused {
                break Checked::Refused;
            }
            if erased {
                break Checked::Changed;
            }
            let landed = self
                .append_ledger_for(&commit, scope, MAIN, actor, &[], episodes, &|l: &Ledger| {
                    let mut now = l.heads(MAIN);
                    now.sort();
                    if now != heads || loads::out_of_time() {
                        return Err(HeadsMoved.into());
                    }
                    Ok(now)
                })
                .await;
            match landed {
                Ok(()) => break Checked::Committed,
                Err(e) if e.is::<HeadsMoved>() => continue,
                Err(e) => match self.listed_now(scope, &commit).await {
                    Ok(true) => break Checked::Committed,
                    Ok(false) if !may_have_landed(&e) => return Err(e),
                    _ if adds => return Err(e),
                    _ => {
                        eprintln!("forget in {scope}: not known whether it was made: {e:#}");
                        return Err(NotFinished::unknown().into());
                    }
                },
            }
        };
        if ended == Checked::Committed {
            if let Some(r) = capped.take() {
                r.landed();
            }
            if let Some(org) = scope.org_name() {
                workspace::landed(org, sources.iter().copied());
            }
            drop(room.take());
            self.content_written(scope);
        } else if written {
            self.take_back_texts(&ns, &commit, episodes).await;
        }
        Ok(ended)
    }

    /// Whether the ledger, read now, lists `commit` of `scope`: what tells whether one whose answer was lost landed.
    async fn listed_now(&self, scope: &Scope, commit: &str) -> Result<bool> {
        let rows = self.side_rows_now(SYSTEM_NS, LEDGER).await?;
        let ledger = self.ledger_at(&scope.namespace(), &rows).await;
        Ok(ledger.rows.iter().any(|r| r.commit_id == commit))
    }

    /// [`Store::commit`] of team lens `lens`'s facts (`<team>/<id>@v<n>`) into an org's scope, as actor `lens:<lens>`: the
    /// only write whose facts may carry a [`LENS_TAG`]. No caller's write reaches it.
    pub async fn commit_lens(
        &self,
        scope: &Scope,
        lens: &str,
        episodes: &[Episode],
        facts: &[Fact],
    ) -> Result<String> {
        let actor = format!("{LENS_ACTOR}{lens}");
        LENS_WRITE
            .scope((), self.commit(scope, &actor, episodes, facts))
            .await
    }

    /// What team lens `lens` read of an org's episodes (`<team>/<id>@v<n>`), as actor `lens:<lens>/<extractor>`: its tagged
    /// facts with its reads (recorded under the lens's own key, so the org's own extraction never takes them for
    /// its own), checked against `adds` laid over the scope's schema. No closures: a lens never ends a fact. On
    /// main only, and never staged for owners: a commit an owner's approval would be needed for is refused whole
    /// ([`governance::OwnerApprovalRequired`]), so the lens leaves facts about owned entities out beforehand.
    pub async fn commit_lens_extracted(
        &self,
        scope: &Scope,
        lens: &str,
        extractor: &str,
        facts: &[Fact],
        extractions: &[Extraction],
        adds: Option<&schema::Schema>,
    ) -> Result<String> {
        anyhow::ensure!(!extractions.is_empty(), "nothing extracted");
        let actor = format!("{LENS_ACTOR}{lens}/{extractor}");
        LENS_WRITE
            .scope(
                (),
                self.commit_full(scope, MAIN, &actor, &[], facts, extractions, &[], adds),
            )
            .await
    }

    /// [`Store::commit`] of episodes the commit queue holds without copying them: a bulk write (an ingest of record
    /// bodies) is held once while it waits for its turn. The caller keeps them to read on.
    pub async fn commit_shared(
        &self,
        scope: &Scope,
        actor: &str,
        episodes: Arc<[Episode]>,
        facts: &[Fact],
    ) -> Result<String> {
        episode_types::check_stored(&episodes)?;
        let id = self
            .commit_shared_full(
                scope,
                MAIN,
                actor,
                episodes,
                facts,
                &[],
                &[],
                None,
                true,
                None,
                Why::Unsaid,
            )
            .await?;
        self.content_written(scope);
        Ok(id)
    }

    /// Same as [`Store::commit`], on a named branch. Every episode must be of an episode type
    /// ([`episode_types::check`]), but for the engine's own documents: nothing untyped is committed.
    pub async fn commit_on(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        episodes: &[Episode],
        facts: &[Fact],
    ) -> Result<String> {
        episode_types::check_stored(episodes)?;
        not_held(branch)?;
        let id = self
            .commit_full(scope, branch, actor, episodes, facts, &[], &[], None)
            .await?;
        if branch == MAIN {
            self.content_written(scope);
        }
        Ok(id)
    }

    /// [`Store::commit`] of the engine's own record of a conversation (a session's transcript, an advice trace, a
    /// run): readers of the scope may be served the state from before it until the next background build
    /// ([`Store::pin_lagging`]), as no one is waiting to find it.
    pub async fn commit_record(
        &self,
        scope: &Scope,
        actor: &str,
        episodes: &[Episode],
    ) -> Result<String> {
        episode_types::check_stored(episodes)?;
        self.commit_full(scope, MAIN, actor, episodes, &[], &[], &[], None)
            .await
    }

    /// Commits `episodes` on main as [`Store::commit_record`] does, in one group commit with whatever else waits, unless
    /// one of their sources was deleted after they `arrived`: then none of them is committed, and the answer is None.
    /// That is asked of the ledger the commit lands on, so nothing slips in between. What was written of a commit left
    /// out stays in the tables with no ledger row naming it, which no reader sees. Fails, with nothing committed, when
    /// the deletes can't be read.
    ///
    /// Where they come with a [`Check`], those it refuses once the commit's turn comes are not written, and the others
    /// are. It is asked again of the ledger the commit lands on, where that is another by then: where it refuses one
    /// more, none is committed, and the answer is None. [`NotChecked`] where it couldn't be asked.
    pub async fn commit_arrived(
        &self,
        scope: &Scope,
        actor: &str,
        episodes: &[Episode],
        arrived: &Arrival,
    ) -> Result<Option<String>> {
        episode_types::check_stored(episodes)?;
        let arrived = Some(arrived.clone());
        let committed = self
            .commit_shared_full(
                scope,
                MAIN,
                actor,
                episodes.into(),
                &[],
                &[],
                &[],
                None,
                false,
                arrived,
                Why::Unsaid,
            )
            .await;
        match committed {
            Err(e) if e.is::<DeletedSince>() => Ok(None),
            r => r.map(Some),
        }
    }

    /// Commit the facts an extractor read from committed episodes, with one [`Extraction`] row per episode
    /// it read (also those it found nothing in), on main. Both land in one commit or neither does.
    /// Commit what a compile wrote (skill, AIP and index documents) with the record of the episodes it read
    /// (`extractions` rows under the compiler's id), on `branch`, in one commit.
    pub async fn commit_compiled(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        documents: &[Episode],
        read: &[Extraction],
    ) -> Result<String> {
        anyhow::ensure!(!read.is_empty(), "nothing compiled");
        not_held(branch)?;
        self.commit_full(scope, branch, actor, documents, &[], read, &[], None)
            .await
    }

    /// Commit what the engine derived from what the scope holds, on main, in one commit: its own records
    /// (`episode_types::ENGINE_SOURCES` documents), facts that cite them or what they rest on, closures citing
    /// them, and the record of what it read (`extractions` rows under its id). A dream's pass, say.
    pub async fn commit_derived(
        &self,
        scope: &Scope,
        actor: &str,
        records: &[Episode],
        facts: &[Fact],
        read: &[Extraction],
        closures: &[Closure],
    ) -> Result<String> {
        anyhow::ensure!(
            records
                .iter()
                .all(|e| episode_types::engine_source(&e.source)),
            "only the engine's own documents are committed as what it derived"
        );
        anyhow::ensure!(
            !(records.is_empty() && facts.is_empty() && read.is_empty() && closures.is_empty()),
            "nothing derived"
        );
        self.commit_full(scope, MAIN, actor, records, facts, read, closures, None)
            .await
    }

    /// `adds`: what the extraction offered beyond the scope's schema (an episode type's catalog).
    /// The commit checks the facts against the scope's schema as it is now with that laid over it
    /// additively, as the read checked them, so a fact the read kept on a catalog predicate isn't refused here;
    /// the scope's schema still has the last word. None: the scope's schema alone.
    pub async fn commit_extracted(
        &self,
        scope: &Scope,
        actor: &str,
        facts: &[Fact],
        extractions: &[Extraction],
        closures: &[Closure],
        adds: Option<&schema::Schema>,
    ) -> Result<String> {
        self.commit_extracted_on(scope, MAIN, actor, facts, extractions, closures, adds)
            .await
    }

    /// [`Store::commit_extracted`] with the engine's own records of what reconcile found among the facts
    /// ([`conflicts`]), in the same commit. Where what extraction read waits for its owners, a record waits with the
    /// fact it was made for, on the same branch ([`Store::stage_extracted`]): it reaches main when that fact is
    /// published, and never if the fact is rejected.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_reconciled(
        &self,
        scope: &Scope,
        actor: &str,
        facts: &[Fact],
        extractions: &[Extraction],
        closures: &[Closure],
        records: &[Episode],
        adds: Option<&schema::Schema>,
    ) -> Result<String> {
        if records.is_empty() {
            return self
                .commit_extracted(scope, actor, facts, extractions, closures, adds)
                .await;
        }
        anyhow::ensure!(!extractions.is_empty(), "nothing extracted");
        anyhow::ensure!(
            records
                .iter()
                .all(|e| episode_types::engine_source(&e.source)),
            "only the engine's own documents are committed as what reconcile found"
        );
        match self
            .commit_full(
                scope,
                MAIN,
                actor,
                records,
                facts,
                extractions,
                closures,
                adds,
            )
            .await
        {
            Err(e) if governance::OwnerApprovalRequired::caused(&e) => {
                Box::pin(self.stage_extracted(
                    scope,
                    actor,
                    facts,
                    extractions,
                    closures,
                    records,
                    adds,
                ))
                .await
            }
            r => r,
        }
    }

    /// [`Store::commit_extracted`] on `branch`: a schema set on a workspace branch has its facts there.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_extracted_on(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        facts: &[Fact],
        extractions: &[Extraction],
        closures: &[Closure],
        adds: Option<&schema::Schema>,
    ) -> Result<String> {
        anyhow::ensure!(!extractions.is_empty(), "nothing extracted");
        match self
            .commit_full(
                scope,
                branch,
                actor,
                &[],
                facts,
                extractions,
                closures,
                adds,
            )
            .await
        {
            // What it read about owned entities waits for their owners; the rest lands.
            Err(e) if branch == MAIN && governance::OwnerApprovalRequired::caused(&e) => {
                Box::pin(self.stage_extracted(
                    scope,
                    actor,
                    facts,
                    extractions,
                    closures,
                    &[],
                    adds,
                ))
                .await
            }
            r => r,
        }
    }

    /// What read each of `ids` on main as `session` sees it (its commits), by any extractor: (extractor, the facts
    /// it kept, or [`FAILED_TRY`] for a failed try), one entry a read. An episode nothing has read yet is absent. A
    /// read the session can't see yet isn't counted, so it is never told an episode was read while the facts that
    /// read made are still beyond it. A team lens's reads aren't the org's and never count.
    pub async fn episode_reads(
        &self,
        session: &Session,
        ids: &HashSet<String>,
    ) -> Result<HashMap<String, Vec<(String, i64)>>> {
        let vis = session.vis();
        let rows = self
            .side_rows(&session.scope().namespace(), EXTRACTIONS)
            .await?;
        let mut out: HashMap<String, Vec<(String, i64)>> = HashMap::new();
        for b in rows.iter() {
            // Read in place, copying only what it keeps ([`extraction_columns`]).
            let ((commit, ep, by), facts) = (extraction_columns(b), longs(b, "facts"));
            for (i, &found) in facts.iter().enumerate() {
                let (ep, by) = (ep.value(i), by.value(i));
                if ids.contains(ep)
                    && vis.committed.contains(commit.value(i))
                    && !by.starts_with(LENS_ACTOR)
                {
                    out.entry(ep.to_string())
                        .or_default()
                        .push((by.to_string(), found.unwrap_or(0)));
                }
            }
        }
        Ok(out)
    }

    /// For each of `eps`, the newest earlier version of its source still current on `branch` that a reader with
    /// `extractor`'s prompt read (whatever its model, as [`Store::to_extract_where_on`] counts reads; a version it
    /// gave up on is not read). A record whose versions stand beside each other (a session's transcript at each of
    /// its ends, an issue as of each update) keeps what was read of the earlier one, so its newer version need
    /// only be read for what it adds. A version a newer one replaced (`replaces_source`) is not current: what was
    /// read of it is hidden with it, and the newer version is read whole.
    pub async fn read_earlier(
        &self,
        scope: &Scope,
        branch: &str,
        extractor: &str,
        eps: &[Episode],
    ) -> Result<HashMap<String, String>> {
        if eps.is_empty() {
            return Ok(HashMap::new());
        }
        let sources: HashSet<&str> = eps.iter().map(|e| e.source.as_str()).collect();
        let (heads, _) = self.episode_heads(scope, branch).await?;
        let mut versions: HashMap<&str, Vec<(i64, String)>> = HashMap::new();
        for e in &heads {
            if let Some(s) = sources.get(e.source.as_str()) {
                versions
                    .entry(s)
                    .or_default()
                    .push((e.occurred_at, e.episode_id.clone()));
            }
        }
        if versions.values().all(|v| v.len() < 2) {
            return Ok(HashMap::new());
        }
        let ns = scope.namespace();
        let (vis, rows) = tokio::try_join!(
            self.visibility(scope, branch),
            self.side_rows(&ns, EXTRACTIONS)
        )?;
        let own = after_model(extractor);
        let mut read: HashSet<&str> = HashSet::new();
        for b in rows.iter() {
            // Read in place ([`extraction_columns`]): the episodes read are borrowed from the cached rows.
            let ((commit, ep, by), facts) = (extraction_columns(b), longs(b, "facts"));
            for (i, &found) in facts.iter().enumerate() {
                let by = by.value(i);
                let same = by == extractor || own.is_some() && after_model(by) == own;
                if same && found != Some(FAILED_TRY) && vis.committed.contains(commit.value(i)) {
                    read.insert(ep.value(i));
                }
            }
        }
        let mut out = HashMap::new();
        for e in eps {
            let Some(vs) = versions.get(e.source.as_str()) else {
                continue;
            };
            let earlier = vs
                .iter()
                .filter(|(at, id)| {
                    id != &e.episode_id && *at <= e.occurred_at && read.contains(id.as_str())
                })
                .max();
            if let Some((_, id)) = earlier {
                out.insert(e.episode_id.clone(), id.clone());
            }
        }
        Ok(out)
    }

    /// The episodes `extractor` has already read on main, or given up on.
    pub async fn extracted(&self, scope: &Scope, extractor: &str) -> Result<HashSet<String>> {
        self.extracted_on(scope, MAIN, extractor).await
    }

    /// [`Store::extracted`] as `branch` sees it: the reads its commits record.
    pub async fn extracted_on(
        &self,
        scope: &Scope,
        branch: &str,
        extractor: &str,
    ) -> Result<HashSet<String>> {
        self.reads(scope, branch, extractor, false).await
    }

    /// The episodes an extractor with `extractor`'s prompt has read on `branch`, whatever its model: an id
    /// `<model>@<prompt hash>…` counts every read recorded under the same prompt hash and what follows it. So an
    /// org that changes its extraction model has only new episodes read by it, not its whole history again (on
    /// a large org that is thousands of dollars). An id without a prompt hash counts only its own reads.
    async fn read_by_any_model(
        &self,
        scope: &Scope,
        branch: &str,
        extractor: &str,
    ) -> Result<HashSet<String>> {
        let Some(own) = after_model(extractor) else {
            return self.reads(scope, branch, extractor, false).await;
        };
        let ns = scope.namespace();
        let rows = self.side_rows(&ns, EXTRACTIONS).await?;
        let mut readers: HashSet<&str> = HashSet::from([extractor]);
        for b in rows.iter() {
            // Read in place ([`extraction_columns`]): each reader's id is borrowed from the cached rows.
            let by = extraction_columns(b).2;
            readers.extend(
                (0..b.num_rows())
                    .map(|i| by.value(i))
                    .filter(|by| after_model(by) == Some(own)),
            );
        }
        let mut done = HashSet::new();
        for r in readers {
            done.extend(self.reads(scope, branch, r, false).await?);
        }
        Ok(done)
    }

    /// The episodes `extractor` has read on `branch`, or given up on. With `since_revival`, an episode a newer
    /// version superseded and that was written again since counts only by what was read of it after it came
    /// back: a reader whose output the newer version overwrote (the compiler's library) reads it again.
    async fn reads(
        &self,
        scope: &Scope,
        branch: &str,
        extractor: &str,
        since_revival: bool,
    ) -> Result<HashSet<String>> {
        let ns = scope.namespace();
        let (vis, rows) = tokio::try_join!(
            self.visibility(scope, branch),
            self.side_rows(&ns, EXTRACTIONS)
        )?;
        let ledger = match since_revival && !vis.revived.is_empty() {
            true => Some(
                self.ledger_at(&ns, &self.rows(SYSTEM_NS, LEDGER).await?.rows)
                    .await,
            ),
            false => None,
        };
        let times = ledger.as_ref().map(|l| l.times());
        let mut done: HashSet<String> = HashSet::new();
        let mut failed: HashMap<&str, usize> = HashMap::new();
        for b in rows.iter() {
            // Read in place, copying only the episodes it keeps ([`extraction_columns`]).
            let ((commit, ep, by), facts) = (extraction_columns(b), longs(b, "facts"));
            for (i, &found) in facts.iter().enumerate() {
                let (commit, ep) = (commit.value(i), ep.value(i));
                if by.value(i) != extractor || !vis.committed.contains(commit) {
                    continue;
                }
                if let Some(times) = &times
                    && let Some(back) = vis.revived.get(ep)
                    && times.get(commit).is_none_or(|t| t < back)
                {
                    continue;
                }
                if found == Some(FAILED_TRY) {
                    *failed.entry(ep).or_default() += 1;
                } else if !done.contains(ep) {
                    done.insert(ep.to_string());
                }
            }
        }
        done.extend(
            failed
                .into_iter()
                .filter(|(_, n)| *n >= EXTRACT_TRIES)
                .map(|(ep, _)| ep.to_string()),
        );
        Ok(done)
    }

    /// [`Store::to_extract_where_on`] for a reader whose output a record's newer version overwrites (the compiler's
    /// library, which the newest version it read updated): a version a newer one superseded and that was written
    /// again since reads as unread, as a new episode does, so what it says is read back in. Facts need no such
    /// read: the ones an episode supports come back with it.
    pub async fn to_reread_on(
        &self,
        scope: &Scope,
        branch: &str,
        extractor: &str,
        limit: usize,
    ) -> Result<(Vec<Episode>, Vec<String>)> {
        let done = self.reads(scope, branch, extractor, true).await?;
        self.unread(scope, branch, &done, limit, &|_| true, false, None)
            .await
    }

    /// Committed episodes on main that `extractor` hasn't read, oldest first, at most `limit`, with their
    /// bodies, and apart the ids of those whose body couldn't be read. For the engine's own extraction,
    /// which reads every episode whatever its ACL; the facts it writes cite them, so readers still see only
    /// what the episodes allow. Only the episodes `keep` takes (judged on their source, time and subjects,
    /// before any body is read): each extraction path picks its own episodes before the limit applies, so
    /// one path never starves on episodes another owns.
    pub async fn to_extract_where(
        &self,
        scope: &Scope,
        extractor: &str,
        limit: usize,
        keep: &(dyn Fn(&Episode) -> bool + Send + Sync),
    ) -> Result<(Vec<Episode>, Vec<String>)> {
        self.to_extract_where_on(scope, MAIN, extractor, limit, keep)
            .await
    }

    /// [`Store::to_extract_where`] on `branch`. Each episode carries its document key, if it is a version of one.
    pub async fn to_extract_where_on(
        &self,
        scope: &Scope,
        branch: &str,
        extractor: &str,
        limit: usize,
        keep: &(dyn Fn(&Episode) -> bool + Send + Sync),
    ) -> Result<(Vec<Episode>, Vec<String>)> {
        let done = self.read_by_any_model(scope, branch, extractor).await?;
        self.unread(scope, branch, &done, limit, keep, false, None)
            .await
    }

    /// [`Store::to_extract_where`], newest first: a backfill reads recent history before old.
    pub async fn to_backfill(
        &self,
        scope: &Scope,
        extractor: &str,
        limit: usize,
        keep: &(dyn Fn(&Episode) -> bool + Send + Sync),
    ) -> Result<(Vec<Episode>, Vec<String>)> {
        let done = self.read_by_any_model(scope, MAIN, extractor).await?;
        self.unread(scope, MAIN, &done, limit, keep, true, None)
            .await
    }

    /// [`Store::to_extract_where_on`], leaving out an episode while one `extractor` has read stands for it: one of
    /// its group ([`Once::key`]) that every reader of it may read (that one's ACL holds each of its entries) and
    /// that says the same ([`Once::same`]). Worked out at each call from what is current, so once the one read is
    /// retracted or replaced, the one left out is read.
    pub async fn to_extract_once_on(
        &self,
        scope: &Scope,
        branch: &str,
        extractor: &str,
        limit: usize,
        keep: &(dyn Fn(&Episode) -> bool + Send + Sync),
        once: &Once<'_>,
    ) -> Result<(Vec<Episode>, Vec<String>)> {
        let done = self.read_by_any_model(scope, branch, extractor).await?;
        self.unread(scope, branch, &done, limit, keep, false, Some(once))
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn unread(
        &self,
        scope: &Scope,
        branch: &str,
        done: &HashSet<String>,
        limit: usize,
        keep: &(dyn Fn(&Episode) -> bool + Send + Sync),
        newest_first: bool,
        once: Option<&Once<'_>>,
    ) -> Result<(Vec<Episode>, Vec<String>)> {
        let (heads, snap) = self.episode_heads(scope, branch).await?;
        // A pass over every episode (staging ampup's took 3 s): off the async workers when there are many.
        let (mut todo, stand) = running::cpu(heads.len() >= running::CPU_ROWS, || {
            // What has been read, by `once`'s group: what may stand for an unread episode of the group.
            let mut stand: HashMap<String, Vec<Episode>> = HashMap::new();
            if let Some(o) = once {
                for e in heads.iter().filter(|e| done.contains(&e.episode_id)) {
                    if let Some(k) = (o.key)(e) {
                        stand.entry(k).or_default().push(e.clone());
                    }
                }
            }
            // `keep` may judge a head by when it arrived; what is read is written as an episode is, so the time
            // goes no further ([`Episode::recorded_at`]: None is now).
            let mut todo: Vec<Episode> = heads
                .into_iter()
                .filter(|e| !done.contains(&e.episode_id) && keep(e))
                .map(|e| Episode {
                    recorded_at: None,
                    ..e
                })
                .collect();
            todo.sort_by_key(|e| e.occurred_at);
            if newest_first {
                todo.reverse();
            }
            (todo, stand)
        });
        let table = snap.table.clone();
        let body_of = |id: &str| {
            let (io, path) = (table.file_io().clone(), body_path(&table, id));
            async move {
                with_retries(|| async { Ok(io.new_input(path.clone())?.read().await?) })
                    .await
                    .map(|b| b.to_vec())
            }
        };
        // Left out before the limit, so what one read stands for never takes a place in it. Only an episode with a
        // read one of its group that every reader of it may read has bodies read here; each pair is judged once.
        if let Some(o) = once.filter(|_| !stand.is_empty()) {
            let covers = |e: &Episode, r: &Episode| {
                !e.acl.is_empty() && e.acl.iter().all(|a| r.acl.contains(a))
            };
            let mut kept = Vec::with_capacity(todo.len());
            for e in todo {
                let readable: Vec<&Episode> = (o.key)(&e)
                    .and_then(|k| stand.get(&k))
                    .map(|rs| rs.iter().filter(|r| covers(&e, r)).collect())
                    .unwrap_or_default();
                let mut stood_for = false;
                let mut mine: Option<Vec<u8>> = None;
                for r in readable {
                    let pair = format!("{}\n{}", e.episode_id, r.episode_id);
                    let judged = ONCE_JUDGED.lock().unwrap().get(&pair).copied();
                    let same = match judged {
                        Some(same) => same,
                        None => {
                            if mine.is_none() {
                                mine = body_of(&e.episode_id).await.ok();
                            }
                            let (Some(m), Ok(theirs)) = (&mine, body_of(&r.episode_id).await)
                            else {
                                continue;
                            };
                            let same = (o.same)(
                                &Episode {
                                    body: m.clone(),
                                    ..e.clone()
                                },
                                &Episode {
                                    body: theirs,
                                    ..r.clone()
                                },
                            );
                            let mut judged = ONCE_JUDGED.lock().unwrap();
                            // Ids name bodies, so a judgement holds for good; the map is only kept from growing
                            // without end.
                            if judged.len() >= ONCE_JUDGED_MAX {
                                judged.clear();
                            }
                            judged.insert(pair, same);
                            same
                        }
                    };
                    if same {
                        stood_for = true;
                        break;
                    }
                }
                if !stood_for {
                    kept.push(e);
                }
            }
            todo = kept;
        }
        todo.truncate(limit);
        let reads = todo.into_iter().map(|e| {
            let (io, path) = (table.file_io().clone(), body_path(&table, &e.episode_id));
            async move {
                let body =
                    with_retries(|| async { Ok(io.new_input(path.clone())?.read().await?) }).await;
                match body {
                    Ok(b) => Ok(Episode {
                        body: b.to_vec(),
                        ..e
                    }),
                    Err(err) => {
                        eprintln!("episode {}: body unreadable: {err:#}", e.episode_id);
                        Err(e.episode_id)
                    }
                }
            }
        });
        // One unreadable body mustn't hold up the rest: it comes back apart, as a failed try.
        let (mut read, mut unreadable) = (vec![], vec![]);
        let mut results = futures::stream::iter(reads).buffer_unordered(32);
        while let Some(r) = results.next().await {
            match r {
                Ok(e) => read.push(e),
                Err(id) => unreadable.push(id),
            }
        }
        // Bodies come back in whatever order they were read: episodes of the same time keep the id order they were
        // picked in, so a run over the same episodes reads them in the same order (and asks a model the same).
        read.sort_by(|a: &Episode, b: &Episode| {
            (a.occurred_at, &a.episode_id).cmp(&(b.occurred_at, &b.episode_id))
        });
        if newest_first {
            read.reverse();
        }
        unreadable.sort();
        Ok((read, unreadable))
    }

    /// Every committed, unretracted episode of the scope on `branch`, once each, without its body; and the
    /// episodes table it was read from (for the bodies).
    async fn episode_heads(&self, scope: &Scope, branch: &str) -> Result<(Vec<Episode>, Snapshot)> {
        let ns = scope.namespace();
        let vis = self.visibility(scope, branch).await?;
        let snap = self.rows(&ns, EPISODES).await?;
        // A pass over every episode (56,000 on staging's ampup, seconds of CPU): off the async workers when large.
        let rows = snap.rows.iter().map(RecordBatch::num_rows).sum::<usize>();
        let heads = running::cpu(rows >= running::CPU_ROWS, || {
            let mut todo: BTreeMap<String, Episode> = BTreeMap::new();
            for b in snap.rows.iter() {
                let (commit, id, source) = (
                    strings(b, "commit_id"),
                    strings(b, "episode_id"),
                    strings(b, "source"),
                );
                let at = timestamps(b, "occurred_at");
                let recorded = timestamps(b, "recorded_at");
                let about = optional_strings(b, "about");
                let docs = optional_strings(b, "document");
                for i in 0..b.num_rows() {
                    if !vis.committed.contains(&commit[i]) || vis.is_retracted(&id[i]) {
                        continue;
                    }
                    // A head's `recorded_at` is when this version first arrived: its first row's time (a changed ACL
                    // or a note kept on it writes it again, later). A row from before rows carried a time is old:
                    // None.
                    let first = recorded[i];
                    let acl = vis.acls.get(&id[i]).cloned().unwrap_or_default();
                    todo.entry(id[i].clone())
                        .and_modify(|e| {
                            e.recorded_at = match (e.recorded_at, first) {
                                (Some(a), Some(b)) => Some(a.min(b)),
                                _ => None,
                            }
                        })
                        .or_insert_with(|| Episode {
                            episode_id: id[i].clone(),
                            source: source[i].clone(),
                            occurred_at: at[i].unwrap_or_default(),
                            acl,
                            about: about[i].as_deref().map(split_list).unwrap_or_default(),
                            index_text: true,
                            body: vec![],
                            recorded_at: first,
                            document: docs[i].clone(),
                            conversation: None,
                        });
                }
            }
            todo.into_values().collect()
        });
        Ok((heads, snap))
    }

    /// The committed, unretracted episodes of the scope on `branch` whose source `of` takes and that the store
    /// first recorded at or after `since` (microseconds): what arrived lately, whenever it says it happened. An
    /// episode written again since (a changed ACL, a note kept on it) keeps its first row's time, so rewriting
    /// an old one never makes it new.
    pub async fn first_recorded_since(
        &self,
        scope: &Scope,
        branch: &str,
        since: i64,
        of: &(dyn Fn(&str) -> bool + Send + Sync),
    ) -> Result<HashSet<String>> {
        let ns = scope.namespace();
        let vis = self.visibility(scope, branch).await?;
        let snap = self.rows(&ns, EPISODES).await?;
        // A pass over every episode row, as `episode_heads`' is: off the async workers when large.
        let rows = snap.rows.iter().map(RecordBatch::num_rows).sum::<usize>();
        Ok(running::cpu(rows >= running::CPU_ROWS, || {
            let mut first: HashMap<String, i64> = HashMap::new();
            for b in snap.rows.iter() {
                let (commit, id, source) = (
                    strings(b, "commit_id"),
                    strings(b, "episode_id"),
                    strings(b, "source"),
                );
                let recorded = timestamps(b, "recorded_at");
                for i in 0..b.num_rows() {
                    if !of(&source[i])
                        || !vis.committed.contains(&commit[i])
                        || vis.is_retracted(&id[i])
                    {
                        continue;
                    }
                    // A row with no time recorded is from before rows carried one: old, never lately arrived.
                    let at = recorded[i].unwrap_or(i64::MIN);
                    first
                        .entry(id[i].clone())
                        .and_modify(|t| *t = (*t).min(at))
                        .or_insert(at);
                }
            }
            first
                .into_iter()
                .filter(|(_, at)| *at >= since)
                .map(|(id, _)| id)
                .collect()
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_full(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        episodes: &[Episode],
        facts: &[Fact],
        extractions: &[Extraction],
        closures: &[Closure],
        adds: Option<&schema::Schema>,
    ) -> Result<String> {
        self.commit_shared_full(
            scope,
            branch,
            actor,
            episodes.into(),
            facts,
            extractions,
            closures,
            adds,
            false,
            None,
            Why::Unsaid,
        )
        .await
    }

    /// [`Store::commit_full`] of `episodes` on main, under an id that says `why`.
    async fn commit_why(
        &self,
        scope: &Scope,
        actor: &str,
        episodes: &[Episode],
        why: Why,
    ) -> Result<String> {
        self.commit_shared_full(
            scope,
            MAIN,
            actor,
            episodes.into(),
            &[],
            &[],
            &[],
            None,
            false,
            None,
            why,
        )
        .await
    }

    /// [`Store::commit_full`] of episodes the caller shares with the commit queue rather than copies into it: a
    /// large batch (an ingest of record bodies) is held once while it waits for its turn, not twice.
    #[allow(clippy::too_many_arguments)]
    async fn commit_shared_full(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        shared: Arc<[Episode]>,
        facts: &[Fact],
        extractions: &[Extraction],
        closures: &[Closure],
        adds: Option<&schema::Schema>,
        leave_if_gone: bool,
        arrived: Option<Arrival>,
        why: Why,
    ) -> Result<String> {
        let episodes: &[Episode] = &shared;
        // The work that wrote a record made it: a job later run for the record (its extraction) links its trace
        // to this work's ([`genai_trace::makes`]). A handful at most: a load's thousands are no one unit's.
        if genai_trace::enabled() {
            for e in episodes.iter().take(8) {
                genai_trace::makes(&format!("episode:{}", e.episode_id));
            }
        }
        let _writes = RequestWrites::to(scope);
        self.check_fence()?;
        validate_write(episodes, facts)?;
        lens_writer(facts)?;
        // An org past its expiry takes no new memory (`crate::limits`), whichever way it comes; what changes only
        // what it holds (facts read from it, retractions) goes on.
        if !episodes.is_empty()
            && let Some(l) = crate::limits::write_gate(scope.org_name())
        {
            return Err(l.into());
        }
        crate::phases::mark("commit: reserving");
        let capped = workspace::reserve(self, episodes.len()).await?;
        crate::phases::mark("commit: workspace limits");
        let sources: Vec<&str> = episodes.iter().map(|e| e.source.as_str()).collect();
        let _workspace = workspace::check_write(self, scope, &sources, facts.len()).await?;
        crate::phases::mark("commit: closures");
        let ends: Vec<(&FactId, i64)> = closures.iter().map(|c| (&c.fact_id, c.valid_to)).collect();
        let cited: Vec<(&str, &[Episode])> = closures
            .iter()
            .map(|c| (c.episode_id.as_str(), episodes))
            .collect();
        self.check_closures(scope, branch, &ends, &cited).await?;
        crate::phases::mark("commit: typing facts");
        let facts = &self.typed(scope, branch, facts, adds).await?;
        crate::phases::mark("commit: about");
        self.check_about(scope, branch, episodes).await?;
        crate::phases::mark("commit: queued");
        // Main always exists; only a named branch needs a ledger read to check.
        if branch != MAIN {
            let ledger = self.ledger(scope).await?;
            anyhow::ensure!(
                ledger.base(branch).is_some(),
                "no branch {branch:?} in {}",
                scope.namespace()
            );
        }
        if branch == MAIN {
            self.say_written_again(scope, actor, episodes);
        }
        // Group commit: concurrent commits on this store share one data append per table and
        // one ledger append. The first caller in leads, committing whatever is queued (its own
        // request included) until the queue is empty; everyone gets their own commit id.
        let (done, wait) = tokio::sync::oneshot::channel();
        // A turn let go meanwhile takes no more: refused as by its fence, before anything is written.
        let under: Option<Vec<_>> = self.turns.iter().map(|t| t.begin()).collect();
        let under = under.ok_or(Fenced)?;
        let lead = {
            let mut g = self.group.lock().unwrap();
            g.queue.push(PendingCommit {
                scope: scope.clone(),
                branch: branch.to_string(),
                actor: actor.to_string(),
                episodes: shared.clone(),
                facts: facts.to_vec(),
                extractions: extractions.to_vec(),
                closures: closures.to_vec(),
                why,
                done,
                capped,
                _workspace,
                fence: self.fence.clone(),
                under,
                queued_at: Instant::now(),
                marks: crate::phases::here(),
                caller: crate::loads::caller(),
                request: crate::loads::is_request(),
                leave_if_gone,
                arrived,
                began: self.place(),
            });
            !std::mem::replace(&mut g.leading, true)
        };
        if lead {
            // In a task of its own: the commits it takes on must land even if this caller goes away. Unfenced:
            // it writes other callers' commits too, each checked against its own fence.
            let mut store = self.clone();
            store.fence = None;
            tokio::spawn(async move { store.lead_commits().await });
        }
        let committed = wait
            .await
            .map_err(|_| anyhow::anyhow!("the group-commit leader stopped"))
            .inspect(|_| crate::phases::mark("commit: landed"))?
            // The leader hands each commit its outcome as text (one failure can be several commits'); an owner's
            // refusal is typed again here, so a caller can tell it apart (`commit_extracted_on`).
            // So is a delete that landed first ([`Store::commit_arrived`]).
            .map_err(|e| {
                if governance::OwnerApprovalRequired::is_message(&e) {
                    governance::OwnerApprovalRequired.into()
                } else if e == DeletedSince.to_string() {
                    DeletedSince.into()
                } else if e == NotChecked.to_string() {
                    NotChecked.into()
                } else if e == ChangedSince.to_string() {
                    ChangedSince.into()
                } else {
                    retry::heard(anyhow::anyhow!(e))
                }
            });
        // A bulk commit (an ingest, a load) is not a copy anyone sends again: only a few episodes at a time are kept.
        if committed.is_ok()
            && branch == MAIN
            && !episodes.is_empty()
            && episodes.len() <= SENT_HERE_COMMIT
        {
            self.sent_here
                .lock()
                .unwrap()
                .insert(&scope.namespace(), episodes);
        }
        committed
    }

    /// Says (at most once a minute a scope) who writes on main episodes its last state already holds: each such
    /// write makes the next read look at what the new rows say ([`Vis::only_added`]), and one that changes
    /// anything builds the state again.
    fn say_written_again(&self, scope: &Scope, actor: &str, episodes: &[Episode]) {
        let ns = scope.namespace();
        let Some(vis) = self
            .vis
            .lock()
            .unwrap()
            .get(&(ns.clone(), MAIN.to_string()))
            .map(|(_, v)| v.clone())
        else {
            return;
        };
        let again: Vec<&Episode> = episodes
            .iter()
            .filter(|e| {
                vis.acls.contains_key(&e.episode_id)
                    || vis.retracted.contains(&e.episode_id)
                    || vis.documents.of.contains_key(&e.episode_id)
            })
            .collect();
        if again.is_empty() {
            return;
        }
        static SAID: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
            std::sync::LazyLock::new(Mutex::default);
        {
            let mut said = SAID.lock().unwrap();
            if said
                .get(&ns)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
            {
                return;
            }
            said.insert(ns.clone(), Instant::now());
        }
        let families: BTreeSet<String> = again.iter().map(|e| source_family(&e.source)).collect();
        eprintln!(
            "episodes written again on {ns} main by {actor}: {} of {} (sources {})",
            again.len(),
            episodes.len(),
            families.into_iter().collect::<Vec<_>>().join(", ")
        );
    }

    /// Of `episodes`, about to be written on main, those main holds already just as they are: its last state
    /// (built within [`VIS_LAG_LIMIT`], after this store's last write to the scope, and not aged) holds each one
    /// current, its newest row saying the same ([`RowSays`]). With them, for each of `sources`, every episode of
    /// it current in that state. Empty when there is no such state, or none is held: the write goes ahead as sent.
    /// What another store wrote since the state was built is unknown to it: a version retired or an ACL narrowed
    /// there in that time is not undone by an episode sent again here, which the next send, seen by a newer
    /// state, writes.
    pub async fn held_as_is(
        &self,
        scope: &Scope,
        episodes: &[Episode],
        sources: &BTreeSet<String>,
    ) -> Result<HeldAsIs> {
        self.held_on_main(scope, episodes, sources, false).await
    }

    /// Of `episodes`, about to be written on main, those main holds already as they are but for when they occurred
    /// ([`Store::held_as_is`], the time aside): a record its writer sends again with the time of this send (a
    /// session's transcript at its second end, a note a hook sent again after a timeout). Written, it would change
    /// only that time, and the next read of the scope would wait for a full build of the state
    /// ([`Vis::only_added`]). A version of a document counts only while it is the document's newest version: the
    /// time orders a document's versions, so an older one sent again is current again and is written. Unlike
    /// `held_as_is`, it reads main as of the tables now ([`Store::held_state`]), not the last state as long as it is
    /// recent: in a quiet scope that state ages while it still serves, and what was forgotten since counts.
    pub async fn held_but_time(
        &self,
        scope: &Scope,
        episodes: &[Episode],
    ) -> Result<HashSet<String>> {
        Ok(self
            .held_on_main(scope, episodes, &BTreeSet::new(), true)
            .await?
            .same)
    }

    /// Main's state as of the tables as they are now, for [`Store::held_but_time`], from the last one built
    /// (`built_from`, `last`): none when getting it would take a full build, or when none of `episodes` can be on
    /// main (the last state doesn't hold one and nothing was added since).
    /// - Nothing changed since: the last state.
    /// - Something since may take memory away ([`Vis::only_added`] refuses it): none. The next read builds the state
    ///   in full whatever this write does, and the write goes ahead as sent: waiting for that build here would make
    ///   the writer wait seconds in a large scope.
    /// - Only additions since: the last state still says of each episode it holds what a build would (an episode
    ///   it holds written again any other way is refused above), so it serves, with what was added since
    ///   ([`Added`]): an episode a write since added (the same record sent twice, its first copy committed after
    ///   the state was built) is held when that write's row says the same. But for a version of a document the
    ///   state holds, where a newer version added since would be current: with one of those among `episodes`, the
    ///   state is built for the tables now, the incremental build the next read would make, never a full one
    ///   (unless a removal lands in between); none where the state is due its periodic full build.
    async fn held_state(
        &self,
        scope: &Scope,
        episodes: &[Episode],
        built_from: VisStamp,
        last: Arc<Vis>,
    ) -> Result<Held> {
        let ns = scope.namespace();
        let (_, (ledger, rows, quotes, schemas, closures, retractions, retention, decisions), _) =
            self.vis_tables(&ns).await?;
        let now: VisStamp = [
            ledger.rows,
            rows.rows,
            quotes.rows,
            schemas,
            closures,
            retractions,
            retention,
            decisions,
        ];
        let known = episodes
            .iter()
            .any(|e| last.acls.contains_key(&e.episode_id));
        if built_from.iter().zip(&now).all(|(a, b)| Arc::ptr_eq(a, b)) {
            return Ok(match known {
                true => Held::State(Box::new(HeldState {
                    stamp: built_from,
                    vis: last,
                    added: None,
                })),
                false => Held::None,
            });
        }
        let added = {
            let (last, ns, built_from, now) =
                (last.clone(), ns.clone(), built_from.clone(), now.clone());
            tokio::task::spawn_blocking(move || last.only_added(&ns, &built_from, &now))
                .await
                .map_err(crate::crash::stopped)?
        };
        let added = match added {
            Ok(added) => added,
            // Only episodes written again since: a copy this store wrote a moment ago, just as it is sent again, is
            // held without the state. Written, it would land after the full build that is due read the tables, and
            // the read after it would build in full again.
            Err(WRITTEN_AGAIN) => {
                let sent = self
                    .sent_again(&ns, episodes, &built_from, &last, &now)
                    .await?;
                return Ok(match sent.is_empty() {
                    true => Held::None,
                    false => Held::Sent(sent),
                });
            }
            Err(_) => return Ok(Held::None),
        };
        if !known
            && !episodes
                .iter()
                .any(|e| added.episodes.contains_key(&e.episode_id))
        {
            return Ok(Held::None);
        }
        let documents = episodes
            .iter()
            .any(|e| e.document.is_some() && last.acls.contains_key(&e.episode_id));
        if !documents {
            return Ok(Held::State(Box::new(HeldState {
                stamp: built_from,
                vis: last,
                added: Some((now, added)),
            })));
        }
        // A state overdue its periodic full build would be built in full here: the next read builds it so anyway.
        if vis_full_overdue(&last) {
            return Ok(Held::None);
        }
        let current = self.visibility(scope, MAIN).await?;
        Ok(self
            .vis
            .lock()
            .unwrap()
            .get(&(ns, MAIN.to_string()))
            .filter(|(_, v)| Arc::ptr_eq(v, &current))
            .cloned()
            .map_or(Held::None, |(stamp, vis)| {
                Held::State(Box::new(HeldState {
                    stamp,
                    vis,
                    added: None,
                }))
            }))
    }

    /// Of `episodes`, sent again while main's last state (`last`, built from `built_from`) can't be used because
    /// episodes were written again since ([`WRITTEN_AGAIN`]: no side table, rewrite or merge), those this store
    /// committed to main within [`SENT_HERE_FOR`] ([`SentHere`]) just as they are sent, but for the time, and still so:
    /// - not a version of a document (an older version sent again is current again), nor retracted in the state;
    /// - the last state holds it with its newest row saying the same, or doesn't hold it and this store committed it
    ///   after the state was built, so nothing the state reflects took it away;
    /// - every row of it in the tables now (`now`), written anywhere, committed or not, says the same: a forget or
    ///   an ACL change made since, here or on another server, is a row that differs;
    /// - no side row (a retraction, closure, retention, schema or decision) whose commit landed since.
    async fn sent_again(
        &self,
        ns: &str,
        episodes: &[Episode],
        built_from: &VisStamp,
        last: &Arc<Vis>,
        now: &VisStamp,
    ) -> Result<HashSet<String>> {
        let candidates: HashMap<String, RowSays> = {
            let sent = self.sent_here.lock().unwrap();
            episodes
                .iter()
                .filter(|e| e.document.is_none())
                .filter_map(|e| {
                    let (row, at) = sent.rows.get(&(ns.to_string(), e.episode_id.clone()))?;
                    let fresh = at.elapsed() < SENT_HERE_FOR;
                    let same = row.but_time() == RowSays::of(e).but_time();
                    let after = last.acls.contains_key(&e.episode_id) || *at > last.built_at;
                    let retracted = last.retracted.contains(&e.episode_id);
                    (fresh && same && after && !retracted)
                        .then(|| (e.episode_id.clone(), RowSays::of(e)))
                })
                .collect()
        };
        if candidates.is_empty() {
            return Ok(HashSet::new());
        }
        let (built_from, last, now) = (built_from.clone(), last.clone(), now.clone());
        Ok(tokio::task::spawn_blocking(move || {
            // A side row written before its commit takes effect with it ([`Vis::only_added`] looks for one only once
            // no episode was written again): one whose commit landed since, in any scope, may take memory away.
            let Some(ledger) = added_batches(&built_from[0], &now[0]) else {
                return HashSet::new();
            };
            let commits: HashSet<&str> = ledger
                .iter()
                .flat_map(|b| {
                    let c = b
                        .column_by_name("commit_id")
                        .expect("commit_id")
                        .as_string::<i32>();
                    (0..b.num_rows()).map(move |i| c.value(i))
                })
                .collect();
            let side_landed = now[2..].iter().flat_map(|t| t.iter()).any(|b| {
                b.column_by_name("commit_id").is_some_and(|c| {
                    let c = c.as_string::<i32>();
                    (0..c.len()).any(|i| commits.contains(c.value(i)))
                })
            });
            if side_landed {
                return HashSet::new();
            }
            let known: HashSet<&str> = candidates
                .keys()
                .map(String::as_str)
                .filter(|id| last.acls.contains_key(*id))
                .collect();
            let held = newest_rows(&built_from[1], &last.committed, &known);
            let mut ok: HashSet<String> = candidates
                .iter()
                .filter(|(id, row)| {
                    !known.contains(id.as_str())
                        || held
                            .get(*id)
                            .and_then(Option::as_ref)
                            .is_some_and(|h| h.but_time() == row.but_time())
                })
                .map(|(id, _)| id.clone())
                .collect();
            for b in now[1].iter() {
                let ids = b
                    .column_by_name("episode_id")
                    .expect("episode_id")
                    .as_string::<i32>();
                for i in 0..b.num_rows() {
                    let id = ids.value(i);
                    if ok.contains(id) && RowSays::at(b, i).but_time() != candidates[id].but_time()
                    {
                        ok.remove(id);
                    }
                }
            }
            ok
        })
        .await
        .map_err(crate::crash::stopped)?)
    }

    /// [`Store::held_as_is`], or, `any_time`, [`Store::held_but_time`].
    async fn held_on_main(
        &self,
        scope: &Scope,
        episodes: &[Episode],
        sources: &BTreeSet<String>,
        any_time: bool,
    ) -> Result<HeldAsIs> {
        let ns = scope.namespace();
        let key = (ns.clone(), MAIN.to_string());
        let Some((stamp, vis)) = self.held_vis(&key) else {
            return Ok(HeldAsIs::default());
        };
        let known = episodes
            .iter()
            .any(|e| vis.acls.contains_key(&e.episode_id));
        let since = |w: &Mutex<HashMap<String, Instant>>| {
            w.lock()
                .unwrap()
                .get(&ns)
                .is_some_and(|w| *w >= vis.built_at)
        };
        let written_since = since(&self.written);
        let aged = vis.fresh_until.is_some_and(|t| now_micros() >= t);
        let HeldState { stamp, vis, added } = match any_time {
            false => {
                if aged || !known || vis.built_at.elapsed() >= VIS_LAG_LIMIT || written_since {
                    return Ok(HeldAsIs::default());
                }
                HeldState {
                    stamp,
                    vis,
                    added: None,
                }
            }
            // An aged state is rebuilt by the next read, and none of `episodes` in the last state, none of which this
            // store wrote lately ([`SentHere`]), holds none: either way none is held, with no table read, as for any
            // brand-new note.
            true if aged
                || (!known && !self.sent_here.lock().unwrap().holds_any(&ns, episodes)) =>
            {
                return Ok(HeldAsIs::default());
            }
            true => match self.held_state(scope, episodes, stamp, vis).await? {
                Held::State(current) => *current,
                Held::None => return Ok(HeldAsIs::default()),
                Held::Sent(same) => {
                    eprintln!(
                        "held check on {ns} main: {} sent again while a full build is due, held as written here",
                        same.len()
                    );
                    return Ok(HeldAsIs {
                        same,
                        current: HashMap::new(),
                    });
                }
            },
        };
        let (episodes, sources) = (episodes.to_vec(), sources.clone());
        Ok(tokio::task::spawn_blocking(move || {
            let ids: HashSet<&str> = episodes
                .iter()
                .map(|e| e.episode_id.as_str())
                .filter(|e| vis.acls.contains_key(*e))
                .collect();
            let mut newest = newest_rows(&stamp[1], &vis.committed, &ids);
            // An episode a write since the state added, not a version of a document: its newest row among what main
            // holds now, that write's included.
            if let Some((now, added)) = &added {
                let since: HashSet<&str> = episodes
                    .iter()
                    .filter(|e| e.document.is_none() && !vis.acls.contains_key(&e.episode_id))
                    .map(|e| e.episode_id.as_str())
                    .filter(|e| added.episodes.contains_key(*e))
                    .collect();
                if !since.is_empty() {
                    let committed = vis.committed.with(added.commits.iter().cloned());
                    newest.extend(newest_rows(&now[1], &committed, &since));
                }
            }
            let same: HashSet<String> = episodes
                .iter()
                .filter(|e| {
                    let Some(held) = newest.get(&e.episode_id).and_then(Option::as_ref) else {
                        return false;
                    };
                    if !any_time {
                        return *held == RowSays::of(e);
                    }
                    let newest_version = e.document.as_ref().is_none_or(|d| {
                        vis.documents
                            .versions
                            .get(d)
                            .and_then(|v| v.first())
                            .is_some_and(|(_, id)| *id == e.episode_id)
                    });
                    let same = newest_version && held.but_time() == RowSays::of(e).but_time();
                    if !same {
                        say_not_held(&ns, e, held, newest_version);
                    }
                    same
                })
                .map(|e| e.episode_id.clone())
                .collect();
            let mut current: HashMap<String, HashSet<String>> = HashMap::new();
            if !same.is_empty() && !sources.is_empty() {
                for b in stamp[1].iter() {
                    let text = |c: &str| crate::text(b, c).expect(c);
                    let (commit, id, source) =
                        (text("commit_id"), text("episode_id"), text("source"));
                    for i in 0..b.num_rows() {
                        if sources.contains(source.value(i))
                            && vis.committed.contains(commit.value(i))
                            && vis.acls.contains_key(id.value(i))
                        {
                            current
                                .entry(source.value(i).to_string())
                                .or_default()
                                .insert(id.value(i).to_string());
                        }
                    }
                }
            }
            HeldAsIs { same, current }
        })
        .await
        .map_err(crate::crash::stopped)?)
    }

    /// Commit whatever is queued, batch after batch, until the queue is empty.
    async fn lead_commits(&self) {
        // Listed while it leads, so a stall or a memory jump it causes names it ([`running`]).
        let running = running::running("group commit");
        // Heavy background work waits while it leads ([`priority::heavy_turn`]).
        let _committing = priority::Committing::begin();
        let mut guard = LeaderGuard {
            group: self.group.clone(),
            armed: true,
        };
        loop {
            let batch = {
                let mut g = self.group.lock().unwrap();
                if g.queue.is_empty() {
                    g.leading = false;
                    // Stopped, not failed: a newer leader may already own the queue.
                    guard.armed = false;
                    break;
                }
                std::mem::take(&mut g.queue)
            };
            // A bulk write whose caller went away while it waited (an ingest whose client disconnected) is dropped
            // before it starts, with what it holds: its sender heard nothing, so sends it again, and an episode's id is
            // its content's, so one that did land is held as sent and not written again. One under way lands.
            let (batch, gone): (Vec<_>, Vec<_>) = batch
                .into_iter()
                .partition(|p| !(p.leave_if_gone && p.done.is_closed()));
            if !gone.is_empty() {
                eprintln!(
                    "group commit: {} queued commits ({} episodes) dropped, their callers gone",
                    gone.len(),
                    gone.iter().map(|p| p.episodes.len()).sum::<usize>()
                );
            }
            drop(gone);
            // A commit whose store may no longer write (its server lost the writer lease while it waited
            // its turn) is refused now, not written.
            let (batch, refused): (Vec<_>, Vec<_>) = batch
                .into_iter()
                .partition(|p| p.fence.as_ref().is_none_or(|f| f()));
            for p in refused {
                let _ = p.done.send(Err(Fenced.to_string()));
            }
            if batch.is_empty() {
                continue;
            }
            // What is checked is checked against the ledger, which doesn't name a forget of its own batch: it goes with
            // the next one.
            let forgets: HashSet<String> = batch
                .iter()
                .filter(|p| p.check().is_none())
                .filter(|p| {
                    p.episodes
                        .iter()
                        .any(|e| e.acl.iter().any(|a| a == FORGOTTEN))
                })
                .map(|p| p.scope.namespace())
                .collect();
            let (batch, next): (Vec<_>, Vec<_>) = batch
                .into_iter()
                .partition(|p| p.check().is_none() || !forgets.contains(&p.scope.namespace()));
            self.group.lock().unwrap().queue.splice(0..0, next);
            // Its loads count as its callers' (a request's when any of them is one), and never wait out the pacing
            // or a pause meant for background loops: every commit queued meanwhile waits on this one.
            let caller = match batch.iter().any(|p| p.request) {
                true => "request",
                false => batch[0].caller,
            };
            let ids: Vec<String> = batch
                .iter()
                .map(|p| p.why.new_id(p.episodes.iter()))
                .collect();
            running.step(format!("group commit of {}", batch.len()));
            for p in &batch {
                crate::phases::mark_for(p.marks.as_ref(), "commit: its batch begun");
                stage_timing::WRITE_STAGE_SECONDS
                    .with_label_values(&["queued"])
                    .observe(p.queued_at.elapsed().as_secs_f64());
            }
            let waited = batch
                .iter()
                .map(|p| p.queued_at.elapsed())
                .max()
                .unwrap_or_default();
            let mut took = CommitTimes::default();
            let started = Instant::now();
            let result =
                crate::loads::committing(caller, self.commit_batch(&batch, &ids, &mut took))
                    .await
                    .map_err(|e| format!("{e:#}"));
            took.say(&batch, waited, started.elapsed(), result.is_ok());
            took.observe(result.is_ok());
            // An owner's refusal is one commit's, not its batch's: the others (another org's write, say) are
            // committed again one at a time, and only what the owner holds is refused. The same for a save to send
            // again. Each under a new id: the refused attempt's rows are in the tables under the old ones, which no
            // ledger row names. So one that may have landed is made again too, though alone in its batch: whatever
            // landed of it is read by no one.
            let mut ids = ids;
            // One whose source was deleted since it arrived is left out of the ledger, as is one a check or a forget
            // refused, a check couldn't be made of or whose episodes were changed since it read them, and the others
            // land.
            let hear = |id: &String, out: &HashMap<String, Out>| match out.get(id) {
                Some(Out::Taken) => Err(DeletedSince.to_string()),
                Some(Out::NotChecked) => Err(NotChecked.to_string()),
                Some(Out::Changed) => Err(ChangedSince.to_string()),
                Some(Out::Refused(why)) => Err(why.to_string()),
                None => Ok(()),
            };
            let first = ids.clone();
            let results: Vec<std::result::Result<(), String>> = match &result {
                Err(e)
                    if e.contains(retry::OUTCOME_UNKNOWN)
                        || batch.len() > 1
                            && (governance::OwnerApprovalRequired::is_message(e)
                                || retry::says_send_again(e).is_some()) =>
                {
                    let mut each = Vec::with_capacity(batch.len());
                    for (p, id) in batch.iter().zip(ids.iter_mut()) {
                        // Allowed in the memory that was deleted: only its sender can send it to the new one.
                        if made_again_since(&p.scope.namespace(), started) {
                            each.push(Err(retry::MADE_AGAIN.to_string()));
                            continue;
                        }
                        *id = p.why.new_id(p.episodes.iter());
                        each.push(
                            crate::loads::committing(
                                caller,
                                self.commit_batch(
                                    std::slice::from_ref(p),
                                    std::slice::from_ref(id),
                                    &mut CommitTimes::default(),
                                ),
                            )
                            .await
                            .map_err(|e| format!("{e:#}"))
                            .and_then(|out| hear(id, &out)),
                        );
                    }
                    each
                }
                Ok(out) => ids.iter().map(|id| hear(id, out)).collect(),
                Err(e) => vec![Err(e.clone()); batch.len()],
            };
            // A commit refused for its own content (it needs owner approval: extraction then holds it for the
            // owners), or because its source was deleted since it arrived, it couldn't be checked or what it changes was
            // changed first, isn't the store failing to commit: it isn't counted as a failure.
            let failed = results
                .iter()
                .filter(|r| {
                    r.as_ref().is_err_and(|e| {
                        !governance::OwnerApprovalRequired::is_message(e)
                            && *e != DeletedSince.to_string()
                            && !forgets::is_refusal(e)
                            && *e != NotChecked.to_string()
                            && *e != ChangedSince.to_string()
                    })
                })
                .count();
            if failed > 0 {
                crate::metrics::STORE_COMMIT_FAILURES.inc_by(failed as u64);
            }
            let mut refused: HashMap<String, Vec<_>> = HashMap::new();
            for (((mut p, id), result), first) in batch.into_iter().zip(ids).zip(results).zip(first)
            {
                // Refused for a forget: what it wrote goes before its caller hears, and holds no other commit up.
                if let Err(why) = &result
                    && forgets::is_refusal(why)
                {
                    let all = refused.entry(p.scope.namespace()).or_default();
                    all.push((p, why.clone(), [first, id]));
                    continue;
                }
                if let (Ok(()), Some(r)) = (&result, p.capped.take()) {
                    r.landed();
                }
                if result.is_ok()
                    && let Some(org) = p.scope.org_name()
                {
                    workspace::landed(org, p.episodes.iter().map(|e| e.source.as_str()));
                }
                if result.is_ok() && p.branch == MAIN {
                    stage_timing::landed(&p.scope.namespace());
                }
                // Given back before the caller hears, so its next write isn't counted against the cap twice
                // (once in the catalog, once still held).
                drop(p._workspace.take());
                p.under.clear();
                let _ = p.done.send(result.map(|_| id));
            }
            for (ns, refused) in refused {
                let store = self.clone();
                tokio::spawn(async move {
                    let commits: Vec<_> = refused
                        .iter()
                        .flat_map(|(p, _, ids)| ids.clone().map(|id| (id, p.episodes.clone())))
                        .collect();
                    let wrote = |t: &str| {
                        refused.iter().any(|(p, ..)| match t {
                            EPISODES => !p.episodes.is_empty(),
                            FACTS => !p.facts.is_empty(),
                            EXTRACTIONS => !p.extractions.is_empty(),
                            _ => !p.closures.is_empty(),
                        })
                    };
                    let mut tables = vec![EPISODES, FACTS, EXTRACTIONS, CLOSURES];
                    tables.retain(|t| wrote(t));
                    store.take_back_commits(&ns, &commits, &tables).await;
                    for (p, why, _) in refused {
                        let _ = p.done.send(Err(why));
                    }
                });
            }
        }
    }

    /// One batch of commits: rows grouped per scope into one append per table, then one ledger
    /// append whose rows are chained per (scope, branch). Returns the ids of those left out of it
    /// ([`Store::append_ledger_rows`]).
    async fn commit_batch(
        &self,
        batch: &[PendingCommit],
        ids: &[String],
        took: &mut CommitTimes,
    ) -> Result<HashMap<String, Out>> {
        let mut checks = Checks::default();
        for (p, id) in batch.iter().zip(ids) {
            if let Some(check) = p.check() {
                let ns = p.scope.namespace();
                let by = checks
                    .scopes
                    .entry(ns)
                    .or_insert_with(|| ScopeChecks::of(&p.scope));
                by.commits.push(CheckedCommit {
                    id,
                    episodes: &p.episodes,
                    check,
                    refused: HashSet::new(),
                    wrote: HashSet::new(),
                });
            }
        }
        let r = self.write_batch(batch, ids, took, &mut checks).await;
        // What was written of one that didn't land is known, for its bodies to go once it is refused. A failed append
        // may have landed: [`Store::drop_left_out`] asks the ledger.
        let mut left_out = self.left_out.lock().unwrap();
        let all = checks.scopes.iter();
        let all = all.flat_map(|(ns, s)| s.commits.iter().map(move |c| (ns, c)));
        for (ns, c) in all {
            let landed = r.as_ref().is_ok_and(|out| !out.contains_key(c.id));
            for e in &c.wrote {
                let of = (ns.clone(), e.clone());
                match landed {
                    // Its body is this commit's now.
                    true => {
                        left_out.remove(&of);
                    }
                    false => {
                        left_out.entry(of).or_default().insert(c.id.to_string());
                    }
                }
            }
        }
        r
    }

    /// [`Store::commit_batch`], its `checks` made ([`Check`]): of a scope's as its episodes' turn to be written comes,
    /// which its other rows and the other scopes' don't wait for, and again as the batch is listed.
    async fn write_batch(
        &self,
        batch: &[PendingCommit],
        ids: &[String],
        took: &mut CommitTimes,
        checks: &mut Checks<'_>,
    ) -> Result<HashMap<String, Out>> {
        type Rows<'a> = (
            Vec<(&'a str, &'a Episode)>,
            Vec<(&'a str, &'a Fact)>,
            Vec<(&'a str, &'a Extraction)>,
            Vec<(&'a str, &'a Closure)>,
        );
        let mut by_ns: BTreeMap<String, Rows> = BTreeMap::new();
        for (p, id) in batch.iter().zip(ids) {
            let e = by_ns.entry(p.scope.namespace()).or_default();
            e.0.extend(p.episodes.iter().map(|x| (id.as_str(), x)));
            e.1.extend(p.facts.iter().map(|x| (id.as_str(), x)));
            e.2.extend(p.extractions.iter().map(|x| (id.as_str(), x)));
            e.3.extend(p.closures.iter().map(|x| (id.as_str(), x)));
        }
        for (p, id) in batch.iter().zip(ids) {
            self.written_to(&p.scope.namespace(), &[id.as_str()])
                .await?;
        }
        // Each table's append, timed: the slowest of the scopes' for each table.
        let slowest = std::sync::Mutex::new([Duration::ZERO; 4]);
        let at = Instant::now();
        let mut out: HashMap<String, Out> = HashMap::new();
        let mut of: HashMap<String, &mut ScopeChecks> = checks
            .scopes
            .iter_mut()
            .map(|(ns, s)| (ns.clone(), s))
            .collect();
        // Read once for all of them, and only where one is to be checked.
        let ledger = tokio::sync::OnceCell::new();
        let refused = futures::future::try_join_all(by_ns.iter().map(|(ns, (eps, fs, xs, cs))| {
            let (slowest, ledger, mut mine) = (&slowest, &ledger, of.remove(ns));
            async move {
                let mut out = vec![];
                let episodes = async {
                    let Some(s) = mine.as_deref_mut() else {
                        return self.write_episodes(ns, eps).await;
                    };
                    let checked = async {
                        let snap = ledger.get_or_try_init(|| self.ledger_now()).await?;
                        let ledger = self.ledger_at(ns, &snap.rows).await;
                        self.check_scope(s, &ledger).await
                    };
                    match checked.await {
                        Ok(()) => out.extend(s.all_refused().map(|id| (id, Out::Taken))),
                        Err(e) => {
                            eprintln!(
                                "group commit: records of {ns} not checked, left for later: {e:#}"
                            );
                            out.extend(
                                s.commits
                                    .iter()
                                    .map(|c| (c.id.to_string(), Out::NotChecked)),
                            );
                        }
                    }
                    let left = |id: &str| out.iter().any(|(o, _)| o == id);
                    let eps: Vec<_> = eps
                        .iter()
                        .filter(|(id, e)| !left(id) && !s.refuses(id, &e.episode_id))
                        .copied()
                        .collect();
                    for c in &mut s.commits {
                        let its = eps.iter().filter(|(id, _)| *id == c.id);
                        c.wrote = its.map(|(_, e)| e.episode_id.clone()).collect();
                    }
                    self.write_episodes(ns, &eps).await
                };
                let write = async {
                    tokio::try_join!(
                        timed(slowest, 0, episodes),
                        timed(slowest, 1, self.write_facts(ns, fs)),
                        timed(slowest, 2, self.write_extractions(ns, xs)),
                        timed(slowest, 3, self.write_closure_rows(ns, cs))
                    )
                };
                self.with_texts(ns, eps, write).await?;
                Ok::<_, anyhow::Error>(out)
            }
        }))
        .await?;
        out.extend(refused.into_iter().flatten());
        took.appends = at.elapsed();
        took.tables = *slowest.lock().unwrap();
        for p in batch {
            crate::phases::mark_for(p.marks.as_ref(), "commit: rows appended");
        }
        let entries: Vec<(&str, String, &str, &str, &Scope)> = batch
            .iter()
            .zip(ids)
            .map(|(p, id)| {
                (
                    id.as_str(),
                    p.scope.namespace(),
                    p.branch.as_str(),
                    p.actor.as_str(),
                    &p.scope,
                )
            })
            .collect();
        let at = Instant::now();
        let arrived: Vec<Arrived> = batch
            .iter()
            .zip(ids)
            .filter(|(p, _)| p.check().is_none())
            .filter_map(|(p, id)| {
                let at = p.arrived.as_ref()?;
                Some((id.as_str(), p.scope.namespace(), &p.episodes[..], at))
            })
            .collect();
        let named: Vec<_> = batch.iter().map(|p| (p.began, p.names())).collect();
        let r = self
            .append_ledger_rows(&entries, &named, &arrived, checks, out)
            .await;
        WRITTEN_TO.lock().unwrap().retain(|c, _| !ids.contains(c));
        took.ledger = at.elapsed();
        r
    }

    /// Asks the [`Check`]s of `s`, a scope's, of its tables as they are now, for its `ledger`, read before this was
    /// called: a forget's or a delete's rows are written before its ledger row, so what is read here holds every one
    /// the ledger names. One that lands later moves the ledger.
    async fn check_scope(&self, s: &mut ScopeChecks<'_>, ledger: &Arc<Ledger>) -> Result<()> {
        let ns = s.scope.namespace();
        let (_, retractions) = tokio::try_join!(
            self.side_rows_now(&ns, EPISODES),
            self.side_rows_now(&ns, RETRACTIONS)
        )?;
        let vis = self.visibility(s.scope, MAIN).await?;
        anyhow::ensure!(
            vis.ledger_print.0 >= ledger.rows.len(),
            "the state read is older than the ledger"
        );
        for c in &mut s.commits {
            let of: HashSet<&str> = c.episodes.iter().map(|e| e.source.as_str()).collect();
            let deletes = last_deletes(&deletes_in(&retractions, |s| of.contains(s)), ledger);
            let refused = (c.check.0)(&vis, &deletes);
            c.refused.extend(refused);
        }
        s.checked_at = Some(ledger.fingerprint());
        Ok(())
    }

    /// Append several commits' ledger rows in one compare-and-set. Within the batch, each
    /// (scope, branch)'s rows form a chain: the first names the current heads, each next one
    /// the previous row. Of those that say when they `arrived`, one whose source was deleted since is left out: no
    /// ledger row names it, so no one reads its rows. So is one of `checks` where its [`Check`] refuses one more of its
    /// episodes on the ledger appended to, or can't be asked, and one that a forget since it began refuses, by what it
    /// holds of people (`named`, beside `entries`: [`forgets`]). Returns those, with the ones `out` already.
    async fn append_ledger_rows(
        &self,
        entries: &[(&str, String, &str, &str, &Scope)],
        named: &[(Option<i64>, forgets::Names<'_>)],
        arrived: &[Arrived<'_>],
        checks: &mut Checks<'_>,
        mut out: HashMap<String, Out>,
    ) -> Result<HashMap<String, Out>> {
        let started = Instant::now();
        let all = entries;
        // Per scope: its ledger when its deletes were last looked at below.
        let mut looked: HashMap<&str, [u8; 32]> = HashMap::new();
        // Where a slow append went ([`LedgerSteps`]), said once it lands or fails.
        let mut steps = LedgerSteps::default();
        // Per scope: its ledger as the last attempt read it ([`Ledger::fingerprint`]), when every owner check of its
        // commits passed there. The ledger table holds every scope's commits, so most lost compare-and-sets are
        // another scope's append: this scope's ledger is then the one checked, and with it everything the check
        // reads (the governance events, proposals and approvals are commits on it; every table row it weighs is a
        // commit's, and a commit's rows are written before its ledger row). The checks are not run again for it.
        // A scope whose ledger moved is checked again in full, as is every scope after the ledger was rewritten.
        let mut passed: HashMap<String, [u8; 32]> = HashMap::new();
        let oracle = governance::governance_oracle();
        for attempt in 0u32.. {
            steps.attempts = attempt + 1;
            let at = Instant::now();
            let snap = self.ledger_now().await?;
            steps.snapshot += at.elapsed();
            steps.read(&snap.rows);
            // Each scope's ledger as read now, before the batch's rows go on it: the one held for this read of the
            // table ([`Store::ledger_at`]), shared with its readers, copied only to add a row a later commit of the
            // batch in the same scope is checked against.
            let at = Instant::now();
            let mut ledgers: HashMap<&str, Arc<Ledger>> = HashMap::new();
            for (_, ns, _, _, _) in entries {
                if !ledgers.contains_key(ns.as_str()) {
                    ledgers.insert(ns.as_str(), self.ledger_at(ns, &snap.rows).await);
                }
            }
            steps.ledgers += at.elapsed();
            // A commit's rows are written before its ledger row, so those read now hold every delete and every episode
            // these ledgers name; one that lands after them moves the ledger, and this append is made again.
            let mut moved: Vec<&str> = arrived.iter().map(|a| a.1.as_str()).collect();
            moved.sort();
            moved.dedup();
            moved.retain(|ns| looked.get(ns) != Some(&ledgers[ns].fingerprint()));
            for ns in moved {
                let rows = self.side_rows_now(ns, RETRACTIONS).await?;
                let its = || arrived.iter().filter(|a| a.1 == ns);
                let of: HashSet<&str> = its()
                    .flat_map(|a| a.2.iter().map(|e| e.source.as_str()))
                    .collect();
                let last = last_deletes(&deletes_in(&rows, |s| of.contains(s)), &ledgers[ns]);
                for (id, _, episodes, at) in its() {
                    let taken =
                        |e: &Episode| at.before(&e.source, last.get(e.source.as_str()).copied());
                    if episodes.iter().any(taken) {
                        out.insert(id.to_string(), Out::Taken);
                    }
                }
                let main = ledgers[ns].main_visible();
                for (id, _, episodes, at) in its() {
                    let Since::Unchanged(read) = &at.0 else {
                        continue;
                    };
                    let mut since: HashSet<&str> = (main.iter().map(String::as_str))
                        .filter(|c| !read.committed.contains(*c))
                        .collect();
                    // Those before it in this batch, whose rows are written too.
                    let before = all.iter().take_while(|e| e.0 != *id);
                    since.extend(
                        before
                            .filter(|e| e.1 == ns && !out.contains_key(e.0))
                            .map(|e| e.0),
                    );
                    if since.is_empty() {
                        continue;
                    }
                    let written = self.side_rows_now(ns, EPISODES).await?;
                    if written_by(&written, &since, episodes) || taken_by(&rows, &since, episodes) {
                        out.insert(id.to_string(), Out::Changed);
                    }
                }
                looked.insert(ns, ledgers[ns].fingerprint());
            }
            let mut unread = false;
            for ((id, _, _, _, scope), (began, names)) in all.iter().zip(named) {
                let refused =
                    self.refused_for_forgotten(scope, &snap.rows, *began, *names, &mut unread);
                if let Some(why) = Box::pin(refused).await {
                    // Whatever else it was left out for: it is not to be sent again as it is.
                    out.insert(id.to_string(), Out::Refused(why));
                }
            }
            // What was checked on another ledger of its scope is checked again on this one, and appended to it alone:
            // the append fails where any commit has landed since it was read.
            let again: Vec<(&String, &mut ScopeChecks)> = checks
                .scopes
                .iter_mut()
                .filter(|(_, s)| s.commits.iter().any(|c| !out.contains_key(c.id)))
                .filter(|(ns, s)| s.checked_at != Some(ledgers[ns.as_str()].fingerprint()))
                .collect();
            if !again.is_empty() {
                let at = Instant::now();
                steps.checks += 1;
                let may = steps.checks <= CHECKS;
                let ledgers = &ledgers;
                let checked = futures::future::join_all(again.into_iter().map(async |(ns, s)| {
                    let had: Vec<usize> = s.commits.iter().map(|c| c.refused.len()).collect();
                    let checked = match may {
                        true => self.check_scope(s, &ledgers[ns.as_str()]).await,
                        false => Err(anyhow::anyhow!("its ledger moved each of {CHECKS} times")),
                    };
                    if let Err(e) = &checked {
                        eprintln!(
                            "group commit: records of {ns} not checked, left for later: {e:#}"
                        );
                    }
                    let now = s.commits.iter().zip(had);
                    now.filter_map(|(c, had)| match &checked {
                        Err(_) => Some((c.id.to_string(), Out::NotChecked)),
                        Ok(()) => (c.refused.len() > had).then(|| (c.id.to_string(), Out::Taken)),
                    })
                    .collect::<Vec<_>>()
                }));
                for (id, why) in checked.await.into_iter().flatten() {
                    out.entry(id).or_insert(why);
                }
                steps.checking += at.elapsed();
            }
            let kept: Vec<_> = all
                .iter()
                .filter(|e| !out.contains_key(e.0))
                .cloned()
                .collect();
            let entries = kept.as_slice();
            if entries.is_empty() {
                return Ok(out);
            }
            // Each scope this batch commits to main in, its ledger's fingerprint.
            let at = Instant::now();
            let mut prints: HashMap<&str, [u8; 32]> = HashMap::new();
            for (_, ns, branch, _, _) in entries {
                if *branch == MAIN && !prints.contains_key(ns.as_str()) {
                    prints.insert(ns.as_str(), ledgers[ns.as_str()].fingerprint());
                }
            }
            steps.prints += at.elapsed();
            // The scopes whose checks passed on their ledger as it still is. Under the governance oracle they are run
            // again all the same, and one refused where it was kept is said and fails the commit.
            let kept: HashSet<&str> = prints
                .iter()
                .filter(|(ns, p)| passed.get(**ns) == Some(*p))
                .map(|(ns, _)| *ns)
                .collect();
            if attempt > 0 {
                steps.kept += kept.len() as u32;
                steps.moved += prints
                    .keys()
                    .filter(|ns| passed.contains_key(**ns) && !kept.contains(**ns))
                    .count() as u32;
            }
            let skip: HashSet<&str> = match oracle {
                true => HashSet::new(),
                false => kept.clone(),
            };
            // One owner check per scope for all of the batch's commits to main: when none of them touches what an
            // owner holds (the usual case), that one check clears them all, not one check each inside this
            // compare-and-set. Otherwise each is checked on its own below, so only the commit an owner holds is
            // refused and an approved proposal still publishes.
            let mut cleared: HashSet<&str> = HashSet::new();
            let mut to_main: BTreeMap<&str, (&Scope, Vec<String>)> = BTreeMap::new();
            for (id, ns, branch, _, scope) in entries {
                if *branch == MAIN {
                    to_main
                        .entry(ns.as_str())
                        .or_insert_with(|| (scope, vec![]))
                        .1
                        .push(id.to_string());
                }
            }
            for (ns, (scope, ids)) in &to_main {
                if skip.contains(*ns) {
                    cleared.insert(ns);
                    continue;
                }
                if ids.len() < 2 {
                    continue;
                }
                let ledger = &ledgers[*ns];
                let at = Instant::now();
                let (untouched, timed) =
                    crate::phases::timed(Box::pin(self.publications_untouched(scope, ids, ledger)))
                        .await;
                steps.checked(ns, at.elapsed(), timed.marks);
                let untouched = untouched?;
                if untouched {
                    cleared.insert(ns);
                }
            }
            let mut chains: HashMap<(&str, &str), (String, i64)> = HashMap::new();
            let (mut ids, mut branches, mut actors, mut scopes, mut times, mut parents) =
                (vec![], vec![], vec![], vec![], vec![], vec![]);
            for (k, (id, ns, branch, actor, scope)) in entries.iter().enumerate() {
                let ledger = ledgers.get_mut(ns.as_str()).expect("read above");
                let at = Instant::now();
                let (ps, latest) = match chains.get(&(ns.as_str(), *branch)) {
                    Some((prev, t)) => (vec![prev.clone()], Some(*t)),
                    None => {
                        let heads = ledger.heads(branch);
                        let latest = heads
                            .iter()
                            // From the end, where a head is, as a rule.
                            .filter_map(|h| ledger.rows.iter().rev().find(|r| &r.commit_id == h))
                            .map(|r| r.recorded_at)
                            .max();
                        (heads, latest)
                    }
                };
                steps.heads += at.elapsed();
                let recorded = latest.map_or(self.now(), |t| self.now().max(t + 1));
                if *branch == MAIN && !cleared.contains(ns.as_str()) {
                    let at = Instant::now();
                    let (checked, timed) = crate::phases::timed(Box::pin(
                        self.authorize_publication(scope, id, &ps, ledger),
                    ))
                    .await;
                    steps.checked(ns, at.elapsed(), timed.marks);
                    if checked.is_err() {
                        steps.say(started.elapsed(), "refused");
                        if kept.contains(ns.as_str()) {
                            eprintln!(
                                "governance oracle: commit {id} in {ns} passed its owner check, was refused on the same \
                                 ledger after a lost compare-and-set"
                            );
                            anyhow::bail!(
                                "governance oracle: an owner check kept over a retry was refused when run again"
                            );
                        }
                    }
                    checked?;
                }
                if *branch == MAIN {
                    self.same_memory(ns, id)?;
                }
                // Later rows in this atomic batch are checked against its earlier rows too: on a copy of the scope's
                // ledger of its own, when a later one is in the same scope.
                if entries[k + 1..].iter().any(|e| e.1 == *ns) {
                    if Arc::get_mut(ledger).is_none() {
                        *ledger = Arc::new(Ledger::of(ledger.rows.clone()));
                    }
                    let ledger = Arc::get_mut(ledger).expect("its own copy");
                    ledger.graph.take();
                    ledger.base.get_mut().unwrap().take();
                    ledger.main.take();
                    ledger.print.take();
                    ledger.rows.push(LedgerRow {
                        commit_id: id.to_string(),
                        branch: branch.to_string(),
                        parents: ps.clone(),
                        recorded_at: recorded,
                    });
                }
                chains.insert((ns.as_str(), *branch), (id.to_string(), recorded));
                ids.push(id.to_string());
                branches.push(branch.to_string());
                actors.push(actor.to_string());
                scopes.push(ns.clone());
                times.push(Some(recorded));
                parents.push(ps.join(","));
            }
            let s = |v: Vec<String>| -> ArrayRef { Arc::new(StringArray::from(v)) };
            let columns = vec![
                ("commit_id", s(ids)),
                ("branch", s(branches)),
                ("actor", s(actors)),
                ("scope", s(scopes)),
                ("recorded_at", ts(times)),
                ("parents", s(parents)),
            ];
            // Every check run here passed (a refusal returned above): kept for the next attempt.
            let passed_now: HashMap<String, [u8; 32]> =
                prints.iter().map(|(ns, p)| (ns.to_string(), *p)).collect();
            let at = Instant::now();
            #[cfg(debug_assertions)]
            pause_here("pause_before_ledger").await?;
            let (appended, timed) = phases::timed(Box::pin(self.append_own(
                SYSTEM_NS,
                LEDGER,
                &snap.table,
                columns,
                OnConflict::Fail,
            )))
            .await;
            steps.appended(at.elapsed(), timed.marks);
            match appended {
                Ok(()) => {
                    note_ledger_wait(started);
                    steps.say(started.elapsed(), "landed");
                    return Ok(out);
                }
                // A lost race, or the ledger renamed aside by a rewrite under this commit. A rewrite may change
                // what a scope holds without a ledger row of its own: every check is run again after one.
                Err(e)
                    if attempt < 200 && {
                        let lost = is_commit_conflict(&e);
                        let aside = !lost && self.ledger_aside().await;
                        if !lost {
                            checks.scopes.values_mut().for_each(|s| s.checked_at = None);
                        }
                        passed = match lost {
                            true => passed_now,
                            false => HashMap::new(),
                        };
                        if !lost {
                            looked.clear();
                        }
                        lost || aside
                    } =>
                {
                    let ms = 5
                        + (uuid::Uuid::new_v4().as_u128() % 50) as u64
                            * (attempt.min(8) as u64 + 1);
                    steps.slept += Duration::from_millis(ms);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                Err(e) => {
                    steps.say(started.elapsed(), "failed");
                    return Err(e);
                }
            }
        }
        unreachable!()
    }

    /// A branch is a ledger row whose parents are main's heads; it sees main as of then.
    pub async fn create_branch(&self, scope: &Scope, branch: &str, actor: &str) -> Result<()> {
        // The engine's own: what extraction holds for owners is proposed by the engine, which reads none of it,
        // so no one else may make a branch it would take for its own.
        anyhow::ensure!(
            !branch.starts_with(governance::HELD_PREFIX),
            "branch names starting {:?} are AmpUp Memory's own",
            governance::HELD_PREFIX
        );
        self.make_branch(scope, branch, actor).await
    }

    /// [`Store::create_branch`] for any name, the engine's reserved ones included.
    pub(crate) async fn make_branch(&self, scope: &Scope, branch: &str, actor: &str) -> Result<()> {
        // '@' separates a branch from a snapshot in a pinned read ([`Store::pin_at`]).
        anyhow::ensure!(
            !branch.is_empty()
                && branch.len() <= 64
                && branch
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b)),
            "invalid branch name {branch:?}: use letters, digits, '-', '_', '.' and '/' (at most 64)"
        );
        let id = uuid::Uuid::new_v4().to_string();
        self.append_ledger(&id, scope, branch, actor, &|l: &Ledger| {
            anyhow::ensure!(
                branch != MAIN && l.base(branch).is_none(),
                "branch {branch:?} already exists in {}",
                scope.namespace()
            );
            Ok(l.heads(MAIN))
        })
        .await
    }

    /// Merge a branch into main: a three-way comparison per (entity, predicate) against the
    /// branch's base. If both sides changed the same key to different values the merge fails
    /// and lists the conflicts; nothing is resolved by last write. Returns the merge commit id.
    pub async fn merge(&self, scope: &Scope, branch: &str, actor: &str) -> Result<String> {
        self.merge_resolving(scope, branch, actor, &BTreeMap::new())
            .await
    }

    /// [`Store::merge`], with the side kept for each conflicting key (`<entity>.<predicate>`, as
    /// [`BranchDiff::conflicts`] names it): every conflict needs one, and nothing else may have one. The other
    /// side's facts for the key are closed as of the merge (they keep their rows: what was true until then),
    /// cited by a record of the decision (`merge:<branch>`, ids only) committed with the merge itself.
    pub async fn merge_resolving(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        keep: &BTreeMap<String, Side>,
    ) -> Result<String> {
        // The conflict check holds only for the heads it saw; if either side moves before the
        // merge commit lands, check again.
        for _ in 0..20 {
            match self.merge_once(scope, branch, actor, keep).await {
                Err(e) if e.is::<HeadsMoved>() => continue,
                r => return r,
            }
        }
        anyhow::bail!("merge of {branch:?} kept racing concurrent commits; giving up")
    }

    /// What main and `branch` each changed since the branch's base, and where they disagree: the keys
    /// (`<entity>.<predicate>`) both changed to different values. A merge is refused while any remain.
    pub async fn branch_diff(&self, scope: &Scope, branch: &str) -> Result<BranchDiff> {
        let d = self.since_base(scope, branch, false).await?;
        Ok(BranchDiff {
            main_changed: d.main_changes.len(),
            branch_changed: d.branch_changes.len(),
            branch_commits: d.branch_new.len(),
            conflicts: d.conflicts(),
        })
    }

    /// Each conflict of `branch` ([`Store::branch_diff`]) with the values main and the branch wrote for it since the
    /// base, as `who` reads them on each side: a value from a fact `who` may not read is left out and counted.
    pub async fn conflict_values(
        &self,
        scope: &Scope,
        branch: &str,
        who: &Principal,
    ) -> Result<Vec<ConflictValues>> {
        let d = self.since_base(scope, branch, false).await?;
        let conflicts = d.conflicts();
        if conflicts.is_empty() {
            return Ok(vec![]);
        }
        let ns = scope.namespace();
        let (main, theirs, facts) = tokio::try_join!(
            self.visibility(scope, MAIN),
            self.visibility(scope, branch),
            self.rows(&ns, FACTS)
        )?;
        let mut out: BTreeMap<String, ConflictValues> = conflicts
            .iter()
            .map(|k| {
                (
                    k.clone(),
                    ConflictValues {
                        key: k.clone(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let mut seen: HashSet<(bool, FactId)> = HashSet::new();
        for b in facts.rows.iter() {
            for (commit, f) in decode_facts(b, "source_episodes") {
                let key = format!("{}.{}", f.entity, f.predicate);
                let Some(c) = out.get_mut(&key) else { continue };
                if f.is_lens() {
                    continue;
                }
                for (on_main, since, vis) in
                    [(true, &d.main_new, &main), (false, &d.branch_new, &theirs)]
                {
                    if !since.contains(&commit) || !seen.insert((on_main, f.fact_id.clone())) {
                        continue;
                    }
                    let (values, hidden) = match on_main {
                        true => (&mut c.main, &mut c.main_hidden),
                        false => (&mut c.branch, &mut c.branch_hidden),
                    };
                    if vis.allows(&commit, &f, who, None) {
                        if !values.contains(&f.value) {
                            values.push(f.value.clone());
                        }
                    } else {
                        *hidden += 1;
                    }
                }
            }
        }
        Ok(out.into_values().collect())
    }

    /// The episodes `branch` committed that main doesn't have yet: its own, since its base or its last merge.
    pub async fn branch_episodes(&self, scope: &Scope, branch: &str) -> Result<HashSet<String>> {
        let d = self.since_base(scope, branch, false).await?;
        let ns = scope.namespace();
        let mut out = HashSet::new();
        for b in self.rows(&ns, EPISODES).await?.rows.iter() {
            let (commit, id) = (strings(b, "commit_id"), strings(b, "episode_id"));
            for i in 0..b.num_rows() {
                if d.branch_new.contains(&commit[i]) {
                    out.insert(id[i].clone());
                }
            }
        }
        Ok(out)
    }

    /// The commits main and `branch` each made since the branch's base, and the (entity, predicate) values each
    /// wrote in them. A merge reads both tables `fresh` (dropping their cached rows, shared by every reader);
    /// a look at the difference reads what is cached.
    async fn since_base(&self, scope: &Scope, branch: &str, fresh: bool) -> Result<SinceBase> {
        let ns = scope.namespace();
        if fresh {
            self.invalidate(SYSTEM_NS, LEDGER);
            self.invalidate(&ns, FACTS);
        }
        let (ledger, facts) =
            tokio::try_join!(self.rows(SYSTEM_NS, LEDGER), self.rows(&ns, FACTS))?;
        let ledger = self.ledger_at(&ns, &ledger.rows).await;
        let base = ledger
            .base(branch)
            .with_context(|| format!("no branch {branch:?} in {}", scope.namespace()))?;
        // What both sides already share: the branch's base, and whatever of the branch an earlier merge brought
        // into main. A merged branch has nothing left to merge; worked on again, only its new commits count.
        let (on_main, on_branch) = (
            ledger.reachable(&ledger.heads(MAIN)),
            ledger.reachable(&ledger.heads(branch)),
        );
        let mut base_set = ledger.reachable(&base);
        base_set.extend(on_main.intersection(&on_branch).cloned());
        let since = |b: &str| -> HashSet<String> {
            let all = if b == MAIN { &on_main } else { &on_branch };
            all.difference(&base_set).cloned().collect()
        };
        let (main_new, branch_new) = (since(MAIN), since(branch));
        let (mut main_changes, mut branch_changes) = (Changes::new(), Changes::new());
        for b in facts.rows.iter() {
            let (commit, ent, pred, val) = (
                strings(b, "commit_id"),
                strings(b, "entity"),
                strings(b, "predicate"),
                strings(b, "value"),
            );
            let tags = optional_strings(b, "tags");
            for i in 0..b.num_rows() {
                // A team lens's facts are written on main and read by the team alone: never a branch's conflict.
                if tags[i]
                    .as_deref()
                    .is_some_and(|t| split_list(t).iter().any(|t| is_lens_tag(t)))
                {
                    continue;
                }
                let key = (ent[i].clone(), pred[i].clone());
                if main_new.contains(&commit[i]) {
                    main_changes
                        .entry(key.clone())
                        .or_default()
                        .insert(val[i].clone());
                }
                if branch_new.contains(&commit[i]) {
                    branch_changes
                        .entry(key)
                        .or_default()
                        .insert(val[i].clone());
                }
            }
        }
        Ok(SinceBase {
            ledger,
            main_new,
            branch_new,
            main_changes,
            branch_changes,
        })
    }

    async fn merge_once(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        keep: &BTreeMap<String, Side>,
    ) -> Result<String> {
        let ns = scope.namespace();
        let d = self.since_base(scope, branch, true).await?;
        let conflicts = d.conflicts();
        if let Some(k) = keep.keys().find(|k| d.ambiguous().contains(*k)) {
            anyhow::bail!(
                "{k} names more than one (entity, predicate) changed since the branch was made: \
                 resolve it on the branch instead"
            );
        }
        // Each kept side by the exact (entity, predicate) in conflict it names.
        let resolve: HashMap<(String, String), Side> = d
            .conflict_pairs()
            .into_iter()
            .filter_map(|k| {
                let side = keep.get(&format!("{}.{}", k.0, k.1))?;
                Some((k, *side))
            })
            .collect();
        let (ledger, main_new, branch_new) = (d.ledger, d.main_new, d.branch_new);
        let open: Vec<&String> = conflicts
            .iter()
            .filter(|k| !keep.contains_key(*k))
            .collect();
        anyhow::ensure!(
            open.is_empty(),
            "merge of {branch:?} has {} conflict(s): {}",
            open.len(),
            open.iter()
                .map(|k| k.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        );
        if let Some(k) = keep.keys().find(|k| !conflicts.contains(k)) {
            anyhow::bail!("{k} is not a conflict of {branch:?}: nothing to resolve");
        }

        // A schema committed on the branch becomes main's by this merge, so it meets main's rules
        // here: never backwards, and a breaking change only with a higher version.
        self.invalidate(&ns, SCHEMAS);
        let schemas = self.side_rows(&ns, SCHEMAS).await?;
        let changed = |since: &HashSet<String>| {
            schemas
                .iter()
                .any(|b| strings(b, "commit_id").iter().any(|c| since.contains(c)))
        };
        if changed(&branch_new) {
            let (ours, theirs) =
                tokio::try_join!(self.schema(scope, MAIN), self.schema(scope, branch))?;
            anyhow::ensure!(
                !changed(&main_new) || ours == theirs,
                "merge of {branch:?}: main and the branch both changed the schema"
            );
            if let (Some(ours), Some(theirs)) = (ours, theirs) {
                let breaks = theirs.breaking_changes(&ours);
                anyhow::ensure!(
                    theirs.version >= ours.version
                        && (breaks.is_empty() || theirs.version > ours.version),
                    "merge of {branch:?} would change main's schema {} v{} to {} v{}{}; raise \
                     the branch schema's version",
                    ours.name,
                    ours.version,
                    theirs.name,
                    theirs.version,
                    if breaks.is_empty() {
                        String::new()
                    } else {
                        format!(", breaking: {}", breaks.join("; "))
                    }
                );
            }
        }

        let sorted = |mut v: Vec<String>| {
            v.sort();
            v
        };
        let (main_heads, branch_heads) = (sorted(ledger.heads(MAIN)), sorted(ledger.heads(branch)));
        let id = uuid::Uuid::new_v4().to_string();
        if !keep.is_empty() {
            self.write_resolutions(scope, branch, actor, &id, &resolve, &main_new, &branch_new)
                .await?;
        }
        self.append_ledger(&id, scope, MAIN, actor, &|l: &Ledger| {
            if sorted(l.heads(MAIN)) != main_heads || sorted(l.heads(branch)) != branch_heads {
                return Err(HeadsMoved.into());
            }
            Ok(main_heads.iter().chain(&branch_heads).cloned().collect())
        })
        .await?;
        Ok(id)
    }

    /// A merge's resolved conflicts, under its commit id `id` (visible once its ledger row lands): the closures of
    /// the losing side's facts for each key, as of now, and the record they cite. The record holds ids only and is
    /// readable by everyone who reads any of the closed facts' sources, so a closure reaches each of their readers.
    #[allow(clippy::too_many_arguments)]
    async fn write_resolutions(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        id: &str,
        keep: &HashMap<(String, String), Side>,
        main_new: &HashSet<String>,
        branch_new: &HashSet<String>,
    ) -> Result<()> {
        let ns = scope.namespace();
        let (main, theirs, facts) = tokio::try_join!(
            self.visibility(scope, MAIN),
            self.visibility(scope, branch),
            self.rows(&ns, FACTS)
        )?;
        let now = now_micros();
        let mut ends: BTreeMap<FactId, i64> = BTreeMap::new();
        let mut acl: BTreeSet<String> = BTreeSet::new();
        let mut decided: BTreeMap<String, (Side, Vec<FactId>)> = BTreeMap::new();
        for b in facts.rows.iter() {
            for (commit, f) in decode_facts(b, "source_episodes") {
                let key = (f.entity.to_string(), f.predicate.to_string());
                let Some(side) = keep.get(&key) else { continue };
                // A merge never closes a team lens's fact ([`Store::check_closures`] refuses it).
                if f.is_lens() {
                    continue;
                }
                // The side not kept loses its writes since the base.
                let lost = match side {
                    Side::Main => branch_new.contains(&commit),
                    Side::Branch => main_new.contains(&commit),
                };
                if !lost || ends.contains_key(&f.fact_id) {
                    continue;
                }
                for e in f.source_episodes.iter() {
                    for v in [&main, &theirs] {
                        acl.extend(v.acls.get(e.as_str()).into_iter().flatten().cloned());
                    }
                }
                ends.insert(f.fact_id.clone(), now.max(f.valid_from + 1));
                decided
                    .entry(format!("{}.{}", key.0, key.1))
                    .or_insert((*side, vec![]))
                    .1
                    .push(f.fact_id);
            }
        }
        if ends.is_empty() {
            return Ok(());
        }
        acl.retain(|a| a != FORGOTTEN);
        anyhow::ensure!(
            !acl.is_empty(),
            "the facts this merge would close have no sources anyone reads"
        );
        let body = serde_json::json!({
            "merged": branch,
            "by": actor,
            "kept": decided.values().map(|(s, ids)| serde_json::json!({"side": s.name(), "closed": ids}))
                .collect::<Vec<_>>(),
        });
        let acl: Vec<&str> = acl.iter().map(String::as_str).collect();
        let mut record = Episode::sourced(
            &format!("{MERGE_SOURCE}{branch}"),
            body.to_string().as_bytes(),
            &acl,
        )
        .without_text_index();
        record.occurred_at = now;
        let row = [(id, &record)];
        self.with_texts(&ns, &row, self.write_episodes(&ns, &row))
            .await?;
        let rows: Vec<Closure> = ends
            .iter()
            .map(|(f, t)| Closure {
                fact_id: f.clone(),
                valid_to: *t,
                episode_id: record.episode_id.clone(),
            })
            .collect();
        let rows: Vec<(&str, &Closure)> = rows.iter().map(|c| (id, c)).collect();
        self.write_closure_rows(&ns, &rows).await
    }

    /// Step 1 of a commit: bodies, then rows tagged with a pending commit id.
    /// Nothing here is visible until step 2 lands.
    pub async fn write_pending(
        &self,
        scope: &Scope,
        episodes: &[Episode],
        facts: &[Fact],
    ) -> Result<String> {
        validate_write(episodes, facts)?;
        lens_writer(facts)?;
        episode_types::check_stored(episodes)?;
        let facts = &self.typed(scope, MAIN, facts, None).await?;
        self.check_about(scope, MAIN, episodes).await?;
        let commit_id = Why::Unsaid.new_id(episodes);
        let ns = scope.namespace();
        let eps: Vec<(&str, &Episode)> = episodes.iter().map(|e| (commit_id.as_str(), e)).collect();
        let fs: Vec<(&str, &Fact)> = facts.iter().map(|f| (commit_id.as_str(), f)).collect();
        // Episodes and facts are independent until the ledger row, so write them concurrently.
        let write =
            async { tokio::try_join!(self.write_episodes(&ns, &eps), self.write_facts(&ns, &fs)) };
        self.with_texts(&ns, &eps, write).await?;
        Ok(commit_id)
    }

    /// Before the rows of `commits` are written: which memory of the name `ns` they go to ([`WRITTEN_TO`]), as this
    /// server holds it.
    async fn written_to(&self, ns: &str, commits: &[&str]) -> Result<()> {
        let known = |c: &&str| WRITTEN_TO.lock().unwrap().contains_key(*c);
        if commits.iter().all(known) {
            return Ok(());
        }
        self.side_rows(ns, governance::TABLE).await?;
        let Some(memory) = self.memory_of(ns) else {
            return Ok(());
        };
        let mut to = WRITTEN_TO.lock().unwrap();
        if to.len() >= WRITTEN_TO_MAX {
            to.clear();
        }
        for c in commits {
            to.entry(c.to_string()).or_insert(memory);
        }
        Ok(())
    }

    /// The memory `ns` names, by its governance table as last read here.
    fn memory_of(&self, ns: &str) -> Option<uuid::Uuid> {
        let entries = self.cache.entries.lock().unwrap();
        let e = entries.get(&format!("{ns}.{}", governance::TABLE))?;
        Some(e.snap.table.metadata().uuid())
    }

    /// An error if the memory the rows of `commit` were written to is another now, deleted and made again under its
    /// name: its rows went with it, and nothing of it is the new one's. Asked once the commit's owner check has read the
    /// governance table as it is now, on the ledger the commit is appended to: a delete takes the org's rows out of the
    /// ledger, so one that comes later is a lost compare-and-set, and this is asked again. It can't tell for the first
    /// commit an org ever makes, which has no row there yet.
    fn same_memory(&self, ns: &str, commit: &str) -> Result<()> {
        let to = WRITTEN_TO.lock().unwrap().get(commit).copied();
        if let (Some(to), Some(now)) = (to, self.memory_of(ns))
            && to != now
        {
            MADE_AGAIN.lock().unwrap().insert(ns.into(), Instant::now());
            anyhow::bail!(retry::MADE_AGAIN);
        }
        Ok(())
    }

    /// `write`, which puts the texts of `rows` in the episodes of `ns`. Failed, and the namespace gone from the catalog
    /// by then (a delete of the org or the team took it), those texts go too: no table names them. After any other
    /// failure they stay, with only the table missing too: it may be renamed aside, and its records with it. They stay as
    /// well where the memory was made again meanwhile: its own records may share them, and they go with its folder.
    async fn with_texts<T>(
        &self,
        ns: &str,
        rows: &[(&str, &Episode)],
        write: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        if rows.is_empty() {
            return write.await;
        }
        let table = self.write_target(ns, EPISODES).await?;
        let wrote = write.await;
        if wrote.is_err()
            && let Err(e) = self.texts_of_a_gone_memory(ns, &table, rows).await
        {
            eprintln!("the texts of a commit to {ns} that failed may stay in storage: {e:#}");
        }
        wrote
    }

    async fn texts_of_a_gone_memory(
        &self,
        ns: &str,
        table: &Table,
        rows: &[(&str, &Episode)],
    ) -> Result<()> {
        let catalog = self.catalog();
        if !is_gone(&*catalog, table).await? {
            if let Ok(now) = catalog.load_table(table.identifier()).await
                && now.metadata().uuid() != table.metadata().uuid()
            {
                eprintln!(
                    "{} texts of a commit to {ns}, made again meanwhile, stay in its folder until it is deleted",
                    rows.len()
                );
            }
            return Ok(());
        }
        let mut texts = vec![];
        for (_, e) in rows {
            let path = body_path(table, &e.episode_id);
            // One stored before this commit comes without its text.
            let text = match e.body.is_empty() && table.file_io().exists(&path).await? {
                true => table.file_io().new_input(&path)?.read().await?,
                false => Bytes::from(e.body.clone()),
            };
            bodies::forget(&path);
            with_retries(|| async { Ok(table.file_io().delete(&path).await?) }).await?;
            texts.push((path, text));
        }
        // Made again between the two, with the same record in it: its text is put back.
        if !is_gone(&*catalog, table).await? {
            for (path, text) in texts.into_iter().filter(|(_, t)| !t.is_empty()) {
                with_retries(|| async {
                    Ok(table
                        .file_io()
                        .new_output(&path)?
                        .write(text.clone())
                        .await?)
                })
                .await?;
            }
        }
        Ok(())
    }

    async fn write_episodes(&self, ns: &str, rows: &[(&str, &Episode)]) -> Result<()> {
        self.write_episodes_but(ns, rows, 0).await
    }

    /// [`Store::write_episodes`], the last `stored` of `rows` being episodes the table holds already, written again
    /// under another ACL, whose bodies [`Store::put_again`] has put.
    async fn write_episodes_but(
        &self,
        ns: &str,
        rows: &[(&str, &Episode)],
        stored: usize,
    ) -> Result<()> {
        let episodes: Vec<&Episode> = rows.iter().map(|(_, e)| *e).collect();
        if !episodes.is_empty() {
            let ids: Vec<&str> = rows.iter().map(|(c, _)| *c).collect();
            self.written_to(ns, &ids).await?;
            let table = self.write_target(ns, EPISODES).await?;
            let own = episodes.len() - stored;
            let put = std::time::SystemTime::now();
            #[cfg(debug_assertions)]
            pause_here("pause_before_bodies").await?;
            write_bodies(&table, &episodes[..own]).await?;
            let col = |f: fn(&Episode) -> String| -> ArrayRef {
                Arc::new(StringArray::from_iter_values(episodes.iter().map(|e| f(e))))
            };
            let columns: Vec<(&str, ArrayRef)> = vec![
                (
                    "commit_id",
                    Arc::new(StringArray::from_iter_values(rows.iter().map(|(c, _)| *c))),
                ),
                ("episode_id", col(|e| e.episode_id.clone())),
                ("source", col(|e| e.source.clone())),
                (
                    "occurred_at",
                    ts(episodes.iter().map(|e| Some(e.occurred_at))),
                ),
                (
                    "recorded_at",
                    ts(episodes
                        .iter()
                        .map(|e| Some(e.recorded_at.unwrap_or_else(now_micros)))),
                ),
                ("acl", col(|e| e.acl.join(","))),
                ("about", col(|e| e.about.join(","))),
                (
                    "index_text",
                    Arc::new(arrow_array::BooleanArray::from(
                        episodes.iter().map(|e| e.index_text).collect::<Vec<_>>(),
                    )),
                ),
                (
                    "document",
                    Arc::new(StringArray::from(
                        episodes
                            .iter()
                            .map(|e| e.document.as_deref())
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    "conversation",
                    Arc::new(StringArray::from_iter(
                        episodes.iter().map(|e| e.conversation.as_deref()),
                    )),
                ),
            ];
            self.append_own(ns, EPISODES, &table, columns, OnConflict::Recommit)
                .await?;
            #[cfg(debug_assertions)]
            pause_here("pause_after_rows").await?;
            self.check_bodies(ns, &table, &rows[..own], put).await?;
        }
        Ok(())
    }

    /// Put the bodies of `episodes`, which the table holds, once more, as every write of a row puts its body: a few at a
    /// time, read and put as they are. Answers those there was a body of: one without (an erasure's) has none to put.
    async fn put_again(&self, table: &Table, episodes: &[Episode]) -> Result<Vec<String>> {
        let puts: Vec<_> = episodes
            .iter()
            .map(|e| {
                let (io, path) = (table.file_io().clone(), body_path(table, &e.episode_id));
                let id = e.episode_id.clone();
                async move {
                    with_retries(|| async {
                        if !io.exists(&path).await? {
                            return Ok(None);
                        }
                        let body = io.new_input(path.clone())?.read().await?;
                        io.new_output(path.clone())?.write(body).await?;
                        Ok(Some(id.clone()))
                    })
                    .await
                }
            })
            .collect();
        futures::stream::iter(puts)
            .buffer_unordered(16)
            .try_filter_map(|id| std::future::ready(Ok(id)))
            .try_collect()
            .await
    }

    /// Deletes the texts `commit` put of `episodes`, once it is sure to land nowhere: its rows are read by no one, nor
    /// would a forget find their texts. Best effort: a failure is said.
    async fn take_back_texts(&self, ns: &str, commit: &str, episodes: &[Episode]) {
        LANDED_NOWHERE.lock().unwrap().insert(commit.to_string());
        let texts: Vec<&Episode> = episodes.iter().collect();
        if let Err(e) = self.take_back_unnamed(ns, commit, &texts).await {
            eprintln!("a text of {ns} no commit has stays in storage: {e:#}");
        }
    }

    /// Deletes the texts of `episodes` that no commit but `commit` has a row of ([`Store::take_back`]).
    async fn take_back_unnamed(&self, ns: &str, commit: &str, episodes: &[&Episode]) -> Result<()> {
        let table = self.write_target(ns, EPISODES).await?;
        let own: Vec<String> = episodes.iter().map(|e| e.episode_id.clone()).collect();
        if self.take_back(ns, commit, &table, &own).await? == 0 {
            return Ok(());
        }
        // Another server's commit of the same record may have looked for the text between the two: put back for it.
        // One whose row isn't there yet looks after it is, and puts the text again itself.
        let others = self.rows_of_others(ns, commit).await?;
        let others = |e: &&Episode| others.contains(&e.episode_id);
        let back: Vec<&Episode> = episodes.iter().copied().filter(others).collect();
        write_bodies(&table, &back).await
    }

    /// Delete the bodies `commit` put of the episodes `ids` no other commit has a row of; one that has shares it. Answers
    /// how many.
    async fn take_back(
        &self,
        ns: &str,
        commit: &str,
        table: &Table,
        ids: &[String],
    ) -> Result<usize> {
        let stored = self.rows_of_others(ns, commit).await?;
        let mut n = 0;
        for id in ids.iter().filter(|id| !stored.contains(*id)) {
            let path = body_path(table, id);
            bodies::forget(&path);
            with_retries(|| async { Ok(table.file_io().delete(&path).await?) }).await?;
            n += 1;
        }
        Ok(n)
    }

    /// The ids of the episodes of `ns` with a row of another commit than `commit`, as the table is now, but one this
    /// process knows landed nowhere.
    async fn rows_of_others(&self, ns: &str, commit: &str) -> Result<HashSet<String>> {
        let rows = self.rows_now(ns, EPISODES, Some(&["commit_id", "episode_id"]));
        let mut out = HashSet::new();
        for b in rows.await? {
            let ids = strings(&b, "episode_id");
            let by = strings(&b, "commit_id").into_iter().zip(ids);
            let nowhere = LANDED_NOWHERE.lock().unwrap();
            let theirs = by.filter(|(c, _)| c != commit && !nowhere.contains(c));
            out.extend(theirs.map(|(_, id)| id));
        }
        Ok(out)
    }

    /// The bodies of `rows`, just appended to the episodes of `ns`, are there before their commit is: an erasure of a
    /// record deletes the body, which the same record written again shares. One that isn't is written again, if its row
    /// is still there, and so is every body when they were `put` longer than [`BODIES_FRESH`] ago: whoever judges a
    /// body by its age finds one a commit counts on fresh. Fails, so nothing is answered as saved without its body,
    /// when a row was erased meanwhile or a body can't be kept.
    ///
    /// One of a pair with the look an erasure takes at the rows after its last delete ([`Store::erase_in`]): this asks the
    /// store itself, and only once the rows are written.
    async fn check_bodies(
        &self,
        ns: &str,
        table: &Table,
        rows: &[(&str, &Episode)],
        put: std::time::SystemTime,
    ) -> Result<()> {
        let missing = async |of: &[(&str, &Episode)]| -> Result<Vec<usize>> {
            let looks: Vec<_> = of
                .iter()
                .enumerate()
                .map(|(i, (_, e))| {
                    let (io, path) = (table.file_io().clone(), body_path(table, &e.episode_id));
                    async move {
                        let there = with_retries(|| async { Ok(io.exists(&path).await?) }).await?;
                        anyhow::Ok((!there).then_some(i))
                    }
                })
                .collect();
            let looked: Vec<Option<usize>> = futures::stream::iter(looks)
                .buffer_unordered(64)
                .try_collect()
                .await?;
            Ok(looked.into_iter().flatten().collect())
        };
        let again: Vec<(&str, &Episode)> = match bodies_old(put) {
            true => rows.to_vec(),
            false => missing(rows).await?.into_iter().map(|i| rows[i]).collect(),
        };
        if again.is_empty() {
            return Ok(());
        }
        const ERASED: &str =
            "a record was erased while it was written: nothing was saved, send it again";
        let (_, erased) = self.rows_gone(ns, &again).await?;
        anyhow::ensure!(erased.is_empty(), ERASED);
        let episodes: Vec<&Episode> = again.iter().map(|(_, e)| *e).collect();
        write_bodies(table, &episodes).await?;
        #[cfg(debug_assertions)]
        pause_here("pause_after_bodies").await?;
        // Looked at again now that the bodies are back: an erasure that takes a row still there deletes its body after
        // it, and one that took a row since may have deleted its body before it was back.
        let (ids, erased) = self.rows_gone(ns, &again).await?;
        if !erased.is_empty() {
            // Of a record deleted for good, or written by someone their org removed, the body goes again. Any other may
            // be another write's by now, whose row isn't seen yet: it stays, and is counted.
            let mut deleted = self.deleted_for_good(ns).await?;
            let dir = self.directory_loaded_after(Some(Instant::now())).await?;
            if let Some(org) = cell::org_of_namespace(ns).and_then(|o| dir.dir.orgs.get(o)) {
                let removed = |source: &str| {
                    org.removed.iter().any(|user| {
                        remembered_by(source, user)
                            || source
                                == format!("{PERSONAL_ADVICE_SOURCE}{}", auth::acl::norm_id(user))
                    })
                };
                let theirs = again.iter().filter(|(_, e)| removed(&e.source));
                deleted.extend(theirs.map(|(_, e)| e.episode_id.clone()));
            }
            let mut kept = 0;
            for id in erased.iter().filter(|id| !ids.contains(**id)) {
                match deleted.contains(*id) {
                    true => {
                        let path = body_path(table, id);
                        with_retries(|| async { Ok(table.file_io().delete(&path).await?) }).await?;
                    }
                    false => kept += 1,
                }
            }
            eprintln!(
                "episodes of {ns}: {} records of a commit were erased as it was written, so it fails; {kept} bodies \
                 without a row stay",
                erased.len()
            );
            anyhow::bail!(ERASED);
        }
        eprintln!(
            "episodes of {ns}: {} bodies of a commit were gone or old before it landed and were written again",
            again.len()
        );
        let left = missing(&again).await?.len();
        anyhow::ensure!(
            left == 0,
            "{left} of the records' bodies could not be kept: nothing was saved, send them again"
        );
        Ok(())
    }

    /// Deletes the bodies this store stored of `episodes` in commits of theirs that didn't land ([`Check`]),
    /// once they are not to be committed again: their text is in no file then. The body of one that a row of any other
    /// commit names, listed or not, stays: the same record sent again shares it ([`Store::take_back_unnamed`]). One
    /// whose commit landed after all, its answer lost, stays too. Nothing is read where every commit of theirs landed.
    pub async fn drop_left_out(&self, scope: &Scope, episodes: &[&Episode]) -> Result<()> {
        let ns = scope.namespace();
        let of = |e: &Episode| (ns.clone(), e.episode_id.clone());
        let ours: Vec<(&Episode, HashSet<String>)> = {
            let left_out = self.left_out.lock().unwrap();
            let ours = |e: &&Episode| left_out.get(&of(e)).cloned();
            episodes
                .iter()
                .filter_map(|e| Some((*e, ours(e)?)))
                .collect()
        };
        if ours.is_empty() {
            return Ok(());
        }
        let snap = self.ledger_now().await?;
        let ledger = self.ledger_at(&ns, &snap.rows).await;
        let landed: HashSet<&str> = ledger.rows.iter().map(|r| r.commit_id.as_str()).collect();
        let nowhere = ours.iter().flat_map(|(_, of)| of);
        let nowhere = nowhere.filter(|c| !landed.contains(c.as_str())).cloned();
        LANDED_NOWHERE.lock().unwrap().extend(nowhere);
        let texts: Vec<&Episode> = ours.iter().map(|(e, _)| *e).collect();
        self.take_back_unnamed(&ns, "", &texts).await?;
        let mut left_out = self.left_out.lock().unwrap();
        for (e, _) in &ours {
            left_out.remove(&of(e));
        }
        Ok(())
    }

    /// Every episode id with a row in `ns` now, whatever commit wrote it, and those of `rows` whose own row isn't there.
    async fn rows_gone<'a>(
        &self,
        ns: &str,
        rows: &[(&str, &'a Episode)],
    ) -> Result<(HashSet<String>, Vec<&'a str>)> {
        let (mut ids, mut own) = (HashSet::new(), HashSet::new());
        for b in self
            .rows_now(ns, EPISODES, Some(&["commit_id", "episode_id"]))
            .await?
        {
            for (commit, id) in strings(&b, "commit_id")
                .into_iter()
                .zip(strings(&b, "episode_id"))
            {
                if rows.iter().any(|(c, _)| *c == commit) {
                    own.insert((commit, id.clone()));
                }
                ids.insert(id);
            }
        }
        let gone = rows
            .iter()
            .filter(|(c, e)| !own.contains(&(c.to_string(), e.episode_id.clone())))
            .map(|(_, e)| e.episode_id.as_str())
            .collect();
        Ok((ids, gone))
    }

    /// The episodes of `ns` a delete that holds for good names by id: neither retired by a newer version nor released.
    async fn deleted_for_good(&self, ns: &str) -> Result<HashSet<String>> {
        let ledger = self.ledger_now().await?;
        let ledger = self.ledger_at(ns, &ledger.rows).await;
        let main = ledger.visible(MAIN);
        let mut out = HashSet::new();
        for b in self.side_rows_now(ns, RETRACTIONS).await?.iter() {
            let (commit, id, superseded, released) = (
                strings(b, "commit_id"),
                optional_strings(b, "episode_id"),
                optional_bools(b, "superseded"),
                optional_bools(b, "released"),
            );
            for (i, id) in id.into_iter().enumerate() {
                if let Some(id) = id
                    && superseded[i] != Some(true)
                    && released[i] != Some(true)
                    && main.contains(&commit[i])
                {
                    out.insert(id);
                }
            }
        }
        Ok(out)
    }

    async fn write_extractions(&self, ns: &str, rows: &[(&str, &Extraction)]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let table = self.write_target(ns, EXTRACTIONS).await?;
        let s = |v: Vec<&str>| -> ArrayRef { Arc::new(StringArray::from(v)) };
        let columns: Vec<(&str, ArrayRef)> = vec![
            ("commit_id", s(rows.iter().map(|r| r.0).collect())),
            (
                "episode_id",
                s(rows.iter().map(|r| r.1.episode_id.as_str()).collect()),
            ),
            (
                "extractor",
                s(rows.iter().map(|r| r.1.extractor.as_str()).collect()),
            ),
            (
                "facts",
                Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.1.facts))),
            ),
            (
                "recorded_at",
                ts(std::iter::repeat_n(Some(now_micros()), rows.len())),
            ),
            (
                "input_tokens",
                Arc::new(Int64Array::from_iter(
                    rows.iter().map(|r| r.1.tokens.map(|t| t.0)),
                )),
            ),
            (
                "output_tokens",
                Arc::new(Int64Array::from_iter(
                    rows.iter().map(|r| r.1.tokens.map(|t| t.1)),
                )),
            ),
            (
                "cost_usd",
                Arc::new(arrow_array::Float64Array::from_iter(
                    rows.iter().map(|r| r.1.usd),
                )),
            ),
        ];
        self.append_own(ns, EXTRACTIONS, &table, columns, OnConflict::Recommit)
            .await?;
        Ok(())
    }

    async fn write_facts(&self, ns: &str, rows: &[(&str, &Fact)]) -> Result<()> {
        let facts: Vec<&Fact> = rows.iter().map(|(_, f)| *f).collect();
        if !facts.is_empty() {
            #[cfg(debug_assertions)]
            pause_here("pause_before_bodies").await?;
            let table = self.write_target(ns, FACTS).await?;
            let n = facts.len();
            let col = |g: fn(&Fact) -> String| -> ArrayRef {
                Arc::new(StringArray::from_iter_values(facts.iter().map(|f| g(f))))
            };
            let opt = |g: fn(&Fact) -> Option<String>| -> ArrayRef {
                Arc::new(StringArray::from(
                    facts.iter().map(|f| g(f)).collect::<Vec<_>>(),
                ))
            };
            let columns: Vec<(&str, ArrayRef)> = vec![
                (
                    "commit_id",
                    Arc::new(StringArray::from_iter_values(rows.iter().map(|(c, _)| *c))),
                ),
                ("fact_id", fact_id_array(facts.iter().map(|f| &f.fact_id))),
                ("entity", col(|f| f.entity.to_string())),
                ("predicate", col(|f| f.predicate.to_string())),
                ("value", col(|f| f.value.clone())),
                ("valid_from", ts(facts.iter().map(|f| Some(f.valid_from)))),
                ("valid_to", ts(facts.iter().map(|f| f.valid_to))),
                (
                    "recorded_at",
                    ts(std::iter::repeat_n(Some(now_micros()), n)),
                ),
                ("source_episodes", col(|f| f.source_episodes.join(","))),
                ("quote", opt(|f| f.quote.as_deref().map(String::from))),
                (
                    "entity_type",
                    opt(|f| f.entity_type.as_deref().map(String::from)),
                ),
                (
                    "value_type",
                    opt(|f| f.value_type.as_deref().map(String::from)),
                ),
                (
                    "value_num",
                    Arc::new(arrow_array::Float64Array::from(
                        facts.iter().map(|f| f.value_num()).collect::<Vec<_>>(),
                    )),
                ),
                ("value_ts", ts(facts.iter().map(|f| f.value_ts()))),
                (
                    "value_ref",
                    opt(|f| f.value_ref.as_deref().map(String::from)),
                ),
                ("unit", opt(|f| f.unit().map(String::from))),
                ("cite", opt(|f| f.cite.as_deref().map(String::from))),
                (
                    "time_basis",
                    opt(|f| f.time_basis.as_deref().map(String::from)),
                ),
                ("tags", opt(|f| tags_column(&f.tags))),
            ];
            self.append_own(ns, FACTS, &table, columns, OnConflict::Recommit)
                .await?;
        }
        Ok(())
    }

    /// Table metadata to append to: the cached copy when recent, else a fresh load. A stale
    /// base is fine, since the commit loads the table again; not one of a table made again since.
    pub async fn write_target(&self, ns: &str, name: &str) -> Result<Table> {
        self.check_fence()?;
        let cached = self
            .cache
            .entries
            .lock()
            .unwrap()
            .get(&format!("{ns}.{name}"))
            .cloned();
        match cached {
            Some(e) if e.snap_age() < self.hard_staleness && !made_again_since(ns, e.loaded) => {
                Ok(e.snap.table)
            }
            _ => self.table(ns, name).await,
        }
    }

    /// Step 2 of a commit: the atomic step that makes the commit visible (NFR-5). A compare-
    /// and-set on the ledger snapshot: parents are computed by `parents_of` from the ledger as
    /// of the snapshot being appended to, and a concurrent append makes this one fail and retry
    /// with fresh heads. So each branch's ledger stays linear under concurrent writers.
    /// `recorded_at` is the writer's clock, but never earlier than a parent's, so recorded
    /// times stay monotonic along the ledger even with skewed clocks.
    pub async fn append_ledger(
        &self,
        commit_id: &str,
        scope: &Scope,
        branch: &str,
        actor: &str,
        parents_of: &(dyn Fn(&Ledger) -> Result<Vec<String>> + Send + Sync),
    ) -> Result<()> {
        self.append_ledger_for(commit_id, scope, branch, actor, &[], &[], parents_of)
            .await
    }

    /// [`Store::append_ledger`] of a commit that holds something of `people`, and `episodes`. One a forget since it began
    /// refuses ([`forgets`]) takes its rows and texts back.
    #[allow(clippy::too_many_arguments)]
    pub async fn append_ledger_for(
        &self,
        commit_id: &str,
        scope: &Scope,
        branch: &str,
        actor: &str,
        people: &[String],
        episodes: &[Episode],
        parents_of: &(dyn Fn(&Ledger) -> Result<Vec<String>> + Send + Sync),
    ) -> Result<()> {
        let _writes = RequestWrites::to(scope);
        let began = self.place();
        let names = forgets::Names {
            actor,
            people,
            episodes,
            facts: &[],
        };
        let ns = scope.namespace();
        let started = Instant::now();
        for attempt in 0u32.. {
            let snap = self.ledger_now().await?;
            let mut unread = false;
            let refused = self.refused_for_forgotten(scope, &snap.rows, began, names, &mut unread);
            if let Some(why) = Box::pin(refused).await {
                let (store, commits) = (
                    self.clone(),
                    [(commit_id.to_string(), Arc::<[Episode]>::from(episodes))],
                );
                let taken = tokio::spawn(async move {
                    // Whatever is committed so writes rows in one of these.
                    let tables = [EPISODES, QA_LOG, FEEDBACK, QUOTES, RETRACTIONS];
                    let had = usize::from(commits[0].1.is_empty());
                    Box::pin(store.take_back_commits(&ns, &commits, &tables[had..])).await;
                });
                let _ = taken.await;
                return Err(retry::heard(anyhow::anyhow!(why)));
            }
            let ledger = self.ledger_at(&ns, &snap.rows).await;
            let parents = parents_of(&ledger)?;
            if branch == MAIN {
                self.authorize_publication(scope, commit_id, &parents, &ledger)
                    .await?;
                self.same_memory(&ns, commit_id)?;
            }
            let latest_parent = parents
                .iter()
                .filter_map(|p| ledger.rows.iter().find(|r| &r.commit_id == p))
                .map(|r| r.recorded_at)
                .max();
            let recorded = latest_parent.map_or(self.now(), |t| self.now().max(t + 1));
            let s = |v: &str| -> ArrayRef { Arc::new(StringArray::from(vec![v])) };
            let columns = vec![
                ("commit_id", s(commit_id)),
                ("branch", s(branch)),
                ("actor", s(actor)),
                ("scope", s(&ns)),
                ("recorded_at", ts([Some(recorded)])),
                ("parents", s(&parents.join(","))),
            ];
            #[cfg(debug_assertions)]
            pause_here("pause_before_ledger").await?;
            match self
                .append_own(SYSTEM_NS, LEDGER, &snap.table, columns, OnConflict::Fail)
                .await
            {
                Ok(()) => {
                    note_ledger_wait(started);
                    WRITTEN_TO.lock().unwrap().remove(commit_id);
                    return Ok(());
                }
                // A lost race, or the ledger renamed aside by a rewrite under this commit.
                Err(e)
                    if attempt < 200 && (is_commit_conflict(&e) || self.ledger_aside().await) =>
                {
                    // Jittered backoff so racing writers spread out.
                    let ms = 5
                        + (uuid::Uuid::new_v4().as_u128() % 50) as u64
                            * (attempt.min(8) as u64 + 1);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    /// The ledger as it is now, read from the catalog. While an org's rows are removed from it (an org
    /// delete rewrites it) the table is missing for a moment: wait for it rather than fail the commit.
    async fn ledger_now(&self) -> Result<Snapshot> {
        // After any load of the ledger under way (a reader's, or a refresh's): that one read the whole table
        // when cold, and this one then reads only what was appended since. A cold ledger takes minutes to read.
        // `refresh` waits out a rewrite of the ledger.
        let loading = self.cache.loading(&format!("{SYSTEM_NS}.{LEDGER}"));
        let _turn = loading.lock().await;
        refresh(&*self.catalog(), &self.cache, SYSTEM_NS, LEDGER).await
    }

    /// Whether the catalog has a ledger (a fresh one has none until its first scope), or one being rewritten.
    async fn has_ledger(&self) -> Result<bool> {
        let ident = TableIdent::new(NamespaceIdent::new(SYSTEM_NS.into()), LEDGER.into());
        Ok(self.has_table(&ident).await? || self.ledger_aside().await)
    }

    /// Whether the ledger is renamed aside right now: a rewrite ([`Store::rewrite_table`]) is under way.
    async fn ledger_aside(&self) -> bool {
        let ns = NamespaceIdent::new(SYSTEM_NS.into());
        let ident = TableIdent::new(ns.clone(), LEDGER.into());
        if self.has_table(&ident).await.unwrap_or(true) {
            return false;
        }
        is_aside(&*self.catalog(), &ns, LEDGER).await
    }

    /// Microseconds since the epoch, shifted by this store's test clock offset.
    fn now(&self) -> i64 {
        now_micros() + self.clock_offset_us
    }

    /// Where this store keeps its derived search/key indexes.
    pub fn index_base(&self) -> &str {
        &self.index_base
    }

    /// This store for background work that can wait: its [`Store::side_rows_shared`] reads of a table begin at least
    /// `apart` after one another, so they are bounded by time, not by how many ask.
    pub fn reads_apart(&self, apart: Duration) -> Self {
        Store {
            apart,
            ..self.clone()
        }
    }

    /// Keep this store's indexes somewhere else (a local path, `gs://…` or `s3://…`).
    pub fn with_index_base(mut self, base: impl Into<String>) -> Self {
        self.index_base = base.into();
        self
    }

    /// How this store chunks passages: (bytes, overlap).
    pub fn chunking(&self) -> (usize, usize) {
        self.chunking
    }

    /// Chunk passages differently: a passage index of its own, beside the one of any other chunking.
    pub fn with_chunking(mut self, bytes: usize, overlap: usize) -> Self {
        self.chunking = (bytes, overlap);
        self
    }

    /// Shift this store's clock (for clock-skew checks).
    pub fn with_clock_offset(mut self, offset: Duration, ahead: bool) -> Self {
        let us = offset.as_micros() as i64;
        self.clock_offset_us = if ahead { us } else { -us };
        self
    }

    /// Facts the principal may see in a scope, optionally as of a valid time.
    /// A fact is visible only if it cites at least one source episode and the principal can
    /// see every one of them (D-6); a fact citing an uncommitted episode is hidden (FR-23).
    pub async fn read(
        &self,
        scope: &Scope,
        who: &Principal,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        self.read_on(scope, MAIN, who, valid_at).await
    }

    /// Same as [`Store::read`], on a named branch.
    pub async fn read_on(
        &self,
        scope: &Scope,
        branch: &str,
        who: &Principal,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        self.pin(scope, branch)
            .await?
            .read(self, who, valid_at)
            .await
    }

    /// Fact-key lookup: the facts for one (entity, predicate) the principal may see, optionally
    /// as of a valid time. Served by the search index's scalar key index (plus the unindexed
    /// tail), so it never holds the scope's facts in memory.
    pub async fn lookup(
        &self,
        scope: &Scope,
        branch: &str,
        who: &Principal,
        entity: &str,
        predicate: &str,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        let session = self.pin(scope, branch).await?;
        session.lookup(self, who, entity, predicate, valid_at).await
    }

    /// Facts with a given (predicate, value) the principal may see: the reverse key, used for
    /// aggregation ("who is in team X") without a scan.
    pub async fn lookup_value(
        &self,
        scope: &Scope,
        branch: &str,
        who: &Principal,
        predicate: &str,
        value: &str,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        let session = self.pin(scope, branch).await?;
        session
            .lookup_value(self, who, predicate, value, valid_at)
            .await
    }

    /// Table maintenance: expire the Iceberg history of the system tables (the ledger, the directory and its
    /// snapshots, installations, key usage, the audit log) and the scope's tables past the newest `keep`
    /// snapshots and the grace of [`History`], and delete the manifest lists and metadata files only that history
    /// named. Every commit does this too once a table has `keep` snapshots to expire (`append`); this catches a
    /// table no one has written to since. Pinned sessions pin ledger commits, not Iceberg snapshots, so they are
    /// unaffected. Returns (table, snapshots before, after) per table that exists.
    pub async fn maintain(
        &self,
        scope: &Scope,
        keep: usize,
    ) -> Result<Vec<(String, usize, usize)>> {
        self.maintain_over(scope, keep, keep, true).await
    }

    /// [`Store::maintain`], touching only a table that holds more than `over` snapshots: `serve`'s timer
    /// waits for twice `keep`, so a quiet table isn't committed to on every round. The system tables only
    /// with `system`: they are the catalog's, not the scope's, so a round over many scopes does them once.
    pub async fn maintain_over(
        &self,
        scope: &Scope,
        keep: usize,
        over: usize,
        system: bool,
    ) -> Result<Vec<(String, usize, usize)>> {
        let ns = scope.namespace();
        let mut out = match system {
            true => self.maintain_system(keep, over).await?,
            false => vec![],
        };
        let tables = [
            EPISODES,
            FACTS,
            QUOTES,
            SCHEMAS,
            CLOSURES,
            EXTRACTIONS,
            RETRACTIONS,
            RETENTION,
            AGGREGATES,
            AGG_REQUESTS,
            QA_LOG,
            FEEDBACK,
            scripts::SCRIPTS,
            otel_calls::OTEL_CALLS,
            otel_spans::OTEL_SPANS,
            otel_feedback::OTEL_FEEDBACK,
            otel_lists::OTEL_LISTS,
            otel_scores::OTEL_SCORES,
            otel_scores::OTEL_MONITORS,
            governance::TABLE,
            usage_days::USAGE_DAYS,
        ]
        .map(|name| (ns.as_str(), name));
        out.extend(self.maintain_tables(&tables, keep, over).await?);
        Ok(out)
    }

    /// [`Store::maintain_over`] of the system tables alone (the ledger, the directory and its snapshots,
    /// installations, key usage, the audit log): they are the catalog's, not a scope's.
    pub async fn maintain_system(
        &self,
        keep: usize,
        over: usize,
    ) -> Result<Vec<(String, usize, usize)>> {
        let tables = [
            (SYSTEM_NS, LEDGER),
            (SYSTEM_NS, DIRECTORY),
            (SYSTEM_NS, DIRECTORY_SNAPSHOT),
            (SYSTEM_NS, INSTALLATIONS),
            (SYSTEM_NS, KEY_USAGE),
            (SYSTEM_NS, crate::audit::AUDIT),
        ];
        self.maintain_tables(&tables, keep, over).await
    }

    async fn maintain_tables(
        &self,
        tables: &[(&str, &str)],
        keep: usize,
        over: usize,
    ) -> Result<Vec<(String, usize, usize)>> {
        let mut out = vec![];
        for &(tns, name) in tables {
            // Within the loops' rate of catalog reads, as their table reads are (which take their own permits, so
            // none is held here).
            let _ = loads::turn().await;
            let ident = TableIdent::new(NamespaceIdent::new(tns.into()), name.into());
            if !self.has_table(&ident).await? {
                continue;
            }
            let table = self.table(tns, name).await?;
            let n = table.metadata().snapshots().count();
            let (before, after) = if n > over.max(keep) {
                let fresh = self.catalog().load_table(&ident).await?;
                trim_to(&*self.catalog(), &fresh, keep).await?
            } else {
                trim_to(&*self.catalog(), &table, n.max(keep)).await?
            };
            self.invalidate(tns, name);
            let after = after.metadata().snapshots().count();
            out.push((format!("{tns}.{name}"), before, after));
        }
        Ok(out)
    }

    /// [`Store::ledger_rows`] of the commits in `of`, from the ledger as this store holds it (refreshed behind the
    /// read, not read again first): for a page that shows when something last ran. Only those rows are copied out
    /// of the held ledger, not each of its rows for every ask.
    pub async fn ledger_rows_held(
        &self,
        scope: &Scope,
        of: &HashSet<&str>,
    ) -> Result<Vec<(String, String, Vec<String>, i64)>> {
        Ok(self
            .ledger_held(scope)
            .await?
            .rows
            .iter()
            .filter(|r| of.contains(r.commit_id.as_str()))
            .map(|r| {
                (
                    r.commit_id.clone(),
                    r.branch.clone(),
                    r.parents.clone(),
                    r.recorded_at,
                )
            })
            .collect())
    }

    /// The scope's ledger rows, read fresh: (commit id, branch, parents, recorded_at).
    pub async fn ledger_rows(
        &self,
        scope: &Scope,
    ) -> Result<Vec<(String, String, Vec<String>, i64)>> {
        let snap = self.ledger_now().await?;
        Ok(self
            .ledger_at(&scope.namespace(), &snap.rows)
            .await
            .rows
            .iter()
            .map(|r| {
                (
                    r.commit_id.clone(),
                    r.branch.clone(),
                    r.parents.clone(),
                    r.recorded_at,
                )
            })
            .collect())
    }

    /// [`Store::lagging_visibility`] for a read that asks whether a commit or an episode exists: what was recorded
    /// since the state was built comes with it ([`View`]), so it is found, and what was taken away never lags.
    pub async fn lagging_view(&self, scope: &Scope, branch: &str) -> Result<View> {
        let (vis, added) = self.view_of(scope, branch, None, true).await?;
        Ok(View { vis, added })
    }

    /// [`Store::visibility`] that may be the last state while the next is built ([`Store::pin_lagging`]), for a read
    /// that needn't hold what was just recorded and must never hold what was just taken away. Not for a check of
    /// what exists: an episode recorded since is unknown to it, and [`Vis::is_gone`] counts an unknown one gone
    /// ([`Store::lagging_view`] knows it).
    pub async fn lagging_visibility(&self, scope: &Scope, branch: &str) -> Result<Arc<Vis>> {
        self.visibility_of(scope, branch, None, true).await
    }

    /// [`Store::pin`] for a request's read: main's last visibility state may be served while the next is built in
    /// the background, when all written since only adds memory ([`vis_refresh_every`]): a read never waits for a
    /// build of what another conversation just wrote, and never sees memory a forget, delete or narrowed ACL took
    /// away. Everything else, a write's own checks included, pins with [`Store::pin`], which builds first.
    pub async fn pin_lagging(&self, scope: &Scope, branch: &str) -> Result<Session> {
        Ok(Session {
            scope: scope.clone(),
            branch: branch.to_string(),
            vis: self.lagging_visibility(scope, branch).await?,
            at: None,
            index: None,
        })
    }

    /// Main's last state built here, however far behind the tables it is, for a request that reads no memory: an
    /// MCP `initialize`, `ping` or `tools/list`, which says what is offered (tool names, the schema's predicates,
    /// whether any skill is compiled), never a fact's, an episode's or a document's words. It waits for no table load
    /// and no build. None before the first build here: such a request pins as any read does.
    pub fn last_built(&self, scope: &Scope) -> Option<Session> {
        let key = (scope.namespace(), MAIN.to_string());
        let (_, vis) = self.held_vis(&key)?;
        Some(Session {
            scope: scope.clone(),
            branch: MAIN.to_string(),
            vis,
            at: None,
            index: None,
        })
    }

    /// Whether this process holds a visibility state of `branch` of `scope`, however old: none before its first
    /// build here, or after the state was let go. That build counts a loss ([`losses`]).
    pub fn holds_visibility(&self, scope: &Scope, branch: &str) -> bool {
        self.vis
            .lock()
            .unwrap()
            .contains_key(&(scope.namespace(), branch.to_string()))
    }

    /// [`Store::pin`] when it would build nothing: the branch's state already built is served only where
    /// [`Store::pin`] would serve that same state (one built from the tables as they are now, or another branch's
    /// state that a build of them gives unchanged, [`Vis::branch_unchanged`]). `None` where it would build: nothing
    /// is built here, and nothing taken away since is ever counted.
    pub async fn pin_if_built(&self, scope: &Scope, branch: &str) -> Result<Option<Session>> {
        let ns = scope.namespace();
        let key = (ns.clone(), branch.to_string());
        let Some((built_from, last)) = self.held_vis(&key) else {
            return Ok(None);
        };
        if last.fresh_until.is_some_and(|t| now_micros() >= t) {
            return Ok(None);
        }
        let (_, tables, _) = self.vis_tables(&ns).await?;
        let (ledger, episodes, quotes, schemas, closures, retractions, retention, decisions) =
            tables;
        let stamp: VisStamp = [
            ledger.rows,
            episodes.rows,
            quotes.rows,
            schemas,
            closures,
            retractions,
            retention,
            decisions,
        ];
        let current = built_from
            .iter()
            .zip(&stamp)
            .all(|(a, b)| Arc::ptr_eq(a, b));
        let same = current
            || (branch != MAIN && {
                let (of, on, b) = (last.clone(), ns.clone(), branch.to_string());
                tokio::task::spawn_blocking(move || {
                    of.branch_unchanged(&on, &b, &built_from, &stamp).is_ok()
                })
                .await
                .map_err(crate::crash::stopped)?
            });
        Ok(same.then(|| Session {
            scope: scope.clone(),
            branch: branch.to_string(),
            vis: last,
            at: None,
            index: None,
        }))
    }

    /// What was added to `state` (held for `key`, built from `built_from`) by the tables `now`, as [`Vis::only_added`]
    /// finds it, or with `endings` [`Vis::only_added_past`]: the look the reads of the same tables and state share. On
    /// a task of its own, so a read that goes away (a client's timeout) doesn't throw it away for those waiting.
    /// Never one whose additions began to age out while it was made or waited for: it is made again, once. When the
    /// second aged out too (what was added ends faster than a look takes), it refuses, and the read builds.
    ///
    /// `built_from` isn't part of what a look is shared by. A state is held under newer tables without being built
    /// again only where none of its scope's own rows moved ([`Store::view_built`]), so a look from the older ones finds
    /// the same additions, or refuses (the ledger rewritten between them), and the read builds.
    async fn looked(
        &self,
        key: &(String, String),
        built_from: &VisStamp,
        state: &Arc<Vis>,
        now: &VisStamp,
        endings: bool,
    ) -> Result<std::result::Result<Arc<Added>, &'static str>> {
        for _ in 0..2 {
            let look = {
                let mut all = self.vis_refresh.lock().unwrap();
                let r = all.entry(key.clone()).or_default();
                r.look(now, state, endings)
            };
            let (of, on) = (state.clone(), key.0.clone());
            let (from, to) = (built_from.clone(), now.clone());
            let made = async move {
                let make = || async {
                    metrics::VIS_LOOKS.inc();
                    let look = move || of.only_added_past(&on, &from, &to, endings);
                    tokio::task::spawn_blocking(look)
                        .await
                        .map_err(crate::crash::stopped)
                        .map(|found| found.map(Arc::new))
                };
                look.get_or_try_init(make).await.cloned()
            };
            let found = tokio::spawn(made).await.map_err(crate::crash::stopped)??;
            if !matches!(&found, Ok(added) if added.aged()) {
                return Ok(found);
            }
        }
        Ok(Err("what was added aged out while it was looked at"))
    }

    /// Main's last built state, when the tables as this server reads them now show nothing taken from it since it
    /// was built: for checking an answer kept from that state ([`Vis::removals`]) without waiting for a build. Where
    /// only a build could tell (a removal may have come, something aged out, or none is built), why: nothing is built
    /// here. Read behind this server's own writes ([`behind_own_writes`]), as a kept answer's check reads: an own
    /// removal moves [`losses`] when it ends, which the caller compares too.
    ///
    /// As [`Vis::only_added`] decides, but a closure, a quote or a decision written or committed since doesn't count
    /// ([`ENDINGS`]): none takes away what a reader may read (a closure ends a fact's validity, a decision picks which
    /// approved value a read serves, a quote adds a source's words; a build after one finds no loss,
    /// [`Vis::lost_since`]), and on a busy memory one lands every minute or so, each costing a lagging read a build.
    /// A forget's quote does hide facts: a forget committed since counts. With the visibility oracle on
    /// (debug builds), a fresh build checks it took nothing away that the state holds.
    pub async fn main_lost_nothing(
        &self,
        scope: &Scope,
    ) -> Result<std::result::Result<Arc<Vis>, &'static str>> {
        let ns = scope.namespace();
        let key = (ns.clone(), MAIN.to_string());
        let Some((built_from, last)) = self.held_vis(&key) else {
            return Ok(Err("main's state not built"));
        };
        if last.fresh_until.is_some_and(|t| now_micros() >= t) {
            return Ok(Err("main's state aged out"));
        }
        let (_, tables, _) = BEHIND_OWN_WRITES.scope(true, self.vis_tables(&ns)).await?;
        let (ledger, episodes, quotes, schemas, closures, retractions, retention, decisions) =
            tables;
        let stamp: VisStamp = [
            ledger.rows,
            episodes.rows,
            quotes.rows,
            schemas,
            closures,
            retractions,
            retention,
            decisions,
        ];
        if built_from
            .iter()
            .zip(&stamp)
            .all(|(a, b)| Arc::ptr_eq(a, b))
        {
            return Ok(Ok(last));
        }
        // Quotes, closures and decisions written or committed since don't count; a forget does.
        let found = self.looked(&key, &built_from, &last, &stamp, true).await?;
        let added = match found {
            Ok(added) if added.fresh_until.is_none_or(|t| now_micros() < t) => added,
            Ok(_) => return Ok(Err("main's state aged out")),
            Err(why) => return Ok(Err(why)),
        };
        if vis_oracle() {
            self.lag_checked(scope, MAIN, &key, &stamp, &last, &added)
                .await?;
        }
        Ok(Ok(last))
    }

    /// Build `branches`' states of `scope` in the background, one after another, each once however many ask: what
    /// a listing that waits for no build ([`Store::pin_if_built`]) found unbuilt is there for the next one. At most
    /// as many as the server keeps ([`MAX_SIDE_STATES`]): each is a build of the whole memory, and one more would
    /// let go of one just built.
    pub fn build_later(&self, scope: &Scope, branches: Vec<String>) {
        let ns = scope.namespace();
        let todo: Vec<String> = {
            let mut all = self.vis_refresh.lock().unwrap();
            branches
                .into_iter()
                .take(MAX_SIDE_STATES)
                .filter(|b| {
                    let r = all.entry((ns.clone(), b.clone())).or_default();
                    !std::mem::replace(&mut r.scheduled, true)
                })
                .collect()
        };
        if todo.is_empty() {
            return;
        }
        let (store, scope) = (self.clone(), scope.clone());
        tokio::spawn(loads::later(async move {
            for b in todo {
                let started = Instant::now();
                let built = VIS_BACKGROUND
                    .scope((), store.visibility_of(&scope, &b, None, false))
                    .await;
                if let Some(r) = store
                    .vis_refresh
                    .lock()
                    .unwrap()
                    .get_mut(&(ns.clone(), b.clone()))
                {
                    r.scheduled = false;
                }
                match built {
                    Ok(_) => eprintln!(
                        "visibility of {ns} on {b} built in the background in {} ms",
                        started.elapsed().as_millis()
                    ),
                    Err(e) => {
                        eprintln!("visibility of {ns} on {b} not built in the background: {e:#}")
                    }
                }
            }
        }));
    }

    /// Pin a read session to the branch's current ledger state (D-9).
    pub async fn pin(&self, scope: &Scope, branch: &str) -> Result<Session> {
        Ok(Session {
            scope: scope.clone(),
            branch: branch.to_string(),
            vis: self.visibility(scope, branch).await?,
            at: None,
            index: None,
        })
    }

    /// Pin a read session to `heads`, the ledger heads a snapshot (`pin`, taken at `taken_at`) recorded for
    /// the scope's `branch`: it sees exactly the commits reachable from them, whatever is committed later,
    /// and reads as of `taken_at`.
    /// `index` is the index versions it searches with (none: the current indexes).
    #[allow(clippy::too_many_arguments)]
    pub async fn pin_at(
        &self,
        scope: &Scope,
        branch: &str,
        pin: &str,
        heads: &[String],
        taken_at: i64,
        index: Option<search::IndexPin>,
    ) -> Result<Session> {
        Ok(Session {
            scope: scope.clone(),
            branch: branch.to_string(),
            vis: self
                .visibility_at(scope, branch, Some((pin, heads)))
                .await?,
            at: Some(taken_at),
            index: index.map(Arc::new),
        })
    }

    /// What `branch` of `scope` already holds, for a load to skip: each committed episode's ACL, and the
    /// committed facts and closures.
    pub async fn committed_rows(&self, scope: &Scope, branch: &str) -> Result<Committed> {
        let ns = scope.namespace();
        let (vis, facts, closures) = tokio::try_join!(
            self.visibility(scope, branch),
            self.rows(&ns, FACTS),
            self.side_rows(&ns, CLOSURES)
        )?;
        let mut out = Committed {
            episodes: vis
                .acls
                .iter()
                .map(|(id, acl)| {
                    let mut acl = acl.clone();
                    acl.sort();
                    (id.clone(), acl)
                })
                .collect(),
            ..Default::default()
        };
        for b in facts.rows.iter() {
            for (commit, f) in decode_facts(b, "source_episodes") {
                if vis.committed.contains(&commit) {
                    out.fact_ids.insert(f.fact_id.clone());
                    out.fact_keys.insert(Committed::fact_key(&f));
                }
            }
        }
        for b in closures.iter() {
            let (commit, fid, ep) = (
                strings(b, "commit_id"),
                fact_ids(b, "fact_id"),
                strings(b, "episode_id"),
            );
            let end = timestamps(b, "valid_to");
            for i in 0..b.num_rows() {
                if vis.committed.contains(&commit[i])
                    && let Some(t) = end[i]
                {
                    out.closures.insert((fid[i].clone(), t, ep[i].clone()));
                }
            }
        }
        Ok(out)
    }

    /// The ids the scope's ledger has for the commits `plain` names ([`plain_commits`]); one it doesn't know as given.
    async fn whole_commits(&self, scope: &Scope, plain: &[String]) -> Result<Vec<String>> {
        let mut ledger = self.ledger_held(scope).await?;
        let whole = |ledger: &Ledger, id: &str| {
            let known = &ledger.graph().num;
            let says = ["", FORGOT, HELD_BACK, HIDDEN].map(|s| format!("{s}{id}"));
            says.into_iter().find(|id| known.contains_key(id.as_str()))
        };
        if plain.iter().any(|id| whole(&ledger, id).is_none()) {
            let snap = self.ledger_now().await?;
            ledger = self.ledger_at(&scope.namespace(), &snap.rows).await;
        }
        let ids = plain.iter();
        let mut ids: Vec<String> = ids
            .map(|id| whole(&ledger, id).unwrap_or_else(|| id.clone()))
            .collect();
        ids.sort();
        Ok(ids)
    }

    /// The commits reachable from `heads` in the scope's ledger, read now.
    pub async fn reachable(&self, scope: &Scope, heads: &[String]) -> Result<HashSet<String>> {
        if heads.is_empty() || !self.has_ledger().await? {
            return Ok(HashSet::new());
        }
        let snap = self.ledger_now().await?;
        Ok(self
            .ledger_at(&scope.namespace(), &snap.rows)
            .await
            .reachable(heads))
    }

    /// [`Store::branch_heads`] from the ledger as this server holds it (at most `AMPUP_MEMORY_MAX_STALENESS_MS`
    /// behind, refreshed in the background): for a page that lists the branches, never to decide whether one
    /// exists before writing to it.
    ///
    /// From the ledger's commit graph ([`Ledger::graph`]), numbered once per held ledger and carried across appends,
    /// which holds every branch's heads: worked out from the rows, each branch's heads were a pass over every row of
    /// the scope's ledger (a second on a busy deployment for a handful of branches).
    pub async fn branch_heads_held(&self, scope: &Scope) -> Result<BTreeMap<String, Vec<String>>> {
        let ledger = self.ledger_held(scope).await?;
        crate::phases::mark("branches ledger");
        let graph = ledger.graph();
        Ok(graph
            .heads
            .keys()
            .map(|b| {
                let mut heads = ledger.heads(b);
                heads.sort();
                (b.clone(), heads)
            })
            .collect())
    }

    /// The heads `branch` of `scope` had at `t` (µs), from the ledger read from the catalog now: what a read of the
    /// memory as it stood then sees ([`Ledger::heads_at`]). Empty before the branch's first commit.
    pub async fn branch_heads_at(
        &self,
        scope: &Scope,
        branch: &str,
        t: i64,
    ) -> Result<Vec<String>> {
        if !self.has_ledger().await? {
            return Ok(vec![]);
        }
        let snap = self.ledger_now().await?;
        Ok(self
            .ledger_at(&scope.namespace(), &snap.rows)
            .await
            .heads_at(branch, t))
    }

    /// Every branch of the scope with its heads, read from the catalog now (main has none before its first
    /// commit).
    pub async fn branch_heads(&self, scope: &Scope) -> Result<BTreeMap<String, Vec<String>>> {
        if !self.has_ledger().await? {
            return Ok(BTreeMap::new());
        }
        let snap = self.ledger_now().await?;
        let ledger = self.ledger_at(&scope.namespace(), &snap.rows).await;
        let branches: BTreeSet<&str> = ledger.rows.iter().map(|r| r.branch.as_str()).collect();
        Ok(branches
            .into_iter()
            .map(|b| {
                let mut heads = ledger.heads(b);
                heads.sort();
                (b.to_string(), heads)
            })
            .collect())
    }

    /// The committed set and episode ACLs for one branch, rebuilt only when the ledger's or the
    /// episodes table's cached rows change.
    /// Every Snowflake role named in a committed episode's ACL (`role:<name>`), as written: the
    /// candidates to check a caller against.
    /// Every change ever made to the org and team directory (`memory_system.directory`), in the
    /// order it was made, read from the catalog now (the whole log: [`Store::directory`] is what
    /// serving reads). Empty before the first change.
    pub async fn directory_events(&self) -> Result<Vec<directory::Event>> {
        match self.directory_table().await? {
            Some(t) => directory_rows(&t, None).await,
            None => Ok(vec![]),
        }
    }

    /// The directory's changes made at `at` (µs since the epoch) or after, in order, read from the
    /// catalog now: the log's files before then are skipped.
    pub async fn directory_events_since(&self, at: i64) -> Result<Vec<directory::Event>> {
        match self.directory_table().await? {
            Some(t) => directory_rows(&t, Some(at.saturating_sub(1))).await,
            None => Ok(vec![]),
        }
    }

    /// Whether a table exists: not when its namespace doesn't (a fresh catalog has none of the
    /// system tables, nor their namespace, and some catalogs answer that with an error).
    pub async fn has_table(&self, ident: &TableIdent) -> Result<bool> {
        with_retries(|| async {
            Ok(self.catalog().namespace_exists(ident.namespace()).await?
                && self.catalog().table_exists(ident).await?)
        })
        .await
    }

    /// Whether `scope` holds memory: its episodes table exists (an org nobody has written to has none).
    pub async fn has_episodes(&self, scope: &Scope) -> Result<bool> {
        self.has_table(&TableIdent::new(
            NamespaceIdent::new(scope.namespace()),
            EPISODES.into(),
        ))
        .await
    }

    /// The directory table as it is now; none before the first change.
    async fn directory_table(&self) -> Result<Option<Table>> {
        let ident = TableIdent::new(NamespaceIdent::new(SYSTEM_NS.into()), DIRECTORY.into());
        match with_retries(|| async { Ok(self.catalog().load_table(&ident).await?) }).await {
            Ok(t) => Ok(Some(t)),
            Err(_) if !self.has_table(&ident).await? => Ok(None),
            Err(e) => Err(e).context("load table memory_system.directory"),
        }
    }

    /// The directory, folded: at most `AMPUP_MEMORY_MAX_STALENESS_MS` behind other servers, and never behind
    /// this server's own changes. A server folds the log once: after that it reads, and folds, only
    /// the changes after the last it folded (on its first load, those after the newest snapshot).
    ///
    /// When the catalog can't be read for a moment (a rate limit, a blip), the fold this server last loaded is
    /// served while it is younger than the hard staleness limit ([`Store::hard_staleness`], the bound every
    /// cached read keeps), so a throttled catalog doesn't sign everyone out: a sign-in is then decided on a
    /// directory at most that old, as a read is on tables at most that old. Past it, or on any other error, the
    /// error.
    pub async fn directory(&self) -> Result<Arc<directory::Folded>> {
        let e = match self
            .directory_loaded_after(Instant::now().checked_sub(self.max_staleness))
            .await
        {
            Ok(f) => return Ok(f),
            Err(e) if retry::is_transient(&e) => e,
            Err(e) => return Err(e),
        };
        let held = self.dir.latest.lock().unwrap().clone();
        match held {
            Some((at, _, f)) if at.elapsed() < self.hard_staleness => {
                static SAID: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
                let mut said = SAID.lock().unwrap();
                if said.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
                    *said = Some(Instant::now());
                    eprintln!(
                        "memstore: the directory can't be read now, serving the one loaded {} ms ago: {e:#}",
                        at.elapsed().as_millis()
                    );
                }
                Ok(f)
            }
            _ => Err(e),
        }
    }

    /// The directory a request is signed in and given its scope by: who is disabled, orgs' keys and providers, who
    /// belongs where and with which role. As [`Store::directory`], except that a fold this server loaded within
    /// [`Store::directory_lag`] is served at once while a newer one is loaded in the background (one load at a
    /// time), rather than the request reading the catalog. So a key revoked, a member removed, a role changed or a
    /// user disabled through another server takes effect here within the lag at most (and, while requests come,
    /// within about the max staleness and one directory read); through this server, at once, as its own changes are
    /// kept as they are made.
    pub async fn directory_behind(&self) -> Result<Arc<directory::Folded>> {
        let held = self.dir.latest.lock().unwrap().clone();
        if let Some((at, _, f)) = held {
            if at.elapsed() < self.max_staleness {
                return Ok(f);
            }
            if at.elapsed() < self.directory_lag() {
                self.refresh_directory();
                return Ok(f);
            }
        }
        self.directory().await
    }

    /// How far behind other servers [`Store::directory_behind`] may serve the directory: 5 s, never less
    /// than the max staleness.
    pub fn directory_lag(&self) -> Duration {
        Duration::from_secs(5).max(self.max_staleness)
    }

    /// Loads the directory in the background, unless a load started so is under way: the fold it makes is kept and
    /// published as any load's is.
    pub fn refresh_directory(&self) {
        if self
            .dir
            .refreshing
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        /// Lets the next load start once this one ends, however it ends (done, failed, dropped).
        struct Ended(Store);
        impl Drop for Ended {
            fn drop(&mut self) {
                self.0
                    .dir
                    .refreshing
                    .store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let ended = Ended(self.clone());
        tokio::spawn(loads::later(async move {
            let store = &ended.0;
            if let Err(e) = store.directory_loaded_after(Some(Instant::now())).await {
                eprintln!("memstore: background load of the directory failed: {e:#}");
            }
        }));
    }

    /// How long ago the directory this server holds began loading: None before its first load.
    pub fn directory_age(&self) -> Option<Duration> {
        self.dir
            .latest
            .lock()
            .unwrap()
            .as_ref()
            .map(|(at, _, _)| at.elapsed())
    }

    /// The directory as this server last folded it, however long ago, without reading the catalog: None before its
    /// first load. What a setting falls back to when the catalog can't be read now.
    pub async fn directory_held(&self) -> Option<Arc<directory::Folded>> {
        self.dir
            .latest
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, _, f)| f.clone())
    }

    /// The fold as of `since` (none: any), if this server holds one that new: no catalog read, no wait.
    fn directory_fold_after(&self, since: Option<Instant>) -> Option<Arc<directory::Folded>> {
        match &*self.dir.latest.lock().unwrap() {
            Some((at, _, f)) if since.is_none_or(|s| *at >= s) => Some(f.clone()),
            _ => None,
        }
    }

    /// Keep `fold` as this server's directory (`folded` is held by the caller), and publish it to readers that
    /// don't take that lock.
    fn keep_directory(&self, held: &mut Option<HeldFold>, fold: HeldFold) {
        {
            let mut stood = self.dir.stood.lock().unwrap();
            if stood.back().is_none_or(|(_, at)| *at < fold.2.last_at) {
                stood.push_back((Instant::now(), fold.2.last_at));
                if stood.len() > 256 {
                    stood.pop_front();
                }
            }
        }
        *self.dir.latest.lock().unwrap() = Some(fold.clone());
        *held = Some(fold);
    }

    /// The directory as loaded after `since` (none: any load will do), reading the catalog if this
    /// server's fold is older.
    ///
    /// Concurrent callers share a load that began at or after they asked. One that asks while a load that began
    /// before it is under way can't use that load, so rather than wait for it and then read again, it reads the
    /// table's current snapshot from the catalog on its own ([`Store::directory_probe`]): when it is the one this
    /// server's fold was made from, that fold is the directory as of that read. Only when the table moved does it
    /// wait its turn, and then folds the new changes from the table it read (or finds them folded from that same
    /// snapshot by a caller before it).
    pub async fn directory_loaded_after(
        &self,
        since: Option<Instant>,
    ) -> Result<Arc<directory::Folded>> {
        // A fold new enough is served at once, even while another caller's load is under way.
        if let Some(f) = self.directory_fold_after(since) {
            return Ok(f);
        }
        let mut probed = None;
        let mut held = match self.dir.folded.try_lock() {
            Ok(held) => held,
            Err(_) => {
                let shared = self
                    .dir
                    .loading
                    .lock()
                    .unwrap()
                    .is_some_and(|began| since.is_none_or(|s| began >= s));
                if !shared {
                    match self.directory_probe().await? {
                        Probe::Unchanged(f) => return Ok(f),
                        Probe::Moved(t0, was, table) => probed = Some((t0, was, table)),
                        Probe::Unknown => {}
                    }
                }
                self.dir.folded.lock().await
            }
        };
        crate::phases::mark("directory turn");
        if let Some((at, _, f)) = &*held
            && since.is_none_or(|s| *at >= s)
        {
            return Ok(f.clone());
        }
        // Another caller folded the snapshot this one read while it waited its turn.
        let probed_sid = probed
            .as_ref()
            .and_then(|(_, _, t)| t.metadata().current_snapshot())
            .map(|s| s.snapshot_id());
        let held_sid = held.as_ref().and_then(|(_, sid, _)| *sid);
        if let Some((_, Some(sid), f)) = &*held
            && probed_sid == Some(*sid)
        {
            return Ok(f.clone());
        }
        // The table the probe read is folded only onto the fold it was compared with: one kept meanwhile (this
        // server's own change, committed after the probe read) may be newer than it, and is read again instead.
        let probed = probed.filter(|(_, was, _)| held_sid == Some(*was));
        if let Some((at, wait, e)) = &*self.dir.failed.lock().unwrap()
            && at.elapsed() < *wait
        {
            anyhow::bail!(
                "{e} (the directory is read again in {:?})",
                *wait - at.elapsed()
            );
        }
        // Dated by when the table it folds was read: the probe's, when it read one.
        let (t0, table) = match probed {
            Some((t0, _, table)) => (t0, Some(*table)),
            None => (Instant::now(), None),
        };
        *self.dir.loading.lock().unwrap() = Some(t0);
        let folded = self.fold_directory(held.as_ref(), table).await;
        *self.dir.loading.lock().unwrap() = None;
        let (table, f) = match folded {
            Ok(v) => {
                *self.dir.failed.lock().unwrap() = None;
                v
            }
            Err(e) => {
                if retry::is_transient(&e) {
                    let wait = retry::cooldown(&e);
                    *self.dir.failed.lock().unwrap() =
                        Some((Instant::now(), wait, format!("{e:#}")));
                }
                return Err(e);
            }
        };
        self.dir
            .metrics
            .refresh_seconds
            .observe(t0.elapsed().as_secs_f64());
        let sid = table
            .as_ref()
            .and_then(|t| t.metadata().current_snapshot())
            .map(|s| s.snapshot_id());
        // Each org's limits as this fold has them, for the checks that don't read the directory (a model call's).
        crate::limits::observe(&f.dir);
        // Dated by when the read began, not when it ended: a caller asking for a load after some instant
        // never gets a fold that read the catalog before it, though it finished after.
        self.keep_directory(&mut held, (t0, sid, f.clone()));
        crate::phases::mark("directory folded");
        Ok(f)
    }

    /// The directory table's current snapshot, read from the catalog now without waiting on another caller's load
    /// (one catalog read, as every load starts with), against the fold this server holds. Unchanged: that fold,
    /// dated by when this read began. Moved: the table as read, for the load to fold its new changes from.
    /// Unknown: nothing to compare (no fold yet, or one whose snapshot isn't known, no table, or the catalog cooling
    /// down after a refusal), and the load reads the table itself.
    async fn directory_probe(&self) -> Result<Probe> {
        let Some((_, Some(sid), _)) = self.dir.latest.lock().unwrap().clone() else {
            return Ok(Probe::Unknown);
        };
        if self
            .dir
            .failed
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(at, wait, _)| at.elapsed() < *wait)
        {
            return Ok(Probe::Unknown);
        }
        let t0 = Instant::now();
        let table = match self.directory_table().await {
            Ok(Some(t)) => t,
            Ok(None) => return Ok(Probe::Unknown),
            Err(e) => {
                if retry::is_transient(&e) {
                    let wait = retry::cooldown(&e);
                    *self.dir.failed.lock().unwrap() =
                        Some((Instant::now(), wait, format!("{e:#}")));
                }
                return Err(e);
            }
        };
        crate::phases::mark("directory probed");
        *self.dir.failed.lock().unwrap() = None;
        if table.metadata().current_snapshot().map(|s| s.snapshot_id()) != Some(sid) {
            return Ok(Probe::Moved(t0, sid, Box::new(table)));
        }
        self.dir
            .metrics
            .refresh_seconds
            .observe(t0.elapsed().as_secs_f64());
        // The fold this server holds is the directory as of `t0`. Dated so when no load holds the turn (best
        // effort: a caller after `t0` then takes it at once), and only forward, onto a fold of the same snapshot.
        if let Ok(mut held) = self.dir.folded.try_lock()
            && let Some((at, Some(was), f)) = held.clone()
            && was == sid
            && at < t0
        {
            self.keep_directory(&mut held, (t0, Some(sid), f));
        }
        // The fold of `sid`, whichever is held now: one kept meanwhile is of `sid` too or newer than `t0`.
        let held = self.dir.latest.lock().unwrap().clone();
        match held {
            Some((at, Some(was), f)) if was == sid || at >= t0 => Ok(Probe::Unchanged(f)),
            _ => Ok(Probe::Unknown),
        }
    }

    /// Where the system tables are kept, and how the catalog reaches them: the ledger's own location and
    /// its file IO's properties (the storage credentials the catalog vended for it, or was configured with),
    /// as the ledger's latest load has them.
    pub async fn system_storage(&self) -> Result<SystemStorage> {
        let t = self.table(SYSTEM_NS, LEDGER).await?;
        let props = t.file_io().config().props().clone();
        // A local store's ledger names the directory it was written in, which may since have moved.
        let ledger = platform::located(t.metadata().location(), &props)
            .trim_end_matches('/')
            .to_string();
        Ok(SystemStorage {
            system: ledger
                .rsplit_once('/')
                .map_or(&*ledger, |(p, _)| p)
                .to_string(),
            props,
            ledger,
        })
    }

    /// The directory's metrics (load latency, commit retries, the version gate).
    pub fn directory_metrics(&self) -> &metrics::DirMetrics {
        &self.dir.metrics
    }

    /// The directory table now, and the directory folded from it: `held` (this server's last fold)
    /// plus the changes after it, or on a first load the newest snapshot plus the changes after it.
    /// What it starts from must account for exactly the log's changes up to its last one (the table's
    /// row count says how many there are); if not (a snapshot that doesn't match the log, a change a
    /// writer from before compare-and-set committed out of order), the whole log is replayed.
    /// `read`: the table as a caller just read it, folded from on the first try (none: read it now).
    async fn fold_directory(
        &self,
        held: Option<&HeldFold>,
        mut read: Option<Table>,
    ) -> Result<(Option<Table>, Arc<directory::Folded>)> {
        // A compaction on the writer lease's holder deletes the files of the snapshots it replaced as soon as its
        // swap lands, so a table loaded just before then may name files already gone: loaded again, it names the
        // compacted ones.
        let mut tries = 0u64;
        let (table, f) = loop {
            match self.fold_directory_from(held, read.take()).await {
                Err(e) if retry::is_swept(&e) && tries < 5 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(20 * tries)).await;
                }
                r => break r?,
            }
        };
        self.dir.metrics.loaded(f.blocked);
        Ok((table, f))
    }

    async fn fold_directory_from(
        &self,
        held: Option<&HeldFold>,
        read: Option<Table>,
    ) -> Result<(Option<Table>, Arc<directory::Folded>)> {
        let table = match read {
            Some(t) => t,
            None => match self.directory_table().await? {
                Some(t) => t,
                None => return Ok((None, Arc::new(directory::Folded::empty()))),
            },
        };
        let sid = table.metadata().current_snapshot().map(|s| s.snapshot_id());
        if let Some((_, Some(was), f)) = held
            && Some(*was) == sid
        {
            return Ok((Some(table), f.clone()));
        }
        let base = match held {
            Some((_, _, f)) => Some(f.clone()),
            None => match self.directory_snapshot().await {
                // Sealed by a server holding this server's key, from its own fold: loading starts there.
                Ok(Some(s)) if self.directory_key().is_some_and(|k| s.sealed(k)) => {
                    match s.folded() {
                        Ok(f) => {
                            self.dir
                                .snapshot_events
                                .fetch_max(s.events, std::sync::atomic::Ordering::Relaxed);
                            Some(Arc::new(f))
                        }
                        Err(e) => {
                            eprintln!("directory snapshot unusable, replaying the log: {e:#}");
                            None
                        }
                    }
                }
                // Nothing vouches for it (anyone who can write the catalog can write a snapshot): the log
                // is replayed, and the snapshot only checked against it.
                Ok(Some(s)) => {
                    let events = directory_rows(&table, None).await?;
                    let problems = directory::snapshot_problems(&events, &s);
                    if problems.is_empty() {
                        self.dir
                            .snapshot_events
                            .fetch_max(s.events, std::sync::atomic::Ordering::Relaxed);
                        if s.seal.is_some() {
                            eprintln!(
                                "directory: the newest snapshot's seal doesn't open with this server's {} (another key on another replica?); it agrees with the log",
                                auth::secret::KEY_ENV
                            );
                        }
                    } else {
                        self.dir.metrics.snapshot_refused.inc();
                        eprintln!(
                            "ALERT directory: the newest snapshot (taken {} by {}, {} changes) is not what the log folds to, so it is not loaded and the log is replayed: {}. Someone who can write the catalog may have written it",
                            s.taken_at,
                            s.actor,
                            s.events,
                            problems.join("; ")
                        );
                    }
                    let mut f = directory::Folded::empty();
                    f.apply(&events);
                    return Ok((Some(table), Arc::new(f)));
                }
                Ok(None) => None,
                Err(e) => {
                    eprintln!("directory snapshot unreadable, replaying the log: {e:#}");
                    None
                }
            },
        };
        let total = live_rows(&table).await?;
        if let Some(base) = base {
            let tail = directory_rows(&table, Some(base.last_at)).await?;
            if total == Some(base.events + tail.len() as u64) {
                if tail.is_empty() && base.blocked.is_none() {
                    return Ok((Some(table), base));
                }
                let mut f = (*base).clone();
                f.apply(&tail);
                return Ok((Some(table), Arc::new(f)));
            }
            eprintln!(
                "directory: {} changes up to {} folded, {} after it, but the log has {}: replaying the log",
                base.events,
                base.last_at,
                tail.len(),
                total.map_or("an unknown number".into(), |n| n.to_string())
            );
        }
        let mut f = directory::Folded::empty();
        f.apply(&directory_rows(&table, None).await?);
        Ok((Some(table), Arc::new(f)))
    }

    /// Make a directory change: `plan` it against the directory as it is now and commit its changes,
    /// unless another writer committed first, in which case the directory is read again and the
    /// change re-planned (so a change that no longer holds is refused by `plan`, not committed). Up to
    /// [`DIRECTORY_ATTEMPTS`] times. Changes are stamped after the last one planned against, so they
    /// apply in the order they were committed. Returns what was committed (empty: nothing to do).
    pub async fn append_directory_with<F>(&self, plan: F) -> Result<Vec<directory::Event>>
    where
        F: Fn(&directory::Directory) -> Result<Vec<directory::Event>>,
    {
        let _turn = self.dir.writes.lock().await;
        self.ensure_table(SYSTEM_NS, DIRECTORY, directory_schema()?)
            .await?;
        self.ensure_directory_cas().await?;
        // The last attempt's changes and what they were planned against, until it is known whether
        // they landed (a commit whose answer was lost may have).
        let mut tried: Option<(i64, Vec<directory::Event>)> = None;
        for attempt in 0..DIRECTORY_ATTEMPTS {
            let read_at = Instant::now();
            let (table, base) = {
                let mut held = self.dir.folded.lock().await;
                let (table, f) = self.fold_directory(held.as_ref(), None).await?;
                let table = table.context("memory_system.directory is gone")?;
                let sid = table.metadata().current_snapshot().map(|s| s.snapshot_id());
                self.keep_directory(&mut held, (read_at, sid, f.clone()));
                (table, f)
            };
            if let Some((after, events)) = tried.take() {
                let since = match directory_rows(&table, Some(after)).await {
                    Ok(since) => since,
                    // Compacted since it was loaded (see `fold_directory`): read again.
                    Err(e) if retry::is_swept(&e) => {
                        tried = Some((after, events));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if events.iter().all(|e| since.contains(e)) {
                    let sid = table.metadata().current_snapshot().map(|s| s.snapshot_id());
                    return self.directory_written(read_at, sid, base, events).await;
                }
            }
            // Fail closed: a change planned against a directory that stops short of the log could
            // undo or contradict what the newer change did.
            if let Some((version, _)) = base.blocked {
                anyhow::bail!(
                    "the directory holds {}: upgrade this engine before changing the directory",
                    directory::blocked_why(version)
                );
            }
            let mut events = plan(&base.dir)?;
            if events.is_empty() {
                return Ok(events);
            }
            let start = self.now().max(base.last_at + 1);
            for (i, e) in events.iter_mut().enumerate() {
                e.at = start + i as i64;
            }
            match appended(
                &*self.catalog(),
                &table,
                directory_columns(&events),
                OnConflict::Fail,
            )
            .await
            {
                Ok(committed) => {
                    let mut after = (*base).clone();
                    after.apply(&events);
                    // The snapshot these events made, only where it is the table's current one and sits right on the
                    // one they were planned against: a commit whose answer was lost comes back as the table found
                    // holding it, maybe with another server's change (or a compaction) on top, which `after` lacks.
                    let planned = table.metadata().current_snapshot().map(|s| s.snapshot_id());
                    let sid = committed
                        .metadata()
                        .current_snapshot()
                        .filter(|s| s.parent_snapshot_id() == planned)
                        .map(|s| s.snapshot_id());
                    return self
                        .directory_written(read_at, sid, Arc::new(after), events)
                        .await;
                }
                Err(e) if is_commit_conflict(&e) => {
                    self.dir.metrics.commit_retries.inc();
                    tried = Some((base.last_at, events));
                    let ms = 5
                        + (uuid::Uuid::new_v4().as_u128() % 40) as u64
                            * (attempt.min(8) as u64 + 1);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                Err(e) => return Err(e),
            }
        }
        anyhow::bail!(
            "the directory kept changing under this change ({DIRECTORY_ATTEMPTS} tries): try again"
        )
    }

    /// `events` landed and `after` is the directory with them: keep it (this server reads its own
    /// changes at once), and write a snapshot if one is due. `read_at`: when the read `after` was planned
    /// against began (the compare-and-set let nothing else commit between that read and these events), which
    /// dates the fold kept: another server's change committed since isn't in it. `sid`: the table's snapshot that
    /// holds them, kept with the fold, so the next load finds the table where this server left it and folds nothing
    /// again (without it, every change made here was followed by a scan of the whole table for the changes after it).
    async fn directory_written(
        &self,
        read_at: Instant,
        sid: Option<i64>,
        after: Arc<directory::Folded>,
        events: Vec<directory::Event>,
    ) -> Result<Vec<directory::Event>> {
        self.invalidate(SYSTEM_NS, DIRECTORY);
        {
            let mut held = self.dir.folded.lock().await;
            if held
                .as_ref()
                .is_none_or(|(_, _, f)| f.events <= after.events)
            {
                self.keep_directory(&mut held, (read_at, sid, after.clone()));
                // A change this server made holds here at once: an org's limits set now refuse its next write.
                crate::limits::observe(&after.dir);
            }
        }
        let every = snapshot_every();
        let known = self
            .dir
            .snapshot_events
            .load(std::sync::atomic::Ordering::Relaxed);
        if after.events >= known + every {
            let snap = directory::Snapshot::of(&after, "memstore", self.now())
                .sealed_with(self.directory_key());
            match self.append_directory_snapshot(&snap).await {
                Ok(()) => {
                    self.dir
                        .snapshot_events
                        .fetch_max(snap.events, std::sync::atomic::Ordering::Relaxed);
                }
                // The change is made; the snapshot is only a shortcut, tried again on the next change.
                Err(e) => eprintln!("directory snapshot not written: {e:#}"),
            }
        }
        Ok(events)
    }

    /// Every installation registration and revocation (`memory_system.installations`), in the order
    /// they were recorded. Empty before the first. Read fresh, not from the cache: connectors check a
    /// delivery against it moments after the installation is registered, maybe on another server.
    pub async fn installation_events(&self) -> Result<Vec<people::installations::Event>> {
        // As the catalog holds them now (the table loaded on every call, so a register or revoke on any server
        // shows at once), decoded only from the files appended since this server last read them: the table gains a
        // data file per change, and reading every one of them on every list or check cost seconds. No table yet:
        // none. Concurrent reads take turns on the table's load lock, one catalog read each.
        let mut events = vec![];
        for b in self.side_rows_now(SYSTEM_NS, INSTALLATIONS).await?.iter() {
            events.extend(installation_batch(b));
        }
        events.sort_by_key(|e| e.at);
        Ok(events)
    }

    /// The installation events as [`Store::installation_events`] gives them, from the cached table as other side
    /// tables are read ([`Store::side_rows`]): refreshed behind a read once `AMPUP_MEMORY_MAX_STALENESS_MS` old, and
    /// waited for only when not cached yet or past [`Store::hard_staleness`]. So a register or revoke on
    /// another server shows here within the hard staleness limit at most, and on the read after the next refresh
    /// behind one; this server's own changes show at once (they drop the cached rows). For a count shown to a person
    /// (an org's connected apps), not for a check that acts on an installation: those read the table as it is now.
    pub async fn installation_events_held(&self) -> Result<Vec<people::installations::Event>> {
        let mut events = vec![];
        for b in self.side_rows(SYSTEM_NS, INSTALLATIONS).await?.iter() {
            events.extend(installation_batch(b));
        }
        events.sort_by_key(|e| e.at);
        Ok(events)
    }

    /// Record the installation events `plan` makes from the installations as they stand, as one
    /// commit that fails if anyone else wrote since they were read; then read again and re-plan, up
    /// to [`DIRECTORY_ATTEMPTS`] times. Plans are idempotent (registering what is registered makes
    /// nothing), so a commit whose answer was lost re-plans to nothing. A [`people::installations::Refused`]
    /// from `plan` comes back as the error, for the caller to downcast. Returns what was written.
    pub async fn append_installations_with<F>(
        &self,
        plan: F,
    ) -> Result<Vec<people::installations::Event>>
    where
        F: Fn(
            &std::collections::BTreeMap<String, people::installations::Installation>,
        ) -> Result<Vec<people::installations::Event>, people::installations::Refused>,
    {
        self.ensure_table(SYSTEM_NS, INSTALLATIONS, installations_schema()?)
            .await?;
        for attempt in 0..DIRECTORY_ATTEMPTS {
            let table = self
                .catalog()
                .load_table(&TableIdent::new(
                    NamespaceIdent::new(SYSTEM_NS.into()),
                    INSTALLATIONS.into(),
                ))
                .await?;
            let mut current = vec![];
            for b in scan_rows(&table, None, None).await? {
                current.extend(installation_batch(&b));
            }
            current.sort_by_key(|e| e.at);
            let mut events = plan(&people::installations::fold(&current))?;
            if events.is_empty() {
                return Ok(events);
            }
            let start = self.now().max(current.last().map_or(0, |e| e.at) + 1);
            for (i, e) in events.iter_mut().enumerate() {
                e.at = start + i as i64;
            }
            let col = |f: &dyn Fn(&people::installations::Event) -> Option<&str>| -> ArrayRef {
                Arc::new(StringArray::from(events.iter().map(f).collect::<Vec<_>>()))
            };
            let columns = vec![
                ("at", ts(events.iter().map(|e| Some(e.at)))),
                ("actor", col(&|e| Some(e.actor.as_str()))),
                ("op", col(&|e| Some(e.op.as_str()))),
                (
                    "installation_id",
                    col(&|e| Some(e.installation_id.as_str())),
                ),
                ("provider", col(&|e| e.provider.as_deref())),
                ("group_ref", col(&|e| e.group_ref.as_deref())),
                ("on_behalf_of", col(&|e| e.on_behalf_of.as_deref())),
            ];
            let before = self.generation(SYSTEM_NS, INSTALLATIONS);
            match appended(&*self.catalog(), &table, columns, OnConflict::Fail).await {
                Ok(after) => {
                    // The cached rows move to the commit: a held list's next read doesn't wait for the catalog.
                    self.wrote(SYSTEM_NS, INSTALLATIONS, after, before).await;
                    return Ok(events);
                }
                Err(e) if is_commit_conflict(&e) => {
                    let ms = 5
                        + (uuid::Uuid::new_v4().as_u128() % 40) as u64
                            * (attempt.min(8) as u64 + 1);
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                Err(e) => return Err(e),
            }
        }
        anyhow::bail!(
            "the installations kept changing under this change ({DIRECTORY_ATTEMPTS} tries): try again"
        )
    }

    /// Append directory changes as they are, re-stamped after the last change there: for changes made
    /// by an engine that plans them elsewhere. A directory change is [`directory::apply`].
    pub async fn append_directory(&self, events: &[directory::Event]) -> Result<()> {
        self.append_directory_with(|_| Ok(events.to_vec())).await?;
        Ok(())
    }

    /// The directory table's appends are a compare-and-set on its snapshot (see
    /// [`Store::ensure_ledger_cas`]): iceberg-rust's own retry would commit a change planned against
    /// a directory that has since changed.
    async fn ensure_directory_cas(&self) -> Result<()> {
        let table = self.table(SYSTEM_NS, DIRECTORY).await?;
        let key = TableProperties::PROPERTY_COMMIT_NUM_RETRIES;
        if table.metadata().properties().get(key).map(String::as_str) != Some("0") {
            let tx = Transaction::new(&table);
            let r = tx
                .update_table_properties()
                .set(key.into(), "0".into())
                .apply(tx)?
                .commit(&*self.catalog())
                .await;
            // Another server setting it at the same time is as good.
            if let Err(e) = r {
                let now = self.table(SYSTEM_NS, DIRECTORY).await?;
                if now.metadata().properties().get(key).map(String::as_str) != Some("0") {
                    return Err(e).context("turn off automatic commit retry on the directory");
                }
            }
        }
        Ok(())
    }

    /// Write a snapshot of the directory as it is now (`memory_system.directory_snapshot`): loading
    /// then folds only the changes after it. Returns it.
    pub async fn snapshot_directory(&self, actor: &str) -> Result<directory::Snapshot> {
        let f = self.directory_loaded_after(Some(Instant::now())).await?;
        if let Some((version, _)) = f.blocked {
            anyhow::bail!(
                "the directory holds {}: snapshot it with an engine that reads it",
                directory::blocked_why(version)
            );
        }
        let snap = directory::Snapshot::of(&f, actor, self.now()).sealed_with(self.directory_key());
        self.append_directory_snapshot(&snap).await?;
        self.dir
            .snapshot_events
            .fetch_max(snap.events, std::sync::atomic::Ordering::Relaxed);
        Ok(snap)
    }

    /// Append `snap` to the snapshot table as it is. A snapshot is loaded only if it accounts for
    /// exactly the log's changes up to its last (else the log is replayed), and
    /// [`Store::check_directory`] says whether it agrees with the log; [`Store::snapshot_directory`]
    /// is how one is made.
    pub async fn append_directory_snapshot(&self, snap: &directory::Snapshot) -> Result<()> {
        self.ensure_table(SYSTEM_NS, DIRECTORY_SNAPSHOT, directory_snapshot_schema()?)
            .await?;
        let table = self.table(SYSTEM_NS, DIRECTORY_SNAPSHOT).await?;
        let s = |v: &str| -> ArrayRef { Arc::new(StringArray::from(vec![v])) };
        let n = |v: i64| -> ArrayRef { Arc::new(Int64Array::from(vec![v])) };
        append(
            &*self.catalog(),
            &table,
            vec![
                ("at", ts([Some(snap.at)])),
                ("events", n(snap.events as i64)),
                ("digest", s(&snap.digest)),
                ("format", n(snap.format)),
                ("state", s(&snap.state)),
                ("taken_at", ts([Some(snap.taken_at)])),
                ("actor", s(&snap.actor)),
                (
                    "seal",
                    Arc::new(StringArray::from(vec![snap.seal.as_deref()])) as ArrayRef,
                ),
            ],
            OnConflict::Recommit,
        )
        .await
    }

    /// The newest directory snapshot written, of the format this engine reads, if any. Only the rows'
    /// small columns are read to find it; then that row.
    pub async fn directory_snapshot(&self) -> Result<Option<directory::Snapshot>> {
        let ident = TableIdent::new(
            NamespaceIdent::new(SYSTEM_NS.into()),
            DIRECTORY_SNAPSHOT.into(),
        );
        if !self.has_table(&ident).await? {
            return Ok(None);
        }
        let table = self.table(SYSTEM_NS, DIRECTORY_SNAPSHOT).await?;
        if table.metadata().current_snapshot().is_none() {
            return Ok(None);
        }
        // The newest written; never one from the future (a clock that far ahead, or a forged row).
        let latest_ok = self.now() + 60_000_000;
        let mut newest: Option<(i64, i64, i64)> = None;
        let small = ["at", "events", "format", "taken_at"];
        for b in scan_rows(&table, Some(&small), None).await? {
            let (at, events, format, taken) = (
                timestamps(&b, "at"),
                longs(&b, "events"),
                longs(&b, "format"),
                timestamps(&b, "taken_at"),
            );
            for i in 0..b.num_rows() {
                let (Some(at), Some(n), Some(t)) = (at[i], events[i], taken[i]) else {
                    continue;
                };
                if format[i] == Some(directory::SNAPSHOT_FORMAT)
                    && at <= latest_ok
                    && t <= latest_ok
                    && newest.is_none_or(|w| (t, at, n) > w)
                {
                    newest = Some((t, at, n));
                }
            }
        }
        let Some((t, at, n)) = newest else {
            return Ok(None);
        };
        let filter = iceberg::expr::Reference::new("at")
            .equal_to(iceberg::spec::Datum::timestamptz_micros(at));
        for b in scan_rows(&table, None, Some(filter)).await? {
            let (ats, events, format) = (
                timestamps(&b, "at"),
                longs(&b, "events"),
                longs(&b, "format"),
            );
            let (digest, state, taken, actor, seal) = (
                strings(&b, "digest"),
                strings(&b, "state"),
                timestamps(&b, "taken_at"),
                strings(&b, "actor"),
                optional_strings(&b, "seal"),
            );
            for i in 0..b.num_rows() {
                if ats[i] == Some(at)
                    && events[i] == Some(n)
                    && taken[i] == Some(t)
                    && format[i] == Some(directory::SNAPSHOT_FORMAT)
                {
                    return Ok(Some(directory::Snapshot {
                        at,
                        events: n as u64,
                        digest: digest[i].clone(),
                        format: directory::SNAPSHOT_FORMAT,
                        state: state[i].clone(),
                        taken_at: t,
                        actor: actor[i].clone(),
                        seal: seal[i].clone(),
                    }));
                }
            }
        }
        Ok(None)
    }

    /// Whether the newest snapshot agrees with replaying the whole log, read now.
    pub async fn check_directory(&self) -> Result<directory::SnapshotCheck> {
        let events = self.directory_events().await?;
        let snap = self.directory_snapshot().await?;
        Ok(directory::check_snapshot(&events, snap.as_ref()))
    }

    /// When each service key was last used, by its sha256: µs since the epoch, the latest of the
    /// usage rows servers flushed. Empty before the first.
    pub async fn key_usage(&self) -> Result<HashMap<String, i64>> {
        let batches = self.side_rows(SYSTEM_NS, KEY_USAGE).await?;
        let mut out: HashMap<String, i64> = HashMap::new();
        for b in batches.iter() {
            let (sha, at) = (strings(b, "sha256"), timestamps(b, "used_at"));
            for i in 0..b.num_rows() {
                let at = at[i].unwrap_or_default();
                let e = out.entry(sha[i].clone()).or_default();
                *e = (*e).max(at);
            }
        }
        Ok(out)
    }

    /// Record that keys were used: `(sha256, org, name, µs since the epoch)`, one append for all. The uses of a
    /// key the directory, read now, no longer has in that org (the org deleted, or created again since) are left
    /// out ([`audit::key_use_stays`]); any whose org's delete committed while they were written are taken out
    /// again, as the audit's are ([`Store::append_audit`]).
    pub async fn append_key_usage(&self, uses: &[KeyUse]) -> Result<()> {
        if uses.is_empty() {
            return Ok(());
        }
        let dir = directory::Directory::fresh(self).await?;
        let uses: Vec<KeyUse> = uses
            .iter()
            .filter(|u| audit::key_use_stays(&dir, &u.1, &u.0))
            .cloned()
            .collect();
        if uses.is_empty() {
            return Ok(());
        }
        self.ensure_table(SYSTEM_NS, KEY_USAGE, key_usage_schema()?)
            .await?;
        self.no_side_table
            .lock()
            .unwrap()
            .remove(&format!("{SYSTEM_NS}.{KEY_USAGE}"));
        let col = |f: &dyn Fn(&KeyUse) -> &str| -> ArrayRef {
            Arc::new(StringArray::from(
                uses.iter().map(|u| Some(f(u))).collect::<Vec<_>>(),
            ))
        };
        let table = self.table(SYSTEM_NS, KEY_USAGE).await?;
        // The cached rows move to the commit: `show`'s next read of the keys' last uses doesn't wait for the catalog.
        self.append_own(
            SYSTEM_NS,
            KEY_USAGE,
            &table,
            vec![
                ("sha256", col(&|u| u.0.as_str())),
                ("org", col(&|u| u.1.as_str())),
                ("name", col(&|u| u.2.as_str())),
                ("used_at", ts(uses.iter().map(|u| Some(u.3)))),
            ],
            OnConflict::Recommit,
        )
        .await?;
        let written: BTreeSet<(String, String)> =
            uses.iter().map(|u| (u.1.clone(), u.0.clone())).collect();
        self.unwrite_gone(KEY_USAGE, written).await;
        Ok(())
    }

    pub async fn acl_roles(&self, scope: &Scope) -> Result<Vec<String>> {
        let vis = self.visibility(scope, MAIN).await?;
        let roles: BTreeSet<String> = vis
            .acls
            .values()
            .flatten()
            .filter_map(|a| a.strip_prefix("role:"))
            .map(String::from)
            .collect();
        Ok(roles.into_iter().collect())
    }

    pub async fn visibility(&self, scope: &Scope, branch: &str) -> Result<Arc<Vis>> {
        self.visibility_at(scope, branch, None).await
    }

    /// The read of the ledger table main's state `vis` of `ns` is cached under, while it is the one cached: the read
    /// it was built from, or a later one holding the same rows of this scope ([`ledger_print`]). None once another
    /// state replaced it.
    pub(crate) fn main_state_ledger_rows(
        &self,
        ns: &str,
        vis: &Arc<Vis>,
    ) -> Option<Arc<Vec<RecordBatch>>> {
        self.vis
            .lock()
            .unwrap()
            .get(&(ns.to_string(), MAIN.to_string()))
            .filter(|(_, v)| Arc::ptr_eq(v, vis))
            .map(|(stamp, _)| stamp[0].clone())
    }

    /// [`Store::visibility`] from the tables as they are now, not as this store last read them: what another
    /// writer retracted, closed or set a moment ago counts. A cached read serves rows up to the hard staleness
    /// limit old, so a path that hands out or acts on what is gone (an export, a change matched against
    /// episodes) reads this instead.
    pub async fn fresh_visibility(&self, scope: &Scope, branch: &str) -> Result<Arc<Vis>> {
        let ns = scope.namespace();
        self.invalidate(SYSTEM_NS, LEDGER);
        self.invalidate(&ns, EPISODES);
        self.invalidate(&ns, QUOTES);
        for side in [SCHEMAS, CLOSURES, RETRACTIONS, RETENTION, governance::TABLE] {
            self.invalidate(&ns, side);
            self.forget_missing(&ns, side);
        }
        self.visibility(scope, branch).await
    }

    /// What `branch` sees: now, or, given `pinned` (the pin's name and the heads it holds), as of those
    /// heads: every commit reachable from them and nothing committed since. The ledger is append-only, so
    /// the same heads always give the same commits.
    pub async fn visibility_at(
        &self,
        scope: &Scope,
        branch: &str,
        pinned: Option<(&str, &[String])>,
    ) -> Result<Arc<Vis>> {
        self.visibility_of(scope, branch, pinned, false).await
    }

    /// Memory was just committed to `scope` ([`Store::commit`]): whoever reads it next is served a state that holds
    /// it, not the last one while the next is built ([`Store::pin_lagging`]). A conversation's own record
    /// ([`Store::commit_record`]) may wait for the next build.
    pub fn content_written(&self, scope: &Scope) {
        self.written
            .lock()
            .unwrap()
            .insert(scope.namespace(), Instant::now());
    }

    /// Build main's visibility state at `due` in the background, once however many reads ask; reads are served
    /// the last state meanwhile ([`Store::visibility_of`]).
    fn refresh_vis_later(&self, scope: &Scope, branch: &str, key: (String, String), due: Instant) {
        {
            let mut all = self.vis_refresh.lock().unwrap();
            let r = all.entry(key.clone()).or_default();
            if r.scheduled {
                return;
            }
            r.scheduled = true;
        }
        let (store, scope, branch) = (self.clone(), scope.clone(), branch.to_string());
        let build: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> = Box::pin(
            loads::later(async move {
                tokio::time::sleep_until(due.into()).await;
                let started = Instant::now();
                let built = VIS_BACKGROUND
                    .scope((), store.visibility_of(&scope, &branch, None, false))
                    .await;
                let lagged = match store.vis_refresh.lock().unwrap().get_mut(&key) {
                    Some(r) => {
                        r.scheduled = false;
                        r.checked = None;
                        r.looking = Default::default();
                        std::mem::take(&mut r.lagged)
                    }
                    None => 0,
                };
                match built {
                    Ok(_) => eprintln!(
                        "visibility of {} built in the background in {} ms; {lagged} reads were served the last state meanwhile",
                        key.0,
                        started.elapsed().as_millis()
                    ),
                    Err(e) => {
                        eprintln!("visibility of {} not built in the background: {e:#}", key.0)
                    }
                }
            }),
        );
        tokio::spawn(build);
    }

    /// [`Store::visibility_at`]; `may_lag` ([`Store::pin_lagging`]): main's last state may be served while a newer one is built in the
    /// background, when all that changed since it adds memory ([`Vis::only_added`]). Anything that could take
    /// memory away (a forget, a narrowed ACL, a retraction, retention) is built before it is served.
    async fn visibility_of(
        &self,
        scope: &Scope,
        branch: &str,
        pinned: Option<(&str, &[String])>,
        may_lag: bool,
    ) -> Result<Arc<Vis>> {
        Ok(self.view_of(scope, branch, pinned, may_lag).await?.0)
    }

    /// [`Store::visibility_of`], with what was added since when the state is the last one ([`Added`]).
    ///
    /// Within a request ([`one_state_per_request`]), a read that may lag is served the state the request's first
    /// such read of the scope was, until the request writes: one request waits for a build once at most, not once
    /// per read of the scope it makes (its pin, then the answer log, then its notes).
    async fn view_of(
        &self,
        scope: &Scope,
        branch: &str,
        pinned: Option<(&str, &[String])>,
        may_lag: bool,
    ) -> Result<(Arc<Vis>, Arc<Added>)> {
        let per_request = may_lag && pinned.is_none();
        let key = (scope.namespace(), branch.to_string());
        if per_request && let Some(v) = request_state(&key) {
            return Ok(v);
        }
        // Boxed: every read of memory awaits this, and its future nested in theirs is deep.
        let v = Box::pin(self.view_read(scope, branch, pinned, may_lag)).await?;
        if per_request && !may_be_behind_own_writes() {
            let _ = REQUEST_STATES.try_with(|m| m.lock().unwrap().insert(key, v.clone()));
        }
        Ok(v)
    }

    /// The tables a visibility state of `ns` is built from, read now: when the read began, the tables, and when
    /// it ended.
    async fn vis_tables(&self, ns: &str) -> Result<(Instant, VisTables, Instant)> {
        // When the tables were read: a write after it isn't in what is built from them.
        let read_at = Instant::now();
        let tables = tokio::try_join!(
            self.rows(SYSTEM_NS, LEDGER),
            self.rows(ns, EPISODES),
            self.rows(ns, QUOTES),
            self.side_rows(ns, SCHEMAS),
            self.side_rows(ns, CLOSURES),
            self.side_rows(ns, RETRACTIONS),
            self.side_rows(ns, RETENTION),
            self.side_rows(ns, governance::TABLE)
        )?;
        Ok((read_at, tables, Instant::now()))
    }

    /// [`Store::view_of`] without the request's state.
    async fn view_read(
        &self,
        scope: &Scope,
        branch: &str,
        pinned: Option<(&str, &[String])>,
        may_lag: bool,
    ) -> Result<(Arc<Vis>, Arc<Added>)> {
        let ns = scope.namespace();
        let (mut read_at, tables, read_done) = self.vis_tables(&ns).await?;
        // A pin that waited on a table's load (one written here since, or past the hard limit) says so in its
        // slow-request line, apart from a build it waited on.
        if read_done.duration_since(read_at) >= Duration::from_millis(100) {
            crate::phases::mark("visibility tables loaded");
        }
        let (
            mut ledger,
            mut episodes,
            mut quotes,
            mut schemas,
            mut closures,
            mut retractions,
            mut retention,
            mut decisions,
        ) = tables;
        let stamp_of =
            |t: (&Snapshot, &Snapshot, &Snapshot), side: [&Arc<Vec<RecordBatch>>; 5]| -> VisStamp {
                [
                    t.0.rows.clone(),
                    t.1.rows.clone(),
                    t.2.rows.clone(),
                    side[0].clone(),
                    side[1].clone(),
                    side[2].clone(),
                    side[3].clone(),
                    side[4].clone(),
                ]
            };
        let mut stamp = stamp_of(
            (&ledger, &episodes, &quotes),
            [&schemas, &closures, &retractions, &retention, &decisions],
        );
        let key = match pinned {
            None => (ns.clone(), branch.to_string()),
            // No branch name holds '@'.
            Some((pin, _)) => (ns.clone(), format!("{branch}@{pin}")),
        };
        // Episodes age out with no write to mark it: past `fresh_until` the state is rebuilt.
        let cached = |stamp: &VisStamp| {
            self.held_vis(&key)
                .filter(|(s, v)| {
                    s.iter().zip(stamp).all(|(a, b)| Arc::ptr_eq(a, b))
                        && v.fresh_until.is_none_or(|t| now_micros() < t)
                })
                .map(|(_, v)| v)
        };
        if let Some(v) = cached(&stamp) {
            metrics::VIS_READS.with_label_values(&["current"]).inc();
            return Ok((v, Arc::default()));
        }
        // A table read behind the state held, holding only batches it was built from: a read whose loads
        // overlapped a write here is handed the rows it read, while the store caches the newer ones. Built from
        // these, the state would take every commit added since for withdrawn (a loss that never was, which drops
        // every kept answer) and be built in full for them. The tables are read again, once: what is cached now is
        // at least as new as the state held, which then serves the read or is extended to it. Still behind (a
        // table that shrank since: a team's memory purged), the state is built from what was read, as before.
        if behind_held(&self.vis, &key, &stamp) {
            let tables;
            (read_at, tables, _) = self.vis_tables(&ns).await?;
            (
                ledger,
                episodes,
                quotes,
                schemas,
                closures,
                retractions,
                retention,
                decisions,
            ) = tables;
            stamp = stamp_of(
                (&ledger, &episodes, &quotes),
                [&schemas, &closures, &retractions, &retention, &decisions],
            );
            if let Some(v) = cached(&stamp) {
                metrics::VIS_READS.with_label_values(&["read again"]).inc();
                return Ok((v, Arc::default()));
            }
        }
        // Main's last state while the next is built in the background, when what changed since only adds memory:
        // readers never wait on a build for what a write added, and a removal is never served late.
        let last = match may_lag && pinned.is_none() && branch == MAIN {
            true => self.held_vis(&key),
            false => None,
        };
        // Said in a slow-request line: this server wrote the scope since its last state, so the read builds first.
        if let Some((_, l)) = &last
            && !may_be_behind_own_writes()
            && self
                .written
                .lock()
                .unwrap()
                .get(&ns)
                .is_some_and(|w| *w >= l.built_at)
        {
            crate::phases::mark("main built first: written here since its last state");
        }
        let every = vis_refresh_every();
        if let Some((built_from, last)) = last
            && last.built_at.elapsed() < VIS_LAG_LIMIT
            && (may_be_behind_own_writes()
                || self
                    .written
                    .lock()
                    .unwrap()
                    .get(&ns)
                    .is_none_or(|w| *w < last.built_at))
            && last.fresh_until.is_none_or(|t| now_micros() < t)
        {
            let checked = self
                .vis_refresh
                .lock()
                .unwrap()
                .get(&key)
                .and_then(|r| r.checked.clone());
            let checked = checked.filter(|(c, v, added)| {
                Arc::ptr_eq(v, &last)
                    && c.iter().zip(&stamp).all(|(a, b)| Arc::ptr_eq(a, b))
                    && added.fresh_until.is_none_or(|t| now_micros() < t)
            });
            let found = match checked {
                Some((_, _, added)) => Ok((added, false)),
                None => {
                    let found = self.looked(&key, &built_from, &last, &stamp, false).await?;
                    crate::phases::mark("main looked at for what was added");
                    found.map(|a| (a, false))
                }
            };
            // Past a quote, closure or decision, for a read that may be served so ([`lagging_past_endings`]). Never
            // kept as `checked`: that answers every lagging read of these tables, and others are served no such state.
            let found = match found {
                Err(why)
                    if lags_past_endings()
                        && ENDINGS.iter().any(|&i| {
                            why == SIDE_WRITTEN[i - 2] || why == SIDE_COMMITTED[i - 2]
                        }) =>
                {
                    let found = self.looked(&key, &built_from, &last, &stamp, true).await?;
                    found.map(|a| (a, true))
                }
                found => found,
            };
            match found {
                Ok((added, past)) => {
                    {
                        let mut all = self.vis_refresh.lock().unwrap();
                        let r = all.entry(key.clone()).or_default();
                        if !past {
                            r.checked = Some((stamp.clone(), last.clone(), added.clone()));
                        }
                        r.lagged += 1;
                    }
                    if past {
                        crate::phases::mark("main served past endings");
                    }
                    self.refresh_vis_later(scope, branch, key.clone(), last.built_at + every);
                    metrics::VIS_READS.with_label_values(&["lagged"]).inc();
                    if vis_oracle() {
                        self.lag_checked(scope, branch, &key, &stamp, &last, &added)
                            .await?;
                    }
                    return Ok((last, added));
                }
                Err(why) => {
                    metrics::VIS_LAG_REFUSED.with_label_values(&[why]).inc();
                    crate::phases::mark("main built first");
                    crate::phases::mark(why);
                    static SAID: std::sync::LazyLock<Mutex<Instant>> =
                        std::sync::LazyLock::new(|| {
                            Mutex::new(Instant::now() - Duration::from_secs(60))
                        });
                    let mut said = SAID.lock().unwrap();
                    if said.elapsed() >= Duration::from_secs(10) {
                        *said = Instant::now();
                        eprintln!("visibility of {ns} built before it is served: {why}");
                    }
                }
            }
        }
        // A read behind own writes builds nothing from the rows it was served: a state built from them would be
        // taken for one built after the own write. It reads the tables as any read does, and builds from them.
        if may_be_behind_own_writes() {
            return Box::pin(
                BEHIND_OWN_WRITES.scope(false, self.view_read(scope, branch, pinned, may_lag)),
            )
            .await;
        }
        metrics::VIS_READS.with_label_values(&["built"]).inc();
        // One build of this key at a time, on one gate however many readers wait for it ([`GateHeld`]).
        let held = GateHeld::take(&self.vis_builds, &key);
        let (building, waited) = match held.gate.clone().try_lock_owned() {
            Ok(g) => (g, false),
            Err(_) => (held.gate.clone().lock_owned().await, true),
        };
        crate::phases::mark(if waited {
            "visibility build waited for"
        } else {
            "visibility build began"
        });
        // A branch other than main's waits for any other such branch's build ([`Store::side_builds`]): held by
        // the build itself, below, so a reader giving up mid-build lets no other start beside it.
        // A pinned state, likewise, waits while [`PINNED_BUILDS`] others are built.
        let side = match (side_state(&key.1), pinned_state(&key.1)) {
            (true, _) => Some(self.side_builds.clone().acquire_owned().await?),
            (_, true) => Some(self.pinned_builds.clone().acquire_owned().await?),
            _ => None,
        };
        if waited {
            // A reader that waited for another's build takes the newest state built since it read its tables: one
            // built from tables read after them holds every change they hold, a removal included (a table's cached
            // rows only move forward). Otherwise it reads the tables again, so that its build serves every reader
            // that queued behind the one it waited for: no reader waits for more than the build under way and one
            // more, never a chain of them.
            let newer = self.held_vis(&key).map(|(_, v)| v).filter(|v| {
                v.built_at >= read_done && v.fresh_until.is_none_or(|t| now_micros() < t)
            });
            if let Some(v) = newer {
                if vis_oracle() {
                    // It was built from a ledger holding at least every row of this scope the reader's did.
                    let (rows, of) = (ledger.rows.clone(), ns.clone());
                    let mine = tokio::task::spawn_blocking(move || ledger_print(&rows, &of))
                        .await
                        .map_err(crate::crash::stopped)?;
                    if v.ledger_print.0 < mine.0 {
                        metrics::VIS_ORACLE_DIVERGENCE.inc();
                        eprintln!(
                            "visibility oracle: a reader of {ns} that waited was handed a state older than the tables it read"
                        );
                        anyhow::bail!(
                            "visibility oracle: a reader of {ns} that waited was handed a state older than the tables it read"
                        );
                    }
                }
                return Ok((v, Arc::default()));
            }
            // A read that may lag takes the state just built when all that changed in the tables it read since that
            // state's were read adds memory ([`Vis::only_added`]), as it would have been served before the build:
            // no removal came after it.
            let just_built = self.held_vis(&key);
            if may_lag
                && pinned.is_none()
                && branch == MAIN
                && let Some((built_from, last)) = just_built
                && last.built_at.elapsed() < VIS_LAG_LIMIT
                && (may_be_behind_own_writes()
                    || self
                        .written
                        .lock()
                        .unwrap()
                        .get(&ns)
                        .is_none_or(|w| *w < last.built_at))
                && last.fresh_until.is_none_or(|t| now_micros() < t)
            {
                let (of, on, now) = (last.clone(), ns.clone(), stamp.clone());
                let found =
                    tokio::task::spawn_blocking(move || of.only_added(&on, &built_from, &now))
                        .await
                        .map_err(crate::crash::stopped)?;
                if let Ok(added) = found {
                    drop((building, held));
                    let added = Arc::new(added);
                    metrics::VIS_READS.with_label_values(&["lagged"]).inc();
                    if vis_oracle() {
                        self.lag_checked(scope, branch, &key, &stamp, &last, &added)
                            .await?;
                    }
                    return Ok((last, added));
                }
            }
            // A background build reads no table under the gate (a loop's read may wait its turn, `loads::turn`,
            // and every reader queued here with it): it builds what it read.
            if VIS_BACKGROUND.try_with(|_| ()).is_err() {
                let tables;
                (read_at, tables, _) = self.vis_tables(&ns).await?;
                (
                    ledger,
                    episodes,
                    quotes,
                    schemas,
                    closures,
                    retractions,
                    retention,
                    decisions,
                ) = tables;
                stamp = stamp_of(
                    (&ledger, &episodes, &quotes),
                    [&schemas, &closures, &retractions, &retention, &decisions],
                );
            }
        }
        if let Some(v) = cached(&stamp) {
            return Ok((v, Arc::default()));
        }
        // The build runs as a task of its own holding the gate until its state is cached: a reader that gives up
        // mid-build (a client's timeout) neither leaves it running beside the next reader's build nor throws away
        // what it built.
        let (store, branch) = (self.clone(), branch.to_string());
        let pinned = pinned.map(|(p, h)| (p.to_string(), h.to_vec()));
        let tables = (
            ledger,
            episodes,
            quotes,
            schemas,
            closures,
            retractions,
            retention,
            decisions,
        );
        let key = key.clone();
        let running = running::running(format!("visibility build {} {}", key.0, key.1));
        let build = async move {
            let _building = (held, building, side, running);
            let pinned = pinned.as_ref().map(|(p, h)| (p.as_str(), h.as_slice()));
            store
                .view_built(&branch, pinned, key, tables, stamp, read_at)
                .await
        };
        match VIS_BACKGROUND.try_with(|_| ()).is_ok() {
            true => tokio::spawn(VIS_BACKGROUND.scope((), build))
                .await
                .map_err(crate::crash::stopped)?,
            false => tokio::spawn(build).await.map_err(crate::crash::stopped)?,
        }
    }

    /// Main's periodic full build of `key`'s state from the tables `built_from` names ([`VIS_FULL_EVERY`]), run in the
    /// background holding no build gate: reads and writes go on being served states made from the last one
    /// meanwhile. Started once per key at a time; [`Store::full_landed`] puts what it built in place.
    fn full_build_later<F>(&self, key: (String, String), built_from: VisStamp, full: F)
    where
        F: FnOnce() -> Result<(Arc<Vis>, BuildSteps)> + Send + 'static,
    {
        // Put off while memory is short: a later read starts it once it isn't (one overdue for long is built before
        // it is served, [`vis_full_overdue`]).
        if running::shed("visibility_full_build") {
            return;
        }
        {
            let mut all = self.vis_refresh.lock().unwrap();
            let r = all.entry(key.clone()).or_default();
            if r.full_running || r.full_tried.is_some_and(|t| t.elapsed() < FULL_RETRY_AFTER) {
                return;
            }
            r.full_running = true;
            r.full_tried = Some(Instant::now());
        }
        let store = self.clone();
        let build = async move {
            let _done = FullBuildDone(store.vis_refresh.clone(), key.clone());
            // A full state of a large org beside the one held: a turn of its own among the heavy background jobs,
            // and named in a memory jump's line while it builds.
            let _turn = priority::heavy_turn().await;
            let _running = running::running(format!("visibility full build {} {}", key.0, key.1));
            let started = Instant::now();
            let (fresh, steps) = match tokio::task::spawn_blocking(full)
                .await
                .map_err(crate::crash::stopped)
            {
                Ok(Ok(built)) => built,
                Ok(Err(e)) => {
                    eprintln!(
                        "visibility of {} {}: its periodic full build failed in the background: {e:#}",
                        key.0, key.1
                    );
                    return;
                }
                Err(e) => {
                    eprintln!(
                        "visibility of {} {}: its periodic full build failed in the background: {e}",
                        key.0, key.1
                    );
                    return;
                }
            };
            metrics::VIS_BUILDS
                .with_label_values(&["full in background"])
                .inc();
            let took = started.elapsed();
            metrics::VIS_BUILD_SECONDS
                .with_label_values(&["background"])
                .observe(took.as_secs_f64());
            let landed = store.full_landed(&key, &built_from, fresh).await;
            if landed.0
                && let Some(r) = store.vis_refresh.lock().unwrap().get_mut(&key)
            {
                r.full_tried = None;
            }
            eprintln!(
                "visibility of {} {}: its periodic full build ran in the background in {} ms, served to no reader ({}; steps: {})",
                key.0,
                key.1,
                took.as_millis(),
                landed.1,
                steps
                    .iter()
                    .map(|(n, ms)| format!("{n} {ms}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        };
        tokio::spawn(VIS_BACKGROUND.scope((), build));
    }

    /// Put `fresh`, a full build of `key`'s state from the tables `built_from` names, in place of the state held,
    /// made from the last ones: as it is when the state held was made from the same tables, or made from it up to
    /// those the state held was ([`Vis::extended`]) when they moved on meanwhile. Done on the key's build gate, as a
    /// build is: a build under way, made from the state held, would otherwise put its state back over this one, and
    /// the tables move on no further while it is made up to them (one incremental build's time). The two must be the
    /// same ([`Vis::same_as`], compared once the gate is let go): a difference is counted as the oracle counts one,
    /// and the full build's state is kept, a loss it found told as a build tells one. Not put in place when a full
    /// build landed meanwhile, either is past its freshness, or the tables moved past what [`Vis::extended`]
    /// follows (the build after it is due in full then). Whether it was put in place, and what happened.
    async fn full_landed(
        &self,
        key: &(String, String),
        built_from: &VisStamp,
        fresh: Arc<Vis>,
    ) -> (bool, String) {
        let gate = GateHeld::take(&self.vis_builds, key);
        let building = gate.gate.clone().lock_owned().await;
        let Some((stamp, held)) = self.held_vis(key) else {
            return (false, "not used: no state held any more".into());
        };
        if held.since != fresh.since {
            return (false, "not used: the memory was purged meanwhile".into());
        }
        if held.full_at >= fresh.full_at {
            return (false, "not used: a full build landed meanwhile".into());
        }
        // An episode aged out since either was made: they would differ by it, and the next read builds in full.
        let now_us = now_micros();
        if [&held, &fresh]
            .iter()
            .any(|v| v.fresh_until.is_some_and(|t| now_us >= t))
        {
            return (false, "not used: past its freshness".into());
        }
        let moved = !stamp.iter().zip(built_from).all(|(a, b)| Arc::ptr_eq(a, b));
        let next = match moved {
            false => fresh,
            true => {
                let (f, ns, from, to, print, at) = (
                    fresh,
                    key.0.clone(),
                    built_from.clone(),
                    stamp.clone(),
                    held.ledger_print,
                    held.built_at,
                );
                match tokio::task::spawn_blocking(move || {
                    f.extended(&ns, &from, &to, print, at, false)
                })
                .await
                .map_err(crate::crash::stopped)
                {
                    Ok(Ok((next, _))) => Arc::new(next),
                    Ok(Err(why)) => {
                        return (false, format!("not used: the tables moved past it ({why})"));
                    }
                    Err(e) => return (false, format!("not used: {e}")),
                }
            }
        };
        // It found a loss the state held missed: what was kept past it goes, as after any build that finds one,
        // before the state is served.
        let lost = key.1 == MAIN && next.removals != held.removals;
        if lost {
            query::drop_lasting(&key.0, next.removals);
            count_loss(&key.0, false, true);
        }
        self.vis
            .lock()
            .unwrap()
            .insert(key.clone(), (stamp, next.clone()));
        if lost {
            tell_state(&key.0, Some(&next));
        }
        drop((building, gate));
        // What was found of the state this one replaces holds it no longer.
        if let Some(r) = self.vis_refresh.lock().unwrap().get_mut(key) {
            r.checked = None;
            r.looking = Default::default();
        }
        let differs = tokio::task::spawn_blocking(move || held.same_as(&next))
            .await
            .ok()
            .flatten();
        let tables = match moved {
            true => ", made up to the tables read since",
            false => "",
        };
        match differs {
            None => (
                true,
                format!("the same as the state made from the last one{tables}"),
            ),
            Some(what) => {
                metrics::VIS_ORACLE_DIVERGENCE.inc();
                eprintln!(
                    "visibility oracle: the state of {} made from the last one differs from its periodic full build in {what}",
                    key.0
                );
                (
                    true,
                    format!(
                        "differed from the state made from the last one in {what}{tables}; replaced it"
                    ),
                )
            }
        }
    }

    /// [`vis_oracle`]: a fresh build of the tables `stamp` names holds all that a lagged read of them was served
    /// (`last` and what was `added` since), or the read fails. Called holding no build gate: it builds.
    async fn lag_checked(
        &self,
        scope: &Scope,
        branch: &str,
        key: &(String, String),
        stamp: &VisStamp,
        last: &Arc<Vis>,
        added: &Arc<Added>,
    ) -> Result<()> {
        let ns = &key.0;
        // A fresh build of the same tables: what the lagged read held, it must hold too.
        let fresh = Box::pin(self.visibility_of(scope, branch, None, false)).await?;
        let same_tables = self.vis.lock().unwrap().get(key).is_some_and(|(s, v)| {
            Arc::ptr_eq(v, &fresh) && s.iter().zip(stamp).all(|(a, b)| Arc::ptr_eq(a, b))
        });
        let view = View {
            vis: last.clone(),
            added: added.clone(),
        };
        if same_tables && let Some(why) = view.lost_in(&fresh) {
            metrics::VIS_ORACLE_DIVERGENCE.inc();
            eprintln!(
                "visibility oracle: a lagged read of {ns} held what a fresh build took away: {why}"
            );
            anyhow::bail!(
                "visibility oracle: a lagged read of {ns} held what a fresh build took away: {why}"
            );
        }
        Ok(())
    }

    /// [`Store::view_read`]'s build of `key`'s state from `tables` (read at `read_at`; `stamp` names them), made
    /// under the key's gate.
    async fn view_built(
        &self,
        branch: &str,
        pinned: Option<(&str, &[String])>,
        key: (String, String),
        tables: VisTables,
        stamp: VisStamp,
        read_at: Instant,
    ) -> Result<(Arc<Vis>, Arc<Added>)> {
        let ns = key.0.clone();
        // Read once: the state is of the memory that was there now, and is served as that only.
        let own = self.own_since(&ns);
        let (ledger, episodes, quotes, schemas, closures, retractions, retention, decisions) =
            tables;
        // The state this one follows, to tell whether memory lost anything since (`Vis::removals`). A
        // pinned read's state follows no other.
        let prev = match pinned {
            None => self.vis.lock().unwrap().get(&key).map(|(_, v)| v.clone()),
            Some(_) => None,
        };
        let prev_removals = prev.as_ref().map(|p| p.removals);
        // Only the shared ledger moved (another scope's commit, mostly): when this scope's rows in it are the
        // ones the state was built from, it is still this state. A delete, a retraction or a narrowed ACL here
        // is a commit of this scope or a change to one of its own tables, so it is never kept past one.
        let print = {
            let (rows, ns) = (ledger.rows.clone(), ns.clone());
            tokio::task::spawn_blocking(move || ledger_print(&rows, &ns))
                .await
                .map_err(crate::crash::stopped)?
        };
        // The state and the stamp it was built from, read together: a build that finished meanwhile must not
        // lend its stamp to an older state.
        let kept = self.held_vis(&key).filter(|(_, p)| p.since == own);
        if pinned.is_none()
            && let Some((built_from, p)) = &kept
            && built_from[1..]
                .iter()
                .zip(&stamp[1..])
                .all(|(a, b)| Arc::ptr_eq(a, b))
            && p.ledger_print == print
            && p.fresh_until.is_none_or(|t| now_micros() < t)
        {
            self.vis.lock().unwrap().insert(key, (stamp, p.clone()));
            return Ok((p.clone(), Arc::default()));
        }
        // What a slow build says: which of its tables changed since the state it follows, and how big they are.
        const STAMPED: [&str; 8] = [
            "ledger",
            "episodes",
            "quotes",
            "schemas",
            "closures",
            "retractions",
            "retention",
            "decisions",
        ];
        let changed: Vec<&str> = match self.vis.lock().unwrap().get(&key) {
            Some((s, _)) => STAMPED
                .iter()
                .zip(s.iter().zip(&stamp))
                .filter(|(_, (a, b))| !Arc::ptr_eq(a, b))
                .map(|(n, _)| *n)
                .collect(),
            None => vec!["none cached"],
        };
        let rows_of = |b: &Arc<Vec<RecordBatch>>| b.iter().map(|b| b.num_rows()).sum::<usize>();
        let sizes = (rows_of(&stamp[0]), rows_of(&stamp[1]), rows_of(&stamp[2]));
        let build_started = Instant::now();
        let scope_ns = ns.clone();
        let scope_ns_log = ns.clone();
        let branch = branch.to_string();
        let heads = pinned.map(|(_, h)| h.to_vec());
        // Main's next state made from the last one, when all that changed since adds memory ([`Vis::extended`]):
        // what was appended is read, not every table again. Another branch's last state is served as it is when a
        // build of these tables gives the same one ([`Vis::branch_unchanged`]): an open proposal's branch is read
        // for every listing of proposals, and main moves under it all the time. Only main's made state is built in
        // full every [`VIS_FULL_EVERY`], in the background: a branch's kept state is the one a build gives, however
        // long ago that was.
        let full_due = branch == MAIN
            && pinned.is_none()
            && kept
                .as_ref()
                .is_some_and(|(_, p)| p.full_at.elapsed() >= VIS_FULL_EVERY);
        let extended = match kept {
            Some((built_from, p))
                if pinned.is_none()
                    && p.fresh_until.is_none_or(|t| now_micros() < t)
                    && (branch != MAIN || !vis_full_overdue(&p)) =>
            {
                let (ns, stamp, on) = (ns.clone(), stamp.clone(), branch.clone());
                tokio::task::spawn_blocking(move || match on == MAIN {
                    true => p
                        .extended(&ns, &built_from, &stamp, print, read_at, true)
                        .map(|(next, steps)| (Arc::new(next), "incremental", steps)),
                    false => p
                        .branch_unchanged(&ns, &on, &built_from, &stamp)
                        .map(|()| (p, "kept", vec![])),
                })
                .await
                .map_err(crate::crash::stopped)?
            }
            Some(_) => Err("pinned, past its freshness, or its periodic full build overdue"),
            None => Err("none cached"),
        };
        let since = own.1;
        // A full build, told whether memory lost anything since `prev`: the state it follows.
        let full = move |prev: Option<Arc<Vis>>| {
            // How long each step took, for the slow-build line.
            let mut steps: Vec<(&'static str, u128)> = Vec::new();
            let mut last = Instant::now();
            let mut step = |name: &'static str| {
                steps.push((name, last.elapsed().as_millis()));
                last = Instant::now();
            };
            let mut actors: HashMap<String, String> = HashMap::new();
            for b in ledger.rows.iter() {
                let (commit, actor, sc) = (
                    strings(b, "commit_id"),
                    strings(b, "actor"),
                    strings(b, "scope"),
                );
                for i in 0..b.num_rows() {
                    if sc[i] == ns {
                        actors.insert(commit[i].clone(), actor[i].clone());
                    }
                }
            }
            step("actors");
            let ledger = Ledger::from_batches_since(&ledger.rows, &ns, since);
            let pinned_read = heads.is_some();
            // Approvals hold on main, read now: a branch's draft is no one's decision yet, and a pinned read (a
            // `/query` cursor's pages) ranks as when it was pinned, newest first, so a later decision never
            // reorders its pages.
            step("ledger");
            let approved = match branch == MAIN && !pinned_read {
                true => governance::approved_facts(&decisions, &ledger),
                false => HashMap::new(),
            };
            step("approved");
            let mut committed = match &heads {
                None => ledger.visible(&branch),
                Some(h) => ledger.reachable(h),
            };
            let mut heads = heads.unwrap_or_else(|| ledger.heads(&branch));
            heads.sort();
            // Who may read what is main's current word, whatever is pinned: a delete at the source, an ACL
            // narrowed, a memory forgotten are made on main and hold on every branch and every pinned
            // read. A branch made before them, or a `/query` cursor minted (or replayed, or forged) from
            // older heads, must not read through them.
            let on_main = match branch == MAIN && !pinned_read {
                true => None,
                false => Some(ledger.visible(MAIN)),
            };
            let deleted =
                |c: &str| committed.contains(c) || on_main.as_ref().is_some_and(|m| m.contains(c));
            // A version superseded on main and written again since is current again here too, as a delete
            // on main holds here.
            let times = ledger.times();
            step("committed");
            let Retracted {
                hidden: mut retracted,
                targets: retraction_targets,
                sources: source_deletes,
                superseded,
                revived,
                released,
            } = retracted(&retractions, &episodes.rows, &deleted, &|c| {
                times.get(c).copied()
            });
            // Facts retracted by id, and extractors withdrawn: like a delete, main's word holds everywhere. A
            // withdrawal takes back every commit the extractor made before it, so a re-run after it stands.
            step("retracted");
            let (retracted_facts, withdrawals) = retracted_writes(&retractions, &deleted);
            // What people forgot ([`Store::forget_fact`]): each forget's commit retracts the fact and records the
            // sentence it came from. Like a retraction, main's word holds on every branch.
            let mut forgetters: HashMap<String, String> = HashMap::new();
            for b in retractions.iter() {
                let (commit, fact) = (strings(b, "commit_id"), optional_strings(b, "fact_id"));
                for i in 0..b.num_rows() {
                    if fact[i].is_some()
                        && deleted(&commit[i])
                        && let Some(user) = actors
                            .get(&commit[i])
                            .and_then(|a| a.strip_prefix(FORGET_ACTOR))
                    {
                        forgetters.insert(commit[i].clone(), user.to_string());
                    }
                }
            }
            // A withdrawal takes the extractor's commits that came before it: its ancestors in the ledger,
            // whatever the writers' clocks said.
            step("retracted writes");
            let mut withdrawn: HashSet<String> = HashSet::new();
            for (prefix, at_commit) in &withdrawals {
                for c in ledger.reachable(std::slice::from_ref(at_commit)) {
                    if c != *at_commit
                        && committed.contains(&c)
                        && actors.get(&c).is_some_and(|a| withdraws(prefix, a))
                    {
                        withdrawn.insert(c);
                    }
                }
            }
            // Retention is the scope's, set on main: it holds on every branch.
            step("withdrawn");
            let retention = newest_retention(&retention, &deleted)?;
            // A session its author forgot whole holds nothing, what reached it after the forget included.
            let forgotten_sessions = forgotten_sessions(episodes.rows.iter(), &|_, c| deleted(c));
            let forgotten_whole = of_sessions(&episodes.rows, &forgotten_sessions);
            step("forgotten sessions");
            committed.retain(|c| !withdrawn.contains(c));
            let (aged, fresh_until) = expired(&episodes.rows, &retention, now_micros());
            let replaced_aged: HashSet<String> = aged
                .iter()
                .filter(|e| superseded.contains_key(*e))
                .cloned()
                .collect();
            retracted.extend(aged);
            retracted.extend(forgotten_whole);
            // Each episode this view holds, under its newest ACL here or on main.
            step("aged");
            let mut acls = match &on_main {
                None => Self::episode_acls(&episodes.rows, &committed),
                Some(main) => {
                    let held = Self::episode_acls(&episodes.rows, &committed);
                    let governing: HashSet<String> = committed.union(main).cloned().collect();
                    let mut now = Self::episode_acls(&episodes.rows, &governing);
                    now.retain(|e, _| held.contains_key(e));
                    now
                }
            };
            let replaced_acls: HashMap<String, Vec<String>> = superseded
                .keys()
                .filter_map(|e| Some((e.clone(), acls.get(e)?.clone())))
                .collect();
            acls.retain(|e, _| !retracted.contains(e));
            step("acls");
            let documents = Documents::build(&episodes.rows, &committed);
            let mut kinds = HashMap::new();
            let mut merges = HashSet::new();
            let mut conflict_records = HashSet::new();
            let replaced_sources: HashSet<&String> = superseded.values().collect();
            let mut source_acls: HashMap<String, Vec<Vec<String>>> = HashMap::new();
            // One ACL per version, though a version written again has a row per commit.
            let mut counted: HashSet<String> = HashSet::new();
            for b in episodes.rows.iter() {
                let (commit, id, source) = (
                    strings(b, "commit_id"),
                    strings(b, "episode_id"),
                    strings(b, "source"),
                );
                for i in 0..b.num_rows() {
                    if !acls.contains_key(&id[i]) || !committed.contains(&commit[i]) {
                        continue;
                    }
                    if let Some(t) = episode_types::name_of_source(&source[i]) {
                        kinds.insert(
                            id[i].clone(),
                            (
                                t,
                                origin::Origin::of_source(&source[i]),
                                origin::sayer_id(&source[i]),
                            ),
                        );
                    }
                    if source[i].starts_with(MERGE_SOURCE) {
                        merges.insert(id[i].clone());
                    }
                    if source[i].starts_with(conflicts::SOURCE) {
                        conflict_records.insert(id[i].clone());
                    }
                    if replaced_sources.contains(&source[i]) && counted.insert(id[i].clone()) {
                        source_acls
                            .entry(source[i].clone())
                            .or_default()
                            .push(acls[&id[i]].clone());
                    }
                }
            }
            step("documents and kinds");
            let conflicts = conflicts::recorded(documents.versions.iter(), &conflict_records);
            let restated = corroboration::recorded(documents.versions.iter(), &conflict_records);
            let mut latest: HashMap<FactId, (i64, String)> = HashMap::new();
            for b in quotes.rows.iter() {
                let (commit, fid, q) = (
                    strings(b, "commit_id"),
                    fact_ids(b, "fact_id"),
                    strings(b, "quote"),
                );
                let at = timestamps(b, "recorded_at");
                for i in 0..b.num_rows() {
                    let t = at[i].unwrap_or_default();
                    if committed.contains(&commit[i])
                        && latest.get(&fid[i]).is_none_or(|(seen, _)| t >= *seen)
                    {
                        latest.insert(fid[i].clone(), (t, q[i].clone()));
                    }
                }
            }
            step("conflicts and quotes");
            let quote_of = latest.into_iter().map(|(f, (_, q))| (f, q)).collect();
            let mut forgotten: HashMap<u64, Vec<String>> = HashMap::new();
            for b in quotes.rows.iter() {
                let (commit, q) = (strings(b, "commit_id"), strings(b, "quote"));
                for i in 0..b.num_rows() {
                    if let Some(user) = forgetters.get(commit[i].as_str()) {
                        let q = forgettable(&q[i]);
                        if q.len() >= MIN_FORGOTTEN {
                            forgotten
                                .entry(origin::sayer_id(&format!("{REMEMBER_SOURCE}:{user}")))
                                .or_default()
                                .push(q);
                        }
                    }
                }
            }
            // The branch's schemas, oldest first: its latest committed row is its schema.
            let mut rows: Vec<(i64, String, String)> = vec![];
            for b in schemas.iter() {
                let (commit, body) = (strings(b, "commit_id"), strings(b, "body"));
                let at = timestamps(b, "recorded_at");
                for i in 0..b.num_rows() {
                    if committed.contains(&commit[i]) {
                        rows.push((
                            at[i].unwrap_or_default(),
                            commit[i].clone(),
                            body[i].clone(),
                        ));
                    }
                }
            }
            rows.sort();
            let schemas = rows
                .into_iter()
                .map(|(_, _, body)| schema::Schema::parse(&body).map(Arc::new))
                .collect::<Result<Vec<_>>>()?;
            let schema = schemas.last().cloned();
            // Closures: every committed row per fact, newest recorded first.
            let closures = closures_of(&closures, &committed);
            step("schemas and closures");
            actors.retain(|c, _| committed.contains(c));
            let mut vis = Vis {
                committed: committed.into(),
                index: shared::shared(auth::AclIndex::build(&acls)),
                acls: acls.into(),
                quotes: shared::shared(quote_of),
                schema,
                schemas,
                closures: shared::shared(closures),
                merges: shared::shared(merges),
                approved: shared::shared(approved),
                conflicts: shared::shared(conflicts),
                restated: shared::shared(restated),
                documents: shared::shared(documents),
                kinds: kinds.into(),
                kind_ordinals: Arc::default(),
                forgotten_by: Arc::default(),
                retracted: shared::shared(retracted),
                superseded: shared::shared(superseded),
                revived: shared::shared(revived),
                released: shared::shared(released),
                retracted_facts: shared::shared(retracted_facts),
                retraction_targets: shared::shared(retraction_targets),
                source_deletes: shared::shared(source_deletes),
                forgotten_sessions: shared::shared(forgotten_sessions),
                forgotten: shared::shared(forgotten),
                retention,
                fresh_until,
                heads,
                actors: actors.into(),
                removals: 0,
                source_acls: shared::shared(source_acls),
                replaced_acls: shared::shared(replaced_acls),
                replaced_aged: shared::shared(replaced_aged),
                ledger_print: print,
                built_at: read_at,
                full_at: read_at,
                since: own,
                build: next_build(),
                own: Default::default(),
            };
            vis.counted();
            vis.removals = match &prev {
                Some(p) => match vis.lost_since(p) {
                    None => p.removals,
                    Some(why) => {
                        eprintln!(
                            "memstore: {scope_ns_log} lost something ({why}): its kept metric answers go"
                        );
                        fresh_removals()
                    }
                },
                None => fresh_removals(),
            };
            step("index");
            Ok::<_, anyhow::Error>((Arc::new(vis), steps))
        };
        let (vis, steps, how) = match extended {
            Ok((next, made, made_steps)) => {
                if vis_oracle() {
                    // A build of the same tables: the state made from the last one must be the same, nothing more
                    // nor less.
                    let prev = prev.clone();
                    let (fresh, _) = tokio::task::spawn_blocking(move || full(prev))
                        .await
                        .map_err(crate::crash::stopped)??;
                    // A branch's kept state keeps the print it was built with: the scope's ledger moved, so
                    // the next read checks the branch again ([`Vis::branch_unchanged`]) instead of keeping
                    // it on the print alone.
                    let print_differs =
                        made == "incremental" && next.ledger_print != fresh.ledger_print;
                    if let Some(what) = next
                        .same_as_after(&fresh, prev_removals)
                        .or_else(|| print_differs.then(|| "ledger print".to_string()))
                    {
                        metrics::VIS_ORACLE_DIVERGENCE.inc();
                        eprintln!(
                            "visibility oracle: the state of {scope_ns} made from the last one differs from a build in {what}"
                        );
                        anyhow::bail!(
                            "visibility oracle: the state of {scope_ns} made from the last one differs from a build in {what}"
                        );
                    }
                } else if full_due && made == "incremental" {
                    // Told against the state made from the same tables, cached now, rather than holding the one
                    // it was made from (a whole state of its own) for as long as the full build waits and runs.
                    let made = next.clone();
                    let ns = key.0.clone();
                    self.full_build_later(key.clone(), stamp.clone(), move || {
                        let (fresh, mut steps) = full(Some(made.clone()))?;
                        // Each part equal to the made state's is that state's: one copy of it stays in memory
                        // whoever still holds the made state (a request pinned to it for minutes) once this one
                        // is put in place.
                        let at = Instant::now();
                        let (fresh, kept) = match fresh.with_parts_of(&made) {
                            Some((v, kept)) => (Arc::new(v), kept.join(", ")),
                            None => (fresh, "none".to_string()),
                        };
                        steps.push(("parts kept from the made state", at.elapsed().as_millis()));
                        eprintln!(
                            "visibility of {ns} main: its periodic full build keeps these parts of the state made from the last one: {kept}"
                        );
                        Ok((fresh, steps))
                    });
                }
                metrics::VIS_BUILDS.with_label_values(&[made]).inc();
                let took = build_started.elapsed().as_millis();
                let steps = match made_steps.is_empty() {
                    true => vec![(made, took)],
                    false => made_steps,
                };
                (next, steps, made.to_string())
            }
            Err(why) => {
                metrics::VIS_BUILDS.with_label_values(&["full"]).inc();
                let prev = prev.clone();
                let (vis, steps) = tokio::task::spawn_blocking(move || full(prev))
                    .await
                    .map_err(crate::crash::stopped)??;
                (vis, steps, format!("full: {why}"))
            }
        };
        let took = build_started.elapsed();
        metrics::VIS_BUILD_SECONDS
            .with_label_values(&[match VIS_BACKGROUND.try_with(|_| ()).is_ok() {
                true => "background",
                false => "read",
            }])
            .observe(took.as_secs_f64());
        /// A build at least this slow is logged.
        const SLOW_BUILD: Duration = Duration::from_millis(200);
        if took >= SLOW_BUILD {
            eprintln!(
                "slow visibility build: {} {} in {} ms ({how}; changed: {}; ledger {} rows, episodes {}, quotes {}; steps: {})",
                key.0,
                key.1,
                took.as_millis(),
                changed.join(", "),
                sizes.0,
                sizes.1,
                sizes.2,
                steps
                    .iter()
                    .map(|(n, ms)| format!("{n} {ms}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        // A newer version's retirement of its older ones, made from the last state: said however quick, so its cost
        // can be told apart from the full build it replaced ([`Vis::retired`]).
        if took < SLOW_BUILD && steps.iter().any(|(n, _)| *n == "retired") {
            eprintln!(
                "visibility of {} {}: versions retired from the last state in {} ms",
                key.0,
                key.1,
                took.as_millis()
            );
        }
        // Main's memory lost something: what was kept past new writes from before goes.
        let lost = key.1 == MAIN && prev_removals != Some(vis.removals);
        if lost {
            query::drop_lasting(&scope_ns, vis.removals);
            // A first build (none before it here: a process just started, or its state let go) can't tell a loss
            // from none: counted, so nothing this process kept is answered past it, but not told ([`on_loss`]),
            // or every server started would work its readers' answers out again. A loss made on a server is
            // told there as it is made; one this build found against the state before it is told here.
            count_loss(&scope_ns, false, prev_removals.is_some());
        }
        let mut cached = self.vis.lock().unwrap();
        // Pinned states (a page's cursor, [`Session::resume`]; a pin; a workspace's snapshot) are each built in full,
        // at main's size. One is served again only from the very tables it was built from, so those of this scope
        // built from other tables than this state, before it, go whenever a state of the scope is cached; and of the
        // rest, the newest few. One asked for again is built again from the heads its caller names.
        cached.retain(|(n, b), (s, v)| {
            *n != key.0
                || !pinned_state(b)
                || *b == key.1
                || v.built_at > vis.built_at
                || s.iter().zip(&stamp).all(|(x, y)| Arc::ptr_eq(x, y))
        });
        if pinned_state(&key.1) {
            let mut pins: Vec<((String, String), Instant)> = cached
                .iter()
                .filter(|((n, b), _)| *n == key.0 && *b != key.1 && pinned_state(b))
                .map(|(k, (_, v))| (k.clone(), v.built_at))
                .collect();
            pins.sort_by_key(|(_, at)| *at);
            let over = (pins.len() + 1).saturating_sub(MAX_PINNED_STATES);
            for (k, _) in pins.into_iter().take(over) {
                cached.remove(&k);
            }
        }
        // A few branches' states other than main's per scope, the newest built: each is main's size, and one asked
        // for again is built again.
        if side_state(&key.1) {
            let mut side: Vec<((String, String), Instant)> = cached
                .iter()
                .filter(|((n, b), _)| *n == key.0 && *b != key.1 && side_state(b))
                .map(|(k, (_, v))| (k.clone(), v.built_at))
                .collect();
            side.sort_by_key(|(_, at)| *at);
            let over = (side.len() + 1).saturating_sub(MAX_SIDE_STATES);
            for (k, _) in side.into_iter().take(over) {
                cached.remove(&k);
            }
        }
        cached.insert(key.clone(), (stamp, vis.clone()));
        drop(cached);
        if lost {
            tell_state(&key.0, Some(&vis));
        }
        if key.1 == MAIN {
            stage_timing::served(&key.0, read_at);
        }
        // What was found of the state this one replaces holds it no longer.
        if let Some(r) = self.vis_refresh.lock().unwrap().get_mut(&key) {
            r.checked = None;
            r.looking = Default::default();
        }
        Ok((vis, Arc::default()))
    }

    /// A side table's rows (schemas, closures); none when the scope predates the table and no one
    /// has evolved it with `ensure_scope` yet.
    pub async fn side_rows(&self, ns: &str, name: &str) -> Result<Arc<Vec<RecordBatch>>> {
        static NONE: std::sync::LazyLock<Arc<Vec<RecordBatch>>> =
            std::sync::LazyLock::new(Arc::default);
        let key = format!("{ns}.{name}");
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
        let known = self.cache.entries.lock().unwrap().contains_key(&key);
        if !known {
            let checked = self.no_side_table.lock().unwrap().get(&key).copied();
            if checked.is_some_and(|at| at.elapsed() < self.refresh_after()) {
                return Ok(NONE.clone());
            }
            if !self.has_table(&ident).await? {
                self.no_side_table
                    .lock()
                    .unwrap()
                    .insert(key, Instant::now());
                return Ok(NONE.clone());
            }
        }
        Ok(self.rows(ns, name).await?.rows)
    }

    /// The rows of `ns`'s episodes as the catalog has them now, their `source` at least: those this process holds and
    /// the files added since, else that one column from storage (none held, or files rewritten since). For a count
    /// now and then over every scope of an org: it is no read of the scope for the cache's budget ([`Store::touch`]),
    /// and leaves what is cached as it is.
    pub(crate) async fn episode_sources_now(&self, ns: &str) -> Result<Vec<RecordBatch>> {
        let key = format!("{ns}.{EPISODES}");
        let held = self.cache.entries.lock().unwrap().get(&key).cloned();
        let table = self.table(ns, EPISODES).await?;
        let meta = table.metadata();
        if let Some(p) = held.filter(|p| p.schema_id == meta.current_schema_id()) {
            let now = meta.current_snapshot().map(|s| s.snapshot_id());
            let files = match p.snapshot_id == now {
                true => Some(p.files),
                false => (read_appended(&table, p.snapshot_id, &p.files, &p.planned).await?)
                    .map(|(files, _)| files),
            };
            if let Some(files) = files {
                return Ok(files.values().flat_map(|bs| bs.iter().cloned()).collect());
            }
        }
        scan_rows(&table, Some(&["source"]), None).await
    }

    /// A side table's rows as the catalog holds them now, as [`Store::side_rows`] gives them (none when the table
    /// doesn't exist), for a check that must not act on rows another writer has moved past. Loaded here and cached
    /// as fresh for every reader, without first marking the cached rows stale as [`Store::invalidate`] does: that
    /// sends every other reader of the table to the catalog meanwhile, each waiting for its own load, and a check
    /// that runs on every commit (the publication gate) then kept an org's tables from ever serving warm. Calls that
    /// come while one loads wait for one load between them, begun after they came.
    pub async fn side_rows_now(&self, ns: &str, name: &str) -> Result<Arc<Vec<RecordBatch>>> {
        let key = format!("{ns}.{name}");
        let known = self.cache.entries.lock().unwrap().contains_key(&key);
        if !known {
            let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
            if !self.has_table(&ident).await? {
                self.no_side_table
                    .lock()
                    .unwrap()
                    .insert(key, Instant::now());
                return Ok(Arc::default());
            }
            self.forget_missing(ns, name);
        }
        self.touch(ns);
        // As `rows`: a loop's read waits for its turn before it takes the load's lock, not holding it.
        let _load = loads::turn().await;
        let started = Instant::now();
        let loading = self.cache.loading(&key);
        let _turn = loading.lock().await;
        let waited = started.elapsed();
        let since = |e: &&CacheEntry| e.fetched.is_some() && e.began.is_some_and(|b| b >= started);
        if let Some(e) = self.cache.entries.lock().unwrap().get(&key).filter(since) {
            return Ok(e.snap.rows.clone());
        }
        let loading_at = Instant::now();
        let snap = refresh(&*self.catalog(), &self.cache, ns, name).await?;
        slow_table_read(
            &key,
            "read as it is now",
            waited,
            Some(loading_at.elapsed()),
        );
        self.trim(ns);
        Ok(snap.rows)
    }

    /// [`Store::side_rows_now`], shared by the callers whose store waits between reads ([`Store::reads_apart`]): a read
    /// serves everyone who asked before it began, and one who asks after waits for the next. One that fails fails for
    /// all of them. On any other store, read at once.
    pub async fn side_rows_shared(&self, ns: &str, name: &str) -> Result<Arc<Vec<RecordBatch>>> {
        if self.apart.is_zero() {
            return self.side_rows_now(ns, name).await;
        }
        let asked = Instant::now();
        let last = {
            let mut shared = self.cache.shared.lock().unwrap();
            shared.entry(format!("{ns}.{name}")).or_default().clone()
        };
        let mut last = last.lock().await;
        if let Some((began, read)) = &*last {
            if *began >= asked {
                match read {
                    Err(why) => anyhow::bail!("{ns}.{name} wasn't read: {why}"),
                    Ok(rows) => {
                        if let Some(rows) = rows.upgrade() {
                            return Ok(rows);
                        }
                    }
                }
            }
            tokio::time::sleep_until((*began + self.apart).into()).await;
        }
        let began = Instant::now();
        let read = self.side_rows_now(ns, name).await;
        let kept = read.as_ref().map(Arc::downgrade);
        *last = Some((began, kept.map_err(|e| format!("{e:#}"))));
        read
    }

    /// The episodes of `scope` a forget wrote a row for, on whichever server, of those whose source and
    /// document `of` accepts: one catalog read, and no visibility state built. A forget writes its rows before its
    /// commit, so an episode here may not be forgotten (yet), and one not here isn't. `since`: a read begun by then or
    /// later will do.
    pub async fn forget_rows_now(
        &self,
        scope: &Scope,
        since: Option<Instant>,
        of: impl Fn(&str, Option<&str>) -> bool,
    ) -> Result<HashSet<String>> {
        let ns = scope.namespace();
        let held = since.and_then(|since| {
            let entries = self.cache.entries.lock().unwrap();
            let e = entries.get(&format!("{ns}.{EPISODES}"))?;
            (e.fetched.is_some() && e.began? >= since).then(|| e.snap.rows.clone())
        });
        let rows = match held {
            Some(rows) => rows,
            None => self.side_rows_now(&ns, EPISODES).await?,
        };
        let mut found = HashSet::new();
        for b in rows.iter() {
            let of_row = |c: &str| text_of(b, c).with_context(|| format!("episodes have no {c}"));
            let (id, acl, source) = (of_row("episode_id")?, of_row("acl")?, of_row("source")?);
            // None in a batch from before episodes had documents.
            let document = text_of(b, "document");
            let document = |i: usize| {
                let d = document.as_ref().filter(|d| !d.is_null(i));
                d.map(|d| d.value(i))
            };
            found.extend(
                (0..b.num_rows())
                    .filter(|&i| acl.value(i) == FORGOTTEN)
                    .filter(|&i| of(source.value(i), document(i)))
                    .map(|i| id.value(i).to_string()),
            );
        }
        Ok(found)
    }

    /// Whether one of `people` forgot an episode in a commit to main of `scope` that `vis` doesn't know and the ledger,
    /// as last read or written here, has: the next state built holds it. One catalog read, of the episodes, where those
    /// held here don't have such a commit of theirs; none where there is none.
    ///
    /// A forget is committed as the person alone. Rows of the answer log are committed as `log_answer:` and the person, so
    /// none of those count.
    pub async fn forgot_since(
        &self,
        scope: &Scope,
        vis: &Vis,
        people: &HashSet<&str>,
    ) -> Result<bool> {
        if people.is_empty() {
            return Ok(false);
        }
        let ns = scope.namespace();
        let ledger = self.rows(SYSTEM_NS, LEDGER).await?.rows;
        let mut unknown: HashSet<&str> = HashSet::new();
        for b in ledger.iter() {
            let col = |c: &str| text(b, c).with_context(|| format!("the ledger has no {c}"));
            let (of, id) = (col("scope")?, col("commit_id")?);
            let (branch, actor) = (col("branch")?, col("actor")?);
            unknown.extend(
                (0..b.num_rows())
                    .filter(|&i| of.value(i) == ns && people.contains(actor.value(i)))
                    .filter(|&i| branch.value(i) == MAIN && !vis.committed.contains(id.value(i)))
                    .map(|i| id.value(i)),
            );
        }
        if unknown.is_empty() {
            return Ok(false);
        }
        // Whether one is a forget, and those of them the episodes have.
        let look = |rows: &[RecordBatch]| -> Result<(bool, HashSet<String>)> {
            let (mut forgot, mut found) = (false, HashSet::new());
            for b in rows {
                let col = |c: &str| text_of(b, c).with_context(|| format!("episodes have no {c}"));
                let (commit, acl) = (col("commit_id")?, col("acl")?);
                for i in (0..b.num_rows()).filter(|&i| unknown.contains(commit.value(i))) {
                    forgot |= acl.value(i) == FORGOTTEN;
                    found.insert(commit.value(i).to_string());
                }
            }
            Ok((forgot, found))
        };
        let (forgot, found) = look(&self.rows(&ns, EPISODES).await?.rows)?;
        if forgot || found.len() == unknown.len() {
            return Ok(forgot);
        }
        Ok(look(&self.side_rows_now(&ns, EPISODES).await?)?.0)
    }

    /// Those of episodes `ids` their author has forgotten by now, on whichever server, each by itself or with all of its
    /// session: read before what was made from them is written. One catalog read, of the scope's episodes, where none was: a forget writes a row there before
    /// it commits. A second, of the ledger, only where one of `ids` has such a row, to tell whether it was committed.
    pub async fn forgotten_now(&self, scope: &Scope, ids: &[String]) -> Result<HashSet<String>> {
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
        let rows = self.side_rows_shared(&scope.namespace(), EPISODES).await?;
        self.forgotten_in(scope, &rows, ids).await
    }

    /// [`Store::forgotten_now`] as of the scope's episodes as last read here, by whichever check read them last: no
    /// catalog read waited for, but the ledger's where one of `ids` has a forget's row.
    pub async fn forgotten_held(&self, scope: &Scope, ids: &[String]) -> Result<HashSet<String>> {
        let rows = self.rows(&scope.namespace(), EPISODES).await?.rows;
        self.forgotten_in(scope, &rows, ids).await
    }

    async fn forgotten_in(
        &self,
        scope: &Scope,
        rows: &[RecordBatch],
        ids: &[String],
    ) -> Result<HashSet<String>> {
        let asked: HashSet<&str> = ids.iter().map(String::as_str).collect();
        // The sessions a forget wrote it takes whole: a record of one says no more of it itself.
        let whole = forgotten_sessions(rows, &|_, _| true);
        let mut found = HashSet::new();
        for b in rows.iter() {
            let col = |c: &str| text(b, c).with_context(|| format!("episodes have no {c}"));
            let (id, acl, source) = (col("episode_id")?, col("acl")?, col("source")?);
            found.extend(
                (0..b.num_rows())
                    .filter(|&i| asked.contains(id.value(i)))
                    .filter(|&i| {
                        acl.value(i) == FORGOTTEN
                            || in_forgotten(&whole, conversation(b, i), source.value(i))
                    })
                    .map(|i| id.value(i).to_string()),
            );
        }
        if !found.is_empty() {
            self.side_rows_now(SYSTEM_NS, LEDGER).await?;
            let vis = self.visibility(scope, MAIN).await?;
            let whole = of_sessions(rows, &vis.forgotten_sessions);
            found.retain(|e| vis.is_forgotten(e) || whole.contains(e));
        }
        Ok(found)
    }

    /// The facts table's plan for `ns`: its table and data files. Same policy as `rows`: the cached plan,
    /// refreshed in the background once older than the staleness window; a read waits only when none is cached,
    /// after an own write the plan couldn't move with ([`Store::wrote`]), or past the hard staleness limit. Readers
    /// that wait share one plan, which reads only the manifests appended since the last one where it can.
    async fn facts_plan(&self, ns: &str) -> Result<(Table, Vec<FileScanTask>)> {
        let held = self.plans.lock().unwrap().get(ns).cloned();
        if let Some(p) = &held
            && let Some(at) = p.at
            && at.elapsed() < self.hard_staleness
        {
            if at.elapsed() >= self.refresh_after()
                && self
                    .cache
                    .refreshing
                    .lock()
                    .unwrap()
                    .insert(format!("plan:{ns}"))
            {
                let (catalog, plans, generations, cache) = (
                    self.catalog(),
                    self.plans.clone(),
                    self.plan_generation.clone(),
                    self.cache.clone(),
                );
                let ns = ns.to_string();
                tokio::spawn(loads::later(async move {
                    let started = generations.lock().unwrap().get(&ns).copied();
                    let base = plans.lock().unwrap().get(&ns).cloned();
                    match load_plan(&*catalog, &ns, base.as_ref(), "background").await {
                        Ok(plan) => {
                            let mut plans = plans.lock().unwrap();
                            // Not over a plan our own write made stale meanwhile.
                            if generations.lock().unwrap().get(&ns).copied() == started {
                                plans.insert(ns.clone(), plan);
                            }
                        }
                        Err(e) => {
                            eprintln!("memstore: background plan refresh of {ns} failed: {e:#}");
                            tokio::time::sleep(retry::cooldown(&e)).await;
                        }
                    }
                    cache
                        .refreshing
                        .lock()
                        .unwrap()
                        .remove(&format!("plan:{ns}"));
                    cache.replanned.notify_waiters();
                }));
            }
            return Ok((p.table.clone(), p.tasks.clone()));
        }
        // A read behind own writes takes the plan an own write made stale, as it would one another server's write
        // made stale, while it is younger than the hard staleness limit: a later plan is planned by the next reader
        // that may not be behind.
        if may_be_behind_own_writes()
            && let Some(p) = &held
            && p.at.is_none()
            && p.planned_at.elapsed() < self.hard_staleness
        {
            return Ok((p.table.clone(), p.tasks.clone()));
        }
        // One plan of a scope at a time: a reader that arrives meanwhile takes the plan it made.
        let loading = self.cache.loading(&format!("plan:{ns}"));
        let _turn = loading.lock().await;
        let base = self.plans.lock().unwrap().get(ns).cloned();
        if let Some(p) = &base
            && p.at.is_some_and(|at| at.elapsed() < self.hard_staleness)
        {
            return Ok((p.table.clone(), p.tasks.clone()));
        }
        let why = match &base {
            None => "cold: none cached",
            Some(p) if p.at.is_none() => "written: an own write made it stale",
            Some(_) => "hard: past the hard staleness limit",
        };
        let started = self.plan_generation.lock().unwrap().get(ns).copied();
        let plan = load_plan(&*self.catalog(), ns, base.as_ref(), why).await?;
        crate::phases::mark("facts plan waited");
        {
            let mut plans = self.plans.lock().unwrap();
            // Our own write landed meanwhile: use this plan once, but don't cache it.
            if self.plan_generation.lock().unwrap().get(ns).copied() == started {
                plans.insert(ns.to_string(), plan.clone());
            }
        }
        Ok((plan.table, plan.tasks))
    }

    /// Those of `scopes` whose facts plan held here is past the staleness window, each with when it was planned: a
    /// read of one now is served that plan while a newer one is read behind it ([`Store::facts_plan`]).
    pub fn facts_plans_behind<'a>(
        &self,
        scopes: impl Iterator<Item = &'a Scope>,
    ) -> Vec<(String, Instant)> {
        let plans = self.plans.lock().unwrap();
        scopes
            .map(Scope::namespace)
            .filter_map(|ns| {
                let at = plans.get(&ns)?.at?;
                (at.elapsed() >= self.max_staleness).then_some((ns, at))
            })
            .collect()
    }

    /// Waits, `wait` at most, for the refreshes a read of `behind` ([`Store::facts_plans_behind`], taken before it)
    /// left under way; whether a later plan of any is held now, to be read without waiting. Starts none itself: every
    /// reader of a scope waits for the one refresh, so this costs the catalog nothing.
    pub async fn facts_replanned(&self, behind: &[(String, Instant)], wait: Duration) -> bool {
        let later = |ns: &str, at: &Instant| {
            let plans = self.plans.lock().unwrap();
            plans
                .get(ns)
                .and_then(|p| p.at)
                .is_some_and(|now| now > *at)
        };
        let done = async {
            loop {
                // Listening before looking, so an end between the two isn't missed.
                let ended = self.cache.replanned.notified();
                tokio::pin!(ended);
                ended.as_mut().enable();
                // Each until its later plan is held, not through the refresh after that.
                let under_way = behind.iter().any(|(ns, at)| {
                    !later(ns, at)
                        && (self.cache.refreshing.lock().unwrap()).contains(&format!("plan:{ns}"))
                });
                if !under_way {
                    return;
                }
                ended.await;
            }
        };
        let _ = tokio::time::timeout(wait, done).await;
        behind.iter().any(|(ns, at)| later(ns, at))
    }

    /// The facts table of `scope` as this server reads it now: its snapshot's sequence number, and its facts
    /// generation (the same while the table only gains files, a new one once a file it held is gone: an erasure,
    /// a forget or a compaction, by any process). An answer read from the table is the same at the same two.
    pub async fn facts_mark(&self, scope: &Scope) -> Result<(i64, u64)> {
        let (seq, files, kept_since) = self.fact_files_at(scope).await?;
        Ok((
            seq,
            query::facts_generation(&scope.namespace(), seq, files, kept_since),
        ))
    }

    /// The facts table's data files for `scope` by file key, with the sequence number of the snapshot
    /// they're from (0 for none), as one plan holds them: what a later snapshot no longer holds was
    /// rewritten away. And since which sequence number the table lost no row, as its newest rewrite records it
    /// ([`offboard::rows_kept_since`]; none while a file carries a delete file): files gone since a read at it or
    /// later were merged, not erased.
    pub async fn fact_files_at(&self, scope: &Scope) -> Result<(i64, Vec<String>, Option<i64>)> {
        let (table, tasks) = self.facts_plan(&scope.namespace()).await?;
        let seq = table
            .metadata()
            .current_snapshot()
            .map_or(0, |s| s.sequence_number());
        let kept_since = tasks
            .iter()
            .all(|t| t.deletes.is_empty())
            .then(|| offboard::rows_kept_since(&table))
            .flatten();
        Ok((seq, tasks.iter().map(file_key).collect(), kept_since))
    }

    /// Rows of each of the facts table's current data files, by file key, as its metadata counts them (before
    /// any rows a delete file drops); none if a file's count isn't recorded.
    pub async fn fact_file_rows(&self, scope: &Scope) -> Result<Option<HashMap<String, u64>>> {
        let (_, tasks) = self.facts_plan(&scope.namespace()).await?;
        Ok(tasks
            .iter()
            .map(|t| t.record_count.map(|n| (file_key(t), n)))
            .collect())
    }

    /// The facts table's current data files, by file key (path plus delete files): the set of
    /// all current keys, and the decoded rows of those not in `skip`. A file that gained row
    /// deletes gets a new key, so anything derived from its old rows reads as stale. Metadata
    /// is reused within the staleness window and decoded files are cached until they leave the
    /// current snapshot or get indexed.
    ///
    /// A held plan may name a file another process has deleted since: a rewrite (an erasure, a forget, a purge, a
    /// compaction) deletes the files it replaced at once, and this server serves its plan for up to the hard
    /// staleness limit while a newer one is read in the background. A read that meets such a file drops the plan
    /// and reads once more from a plan of the table as it is now, rather than failing every search of the scope
    /// until the background refresh lands.
    pub async fn fact_files(
        &self,
        scope: &Scope,
        skip: &HashSet<String>,
    ) -> Result<(HashSet<String>, Vec<(String, Arc<Vec<RecordBatch>>)>)> {
        match self.fact_files_once(scope, skip).await {
            Err(e) if missing_data_file(&e) => {
                let ns = scope.namespace();
                eprintln!(
                    "memstore: {ns}: a data file of the facts plan is gone ({}): planning the table again",
                    e.root_cause()
                );
                self.drop_facts_plan(&ns);
                self.fact_files_once(scope, skip).await
            }
            r => r,
        }
    }

    /// Forget the facts plan held for `ns`, so the next read plans the table as the catalog has it now. A
    /// background plan refresh under way doesn't put back the plan it started from.
    fn drop_facts_plan(&self, ns: &str) {
        *self
            .plan_generation
            .lock()
            .unwrap()
            .entry(ns.into())
            .or_default() += 1;
        self.plans.lock().unwrap().remove(ns);
    }

    /// [`Store::fact_files`], from the plan held now.
    async fn fact_files_once(
        &self,
        scope: &Scope,
        skip: &HashSet<String>,
    ) -> Result<(HashSet<String>, Vec<(String, Arc<Vec<RecordBatch>>)>)> {
        let ns = scope.namespace();
        let (table, tasks) = self.facts_plan(&ns).await?;
        let current: HashSet<String> = tasks.iter().map(file_key).collect();
        // One read of the scope's unindexed files at a time ([`GateHeld`]). A rewrite of the facts table (an
        // erasure, a compaction) makes every file new to the index, so until the index takes them over the whole
        // table is unindexed: every search, kept answer and warm that came at once used to decode all of it, each
        // its own copy, and a large org's dozen readers took gigabytes. Those that wait take the files the first
        // decoded from the cache below.
        let held = GateHeld::take(&self.tail_reads, &(ns.clone(), String::new()));
        let _reading = held.gate.clone().lock_owned().await;
        let mut cached = self
            .tail
            .lock()
            .unwrap()
            .get(&ns)
            .cloned()
            .unwrap_or_default();
        // The read cache may already hold some of these files decoded. Its batches of a file win over a copy this tail
        // read from storage itself (before the table was loaded, as right after a rewrite): the store's decoded rows
        // are of the cache's batches, which the tail's reads go over in place ([`Store::decoded_of`]), and the copy
        // would be a second one of the same file. A tail batch made from the cache's (with its quote and cite put
        // back) is the same batch ([`crate::resident::batch_id`]) and is kept, not restored again.
        if let Some(e) = self
            .cache
            .entries
            .lock()
            .unwrap()
            .get(&format!("{ns}.{FACTS}"))
        {
            let same = |a: &[RecordBatch], b: &[RecordBatch]| {
                a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|(x, y)| resident::batch_id(x) == resident::batch_id(y))
            };
            for (k, b) in &e.files {
                if !cached.get(k).is_some_and(|t| same(t, b)) {
                    cached.insert(k.clone(), b.clone());
                }
            }
        }
        let t_tail = Instant::now();
        let read_now = std::sync::atomic::AtomicUsize::new(0);
        let reads = tasks
            .into_iter()
            .map(|t| (file_key(&t), t))
            .filter(|(k, _)| !skip.contains(k))
            .map(|(k, task)| {
                let hit = cached.get(&k).cloned();
                let table = &table;
                let read_now = &read_now;
                async move {
                    if let Some(b) = hit {
                        return Ok::<_, anyhow::Error>((k, b));
                    }
                    read_now.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok((k, Arc::new(read_task(table, task).await?)))
                }
            });
        // A file the cache keeps without its quote and cite ([`fact_rows`]) handed out with them: the index's build
        // and the searches of the unindexed tail read its columns in place.
        let tail: Vec<(String, Arc<Vec<RecordBatch>>)> = futures::future::try_join_all(reads)
            .await?
            .into_iter()
            .map(|(k, b)| (k, fact_rows::restored(&b)))
            .collect();
        // Unindexed files read from storage: how many, and how long, when it was slow.
        let read_now = read_now.into_inner();
        if t_tail.elapsed() > Duration::from_secs(1) {
            eprintln!(
                "memstore: slow tail of {ns}: {} ms reading {read_now} of {} unindexed files",
                t_tail.elapsed().as_millis(),
                tail.len()
            );
        }
        self.tail
            .lock()
            .unwrap()
            .insert(ns, tail.iter().cloned().collect());
        Ok((current, tail))
    }

    /// The episodes table's current data files, by file key (path plus delete files), decoded.
    pub async fn episode_files(
        &self,
        scope: &Scope,
    ) -> Result<HashMap<String, Arc<Vec<RecordBatch>>>> {
        let ns = scope.namespace();
        self.rows(&ns, EPISODES).await?;
        Ok(self
            .cache
            .entries
            .lock()
            .unwrap()
            .get(&format!("{ns}.{EPISODES}"))
            .map(|e| e.files.clone())
            .unwrap_or_default())
    }

    /// Bodies of these episodes, read concurrently; an unreadable body is left out.
    pub async fn episode_bodies(
        &self,
        scope: &Scope,
        ids: Vec<String>,
    ) -> Result<HashMap<String, Vec<u8>>> {
        let table = self.rows(&scope.namespace(), EPISODES).await?.table;
        let reads = ids.into_iter().map(|id| {
            let (io, path) = (table.file_io().clone(), body_path(&table, &id));
            async move {
                let body =
                    with_retries(|| async { Ok(io.new_input(path.clone())?.read().await?) }).await;
                (id, body.ok().map(|b| b.to_vec()))
            }
        });
        Ok(futures::stream::iter(reads)
            .buffer_unordered(64)
            .filter_map(|(id, b)| async move { b.map(|b| (id, b)) })
            .collect()
            .await)
    }

    /// The body of episode `id` as storage holds it. None only where there is none: one that can't be read now is an error.
    pub async fn stored_body(&self, scope: &Scope, id: &str) -> Result<Option<Vec<u8>>> {
        let table = self.rows(&scope.namespace(), EPISODES).await?.table;
        let (io, path) = (table.file_io(), body_path(&table, id));
        with_retries(|| async {
            if !io.exists(&path).await? {
                return Ok(None);
            }
            Ok(Some(io.new_input(path.clone())?.read().await?.to_vec()))
        })
        .await
    }

    /// [`Store::episode_bodies`] as a stream, in the order of `ids`, at most `at_once` read at a time: for a caller
    /// that keeps only part of each body and stops when it has enough (dropping the stream stops the reads under
    /// way), so what it holds is bounded by what it keeps, not by how many it asked for. An unreadable body is None.
    pub async fn episode_body_stream(
        &self,
        scope: &Scope,
        ids: Vec<String>,
        at_once: usize,
    ) -> Result<impl futures::Stream<Item = (String, Option<Vec<u8>>)> + Send + 'static> {
        let table = self.rows(&scope.namespace(), EPISODES).await?.table;
        let io = table.file_io().clone();
        let paths: Vec<(String, String)> = ids
            .into_iter()
            .map(|id| {
                let path = body_path(&table, &id);
                (id, path)
            })
            .collect();
        Ok(futures::stream::iter(paths)
            .map(move |(id, path)| {
                let io = io.clone();
                async move {
                    let body =
                        with_retries(|| async { Ok(io.new_input(path.clone())?.read().await?) })
                            .await;
                    (id, body.ok().map(|b| b.to_vec()))
                }
            })
            .buffered(at_once.max(1)))
    }

    /// An episode's body, if it is committed on main and the principal may see it.
    pub async fn episode_body(
        &self,
        scope: &Scope,
        who: &Principal,
        episode_id: &str,
    ) -> Result<Option<Vec<u8>>> {
        // The cached visibility state holds main's committed episode ACLs; rebuilding them here
        // per call cost ~20 ms on a 14k-episode scope, up to 8 times per search with snippets.
        self.pin(scope, MAIN)
            .await?
            .episode_body(self, who, episode_id)
            .await
    }

    /// When each of `ids` happened (its `occurred_at`), for those committed on main. Only the rows of these ids are
    /// decoded.
    pub async fn episode_times(
        &self,
        scope: &Scope,
        ids: &[String],
    ) -> Result<HashMap<String, i64>> {
        let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut out = HashMap::new();
        if wanted.is_empty() {
            return Ok(out);
        }
        let ns = scope.namespace();
        let vis = self.visibility(scope, MAIN).await?;
        for b in self.rows(&ns, EPISODES).await?.rows.iter() {
            let id = b
                .column_by_name("episode_id")
                .expect("episode_id")
                .as_string::<i32>();
            let rows: Vec<usize> = (0..id.len())
                .filter(|&i| wanted.contains(id.value(i)))
                .collect();
            if rows.is_empty() {
                continue;
            }
            let commit = strings(b, "commit_id");
            let at = timestamps(b, "occurred_at");
            for i in rows {
                if vis.committed.contains(&commit[i]) {
                    out.insert(id.value(i).to_string(), at[i].unwrap_or_default());
                }
            }
        }
        Ok(out)
    }

    /// The fact `fact_id` as `who` reads it on main, ended or not; None when there is none or they may not
    /// read it. A closure from them must name a fact they can see.
    pub async fn fact_seen(
        &self,
        scope: &Scope,
        who: &Principal,
        fact_id: &FactId,
    ) -> Result<Option<Fact>> {
        let ns = scope.namespace();
        self.invalidate(&ns, FACTS);
        let (vis, facts) = tokio::try_join!(self.visibility(scope, MAIN), self.rows(&ns, FACTS))?;
        Ok(facts
            .rows
            .iter()
            .flat_map(|b| decode_facts(b, "source_episodes"))
            .find(|(c, f)| f.fact_id == *fact_id && vis.allows(c, f, who, None))
            .map(|(_, f)| vis.annotate(f, who)))
    }

    /// The facts of `ids` that `who` may read on main, by id, in one pass over the facts as cached: a lookup
    /// never empties the cache other reads depend on, so a fact committed a moment ago may not be found yet.
    pub async fn facts_seen(
        &self,
        scope: &Scope,
        who: &Principal,
        ids: &BTreeSet<FactId>,
    ) -> Result<HashMap<FactId, Fact>> {
        let ns = scope.namespace();
        let (vis, facts) = tokio::try_join!(self.visibility(scope, MAIN), self.rows(&ns, FACTS))?;
        Ok(facts
            .rows
            .iter()
            .flat_map(|b| decode_facts(b, "source_episodes"))
            .filter(|(c, f)| ids.contains(&f.fact_id) && vis.allows(c, f, who, None))
            .map(|(_, f)| (f.fact_id.clone(), vis.annotate(f, who)))
            .collect())
    }

    /// What `who` reads now on main that says what each of `facts` does ([`Fact::says_same`]), and what else its
    /// entity's predicate holds, found by the search index and in the files it doesn't hold yet, never by a read of
    /// every fact (one committed a moment ago on another server may not be found yet). Never a fact they may not
    /// read, nor one ended or forgotten.
    pub async fn standing_facts(
        &self,
        scope: &Scope,
        who: &Principal,
        facts: &[Fact],
    ) -> Result<Vec<Standing>> {
        let mut by: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
        for (i, f) in facts.iter().enumerate() {
            by.entry((&f.entity, &f.predicate)).or_default().push(i);
        }
        let keys: BTreeSet<String> = by
            .keys()
            .map(|(e, p)| search::Key::Entity(e, p).text())
            .collect();
        let filter = search::Filter::In(
            search::Col::EKey,
            keys.into_iter().map(search::Lit::Str).collect(),
        );
        let (ledger, vis, rows) = tokio::try_join!(
            self.rows(SYSTEM_NS, LEDGER),
            self.visibility(scope, MAIN),
            search::scan(self, scope, &filter, false)
        )?;
        let found: Vec<(String, Fact)> = rows
            .into_iter()
            .filter(|(c, f)| vis.allows(c, f, who, None))
            .map(|(c, f)| (c, vis.annotate(f, who)))
            .filter(|(_, f)| f.valid_to.is_none())
            .collect();
        let big = ledger.rows.iter().map(RecordBatch::num_rows).sum::<usize>() >= running::CPU_ROWS;
        running::cpu(big && !found.is_empty(), || {
            let commits: HashSet<&str> = found.iter().map(|(c, _)| c.as_str()).collect();
            let mut actor_of: HashMap<&str, &str> = HashMap::new();
            for b in ledger.rows.iter().filter(|_| !commits.is_empty()) {
                let (commit, actor) = (string_column(b, "commit_id"), string_column(b, "actor"));
                for i in 0..b.num_rows() {
                    if commits.contains(commit.value(i)) {
                        actor_of.insert(commit.value(i), actor.value(i));
                    }
                }
            }
            let mut out = vec![Standing::default(); facts.len()];
            for (commit, f) in &found {
                for &i in &by[&(f.entity.as_str(), f.predicate.as_str())] {
                    if facts[i].says_same(f) {
                        let author = actor_of.get(commit.as_str()).map(|a| a.to_string());
                        out[i].same.push((f.clone(), author));
                    }
                    if facts[i].value != f.value {
                        out[i].other_from = out[i].other_from.max(Some(f.valid_from));
                    }
                }
            }
            Ok(out)
        })
    }

    /// The facts on main `who` may read that cite an episode from `user`: one they wrote (a remembered note, their
    /// own learned advice: what forgetting them erases) or one of `also` (their conversations' transcripts),
    /// newest first, at most `limit`, and whether there were more. Studio's "by person" filter (`/admin {op:
    /// "user_facts"}`): one pass over the episodes and the facts as cached, only when asked, so nothing is kept
    /// per episode for it.
    pub async fn facts_from(
        &self,
        scope: &Scope,
        who: &Principal,
        user: &str,
        also: &HashSet<String>,
        limit: usize,
    ) -> Result<(Vec<Fact>, bool)> {
        let ns = scope.namespace();
        let (vis, episodes, facts) = tokio::try_join!(
            self.visibility(scope, MAIN),
            self.rows(&ns, EPISODES),
            self.rows(&ns, FACTS)
        )?;
        let mine = format!(
            "{PERSONAL_ADVICE_SOURCE}{}",
            auth::acl::norm_id(user.trim())
        );
        let mut from: HashSet<String> = also.clone();
        for b in episodes.rows.iter() {
            let (commit, id, source) = (
                strings(b, "commit_id"),
                strings(b, "episode_id"),
                strings(b, "source"),
            );
            for i in 0..b.num_rows() {
                if vis.committed.contains(&commit[i])
                    && (remembered_by(&source[i], user) || source[i] == mine)
                {
                    from.insert(id[i].clone());
                }
            }
        }
        let mut out: Vec<Fact> = facts
            .rows
            .iter()
            .flat_map(|b| decode_facts(b, "source_episodes"))
            .filter(|(c, f)| {
                f.source_episodes.iter().any(|e| from.contains(e.as_str()))
                    && vis.allows(c, f, who, None)
            })
            .map(|(_, f)| vis.annotate(f, who))
            .collect();
        out.sort_by(|a, b| {
            b.valid_from
                .cmp(&a.valid_from)
                .then(a.fact_id.cmp(&b.fact_id))
        });
        out.dedup_by(|a, b| a.fact_id == b.fact_id);
        let more = out.len() > limit;
        out.truncate(limit);
        Ok((out, more))
    }

    /// Who wrote each committed fact of `scope` on main: the actor of the commit that added it (`extract:<model>`
    /// for the engine's extraction, the caller for `/facts`, an import's name for an import).
    pub async fn fact_authors(&self, scope: &Scope) -> Result<HashMap<FactId, String>> {
        let ns = scope.namespace();
        let (snap, vis, facts) = tokio::try_join!(
            self.ledger_now(),
            self.visibility(scope, MAIN),
            self.rows(&ns, FACTS)
        )?;
        // A pass over the whole ledger and every fact: off the async workers on a large scope.
        let big = facts.rows.iter().map(RecordBatch::num_rows).sum::<usize>() >= running::CPU_ROWS;
        Ok(running::cpu(big, || {
            Self::fact_authors_here(&ns, &snap.rows, &vis, &facts.rows)
        }))
    }

    /// [`Store::fact_authors`]' pass over the ledger's rows and the facts, on this thread.
    fn fact_authors_here(
        ns: &str,
        ledger: &[RecordBatch],
        vis: &Vis,
        facts: &[RecordBatch],
    ) -> HashMap<FactId, String> {
        let mut actor_of: HashMap<String, String> = HashMap::new();
        for b in ledger.iter() {
            let (commit, actor, sc) = (
                strings(b, "commit_id"),
                strings(b, "actor"),
                strings(b, "scope"),
            );
            for i in 0..b.num_rows() {
                if sc[i] == ns {
                    actor_of.insert(commit[i].clone(), actor[i].clone());
                }
            }
        }
        let mut out = HashMap::new();
        for b in facts.iter() {
            let (commit, id) = (strings(b, "commit_id"), fact_ids(b, "fact_id"));
            for i in 0..b.num_rows() {
                if vis.committed.contains(&commit[i])
                    && let Some(a) = actor_of.get(&commit[i])
                {
                    out.insert(id[i].clone(), a.clone());
                }
            }
        }
        out
    }

    /// Who last changed each of `ids` in `scope` on main: the actor of the commit of its newest committed row (the
    /// writer of its current ACL, an ACL change being a new row). An id with no committed row is left out.
    pub async fn episode_changers(
        &self,
        scope: &Scope,
        ids: &HashSet<String>,
    ) -> Result<HashMap<String, String>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ns = scope.namespace();
        let (snap, vis, eps) = tokio::try_join!(
            self.ledger_now(),
            self.visibility(scope, MAIN),
            self.rows(&ns, EPISODES)
        )?;
        let mut commits: HashMap<String, (String, i64)> = HashMap::new();
        for b in snap.rows.iter() {
            let (commit, actor, sc) = (
                strings(b, "commit_id"),
                strings(b, "actor"),
                strings(b, "scope"),
            );
            let at = timestamps(b, "recorded_at");
            for i in 0..b.num_rows() {
                if sc[i] == ns {
                    commits.insert(commit[i].clone(), (actor[i].clone(), at[i].unwrap_or(0)));
                }
            }
        }
        let mut newest: HashMap<String, (i64, String)> = HashMap::new();
        for b in eps.rows.iter() {
            let (commit, id) = (strings(b, "commit_id"), strings(b, "episode_id"));
            for i in 0..b.num_rows() {
                if !ids.contains(&id[i]) || !vis.committed.contains(&commit[i]) {
                    continue;
                }
                let Some((actor, at)) = commits.get(&commit[i]) else {
                    continue;
                };
                match newest.get(&id[i]) {
                    Some((seen, _)) if seen >= at => {}
                    _ => {
                        newest.insert(id[i].clone(), (*at, actor.clone()));
                    }
                }
            }
        }
        Ok(newest.into_iter().map(|(id, (_, a))| (id, a)).collect())
    }

    /// How each of `ids` last changed in `scope` on main, as the ledger last read here has it: by its newest committed
    /// row. Of one no one may read, that is who hid it, and a forget is committed as the person alone. An id with no such
    /// row is left out.
    pub async fn episodes_changed(
        &self,
        scope: &Scope,
        ids: &HashSet<&str>,
    ) -> Result<HashMap<String, Changed>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ns = scope.namespace();
        let (ledger, vis, eps) = tokio::try_join!(
            self.rows(SYSTEM_NS, LEDGER),
            self.visibility(scope, MAIN),
            self.rows(&ns, EPISODES)
        )?;
        // Each commit's rows of them, each with its source.
        let mut by_commit: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
        for b in eps.rows.iter() {
            let (commit, id, source) = (
                string_column(b, "commit_id"),
                string_column(b, "episode_id"),
                string_column(b, "source"),
            );
            for i in (0..b.num_rows()).filter(|&i| ids.contains(id.value(i))) {
                if vis.committed.contains(commit.value(i)) {
                    by_commit
                        .entry(commit.value(i))
                        .or_default()
                        .push((id.value(i), source.value(i)));
                }
            }
        }
        let mut newest: HashMap<String, Changed> = HashMap::new();
        for b in ledger.rows.iter() {
            let (commit, sc) = (string_column(b, "commit_id"), string_column(b, "scope"));
            let actor = string_column(b, "actor");
            let at = timestamps(b, "recorded_at");
            for i in (0..b.num_rows()).filter(|&i| sc.value(i) == ns) {
                let (Some(of), Some(at)) = (by_commit.get(commit.value(i)), at[i]) else {
                    continue;
                };
                for (id, source) in of {
                    if newest.get(*id).is_none_or(|c| c.at < at) {
                        let changed = Changed {
                            actor: actor.value(i).to_string(),
                            source: source.to_string(),
                            at,
                        };
                        newest.insert(id.to_string(), changed);
                    }
                }
            }
        }
        Ok(newest)
    }

    /// Episodes whose committed rows come from more than one source, each with its rows (source, ACL,
    /// recorded at), oldest first. Before remembered notes hashed their author into the id, the same text
    /// remembered by someone else (or already in memory from elsewhere) became a new row of the same
    /// episode, and the newest row's ACL wins: such an episode may now be readable more widely than its
    /// first writer chose. `memstore check collisions` lists them for an operator to re-ACL.
    pub async fn shared_episodes(
        &self,
        scope: &Scope,
    ) -> Result<Vec<(String, Vec<(String, Vec<String>, i64)>)>> {
        let ns = scope.namespace();
        self.invalidate(&ns, LEDGER);
        self.invalidate(&ns, EPISODES);
        let vis = self.visibility(scope, MAIN).await?;
        let mut rows: BTreeMap<String, Vec<(String, Vec<String>, i64)>> = BTreeMap::new();
        for b in self.rows(&ns, EPISODES).await?.rows.iter() {
            let (commit, id, source, acl) = (
                strings(b, "commit_id"),
                strings(b, "episode_id"),
                strings(b, "source"),
                strings(b, "acl"),
            );
            let at = timestamps(b, "recorded_at");
            for i in 0..b.num_rows() {
                if vis.committed.contains(&commit[i]) {
                    rows.entry(id[i].clone()).or_default().push((
                        source[i].clone(),
                        split_list(&acl[i]),
                        at[i].unwrap_or_default(),
                    ));
                }
            }
        }
        Ok(rows
            .into_iter()
            .filter(|(_, r)| r.iter().any(|x| x.0 != r[0].0))
            .map(|(id, mut r)| {
                r.sort_by_key(|x| x.2);
                (id, r)
            })
            .collect())
    }

    /// Forget an episode its author wants gone: its ACL becomes [`FORGOTTEN`], an entry nobody holds, so
    /// no one reads it or the facts that cite it from the next read on (as a source's ACL change does).
    /// Nothing is deleted yet: the ledger keeps the change, and an operator can restore the episode with
    /// [`Store::change_acl`] until a purge erases its text ([`offboard::forgotten`]), not after. Only an episode every committed row of which has a source `is_author` accepts
    /// (the source records who wrote it) is forgotten: one row from anyone else and it is not. Any other, or
    /// none, is `false`, so a caller learns nothing of others'.
    pub async fn forget(
        &self,
        scope: &Scope,
        actor: &str,
        episode_id: &str,
        is_author: impl Fn(&str) -> bool + Sync,
    ) -> Result<bool> {
        Ok(self
            .forget_with(scope, actor, episode_id, &is_author, &[])
            .await?
            .is_some())
    }

    /// [`Store::forget`] of `episode_id`, and with it each of `also` (other versions of the same thing, records of
    /// it) whose own `is_author` accepts every committed row of it, in the same commit: one owner check and one
    /// ledger append for all of them, not one each. Only when `episode_id` itself is forgotten: else `None`, and
    /// nothing is. For each of `also`, whether it was forgotten.
    pub async fn forget_with(
        &self,
        scope: &Scope,
        actor: &str,
        episode_id: &str,
        is_author: &IsAuthor<'_>,
        also: &[(String, &IsAuthor<'_>)],
    ) -> Result<Option<Vec<bool>>> {
        let _losing = Losing::of(scope.namespace());
        let ns = scope.namespace();
        self.invalidate(SYSTEM_NS, LEDGER);
        self.invalidate(&ns, EPISODES);
        let vis = self.visibility(scope, MAIN).await?;
        // Each id's committed rows, and whether its author predicate accepts every one.
        let mut wanted: HashMap<&str, (&IsAuthor<'_>, usize, bool)> = HashMap::new();
        for (id, f) in also {
            wanted.entry(id.as_str()).or_insert((*f, 0, true));
        }
        wanted.insert(episode_id, (is_author, 0, true));
        for b in self.rows(&ns, EPISODES).await?.rows.iter() {
            let (commit, id, src) = (
                strings(b, "commit_id"),
                strings(b, "episode_id"),
                strings(b, "source"),
            );
            for i in 0..b.num_rows() {
                if let Some((f, rows, theirs)) = wanted.get_mut(id[i].as_str())
                    && vis.committed.contains(&commit[i])
                {
                    *rows += 1;
                    *theirs &= f(&src[i]);
                }
            }
        }
        let ok = |id: &str| {
            wanted
                .get(id)
                .is_some_and(|(_, rows, theirs)| *rows > 0 && *theirs)
        };
        if !ok(episode_id) {
            return Ok(None);
        }
        let flags: Vec<bool> = also
            .iter()
            .map(|(id, _)| id != episode_id && ok(id))
            .collect();
        let mut targets = vec![AclTarget::Episode(episode_id.to_string())];
        targets.extend(
            also.iter()
                .zip(&flags)
                .filter(|(_, f)| **f)
                .map(|((id, _), _)| AclTarget::Episode(id.clone())),
        );
        let no_one = [FORGOTTEN.to_string()];
        let made = self
            .change_acl_why(scope, actor, &targets, &no_one, Why::Forgot)
            .await;
        if let Err(e) = made {
            self.forgot_all_the_same(scope, &targets, e).await?;
        }
        Ok(Some(flags))
    }

    /// Whether a forget of the episodes `targets` name, whose commits failed with `e`, was made all the same, asked of
    /// the tables as they are now: a commit whose answer was lost may have landed, as may the first of several. Its
    /// failure where none of it was, and [`NotFinished`] where only some was, or where that can't be told.
    async fn forgot_all_the_same(
        &self,
        scope: &Scope,
        targets: &[AclTarget],
        e: anyhow::Error,
    ) -> Result<()> {
        let read = async {
            self.side_rows_now(SYSTEM_NS, LEDGER).await?;
            self.side_rows_now(&scope.namespace(), EPISODES).await?;
            request_wrote_to(scope);
            self.visibility(scope, MAIN).await
        };
        let vis = match read.await {
            Ok(vis) => vis,
            Err(unread) => {
                eprintln!("forget in {scope}: not known whether it was made: {e:#}; {unread:#}");
                return Err(NotFinished::unknown().into());
            }
        };
        let gone = |t: &&AclTarget| matches!(t, AclTarget::Episode(id) if vis.is_forgotten(id));
        match targets.iter().filter(gone).count() {
            n if n == targets.len() => {
                eprintln!("forget in {scope}: made, though its commit failed: {e:#}");
                Ok(())
            }
            0 if may_have_landed(&e) => {
                eprintln!("forget in {scope}: not known whether it was made: {e:#}");
                Err(NotFinished::unknown().into())
            }
            0 => Err(e),
            n => {
                eprintln!("forget in {scope}: {n} of {} made: {e:#}", targets.len());
                Err(NotFinished::some().into())
            }
        }
    }

    /// The version of document `key` that `who` sees on main at `at` (microseconds since the epoch;
    /// `None` is now): the newest version they may read that occurred by then, as (episode id,
    /// occurred_at, body). `None` when they may read no version from by then.
    pub async fn document(
        &self,
        scope: &Scope,
        who: &Principal,
        key: &str,
        at: Option<i64>,
    ) -> Result<Option<(String, i64, Vec<u8>)>> {
        self.pin(scope, MAIN)
            .await?
            .document(self, who, key, at)
            .await
    }

    /// The keys of the documents under `prefix` that `who` sees a version of on main at `at`, sorted.
    pub async fn documents(
        &self,
        scope: &Scope,
        who: &Principal,
        prefix: &str,
        at: Option<i64>,
    ) -> Result<Vec<String>> {
        Ok(self.pin(scope, MAIN).await?.documents(who, prefix, at))
    }

    /// Of `ids`, each one a newer version only superseded ([`Vis::superseded`]: not deleted, forgotten or aged out
    /// since), as its newest committed row on main has it (no body), read fresh: what writing it again brings back
    /// as it was. Others are left out.
    pub async fn superseded_episodes(
        &self,
        scope: &Scope,
        ids: &HashSet<String>,
    ) -> Result<HashMap<String, Episode>> {
        let ns = scope.namespace();
        self.invalidate(&ns, EPISODES);
        let vis = self.fresh_visibility(scope, MAIN).await?;
        let wanted: HashSet<&String> = ids
            .iter()
            .filter(|id| vis.superseded().contains_key(*id))
            .collect();
        let mut newest: HashMap<String, Episode> = HashMap::new();
        let rows = self.rows(&ns, EPISODES).await?.rows;
        for b in rows.iter() {
            let (commit, id) = (strings(b, "commit_id"), strings(b, "episode_id"));
            let rows: Vec<usize> = (0..b.num_rows())
                .filter(|i| wanted.contains(&id[*i]) && vis.committed.contains(&commit[*i]))
                .collect();
            if rows.is_empty() {
                continue;
            }
            let (source, have) = (strings(b, "source"), strings(b, "acl"));
            let (at, occurred) = (timestamps(b, "recorded_at"), timestamps(b, "occurred_at"));
            let (about, indexed, document, conversation) = (
                optional_strings(b, "about"),
                optional_bools(b, "index_text"),
                optional_strings(b, "document"),
                optional_strings(b, "conversation"),
            );
            for i in rows {
                let at = at[i].unwrap_or(i64::MIN);
                if newest
                    .get(&id[i])
                    .is_some_and(|e| e.recorded_at.unwrap_or(i64::MIN) >= at)
                {
                    continue;
                }
                newest.insert(
                    id[i].clone(),
                    Episode {
                        episode_id: id[i].clone(),
                        source: source[i].clone(),
                        occurred_at: occurred[i].unwrap_or_default(),
                        acl: split_list(&have[i]),
                        about: about[i].as_deref().map(split_list).unwrap_or_default(),
                        index_text: indexed[i].unwrap_or(true),
                        body: vec![],
                        recorded_at: Some(at),
                        document: document[i].clone(),
                        conversation: conversation[i].clone(),
                    },
                );
            }
        }
        Ok(naming_conversations(newest, &rows, &vis))
    }

    /// Each committed, unretracted episode's newest row on main (its current source, time, subjects and
    /// ACL; no body), read fresh: a change sent right after another must see it, or it could skip an
    /// episode that needs it. An older row that matches a target must not stand in for a newer one
    /// that doesn't, so targets are matched against these.
    ///
    /// Built off the async workers ([`crate::cpu::run`]): a large scope's episodes take seconds to go over, and a
    /// delete (`forget_source`) reads them first.
    pub async fn current_episodes(&self, scope: &Scope) -> Result<HashMap<String, Episode>> {
        let vis = self.fresh_visibility(scope, MAIN).await?;
        let rows = self.rows(&scope.namespace(), EPISODES).await?.rows;
        Ok(crate::cpu::run(move || newest_episodes(&rows, &vis)).await)
    }

    /// [`Store::current_episodes`] as `vis` sees them, from the episodes table as this store holds it (refreshed
    /// behind the read like any other, not read again first): for a page that lists them, with
    /// [`Store::lagging_visibility`]. Never for a change matched against them.
    pub async fn current_episodes_seen(
        &self,
        scope: &Scope,
        vis: &Vis,
    ) -> Result<HashMap<String, Episode>> {
        let rows = self.rows(&scope.namespace(), EPISODES).await?.rows;
        Ok(newest_episodes(&rows, vis))
    }

    /// [`Store::current_episodes_seen`], only those whose newest version `keep` keeps (by its source and document):
    /// the same episodes it gives, each as it gives it, with only their rows decoded. Each row is first looked at
    /// in place, its source and document only; then every row of an episode one of them names is read as
    /// [`Store::current_episodes_seen`] reads it, whichever version `keep` kept. A page after a few kinds of episode
    /// (the dream's records) in a scope of hundreds of thousands decoded every one, then dropped nearly all.
    pub async fn current_episodes_seen_where(
        &self,
        scope: &Scope,
        vis: &Vis,
        keep: impl Fn(&str, Option<&str>) -> bool,
    ) -> Result<HashMap<String, Episode>> {
        let snap = self.rows(&scope.namespace(), EPISODES).await?;
        let column = text_of;
        let mut wanted: HashSet<String> = HashSet::new();
        for b in snap.rows.iter() {
            let (Some(id), Some(source)) = (column(b, "episode_id"), column(b, "source")) else {
                continue;
            };
            let document = column(b, "document");
            for i in 0..b.num_rows() {
                let doc = document
                    .as_ref()
                    .and_then(|d| (!d.is_null(i)).then(|| d.value(i)));
                if keep(source.value(i), doc) && !wanted.contains(id.value(i)) {
                    wanted.insert(id.value(i).to_string());
                }
            }
        }
        let mut newest: HashMap<String, (i64, Episode)> = HashMap::new();
        for b in snap.rows.iter() {
            let Some(ids) = column(b, "episode_id") else {
                continue;
            };
            let rows: Vec<usize> = (0..b.num_rows())
                .filter(|i| wanted.contains(ids.value(*i)))
                .collect();
            if rows.is_empty() {
                continue;
            }
            let (commit, id, source, have) = (
                strings(b, "commit_id"),
                strings(b, "episode_id"),
                strings(b, "source"),
                strings(b, "acl"),
            );
            let (at, occurred) = (timestamps(b, "recorded_at"), timestamps(b, "occurred_at"));
            let (about, indexed, document, conversation) = (
                optional_strings(b, "about"),
                optional_bools(b, "index_text"),
                optional_strings(b, "document"),
                optional_strings(b, "conversation"),
            );
            for i in rows {
                let at = at[i].unwrap_or(i64::MIN);
                if !vis.committed.contains(&commit[i]) || vis.is_retracted(&id[i]) {
                    continue;
                }
                let row = Episode {
                    episode_id: id[i].clone(),
                    source: source[i].clone(),
                    occurred_at: occurred[i].unwrap_or_default(),
                    acl: split_list(&have[i]),
                    about: about[i].as_deref().map(split_list).unwrap_or_default(),
                    index_text: indexed[i].unwrap_or(true),
                    body: vec![],
                    recorded_at: Some(at),
                    document: document[i].clone(),
                    conversation: conversation[i].clone(),
                };
                match newest.get_mut(&id[i]) {
                    Some((seen, _)) if *seen > at => {}
                    Some((seen, have)) if *seen == at => {
                        for a in row.acl {
                            if !have.acl.contains(&a) {
                                have.acl.push(a);
                            }
                        }
                    }
                    _ => {
                        newest.insert(id[i].clone(), (at, row));
                    }
                }
            }
        }
        let newest = (newest.into_iter())
            .map(|(id, (_, e))| (id, e))
            .filter(|(_, e)| keep(&e.source, e.document.as_deref()))
            .collect();
        Ok(naming_conversations(newest, &snap.rows, vis))
    }

    /// What of `held` (stored episodes under a new ACL, refused as letting others read what an entity's owners
    /// must approve first, `governance::private_episodes`) takes readers away, now: each one's current readers
    /// the new ACL drops lose it at once (under [`FORGOTTEN`] when none stay), and only the widening waits.
    pub async fn revoke_held(&self, scope: &Scope, actor: &str, held: &[Episode]) -> Result<()> {
        let _losing = Losing::of(scope.namespace());
        let current = self.current_episodes(scope).await?;
        let norm = |acl: &[String]| -> BTreeSet<String> {
            acl.iter()
                .map(|a| auth::norm_entry(a))
                .filter(|a| a != FORGOTTEN)
                .collect()
        };
        let mut narrowed = Vec::new();
        for e in held {
            let Some(now) = current.get(&e.episode_id) else {
                continue;
            };
            let (had, want) = (norm(&now.acl), norm(&e.acl));
            let kept: Vec<String> = had.intersection(&want).cloned().collect();
            if kept.len() == had.len() {
                continue;
            }
            narrowed.push(Episode {
                acl: match kept.is_empty() {
                    true => vec![FORGOTTEN.to_string()],
                    false => kept,
                },
                // Ranks past the row it narrows, as `change_acl_all`'s do.
                recorded_at: Some(now_micros().max(now.recorded_at.unwrap_or(i64::MIN) + 1)),
                ..e.clone()
            });
        }
        if !narrowed.is_empty() {
            self.commit_why(scope, actor, &narrowed, Why::Held).await?;
        }
        Ok(())
    }

    /// The source changed who may read some episodes (a Slack channel went private, a CRM record was
    /// reassigned): commit the new ACL for every committed episode `target` names, keeping each one's
    /// text, source, time and subjects. The newest ACL wins, so readers the new ACL leaves out lose the
    /// episodes (and the facts that cite them) on their next read. Returns how many episodes changed;
    /// episodes already carrying exactly this ACL are left alone, so replaying a feed is harmless.
    pub async fn change_acl(
        &self,
        scope: &Scope,
        actor: &str,
        target: &AclTarget,
        acl: &[String],
    ) -> Result<usize> {
        self.change_acl_all(scope, actor, std::slice::from_ref(target), acl)
            .await
    }

    /// [`Store::change_acl`] for several targets at once: every episode any of them names, read once and
    /// committed together (a commit per 500 episodes), not a commit per target. A dream releasing hundreds of
    /// records at once spent seconds on each.
    pub async fn change_acl_all(
        &self,
        scope: &Scope,
        actor: &str,
        targets: &[AclTarget],
        acl: &[String],
    ) -> Result<usize> {
        self.change_acl_why(scope, actor, targets, acl, Why::Unsaid)
            .await
    }

    /// [`Store::change_acl_all`], its commits saying `why`.
    async fn change_acl_why(
        &self,
        scope: &Scope,
        actor: &str,
        targets: &[AclTarget],
        acl: &[String],
        why: Why,
    ) -> Result<usize> {
        // Counted once the revoke below ends too, as it was when both ran under one guard.
        let _losing = Losing::of(scope.namespace());
        let (changed, held) = self
            .change_acl_where(scope, actor, targets, acl, &|_| true, why)
            .await?;
        if !held.is_empty() {
            self.revoke_held(scope, actor, &held).await?;
            eprintln!(
                "ACL change in {scope} by {actor}: {changed} episodes changed, {} wait for their facts' owners: {}",
                held.len(),
                held.iter()
                    .map(|e| e.episode_id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            return Err(
                anyhow::Error::new(governance::OwnerApprovalRequired).context(format!(
                    "{} episodes changed, {} left as they were",
                    changed,
                    held.len()
                )),
            );
        }
        Ok(changed)
    }

    /// [`Store::change_acl_all`], short of taking anything away from the episodes that wait for their facts'
    /// owners: those are left exactly as they were and returned (under the new ACL, as [`Store::revoke_held`] takes
    /// them), with how many changed. Only for a caller that knows no one reads them now (a record under an entry no
    /// reader holds), so that there is no reader to take them from; any other caller revokes what it narrows.
    pub async fn change_acl_or_hold(
        &self,
        scope: &Scope,
        actor: &str,
        targets: &[AclTarget],
        acl: &[String],
    ) -> Result<(usize, Vec<Episode>)> {
        let _losing = Losing::of(scope.namespace());
        self.change_acl_where(scope, actor, targets, acl, &|_| true, Why::Unsaid)
            .await
    }

    /// Gives many episodes an ACL each in one commit, with a new episode for each that says who made the change (a
    /// review of it), so that no reader ever finds a change without its record, nor the record without the change. Only
    /// those whose ACL is still what the caller read ([`AclChange::from`]) change: any other stays as it is, its record
    /// unwritten. Nothing written meanwhile is written over: when what it changes, or the document a record is a version
    /// of, is written by another commit first, on any server, none of this lands ([`ChangedSince`]), to be read and
    /// decided again. Nor does any when what is in it is refused ([`refused_for_content`]): the caller sends fewer to tell
    /// which. The ids of those it changed. At most a commit's worth of episodes (500).
    pub async fn change_acls_recorded(
        &self,
        scope: &Scope,
        actor: &str,
        changes: &[AclChange],
    ) -> Result<Vec<String>> {
        let _losing = Losing::of(scope.namespace());
        let ns = scope.namespace();
        anyhow::ensure!(changes.len() <= 500, "more changes than one commit holds");
        {
            let mut sent = self.sent_here.lock().unwrap();
            for c in changes {
                sent.rows.remove(&(ns.clone(), c.id.clone()));
            }
        }
        let vis = self.fresh_visibility(scope, MAIN).await?;
        // Read from the catalog once the state is made, so they hold every commit it does. The rows held here may be of
        // an earlier snapshot: what a commit the state holds wrote would then be neither read nor, as the state holds
        // it, found when this one lands.
        let (rows, seen) = (self.side_rows_now(&ns, EPISODES).await?, vis.clone());
        let mut now = crate::cpu::run(move || newest_episodes(&rows, &seen)).await;
        let (mut todo, mut records) = (vec![], vec![]);
        for c in changes {
            anyhow::ensure!(!c.to.is_empty(), "an episode needs at least one ACL entry");
            let Some(e) = now.remove(&c.id).filter(|e| e.acl == c.from) else {
                continue;
            };
            let e = under(e, &c.to);
            // Its record ranks as it does: past the record of what it replaces.
            records.push(Episode {
                recorded_at: e.recorded_at,
                ..c.record.clone()
            });
            todo.push(e);
        }
        if todo.is_empty() {
            return Ok(vec![]);
        }
        let ids = todo.iter().map(|e| e.episode_id.clone()).collect();
        let table = self.rows(&ns, EPISODES).await?.table;
        let bodies = with_bodies(&table, &todo).await;
        let mut eps = bodies.map_err(|e| match retry::is_swept(&e) {
            true => e.context(Unwritable),
            false => e,
        })?;
        eps.extend(records);
        validate_write(&eps, &[]).context(Unwritable)?;
        let arrived = Some(Arrival(Since::Unchanged(vis)));
        self.commit_shared_full(
            scope,
            MAIN,
            actor,
            eps.into(),
            &[],
            &[],
            &[],
            None,
            false,
            arrived,
            Why::Unsaid,
        )
        .await?;
        Ok(ids)
    }

    /// Takes the records of the engine's queues ([`ENGINE_QUEUES`]) that `targets` name off their queue once done:
    /// each is given to no one ([`FORGOTTEN`]), as [`Store::change_acl_all`] gives an episode, and leaves the
    /// documents the engine lists. No reader held an entry of its ACL, so no loss is counted, here or by a build
    /// ([`Vis::lost_since`]). An episode a target names that isn't such a record (one a reader may read, though
    /// its key is under a queue's) is left as it is: taking it from its readers is a loss, made only through
    /// [`Store::change_acl_all`]. How many were taken off.
    pub async fn settle_queued(
        &self,
        scope: &Scope,
        actor: &str,
        targets: &[AclTarget],
    ) -> Result<usize> {
        let queued = |e: &Episode| queued_record(e.document.as_deref(), &e.acl);
        let (changed, held) = self
            .change_acl_where(
                scope,
                actor,
                targets,
                &[FORGOTTEN.to_string()],
                &queued,
                Why::Unsaid,
            )
            .await?;
        // Given to no one, nothing waits for an owner's approval: one that did is no queued record.
        anyhow::ensure!(
            held.is_empty(),
            "{} queued records of {scope} wait for an owner",
            held.len()
        );
        Ok(changed)
    }

    /// [`Store::change_acl_or_hold`] of the episodes `targets` name that `keep` passes (as they are now), counting
    /// no loss: the caller counts the loss of what it takes away ([`Losing`]), or takes away nothing a reader
    /// reads ([`Store::settle_queued`]).
    async fn change_acl_where(
        &self,
        scope: &Scope,
        actor: &str,
        targets: &[AclTarget],
        acl: &[String],
        keep: &(dyn Fn(&Episode) -> bool + Sync),
        why: Why,
    ) -> Result<(usize, Vec<Episode>)> {
        // What this store wrote lately and this change may take away is no longer held as written here
        // ([`SentHere`]): the episodes it names, or, naming a source, all of the scope's.
        {
            let ns = scope.namespace();
            let mut sent = self.sent_here.lock().unwrap();
            for t in targets {
                match t {
                    AclTarget::Episode(id) => {
                        sent.rows.remove(&(ns.clone(), id.clone()));
                    }
                    _ => sent.clear(&ns),
                }
            }
        }
        anyhow::ensure!(!acl.is_empty(), "an episode needs at least one ACL entry");
        let ns = scope.namespace();
        let want: BTreeSet<String> = acl.iter().map(|a| auth::norm_entry(a)).collect();
        // Episodes named by id are looked up, not matched one target at a time: a list can name thousands.
        let ids: HashSet<&str> = targets
            .iter()
            .filter_map(|t| match t {
                AclTarget::Episode(id) => Some(id.as_str()),
                _ => None,
            })
            .collect();
        let others: Vec<&AclTarget> = targets
            .iter()
            .filter(|t| !matches!(t, AclTarget::Episode(_)))
            .collect();
        let newest = self.current_episodes(scope).await?;
        // Those whose text a purge took, by the time of their row: nothing of them can be given back.
        let mut erased: HashMap<String, Option<i64>> = HashMap::new();
        if (newest.values()).any(|e| offboard::forgotten::may_be_erased(&e.about)) {
            for b in self.rows(&ns, EPISODES).await?.rows.iter() {
                let (id, at) = (string_column(b, "episode_id"), timestamps(b, "recorded_at"));
                let of = offboard::forgotten::erased(b);
                erased.extend(of.map(|i| (id.value(i).to_string(), at[i])));
            }
        }
        let mut todo: Vec<Episode> = newest
            .into_values()
            .filter(|e| {
                ids.contains(e.episode_id.as_str())
                    || others.iter().any(|t| t.matches(&e.episode_id, &e.source))
            })
            .filter(|e| erased.get(&e.episode_id) != Some(&e.recorded_at))
            .filter(|e| keep(e))
            .filter(|e| {
                e.acl
                    .iter()
                    .map(|a| auth::norm_entry(a))
                    .collect::<BTreeSet<_>>()
                    != want
            })
            .map(|e| under(e, acl))
            .collect();
        todo.sort_by(|a, b| a.episode_id.cmp(&b.episode_id));
        let table = self.rows(&ns, EPISODES).await?.table;
        let mut changed = 0;
        let mut held: Vec<Episode> = Vec::new();
        for chunk in todo.chunks(500) {
            let eps = with_bodies(&table, chunk).await?;
            // Not `commit_on`: these are stored episodes under a new ACL, typed or not (one written before
            // every write was typed must still be re-ACL'd).
            match self.commit_why(scope, actor, &eps, why).await {
                Ok(_) => changed += eps.len(),
                // Some of them would let others read what an entity's owners must first approve
                // (`governance::private_episodes`): those wait, and the rest (a revocation among them) can't.
                Err(e) if governance::OwnerApprovalRequired::refused(&e) => {
                    for ep in eps {
                        match self
                            .commit_why(scope, actor, std::slice::from_ref(&ep), why)
                            .await
                        {
                            Ok(_) => changed += 1,
                            Err(e) if governance::OwnerApprovalRequired::refused(&e) => {
                                held.push(ep)
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok((changed, held))
    }

    /// The source deleted some records (a Slack message, a channel, a CRM record): retract what `target`
    /// names, on main, for every branch. Every episode it names is gone for every reader and at every time,
    /// and so is every fact citing it (a fact is readable only if all its episodes are). A delete naming one
    /// id or one exact source also holds for that record arriving later: a delete can overtake its record,
    /// and the same id or source arriving again is a late retry of what was deleted. A prefix holds only for
    /// what exists now: a standing delete of a whole family of sources would quietly drop every record
    /// written under it from then on, with no way back. What exists includes the versions a newer one
    /// superseded ([`Store::supersede`]): a delete holds for them for good too, as it did when superseding was
    /// for good. Returns the ids of the committed episodes it retracted (those readers saw), sorted; replaying
    /// a delete retracts nothing and writes nothing, but for a record of a session: some of it that arrived since the
    /// last delete may wait to be written, which this one takes. The rows stay in the tables until a purge rewrites
    /// them.
    pub async fn retract_episodes(
        &self,
        scope: &Scope,
        actor: &str,
        target: &AclTarget,
    ) -> Result<Vec<String>> {
        self.retract_all(scope, actor, std::slice::from_ref(target))
            .await
    }

    /// [`Store::retract_episodes`] for several targets at once, in one commit: what any of them names.
    pub async fn retract_all(
        &self,
        scope: &Scope,
        actor: &str,
        targets: &[AclTarget],
    ) -> Result<Vec<String>> {
        self.retract_rows(scope, actor, targets, Mark::Delete).await
    }

    /// A delete by source prefix that holds nothing back (`/retract`'s `"hold": false`): what `prefix` names is
    /// gone now for every reader, with every fact citing it, and a purge deletes it for good, as a delete's. Unlike
    /// a delete, the same episode written again later (a source the org removed, then added back) is current
    /// again, as a new episode is. A delete naming its id or exact source, before or after, still holds for good.
    /// Returns the ids retracted, sorted.
    pub async fn retract_released(
        &self,
        scope: &Scope,
        actor: &str,
        prefix: &str,
    ) -> Result<Vec<String>> {
        let target = AclTarget::SourcePrefix(prefix.to_string());
        self.release_all(scope, actor, std::slice::from_ref(&target))
            .await
    }

    /// [`Store::retract_released`] for several targets at once, in one commit: what any of them names now is gone
    /// for every reader, and the same episode written again later is current again.
    pub async fn release_all(
        &self,
        scope: &Scope,
        actor: &str,
        targets: &[AclTarget],
    ) -> Result<Vec<String>> {
        self.retract_rows(scope, actor, targets, Mark::Release)
            .await
    }

    /// A record's newer version replaced its other versions (`/ingest`'s `replaces_source`): retire the
    /// committed episodes `targets` name, on main, for every branch, as a delete would, with the facts only they
    /// support. Unlike a delete it isn't for good: a version retired here and written again later is current
    /// again, as a new episode is (and what it supports with it), and the next version replaces it as this one
    /// did. A delete that names it, before or after, holds for good. Returns the ids retired, sorted.
    pub async fn supersede(
        &self,
        scope: &Scope,
        actor: &str,
        targets: &[AclTarget],
    ) -> Result<Vec<String>> {
        self.retract_rows(scope, actor, targets, Mark::Supersede)
            .await
    }

    async fn retract_rows(
        &self,
        scope: &Scope,
        actor: &str,
        targets: &[AclTarget],
        mark: Mark,
    ) -> Result<Vec<String>> {
        // A delete or a release takes memory away; a newer version replacing its record (a re-sent document)
        // doesn't count, as a build of the state doesn't count it ([`Vis::lost_since`]).
        let _losing = (!matches!(mark, Mark::Supersede)).then(|| Losing::of(scope.namespace()));
        // What this store wrote lately may be taken away: none of it is held as written here ([`SentHere`]).
        self.sent_here.lock().unwrap().clear(&scope.namespace());
        // Only a delete holds back the exact id or source it names; the others write the episodes they took.
        let superseded = mark != Mark::Delete;
        let matcher = Targets::new(targets);
        let mut ids: Vec<String> = self
            .current_episodes(scope)
            .await?
            .into_values()
            .filter(|e| matcher.matches(&e.episode_id, &e.source))
            .map(|e| e.episode_id)
            .collect();
        ids.sort();
        let named = |id: &str| matcher.names(id);
        // A delete writes the exact id or source named, unless already committed (a record of a session again each
        // time, as when it was last deleted counts: [`retracted`], [`Arrival`]), then each episode matched by id: what
        // a purge removes, and what stays retracted if it is written again under another source. A supersession names
        // only the episodes it retires.
        let vis = self.visibility(scope, MAIN).await?;
        // Where a purge emptied rows, when a source was last deleted counts for what it named too ([`retracted`]).
        let emptied = match superseded || targets.iter().all(|t| !matches!(t, AclTarget::Source(_)))
        {
            true => false,
            false => (self.rows(&scope.namespace(), EPISODES).await?.rows.iter())
                .any(|b| offboard::forgotten::erased(b).next().is_some()),
        };
        let mut rows: Vec<(Option<&str>, Option<&str>)> = vec![];
        for target in targets.iter().filter(|_| !superseded) {
            match target {
                AclTarget::Episode(id) if !vis.retraction_targets.contains(&format!("id:{id}")) => {
                    rows.push((Some(id.as_str()), None))
                }
                AclTarget::Source(s)
                    if emptied
                        || session_record_source(s).is_some()
                        || !vis.retraction_targets.contains(&format!("source:{s}")) =>
                {
                    rows.push((None, Some(s.as_str())))
                }
                _ => {}
            }
        }
        for id in &ids {
            if superseded || !named(id) {
                rows.push((Some(id.as_str()), None));
            }
        }
        // A delete by prefix, or of a source's other versions, also takes the versions a newer one superseded
        // (a source's row or an id's already does): readers don't see them now, but written again they would be.
        // A delete for good also takes what one by prefix took without holding it back, which it would otherwise
        // let back.
        let released = vis.released.iter().filter(|_| mark == Mark::Delete);
        let mut dormant: Vec<&str> = vis
            .superseded
            .iter()
            .chain(released)
            .filter(|(id, source)| mark != Mark::Supersede && matcher.spans(id, source))
            .map(|(id, _)| id.as_str())
            .collect();
        dormant.sort();
        rows.extend(dormant.into_iter().map(|id| (Some(id), None)));
        if rows.is_empty() {
            return Ok(ids);
        }
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        let commit_id = uuid::Uuid::new_v4().to_string();
        let table = self.write_target(&ns, RETRACTIONS).await?;
        let n = rows.len();
        let col = |i: usize| -> ArrayRef {
            Arc::new(StringArray::from(
                rows.iter().map(|r| [r.0, r.1][i]).collect::<Vec<_>>(),
            ))
        };
        let flag = |m: Mark| {
            Arc::new(arrow_array::BooleanArray::from(vec![
                (mark == m)
                    .then_some(true);
                n
            ]))
        };
        self.append_own(
            &ns,
            RETRACTIONS,
            &table,
            vec![
                (
                    "commit_id",
                    Arc::new(StringArray::from(vec![commit_id.as_str(); n])) as ArrayRef,
                ),
                ("episode_id", col(0)),
                ("source", col(1)),
                (
                    "recorded_at",
                    ts(std::iter::repeat_n(Some(now_micros()), n)),
                ),
                ("superseded", flag(Mark::Supersede)),
                ("released", flag(Mark::Release)),
            ],
            OnConflict::Recommit,
        )
        .await?;
        self.append_ledger(&commit_id, scope, MAIN, actor, &|l: &Ledger| {
            Ok(l.heads(MAIN))
        })
        .await?;
        self.visibility(scope, MAIN).await?;
        Ok(ids)
    }

    /// When `source` was last deleted in `scope` ([`retracted`]), as this server's copy of the tables has it. None:
    /// it knows of no delete naming it.
    pub async fn source_deleted_at(&self, scope: &Scope, source: &str) -> Result<Option<i64>> {
        let rows = self.side_rows(&scope.namespace(), RETRACTIONS).await?;
        let deletes = deletes_in(&rows, |s| s == source);
        if deletes.is_empty() {
            return Ok(None);
        }
        let ledger = self.rows(SYSTEM_NS, LEDGER).await?;
        let ledger = self.ledger_at(&scope.namespace(), &ledger.rows).await;
        Ok(last_deletes(&deletes, &ledger).get(source).copied())
    }

    /// [`Store::source_deleted_at`] as the tables are now: a delete of `source` later than this one lands after what is
    /// arriving as this is asked.
    pub async fn source_deleted_now(&self, scope: &Scope, source: &str) -> Result<Option<i64>> {
        Ok(match self.arrival(scope, |s| s == source).await?.0 {
            Since::Deletes(at) => at.get(source).copied(),
            Since::Check(_) | Since::Unchanged(_) => None,
        })
    }

    /// The ledger's time of the newest commit main holds in `scope`, as this server's copy of the ledger has it: what
    /// lands on main after that is later. Not of one on another branch, whose time is past its own parents' alone. None:
    /// it knows of none.
    pub async fn newest_commit_at(&self, scope: &Scope) -> Result<Option<i64>> {
        let ledger = self.rows(SYSTEM_NS, LEDGER).await?;
        let ledger = self.ledger_at(&scope.namespace(), &ledger.rows).await;
        let main = ledger.visible(MAIN);
        let on_main = ledger.rows.iter().filter(|r| main.contains(&r.commit_id));
        Ok(on_main.map(|r| r.recorded_at).max())
    }

    /// The [`Arrival`] of what comes now under the sources `of` names, for [`Store::commit_arrived`]. To be made as it
    /// arrives, before it waits for anything.
    pub async fn arrival(&self, scope: &Scope, of: impl Fn(&str) -> bool) -> Result<Arrival> {
        let rows = self.side_rows_now(&scope.namespace(), RETRACTIONS).await?;
        let deletes = deletes_in(&rows, of);
        if deletes.is_empty() {
            return Ok(Arrival::default());
        }
        let ledger = self.ledger_now().await?;
        let ledger = self.ledger_at(&scope.namespace(), &ledger.rows).await;
        Ok(Arrival(Since::Deletes(last_deletes(&deletes, &ledger))))
    }

    /// Retract one fact by id, or withdraw every commit an extractor (an actor prefix such as
    /// `extract:anthropic/claude-sonnet-5.5@g1/schema:sales@v2`) has made so far, on main and so
    /// for every reader. A withdrawn extractor's facts and its records of what it read go with its commits, so
    /// the episodes are read again by the next extraction; its summaries go too. Returns how many facts no
    /// reader sees any more.
    pub async fn retract_facts(
        &self,
        scope: &Scope,
        actor: &str,
        fact_id: Option<&FactId>,
        actor_prefix: Option<&str>,
    ) -> Result<usize> {
        let _losing = Losing::of(scope.namespace());
        anyhow::ensure!(
            fact_id.is_some() != actor_prefix.is_some(),
            "retract one fact or one extractor"
        );
        if let Some(p) = actor_prefix {
            anyhow::ensure!(
                WITHDRAWABLE
                    .iter()
                    .any(|w| p.starts_with(w) && p.len() > w.len()),
                "only an extractor's commits are withdrawn (an actor starting extract:, backfill:, aggregate: or \
                 dream:, and more than that)"
            );
        }
        // First: a table read before its schema evolves is held stale by the write that follows.
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        let before = self.visibility(scope, MAIN).await?;
        let facts = self.rows(&ns, FACTS).await?;
        let gone = |vis: &Vis| -> usize {
            facts
                .rows
                .iter()
                .flat_map(|b| decode_facts(b, "source_episodes"))
                .filter(|(c, f)| {
                    vis.committed.contains(c) && !vis.retracted_facts.contains(&f.fact_id)
                })
                .count()
        };
        let n_before = gone(&before);
        let ids: Vec<&FactId> = fact_id.into_iter().collect();
        self.retract_writes(scope, actor, &ids, actor_prefix)
            .await?;
        let after = self.visibility(scope, MAIN).await?;
        Ok(n_before.saturating_sub(gone(&after)))
    }

    /// Retract each of `fact_ids` that a reader sees on main now, for every reader, in one commit by `actor` (as
    /// [`Store::retract_facts`] retracts one). An id main holds no fact under, or one already retracted, writes
    /// nothing: a mistyped id leaves no standing retraction behind. Says what became of each id.
    pub async fn retract_fact_ids(
        &self,
        scope: &Scope,
        actor: &str,
        fact_ids: &[FactId],
    ) -> Result<FactsRetracted> {
        let _losing = Losing::of(scope.namespace());
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        let vis = self.visibility(scope, MAIN).await?;
        let mut asked: Vec<&FactId> = fact_ids.iter().collect();
        asked.sort();
        asked.dedup();
        let facts = self.rows(&ns, FACTS).await?;
        let mut on_main: HashSet<FactId> = HashSet::new();
        for (c, f) in facts
            .rows
            .iter()
            .flat_map(|b| decode_facts(b, "source_episodes"))
        {
            if vis.committed.contains(&c) && asked.binary_search(&&f.fact_id).is_ok() {
                on_main.insert(f.fact_id);
            }
        }
        let mut done = FactsRetracted::default();
        for id in asked {
            let list = if vis.retracted_facts.contains(id) {
                &mut done.already_gone
            } else if on_main.contains(id) {
                &mut done.retracted
            } else {
                &mut done.unknown
            };
            list.push(id.clone());
        }
        if !done.retracted.is_empty() {
            let ids: Vec<&FactId> = done.retracted.iter().collect();
            self.retract_writes(scope, actor, &ids, None).await?;
            self.visibility(scope, MAIN).await?;
        }
        Ok(done)
    }

    /// Retract every fact team `team`'s lenses wrote into `scope` (its org's), those tagged for the team
    /// ([`lens_tag`]) that a reader sees on main now, for every reader, in one commit by `actor`: a team purged
    /// takes what its lenses read with it. Returns how many were retracted.
    pub async fn retract_lens(&self, scope: &Scope, team: &str, actor: &str) -> Result<usize> {
        let Some(tag) = lens_tag(team) else {
            return Ok(0);
        };
        let _losing = Losing::of(scope.namespace());
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        // Read fresh, the facts and what is committed: a lens's write just before its team's purge goes too.
        self.invalidate(&ns, FACTS);
        let vis = self.fresh_visibility(scope, MAIN).await?;
        let mut ids: Vec<FactId> = self
            .rows(&ns, FACTS)
            .await?
            .rows
            .iter()
            .flat_map(|b| decode_facts(b, "source_episodes"))
            .filter(|(c, f)| {
                f.tags.iter().any(|t| **t == *tag)
                    && vis.committed.contains(c)
                    && !vis.retracted_facts.contains(&f.fact_id)
            })
            .map(|(_, f)| f.fact_id)
            .collect();
        ids.sort();
        ids.dedup();
        if ids.is_empty() {
            return Ok(0);
        }
        let refs: Vec<&FactId> = ids.iter().collect();
        self.retract_writes(scope, actor, &refs, None).await?;
        self.visibility(scope, MAIN).await?;
        Ok(ids.len())
    }

    /// `user` forgets fact `fact_id`, which quotes `quote` from their own words: one commit on main (by
    /// [`FORGET_ACTOR`]`user`) retracts the fact by id and records the sentence, so no reader sees the fact, any
    /// other fact quoting that sentence from `user`'s words (one extracted again from another record of the same
    /// conversation, now or later), or a passage of theirs holding it ([`Vis::quotes_forgotten`],
    /// [`Vis::holds_forgotten`]). Nothing stored is rewritten: an erasure of the words takes the sentence with them.
    pub async fn forget_fact(
        &self,
        scope: &Scope,
        user: &str,
        fact_id: &FactId,
        quote: Option<&str>,
    ) -> Result<()> {
        let _losing = Losing::of(scope.namespace());
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        let commit_id = uuid::Uuid::new_v4().to_string();
        let now = now_micros();
        if let Some(q) = quote {
            let table = self.write_target(&ns, QUOTES).await?;
            self.append_own(
                &ns,
                QUOTES,
                &table,
                vec![
                    (
                        "commit_id",
                        Arc::new(StringArray::from(vec![commit_id.as_str()])) as ArrayRef,
                    ),
                    ("fact_id", fact_id_array([fact_id])),
                    ("quote", Arc::new(StringArray::from(vec![q])) as ArrayRef),
                    ("recorded_at", ts(std::iter::once(Some(now)))),
                ],
                OnConflict::Recommit,
            )
            .await?;
        }
        let table = self.write_target(&ns, RETRACTIONS).await?;
        let none = || Arc::new(StringArray::from(vec![None::<&str>])) as ArrayRef;
        self.append_own(
            &ns,
            RETRACTIONS,
            &table,
            vec![
                (
                    "commit_id",
                    Arc::new(StringArray::from(vec![commit_id.as_str()])) as ArrayRef,
                ),
                ("episode_id", none()),
                ("source", none()),
                ("recorded_at", ts(std::iter::once(Some(now)))),
                (
                    "fact_id",
                    Arc::new(StringArray::from(vec![Some(&*fact_id.text())])) as ArrayRef,
                ),
                ("actor_prefix", none()),
            ],
            OnConflict::Recommit,
        )
        .await?;
        let listed = self
            .append_ledger(
                &commit_id,
                scope,
                MAIN,
                &format!("{FORGET_ACTOR}{user}"),
                &|l: &Ledger| Ok(l.heads(MAIN)),
            )
            .await;
        let Err(e) = listed else {
            return Ok(());
        };
        match self.listed_now(scope, &commit_id).await {
            Ok(true) => Ok(()),
            Ok(false) if !may_have_landed(&e) => Err(e),
            _ => {
                eprintln!("forget in {scope}: not known whether it was made: {e:#}");
                Err(NotFinished::unknown().into())
            }
        }
    }

    /// One commit on main retracting each fact in `fact_ids` by id, and the extractor `actor_prefix` names.
    async fn retract_writes(
        &self,
        scope: &Scope,
        actor: &str,
        fact_ids: &[&FactId],
        actor_prefix: Option<&str>,
    ) -> Result<()> {
        let ns = scope.namespace();
        let commit_id = uuid::Uuid::new_v4().to_string();
        let table = self.write_target(&ns, RETRACTIONS).await?;
        let texts: Vec<_> = fact_ids.iter().map(|f| f.text()).collect();
        let mut rows: Vec<(Option<&str>, Option<&str>)> =
            texts.iter().map(|f| (Some(&**f), None)).collect();
        if let Some(p) = actor_prefix {
            rows.push((None, Some(p)));
        }
        let n = rows.len();
        let col = |vals: Vec<Option<&str>>| -> ArrayRef { Arc::new(StringArray::from(vals)) };
        self.append_own(
            &ns,
            RETRACTIONS,
            &table,
            vec![
                (
                    "commit_id",
                    Arc::new(StringArray::from(vec![commit_id.as_str(); n])) as ArrayRef,
                ),
                ("episode_id", col(vec![None; n])),
                ("source", col(vec![None; n])),
                (
                    "recorded_at",
                    ts(std::iter::repeat_n(Some(now_micros()), n)),
                ),
                ("fact_id", col(rows.iter().map(|r| r.0).collect())),
                ("actor_prefix", col(rows.iter().map(|r| r.1).collect())),
            ],
            OnConflict::Recommit,
        )
        .await?;
        self.append_ledger(&commit_id, scope, MAIN, actor, &|l: &Ledger| {
            Ok(l.heads(MAIN))
        })
        .await?;
        Ok(())
    }

    /// Merge subject `from` into `into`, on main: every fact `from` holds now moves under `into`, every ref
    /// to `from` now names `into`, `from`'s name becomes an alias of `into` (so a search for either name
    /// finds it), and the rows left under `from` are retracted. Sources, quotes, cites and valid times
    /// travel with the facts, so nothing recorded is lost; a fact `into` already holds is not written twice.
    /// Returns how many facts moved.
    pub async fn merge_subjects(
        &self,
        scope: &Scope,
        actor: &str,
        from: &str,
        into: &str,
    ) -> Result<usize> {
        anyhow::ensure!(from != into, "merge two different subjects");
        self.ensure_scope(scope).await?;
        self.check_owned_subject_merge(scope, from, into).await?;
        let vis = self.visibility(scope, MAIN).await?;
        let of = |id: &str| {
            search::Filter::Or(vec![
                search::Filter::Eq(search::Col::Entity, search::Lit::Str(id.into())),
                search::Filter::Eq(search::Col::ValueRef, search::Lit::Str(id.into())),
                // A ref written before the scope had a schema is a plain value.
                search::Filter::Eq(search::Col::Value, search::Lit::Str(id.into())),
            ])
        };
        // The engine's own view, whoever may read each fact: the whole history, so what `from` held once
        // stays readable under `into`.
        let held_by = |rows: Vec<(String, Fact)>| -> Vec<(String, Fact)> {
            rows.into_iter()
                .filter(|(c, f)| {
                    vis.committed.contains(c) && !vis.retracted_facts.contains(&f.fact_id)
                })
                .map(|(c, f)| (c, vis.with_quote(f)))
                .collect()
        };
        let old = held_by(search::scan(self, scope, &of(from), true).await?);
        // A team lens's facts ([`LENS_TAG`]) are a reading of their own: one holds a value for its lens alone, so the
        // org's own fact of the same value still moves, and the other way round.
        let lens_of = |f: &Fact| {
            f.tags
                .iter()
                .find(|t| is_lens_tag(t))
                .map(|t| t.to_string())
        };
        let held: HashSet<(String, String, Option<String>)> =
            held_by(search::scan(self, scope, &of(into), true).await?)
                .into_iter()
                .map(|(_, f)| (f.predicate.to_string(), lens_of(&f), f.value))
                .map(|(p, l, v)| (p, v, l))
                .collect();
        // Each moved fact is committed by the writer of the original, so withdrawing an extractor still takes
        // what it wrote wherever it now sits; the closures that ended the original carry over to the copy, so
        // each reader still sees the end only when they may see the episode that closed it.
        let mut moved: BTreeMap<String, Vec<Fact>> = BTreeMap::new();
        let mut closures = vec![];
        let mut named = false;
        for (commit, f) in &old {
            let mut g = f.clone();
            g.fact_id = FactId::new_random();
            if g.entity == from {
                g.entity = into.into();
                if g.predicate == query::schema::NAME {
                    g.predicate = query::schema::ALIAS.into();
                    named = true;
                }
            }
            if g.value_ref.as_deref() == Some(from) || g.value == from {
                g.value = into.into();
            }
            // Typed columns are filled again from the schema on write, but for a money value's currency, which
            // its source gave it ([`schema::Schema::normalize`]).
            if g.value_type.as_deref() != Some(query::schema::ValueType::Money.as_str()) {
                g.set_unit(None);
            }
            g.entity_type = None;
            g.value_type = None;
            g.set_value_num(None);
            g.set_value_ts(None);
            g.value_ref = None;
            if held.contains(&(g.predicate.to_string(), g.value.clone(), lens_of(&g))) {
                continue;
            }
            for (end, episode) in vis.closures.get(&f.fact_id).into_iter().flatten() {
                if vis.acls.contains_key(episode) {
                    closures.push(Closure {
                        fact_id: g.fact_id.clone(),
                        valid_to: *end,
                        episode_id: episode.clone(),
                    });
                }
            }
            let by = vis.actors.get(commit).map_or(actor, String::as_str);
            moved.entry(by.to_string()).or_default().push(g);
        }
        if !named {
            // A subject without a `_name` is still found by the words of its id.
            let words = from
                .split_once(':')
                .map_or(from, |(_, s)| s)
                .replace('_', " ");
            if !held.contains(&(query::schema::ALIAS.into(), words.clone(), None)) {
                let mut alias = Fact::new(into, query::schema::ALIAS, &words);
                // The org's own alias: of the org's own facts' episodes, never a lens's.
                let mut sources: Vec<SharedStr> = old
                    .iter()
                    .filter(|(_, f)| !f.is_lens())
                    .flat_map(|(_, f)| f.source_episodes.iter().cloned())
                    .collect();
                sources.sort();
                sources.dedup();
                alias.source_episodes = sources.into();
                if !alias.source_episodes.is_empty() {
                    moved.entry(actor.to_string()).or_default().push(alias);
                }
            }
        }
        if old.is_empty() && moved.is_empty() {
            return Ok(0);
        }
        for (by, facts) in &moved {
            // A lens's facts move as its own write, tags and all ([`Store::commit_lens`]).
            match facts.iter().any(Fact::is_lens) {
                true => {
                    LENS_WRITE
                        .scope((), self.commit(scope, by, &[], facts))
                        .await?
                }
                false => self.commit(scope, by, &[], facts).await?,
            };
        }
        if !closures.is_empty() {
            self.commit_full(scope, MAIN, actor, &[], &[], &[], &closures, None)
                .await?;
        }
        let gone: Vec<&FactId> = old.iter().map(|(_, f)| &f.fact_id).collect();
        self.retract_writes(scope, actor, &gone, None).await?;
        self.visibility(scope, MAIN).await?;
        Ok(old.len())
    }

    /// Set the scope's retention policy, on main, for every branch: episodes older than their source's
    /// rule are gone for every reader from the next read, with the facts citing them, and the rest go as
    /// they age out. The newest policy wins, so loosening it brings back what a purge hasn't yet removed.
    /// Returns the commit id.
    pub async fn set_retention(
        &self,
        scope: &Scope,
        actor: &str,
        policy: &retention::Retention,
    ) -> Result<String> {
        let _losing = Losing::of(scope.namespace());
        // What this store wrote lately may be taken away: none of it is held as written here ([`SentHere`]).
        self.sent_here.lock().unwrap().clear(&scope.namespace());
        policy.check()?;
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        let id = uuid::Uuid::new_v4().to_string();
        let table = self.write_target(&ns, RETENTION).await?;
        let s = |v: &str| -> ArrayRef { Arc::new(StringArray::from(vec![v])) };
        append(
            &*self.catalog(),
            &table,
            vec![
                ("commit_id", s(&id)),
                ("body", s(&serde_json::to_string(policy)?)),
                ("recorded_at", ts([Some(now_micros())])),
            ],
            OnConflict::Recommit,
        )
        .await?;
        self.invalidate(&ns, RETENTION);
        self.append_ledger(&id, scope, MAIN, actor, &|l: &Ledger| Ok(l.heads(MAIN)))
            .await?;
        self.visibility(scope, MAIN).await?;
        Ok(id)
    }

    /// The scope's retention policy (empty: everything is kept).
    pub async fn retention(&self, scope: &Scope) -> Result<retention::Retention> {
        Ok(self.visibility(scope, MAIN).await?.retention.clone())
    }

    /// Attach a supporting quote to every committed fact that has none: the sentence of a source
    /// episode that shares the most words with the fact (see [`find_quote`]), committed to
    /// `fact_quotes` in batches. Facts are not rewritten; reads fill `quote` from that table.
    /// Re-running skips facts that already have one, unless `redo` (recompute every backfilled
    /// quote; the newest wins). Quotes from extraction are never replaced. Returns a summary.
    pub async fn backfill_quotes(&self, scope: &Scope, actor: &str, redo: bool) -> Result<String> {
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        self.invalidate(&ns, FACTS);
        self.invalidate(&ns, QUOTES);
        let vis = self.visibility(scope, MAIN).await?;
        let facts = self.rows(&ns, FACTS).await?;
        let todo: Vec<Fact> = facts
            .rows
            .iter()
            .flat_map(|b| decode_facts(b, "source_episodes"))
            .filter(|(c, f)| {
                vis.committed.contains(c)
                    && f.quote.is_none()
                    && (redo || !vis.quotes.contains_key(&f.fact_id))
            })
            .map(|(_, f)| f)
            .collect();
        let wanted: BTreeSet<String> = todo
            .iter()
            .flat_map(|f| f.source_episodes.iter().map(String::from))
            .collect();
        let episodes = self.rows(&ns, EPISODES).await?.table;
        let reads = wanted.into_iter().map(|id| {
            let (io, path) = (episodes.file_io().clone(), body_path(&episodes, &id));
            async move {
                let body =
                    with_retries(|| async { Ok(io.new_input(path.clone())?.read().await?) }).await;
                // A body that can't be read just leaves its facts without a quote.
                (
                    id,
                    body.ok().map(|b| String::from_utf8_lossy(&b).into_owned()),
                )
            }
        });
        let bodies: HashMap<String, Option<String>> = futures::stream::iter(reads)
            .buffer_unordered(64)
            .collect()
            .await;
        let found: Vec<(FactId, String)> = todo
            .iter()
            .filter_map(|f| {
                let text = format!("{} {}", f.entity, f.value);
                f.source_episodes
                    .iter()
                    .filter_map(|id| bodies.get(id.as_str())?.as_deref())
                    .find_map(|body| find_quote(body, &text))
                    .map(|q| (f.fact_id.clone(), q))
            })
            .collect();
        for chunk in found.chunks(20_000) {
            let id = uuid::Uuid::new_v4().to_string();
            let table = self.write_target(&ns, QUOTES).await?;
            let col = |g: fn(&(FactId, String)) -> &str| -> ArrayRef {
                Arc::new(StringArray::from_iter_values(chunk.iter().map(g)))
            };
            let columns = vec![
                (
                    "commit_id",
                    Arc::new(StringArray::from_iter_values(std::iter::repeat_n(
                        id.as_str(),
                        chunk.len(),
                    ))) as ArrayRef,
                ),
                ("fact_id", fact_id_array(chunk.iter().map(|r| &r.0))),
                ("quote", col(|r| &r.1)),
                (
                    "recorded_at",
                    ts(std::iter::repeat_n(Some(now_micros()), chunk.len())),
                ),
            ];
            self.append_own(&ns, QUOTES, &table, columns, OnConflict::Recommit)
                .await?;
            self.append_ledger(&id, scope, MAIN, actor, &|l: &Ledger| Ok(l.heads(MAIN)))
                .await?;
        }
        Ok(format!(
            "backfilled quotes for {} of {} facts without one ({} episodes read)",
            found.len(),
            todo.len(),
            bodies.values().filter(|b| b.is_some()).count()
        ))
    }

    /// The namespaces with a commit on main by an actor whose name starts with `prefix`, recorded after `since` (µs),
    /// and the newest such commit's time (`since` if none): how a writer finds the scopes a request was queued in for it
    /// (`advice-requests/`) from the ledger every server reads, without reading each scope.
    pub async fn committed_by(&self, prefix: &str, since: i64) -> Result<(BTreeSet<String>, i64)> {
        let snap = self.rows(SYSTEM_NS, LEDGER).await?;
        let (mut found, mut newest) = (BTreeSet::new(), since);
        for b in snap.rows.iter() {
            let (actor, branch, sc) = (
                strings(b, "actor"),
                strings(b, "branch"),
                strings(b, "scope"),
            );
            let recorded = timestamps(b, "recorded_at");
            for i in 0..b.num_rows() {
                let at = recorded[i].unwrap_or_default();
                if at > since && branch[i] == MAIN && actor[i].starts_with(prefix) {
                    found.insert(sc[i].clone());
                    newest = newest.max(at);
                }
            }
        }
        Ok((found, newest))
    }

    /// Per namespace with anything in the ledger, how many rows it has there and the newest one's time (µs), from
    /// the ledger every server reads (its cached copy: no catalog read while warm). Either changes with every
    /// commit there, on any branch, and when its rows are removed (an org deleted): how a background loop tells a
    /// scope with something new from one it already went over, without reading the scope. Worked out once per
    /// copy of the ledger.
    pub async fn scope_versions(&self) -> Result<Arc<HashMap<String, (u64, i64)>>> {
        type Versions = Arc<HashMap<String, (u64, i64)>>;
        static LAST: Mutex<Option<(Arc<Vec<RecordBatch>>, Versions)>> = Mutex::new(None);
        let snap = self.rows(SYSTEM_NS, LEDGER).await?;
        if let Some((rows, v)) = LAST.lock().unwrap().as_ref()
            && Arc::ptr_eq(rows, &snap.rows)
        {
            return Ok(v.clone());
        }
        let mut by: HashMap<String, (u64, i64)> = HashMap::new();
        for b in snap.rows.iter() {
            let sc = strings(b, "scope");
            let recorded = timestamps(b, "recorded_at");
            for i in 0..b.num_rows() {
                let e = by.entry(sc[i].clone()).or_default();
                e.0 += 1;
                e.1 = e.1.max(recorded[i].unwrap_or_default());
            }
        }
        let v: Versions = Arc::new(by);
        *LAST.lock().unwrap() = Some((snap.rows.clone(), v.clone()));
        Ok(v)
    }

    /// The ledger rows for one scope's namespace, as held ([`Store::ledger_held`]).
    async fn ledger(&self, scope: &Scope) -> Result<Arc<Ledger>> {
        self.ledger_held(scope).await
    }

    /// [`Ledger::from_batches`] less the rows that are no longer `ns`'s ([`directory::Org::ledger_since`]): a
    /// purged team's stay in the shared ledger until its next compaction, and are no team's, gone or made again
    /// under the name. As of the directory this server holds ([`Store::directory_behind`]).
    fn ledger_of(&self, batches: &[RecordBatch], ns: &str) -> Ledger {
        Ledger::from_batches_since(batches, ns, self.ledger_since(ns))
    }

    fn ledger_since(&self, ns: &str) -> i64 {
        let Some((org, team)) = ns
            .strip_prefix("memory_org_")
            .and_then(|r| r.split_once("__team_"))
        else {
            return 0;
        };
        let held = self.dir.latest.lock().unwrap().clone();
        held.and_then(|(_, _, f)| f.dir.orgs.get(org).map(|o| o.ledger_since(team)))
            .unwrap_or(0)
    }

    /// Whose memory is under `ns`, by the directory this server holds: what was kept of it under another answer is
    /// another team's or org's of the same name, purged since. The directory that lets a new member in says it too, so
    /// no request is served what was kept from before the team or org its caller joined.
    fn own_since(&self, ns: &str) -> OwnSince {
        let org = ns
            .strip_prefix("memory_org_")
            .map(|r| r.split_once("__team_").map_or(r, |(org, _)| org));
        let held = self.dir.latest.lock().unwrap().clone();
        let since =
            org.and_then(|org| held.and_then(|(_, _, f)| f.dir.orgs.get(org).map(|o| o.since())));
        (since, self.ledger_since(ns))
    }

    /// The visibility state held of a namespace and branch, while it is of the memory that is there now
    /// ([`Store::own_since`]).
    fn held_vis(&self, key: &(String, String)) -> Option<CachedVis> {
        let held = self.vis.lock().unwrap().get(key).cloned()?;
        (held.1.since == self.own_since(&key.0)).then_some(held)
    }

    /// Main's state of `scope` as this server serves it, when it holds one.
    pub fn main_held(&self, scope: &Scope) -> Option<Arc<Vis>> {
        let held = self.held_vis(&(scope.namespace(), MAIN.to_string()));
        held.map(|(_, vis)| vis)
    }

    /// [`Store::ledger`], read once per snapshot of the ledger table as this store holds it, for the pages that read
    /// it as held (branches, owners, proposals, when the dream last ran): the ledger table holds every scope's
    /// commits, and reading one scope's out of it took a second on a busy deployment, once per Home part.
    ///
    /// The table's rows are read as held even after a path that must read them fresh (a merge, a forget, an export)
    /// marked them stale, while younger than the hard staleness limit ([`behind_own_writes`]): that path loads them
    /// itself at once, and a page waited a second on its load at each merge. This server's own commits are still read
    /// at once (each one's rows are installed as it lands, [`Store::wrote`]), and a rewrite that removes rows drops
    /// the held rows, so the next read loads them.
    pub(crate) async fn ledger_held(&self, scope: &Scope) -> Result<Arc<Ledger>> {
        let snap = behind_own_writes(true, self.rows(SYSTEM_NS, LEDGER)).await?;
        // Served as held although marked stale: a reload is started beside it, for a path that marked it and doesn't
        // load it itself (a compaction's), so the next read here isn't left on these rows to the hard limit.
        let stale = self
            .cache
            .entries
            .lock()
            .unwrap()
            .get(&format!("{SYSTEM_NS}.{LEDGER}"))
            .is_some_and(|e| e.fetched.is_none());
        if stale {
            let store = self.clone();
            let hard = self.hard_staleness;
            tokio::spawn(loads::later(async move {
                store.refresh_held(SYSTEM_NS, &[LEDGER], hard).await;
            }));
        }
        Ok(self.ledger_at(&scope.namespace(), &snap.rows).await)
    }

    /// `ns`'s ledger in `rows`, a read of the ledger table the caller made (as held, or read now: [`Store::ledger_now`]):
    /// the same rows as [`Store::ledger_of`] reads out of it. One per read and scope: the one this store holds when it
    /// was read from exactly that read (the same snapshot of the table, with the same [`Store::ledger_since`]), else
    /// read and held in its place, so concurrent readers of one read share one copy, never each their own (a busy
    /// scope's is tens of MB). Read from the last one held plus the batches appended since when the table was only
    /// appended to (each batch never changes), in full otherwise (a rewrite, an offboarding); when none of the batches
    /// appended since is this scope's, it is the one held, as are main's view of it and the owners folded from it.
    /// Never one of another read: a write or a delete is a new read of the table, so a ledger read before it is never
    /// handed to a reader of a read after it. Readers that miss it together wait for one read.
    pub(crate) async fn ledger_at(&self, ns: &str, rows: &Arc<Vec<RecordBatch>>) -> Arc<Ledger> {
        let since = self.ledger_since(ns);
        let held = |ledgers: &HashMap<String, HeldLedger>| {
            ledgers
                .get(ns)
                .filter(|h| Arc::ptr_eq(&h.rows, rows) && h.since == since)
                .map(|h| h.ledger.clone())
        };
        if let Some(l) = held(&self.cache.ledgers.lock().unwrap()) {
            return l;
        }
        let turn = self.cache.loading(&format!("ledger of {ns}"));
        let _turn = turn.lock().await;
        // The ledger table as cached now: a ledger held from it isn't replaced by one of an older read (a reader that
        // read the table before a refresh), which is read for that reader alone.
        let current = self
            .cache
            .entries
            .lock()
            .unwrap()
            .get(&format!("{SYSTEM_NS}.{LEDGER}"))
            .map(|e| e.snap.rows.clone());
        let is_current =
            |r: &Arc<Vec<RecordBatch>>| current.as_ref().is_some_and(|c| Arc::ptr_eq(c, r));
        let (before, keep) = {
            let mut ledgers = self.cache.ledgers.lock().unwrap();
            if let Some(l) = held(&ledgers) {
                return l;
            }
            let keep = !ledgers
                .get(ns)
                .is_some_and(|h| is_current(&h.rows) && !is_current(rows));
            let before = match keep {
                // What main sees in it: the fold's, else a commit's owner check's walk of it ([`Ledger::main_visible`]).
                true => ledgers.get_mut(ns).filter(|h| h.since == since).map(|h| {
                    (
                        h.rows.clone(),
                        h.ledger.clone(),
                        h.visible.take().or_else(|| h.ledger.main.get().cloned()),
                        h.governed.clone(),
                        h.governed_here,
                    )
                }),
                false => None,
            };
            (before, keep)
        };
        let batch_id = |b: &RecordBatch| Arc::as_ptr(b.column(0)) as *const u8 as usize;
        let now: HashSet<usize> = rows.iter().map(batch_id).collect();
        let (ledger, visible, governed, governed_here) = match before {
            // Only appended to: the rows read before, and those of the new batches.
            Some((had_rows, l, seen, governed, governed_here))
                if had_rows.iter().all(|b| now.contains(&batch_id(b))) =>
            {
                let had: HashSet<usize> = had_rows.iter().map(batch_id).collect();
                let added: Vec<RecordBatch> = rows
                    .iter()
                    .filter(|b| !had.contains(&batch_id(b)))
                    .cloned()
                    .collect();
                let added = Ledger::from_batches_since(&added, ns, since).rows;
                match added.is_empty() {
                    // Only other scopes' commits: this scope's ledger is the one held.
                    true => (l, seen, governed, governed_here),
                    false => {
                        // What main saw, with what it sees of the new rows: a walk of the new rows, not of main's
                        // whole graph.
                        let visible = seen.and_then(|seen| {
                            let started = Instant::now();
                            let mut seen = Arc::try_unwrap(seen).unwrap_or_else(|s| (*s).clone());
                            Ledger::extend_main_visible(&mut seen, &added).then(|| {
                                metrics::MAIN_VISIBLE_SECONDS
                                    .with_label_values(&["incremental"])
                                    .observe(started.elapsed().as_secs_f64());
                                seen
                            })
                        });
                        // The one held is let go of here: when no reader holds it any more, its rows are moved into
                        // the next, not copied (a busy scope's ledger is tens of MB, read again at each of its commits).
                        {
                            let mut ledgers = self.cache.ledgers.lock().unwrap();
                            if ledgers.get(ns).is_some_and(|h| Arc::ptr_eq(&h.ledger, &l)) {
                                ledgers.remove(ns);
                            }
                        }
                        // Its digest from the one before's, when that one's was taken (a commit's check takes it).
                        let print = l.print.get().map(|&p| Ledger::chained(p, &added));
                        let (mut all, graph, base) = match Arc::try_unwrap(l) {
                            Ok(l) => (l.rows, l.graph.into_inner(), l.base.into_inner().unwrap()),
                            Err(l) => {
                                let mut all = Vec::with_capacity(l.rows.len() + added.len());
                                all.extend(l.rows.iter().cloned());
                                let base = l.base.lock().unwrap().clone();
                                (all, l.graph.get().cloned(), base)
                            }
                        };
                        let had = all.len();
                        all.extend(added);
                        let ledger = Ledger::of(all);
                        if let Some(p) = print {
                            let _ = ledger.print.set(p);
                        }
                        // Its commit graph, once asked for, is the one before with the new rows: numbering every
                        // commit again each time main moves is most of a list of proposals worked out after it did.
                        *ledger.base.lock().unwrap() = match graph {
                            Some(g) => Some((g, had)),
                            None => base,
                        };
                        let visible = visible.map(|seen| match owners_oracle() {
                            true => Arc::new(checked_main_visible(&ledger, ns, seen)),
                            false => Arc::new(seen),
                        });
                        // And it is the ledger's own: a commit's owner check asks the ledger ([`Ledger::main_visible`]),
                        // which walked main's whole graph again at every commit (2-5 s on a busy memory), at every
                        // attempt of its compare-and-set.
                        if let Some(v) = &visible {
                            let _ = ledger.main.set(v.clone());
                        }
                        (Arc::new(ledger), visible, governed, false)
                    }
                }
            }
            _ => (Arc::new(self.ledger_of(rows, ns)), None, None, false),
        };
        if keep {
            self.cache.ledgers.lock().unwrap().insert(
                ns.to_string(),
                HeldLedger {
                    rows: rows.clone(),
                    since,
                    ledger: ledger.clone(),
                    visible,
                    governed,
                    governed_here,
                },
            );
        }
        ledger
    }

    /// What main sees in `ledger`, one this store holds ([`Store::ledger_held`]), for a fold of the governance table
    /// over it: kept with it, and carried to the next ledger read from it and the rows appended since. Walking main's
    /// whole graph again at every commit (165k commits on a busy deployment) was nearly all of each owners fold.
    /// Readers that miss it together (Home's owners and proposals, after a restart, a merge or a compaction) wait for
    /// one walk.
    pub(crate) async fn main_visible_held(
        &self,
        ns: &str,
        ledger: &Arc<Ledger>,
    ) -> Arc<HashSet<String>> {
        let kept = || {
            self.cache
                .ledgers
                .lock()
                .unwrap()
                .get(ns)
                .filter(|h| Arc::ptr_eq(&h.ledger, ledger))
                .and_then(|h| h.visible.clone())
        };
        if let Some(v) = kept() {
            return v;
        }
        let turn = self.cache.loading(&format!("main's reach in {ns}"));
        let _walking = turn.lock().await;
        if let Some(v) = kept() {
            return v;
        }
        // A walk already made on this ledger (a commit's owner check, [`Ledger::main_visible`]) is that one, not a
        // second copy of it: the held ledger is shared with the commits read from the same snapshot.
        let v = match ledger.main.get() {
            Some(v) => v.clone(),
            None => {
                let started = Instant::now();
                let v = Arc::new(ledger.visible(MAIN));
                metrics::MAIN_VISIBLE_SECONDS
                    .with_label_values(&["full"])
                    .observe(started.elapsed().as_secs_f64());
                v
            }
        };
        if let Some(h) = self
            .cache
            .ledgers
            .lock()
            .unwrap()
            .get_mut(ns)
            .filter(|h| Arc::ptr_eq(&h.ledger, ledger))
        {
            h.visible = Some(v.clone());
        }
        v
    }

    /// The governance fold held with `ledger` while it is the one held, and whether it was found to hold for it.
    pub(crate) fn governed_kept(
        &self,
        ns: &str,
        ledger: &Arc<Ledger>,
    ) -> Option<(Arc<governance::Governed>, bool)> {
        let ledgers = self.cache.ledgers.lock().unwrap();
        let h = ledgers.get(ns).filter(|h| Arc::ptr_eq(&h.ledger, ledger))?;
        h.governed.clone().map(|g| (g, h.governed_here))
    }

    /// Keep `governed`, found to hold for `ledger`, with it while it is the one held.
    pub(crate) fn keep_governed(
        &self,
        ns: &str,
        ledger: &Arc<Ledger>,
        governed: Arc<governance::Governed>,
    ) {
        let mut ledgers = self.cache.ledgers.lock().unwrap();
        if let Some(h) = ledgers
            .get_mut(ns)
            .filter(|h| Arc::ptr_eq(&h.ledger, ledger))
        {
            h.governed = Some(governed);
            h.governed_here = true;
        }
    }
}

impl Ledger {
    /// [`Ledger::from_batches`], the rows recorded at `since` (µs) and after ([`Store::ledger_since`]).
    fn from_batches_since(batches: &[RecordBatch], ns: &str, since: i64) -> Ledger {
        let mut ledger = Ledger::from_batches(batches, ns);
        if since > 0 {
            ledger.rows.retain(|r| r.recorded_at >= since);
        }
        ledger
    }

    fn from_batches(batches: &[RecordBatch], ns: &str) -> Ledger {
        let big = batches.iter().map(RecordBatch::num_rows).sum::<usize>() >= running::CPU_ROWS;
        running::cpu(big, || Self::from_batches_here(batches, ns))
    }

    /// [`Ledger::from_batches`], on this thread.
    fn from_batches_here(batches: &[RecordBatch], ns: &str) -> Ledger {
        let mut rows = vec![];
        // Read in place, copying only the scope's own rows: the ledger table holds every scope's commits, and every
        // commit reads it (copying each column of every row first was most of a commit's memory).
        for b in batches {
            let (id, branch, sc) = (
                string_column(b, "commit_id"),
                string_column(b, "branch"),
                string_column(b, "scope"),
            );
            // Rows written before branches existed have no parents column value.
            let parents = b.column_by_name("parents").map(|a| a.as_string::<i32>());
            let recorded = b
                .column_by_name("recorded_at")
                .expect("recorded_at")
                .as_primitive::<TimestampMicrosecondType>();
            for i in 0..b.num_rows() {
                if sc.value(i) == ns {
                    let parents = parents.filter(|p| !p.is_null(i)).map_or("", |p| p.value(i));
                    rows.push(LedgerRow {
                        commit_id: id.value(i).to_string(),
                        branch: branch.value(i).to_string(),
                        parents: split_list(parents),
                        recorded_at: match recorded.is_null(i) {
                            true => 0,
                            false => recorded.value(i),
                        },
                    });
                }
            }
        }
        Ledger::of(rows)
    }

    /// A digest of its rows: two reads of a scope's ledger with the same digest hold the same commits, branches,
    /// parents and times, so anything worked out from one holds for the other. Taken over the rows sorted, since a
    /// read of the ledger table may list the same rows in another order (its files are held by name, unordered).
    /// A ledger read from the one before and the rows appended since takes its digest from that one's and theirs
    /// ([`Ledger::chained`]), not from all its rows again (0.3-1.3 s at each commit attempt on a busy memory): two
    /// ledgers with the same digest still hold the same rows, though the same rows reached another way may have
    /// another digest, which only checks a commit again.
    fn fingerprint(&self) -> [u8; 32] {
        *self.print.get_or_init(|| Self::digest(self.rows.iter()))
    }

    /// The digest of the ledger `before` (its [`Ledger::fingerprint`]) with `added` appended.
    fn chained(before: [u8; 32], added: &[LedgerRow]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"ledger appended to");
        h.update(before);
        h.update(Self::digest(added.iter()));
        h.finalize().into()
    }

    fn digest<'a>(rows: impl Iterator<Item = &'a LedgerRow>) -> [u8; 32] {
        let mut rows: Vec<&LedgerRow> = rows.collect();
        rows.sort_unstable_by(|a, b| {
            (&a.commit_id, &a.branch, &a.parents, a.recorded_at).cmp(&(
                &b.commit_id,
                &b.branch,
                &b.parents,
                b.recorded_at,
            ))
        });
        let mut h = Sha256::new();
        h.update((rows.len() as u64).to_le_bytes());
        for r in rows {
            for s in [&r.commit_id, &r.branch] {
                h.update((s.len() as u64).to_le_bytes());
                h.update(s.as_bytes());
            }
            h.update((r.parents.len() as u64).to_le_bytes());
            for p in &r.parents {
                h.update((p.len() as u64).to_le_bytes());
                h.update(p.as_bytes());
            }
            h.update(r.recorded_at.to_le_bytes());
        }
        h.finalize().into()
    }

    fn of(rows: Vec<LedgerRow>) -> Ledger {
        Ledger {
            rows,
            graph: Default::default(),
            base: Default::default(),
            main: Default::default(),
            print: Default::default(),
        }
    }
}

impl Store {
    /// ACL per committed episode. An episode ingested again with a new ACL (its source
    /// permissions changed) takes the newest committed ACL: a permission revoked at the source
    /// stops granting access. Rows recorded at the same instant (one batch) are unioned.
    fn episode_acls(
        batches: &[RecordBatch],
        committed: &HashSet<String>,
    ) -> HashMap<String, Vec<String>> {
        let mut rows = Vec::new();
        for b in batches {
            let (commit, id, acl) = (
                strings(b, "commit_id"),
                strings(b, "episode_id"),
                strings(b, "acl"),
            );
            let at = timestamps(b, "recorded_at");
            for i in 0..b.num_rows() {
                if committed.contains(&commit[i]) {
                    rows.push((
                        id[i].clone(),
                        at[i].unwrap_or(i64::MIN),
                        split_list(&acl[i]),
                    ));
                }
            }
        }
        latest_acls(rows)
    }

    async fn table(&self, ns: &str, name: &str) -> Result<Table> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
        self.catalog()
            .load_table(&ident)
            .await
            .with_context(|| format!("load table {ns}.{name}"))
    }
}

/// The committed closures by fact id, newest recorded first: (when it ended, the episode that shows it), from the
/// closures table's rows. Which one applies depends on the reader ([`Vis::valid_to`]).
fn closures_of(
    rows: &[RecordBatch],
    committed: &impl shared::Holds,
) -> HashMap<FactId, Vec<(i64, String)>> {
    let mut ends: HashMap<FactId, Vec<(i64, i64, String)>> = HashMap::new();
    for b in rows {
        let (commit, fid, episode) = (
            strings(b, "commit_id"),
            fact_ids(b, "fact_id"),
            strings(b, "episode_id"),
        );
        let (end, at) = (timestamps(b, "valid_to"), timestamps(b, "recorded_at"));
        for i in 0..b.num_rows() {
            if let Some(end) = end[i]
                && committed.contains(&commit[i])
            {
                let t = at[i].unwrap_or_default();
                ends.entry(fid[i].clone())
                    .or_default()
                    .push((t, end, episode[i].clone()));
            }
        }
    }
    ends.into_iter()
        .map(|(f, mut rows)| {
            rows.sort_by_key(|r| std::cmp::Reverse(r.0));
            (f, rows.into_iter().map(|(_, end, ep)| (end, ep)).collect())
        })
        .collect()
}

/// The newest ACL per episode from (episode, recorded_at, acl) rows; rows tied at the newest time are unioned.
fn latest_acls(rows: Vec<(String, i64, Vec<String>)>) -> HashMap<String, Vec<String>> {
    let mut newest: HashMap<String, (i64, Vec<String>)> = HashMap::new();
    for (id, at, acl) in rows {
        match newest.get_mut(&id) {
            Some((seen, have)) if at == *seen => {
                for a in acl {
                    if !have.contains(&a) {
                        have.push(a);
                    }
                }
            }
            Some((seen, have)) if at > *seen => (*seen, *have) = (at, acl),
            Some(_) => {}
            None => {
                newest.insert(id, (at, acl));
            }
        }
    }
    newest.into_iter().map(|(id, (_, acl))| (id, acl)).collect()
}

/// End-to-end check of the commit model and episode-derived visibility, run unchanged
/// against any catalog. Returns a report; errors on the first broken invariant.
pub async fn smoke(store: &Store, scope: &Scope) -> Result<String> {
    use anyhow::ensure;
    store.ensure_scope(scope).await?;
    let tag = uuid::Uuid::new_v4().to_string();
    let chat = Episode::new(
        "slack:smoke",
        format!("[{tag}] Acme moved renewal to Dec 1").as_bytes(),
        &["user:alice"],
    );
    let crm = Episode::new(
        "note:crm-smoke",
        format!("[{tag}] Acme ARR 1.2M").as_bytes(),
        &["group:sales"],
    );
    ensure!(
        Episode::new("slack:smoke", &chat.body, &[]).episode_id == chat.episode_id,
        "episode ids are not content-addressed"
    );
    let renewal = Fact::new("acme", "renewal_date", "2026-12-01").from_episodes(&[&chat]);
    let arr = Fact::new("acme", "arr_at_renewal", "1.2M").from_episodes(&[&chat, &crm]);
    let commit_id = store
        .commit(
            scope,
            "smoke",
            &[chat.clone(), crm.clone()],
            &[renewal.clone(), arr.clone()],
        )
        .await?;

    // A crash between the data write and the ledger append must leave nothing visible.
    let orphan = Fact::new("acme", "renewal_date", "ORPHAN-never-committed");
    let orphan_ep = Episode::new("slack:smoke", format!("[{tag}] orphan").as_bytes(), &["*"]);
    store
        .write_pending(
            scope,
            std::slice::from_ref(&orphan_ep),
            std::slice::from_ref(&orphan),
        )
        .await?;

    let ids =
        |facts: Vec<Fact>| -> HashSet<FactId> { facts.into_iter().map(|f| f.fact_id).collect() };
    let alice = Principal::new("alice", &[]);
    let alice_sales = Principal::new("alice", &["sales"]);
    let bob = Principal::new("bob", &["eng"]);

    let seen = ids(store.read(scope, &alice, None).await?);
    ensure!(
        seen.contains(&renewal.fact_id),
        "committed fact not visible to its reader"
    );
    ensure!(
        !seen.contains(&orphan.fact_id),
        "uncommitted fact is visible"
    );
    ensure!(
        !seen.contains(&arr.fact_id),
        "fact visible without access to all its source episodes"
    );
    let seen = ids(store.read(scope, &alice_sales, None).await?);
    ensure!(
        seen.contains(&renewal.fact_id) && seen.contains(&arr.fact_id),
        "fact hidden from a principal who can see all its sources"
    );
    let seen = ids(store.read(scope, &bob, None).await?);
    ensure!(
        !seen.contains(&renewal.fact_id) && !seen.contains(&arr.fact_id),
        "facts leaked to a principal without access to their sources"
    );
    let before = ids(store
        .read(scope, &alice, Some(renewal.valid_from - 1))
        .await?);
    ensure!(
        !before.contains(&renewal.fact_id),
        "fact visible before its valid_from"
    );

    ensure!(
        store.episode_body(scope, &alice, &chat.episode_id).await? == Some(chat.body.clone()),
        "episode body did not round-trip"
    );
    ensure!(
        store
            .episode_body(scope, &bob, &chat.episode_id)
            .await?
            .is_none(),
        "episode body leaked to a principal outside its ACL"
    );
    ensure!(
        store
            .episode_body(scope, &alice, &orphan_ep.episode_id)
            .await?
            .is_none(),
        "uncommitted episode body is readable"
    );
    smoke_branches(store, scope).await?;
    Ok(format!(
        "ok: commit {commit_id} in {}: orphan hidden, as-of respected, source-episode visibility \
         enforced for 3 principals, bodies content-addressed and ACL-gated; branches isolate, \
         merge lands, conflicting merge refused",
        scope.namespace()
    ))
}

async fn smoke_branches(store: &Store, scope: &Scope) -> Result<()> {
    use anyhow::ensure;
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let ent = |s: &str| format!("acme_{tag}_{s}");
    let who = Principal::new("anyone", &[]);
    let ep = Episode::new(
        "slack:smoke",
        format!("[{tag}] branch test").as_bytes(),
        &["*"],
    );
    let fact = |e: &str, p: &str, v: &str| Fact::new(&ent(e), p, v).from_episodes(&[&ep]);
    let keys = |facts: Vec<Fact>| -> HashSet<String> {
        facts
            .into_iter()
            .map(|f| format!("{}.{}={}", f.entity, f.predicate, f.value))
            .collect()
    };
    let key = |e: &str, p: &str, v: &str| format!("{}.{p}={v}", ent(e));

    store
        .commit(
            scope,
            "smoke",
            std::slice::from_ref(&ep),
            &[fact("a", "stage", "discovery")],
        )
        .await?;
    let draft = format!("draft_{tag}");
    store.create_branch(scope, &draft, "smoke").await?;
    ensure!(
        store.create_branch(scope, &draft, "smoke").await.is_err(),
        "duplicate branch name accepted"
    );
    store
        .commit_on(scope, &draft, "smoke", &[], &[fact("a", "owner", "alice")])
        .await?;
    store
        .commit(scope, "smoke", &[], &[fact("b", "stage", "won")])
        .await?;

    let main = keys(store.read(scope, &who, None).await?);
    let on_draft = keys(store.read_on(scope, &draft, &who, None).await?);
    ensure!(
        main.contains(&key("a", "stage", "discovery")) && main.contains(&key("b", "stage", "won")),
        "main is missing its own commits"
    );
    ensure!(
        !main.contains(&key("a", "owner", "alice")),
        "branch write leaked onto main"
    );
    ensure!(
        on_draft.contains(&key("a", "stage", "discovery"))
            && on_draft.contains(&key("a", "owner", "alice")),
        "branch does not see its base plus its own commits"
    );
    ensure!(
        !on_draft.contains(&key("b", "stage", "won")),
        "branch sees a main commit made after it branched"
    );

    store.merge(scope, &draft, "smoke").await?;
    let main = keys(store.read(scope, &who, None).await?);
    ensure!(
        main.contains(&key("a", "owner", "alice")),
        "merged write not visible on main"
    );

    let fork = format!("fork_{tag}");
    store.create_branch(scope, &fork, "smoke").await?;
    store
        .commit_on(scope, &fork, "smoke", &[], &[fact("c", "owner", "carol")])
        .await?;
    store
        .commit(scope, "smoke", &[], &[fact("c", "owner", "dave")])
        .await?;
    let err = store.merge(scope, &fork, "smoke").await;
    ensure!(
        err.as_ref()
            .is_err_and(|e| e.to_string().contains("conflict")),
        "conflicting merge was not refused: {err:?}"
    );
    let main = keys(store.read(scope, &who, None).await?);
    ensure!(
        main.contains(&key("c", "owner", "dave")) && !main.contains(&key("c", "owner", "carol")),
        "refused merge changed main"
    );
    Ok(())
}

fn ledger_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("branch", true, PrimitiveType::String),
        ("actor", true, PrimitiveType::String),
        ("scope", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        ("parents", false, PrimitiveType::String),
    ])
}

fn episodes_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("episode_id", true, PrimitiveType::String),
        ("source", true, PrimitiveType::String),
        ("occurred_at", true, PrimitiveType::Timestamptz),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        ("acl", true, PrimitiveType::String),
        // Entity ids the episode is about (comma-joined); older rows read it as empty.
        ("about", false, PrimitiveType::String),
        // Null (rows written before it existed) reads as true.
        ("index_text", false, PrimitiveType::Boolean),
        // The document this episode is a version of; null for records without versions.
        ("document", false, PrimitiveType::String),
        // The agent's conversation it is a record of; null where its document says it, or it is of none.
        ("conversation", false, PrimitiveType::String),
    ])
}

fn closures_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("fact_id", true, PrimitiveType::String),
        ("valid_to", true, PrimitiveType::Timestamptz),
        ("episode_id", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

/// Whether withdrawing `prefix` takes a commit by `actor`: the whole actor, or the actor up to a `/` (so
/// `…@v2` takes `…@v2/sales_call@ab12` and never `…@v20`).
fn withdraws(prefix: &str, actor: &str) -> bool {
    actor
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || prefix.ends_with('/'))
}

/// The facts retracted by id, and the extractors withdrawn (actor prefix, the withdrawal's commit) by
/// committed rows.
fn retracted_writes(
    retractions: &[RecordBatch],
    committed: &dyn Fn(&str) -> bool,
) -> (HashSet<FactId>, Vec<(String, String)>) {
    let (mut facts, mut withdrawn) = (HashSet::new(), vec![]);
    for b in retractions {
        let commit = strings(b, "commit_id");
        let (fact, prefix) = (
            optional_fact_ids(b, "fact_id"),
            optional_strings(b, "actor_prefix"),
        );
        for i in 0..b.num_rows() {
            if !committed(&commit[i]) {
                continue;
            }
            if let Some(f) = &fact[i] {
                facts.insert(f.clone());
            }
            if let Some(p) = &prefix[i] {
                withdrawn.push((p.clone(), commit[i].clone()));
            }
        }
    }
    (facts, withdrawn)
}

/// The actors whose commits may be withdrawn: the engine's derived writes (facts and their reads, summaries, a
/// dream's links and endings), never a commit that holds a caller's episodes (a dream's commits hold only its own
/// records, `dream:` sources, which go with it).
pub const WITHDRAWABLE: [&str; 4] = ["extract:", "backfill:", "aggregate:", "dream:"];

/// What committed retractions hide ([`retracted`]).
pub struct Retracted {
    /// Every episode no reader sees: one a delete names (its id, or the exact source of any of its rows), and one
    /// a newer version superseded and nothing wrote since.
    pub hidden: HashSet<String>,
    /// What the deletes name (`id:` or `source:` and the name), so a delete isn't written twice.
    pub targets: HashSet<String>,
    /// Each source a delete names, with the ledger time of the last such delete (the latest there is, where the ledger
    /// gives none): what was written under it until then is hidden ([`taken_with_source`]).
    pub sources: HashMap<String, i64>,
    /// The hidden episodes only a newer version superseded (no delete names them), each with its source: one
    /// written again is current again, and a delete that names it later holds for good.
    pub superseded: HashMap<String, String>,
    /// Superseded or released episodes written again since, current again: each with when it came back (the
    /// ledger time of the first commit that wrote it after it was last superseded or released).
    pub revived: HashMap<String, i64>,
    /// The hidden episodes a delete took without holding them back (`released`, and no delete for good names
    /// them), each with its source: a purge deletes them, and one written again is current again.
    pub released: HashMap<String, String>,
}

/// When something arrived, told by the deletes that had landed by then: when each source it may be kept under was last
/// deleted. A delete by source takes what had arrived by then, wherever that waits to be written, so what arrived before
/// one isn't committed after it ([`Store::commit_arrived`]). The ledger says which deletes came later, not the clock of
/// the server that took it. Only a delete naming the exact source counts: one by prefix, one that spares some episodes
/// of the source and one that holds nothing back ([`Store::retract_released`]) take what is committed when they are made.
///
/// Or what is committed comes with a [`Check`], asked as it is committed.
#[derive(Clone)]
pub struct Arrival(Since);

#[derive(Clone)]
enum Since {
    Deletes(HashMap<String, i64>),
    Check(Check),
    /// No commit this state doesn't hold wrote or took away an episode it writes, or a version of a document it writes
    /// one of ([`Store::change_acls_recorded`]).
    Unchanged(Arc<Vis>),
}

/// Says which of a commit's episodes, by id, may not be written, given main's state as its tables now are and when each
/// of their sources was last deleted. It reads nothing itself, and a commit's batch waits for it.
#[derive(Clone)]
struct Check(Arc<Refuses>);

type Refuses = dyn Fn(&Vis, &HashMap<String, i64>) -> HashSet<String> + Send + Sync;

impl Default for Arrival {
    fn default() -> Self {
        Arrival(Since::Deletes(HashMap::new()))
    }
}

impl Arrival {
    /// For [`Store::commit_arrived`] of what `refuses` says of may be written: it is given main's state as the commit
    /// lands, and when each source of its episodes was last deleted, and answers the ids of those not to be written.
    pub fn checked(
        refuses: impl Fn(&Vis, &HashMap<String, i64>) -> HashSet<String> + Send + Sync + 'static,
    ) -> Arrival {
        Arrival(Since::Check(Check(Arc::new(refuses))))
    }

    /// Whether `last`, when `source` was last deleted, is a delete that landed after this.
    pub fn before(&self, source: &str, last: Option<i64>) -> bool {
        match &self.0 {
            Since::Deletes(at) => last > at.get(source).copied(),
            Since::Check(_) | Since::Unchanged(_) => false,
        }
    }
}

/// `e` under `acl`, as a change of its ACL writes it.
fn under(e: Episode, acl: &[String]) -> Episode {
    Episode {
        acl: acl.to_vec(),
        // Rank past the row this replaces even if its writer's clock ran ahead of ours: a change
        // that lost to a "newer" broad row would leave the episode exposed.
        recorded_at: Some(now_micros().max(e.recorded_at.unwrap_or(i64::MIN) + 1)),
        ..e
    }
}

/// `episodes` with their bodies, read from `table`'s storage.
async fn with_bodies(table: &Table, episodes: &[Episode]) -> Result<Vec<Episode>> {
    // Owned inputs per future, as in `write_episodes`: keeps the future `Send` for every lifetime.
    let reads: Vec<_> = episodes
        .iter()
        .map(|e| {
            let (io, path) = (table.file_io().clone(), body_path(table, &e.episode_id));
            async move { Ok::<_, anyhow::Error>(io.new_input(path)?.read().await?.to_vec()) }
        })
        .collect();
    let bodies: Vec<Result<Vec<u8>>> = futures::stream::iter(reads).buffered(32).collect().await;
    let mut out = Vec::with_capacity(episodes.len());
    for (e, body) in episodes.iter().zip(bodies) {
        out.push(Episode {
            body: body.with_context(|| format!("read body of episode {}", e.episode_id))?,
            ..e.clone()
        });
    }
    Ok(out)
}

/// The commits left out of the ledger, by namespace and by the episode each wrote.
type LeftOut = HashMap<(String, String), HashSet<String>>;

/// What was to be committed with a [`Check`] wasn't, nor refused: the check couldn't be made, or its scope's ledger
/// moved each of the [`CHECKS`] times. It is to be sent again.
#[derive(Debug)]
pub struct NotChecked;

impl std::fmt::Display for NotChecked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("what may be written of it couldn't be checked: not committed")
    }
}

impl std::error::Error for NotChecked {}

/// What was to be committed had arrived before a delete of its source that has landed since, or its check
/// refused it ([`Arrival`]).
#[derive(Debug)]
struct DeletedSince;

impl std::fmt::Display for DeletedSince {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("it was deleted or forgotten after it arrived: not committed")
    }
}

impl std::error::Error for DeletedSince {}

/// What a commit was to change was changed by another since it was read ([`Store::change_acls_recorded`]).
#[derive(Debug)]
pub struct ChangedSince;

impl std::fmt::Display for ChangedSince {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("what it changes was changed since it was read: not committed")
    }
}

impl std::error::Error for ChangedSince {}

/// An episode of a commit can't be written: its body is gone, or an entry of its ACL isn't one.
#[derive(Debug)]
struct Unwritable;

impl std::fmt::Display for Unwritable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an episode of it can't be written")
    }
}

/// Whether [`Store::change_acls_recorded`] was refused for what is in the commit, so that one without it may land: an
/// owner must approve some of it, one of its episodes can't be written, or is about what the scope's schema has no type
/// for. Any other error (the catalog or the storage failing, a writer lease lost, a commit that may have landed) says
/// nothing of it.
pub fn refused_for_content(e: &anyhow::Error) -> bool {
    governance::OwnerApprovalRequired::refused(e) || e.is::<Unwritable>() || e.is::<AboutRefused>()
}

/// One episode [`Store::change_acls_recorded`] gives another ACL.
#[derive(Clone, Debug)]
pub struct AclChange {
    pub id: String,
    /// Its ACL as the caller read it.
    pub from: Vec<String>,
    pub to: Vec<String>,
    pub record: Episode,
}

/// Whether one of `commits` wrote, among episode `rows`, one of `episodes` or a version of a document one of them is a
/// version of.
fn written_by(rows: &[RecordBatch], commits: &HashSet<&str>, episodes: &[Episode]) -> bool {
    let ids: HashSet<&str> = episodes.iter().map(|e| e.episode_id.as_str()).collect();
    let docs: HashSet<&str> = (episodes.iter())
        .filter_map(|e| e.document.as_deref())
        .collect();
    rows.iter().any(|b| {
        let (Some(commit), Some(id)) = (text(b, "commit_id"), text(b, "episode_id")) else {
            return false;
        };
        let doc = text(b, "document");
        (0..b.num_rows()).any(|i| {
            commits.contains(commit.value(i))
                && (ids.contains(id.value(i))
                    || doc.is_some_and(|d| !d.is_null(i) && docs.contains(d.value(i))))
        })
    })
}

/// Whether one of `commits` deleted, superseded or released, among retraction `rows`, one of `episodes`, or deleted the
/// source of one.
fn taken_by(rows: &[RecordBatch], commits: &HashSet<&str>, episodes: &[Episode]) -> bool {
    let ids: HashSet<&str> = episodes.iter().map(|e| e.episode_id.as_str()).collect();
    let sources: HashSet<&str> = episodes.iter().map(|e| e.source.as_str()).collect();
    rows.iter().any(|b| {
        let Some(commit) = text(b, "commit_id") else {
            return false;
        };
        let (id, source) = (text(b, "episode_id"), text(b, "source"));
        (0..b.num_rows()).any(|i| {
            commits.contains(commit.value(i))
                && (id.is_some_and(|c| !c.is_null(i) && ids.contains(c.value(i)))
                    || source.is_some_and(|c| !c.is_null(i) && sources.contains(c.value(i))))
        })
    })
}

/// The deletes of a source `of` names among retraction `rows`: source and commit.
fn deletes_in(rows: &[RecordBatch], of: impl Fn(&str) -> bool) -> Vec<(&str, &str)> {
    let mut out = vec![];
    for b in rows {
        let (Some(commit), Some(named)) = (text(b, "commit_id"), text(b, "source")) else {
            continue;
        };
        let its = (0..b.num_rows()).filter(|i| !named.is_null(*i) && of(named.value(*i)));
        out.extend(its.map(|i| (named.value(i), commit.value(i))));
    }
    out
}

/// When each source of `deletes` ([`deletes_in`]) was last deleted on main, as `ledger` has it.
fn last_deletes(deletes: &[(&str, &str)], ledger: &Ledger) -> HashMap<String, i64> {
    let (main, times) = (ledger.visible(MAIN), ledger.times());
    let mut out: HashMap<String, i64> = HashMap::new();
    for (source, commit) in deletes {
        if let Some(at) = times.get(commit).filter(|_| main.contains(*commit)) {
            let last = out.entry(source.to_string()).or_insert(*at);
            *last = (*last).max(*at);
        }
    }
    out
}

/// What a retraction row of an episode is: a delete (for good), a version a newer one superseded, or a delete
/// that holds nothing back ([`Store::retract_released`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mark {
    Delete,
    Supersede,
    Release,
}

/// Whether a delete of `source`, last made at `until`, takes an episode for one committed row of it under that source:
/// a row of a commit no later than the delete (`committed_at`, by the ledger; none counts as no later), of a record a
/// purge had emptied by then (`emptied`), or of a session's conversation that had arrived by then
/// ([`conversation_source`]). A build ([`retracted`]) and a state made from the last one ([`UnderDeleted`]) both ask.
fn taken_with_source(
    until: i64,
    committed_at: Option<i64>,
    emptied: Option<i64>,
    source: &str,
    arrived: Option<i64>,
) -> bool {
    committed_at.is_none_or(|t| t <= until)
        || emptied.is_some_and(|t| t <= until)
        || (conversation_source(source) && arrived.is_some_and(|t| t <= until))
}

/// New episodes' rows under sources deletes named, looked at for a state made from the last one ([`Vis::extended`]):
/// whether each surely stays, as a build of the same tables has it. Any other is left to that build.
struct UnderDeleted<'a> {
    /// When each source was last deleted. No later delete is among what is new: [`Vis::retirements`] refuses one.
    deletes: &'a HashMap<String, i64>,
    /// The new commits' times, by the ledger: the earliest where it holds one twice.
    times: HashMap<&'a str, Option<i64>>,
    /// The ledger as read for this state.
    ledger: &'a [RecordBatch],
    /// The commits of rows looked at that aren't among the new.
    others: HashSet<&'a str>,
}

impl<'a> UnderDeleted<'a> {
    /// `new`: the ledger's rows since the last state.
    fn of(
        deletes: &'a HashMap<String, i64>,
        new: &[&'a RecordBatch],
        ledger: &'a [RecordBatch],
        commits: &dyn Fn(&str) -> bool,
    ) -> Self {
        let mut times: HashMap<&str, Option<i64>> = HashMap::new();
        for b in new.iter().filter(|_| !deletes.is_empty()) {
            let id = string_column(b, "commit_id");
            let at = b
                .column_by_name("recorded_at")
                .expect("recorded_at")
                .as_primitive::<TimestampMicrosecondType>();
            for i in (0..b.num_rows()).filter(|i| commits(id.value(*i))) {
                let t = (!at.is_null(i)).then(|| at.value(i));
                let first = times.entry(id.value(i)).or_insert(t);
                *first = (*first).min(t);
            }
        }
        UnderDeleted {
            deletes,
            times,
            ledger,
            others: HashSet::new(),
        }
    }

    /// Whether a row of a new episode surely stays. A row of a commit that isn't among the new is held to
    /// [`UnderDeleted::unlanded`]. The episode is one the last state doesn't know, so no purge emptied a row of it.
    fn stays(&mut self, commit: &'a str, source: &str, arrived: Option<i64>) -> bool {
        let Some(&until) = self.deletes.get(source) else {
            return true;
        };
        match self.times.get(commit) {
            Some(&at) => {
                (arrived.is_some() || !conversation_source(source))
                    && !taken_with_source(until, at, None, source, arrived)
            }
            None => {
                self.others.insert(commit);
                true
            }
        }
    }

    /// Whether no other commit looked at has landed: the ledger holds no row of it, in any scope, on any branch. A
    /// delete takes nothing for such a row, and it is looked at again when its commit lands. A commit the ledger holds
    /// may count for a build though the last state doesn't hold it (one withdrawn since).
    fn unlanded(&self) -> bool {
        self.others.is_empty()
            || !self.ledger.iter().any(|b| {
                let id = string_column(b, "commit_id");
                (0..b.num_rows()).any(|i| self.others.contains(id.value(i)))
            })
    }
}

/// What committed retractions hide. A delete (any row not marked `superseded` or `released`) holds for good: an
/// episode is gone when a delete names its id, whenever it was written, so the same record written again stays gone.
/// A delete naming a source takes what was written under it until then: an episode with a row under that source of
/// a commit no later than the delete's (one source holds many records: a person's notes, the team's rules, a
/// channel). The same record written again keeps its id, so it stays gone; another written under the source later is
/// current, as a new episode is. A session's conversation counts as written when it arrived ([`conversation_source`]): a
/// server holds it before it writes it, and may write it after another's delete. A delete or a row whose time the
/// ledger doesn't give counts as the later. A row
/// marked `superseded` (a newer version of the source replaced this one) or `released` (a delete that holds
/// nothing back) hides the episode only until a commit after it writes the episode again: then it is current
/// again, as a new episode is. A released one is not [`Retracted::superseded`]: a purge deletes it. Order is the ledger's:
/// `time` gives a commit's ledger time (each commit's is past its parents'), `committed` which commits count.
/// Rows written before the mark existed are all deletes, whatever wrote them.
///
/// A record whose text a purge took says no more what source it was of ([`offboard::forgotten`]), so a delete of that
/// source later can't name it. Written again under that very source after such a delete, it is hidden as a record the
/// delete took.
pub fn retracted(
    retractions: &[RecordBatch],
    episodes: &[RecordBatch],
    committed: &dyn Fn(&str) -> bool,
    time: &dyn Fn(&str) -> Option<i64>,
) -> Retracted {
    let (mut ids, mut targets) = (HashSet::new(), HashSet::new());
    // Each deleted source, with when it was last deleted: what was written under it until then goes.
    let mut sources: HashMap<String, i64> = HashMap::new();
    // Each superseded or released episode, with when it was last; and when each was last released and last
    // superseded: the newer of the two says whether a purge deletes it.
    let mut replaced: HashMap<String, i64> = HashMap::new();
    let (mut released_at, mut superseded_at): (HashMap<String, i64>, HashMap<String, i64>) =
        (HashMap::new(), HashMap::new());
    for b in retractions {
        let commit = strings(b, "commit_id");
        let (id, source, superseded, release) = (
            optional_strings(b, "episode_id"),
            optional_strings(b, "source"),
            optional_bools(b, "superseded"),
            optional_bools(b, "released"),
        );
        for i in 0..b.num_rows() {
            if !committed(&commit[i]) {
                continue;
            }
            match &id[i] {
                // Only a row naming one episode and nothing else is a supersession; a time the ledger
                // doesn't give keeps it hidden.
                Some(id)
                    if (superseded[i] == Some(true) || release[i] == Some(true))
                        && source[i].is_none() =>
                {
                    let at = time(&commit[i]).unwrap_or(i64::MAX);
                    for t in [
                        replaced.entry(id.clone()).or_insert(at),
                        match release[i] == Some(true) {
                            true => released_at.entry(id.clone()).or_insert(at),
                            false => superseded_at.entry(id.clone()).or_insert(at),
                        },
                    ] {
                        *t = (*t).max(at);
                    }
                }
                Some(id) => {
                    ids.insert(id.clone());
                    targets.insert(format!("id:{id}"));
                }
                None => {}
            }
            if let Some(s) = &source[i] {
                let at = time(&commit[i]).unwrap_or(i64::MAX);
                let until = sources.entry(s.clone()).or_insert(at);
                *until = (*until).max(at);
                targets.insert(format!("source:{s}"));
            }
        }
    }
    let (mut revived, mut source_of) = (HashMap::new(), HashMap::new());
    // Each record whose row a purge emptied, with that row's time.
    let mut emptied: HashMap<String, i64> = HashMap::new();
    for b in episodes.iter().filter(|_| !sources.is_empty()) {
        let (commit, id) = (
            string_column(b, "commit_id"),
            string_column(b, "episode_id"),
        );
        for i in offboard::forgotten::erased(b) {
            if committed(commit.value(i)) {
                let at = time(commit.value(i)).unwrap_or(i64::MIN);
                emptied.insert(id.value(i).to_string(), at);
            }
        }
    }
    if !sources.is_empty() || !replaced.is_empty() {
        for b in episodes {
            let (commit, id, source) = (
                strings(b, "commit_id"),
                strings(b, "episode_id"),
                strings(b, "source"),
            );
            let arrived = timestamps(b, "occurred_at");
            for i in 0..b.num_rows() {
                // Any row of the episode under a deleted source, of a commit no later than the delete: the source
                // carried it when it was deleted, and a newer row (committed or not) naming another source must not
                // bring it back.
                if let Some(&until) = sources.get(&source[i])
                    && committed(&commit[i])
                    && taken_with_source(
                        until,
                        time(&commit[i]),
                        emptied.get(&id[i]).copied(),
                        &source[i],
                        arrived[i],
                    )
                {
                    ids.insert(id[i].clone());
                }
                if let Some(at) = replaced.get(&id[i])
                    && committed(&commit[i])
                {
                    source_of.insert(id[i].clone(), source[i].clone());
                    let t = time(&commit[i]).unwrap_or(i64::MIN);
                    if t > *at {
                        let first: &mut i64 = revived.entry(id[i].clone()).or_insert(t);
                        *first = (*first).min(t);
                    }
                }
            }
        }
    }
    // A delete holds whatever else happened to the episode.
    revived.retain(|id, _| !ids.contains(id));
    let held: Vec<String> = replaced
        .into_keys()
        .filter(|id| !ids.contains(id) && !revived.contains_key(id))
        .collect();
    let (mut superseded, mut released_now) = (HashMap::new(), HashMap::new());
    for id in held {
        let source = source_of.remove(&id).unwrap_or_default();
        let released = released_at
            .get(&id)
            .is_some_and(|r| superseded_at.get(&id).is_none_or(|s| r >= s));
        match released {
            true => released_now.insert(id.clone(), source),
            false => superseded.insert(id.clone(), source),
        };
        ids.insert(id);
    }
    Retracted {
        hidden: ids,
        targets,
        sources,
        superseded,
        revived,
        released: released_now,
    }
}

/// The newest committed retention policy (none: keep everything).
pub fn newest_retention(
    batches: &[RecordBatch],
    committed: &dyn Fn(&str) -> bool,
) -> Result<retention::Retention> {
    let mut newest: Option<(i64, String)> = None;
    for b in batches {
        let (commit, body) = (strings(b, "commit_id"), strings(b, "body"));
        let at = timestamps(b, "recorded_at");
        for i in 0..b.num_rows() {
            let t = at[i].unwrap_or_default();
            if committed(&commit[i]) && newest.as_ref().is_none_or(|(s, _)| t >= *s) {
                newest = Some((t, body[i].clone()));
            }
        }
    }
    Ok(match newest {
        None => retention::Retention::default(),
        Some((_, body)) => serde_json::from_str(&body)?,
    })
}

/// When the first of `rows` (episodes rows written again, of episodes a state holds) ages out under `policy` after
/// `now`. Refused when one is past its age already: any row of an episode past its age expires it ([`expired`]), so
/// a build hides that episode.
fn retimed(
    rows: &[(&RecordBatch, usize)],
    policy: &retention::Retention,
    now: i64,
) -> std::result::Result<Option<i64>, &'static str> {
    let mut next: Option<i64> = None;
    if policy.rules.is_empty() {
        return Ok(next);
    }
    for &(b, i) in rows {
        let source = string_column(b, "source").value(i);
        let Some(age) = policy.max_age_us(source) else {
            continue;
        };
        let at = b
            .column_by_name("occurred_at")
            .map(|a| a.as_primitive::<TimestampMicrosecondType>())
            .filter(|a| !a.is_null(i))
            .map(|a| a.value(i));
        let end = at.unwrap_or_default().saturating_add(age);
        if end <= now {
            return Err("an episode written again past its retention");
        }
        next = Some(next.map_or(end, |n| n.min(end)));
    }
    Ok(next)
}

/// The episodes past `policy` at `now`, and when the next one still kept ages out. Any row of an episode
/// past its age expires it: a newer row naming another source or time must not keep it.
pub fn expired(
    episodes: &[RecordBatch],
    policy: &retention::Retention,
    now: i64,
) -> (HashSet<String>, Option<i64>) {
    let mut gone = HashSet::new();
    let mut next: Option<i64> = None;
    if policy.rules.is_empty() {
        return (gone, next);
    }
    for b in episodes {
        let (id, source) = (strings(b, "episode_id"), strings(b, "source"));
        let at = timestamps(b, "occurred_at");
        for i in 0..b.num_rows() {
            let Some(age) = policy.max_age_us(&source[i]) else {
                continue;
            };
            let end = at[i].unwrap_or_default().saturating_add(age);
            if end <= now {
                gone.insert(id[i].clone());
            } else if next.is_none_or(|n| end < n) {
                next = Some(end);
            }
        }
    }
    (gone, next)
}

fn retention_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("body", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

/// Audiences a summary was asked for ([`AGG_REQUESTS`]).
fn agg_requests_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("goal", true, PrimitiveType::String),
        ("subject", true, PrimitiveType::String),
        // `for:` and the reader's ACL tokens, `+`-joined (`for:group:sales+user:amy@acme.com`).
        ("audience", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

fn aggregates_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("goal", true, PrimitiveType::String),
        ("subject", true, PrimitiveType::String),
        // item_status | element | flag
        ("kind", true, PrimitiveType::String),
        ("key", true, PrimitiveType::String),
        ("value", true, PrimitiveType::String),
        ("note", false, PrimitiveType::String),
        // The fact ids it rests on, comma-joined.
        ("cites", false, PrimitiveType::String),
        // Every episode of the batch it was derived from: a reader must see them all to see the row.
        ("episodes", true, PrimitiveType::String),
        ("as_of", true, PrimitiveType::Timestamptz),
        ("aggregator", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        // Who the run was for: `*` (every episode about the subject) or the ACL entry whose episodes it
        // read. Absent on runs from before audiences: those were for everyone.
        ("audience", false, PrimitiveType::String),
        // What the run's model call cost (every row of a run says the same).
        ("input_tokens", false, PrimitiveType::Long),
        ("output_tokens", false, PrimitiveType::Long),
    ])
}

fn qa_log_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        // One answer's rows share it; the newest is the answer as it stands (a later rating).
        ("answer_id", true, PrimitiveType::String),
        ("asker", true, PrimitiveType::String),
        ("goal", false, PrimitiveType::String),
        ("question", true, PrimitiveType::String),
        ("answer", false, PrimitiveType::String),
        // helpful | not_helpful
        ("rating", false, PrimitiveType::String),
        // The fact ids the answer cited, comma-joined, and the episodes they come from.
        ("cited", true, PrimitiveType::String),
        ("episodes", true, PrimitiveType::String),
        ("asked_at", true, PrimitiveType::Timestamptz),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        // A run's reward (`record_run`, `reward_run`), -1 to 1, and why; set when its outcome is known.
        ("reward", false, PrimitiveType::Double),
        ("reward_reason", false, PrimitiveType::String),
        // `run` for a run's entry, `session` for an agent session's (`crate::sessions`); none for an answer.
        ("kind", false, PrimitiveType::String),
        // A session's: the harness it ran in, its arm (`advice`, or `holdout`: advice routed but withheld),
        // the advice situations served and withheld (comma-joined), the episode holding the conversation so far
        // while it is open (the asker's own),
        // when it ended, the judge's verdicts (JSON), and the ACL its transcript episode is kept to.
        ("harness", false, PrimitiveType::String),
        ("arm", false, PrimitiveType::String),
        ("served", false, PrimitiveType::String),
        ("withheld", false, PrimitiveType::String),
        ("conversation", false, PrimitiveType::String),
        ("ended_at", false, PrimitiveType::Timestamptz),
        ("verdicts", false, PrimitiveType::String),
        ("acl", false, PrimitiveType::String),
        // How it ended: `agent` (end_session), `idle` (the server, once it went idle), or `cut` (its hook, where
        // the next message started another task).
        ("ended_by", false, PrimitiveType::String),
        // The advice ops fired in it mid-run (`get_advice` with an event), as a JSON array of
        // `<kind>:<tool>:<situation>:<op>` strings.
        ("fires", false, PrimitiveType::String),
        // The branch its writes land on, where its org gives each session one (`session_branches`).
        ("branch", false, PrimitiveType::String),
        // The version of each advice note it was served (JSON: note key → the note document's episode id), so its
        // judge reads what the agent read.
        ("served_versions", false, PrimitiveType::String),
        // What each advice lookup in it came to (JSON: the newest 50, each its moment, outcome, the line routed to
        // and the scores), so admins see when advice is served and when it isn't.
        ("lookups", false, PrimitiveType::String),
        // The pull requests it opened or pushed to, read from its transcript, each with what later came of it
        // (JSON: repo, number or branch, how it was linked, and its events: merged, closed, reverted, regression).
        ("prs", false, PrimitiveType::String),
        // The harness's own id for the conversation it ran in: a conversation the harness split into several
        // sessions (at a compaction, or after it went idle) has the same one on each, so they read as one.
        ("thread", false, PrimitiveType::String),
        // Where an eval runs it, its split: `train` (it teaches advice by the reward its caller gives) or `test` (it
        // reads advice and teaches nothing).
        ("split", false, PrimitiveType::String),
        // The skills its agent loaded itself (a Claude Code `Skill` call), as a JSON array of their names, read from
        // its transcript as it ended: what a repository's skills are graded by.
        ("skills", false, PrimitiveType::String),
        // The repository it ran in, by name (its hook's `repo`): what advice learned from it applies to.
        ("repo", false, PrimitiveType::String),
        // What its model calls used (JSON: per model the tokens read, cached and written, and the calls; and the tool
        // calls), as its hook client read them from the harness's transcript: what the org's savings estimate compares.
        ("usage", false, PrimitiveType::String),
        // The connectors' costly answers its agent read (JSON: per connector and tool, the answers and their
        // tokens), counted from its trace as it ended: names and counts alone, never what came back.
        ("answers", false, PrimitiveType::String),
        // What it was about where neither routing nor the learn said (`crate::session_topics`): one of its team's
        // kinds of task, a situation's key or a category's slug; empty where none fitted.
        ("topic", false, PrimitiveType::String),
        // Its place in its conversation, where the hooks cut one conversation into one session per task (JSON: the
        // session of the task before it, and the transcript entries it covers, `from` and `to`).
        ("span", false, PrimitiveType::String),
        // The name its harness gave the conversation (Claude Code's own title, or the person's `/rename`), as its
        // hook client read it from the transcript: what Studio shows it by.
        ("name", false, PrimitiveType::String),
        // What memory's reads stood in for in it (JSON: per kind of read, the reads, facts served and used, and the
        // episodes the facts came from by id with their uses), as Home's reuse counts them: counts and ids alone.
        ("reuse", false, PrimitiveType::String),
        // Its handover arm, drawn at its start apart from its advice arm: `handover` (handed its person's recent
        // sessions) or `holdout` (handed none).
        ("handover_arm", false, PrimitiveType::String),
        // What its start handed it of its person's recent sessions (JSON: `handed` and, in the holdout, `withheld`,
        // each a session's id and harness, and `chars`, the length of the list sent): ids alone, never their text.
        ("handover", false, PrimitiveType::String),
        // What its advice arm withholds, as drawn at its start while a holdout ran in its scope: `2`, its holdout arm
        // is handed nothing memory holds (none: no holdout ran, or a row from before, whose holdout withheld the
        // team's notes alone).
        ("arm_version", false, PrimitiveType::String),
        // The session's own records its person forgot with some of its conversation (comma-joined ids), on the row the
        // server wrote then and every later row of the session: only such rows stand once a record is forgotten.
        ("replaces", false, PrimitiveType::String),
        // On a session's row the server wrote on its own (closing it idle, its counts, grades and verdicts): the time
        // of the row it was made from, past which any other row of the session stands over it. Null on a step's.
        ("made_from_at", false, PrimitiveType::Timestamptz),
    ])
}

fn feedback_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("fact_id", true, PrimitiveType::String),
        ("giver", true, PrimitiveType::String),
        // positive | negative | very_negative
        ("signal", true, PrimitiveType::String),
        ("reason", false, PrimitiveType::String),
        // The episodes the fact comes from, comma-joined: erasing one erases the feedback.
        ("episodes", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

fn retractions_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        // Exactly one of these per row: an episode (by id or source), a fact, or every commit an extractor
        // (an actor prefix: `extract:<model>@g1/schema:<name>@v2`) made before the row was recorded.
        ("episode_id", false, PrimitiveType::String),
        ("source", false, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        ("fact_id", false, PrimitiveType::String),
        ("actor_prefix", false, PrimitiveType::String),
        // True on an episode id a newer version of its source replaced (`replaces_source`): written again
        // later, it is current again. Null on every delete, and on every row written before it existed.
        ("superseded", false, PrimitiveType::Boolean),
        // True on an episode id a delete by prefix took without holding it back (`"hold": false`): a purge deletes
        // it, and written again later it is current again. Null on every other row.
        ("released", false, PrimitiveType::Boolean),
    ])
}

fn installations_schema() -> Result<Schema> {
    schema(&[
        ("at", true, PrimitiveType::Timestamptz),
        ("actor", true, PrimitiveType::String),
        ("op", true, PrimitiveType::String),
        ("installation_id", true, PrimitiveType::String),
        ("provider", false, PrimitiveType::String),
        ("group_ref", false, PrimitiveType::String),
        ("on_behalf_of", false, PrimitiveType::String),
    ])
}

fn key_usage_schema() -> Result<Schema> {
    schema(&[
        ("sha256", true, PrimitiveType::String),
        ("org", true, PrimitiveType::String),
        ("name", true, PrimitiveType::String),
        ("used_at", true, PrimitiveType::Timestamptz),
    ])
}

fn directory_snapshot_schema() -> Result<Schema> {
    schema(&[
        ("at", true, PrimitiveType::Timestamptz),
        ("events", true, PrimitiveType::Long),
        ("digest", true, PrimitiveType::String),
        ("format", true, PrimitiveType::Long),
        ("state", true, PrimitiveType::String),
        ("taken_at", true, PrimitiveType::Timestamptz),
        ("actor", true, PrimitiveType::String),
        // `directory::Snapshot::seal`; none: unsealed.
        ("seal", false, PrimitiveType::String),
    ])
}

fn directory_schema() -> Result<Schema> {
    schema(&[
        ("at", true, PrimitiveType::Timestamptz),
        ("actor", true, PrimitiveType::String),
        ("op", true, PrimitiveType::String),
        ("org", true, PrimitiveType::String),
        ("team", false, PrimitiveType::String),
        ("user", false, PrimitiveType::String),
        ("role", false, PrimitiveType::String),
        ("detail", false, PrimitiveType::String),
        // The change's format (`directory::EVENT_VERSION`); rows from before versions have none: 1.
        ("version", false, PrimitiveType::Long),
    ])
}

fn schemas_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("name", true, PrimitiveType::String),
        ("version", true, PrimitiveType::String),
        ("body", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

fn extractions_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("episode_id", true, PrimitiveType::String),
        ("extractor", true, PrimitiveType::String),
        ("facts", true, PrimitiveType::Long),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        // What the read cost, as the model's API counted it (reads since costs were kept). Like `recorded_at`, kept in
        // storage only: the table cache doesn't hold it, as no reader of the cached records reads it ([`coded`]).
        ("input_tokens", false, PrimitiveType::Long),
        ("output_tokens", false, PrimitiveType::Long),
        // What the read cost in US dollars, as its API billed it or, failing that, at list price
        // (`memstore::fact_reuse`); kept in storage only, as the tokens are.
        ("cost_usd", false, PrimitiveType::Double),
    ])
}

fn quotes_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("fact_id", true, PrimitiveType::String),
        ("quote", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

/// A verbatim span of `body` supporting a fact: the sentence (ending at `.`, `!` or `?` followed
/// by whitespace, so `features.csv_export` and URLs stay whole) or line, cut to 300 bytes, sharing
/// the most distinct words of three or more letters with `fact`. None unless it shares at least
/// two such words, or one when the fact has only one, and is at least 12 characters long.
// ponytail: word overlap, no stemming; an LLM pass would pick better spans for paraphrased facts.
pub fn find_quote(body: &str, fact: &str) -> Option<String> {
    let words = |s: &str| -> HashSet<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() >= 3)
            .map(str::to_lowercase)
            .collect()
    };
    let want = words(fact);
    let need = want.len().min(2);
    if need == 0 {
        return None;
    }
    let mut best: Option<(usize, &str)> = None;
    let mut spans = vec![];
    let mut start = 0;
    let mut chars = body.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let next_is_space = chars.peek().is_none_or(|(_, n)| n.is_whitespace());
        if c == '\n' || (matches!(c, '.' | '!' | '?') && next_is_space) {
            spans.push(&body[start..i + c.len_utf8()]);
            start = i + c.len_utf8();
        }
    }
    spans.push(&body[start..]);
    for span in spans {
        let mut span = span.trim();
        if span.len() > 300 {
            let mut end = 300;
            while !span.is_char_boundary(end) {
                end -= 1;
            }
            span = &span[..end];
        }
        let n = words(span).intersection(&want).count();
        if n >= need
            && span.chars().filter(|c| c.is_alphanumeric()).count() >= 12
            && best.is_none_or(|(m, _)| n > m)
        {
            best = Some((n, span));
        }
    }
    best.map(|(_, s)| s.to_string())
}

fn facts_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("fact_id", true, PrimitiveType::String),
        ("entity", true, PrimitiveType::String),
        ("predicate", true, PrimitiveType::String),
        ("value", true, PrimitiveType::String),
        ("valid_from", true, PrimitiveType::Timestamptz),
        ("valid_to", false, PrimitiveType::Timestamptz),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        ("source_episodes", true, PrimitiveType::String),
        ("quote", false, PrimitiveType::String),
        // Typed columns (scopes with a schema); older rows read them as null.
        ("entity_type", false, PrimitiveType::String),
        ("value_type", false, PrimitiveType::String),
        ("value_num", false, PrimitiveType::Double),
        ("value_ts", false, PrimitiveType::Timestamptz),
        ("value_ref", false, PrimitiveType::String),
        // Where the fact comes from and how its time is known; older rows read them as null.
        ("unit", false, PrimitiveType::String),
        ("cite", false, PrimitiveType::String),
        ("time_basis", false, PrimitiveType::String),
        // `,a,b,`: see `tags_column`.
        ("tags", false, PrimitiveType::String),
    ])
}

fn schema(cols: &[(&str, bool, PrimitiveType)]) -> Result<Schema> {
    let fields = cols.iter().enumerate().map(|(i, (name, required, ty))| {
        let id = i as i32 + 1;
        let ty = Type::Primitive(ty.clone());
        Arc::new(if *required {
            NestedField::required(id, *name, ty)
        } else {
            NestedField::optional(id, *name, ty)
        })
    });
    Ok(Schema::builder().with_fields(fields).build()?)
}

/// How an append treats a lost race on the table's snapshot.
#[derive(Clone, Copy, PartialEq)]
pub enum OnConflict {
    /// Data tables: appends commute, so re-commit the same files onto the newer snapshot.
    Recommit,
    /// The ledger: fail, so the caller recomputes parents from the newer snapshot (CAS).
    Fail,
}

/// Columns are matched to the table's current schema by name, so a table evolved by a newer
/// writer still takes an older writer's rows (its new optional columns are null) and a column
/// order change never shifts values. A writer's column the table lacks is an error unless it is
/// all null, so typed values are never silently dropped by a table nobody evolved.
pub async fn append(
    catalog: &dyn Catalog,
    table: &Table,
    columns: Vec<(&str, ArrayRef)>,
    on_conflict: OnConflict,
) -> Result<()> {
    appended(catalog, table, columns, on_conflict)
        .await
        .map(|_| ())
}

/// [`phases::mark`] for an append to the ledger, whose steps its log line shows ([`LedgerSteps`]). Other tables'
/// appends run many at once in one request, whose line they would fill.
fn mark_ledger(table: &Table, step: &'static str) {
    let ident = table.identifier();
    if ident.name() == LEDGER && ident.namespace().to_url_string() == SYSTEM_NS {
        phases::mark(step);
    }
}

/// [`append`], answering the table as committed (for [`Store::wrote`]).
pub async fn appended(
    catalog: &dyn Catalog,
    table: &Table,
    columns: Vec<(&str, ArrayRef)>,
    on_conflict: OnConflict,
) -> Result<Table> {
    // A column the table gained after it was cached here (this process's evolution, or another's): the table
    // as the catalog has it now.
    let fresh;
    let table = match columns.iter().any(|(name, c)| {
        c.null_count() < c.len()
            && table
                .metadata()
                .current_schema()
                .field_by_name(name)
                .is_none()
    }) {
        true => {
            fresh = catalog.load_table(table.identifier()).await?;
            &fresh
        }
        false => table,
    };
    let written = Written::of(table, columns).await?;
    mark_ledger(table, "files written");
    commit_files(catalog, table, vec![written], on_conflict).await
}

/// On a table whose files no snapshot names were deleted: the sequence number of the empty snapshot that delete made
/// first. An append's files begun on an older snapshot may be among them ([`Written::may_be_gone`]).
pub(crate) const FILES_CLEARED_PROP: &str = "memstore.files-cleared-at";

/// How old an append's files may be when they are committed: far less than any age a file no snapshot names is deleted
/// at. Older ones are written again.
const FILES_FRESH: Duration = Duration::from_secs(60 * 60);

/// Rows of an append and the data files they were written to, not committed yet.
struct Written {
    rows: Vec<(String, ArrayRef)>,
    files: Vec<iceberg::spec::DataFile>,
    /// The table's last sequence number, read before the files were begun.
    seq: i64,
    /// When they were begun.
    at: std::time::SystemTime,
}

impl Written {
    async fn of(table: &Table, rows: Vec<(&str, ArrayRef)>) -> Result<Written> {
        let (seq, at) = (
            table.metadata().last_sequence_number(),
            std::time::SystemTime::now(),
        );
        let files = write_data_files(table, rows.clone(), None).await?;
        let rows = rows.into_iter().map(|(n, c)| (n.to_string(), c)).collect();
        Ok(Written {
            rows,
            files,
            seq,
            at,
        })
    }

    /// The same rows in new files, as `table` is now; the old files go.
    async fn again(&self, table: &Table) -> Result<Written> {
        let rows = self.rows.iter().map(|(n, c)| (n.as_str(), c.clone()));
        let new = Written::of(table, rows.collect()).await?;
        self.delete(table).await;
        Ok(new)
    }

    /// Whether the files may have been deleted as files `table` doesn't name, so mustn't be committed to it. By the
    /// wall clock, which goes on while the machine sleeps; one set back since can't tell, so they may.
    fn may_be_gone(&self, table: &Table) -> bool {
        let cleared = table.metadata().properties().get(FILES_CLEARED_PROP);
        cleared.is_some_and(|n| n.parse::<i64>().map_or(true, |n| n > self.seq))
            || self.at.elapsed().map_or(true, |age| age >= FILES_FRESH)
    }

    /// Best effort: only for files no commit can name.
    async fn delete(&self, table: &Table) {
        for f in &self.files {
            let _ = table.file_io().delete(f.file_path()).await;
        }
    }
}

/// Scopes (by namespace) an append found made again under the same name while it was under way, and when: a copy of
/// one of their tables cached before then is no base to append to ([`Store::write_target`]).
static MADE_AGAIN: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
    std::sync::LazyLock::new(Default::default);

/// The memory each commit under way here writes its rows to ([`Store::same_memory`]), by the uuid of its governance
/// table, which every commit to main reads again before its ledger row.
static WRITTEN_TO: std::sync::LazyLock<Mutex<HashMap<String, uuid::Uuid>>> =
    std::sync::LazyLock::new(Default::default);

/// Most commits [`WRITTEN_TO`] remembers; past it, it starts again.
const WRITTEN_TO_MAX: usize = 10_000;

fn made_again_since(ns: &str, at: Instant) -> bool {
    MADE_AGAIN.lock().unwrap().get(ns).is_some_and(|m| *m >= at)
}

/// Commit `parts`, written for `table`, as one append ([`appended`]'s commit and its retries). One that fails with every
/// try refused for sure deletes its files: nothing names them, and a forget or a purge can't reach them. They stay when
/// a try may have landed: after a lost answer, or refused when the table can't tell ([`shows_all_since`], [`named_since`]).
/// With the namespace gone from the catalog they go whatever the tries say, and every try's manifest and list with them.
async fn commit_files(
    catalog: &dyn Catalog,
    table: &Table,
    mut parts: Vec<Written>,
    on_conflict: OnConflict,
) -> Result<Table> {
    let (mut unsure, mut manifests, mut lists) = (false, vec![], vec![]);
    let done = commit_tries(
        catalog,
        table,
        &mut parts,
        on_conflict,
        &mut unsure,
        &mut manifests,
        &mut lists,
    )
    .await;
    if done.is_err() {
        let gone = is_gone(catalog, table).await.unwrap_or(false);
        if gone || !unsure {
            for p in &parts {
                p.delete(table).await;
            }
        }
        if gone {
            for m in manifests.iter().chain(&lists) {
                let _ = table.file_io().delete(m).await;
            }
        }
    }
    done.map_err(retry::heard)
}

/// Whether the memory `table` is of was deleted: the catalog, asked now, says it has no such namespace. A table missing
/// from a namespace that is there proves nothing: one renamed aside is put back. An error where the catalog can't say.
async fn is_gone(catalog: &dyn Catalog, table: &Table) -> Result<bool> {
    Ok(!catalog
        .namespace_exists(table.identifier().namespace())
        .await?)
}

/// [`commit_files`]' tries. `unsure`: whether one may have landed. `manifests`: the one each try wrote; one the table
/// names shows that the append landed. `lists`: the manifest list each try sent.
async fn commit_tries(
    catalog: &dyn Catalog,
    table: &Table,
    parts: &mut [Written],
    on_conflict: OnConflict,
    unsure: &mut bool,
    manifests: &mut Vec<String>,
    lists: &mut Vec<String>,
) -> Result<Table> {
    // Every snapshot this append makes carries its id: a commit whose answer was lost is found by it, in any snapshot
    // the table still has (not only the current one: a rewrite may have replaced it since).
    let append_id = uuid::Uuid::new_v4().to_string();
    let props = HashMap::from([(APPEND_ID_PROP.to_string(), append_id.clone())]);
    let uuid = table.metadata().uuid();
    // Whether a try that was sent may have landed, or land yet.
    let mut open = false;
    // The tries refused whose files are still there.
    let mut refused_tries: Vec<Refused> = vec![];
    let load = || async { Ok(catalog.load_table(table.identifier()).await?) };
    let mut table = match on_conflict {
        // `table` may be a cached copy: as the catalog has it now.
        OnConflict::Recommit => with_retries(load).await?,
        OnConflict::Fail => table.clone(),
    };
    for attempt in 0u32.. {
        if on_conflict == OnConflict::Recommit {
            // Deleted and made again under this name: the rows were the old one's. Its deletion took the files, and
            // whoever sends them to the new one is checked against that.
            if table.metadata().uuid() != uuid {
                let ns = table.identifier().namespace().to_url_string();
                MADE_AGAIN.lock().unwrap().insert(ns, Instant::now());
                eprintln!(
                    "an append to {} failed: the table was made again meanwhile",
                    table.identifier()
                );
                anyhow::bail!(retry::MADE_AGAIN);
            }
            if parts.iter().any(|p| p.may_be_gone(&table)) {
                // An earlier try may have landed: written again, the rows could be there twice.
                if *unsure {
                    eprintln!(
                        "an append to {} failed: a try may have landed, and its files may be gone",
                        table.identifier()
                    );
                    anyhow::bail!(retry::OUTCOME_UNKNOWN);
                }
                for p in parts.iter_mut().filter(|p| p.may_be_gone(&table)) {
                    *p = p.again(&table).await?;
                }
            }
        }
        let files: Vec<_> = parts.iter().flat_map(|p| p.files.clone()).collect();
        // A manifest path of this try's own: refused for sure, it is deleted (its column bounds hold our values).
        let commit_uuid = uuid::Uuid::now_v7();
        manifests.push(format!(
            "{}/metadata/{commit_uuid}-m0.avro",
            table.metadata().location().trim_end_matches('/')
        ));
        let tx = Transaction::new(&table);
        // No duplicate scan: it reads every manifest of the table on every append, and our files are fresh UUIDs.
        let tx = tx
            .fast_append()
            .with_check_duplicate(false)
            .set_commit_uuid(commit_uuid)
            .set_snapshot_properties(props.clone())
            .add_data_files(files)
            .apply(tx)?;
        // On exactly this snapshot, once: the library's own retry would commit the files to a newer one unchecked.
        let pinned = PinnedCatalog::of(catalog, table.clone());
        let done = tx.commit(&pinned).await;
        mark_ledger(&table, if done.is_ok() { "landed" } else { "refused" });
        let list = pinned.sent();
        lists.extend(list.clone());
        let e = match done {
            Ok(after) => {
                let landed = after.metadata().current_snapshot_id();
                delete_refused(&after, &append_id, landed, &mut refused_tries).await;
                trim_history(catalog, &table, &after).await;
                return Ok(after);
            }
            Err(e) => anyhow::Error::from(e),
        };
        // The snapshot this try was made on had its files deleted by a compaction that landed meanwhile (its sweep
        // deletes them at once): the new snapshot's manifest list is built from the parent's, which is gone, so the
        // try failed before anything was sent to the catalog. That is a lost race like any other writer's commit:
        // said as a refused commit, so the table is read again and a compare-and-set caller re-plans.
        let unsent = retry::is_swept(&e);
        let e = match unsent {
            true => anyhow::Error::from(iceberg::Error::new(
                iceberg::ErrorKind::CatalogCommitConflicts,
                format!(
                    "the table was compacted under this commit, its snapshot's files are gone: {e:#}"
                ),
            )),
            false => e,
        };
        let conflict = is_commit_conflict(&e);
        // Refused, but a request sent twice on its way is refused the second time, landed: only the table, below, can
        // say that nothing names this try's files.
        let refused = conflict || retry::is_throttled(&e);
        let unsure_before = std::mem::replace(unsure, true);
        if !(conflict || is_transient(&e) || commit_state_unknown(&e)) {
            return Err(e);
        }
        // The catalog may have applied a commit whose response was lost (a 5xx, or "commit
        // state unknown"). Resolve that before retrying, or a retry could commit twice.
        // A lost race waits as the library's own retries do: 100, 200, 400 and 800 ms, then a short wait and again.
        let ms = match attempt % 5 {
            n @ 0..=3 if conflict && on_conflict == OnConflict::Recommit => 100 << n,
            _ => 10 + (uuid::Uuid::new_v4().as_u128() % 40) as u64 * (attempt.min(8) as u64 + 1),
        };
        tokio::time::sleep(Duration::from_millis(ms)).await;
        let fresh = with_retries(load).await?;
        mark_ledger(&table, "read again");
        if tagged(&fresh, APPEND_ID_PROP, &append_id) {
            return Ok(fresh);
        }
        let landed = match shows_all_since(&fresh, &table) {
            true => Some(false),
            false => named_since(&fresh, &table, manifests).await,
        };
        if landed == Some(true) {
            return Ok(fresh);
        }
        // Refused for another's commit, and the table shows none: it was read as of before that commit, which may be
        // this very one.
        let moved =
            fresh.metadata().last_sequence_number() > table.metadata().last_sequence_number();
        let refused = unsent || refused && (moved || !conflict);
        if refused && landed == Some(false) {
            *unsure = unsure_before;
            let manifest = manifests.last().expect("this try's").clone();
            match unsent {
                true => {
                    let _ = table.file_io().delete(&manifest).await;
                }
                false => refused_tries.push(Refused {
                    made_on: (uuid, table.metadata().current_snapshot_id()),
                    manifest,
                    list,
                }),
            }
            delete_refused(&fresh, &append_id, None, &mut refused_tries).await;
        }
        open |= !(unsent || refused && landed == Some(false));
        // Committed again, the rows could be there twice. (Made again: said above, with the table loaded.)
        if landed.is_none()
            && open
            && on_conflict == OnConflict::Recommit
            && fresh.metadata().uuid() == uuid
        {
            eprintln!(
                "an append to {} failed: a try may have landed, and a rewrite since hides whether it did",
                table.identifier()
            );
            anyhow::bail!(retry::OUTCOME_UNKNOWN);
        }
        if attempt >= 400 {
            return Err(e);
        }
        match (conflict, on_conflict) {
            // An append whose time is up wasn't sent again, so nothing says that a try before it can't land yet.
            (true, OnConflict::Fail) if open && loads::out_of_time() => {
                anyhow::bail!(retry::OUTCOME_UNKNOWN)
            }
            // The ledger's compare-and-set lost a race: the caller recomputes parents and writes new files.
            (true, OnConflict::Fail) => return Err(e),
            // Data appends commute: re-commit the same files onto the newer snapshot.
            (_, OnConflict::Recommit) => table = fresh,
            // Not committed, and no one else moved the ledger: retry against our snapshot.
            (false, OnConflict::Fail) => {}
        }
    }
    unreachable!()
}

/// [`append`] with [`OnConflict::Recommit`], for tables many requests append to at once (the spans and calls every
/// OTLP export writes): each caller writes its own files, and the files of callers waiting on the same table are
/// committed together, one commit at a time per table. Appended one commit each, concurrent callers lose the
/// table's compare-and-set to one another and retry in turn: 64 exports at once spent seconds each queued there.
/// The commit runs on a task of its own, so a caller that goes away never leaves the others it carries uncommitted.
pub async fn append_together(
    catalog: Arc<dyn Catalog>,
    table: &Table,
    columns: Vec<(&str, ArrayRef)>,
) -> Result<()> {
    type Waiting = (
        Written,
        tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
    );
    #[derive(Default)]
    struct Group {
        waiting: Mutex<Vec<Waiting>>,
        turn: Arc<tokio::sync::Mutex<()>>,
    }
    static GROUPS: std::sync::LazyLock<Mutex<HashMap<String, Arc<Group>>>> =
        std::sync::LazyLock::new(Default::default);
    // A column the table gained after it was cached here: the table as the catalog has it now ([`appended`]).
    let fresh;
    let table = match columns.iter().any(|(name, c)| {
        c.null_count() < c.len()
            && table
                .metadata()
                .current_schema()
                .field_by_name(name)
                .is_none()
    }) {
        true => {
            fresh = catalog.load_table(table.identifier()).await?;
            &fresh
        }
        false => table,
    };
    let written = Written::of(table, columns).await?;
    // Grouped only with appends to this very table (not another catalog's, or an earlier one of the same name) written
    // under the same schema.
    let key = format!(
        "{:p}|{}|{}|{}",
        Arc::as_ptr(&catalog),
        table.metadata().uuid(),
        table.identifier(),
        table.metadata().current_schema_id()
    );
    let group = GROUPS.lock().unwrap().entry(key).or_default().clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    group.waiting.lock().unwrap().push((written, tx));
    let table = table.clone();
    // On a task of its own, which answers every caller it carries; this caller is answered by whichever turn takes
    // its files, possibly an earlier one than its own task's.
    tokio::spawn(async move {
        let _turn = group.turn.lock().await;
        // Every file queued by now, this caller's among them unless an earlier turn took it.
        let batch = std::mem::take(&mut *group.waiting.lock().unwrap());
        if batch.is_empty() {
            return;
        }
        let (parts, heard): (Vec<_>, Vec<_>) = batch.into_iter().unzip();
        let done = commit_files(&*catalog, &table, parts, OnConflict::Recommit).await;
        let done = done.map(|_| ()).map_err(|e| format!("{e:#}"));
        for tx in heard {
            let _ = tx.send(done.clone());
        }
    });
    rx.await
        .map_err(|_| anyhow::anyhow!("the commit carrying these rows stopped before it ended"))?
        .map_err(|e| retry::heard(anyhow::Error::msg(e)))
}

/// Where new data files go: the table's data location, or a directory of their own (a rewrite's).
#[derive(Clone)]
enum DataDir {
    Default(DefaultLocationGenerator),
    Under(String),
}

impl iceberg::writer::file_writer::location_generator::LocationGenerator for DataDir {
    fn generate_location(
        &self,
        partition_key: Option<&iceberg::spec::PartitionKey>,
        file_name: &str,
    ) -> String {
        match self {
            DataDir::Default(g) => g.generate_location(partition_key, file_name),
            DataDir::Under(d) => format!("{d}/{file_name}"),
        }
    }
}

/// The snapshot summary property naming the append that made it ([`append`]).
const APPEND_ID_PROP: &str = "memstore.append-id";

/// Whether a snapshot `table` still has carries `key` = `id` in its summary.
pub(crate) fn tagged(table: &Table, key: &str, id: &str) -> bool {
    table.metadata().snapshots().any(|s| {
        s.summary()
            .additional_properties
            .get(key)
            .is_some_and(|v| v == id)
    })
}

/// A try that was refused ([`commit_tries`]), and what it wrote.
struct Refused {
    /// The table's uuid, and the snapshot the try was made on (none in a table without any).
    made_on: (uuid::Uuid, Option<i64>),
    manifest: String,
    /// The list that names the manifest, for this try's snapshot alone: none when its name isn't known.
    list: Option<String>,
}

impl Refused {
    /// Whether `now` shows that the try didn't land and never will: a try lands only right after the snapshot it was
    /// made on, `now`'s snapshots lead back to that one, parent by parent, with one or more since, and none in `now` is
    /// of the append `append_id` but `landed`, a later try's. The one it was made on may itself be gone (a compaction
    /// expires it at once): the next one names it as its parent. With another missing on the way, or `now` read as of
    /// before a commit since, nothing tells.
    fn never_lands(&self, now: &Table, append_id: &str, landed: Option<i64>) -> bool {
        let meta = now.metadata();
        let ours = |s: &iceberg::spec::SnapshotRef| {
            let id = s.summary().additional_properties.get(APPEND_ID_PROP);
            id.is_some_and(|id| id == append_id) && Some(s.snapshot_id()) != landed
        };
        let after_base = |s: &iceberg::spec::SnapshotRef| s.parent_snapshot_id() == self.made_on.1;
        meta.uuid() == self.made_on.0
            && line(now).iter().any(after_base)
            && !meta.snapshots().any(ours)
    }
}

/// Delete what those of `refused` wrote that never land, as `now` shows ([`Refused::never_lands`]). The others' stays.
async fn delete_refused(
    now: &Table,
    append_id: &str,
    landed: Option<i64>,
    refused: &mut Vec<Refused>,
) {
    for r in refused.extract_if(.., |r| r.never_lands(now, append_id, landed)) {
        for f in std::iter::once(&r.manifest).chain(&r.list) {
            let _ = now.file_io().delete(f).await;
        }
    }
}

/// Whether `now` still has every snapshot made since `then`, so that a commit made on `then` that isn't among them
/// ([`tagged`]) never landed, and nothing names its files. If not, or if the table was made again, it may have landed
/// and its snapshot been expired since: a request sent twice on its way is refused the second time. Each snapshot takes
/// the table's next sequence number, so one gone is a number missing.
fn shows_all_since(now: &Table, then: &Table) -> bool {
    let (now, then) = (now.metadata(), then.metadata());
    let made = now.last_sequence_number() - then.last_sequence_number();
    let kept = now
        .snapshots()
        .filter(|s| s.sequence_number() > then.last_sequence_number())
        .count();
    now.uuid() == then.uuid()
        && now.format_version() != FormatVersion::V1 // numbers none of them
        && i64::try_from(kept) == Ok(made)
}

/// Whether an append that wrote `manifests`, the last on `then`, is in `now`, when snapshots made since are gone
/// ([`shows_all_since`]): appends keep the manifests there are, so the table's own list tells. None if it can't: a
/// rewrite since, which puts new manifests in place of those there, the table made again, or its list not read.
async fn named_since(now: &Table, then: &Table, manifests: &[String]) -> Option<bool> {
    let (at, before) = (now.metadata(), then.metadata());
    if at.uuid() != before.uuid() {
        return None;
    }
    let list = manifest_list(now, at.current_snapshot()?).await.ok()??;
    let named = |m: &iceberg::spec::ManifestFile| manifests.contains(&m.manifest_path);
    if list.entries().iter().any(named) {
        return Some(true);
    }
    // The newest rewrite's snapshot is always kept ([`History`]).
    let rewritten = offboard::newest_rewrite(now)
        .is_some_and(|s| before.snapshot_by_id(s.snapshot_id()).is_none());
    (!rewritten).then_some(false)
}

/// Rows per Parquet row group of a data file we write.
const ROW_GROUP_ROWS: usize = 128 * 1024;

/// How every data file is written. parquet-rs defaults to no compression and row groups of a million rows: a
/// compacted facts table was one 173 MB file, every column stored raw, all 546k rows in one row group, and a cold
/// load fetched all 173 MB. zstd at level 3 (the same file is 38 MB) and row groups of 128k rows (the writer
/// buffers one row group at a time, so a compaction no longer holds the whole encoded file in memory as well);
/// page statistics and the page index stay as the defaults write them. Files written before stay readable as they
/// are: the codec and the row groups are in each file's own footer.
fn data_file_properties() -> parquet::file::properties::WriterProperties {
    use parquet::basic::{Compression, ZstdLevel};
    parquet::file::properties::WriterProperties::builder()
        .set_compression(Compression::ZSTD(
            ZstdLevel::try_new(3).expect("3 is a valid zstd level"),
        ))
        .set_max_row_group_row_count(Some(ROW_GROUP_ROWS))
        .build()
}

/// Write `columns` as new data files of `table` (matched to its current schema by name, as [`append`]
/// takes them), without committing them.
pub(crate) async fn write_data_files(
    table: &Table,
    columns: Vec<(&str, ArrayRef)>,
    dir: Option<&str>,
) -> Result<Vec<iceberg::spec::DataFile>> {
    let arrow_schema = Arc::new(schema_to_arrow_schema(table.metadata().current_schema())?);
    let batch = table_batch(table, arrow_schema, columns)?;
    // A failed write leaves at most an unreferenced file; write a fresh one.
    with_retries(|| async {
        let mut writer = DataFileWriterBuilder::new(data_files_writer(table, dir)?)
            .build(None)
            .await?;
        writer.write(batch.clone()).await?;
        Ok(writer.close().await?)
    })
    .await
}

/// `columns` as a batch of `table`'s current schema (`arrow_schema`), matched by name as [`append`] takes them.
pub(crate) fn table_batch(
    table: &Table,
    arrow_schema: arrow_schema::SchemaRef,
    columns: Vec<(&str, ArrayRef)>,
) -> Result<RecordBatch> {
    let rows = columns.first().map_or(0, |(_, c)| c.len());
    let mut named: HashMap<&str, ArrayRef> = columns.into_iter().collect();
    let ordered = arrow_schema
        .fields()
        .iter()
        .map(|field| match named.remove(field.name().as_str()) {
            Some(c) => Ok(c),
            None if field.is_nullable() => Ok(arrow_array::new_null_array(field.data_type(), rows)),
            None => anyhow::bail!(
                "no value for required column {} of {}",
                field.name(),
                table.identifier()
            ),
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some((name, _)) = named.iter().find(|(_, c)| c.null_count() < c.len()) {
        let of = table.identifier();
        if may_lack(of.name(), name) {
            return Err(NoColumn(format!("{of} has no column {name}")).into());
        }
        anyhow::bail!("{of} has no column {name}; run ensure_scope to evolve it");
    }
    Ok(RecordBatch::try_new(arrow_schema, ordered)?)
}

/// A rolling writer of new data files of `table` (in `dir`, else its data location), each as big as the writer's
/// target size allows.
pub(crate) fn data_files_writer(
    table: &Table,
    dir: Option<&str>,
) -> Result<RollingFileWriterBuilder<ParquetWriterBuilder, DataDir, DefaultFileNameGenerator>> {
    Ok(RollingFileWriterBuilder::new_with_default_file_size(
        ParquetWriterBuilder::new(
            data_file_properties(),
            table.metadata().current_schema().clone(),
        ),
        table.file_io().clone(),
        match dir {
            Some(d) => DataDir::Under(d.trim_end_matches('/').to_string()),
            None => DataDir::Default(DefaultLocationGenerator::new(table.metadata())?),
        },
        DefaultFileNameGenerator::new(
            uuid::Uuid::new_v4().to_string(),
            None,
            DataFileFormat::Parquet,
        ),
    ))
}

/// Whether a commit that failed with `e`, and that the ledger doesn't list, may land yet: a store that answers again, or
/// didn't say.
pub(crate) fn may_have_landed(e: &anyhow::Error) -> bool {
    is_transient(e) || commit_state_unknown(e) || format!("{e:#}").contains(retry::OUTCOME_UNKNOWN)
}

/// The catalog could not tell whether a commit was applied.
pub(crate) fn commit_state_unknown(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}");
    text.contains("commit state is unknown") || text.contains("CommitStateUnknown")
}

/// How much of a table's Iceberg history is kept. Every commit adds a snapshot, and writes a new metadata file that
/// lists every snapshot so far and a manifest list that names every manifest so far, so with nothing removed a table's
/// metadata grows with the square of its commits: a replay's local ledger reached 2,500 commits and 2.6 GB of metadata
/// over 10 MB of manifests and 8 MB of rows, and past a catalog's limit on metadata size every write fails. What is
/// kept: the newest [`MAINTAIN_KEEP`] snapshots and that many entries of the metadata log. The tables are append-only
/// (no row deletes), so the newest snapshot names every manifest and data file, and an expired snapshot leaves behind
/// only its manifest list; a rewrite (`offboard`) replaces the files in one commit and deletes the replaced manifests
/// and data files itself, from the list it wrote before committing, whether or not this has expired their snapshots by
/// then. That is deleted once the snapshot stopped being current [`EXPIRED_GRACE`] ago: a handle loaded before then may
/// still plan a scan from it.
#[derive(Clone, Copy, Debug)]
pub struct History {
    pub keep: usize,
    pub grace: Duration,
}

/// Snapshots kept of each table.
pub const MAINTAIN_KEEP: usize = 10;
/// How long after a snapshot stopped being current its files are kept for a read still using it: twice the longest a
/// cached handle is used by default ([`Store::hard_staleness`]).
const EXPIRED_GRACE: Duration = Duration::from_secs(120);

impl Default for History {
    fn default() -> Self {
        History {
            keep: MAINTAIN_KEEP,
            grace: EXPIRED_GRACE,
        }
    }
}

impl History {
    /// The snapshots of `table` past the newest `keep` on the current snapshot's line, but its newest rewrite's
    /// ([`offboard::newest_rewrite`]): a reader tells a merge from an erasure by it ([`offboard::rows_kept_since`]),
    /// however many commits came since. The next rewrite's sweep expires it.
    fn expirable(&self, table: &Table) -> Vec<i64> {
        if self.keep == 0 {
            return vec![];
        }
        let rewrite = offboard::newest_rewrite(table).map(|s| s.snapshot_id());
        line(table)
            .iter()
            .skip(self.keep)
            .map(|s| s.snapshot_id())
            .filter(|id| Some(*id) != rewrite)
            .collect()
    }
}

/// The current snapshot and its ancestors, newest first.
fn line(table: &Table) -> Vec<iceberg::spec::SnapshotRef> {
    let meta = table.metadata();
    let mut line = vec![];
    let mut at = meta.current_snapshot().cloned();
    while let Some(s) = at {
        at = s
            .parent_snapshot_id()
            .and_then(|p| meta.snapshot_by_id(p).cloned());
        line.push(s);
    }
    line
}

/// Manifest lists of expired snapshots, each deleted once its grace is over (ms since the epoch): checked on every
/// commit's trim. What a process leaves here when it exits stays (the next trim of a local store sweeps it).
static RETIRED: std::sync::LazyLock<Mutex<Vec<(iceberg::io::FileIO, String, i64)>>> =
    std::sync::LazyLock::new(Default::default);

/// Delete the retired manifest lists whose grace is over.
async fn delete_retired() {
    let now = chrono::Utc::now().timestamp_millis();
    let due: Vec<_> = {
        let mut retired = RETIRED.lock().unwrap();
        let (due, wait) = std::mem::take(&mut *retired)
            .into_iter()
            .partition(|(_, _, at)| *at <= now);
        *retired = wait;
        due
    };
    for (io, path, _) in due {
        let _ = io.delete(&path).await;
    }
}

/// After a commit: delete the metadata files that left the metadata log with it, and expire the table's history
/// once there are [`History::keep`] snapshots to expire, so it's done once every so many commits, not on each.
/// Best effort: what is left over is deleted by a later commit's round (or never: it is only space).
async fn trim_history(catalog: &dyn Catalog, before: &Table, after: &Table) {
    delete_retired().await;
    forget_metadata(before, after).await;
    let history = History::default();
    if history.expirable(after).len() >= history.keep
        && let Err(e) = loads::upkeep(expire_history(catalog, after, history)).await
    {
        eprintln!(
            "memstore: expiring the history of {} failed (left for a later commit): {e:#}",
            after.identifier()
        );
    }
}

/// The metadata files `before` names (its own and its log) that `after` no longer does, nor an older commit this
/// process saw on the table (callers may append from a handle loaded long before, whose log is older than what the
/// commit dropped). Only what is older than `after` is ever deleted: commits on one table may finish out of order,
/// and a newer one's files are its own. Nothing reads them: a table is loaded from its current metadata file, and no
/// read travels back in time.
async fn forget_metadata(before: &Table, after: &Table) {
    type Seen = HashMap<uuid::Uuid, (i64, HashSet<String>)>;
    static SEEN: std::sync::LazyLock<Mutex<Seen>> = std::sync::LazyLock::new(Default::default);
    let named = |t: &Table| -> HashSet<String> {
        t.metadata()
            .metadata_log()
            .iter()
            .map(|l| l.metadata_file.clone())
            .chain(t.metadata_location().map(str::to_string))
            .collect()
    };
    let kept = named(after);
    let mut gone = named(before);
    let at = after.metadata().last_updated_ms();
    {
        let mut seen = SEEN.lock().unwrap();
        let entry = seen
            .entry(after.metadata().uuid())
            .or_insert((i64::MIN, HashSet::new()));
        if entry.0 < at {
            gone.extend(std::mem::replace(entry, (at, kept.clone())).1);
        }
    }
    for path in gone.difference(&kept) {
        // Gone already (another writer's commit dropped it first) is fine.
        let _ = after.file_io().delete(path).await;
    }
}

/// Expire the snapshots of `table` past the newest `keep` ([`expire_history`]) when it holds more; otherwise only
/// delete what earlier expiries left due (and, on a local table, what was there from before). Returns the snapshots
/// before, and the table as it is after.
pub(crate) async fn trim_to(
    catalog: &dyn Catalog,
    table: &Table,
    keep: usize,
) -> Result<(usize, Table)> {
    let history = History {
        keep,
        ..History::default()
    };
    let n = table.metadata().snapshots().count();
    if n > keep {
        return expire_past(catalog, table, history).await;
    }
    delete_retired().await;
    Ok((n, sweep_local(catalog, table, history).await))
}

/// Expire the snapshots of `table` past what `history` keeps, then delete their manifest lists and the
/// metadata files that left the log. Returns the snapshots before and after.
pub async fn expire_history(
    catalog: &dyn Catalog,
    table: &Table,
    history: History,
) -> Result<(usize, usize)> {
    let (before, table) = expire_past(catalog, table, history).await?;
    Ok((before, table.metadata().snapshots().count()))
}

/// [`expire_history`], returning the table as it is after.
async fn expire_past(
    catalog: &dyn Catalog,
    table: &Table,
    history: History,
) -> Result<(usize, Table)> {
    let before = table.metadata().snapshots().count();
    let mut table = table.clone();
    if history.keep == 0 {
        return Ok((before, table));
    }
    // The metadata log is kept as long as the snapshots: what leaves it is deleted on every commit. Best
    // effort, in a commit of its own, so a catalog that refuses the property still expires.
    let key = TableProperties::PROPERTY_METADATA_PREVIOUS_VERSIONS_MAX;
    let want = history.keep.to_string();
    if table.metadata().properties().get(key) != Some(&want) {
        let tx = Transaction::new(&table);
        match tx
            .update_table_properties()
            .set(key.into(), want)
            .apply(tx)
            .map(|tx| tx.commit(catalog))
        {
            Ok(commit) => match commit.await {
                Ok(after) => {
                    forget_metadata(&table, &after).await;
                    table = after;
                }
                Err(e) => eprintln!(
                    "memstore: setting {key} on {} failed: {e}",
                    table.identifier()
                ),
            },
            Err(e) => eprintln!(
                "memstore: setting {key} on {} failed: {e}",
                table.identifier()
            ),
        }
    }
    for attempt in 0u32.. {
        let ids = history.expirable(&table);
        if ids.is_empty() {
            break;
        }
        let tx = Transaction::new(&table);
        let result = tx
            .expire_snapshots()
            .expire_snapshot_ids(ids.iter().copied())
            // By id alone: no age cutoff of its own.
            .expire_older_than_ms(0)
            .retain_last(history.keep.max(1))
            .apply(tx)?
            .commit(catalog)
            .await;
        match result {
            Ok(after) => {
                let left: HashSet<i64> = after
                    .metadata()
                    .snapshots()
                    .map(|s| s.snapshot_id())
                    .collect();
                // When each stopped being current: when the snapshot after it on the line was made.
                let line = line(&table);
                let until: HashMap<i64, i64> = line
                    .windows(2)
                    .map(|w| (w[1].snapshot_id(), w[0].timestamp_ms()))
                    .collect();
                let now = chrono::Utc::now().timestamp_millis();
                RETIRED.lock().unwrap().extend(
                    ids.iter()
                        .filter(|id| !left.contains(id))
                        .filter_map(|id| table.metadata().snapshot_by_id(*id))
                        .map(|s| {
                            let until = until.get(&s.snapshot_id()).copied().unwrap_or(now);
                            (
                                after.file_io().clone(),
                                s.manifest_list().to_string(),
                                until + history.grace.as_millis() as i64,
                            )
                        }),
                );
                forget_metadata(&table, &after).await;
                table = after;
                break;
            }
            // A writer committed meanwhile: expire against the newer metadata.
            Err(e)
                if attempt < 20
                    && (e.kind() == iceberg::ErrorKind::CatalogCommitConflicts
                        || e.retryable()) =>
            {
                table = catalog.load_table(table.identifier()).await?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    delete_retired().await;
    Ok((before, sweep_local(catalog, &table, history).await))
}

/// How old a manifest list no snapshot names is before [`sweep_local`] deletes it. A writer held up before its commit
/// is refused by then whatever its list's age ([`close_table`]); this is only so that few lists need that commit.
const UNNAMED_GRACE: Duration = Duration::from_secs(60 * 60);

/// On a snapshot with nothing new in it: how many manifest lists were deleted after it ([`close_table`]).
const LISTS_SWEPT_PROP: &str = "memstore.lists-swept";

/// A table on the local filesystem may hold metadata from before its history was trimmed (every metadata file
/// and manifest list since it was created): delete the metadata files numbered below the oldest one its log
/// names, once older than the grace, and the manifest lists no snapshot names, once older than [`UNNAMED_GRACE`],
/// unless they wait out their grace in [`RETIRED`]. Such a list may be a commit's that was held up before it was sent
/// (the machine slept), so the table is closed to those first ([`close_table`]). A metadata file can't be: one a
/// commit under way wrote is numbered above the current one. An object store has no listing here, so its leftovers
/// stay. Never while an older version's rename-based rewrite has the table aside: the old table keeps its files in the
/// same directory until it is purged. (A rewrite in place writes its data files under `data/`, which this leaves
/// alone.) Best effort: what is left over is swept by a later trim. Returns the table as it is after.
async fn sweep_local(catalog: &dyn Catalog, table: &Table, history: History) -> Table {
    let meta = table.metadata();
    // Where the table is now: the directory it was written in may since have moved, and the old one, if it is still
    // there, is another store's.
    let at = |t: &Table| platform::located(t.metadata().location(), t.file_io().config().props());
    let location = at(table);
    let Some(dir) = location.strip_prefix("file://") else {
        return table.clone();
    };
    let ident = table.identifier();
    let aside = format!("{}{}", ident.name(), offboard::OLD_TAG);
    if meta.properties().contains_key(offboard::REWRITE_PROP)
        || !catalog
            .list_tables(ident.namespace())
            .await
            .is_ok_and(|ts| ts.iter().all(|t| !t.name().starts_with(&aside)))
    {
        return table.clone();
    }
    let dir = std::path::PathBuf::from(dir).join("metadata");
    let version = |path: &str| -> Option<u64> {
        let name = path.rsplit('/').next()?;
        name.strip_suffix(".metadata.json")?
            .split('-')
            .next()?
            .parse()
            .ok()
    };
    let Some(oldest) = meta
        .metadata_log()
        .iter()
        .map(|l| l.metadata_file.as_str())
        .chain(table.metadata_location())
        .filter_map(version)
        .min()
    else {
        return table.clone();
    };
    // The lists `t`'s snapshots name, and those that wait in RETIRED.
    let named = |t: &Table| -> HashSet<String> {
        let file = |p: &str| p.rsplit('/').next().map(str::to_string);
        let snapshots = t.metadata().snapshots();
        let mut lists: HashSet<_> = snapshots.filter_map(|s| file(s.manifest_list())).collect();
        let retired = RETIRED.lock().unwrap();
        lists.extend(retired.iter().filter_map(|(_, p, _)| file(p)));
        lists
    };
    let lists = named(table);
    let grace = history.grace;
    let found = tokio::task::spawn_blocking(move || {
        let (mut old_metadata, mut unnamed) = (vec![], vec![]);
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let older = |than: Duration| {
                entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > than))
            };
            if name.ends_with(".metadata.json") {
                if version(&name).is_some_and(|v| v < oldest) && older(grace) {
                    old_metadata.push(entry.path());
                }
            } else if name.starts_with("snap-")
                && name.ends_with(".avro")
                && !lists.contains(&name)
                && older(UNNAMED_GRACE)
            {
                unnamed.push((name, entry.path()));
            }
        }
        (old_metadata, unnamed)
    });
    let Ok((mut stale, unnamed)) = found.await else {
        return table.clone();
    };
    if stale.is_empty() && unnamed.is_empty() {
        return table.clone();
    }
    // Both were listed before this load, so while it is still this very table none of them is another's, made since
    // under its name in this directory.
    let closed = match unnamed.len() {
        0 => Ok(()),
        n => close_table(catalog, table, n).await,
    };
    let now = match catalog.load_table(ident).await {
        Ok(t) if t.metadata().uuid() == meta.uuid() && at(&t) == location => t,
        _ => return table.clone(),
    };
    match closed {
        Ok(()) => {
            let lists = named(&now);
            let gone = unnamed.into_iter().filter(|(n, _)| !lists.contains(n));
            stale.extend(gone.map(|(_, p)| p));
        }
        // Another writer's commit came first: a later trim sweeps them.
        Err(e) if is_commit_conflict(&e) => {}
        Err(e) => eprintln!(
            "memstore: manifest lists nothing names were left on {ident} (for a later trim): {e:#}"
        ),
    }
    let _ = tokio::task::spawn_blocking(move || {
        for path in stale {
            let _ = std::fs::remove_file(path);
        }
    })
    .await;
    now
}

/// Commit a snapshot with nothing new in it on exactly `table`'s, before `lists` manifest lists it doesn't name are
/// deleted. Whatever was prepared on an earlier snapshot is refused from then on, by the catalog (every snapshot's
/// commit says which one it follows), and its next try writes a new list. One that landed before is named by the table
/// as loaded after this. Not [`commit_files`]: its trim would come back here.
async fn close_table(catalog: &dyn Catalog, table: &Table, lists: usize) -> Result<()> {
    let tx = Transaction::new(table);
    let tx = tx
        .fast_append()
        .with_check_duplicate(false)
        .set_snapshot_properties(HashMap::from([(
            LISTS_SWEPT_PROP.to_string(),
            lists.to_string(),
        )]))
        .apply(tx)?;
    let pinned = PinnedCatalog::of(catalog, table.clone());
    tx.commit(&pinned).await?;
    Ok(())
}

/// How long a reader or writer waits for a table a rewrite (`offboard`) has renamed aside or not yet filled.
const REWRITE_WAIT: Duration = Duration::from_secs(300);

/// Whether a table of `ns` is renamed aside as `<name>__old_<id>` by a rewrite under way (or stopped).
async fn is_aside(catalog: &dyn Catalog, ns: &NamespaceIdent, name: &str) -> bool {
    let aside = format!("{name}{}", offboard::OLD_TAG);
    catalog
        .list_tables(ns)
        .await
        .is_ok_and(|ts| ts.iter().any(|t| t.name().starts_with(&aside)))
}

/// The ledger is being rewritten (compacted, or an org's rows removed): the table holds only part of its rows.
#[derive(Debug)]
struct Rewriting;

impl std::fmt::Display for Rewriting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the ledger is being rewritten")
    }
}

impl std::error::Error for Rewriting {}

/// Reload a table's metadata and read only the data files not already cached. The ledger is never read while a
/// rewrite has it aside or half filled: a commit would take its parents from part of it, and a reader would
/// miss commits. That waits up to [`REWRITE_WAIT`].
/// The longest a ledger append of this process took to land (µs: from its first read of the ledger to its commit,
/// retries included) since [`take_ledger_wait`] last read it: how long a writer waited around a ledger compaction.
static LEDGER_WAIT_MAX_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Where one ledger append's time went ([`Store::append_ledger_rows`]): reading the ledger's snapshot, the owner
/// checks, the compare-and-set append, over how many attempts (a lost race tries again from the snapshot), and
/// between them each scope's ledger read from the snapshot, its fingerprint and its heads. The rest is waiting for
/// an async worker between those steps. The slowest owner check's steps are kept too, with
/// its scope: the tables it read, main walked, the governance state folded, and the commits' impact.
#[derive(Default)]
struct LedgerSteps {
    attempts: u32,
    snapshot: Duration,
    /// Each scope's ledger read from the snapshot's rows, their fingerprints, and the branches' heads found.
    ledgers: Duration,
    prints: Duration,
    heads: Duration,
    /// Waited between attempts.
    slept: Duration,
    owners: Duration,
    append: Duration,
    /// How often what was checked was checked again, its scope's ledger moved ([`Check`]), and how long that took.
    checks: u32,
    checking: Duration,
    /// On the attempts after the first, the scopes whose owner checks were kept (their ledger unchanged) and those
    /// checked again (their ledger moved).
    kept: u32,
    moved: u32,
    /// The slowest owner check's scope, its steps as ms since it began, and how long it took.
    slowest: Option<(String, String, u128)>,
    /// Each append's steps as ms since it began, and how long it took: its files written, the commit sent to the
    /// catalog, its answer. The first [`APPENDS_SHOWN`].
    appends: Vec<(String, u128)>,
    /// The ledger table's batches as the last attempt read them, by address, and the rows each scope appended to it
    /// since then: whom each lost race went to.
    seen: HashSet<usize>,
    lost_to: BTreeMap<String, u32>,
    /// Reads after the first that found a batch gone: the ledger table was rewritten, so nothing says what was added.
    rewritten: u32,
}

/// How many of a ledger append's attempts its log line shows step by step.
const APPENDS_SHOWN: usize = 6;

impl LedgerSteps {
    /// An attempt read the ledger table as `rows`: whatever is new since the last attempt's read won the race it lost.
    fn read(&mut self, rows: &[RecordBatch]) {
        let id = |b: &RecordBatch| Arc::as_ptr(b.column(0)) as *const u8 as usize;
        let now: HashSet<usize> = rows.iter().map(id).collect();
        if self.attempts > 1 {
            if self.seen.is_subset(&now) {
                for b in rows.iter().filter(|b| !self.seen.contains(&id(b))) {
                    let scopes = string_column(b, "scope");
                    for i in 0..b.num_rows() {
                        *self.lost_to.entry(scopes.value(i).into()).or_default() += 1;
                    }
                }
            } else {
                self.rewritten += 1;
            }
        }
        self.seen = now;
    }

    /// One attempt's append done in `took`, its steps `marks`.
    fn appended(&mut self, took: Duration, marks: String) {
        self.append += took;
        if self.appends.len() < APPENDS_SHOWN {
            self.appends.push((marks, took.as_millis()));
        }
    }

    /// One owner check of `ns` done in `took`, its steps `marks` (`step ms, …`): kept when it is the slowest so far.
    fn checked(&mut self, ns: &str, took: Duration, marks: String) {
        self.owners += took;
        let took = took.as_millis();
        if self.slowest.as_ref().is_none_or(|(_, _, t)| took >= *t) {
            self.slowest = Some((ns.to_string(), marks, took));
        }
    }

    /// Logs where the append's time went, when it took [`SLOW_COMMIT`] or longer.
    fn say(&self, took: Duration, how: &str) {
        if took < SLOW_COMMIT {
            return;
        }
        let rest = took.saturating_sub(
            self.snapshot
                + self.ledgers
                + self.prints
                + self.heads
                + self.slept
                + self.owners
                + self.checking
                + self.append,
        );
        let slowest = match &self.slowest {
            Some((ns, marks, took)) if !marks.is_empty() => {
                format!(" (slowest owner check, of {ns}, ms since it began: {marks}, done {took})")
            }
            _ => String::new(),
        };
        let retried = match self.attempts > 1 {
            true => format!(
                ", owner checks kept on {} retries of a scope, run again on {} (the scope's ledger moved), rows \
                 appended meanwhile by {:?}, ledger rewritten meanwhile {} times",
                self.kept, self.moved, self.lost_to, self.rewritten
            ),
            false => String::new(),
        };
        let appends: Vec<String> = (self.appends.iter())
            .map(|(marks, took)| format!("[{marks}, done {took}]"))
            .collect();
        let appends = appends.join(" ");
        eprintln!(
            "ledger append {how} in {} ms over {} attempts: snapshot {} ms, scopes' ledgers {} ms, fingerprints {} ms, \
             heads {} ms, owner checks {} ms, {} checks again {} ms, append {} ms, slept {} ms, the rest {} ms{retried}{slowest}; each append, ms since it began: {appends}",
            took.as_millis(),
            self.attempts,
            self.snapshot.as_millis(),
            self.ledgers.as_millis(),
            self.prints.as_millis(),
            self.heads.as_millis(),
            self.owners.as_millis(),
            self.checks,
            self.checking.as_millis(),
            self.append.as_millis(),
            self.slept.as_millis(),
            rest.as_millis(),
        );
    }
}

fn note_ledger_wait(started: Instant) {
    LEDGER_WAIT_MAX_US.fetch_max(
        started.elapsed().as_micros() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Whether an episode's source says the one forgetting it wrote it ([`Store::forget_with`]).
pub type IsAuthor<'a> = dyn Fn(&str) -> bool + Sync + 'a;

/// The longest ledger append of this process since the last call, and start counting again.
pub fn take_ledger_wait() -> Duration {
    Duration::from_micros(LEDGER_WAIT_MAX_US.swap(0, std::sync::atomic::Ordering::Relaxed))
}

async fn refresh(catalog: &dyn Catalog, cache: &Cache, ns: &str, name: &str) -> Result<Snapshot> {
    // Named in a memory jump's line while it loads: a cold table's decode is often what took the memory.
    let _running = running::running(format!("table load {ns}.{name}"));
    let waited = Instant::now();
    loop {
        let load = || with_retries(|| refresh_once(catalog, cache, ns, name));
        match with_reloads(load).await {
            Err(e)
                if ns == SYSTEM_NS
                    && name == LEDGER
                    && waited.elapsed() < REWRITE_WAIT
                    && (e.is::<Rewriting>()
                        || is_aside(catalog, &NamespaceIdent::new(ns.into()), name).await) =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            r => return r,
        }
    }
}

async fn refresh_once(
    catalog: &dyn Catalog,
    cache: &Cache,
    ns: &str,
    name: &str,
) -> Result<Snapshot> {
    let key = format!("{ns}.{name}");
    let prev = cache.entries.lock().unwrap().get(&key).cloned();
    let generation_now = || {
        cache
            .generations
            .lock()
            .unwrap()
            .get(&key)
            .copied()
            .unwrap_or(0)
    };
    let started_generation = generation_now();
    let began = Some(Instant::now());
    let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
    let table = catalog
        .load_table(&ident)
        .await
        .with_context(|| format!("load table {key}"))?;
    if ns == SYSTEM_NS
        && name == LEDGER
        && table
            .metadata()
            .properties()
            .contains_key(offboard::REWRITE_PROP)
    {
        return Err(Rewriting.into());
    }
    install(cache, key, prev, table, started_generation, began).await
}

/// Says, at most every 10 s, that an own write to `key` left its cached rows stale (`why`), so the next read of it
/// waits for a load: the cause of a pin's `written here since` table read.
fn left_stale(key: &str, why: &str) {
    static SAID: std::sync::LazyLock<Mutex<Option<Instant>>> =
        std::sync::LazyLock::new(|| Mutex::new(None));
    let mut said = SAID.lock().unwrap();
    if said.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
        *said = Some(Instant::now());
        eprintln!(
            "own write to {key} left its cached rows stale ({why}): its next read loads them"
        );
    }
}

/// Caches `table`'s rows under `key`: from `prev`'s files, reading only the files appended since, as fresh when the
/// table's generation is still `started_generation` (no own write noted since `table` was read). `began`: when the
/// load that read `table` did, if one did.
async fn install(
    cache: &Cache,
    key: String,
    prev: Option<CacheEntry>,
    table: Table,
    started_generation: u64,
    began: Option<Instant>,
) -> Result<Snapshot> {
    let generation_now = || {
        cache
            .generations
            .lock()
            .unwrap()
            .get(&key)
            .copied()
            .unwrap_or(0)
    };
    let snapshot_id = table.metadata().current_snapshot().map(|s| s.snapshot_id());
    let schema_id = table.metadata().current_schema_id();
    // Cached batches are only reusable under the schema they were decoded with.
    let reusable = prev.filter(|p| p.schema_id == schema_id);
    let (mut rows, mut files, planned) = match &reusable {
        Some(p) if p.snapshot_id == snapshot_id => {
            (p.snap.rows.clone(), p.files.clone(), p.planned.clone())
        }
        _ => {
            let appended = match &reusable {
                Some(p) => read_appended(&table, p.snapshot_id, &p.files, &p.planned).await?,
                None => None,
            };
            let (mut files, planned) = match appended {
                Some(read) => read,
                None => {
                    let cached = reusable.as_ref().map(|p| p.files.clone());
                    read_planned(&table, cached.unwrap_or_default()).await?
                }
            };
            // The files read from storage are held at the size of their data, their repeated values once ([`coded`]).
            coded::code(
                table.identifier().name(),
                &mut files,
                reusable.as_ref().map(|p| &p.files),
            );
            let before = reusable.as_ref().map_or(&[][..], |p| &p.snap.rows[..]);
            (Arc::new(in_order(&files, before)), files, planned)
        }
    };
    // The generation is read under the entries' lock: an own write's [`Store::invalidate`] bumps it and then marks
    // the entry stale under this lock, so read before taking it, a bump could land in between and this load's older
    // rows be cached as fresh over the write.
    let mut entries = cache.entries.lock().unwrap();
    let generation = generation_now();
    // A file the cached entry already holds keeps the batches it was decoded into there: an own write's install
    // (`Store::wrote`) and a reload can each read the same new file, and a visibility state tells rows it was built
    // from by their batches (`added_batches`), so two decodes of one file would look like the table rewritten.
    if let Some(cur) = entries.get(&key).filter(|e| e.schema_id == schema_id) {
        let mut same = false;
        for (path, batches) in files.iter_mut() {
            if let Some(held) = cur.files.get(path)
                && !Arc::ptr_eq(held, batches)
            {
                *batches = held.clone();
                same = true;
            }
        }
        if same {
            rows = Arc::new(in_order(&files, &cur.snap.rows));
        }
    }
    // What readers decoded of the batches kept, from the entry held now and the one this load began from.
    let decoded = resident::carried(&files, [entries.get(&key), reusable.as_ref()]);
    let snap = Snapshot { table, rows };
    // A load that began before an own write doesn't replace the fresh rows that write left (`Store::wrote`): fresh
    // at this generation, they hold every own write so far. Its reader is handed those rows when they are a later
    // snapshot of the table it read, so they hold every change it read too, a removal included: given its own older
    // rows, a visibility state took every commit added since for withdrawn (a loss that never was, which dropped
    // every kept answer) and was built in full for them. Its own rows otherwise (the table made again, its history
    // expired).
    if generation != started_generation
        && let Some(e) = entries
            .get(&key)
            .filter(|e| e.generation == generation && e.fetched.is_some())
    {
        return Ok(
            match e.schema_id == schema_id && descends(&e.snap.table, &snap.table) {
                true => e.snap.clone(),
                false => snap,
            },
        );
    }
    entries.insert(
        key,
        CacheEntry {
            snap: snap.clone(),
            fetched: (generation == started_generation).then(Instant::now),
            snapshot_id,
            schema_id,
            generation,
            began,
            loaded: Instant::now(),
            files,
            planned,
            decoded,
        },
    );
    Ok(snap)
}

/// Whether `later` is `earlier`'s table at `earlier`'s current snapshot or one after it: the same table, with
/// `earlier`'s snapshot (none when it had none) among the current one's ancestors.
fn descends(later: &Table, earlier: &Table) -> bool {
    let (meta, was) = (later.metadata(), earlier.metadata());
    if meta.uuid() != was.uuid() {
        return false;
    }
    let Some(since) = was.current_snapshot().map(|s| s.snapshot_id()) else {
        return true;
    };
    let mut at = meta.current_snapshot();
    while let Some(s) = at {
        if s.snapshot_id() == since {
            return true;
        }
        at = s.parent_snapshot_id().and_then(|p| meta.snapshot_by_id(p));
    }
    false
}

/// `files`' batches in a lasting order: the files `before` (the rows cached before) holds in the order it has them,
/// then the others by path. Not the map's order, which a load's new map shuffles: a reader that keeps what it worked
/// out of the rows by their place (the QA log's pass, [`resident::batch_id`]) finds an append's rows after those it
/// read, rather than the whole table moved.
fn in_order(
    files: &HashMap<String, Arc<Vec<RecordBatch>>>,
    before: &[RecordBatch],
) -> Vec<RecordBatch> {
    let of: HashMap<usize, &str> = files
        .iter()
        .flat_map(|(p, bs)| bs.iter().map(move |b| (resident::batch_id(b), p.as_str())))
        .collect();
    let mut placed: HashSet<&str> = HashSet::new();
    let mut order: Vec<&str> = before
        .iter()
        .filter_map(|b| of.get(&resident::batch_id(b)).copied())
        .filter(|p| placed.insert(p))
        .collect();
    let mut rest: Vec<&str> = files
        .keys()
        .map(String::as_str)
        .filter(|p| !placed.contains(p))
        .collect();
    rest.sort_unstable();
    order.extend(rest);
    order
        .into_iter()
        .flat_map(|p| files[p].iter().cloned())
        .collect()
}

/// A facts table's metadata and its planned data files, from `base` (the scope's last plan) where every snapshot
/// since only appended ([`plan_on`]), else in full. `why`: what asked for it, for the slow-plan line and the
/// metric's trigger (the part before any `:`).
async fn load_plan(
    catalog: &dyn Catalog,
    ns: &str,
    base: Option<&Plan>,
    why: &str,
) -> Result<Plan> {
    // Named in a memory jump's line while it loads.
    let _running = running::running(format!("facts plan {ns} ({why})"));
    with_reloads(|| with_retries(|| load_plan_once(catalog, ns, base, why))).await
}

async fn load_plan_once(
    catalog: &dyn Catalog,
    ns: &str,
    base: Option<&Plan>,
    why: &str,
) -> Result<Plan> {
    let ident = TableIdent::new(NamespaceIdent::new(ns.into()), FACTS.into());
    let t0 = Instant::now();
    let table = catalog
        .load_table(&ident)
        .await
        .with_context(|| format!("load table {ns}.{FACTS}"))?;
    let loaded = t0.elapsed();
    let on = match base {
        Some(b) => plan_on(&table, b).await?,
        None => None,
    };
    let how = if on.is_some() { "incremental" } else { "full" };
    let plan = match on {
        Some(p) => p,
        None => {
            let (tasks, planned) = plan_full(&table).await?;
            Plan {
                at: Some(Instant::now()),
                planned_at: Instant::now(),
                table,
                tasks,
                planned,
            }
        }
    };
    metrics::FACTS_PLANS
        .with_label_values(&[how, why.split(':').next().unwrap_or(why)])
        .inc();
    // A plan that takes long says where: the table's metadata, or listing its files from the manifests.
    if t0.elapsed() > Duration::from_secs(1) {
        eprintln!(
            "memstore: slow plan of {ns} ({why}): {} ms ({} ms loading the table, {} snapshots, then {} files planned, {how})",
            t0.elapsed().as_millis(),
            loaded.as_millis(),
            plan.table.metadata().snapshots().count(),
            plan.tasks.len()
        );
    }
    Ok(plan)
}

/// `table`'s plan from `base`, an earlier plan of the same table: its tasks, with those of the files appended since
/// ([`plan_appended`]). None when it can't be worked out that way (another table, schema, or a snapshot since that
/// did more than append): the caller plans in full.
async fn plan_on(table: &Table, base: &Plan) -> Result<Option<Plan>> {
    let (meta, was) = (table.metadata(), base.table.metadata());
    if meta.uuid() != was.uuid() || meta.current_schema_id() != was.current_schema_id() {
        return Ok(None);
    }
    let since = base.snapshot().map(|s| s.snapshot_id());
    let plan = |tasks, planned| Plan {
        at: Some(Instant::now()),
        planned_at: Instant::now(),
        table: table.clone(),
        tasks,
        planned,
    };
    if meta.current_snapshot().map(|s| s.snapshot_id()) == since {
        return Ok(Some(plan(base.tasks.clone(), base.planned.clone())));
    }
    let Some((added, planned)) = plan_appended(table, since, &base.planned).await? else {
        return Ok(None);
    };
    let mut keys: HashSet<String> = base.tasks.iter().map(file_key).collect();
    keys.extend(added.iter().map(file_key));
    check_plan(table, &keys, &added).await?;
    let mut tasks = base.tasks.clone();
    tasks.extend(added);
    Ok(Some(plan(tasks, planned)))
}

/// A catalog that answers `load_table` for one table with a fixed, already-loaded version and
/// delegates everything else. `Transaction::commit` re-loads the table and rebases its actions
/// before committing; given this catalog, it commits against exactly the snapshot the caller
/// read, so the catalog's own snapshot requirement turns the commit into a compare-and-set.
#[derive(Debug)]
pub(crate) struct PinnedCatalog<'a> {
    pub(crate) inner: &'a dyn Catalog,
    pub(crate) pinned: Table,
    /// The manifest list of the snapshot last sent to the catalog.
    sent: Mutex<Option<String>>,
}

impl<'a> PinnedCatalog<'a> {
    pub(crate) fn of(inner: &'a dyn Catalog, pinned: Table) -> Self {
        let sent = Mutex::default();
        PinnedCatalog {
            inner,
            pinned,
            sent,
        }
    }

    /// The manifest list of the snapshot last sent to the catalog through this; none if nothing was sent.
    fn sent(&self) -> Option<String> {
        self.sent.lock().unwrap().clone()
    }
}

/// The manifest list of the snapshot `commit` adds, whose name has an id the library picks. The library shows a
/// commit's updates only to one that takes them out of it, so it is read from how the commit prints; none if that
/// ever changes, and the list then stays.
fn list_of(commit: &iceberg::TableCommit) -> Option<String> {
    let printed = format!("{commit:?}");
    let list = |s: &&str| s.contains("/metadata/snap-") && s.ends_with(".avro");
    printed.split('"').find(list).map(str::to_string)
}

#[async_trait::async_trait]
impl Catalog for PinnedCatalog<'_> {
    async fn list_namespaces(
        &self,
        parent: Option<&NamespaceIdent>,
    ) -> iceberg::Result<Vec<NamespaceIdent>> {
        self.inner.list_namespaces(parent).await
    }
    async fn create_namespace(
        &self,
        ns: &NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<iceberg::Namespace> {
        self.inner.create_namespace(ns, props).await
    }
    async fn get_namespace(&self, ns: &NamespaceIdent) -> iceberg::Result<iceberg::Namespace> {
        self.inner.get_namespace(ns).await
    }
    async fn namespace_exists(&self, ns: &NamespaceIdent) -> iceberg::Result<bool> {
        self.inner.namespace_exists(ns).await
    }
    async fn update_namespace(
        &self,
        ns: &NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        self.inner.update_namespace(ns, props).await
    }
    async fn drop_namespace(&self, ns: &NamespaceIdent) -> iceberg::Result<()> {
        self.inner.drop_namespace(ns).await
    }
    async fn list_tables(&self, ns: &NamespaceIdent) -> iceberg::Result<Vec<TableIdent>> {
        self.inner.list_tables(ns).await
    }
    async fn create_table(
        &self,
        ns: &NamespaceIdent,
        creation: TableCreation,
    ) -> iceberg::Result<Table> {
        self.inner.create_table(ns, creation).await
    }
    async fn load_table(&self, table: &TableIdent) -> iceberg::Result<Table> {
        if table == self.pinned.identifier() {
            return Ok(self.pinned.clone());
        }
        self.inner.load_table(table).await
    }
    async fn drop_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        self.inner.drop_table(table).await
    }
    async fn purge_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        self.inner.purge_table(table).await
    }
    async fn table_exists(&self, table: &TableIdent) -> iceberg::Result<bool> {
        self.inner.table_exists(table).await
    }
    async fn rename_table(&self, src: &TableIdent, dest: &TableIdent) -> iceberg::Result<()> {
        self.inner.rename_table(src, dest).await
    }
    async fn register_table(&self, table: &TableIdent, location: String) -> iceberg::Result<Table> {
        self.inner.register_table(table, location).await
    }
    /// Refused, it isn't retried by the library, which would send the same again: the caller loads the table and plans.
    async fn update_table(&self, commit: iceberg::TableCommit) -> iceberg::Result<Table> {
        *self.sent.lock().unwrap() = list_of(&commit);
        mark_ledger(&self.pinned, "sent");
        let done = self.inner.update_table(commit).await;
        done.map_err(|e| e.with_retryable(false))
    }
}

/// A read failed on a table data file that is no longer there (another process's rewrite deleted it).
fn missing_data_file(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<opendal::Error>()
            .is_some_and(|o| o.kind() == opendal::ErrorKind::NotFound)
            || c.downcast_ref::<std::io::Error>()
                .is_some_and(|i| i.kind() == std::io::ErrorKind::NotFound)
    })
}

/// A commit lost a race on the table's snapshot (the catalog rejected its requirements).
pub(crate) fn is_commit_conflict(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<iceberg::Error>().is_some_and(|ie| {
            ie.kind() == iceberg::ErrorKind::CatalogCommitConflicts || ie.retryable()
        })
    })
}

/// An (entity, predicate)'s values written since a branch's base, per key.
type Changes = HashMap<(String, String), BTreeSet<String>>;

/// Which side's value a merge keeps for a conflicting key ([`Store::merge_resolving`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Main,
    Branch,
}

impl Side {
    pub fn name(self) -> &'static str {
        match self {
            Side::Main => "main",
            Side::Branch => "branch",
        }
    }
}

/// A conflicting key's values on each side since the branch's base, as one reader reads them
/// ([`Store::conflict_values`]).
#[derive(Clone, Debug, Default)]
pub struct ConflictValues {
    pub key: String,
    pub main: Vec<String>,
    pub branch: Vec<String>,
    /// Values from facts the reader may not read, left out.
    pub main_hidden: usize,
    pub branch_hidden: usize,
}

/// The source of a merge's record of the conflicts it resolved: `merge:<branch>`.
pub const MERGE_SOURCE: &str = "merge:";

/// The ledger actor of a forget ([`Store::forget_fact`]): `forget:` and who forgot.
pub const FORGET_ACTOR: &str = "forget:";

/// What a sentence its sayer forgot before any fact was drawn from it is recorded under, in place of a fact's id
/// ([`sentence_key`]): `sentence:<hash>:<sayer>`. It names no fact, so it hides none by id; its quote hides what
/// holds the sentence, as a forgotten fact's does. It is the sayer's, not one episode's: it outlives the episode it
/// was forgotten from (their other records of the same words stay hidden) and goes when the sayer is forgotten
/// (`offboard`).
pub const FORGOTTEN_SENTENCE: &str = "sentence:";

/// The key `user`'s forgetting of `sentence` is recorded under ([`FORGOTTEN_SENTENCE`]), where a fact's id would be.
pub fn sentence_key(user: &str, sentence: &str) -> FactId {
    use sha2::Digest as _;
    let h = sha2::Sha256::digest(forgettable(sentence).as_bytes());
    let hash: String = h[..8].iter().map(|b| format!("{b:02x}")).collect();
    FactId::from(format!(
        "{FORGOTTEN_SENTENCE}{hash}:{}",
        auth::acl::norm_id(user.trim())
    ))
}

/// Who forgot the sentence a [`sentence_key`] records, as the ACL names them, if `key` is one.
pub fn sentence_sayer(key: &str) -> Option<&str> {
    key.strip_prefix(FORGOTTEN_SENTENCE)?
        .split_once(':')
        .map(|(_, u)| u)
}

/// Whether `sentence` is long enough to forget on its own and is in `text`, as forgotten sentences are matched.
pub fn holds_sentence(text: &str, sentence: &str) -> bool {
    let s = forgettable(sentence);
    s.len() >= MIN_FORGOTTEN && forgettable(text).contains(&s)
}

/// Shortest forgotten sentence matched against other text, in characters (as [`forgettable`] gives it): a shorter
/// one would hide text that merely shares a phrase.
const MIN_FORGOTTEN: usize = 12;

/// `text` as forgotten sentences are matched against it: lower case, every run of whitespace one space, without
/// the punctuation and quotes around it.
fn forgettable(text: &str) -> String {
    let words: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    words
        .join(" ")
        .trim_matches(|c: char| ".,;:!?\"'\u{201c}\u{201d}\u{2018}\u{2019}".contains(c))
        .to_string()
}

/// What main and a branch each changed since the branch's base ([`Store::branch_diff`]).
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct BranchDiff {
    /// How many (entity, predicate) keys main wrote since the base.
    pub main_changed: usize,
    /// How many the branch wrote.
    pub branch_changed: usize,
    /// How many commits the branch made that main doesn't have yet (episodes alone count too): none once merged.
    pub branch_commits: usize,
    /// The keys both changed to different values (`<entity>.<predicate>`), sorted: keys only, since the values may
    /// come from episodes the reader cannot see.
    pub conflicts: Vec<String>,
}

struct SinceBase {
    ledger: Arc<Ledger>,
    main_new: HashSet<String>,
    branch_new: HashSet<String>,
    main_changes: Changes,
    branch_changes: Changes,
}

impl SinceBase {
    fn conflicts(&self) -> Vec<String> {
        let mut conflicts: Vec<String> = self
            .conflict_pairs()
            .iter()
            .map(|k| format!("{}.{}", k.0, k.1))
            .collect();
        conflicts.sort();
        conflicts
    }

    /// The (entity, predicate) keys both sides changed to different values.
    fn conflict_pairs(&self) -> HashSet<(String, String)> {
        self.branch_changes
            .iter()
            .filter(|(k, theirs)| {
                self.main_changes
                    .get(*k)
                    .is_some_and(|ours| ours != *theirs)
            })
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Keys named `<entity>.<predicate>` that more than one (entity, predicate) either side changed reads as
    /// (a `.` in an entity or a predicate): a resolution can't name one of those apart from the other.
    fn ambiguous(&self) -> HashSet<String> {
        let mut seen: HashMap<String, &(String, String)> = HashMap::new();
        let mut out = HashSet::new();
        for k in self.main_changes.keys().chain(self.branch_changes.keys()) {
            let name = format!("{}.{}", k.0, k.1);
            match seen.get(&name) {
                Some(other) if *other != k => {
                    out.insert(name);
                }
                _ => {
                    seen.insert(name, k);
                }
            }
        }
        out
    }
}

/// Marker error: a merge's heads moved before its commit landed.
#[derive(Debug)]
struct HeadsMoved;

impl std::fmt::Display for HeadsMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("heads moved during merge")
    }
}

impl std::error::Error for HeadsMoved {}

/// A column a table may go without while it can't be added: the rows with no value for it are written as they are
/// without it, and those with one wait ([`NoColumn`]).
const MAY_LACK: (&str, &str) = (QA_LOG, "made_from_at");

fn may_lack(table: &str, column: &str) -> bool {
    (table, column) == MAY_LACK
}

/// How long a table that refused the column of [`MAY_LACK`] isn't asked again.
const ADD_AGAIN: Duration = Duration::from_secs(60);

/// The tables that refused it, by their uuid, and when.
static ADD_REFUSED: std::sync::LazyLock<Mutex<HashMap<uuid::Uuid, Instant>>> =
    std::sync::LazyLock::new(Default::default);

fn refused_lately(table: &Table) -> bool {
    let refused = ADD_REFUSED.lock().unwrap();
    (refused.get(&table.metadata().uuid())).is_some_and(|at| at.elapsed() < ADD_AGAIN)
}

/// Rows with a value for a column their table doesn't have yet: none of them was written.
#[derive(Debug)]
pub struct NoColumn(String);

impl std::fmt::Display for NoColumn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} yet", self.0)
    }
}

impl std::error::Error for NoColumn {}

/// A write refused because an episode is about an id that names no type of the scope's schema
/// ([`Store::check_about`]): the caller's mistake, so a server answers it as one (400). Its message names the
/// episode as `episodes[i]`.
#[derive(Debug)]
pub struct AboutRefused(pub String);

impl std::fmt::Display for AboutRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AboutRefused {}

/// Cache key of a data file: its path plus its delete files, so new row deletes force a re-read.
pub(crate) fn file_key(task: &FileScanTask) -> String {
    let mut key = task.data_file_path.clone();
    for d in &task.deletes {
        key.push('|');
        key.push_str(&d.file_path);
    }
    key
}

/// Rows a decoded batch holds at most: the Parquet reader's own default, set here because only a batch size the
/// reader is given is capped at the file's row count. Left unset, the reader sized every column of every file for
/// this many rows, however few the file held: an append-heavy table (one small file per commit, a few dozen rows
/// each) was held at 20-30 times its data, 8 KB for each file's timestamp column and 4 KB for each text column's
/// offsets.
const READ_BATCH_ROWS: usize = 1024;

async fn read_task(table: &Table, task: FileScanTask) -> Result<Vec<RecordBatch>> {
    with_retries(|| async {
        let task = task.clone();
        let stream = table
            .reader_builder()
            .with_batch_size(READ_BATCH_ROWS)
            .build()
            .read(Box::pin(futures::stream::once(async { Ok(task) })))?
            .stream();
        Ok(stream.try_collect().await?)
    })
    .await
}

/// Decoded batches per data file of the table's current snapshot, reusing `cached` for files
/// already read. A file's key includes its delete files, so new row deletes force a re-read.
async fn read_files(
    table: &Table,
    cached: HashMap<String, Arc<Vec<RecordBatch>>>,
) -> Result<HashMap<String, Arc<Vec<RecordBatch>>>> {
    Ok(read_planned(table, cached).await?.0)
}

/// [`read_files`], from a full plan of the current snapshot (every manifest it names), and what the next
/// refresh needs to read only what is appended after it.
async fn read_planned(
    table: &Table,
    cached: HashMap<String, Arc<Vec<RecordBatch>>>,
) -> Result<(HashMap<String, Arc<Vec<RecordBatch>>>, Planned)> {
    let (tasks, planned) = plan_full(table).await?;
    Ok((read_tasks(table, tasks, cached).await?, planned))
}

/// A full plan of the current snapshot (every manifest it names), and what the next plan needs to read only what
/// is appended after it.
async fn plan_full(table: &Table) -> Result<(Vec<FileScanTask>, Planned)> {
    let Some(current) = table.metadata().current_snapshot() else {
        return Ok((vec![], Planned::default()));
    };
    let tasks = plan_all(table).await?;
    let planned = Planned {
        manifests: Arc::new(match manifest_list(table, current).await? {
            Some(list) => list
                .entries()
                .iter()
                .map(|m| m.manifest_path.clone())
                .collect(),
            None => HashSet::new(),
        }),
        template: tasks.first().cloned(),
    };
    Ok((tasks, planned))
}

/// Object-store reads one table load keeps in flight: its manifests while planning, then its data files. They wait
/// on the network, not the CPU, so the planner's default (one per CPU, 4 on a 3.5-CPU pod) left a ledger of 37,000
/// one-commit files planning for minutes, past the life of the snapshot it was planning; and an unbounded fan-out
/// of the data files asks the store for every file at once.
const LOAD_CONCURRENCY: usize = 64;

/// Every scan task of the table's current snapshot.
async fn plan_all(table: &Table) -> Result<Vec<FileScanTask>> {
    planned_whole(table, || {
        Ok(table
            .scan()
            .select_all()
            .with_concurrency_limit(LOAD_CONCURRENCY)
            .build()?)
    })
    .await
}

/// [`planned`] for a scan with no filter, which plans every data file of the current snapshot: planned again where it
/// came back short of them, and an error where it still does. The planner has answered no file at all, and no error,
/// for a table that held six, on a runtime that wasn't shutting down (why isn't known); its caller would serve that
/// as an empty table. Checked against the snapshot's own count, and a shortfall against its manifest list, so a
/// summary that miscounts fails no read.
pub(crate) async fn planned_whole(
    table: &Table,
    scan: impl Fn() -> Result<iceberg::scan::TableScan>,
) -> Result<Vec<FileScanTask>> {
    let Some(current) = table.metadata().current_snapshot() else {
        return Ok(vec![]);
    };
    let said: Option<usize> = current
        .summary()
        .additional_properties
        .get("total-data-files")
        .and_then(|n| n.parse().ok());
    let mut short = (0, 0);
    for _ in 0..3 {
        let tasks = planned(scan()?).await?;
        if said.is_some_and(|n| tasks.len() >= n) {
            return Ok(tasks);
        }
        match live_files(table, current).await? {
            Some(live) if tasks.len() < live => short = (tasks.len(), live),
            _ => return Ok(tasks),
        }
        eprintln!(
            "memstore: a plan of {} came back with {} of its {} files: planned again",
            table.identifier(),
            short.0,
            short.1
        );
    }
    anyhow::bail!(
        "a plan of {} came back with {} of its {} files, three times over",
        table.identifier(),
        short.0,
        short.1
    )
}

/// The data files `snapshot` holds, as its manifest list counts them; none where it doesn't say.
async fn live_files(table: &Table, snapshot: &iceberg::spec::SnapshotRef) -> Result<Option<usize>> {
    let Some(list) = manifest_list(table, snapshot).await? else {
        return Ok(None);
    };
    Ok(list
        .entries()
        .iter()
        .filter(|m| m.content == iceberg::spec::ManifestContentType::Data)
        .map(|m| Some(m.added_files_count? as usize + m.existing_files_count? as usize))
        .sum())
}

/// Every scan task `scan` plans, or an error, never part of them. The planner reads the manifests in tasks it
/// spawns, and once the runtime is shutting down those are cancelled without a word: the plan's stream just ends, a
/// few files or none into the table, and the caller would take a table missing files for the whole table. So a plan
/// is answered only while the runtime still runs a task spawned after it (shutting down is for good, so one that
/// runs says none of the planner's was cancelled).
async fn planned(scan: iceberg::scan::TableScan) -> Result<Vec<FileScanTask>> {
    let tasks = scan.plan_files().await?.try_collect().await?;
    tokio::spawn(async {})
        .await
        .map_err(crate::crash::stopped)
        .context("the runtime is shutting down: a plan made now may be missing files")?;
    Ok(tasks)
}

/// The manifest list of `snapshot`; none for an encrypted one.
async fn manifest_list(
    table: &Table,
    snapshot: &iceberg::spec::SnapshotRef,
) -> Result<Option<iceberg::spec::ManifestList>> {
    if snapshot.encryption_key_id().is_some() {
        return Ok(None);
    }
    let bytes = table
        .file_io()
        .new_input(snapshot.manifest_list())?
        .read()
        .await?;
    Ok(Some(iceberg::spec::ManifestList::parse_with_version(
        &bytes,
        table.metadata().format_version(),
    )?))
}

/// The current snapshot's files read from `prev`'s and the manifests appended since, when every snapshot after
/// `prev`'s only appended data files: no file removed or rewritten, no row deleted, no manifest rewritten.
/// None otherwise, and the caller reads a full plan. A forget, an ACL change or a retraction appends rows, so
/// it is read here; a purge or a rewrite replaces files, so it is never read here.
async fn read_appended(
    table: &Table,
    since: Option<i64>,
    prev_files: &HashMap<String, Arc<Vec<RecordBatch>>>,
    prev_planned: &Planned,
) -> Result<Option<(HashMap<String, Arc<Vec<RecordBatch>>>, Planned)>> {
    let Some((tasks, planned)) = plan_appended(table, since, prev_planned).await? else {
        return Ok(None);
    };
    let mut keys: HashSet<String> = prev_files.keys().cloned().collect();
    keys.extend(tasks.iter().map(file_key));
    check_plan(table, &keys, &tasks).await?;
    let mut files = read_tasks(table, tasks, prev_files.clone()).await?;
    // Every file the cached snapshot had is still there (nothing was removed).
    for (k, b) in prev_files {
        files.entry(k.clone()).or_insert_with(|| b.clone());
    }
    Ok(Some((files, planned)))
}

/// The scan tasks of the data files appended to `table` since the snapshot `since`, planned as `prev_planned` was,
/// and what the next plan after them reads from: only the manifests the current snapshot names beyond
/// `prev_planned`'s, when every snapshot after `since` only appended data files (no file removed or rewritten, no
/// row deleted, no manifest rewritten). None otherwise: the caller plans the table in full.
async fn plan_appended(
    table: &Table,
    since: Option<i64>,
    prev_planned: &Planned,
) -> Result<Option<(Vec<FileScanTask>, Planned)>> {
    use iceberg::spec::{DataContentType, ManifestContentType, ManifestStatus, Operation};
    let meta = table.metadata();
    let (Some(current), Some(since), Some(template)) =
        (meta.current_snapshot(), since, &prev_planned.template)
    else {
        return Ok(None);
    };
    // Back from the current snapshot to the cached one, every step an append under the template's schema: a
    // task reads its file with the schema of the snapshot it was planned in, so a file appended after a column
    // was added must not be read with an older schema the template carries.
    let schema = Some(template.schema.schema_id());
    let mut at = current;
    while at.snapshot_id() != since {
        if at.summary().operation != Operation::Append || at.schema_id() != schema {
            return Ok(None);
        }
        match at.parent_snapshot_id().and_then(|p| meta.snapshot_by_id(p)) {
            Some(parent) => at = parent,
            // Not descended from the cached snapshot (or its history expired).
            None => return Ok(None),
        }
    }
    let Some(list) = manifest_list(table, current).await? else {
        return Ok(None);
    };
    let manifests: HashSet<String> = list
        .entries()
        .iter()
        .map(|m| m.manifest_path.clone())
        .collect();
    // A manifest the cached snapshot named is gone: manifests were rewritten.
    if !prev_planned.manifests.is_subset(&manifests) {
        return Ok(None);
    }
    let mut tasks = vec![];
    for m in list.entries() {
        if m.content != ManifestContentType::Data {
            return Ok(None);
        }
        if prev_planned.manifests.contains(&m.manifest_path) {
            continue;
        }
        let manifest = m.load_manifest(table.file_io()).await?;
        for e in manifest.entries() {
            if e.status() == ManifestStatus::Deleted || e.content_type() != DataContentType::Data {
                return Ok(None);
            }
            let f = e.data_file();
            tasks.push(FileScanTask {
                file_size_in_bytes: f.file_size_in_bytes(),
                start: 0,
                length: f.file_size_in_bytes(),
                record_count: Some(f.record_count()),
                data_file_path: f.file_path().to_string(),
                data_file_format: f.file_format(),
                deletes: vec![],
                partition: Some(f.partition().clone()),
                ..template.clone()
            });
        }
    }
    let planned = Planned {
        manifests: Arc::new(manifests),
        template: Some(template.clone()),
    };
    Ok(Some((tasks, planned)))
}

/// In a debug build every incremental plan is checked against a full plan, its files
/// (`keys`, the files it holds) and how each new one (`added`) is read. A divergence aborts the process: a refresh in
/// the background only logs its errors, and the test that hit it must fail.
async fn check_plan(table: &Table, keys: &HashSet<String>, added: &[FileScanTask]) -> Result<()> {
    if !cfg!(debug_assertions) {
        return Ok(());
    }
    let full = plan_all(table).await?;
    let full_keys: HashSet<String> = full.iter().map(file_key).collect();
    let by_key: HashMap<String, &FileScanTask> = full.iter().map(|t| (file_key(t), t)).collect();
    let misread = added.iter().find(|t| {
        by_key.get(&file_key(t)).is_none_or(|f| {
            f.schema != t.schema
                || f.project_field_ids != t.project_field_ids
                || f.partition != t.partition
                || f.record_count != t.record_count
        })
    });
    if full_keys != *keys || misread.is_some() {
        use std::io::Write as _;
        // Not eprintln: a test holds back what that prints, and the abort would lose it.
        let _ = writeln!(
            std::io::stderr(),
            "plan check: the incremental plan of {} differs from the full plan: {} files only in it, \
             {} only in the full plan, new file read differently: {:?} (the full plan holds {} files, the snapshot \
             says {:?})",
            table.metadata().location(),
            keys.difference(&full_keys).count(),
            full_keys.difference(keys).count(),
            misread.map(|t| &t.data_file_path),
            full.len(),
            table
                .metadata()
                .current_snapshot()
                .and_then(|s| s.summary().additional_properties.get("total-data-files"))
        );
        std::process::abort();
    }
    Ok(())
}

/// Decoded batches per task's file, reusing `cached` for files already read.
pub(crate) async fn read_tasks(
    table: &Table,
    tasks: Vec<FileScanTask>,
    mut cached: HashMap<String, Arc<Vec<RecordBatch>>>,
) -> Result<HashMap<String, Arc<Vec<RecordBatch>>>> {
    let reads = tasks.into_iter().map(|task| {
        let key = file_key(&task);
        let hit = cached.remove(&key);
        async move {
            if let Some(batches) = hit {
                return Ok::<_, anyhow::Error>((key, batches));
            }
            Ok((key, Arc::new(read_task(table, task).await?)))
        }
    });
    Ok(futures::stream::iter(reads)
        .buffer_unordered(LOAD_CONCURRENCY)
        .try_collect::<Vec<_>>()
        .await?
        .into_iter()
        .collect())
}

pub fn ts(values: impl IntoIterator<Item = Option<i64>>) -> ArrayRef {
    Arc::new(TimestampMicrosecondArray::from_iter(values).with_timezone("+00:00"))
}

/// What follows the model in an extractor's id `<model>@<prompt hash>[+…]`: the last `@` followed by eight hex
/// digits and then the end or a `+` (a model's name may hold an `@` of its own, as Vertex's do). None for an id
/// without one.
fn after_model(id: &str) -> Option<&str> {
    id.char_indices()
        .rev()
        .filter(|&(_, c)| c == '@')
        .find_map(|(i, _)| {
            let rest = &id[i + 1..];
            let hash = rest.get(..8)?;
            (hash.chars().all(|c| c.is_ascii_hexdigit())
                && rest[8..].chars().next().is_none_or(|c| c == '+')
                && i > 0)
                .then(|| &id[i..])
        })
}

/// Every row of text column `col` of `b` (as stored, or coded in the table cache: [`coded`]).
pub fn strings(b: &RecordBatch, col: &str) -> Vec<String> {
    let a = text(b, col).expect(col);
    (0..a.len()).map(|i| a.value(i).to_string()).collect()
}

/// Every row of fact id column `col` of `b` ([`strings`]), each read straight into a [`FactId`].
pub fn fact_ids(b: &RecordBatch, col: &str) -> Vec<FactId> {
    let a = text(b, col).expect(col);
    (0..a.len()).map(|i| FactId::from(a.value(i))).collect()
}

/// A fact id column as written to a table or the index: each id's text ([`FactId::text`]), byte for byte what a
/// `String` id wrote.
pub fn fact_id_array<'a>(ids: impl IntoIterator<Item = &'a FactId>) -> ArrayRef {
    let mut b = arrow_array::builder::StringBuilder::new();
    for id in ids {
        b.append_value(&*id.text());
    }
    Arc::new(b.finish())
}

/// [`fact_ids`] of a column that may be missing or hold nulls ([`optional_strings`]).
pub fn optional_fact_ids(b: &RecordBatch, col: &str) -> Vec<Option<FactId>> {
    match b.column_by_name(col) {
        None => vec![None; b.num_rows()],
        Some(a) => {
            let a = Text::of(a.as_ref()).expect(col);
            (0..a.len())
                .map(|i| (!a.is_null(i)).then(|| FactId::from(a.value(i))))
                .collect()
        }
    }
}

/// The commit, episode and extractor of a batch of cached extraction records, read in place (coded or not:
/// [`coded`]). The cache holds a file of them as one batch (1.2M rows on a large org), so copying each row's text
/// out ([`strings`]) held some 300 MB at once on every read of who read what; a reader copies only what it keeps.
fn extraction_columns(b: &RecordBatch) -> (Text<'_>, Text<'_>, Text<'_>) {
    let col = |c: &str| text(b, c).expect(c);
    (col("commit_id"), col("episode_id"), col("extractor"))
}

/// A text column of `b` as the table cache holds it (as stored, or coded: [`coded`]), for a read of its rows that
/// copies only what it keeps ([`strings`] copies every row).
pub fn string_column<'a>(b: &'a RecordBatch, col: &str) -> Text<'a> {
    text(b, col).expect(col)
}

pub fn optional_strings(b: &RecordBatch, col: &str) -> Vec<Option<String>> {
    match b.column_by_name(col) {
        None => vec![None; b.num_rows()],
        Some(a) => {
            let a = Text::of(a.as_ref()).expect(col);
            (0..a.len())
                .map(|i| (!a.is_null(i)).then(|| a.value(i).to_string()))
                .collect()
        }
    }
}

pub fn timestamps(b: &RecordBatch, col: &str) -> Vec<Option<i64>> {
    let a = b
        .column_by_name(col)
        .expect(col)
        .as_primitive::<TimestampMicrosecondType>();
    (0..a.len())
        .map(|i| (!a.is_null(i)).then(|| a.value(i)))
        .collect()
}

/// Bodies read through a session's check that its reader may see them ([`Session::episode_body`],
/// [`Session::engine_document`]), by path, for [`bodies::ttl`]: an episode's body never changes once written (a new
/// version is a new episode), and every advice lookup reads the same ones again (the team's map, 3 MB on a busy org,
/// and its notes: one org's lookups read some 1,500 bodies 400,000 times an hour). Only a read that passed the check
/// is answered from it, so an episode taken away is not served once a session's view has it gone; one deleted in
/// another process (a purge, offboarding) still answers from here until its entry is [`bodies::ttl`] old: no longer
/// than a session's view may lag by default ([`Store::hard_staleness`]). An erasure in this process drops
/// the entries of the bodies it deletes.
pub(crate) mod bodies {
    use std::sync::{Arc, LazyLock};
    use std::time::{Duration, Instant};

    /// How long a read body is answered from memory: a minute.
    pub(crate) fn ttl() -> Duration {
        Duration::from_millis(crate::settings::fixed("body_ttl_ms", 60_000))
    }
    /// The most bytes the bodies held take.
    const CAPACITY: u64 = 8 << 20;
    /// The largest body held: the team's map is a few MB on a busy org; a transcript bigger than this isn't read again.
    const LARGEST: usize = 4 << 20;

    /// A body, and when it was read.
    type Held = (Instant, Arc<[u8]>);

    #[derive(Clone)]
    struct Weigh;
    impl quick_cache::Weighter<String, Held> for Weigh {
        fn weight(&self, k: &String, v: &Held) -> u64 {
            (k.len() + v.1.len()).max(1) as u64
        }
    }

    static HELD: LazyLock<quick_cache::sync::Cache<String, Held, Weigh>> =
        LazyLock::new(|| quick_cache::sync::Cache::with_weighter(1_024, CAPACITY, Weigh));

    /// The body at `path`, read less than [`ttl`] ago.
    pub(crate) fn get(path: &str) -> Option<Vec<u8>> {
        let (at, body) = HELD.get(path)?;
        if at.elapsed() < ttl() {
            return Some(body.to_vec());
        }
        HELD.remove(path);
        None
    }

    /// Holds `body`, just read at `path`.
    pub(crate) fn put(path: &str, body: &[u8]) {
        if body.len() <= LARGEST {
            HELD.insert(path.to_string(), (Instant::now(), Arc::from(body)));
        }
    }

    /// Drops the body at `path`: deleted.
    pub(crate) fn forget(path: &str) {
        HELD.remove(path);
    }
}

/// Tests: waits here while the file that `AMPUP_MEMORY_TEST` gives `key` is there, having said so in one beside it.
#[cfg(debug_assertions)]
pub async fn pause_here(key: &str) -> Result<()> {
    if let Some(f) = settings::test(key).map(std::path::PathBuf::from)
        && f.exists()
    {
        std::fs::write(f.with_extension("reached"), "")?;
        while f.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    Ok(())
}

/// How long after a commit put its bodies they still count as just written ([`Store::check_bodies`]).
const BODIES_FRESH: Duration = Duration::from_secs(30 * 60);

/// Whether bodies put at `put` no longer count as just written: by the wall clock, which goes on while the machine
/// sleeps. One set back since can't tell, so they don't.
fn bodies_old(put: std::time::SystemTime) -> bool {
    let fresh = BODIES_FRESH;
    #[cfg(debug_assertions)]
    let fresh = settings::test("bodies_fresh_secs")
        .map_or(fresh, |s| Duration::from_secs(s.parse().unwrap()));
    put.elapsed().map_or(true, |age| age >= fresh)
}

/// Write the bodies of `episodes` beside the episodes `table`. Same body, same path: rewriting it is idempotent. Bounded
/// concurrency: a large batch must not open thousands of connections to the object store at once.
async fn write_bodies(table: &Table, episodes: &[&Episode]) -> Result<()> {
    // Owned inputs per future (not a closure over borrows) keep the commit future `Send` for every lifetime, so it can
    // be spawned. Each body is copied for its write as the write starts, so at most as many copies as writes under way
    // are held, never the whole batch's at once.
    let writes = (0..episodes.len()).map(|i| {
        let e = episodes[i];
        let (io, path) = (table.file_io().clone(), body_path(table, &e.episode_id));
        let (id, body) = (e.episode_id.clone(), Bytes::from(e.body.clone()));
        async move {
            with_retries(|| async {
                io.new_output(path.clone())?
                    .write(body.clone())
                    .await
                    .with_context(|| format!("write body of episode {id}"))
            })
            .await
        }
    });
    futures::stream::iter(writes)
        .buffer_unordered(64)
        .try_collect::<Vec<_>>()
        .await?;
    Ok(())
}

/// Episode bodies sit under the episodes table's own location, so storage credentials
/// vended per table (Snowflake Horizon) cover them.
pub(crate) fn body_path(episodes: &Table, episode_id: &str) -> String {
    format!(
        "{}/bodies/{}",
        episodes.metadata().location().trim_end_matches('/'),
        episode_id
    )
}

/// Each committed, unretracted episode's newest row among the episodes table's `rows`, as `vis` sees them
/// ([`Store::current_episodes_seen`]).
fn newest_episodes(rows: &[RecordBatch], vis: &Vis) -> HashMap<String, Episode> {
    let mut newest: HashMap<String, (i64, Episode)> = HashMap::new();
    for b in rows {
        let (commit, id, source, have) = (
            strings(b, "commit_id"),
            strings(b, "episode_id"),
            strings(b, "source"),
            strings(b, "acl"),
        );
        let (at, occurred) = (timestamps(b, "recorded_at"), timestamps(b, "occurred_at"));
        let (about, indexed, document, conversation) = (
            optional_strings(b, "about"),
            optional_bools(b, "index_text"),
            optional_strings(b, "document"),
            optional_strings(b, "conversation"),
        );
        for i in 0..b.num_rows() {
            let at = at[i].unwrap_or(i64::MIN);
            // A retracted episode is gone: no ACL change brings it back.
            if !vis.committed.contains(&commit[i]) || vis.is_retracted(&id[i]) {
                continue;
            }
            let row = Episode {
                episode_id: id[i].clone(),
                source: source[i].clone(),
                occurred_at: occurred[i].unwrap_or_default(),
                acl: split_list(&have[i]),
                about: about[i].as_deref().map(split_list).unwrap_or_default(),
                index_text: indexed[i].unwrap_or(true),
                body: vec![],
                recorded_at: Some(at),
                document: document[i].clone(),
                conversation: conversation[i].clone(),
            };
            match newest.get_mut(&id[i]) {
                Some((seen, _)) if *seen > at => {}
                // rows recorded at the same instant (one batch) are one state: their ACLs union
                Some((seen, have)) if *seen == at => {
                    for a in row.acl {
                        if !have.acl.contains(&a) {
                            have.acl.push(a);
                        }
                    }
                }
                _ => {
                    newest.insert(id[i].clone(), (at, row));
                }
            }
        }
    }
    let newest = newest.into_iter().map(|(id, (_, e))| (id, e)).collect();
    naming_conversations(newest, rows, vis)
}

/// `newest` (each episode's newest row among `rows`), each with the conversation any committed row of it names: a server
/// from before the column wrote its newest without it, and what is written from that row keeps it.
fn naming_conversations(
    mut newest: HashMap<String, Episode>,
    rows: &[RecordBatch],
    vis: &Vis,
) -> HashMap<String, Episode> {
    for b in rows {
        let Some(of) = text_of(b, "conversation") else {
            continue;
        };
        let (commit, id) = (
            string_column(b, "commit_id"),
            string_column(b, "episode_id"),
        );
        for i in (0..b.num_rows()).filter(|&i| !of.is_null(i)) {
            if let Some(e) = newest.get_mut(id.value(i))
                && e.conversation.is_none()
                && vis.committed.contains(commit.value(i))
            {
                e.conversation = Some(of.value(i).to_string());
            }
        }
    }
    newest
}

/// Facts rows of a batch as (commit id, fact). `sources` names the source-episodes column,
/// which differs between the Iceberg table and the search index. A cached facts batch kept without its quote and
/// cite gives its rows as decoded with them ([`fact_rows::shed_rows`]).
pub fn decode_facts(b: &RecordBatch, sources: &str) -> Vec<(String, Fact)> {
    if let Some(rows) = fact_rows::shed_rows(b) {
        return rows
            .iter()
            .map(|(c, f)| (c.to_string(), Fact::clone(f)))
            .collect();
    }
    let s = |n: &str| strings(b, n);
    let (commit, fid, ent, pred, val, src) = (
        s("commit_id"),
        // Read straight into ids: a UUID's text is never copied out.
        string_column(b, "fact_id"),
        s("entity"),
        s("predicate"),
        s("value"),
        s(sources),
    );
    let ts = |n: &str| -> Vec<Option<i64>> {
        let a = b.column_by_name(n).expect(n);
        match a.data_type() {
            arrow_schema::DataType::Int64 => {
                let a = a.as_primitive::<arrow_array::types::Int64Type>();
                (0..a.len())
                    .map(|i| (!a.is_null(i)).then(|| a.value(i)))
                    .collect()
            }
            _ => timestamps(b, n),
        }
    };
    let (from, to) = (ts("valid_from"), ts("valid_to"));
    // Rows written before the quote and typed columns existed have none.
    let quote = optional_strings(b, "quote");
    let (etype, vtype, vref) = (
        optional_strings(b, "entity_type"),
        optional_strings(b, "value_type"),
        optional_strings(b, "value_ref"),
    );
    let vnum = optional_f64(b, "value_num");
    let vts = optional_micros(b, "value_ts");
    let (unit, cite, basis) = (
        optional_strings(b, "unit"),
        optional_strings(b, "cite"),
        optional_strings(b, "time_basis"),
    );
    let tags = optional_strings(b, "tags");
    let mut one = Interner::default();
    (0..b.num_rows())
        .map(|i| {
            let typed = TypedValue {
                value_num: vnum[i],
                value_ts: vts[i],
                unit: one.opt(&unit[i]),
            };
            (
                commit[i].clone(),
                Fact {
                    fact_id: FactId::from(fid.value(i)),
                    entity: one.get(&ent[i]),
                    predicate: one.get(&pred[i]),
                    value: val[i].clone(),
                    valid_from: from[i].unwrap_or_default(),
                    valid_to: to[i],
                    source_episodes: one.list(&src[i]),
                    quote: one.opt(&quote[i]),
                    entity_type: one.opt(&etype[i]),
                    value_type: one.opt(&vtype[i]),
                    typed: typed.boxed(),
                    value_ref: one.opt(&vref[i]),
                    cite: one.opt(&cite[i]),
                    time_basis: one.opt(&basis[i]),
                    tags: one.list(tags[i].as_deref().unwrap_or_default()),
                },
            )
        })
        .collect()
}

/// The strings of one batch's facts, each value held once ([`SharedStr`]): a batch's rows name a few subjects,
/// predicates and types, and a commit's facts cite the same episodes, quotes and cites. Each list of a batch is held
/// once too (a commit's facts name the same episodes). Only within the one decode, so nothing outlives the rows that
/// hold it, and what each row holds is the value it decoded.
#[derive(Default)]
struct Interner<'a> {
    strs: HashMap<&'a str, SharedStr>,
    lists: HashMap<&'a str, Arc<[SharedStr]>>,
}

impl<'a> Interner<'a> {
    fn get(&mut self, s: &'a str) -> SharedStr {
        if s.is_empty() {
            return SharedStr::default();
        }
        self.strs
            .entry(s)
            .or_insert_with(|| SharedStr::from(s))
            .clone()
    }

    /// Row `i`'s value of a text column.
    fn at(&mut self, c: Text<'a>, i: usize) -> SharedStr {
        self.get(c.value(i))
    }

    fn opt(&mut self, s: &'a Option<String>) -> Option<SharedStr> {
        s.as_deref().map(|s| self.get(s))
    }

    /// A comma-separated list ([`split_list`]): the one this decode made of the same text, else a new one.
    fn list(&mut self, s: &'a str) -> Arc<[SharedStr]> {
        if let Some(l) = self.lists.get(s) {
            return l.clone();
        }
        let l: Arc<[SharedStr]> = s
            .split(',')
            .filter(|x| !x.is_empty())
            .map(|x| self.get(x))
            .collect();
        self.lists.insert(s, l.clone());
        l
    }
}

/// [`decode_facts`] of the rows of `b` that `mask` selects (a null selects none), as a filter of the batch would
/// give them.
pub fn decode_facts_where(
    b: &RecordBatch,
    sources: &str,
    mask: &arrow_array::BooleanArray,
) -> Result<Vec<(String, Fact)>> {
    match fact_rows::shed_rows(b) {
        Some(rows) => Ok(rows
            .iter()
            .enumerate()
            .filter(|(i, _)| mask.is_valid(*i) && mask.value(*i))
            .map(|(_, (c, f))| (c.to_string(), Fact::clone(f)))
            .collect()),
        None => Ok(decode_facts(
            &arrow_select::filter::filter_record_batch(b, mask)?,
            sources,
        )),
    }
}

pub fn optional_bools(b: &RecordBatch, col: &str) -> Vec<Option<bool>> {
    match b.column_by_name(col) {
        None => vec![None; b.num_rows()],
        Some(a) => {
            let a = a.as_boolean();
            (0..a.len())
                .map(|i| (!a.is_null(i)).then(|| a.value(i)))
                .collect()
        }
    }
}

pub fn optional_f64(b: &RecordBatch, col: &str) -> Vec<Option<f64>> {
    match b.column_by_name(col) {
        None => vec![None; b.num_rows()],
        Some(a) => {
            let a = a.as_primitive::<arrow_array::types::Float64Type>();
            (0..a.len())
                .map(|i| (!a.is_null(i)).then(|| a.value(i)))
                .collect()
        }
    }
}

/// Microseconds from a timestamp column (the Iceberg table) or an Int64 one (the index).
pub fn optional_micros(b: &RecordBatch, col: &str) -> Vec<Option<i64>> {
    match b.column_by_name(col) {
        None => vec![None; b.num_rows()],
        Some(a) => match a.data_type() {
            arrow_schema::DataType::Int64 => {
                let a = a.as_primitive::<arrow_array::types::Int64Type>();
                (0..a.len())
                    .map(|i| (!a.is_null(i)).then(|| a.value(i)))
                    .collect()
            }
            _ => timestamps(b, col),
        },
    }
}

/// Reject malformed ACL entries and source ids before anything is written.
fn validate_write(episodes: &[Episode], facts: &[Fact]) -> Result<()> {
    for e in episodes {
        for a in &e.acl {
            validate_acl_entry(a)?;
        }
        for id in &e.about {
            anyhow::ensure!(
                !id.trim().is_empty() && !id.contains(','),
                "episode about ids must be non-empty and contain no comma, got {id:?}"
            );
        }
    }
    for f in facts {
        for id in f.source_episodes.iter() {
            anyhow::ensure!(
                id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                "source episode id must be a sha256 hex digest, got {id:?}"
            );
        }
        if let Some(c) = &f.cite {
            serde_json::from_str::<episode_types::Cite>(c).map_err(|e| {
                anyhow::anyhow!("fact {}: cite is not a citation ({e}): {c}", f.fact_id)
            })?;
        }
        if let Some(t) = &f.time_basis {
            anyhow::ensure!(
                TIME_BASES.contains(&t.as_str()),
                "fact {}: time_basis must be one of {}, got {t:?}",
                f.fact_id,
                TIME_BASES.join(", ")
            );
        }
        anyhow::ensure!(
            !claims_note(f) || is_note_fact(f),
            "fact {}: a {NOTE} under a note's id or on {NOTE}:<id> is a note's own fact, written with the note",
            f.fact_id
        );
        anyhow::ensure!(
            f.tags.len() <= MAX_TAGS && f.tags.iter().all(|t| valid_tag(t)),
            "fact {}: at most {MAX_TAGS} tags, each lower-case letters, digits, _ and - (at most 32)",
            f.fact_id
        );
    }
    Ok(())
}

/// ACLs are stored comma-joined, so an entry must not be able to smuggle in a second one.
pub fn validate_acl_entry(a: &str) -> Result<()> {
    // A person may be an email with a plus tag; a group or a role never is.
    let ok = a == "*"
        || match a.split_once(':') {
            Some(("user", id)) => auth::is_user_id(id),
            Some(("group" | "role", id)) => auth::is_acl_id(id),
            _ => false,
        };
    anyhow::ensure!(
        ok,
        "invalid ACL entry {a:?}: expected *, user:<id>, group:<id> or role:<name>"
    );
    Ok(())
}

pub fn split_list(s: &str) -> Vec<String> {
    s.split(',')
        .filter(|x| !x.is_empty())
        .map(String::from)
        .collect()
}

/// A stored comma-separated list of fact ids, as [`split_list`] reads one.
pub fn split_fact_ids(s: &str) -> Vec<FactId> {
    s.split(',')
        .filter(|x| !x.is_empty())
        .map(FactId::from)
        .collect()
}

/// Fact ids as a stored comma-separated list: what [`split_fact_ids`] reads back.
pub fn join_fact_ids(ids: &[FactId]) -> String {
    let mut out = String::with_capacity(ids.len() * 37);
    for (i, id) in ids.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&id.text());
    }
    out
}

pub fn now_micros() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

/// Rows of `table`'s current snapshot: `columns` only (none: all), of the data files `filter` may
/// match (their column bounds decide, so files wholly outside it are never read).
pub async fn scan_rows(
    table: &Table,
    columns: Option<&[&str]>,
    filter: Option<iceberg::expr::Predicate>,
) -> Result<Vec<RecordBatch>> {
    let tasks = scan_tasks(table, columns, filter).await?;
    let reads = tasks.into_iter().map(|t| read_task(table, t));
    Ok(futures::future::try_join_all(reads)
        .await?
        .into_iter()
        .flatten()
        .collect())
}

/// Files [`scan_files`] reads at once.
const SCAN_AT_ONCE: usize = 16;

/// [`scan_rows`] a file at a time, in the same order, for a table too large to hold decoded whole: only
/// [`SCAN_AT_ONCE`] files are held, and each is the caller's to drop.
pub(crate) async fn scan_files(
    table: &Table,
    columns: Option<&[&str]>,
    filter: Option<iceberg::expr::Predicate>,
) -> Result<impl futures::Stream<Item = Result<Vec<RecordBatch>>>> {
    let tasks = scan_tasks(table, columns, filter).await?;
    Ok(futures::stream::iter(tasks)
        .map(move |t| read_task(table, t))
        .buffered(SCAN_AT_ONCE))
}

async fn scan_tasks(
    table: &Table,
    columns: Option<&[&str]>,
    filter: Option<iceberg::expr::Predicate>,
) -> Result<Vec<FileScanTask>> {
    if table.metadata().current_snapshot().is_none() {
        return Ok(vec![]);
    }
    let scan = || match columns {
        Some(c) => table.scan().select(c.iter().copied()),
        None => table.scan().select_all(),
    };
    match filter {
        Some(f) => planned(scan().with_filter(f).build()?).await,
        None => planned_whole(table, || Ok(scan().build()?)).await,
    }
}

/// The directory's changes after `after` (none: all of them), in the order they apply: by time, and
/// changes that share one (only writers from before compare-and-set made such) by their content, so
/// every server folds them alike.
/// One batch of `memory_system.installations` as events.
fn installation_batch(b: &RecordBatch) -> Vec<people::installations::Event> {
    let (at, actor, op, id) = (
        timestamps(b, "at"),
        strings(b, "actor"),
        strings(b, "op"),
        strings(b, "installation_id"),
    );
    let (provider, group_ref, on_behalf_of) = (
        optional_strings(b, "provider"),
        optional_strings(b, "group_ref"),
        optional_strings(b, "on_behalf_of"),
    );
    (0..b.num_rows())
        .map(|i| people::installations::Event {
            at: at[i].unwrap_or_default(),
            actor: actor[i].clone(),
            op: op[i].clone(),
            installation_id: id[i].clone(),
            provider: provider[i].clone(),
            group_ref: group_ref[i].clone(),
            on_behalf_of: on_behalf_of[i].clone(),
        })
        .collect()
}

async fn directory_rows(table: &Table, after: Option<i64>) -> Result<Vec<directory::Event>> {
    let filter = after.map(|a| {
        iceberg::expr::Reference::new("at")
            .greater_than(iceberg::spec::Datum::timestamptz_micros(a))
    });
    let mut events = vec![];
    for b in scan_rows(table, None, filter).await? {
        let (at, actor, op, org) = (
            timestamps(&b, "at"),
            strings(&b, "actor"),
            strings(&b, "op"),
            strings(&b, "org"),
        );
        let (team, user, role, detail) = (
            optional_strings(&b, "team"),
            optional_strings(&b, "user"),
            optional_strings(&b, "role"),
            optional_strings(&b, "detail"),
        );
        let version = match b.column_by_name("version") {
            Some(_) => longs(&b, "version"),
            None => vec![None; b.num_rows()],
        };
        for i in 0..b.num_rows() {
            events.push(directory::Event {
                version: version[i].unwrap_or(1),
                at: at[i].unwrap_or_default(),
                actor: actor[i].clone(),
                op: op[i].clone(),
                org: org[i].clone(),
                team: team[i].clone(),
                user: user[i].clone(),
                role: role[i].clone(),
                detail: detail[i].clone(),
            });
        }
    }
    if let Some(a) = after {
        events.retain(|e| e.at > a);
    }
    events.sort_by(|a, b| {
        type Key<'a> = (i64, &'a str, &'a str, [&'a Option<String>; 4], &'a str);
        fn key(e: &directory::Event) -> Key<'_> {
            let rest = [&e.team, &e.user, &e.role, &e.detail];
            (e.at, &e.op, &e.org, rest, &e.actor)
        }
        key(a).cmp(&key(b))
    });
    Ok(events)
}

fn directory_columns(events: &[directory::Event]) -> Vec<(&'static str, ArrayRef)> {
    let col = |f: &dyn Fn(&directory::Event) -> Option<&str>| -> ArrayRef {
        Arc::new(StringArray::from(events.iter().map(f).collect::<Vec<_>>()))
    };
    vec![
        ("at", ts(events.iter().map(|e| Some(e.at)))),
        ("actor", col(&|e| Some(e.actor.as_str()))),
        ("op", col(&|e| Some(e.op.as_str()))),
        ("org", col(&|e| Some(e.org.as_str()))),
        ("team", col(&|e| e.team.as_deref())),
        ("user", col(&|e| e.user.as_deref())),
        ("role", col(&|e| e.role.as_deref())),
        ("detail", col(&|e| e.detail.as_deref())),
        (
            "version",
            Arc::new(Int64Array::from(
                events.iter().map(|e| Some(e.version)).collect::<Vec<_>>(),
            )),
        ),
    ]
}

/// How many rows `table`'s current snapshot holds, from its metadata (the snapshot's summary, or the
/// data files' record counts); none if it doesn't say.
async fn live_rows(table: &Table) -> Result<Option<u64>> {
    let Some(snap) = table.metadata().current_snapshot() else {
        return Ok(Some(0));
    };
    if let Some(n) = snap
        .summary()
        .additional_properties
        .get("total-records")
        .and_then(|n| n.parse().ok())
    {
        return Ok(Some(n));
    }
    let tasks = planned_whole(table, || Ok(table.scan().select_all().build()?)).await?;
    if tasks.iter().any(|t| !t.deletes.is_empty()) {
        return Ok(None);
    }
    Ok(tasks.iter().map(|t| t.record_count).sum())
}

/// A column a table may predate: all none when it does.
pub fn optional_longs(b: &RecordBatch, col: &str) -> Vec<Option<i64>> {
    match b.column_by_name(col) {
        None => vec![None; b.num_rows()],
        Some(_) => longs(b, col),
    }
}

pub fn longs(b: &RecordBatch, col: &str) -> Vec<Option<i64>> {
    let a = b
        .column_by_name(col)
        .expect(col)
        .as_primitive::<arrow_array::types::Int64Type>();
    (0..a.len())
        .map(|i| (!a.is_null(i)).then(|| a.value(i)))
        .collect()
}

/// A key use: `(sha256, org, name, µs since the epoch)`.
pub type KeyUse = (String, String, String, i64);

#[cfg(test)]
mod principal_tests {
    use super::Principal;

    #[test]
    fn snowflake_users_and_roles_match_exactly_and_fail_closed() {
        let acl = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let alice = Principal::new("ALICE", &["role:SALES", "acme"]);
        assert!(alice.can_see(&acl(&["user:ALICE"])));
        assert!(alice.can_see(&acl(&["role:SALES"])));
        // quoted Snowflake names are case-sensitive: "alice" is not ALICE
        assert!(!alice.can_see(&acl(&["user:alice"])));
        assert!(!alice.can_see(&acl(&["role:sales"])));
        assert!(alice.can_see(&acl(&["group:acme"])));
        assert!(alice.can_see(&acl(&["*"])));
        assert!(!alice.can_see(&acl(&["role:ENG", "user:bob"])));
        // a group named like a role is not the role, and a role is not a group
        assert!(!alice.can_see(&acl(&["group:role:SALES"])));
        assert!(!Principal::new("BOB", &["SALES"]).can_see(&acl(&["role:SALES"])));
        assert!(!alice.can_see(&acl(&[])));
        assert!(!alice.can_see(&acl(&["role:", "user:", "bogus"])));
    }
}
