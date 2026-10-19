//! The answer log (GX4): what agents asked a memory and which facts their answers rested on, so a goal can be
//! tuned on real use (which questions it serves, which facts get cited, which answers were judged unhelpful).
//!
//! `log_answer` (MCP, `POST /log_answer`, the same contract as the engineering brain's) records a question,
//! the fact ids the final answer cited, and optionally the goal it was for, the answer's text and the asker's
//! rating (`helpful` or `not_helpful`). A caller may cite only facts they can read, so the log never names a
//! fact its writer couldn't see. Rating an answer later is another `log_answer` naming its `answer_id`; only
//! the person who logged it may, and the newest row per answer is what the log shows.
//!
//! Rows go to the scope's `qa_log` table through the ledger. Each names the episodes its cited facts come
//! from, so erasing an episode erases the rows that cite it (and an answer logged while it was being erased is
//! never shown, and is swept by the scope's next erasure), and forgetting a person erases what they asked.
//! The log is read by whoever owns the catalog (`memstore qa-log`): questions are the askers' own words.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::Result;
use arrow_array::{ArrayRef, Float64Array, StringArray};
use serde::Serialize;
use serde_json::Value;

use crate::{
    Ledger, MAIN, OnConflict, Principal, QA_LOG, Scope, Store, append, now_micros, optional_f64,
    optional_strings, split_list, strings, timestamps, ts,
};

/// Longest question kept, in characters.
const MAX_QUESTION: usize = 4_000;
/// Longest answer kept, in characters.
const MAX_ANSWER: usize = 20_000;
/// Most fact ids one answer may cite.
const MAX_CITED: usize = 100;
/// Most entries (answers, runs, ratings and rewards) one person may log in a scope in a day:
/// `MEMSTORE_LOG_PER_DAY`, default 1000.
fn max_per_day() -> usize {
    std::env::var("MEMSTORE_LOG_PER_DAY")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(1_000)
}

/// A caller's mistake, said back to them as is.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// One logged answer, as the log shows it (its newest row).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Logged {
    pub answer_id: String,
    pub asker: String,
    pub goal: Option<String>,
    pub question: String,
    pub answer: Option<String>,
    pub rating: Option<String>,
    pub cited: Vec<String>,
    /// The episodes the cited facts come from.
    pub episodes: Vec<String>,
    /// When it was first logged (µs).
    pub asked_at: i64,
    /// `run` for a run's entry (`record_run`); none for an answer.
    pub kind: Option<String>,
    /// A run's reward, -1 to 1, once its outcome is known (`reward_run`), and why.
    pub reward: Option<f64>,
    pub reward_reason: Option<String>,
    /// A session's (`kind` `session`, [`crate::sessions`]): what it ran in, its arm, the advice served and
    /// withheld, the conversation so far, when it ended, the judge's verdicts and its transcript's ACL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionPart>,
    /// When its newest row was written (µs): a session's last activity.
    #[serde(skip)]
    pub updated_at: i64,
}

/// A session's own part of its entry.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SessionPart {
    pub harness: Option<String>,
    /// `advice`, or `holdout` (advice routed but withheld, for comparison).
    pub arm: String,
    pub served: Vec<String>,
    pub withheld: Vec<String>,
    /// The episode holding the conversation so far, while the session is open.
    #[serde(skip)]
    pub conversation: Option<String>,
    pub ended_at: Option<i64>,
    /// The judge's verdicts as JSON, once judged.
    pub verdicts: Option<String>,
    #[serde(skip)]
    pub acl: Vec<String>,
    /// `agent` (end_session) or `idle` (ended by the server).
    pub ended_by: Option<String>,
}

