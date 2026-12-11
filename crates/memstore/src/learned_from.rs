//! What each source taught the memory (`/browse {op: "sources"}`): for every source, how many of its episodes the
//! caller may read and when the last was written, the facts drawn from them, the entities those facts are about,
//! and the entities it said the most about. A console shows it beside each connected source, and opens exactly those
//! facts in Studio's Explorer (`ls` at `entities` with `from`: [`crate::browse::Narrow`]).
//!
//! A source is a prefix of episodes' sources: `prefixes` names them (a connector knows the prefix of everything it
//! writes: `slack:C09`, `github:acme/app`), one answer each in that order. Without them, every source the caller may
//! read is grouped by its connector and what it read ([`group`]: `slack:C09:#deals:1712.3` is `slack:C09`).
//!
//! Every count is over what the caller may read and nothing else: an episode they can't read is in no count and
//! names no source, and a fact counts only when they may read it (every episode it cites), as every read decides. A
//! prefix with nothing the caller may read answers zeros, the same whether or not someone else's memory is there.
//!
//! Each source also says when its oldest and newest episodes happened (`first_occurred`, `last_occurred`), and, given
//! `since` (µs), how many happened from then on (`since_episodes`): whether the memory holds a window of it, or
//! needs it filled from further back (`ampup-memory-client index` reads it so).
//!
//! The facts are counted through the sources' index of the facts table ([`index`]), kept between asks and readers
//! and holding no name, and the counts of each state ([`counts`]): what each audience of readers reads of each group
//! of sources, counted once for every reader and made from the last state's by counting only what was written since.
//! A reader's ask adds up the counts of the audiences they are in, and reads row by row only the few rows the index
//! can't vouch for.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use arrow_array::cast::AsArray;
use arrow_array::{Array, RecordBatch};
use serde_json::{Value, json};

use crate::browse::bad;
use crate::{Principal, Session, Store};

mod counts;

/// Top entities per source unless the request asks for more or fewer (at most [`MAX_TOP`]).
const TOP: usize = 5;
const MAX_TOP: usize = 20;
/// Prefixes per request, and sources answered without them.
const MAX_PREFIXES: usize = 200;

/// One source's tally.
#[derive(Default)]
struct Tally<'a> {
    episodes: usize,
    last_written: Option<i64>,
    last_occurred: Option<i64>,
    /// When its oldest episode happened: how far back the memory holds it.
    first_occurred: Option<i64>,
    /// Its episodes that happened at or after the request's `since`.
    since: usize,
    facts: usize,
    current: usize,
    last_fact: Option<i64>,
    entities: HashMap<&'a str, usize>,
}

/// Each reader's answer, by memory state ([`crate::kept_answers`]): a page's summary (a console shows it beside
/// each connected source, and asks again every minute), answered at once on a return visit however long after
/// while the next is worked out, never past a loss ([`crate::kept_answers::Kept::however_old`]). Worked out from the
/// facts table's rows of the snapshot its state names or a later one, and kept only then ([`Tallied::caught_up`]).
static KEPT: std::sync::LazyLock<crate::kept_answers::Kept<Tallied>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(500)
            .however_old()
            .keeping_only(|t: &Tallied| t.caught_up)
            .sized("learned from", |t: &Tallied| {
                crate::kept_answers::value_bytes(&t.answer)
            })
    });

/// An answer worked out for [`KEPT`].
struct Tallied {
    answer: Value,
    /// Whether the facts table's rows it read are of the snapshot the state it was asked at names
    /// ([`crate::kept_answers::Mark`]) or a later one. The state names the snapshot of the table's plan, and the rows
    /// held are refreshed apart from it, only by the reads that read them: rows that lag it hold none of the facts
    /// written since, though the state may hold their episodes. Kept as the state's, such an answer would be answered
    /// until main moved on again (the next write, however long after), counting a new source's episodes and none of
    /// its facts. So the tally waits for rows of that snapshot ([`crate::Store::rows_at_least`]), and an answer that
    /// still read earlier ones is answered to the asks that waited for it, never kept.
    caught_up: bool,
}

/// Answers `{op: "sources", prefixes?, top?, since?}` as `who`: on main as it is now, kept by memory state (it reads
/// every episode and every fact the caller may read), by the reader (who, and every group they read as) and what
/// they asked; on a branch or at a past state, worked out each time.
pub async fn run(store: &Store, session: &Session, who: &Principal, req: &Value) -> Result<Value> {
    let started = std::time::Instant::now();
    let answer = answer(store, session, who, req).await;
    // By a connected source's own prefix (a repo, a channel), as a console's Sources page asks and nothing else does.
    let named = req["prefixes"].as_array().is_some_and(|p| {
        p.iter()
            .filter_map(Value::as_str)
            .any(|p| p.split_once(':').is_some_and(|(_, rest)| !rest.is_empty()))
    });
    if named {
        said_first(session, started.elapsed());
    }
    answer
}

/// How many asks by named prefixes of each scope a process says it answered and how long it took ([`said_first`]).
const SAID_FIRST: u64 = 5;

/// Says how long one of a scope's first [`SAID_FIRST`] asks by named prefixes since this process started took, counts
/// only: what the first open of a console's Sources after a restart waited.
fn said_first(session: &Session, took: std::time::Duration) {
    static ASKED: std::sync::LazyLock<std::sync::Mutex<HashMap<String, u64>>> =
        std::sync::LazyLock::new(Default::default);
    let n = {
        let mut asked = ASKED.lock().unwrap();
        let n = asked.entry(session.scope().namespace()).or_default();
        *n += 1;
        *n
    };
    if n <= SAID_FIRST {
        eprintln!(
            "sources: {}'s ask {n} by named prefixes since start answered in {} ms",
            session.scope(),
            took.as_millis()
        );
    }
}

/// [`run`]'s answer.
async fn answer(store: &Store, session: &Session, who: &Principal, req: &Value) -> Result<Value> {
    let ask = Ask::of(req)?;
    let at = match session.on_main_now() {
        true => {
            let mark = crate::kept_answers::Mark::read(store, session.scope()).await?;
            let now = store
                .lagging_visibility(session.scope(), crate::MAIN)
                .await?;
            std::ptr::eq(session.vis(), &*now).then(|| {
                (
                    mark.facts_sequence(),
                    crate::kept_answers::At::of(mark, &now),
                )
            })
        }
        false => None,
    };
    crate::phases::mark("sources state");
    let Some((named, at)) = at else {
        return Ok(tally(store, session, who, &ask, None).await?.0);
    };
    let key = format!(
        "{}\n{}\n{}\n{}",
        crate::kept_answers::reader_key(who),
        ask.prefixes
            .as_ref()
            .map_or_else(|| "*".to_string(), |p| p.join("\u{1f}")),
        ask.top,
        ask.since.map_or_else(|| "-".to_string(), |s| s.to_string())
    );
    let (store2, session2, who2) = (store.clone(), session.clone(), who.clone());
    let answer = KEPT
        .get(
            &session.scope().namespace(),
            &key,
            at,
            true,
            || async move {
                let (answer, read) = tally(&store2, &session2, &who2, &ask, Some(named)).await?;
                Ok(Tallied {
                    answer,
                    caught_up: read >= named,
                })
            },
        )
        .await?;
    crate::phases::mark("sources answered");
    Ok(answer.answer.clone())
}

/// What a `sources` request asks.
struct Ask {
    prefixes: Option<Vec<String>>,
    top: usize,
    since: Option<i64>,
}

impl Ask {
    fn of(req: &Value) -> Result<Ask> {
        let prefixes: Option<Vec<String>> = match &req["prefixes"] {
            Value::Null => None,
            Value::Array(a) => Some(
                a.iter()
                    .map(|s| s.as_str().filter(|s| !s.is_empty()).map(String::from))
                    .collect::<Option<_>>()
                    .ok_or_else(|| bad("prefixes is a list of source prefixes"))?,
            ),
            _ => return Err(bad("prefixes is a list of source prefixes")),
        };
        if prefixes.as_ref().is_some_and(|p| p.len() > MAX_PREFIXES) {
            return Err(bad(format!("at most {MAX_PREFIXES} prefixes")));
        }
        let top = match &req["top"] {
            Value::Null => TOP,
            v => v
                .as_u64()
                .filter(|n| *n as usize <= MAX_TOP)
                .ok_or_else(|| bad(format!("top is a whole number, 0 to {MAX_TOP}")))?
                as usize,
        };
        // `since` (µs): also count each source's episodes that happened at or after it, so a caller sees what a window holds.
        let since = match &req["since"] {
            Value::Null => None,
            v => Some(
                v.as_i64()
                    .ok_or_else(|| bad("since is a time in microseconds"))?,
            ),
        };
        Ok(Ask {
            prefixes,
            top,
            since,
        })
    }
}

