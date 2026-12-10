//! About what memory changed for a memory's agents: what their sessions cost and how often they went well, with
//! advice against without it (`/browse {op: "savings"}`, for the memory's admins).
//!
//! The comparison is the holdout's ([`crate::sessions::holdout_share`]): a share of sessions, picked at random as they
//! open, is served none of the team's advice. Anything else that changes (a model, the work, the people) reaches both
//! arms alike, so what differs between them is the advice, and noise.
//!
//! - **Which sessions.** Those ended in the window, by a person (not an eval's, a program's or a backfilled past one),
//!   in either arm. A session's kind of task is the first situation it was routed: the first team note it was served,
//!   or in the holdout arm the first it was withheld. One routed nothing has no kind and isn't compared.
//! - **Cost.** Per kind, the median cost of a holdout session less the median of an advice one (medians: one long
//!   session would swamp a mean), times the advice sessions of that kind; added over the kinds with a priced session
//!   in each arm. Priced at list price ([`crate::pricing`]) from the usage its hook client sent
//!   ([`crate::session_usage`]). Tokens and turns the same way.
//! - **Quality.** Per kind, the share of advice sessions that succeeded less the holdout's, weighted by advice
//!   sessions; by what came of the session ([`crate::sessions::checked_outcome`]: its PRs, else the person's rating,
//!   else whether they accepted or corrected its work), never the judge's reading alone. A session with none of
//!   those has no outcome, not a failure. And cost per session that succeeded, each arm's over the same kinds.
//! - **Range.** The middle 80% of the same figures over [`RESAMPLES`] resamples of the sessions (with replacement,
//!   within each arm and kind). None while a counted kind has a single session in an arm.
//!
//! No minimum: a kind counts from its first session in each arm, and the answer says how many there were. Under
//! [`EARLY_BELOW`] holdout sessions its state is `early`.

use std::collections::BTreeMap;

use anyhow::Result;
use rand::{Rng, SeedableRng, rngs::StdRng};
use serde_json::{Value, json};

use crate::qa_log::Logged;
use crate::{Scope, Store, now_micros};

/// How many resamples the range is the middle 80% of.
const RESAMPLES: usize = 1_000;
/// Under this many holdout sessions in the counted kinds, a figure is `early`.
const EARLY_BELOW: usize = 10;

/// One session, as the comparison reads it.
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

/// Each kind's sessions, by arm: `[advice, holdout]`.
type Kinds = BTreeMap<String, [Vec<Sess>; 2]>;

