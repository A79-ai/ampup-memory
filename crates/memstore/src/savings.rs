//! About what memory changed for a memory's agents: whether the team's notes made their work go better, and what
//! their sessions cost, with the notes against without them (`/browse {op: "savings"}`, for the memory's admins).
//!
//! The comparison is the holdout's (the scope's `advice_holdout`, else the server's share:
//! [`crate::sessions::advice_holdout_in`]): a share of sessions, picked at random as they open, is served none of the
//! team's notes (a person's own notes, facts and search are served in both arms, so it
//! measures the team's notes, not memory as a whole). Anything else that changes (a model, the work, the people)
//! reaches both arms alike, so what differs between them is the notes, and noise.
//!
//! - **Which sessions.** Those ended in the window and run by a person. Left out, each counted by why and by arm
//!   (`population.left_out`), on what was fixed when the session opened, or kept nothing to measure: an eval's
//!   (`split`), a backfilled past one, a program's (harness marked automated: `claude -p` or an SDK run), one that
//!   kept nothing (discarded, or nothing asked in it: the activity and the judge skip these too), one a harness
//!   opened for itself (a scheduled task, its own requests), one of the accounts set apart from the team's learning
//!   (`advice_learn_exclude`: a shared login, a bot, an eval harness), and one with no transcript kept (nothing it did
//!   can be read: no request graded, no pull request, no usage). Sessions of older arms (`trial`, served advice) are
//!   counted with the advice arm, and how many is said (`itt.arms.pooled_into_advice`).
//! - **Intention to treat (`itt`), the answer.** Every such session by the arm drawn at its start, routed or not.
//!   Primary: the share of graded requests the person corrected (each request graded by the person's next message,
//!   blind to the arm: `corrected / (accepted + go_ahead + corrected)`, summed over sessions). Secondary: sessions
//!   failed by their requests (more corrected than accepted), sessions with any correction, sessions whose pull request
//!   was merged of those that opened one, sessions that opened one, and the median cost and turns of the sessions
//!   priced (with how many were). Each with its n per arm, the people behind it, the difference (advice less holdout)
//!   and a 95% interval from [`ITT_RESAMPLES`] resamples of the people (with replacement, seeded): one person's
//!   sessions aren't independent of each other, so people are what is drawn. None while an arm has fewer than
//!   [`MIN_PEOPLE`] people.
//! - **The handover (`itt.handover`).** The same figures by the handover arm, drawn at a session's start apart from
//!   its advice arm (`handover`, handed its person's recent sessions, against `holdout`, handed none:
//!   [`crate::sessions::Handover`]), over the counted sessions whose start handed or withheld any.
//! - **Routed sessions (`saved`, `quality`), a diagnostic.** Per kind of task (the first team situation a session was
//!   routed: the note it was served or, held out, withheld), the holdout's median cost less the advice's, times the
//!   advice sessions, added over the kinds with a priced session in each arm; and the success rate (by
//!   [`crate::sessions::checked_outcome`]: its PRs, else the person's rating, else their accepted and corrected
//!   requests) weighted the same way. Only sessions something was routed in count, and routing differs by arm, so
//!   this is not the randomized comparison (`routing` says how much each arm was routed). Their range is the 95%
//!   interval over [`RESAMPLES`] resamples of the people, the kinds compared again in each.
//! - **Routed sessions' other figures (`matched`).** Over the same routed sessions, per arm and summed (no kinds,
//!   no interval): the person stepping in as the holdout readout counts it, rules told again after a teammate told
//!   them, what came of their pull requests (merged, kept, review rounds, CI green on the first push), and their
//!   repeated lookups. What the Overview's comparison of team notes against held out shows beside `saved`'s
//!   per-session cost, tokens and turns.
//! - **Their trend (`trend`).** The same routed sessions' figures again, a point a day over a window of
//!   [`DAILY_UP_TO`] days or less, else a point a week (the oldest point takes the days left over), each by when its
//!   session ended: `matched`'s sums per arm, and its median cost, tokens and turns over the kinds `saved` compares.
//!
//! No minimum: a figure counts from its first session in each arm, and the answer says how many there were. Under
//! [`EARLY_BELOW`] holdout sessions its state is `early`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde_json::{Value, json};

use crate::qa_log::Logged;
use crate::{Scope, Store, now_micros};

/// How many resamples of the people the routed diagnostic's range is over.
const RESAMPLES: usize = 1_000;
/// How many resamples of the people the intention-to-treat intervals are over.
const ITT_RESAMPLES: usize = 2_000;
/// Under this many holdout sessions in the counted kinds, a figure is `early`.
const EARLY_BELOW: usize = 10;
/// A window of this many days or fewer has a trend point a day; a longer one, a point a week.
const DAILY_UP_TO: u64 = 7;
const DAY_MICROS: i64 = 86_400_000_000;
/// The fewest people an arm needs before an interval over resampled people is given: with fewer, a resample is a
/// handful of the same people and its spread says little.
const MIN_PEOPLE: usize = 5;
/// The seed of every resample, so the same sessions give the same intervals each time they are read.
const SEED: u64 = 0x05a7_19e5;
/// How a harness opens a task it runs on a schedule, with no person at it.
const SCHEDULED: &str = "<scheduled-task";

