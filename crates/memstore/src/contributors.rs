//! Who taught the team's advice that helped other people: `/admin {op: "contributors", days?}`, Studio's Overview of
//! Traces, for an org's admins (and the operator) where the org shows its people's activity, as the advice trail.
//!
//! - **Taught.** A team note is learned from runs (`<session>#<offset>`, [`crate::advice::team_note_runs`]). Each
//!   person whose sessions it was learned from taught it, by their share of its sessions: the sessions that went
//!   right and those that went wrong alike. An imported run ([`crate::runs::is_import`]) credits `imported`, never a
//!   person; a run whose session the log no longer holds credits no one and counts in no share.
//! - **Helped.** Over the window, each session a note was served in (a person's: a program's are left out, as the
//!   trail leaves them) is credited to the note's teachers other than that session's own person. A session the
//!   judge found the note helped (`helped`) adds the teacher's share; a session several of their notes helped
//!   counts once, at their largest share. `served` and `reach` count the sessions and the other people their notes
//!   were served to, helped or not; `good` and `bad` how those sessions went ([`crate::sessions::settled`]), for a
//!   hit rate the page shows only past a minimum. `helped_merged` is the helped credit of sessions with a merged PR.
//!   `helped_sessions` counts the sessions they helped at all, whole: what people's credits, split, don't sum to.
//! - **Most helpful sessions** (`top_sessions`): each session notes were learned from, by the later sessions of
//!   other people those notes helped, most first.
//! - Counts alone, and `notes` (how many team notes there are): with no note learned from people yet, the page says
//!   so rather than ranking zeros.
//!
//! - **One person's** (`/browse {op: "taught", days?, wait?, user?}`, [`one`]), a person's Usage page: the reader's own,
//!   so anyone reads what their sessions taught, and with `user`, that person's, for those who read everyone's sessions
//!   ([`crate::browse::Reader::every_session`]). Never another person's name or session: how many of others' sessions
//!   their notes helped, and their own sessions those notes came from. How others' sessions went (`good`, `bad`) is
//!   never told the person themselves: counts over one window less another's would say how one teammate's session went.
//!
//! Kept as `agent_sessions` is ([`crate::kept_answers`]): by the reader, the window, main's state and the answer log.
//!
//! - **Asked not to wait** (`wait: false`, Studio's Overview). A first read nothing is kept for takes seconds (13-27 s
//!   on dev), longer than a console's forward waits under load: such a read is answered the kept answer, or one
//!   worked out within [`AT_ONCE`], else `{"working": true, "days"}` at once while it is worked out on (one at a time,
//!   [`crate::kept_answers::Kept`]), and asked again for it: answered once worked out, while fresh and nothing was
//!   lost or changed since (else read again), and a failure to the ask after it. A read that doesn't say waits for
//!   the answer, as before.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};

use crate::qa_log::Logged;
use crate::{Principal, Scope, Store, now_micros};

/// The days a window may span.
pub const MAX_DAYS: u64 = 365;
/// How many of the most helpful sessions the answer lists.
const TOP_SESSIONS: usize = 20;
/// How many of one person's own sessions [`one`] lists.
const OWN_SESSIONS: usize = 5;
/// The longest title a session carries, in characters.
const TITLE: usize = 200;
/// Who an imported run credits.
pub const IMPORTED: &str = "imported";
const DAY_MICROS: i64 = 86_400_000_000;

/// The answer to `/admin {op: "contributors", days?}` in `scope`, for `who` (an admin the server checked).
pub async fn run(store: &Store, scope: &Scope, who: &Principal, req: &Value) -> Result<Value> {
    let (days, wait) = asked(req)?;
    Ok(match answer(store, scope, who, days, wait, None).await? {
        Some(kept) => {
            let mut v = (*kept).clone();
            if let Some(o) = v.as_object_mut() {
                o.remove(BY_PERSON);
                o.remove(HELPED_BY);
            }
            v
        }
        None => json!({"working": true, "days": days}),
    })
}

/// Where [`work`] holds each person's own most helpful sessions, for [`one`]: never answered as it is.
const BY_PERSON: &str = "by_person";

/// Where [`work`] holds how many later sessions of others each session's notes helped, for [`helped_by`]: never
/// answered as it is.
const HELPED_BY: &str = "helped_by";

/// How many later sessions of other people, over the last `days`, the notes learned from each session helped, by the
/// session's id: those that helped any. For one who reads everyone's sessions (the caller checks), as
/// `agent_sessions` lists them most helpful first.
pub(crate) async fn helped_by(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    days: u64,
) -> Result<BTreeMap<String, i64>> {
    let all = kept(store, scope, who, days, None).await?;
    Ok(all[HELPED_BY]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, n)| Some((id.clone(), n.as_i64()?)))
        .collect())
}

