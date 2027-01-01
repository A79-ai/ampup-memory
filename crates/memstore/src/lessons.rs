//! What the memory learned, lesson by lesson: `POST /lessons` (the `lessons` op of `/browse`, with its scope and
//! branch selection, its ACLs and its metering). A lesson is a learned advice note ([`crate::advice`]), a person's own
//! (`mine`) or the team's, and each comes with its trail:
//!
//! - **learned from**: the runs and sessions its situation was learned from (the map's assignments), each with how
//!   it went: right or wrong, and who said so (a person's grade or rating, what came of its PRs, a recorded reward,
//!   or the judge); how many people they came from, and apart from them how many were imported as the org's
//!   (`imported`) and from which import sources (`imports`, `import:<label>`: `crate::runs::import`);
//! - **served in**: the sessions it was served in since, each with where in the session it was handed (`start`,
//!   `prompt`, `stuck`, …), whether the judge found it helped, and how the session went, by the same order of who
//!   said so; `recalled` when it was never routed there and only its learned preferences were passed on (with a
//!   session's first ask, where they bear on its task: [`crate::advice::own_preferences`]).
//!
//! A note an org admin wrote rather than learned from runs (`crate::advice::write_admin`) says so: `written_by`, with
//! the label they gave where it came from.
//!
//! What a caller reads is what they may read elsewhere: their own lessons and the team's, and in a trail the runs
//! and sessions that are their own; everyone else's runs are only counted, and everyone else's sessions not even
//! that: a lesson's served-in counts (sessions, helped, outcomes) are the caller's own sessions. An org's admins on the org's own memory, where
//! the org shows its people's activity ([`crate::browse::Reader::every_session`], as `notes/` and the advice trail
//! decide it), read every person's own lessons and every trail entry in full.
//!
//! Request: `{"space"?: "mine" | "team" | "all", "person"?: <user>, "key"?: <lesson key>, "since"?: <time>,
//! "limit"?: <trail entries per side>}`. `person` narrows `mine` to one person's (only an admin names someone else);
//! `since` keeps the lessons written at or after it (µs, an RFC 3339 time or a date); `limit` is 12 by default and
//! at most 200, newest first, with the rest counted. `"probe": true` answers at once, with no lessons: whether the
//! server has them. `"count": true` answers only how many there are (and whose), with no lessons and no trails.
//!
//! A page of them: `"show"?: "team" | "mine" | <user>` keeps the team's, the caller's own or one person's own (an
//! admin's view of someone's), `"page"?: <lessons>` lists at most that many (1 to 200; all when absent) and
//! `"after"?: <next>` starts after the last page's, whose `next` says where (null on the last page). `count` is how
//! many `show` keeps, and `groups` how many there are of each whose (the team's, `owner` null, and each person's),
//! with the runs they were learned from, the sessions they were served in and how many it helped, summed.
//! `"trail"?: <entries>` lists at most that many of each lesson's trail entries per side (1 to 200), of the `limit`
//! read, each trail counting the rest it left out in `cut`: a list shows the newest few, and a read of the lesson
//! (`key`) the rest, from the same kept answer. `"light": true` leaves out what only a lesson's own page shows: its
//! text (`lesson`) and its trails' entries, most of a long list's bytes, but for who its newest run was asked by (what a
//! list says it was learned from), counting those left out in `cut`; a read of the lesson (`key`) brings them.
//!
//! Counted as the Advice page counts (`/browse {op: "advice_usage"}`): `"days"?: <1 to 3650>` counts only the
//! sessions asked in the last that many days (all of them when absent), by the same cut `advice_usage` makes, so a
//! lesson's sessions served and helped, its served-in trail and the `groups` summed from them are that window's. The
//! runs a lesson was learned from are every one of them, whatever the window: they are where the note came from.
//! `"as_usage": true` reads the notes `advice_usage` lists: the team's and the reader's own (for a reader of
//! everyone's, every person's own, so an org's admins and the platform's operator see what the org learned without
//! naming anyone), or `person`'s own in their place (an admin's view of someone), leaving out conversation
//! situations' notes and merged situations' (neither is served as advice). The answer echoes `days` and `as_usage` as it applied them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::Result;
use futures::StreamExt;
use serde_json::{Value, json};

use crate::advice::{Listed, Space};
use crate::auth::acl::norm_id;
use crate::browse::{Reader, bad};
use crate::qa_log::Logged;
use crate::{Principal, Session, Store};

const LIMIT: usize = 12;
const MAX_LIMIT: usize = 200;
/// The longest question a trail entry shows, in characters.
const QUESTION: usize = 280;

pub async fn run(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    req: &Value,
) -> Result<Value> {
    let me = norm_id(reader.who.user());
    let space = req["space"].as_str().unwrap_or("all");
    if !["mine", "team", "all"].contains(&space) {
        return Err(bad("space is mine, team or all"));
    }
    let person = match req["person"].as_str().filter(|p| !p.is_empty()) {
        Some(p) if !reader.every_session && norm_id(p) != me => {
            return Err(bad("you read only your own lessons and the team's"));
        }
        p => p.map(norm_id),
    };
    let only = req["key"].as_str().filter(|k| !k.is_empty());
    let since = match &req["since"] {
        Value::Null => None,
        Value::Number(n) => n.as_i64(),
        Value::String(s) => Some(
            crate::query::schema::parse_time(s)
                .map(|t| t.timestamp_micros())
                .ok_or_else(|| bad("since is µs, an RFC 3339 time or a YYYY-MM-DD date"))?,
        ),
        _ => return Err(bad("since is µs, an RFC 3339 time or a YYYY-MM-DD date")),
    };
    let limit = req["limit"]
        .as_u64()
        .map_or(LIMIT, |n| n as usize)
        .clamp(1, MAX_LIMIT);
    // The window the runs and sessions are counted over, as `advice_usage` reads it.
    let days = match &req["days"] {
        Value::Null => None,
        v => Some(
            v.as_u64()
                .filter(|d| (1..=3650).contains(d))
                .ok_or_else(|| bad("days is a whole number of days, 1 to 3650"))?,
        ),
    };
    let as_usage = req["as_usage"] == true;
    let want = Want {
        space: space.to_string(),
        person,
        as_usage,
    };
    // A probe (the Studio asking whether this server has lessons): yes, without reading every session.
    if req["probe"] == true {
        return Ok(
            json!({"reader": {"user": reader.who.user(), "everyone": reader.every_session},
                         "people": [], "count": null, "lessons": []}),
        );
    }

    if req["count"] == true {
        return count(store, session, reader, &want, only, since).await;
    }
    // Which of them the page shows: the team's, the reader's own, or one person's own (an admin's view of them).
    let show = match req["show"].as_str().unwrap_or_default() {
        "" => Show::All,
        "team" => Show::Team,
        "mine" => Show::Owner(me.clone()),
        p if !reader.every_session && norm_id(p) != me => {
            return Err(bad("you read only your own lessons and the team's"));
        }
        p => Show::Owner(norm_id(p)),
    };
    let page = match &req["page"] {
        Value::Null => None,
        v => Some(
            v.as_u64()
                .filter(|n| (1..=MAX_PAGE as u64).contains(n))
                .ok_or_else(|| bad(format!("page is a whole number from 1 to {MAX_PAGE}")))?
                as usize,
        ),
    };
    let after = match &req["after"] {
        Value::Null => None,
        Value::String(a) => Some(cursor_of(a).ok_or_else(|| bad("after is a page's next"))?),
        _ => return Err(bad("after is a page's next")),
    };
    let trail = match &req["trail"] {
        Value::Null => None,
        v => Some(
            v.as_u64()
                .filter(|n| (1..=MAX_LIMIT as u64).contains(n))
                .ok_or_else(|| bad(format!("trail is a whole number from 1 to {MAX_LIMIT}")))?
                as usize,
        ),
    };
    if session.on_main_now() {
        asked(session.scope(), reader, &want, limit, days);
    }
    let full = full_kept(store, session, reader, &want, limit, days).await?;
    crate::phases::mark("lessons read");
    let matching: Vec<&Lesson> = full
        .lessons
        .iter()
        .filter(|l| {
            only.is_none_or(|k| l.key.as_deref() == Some(k))
                && since.is_none_or(|t| l.learned_at.is_some_and(|at| at >= t))
        })
        .collect();
    if only.is_some() && matching.is_empty() {
        return Err(crate::browse::NotFound.into());
    }
    let groups = groups_of(&matching);
    let shown: Vec<&Lesson> = matching.into_iter().filter(|l| show.holds(l)).collect();
    let from = after.map_or(0, |a| shown.partition_point(|l| order(l) <= a));
    let to = page.map_or(shown.len(), |n| (from + n).min(shown.len()));
    let next = (to < shown.len()).then(|| cursor(shown[to - 1]));
    let light = req["light"] == true;
    let mut lessons: Vec<Value> = shown[from..to]
        .iter()
        .map(|l| {
            let mut v = l.value()?;
            if let Some(n) = trail {
                cut_trails(&mut v, n);
            }
            if light {
                lighten(&mut v);
            }
            Ok(v)
        })
        .collect::<Result<_>>()?;
    // Each lesson's votes, read now (a vote is never kept with the lessons): how many said it helped and didn't, and
    // the reader's own.
    let target = |v: &Value| {
        let key = v["key"].as_str().unwrap_or_default();
        format!(
            "advice:{}",
            crate::feedback::advice_doc(key, v["owner"].as_str().unwrap_or_default())
        )
    };
    let targets: Vec<String> = lessons.iter().map(target).collect();
    let votes = crate::feedback::advice_votes(store, session.scope(), &me, &targets).await?;
    for v in &mut lessons {
        let (up, down, mine) = votes.get(&target(v)).cloned().unwrap_or_default();
        v["votes"] = json!({"up": up, "down": down, "mine": mine});
    }
    Ok(json!({
        "reader": {"user": reader.who.user(), "everyone": reader.every_session},
        "people": full.owners,
        "count": shown.len(),
        "groups": groups,
        "lessons": lessons,
        "next": next,
        "days": days,
        "as_usage": as_usage,
    }))
}

