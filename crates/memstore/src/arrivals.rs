//! What arrived in a window of time, from the episodes' own rows rather than a search of what they say: per kind of
//! source (`linear`, `sentry`, `slack`), how many episodes occurred in the window and when the latest did, and which
//! of them no extraction has read for facts yet. Facts are extracted after an episode arrives, and a search finds an
//! episode with no facts only by its words, so "what came in since nine?" is answered here, from what ingest
//! recorded, never from whether a search found it. `search_memory` adds it to a dated search.
//!
//! Only episodes the reader may read count, as they are visible in the session asked about (its ACLs, retractions
//! and retention). An arrival is an episode of source data: not the engine's own documents, sessions, transcripts
//! or notes the server kept, which extraction never reads ([`crate::extract::typed`]).
//!
//! Cost: no body is read to count. The episodes' rows are already held in memory (the passage search reads them on
//! every search), and one pass over their `occurred_at` column (or `recorded_at`, [`Clock`]) picks the window.
//! Whether an episode was read for facts is the extractions table's: each read an extraction commits names its
//! episode. Those rows are indexed by episode once per version of the table and kept, so a call looks up only the
//! episodes in its window: the index holds where each episode's rows are (16 bytes a row), and the rows themselves,
//! already held by the table cache, say which episode and commit, never copied. Only the listed episodes (at most
//! [`Ask::list`]) are read, for their titles, once per server: an episode's id is its text's hash.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::Result;
use arrow_array::cast::AsArray;
use arrow_array::types::{Int64Type, TimestampMicrosecondType};
use arrow_array::{Array, RecordBatch};
use futures::StreamExt;

use crate::held_titles::RECORDS;
use crate::{EPISODES, EXTRACTIONS, Episode, FAILED_TRY, Principal, Scope, Session, Store};

/// What to count: the episodes that occurred (or, on the [`Clock::Received`] clock, reached the store) from `from`
/// to `to` (microseconds since the epoch, both included; None: no bound), of these kinds of source ([`kind_of`])
/// and episode types (`slack_thread`; empty: any), but none of `except`, and how many of those not read for facts
/// to name. `records`: a note counts only where the source it names is a record (`linear:ENG-12`), not a label
/// of its author's own (`hourly-check`), which says what someone wrote, not what arrived.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ask<'a> {
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub kinds: &'a [&'a str],
    pub types: &'a [&'a str],
    pub list: usize,
    pub clock: Clock,
    pub except: &'a [&'a str],
    pub records: bool,
}

/// Which time an episode's window is read on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Clock {
    /// When it happened at its source (`occurred_at`): what a search for a period means.
    #[default]
    Occurred,
    /// When the store first recorded it (`recorded_at`): whether anything arrived, whatever its date says. An
    /// episode recorded again (its ACL changed) arrived when it was first recorded.
    Received,
}

/// One kind of source's arrivals: how many, the latest one's time, and how many no extraction has read yet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Kind {
    pub kind: String,
    pub episodes: usize,
    pub latest: i64,
    pub unread: usize,
}

/// An arrival no extraction has read for facts yet.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Unread {
    pub episode_id: String,
    pub source: String,
    pub occurred_at: i64,
    /// Its first line (an email's subject, an issue's title), once [`titles`] has read it.
    pub title: Option<String>,
}

/// What arrived in a window: per kind of source, the most episodes first; in all; and the newest of those not read
/// for facts, at most [`Ask::list`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Arrivals {
    pub kinds: Vec<Kind>,
    pub episodes: usize,
    pub unread: usize,
    pub listed: Vec<Unread>,
}

