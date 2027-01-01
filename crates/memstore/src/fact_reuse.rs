//! What memory saved by being reused: each time a read serves facts, the agent didn't read again the episodes those
//! facts came from. `/browse {op: "reuse"}` (the memory's admins) puts a price on that: the episodes' text at a
//! reading model's list price, less what extracting the facts served cost.
//!
//! - **What is counted** ([`note`]). Every read that served facts (a hook's recall, an agent's `search_memory` or
//!   `query_memory`, `/search`), by kind: the reads, the facts served, and for each episode those facts came from, how
//!   many times it was stood in for. An episode counts once per caller, kind and UTC day: a fact served on each of a
//!   session's twenty prompts stands in for one reading of its episode, not twenty. Counts and episode ids alone:
//!   never a fact, a quote or who read.
//! - **Kept** in the scope's book ([`crate::reuse`]), one section per server process, each written by its own process
//!   every [`FLUSH_EVERY`] and at shutdown, the others' kept as read: a section is that process's whole count, so a
//!   write lost to another server's at the same moment is made whole by the next. Days older than [`KEEP_DAYS`] go.
//! - **Priced** ([`run`]). An episode stood in for is its body's size, at four bytes a token, at [`READ_AS`]'s input
//!   list price ([`crate::pricing`]): what an agent would have paid to read it again. Only episodes committed on main
//!   now are sized: one forgotten or deleted since counts nothing, as does one of another memory a read also covered.
//!   Less, per fact served (each once per caller, kind and day, as its episode is), what extracting a fact cost over the last [`SPEND_DAYS`] (`extractions.cost_usd`: what
//!   the read was billed, or its list price), so a fact served often is charged its extraction each time: the figure
//!   errs low.
//! - **Recall apart.** A hook's recall serves facts on every prompt whether the agent needed them or not, so
//!   `saved` counts only what agents asked for (`asked`); what recall served is answered beside it, never added in.
//!
//! - **A session's own** ([`of_session`], [`session`]). Each read is also held, per scope and caller, on the server
//!   that served it, for [`SESSION_HOLD`]: a session's figure is its person's reads from its start (a hook's recall
//!   from a little before, [`crate::served_checks::EARLY`]) to its end, the link `crate::served_checks` uses (a read
//!   names no session). A person's sessions open at once each count the reads made while they were.
//!   Counted by the same rules applied to those reads alone (an episode and a fact once per kind and UTC day), kept
//!   on the session's row as it ends (`reuse`), and priced as Home prices, by the same function ([`priced`]), but
//!   in the conversation's own scope only. A read on another server, or before a restart, isn't in it.
//!
//! An estimate, not a comparison: what memory changed for sessions' cost, against sessions without it, is the
//! holdout's (`crate::savings`); the two are never added together.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{FactId, Scope, Store, now_micros};

/// Days a book keeps.
pub const KEEP_DAYS: i64 = 35;
/// How often a process writes its counts.
pub const FLUSH_EVERY: Duration = Duration::from_secs(60);
/// The model an episode read again is priced as: what agents read with.
pub const READ_AS: &str = "claude-sonnet-5-5";
/// The days of extraction reads a fact's extraction cost is averaged over.
pub const SPEND_DAYS: i64 = 90;
/// Bytes a token, for an episode's text.
const BYTES_PER_TOKEN: f64 = 4.0;
/// Distinct episodes a kind keeps a day in one section; past it, uses are counted unsized (`overflow`).
const MAX_EPISODES: usize = 5_000;
/// Server sections a book keeps, the most recently counted first.
const MAX_SECTIONS: usize = 64;
/// How long an answer is kept for the next ask without being worked out again.
const ANSWER_FOR: Duration = Duration::from_secs(600);
/// How long an older answer still answers an ask, while one worked out again in the background takes its place: a
/// month's figure moves little in hours, and working it out takes seconds an admin's Home shouldn't wait for.
const STALE_FOR: Duration = Duration::from_secs(6 * 3600);
/// What a hook serves unasked: counted, never in `saved`.
const UNASKED: [&str; 2] = ["recall", "start_session"];
const DAY_MICROS: i64 = 86_400_000_000;
/// How long a read is held for the session it was part of ([`of_session`]).
pub const SESSION_HOLD: i64 = 24 * 3600 * 1_000_000;
/// Reads held per caller at most, the newest; callers held at most.
const SESSION_READS: usize = 1_000;
const SESSION_CALLERS: usize = 10_000;
/// Distinct episodes a kind keeps in one session's figure; past it, uses are counted unsized (`overflow`).
const SESSION_EPISODES: usize = 100;