/// Leaves out of `v` what only a lesson's own page shows (`light`): its text, what a session's judge said of it, and
/// its trails' entries, counted in `cut`. The newest run's stays in brief: a list names who it was learned from.
fn lighten(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        o.remove("lesson");
    }
    cut_trails(v, 1);
    if let Some(e) = v["learned_from"]["trail"].get_mut(0) {
        *e = json!({"id": e["id"], "user": e["user"], "at": e["at"], "outcome": e["outcome"], "question": ""});
    }
    let s = &mut v["served_in"];
    if s["trail"].as_array().is_some_and(|t| !t.is_empty()) {
        s["cut"] = json!(s["cut"].as_u64().unwrap_or_default() + 1);
        s["trail"] = json!([]);
    }
    if let Some(s) = s.as_object_mut() {
        s.remove("example");
        s.remove("items_helped");
    }
}

/// Leaves `v` at most `n` of each trail's entries, the newest, and says how many it left out (`cut`).
fn cut_trails(v: &mut Value, n: usize) {
    for side in ["learned_from", "served_in"] {
        if let Some(t) = v[side]["trail"].as_array_mut()
            && t.len() > n
        {
            let cut = t.len() - n;
            t.truncate(n);
            v[side]["cut"] = json!(v[side]["cut"].as_u64().unwrap_or_default() + cut as u64);
        }
    }
}

/// Whose lessons a request reads: `space`, `person`'s (only an admin names someone else), and whether as
/// `advice_usage` lists them (`as_usage`: the team's and the reader's own, everyone's for a reader of everyone's,
/// or `person`'s; served situations only).
#[derive(Clone)]
struct Want {
    space: String,
    person: Option<String>,
    as_usage: bool,
}

impl Want {
    /// What a kept answer is kept by, of what it reads.
    fn key(&self) -> String {
        format!(
            "{}\n{}\n{}",
            self.space,
            self.person.as_deref().unwrap_or_default(),
            self.as_usage
        )
    }

    /// Whether the team's lessons are read: not for `mine`, and not where a person is named, unless as
    /// `advice_usage` reads them (the team's beside that person's own).
    fn team(&self) -> bool {
        self.space != "mine" && (self.person.is_none() || self.as_usage)
    }

    /// Whether `l` is read: as `advice_usage` reads them, no conversation situation's note and no merged one.
    fn holds(&self, l: &Listed) -> bool {
        !self.as_usage || (!l.conversation && l.merged_into.is_none())
    }
}

/// Lessons one page lists at most (`page`).
const MAX_PAGE: usize = 200;

/// Which lessons a page shows (`show`): all it reads, the team's, or one person's own.
enum Show {
    All,
    Team,
    Owner(String),
}

impl Show {
    fn holds(&self, l: &Lesson) -> bool {
        match self {
            Show::All => true,
            // A lesson's `owner` is a person's id or null (the team's).
            Show::Team => l.owner.is_none(),
            Show::Owner(o) => l.owner.as_deref().is_some_and(|w| norm_id(w) == *o),
        }
    }
}

/// A lesson's place in the order lessons are listed in: newest first, then by key, then by whose.
type Order = (std::cmp::Reverse<i64>, String, String);

fn order(l: &Lesson) -> Order {
    (
        std::cmp::Reverse(l.learned_at.unwrap_or_default()),
        l.key.as_deref().unwrap_or_default().to_string(),
        l.owner.as_deref().unwrap_or_default().to_string(),
    )
}

/// A page's `next`: where the next page starts, after the lesson `l`.
fn cursor(l: &Lesson) -> String {
    let (at, key, owner) = order(l);
    format!("{}|{owner}|{key}", at.0)
}

fn cursor_of(s: &str) -> Option<Order> {
    let (at, rest) = s.split_once('|')?;
    let (owner, key) = rest.split_once('|')?;
    Some((
        std::cmp::Reverse(at.parse().ok()?),
        key.to_string(),
        owner.to_string(),
    ))
}

/// The lessons by whose they are (the team's, `owner` null, or a person's own): how many, and the runs they were
/// learned from, the sessions they were served in and how many it helped, summed: a page's tiles and tabs.
fn groups_of(lessons: &[&Lesson]) -> Vec<Value> {
    let mut by: BTreeMap<Option<&str>, [u64; 4]> = BTreeMap::new();
    for l in lessons {
        let g = by.entry(l.owner.as_deref()).or_default();
        g[0] += 1;
        g[1] += l.runs;
        g[2] += l.sessions;
        g[3] += l.helped;
    }
    by.into_iter()
        .map(|(owner, [n, runs, sessions, helped])| {
            json!({"owner": owner, "lessons": n, "runs": runs, "sessions": sessions, "helped": helped})
        })
        .collect()
}

/// Every lesson a reader reads of `space` (and `person`'s), with trails of `limit` entries, in the order they are
/// listed, and the people whose own lessons are among them.
struct Full {
    lessons: Vec<Lesson>,
    owners: BTreeSet<String>,
}

/// One lesson as [`Full`] keeps it: what a read filters, orders, pages and sums it by, read from it as the lesson's
/// value says it, and the value itself as its JSON text. As a tree of values, each trail entry was an object of its
/// own (a 640-byte B-tree node or more, with its keys and strings allocated one by one): a reader's lessons were
/// about 8 MB, and every reader keeps their own. As text they are a fraction of that; a read parses back only the
/// lessons on its page (a kept one was cloned before), the same value.
struct Lesson {
    /// `key`.
    key: Option<String>,
    /// `owner`: a person's id, or none for the team's (null).
    owner: Option<String>,
    /// `learned_at`.
    learned_at: Option<i64>,
    /// `learned_from.runs`, `served_in.sessions` and `served_in.helped`, 0 where none.
    runs: u64,
    sessions: u64,
    helped: u64,
    body: Body,
}