/// Whether each tally through the index is checked against one worked out from every fact row read in place
/// ([`facts_in_place`]), and that against one from every episode and fact decoded as every other read decodes them
/// ([`crate::browse::episodes`], [`crate::Session::read`]), from the same rows at the same state
/// (`AMPUP_MEMORY_SOURCES_ORACLE`: `1` on, `0` off; on by default in debug builds, so every test that asks for
/// sources checks it, and off in release builds). A difference fails a debug build's request; a release build serves
/// the one read in place or decoded, and a line says so.
fn oracle() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        match std::env::var("AMPUP_MEMORY_SOURCES_ORACLE").as_deref() {
            Ok("1") => true,
            Ok("0") => false,
            _ => cfg!(debug_assertions),
        }
    });
    *ON
}

/// An episode the caller reads, as the tally counts it.
struct EpRow<'a> {
    /// Its place in the state's index ([`crate::Reading::sees`]).
    place: u32,
    source: &'a str,
    occurred_at: i64,
    recorded_at: i64,
}

/// A fact the caller reads, as the tally counts it.
struct FactSeen<'a> {
    entity: &'a str,
    /// Not ended for the caller ([`crate::Vis::valid_to`]).
    current: bool,
    valid_from: i64,
    /// The places of the episodes it cites, in [`Read::places`].
    cited: std::ops::Range<usize>,
}

/// The episodes and facts the caller reads.
struct Read<'a> {
    eps: Vec<EpRow<'a>>,
    facts: Vec<FactSeen<'a>>,
    /// Every fact's cited episodes' places, one after another.
    places: Vec<u32>,
}

/// The answer to `ask`, worked out from every episode and fact `who` reads in `session`: the episodes read in place
/// from the table's rows as cached, the facts through the sources' index of the facts table ([`index`]), each row the
/// index can't vouch for checked as every read checks it ([`crate::Reading::allows_row`]), none decoded. With the
/// [`oracle`] on, checked against every fact row read in place, and against the rows decoded. The facts table's rows
/// of snapshot `at_least` or a later one when given ([`crate::Store::rows_at_least`]); also returns the sequence
/// number of the snapshot it read them of.
async fn tally(
    store: &Store,
    session: &Session,
    who: &Principal,
    ask: &Ask,
    at_least: Option<i64>,
) -> Result<(Value, i64)> {
    let started = std::time::Instant::now();
    let ns = session.scope().namespace();
    let facts = async {
        match at_least {
            Some(seq) => store.rows_at_least(&ns, crate::FACTS, seq).await,
            None => store.rows(&ns, crate::FACTS).await,
        }
    };
    let (files, facts) = tokio::try_join!(store.episode_files(session.scope()), facts)?;
    let reading = session.vis().reading(who);
    let loaded = started.elapsed();
    let (held, built) = index::prepared(&ns, &facts.rows, session.vis());
    let indexed = started.elapsed();
    let (counted, how) = index::counted(&ns, &held, &facts.rows, &files, session.vis());
    let made = started.elapsed();
    let mut seen = Read {
        eps: vec![],
        facts: vec![],
        places: vec![],
    };
    facts_in_place(&facts.rows, &reading, &mut seen, Some(&held.state.exact));
    let exact = held.state.exact.iter().map(Vec::len).sum::<usize>();
    let read = started.elapsed();
    let answer = match counts::answer(&counted, &files, &facts.rows, &reading, ask, &seen) {
        Some(answer) => answer,
        // Asked by a prefix narrower than a group of sources: read as each reader's.
        None => {
            let mut seen = Read {
                eps: episodes_in_place(&files, &reading),
                facts: vec![],
                places: vec![],
            };
            facts_indexed(&facts.rows, &held, &reading, &mut seen);
            fold(&seen, ask)
        }
    };
    let folded = started.elapsed();
    let n_rows = facts.rows.iter().map(|b| b.num_rows()).sum::<usize>();
    drop(seen);
    let answer = match oracle() {
        true => {
            let answer = in_place(answer, &files, &facts.rows, session, &reading, ask)?;
            checked(answer, &files, &facts.rows, session, who, &reading, ask)?
        }
        false => answer,
    };
    // Worked out away from the request that asked (a kept answer's work), so its steps are said here when slow, or
    // when the index of the facts table was made whole (counts only: a line outlives a forget).
    if folded > std::time::Duration::from_millis(100) || built.is_some() {
        eprintln!(
            "sources tally: {} in {} ms (tables in {} ms, index in {} ms{}, counts in {} ms{}, {} of {} rows read row \
             by row in {} ms, counted in {} ms)",
            session.scope(),
            folded.as_millis(),
            loaded.as_millis(),
            (indexed - loaded).as_millis(),
            built.map_or_else(String::new, |b| format!(" ({b})")),
            (made - indexed).as_millis(),
            how.map_or_else(String::new, |h| format!(" ({h})")),
            exact,
            n_rows,
            (read - made).as_millis(),
            (folded - read).as_millis(),
        );
    }
    Ok((answer, facts.sequence_number()))
}

/// `answer`, checked against the tally of every fact row read in place, as every read reads them ([`facts_in_place`]):
/// what the index's answer must be. The in-place one if they differ (an error in a debug build).
fn in_place(
    answer: Value,
    files: &HashMap<String, std::sync::Arc<Vec<RecordBatch>>>,
    rows: &[RecordBatch],
    session: &Session,
    reading: &crate::Reading,
    ask: &Ask,
) -> Result<Value> {
    let mut seen = Read {
        eps: episodes_in_place(files, reading),
        facts: vec![],
        places: vec![],
    };
    facts_in_place(rows, reading, &mut seen, None);
    let whole = fold(&seen, ask);
    if whole == answer {
        return Ok(answer);
    }
    let why = format!(
        "sources oracle: the tally of {} through the index ({}) differs from every row read in place ({})",
        session.scope(),
        sums(&answer),
        sums(&whole)
    );
    anyhow::ensure!(!cfg!(debug_assertions), "{why}");
    eprintln!("{why}; serving the one read in place");
    Ok(whole)
}

/// An answer's counts, summed over its sources: never a name, so a line can say them.
fn sums(v: &Value) -> String {
    let s = v["sources"].as_array().cloned().unwrap_or_default();
    let n = |k: &str| s.iter().filter_map(|x| x[k].as_u64()).sum::<u64>();
    format!(
        "{} sources, {} episodes, {} facts, {} current",
        s.len(),
        n("episodes"),
        n("facts"),
        n("current")
    )
}

/// `answer`, checked against the tally of the same rows decoded ([`oracle`]): the decoded one if they differ (an
/// error in a debug build).
fn checked(
    answer: Value,
    files: &HashMap<String, std::sync::Arc<Vec<RecordBatch>>>,
    rows: &[RecordBatch],
    session: &Session,
    who: &Principal,
    reading: &crate::Reading,
    ask: &Ask,
) -> Result<Value> {
    let eps = crate::browse::episodes_in(files, session, who);
    let mut facts = crate::browse::once_each(session.read_rows(rows, who, None));
    facts.retain(|f| !crate::is_note_fact(f));
    // Each episode told by its place, as the tally tells it: every one the decoded reads let through has one, and
    // one that hasn't is a difference too.
    let unplaced = std::cell::Cell::new(0usize);
    let place = |e: &str| {
        reading.sees(e).unwrap_or_else(|| {
            unplaced.set(unplaced.get() + 1);
            u32::MAX
        })
    };
    let mut seen = Read {
        eps: eps
            .iter()
            .map(|e| EpRow {
                place: place(&e.id),
                source: &e.source,
                occurred_at: e.occurred_at,
                recorded_at: e.recorded_at,
            })
            .collect(),
        facts: vec![],
        places: vec![],
    };
    for f in &facts {
        let start = seen.places.len();
        seen.places
            .extend(f.source_episodes.iter().map(|e| place(e)));
        seen.facts.push(FactSeen {
            entity: &f.entity,
            current: f.valid_to.is_none(),
            valid_from: f.valid_from,
            cited: start..seen.places.len(),
        });
    }
    let decoded = fold(&seen, ask);
    if decoded == answer && unplaced.get() == 0 {
        return Ok(answer);
    }
    // Counts only: a line outlives a forget, so it names no entity.
    let why = format!(
        "sources oracle: the tally of {} read in place ({}) differs from the decoded one ({}; {} episodes unplaced)",
        session.scope(),
        sums(&answer),
        sums(&decoded),
        unplaced.get()
    );
    // A test (a debug build) fails on it; a server that turned the oracle on serves the decoded one.
    anyhow::ensure!(!cfg!(debug_assertions), "{why}");
    eprintln!("{why}; serving the decoded one");
    Ok(decoded)
}