/// One kind of read, one day (or, in a session's figure, one session).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Kind {
    reads: u64,
    facts: u64,
    /// Facts served, each once per caller a day: what extraction is charged for.
    #[serde(default)]
    used: u64,
    /// Episode uses past [`MAX_EPISODES`]: counted, not sized.
    #[serde(default, skip_serializing_if = "is_zero")]
    overflow: u64,
    /// Each episode stood in for, and how many times.
    #[serde(default)]
    episodes: BTreeMap<String, u64>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// One process's counts: by UTC day (its start, µs), by kind.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct Book {
    #[serde(default)]
    days: BTreeMap<i64, BTreeMap<String, Kind>>,
}

impl Book {
    fn prune(&mut self, now: i64) {
        let oldest = day_of(now) - KEEP_DAYS * DAY_MICROS;
        self.days.retain(|d, _| *d >= oldest);
    }

    fn newest(&self) -> i64 {
        self.days.keys().next_back().copied().unwrap_or(0)
    }

    fn add(&mut self, other: &Book) {
        for (day, kinds) in &other.days {
            let mine = self.days.entry(*day).or_default();
            for (name, k) in kinds {
                let m = mine.entry(name.clone()).or_default();
                m.reads += k.reads;
                m.facts += k.facts;
                m.used += k.used;
                m.overflow += k.overflow;
                for (e, n) in &k.episodes {
                    *m.episodes.entry(e.clone()).or_default() += n;
                }
            }
        }
    }
}

/// The book's file: each process's section by its name.
#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    servers: BTreeMap<String, Book>,
}

/// This process's counts, per scope (by namespace).
struct Held {
    scope: Scope,
    book: Book,
    dirty: bool,
    /// (day, kind, caller, episode) already counted today, hashed.
    seen: HashSet<u64>,
    seen_day: i64,
}

static HELD: LazyLock<Mutex<HashMap<String, Held>>> = LazyLock::new(Default::default);

/// One read as a session's figure takes it: when, its kind, and what it served.
struct Served {
    at: i64,
    kind: String,
    served: Vec<(FactId, Vec<String>)>,
}

/// The reads held for sessions ([`of_session`]), by scope (namespace) and caller, oldest first.
type HeldReads = HashMap<(String, String), VecDeque<Served>>;
static SERVED: LazyLock<Mutex<HeldReads>> = LazyLock::new(Default::default);
/// What extraction cost per scope (namespace), as last read, for a session's figure ([`spend_of`]).
static SPEND: LazyLock<Mutex<HashMap<String, Spent>>> = LazyLock::new(Default::default);

/// One scope's extraction spend as read.
#[derive(Clone, Copy)]
struct Spent {
    read: Instant,
    /// The scope's loss count ([`crate::losses`]) before it was read: answered only while nothing of the scope was taken
    /// away since.
    losses: u64,
    spend: crate::reuse::ExtractionSpend,
}

/// Answers kept, by scope and days: when worked out, and the answer.
static ANSWERS: LazyLock<Mutex<HashMap<(String, u64), Answer>>> = LazyLock::new(Default::default);
/// An answer kept: when it was worked out, and it.
type Answer = (Instant, Value);
/// The answers being worked out again in the background, by scope and days.
static REFRESHING: LazyLock<Mutex<HashSet<(String, u64)>>> = LazyLock::new(Default::default);
/// The scopes (namespaces) whose extraction spend is being read again in the background.
static SPEND_REFRESHING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// A scope's place in [`SPEND_REFRESHING`], freed when its read ends, however it ends (an error, a panic, a server
/// stopping): left there, its spend would never be read again in the background.
struct SpendRefresh(String);