impl Arrivals {
    /// Another scope's arrivals added to these: counts summed, the newest unread listed.
    pub fn add(&mut self, other: Arrivals, list: usize) {
        self.episodes += other.episodes;
        self.unread += other.unread;
        for k in other.kinds {
            match self.kinds.iter_mut().find(|m| m.kind == k.kind) {
                Some(m) => {
                    m.episodes += k.episodes;
                    m.unread += k.unread;
                    m.latest = m.latest.max(k.latest);
                }
                None => self.kinds.push(k),
            }
        }
        most_first(&mut self.kinds);
        self.listed.extend(other.listed);
        newest_first(&mut self.listed);
        self.listed.truncate(list);
    }
}

/// The kinds with the most episodes first, then the latest.
fn most_first(kinds: &mut [Kind]) {
    kinds.sort_by_key(|k| std::cmp::Reverse((k.episodes, k.latest)));
}

/// Newest first, the same order every time.
fn newest_first(listed: &mut [Unread]) {
    listed.sort_by(|a, b| (b.occurred_at, &a.episode_id).cmp(&(a.occurred_at, &b.episode_id)));
}

/// The kind of source an episode is from: its source up to the first `:` (`linear` of `linear:ENG-12`), lowercase,
/// as passage search groups sources. A note an agent or a script remembered is of the kind of the source it named
/// (`linear` of `mcp:remember_memory:key:acme/feed:linear:ENG-12`), `note` when it named none.
pub fn kind_of(source: &str) -> String {
    let named = crate::profile::author_of(source).map_or(source, |(_, rest)| rest);
    match named
        .split(':')
        .next()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        Some(k) => k.to_lowercase(),
        None => "note".into(),
    }
}

/// Whether an episode from `source` is source data that arrived: one extraction reads for facts, and not a note
/// of a run, a session or the server's own.
fn arrival(session: &Session, source: &str, records: bool) -> bool {
    if crate::profile::author_of(source)
        .is_some_and(|(_, rest)| !crate::profile::is_note(rest) || (records && !rest.contains(':')))
    {
        return false;
    }
    let ep = Episode {
        episode_id: String::new(),
        source: source.to_string(),
        occurred_at: 0,
        acl: vec![],
        about: vec![],
        index_text: true,
        body: vec![],
        recorded_at: None,
        document: None,
        conversation: None,
    };
    crate::extract::typed(session.scope(), &ep)
}