/// A lesson's value, kept as its JSON text, or, the rare lesson whose text doesn't parse back to the same value (a
/// number with more digits than parsing reads back exactly), as the value itself.
enum Body {
    Text(Box<str>),
    Value(Value),
}

/// Whether `v`'s JSON text parses back to the same value: only a number with a fraction or an exponent may not, so
/// those alone are written and parsed.
fn reads_back(v: &Value) -> bool {
    match v {
        Value::Number(n) if n.is_f64() => {
            serde_json::from_str::<serde_json::Number>(&n.to_string()).is_ok_and(|back| back == *n)
        }
        Value::Array(a) => a.iter().all(reads_back),
        Value::Object(o) => o.values().all(reads_back),
        _ => true,
    }
}

impl Lesson {
    fn of(v: Value) -> Result<Lesson> {
        let (key, owner, learned_at) = (
            v["key"].as_str().map(String::from),
            v["owner"].as_str().map(String::from),
            v["learned_at"].as_i64(),
        );
        let (runs, sessions, helped) = (
            v["learned_from"]["runs"].as_u64().unwrap_or_default(),
            v["served_in"]["sessions"].as_u64().unwrap_or_default(),
            v["served_in"]["helped"].as_u64().unwrap_or_default(),
        );
        let body = match reads_back(&v) {
            true => Body::Text(serde_json::to_string(&v)?.into_boxed_str()),
            false => Body::Value(v),
        };
        Ok(Lesson {
            key,
            owner,
            learned_at,
            runs,
            sessions,
            helped,
            body,
        })
    }

    /// The lesson's value, as it was worked out.
    fn value(&self) -> Result<Value> {
        Ok(match &self.body {
            Body::Text(t) => serde_json::from_str(t)?,
            Body::Value(v) => v.clone(),
        })
    }

    /// Roughly the heap bytes it holds.
    fn bytes(&self) -> usize {
        let heap = |n: usize| if n == 0 { 0 } else { n.div_ceil(16) * 16 };
        let text = |s: &Option<String>| s.as_ref().map_or(0, |s| heap(s.capacity()));
        text(&self.key)
            + text(&self.owner)
            + match &self.body {
                Body::Text(t) => heap(t.len()),
                Body::Value(v) => crate::kept_answers::value_bytes(v),
            }
    }
}

static FULL: std::sync::LazyLock<crate::kept_answers::Kept<Full>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(200)
            .however_old()
            .sized("lessons", |f| {
                f.lessons.capacity() * std::mem::size_of::<Lesson>()
                    + f.lessons.iter().map(Lesson::bytes).sum::<usize>()
                    + f.owners.iter().map(|o| o.capacity() + 64).sum::<usize>()
            })
    });

/// [`full`], kept by memory state ([`crate::kept_answers`]) for main as it is now: it reads every person's advice
/// map and notes, and the sessions log. Kept by the reader, what they read (`space`, `person`, `limit`) and the
/// sessions log as well as main's state: a session logged since (in the answer log, or held here for its next
/// flush) is a newer state, answered as main moving on is (the last answer while the next is worked out), and a
/// session forgotten or retracted is a loss, never answered from what was kept before it. The sessions are listed
/// only to work an answer out: a kept one is answered without reading them.
async fn full_kept(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    want: &Want,
    limit: usize,
    days: Option<u64>,
) -> Result<std::sync::Arc<Full>> {
    // The window ends when the answer is worked out ([`crate::kept_answers::At::windowed`]), as `advice_usage`.
    let since = move || days.map_or(0, |d| crate::now_micros() - d as i64 * 86_400_000_000);
    let at = match session.on_main_now() {
        true => {
            let mark = crate::kept_answers::Mark::read(store, session.scope()).await?;
            let now = store
                .lagging_visibility(session.scope(), crate::MAIN)
                .await?;
            match std::ptr::eq(session.vis(), &*now) {
                true => {
                    let log = crate::kept_answers::Log::read(store, session.scope()).await?;
                    let mut at = crate::kept_answers::At::with_log(mark, &now, log);
                    let (held, newest) = crate::sessions::held_mark(store, session.scope());
                    at.heads.push(format!("held sessions {held} {newest}"));
                    Some(match days {
                        Some(_) => at.windowed(),
                        None => at,
                    })
                }
                false => None,
            }
        }
        false => None,
    };
    crate::phases::mark("lessons state");
    let Some(at) = at else {
        return Ok(std::sync::Arc::new(
            full(store, session, reader, want, limit, since()).await?,
        ));
    };
    let key = format!(
        "{}\n{}\n{}\n{limit}\n{}",
        crate::kept_answers::reader_key(reader.who),
        reader.every_session,
        want.key(),
        days.map_or_else(|| "all".to_string(), |d| d.to_string())
    );
    let (store2, session2, who, every, want2) = (
        store.clone(),
        session.clone(),
        reader.who.clone(),
        reader.every_session,
        Want {
            space: want.space.clone(),
            person: want.person.clone(),
            as_usage: want.as_usage,
        },
    );
    FULL.get(
        &session.scope().namespace(),
        &key,
        at,
        true,
        || async move {
            let reader = Reader {
                who: &who,
                every_session: every,
                teams: &[],
            };
            full(&store2, &session2, reader, &want2, limit, since()).await
        },
    )
    .await
}

/// A reader's lessons as they asked for them lately on main ([`run`]): worked out again in the background once this
/// server drops the kept answers of their scope ([`again_after_changes`]).
#[derive(Clone)]
struct Asked {
    scope: crate::Scope,
    who: Principal,
    every_session: bool,
    want: Want,
    limit: usize,
    days: Option<u64>,
    at: std::time::Instant,
}

/// The lessons asked for lately, by scope and kept answer ([`full_kept`]'s key): at most [`ASKED_MOST`], none older
/// than [`ASKED_FOR`].
static ASKED: std::sync::LazyLock<std::sync::Mutex<BTreeMap<String, Asked>>> =
    std::sync::LazyLock::new(Default::default);

/// How long after a reader asked for their lessons a change works them out again for them ([`again_after_changes`]):
/// a page visited every few hours, or once a day, is answered at once as one visited every minute is.
const ASKED_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// The most lessons asked for that are worked out again after a change, the latest asked first.
const ASKED_MOST: usize = 32;

/// Notes that `reader` asked for `want`'s lessons on `scope`'s main as it is now.
fn asked(scope: &crate::Scope, reader: Reader<'_>, want: &Want, limit: usize, days: Option<u64>) {
    let key = format!(
        "{}\n{}\n{}\n{}\n{limit}\n{days:?}",
        scope.namespace(),
        crate::kept_answers::reader_key(reader.who),
        reader.every_session,
        want.key()
    );
    let mut all = ASKED.lock().unwrap();
    all.insert(
        key,
        Asked {
            scope: scope.clone(),
            who: reader.who.clone(),
            every_session: reader.every_session,
            want: want.clone(),
            limit,
            days,
            at: std::time::Instant::now(),
        },
    );
    all.retain(|_, a| a.at.elapsed() < ASKED_FOR);
    while all.len() > ASKED_MOST {
        let Some(oldest) = all.iter().min_by_key(|(_, a)| a.at).map(|(k, _)| k.clone()) else {
            break;
        };
        all.remove(&oldest);
    }
}

/// How long after a change its scope's lessons are worked out again: the changes that come together (a batch of
/// sessions ended) are one.
const AGAIN_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a scope must have lost nothing more before its lessons are worked out again after a loss
/// ([`after_losses`]): a night's decisions land in batches for half an hour, each dropping the kept answers, and are
/// one change once they end.
const QUIET_AFTER_LOSS: std::time::Duration = std::time::Duration::from_secs(60);