/// A column of strings, as the table cache holds it: as stored or coded ([`crate::Text`]).
fn text<'a>(b: &'a RecordBatch, col: &str) -> crate::Text<'a> {
    crate::text(b, col).expect(col)
}

/// A column of times in microseconds: timestamps, or plain integers (as a search index holds them).
enum Micros<'a> {
    Stamps(&'a arrow_array::TimestampMicrosecondArray),
    Ints(&'a arrow_array::Int64Array),
}

impl<'a> Micros<'a> {
    fn of(b: &'a RecordBatch, col: &str) -> Micros<'a> {
        let a = b.column_by_name(col).expect(col);
        match a.data_type() {
            arrow_schema::DataType::Int64 => Micros::Ints(a.as_primitive()),
            _ => Micros::Stamps(a.as_primitive()),
        }
    }

    fn at(&self, i: usize) -> Option<i64> {
        match self {
            Micros::Stamps(a) => (!a.is_null(i)).then(|| a.value(i)),
            Micros::Ints(a) => (!a.is_null(i)).then(|| a.value(i)),
        }
    }
}

/// Every committed episode the reading shows, once each, as [`crate::browse::episodes`] reads them (the first row
/// met of one written again), borrowed from the episodes table's files.
fn episodes_in_place<'a>(
    files: &'a HashMap<String, std::sync::Arc<Vec<RecordBatch>>>,
    reading: &crate::Reading,
) -> Vec<EpRow<'a>> {
    let mut once: HashSet<u32> = HashSet::new();
    let mut out = vec![];
    for b in files.values().flat_map(|bs| bs.iter()) {
        let (commit, id, source) = (
            text(b, "commit_id"),
            text(b, "episode_id"),
            text(b, "source"),
        );
        let (at, recorded) = (Micros::of(b, "occurred_at"), Micros::of(b, "recorded_at"));
        for i in 0..b.num_rows() {
            if !reading.committed(commit.value(i)) {
                continue;
            }
            let Some(place) = reading.sees(id.value(i)).filter(|p| once.insert(*p)) else {
                continue;
            };
            out.push(EpRow {
                place,
                source: source.value(i),
                occurred_at: at.at(i).unwrap_or_default(),
                recorded_at: recorded.at(i).unwrap_or_default(),
            });
        }
    }
    out
}

/// Every fact the reading lets through, as [`crate::browse::facts`] reads them (each the first row allowed of its
/// id, notes' own facts left out), borrowed from the facts table's rows, into `out`. `only`: of each batch, only the
/// rows it names (ascending), as if no other row were there.
fn facts_in_place<'a>(
    rows: &'a [RecordBatch],
    reading: &crate::Reading,
    out: &mut Read<'a>,
    only: Option<&[Vec<u32>]>,
) {
    let n = match only {
        Some(only) => only.iter().map(Vec::len).sum(),
        None => rows.iter().map(|b| b.num_rows()).sum(),
    };
    let mut once: HashSet<&str> = HashSet::with_capacity(n);
    let mut cited: Vec<&str> = vec![];
    let mut places: Vec<u32> = vec![];
    for (at, b) in rows.iter().enumerate() {
        if only.is_some_and(|o| o[at].is_empty()) {
            continue;
        }
        let (commit, id, entity, predicate, value, sources) = (
            text(b, "commit_id"),
            text(b, "fact_id"),
            text(b, "entity"),
            text(b, "predicate"),
            text(b, "value"),
            text(b, "source_episodes"),
        );
        // Rows written before quotes existed have none. A batch the cache keeps without its quotes reads them from
        // its decoded rows.
        let quote = b.column_by_name("quote").map(|a| a.as_string::<i32>());
        // Rows written before tags existed have none; the cache never sheds them.
        let tags = b.column_by_name("tags").map(|a| a.as_string::<i32>());
        let decoded = crate::fact_rows::shed_rows(b);
        let (from, to) = (Micros::of(b, "valid_from"), Micros::of(b, "valid_to"));
        let all: Vec<u32>;
        let these = match only {
            Some(o) => &o[at],
            None => {
                all = (0..b.num_rows() as u32).collect();
                &all
            }
        };
        for &i in these {
            let i = i as usize;
            let fact_id = id.value(i);
            cited.clear();
            cited.extend(sources.value(i).split(',').filter(|e| !e.is_empty()));
            let row = crate::FactRow {
                commit: commit.value(i),
                fact_id,
                valid_from: from.at(i).unwrap_or_default(),
                valid_to: to.at(i),
                source_episodes: &cited,
                value: value.value(i),
                quote: match &decoded {
                    Some(rows) => rows[i].1.quote.as_deref(),
                    None => quote.filter(|q| !q.is_null(i)).map(|q| q.value(i)),
                },
                tags: tags.filter(|t| !t.is_null(i)).map(|t| t.value(i)),
            };
            let Some(ends) = reading.allows_row(&row, &mut places) else {
                continue;
            };
            if !once.insert(fact_id)
                || crate::is_note_row(fact_id, entity.value(i), predicate.value(i), &cited)
            {
                continue;
            }
            let start = out.places.len();
            out.places.extend_from_slice(&places);
            out.facts.push(FactSeen {
                entity: entity.value(i),
                current: ends.is_none(),
                valid_from: row.valid_from,
                cited: start..out.places.len(),
            });
        }
    }
}

/// Every fact the reading lets through, as [`facts_in_place`] lets them through, borrowed from the facts table's rows
/// (`rows`, as [`index::prepared`] was handed them) into `out`: each row the index vouches for read as its run of rows
/// citing the same episodes is (one check of the reader per run), the others ([`index::Stated::exact`]) row by row.
/// Returns how many rows were read row by row.
fn facts_indexed<'a>(
    rows: &'a [RecordBatch],
    held: &index::Held,
    reading: &crate::Reading,
    out: &mut Read<'a>,
) -> usize {
    let state = &held.state;
    for (at, b) in rows.iter().enumerate() {
        let (x, exact, skip, lensed, runs) = (
            &held.batches[at],
            &state.exact[at],
            &state.skip[at],
            &state.lensed[at],
            &state.runs[at],
        );
        let entity = text(b, "entity");
        let tags = b.column_by_name("tags").map(|a| a.as_string::<i32>());
        let (from, to) = (Micros::of(b, "valid_from"), Micros::of(b, "valid_to"));
        let (mut e, mut g, mut l) = (0, 0, 0);
        for (r, &(start, len)) in runs.iter().enumerate() {
            let (first, end) = (x.runs[r], x.runs.get(r + 1).copied().unwrap_or(x.rows()));
            let places = match start {
                index::NO_PLACE => None,
                _ => Some(&state.places[start as usize..(start + len) as usize]),
            };
            let Some(places) = places.filter(|p| p.iter().all(|p| reading.sees_place(*p))) else {
                // No reader's row here: every row of the run cites an episode they can't read.
                while e < exact.len() && exact[e] < end {
                    e += 1;
                }
                while g < skip.len() && skip[g] < end {
                    g += 1;
                }
                while l < lensed.len() && lensed[l] < end {
                    l += 1;
                }
                continue;
            };
            let from_at = out.places.len();
            out.places.extend_from_slice(places);
            let cited = from_at..out.places.len();
            for i in first..end {
                if e < exact.len() && exact[e] == i {
                    e += 1;
                    continue;
                }
                if g < skip.len() && skip[g] == i {
                    g += 1;
                    continue;
                }
                let i = i as usize;
                if l < lensed.len() && lensed[l] == i as u32 {
                    l += 1;
                    if !reading.reads_tags(tags.filter(|t| !t.is_null(i)).map(|t| t.value(i))) {
                        continue;
                    }
                }
                if x.kinds[i] == index::NEVER {
                    continue;
                }
                out.facts.push(FactSeen {
                    entity: entity.value(i),
                    current: to.at(i).is_none(),
                    valid_from: from.at(i).unwrap_or_default(),
                    cited: cited.clone(),
                });
            }
        }
    }
    facts_in_place(rows, reading, out, Some(&state.exact));
    state.exact.iter().map(Vec::len).sum()
}