/// One session, as the routed comparison reads it.
#[derive(Clone, Copy, Default)]
struct Sess {
    /// Dollars, where its usage was sent and every model in it priced.
    cost: Option<f64>,
    tokens: Option<u64>,
    turns: Option<u64>,
    /// What came of it, by what happened or what its person did; none when neither says.
    ok: Option<bool>,
    /// Whether its person corrected its work, where they accepted or corrected any of it.
    corrected: Option<bool>,
}

/// One person session, as the intention-to-treat comparison reads it.
#[derive(Clone, Copy, Default)]
pub(crate) struct Row {
    /// Its person, as an index into the people counted.
    pub person: usize,
    /// 0 advice (older arms with it), 1 holdout.
    pub arm: usize,
    /// Its requests the person accepted (or said go ahead to), and corrected.
    pub accepted: u32,
    pub corrected: u32,
    /// Whether it opened a pull request, and whether one of its pull requests was merged.
    pub opened_pr: bool,
    pub merged_pr: bool,
    pub cost: Option<f64>,
    pub turns: Option<u64>,
}

/// Each kind's sessions, by arm: `[advice, holdout]`.
type Kinds = BTreeMap<String, [Vec<Sess>; 2]>;

/// Why a session ended in the window isn't counted, in the order they are checked.
const LEFT_OUT: [&str; 7] = [
    "eval",
    "backfilled",
    "program",
    "nothing_kept",
    "harness_own",
    "set_apart_account",
    "no_transcript",
];