/// How often [`again_after_changes`] looks for scopes that have been quiet for [`QUIET_AFTER_LOSS`].
const QUIET_LOOK: std::time::Duration = std::time::Duration::from_secs(15);

/// When each scope namespace whose lessons someone asked for lately last lost something, until its lessons are worked
/// out again.
static LOST: std::sync::LazyLock<std::sync::Mutex<BTreeMap<String, std::time::Instant>>> =
    std::sync::LazyLock::new(Default::default);

/// Whether someone asked for the lessons of the scope namespace `ns` within [`ASKED_FOR`].
fn asked_lately(ns: &str) -> bool {
    (ASKED.lock().unwrap().values())
        .any(|a| a.at.elapsed() < ASKED_FOR && a.scope.namespace() == ns)
}

/// Told by [`crate::on_state`]: main's state in `ns` no longer holds something, whichever process took it away. A
/// change made here is told by [`crate::kept_answers::changes`]; one another process commits (a worker applying the
/// night's decisions) only shows in the state, and drops the kept lessons as much.
fn after_losses(ns: &str, vis: Option<&crate::Vis>) {
    // None: nothing of the namespace is held any more, so nothing is worked out for it.
    if vis.is_none() {
        LOST.lock().unwrap().remove(ns);
    } else if asked_lately(ns) {
        (LOST.lock().unwrap()).insert(ns.to_string(), std::time::Instant::now());
    }
}

/// The namespaces that lost something and have been quiet for [`QUIET_AFTER_LOSS`] since, each given once.
fn quiet_since_loss() -> BTreeSet<String> {
    let mut lost = LOST.lock().unwrap();
    let due: BTreeSet<String> = (lost.iter())
        .filter(|(_, at)| at.elapsed() >= QUIET_AFTER_LOSS)
        .map(|(ns, _)| ns.clone())
        .collect();
    lost.retain(|ns, _| !due.contains(ns));
    due
}

/// For as long as the server runs: each time this server drops a scope's kept answers ([`crate::kept_answers::changed`]:
/// a review decided, a row written for another's entry, say), and once a scope that lost something, whichever process
/// took it away, has lost nothing more for [`QUIET_AFTER_LOSS`] ([`after_losses`]), works out again the lessons its
/// readers asked for in the last [`ASKED_FOR`], as they asked for them, so their next visit is answered from a kept
/// answer rather than waiting seconds for every person's lessons to be read again. One at a time, each after the
/// reads someone waits on ([`crate::priority::pause_for_reads`]). Each is worked out from main as it is then, with
/// `store` read again for each (the server's store as it is then: a store renewed after a removal holds nothing it
/// removed), and kept under the same key as the reader's own ask: only an ask by the same reader, with every group
/// they read as and their standing unchanged, is answered from it, and never past a loss, as any kept answer.
pub async fn again_after_changes(store: impl Fn() -> std::sync::Arc<Store>) {
    use tokio::sync::broadcast::error::{RecvError, TryRecvError};
    crate::on_state(after_losses);
    let mut changes = crate::kept_answers::changes();
    loop {
        // A change ends the wait at once; without one, only the scopes gone quiet since a loss are due.
        let changed = tokio::time::timeout(QUIET_LOOK, changes.recv()).await;
        let mut due: BTreeSet<String> = BTreeSet::new();
        match &changed {
            Err(_) => {}
            Ok(Ok(ns)) => {
                due.insert(ns.clone());
            }
            // Too many to tell apart: every scope asked about lately.
            Ok(Err(RecvError::Lagged(_))) => {
                due.extend(ASKED.lock().unwrap().values().map(|a| a.scope.namespace()));
            }
            Ok(Err(RecvError::Closed)) => return,
        }
        if changed.is_ok() {
            tokio::time::sleep(AGAIN_AFTER).await;
        }
        loop {
            match changes.try_recv() {
                Ok(ns) => {
                    due.insert(ns);
                }
                Err(TryRecvError::Lagged(_)) => {
                    due.extend(ASKED.lock().unwrap().values().map(|a| a.scope.namespace()));
                }
                Err(_) => break,
            }
        }
        due.extend(quiet_since_loss());
        for ns in due {
            let mut asked: Vec<Asked> = ASKED
                .lock()
                .unwrap()
                .values()
                .filter(|a| a.scope.namespace() == ns && a.at.elapsed() < ASKED_FOR)
                .cloned()
                .collect();
            if asked.is_empty() {
                continue;
            }
            asked.sort_by_key(|a| std::cmp::Reverse(a.at));
            let started = std::time::Instant::now();
            let mut made = 0;
            for a in &asked {
                crate::priority::pause_for_reads().await;
                let store = store();
                let reader = Reader {
                    who: &a.who,
                    every_session: a.every_session,
                    teams: &[],
                };
                let again = async {
                    let session =
                        crate::workspace::read_session(&store, &a.scope, None, None).await?;
                    full_kept(&store, &session, reader, &a.want, a.limit, a.days).await
                };
                match again.await {
                    Ok(_) => made += 1,
                    Err(e) => {
                        eprintln!("lessons of {ns} not worked out again after a change: {e:#}")
                    }
                }
            }
            eprintln!(
                "lessons of {ns} worked out again after a change: {made} of {} asked lately, in {} ms",
                asked.len(),
                started.elapsed().as_millis()
            );
        }
    }
}

/// How many people's lessons [`full`] reads at once.
const PEOPLE_PARALLEL: usize = 8;