/// The sources' index of each scope's facts table: what [`tally`] reads of every fact row without reading the row,
/// kept between asks and readers, so a reader's ask reads each run of rows citing the same episodes once rather than
/// checking every row.
///
/// - **Of the table** ([`Indexed`], one per cached batch): each row's fact id hashed, whether it is never counted (a
///   note's own fact, one citing nothing) or read only under a lens, and where each run of rows citing the same
///   episodes begins. No name, no value, nothing a reader's access or the memory's state changes. Each batch is
///   known by its first column, held weakly as [`crate::fact_rows`] holds its batches: a batch the table cache let go
///   of (a file an erasure, a retention pass or a compaction rewrote, a scope the cache budget dropped) is let go of
///   here too, and its address is never another batch's while it is held. A new snapshot of the table indexes only
///   the batches it added.
/// - **Of the state** ([`Stated`], one per visibility state, by its build): the place of each run's cited episodes
///   in the state's index; the rows no reader reads in it, told once for all of them as
///   [`crate::Reading::allows_row`] tells each (a row of a commit not committed, of a fact a retraction took, of one
///   its sayer forgot), never counted; and the rows whose count the run can't vouch for, read row by row as every
///   read reads them: a fact id more than one row holds unless its rows some reader reads agree (a reader counts the
///   first row they may read), and one a closure ends (each reader sees its own end). Every other row is counted
///   exactly when its reader may read every episode its run cites, and, for a row read under a lens, has its lenses.
/// - **Made from the last state's**: a state made from the last with only new writes (the same removals and full
///   build, no fewer commits, no closure or retraction added, no commit of a row read by no one committed, no episode
///   a run cites without a place given one: [`Gate`]) and a snapshot that only appended batches of new ids, is told
///   only of the batches added; anything else is told of every row again.
/// - **Never past a loss**: every loss this process counts ([`crate::on_loss`]: a forget, a delete, a retraction, a
///   narrowed ACL, a retired version, a purge, an erasure, an offboarding, what a build of main's state finds) drops
///   the scope's index whole, its counts with it, and the next ask makes them again from the tables as cached.
/// - **Within a budget** ([`budget`]): past it, the scopes asked of least recently go first.
pub mod index {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex, Weak};

    use arrow_array::cast::AsArray;
    use arrow_array::{Array, RecordBatch};

    use super::text;

    /// A row counted as its run is: its reader may read every episode the run cites.
    pub const PLAIN: u8 = 0;
    /// A note's own fact, or a fact citing nothing: never counted.
    pub const NEVER: u8 = 1;
    /// A fact read only under a lens: counted as its run is for a reader with its lenses.
    pub const LENSED: u8 = 2;
    /// A run citing an episode the state has no place for: no reader reads it.
    pub const NO_PLACE: u32 = u32::MAX;

    /// What the index holds of one facts batch as stored.
    pub struct Indexed {
        /// The batch's first column, held weakly: what the batch is known by ([`crate::resident::batch_id`]).
        anchor: Weak<dyn Array>,
        /// Each row's fact id, hashed ([`id_hash`]).
        ids: Vec<u32>,
        /// Each row's kind: [`PLAIN`], [`NEVER`] or [`LENSED`].
        pub kinds: Vec<u8>,
        /// Where each run of rows citing the same episodes begins: 0 first, ascending.
        pub runs: Vec<u32>,
    }

    impl Indexed {
        fn of(b: &RecordBatch) -> Indexed {
            let (id, entity, predicate, sources) = (
                text(b, "fact_id"),
                text(b, "entity"),
                text(b, "predicate"),
                text(b, "source_episodes"),
            );
            let tags = b.column_by_name("tags").map(|a| a.as_string::<i32>());
            let n = b.num_rows();
            let (mut ids, mut kinds, mut runs) =
                (Vec::with_capacity(n), Vec::with_capacity(n), vec![]);
            let mut last: Option<&str> = None;
            let mut cited: Vec<&str> = vec![];
            for i in 0..n {
                let s = sources.value(i);
                if last != Some(s) {
                    runs.push(i as u32);
                    last = Some(s);
                    cited.clear();
                    cited.extend(s.split(',').filter(|e| !e.is_empty()));
                }
                let fact_id = id.value(i);
                ids.push(id_hash(fact_id));
                let lensed = tags.is_some_and(|t| {
                    !t.is_null(i) && t.value(i).split(',').any(crate::is_lens_tag)
                });
                kinds.push(
                    if cited.is_empty()
                        || (predicate.value(i) == crate::NOTE
                            && crate::is_note_row(fact_id, entity.value(i), crate::NOTE, &cited))
                    {
                        NEVER
                    } else if lensed {
                        LENSED
                    } else {
                        PLAIN
                    },
                );
            }
            if runs.is_empty() {
                runs.push(0);
            }
            Indexed {
                anchor: match b.num_columns() {
                    0 => Weak::<arrow_array::NullArray>::new(),
                    _ => Arc::downgrade(b.column(0)),
                },
                ids,
                kinds,
                runs,
            }
        }

        /// Its rows.
        pub fn rows(&self) -> u32 {
            self.ids.len() as u32
        }

        /// Whether `b` is the batch it was made of.
        fn is(&self, b: &RecordBatch) -> bool {
            b.num_columns() > 0
                && self.anchor.strong_count() > 0
                && std::ptr::addr_eq(self.anchor.as_ptr(), Arc::as_ptr(b.column(0)))
        }

        fn bytes(&self) -> usize {
            self.ids.capacity() * 4 + self.kinds.capacity() + self.runs.capacity() * 4 + 64
        }
    }

    /// A set of [`id_hash`]es: hashed already, so each is its own hash.
    type Ids = HashSet<u64, std::hash::BuildHasherDefault<Own>>;

    /// Hashes a `u64` that is a hash already ([`id_hash`]) as itself.
    #[derive(Default)]
    pub struct Own(u64);

    impl std::hash::Hasher for Own {
        fn finish(&self) -> u64 {
            self.0
        }
        fn write(&mut self, bytes: &[u8]) {
            for b in bytes {
                self.0 = (self.0 << 8) | *b as u64;
            }
        }
        fn write_u64(&mut self, n: u64) {
            self.0 = n;
        }
    }

    /// A fact id's hash: two rows of one id hash alike, and two ids hashing alike are only ever read row by row (a
    /// few among a million rows, at 32 bits).
    fn id_hash(id: &str) -> u32 {
        // FNV-1a, then mixed (SplitMix64's finalizer), so the low bits a set hashes on vary too.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in id.as_bytes() {
            h = (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3);
        }
        h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^= h >> 31;
        (h ^ (h >> 32)) as u32
    }

    /// What one visibility state says of the indexed batches, in the snapshot's order.
    #[derive(Clone)]
    pub struct Stated {
        /// Of each batch, the rows read row by row, ascending.
        pub exact: Vec<Vec<u32>>,
        /// Of each batch, the rows never counted, ascending: a fact id's later rows, counted at its first, and the
        /// rows no reader reads in this state (of a commit not committed, a fact retracted, one its sayer forgot).
        pub skip: Vec<Vec<u32>>,
        /// Of each batch, the rows counted as their run is only for a reader with their lenses, ascending.
        pub lensed: Vec<Vec<u32>>,
        /// Of each batch, each run's cited episodes' places: where they start in `places` and how many, or
        /// [`NO_PLACE`].
        pub runs: Vec<Vec<(u32, u32)>>,
        pub places: Vec<u32>,
        /// How many rows each reason sent row by row or left to no reader.
        pub why: Why,
        /// What a later state may say otherwise of these rows: whether it may be made from this one ([`Gate::holds`]).
        gate: Gate,
        /// The same for every state made from one made anew ([`extend`]), and for no other: what is worked out of a
        /// state's batches holds for those batches in every state of its lineage.
        pub lineage: u64,
    }

    /// What a state made from another with only new writes may say otherwise of the rows the other told: a state
    /// whose word on each row held may be made by telling only the batches added since.
    #[derive(Clone)]
    struct Gate {
        /// The state's [`crate::Vis::removals`] and full build: the same in every state made from it, until a loss.
        removals: u64,
        full_at: std::time::Instant,
        /// Its commits (only ever more, past no loss), the facts closures end and the facts retracted.
        committed: usize,
        closed: usize,
        retracted: usize,
        /// The commits of rows read by no one for their commit not committed: one committed since makes them read.
        pending: HashSet<String>,
        /// The episodes runs cite the state has no place for: one given a place since makes its runs read.
        unplaced: HashSet<String>,
    }

    impl Gate {
        fn of(vis: &crate::Vis) -> Gate {
            Gate {
                removals: vis.removals,
                full_at: vis.full_build_at(),
                committed: vis.committed.len(),
                closed: vis.closed_facts().count(),
                retracted: vis.retracted_facts.len(),
                pending: HashSet::new(),
                unplaced: HashSet::new(),
            }
        }

        /// Whether `vis` says of every row the state told what the state said: made from it with nothing lost (a loss
        /// changes `removals`, and drops the index whole), no fewer commits, no closure added, nothing retracted, no
        /// pending commit committed and no unplaced episode placed.
        fn holds(&self, vis: &crate::Vis) -> bool {
            vis.removals == self.removals
                && vis.full_build_at() == self.full_at
                && vis.committed.len() >= self.committed
                && vis.closed_facts().count() == self.closed
                && vis.retracted_facts.len() == self.retracted
                && !self.pending.iter().any(|c| vis.committed.contains(c))
                && !self.unplaced.iter().any(|e| vis.episode_place(e).is_some())
        }

        fn bytes(&self) -> usize {
            self.pending
                .iter()
                .chain(&self.unplaced)
                .map(|s| s.capacity() + 40)
                .sum()
        }
    }

    /// How many rows each reason sent row by row (a closure naming its id, an id other rows hold that don't agree),
    /// how many are counted under a lens, and how many no reader reads in a state (a commit not committed, a fact
    /// retracted, one its sayer forgot): counts only, said when the index is made.
    #[derive(Default, Clone, Copy, Debug)]
    pub struct Why {
        pub ended: usize,
        pub lensed: usize,
        pub ids: usize,
        pub uncommitted: usize,
        pub retracted: usize,
        pub forgotten: usize,
    }

    impl std::fmt::Display for Why {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "row by row for a closure {}, ids that don't agree {}; under a lens {}; read by no one for a commit \
                 not committed {}, a retraction {}, a forget {}",
                self.ended, self.ids, self.lensed, self.uncommitted, self.retracted, self.forgotten
            )
        }
    }

    impl Stated {
        fn bytes(&self) -> usize {
            self.exact
                .iter()
                .chain(&self.skip)
                .chain(&self.lensed)
                .map(|e| e.capacity() * 4 + 24)
                .sum::<usize>()
                + self
                    .runs
                    .iter()
                    .map(|r| r.capacity() * 8 + 24)
                    .sum::<usize>()
                + self.places.capacity() * 4
                + self.gate.bytes()
        }
    }

    /// The index of a snapshot as one ask reads it: its batches' in the snapshot's order, and its state's.
    pub struct Held {
        pub batches: Vec<Arc<Indexed>>,
        pub state: Arc<Stated>,
    }

    /// One scope's index.
    #[derive(Default)]
    struct Scoped {
        /// Each batch's, by its identity.
        batches: HashMap<usize, Arc<Indexed>>,
        /// The batches of the snapshot last asked of, in order.
        order: Vec<usize>,
        /// The rows of the ids more than one row of the snapshot holds ([`Shared`]).
        rows_of: Arc<Shared>,
        /// The last state's, by its build, for the snapshot of `order`.
        state: Option<(u64, Arc<Stated>)>,
        /// When it was last asked of, on [`CLOCK`].
        used: u64,
        /// The scope's losses when it was made ([`crate::losses`]).
        losses: u64,
        /// The last state's counts ([`super::counts`]).
        counts: Option<Arc<super::counts::Counts>>,
    }

    impl Scoped {
        fn bytes(&self) -> usize {
            self.batches.values().map(|b| b.bytes()).sum::<usize>()
                + self.rows_of.bytes()
                + self.state.as_ref().map_or(0, |(_, s)| s.bytes())
                + self.counts.as_ref().map_or(0, |c| c.bytes())
        }
    }

    /// The counts of `held` (as [`prepared`] made it of `ns`'s facts snapshot `rows` at `vis`) with the episodes
    /// table's `files`: the scope's, made from its last ones or anew when they are of another state, and kept with
    /// its index unless a loss came between. Also says how they were made, when they were.
    pub fn counted(
        ns: &str,
        held: &Held,
        rows: &[RecordBatch],
        files: &super::counts::Files,
        vis: &crate::Vis,
    ) -> (Arc<super::counts::Counts>, Option<String>) {
        use super::counts::Counts;
        let at = std::time::Instant::now();
        let said = |c: &Counts, how: Option<&str>| {
            how.map(|how| {
                format!(
                    "{how} in {} ms, {} KiB",
                    at.elapsed().as_millis(),
                    c.bytes() >> 10
                )
            })
        };
        let scoped = SCOPES.lock().unwrap().get(ns).cloned();
        let Some(scoped) = scoped else {
            let (c, how) = Counts::of(None, held, rows, files, vis);
            let how = said(&c, how);
            return (c, how);
        };
        let (counts, how, bytes) = {
            let mut s = scoped.lock().unwrap();
            // Of the index `held` was made of, past no loss: else made and not kept.
            let ours = s.losses == crate::losses(ns)
                && s.state
                    .as_ref()
                    .is_some_and(|(_, st)| Arc::ptr_eq(st, &held.state));
            let last = s.counts.take().filter(|_| ours);
            let (c, how) = Counts::of(last, held, rows, files, vis);
            if ours {
                s.counts = Some(c.clone());
            }
            (c.clone(), said(&c, how), s.bytes())
        };
        if how.is_some() {
            within_budget(ns, bytes);
        }
        (counts, how)
    }

    /// Every scope's index, by namespace.
    static SCOPES: std::sync::LazyLock<Mutex<HashMap<String, Arc<Mutex<Scoped>>>>> =
        std::sync::LazyLock::new(Default::default);
    static CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// The most bytes the index holds, all scopes together (`AMPUP_MEMORY_SOURCES_INDEX_BYTES`; default 64 MiB, or
    /// 1% of the memory limit when that is less; 0 no cap): some 20 to 30 bytes a fact row.
    pub fn budget() -> usize {
        static BUDGET: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
            std::env::var("AMPUP_MEMORY_SOURCES_INDEX_BYTES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| crate::metrics::sized(64 << 20, 0.01))
        });
        *BUDGET
    }

    /// Told of every loss ([`crate::on_loss`]): drops the index of `ns` (and of every namespace under it, when
    /// `under`; of every scope, when `ns` is the system's, whose tables an erasure rewrote).
    fn forget(ns: &str, under: bool) {
        let team = format!("{ns}__");
        SCOPES
            .lock()
            .unwrap()
            .retain(|n, _| !(ns == crate::SYSTEM_NS || n == ns || (under && n.starts_with(&team))));
    }

    /// The index of `ns`'s facts snapshot `rows` (its batches as [`crate::Store::rows`] gave them) at `vis`: made of
    /// what the scope's index holds, and of the batches and state it doesn't hold yet. Also says what it made, when
    /// it made the index of every batch.
    pub fn prepared(ns: &str, rows: &[RecordBatch], vis: &crate::Vis) -> (Held, Option<String>) {
        static TOLD: std::sync::Once = std::sync::Once::new();
        TOLD.call_once(|| crate::on_loss(forget));
        let scoped = SCOPES
            .lock()
            .unwrap()
            .entry(ns.to_string())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Scoped {
                    losses: crate::losses(ns),
                    ..Default::default()
                }))
            })
            .clone();
        let (held, made, bytes) = {
            let mut s = scoped.lock().unwrap();
            s.used = CLOCK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let started = std::time::Instant::now();
            // Of the table: the batches it holds no index of yet.
            let mut added = 0;
            let batches: Vec<Arc<Indexed>> = rows
                .iter()
                .map(|b| {
                    let id = crate::resident::batch_id(b);
                    match s.batches.get(&id).filter(|x| x.is(b)) {
                        Some(x) => x.clone(),
                        None => {
                            added += 1;
                            let x = Arc::new(Indexed::of(b));
                            s.batches.insert(id, x.clone());
                            x
                        }
                    }
                })
                .collect();
            let order: Vec<usize> = rows.iter().map(crate::resident::batch_id).collect();
            let table_ms = started.elapsed().as_millis();
            let mut made = vec![];
            let old = s.order.len();
            // Batches appended to the snapshot the state was told of, rows of new ids only, at a state its word on
            // every row it told holds for: told only of the batches added.
            let grew = order.len() > old
                && order[..old] == s.order[..]
                && s.state.as_ref().is_some_and(|(_, st)| st.gate.holds(vis))
                && Arc::make_mut(&mut s.rows_of).add(&batches[old..]);
            if grew {
                let at = std::time::Instant::now();
                let (build, st) = s.state.take().expect("told");
                let mut st = Arc::unwrap_or_clone(st);
                extend(&mut st, rows, &batches, &s.rows_of, vis);
                s.state = Some((build, Arc::new(st)));
                s.order = order;
                made.push(format!(
                    "{} batches added in {} ms",
                    rows.len() - old,
                    at.elapsed().as_millis()
                ));
            } else if order != s.order {
                s.rows_of = Arc::new(Shared::of(rows, &batches));
                s.order = order;
                s.state = None;
                // What it holds of batches no snapshot holds any more goes.
                let held: HashSet<usize> = s.order.iter().copied().collect();
                s.batches.retain(|id, _| held.contains(id));
                made.push(format!(
                    "{added} of {} batches indexed in {table_ms} ms, ids in {} ms",
                    rows.len(),
                    started.elapsed().as_millis() - table_ms
                ));
            }
            let state = match s.state.clone() {
                Some((build, st)) if build == vis.build() => st,
                // A later state that says of every row what this one said.
                Some((_, st)) if st.gate.holds(vis) => {
                    s.state = Some((vis.build(), st.clone()));
                    st
                }
                _ => {
                    let at = std::time::Instant::now();
                    let st = Arc::new(stated(rows, &batches, &s.rows_of, vis));
                    made.push(format!(
                        "state in {} ms, {} rows row by row ({})",
                        at.elapsed().as_millis(),
                        st.exact.iter().map(Vec::len).sum::<usize>(),
                        st.why
                    ));
                    s.state = Some((vis.build(), st.clone()));
                    st
                }
            };
            let bytes = s.bytes();
            (
                Held { batches, state },
                (added == rows.len() && added > 0)
                    .then(|| format!("{}; {} KiB", made.join(", "), bytes >> 10)),
                bytes,
            )
        };
        within_budget(ns, bytes);
        (held, made)
    }

    /// The rows of the ids more than one row of a snapshot holds.
    #[derive(Default, Clone)]
    struct Shared {
        /// Every row's id hash, ascending: what an added row's id is told apart from ([`Shared::add`]).
        ids: Vec<u32>,
        /// Of each batch, its rows such an id holds, ascending.
        rows: Vec<Vec<u32>>,
        /// Every such row, as its batch and its place in that batch's `rows`, grouped by id, each id's rows in the
        /// table's order.
        members: Vec<(u32, u32)>,
        /// Where each id's rows begin in `members`, and whether they are all of one id (not two that hash alike).
        groups: Vec<(u32, bool)>,
    }

    impl Shared {
        fn of(rows: &[RecordBatch], batches: &[Arc<Indexed>]) -> Shared {
            // Every row by its id's hash, each hash's in the table's order: those of a hash more than one row holds.
            let mut all: Vec<(u32, u32, u32)> =
                Vec::with_capacity(batches.iter().map(|x| x.ids.len()).sum());
            for (b, x) in batches.iter().enumerate() {
                all.extend(
                    x.ids
                        .iter()
                        .enumerate()
                        .map(|(i, h)| (*h, b as u32, i as u32)),
                );
            }
            all.sort_unstable();
            let mut out = Shared {
                ids: all.iter().map(|(h, _, _)| *h).collect(),
                rows: vec![vec![]; batches.len()],
                ..Default::default()
            };
            let mut spans = vec![];
            let mut at = 0;
            while at < all.len() {
                let mut end = at + 1;
                while end < all.len() && all[end].0 == all[at].0 {
                    end += 1;
                }
                if end - at > 1 {
                    for &(_, b, i) in &all[at..end] {
                        out.rows[b as usize].push(i);
                    }
                    spans.push(at..end);
                }
                at = end;
            }
            for r in &mut out.rows {
                r.sort_unstable();
                r.shrink_to_fit();
            }
            let ids: Vec<crate::Text> = rows.iter().map(|b| text(b, "fact_id")).collect();
            let place = |b: u32, i: u32| out.rows[b as usize].binary_search(&i).unwrap() as u32;
            let (mut members, mut groups) = (vec![], Vec::with_capacity(spans.len()));
            for span in spans {
                let (_, b0, i0) = all[span.start];
                let first = ids[b0 as usize].value(i0 as usize);
                let one = all[span.clone()]
                    .iter()
                    .all(|&(_, b, i)| ids[b as usize].value(i as usize) == first);
                groups.push((members.len() as u32, one));
                members.extend(all[span].iter().map(|&(_, b, i)| (b, place(b, i))));
            }
            out.members = members;
            out.groups = groups;
            out
        }

        /// Adds `added`, batches appended to the snapshot, if each of their rows' ids is the only row's that hashes
        /// so (then no id more than one row holds changes, and every added row is its id's only one). False, and
        /// nothing added, if not.
        fn add(&mut self, added: &[Arc<Indexed>]) -> bool {
            let mut new: Vec<u32> = added.iter().flat_map(|x| x.ids.iter().copied()).collect();
            new.sort_unstable();
            if new.windows(2).any(|w| w[0] == w[1])
                || new.iter().any(|h| self.ids.binary_search(h).is_ok())
            {
                return false;
            }
            let old = std::mem::take(&mut self.ids);
            let mut ids = Vec::with_capacity(old.len() + new.len());
            let (mut a, mut b) = (old.iter().peekable(), new.iter().peekable());
            while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
                if x <= y {
                    ids.push(**x);
                    a.next();
                } else {
                    ids.push(**y);
                    b.next();
                }
            }
            ids.extend(a);
            ids.extend(b);
            self.ids = ids;
            self.rows.resize(self.rows.len() + added.len(), vec![]);
            true
        }

        fn bytes(&self) -> usize {
            self.rows
                .iter()
                .map(|r| r.capacity() * 4 + 24)
                .sum::<usize>()
                + self.ids.capacity() * 4
                + self.members.capacity() * 8
                + self.groups.capacity() * 8
        }
    }

    /// What `vis` says of each batch's rows: each run's cited episodes' places, the rows read row by row, and the rows
    /// never counted (for the row before them of the same id, or because no reader reads them in this state).
    fn stated(
        rows: &[RecordBatch],
        batches: &[Arc<Indexed>],
        shared: &Shared,
        vis: &crate::Vis,
    ) -> Stated {
        let mut out = Stated {
            exact: Vec::with_capacity(rows.len()),
            skip: Vec::with_capacity(rows.len()),
            lensed: Vec::with_capacity(rows.len()),
            runs: Vec::with_capacity(rows.len()),
            places: vec![],
            why: Why::default(),
            gate: Gate::of(vis),
            lineage: LINEAGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        };
        // Of each row an id more than one row holds, its run's places and whether it is counted as its run is, read
        // row by row, or read by no reader in this state; a row of a run no reader reads takes its id from no later
        // row either.
        let mut of_shared: Vec<Vec<((u32, u32), Row)>> =
            shared.rows.iter().map(|r| vec![UNREAD; r.len()]).collect();
        tell(&mut out, rows, batches, shared, vis, &mut of_shared);
        grouped(&mut out, shared, &of_shared);
        out
    }

    /// The next [`Stated::lineage`].
    static LINEAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    /// What a row of a shared id says before its batch is told.
    const UNREAD: ((u32, u32), Row) = ((NO_PLACE, 0), Row::Refused);

    /// `st`, of a snapshot's first batches, made the state's of every batch of `rows` (only batches added, their ids
    /// no other row's: [`Shared::add`]) at `vis`, a state its gate holds for ([`Gate::holds`]): its word on each row
    /// it told holds at `vis` too.
    fn extend(
        st: &mut Stated,
        rows: &[RecordBatch],
        batches: &[Arc<Indexed>],
        shared: &Shared,
        vis: &crate::Vis,
    ) {
        let from = st.exact.len();
        let mut of_shared: Vec<Vec<((u32, u32), Row)>> = vec![vec![]; rows.len()];
        tell(st, rows, batches, shared, vis, &mut of_shared);
        for e in st.exact[from..]
            .iter_mut()
            .chain(st.skip[from..].iter_mut())
        {
            e.sort_unstable();
            e.shrink_to_fit();
        }
    }

    /// Tells `vis`'s word on each row of the batches of `rows` from the first `out` hasn't told: into `out`, but for
    /// a row of a shared id, into `of_shared`.
    fn tell(
        out: &mut Stated,
        rows: &[RecordBatch],
        batches: &[Arc<Indexed>],
        shared: &Shared,
        vis: &crate::Vis,
        of_shared: &mut [Vec<((u32, u32), Row)>],
    ) {
        let from = out.exact.len();
        // The ids a closure ends: their rows are read row by row, as each reader sees its own end.
        let mut ended = Ids::default();
        ended.extend(vis.closed_facts().map(|f| id_hash(&f.text()) as u64));
        // The ids a retraction took (each told by the id itself, not its hash): their rows no reader reads.
        let mut taken = Ids::default();
        taken.extend(
            vis.retracted_facts
                .iter()
                .map(|f| id_hash(&f.text()) as u64),
        );
        let mut cited: Vec<&str> = vec![];
        for (at, (b, x)) in rows.iter().zip(batches).enumerate().skip(from) {
            let (commit, ids, sources, value) = (
                text(b, "commit_id"),
                text(b, "fact_id"),
                text(b, "source_episodes"),
                text(b, "value"),
            );
            // A row's quote as [`facts_in_place`] reads it, for a forget: from its decoded rows when the cache keeps
            // the batch without its quotes.
            let quote = b.column_by_name("quote").map(|a| a.as_string::<i32>());
            let mut decoded: Option<Option<Arc<Vec<crate::fact_rows::DecodedFact>>>> = None;
            let mut last: Option<(&str, bool)> = None;
            let (shared_rows, mut k) = (&shared.rows[at], 0);
            let (mut exact, mut skip, mut lensed, mut runs) =
                (vec![], vec![], vec![], Vec::with_capacity(x.runs.len()));
            for (r, &first) in x.runs.iter().enumerate() {
                let end = x.runs.get(r + 1).copied().unwrap_or(x.rows());
                cited.clear();
                cited.extend(
                    sources
                        .value(first as usize)
                        .split(',')
                        .filter(|e| !e.is_empty()),
                );
                let start = out.places.len() as u32;
                let placed = cited.iter().all(|e| match vis.episode_place(e) {
                    Some(p) => {
                        out.places.push(p);
                        true
                    }
                    None => false,
                });
                if !placed {
                    out.places.truncate(start as usize);
                    for e in &cited {
                        if vis.episode_place(e).is_none() && !out.gate.unplaced.contains(*e) {
                            out.gate.unplaced.insert(e.to_string());
                        }
                    }
                    runs.push((NO_PLACE, 0));
                    while k < shared_rows.len() && shared_rows[k] < end {
                        k += 1;
                    }
                    continue;
                }
                let run = (start, out.places.len() as u32 - start);
                runs.push(run);
                let forgetful = cited.iter().any(|e| vis.may_be_forgotten(e));
                for i in first..end {
                    let at_row = i as usize;
                    let c = commit.value(at_row);
                    let committed = match last {
                        Some((l, ok)) if l == c => ok,
                        _ => {
                            let ok = vis.committed.contains(c);
                            last = Some((c, ok));
                            ok
                        }
                    };
                    let (kind, id) = (x.kinds[at_row], x.ids[at_row]);
                    // What [`crate::Reading::allows_row`] refuses every reader, told here once for all of them.
                    let refused = if !committed {
                        out.why.uncommitted += 1;
                        if !out.gate.pending.contains(c) {
                            out.gate.pending.insert(c.to_string());
                        }
                        true
                    } else if taken.contains(&(id as u64))
                        && vis
                            .retracted_facts
                            .contains(&crate::FactId::from(ids.value(at_row)))
                    {
                        out.why.retracted += 1;
                        true
                    } else if forgetful && {
                        let decoded = decoded.get_or_insert_with(|| crate::fact_rows::shed_rows(b));
                        let quote = match decoded {
                            Some(rows) => rows[at_row].1.quote.as_deref(),
                            None => quote
                                .filter(|q| !q.is_null(at_row))
                                .map(|q| q.value(at_row)),
                        };
                        vis.forgets(
                            &crate::FactId::from(ids.value(at_row)),
                            &cited,
                            value.value(at_row),
                            quote,
                        )
                    } {
                        out.why.forgotten += 1;
                        true
                    } else {
                        false
                    };
                    let row = match (refused, kind) {
                        (true, _) => Row::Refused,
                        (false, PLAIN) if !ended.contains(&(id as u64)) => Row::Plain,
                        (false, LENSED) if !ended.contains(&(id as u64)) => Row::Lensed,
                        _ => Row::Exact,
                    };
                    if k < shared_rows.len() && shared_rows[k] == i {
                        of_shared[at][k] = (run, row);
                        k += 1;
                    } else if kind != NEVER {
                        match row {
                            Row::Plain => {}
                            Row::Lensed => {
                                out.why.lensed += 1;
                                lensed.push(i);
                            }
                            Row::Refused => skip.push(i),
                            Row::Exact => {
                                out.why.ended += 1;
                                exact.push(i);
                            }
                        }
                    }
                }
            }
            out.exact.push(exact);
            out.skip.push(skip);
            out.lensed.push(lensed);
            out.runs.push(runs);
        }
    }

    /// Tells each shared id's rows from what [`tell`] said of each, then sorts what `out` holds.
    fn grouped(out: &mut Stated, shared: &Shared, of_shared: &[Vec<((u32, u32), Row)>]) {
        // An id's rows some reader may read, all counted as their runs are and citing the same episodes, all of one
        // id (not two ids that hash alike): whoever reads one reads all, and counts the first. Any other id's are read
        // row by row. A row no reader reads in this state takes the id from none: it is left out of its id's rows.
        let places = |(start, len): (u32, u32)| &out.places[start as usize..(start + len) as usize];
        let row = |(b, k): (u32, u32)| (b, shared.rows[b as usize][k as usize]);
        let mut exact: Vec<(u32, u32)> = vec![];
        let mut skip: Vec<(u32, u32)> = vec![];
        for (g, &(start, one)) in shared.groups.iter().enumerate() {
            let end = shared
                .groups
                .get(g + 1)
                .map_or(shared.members.len(), |n| n.0 as usize);
            let mut read: Vec<(u32, u32)> = vec![];
            for &(b, k) in &shared.members[start as usize..end] {
                let ((run, _), status) = of_shared[b as usize][k as usize];
                match (run, status) {
                    (NO_PLACE, _) => {}
                    (_, Row::Refused) => skip.push(row((b, k))),
                    _ => read.push((b, k)),
                }
            }
            let Some(&first) = read.first() else {
                continue;
            };
            let run0 = of_shared[first.0 as usize][first.1 as usize].0;
            let alike = one
                && read.iter().all(|&(b, k)| {
                    let (run, status) = of_shared[b as usize][k as usize];
                    status == Row::Plain && places(run) == places(run0)
                });
            match alike {
                // Counted at the first, as a row of its run.
                true => skip.extend(read[1..].iter().map(|&m| row(m))),
                false => {
                    out.why.ids += read.len();
                    exact.extend(read.iter().map(|&m| row(m)));
                }
            }
        }
        for (b, r) in exact {
            out.exact[b as usize].push(r);
        }
        for (b, r) in skip {
            out.skip[b as usize].push(r);
        }
        for e in out.exact.iter_mut().chain(out.skip.iter_mut()) {
            e.sort_unstable();
            e.shrink_to_fit();
        }
        out.places.shrink_to_fit();
    }

    /// How a state reads a row ([`stated`]).
    #[derive(Clone, Copy, PartialEq)]
    enum Row {
        /// Counted as its run is.
        Plain,
        /// Counted as its run is, for a reader with its lenses (an id's rows that some reader reads alike are never
        /// of these: one under a lens is read row by row).
        Lensed,
        /// Read row by row.
        Exact,
        /// Read by no reader in this state.
        Refused,
    }

    /// Past the [`budget`], drops the indexes of the scopes asked of least recently, never `ns`'s, and those of the
    /// scopes whose batches the table cache let go of.
    fn within_budget(ns: &str, bytes: usize) {
        let mut all = SCOPES.lock().unwrap();
        all.retain(|n, s| {
            n == ns
                || s.try_lock().map_or(true, |s| {
                    s.batches.is_empty() || s.batches.values().any(|b| b.anchor.strong_count() > 0)
                })
        });
        let cap = budget();
        let mut sizes: Vec<(u64, usize, String)> = all
            .iter()
            .filter(|(n, _)| *n != ns)
            .filter_map(|(n, s)| s.try_lock().ok().map(|s| (s.used, s.bytes(), n.clone())))
            .collect();
        let mut total = bytes + sizes.iter().map(|(_, b, _)| b).sum::<usize>();
        sizes.sort_unstable();
        for (_, b, n) in sizes {
            if cap == 0 || total <= cap {
                break;
            }
            all.remove(&n);
            total -= b;
        }
        crate::metrics::sized_part("sources index", total);
    }

    /// What the index holds of a scope now, for a test: counts only, as it holds no name.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Holds {
        /// The scope's losses when it was made ([`crate::losses`]).
        pub made_at_losses: u64,
        /// Its batches and their rows.
        pub batches: usize,
        pub rows: usize,
        /// Its state's runs of rows citing the same episodes that cite only episodes the state holds: those a reader
        /// may be counted from.
        pub placed_runs: usize,
    }

    /// Whether the counts the index holds of `ns` now name `name` (a group of sources or an entity), for a test.
    pub fn counts_name(ns: &str, name: &str) -> Option<bool> {
        let s = SCOPES.lock().unwrap().get(ns)?.clone();
        let s = s.lock().unwrap();
        Some(s.counts.as_ref()?.names(name))
    }

    /// What the index holds of `ns` now, for a test.
    pub fn held(ns: &str) -> Option<Holds> {
        let s = SCOPES.lock().unwrap().get(ns)?.clone();
        let s = s.lock().unwrap();
        Some(Holds {
            made_at_losses: s.losses,
            batches: s.batches.len(),
            rows: s.batches.values().map(|b| b.ids.len()).sum(),
            placed_runs: s.state.as_ref().map_or(0, |(_, st)| {
                st.runs
                    .iter()
                    .flatten()
                    .filter(|(start, _)| *start != NO_PLACE)
                    .count()
            }),
        })
    }
}