/// The answer for `scope`'s sessions ended in the last `days` days.
pub async fn run(store: &Store, scope: &Scope, days: u64) -> Result<Value> {
    let now = now_micros();
    let since = now - days as i64 * DAY_MICROS;
    // The trend's points, newest last: a day each over a short window, else a week (the oldest takes what's left).
    let step = if days <= DAILY_UP_TO { 1 } else { 7 };
    let points = (days / step).max(1) as usize;
    let mut trend: Vec<[Point; 2]> = vec![Default::default(); points];
    let all = crate::sessions::list(store, scope).await?;
    // The holdout shares and the accounts set apart, the scope's own: the server's shares and no account where the
    // directory can't be read (said in the log).
    let (apart, share, handover_share) =
        match crate::people::directory::Directory::load(store).await {
            Ok(d) => (
                d.advice_learn_exclude(scope)
                    .into_iter()
                    .collect::<BTreeSet<String>>(),
                crate::sessions::advice_holdout_in(&d, scope),
                crate::sessions::handover_holdout_in(&d, scope),
            ),
            Err(e) => {
                eprintln!(
                    "savings {scope}: the directory wasn't read, so no account is set apart: {e:#}"
                );
                (BTreeSet::new(), crate::sessions::holdout_share(), 0.0)
            }
        };
    let mut kinds = Kinds::new();
    let (mut sessions, mut with_usage, mut unpriced) = (0usize, 0usize, 0usize);
    let mut arms = [0usize; 2];
    let mut left_out: BTreeMap<&str, [usize; 2]> = BTreeMap::new();
    let mut older: BTreeMap<String, usize> = BTreeMap::new();
    let mut people: HashMap<String, usize> = HashMap::new();
    let mut rows: Vec<Row> = Vec::new();
    // The sessions whose start handed them their person's recent sessions or withheld them, by handover arm.
    let mut handover_rows: Vec<Row> = Vec::new();
    // The routed sessions by person, for the diagnostic's range: (kind, arm, figures).
    let mut routed_by: Vec<Vec<(String, usize, Sess)>> = Vec::new();
    let mut routed = [0usize; 2];
    // Rules told and repeated, by session (an earlier teller may be before the window), and the routed sessions'
    // figures beyond cost and turns, per arm ([`Matched`]).
    let told = crate::repeat_rules::of(&all);
    crate::phases::mark("savings rules told");
    let mut matched = [Matched::default(); 2];
    for l in &all {
        let (arm, kind, s) = match read(l, since, &apart) {
            Read::Out => continue,
            Read::LeftOut(why, arm) => {
                left_out.entry(why).or_default()[arm] += 1;
                continue;
            }
            Read::In(arm, kind, s) => (arm, kind, s),
        };
        let session = l.session.as_ref().expect("read keeps sessions");
        if arm == 0 && session.arm.as_str() != "advice" {
            *older.entry(session.arm.to_string()).or_default() += 1;
        }
        sessions += 1;
        arms[arm] += 1;
        if s.tokens.is_some() {
            with_usage += 1;
            if s.cost.is_none() {
                unpriced += 1;
            }
        }
        let n = people.len();
        let person = *people.entry(l.asker.clone()).or_insert(n);
        if person == routed_by.len() {
            routed_by.push(Vec::new());
        }
        let (accepted, corrected) = requests(l);
        let prs = &session.prs;
        let row = Row {
            person,
            arm,
            accepted,
            corrected,
            opened_pr: prs.iter().any(|p| p.how == "created"),
            merged_pr: prs
                .iter()
                .any(|p| p.events.iter().any(|e| e.kind == "merged")),
            cost: s.cost,
            turns: s.turns,
        };
        rows.push(row);
        if let Some(h) = session
            .handover
            .as_deref()
            .filter(|h| h.handed.is_some() || !h.withheld.is_empty())
        {
            let arm = (h.arm == crate::sessions::HOLDOUT) as usize;
            handover_rows.push(Row { arm, ..row });
        }
        if let Some(k) = kind {
            matched[arm].add(l, &session.prs, told.get(&l.answer_id));
            let ago = (now - session.ended_at.unwrap_or(now)).max(0) / (step as i64 * DAY_MICROS);
            let point = &mut trend[points - 1 - (ago as usize).min(points - 1)][arm];
            point.matched.add(l, &session.prs, told.get(&l.answer_id));
            point.sessions.push((k.clone(), s));
            routed[arm] += 1;
            routed_by[person].push((k.clone(), arm, s));
            kinds.entry(k).or_default()[arm].push(s);
        }
    }
    let people_n = people.len();
    crate::phases::mark("savings sessions read");
    // The resamples are seconds of work on a large org's sessions: off the async workers.
    let figures = tokio::task::spawn_blocking(move || {
        let has_cost = |s: &Sess| s.cost.is_some();
        let has_ok = |s: &Sess| s.ok.is_some();
        let cost = compare(&kinds, has_cost);
        let quality = compare(&kinds, has_ok);
        let saved = (!cost.is_empty()).then(|| {
            let per = |f: &dyn Fn(&Sess) -> Option<f64>| {
                let pooled = |a: usize| median(cost.values().flat_map(|k| k[a].iter().filter_map(f)));
                json!({"advice": pooled(0), "holdout": pooled(1)})
            };
            let figure = |f: &dyn Fn(&Sess) -> Option<f64>| {
                let mid = saved_of(&mut cost.values(), f);
                let range = range_of(&routed_by, has_cost, |k| Some(saved_of(k, f)));
                spread(mid, range)
            };
            json!({
                "compares": "routed_only",
                "cost_usd": figure(&|s| s.cost),
                "tokens": figure(&|s| s.tokens.map(|t| t as f64)),
                "turns": figure(&|s| s.turns.map(|t| t as f64)),
                "per_session": {
                    "cost_usd": per(&|s| s.cost),
                    "tokens": per(&|s| s.tokens.map(|t| t as f64)),
                    "turns": per(&|s| s.turns.map(|t| t as f64)),
                },
                "kinds": counted(&kinds, &cost),
            })
        });
        let quality_answer = (!quality.is_empty()).then(|| {
            let rate = |a: usize, f: &dyn Fn(&Sess) -> Option<bool>| {
                let v: Vec<bool> = quality.values().flat_map(|k| k[a].iter().filter_map(f)).collect();
                (!v.is_empty()).then(|| v.iter().filter(|b| **b).count() as f64 / v.len() as f64)
            };
            let per_win = |a: usize| {
                let (spent, wins) = quality
                    .values()
                    .flat_map(|k| k[a].iter())
                    .filter_map(|s| Some((s.cost?, s.ok?)))
                    .fold((0.0, 0usize), |(c, w), (cost, ok)| (c + cost, w + ok as usize));
                (wins > 0).then(|| spent / wins as f64)
            };
            let n = |a: usize| quality.values().map(|k| k[a].len()).sum::<usize>();
            let diff = success_of(&mut quality.values())
                .map(|mid| spread(mid, range_of(&routed_by, has_ok, success_of)));
            json!({
                "compares": "routed_only",
                "state": state(share, n(1)),
                "with_outcome": {"advice": n(0), "holdout": n(1)},
                "success_rate": {
                    "advice": rate(0, &|s| s.ok),
                    "holdout": rate(1, &|s| s.ok),
                    "diff": diff,
                },
                "corrected_rate": {"advice": rate(0, &|s| s.corrected), "holdout": rate(1, &|s| s.corrected)},
                "cost_per_success_usd": {"advice": per_win(0), "holdout": per_win(1)},
                "kinds": counted(&kinds, &quality),
            })
        });
        // Each trend point's median cost, tokens and turns, over the kinds `saved` compares (as `per_session`).
        let trend: Vec<Value> = trend
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let from = if i == 0 { since } else { now - (points - i) as i64 * step as i64 * DAY_MICROS };
                let to = now - (points - 1 - i) as i64 * step as i64 * DAY_MICROS;
                let arm = |a: &Point| {
                    let per = |f: &dyn Fn(&Sess) -> Option<f64>| {
                        median(a.sessions.iter().filter(|(k, _)| cost.contains_key(k)).filter_map(|(_, s)| f(s)))
                    };
                    let mut v = a.matched.json();
                    v["per_session"] = json!({
                        "cost_usd": per(&|s| s.cost),
                        "tokens": per(&|s| s.tokens.map(|t| t as f64)),
                        "turns": per(&|s| s.turns.map(|t| t as f64)),
                    });
                    v
                };
                json!({"from": from, "to": to, "advice": arm(&p[0]), "holdout": arm(&p[1])})
            })
            .collect();
        let holdout_counted = cost.values().map(|k| k[1].len()).sum::<usize>();
        let cost_empty = cost.is_empty();
        let handover = itt(&handover_rows, people_n, crate::sessions::HANDOVER);
        let handover_held = handover_rows.iter().filter(|r| r.arm == 1).count();
        (
            saved,
            quality_answer,
            holdout_counted,
            cost_empty,
            itt(&rows, people_n, "advice"),
            (handover, handover_held),
            trend,
        )
    })
    .await.map_err(crate::crash::stopped)?;
    crate::phases::mark("savings compared");
    let (
        saved,
        quality_answer,
        holdout_counted,
        cost_empty,
        mut itt,
        (mut handover, handover_held),
        trend,
    ) = figures;
    let ended = sessions + left_out.values().map(|a| a[0] + a[1]).sum::<usize>();
    let left: serde_json::Map<String, Value> = LEFT_OUT
        .iter()
        .map(|why| {
            let a = left_out.get(why).copied().unwrap_or_default();
            (why.to_string(), json!({"advice": a[0], "holdout": a[1]}))
        })
        .collect();
    itt["state"] = json!(state(share, arms[1]));
    itt["arms"]["pooled_into_advice"] = json!(older);
    handover["state"] = json!(state(handover_share, handover_held));
    handover["share"] = json!(handover_share);
    handover["compares"] = json!(
        "the person sessions whose start handed or withheld their recent sessions, by the handover arm"
    );
    itt["handover"] = handover;
    let routing = |a: usize| {
        json!({"sessions": arms[a], "routed": routed[a],
               "share": (arms[a] > 0).then(|| routed[a] as f64 / arms[a] as f64)})
    };
    Ok(json!({
        "days": days,
        "since": since,
        "method": "holdout-v2",
        "priced_as": crate::pricing::priced_as(),
        "state": match (share, arms[1], cost_empty) {
            (s, 0, _) if s <= 0.0 => "off",
            (_, _, true) => "waiting",
            _ => state(share, holdout_counted),
        },
        "coverage": {"sessions": sessions, "with_usage": with_usage, "unpriced": unpriced},
        "matched": {"compares": "routed_only", "advice": matched[0].json(), "holdout": matched[1].json()},
        "trend": {"step_days": step, "points": trend},
        "population": {"ended": ended, "counted": sessions, "left_out": left},
        "holdout": {
            "share": share,
            "sessions": {"advice": arms[0], "holdout": arms[1]},
            "early_below": EARLY_BELOW,
        },
        "itt": itt,
        "routing": {"advice": routing(0), "holdout": routing(1)},
        "saved": saved,
        "quality": quality_answer,
    }))
}