/// The answer to `/browse {op: "taught"}`: the reader's own, or `user`'s for one who reads everyone's sessions
/// (`every`, the server's to say). Only while the org shows its people's activity, as the figures come of others'
/// sessions.
pub async fn one(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    every: bool,
    req: &Value,
) -> Result<Value> {
    let (days, wait) = asked(req)?;
    let me = crate::auth::acl::norm_id(who.user());
    let user = match &req["user"] {
        Value::Null => me.clone(),
        v => crate::auth::acl::norm_id(
            v.as_str()
                .filter(|u| !u.is_empty())
                .ok_or_else(|| crate::browse::bad("user is a person's id"))?,
        ),
    };
    if user != me && !every {
        return Err(crate::browse::bad(
            "you read only what your own sessions taught",
        ));
    }
    let shown = match scope.org_name() {
        Some(org) => store.directory().await?.dir.shows_activity(org),
        None => true,
    };
    if !shown {
        return Err(crate::browse::bad(
            "this org keeps each person's activity to themselves (its activity setting is off)",
        ));
    }
    // One who reads everyone's is answered from the answer kept for them; anyone else's holds their own alone.
    let own = (!every).then_some(me.as_str());
    let Some(kept) = answer(store, scope, who, days, wait, own).await? else {
        return Ok(json!({"working": true, "days": days}));
    };
    Ok(match own {
        Some(_) => (*kept).clone(),
        None => person(&kept, &user, false),
    })
}

/// `user`'s own part of [`work`]'s answer. `own`: they read it themselves.
fn person(all: &Value, user: &str, own: bool) -> Value {
    let row = all["people"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["user"] == user);
    let n = |k: &str| row.map_or(json!(0), |r| r[k].clone());
    let mut v = json!({"days": all["days"], "user": user, "taught": n("taught"),
                       "helped": n("helped_sessions"),
                       "sessions": all[BY_PERSON].get(user).cloned().unwrap_or(json!([]))});
    if !own {
        v["good"] = n("good");
        v["bad"] = n("bad");
    }
    v
}

/// The window and whether to wait, as a request says them.
fn asked(req: &Value) -> Result<(u64, bool)> {
    let days = match &req["days"] {
        Value::Null => 30,
        v => v
            .as_u64()
            .filter(|d| (1..=MAX_DAYS).contains(d))
            .ok_or_else(|| crate::browse::bad("days is a whole number of days, 1 to 365"))?,
    };
    let wait = match &req["wait"] {
        Value::Null => true,
        v => v
            .as_bool()
            .ok_or_else(|| crate::browse::bad("wait is true or false"))?,
    };
    Ok((days, wait))
}

/// The answer kept, or `None` while it is worked out for a read asked not to wait. `own`: the reader's part alone.
async fn answer(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    days: u64,
    wait: bool,
    own: Option<&str>,
) -> Result<Option<Arc<Value>>> {
    match wait {
        true => kept(store, scope, who, days, own).await.map(Some),
        false => at_once(store, scope, who, days, own).await,
    }
}

/// How long a read asked not to wait waits for its answer before it says it is being worked out: a kept one answers
/// within it (0.2 s on dev), as Home's first ask waits.
const AT_ONCE: Duration = Duration::from_secs(1);

/// How long the outcome of a read no one asked for again is held: past it, the next ask starts afresh.
const ASKED_FOR: Duration = Duration::from_secs(600);

/// How long after a read asked not to wait was worked out its answer is answered to the next ask from it (the page
/// asks again every few seconds): older, the next ask reads it through [`kept`] again, which checks it against
/// main's state as it is now.
const HELD_FRESH: Duration = Duration::from_secs(15);

/// A read asked not to wait, still under way or its outcome not yet asked for: when it began, the scope's loss count
/// and [`crate::kept_answers::generation`] then, and its task (its outcome, and when it had it).
struct Asked {
    began: Instant,
    losses: u64,
    generation: u64,
    task: tokio::task::JoinHandle<(Result<Arc<Value>>, Instant)>,
}

impl Asked {
    /// Whether the scope lost nothing and changed nothing here since the read began.
    fn unchanged(&self, ns: &str) -> bool {
        self.losses == crate::losses(ns) && self.generation == crate::kept_answers::generation(ns)
    }
}

/// The reads asked not to wait, by scope, reader and window ([`at_once`]).
static ASKED: LazyLock<Mutex<HashMap<String, Asked>>> = LazyLock::new(Default::default);