/// What arrived in `session` as `who` may read it, as `ask` asks. `seen` (when reading several scopes) holds the
/// episodes counted already, by id and by source, and gains these: one held in two scopes counts once.
pub async fn of(
    store: &Store,
    session: &Session,
    who: &Principal,
    ask: &Ask<'_>,
    mut seen: Option<&mut HashSet<String>>,
) -> Result<Arrivals> {
    let vis = session.vis();
    let ns = session.scope().namespace();
    let rows = store.rows(&ns, EPISODES).await?.rows;
    let clock = match ask.clock {
        Clock::Occurred => "occurred_at",
        Clock::Received => "recorded_at",
    };
    // (id, source, time) of each episode in the window the reader may read, once.
    let mut found: Vec<(&str, &str, i64)> = vec![];
    let mut once: HashSet<&str> = HashSet::new();
    for b in rows.iter() {
        let (Some(at), Some(id), Some(source)) = (
            b.column_by_name(clock),
            b.column_by_name("episode_id"),
            b.column_by_name("source"),
        ) else {
            continue;
        };
        let at = at.as_primitive::<TimestampMicrosecondType>();
        // The source as the table cache holds it, as stored or coded ([`crate::Text`]).
        let id = id.as_string::<i32>();
        let source = crate::Text::of(source.as_ref()).expect("source");
        for i in 0..b.num_rows() {
            if at.is_null(i) {
                continue;
            }
            let t = at.value(i);
            if ask.from.is_some_and(|f| t < f) || ask.to.is_some_and(|u| t > u) {
                continue;
            }
            let (e, s) = (id.value(i), source.value(i));
            if ask.except.contains(&e) || !vis.can_see_episode(e, who) || !once.insert(e) {
                continue;
            }
            found.push((e, s, t));
        }
    }
    // Received: an episode recorded again in the window that was first recorded before it arrived before it.
    if let (Clock::Received, Some(f)) = (ask.clock, ask.from)
        && !found.is_empty()
    {
        let mut earlier: HashSet<&str> = HashSet::new();
        for b in rows.iter() {
            let (Some(at), Some(id)) = (b.column_by_name(clock), b.column_by_name("episode_id"))
            else {
                continue;
            };
            let (at, id) = (
                at.as_primitive::<TimestampMicrosecondType>(),
                id.as_string::<i32>(),
            );
            for i in 0..b.num_rows() {
                if !at.is_null(i) && at.value(i) < f && once.contains(id.value(i)) {
                    earlier.insert(id.value(i));
                }
            }
        }
        found.retain(|(e, _, _)| !earlier.contains(e));
    }
    let read = read_for_facts(store, &ns).await?;
    let mut kinds: BTreeMap<String, Kind> = BTreeMap::new();
    let mut out = Arrivals::default();
    // (occurred_at, id, source) of each not read for facts.
    let mut unread: Vec<(i64, &str, &str)> = vec![];
    for (e, source, t) in found {
        if !ask.types.is_empty() && !vis.episode_type(e).is_some_and(|k| ask.types.contains(&k)) {
            continue;
        }
        let kind = kind_of(source);
        if (!ask.kinds.is_empty() && !ask.kinds.contains(&kind.as_str()))
            || !arrival(session, source, ask.records)
        {
            continue;
        }
        if let Some(seen) = seen.as_deref_mut() {
            let keys = [format!("id:{e}"), format!("source:{source}")];
            // A note's source is its author's own label, no record of anything else: only its id counts.
            let by_source = !source.starts_with(crate::REMEMBER_SOURCE);
            if seen.contains(&keys[0]) || (by_source && seen.contains(&keys[1])) {
                continue;
            }
            seen.insert(keys[0].clone());
            if by_source {
                seen.insert(keys[1].clone());
            }
        }
        let done = read.read(e, &vis.committed);
        let k = kinds.entry(kind.clone()).or_insert_with(|| Kind {
            kind,
            ..Default::default()
        });
        k.episodes += 1;
        k.latest = k.latest.max(t);
        out.episodes += 1;
        if !done {
            k.unread += 1;
            out.unread += 1;
            unread.push((t, e, source));
        }
    }
    out.kinds = kinds.into_values().collect();
    most_first(&mut out.kinds);
    // Newest first, the same order every time.
    unread.sort_by(|a, b| (b.0, a.1).cmp(&(a.0, b.1)));
    out.listed = unread
        .into_iter()
        .take(ask.list)
        .map(|(t, e, source)| Unread {
            episode_id: e.to_string(),
            source: source.to_string(),
            occurred_at: t,
            title: None,
        })
        .collect();
    Ok(out)
}

/// Per namespace, the extractions table's rows as last indexed, and where in them each read for facts lies.
type ReadIndex = HashMap<String, Arc<Reads>>;
static READ: LazyLock<Mutex<ReadIndex>> = LazyLock::new(Default::default);

/// What the skills compiler's reads are recorded as ([`crate::compile::compiler_id_with`]).
const COMPILER: &str = "compile:";

/// The reads for facts the extractions table records: a read an extraction recorded (none found is a read too), not
/// a failed try, and not the skills compiler's, which reads episodes for skills, not facts. Each as its row's place
/// in `rows` (batch, row), by a hash of its episode, in order: an episode's rows are found by a binary search, and its
/// id and commits read from the rows as the table cache holds them. A large org's 1.2M records were held as a map of
/// every episode's id to its commits' ids, each string copied out of the cached rows (about 370 bytes an episode).
struct Reads {
    rows: Arc<Vec<RecordBatch>>,
    at: Vec<(u64, u32, u32)>,
}