/// The answer for `scope`'s sessions ended in the last `days` days.
pub async fn run(store: &Store, scope: &Scope, days: u64) -> Result<Value> {
    let since = now_micros() - days as i64 * 86_400_000_000;
    let all = crate::sessions::list(store, scope).await?;
    let mut kinds = Kinds::new();
    let (mut sessions, mut with_usage, mut unpriced) = (0usize, 0usize, 0usize);
    let mut arms = [0usize; 2];
    for l in &all {
        let Some((arm, kind, s)) = read(l, since) else {
            continue;
        };
        sessions += 1;
        arms[arm] += 1;
        if s.tokens.is_some() {
            with_usage += 1;
            if s.cost.is_none() {
                unpriced += 1;
            }
        }
        if let Some(k) = kind {
            kinds.entry(k).or_default()[arm].push(s);
        }
    }
    let share = crate::sessions::holdout_share();
    let cost = compare(&kinds, |s| s.cost.is_some());
    let quality = compare(&kinds, |s| s.ok.is_some());
    let saved = estimate(&cost, |s| s.cost).map(|(mid, range)| {
        let per = |f: &dyn Fn(&Sess) -> Option<f64>| {
            let pooled = |a: usize| median(cost.values().flat_map(|k| k[a].iter().filter_map(f)));
            json!({"advice": pooled(0), "holdout": pooled(1)})
        };
        json!({
            "cost_usd": spread(mid, range),
            "tokens": estimate(&cost, |s| s.tokens.map(|t| t as f64)).map(|(m, r)| spread(m, r)),
            "turns": estimate(&cost, |s| s.turns.map(|t| t as f64)).map(|(m, r)| spread(m, r)),
            "per_session": {
                "cost_usd": per(&|s| s.cost),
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
        json!({
            "state": state(share, n(1)),
            "with_outcome": {"advice": n(0), "holdout": n(1)},
            "success_rate": {
                "advice": rate(0, &|s| s.ok),
                "holdout": rate(1, &|s| s.ok),
                "diff": success_diff(&quality).map(|(m, r)| spread(m, r)),
            },
            "corrected_rate": {"advice": rate(0, &|s| s.corrected), "holdout": rate(1, &|s| s.corrected)},
            "cost_per_success_usd": {"advice": per_win(0), "holdout": per_win(1)},
            "kinds": counted(&kinds, &quality),
        })
    });
    let holdout_counted = cost.values().map(|k| k[1].len()).sum::<usize>();
    Ok(json!({
        "days": days,
        "since": since,
        "method": "holdout-v1",
        "priced_as": crate::pricing::PRICED_AS,
        "state": match (share, arms[1], cost.is_empty()) {
            (s, 0, _) if s <= 0.0 => "off",
            (_, _, true) => "waiting",
            _ => state(share, holdout_counted),
        },
        "coverage": {"sessions": sessions, "with_usage": with_usage, "unpriced": unpriced},
        "holdout": {
            "share": share,
            "sessions": {"advice": arms[0], "holdout": arms[1]},
            "early_below": EARLY_BELOW,
        },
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

/// `l` as the comparison reads it: its arm (0 advice, 1 holdout), kind and figures; none for a session that isn't
/// one a person ran and ended in the window.
fn read(l: &Logged, since: i64) -> Option<(usize, Option<String>, Sess)> {
    let s = l.session.as_ref()?;
    let ended = s.ended_at?;
    if ended < since
        || crate::sessions::backfilled(l)
        || crate::sessions::automated(l)
        || crate::sessions::split(l).is_some()
    {
        return None;
    }
    let arm = match s.arm.as_str() {
        crate::sessions::HOLDOUT => 1,
        _ => 0,
    };
    let kind = kind_of(s).cloned();
    let usage = s.usage.as_deref();
    let priced = usage.map(crate::pricing::cost);
    let corrected = crate::sessions::graded_tasks(l)
        .filter(|(_, g)| !g.is_empty())
        .map(|(_, g)| g.iter().any(|(_, _, ok)| !ok));
    Some((
        arm,
        kind,
        Sess {
            cost: priced.filter(|(_, all)| *all).map(|(c, _)| c),
            tokens: usage.map(|u| u.tokens()),
            turns: usage.map(|u| u.calls()),
            ok: crate::sessions::checked_outcome(l),
            corrected,
        },
    ))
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
    for l in all.iter().filter(|l| keep(l)) {
        let Some((arm, Some(k), s)) = read(l, since) else {
            continue;
        };
        if k != kind {
            continue;
        }
        arms[arm][0] += 1;
        if let Some(ok) = s.ok {
            arms[arm][1] += 1;
            arms[arm][2] += ok as usize;
        }
    }
    let arm = |a: [usize; 3]| json!({"sessions": a[0], "with_outcome": a[1], "went_well": a[2]});
    json!({"advice": arm(arms[0]), "holdout": arm(arms[1])})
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
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(match n % 2 {
        1 => v[n / 2],
        _ => (v[n / 2 - 1] + v[n / 2]) / 2.0,
    })
}

/// Σ over kinds of (holdout's median − advice's median) × advice sessions, of `f`.
fn saved_of(kinds: &Kinds, f: &dyn Fn(&Sess) -> Option<f64>) -> f64 {
    kinds
        .values()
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
fn success_of(kinds: &Kinds) -> Option<f64> {
    let rate = |v: &[Sess]| {
        let ok: Vec<bool> = v.iter().filter_map(|s| s.ok).collect();
        (!ok.is_empty()).then(|| ok.iter().filter(|b| **b).count() as f64 / ok.len() as f64)
    };
    let (mut sum, mut n) = (0.0, 0usize);
    for [a, h] in kinds.values() {
        if let (Some(ra), Some(rh)) = (rate(a), rate(h)) {
            sum += (ra - rh) * a.len() as f64;
            n += a.len();
        }
    }
    (n > 0).then(|| sum / n as f64)
}

/// The same kinds, each arm's sessions drawn again with replacement.
fn resample(kinds: &Kinds, rng: &mut StdRng) -> Kinds {
    kinds
        .iter()
        .map(|(k, arms)| {
            let draw = |v: &Vec<Sess>, rng: &mut StdRng| {
                (0..v.len())
                    .map(|_| v[rng.gen_range(0..v.len())])
                    .collect::<Vec<_>>()
            };
            let a = draw(&arms[0], rng);
            let h = draw(&arms[1], rng);
            (k.clone(), [a, h])
        })
        .collect()
}

/// The middle 80% of `f` over [`RESAMPLES`] resamples; none while a kind has one session in an arm.
fn range_of(kinds: &Kinds, f: impl Fn(&Kinds) -> Option<f64>) -> Option<(f64, f64)> {
    if kinds.values().any(|[a, h]| a.len() < 2 || h.len() < 2) {
        return None;
    }
    // Seeded, so the same sessions give the same range each time it is read.
    let mut rng = StdRng::seed_from_u64(0x05a7_19e5);
    let mut v: Vec<f64> = (0..RESAMPLES)
        .filter_map(|_| f(&resample(kinds, &mut rng)))
        .collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    Some((at(0.1), at(0.9)))
}

/// The cost-side figure of `f` and its range; none with no kind to compare.
fn estimate(
    kinds: &Kinds,
    f: impl Fn(&Sess) -> Option<f64> + Copy,
) -> Option<(f64, Option<(f64, f64)>)> {
    if kinds.is_empty() {
        return None;
    }
    let mid = saved_of(kinds, &f);
    Some((mid, range_of(kinds, |k| Some(saved_of(k, &f)))))
}

/// The success-rate difference and its range.
fn success_diff(kinds: &Kinds) -> Option<(f64, Option<(f64, f64)>)> {
    let mid = success_of(kinds)?;
    Some((mid, range_of(kinds, success_of)))
}

fn spread(mid: f64, range: Option<(f64, f64)>) -> Value {
    json!({"low": range.map(|r| r.0), "mid": mid, "high": range.map(|r| r.1)})
}