/// `early` under [`EARLY_BELOW`] holdout sessions, else `estimate`; `off` where no session is held out and none was.
fn state(share: f64, holdout: usize) -> &'static str {
    match holdout {
        0 if share <= 0.0 => "off",
        0 => "waiting",
        n if n < EARLY_BELOW => "early",
        _ => "estimate",
    }
}

/// A session's kind of task: the first team situation it was routed, the note it was served or, held out, the one
/// it was withheld. A person's own notes are served in both arms, so they never name it. None where none was routed.
pub(crate) fn kind_of(s: &crate::qa_log::SessionPart) -> Option<&String> {
    let team = |k: &&String| !k.starts_with("mine:");
    match s.arm.as_str() {
        crate::sessions::HOLDOUT => s.withheld.iter().find(team),
        _ => s.served.iter().find(team),
    }
}

/// A routed session's figures beyond cost and turns, summed per arm: the person stepping in
/// ([`crate::agent_sessions::stepped_of`]), the rules told and repeated ([`crate::repeat_rules`]) and what came of
/// its pull requests ([`PrOutcome`]).
#[derive(Default, Clone, Copy)]
struct Matched {
    sessions: u64,
    stepped: crate::agent_sessions::Stepped,
    rules: crate::agent_sessions::Rules,
    prs: PrOutcome,
}

impl Matched {
    fn add(
        &mut self,
        l: &Logged,
        prs: &[crate::session_prs::Pr],
        told: Option<&crate::repeat_rules::Told>,
    ) {
        self.sessions += 1;
        if let Some(x) = crate::agent_sessions::stepped_of(l) {
            self.stepped.add(&x);
        }
        if let Some(t) = told {
            self.rules.told(t);
        }
        self.prs.add(prs);
    }