/// The answer to `ask` from the episodes and facts the caller reads.
fn fold<'a>(read: &Read<'a>, ask: &Ask) -> Value {
    let (prefixes, since) = (&ask.prefixes, ask.since);

    // Each source's key, and which keys each episode the caller reads counts toward.
    let mut keys: Vec<String> = prefixes.clone().unwrap_or_default();
    let mut index: HashMap<String, usize> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| (k.clone(), i))
        .collect();
    // By place: the sources each episode counts toward.
    let mut of_episode: Vec<Vec<usize>> = vec![];
    let mut tallies: Vec<Tally> = keys.iter().map(|_| Tally::default()).collect();
    for e in &read.eps {
        let at: Vec<usize> = match prefixes {
            Some(p) => p
                .iter()
                .enumerate()
                .filter(|(_, p)| e.source.starts_with(p.as_str()))
                .map(|(i, _)| i)
                .collect(),
            None => {
                let g = group(e.source);
                let i = *index.entry(g.clone()).or_insert_with(|| {
                    keys.push(g);
                    tallies.push(Tally::default());
                    keys.len() - 1
                });
                vec![i]
            }
        };
        for &i in &at {
            let t = &mut tallies[i];
            t.episodes += 1;
            t.last_written = t.last_written.max(Some(e.recorded_at));
            t.last_occurred = t.last_occurred.max(Some(e.occurred_at));
            t.first_occurred = Some(
                t.first_occurred
                    .map_or(e.occurred_at, |f| f.min(e.occurred_at)),
            );
            t.since += usize::from(since.is_some_and(|s| e.occurred_at >= s));
        }
        let p = e.place as usize;
        if !at.is_empty() && p < u32::MAX as usize {
            if of_episode.len() <= p {
                of_episode.resize_with(p + 1, Vec::new);
            }
            of_episode[p] = at;
        }
    }
    let mut at: Vec<usize> = vec![];
    for f in &read.facts {
        at.clear();
        for &p in &read.places[f.cited.clone()] {
            if let Some(i) = of_episode.get(p as usize) {
                at.extend(i);
            }
        }
        at.sort_unstable();
        at.dedup();
        for &i in &at {
            let t = &mut tallies[i];
            t.facts += 1;
            t.current += usize::from(f.current);
            t.last_fact = t.last_fact.max(Some(f.valid_from));
            *t.entities.entry(f.entity).or_default() += 1;
        }
    }
    output(keys, tallies, ask)
}