impl SpendRefresh {
    /// None while the scope's spend is being read again already.
    fn begin(ns: &str) -> Option<SpendRefresh> {
        let mut all = SPEND_REFRESHING.lock().unwrap();
        all.insert(ns.to_string())
            .then(|| SpendRefresh(ns.to_string()))
    }
}

impl Drop for SpendRefresh {
    fn drop(&mut self) {
        SPEND_REFRESHING.lock().unwrap().remove(&self.0);
    }
}

/// This process's section name: its host and when it started.
static SECTION: LazyLock<String> = LazyLock::new(|| {
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "local".into());
    format!("{host}-{}", now_micros())
});

fn day_of(t: i64) -> i64 {
    t - t.rem_euclid(DAY_MICROS)
}

/// Count a read of `scope` by `caller` that served `served` (each fact's id and the episodes it came from), as `kind`.
pub fn note(scope: &Scope, caller: &str, kind: &str, served: &[(FactId, Vec<String>)]) {
    if served.is_empty() {
        return;
    }
    let now = now_micros();
    hold_for_session(scope, caller, kind, served, now);
    let day = day_of(now);
    let episodes: HashSet<&str> = served
        .iter()
        .flat_map(|(_, e)| e.iter().map(String::as_str))
        .collect();
    let mut all = HELD.lock().unwrap();
    let h = all.entry(scope.namespace()).or_insert_with(|| Held {
        scope: scope.clone(),
        book: Book::default(),
        dirty: false,
        seen: HashSet::new(),
        seen_day: day,
    });
    if h.seen_day != day {
        h.seen.clear();
        h.seen_day = day;
        h.book.prune(now);
    }
    let k = h
        .book
        .days
        .entry(day)
        .or_default()
        .entry(kind.to_string())
        .or_default();
    k.reads += 1;
    k.facts += served.len() as u64;
    for (f, _) in served {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        ("fact", kind, caller, f).hash(&mut hasher);
        if h.seen.insert(hasher.finish()) {
            k.used += 1;
        }
    }
    for e in episodes {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (kind, caller, e).hash(&mut hasher);
        if !h.seen.insert(hasher.finish()) {
            continue;
        }
        let full = k.episodes.len() >= MAX_EPISODES;
        match k.episodes.get_mut(e) {
            Some(n) => *n += 1,
            None if !full => {
                k.episodes.insert(e.to_string(), 1);
            }
            None => k.overflow += 1,
        }
    }
    h.dirty = true;
}

/// Hold a read for the session of `caller`'s it is part of ([`of_session`]).
fn hold_for_session(
    scope: &Scope,
    caller: &str,
    kind: &str,
    served: &[(FactId, Vec<String>)],
    now: i64,
) {
    let mut all = SERVED.lock().unwrap();
    let key = (scope.namespace(), caller.to_string());
    if !all.contains_key(&key) && all.len() >= SESSION_CALLERS {
        all.retain(|_, r| r.back().is_some_and(|x| x.at >= now - SESSION_HOLD));
        if all.len() >= SESSION_CALLERS {
            return;
        }
    }
    let reads = all.entry(key).or_default();
    while reads
        .front()
        .is_some_and(|x| x.at < now - SESSION_HOLD || reads.len() >= SESSION_READS)
    {
        reads.pop_front();
    }
    reads.push_back(Served {
        at: now,
        kind: kind.to_string(),
        served: served.to_vec(),
    });
}