    fn json(&self) -> Value {
        json!({"sessions": self.sessions, "stepped_in": self.stepped.json(), "rules": self.rules.json(),
               "prs": self.prs.json()})
    }
}

/// One arm's routed sessions at one trend point: their [`Matched`] sums, and each one's kind and figures for the
/// point's medians.
#[derive(Default, Clone)]
struct Point {
    matched: Matched,
    sessions: Vec<(String, Sess)>,
}

/// What came of sessions' pull requests: of the sessions that opened or pushed to one, those whose pull request
/// merged, and of those, the ones never reverted nor found to cause a regression; and of their merged pull requests
/// whose merge said so, the review rounds and whether CI passed on the first push.
#[derive(Default, Clone, Copy)]
struct PrOutcome {
    sessions: u64,
    merged: u64,
    kept: u64,
    reviewed: u64,
    rounds: u64,
    ci: u64,
    green: u64,
}

impl PrOutcome {
    fn add(&mut self, prs: &[crate::session_prs::Pr]) {
        if prs.is_empty() {
            return;
        }
        self.sessions += 1;
        let has = |p: &crate::session_prs::Pr, k: &[&str]| {
            p.events.iter().any(|e| k.contains(&e.kind.as_str()))
        };
        let merged: Vec<_> = prs.iter().filter(|p| has(p, &["merged"])).collect();
        if merged.is_empty() {
            return;
        }
        self.merged += 1;
        self.kept += merged.iter().all(|p| !has(p, &["reverted", "regression"])) as u64;
        for e in merged
            .iter()
            .flat_map(|p| &p.events)
            .filter(|e| e.kind == "merged")
        {
            if let Some(r) = e.review_rounds {
                self.reviewed += 1;
                self.rounds += u64::from(r);
            }
            if let Some(g) = e.ci_first_push {
                self.ci += 1;
                self.green += g as u64;
            }
        }
    }

    fn json(&self) -> Value {
        json!({"sessions": self.sessions, "merged": self.merged, "kept": self.kept,
               "reviewed": self.reviewed, "rounds": self.rounds, "ci": self.ci, "green": self.green})
    }
}