/// The answer to `ask` of each source's tally.
fn output(keys: Vec<String>, tallies: Vec<Tally>, ask: &Ask) -> Value {
    let (prefixes, top, since) = (&ask.prefixes, ask.top, ask.since);
    let mut out: Vec<(String, Tally)> = keys.into_iter().zip(tallies).collect();
    // Grouped, the sources that taught the most first; asked by prefix, in the order asked.
    if prefixes.is_none() {
        out.sort_by(|(a, x), (b, y)| (y.facts, y.episodes, a).cmp(&(x.facts, x.episodes, b)));
        out.truncate(MAX_PREFIXES);
    }
    let sources: Vec<Value> = out
        .into_iter()
        .map(|(source, t)| {
            let mut most: Vec<(&&str, &usize)> = t.entities.iter().collect();
            most.sort_by(|(a, x), (b, y)| y.cmp(x).then(a.cmp(b)));
            let top_entities: Vec<Value> = most
                .into_iter()
                .take(top)
                .map(|(e, n)| json!({"entity": e, "facts": n}))
                .collect();
            let mut v = json!({
                "source": source,
                "type": crate::episode_types::name_of_source(&source),
                "episodes": t.episodes,
                "last_written": t.last_written,
                "last_occurred": t.last_occurred,
                "facts": t.facts,
                "current": t.current,
                "last_fact": t.last_fact,
                "entities": t.entities.len(),
                "top_entities": top_entities,
                "first_occurred": t.first_occurred,
            });
            if since.is_some() {
                v["since_episodes"] = json!(t.since);
            }
            v
        })
        .collect();
    json!({"sources": sources})
}

/// The source an episode's `source` is grouped under when no prefixes are asked for: the connector and what it read,
/// its first two segments (`slack:C09:#deals:1712.3` is `slack:C09`), less an item's number (`github:acme/app#12`
/// is `github:acme/app`); a source that is a URL is grouped by everything before its last path segment
/// (`meeting:https://app.example.com/meetings/42` is `meeting:https://app.example.com/meetings`).
pub fn group(source: &str) -> String {
    let Some((kind, rest)) = source.split_once(':') else {
        return source.to_string();
    };
    if let Some(url) = rest
        .strip_prefix("https://")
        .or_else(|| rest.strip_prefix("http://"))
    {
        let scheme = &rest[..rest.len() - url.len()];
        return match url.rsplit_once('/') {
            Some((head, _)) => format!("{kind}:{scheme}{head}"),
            None => format!("{kind}:{scheme}{url}"),
        };
    }
    let second = rest.split(':').next().unwrap_or_default();
    let second = second.split('#').next().unwrap_or_default();
    format!("{kind}:{second}")
}