/// Records an answer, or (with `answer_id`) rates one `who` logged before. Returns its id.
pub async fn log(store: &Store, scope: &Scope, who: &Principal, args: &Value) -> Result<String> {
    let refuse = |m: String| -> anyhow::Error { Refused(m).into() };
    let rating = match args["rating"].as_str() {
        None => None,
        Some(r @ ("helpful" | "not_helpful")) => Some(r.to_string()),
        Some(r) => {
            return Err(refuse(format!(
                "rating is helpful or not_helpful, not {r:?}"
            )));
        }
    };
    // A bound on what one person adds a day, ratings included: the log isn't capped like episodes and facts.
    let today = store
        .qa_rows_since(scope, who.user(), now_micros() - 86_400_000_000)
        .await?;
    if today >= max_per_day() {
        return Err(refuse(format!(
            "{} has logged {today} answers in {scope} today, the most a day",
            who.user()
        )));
    }
    if let Some(id) = args["answer_id"].as_str() {
        // A rating of an earlier answer: the asker's own, and nothing else about it changes.
        let Some(rating) = rating else {
            return Err(refuse("rating an answer needs rating".into()));
        };
        let Some(was) = list(store, scope, None)
            .await?
            .into_iter()
            .find(|l| l.answer_id == id && l.asker == who.user())
        else {
            return Err(refuse(format!("no answer {id} that you logged")));
        };
        store
            .write_qa(
                scope,
                who.user(),
                &Logged {
                    rating: Some(rating),
                    ..was
                },
            )
            .await?;
        return Ok(id.to_string());
    }
    let l = checked(store, scope, who, args, rating).await?;
    store.write_qa(scope, who.user(), &l).await?;
    Ok(l.answer_id)
}

/// An entry checked and ready to write: the question, the cited facts (only ones `who` may read), the goal.
async fn checked(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    args: &Value,
    rating: Option<String>,
) -> Result<Logged> {
    let refuse = |m: String| -> anyhow::Error { Refused(m).into() };
    let question = args["question"].as_str().unwrap_or_default().trim();
    if question.is_empty() || question.chars().count() > MAX_QUESTION {
        return Err(refuse(format!(
            "question is required, at most {MAX_QUESTION} characters"
        )));
    }
    let answer = args["answer"]
        .as_str()
        .map(str::trim)
        .filter(|a| !a.is_empty());
    if answer.is_some_and(|a| a.chars().count() > MAX_ANSWER) {
        return Err(refuse(format!("answer is at most {MAX_ANSWER} characters")));
    }
    let cited: BTreeSet<String> = match &args["cited"] {
        Value::Array(a) => a
            .iter()
            .map(|v| v.as_str().map(|s| s.trim().to_string()))
            .collect::<Option<_>>()
            .ok_or_else(|| refuse("cited is a list of fact ids".into()))?,
        Value::Null => BTreeSet::new(),
        _ => return Err(refuse("cited is a list of fact ids".into())),
    };
    if cited.len() > MAX_CITED {
        return Err(refuse(format!("at most {MAX_CITED} cited facts")));
    }
    // Only facts the caller may read: the log never names one its writer couldn't see. Unknown and unreadable
    // ids are refused alike, so the answer says nothing about facts the caller can't see.
    let seen = store.facts_seen(scope, who, &cited).await?;
    let episodes: BTreeSet<String> = seen
        .values()
        .flat_map(|f| f.source_episodes.iter().cloned())
        .collect();
    let not_yours: Vec<String> = cited
        .iter()
        .filter(|id| !seen.contains_key(*id))
        .cloned()
        .collect();
    if !not_yours.is_empty() {
        return Err(refuse(format!(
            "not facts you can read in {scope}: {}",
            not_yours.join(", ")
        )));
    }
    let goal = args["goal"]
        .as_str()
        .map(str::trim)
        .filter(|g| !g.is_empty());
    if let Some(g) = goal {
        let session = store.pin(scope, MAIN).await?;
        if crate::goal::get(&session, store, who, g).await?.is_none() {
            return Err(refuse(format!("no goal {g} in {scope}")));
        }
    }
    let l = Logged {
        answer_id: uuid::Uuid::new_v4().to_string(),
        asker: who.user().to_string(),
        goal: goal.map(String::from),
        question: question.to_string(),
        answer: answer.map(String::from),
        rating,
        cited: cited.into_iter().collect(),
        episodes: episodes.into_iter().collect(),
        asked_at: now_micros(),
        ..Default::default()
    };
    Ok(l)
}

/// Checks an entry as [`log`] would, writing nothing.
pub async fn check(store: &Store, scope: &Scope, who: &Principal, args: &Value) -> Result<()> {
    checked(store, scope, who, args, None).await.map(|_| ())
}