impl Reads {
    /// Whether `episode` was read for facts in a commit `committed` holds.
    fn read(&self, episode: &str, committed: &crate::shared::LayeredSet<String>) -> bool {
        let h = episode_hash(episode);
        let from = self.at.partition_point(|(k, _, _)| *k < h);
        self.at[from..]
            .iter()
            .take_while(|(k, _, _)| *k == h)
            .any(|&(_, b, i)| {
                let b = &self.rows[b as usize];
                let (Some(ep), Some(commit)) =
                    (crate::text(b, "episode_id"), crate::text(b, "commit_id"))
                else {
                    return false;
                };
                let i = i as usize;
                ep.value(i) == episode && committed.contains(commit.value(i))
            })
    }
}

/// An episode's place in [`Reads`]: a hash of its id, the same in every call of the process.
fn episode_hash(episode: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    episode.hash(&mut h);
    h.finish()
}

/// The reads for facts of `ns`'s episodes ([`Reads`]), indexed once per version of its extractions table. A read
/// counts where its commit is committed in the session asked about.
async fn read_for_facts(store: &Store, ns: &str) -> Result<Arc<Reads>> {
    let rows = store.side_rows(ns, EXTRACTIONS).await?;
    if let Some(held) = READ.lock().unwrap().get(ns)
        && Arc::ptr_eq(&held.rows, &rows)
    {
        return Ok(held.clone());
    }
    let mut at: Vec<(u64, u32, u32)> = vec![];
    for (n, b) in rows.iter().enumerate() {
        // Read as the table cache holds them: the commit, episode and extractor coded ([`crate::coded`]).
        let (Some(commit), Some(ep), Some(by), Some(facts)) = (
            crate::text(b, "commit_id"),
            crate::text(b, "episode_id"),
            crate::text(b, "extractor"),
            b.column_by_name("facts"),
        ) else {
            continue;
        };
        let facts = facts.as_primitive::<Int64Type>();
        // The row before, kept: one read's rows side by side (one per extractor) name the same episode and commit.
        let mut last: Option<usize> = None;
        for i in 0..b.num_rows() {
            // The compiler's reads, a team lens's and failed tries aren't the org's reads for facts.
            if by.value(i).starts_with(COMPILER)
                || by.value(i).starts_with(crate::LENS_ACTOR)
                || (!facts.is_null(i) && facts.value(i) == FAILED_TRY)
            {
                continue;
            }
            if last
                .is_some_and(|l| ep.value(l) == ep.value(i) && commit.value(l) == commit.value(i))
            {
                continue;
            }
            last = Some(i);
            at.push((episode_hash(ep.value(i)), n as u32, i as u32));
        }
    }
    at.sort_unstable();
    at.shrink_to_fit();
    let reads = Arc::new(Reads { rows, at });
    READ.lock().unwrap().insert(ns.to_string(), reads.clone());
    Ok(reads)
}

/// What an episode is called, read from its body ([`title`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Titled {
    /// Its title, as a list shows it.
    pub title: String,
    /// The title its type reads from its record (a call's recorder title), when it gives one.
    pub named: Option<String>,
    /// What its type says the record is of (a call's `meeting:<id>`), when it says.
    pub subject: Option<String>,
    /// What its body says for a list's columns.
    pub says: Says,
}

/// What a record's body says of it, for a list's columns; empty where it doesn't say.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct Says {
    /// Its name alone: a heading without its reference and state, an email's subject, a thread's first message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The company a ticket reports for, where its name says so (`Product Bug / Acme: …`; its title leaves that out).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub customer: Option<String>,
    /// Who wrote it or took part, its author first; of a customer's report, the customer.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub people: Vec<Said>,
    /// A pull request's (`open`, `merged`), a ticket's (`Triage`) or a CRM record's stage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// How long a call ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<f64>,
}

/// A person a record names: their entity id where it gives one, and their name (empty when it gives only the id).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Said {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}
/// The people one record names, at most.
const MAX_PEOPLE: usize = 50;

