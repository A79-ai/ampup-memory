//! Feedback on a memory (G12, GM11): a reader says a fact was helpful or wrong, and why. Search shows each
//! fact's tally, so an agent (and later the ranking, GM10) can weigh a fact the team has flagged.
//!
//! `feedback_memory` (MCP) and `POST /feedback {fact_id, signal, reason?}`: `signal` is `positive`,
//! `negative` or `very_negative`. One vote per person per fact: a later one replaces theirs. A caller may
//! give feedback only on a fact they can read, and the answer is the same for a fact that doesn't exist, so
//! it says nothing of facts they can't see. Only a person votes (a service key, which anyone holding several
//! could vote with once each, may not). Search shows a fact's tally to those who may read the fact, never who
//! gave it; the reasons are kept for the memory's owners (the improvement loop), not shown in search, where
//! anonymous text would reach every agent that hits the fact.
//!
//! Rows go to the scope's `feedback` table through the ledger. Each names the episodes the fact comes from, so
//! erasing an episode erases the feedback on its facts, and forgetting a person erases the feedback they gave.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::Result;
use arrow_array::{ArrayRef, StringArray};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    FEEDBACK, Ledger, MAIN, OnConflict, Principal, Scope, Store, append, now_micros,
    optional_strings, split_list, strings, timestamps, ts,
};

/// Longest reason kept, in characters.
const MAX_REASON: usize = 500;
/// Most votes (changes included) one person may give in a scope in a day.
pub(crate) const MAX_PER_DAY: usize = 2_000;
/// The signals, best to worst.
pub const SIGNALS: [&str; 3] = ["positive", "negative", "very_negative"];

/// A caller's mistake, said back to them as is.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// A fact's feedback as its readers see it: how many of each signal, and the reasons given (newest first).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Tally {
    pub positive: usize,
    pub negative: usize,
    pub very_negative: usize,
    /// The reasons given, newest first: for the memory's owners, never put in search results.
    #[serde(skip)]
    pub reasons: Vec<String>,
}

impl Tally {
    /// As search shows it.
    pub fn to_json(&self) -> Value {
        json!(self)
    }
}

/// Records `who`'s feedback on a fact they can read. Returns the fact id.
pub async fn give(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    person: bool,
    args: &Value,
) -> Result<String> {
    let refuse = |m: String| -> anyhow::Error { Refused(m).into() };
    if !person {
        return Err(refuse(format!(
            "feedback is a person's vote: {} is a key",
            who.user()
        )));
    }
    let fact_id = args["fact_id"].as_str().unwrap_or_default().trim();
    if fact_id.is_empty() {
        return Err(refuse("fact_id is required".into()));
    }
    let signal = args["signal"].as_str().unwrap_or_default();
    if !SIGNALS.contains(&signal) {
        return Err(refuse(format!(
            "signal is positive, negative or very_negative, not {signal:?}"
        )));
    }
    let reason = args["reason"]
        .as_str()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    if reason.is_some_and(|r| r.chars().count() > MAX_REASON) {
        return Err(refuse(format!("reason is at most {MAX_REASON} characters")));
    }
    let today = store
        .feedback_rows_since(scope, who.user(), now_micros() - 86_400_000_000)
        .await?;
    if today >= MAX_PER_DAY {
        return Err(refuse(format!(
            "{} has given feedback {today} times in {scope} today, the most a day",
            who.user()
        )));
    }
    // An advice note (`advice:<key>`, a person's own `advice:mine:<key>`): only one the caller may read, the team's or
    // their own, voted on by its document, citing the version read. `mine:` is always the caller's own: no one votes
    // on another person's own note, which only they may read as theirs.
    if let Some(lesson) = fact_id.strip_prefix("advice:") {
        let doc = advice_doc(lesson, who.user());
        let session = store.pin_lagging(scope, crate::MAIN).await?;
        let Some((id, _, _)) = session.document(store, who, &doc, None).await? else {
            return Err(refuse(format!(
                "no advice {lesson} you can read in {scope}"
            )));
        };
        let target = format!("advice:{doc}");
        store
            .write_feedback(scope, who.user(), &target, signal, reason, &[id])
            .await?;
        return Ok(target);
    }
    // A skill (`skill:<name>` or `skill:<key>`, [`crate::skill_review`]): only one the caller may read, voted on by its
    // key, citing the version read (a skill no one may read any more takes its votes with it).
    if fact_id.starts_with("skill:") {
        let session = store.pin_lagging(scope, crate::MAIN).await?;
        let skill = match crate::skill_review::find(&session, store, who, fact_id).await {
            Ok(Some(s)) => s,
            Ok(None) => {
                return Err(refuse(format!(
                    "no skill {fact_id} you can read in {scope}"
                )));
            }
            Err(e) => match e.downcast_ref::<crate::skill_review::Ambiguous>() {
                Some(a) => return Err(refuse(a.to_string())),
                None => return Err(e),
            },
        };
        let target = crate::skill_review::target(&skill);
        store
            .write_feedback(
                scope,
                who.user(),
                &target,
                signal,
                reason,
                std::slice::from_ref(&skill.episode_id),
            )
            .await?;
        return Ok(target);
    }
    // Only a fact the caller may read; one that doesn't exist answers the same.
    let Some(fact) = store
        .fact_seen(scope, who, &crate::FactId::from(fact_id))
        .await?
    else {
        return Err(refuse(format!("no fact {fact_id} you can read in {scope}")));
    };
    store
        .write_feedback(
            scope,
            who.user(),
            fact_id,
            signal,
            reason,
            &fact
                .source_episodes
                .iter()
                .map(String::from)
                .collect::<Vec<_>>(),
        )
        .await?;
    Ok(fact_id.to_string())
}