/// Refused once `who` has added a day's most rows to the scope's log (answers, runs, sessions and their steps).
pub(crate) async fn daily_cap(store: &Store, scope: &Scope, who: &Principal) -> Result<()> {
    let today = store
        .qa_rows_since(scope, who.user(), now_micros() - 86_400_000_000)
        .await?;
    if today >= max_per_day() {
        return Err(Refused(format!(
            "{} has logged {today} entries in {scope} today, the most a day",
            who.user()
        ))
        .into());
    }
    Ok(())
}

/// Refused once `who` has recorded [`max_runs_per_day`] runs in the scope in the last day. Counted from every
/// row ever written, forgotten and erased runs included: forgetting a run must not free its place.
pub async fn runs_cap(store: &Store, scope: &Scope, who: &Principal) -> Result<()> {
    let since = now_micros() - 86_400_000_000;
    let rows = store.side_rows(&scope.namespace(), QA_LOG).await?;
    let mut ids = BTreeSet::new();
    for b in rows.iter() {
        let (id, asker, kind, asked) = (
            strings(b, "answer_id"),
            strings(b, "asker"),
            optional_strings(b, "kind"),
            timestamps(b, "asked_at"),
        );
        for i in 0..b.num_rows() {
            if asker[i] == who.user()
                && kind[i].as_deref() == Some("run")
                && asked[i].is_some_and(|t| t >= since)
            {
                ids.insert(id[i].clone());
            }
        }
    }
    if ids.len() >= max_runs_per_day() {
        return Err(Refused(format!(
            "{} has recorded {} runs in {scope} today, the most a day",
            who.user(),
            ids.len()
        ))
        .into());
    }
    Ok(())
}

/// Most runs one person may record in a scope in a day: `MEMSTORE_RUNS_PER_DAY`, default 100. An agent that
/// records every run it makes, for advice to learn from (`crate::advice`), needs more.
fn max_runs_per_day() -> usize {
    std::env::var("MEMSTORE_RUNS_PER_DAY")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(100)
}

/// Logs run `id` of `who` (see [`crate::runs`]): the task as the question, the facts it used (checked like an
/// answer's), and the run's trace episode among its episodes, so forgetting the trace drops the entry too.
pub async fn log_run(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    args: &Value,
    trace_episode: &str,
) -> Result<()> {
    runs_cap(store, scope, who).await?;
    let mut l = checked(store, scope, who, args, None).await?;
    l.answer_id = id.to_string();
    l.kind = Some("run".into());
    if !l.episodes.iter().any(|e| e == trace_episode) {
        l.episodes.push(trace_episode.to_string());
    }
    store.write_qa(scope, who.user(), &l).await
}

/// Attaches a reward (-1 to 1) and its reason to an answer or run `who` logged; the newest row is the entry.
pub async fn reward(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    reward: f64,
    reason: Option<&str>,
) -> Result<()> {
    let refuse = |m: String| -> anyhow::Error { Refused(m).into() };
    if !(-1.0..=1.0).contains(&reward) {
        return Err(refuse(format!("reward is from -1 to 1, not {reward}")));
    }
    let today = store
        .qa_rows_since(scope, who.user(), now_micros() - 86_400_000_000)
        .await?;
    if today >= max_per_day() {
        return Err(refuse(format!(
            "{} has logged {today} entries in {scope} today, the most a day",
            who.user()
        )));
    }
    let Some(was) = list(store, scope, None).await?.into_iter().find(|l| {
        l.answer_id == id
            && l.asker == who.user()
            && matches!(l.kind.as_deref(), Some("run" | "session"))
    }) else {
        return Err(refuse(format!("no run or session {id} that you recorded")));
    };
    store
        .write_qa(
            scope,
            who.user(),
            &Logged {
                reward: Some(reward),
                reward_reason: reason.map(String::from),
                ..was
            },
        )
        .await
}

/// What a judgement of a run says (`crate::advice_loop`): its reward, none when the judge couldn't tell, and
/// why, starting with [`JUDGED`].
pub struct Judgement {
    pub run: String,
    pub reward: Option<f64>,
    pub reason: String,
}

/// How a judged reward's reason starts, so the log shows it as a model's opinion, not the recorder's.
pub const JUDGED: &str = "judged: ";