impl Titled {
    /// What a list of sources or a page calls it: the title its type reads ([`Titled::named`]), else its first
    /// line ([`Titled::title`]: a Slack thread kept as text, a note), but not when that line is only the id of what
    /// it is a record of (a call with no title of its own reads as its `meeting:<id>`).
    pub fn shown(&self) -> Option<String> {
        self.named.clone().or_else(|| {
            (!self.title.is_empty() && self.subject.as_deref() != Some(self.title.as_str()))
                .then(|| self.title.clone())
        })
    }
}

/// More bodies than this at once (the largest page's) wait their turn at [`WHOLE_READS`].
const PAGE_BODIES: usize = 1_000;
/// Reads of more bodies than a page's, by a filter on what records say, worked out at once: apart from the listings'
/// own turns ([`crate::browse::whole_listing_turn`]), so a listing never waits for one.
static WHOLE_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
/// A title's characters at most.
const TITLE_CHARS: usize = 120;

/// The listed episodes' titles ([`title`]), from `session`'s scope. Only the episodes the reader may read in it are
/// read.
pub async fn titles(
    store: &Store,
    session: &Session,
    who: &Principal,
    listed: &mut [Unread],
) -> Result<()> {
    let ask: Vec<(String, String)> = listed
        .iter()
        .filter(|u| u.title.is_none())
        .map(|u| (u.episode_id.clone(), u.source.clone()))
        .collect();
    let held = titled(store, session, who, &ask).await?;
    for u in listed.iter_mut().filter(|u| u.title.is_none()) {
        u.title = held.get(&u.episode_id).map(|t| t.title.clone());
    }
    Ok(())
}

/// What each of these episodes (id, source) is called, for those the reader may read in `session`'s scope: held
/// once per server, so only an episode not read before has its body read.
pub async fn titled(
    store: &Store,
    session: &Session,
    who: &Principal,
    eps: &[(String, String)],
) -> Result<HashMap<String, Titled>> {
    let readable: Vec<&(String, String)> = eps
        .iter()
        .filter(|(id, _)| session.vis().can_see_episode(id, who))
        .collect();
    let mut out: HashMap<String, Titled> = HashMap::new();
    // Those not held, by id: the rest are taken into `out`.
    let missing = |out: &mut HashMap<String, Titled>| -> HashMap<&str, &str> {
        out.extend(RECORDS.of(session.scope(), readable.iter().map(|(id, _)| id.as_str())));
        readable
            .iter()
            .filter(|(id, _)| !out.contains_key(id))
            .map(|(id, source)| (id.as_str(), source.as_str()))
            .collect()
    };
    let mut sources = missing(&mut out);
    let _turn = match sources.len() > PAGE_BODIES {
        true => {
            // Never closed, so acquire can't fail. What the wait was for may be held by now.
            let turn = WHOLE_READS.acquire().await.unwrap();
            crate::phases::mark("text read turn waited");
            sources = missing(&mut out);
            Some(turn)
        }
        false => None,
    };
    if !sources.is_empty() {
        let read = read_titles(store, session.scope(), &sources).await?;
        out.extend(read.iter().cloned());
        RECORDS.hold(store, session.scope(), read);
    }
    Ok(out)
}

/// What each of `sources`' episodes (its source, by id) is called, read from its body.
async fn read_titles(
    store: &Store,
    scope: &Scope,
    sources: &HashMap<&str, &str>,
) -> Result<Vec<(String, Titled)>> {
    let ids: Vec<String> = sources.keys().map(|id| id.to_string()).collect();
    // Each body is dropped once read: a filter by what the text says may ask for every record of a kind.
    let bodies = store.episode_body_stream(scope, ids, 64).await?;
    Ok(bodies
        .filter_map(|(id, body)| {
            let read = body
                .zip(sources.get(id.as_str()))
                .map(|(body, source)| title(source, &body));
            std::future::ready(read.map(|t| (id, t)))
        })
        .collect()
        .await)
}