/// The document of advice note `lesson` (a team key, or `mine:<key>` for `owner`'s own): what a vote on it names.
pub fn advice_doc(lesson: &str, owner: &str) -> String {
    match lesson.strip_prefix(crate::advice::MINE_KEY) {
        Some(bare) => crate::advice::Space::mine(owner).note(bare),
        None => crate::advice::Space::team().note(lesson),
    }
}

/// The votes on advice notes (`advice:<document>` targets, [`advice_doc`]), each person's newest: for each target
/// that has any, how many said it helped, how many said it didn't, and `me`'s own (`positive` or `negative`), if they
/// gave one. Never who gave the others. The caller asks only of notes the reader may read.
pub async fn advice_votes(
    store: &Store,
    scope: &Scope,
    me: &str,
    targets: &[String],
) -> Result<HashMap<String, (usize, usize, Option<String>)>> {
    if targets.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = store.side_rows(&scope.namespace(), FEEDBACK).await?;
    if rows.is_empty() {
        return Ok(HashMap::new());
    }
    let vis = store.visibility(scope, MAIN).await?;
    let wanted: std::collections::HashSet<&str> = targets.iter().map(String::as_str).collect();
    let mut newest: BTreeMap<(String, String), (i64, String)> = BTreeMap::new();
    for b in rows.iter() {
        let (commit, fact, giver, signal) = (
            strings(b, "commit_id"),
            strings(b, "fact_id"),
            strings(b, "giver"),
            strings(b, "signal"),
        );
        let at = timestamps(b, "recorded_at");
        for i in 0..b.num_rows() {
            if !wanted.contains(fact[i].as_str()) || !vis.committed.contains(&commit[i]) {
                continue;
            }
            let t = at[i].unwrap_or_default();
            let key = (fact[i].clone(), crate::auth::norm_id(&giver[i]));
            if newest.get(&key).is_some_and(|(seen, _)| *seen >= t) {
                continue;
            }
            newest.insert(key, (t, signal[i].clone()));
        }
    }
    let me = crate::auth::norm_id(me);
    let mut out: HashMap<String, (usize, usize, Option<String>)> = HashMap::new();
    for ((target, giver), (_, signal)) in newest {
        let v = out.entry(target).or_default();
        match signal.as_str() {
            "positive" => v.0 += 1,
            _ => v.1 += 1,
        }
        if giver == me {
            v.2 = Some(signal);
        }
    }
    Ok(out)
}

/// A person's newest vote on a fact or skill: when, its signal, its reason, and the episodes it was given on.
type Vote = (i64, String, Option<String>, Vec<String>);