/// Writes the engine's judgements of runs nobody rewarded, each as a row of the run's own recorder (its
/// asker), so it counts where the recorder's reward would. Unlike [`reward`], nothing checks that a caller is
/// the asker: there is no caller. Only the engine's own judge calls this, and only a run that still has no
/// reward, rating or judgement when its row is written (the log is read fresh here, just before) gets one, so
/// it never replaces what a recorder said. A reward the recorder gives later is a newer row, and the newest row
/// is the entry ([`list`]). The row counts toward the recorder's day of entries, once per run at most.
/// Returns the judgements written.
pub async fn judged(store: &Store, scope: &Scope, judgements: &[Judgement]) -> Result<usize> {
    store.invalidate(&scope.namespace(), QA_LOG);
    let open: BTreeMap<String, Logged> = list(store, scope, None)
        .await?
        .into_iter()
        .filter(|l| {
            l.kind.as_deref() == Some("run")
                && l.reward.is_none()
                && l.rating.is_none()
                && !l
                    .reward_reason
                    .as_deref()
                    .is_some_and(|r| r.starts_with(JUDGED))
        })
        .map(|l| (l.answer_id.clone(), l))
        .collect();
    let mut written = 0;
    for j in judgements {
        let Some(was) = open.get(&j.run) else {
            continue;
        };
        if !j.reason.starts_with(JUDGED) || j.reward.is_some_and(|r| !(-1.0..=1.0).contains(&r)) {
            continue;
        }
        store
            .write_qa(
                scope,
                "advice:judge",
                &Logged {
                    reward: j.reward,
                    reward_reason: Some(j.reason.clone()),
                    ..was.clone()
                },
            )
            .await?;
        written += 1;
    }
    Ok(written)
}

/// The log on main, newest answer first, each answer as its newest row; only `goal`'s with one.
pub async fn list(store: &Store, scope: &Scope, goal: Option<&str>) -> Result<Vec<Logged>> {
    let vis = store.visibility(scope, MAIN).await?;
    let rows = store.side_rows(&scope.namespace(), QA_LOG).await?;
    let mut newest: BTreeMap<String, (i64, Logged)> = BTreeMap::new();
    for b in rows.iter() {
        let s = |c: &str| strings(b, c);
        let o = |c: &str| optional_strings(b, c);
        let (commit, id, asker, question, cited, episodes) = (
            s("commit_id"),
            s("answer_id"),
            s("asker"),
            s("question"),
            s("cited"),
            s("episodes"),
        );
        let (g, answer, rating) = (o("goal"), o("answer"), o("rating"));
        let (reward, reward_reason, kind) =
            (optional_f64(b, "reward"), o("reward_reason"), o("kind"));
        let (asked, at) = (timestamps(b, "asked_at"), timestamps(b, "recorded_at"));
        // A session's columns, absent from a table no engine with sessions has evolved yet.
        let n = b.num_rows();
        let has = |c: &str| b.schema().column_with_name(c).is_some();
        let oo = |c: &str| if has(c) { o(c) } else { vec![None; n] };
        let (harness, arm, served, withheld) =
            (oo("harness"), oo("arm"), oo("served"), oo("withheld"));
        let (conversation, verdicts, acl) = (oo("conversation"), oo("verdicts"), oo("acl"));
        let ended_by = oo("ended_by");
        let ended = if has("ended_at") {
            timestamps(b, "ended_at")
        } else {
            vec![None; n]
        };
        for i in 0..n {
            // An answer citing an episode retracted or erased since is gone with it, even one logged while
            // the erasure ran (its rows are swept by the next erasure in the scope), as is one citing a
            // retracted fact.
            if !vis.committed.contains(&commit[i])
                || split_list(&episodes[i]).iter().any(|e| vis.is_gone(e))
                || split_list(&cited[i])
                    .iter()
                    .any(|f| vis.retracted_facts.contains(f))
            {
                continue;
            }
            let at = at[i].unwrap_or_default();
            if newest.get(&id[i]).is_some_and(|(t, _)| *t >= at) {
                continue;
            }
            newest.insert(
                id[i].clone(),
                (
                    at,
                    Logged {
                        answer_id: id[i].clone(),
                        asker: asker[i].clone(),
                        goal: g[i].clone(),
                        question: question[i].clone(),
                        answer: answer[i].clone(),
                        rating: rating[i].clone(),
                        cited: split_list(&cited[i]),
                        episodes: split_list(&episodes[i]),
                        asked_at: asked[i].unwrap_or_default(),
                        kind: kind[i].clone(),
                        reward: reward[i],
                        reward_reason: reward_reason[i].clone(),
                        updated_at: at,
                        session: (kind[i].as_deref() == Some("session")).then(|| SessionPart {
                            harness: harness[i].clone(),
                            arm: arm[i].clone().unwrap_or_else(|| "advice".into()),
                            served: served[i].as_deref().map(split_list).unwrap_or_default(),
                            withheld: withheld[i].as_deref().map(split_list).unwrap_or_default(),
                            conversation: conversation[i].clone(),
                            ended_at: ended[i],
                            verdicts: verdicts[i].clone(),
                            acl: acl[i].as_deref().map(split_list).unwrap_or_default(),
                            ended_by: ended_by[i].clone(),
                        }),
                    },
                ),
            );
        }
    }
    let mut out: Vec<Logged> = newest
        .into_values()
        .map(|(_, l)| l)
        .filter(|l| goal.is_none_or(|g| l.goal.as_deref() == Some(g)))
        .collect();
    out.sort_by_key(|l| std::cmp::Reverse(l.asked_at));
    Ok(out)
}