/// The answer for a read asked not to wait: [`kept`], on a task of its own, so an ask that stops waiting leaves its
/// state's reads and work under way for the next. `None` while it is: asked again, it is that same read's answer
/// (or failure) once it has one, if it had it within [`HELD_FRESH`] and the scope lost and changed nothing since the
/// read began; else the next ask reads it afresh, its work then waiting for the kept answer's own (never worked
/// out twice at once).
async fn at_once(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    days: u64,
    own: Option<&str>,
) -> Result<Option<Arc<Value>>> {
    let ns = scope.namespace();
    let key = format!(
        "{ns}\n{}\n{days}\n{own:?}",
        crate::kept_answers::reader_key(who)
    );
    let start = || {
        let (losses, generation) = (crate::losses(&ns), crate::kept_answers::generation(&ns));
        let (store, scope, who) = (store.clone(), scope.clone(), who.clone());
        let own = own.map(String::from);
        // As the request's own reads are made: its loads counted as its, served past endings as it is.
        let read = crate::loads::by(
            crate::loads::caller(),
            crate::lagging_past_endings(
                crate::lags_past_endings(),
                crate::phases::carry("", async move {
                    (
                        kept(&store, &scope, &who, days, own.as_deref()).await,
                        Instant::now(),
                    )
                }),
            ),
        );
        Asked {
            began: Instant::now(),
            losses,
            generation,
            task: tokio::spawn(read),
        }
    };
    let found = {
        let mut asked = ASKED.lock().unwrap();
        asked.retain(|_, a| a.began.elapsed() < ASKED_FOR || !a.task.is_finished());
        asked.remove(&key)
    };
    let mut a = match found {
        // Worked out since the last ask: its failure, once; its answer while fresh and nothing changed since.
        Some(mut a) if a.task.is_finished() => match (&mut a.task).await {
            Ok((Err(e), _)) => return Err(e),
            Ok((Ok(v), done)) if done.elapsed() < HELD_FRESH && a.unchanged(&ns) => {
                crate::phases::mark("contributors worked out since the last ask");
                return Ok(Some(v));
            }
            Ok(_) => start(),
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "contributors' read stopped: {}",
                    crate::crash::stopped(e)
                ));
            }
        },
        Some(a) => a,
        None => start(),
    };
    match tokio::time::timeout(AT_ONCE, &mut a.task).await {
        Ok(Ok((Err(e), _))) => Err(e),
        Ok(Ok((Ok(v), _))) if a.unchanged(&ns) => {
            crate::phases::mark("contributors answered");
            Ok(Some(v))
        }
        Ok(Ok(_)) => {
            crate::phases::mark("contributors changed since: asked again");
            Ok(None)
        }
        Ok(Err(e)) => Err(anyhow::anyhow!(
            "contributors' read stopped: {}",
            crate::crash::stopped(e)
        )),
        Err(_) => {
            crate::phases::mark("contributors being worked out: answered working");
            ASKED.lock().unwrap().insert(key, a);
            Ok(None)
        }
    }
}

/// The answers kept ([`kept`]).
static KEPT: std::sync::LazyLock<crate::kept_answers::Kept<Value>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new(16)
            .however_old()
            .sized("contributors", crate::kept_answers::value_bytes)
    });

/// The answers kept for people reading their own alone ([`one`]): apart, so they push out none of the admins', which
/// take as long to work out again.
static OWN: std::sync::LazyLock<crate::kept_answers::Kept<Value>> =
    std::sync::LazyLock::new(|| {
        crate::kept_answers::Kept::new(32)
            .however_old()
            .sized("contributors_own", crate::kept_answers::value_bytes)
    });

/// [`work`], kept by the reader, the window, main's state and the answer log, as `agent_sessions` keeps everyone's:
/// once a session was logged since, the last answer while the next is worked out; never past a loss.
async fn kept(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    days: u64,
    own: Option<&str>,
) -> Result<std::sync::Arc<Value>> {
    let mark = crate::kept_answers::Mark::read(store, scope).await?;
    let now = store.lagging_visibility(scope, crate::MAIN).await?;
    let log = crate::kept_answers::Log::read(store, scope).await?;
    let mut at = crate::kept_answers::At::with_log(mark, &now, log);
    let (held, newest) = crate::sessions::held_mark(store, scope);
    at.heads.push(format!("held sessions {held} {newest}"));
    let at = at.windowed();
    crate::phases::mark("contributors state");
    let key = format!("{}\n{days}", crate::kept_answers::reader_key(who));
    let (store2, scope2, who2) = (store.clone(), scope.clone(), who.clone());
    let user = own.map(String::from);
    let answers = match own {
        Some(_) => &OWN,
        None => &KEPT,
    };
    answers
        .get(&scope.namespace(), &key, at, true, || async move {
            let all = work(&store2, &scope2, &who2, days).await?;
            Ok(match user {
                Some(user) => person(&all, &user, true),
                None => all,
            })
        })
        .await
}