/// The feedback on `facts` as `who` may see it: for each fact they can read that has any, its tally. A fact
/// whose episodes they can't all read shows none. `checks_count`: whether the flags served-fact checks gave count.
pub async fn tallies(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    facts: &[(String, Vec<String>)],
    checks_count: bool,
) -> Result<HashMap<String, Tally>> {
    if facts.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = store.side_rows(&scope.namespace(), FEEDBACK).await?;
    if rows.is_empty() {
        return Ok(HashMap::new());
    }
    let wanted: HashMap<&str, &Vec<String>> =
        facts.iter().map(|(f, eps)| (f.as_str(), eps)).collect();
    // An unrelated vote (including feedback on a skill) can't contribute. Check just
    // the target column before asking for a fresh visibility build. A match still
    // needs every commit, deletion and reader check below.
    if !rows.iter().any(|b| {
        let ids = crate::text(b, "fact_id").expect("fact_id");
        (0..ids.len()).any(|i| wanted.contains_key(ids.value(i)))
    }) {
        return Ok(HashMap::new());
    }
    let vis = store.visibility(scope, MAIN).await?;
    // The newest vote per (fact, giver).
    let mut newest: BTreeMap<(String, String), Vote> = BTreeMap::new();
    for b in rows.iter() {
        let (commit, fact, giver, signal, episodes) = (
            strings(b, "commit_id"),
            strings(b, "fact_id"),
            strings(b, "giver"),
            strings(b, "signal"),
            strings(b, "episodes"),
        );
        let reason = optional_strings(b, "reason");
        let at = timestamps(b, "recorded_at");
        for i in 0..b.num_rows() {
            // A served-fact check's flag counts only where the checks are on (`crate::served_checks::on`).
            let checks = || {
                reason[i]
                    .as_deref()
                    .is_some_and(|r| r.starts_with(crate::served_checks::REASON))
            };
            if !wanted.contains_key(fact[i].as_str())
                || (!checks_count && checks())
                || !vis.committed.contains(&commit[i])
                || split_list(&episodes[i]).iter().any(|e| vis.is_gone(e))
            {
                continue;
            }
            let t = at[i].unwrap_or_default();
            let key = (fact[i].clone(), crate::auth::norm_id(&giver[i]));
            if newest.get(&key).is_some_and(|(seen, ..)| *seen >= t) {
                continue;
            }
            newest.insert(
                key,
                (
                    t,
                    signal[i].clone(),
                    reason[i].clone(),
                    split_list(&episodes[i]),
                ),
            );
        }
    }
    let mut out: HashMap<String, (Tally, Vec<(i64, String)>)> = HashMap::new();
    for ((fact, _), (t, signal, reason, cited)) in newest {
        // Shown only with the fact itself: to a reader who may read every episode it cites, and every one the vote
        // was given on (a vote names what it was read on: never shown beside something else of the same id).
        let readable = wanted[fact.as_str()]
            .iter()
            .chain(&cited)
            .all(|e| vis.can_see_episode(e, who));
        if !readable {
            continue;
        }
        let (tally, reasons) = out.entry(fact).or_default();
        match signal.as_str() {
            "positive" => tally.positive += 1,
            "negative" => tally.negative += 1,
            _ => tally.very_negative += 1,
        }
        if let Some(r) = reason {
            reasons.push((t, r));
        }
    }
    Ok(out
        .into_iter()
        .map(|(f, (mut tally, mut reasons))| {
            reasons.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
            tally.reasons = reasons.into_iter().map(|(_, r)| r).collect();
            (f, tally)
        })
        .collect())
}