/// What `caller`'s reads of `scope` held here served from `start` to `to` (µs), by kind, counted as the book counts
/// (an episode and a fact once per kind and UTC day), over those reads alone: a session's figure. A hook's recall
/// from a little before `start` counts too ([`crate::served_checks::EARLY`]: it runs beside the session's start); an
/// agent's own read only from `start`, so one session's searches aren't the next's.
pub fn of_session(scope: &Scope, caller: &str, start: i64, to: i64) -> BTreeMap<String, Kind> {
    let all = SERVED.lock().unwrap();
    let mut out: BTreeMap<String, Kind> = BTreeMap::new();
    let Some(reads) = all.get(&(scope.namespace(), caller.to_string())) else {
        return out;
    };
    // Each fact, and each episode, once a day per kind.
    let mut seen_facts: HashSet<(i64, &str, &FactId)> = HashSet::new();
    let mut seen: HashSet<(i64, &str, &str)> = HashSet::new();
    let from = |kind: &str| match UNASKED.contains(&kind) {
        true => start - crate::served_checks::EARLY,
        false => start,
    };
    for r in reads.iter().filter(|r| r.at >= from(&r.kind) && r.at <= to) {
        let day = day_of(r.at);
        let k = out.entry(r.kind.clone()).or_default();
        k.reads += 1;
        k.facts += r.served.len() as u64;
        for (f, _) in &r.served {
            k.used += u64::from(seen_facts.insert((day, &r.kind, f)));
        }
        let episodes: BTreeSet<&str> = r
            .served
            .iter()
            .flat_map(|(_, e)| e.iter().map(String::as_str))
            .collect();
        for e in episodes {
            if !seen.insert((day, &r.kind, e)) {
                continue;
            }
            let full = k.episodes.len() >= SESSION_EPISODES;
            match k.episodes.get_mut(e) {
                Some(n) => *n += 1,
                None if !full => {
                    k.episodes.insert(e.to_string(), 1);
                }
                None => k.overflow += 1,
            }
        }
    }
    out
}

/// How many reads a session's figure holds.
pub fn reads_in(kinds: &BTreeMap<String, Kind>) -> u64 {
    kinds.values().map(|k| k.reads).sum()
}

/// A session's figure (`kinds`, [`of_session`]) priced as Home prices ([`priced`]), in `scope` alone: an episode
/// another scope holds (a team's the search also read) counts unsized, and extraction is priced over `scope`'s.
/// `asked` as Home's (with `read_as`), and what recall served beside it, never added in.
pub async fn session(
    store: &Store,
    scope: &Scope,
    kinds: &BTreeMap<String, Kind>,
) -> Result<Value> {
    let ids: HashSet<String> = kinds
        .values()
        .flat_map(|k| k.episodes.keys().cloned())
        .collect();
    let sizes = async {
        match ids.is_empty() {
            true => Ok(HashMap::new()),
            false => store.episode_sizes(scope, &ids).await,
        }
    };
    let (sizes, spend) = tokio::try_join!(sizes, spend_of(store, scope))?;
    let p = Prices::of(&spend);
    let (mut asked, mut unasked) = (Sum::default(), Sum::default());
    for (name, k) in kinds {
        let s = match UNASKED.contains(&name.as_str()) {
            true => &mut unasked,
            false => &mut asked,
        };
        s.add(k, &sizes);
    }
    let mut v = priced(&asked, &p);
    v["read_as"] = json!(READ_AS);
    v["recall"] = json!({"reads": unasked.reads, "facts_served": unasked.facts});
    Ok(v)
}

/// What `scope`'s extraction cost over the last [`SPEND_DAYS`], for a session's figure: read from storage, every record
/// file of those days, which a person opening a session shouldn't wait for each time the last reading is
/// [`ANSWER_FOR`] old. Such a one (younger than [`STALE_FOR`], and nothing of the scope taken away since) answers at once
/// while it is read again in the background, as Home's figure does ([`run`]): three months' price of a fact moves
/// little in hours.
async fn spend_of(store: &Store, scope: &Scope) -> Result<crate::reuse::ExtractionSpend> {
    let ns = scope.namespace();
    let kept = SPEND.lock().unwrap().get(&ns).copied();
    if let Some(k) = kept.filter(|k| k.losses == crate::losses(&ns) && k.read.elapsed() < STALE_FOR)
    {
        if k.read.elapsed() >= spend_again_after()
            && let Some(refresh) = SpendRefresh::begin(&ns)
        {
            let (store, scope) = (store.clone(), scope.clone());
            tokio::spawn(crate::loads::by("fact_reuse", async move {
                let _refresh = refresh;
                if let Err(e) = read_spend(&store, &scope).await {
                    eprintln!("extraction spend of {scope}: not read again: {e:#}");
                }
            }));
        }
        return Ok(k.spend);
    }
    read_spend(store, scope).await
}