/// What [`read`] made of a session.
enum Read {
    /// Not a session ended in the window.
    Out,
    /// Ended in the window but not counted: why, and its arm.
    LeftOut(&'static str, usize),
    /// Counted: its arm (0 advice, 1 holdout), kind and figures.
    In(usize, Option<String>, Sess),
}

/// `l` as the comparison reads it ([`Read`]): a session ended in the window, counted where a person ran it and it
/// kept something to measure, the accounts of `apart` never.
fn read(l: &Logged, since: i64, apart: &BTreeSet<String>) -> Read {
    let Some(s) = l.session.as_ref() else {
        return Read::Out;
    };
    match s.ended_at {
        Some(ended) if ended >= since => {}
        _ => return Read::Out,
    }
    let arm = match s.arm.as_str() {
        crate::sessions::HOLDOUT => 1,
        _ => 0,
    };
    let question = l.question.trim_start();
    let why = if crate::sessions::split(l).is_some() {
        Some("eval")
    } else if crate::sessions::backfilled(l) {
        Some("backfilled")
    } else if crate::sessions::automated(l) {
        Some("program")
    } else if s.ended().is_some_and(|e| !e.counts()) {
        Some("nothing_kept")
    } else if question.starts_with(SCHEDULED) || crate::sessions::harness_own_request(question) {
        Some("harness_own")
    } else if apart.contains(&crate::auth::acl::norm_id(&l.asker)) || apart.contains(&l.asker) {
        Some("set_apart_account")
    } else if !transcript_kept(l) {
        Some("no_transcript")
    } else {
        None
    };
    if let Some(why) = why {
        return Read::LeftOut(why, arm);
    }
    let usage = s.usage.as_deref();
    let priced = usage.map(crate::pricing::cost);
    let corrected = crate::sessions::graded_tasks(l)
        .filter(|(_, g)| !g.is_empty())
        .map(|(_, g)| g.iter().any(|(_, _, ok)| !ok));
    Read::In(
        arm,
        kind_of(s).cloned(),
        Sess {
            cost: priced.filter(|(_, all)| *all).map(|(c, _)| c),
            tokens: usage.map(|u| u.tokens()),
            turns: usage.map(|u| u.calls()),
            ok: crate::sessions::checked_outcome(l),
            corrected,
        },
    )
}

/// Whether session `l` kept a transcript: its conversation so far, or once ended the episode holding it.
fn transcript_kept(l: &Logged) -> bool {
    let hash = |e: &str| e.len() == 64 && e.bytes().all(|b| b.is_ascii_hexdigit());
    l.session
        .as_ref()
        .and_then(|s| s.conversation.as_deref())
        .or_else(|| l.episodes.last().map(String::as_str))
        .is_some_and(hash)
}

/// Session `l`'s requests the person accepted (a go-ahead counts) and corrected, by their next message.
fn requests(l: &Logged) -> (u32, u32) {
    crate::sessions::graded_tasks(l).map_or((0, 0), |(_, g)| {
        let accepted = g.iter().filter(|(_, _, ok)| *ok).count() as u32;
        (accepted, g.len() as u32 - accepted)
    })
}

/// Kind `kind`'s sessions of `all` that `keep` keeps, ended since `since`, as the comparison reads them: per arm, how
/// many, how many have an outcome and how many of those went well (`{advice, holdout}`, Traces' `Arm`s).
pub(crate) fn arms_of(
    all: &[std::sync::Arc<Logged>],
    kind: &str,
    since: i64,
    keep: impl Fn(&Logged) -> bool,
) -> Value {
    let mut arms = [[0usize; 3]; 2];
    let none = BTreeSet::new();
    // Its kind first, which its row names: what else [`read`] takes of a session parses its verdicts.
    let of_kind = |l: &Logged| {
        l.session
            .as_ref()
            .and_then(|s| kind_of(s))
            .is_some_and(|k| k == kind)
    };
    for l in all.iter().filter(|l| of_kind(l) && keep(l)) {
        let Read::In(arm, _, s) = read(l, since, &none) else {
            continue;
        };
        arms[arm][0] += 1;
        if let Some(ok) = s.ok {
            arms[arm][1] += 1;
            arms[arm][2] += ok as usize;
        }
    }
    let arm = |a: [usize; 3]| json!({"sessions": a[0], "with_outcome": a[1], "went_well": a[2]});
    json!({"advice": arm(arms[0]), "holdout": arm(arms[1])})
}

/// The intention-to-treat comparison of `rows`, sessions of `people` people, its treated arm (0) named `treated`
/// (`advice`, or `handover`) and the other `holdout`.
pub(crate) fn itt(rows: &[Row], people: usize, treated: &str) -> Value {
    let count = |a: usize| rows.iter().filter(|r| r.arm == a).count();
    let people_in = |a: usize| {
        rows.iter()
            .filter(|r| r.arm == a)
            .map(|r| r.person)
            .collect::<BTreeSet<_>>()
            .len()
    };
    let graded = |r: &Row| r.accepted + r.corrected > 0;
    let primary = ratio(rows, people, |r| {
        (r.corrected as f64, (r.accepted + r.corrected) as f64)
    });
    let failed = ratio(rows, people, |r| match graded(r) {
        true => ((r.corrected > r.accepted) as u8 as f64, 1.0),
        false => (0.0, 0.0),
    });
    let any = ratio(rows, people, |r| match graded(r) {
        true => ((r.corrected > 0) as u8 as f64, 1.0),
        false => (0.0, 0.0),
    });
    let merged = ratio(rows, people, |r| match r.opened_pr {
        true => (r.merged_pr as u8 as f64, 1.0),
        false => (0.0, 0.0),
    });
    let opened = ratio(rows, people, |r| (r.opened_pr as u8 as f64, 1.0));
    let cost = medians(rows, people, |r| r.cost);
    let turns = medians(rows, people, |r| r.turns.map(|t| t as f64));
    json!({
        "method": "itt-v1",
        "compares": "every person session ended in the window, by the arm drawn as it opened",
        "arms": {
            treated: {"sessions": count(0), "people": people_in(0)},
            "holdout": {"sessions": count(1), "people": people_in(1)},
        },
        "interval": {"level": 0.95, "resamples": ITT_RESAMPLES, "of": "people"},
        "primary": named(primary, treated, "correction_share", "graded requests"),
        "secondary": {
            "failed_by_requests": named(failed, treated, "failed_by_requests", "sessions with a graded request"),
            "any_correction": named(any, treated, "any_correction", "sessions with a graded request"),
            "pr_merged_given_opened":
                named(merged, treated, "pr_merged_given_opened", "sessions that opened a pull request"),
            "opened_pr": named(opened, treated, "opened_pr", "sessions"),
            "median_cost_usd": named(cost, treated, "median_cost_usd", "sessions priced"),
            "median_turns": named(turns, treated, "median_turns", "sessions that sent their usage"),
        },
    })
}

/// Figure `v` ([`figure`]) with its metric and what its n counts, its treated arm named `treated`.
fn named(mut v: Value, treated: &str, metric: &str, n_of: &str) -> Value {
    if treated != "advice" {
        let rename = |o: &mut Value| {
            if let Some(o) = o.as_object_mut()
                && let Some(x) = o.remove("advice")
            {
                o.insert(treated.to_string(), x);
            }
        };
        for k in ["n", "people", "of"] {
            if let Some(x) = v.get_mut(k) {
                rename(x);
            }
        }
        rename(&mut v);
    }
    v["metric"] = json!(metric);
    v["n_of"] = json!(n_of);
    v
}

/// A figure per arm, its difference (advice less holdout) and the 95% interval of that difference over resamples of
/// the people who have any of it: `{advice, holdout, n, people, diff, low, high}`.
fn figure(
    advice: Option<f64>,
    holdout: Option<f64>,
    n: [usize; 2],
    people: [usize; 2],
    diffs: Vec<f64>,
) -> Value {
    let diff = advice.zip(holdout).map(|(a, h)| a - h);
    let range = (people[0] >= MIN_PEOPLE && people[1] >= MIN_PEOPLE)
        .then(|| interval(diffs))
        .flatten();
    json!({
        "advice": advice,
        "holdout": holdout,
        "n": {"advice": n[0], "holdout": n[1]},
        "people": {"advice": people[0], "holdout": people[1]},
        "diff": diff,
        "low": range.map(|r| r.0),
        "high": range.map(|r| r.1),
    })
}

/// The 2.5th and 97.5th percentiles of `v`.
fn interval(mut v: Vec<f64>) -> Option<(f64, f64)> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let at = |q: f64| v[((v.len() as f64 * q) as usize).min(v.len() - 1)];
    Some((at(0.025), at(0.975)))
}