/// Moves each person's newest vote on `from` to `to`, resting on `episodes`, as they gave it: an imported skill retired
/// for its repository's twin ([`crate::skill_review`]) leaves its votes to that one. A vote someone gave `to` since is
/// theirs to keep. Answers how many moved.
pub(crate) async fn move_votes(
    store: &Store,
    scope: &Scope,
    from: &str,
    to: &str,
    episodes: &[String],
) -> Result<usize> {
    let rows = store.side_rows(&scope.namespace(), FEEDBACK).await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let vis = store.visibility(scope, MAIN).await?;
    // The newest vote of each person on each of the two: (when, who as given, signal, reason).
    type Newest = BTreeMap<String, (i64, String, String, Option<String>)>;
    let (mut on_from, mut on_to): (Newest, Newest) = Default::default();
    for b in rows.iter() {
        let (commit, fact, giver, signal, eps) = (
            strings(b, "commit_id"),
            strings(b, "fact_id"),
            strings(b, "giver"),
            strings(b, "signal"),
            strings(b, "episodes"),
        );
        let (reason, at) = (optional_strings(b, "reason"), timestamps(b, "recorded_at"));
        for i in 0..b.num_rows() {
            let into = match fact[i].as_str() {
                f if f == from => &mut on_from,
                f if f == to => &mut on_to,
                _ => continue,
            };
            if !vis.committed.contains(&commit[i])
                || split_list(&eps[i]).iter().any(|e| vis.is_gone(e))
            {
                continue;
            }
            let t = at[i].unwrap_or_default();
            let key = crate::auth::norm_id(&giver[i]);
            if into.get(&key).is_some_and(|(seen, ..)| *seen >= t) {
                continue;
            }
            into.insert(
                key,
                (t, giver[i].clone(), signal[i].clone(), reason[i].clone()),
            );
        }
    }
    let mut moved = 0;
    for (key, (t, giver, signal, reason)) in on_from {
        if on_to.get(&key).is_some_and(|(since, ..)| *since >= t) {
            continue;
        }
        store
            .write_feedback(scope, &giver, to, &signal, reason.as_deref(), episodes)
            .await?;
        moved += 1;
    }
    Ok(moved)
}

/// The feedback table's reads and writes on a [`Store`] (an inherent impl until the store moved to memstore-core).
pub(crate) trait StoreFeedback {
    async fn write_feedback(
        &self,
        scope: &Scope,
        giver: &str,
        fact_id: &str,
        signal: &str,
        reason: Option<&str>,
        episodes: &[String],
    ) -> Result<()>;
    async fn feedback_rows_since(&self, scope: &Scope, giver: &str, since: i64) -> Result<usize>;
}

impl StoreFeedback for Store {
    /// Votes `giver` gave in the scope since `since` (µs).
    async fn feedback_rows_since(&self, scope: &Scope, giver: &str, since: i64) -> Result<usize> {
        let rows = self.side_rows(&scope.namespace(), FEEDBACK).await?;
        Ok(rows
            .iter()
            .map(|b| {
                strings(b, "giver")
                    .iter()
                    .zip(timestamps(b, "recorded_at"))
                    .filter(|(g, t)| g.as_str() == giver && t.is_some_and(|t| t >= since))
                    .count()
            })
            .sum())
    }

    async fn write_feedback(
        &self,
        scope: &Scope,
        giver: &str,
        fact_id: &str,
        signal: &str,
        reason: Option<&str>,
        episodes: &[String],
    ) -> Result<()> {
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        let id = uuid::Uuid::new_v4().to_string();
        #[cfg(debug_assertions)]
        crate::pause_here("pause_before_bodies").await?;
        let table = self.write_target(&ns, FEEDBACK).await?;
        let rows_at = crate::RowsAt::now();
        let one = |v: &str| -> ArrayRef { Arc::new(StringArray::from(vec![v.to_string()])) };
        append(
            &*self.catalog(),
            &table,
            vec![
                ("commit_id", one(&id)),
                ("fact_id", one(fact_id)),
                ("giver", one(giver)),
                ("signal", one(signal)),
                (
                    "reason",
                    Arc::new(StringArray::from(vec![reason.map(String::from)])),
                ),
                ("episodes", one(&episodes.join(","))),
                ("recorded_at", ts([Some(now_micros())].into_iter())),
            ],
            OnConflict::Recommit,
        )
        .await?;
        self.invalidate(&ns, FEEDBACK);
        self.append_ledger(
            &id,
            scope,
            MAIN,
            &format!("feedback:{giver}"),
            &|l: &Ledger| rows_at.in_time().map(|()| l.heads(MAIN)),
        )
        .await?;
        Ok(())
    }
}