/// The newest records of any kind [`warm_titles`] reads: more than a page, as a pull request's parts are one row.
const WARM_NEWEST: usize = 200;
/// The newest tickets [`warm_titles`] reads: a list by a ticket's state reads every one a reader may see.
const WARM_TICKETS: usize = 2_000;

/// Reads what `scope`'s newest records and its tickets are called, before anyone lists them: the Episodes page's first
/// rows and its tickets in triage, which the first visit after a start otherwise reads body by body while it waits.
/// Held as any title is ([`crate::held_titles`]): only of an episode main still has, and gone with it. It answers
/// no one: each reader's list asks who may read a title. Returns how many it read.
pub async fn warm_titles(store: &Store, scope: &Scope) -> Result<usize> {
    let session = store.pin(scope, crate::MAIN).await?;
    let files = store.episode_files(scope).await?;
    let read = crate::running::cpu(crate::browse::many_rows(&files), || {
        newest(&files, session.vis())
    });
    let sources: HashMap<&str, &str> = (read.iter())
        .map(|(id, source)| (id.as_str(), source.as_str()))
        .collect();
    let titles = read_titles(store, scope, &sources).await?;
    let n = titles.len();
    RECORDS.hold(store, scope, titles);
    Ok(n)
}

/// The episodes (id, source) [`warm_titles`] reads, of those on main and not gone.
fn newest(
    files: &HashMap<String, Arc<Vec<RecordBatch>>>,
    vis: &crate::Vis,
) -> HashMap<String, String> {
    // Asked only what is committed, which is the same for everyone.
    let no_one = Principal::new("", &[]);
    let reading = vis.reading(&no_one);
    // When each happened, its id and its source, no more than are read at any time.
    let mut any: BTreeSet<(i64, &str, &str)> = BTreeSet::new();
    let mut tickets = BTreeSet::new();
    for b in files.values().flat_map(|bs| bs.iter()) {
        let text = |c: &str| crate::text(b, c).expect(c);
        let (commit, id, source) = (text("commit_id"), text("episode_id"), text("source"));
        let at = b
            .column_by_name("occurred_at")
            .expect("occurred_at")
            .as_primitive::<TimestampMicrosecondType>();
        for i in 0..b.num_rows() {
            let s = source.value(i);
            if at.is_null(i)
                || !crate::listing::source_record(s)
                || !reading.committed(commit.value(i))
                || vis.is_gone(id.value(i))
            {
                continue;
            }
            let row = (at.value(i), id.value(i), s);
            keep_newest(&mut any, row, WARM_NEWEST);
            if kind_of(s) == "linear" {
                keep_newest(&mut tickets, row, WARM_TICKETS);
            }
        }
    }
    (any.into_iter().chain(tickets))
        .map(|(_, id, s)| (id.to_string(), s.to_string()))
        .collect()
}

/// `row` among the `most` newest of `rows`.
fn keep_newest<'a>(
    rows: &mut BTreeSet<(i64, &'a str, &'a str)>,
    row: (i64, &'a str, &'a str),
    most: usize,
) {
    if rows.len() < most || rows.first().is_some_and(|oldest| *oldest < row) {
        rows.insert(row);
        if rows.len() > most {
            rows.pop_first();
        }
    }
}