/// A ratio of sums per arm (`of` gives each session's numerator and denominator, `(0, 0)` where it has none), with
/// its interval over resamples of the people.
fn ratio(rows: &[Row], people: usize, of: impl Fn(&Row) -> (f64, f64)) -> Value {
    // Each person's sums per arm: [numerator, denominator].
    let mut sums = vec![[[0.0f64; 2]; 2]; people];
    let mut n = [0usize; 2];
    for r in rows {
        let (num, den) = of(r);
        if den > 0.0 {
            sums[r.person][r.arm][0] += num;
            sums[r.person][r.arm][1] += den;
            n[r.arm] += den as usize;
        }
    }
    let had: Vec<[[f64; 2]; 2]> = sums
        .into_iter()
        .filter(|s| s[0][1] > 0.0 || s[1][1] > 0.0)
        .collect();
    let rate = |picked: &mut dyn Iterator<Item = &[[f64; 2]; 2]>| {
        let mut t = [[0.0f64; 2]; 2];
        for s in picked {
            for a in 0..2 {
                t[a][0] += s[a][0];
                t[a][1] += s[a][1];
            }
        }
        let r = |a: usize| (t[a][1] > 0.0).then(|| t[a][0] / t[a][1]);
        [r(0), r(1)]
    };
    let [advice, holdout] = rate(&mut had.iter());
    let people_in = |a: usize| had.iter().filter(|s| s[a][1] > 0.0).count();
    let mut rng = StdRng::seed_from_u64(SEED);
    let diffs = match had.is_empty() {
        true => vec![],
        false => (0..ITT_RESAMPLES)
            .filter_map(|_| {
                let mut picked = (0..had.len()).map(|_| &had[rng.gen_range(0..had.len())]);
                let [a, h] = rate(&mut picked);
                Some(a? - h?)
            })
            .collect(),
    };
    figure(advice, holdout, n, [people_in(0), people_in(1)], diffs)
}

/// The median of `of` per arm over the sessions that have it, with its interval over resamples of the people.
fn medians(rows: &[Row], people: usize, of: impl Fn(&Row) -> Option<f64>) -> Value {
    let mut by: Vec<[Vec<f64>; 2]> = vec![Default::default(); people];
    let mut sessions = [0usize; 2];
    for r in rows {
        sessions[r.arm] += 1;
        if let Some(v) = of(r) {
            by[r.person][r.arm].push(v);
        }
    }
    by.retain(|p| !p[0].is_empty() || !p[1].is_empty());
    let n = [0, 1].map(|a| by.iter().map(|p| p[a].len()).sum::<usize>());
    let people_in = [0, 1].map(|a| by.iter().filter(|p| !p[a].is_empty()).count());
    let mid = |a: usize, picked: &[usize], buf: &mut Vec<f64>| {
        buf.clear();
        for &i in picked {
            buf.extend_from_slice(&by[i][a]);
        }
        middle(buf)
    };
    let all: Vec<usize> = (0..by.len()).collect();
    let mut buf = Vec::new();
    let (advice, holdout) = (mid(0, &all, &mut buf), mid(1, &all, &mut buf));
    let mut rng = StdRng::seed_from_u64(SEED);
    let mut picked = vec![0usize; by.len()];
    let diffs = match by.is_empty() {
        true => vec![],
        false => (0..ITT_RESAMPLES)
            .filter_map(|_| {
                for p in picked.iter_mut() {
                    *p = rng.gen_range(0..by.len());
                }
                Some(mid(0, &picked, &mut buf)? - mid(1, &picked, &mut buf)?)
            })
            .collect(),
    };
    let mut v = figure(advice, holdout, n, people_in, diffs);
    v["of"] = json!({"advice": sessions[0], "holdout": sessions[1]});
    v
}