/// How old a kept spend is when an ask for it has it read again in the background: [`ANSWER_FOR`].
fn spend_again_after() -> Duration {
    Duration::from_secs(crate::settings::fixed(
        "extraction_spend_secs",
        ANSWER_FOR.as_secs(),
    ))
}

/// Reads `scope`'s extraction spend ([`spend_of`]) and keeps it.
async fn read_spend(store: &Store, scope: &Scope) -> Result<crate::reuse::ExtractionSpend> {
    let ns = scope.namespace();
    let losses = crate::losses(&ns);
    let spend = store
        .extraction_spend(scope, now_micros() - SPEND_DAYS * DAY_MICROS)
        .await?;
    let mut all = SPEND.lock().unwrap();
    all.retain(|_, k| k.read.elapsed() < STALE_FOR);
    all.insert(
        ns,
        Spent {
            read: Instant::now(),
            losses,
            spend,
        },
    );
    Ok(spend)
}

/// Write each scope's counts this process holds that changed since its last write: every [`FLUSH_EVERY`], and at
/// shutdown.
pub async fn write_due(store: &Store) {
    let due: Vec<(Scope, Book)> = {
        let mut all = HELD.lock().unwrap();
        all.values_mut()
            .filter(|h| h.dirty)
            .map(|h| {
                h.dirty = false;
                (h.scope.clone(), h.book.clone())
            })
            .collect()
    };
    for (scope, book) in due {
        match write(store, &scope, book).await {
            Ok(true) => {}
            // The scope is gone: nothing of it is held to be written again.
            Ok(false) => {
                HELD.lock().unwrap().remove(&scope.namespace());
            }
            Err(e) => {
                eprintln!("fact reuse of {scope}: not written: {e:#}");
                if let Some(h) = HELD.lock().unwrap().get_mut(&scope.namespace()) {
                    h.dirty = true;
                }
            }
        }
    }
}

async fn read_file(store: &Store, scope: &Scope) -> Result<File> {
    // One that doesn't read (a newer server's, or cut short) is no counts, not a failure.
    Ok(store
        .reuse_book(scope)
        .await?
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default())
}

async fn write(store: &Store, scope: &Scope, book: Book) -> Result<bool> {
    let now = now_micros();
    let mut file = read_file(store, scope).await?;
    file.servers.insert(SECTION.clone(), book);
    for b in file.servers.values_mut() {
        b.prune(now);
    }
    file.servers.retain(|_, b| !b.days.is_empty());
    if file.servers.len() > MAX_SECTIONS {
        let mut by_newest: Vec<(i64, String)> = file
            .servers
            .iter()
            .map(|(k, b)| (b.newest(), k.clone()))
            .collect();
        by_newest.sort_by(|a, b| b.cmp(a));
        for (_, k) in by_newest.into_iter().skip(MAX_SECTIONS) {
            if k != *SECTION {
                file.servers.remove(&k);
            }
        }
    }
    store
        .put_reuse_book(scope, serde_json::to_vec(&file)?)
        .await
}

/// Every process's counts for `scope`: the file's sections, with this process's own as it holds it now.
async fn merged(store: &Store, scope: &Scope) -> Result<Book> {
    let mut file = read_file(store, scope).await?;
    if let Some(h) = HELD.lock().unwrap().get(&scope.namespace()) {
        file.servers.insert(SECTION.clone(), h.book.clone());
    }
    let mut out = Book::default();
    for b in file.servers.values() {
        out.add(b);
    }
    Ok(out)
}

/// The figures for one group of kinds over the window.
#[derive(Default)]
struct Sum {
    reads: u64,
    facts: u64,
    used: u64,
    uses: u64,
    unsized_uses: u64,
    episodes: HashSet<String>,
    tokens: f64,
}