/// An episode's title: its first line, or of a record kept as JSON (a thread, a call), what its type says the
/// title is, else its first line as its type reads it.
pub(crate) fn title(source: &str, body: &[u8]) -> Titled {
    let text = String::from_utf8_lossy(body);
    let (mut named, mut subject) = (None, None);
    let says;
    let first = match text.trim_start().starts_with('{') {
        true => {
            let mut ep = Episode::new(source, body, &[]);
            ep.source = source.to_string();
            let typed = crate::episode_types::of(&ep);
            let header = typed.map(|t| t.header(&ep)).unwrap_or_default();
            named = header
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .map(|t| clip(&t));
            subject = header.subject.clone();
            let units = typed.and_then(|t| t.units(&ep).ok()).unwrap_or_default();
            says = says_in_record(&header, &units);
            header
                .title
                .or(header.subject)
                .filter(|t| !t.trim().is_empty())
                .or_else(|| {
                    units
                        .into_iter()
                        .map(|u| u.text)
                        .find(|t| !t.trim().is_empty())
                })
                .unwrap_or_default()
        }
        false => {
            says = says_in_text(source, &text);
            // Not the line a file's front matter opens with.
            text.lines()
                .find(|l| !matches!(l.trim(), "" | "---"))
                .unwrap_or_default()
                .to_string()
        }
    };
    Titled {
        title: clip(&first),
        named,
        subject,
        says,
    }
}

/// `people` once each, by id or else by name, at most [`MAX_PEOPLE`].
fn once(people: impl Iterator<Item = (Option<String>, String)>) -> Vec<Said> {
    let mut seen = HashSet::new();
    people
        .map(|(id, name)| Said {
            id,
            name: name.trim().to_string(),
        })
        .filter(|p| p.id.is_some() || !p.name.is_empty())
        .filter(|p| seen.insert(p.id.as_ref().unwrap_or(&p.name).to_lowercase()))
        .take(MAX_PEOPLE)
        .collect()
}

/// [`Says`] of a record kept as JSON: a call, a thread's messages, a CRM record's fields.
fn says_in_record(
    header: &crate::episode_types::Header,
    units: &[crate::episode_types::Unit],
) -> Says {
    use crate::episode_types::Cite;
    // A unit is `<field> = <value, as JSON>`.
    let field = |name: &str| {
        let u = units
            .iter()
            .rfind(|u| matches!(&u.cite, Cite::Field { field, .. } if field == name))?;
        match serde_json::from_str(u.text.split_once(" = ")?.1).ok()? {
            serde_json::Value::String(s) => Some(s),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    };
    let message = units
        .iter()
        .find(|u| matches!(u.cite, Cite::Message { .. }));
    let people = match header.people.is_empty() {
        false => once(
            header
                .people
                .iter()
                .map(|(id, n)| (Some(id.clone()), n.clone())),
        ),
        true => once(
            // Not an email's sender, an address: who it is from and to is what it is about.
            units
                .iter()
                .filter(|u| !matches!(u.cite, Cite::Email { .. }))
                .filter_map(|u| Some((None, u.speaker.clone()?))),
        ),
    };
    Says {
        title: field("_name")
            .or_else(|| field("name"))
            .or_else(|| message.map(|u| u.text.clone()))
            .map(|t| clip(&t)),
        people,
        state: field("stage"),
        minutes: units
            .iter()
            .filter_map(|u| match u.cite {
                Cite::Turn { at_ms, .. } => at_ms,
                _ => None,
            })
            .max()
            .map(|ms| (ms / 60_000).max(1)),
        amount: field("amount").and_then(|a| a.parse().ok()),
        ..Says::default()
    }
}

/// A connector's heading as its name and its reference: `# Retry webhooks (pr acme/api#12, merged 2026-12-21)` is
/// `# Retry webhooks` and `pr acme/api#12, merged 2026-12-21`. None for a line without one.
pub(crate) fn heading(first: &str) -> Option<(&str, &str)> {
    first.trim_end().strip_suffix(')')?.rsplit_once(" (")
}

/// The state a pull or merge request's reference ends in ([`heading`]).
pub(crate) fn code_state(reference: &str) -> Option<&'static str> {
    match reference.rsplit_once(", ")?.1.split_whitespace().next()? {
        "merged" => Some("merged"),
        "open" | "opened" => Some("open"),
        "closed" => Some("closed"),
        _ => None,
    }
}