/// The median of `v`, reordering it, without sorting all of it.
fn middle(v: &mut [f64]) -> Option<f64> {
    let n = v.len();
    if n == 0 {
        return None;
    }
    let (left, m, _) = v.select_nth_unstable_by(n / 2, f64::total_cmp);
    let m = *m;
    Some(match n % 2 {
        1 => m,
        _ => (left.iter().copied().fold(f64::NEG_INFINITY, f64::max) + m) / 2.0,
    })
}

/// The kinds with at least one session `has` in each arm, each arm's such sessions.
fn compare(kinds: &Kinds, has: impl Fn(&Sess) -> bool) -> Kinds {
    kinds
        .iter()
        .map(|(k, [a, h])| {
            let keep = |v: &Vec<Sess>| v.iter().filter(|s| has(s)).copied().collect::<Vec<_>>();
            (k.clone(), [keep(a), keep(h)])
        })
        .filter(|(_, [a, h])| !a.is_empty() && !h.is_empty())
        .collect()
}

/// How many kinds were counted, how many had sessions but not in both arms, and the sessions counted.
fn counted(all: &Kinds, used: &Kinds) -> Value {
    json!({
        "counted": used.len(),
        "left_out": all.len() - used.len(),
        "counted_sessions": used.values().map(|[a, h]| a.len() + h.len()).sum::<usize>(),
    })
}

fn median(v: impl Iterator<Item = f64>) -> Option<f64> {
    let mut v: Vec<f64> = v.collect();
    middle(&mut v)
}

/// Σ over kinds of (holdout's median − advice's median) × advice sessions, of `f`.
fn saved_of(
    kinds: &mut dyn Iterator<Item = &[Vec<Sess>; 2]>,
    f: &dyn Fn(&Sess) -> Option<f64>,
) -> f64 {
    kinds
        .map(|[a, h]| {
            let (ma, mh) = (
                median(a.iter().filter_map(f)),
                median(h.iter().filter_map(f)),
            );
            match (ma, mh) {
                (Some(ma), Some(mh)) => (mh - ma) * a.len() as f64,
                _ => 0.0,
            }
        })
        .sum()
}

/// Σ over kinds of (advice's success rate − holdout's) × advice sessions, ÷ advice sessions.
fn success_of(kinds: &mut dyn Iterator<Item = &[Vec<Sess>; 2]>) -> Option<f64> {
    let rate = |v: &[Sess]| {
        let ok: Vec<bool> = v.iter().filter_map(|s| s.ok).collect();
        (!ok.is_empty()).then(|| ok.iter().filter(|b| **b).count() as f64 / ok.len() as f64)
    };
    let (mut sum, mut n) = (0.0, 0usize);
    for [a, h] in kinds {
        if let (Some(ra), Some(rh)) = (rate(a), rate(h)) {
            sum += (ra - rh) * a.len() as f64;
            n += a.len();
        }
    }
    (n > 0).then(|| sum / n as f64)
}

/// The 95% interval of `f` over [`RESAMPLES`] resamples of the people of `by` (each person's routed sessions), the
/// kinds with a session `has` in each arm compared again in each; none with fewer than [`MIN_PEOPLE`] people.
fn range_of(
    by: &[Vec<(String, usize, Sess)>],
    has: impl Fn(&Sess) -> bool + Copy,
    f: impl Fn(&mut dyn Iterator<Item = &[Vec<Sess>; 2]>) -> Option<f64>,
) -> Option<(f64, f64)> {
    // Each kind by its place among them, in the order [`Kinds`] has them, and only the sessions `has` keeps: a
    // resample fills the same lists again, and copies no kind's name.
    let names: BTreeSet<&str> = by.iter().flatten().map(|(k, ..)| k.as_str()).collect();
    let at: HashMap<&str, usize> = names.iter().enumerate().map(|(i, k)| (*k, i)).collect();
    let by: Vec<Vec<(usize, usize, Sess)>> = by
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| {
            (p.iter().filter(|(.., s)| has(s)))
                .map(|(k, arm, s)| (at[k.as_str()], *arm, *s))
                .collect()
        })
        .collect();
    if by.len() < MIN_PEOPLE {
        return None;
    }
    let mut rng = StdRng::seed_from_u64(SEED);
    let mut kinds: Vec<[Vec<Sess>; 2]> = vec![Default::default(); names.len()];
    let v: Vec<f64> = (0..RESAMPLES)
        .filter_map(|_| {
            kinds.iter_mut().flatten().for_each(Vec::clear);
            for _ in 0..by.len() {
                for (k, arm, s) in &by[rng.gen_range(0..by.len())] {
                    kinds[*k][*arm].push(*s);
                }
            }
            let mut both = (kinds.iter())
                .filter(|[a, h]| !a.is_empty() && !h.is_empty())
                .peekable();
            both.peek()?;
            f(&mut both)
        })
        .collect();
    interval(v)
}

fn spread(mid: f64, range: Option<(f64, f64)>) -> Value {
    json!({"low": range.map(|r| r.0), "mid": mid, "high": range.map(|r| r.1)})
}