impl Store {
    /// Rows `asker` added to the log since `since` (µs), ratings included.
    async fn qa_rows_since(&self, scope: &Scope, asker: &str, since: i64) -> Result<usize> {
        let rows = self.side_rows(&scope.namespace(), QA_LOG).await?;
        Ok(rows
            .iter()
            .map(|b| {
                strings(b, "asker")
                    .iter()
                    .zip(timestamps(b, "recorded_at"))
                    .filter(|(a, t)| a.as_str() == asker && t.is_some_and(|t| t >= since))
                    .count()
            })
            .sum())
    }

    pub(crate) async fn write_qa(&self, scope: &Scope, actor: &str, l: &Logged) -> Result<()> {
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        let id = uuid::Uuid::new_v4().to_string();
        let table = self.write_target(&ns, QA_LOG).await?;
        let one = |v: String| -> ArrayRef { Arc::new(StringArray::from(vec![v])) };
        let opt = |v: Option<String>| -> ArrayRef { Arc::new(StringArray::from(vec![v])) };
        let sp = l.session.as_ref();
        let list = |f: fn(&SessionPart) -> &Vec<String>| sp.map(|s| f(s).join(","));
        append(
            &*self.catalog(),
            &table,
            vec![
                ("commit_id", one(id.clone())),
                ("answer_id", one(l.answer_id.clone())),
                ("asker", one(l.asker.clone())),
                ("goal", opt(l.goal.clone())),
                ("question", one(l.question.clone())),
                ("answer", opt(l.answer.clone())),
                ("rating", opt(l.rating.clone())),
                ("cited", one(l.cited.join(","))),
                ("episodes", one(l.episodes.join(","))),
                ("asked_at", ts([Some(l.asked_at)].into_iter())),
                ("recorded_at", ts([Some(now_micros())].into_iter())),
                (
                    "reward",
                    Arc::new(Float64Array::from(vec![l.reward])) as ArrayRef,
                ),
                ("reward_reason", opt(l.reward_reason.clone())),
                ("kind", opt(l.kind.clone())),
                ("harness", opt(sp.and_then(|s| s.harness.clone()))),
                ("arm", opt(sp.map(|s| s.arm.clone()))),
                ("served", opt(list(|s| &s.served))),
                ("withheld", opt(list(|s| &s.withheld))),
                ("conversation", opt(sp.and_then(|s| s.conversation.clone()))),
                ("ended_at", ts([sp.and_then(|s| s.ended_at)].into_iter())),
                ("verdicts", opt(sp.and_then(|s| s.verdicts.clone()))),
                ("acl", opt(list(|s| &s.acl))),
                ("ended_by", opt(sp.and_then(|s| s.ended_by.clone()))),
            ],
            OnConflict::Recommit,
        )
        .await?;
        self.invalidate(&ns, QA_LOG);
        self.append_ledger(
            &id,
            scope,
            MAIN,
            &format!("log_answer:{actor}"),
            &|l: &Ledger| Ok(l.heads(MAIN)),
        )
        .await?;
        Ok(())
    }
}