/// Every lesson `reader` reads of `want`, each with its trails of the runs and sessions asked at `since` (µs) or
/// later, as [`Full`] holds them. The sessions log and each person's lessons, and the team's lessons with their
/// evidence, are read side by side: neither waits for the other.
async fn full(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    want: &Want,
    limit: usize,
    since: i64,
) -> Result<Full> {
    let me = norm_id(reader.who.user());
    let scope = session.scope();
    let build_started = std::time::Instant::now();
    // The sessions log, then each person's map and notes, [`PEOPLE_PARALLEL`] people at a time: an admin reads
    // everyone's, and one after another they took seconds on a server that hadn't kept the answer yet.
    let me_ = me.as_str();
    let people_read = async {
        let log = crate::sessions::list(store, scope).await?;
        crate::phases::mark("lessons sessions");
        let log_took = build_started.elapsed();
        let people = people_of(&log, me_, reader.every_session, want);
        let each = futures::stream::iter(people.iter().cloned())
            .map(|owner: String| async move {
                // A person's own lessons are written for them alone: read as them (an admin reads them as `notes/`
                // does).
                let as_owner = Principal::from_parts(owner.clone(), vec![]);
                let who = if owner == me_ { reader.who } else { &as_owner };
                let started = std::time::Instant::now();
                let (listed, assigned, times) =
                    crate::advice::listed_assigned(session, store, who, &Space::mine(&owner))
                        .await?;
                Ok::<_, anyhow::Error>((owner, listed, assigned, times, started.elapsed()))
            })
            .buffered(PEOPLE_PARALLEL)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        Ok::<_, anyhow::Error>((log, log_took, people.len(), each, build_started.elapsed()))
    };
    // The team's lessons, with the evidence that ratifies them: none where the team's aren't read.
    let team_read = async {
        if !want.team() {
            return Ok(None);
        }
        let team = Space::team();
        let started = std::time::Instant::now();
        let (((listed, assigned, times), map_took), (bar, bar_took), (tallies, tallies_took)) = tokio::try_join!(
            timed(crate::advice::listed_assigned(
                session, store, reader.who, &team
            )),
            timed(crate::sessions::evidence_bar(store, scope)),
            timed(crate::sessions::evidence(store, scope)),
        )?;
        let line = format!(
            "team in {} ms (map {} ms, notes {} ms for {}, merged notes {} ms for {}, curation {} ms, all of it {} ms; \
             evidence bar {} ms, tallies {} ms)",
            started.elapsed().as_millis(),
            times.map.as_millis(),
            times.notes.as_millis(),
            times.notes_read,
            times.merged.as_millis(),
            times.merged_read,
            times.withheld.as_millis(),
            map_took.as_millis(),
            bar_took.as_millis(),
            tallies_took.as_millis(),
        );
        Ok::<_, anyhow::Error>(Some((listed, assigned, bar, tallies, line)))
    };
    let (people_read, team_read) = tokio::join!(people_read, team_read);
    let (log, log_took, people, each, people_took) = people_read?;
    let team_read = team_read?;
    let read_took = build_started.elapsed();
    // One synchronous pass over every lesson and the sessions it was served in: off the async worker.
    let (owners, out, read, team_line) = crate::running::cpu(true, || {
        let trails = Trails::of(&log);
        let mut out: Vec<Value> = vec![];
        let mut owners: BTreeSet<String> = BTreeSet::new();
        let mut read = PeopleRead::default();
        for (owner, listed, assigned, times, took) in each {
            read.add(&owner, times, took);
            let runs = runs_of(&assigned);
            for l in listed.iter().filter(|l| want.holds(l)) {
                if let Some(v) = lesson(l, Some(&owner), &runs, &trails, &me, reader, limit, since)
                {
                    owners.insert(owner.clone());
                    out.push(v);
                }
            }
        }
        let team_line = team_read.as_ref().map(|t| t.4.clone());
        if let Some((listed, assigned, bar, tallies, _)) = team_read {
            let runs = runs_of(&assigned);
            for l in listed.iter().filter(|l| want.holds(l)) {
                if let Some(mut v) = lesson(l, None, &runs, &trails, &me, reader, limit, since) {
                    // Ratified: by an admin, or backed by outcomes or people and past the evidence bar. Every
                    // lesson listed here is served either way.
                    let earned = tallies
                        .get(&l.key)
                        .cloned()
                        .unwrap_or_default()
                        .ratified(bar);
                    let ratified =
                        crate::advice::team_ratified(l.approved, l.needs_backing.is_some(), earned);
                    v["ratified"] = json!(ratified);
                    // The team's tallies are everyone's sessions: a reader who doesn't read everyone's is told only
                    // whether it's ratified, and counts their own (`served_in`).
                    if let Some(t) = tallies.get(&l.key).filter(|_| reader.every_session) {
                        let mut e = json!(t);
                        e["ratified"] = json!(ratified);
                        v["evidence"] = e;
                    } else if tallies.contains_key(&l.key) {
                        v["evidence"] = json!({"ratified": ratified});
                    }
                    out.push(v);
                }
            }
        }
        let mut out: Vec<Lesson> = out.into_iter().map(Lesson::of).collect::<Result<_>>()?;
        out.sort_by_key(order);
        Ok::<_, anyhow::Error>((owners, out, read, team_line))
    })?;
    let took = build_started.elapsed();
    if took >= SLOW_BUILD {
        eprintln!(
            "slow lessons build: {} in {} ms (read in {} ms, {} lessons with their trails in {} ms): sessions log in {} ms, \
             {}; {}",
            scope.namespace(),
            took.as_millis(),
            read_took.as_millis(),
            out.len(),
            (took - read_took).as_millis(),
            log_took.as_millis(),
            read.line(people, people_took),
            team_line.as_deref().unwrap_or("no team")
        );
    }
    Ok(Full {
        lessons: out,
        owners,
    })
}

/// The sessions log as the lessons' trails read it: each entry by its id, and the sessions each note was served or
/// recalled in (a session's that ran no automation), in the log's order. Made once for every lesson: each lesson
/// looking through the whole log for its sessions took seconds over an org's.
struct Trails<'a> {
    by_id: BTreeMap<&'a str, &'a Logged>,
    served: std::collections::HashMap<&'a str, Vec<&'a Logged>>,
    /// What each session's verdicts say, by the entry's address in the log ([`Trails::went`]).
    went: std::cell::RefCell<std::collections::HashMap<usize, std::rc::Rc<Went>>>,
}

/// What the lessons read of a session's verdicts.
struct Went {
    /// How it went, and who said so ([`session_outcome`]).
    outcome: (&'static str, &'static str),
    /// What the judge said of each note.
    notes: std::collections::HashMap<String, Said>,
    /// Its requests the person's next message graded: each one's offset, and whether it was accepted.
    graded: std::collections::HashMap<usize, bool>,
}

/// What the judge said of one note in a session.
#[derive(Default)]
struct Said {
    applied: Option<bool>,
    helped: Option<bool>,
    why: Option<String>,
    /// The items of the note it credited, where the note helped.
    items: Vec<String>,
}

impl Went {
    fn of(l: &Logged) -> Went {
        let verdicts = l
            .session
            .as_ref()
            .and_then(|s| s.verdicts.as_deref())
            .and_then(|v| serde_json::from_str::<Value>(v).ok());
        let mut graded = std::collections::HashMap::new();
        for (from, _, ok) in verdicts
            .as_ref()
            .and_then(crate::sessions::graded_in)
            .map_or(vec![], |(_, g)| g)
        {
            graded.entry(from).or_insert(ok);
        }
        let said = |n: &Value| Said {
            applied: n["applied"].as_bool(),
            helped: n["helped"].as_bool(),
            why: n["why"].as_str().map(String::from),
            items: n["items"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, v)| v.as_str().or_else(|| v["verdict"].as_str()) == Some("helped"))
                .map(|(id, _)| id.clone())
                .collect(),
        };
        Went {
            outcome: session_outcome(l, verdicts.as_ref()),
            notes: verdicts
                .as_ref()
                .and_then(|v| v["notes"].as_object())
                .into_iter()
                .flatten()
                .map(|(k, n)| (k.clone(), said(n)))
                .collect(),
            graded,
        }
    }
}

impl<'a> Trails<'a> {
    fn of(log: &'a [Arc<Logged>]) -> Trails<'a> {
        let by_id = log
            .iter()
            .map(|l| &**l)
            .map(|l| (l.answer_id.as_str(), l))
            .collect();
        let mut served: std::collections::HashMap<&str, Vec<&Logged>> = Default::default();
        for x in log {
            let Some(s) = x.session.as_ref() else {
                continue;
            };
            if crate::sessions::automated(x) {
                continue;
            }
            let mut keys: BTreeSet<&str> = crate::advice_lookups::recalled(s);
            keys.extend(s.served.iter().map(String::as_str));
            for k in keys {
                served.entry(k).or_default().push(x);
            }
        }
        Trails {
            by_id,
            served,
            went: Default::default(),
        }
    }

    /// What the verdicts of `l`, an entry of this log, say: read once however many lessons it was served, not once a
    /// lesson and once a run of each.
    fn went(&self, l: &Logged) -> std::rc::Rc<Went> {
        self.went
            .borrow_mut()
            .entry(std::ptr::from_ref(l) as usize)
            .or_insert_with(|| std::rc::Rc::new(Went::of(l)))
            .clone()
    }
}

/// A map's assignments (run to situation) by situation: the runs each was learned from, in the map's order.
fn runs_of(assigned: &BTreeMap<String, String>) -> BTreeMap<&str, Vec<&str>> {
    let mut runs: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (run, k) in assigned {
        runs.entry(k.as_str()).or_default().push(run.as_str());
    }
    runs
}

/// A build of the lessons this long says where its time went.
const SLOW_BUILD: std::time::Duration = std::time::Duration::from_secs(1);

/// `f`, and how long it took.
async fn timed<T>(
    f: impl std::future::Future<Output = Result<T>>,
) -> Result<(T, std::time::Duration)> {
    let started = std::time::Instant::now();
    let v = f.await?;
    Ok((v, started.elapsed()))
}

/// What reading each person's lessons took, summed over them, and the slowest person.
#[derive(Default)]
struct PeopleRead {
    times: crate::advice::ListedTimes,
    slowest: Option<(String, std::time::Duration)>,
}

impl PeopleRead {
    fn add(&mut self, owner: &str, t: crate::advice::ListedTimes, took: std::time::Duration) {
        self.times.map += t.map;
        self.times.withheld += t.withheld;
        self.times.notes += t.notes;
        self.times.notes_read += t.notes_read;
        self.times.merged += t.merged;
        self.times.merged_read += t.merged_read;
        if self.slowest.as_ref().is_none_or(|(_, s)| took > *s) {
            self.slowest = Some((owner.to_string(), took));
        }
    }