/// Whose a run or session is, as the credit names them.
fn whose(l: &Logged) -> String {
    match crate::runs::is_import(&l.asker) {
        true => IMPORTED.to_string(),
        false => crate::auth::acl::norm_id(&l.asker),
    }
}

/// Whether the judge found note `k` helped in session `l`.
fn helped(l: &Logged, k: &str) -> bool {
    l.session
        .as_ref()
        .and_then(|s| s.verdicts.as_deref())
        .and_then(|v| serde_json::from_str::<Value>(v).ok())
        .and_then(|v| v["notes"][k]["helped"].as_bool())
        == Some(true)
}

/// Whether any PR of session `l` merged.
fn merged(l: &Logged) -> bool {
    l.session.as_ref().is_some_and(|s| {
        s.prs
            .iter()
            .any(|p| p.events.iter().any(|e| e.kind == "merged"))
    })
}

/// What a session is titled: its goal, else its question.
fn title(l: &Logged) -> String {
    let t = l
        .goal
        .as_deref()
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .unwrap_or(l.question.trim());
    let mut out: String = t.chars().take(TITLE).collect();
    if t.chars().count() > TITLE {
        out.push('…');
    }
    out
}

/// One other person's session a teacher's notes were served in.
#[derive(Default)]
struct Credit {
    other: String,
    ok: Option<bool>,
    merged: bool,
    /// The teacher's largest share of a note that helped it; 0 where none did.
    help: f64,
}

#[derive(Default)]
struct Teacher {
    taught: usize,
    ratified: usize,
    sessions: BTreeMap<String, Credit>,
}

/// `x` to two places. A sum of no credits is -0.0 (an empty `f64` sum starts there), which would show as "-0":
/// adding 0.0 makes it 0.
fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0 + 0.0
}