impl Sum {
    /// Add `k`'s counts, its episodes sized by `sizes` (one not in it counts unsized).
    fn add(&mut self, k: &Kind, sizes: &HashMap<String, u64>) {
        self.reads += k.reads;
        self.facts += k.facts;
        self.used += k.used;
        self.unsized_uses += k.overflow;
        for (e, n) in &k.episodes {
            match sizes.get(e) {
                Some(bytes) => {
                    self.uses += n;
                    self.tokens += *n as f64 * *bytes as f64 / BYTES_PER_TOKEN;
                    self.episodes.insert(e.clone());
                }
                None => self.unsized_uses += n,
            }
        }
    }

    /// The facts used extraction is charged for: in the same share as their episodes' uses were sized, so what
    /// reuse couldn't price (an episode whose body didn't read, or past a bound) neither saves nor costs anything.
    fn charged(&self) -> f64 {
        let all = self.uses + self.unsized_uses;
        match all {
            0 => self.used as f64,
            _ => self.used as f64 * self.uses as f64 / all as f64,
        }
    }
}

/// What reuse is priced by: [`READ_AS`]'s input price a token, and extraction's cost a fact.
struct Prices {
    read: Option<f64>,
    per_fact: Option<f64>,
}

impl Prices {
    fn of(spend: &crate::reuse::ExtractionSpend) -> Prices {
        Prices {
            read: crate::pricing::price(READ_AS).map(|p| p.input / 1e6),
            per_fact: spend.per_fact(),
        }
    }
}

/// A group of reads priced: the episodes stood in for at the reading price, less extracting the facts used. What
/// Home's reuse and a session's figure both answer.
fn priced(s: &Sum, p: &Prices) -> Value {
    let reread = p.read.map(|r| s.tokens * r);
    let extraction = p.per_fact.map(|c| s.charged() * c);
    json!({
        "reads": s.reads,
        "facts_served": s.facts,
        "facts_used": s.used,
        "episodes": s.episodes.len(),
        "episode_uses": s.uses,
        "unsized_uses": s.unsized_uses,
        "reread_tokens": s.tokens.round() as u64,
        "reread_usd": reread,
        "extraction_usd": extraction,
        "saved_usd": reread.zip(extraction.or(Some(0.0))).map(|(r, x)| r - x),
    })
}

/// The days [`run`] answers for unless asked otherwise, which Overview asks for.
pub const DAYS: u64 = 30;

/// `/browse {op: "reuse"}` for `scope`'s last `days` days (UTC, today included). An answer older than [`ANSWER_FOR`]
/// (and younger than [`STALE_FOR`]) answers at once while one worked out again in the background takes its place.
pub async fn run(store: &Store, scope: &Scope, days: u64) -> Result<Value> {
    let key = (scope.namespace(), days);
    let kept = ANSWERS.lock().unwrap().get(&key).cloned();
    match kept {
        Some((at, v)) if at.elapsed() < ANSWER_FOR => return Ok(v),
        Some((at, v)) if at.elapsed() < STALE_FOR => {
            if REFRESHING.lock().unwrap().insert(key.clone()) {
                let (store, scope) = (store.clone(), scope.clone());
                tokio::spawn(crate::loads::by("fact_reuse", async move {
                    if let Err(e) = refresh(&store, &scope, days).await {
                        eprintln!("fact reuse of {scope}: not worked out again: {e:#}");
                    }
                    REFRESHING
                        .lock()
                        .unwrap()
                        .remove(&(scope.namespace(), days));
                }));
            }
            return Ok(v);
        }
        _ => {}
    }
    refresh(store, scope, days).await
}

/// Works `scope`'s answer for `days` out and keeps it.
async fn refresh(store: &Store, scope: &Scope, days: u64) -> Result<Value> {
    let v = work_out(store, scope, days).await?;
    let mut kept = ANSWERS.lock().unwrap();
    kept.retain(|_, (at, _)| at.elapsed() < STALE_FOR);
    kept.insert((scope.namespace(), days), (Instant::now(), v.clone()));
    Ok(v)
}