    fn line(&self, people: usize, took: std::time::Duration) -> String {
        let t = &self.times;
        format!(
            "{people} people in {} ms, {PEOPLE_PARALLEL} at a time (summed over them: maps {} ms, notes {} ms for {}, \
             merged notes {} ms for {}, curation {} ms; slowest {} ms)",
            took.as_millis(),
            t.map.as_millis(),
            t.notes.as_millis(),
            t.notes_read,
            t.merged.as_millis(),
            t.merged_read,
            t.withheld.as_millis(),
            self.slowest.as_ref().map_or(0, |(_, d)| d.as_millis()),
        )
    }
}

/// Whose own lessons a reader reads: their own, or for a reader of everyone's, everyone who ran or asked something
/// here; only `person`'s where one is named; none for the team's (`space` `team`). The same as `advice_usage` reads
/// them (`as_usage`): a reader of everyone's who names no one reads every person's own.
fn people_of(log: &[Arc<Logged>], me: &str, every_session: bool, want: &Want) -> BTreeSet<String> {
    let person = want.person.as_deref();
    let mut people: BTreeSet<String> = BTreeSet::new();
    if want.space != "team" {
        people.insert(me.to_string());
        // An import source ([`crate::runs::import`]) is no one: it has no lessons of its own.
        if every_session {
            people.extend(
                log.iter()
                    .filter(|l| !crate::runs::is_import(&l.asker))
                    .map(|l| norm_id(l.asker.trim())),
            );
        }
        if let Some(p) = person {
            people.retain(|u| u == p);
            people.insert(p.to_string());
        }
        people.retain(|u| !u.is_empty());
    }
    people
}

/// The lessons a reader reads, as (whose: none for the team's, key, when its note was written), kept by memory state
/// ([`crate::kept_answers`]) for `"count": true`: reading them reads every person's advice map and notes.
type Noted = Vec<(Option<String>, String, i64)>;

static NOTED: std::sync::LazyLock<crate::kept_answers::Kept<Noted>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::summary(500)
            .however_old()
            .sized("lessons counted", |n| {
                n.capacity() * std::mem::size_of::<(Option<String>, String, i64)>()
                    + n.iter()
                        .map(|(a, b, _)| a.as_ref().map_or(0, String::capacity) + b.capacity())
                        .sum::<usize>()
            })
    });

/// `"count": true`: how many lessons there are, of `only` and learned at `since` or later, and whose.
async fn count(
    store: &Store,
    session: &Session,
    reader: Reader<'_>,
    want: &Want,
    only: Option<&str>,
    since: Option<i64>,
) -> Result<Value> {
    // Kept only for main as it is now: a read of a branch or of a past state reads them itself. The request pinned
    // its state before the scope's loss count could be read ([`crate::kept_answers::Mark`]): kept only when, read
    // after it, main's state is still the one pinned.
    let at = match session.on_main_now() {
        true => {
            let mark = crate::kept_answers::Mark::read(store, session.scope()).await?;
            let now = store
                .lagging_visibility(session.scope(), crate::MAIN)
                .await?;
            std::ptr::eq(session.vis(), &*now).then(|| crate::kept_answers::At::of(mark, &now))
        }
        false => None,
    };
    crate::phases::mark("lessons pinned");
    let noted = match at {
        Some(at) => {
            let key = format!(
                "{}\n{}\n{}",
                crate::kept_answers::reader_key(reader.who),
                reader.every_session,
                want.key()
            );
            let (store, session2, who, every, want2) = (
                store.clone(),
                session.clone(),
                reader.who.clone(),
                reader.every_session,
                Want {
                    space: want.space.clone(),
                    person: want.person.clone(),
                    as_usage: want.as_usage,
                },
            );
            NOTED
                .get(
                    &session.scope().namespace(),
                    &key,
                    at,
                    true,
                    || async move { noted(&store, &session2, &who, every, &want2).await },
                )
                .await?
        }
        None => std::sync::Arc::new(
            noted(store, session, reader.who, reader.every_session, want).await?,
        ),
    };
    let mut owners: BTreeSet<&str> = BTreeSet::new();
    let mut counts = 0;
    for (owner, _, _) in noted
        .iter()
        .filter(|(_, k, at)| since.is_none_or(|t| *at >= t) && only.is_none_or(|o| k == o))
    {
        counts += 1;
        if let Some(o) = owner {
            owners.insert(o);
        }
    }
    if only.is_some() && counts == 0 {
        return Err(crate::browse::NotFound.into());
    }
    Ok(json!({
        "reader": {"user": reader.who.user(), "everyone": reader.every_session},
        "people": owners,
        "count": counts,
        "lessons": [],
    }))
}

/// Every lesson `who` reads that has a note: each person's own ([`people_of`]), then the team's.
async fn noted(
    store: &Store,
    session: &Session,
    who: &Principal,
    every_session: bool,
    want: &Want,
) -> Result<Noted> {
    let me = norm_id(who.user());
    let log = crate::sessions::list(store, session.scope()).await?;
    let mut out = vec![];
    for owner in people_of(&log, &me, every_session, want) {
        // A person's own lessons are written for them alone: read as them (an admin reads them as `notes/` does).
        let as_owner = Principal::from_parts(owner.clone(), vec![]);
        let reading = if owner == me { who } else { &as_owner };
        for l in crate::advice::listed(session, store, reading, &Space::mine(&owner)).await? {
            if !want.holds(&l) {
                continue;
            }
            if let Some((_, at, _)) = l.note {
                out.push((Some(owner.clone()), l.key, at));
            }
        }
    }
    if want.team() {
        for l in crate::advice::listed(session, store, who, &Space::team()).await? {
            if !want.holds(&l) {
                continue;
            }
            if let Some((_, at, _)) = l.note {
                out.push((None, l.key, at));
            }
        }
    }
    Ok(out)
}