/// [`Says`] of a record kept as text, as its connector lays it out: a pull request, a ticket, a thread, an email.
fn says_in_text(source: &str, text: &str) -> Says {
    let lines = || text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines().next().unwrap_or_default();
    let first = first.trim_start_matches('#').trim();
    let (name, tail) = heading(first).unwrap_or((first, ""));
    let mut out = Says::default();
    match kind_of(source).as_str() {
        "github" | "gitlab" => {
            // Its reviews and threads are written once it is merged, each under a heading of its own.
            let thread = first
                .strip_prefix("Review thread on ")
                .and_then(|h| h.split_once(" in pr ").or_else(|| h.split_once(" in mr ")))
                .and_then(|(_, h)| h.split_once(" ("))
                .map(|(_, t)| t.strip_suffix(')').unwrap_or(t));
            (out.title, out.state) = match thread {
                Some(t) => (Some(clip(t)), Some("merged".into())),
                None if first.starts_with("Reviews of pr ") => (None, Some("merged".into())),
                None => (Some(clip(name)), code_state(tail).map(str::to_string)),
            };
            let author = lines()
                .nth(1)
                .and_then(|l| l.strip_prefix("By "))
                .and_then(|l| l.split(" · ").next());
            let spoke = lines().filter_map(|l| {
                if let Some((who, _)) = l.strip_prefix("**").and_then(|l| l.split_once("** (")) {
                    return Some(who);
                }
                let (who, how) = l.strip_prefix("- ")?.split_once(", ")?;
                ["COMMENTED", "APPROVED", "CHANGES_REQUESTED", "DISMISSED"]
                    .iter()
                    .any(|h| how.starts_with(h))
                    .then_some(who)
            });
            out.people = once(
                author
                    .into_iter()
                    .chain(spoke)
                    .filter(|w| !w.contains(' '))
                    .map(|w| (None, w.to_string())),
            );
        }
        "linear" => {
            // A customer's report (`ENG-12 🟡 Product Bug / Acme: …`) is theirs, whoever filed it.
            let report = name
                .split_once("Product Bug / ")
                .and_then(|(before, r)| Some((before, r.split_once(':')?)));
            out.customer = report.map(|(_, (who, _))| who.trim().to_string());
            out.title = Some(match report {
                Some((before, (_, what))) => {
                    let key = before.split(' ').next().unwrap_or_default();
                    clip(&format!("{key} {what}"))
                }
                None => clip(name),
            });
            out.state = tail.rsplit_once(", ").map(|(_, s)| s.to_string());
            let about = || lines().nth(1).unwrap_or_default().split(" · ");
            out.priority = about()
                .find_map(|p| p.strip_prefix("Priority: "))
                .map(str::to_string);
            let by = about()
                .find_map(|p| p.strip_prefix("Created ")?.split_once(" by "))
                .map(|(_, who)| who);
            out.people = once(
                out.customer
                    .as_deref()
                    .or(by)
                    .map(|who| (None, who.to_string()))
                    .into_iter(),
            );
        }
        "slack" => {
            // `[2026-12-21 05:00] dana@acme.com: …`; a message's own further lines carry no time.
            let said = || {
                lines().filter_map(|l| l.strip_prefix('[')?.split_once("] ")?.1.split_once(": "))
            };
            out.title = said().next().map(|(_, t)| clip(t));
            out.people = once(said().map(|(who, _)| (None, who.to_string())));
        }
        // Its subject: who it is from and to is what it is about.
        "email" | "gmail" | "outlook" => {
            let ep = Episode::new(source, text.as_bytes(), &[]);
            out.title = crate::episode_types::of(&ep)
                .and_then(|t| t.header(&ep).title)
                .map(|t| clip(&t));
        }
        _ => {}
    }
    out
}

/// A line as a title: its words, without a heading's `#`, at most [`TITLE_CHARS`] characters.
fn clip(line: &str) -> String {
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = line.trim_start_matches('#').trim();
    match line.char_indices().nth(TITLE_CHARS) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_string(),
    }
}