async fn work_out(store: &Store, scope: &Scope, days: u64) -> Result<Value> {
    let now = now_micros();
    let since = day_of(now) - (days as i64 - 1) * DAY_MICROS;
    let book = merged(store, scope).await?;
    let window: Vec<(&i64, &BTreeMap<String, Kind>)> = book.days.range(since..).collect();
    let ids: HashSet<String> = window
        .iter()
        .flat_map(|(_, kinds)| kinds.values().flat_map(|k| k.episodes.keys().cloned()))
        .collect();
    // A search reads the scopes its scope's `reads` setting adds (its org's teams) too, so a fact served there may
    // come from a team's episode: each episode is sized across the workspace's scopes, and extraction priced over
    // the scopes this one reads (its own and its `reads`), never a team it doesn't read.
    let scopes = match scope.org_name() {
        Some(org) if org != crate::DEFAULT_ORG => crate::workspace::scopes(store, org).await?,
        _ => vec![scope.clone()],
    };
    let mut read: Vec<Scope> = vec![scope.clone()];
    if let Ok(d) = store.directory_behind().await {
        read.extend(d.dir.reads(scope));
    }
    let mut sizes: HashMap<String, u64> = HashMap::new();
    let mut spend = crate::reuse::ExtractionSpend::default();
    for s in &scopes {
        let own = s == scope;
        let left: HashSet<String> = ids
            .iter()
            .filter(|e| !sizes.contains_key(*e))
            .cloned()
            .collect();
        // A team's tables may not all exist yet: one that doesn't read adds nothing, never fails the answer.
        if !left.is_empty() {
            match store.episode_sizes(s, &left).await {
                Ok(found) => sizes.extend(found),
                Err(e) if own => return Err(e),
                Err(_) => {}
            }
        }
        if !read.contains(s) {
            continue;
        }
        // Kept for the scope's sessions too ([`spend_of`]): one read serves both.
        match read_spend(store, s).await {
            Ok(x) => {
                spend.reads += x.reads;
                spend.usd += x.usd;
                spend.facts += x.facts;
                spend.facts_unpriced += x.facts_unpriced;
            }
            Err(e) if own => return Err(e),
            Err(_) => {}
        }
    }
    let p = Prices::of(&spend);

    let (mut asked, mut unasked) = (Sum::default(), Sum::default());
    let mut by_kind: BTreeMap<String, Sum> = BTreeMap::new();
    let mut by_day: BTreeMap<i64, (Sum, Sum)> = BTreeMap::new();
    for (day, kinds) in &window {
        for (name, k) in kinds.iter() {
            let unasked_kind = UNASKED.contains(&name.as_str());
            let d = by_day.entry(**day).or_default();
            let (all, today) = match unasked_kind {
                true => (&mut unasked, &mut d.1),
                false => (&mut asked, &mut d.0),
            };
            all.add(k, &sizes);
            today.add(k, &sizes);
            by_kind.entry(name.clone()).or_default().add(k, &sizes);
        }
    }
    Ok(json!({
        "days": days,
        "since": since,
        "method": "reuse-v1",
        "read_as": READ_AS,
        "priced_as": crate::pricing::priced_as(),
        "asked": priced(&asked, &p),
        "recall": priced(&unasked, &p),
        "by_kind": by_kind.iter().map(|(k, s)| (k.clone(), priced(s, &p))).collect::<serde_json::Map<_, _>>(),
        "by_day": by_day.iter().map(|(d, (a, u))| json!({
            "day": d,
            "saved_usd": p.read.map(|r| a.tokens * r - p.per_fact.unwrap_or(0.0) * a.charged()),
            "facts_served": a.facts,
            "recall_facts": u.facts,
        })).collect::<Vec<_>>(),
        "extraction": {
            "since_days": SPEND_DAYS,
            "usd_per_fact": p.per_fact,
            "reads_priced": spend.reads,
            "usd": spend.usd,
            "facts_priced": spend.facts,
            "facts_unpriced": spend.facts_unpriced,
        },
    }))
}