/// One lesson with its trail, as the caller may read it; none for a situation with no note (procedures only).
#[allow(clippy::too_many_arguments)]
fn lesson(
    l: &Listed,
    owner: Option<&String>,
    runs: &BTreeMap<&str, Vec<&str>>,
    trails: &Trails<'_>,
    me: &str,
    reader: Reader<'_>,
    limit: usize,
    since: i64,
) -> Option<Value> {
    let (note_id, at, text) = l.note.as_ref()?;
    let untagged = l
        .key
        .strip_prefix(crate::advice::MINE_KEY)
        .unwrap_or(&l.key);
    // Whose entries the caller reads in full: their own, or everyone's for a reader of everyone's.
    let readable = |asker: &str| reader.every_session || norm_id(asker.trim()) == me;

    // Learned from: each run or session the situation's runs came from (a session's graded requests are runs of
    // it, `<session>#<offset>`), with how its runs went. Every one of them, whatever the window: the note was learned
    // from them all, and a note rewritten today from runs of last month would read as learned from none.
    let by_id = &trails.by_id;
    let mut sources: BTreeMap<&str, (Vec<Option<bool>>, Vec<&'static str>)> = BTreeMap::new();
    for run in runs.get(untagged).into_iter().flatten().copied() {
        let (id, at) = match run.split_once('#') {
            Some((id, at)) => (id, at.parse::<usize>().ok()),
            None => (run, None),
        };
        let e = sources.entry(id).or_default();
        let (right, by) = by_id
            .get(id)
            .map_or((None, "unknown"), |l| run_outcome(l, at, trails));
        e.0.push(right);
        e.1.push(by);
    }
    let (mut runs, mut right, mut wrong, mut hidden) = (0, 0, 0, 0);
    let mut learners: BTreeSet<String> = BTreeSet::new();
    // Runs imported as the org's (`crate::runs::import`), by their import source: counted apart from people.
    let (mut imported, mut imports) = (0, BTreeSet::new());
    let mut learned: Vec<Value> = vec![];
    for (id, (outcomes, by)) in &sources {
        runs += outcomes.len();
        let (r, w) = (
            outcomes.iter().filter(|o| **o == Some(true)).count(),
            outcomes.iter().filter(|o| **o == Some(false)).count(),
        );
        right += r;
        wrong += w;
        let l = by_id.get(id);
        match l {
            Some(l) if crate::runs::is_import(&l.asker) => {
                imported += outcomes.len();
                imports.insert(l.asker.trim().to_string());
            }
            Some(l) => {
                learners.insert(norm_id(l.asker.trim()));
            }
            None => {}
        }
        match l {
            Some(l) if readable(&l.asker) => learned.push(json!({
                "id": id,
                "kind": if l.session.is_some() { "session" } else { "run" },
                "user": l.asker,
                "question": cut(&l.question),
                "at": l.asked_at,
                "runs": outcomes.len(), "right": r, "wrong": w,
                "outcome": if w > 0 { "wrong" } else if r > 0 { "right" } else { "unclear" },
                "by": by.iter().find(|b| **b != "unknown").copied().unwrap_or("unknown"),
            })),
            _ => hidden += 1,
        }
    }
    learned.sort_by_key(|e| std::cmp::Reverse(e["at"].as_i64()));
    let more = learned.len().saturating_sub(limit);
    learned.truncate(limit);

    // Served in: the sessions it was handed in (a person's own lesson, only theirs), newest first.
    let (mut sessions, mut helped, mut good, mut bad_) = (0, 0, 0, 0);
    // Other people's sessions aren't counted for a reader who can't read them (above), so none are hidden.
    let served_hidden = 0;
    // How the judge read the lesson in the sessions it didn't help: applied, but the agent would have done the same
    // without it (`redundant`), or never applied, its situation not the session's (`not_applied`). The rest of
    // `sessions` the judge hasn't read yet. `items_helped`: of the sessions it helped, how many credited each of its
    // items (by the id the note's text marks it with, `<!--i:<id>-->`).
    let (mut redundant, mut not_applied) = (0, 0);
    let mut items_helped: BTreeMap<String, usize> = BTreeMap::new();
    // The newest session it helped that the reader may read and the judge said why: the list's one line of proof.
    let mut example: Option<(i64, Value)> = None;
    let mut servees: BTreeSet<String> = BTreeSet::new();
    let mut served = vec![];
    for x in trails
        .served
        .get(l.key.as_str())
        .into_iter()
        .flatten()
        .copied()
    {
        let Some(s) = x.session.as_ref() else {
            continue;
        };
        if x.asked_at < since || owner.is_some_and(|o| norm_id(x.asker.trim()) != *o) {
            continue;
        }
        // A reader who doesn't read everyone's counts only their own sessions: what it was served in, helped and how
        // those went are theirs alone, not the team's (an org's admins count everyone's).
        if !readable(&x.asker) {
            continue;
        }
        sessions += 1;
        servees.insert(norm_id(x.asker.trim()));
        let went = trails.went(x);
        let n = went.notes.get(&l.key);
        let did_help = n.and_then(|n| n.helped);
        let applied = n.and_then(|n| n.applied);
        match (did_help, applied) {
            (Some(true), _) => {
                helped += 1;
                for id in n.into_iter().flat_map(|n| &n.items) {
                    *items_helped.entry(id.clone()).or_default() += 1;
                }
            }
            (_, Some(false)) => not_applied += 1,
            (Some(false), Some(true)) => redundant += 1,
            _ => {}
        }
        match went.outcome.0 {
            "good" => good += 1,
            "bad" => bad_ += 1,
            _ => {}
        }
        // Where in the session it was handed: the first lookup that routed it there, else the first that only passed
        // on its learned preferences (`recalled`: handed with a session's first ask, not routed to its task, so the
        // trail says so rather than calling the lesson served).
        let handed = |routed: bool| {
            s.lookups.iter().find(|k| {
                crate::advice_lookups::outcome::served(&k.outcome)
                    && (k.outcome == crate::advice_lookups::outcome::RECALLED) != routed
                    && (k.key.as_deref() == Some(&l.key) || k.beside.as_deref() == Some(&l.key))
            })
        };
        let routed = handed(true);
        let first = routed.or_else(|| handed(false));
        if let (Some(true), Some(why)) = (did_help, n.and_then(|n| n.why.as_deref()))
            && example.as_ref().is_none_or(|(at, _)| x.asked_at > *at)
        {
            example = Some((x.asked_at, json!({"id": x.answer_id, "why": why})));
        }
        served.push((
            first.map_or(x.asked_at, |k| k.at),
            x,
            first,
            routed.is_some(),
        ));
    }
    served.sort_by_key(|(at, ..)| std::cmp::Reverse(*at));
    let served_more = served.len().saturating_sub(limit);
    served.truncate(limit);
    // Only the entries shown are made: a note served in thousands of sessions shows a few.
    let served: Vec<Value> = served
        .into_iter()
        .filter_map(|(at, x, first, routed)| {
            let s = x.session.as_ref()?;
            let went = trails.went(x);
            let n = went.notes.get(&l.key);
            let prs: Vec<Value> = s
                .prs
                .iter()
                .map(|p| {
                    json!({"repo": p.repo, "host": p.host, "number": p.number,
                           "state": p.events.last().map(|e| e.kind.as_str()).unwrap_or("open")})
                })
                .collect();
            Some(json!({
                "id": x.answer_id,
                "user": x.asker,
                "question": cut(&x.question),
                "at": at,
                "moment": first.map(|k| k.moment.as_str()),
                "recalled": first.is_some() && !routed,
                "harness": s.harness,
                "applied": n.and_then(|n| n.applied),
                "helped": n.and_then(|n| n.helped),
                // What the judge said the lesson did or didn't do in this session, in a sentence.
                "why": n.and_then(|n| n.why.as_deref()),
                "outcome": went.outcome.0,
                "by": went.outcome.1,
                "reward": x.reward,
                "prs": prs,
                "ended_at": s.ended_at,
            }))
        })
        .collect();

    let today = chrono::Utc::now().date_naive();
    let readable_text = crate::advice::served_text(text, today);
    // The note's heading names it (`# Advice: <the situation, in plain words>`); the rest is what is served.
    let (title, body) = match readable_text.trim_start().split_once('\n') {
        Some((h, rest)) if h.starts_with("# ") => (
            h.trim_start_matches('#')
                .trim()
                .trim_start_matches("Advice:")
                .trim()
                .to_string(),
            rest.trim().to_string(),
        ),
        _ => (String::new(), readable_text.trim().to_string()),
    };
    let status = if l.held {
        "held"
    } else if l.withheld.is_some() {
        "withheld"
    } else if l.conversation {
        "not served"
    } else {
        "served"
    };
    let mut v = json!({
        "key": l.key,
        "space": if owner.is_some() { "mine" } else { "team" },
        "owner": owner,
        "category": l.category,
        "situation": l.situation,
        "when": l.when,
        // A heading that names nothing (`# Advice`) leaves the situation's own name.
        "title": if title.is_empty() || title.eq_ignore_ascii_case("advice") {
            l.situation.replace('-', " ")
        } else {
            title
        },
        "lesson": body,
        "note_id": note_id,
        "learned_at": at,
        "status": status,
        "learned_from": {
            "runs": runs, "right": right, "wrong": wrong, "people": learners.len(),
            "imported": imported, "imports": imports,
            "trail": null, "more": more, "hidden": hidden,
        },
        "served_in": {
            "sessions": sessions, "people": servees.len(), "helped": helped, "good": good, "bad": bad_,
            "redundant": redundant, "not_applied": not_applied, "items_helped": items_helped,
            "example": example.map(|(_, e)| e),
            "trail": null, "more": served_more, "hidden": served_hidden,
        },
    });
    // Moved in: `json!` copies what it is given.
    v["learned_from"]["trail"] = Value::Array(learned);
    v["served_in"]["trail"] = Value::Array(served);
    // Why outcomes or people don't back it yet, so it isn't ratified: served all the same.
    if let Some(why) = &l.needs_backing {
        v["needs_backing"] = json!(why);
    }
    // A note an org admin wrote rather than one learned from runs: where they said it came from.
    if let Some((label, at)) = &l.admin {
        v["written_by"] = json!({"admin": true, "label": label, "at": at});
    }
    // A note a repository seeded from its documents rather than one learned from runs: which repository.
    if let Some(repo) = &l.seeded {
        v["seeded_from"] = json!({"repo": repo});
    }
    // What last wrote the note, beside its date (`learned_at`, that write's version).
    if let Some(w) = &l.wrote {
        v["wrote"] = json!({"by": w.by, "at": w.at, "runs": w.runs});
    }
    // What people did to it by hand: who edited, restored, shared or removed it, when, and why.
    if !l.edits.is_empty() {
        v["edits"] = json!(l.edits);
    }
    if l.held {
        v["held"] = json!(true);
    }
    Some(v)
}

/// How one run of a lesson went: right (`Some(true)`), wrong, or not known, and who said so. `at` is the offset of a
/// session's graded request, graded by the person's next message.
fn run_outcome(l: &Logged, at: Option<usize>, trails: &Trails<'_>) -> (Option<bool>, &'static str) {
    if let Some(at) = at {
        return (trails.went(l).graded.get(&at).copied(), "person");
    }
    if l.session.is_some() {
        let (o, by) = trails.went(l).outcome;
        return (
            match o {
                "good" => Some(true),
                "bad" => Some(false),
                _ => None,
            },
            by,
        );
    }
    match l.reward {
        Some(r) => (Some(r > 0.0), reward_by(l)),
        None => (None, "unknown"),
    }
}

/// How a session went, and who said so, surest first: what came of its PRs, the person (their rating, or how their
/// next messages graded its requests), a reward its agent or the person gave, then the judge's reading. `verdicts` are
/// the session's own, parsed.
pub(crate) fn session_outcome(
    l: &Logged,
    verdicts: Option<&Value>,
) -> (&'static str, &'static str) {
    let s = l.session.as_ref();
    let mark = |ok: bool| if ok { "good" } else { "bad" };
    if let Some((r, _)) = s.and_then(|s| crate::session_prs::outcome(&s.prs, crate::now_micros())) {
        return (mark(r > 0.0), "pr");
    }
    let graded = || verdicts.and_then(crate::sessions::graded_in);
    if let (Some(ok), _) = crate::sessions::settled_with(l, graded) {
        return (mark(ok), "person");
    }
    if let Some(r) = l.reward.filter(|r| *r != 0.0 && reward_by(l) == "reward") {
        return (mark(r > 0.0), "reward");
    }
    match verdicts.and_then(|v| v["outcome"].as_str()) {
        Some("succeeded") => ("good", "judge"),
        Some("failed") => ("bad", "judge"),
        _ if s.is_some_and(|s| s.ended_at.is_none()) => ("open", "none"),
        _ => ("unclear", "none"),
    }
}

/// Who gave a reward: the judge, where its reason says a model read it, else whoever recorded it.
fn reward_by(l: &Logged) -> &'static str {
    match l.reward_reason.as_deref() {
        Some(r) if r.starts_with(crate::qa_log::JUDGED) => "judge",
        _ => "reward",
    }
}