/// The answer (see the module's notes).
async fn work(store: &Store, scope: &Scope, who: &Principal, days: u64) -> Result<Value> {
    // The sessions as they stand, the rows held for the next flush with them, as `agent_sessions` reads them: read
    // once, for the notes' evidence too. Each read of the log waits its turn behind the scope's other reads (a busy
    // team's hooks keep that queue long), so a second read here was a second wait of seconds.
    let log = crate::sessions::list(store, scope).await?;
    crate::phases::mark("contributors sessions listed");
    let notes = crate::advice::team_note_runs(store, scope, who, &log).await?;
    crate::phases::mark("contributors notes read");
    let by_id: BTreeMap<&str, &Logged> = log.iter().map(|l| (l.answer_id.as_str(), &**l)).collect();
    let since = now_micros() - days as i64 * DAY_MICROS;

    // Each note's teachers and their shares, and the sessions each note was learned from.
    let mut teachers: BTreeMap<String, Teacher> = BTreeMap::new();
    let mut shares: BTreeMap<&str, Vec<(String, f64)>> = BTreeMap::new();
    let mut learned: BTreeMap<&str, Vec<&Logged>> = BTreeMap::new();
    let mut from_people = 0usize;
    for n in notes.iter().flatten() {
        let sessions: BTreeSet<&str> = n
            .runs
            .iter()
            .map(|r| r.split('#').next().unwrap_or(r))
            .filter(|id| by_id.contains_key(id))
            .collect();
        if sessions.is_empty() {
            continue;
        }
        let mut per: BTreeMap<String, usize> = BTreeMap::new();
        for id in &sessions {
            let l = by_id[id];
            *per.entry(whose(l)).or_default() += 1;
            learned.entry(n.key.as_str()).or_default().push(l);
        }
        from_people += per.keys().any(|p| p != IMPORTED) as usize;
        let total = sessions.len() as f64;
        let list: Vec<(String, f64)> = per
            .into_iter()
            .map(|(p, c)| (p, c as f64 / total))
            .collect();
        for (p, _) in &list {
            let t = teachers.entry(p.clone()).or_default();
            t.taught += 1;
            t.ratified += n.ratified as usize;
        }
        shares.insert(n.key.as_str(), list);
    }

    // The window's sessions each note was served in, credited to its teachers other than their own person.
    let mut helped_sessions: BTreeSet<&str> = BTreeSet::new();
    let mut served_sessions: BTreeSet<&str> = BTreeSet::new();
    // Each learned-from session's later helped sessions of other people (for `top_sessions`).
    let mut later: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut later_merged: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for l in log.iter().map(|l| &**l) {
        let Some(s) = l
            .session
            .as_ref()
            .filter(|_| !crate::sessions::automated(l) && l.asked_at >= since)
        else {
            continue;
        };
        let mine = whose(l);
        let ok = crate::sessions::settled(l).0;
        let pr = merged(l);
        for k in s.served.iter().filter(|k| !k.starts_with("mine:")) {
            let Some(list) = shares.get(k.as_str()) else {
                continue;
            };
            served_sessions.insert(&l.answer_id);
            let h = helped(l, k);
            for (p, share) in list.iter().filter(|(p, _)| *p != mine) {
                let c = teachers
                    .get_mut(p)
                    .expect("a teacher")
                    .sessions
                    .entry(l.answer_id.clone())
                    .or_insert_with(|| Credit {
                        other: mine.clone(),
                        ok,
                        merged: pr,
                        help: 0.0,
                    });
                if h {
                    c.help = c.help.max(*share);
                }
            }
            if h && list.iter().any(|(p, _)| *p != mine) {
                helped_sessions.insert(&l.answer_id);
                for from in learned.get(k.as_str()).into_iter().flatten() {
                    if from.asked_at < l.asked_at && whose(from) != mine {
                        later
                            .entry(&from.answer_id)
                            .or_default()
                            .insert(&l.answer_id);
                        if pr {
                            later_merged
                                .entry(&from.answer_id)
                                .or_default()
                                .insert(&l.answer_id);
                        }
                    }
                }
            }
        }
    }

    let mut people: Vec<Value> = teachers
        .into_iter()
        .map(|(user, t)| {
            let reach: BTreeSet<&str> = t.sessions.values().map(|c| c.other.as_str()).collect();
            let helped: f64 = t.sessions.values().map(|c| c.help).sum();
            let helped_merged: f64 = t
                .sessions
                .values()
                .filter(|c| c.merged)
                .map(|c| c.help)
                .sum();
            let good = t.sessions.values().filter(|c| c.ok == Some(true)).count();
            let bad = t.sessions.values().filter(|c| c.ok == Some(false)).count();
            json!({"user": user, "imported": user == IMPORTED, "taught": t.taught, "ratified": t.ratified,
                   "served": t.sessions.len(), "helped": round2(helped), "reach": reach.len(),
                   "good": good, "bad": bad, "helped_merged": round2(helped_merged),
                   "helped_sessions": t.sessions.values().filter(|c| c.help > 0.0).count()})
        })
        .collect();
    people.sort_by(|a, b| {
        b["helped"]
            .as_f64()
            .unwrap_or_default()
            .total_cmp(&a["helped"].as_f64().unwrap_or_default())
            .then_with(|| b["taught"].as_u64().cmp(&a["taught"].as_u64()))
    });

    // The sessions notes were learned from, by the later sessions of others their notes helped.
    let mut taught_in: BTreeMap<&str, usize> = BTreeMap::new();
    for list in learned.values() {
        for l in list {
            *taught_in.entry(&l.answer_id).or_default() += 1;
        }
    }
    let mut top: Vec<(&str, usize)> = later.iter().map(|(id, s)| (*id, s.len())).collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let mut by_person: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for (id, n) in &top {
        let l = by_id[id];
        let theirs = by_person.entry(whose(l)).or_default();
        if theirs.len() < OWN_SESSIONS {
            theirs.push(
                json!({"id": id, "title": title(l), "at": l.asked_at, "helped": n,
                               "notes": taught_in.get(id).copied().unwrap_or_default()}),
            );
        }
    }
    let helped_by: BTreeMap<&str, usize> = top.iter().copied().collect();
    let top_sessions: Vec<Value> = top
        .into_iter()
        .take(TOP_SESSIONS)
        .map(|(id, n)| {
            let l = by_id[id];
            json!({"id": id, "thread": l.session.as_ref().and_then(|s| s.thread.clone()),
                   "title": title(l), "user": whose(l), "at": l.asked_at,
                   "notes": taught_in.get(id).copied().unwrap_or_default(), "helped": n,
                   "helped_merged": later_merged.get(id).map_or(0, BTreeSet::len)})
        })
        .collect();

    Ok(json!({
        "days": days,
        "map": notes.is_some(),
        "notes": shares.len(),
        "notes_from_people": from_people,
        "served_sessions": served_sessions.len(),
        "helped_sessions": helped_sessions.len(),
        "people": people,
        "top_sessions": top_sessions,
        (BY_PERSON): by_person,
        (HELPED_BY): helped_by,
    }))
}