fn cut(s: &str) -> String {
    let s = s.trim();
    let mut out: String = s.chars().take(QUESTION).collect();
    if s.chars().count() > QUESTION {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(by: &str) -> Logged {
        Logged {
            asker: by.to_string(),
            ..Default::default()
        }
    }

    fn want(person: Option<&str>, as_usage: bool) -> Want {
        Want {
            space: "all".into(),
            person: person.map(str::to_string),
            as_usage,
        }
    }

    fn names(s: BTreeSet<String>) -> Vec<String> {
        s.into_iter().collect()
    }

    #[test]
    fn a_reader_of_everyones_reads_every_persons_own_as_the_advice_page_does() {
        let log = [asked("ann@acme.com"), asked("Bob@acme.com ")].map(Arc::new);
        let me = "admin@acme.com";
        // An org's admin or the operator, naming no one: the Advice page lists everyone's, as a bare read does.
        for as_usage in [false, true] {
            assert_eq!(
                names(people_of(&log, me, true, &want(None, as_usage))),
                ["admin@acme.com", "ann@acme.com", "bob@acme.com"],
                "as_usage {as_usage}"
            );
        }
        // Naming someone narrows it to them.
        assert_eq!(
            names(people_of(&log, me, true, &want(Some("ann@acme.com"), true))),
            ["ann@acme.com"]
        );
        // A reader of only their own reads only their own, however they ask.
        assert_eq!(
            names(people_of(&log, me, false, &want(None, true))),
            ["admin@acme.com"]
        );
        // The team's alone reads no one's own.
        let team = Want {
            space: "team".into(),
            person: None,
            as_usage: true,
        };
        assert!(people_of(&log, me, true, &team).is_empty());
    }

    fn note(key: &str) -> Listed {
        Listed {
            key: key.into(),
            category: "code".into(),
            situation: "review a pull request".into(),
            when: String::new(),
            skills: vec![],
            note: Some(("n1".into(), 1, "Read the diff first.".into())),
            runs: 0,
            wrong: 0,
            withheld: None,
            held: false,
            needs_backing: None,
            approved: false,
            conversation: false,
            merged_into: None,
            admin: None,
            seeded: None,
            wrote: None,
            edits: vec![],
        }
    }

    fn served(id: &str, by: &str, key: &str, helped: bool) -> Logged {
        let verdicts = json!({"notes": {key: {"helped": helped, "applied": true}}}).to_string();
        Logged {
            answer_id: id.into(),
            asker: by.into(),
            asked_at: 10,
            kind: Some("session".into()),
            session: Some(crate::qa_log::SessionPart {
                served: Arc::new(vec![key.into()]),
                verdicts: Some(verdicts.into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_member_counts_only_their_own_sessions_and_an_admin_everyones() {
        let key = "code/review-a-pull-request";
        let log = [
            served("s1", "ann@acme.com", key, true),
            served("s2", "bob@acme.com", key, true),
            served("s3", "bob@acme.com", key, false),
        ]
        .map(Arc::new);
        let trails = Trails::of(&log);
        let runs = BTreeMap::new();
        let read = |user: &str, every_session: bool| {
            let who = Principal::new(user, &[]);
            let reader = Reader {
                who: &who,
                every_session,
                teams: &[],
            };
            lesson(&note(key), None, &runs, &trails, user, reader, 12, 0).unwrap()["served_in"]
                .clone()
        };
        // Ann, a member: her one session, which it helped; Bob's aren't counted, not even as hidden.
        let ann = read("ann@acme.com", false);
        assert_eq!(
            (
                ann["sessions"].as_u64(),
                ann["helped"].as_u64(),
                ann["people"].as_u64(),
                ann["hidden"].as_u64()
            ),
            (Some(1), Some(1), Some(1), Some(0))
        );
        assert_eq!(ann["trail"].as_array().map(Vec::len), Some(1));
        // An org's admin: every one of them.
        let admin = read("admin@acme.com", true);
        assert_eq!(
            (
                admin["sessions"].as_u64(),
                admin["helped"].as_u64(),
                admin["people"].as_u64()
            ),
            (Some(3), Some(2), Some(2))
        );
    }
}
