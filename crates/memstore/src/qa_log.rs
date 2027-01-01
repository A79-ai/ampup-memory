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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

use anyhow::Result;
use arrow_array::{ArrayRef, Float64Array, StringArray};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::late::Landing;
use crate::{
    FactId, Ledger, MAIN, OnConflict, Principal, QA_LOG, Scope, SharedStr, Store, View, appended,
    join_fact_ids, now_micros, optional_f64, optional_strings, split_fact_ids, split_list, strings,
    timestamps, ts,
};

/// Longest question kept, in characters.
pub(crate) const MAX_QUESTION: usize = 4_000;

/// `text` as an entry's question: whole when it fits [`MAX_QUESTION`], else its first characters and an ellipsis.
pub(crate) fn as_question(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= MAX_QUESTION {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(MAX_QUESTION - 1).collect();
    cut.push('…');
    cut
}
/// Longest answer kept, in characters.
const MAX_ANSWER: usize = 20_000;
/// Most fact ids one answer may cite.
const MAX_CITED: usize = 100;
/// Most entries (answers, runs, ratings and rewards) one person may log in a scope in a day:
/// `AMPUP_MEMORY_LOG_PER_DAY`, default 50,000.
fn max_per_day() -> usize {
    crate::settings::LOG_PER_DAY.get()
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
///
/// Its lists (here and in its [`SessionPart`]) are each behind an `Arc`, shared with the other rows decoded at once that
/// hold the same list ([`Pool`]): an entry's rows repeat them from step to step. A writer changes one through
/// `Arc::make_mut`, which copies a shared list first, so no change reaches a row that holds it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Logged {
    pub answer_id: String,
    pub asker: String,
    pub goal: Option<SharedStr>,
    /// Shared with the entry's other rows decoded at once (`Pool`): a session's every row repeats it.
    pub question: SharedStr,
    pub answer: Option<SharedStr>,
    pub rating: Option<SharedStr>,
    pub cited: Arc<Vec<FactId>>,
    /// The episodes the cited facts come from.
    pub episodes: Arc<Vec<String>>,
    /// When it was first logged (µs).
    pub asked_at: i64,
    /// `run` for a run's entry (`record_run`); none for an answer.
    pub kind: Option<SharedStr>,
    /// A run's reward, -1 to 1, once its outcome is known (`reward_run`), and why.
    pub reward: Option<f64>,
    pub reward_reason: Option<SharedStr>,
    /// A session's (`kind` `session`, [`crate::sessions`]): what it ran in, its arm, the advice served and
    /// withheld, the conversation so far, when it ended, the judge's verdicts and its transcript's ACL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionPart>,
    /// When its newest row was written (µs): a session's last activity.
    #[serde(skip)]
    pub updated_at: i64,
    /// On a session's row the server wrote on its own (closing it idle, its counts, grades and verdicts), when the
    /// row it was made from stood ([`Logged::stands_at`]): a step written after that one stands over it, whichever
    /// was written first. None on a step's.
    #[serde(skip)]
    pub made_from_at: Option<i64>,
}

impl Logged {
    /// When this row stands among its entry's rows of the same end ([`Logged::end_rank`]): when it was written, or
    /// just past the row it was made from.
    pub(crate) fn stands_at(&self) -> i64 {
        self.made_from_at.map_or(self.updated_at, |t| t + 1)
    }

    /// How the end this row holds ranks against another row of its session ([`Ended::rank`]), 0 while it is open. A
    /// session the server closed on its own with nothing in it ([`Logged::made_from_at`]) is open again with any step.
    pub(crate) fn end_rank(&self) -> u8 {
        let ended = self.session.as_ref().filter(|s| s.ended_at.is_some());
        match ended.and_then(|s| s.ended()) {
            Some(Ended::Empty) if self.made_from_at.is_some() => 0,
            e => e.map_or(0, Ended::rank),
        }
    }

    /// Whether this row, as the log has it, stands over `held`, a row of the same session a server holds for its next
    /// flush: `held` was made from an earlier row than this one, or this one's end outranks its own.
    pub(crate) fn stands_past(&self, held: &Logged) -> bool {
        self.end_rank() > held.end_rank()
            || self.end_rank() == held.end_rank()
                && held.made_from_at.is_some()
                && self.stands_at() > held.stands_at()
    }
}

/// Whether `l` is the engine's own record rather than something a person asked or ran: a dream job
/// ([`crate::dream_jobs`]), a digest's send or subscription ([`crate::digest`]), or why a dream or a team share
/// decided something ([`crate::dream::REASON_KIND`]). None is anyone's activity.
pub fn internal(l: &Logged) -> bool {
    matches!(
        l.kind.as_deref(),
        Some(crate::dream_jobs::KIND | crate::digest::KIND | crate::dream::REASON_KIND)
    )
}

/// A session's own part of its entry.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SessionPart {
    pub harness: Option<SharedStr>,
    /// `advice`, or `holdout` (advice routed but withheld, for comparison).
    pub arm: SharedStr,
    pub served: Arc<Vec<String>>,
    pub withheld: Arc<Vec<String>>,
    /// The episode holding the conversation so far, while the session is open.
    #[serde(skip)]
    pub conversation: Option<SharedStr>,
    pub ended_at: Option<i64>,
    /// The judge's verdicts as JSON, once judged.
    pub verdicts: Option<SharedStr>,
    #[serde(skip)]
    pub acl: Arc<Vec<String>>,
    /// How it ended, once it has ([`Ended`]; read it with [`SessionPart::ended`]).
    pub ended_by: Option<SharedStr>,
    /// The advice ops fired mid-run (`crate::sessions::fire`), each `<kind>:<tool>:<situation>:<op>`.
    #[serde(default)]
    pub fires: Arc<Vec<String>>,
    /// The branch its writes land on, where its org gives each session one (`session_branches`): made on its
    /// first write, merged into main once it ends ([`crate::sessions::branch_of`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<SharedStr>,
    /// The version of each note it was served: note key → the note document's episode id when served
    /// ([`crate::sessions::judge`] reads that one, not the note as it is now).
    ///
    /// Shared with the session's other rows decoded at once that hold the same (`Pool`): it rarely changes after the
    /// session's first steps.
    #[serde(default, skip_serializing_if = "no_versions")]
    pub served_versions: Arc<BTreeMap<String, String>>,
    /// What each advice lookup in it came to, its newest [`crate::advice_lookups::MAX`]: served, or why not
    /// (`crate::advice_lookups`).
    ///
    /// Each shared with the session's other rows decoded at once that hold it (`Pool`): every row of a session
    /// holds every lookup made in it so far.
    #[serde(default, skip_serializing_if = "no_items")]
    pub lookups: Arc<Vec<Arc<crate::advice_lookups::Lookup>>>,
    /// The pull requests it opened or pushed to, each with what later came of it (`crate::session_prs`): an outcome
    /// advice learns from before any model's reading.
    #[serde(default, skip_serializing_if = "no_items")]
    pub prs: Arc<Vec<crate::session_prs::Pr>>,
    /// The harness's own id for the conversation it ran in (`start_session`'s `thread`): the sessions one
    /// conversation was split into (at a compaction, or after it went idle) share it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<SharedStr>,
    /// Where an eval runs it (`start_session`'s `split`): `train`, which teaches advice by the reward its caller
    /// gives, or `test`, which reads advice and teaches nothing ([`crate::sessions::split`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<SharedStr>,
    /// The repository it ran in, by name, lowercased (`start_session`'s `repo`, [`crate::advice::repo_key`]): a
    /// line of advice learned only from sessions in one repository is served only in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<SharedStr>,
    /// The skills its agent loaded itself (a Claude Code `Skill` call), by name, read from its transcript as it
    /// ended ([`crate::skill_review::uses_in`]).
    #[serde(default, skip_serializing_if = "no_items")]
    pub skills: Arc<Vec<String>>,
    /// What its model calls used, as its hook client read them from the harness's transcript at its end
    /// ([`crate::session_usage`]): none where none was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Box<crate::session_usage::Usage>>,
    /// The connectors' costly answers its agent read, by connector and tool, counted from its trace as it ended
    /// ([`crate::extract::answers::tally`]): names and counts alone, what Home's connector panel sums.
    #[serde(default, skip_serializing_if = "no_items")]
    pub answers: Arc<Vec<crate::extract::answers::Answered>>,
    /// What it was about where neither routing nor the learn said ([`crate::session_topics`]): one of its team's
    /// kinds of task as the decisions model picked it from its first request, a situation's key
    /// (`category/situation`) or a category's slug alone; empty where none fitted. None until asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<SharedStr>,
    /// Where in its conversation it ran, where the conversation was cut into one session per task
    /// ([`crate::task_turns`]): the task it follows and its stretch of the harness's transcript. None for a session
    /// that is its conversation whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<Box<Span>>,
    /// The name its harness gave the conversation (Claude Code's own title, or the person's `/rename`), as its hook
    /// client read it from the transcript ([`crate::sessions::name_arg`]): none where it gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<SharedStr>,
    /// What memory's reads stood in for in it, by kind of read, as Home's reuse counts them
    /// ([`crate::fact_reuse::of_session`]): counts and episode ids alone, kept as it ends. None where it ended before
    /// these were kept, or hasn't ended. Boxed, as `usage` is: most rows have none, and the entry stays in the
    /// allocator's 512-byte class ([`Pool`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse: Option<Box<BTreeMap<String, crate::fact_reuse::Kind>>>,
    /// Its handover arm, drawn at its start apart from its advice arm, and the recent sessions of its person's its
    /// start handed it, or withheld in that arm's holdout ([`crate::sessions::hand_over`]). None on a row from before
    /// it was kept. Shared with the session's other rows decoded at once (`Pool`), as it rarely changes after its start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handover: Option<Arc<crate::sessions::Handover>>,
    /// What its advice arm withholds, as drawn at its start while a holdout ran in its scope
    /// ([`crate::sessions::ARM_VERSION`]): 2, the holdout arm is handed nothing memory holds. None where no holdout
    /// ran, and on a row from before (whose holdout arm withheld the team's notes alone).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arm_version: Option<u8>,
    /// The session's own records its person forgot with some of its conversation: on the row the server wrote then
    /// ([`crate::sessions::keep_without`]), and carried by every row made from it. Once a record of a session is
    /// forgotten, only a row naming it here stands ([`Pass`]). No caller sets it.
    #[serde(skip)]
    pub replaces: Arc<Vec<String>>,
}

/// A session's place in its conversation, as one task of several ([`crate::task_turns`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Span {
    /// The session of the task before it in the same conversation (`start_session`'s `after`): its owner's, in the
    /// same thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// The harness transcript's entries it covers, from `from` up to `to` (not included): where its code traces are
    /// (`crate::transcripts`' parts and the advice traces, kept per conversation by entry). `to` is set when the
    /// next task cut it off; a session that ran to its conversation's end has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<u64>,
}

fn no_versions(v: &Arc<BTreeMap<String, String>>) -> bool {
    v.is_empty()
}

fn no_items<T>(v: &Arc<Vec<T>>) -> bool {
    v.is_empty()
}

impl SessionPart {
    /// How the session ended: None while it is open, or when its row names an ending this engine doesn't know.
    pub fn ended(&self) -> Option<Ended> {
        self.ended_by.as_deref().and_then(Ended::parse)
    }

    /// Ends it `how`, as its row says from now on.
    pub fn end_as(&mut self, how: Ended) {
        self.ended_by = Some(how.as_str().into());
    }
}

/// How a session ended: its row's `ended_by`, spelled as [`Ended::as_str`] says. A value no variant names (a row
/// from a newer engine) is kept as it is and read as no ending ([`SessionPart::ended`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// Its agent ended it (`end_session`, or its hook).
    Agent,
    /// The server ended it once it went idle: its owner may still come back to it.
    Idle,
    /// Its run kept no transcript (`end_session` with `discard`).
    Discarded,
    /// Nothing was asked in it and nothing kept, whoever ended it.
    Empty,
    /// Its hook ended it where the person's next message started a new task in the same conversation
    /// ([`crate::task_turns`]): the next task's session follows it.
    Cut,
}

impl Ended {
    pub fn as_str(self) -> &'static str {
        match self {
            Ended::Agent => "agent",
            Ended::Idle => "idle",
            Ended::Discarded => "discarded",
            Ended::Empty => "empty",
            Ended::Cut => "cut",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "agent" => Some(Ended::Agent),
            "idle" => Some(Ended::Idle),
            "discarded" => Some(Ended::Discarded),
            "empty" => Some(Ended::Empty),
            "cut" => Some(Ended::Cut),
            _ => None,
        }
    }

    /// Whether the end is final: an idle end is the only one its owner can resume, and the log ranks a final end
    /// over any later row of the session.
    pub fn is_final(self) -> bool {
        match self {
            Ended::Idle => false,
            Ended::Agent | Ended::Discarded | Ended::Empty | Ended::Cut => true,
        }
    }

    /// How one end of a session outranks another written for it on another server: any final end over an idle one,
    /// and a final end that keeps the session (its agent's, a cut, or found empty) over a discard. A discard comes
    /// from a hook that took the session for a second one it opened: one sent where the session's real end wasn't
    /// seen yet never undoes that end.
    pub fn rank(self) -> u8 {
        match self {
            Ended::Idle => 0,
            Ended::Discarded => 1,
            Ended::Agent | Ended::Empty | Ended::Cut => 2,
        }
    }

    /// Whether the session is one of its person's day's, the activity's and the judge's: not one that kept nothing
    /// (discarded) or had nothing asked in it (empty).
    pub fn counts(self) -> bool {
        match self {
            Ended::Agent | Ended::Idle | Ended::Cut => true,
            Ended::Discarded | Ended::Empty => false,
        }
    }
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
        // A session's row as it stands, one held for the next flush included: a session just ended is rated at once.
        let Some(was) = crate::sessions::list_where(store, scope, |l| {
            l.answer_id == id && l.asker == who.user() && !internal(l)
        })
        .await?
        .into_iter()
        .next() else {
            return Err(refuse(format!("no answer {id} that you logged")));
        };
        // A session's rating goes onto its row as held, so the flush that writes the row keeps it.
        if was.session.is_some() {
            let mut l = Arc::unwrap_or_clone(was);
            l.rating = Some(rating.into());
            crate::sessions::rated(store, scope, who.user(), vec![l]);
            return Ok(id.to_string());
        }
        store
            .write_qa(
                scope,
                who.user(),
                &Logged {
                    rating: Some(rating.into()),
                    ..Arc::unwrap_or_clone(was)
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
    let mut l = checked_all(store, scope, who, &[args], None)
        .await?
        .remove(0);
    l.rating = rating.map(SharedStr::from);
    Ok(l)
}

/// An entry's own fields, checked without reading the store.
struct Fields<'a> {
    question: &'a str,
    answer: Option<&'a str>,
    cited: BTreeSet<FactId>,
    goal: Option<&'a str>,
}

fn fields(args: &Value) -> Result<Fields<'_>> {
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
    let cited: BTreeSet<FactId> = match &args["cited"] {
        Value::Array(a) => a
            .iter()
            .map(|v| v.as_str().map(|s| FactId::from(s.trim())))
            .collect::<Option<_>>()
            .ok_or_else(|| refuse("cited is a list of fact ids".into()))?,
        Value::Null => BTreeSet::new(),
        _ => return Err(refuse("cited is a list of fact ids".into())),
    };
    if cited.len() > MAX_CITED {
        return Err(refuse(format!("at most {MAX_CITED} cited facts")));
    }
    // A `goal`, from before goals were retired, is accepted and no longer kept.
    let goal = None;
    Ok(Fields {
        question,
        answer,
        cited,
        goal,
    })
}

/// A refusal about the `i`th of a batch's entries, said of it as `<label>[i]: ...`; with no label (one entry, not
/// a batch), as is.
pub(crate) fn of_item(label: Option<&str>, i: usize, e: anyhow::Error) -> anyhow::Error {
    match (label, e.downcast_ref::<Refused>()) {
        (Some(l), Some(r)) => Refused(format!("{l}[{i}]: {}", r.0)).into(),
        _ => e,
    }
}

/// Entries checked as [`checked`] checks one, all before any is written: one read of the facts they cite, one of
/// each goal they name. A refusal names the entry it is about ([`of_item`]).
async fn checked_all(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    entries: &[&Value],
    label: Option<&str>,
) -> Result<Vec<Logged>> {
    let refuse = |m: String| -> anyhow::Error { Refused(m).into() };
    let fields: Vec<Fields> = entries
        .iter()
        .enumerate()
        .map(|(i, a)| fields(a).map_err(|e| of_item(label, i, e)))
        .collect::<Result<_>>()?;
    // Only facts the caller may read: the log never names one its writer couldn't see. Unknown and unreadable
    // ids are refused alike, so the answer says nothing about facts the caller can't see.
    let all: BTreeSet<FactId> = fields
        .iter()
        .flat_map(|f| f.cited.iter().cloned())
        .collect();
    let seen = if all.is_empty() {
        Default::default()
    } else {
        store.facts_seen(scope, who, &all).await?
    };
    for (i, f) in fields.iter().enumerate() {
        let not_yours: Vec<String> = f
            .cited
            .iter()
            .filter(|id| !seen.contains_key(*id))
            .map(String::from)
            .collect();
        if !not_yours.is_empty() {
            return Err(of_item(
                label,
                i,
                refuse(format!(
                    "not facts you can read in {scope}: {}",
                    not_yours.join(", ")
                )),
            ));
        }
    }
    Ok(fields
        .into_iter()
        .map(|f| {
            let episodes: BTreeSet<String> = f
                .cited
                .iter()
                .filter_map(|id| seen.get(id))
                .flat_map(|fact| fact.source_episodes.iter().map(String::from))
                .collect();
            Logged {
                answer_id: uuid::Uuid::new_v4().to_string(),
                asker: who.user().to_string(),
                goal: f.goal.map(SharedStr::from),
                question: f.question.into(),
                answer: f.answer.map(SharedStr::from),
                cited: Arc::new(f.cited.into_iter().collect()),
                episodes: Arc::new(episodes.into_iter().collect()),
                asked_at: now_micros(),
                ..Default::default()
            }
        })
        .collect())
}

/// Checks an entry as [`log`] would, writing nothing.
pub async fn check(store: &Store, scope: &Scope, who: &Principal, args: &Value) -> Result<()> {
    checked(store, scope, who, args, None).await.map(|_| ())
}

/// Checks a batch's entries as [`log`] would check each, writing nothing; a refusal names its entry
/// ([`of_item`]).
pub async fn check_all(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    entries: &[&Value],
    label: Option<&str>,
) -> Result<()> {
    checked_all(store, scope, who, entries, label)
        .await
        .map(|_| ())
}

/// The window the day's most entries is counted over (µs).
const DAY_MICROS: i64 = 86_400_000_000;

/// How old a count may be before a refusal from it also counts again, in the background: an admin clearing empty
/// sessions on another server takes rows off a count, and another server may have counted since. A refusal from an
/// older count is still answered at once (rows are only ever added, so a count only grows until one leaves the day's
/// window), and the next is answered from the new count. Sessions started ([`Cap::Sessions`]) are counted only in a
/// session's start, so their count is not answered past this; their cap is never the lower one by default, each
/// session being an entry of the log too.
const CAPPED_RECHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// How old a count of the day's entries may be and still refuse a session's start before it reads anything, when no
/// count since could be made (the log can't be read): a caller backs off an hour at most ([`capped`]'s refusal says
/// until when), so each of their tries in that time finds a newer count.
const CAPPED_KEPT: std::time::Duration = std::time::Duration::from_secs(3_600);

/// How long before a capped caller's next entry fits the day's entries are counted again, so the try they make
/// then (told to wait until it) is answered from a count that holds what they added meanwhile.
const RECOUNT_LEAD: std::time::Duration = std::time::Duration::from_secs(10);

/// A most a day a session's start is refused at: the log's entries ([`max_per_day`]), or the sessions started
/// (`AMPUP_MEMORY_SESSIONS_PER_DAY`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Cap {
    Entries,
    Sessions,
}

/// Per scope (namespace), user and cap reached: until when (µs) one more fits, the most, and when that was counted.
type Capped = HashMap<(String, String, Cap), (i64, usize, std::time::Instant)>;

/// Who in which scope is at which most a day ([`Capped`]): set by [`entries_cap`], [`count_entries`] and by a
/// session's start, read by [`capped`] before a session's start reads anything.
static CAPPED: std::sync::LazyLock<std::sync::Mutex<Capped>> =
    std::sync::LazyLock::new(Default::default);

/// Notes whether one more entry or session (`cap`) from `user` would pass the day's most (`max`), given when each of
/// theirs in the window was recorded (`times`, oldest first): then until the oldest one that must leave the window has.
pub(crate) fn note_capped(scope: &Scope, user: &str, cap: Cap, times: &[i64], max: usize) {
    let key = (scope.namespace(), user.to_string(), cap);
    let mut capped = CAPPED.lock().unwrap();
    match times.get(times.len().saturating_sub(max)) {
        Some(t) if times.len() >= max => {
            capped.insert(key, (t + DAY_MICROS, max, std::time::Instant::now()));
        }
        _ => {
            capped.remove(&key);
        }
    }
    // Entries past their time go with each note, so the map holds only who is capped now.
    let now = now_micros();
    capped.retain(|_, (until, _, _)| *until > now);
}

/// Forgets every count in `scope`: rows were taken off them here (an admin cleared empty sessions), so a caller
/// counted at a most a day may be under it now. Their next session's start counts again.
pub(crate) fn forget_counts(scope: &Scope) {
    let ns = scope.namespace();
    CAPPED.lock().unwrap().retain(|(n, _, _), _| *n != ns);
}

/// When `user` is at a most a day in `scope` as last counted here: the refusal and the seconds until one more fits
/// (the later of the two caps when both are reached). Reads nothing: for refusing a capped caller's next session
/// before the request does any other work. A count of the entries is answered for up to [`CAPPED_KEPT`], of the
/// sessions for [`CAPPED_RECHECK`]; [`recount_later`] keeps the first fresh.
pub(crate) fn capped(scope: &Scope, user: &str) -> Option<(String, u64)> {
    let now = now_micros();
    let (cap, max, left) = {
        let all = CAPPED.lock().unwrap();
        [Cap::Entries, Cap::Sessions]
            .into_iter()
            .filter_map(|cap| {
                let (until, max, at) = *all.get(&(scope.namespace(), user.to_string(), cap))?;
                let kept = match cap {
                    Cap::Entries => CAPPED_KEPT,
                    Cap::Sessions => CAPPED_RECHECK,
                };
                (until > now && at.elapsed() < kept).then_some((cap, max, until - now))
            })
            .max_by_key(|(_, _, left)| *left)?
    };
    let secs = (left as u64).div_ceil(1_000_000);
    let what = match cap {
        Cap::Entries => "logged",
        Cap::Sessions => "started",
    };
    let things = match cap {
        Cap::Entries => "entries",
        Cap::Sessions => "sessions",
    };
    Some((
        format!(
            "daily cap reached, retry after {secs} s: {user} has {what} {max} or more {things} in {scope} today, \
             the most a day"
        ),
        secs,
    ))
}

/// Per scope (namespace) and user, the count of their entries being made: one at a time, and a caller that finds one
/// running takes its outcome rather than counting again.
type Counting = HashMap<(String, String), Arc<tokio::sync::Mutex<Option<std::time::Instant>>>>;

static COUNTING: std::sync::LazyLock<std::sync::Mutex<Counting>> =
    std::sync::LazyLock::new(Default::default);

/// Counts `user`'s entries in `scope` today and notes whether one more would pass the most a day ([`note_capped`]),
/// unless a count began after `asked` (one already running when this was asked is waited for and taken instead).
pub(crate) async fn count_entries(
    store: &Store,
    scope: &Scope,
    user: &str,
    asked: std::time::Instant,
) -> Result<()> {
    let gate = COUNTING
        .lock()
        .unwrap()
        .entry((scope.namespace(), user.to_string()))
        .or_default()
        .clone();
    let mut last = gate.lock().await;
    if last.is_some_and(|began| began >= asked) {
        return Ok(());
    }
    let began = std::time::Instant::now();
    let times = store
        .qa_row_times_since(scope, user, now_micros() - DAY_MICROS)
        .await?;
    note_capped(scope, user, Cap::Entries, &times, max_per_day());
    *last = Some(began);
    Ok(())
}

/// When the counts of capped callers' entries are due, per scope (namespace) and user: one sleeping count each.
type Recounts = HashMap<(String, String), Vec<std::time::Instant>>;

static RECOUNTS: std::sync::LazyLock<std::sync::Mutex<Recounts>> =
    std::sync::LazyLock::new(Default::default);

/// After a refusal of `user`'s session at the day's most entries: their entries are counted again in the background,
/// now if their count is past [`CAPPED_RECHECK`], and just before the next one fits if that is within
/// [`CAPPED_KEPT`], so the refusal of their next try never has to count before answering.
pub(crate) fn recount_later(store: &Store, scope: &Scope, user: &str) {
    let key = (scope.namespace(), user.to_string());
    let Some((until, _, at)) = CAPPED
        .lock()
        .unwrap()
        .get(&(key.0.clone(), key.1.clone(), Cap::Entries))
        .copied()
    else {
        return;
    };
    let now = std::time::Instant::now();
    let left = std::time::Duration::from_micros((until - now_micros()).max(0) as u64);
    let mut due = vec![];
    if at.elapsed() >= CAPPED_RECHECK {
        due.push(now);
    }
    if left <= CAPPED_KEPT {
        due.push(now + left.saturating_sub(RECOUNT_LEAD));
    }
    for when in due {
        {
            let mut recounts = RECOUNTS.lock().unwrap();
            let set = recounts.entry(key.clone()).or_default();
            if set
                .iter()
                .any(|w| w.max(&when).duration_since(*w.min(&when)) < RECOUNT_LEAD)
            {
                continue;
            }
            set.push(when);
        }
        let (store, scope, id) = (store.clone(), scope.clone(), key.clone());
        tokio::spawn(async move {
            tokio::time::sleep_until(when.into()).await;
            {
                let mut recounts = RECOUNTS.lock().unwrap();
                if let Some(set) = recounts.get_mut(&id) {
                    set.retain(|w| *w != when);
                    if set.is_empty() {
                        recounts.remove(&id);
                    }
                }
            }
            if let Err(e) = count_entries(&store, &scope, &id.1, when).await {
                eprintln!("counting {}'s entries in {scope} again failed: {e:#}", id.1);
            }
        });
    }
}

/// Refused once `who` has added a day's most entries to the scope's log (answers, runs and sessions; a session's
/// steps are part of its one entry and never checked against this).
pub(crate) async fn daily_cap(store: &Store, scope: &Scope, who: &Principal) -> Result<()> {
    entries_cap(store, scope, who, 1).await
}

/// Refused when `adding` more rows would pass the day's most `who` may add to the scope's log.
pub(crate) async fn entries_cap(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    adding: usize,
) -> Result<()> {
    let times = store
        .qa_row_times_since(scope, who.user(), now_micros() - DAY_MICROS)
        .await?;
    let today = times.len();
    let max = max_per_day();
    note_capped(scope, who.user(), Cap::Entries, &times, max);
    if today + adding > max {
        let who = who.user();
        return Err(Refused(if adding == 1 {
            format!("{who} has logged {today} entries in {scope} today, the most a day")
        } else {
            format!(
                "{who} has logged {today} entries in {scope} today: {adding} more would pass the most a day, {max}"
            )
        })
        .into());
    }
    Ok(())
}

/// Refused when `adding` more runs would pass the [`max_runs_per_day`] `who` may record in the scope in a day.
/// Counted from every row ever written, forgotten and erased runs included: forgetting a run must not free its
/// place.
pub async fn runs_cap(store: &Store, scope: &Scope, who: &Principal, adding: usize) -> Result<()> {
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
    let max = max_runs_per_day();
    if ids.len() + adding > max {
        let (who, had) = (who.user(), ids.len());
        return Err(Refused(if adding == 1 {
            format!("{who} has recorded {had} runs in {scope} today, the most a day")
        } else {
            format!(
                "{who} has recorded {had} runs in {scope} today: {adding} more would pass the most a day, {max}"
            )
        })
        .into());
    }
    Ok(())
}

/// Refused when `adding` more imported runs would pass the most a scope imports in a day
/// ([`crate::runs::MAX_IMPORTED_PER_DAY`]), from every import source together. Counted as [`runs_cap`] counts a
/// person's, from every row ever written.
pub async fn imports_cap(store: &Store, scope: &Scope, adding: usize) -> Result<()> {
    let since = now_micros() - DAY_MICROS;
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
            if crate::runs::is_import(&asker[i])
                && kind[i].as_deref() == Some("run")
                && asked[i].is_some_and(|t| t >= since)
            {
                ids.insert(id[i].clone());
            }
        }
    }
    let max = crate::runs::MAX_IMPORTED_PER_DAY;
    if ids.len() + adding > max {
        return Err(Refused(format!(
            "{} runs were imported into {scope} today: {adding} more would pass the most a day, {max}; import the \
             rest tomorrow",
            ids.len()
        ))
        .into());
    }
    Ok(())
}

/// Most runs one person may record in a scope in a day: `AMPUP_MEMORY_RUNS_PER_DAY`, default 10,000, so an agent
/// that records every run it makes, for advice to learn from (`crate::advice`), isn't stopped.
fn max_runs_per_day() -> usize {
    crate::settings::RUNS_PER_DAY.get()
}

/// A run to log ([`log_runs`]).
pub struct RunEntry<'a> {
    pub id: &'a str,
    /// Its entry, as [`log`] takes one: the task as the question, the facts it used as `cited`, its goal, its
    /// outcome as the answer.
    pub entry: &'a Value,
    pub trace_episode: &'a str,
    /// The reward (-1 to 1, checked by the caller) and its reason, when the run comes with its outcome known.
    pub reward: Option<(f64, Option<&'a str>)>,
}

/// Logs runs of `who` (see [`crate::runs`]) in one commit: each its task as the question, the facts it used
/// (checked like an answer's) and its trace episode last among its episodes, so forgetting the trace drops the
/// entry too; then, for each run given with a reward, the reward's row, as [`reward`] would add it later (the
/// newest row is the entry). Runs are asked a microsecond apart in their order, so the log, and advice reading
/// runs oldest first, keep it. A refusal names its run ([`of_item`]); nothing is written then. `by` wrote them:
/// `who`, or for an import (`who` an import source, [`crate::runs::IMPORT`]) the admin or operator who sent it, whose
/// runs count toward the scope's day's imports rather than a person's caps.
pub async fn log_runs(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    by: &str,
    runs: &[RunEntry<'_>],
    label: Option<&str>,
) -> Result<()> {
    let rewards = runs.iter().filter(|r| r.reward.is_some()).count();
    if crate::runs::is_import(who.user()) {
        imports_cap(store, scope, runs.len()).await?;
    } else {
        runs_cap(store, scope, who, runs.len()).await?;
        if rewards > 0 {
            entries_cap(store, scope, who, runs.len() + rewards).await?;
        }
    }
    let entries: Vec<&Value> = runs.iter().map(|r| r.entry).collect();
    let checked = checked_all(store, scope, who, &entries, label).await?;
    let at = now_micros();
    let (mut rows, mut rewarded) = (Vec::with_capacity(runs.len() + rewards), vec![]);
    for (i, (r, mut l)) in runs.iter().zip(checked).enumerate() {
        l.answer_id = r.id.to_string();
        l.kind = Some("run".into());
        l.asked_at = at + i as i64;
        if !l.episodes.iter().any(|e| e == r.trace_episode) {
            Arc::make_mut(&mut l.episodes).push(r.trace_episode.to_string());
        }
        if let Some((reward, reason)) = r.reward {
            rewarded.push(Logged {
                reward: Some(reward),
                reward_reason: reason.map(SharedStr::from),
                ..l.clone()
            });
        }
        rows.push(l);
    }
    rows.extend(rewarded);
    store.write_qa_rows(scope, by, &rows).await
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
    reward_all(store, scope, who, &[(id, reward, reason, false)], None).await
}

/// Attaches rewards, as [`reward`] attaches one, in one commit: `(run or session id, reward, reason, person)` each,
/// in order (a run rewarded twice keeps the later). `person`: the reward is the person's own verdict on their
/// run or session, given by them at the keyboard (the hooks' `+` / `-` and outcome command), not a program's or
/// an agent's: it is also their rating (`helpful` above 0, `not_helpful` below), which advice learns from as the
/// person's word and the session judge leaves standing. A session's reward is held with its row
/// ([`crate::sessions::rated`]), so one still open keeps it through its later steps and its end, and one ended a
/// moment ago takes it before its row is written. A refusal names its item ([`of_item`]); nothing is written then.
pub async fn reward_all(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    rewards: &[(&str, f64, Option<&str>, bool)],
    label: Option<&str>,
) -> Result<()> {
    let refuse = |m: String| -> anyhow::Error { Refused(m).into() };
    for (i, (_, r, reason, person)) in rewards.iter().enumerate() {
        caller_reason(*reason).map_err(|e| of_item(label, i, e))?;
        if !(-1.0..=1.0).contains(r) {
            return Err(of_item(
                label,
                i,
                refuse(format!("reward is from -1 to 1, not {r}")),
            ));
        }
        if *person && *r == 0.0 {
            return Err(of_item(
                label,
                i,
                refuse("a person's rating is above 0 (it went well) or below (it didn't)".into()),
            ));
        }
    }
    entries_cap(store, scope, who, rewards.len()).await?;
    // With the session rows this server still holds: a session open (or ended a moment ago) isn't in the log yet.
    let mine: BTreeMap<String, Arc<Logged>> = crate::sessions::list_where(store, scope, |l| {
        l.asker == who.user() && matches!(l.kind.as_deref(), Some("run" | "session"))
    })
    .await?
    .into_iter()
    .map(|l| (l.answer_id.clone(), l))
    .collect();
    let (mut rows, mut sessions) = (vec![], vec![]);
    for (i, (id, r, reason, person)) in rewards.iter().enumerate() {
        let Some(was) = mine.get(*id) else {
            return Err(of_item(
                label,
                i,
                refuse(format!("no run or session {id} that you recorded")),
            ));
        };
        let rating = match (*person, *r > 0.0) {
            (false, _) => was.rating.clone(),
            (true, true) => Some("helpful".into()),
            (true, false) => Some("not_helpful".into()),
        };
        let row = Logged {
            reward: Some(*r),
            reward_reason: reason.map(SharedStr::from),
            rating,
            ..Logged::clone(was)
        };
        match was.kind.as_deref() == Some(crate::sessions::KIND) {
            true => sessions.push(row),
            false => rows.push(row),
        }
    }
    if !rows.is_empty() {
        store.write_qa_rows(scope, who.user(), &rows).await?;
    }
    crate::sessions::rated(store, scope, who.user(), sessions);
    Ok(())
}

/// How a reviewer's reward's reason starts ([`review`]): a person who read the trace graded it, neither its
/// recorder nor a model.
pub const REVIEWED: &str = "reviewed: ";

/// Refuses a reason a caller gives a reward that starts as the server marks its own ([`REVIEWED`], [`JUDGED`],
/// [`crate::sessions::SAID`]): what a reward's reason starts with says who gave it, so a caller writing one could pass
/// its own reward off as a reviewer's.
pub fn caller_reason(reason: Option<&str>) -> Result<()> {
    match reason.map(str::trim_start) {
        Some(r)
            if [REVIEWED, JUDGED, crate::sessions::SAID]
                .iter()
                .any(|m| r.starts_with(m)) =>
        {
            Err(crate::runs::Refused(format!(
                "a reason may not start with {:?}: the server marks its own so",
                &r[..r.find(':').map_or(0, |i| i + 1)]
            ))
            .into())
        }
        _ => Ok(()),
    }
}
/// Longest reason a reviewer gives, in characters.
const REVIEW_REASON: usize = 500;

/// Whether `l`'s reward is a reviewer's ([`review`]).
pub fn reviewed(l: &Logged) -> bool {
    l.reward.is_some()
        && l.reward_reason
            .as_deref()
            .is_some_and(|r| r.starts_with(REVIEWED))
}

/// A reviewer's grade of a run, or of a session that has ended, whoever in `scope` recorded it (the org admins'
/// `/admin {op: "review_conversation"}`; the caller has checked who may): `reward` is 1 or -1, and a -1 comes with
/// what went wrong, which is what a note is learned from. It is a row of the entry, written by `actor`, its reason
/// starting [`REVIEWED`]. The newest review stands over every row of the entry that isn't one ([`list`]): a row
/// rewritten from a read taken before the review landed (a session's step, the judge's verdicts, a PR event)
/// never drops it, and a recorder's later `reward_run` doesn't replace it; a later review does. A session still
/// open is refused: it is graded once it has ended. Returns the entry as it now stands.
pub async fn review(
    store: &Store,
    scope: &Scope,
    actor: &str,
    id: &str,
    reward: f64,
    reason: Option<&str>,
) -> Result<Logged> {
    let refuse = |m: String| -> anyhow::Error { Refused(m).into() };
    if reward != 1.0 && reward != -1.0 {
        return Err(refuse(format!(
            "a review's reward is 1 or -1, not {reward}"
        )));
    }
    let reason = reason.map(str::trim).filter(|r| !r.is_empty());
    if reason.is_some_and(|r| r.chars().count() > REVIEW_REASON) {
        return Err(refuse(format!(
            "a review's reason is at most {REVIEW_REASON} characters"
        )));
    }
    let reason = match reason {
        Some(r) => r,
        None if reward < 0.0 => {
            return Err(refuse(
                "a -1 says what went wrong (reason): it is what advice learns from".into(),
            ));
        }
        None => "right, as a person who read the trace found it",
    };
    // Fresh, and with the session rows this server holds for its next flush over the log's: a session that has
    // ended here is reviewable before its end is written.
    store.invalidate(&scope.namespace(), QA_LOG);
    let Some(was) = crate::sessions::list_where(store, scope, |l| {
        l.answer_id == id && matches!(l.kind.as_deref(), Some("run" | "session"))
    })
    .await?
    .into_iter()
    .next() else {
        return Err(refuse(format!("no run or session {id:?} in {scope}")));
    };
    if was.session.as_ref().is_some_and(|s| s.ended_at.is_none()) {
        return Err(refuse(format!(
            "session {id} is still open: review it once it has ended"
        )));
    }
    let row = Logged {
        reward: Some(reward),
        reward_reason: Some(format!("{REVIEWED}{reason}").into()),
        ..Arc::unwrap_or_clone(was)
    };
    store.write_qa(scope, actor, &row).await?;
    Ok(row)
}

/// Who writes the engine's judgements of runs ([`judged`]), each as a row of the run's own recorder.
pub const JUDGE: &str = "advice:judge";

/// Whether row `l`, written by `actor`, may take something away from what this server kept of the pages that read
/// the log (activity, advice usage, lessons, list_advice, Home's counts), so they are worked out again on their next
/// read ([`crate::kept_answers::changed`]) rather than answered while the next is worked out. `shown` says whether the
/// log as this server holds it, before `l` is appended, has a row of `l`'s entry that counts ([`shown_before`]):
/// - every row ending a session as one that doesn't count ([`crate::sessions::discarded`]: discarded, or empty as an
///   admin's clear ends it) once anything shows of it (a task, an outcome, a transcript) and a row of it that counts
///   was logged before: the session leaves the activity and the day's count, and what was asked in it is never read
///   after its end. Of the kept answers, only the activity's and Home's leave such sessions out, so its asker's own
///   such end drops only those ([`crate::kept_answers::ended_not_counting`]): every other kept answer reads the
///   session as it read it before (lessons, advice usage and evidence never filter a discarded session), ended now,
///   and is answered while the next is worked out, as for any row the log grows by;
/// - every row one person writes for another's entry (an admin's clear ending their empty sessions, an admin naming
///   their tasks or marking them automated, a reviewer's grade replacing a reward, an admin's or operator's import of
///   runs), but
/// - not the judge's judgement of a run nobody rewarded ([`judged`]): it is written only while the run's row has no
///   reward, rating or judgement, and keeps all of that row, so it only adds.
///
/// A row its own asker writes otherwise (an ask, a step, an end that counts, a rating, a reward, a name) only adds
/// to what the pages show, or replaces what the asker said with what they say now. So does their own end that
/// doesn't count of a session that shows nothing ([`shows_nothing`]: a harness's hook opened it and closed it before
/// anything was asked): it takes away only a number, of a session nobody asked anything in. And so does their own
/// such end of a session no row of which that counts was logged before (`!shown`): a harness's subprocess (a
/// summarizer's or a review hook's `claude -p`, opened and discarded within seconds) whose rows the session buffer
/// held until both its start and its discarded end were written in the same flush. The pages that leave such a
/// session out (the activity, Home's chart of the month: the only reads that filter discarded sessions) read the
/// log as committed, never the buffer, so none of them ever showed it; the reads that do see the buffer (lessons,
/// advice usage and evidence) never filter a discarded session, so its end takes nothing from them either. It is
/// the same row, the same ACL (an end never changes who reads its session), the same reader: nothing any kept
/// answer read is gone. Such ends came every minute or two from every harness with hooks, and each dropped every
/// kept answer of the scope (Home's parts, the review lists, the Studio pages), so a visit after one waited on all
/// of them. The kept answers that read the log now see it grow, as for any row, and are answered while the next is
/// worked out ([`crate::kept_answers::Kept::get`]), never past a loss.
pub fn narrows(l: &Logged, actor: &str, shown: bool) -> bool {
    if crate::sessions::discarded(l) && !(l.asker == actor && (shows_nothing(l) || !shown)) {
        return true;
    }
    let judgement = actor == JUDGE
        && l.kind.as_deref() == Some("run")
        && l.reward_reason
            .as_deref()
            .is_some_and(|r| r.starts_with(JUDGED));
    l.asker != actor && !judgement
}

/// Of entries `ids`, those with a row that counts in `log` (the answer log's batches as this server holds them): a
/// row not ended as one that doesn't count ([`Ended::counts`]: open, idle, an agent's end, or an end a newer engine
/// named), which the pages that leave out sessions that don't count would have shown. Reads only two columns, and
/// copies only the ids it finds.
pub fn shown_before(
    log: &[arrow_array::RecordBatch],
    ids: &std::collections::HashSet<&str>,
) -> std::collections::HashSet<String> {
    use arrow_array::Array as _;
    use arrow_array::cast::AsArray as _;
    let mut shown = std::collections::HashSet::new();
    if ids.is_empty() {
        return shown;
    }
    for b in log {
        let Some(answer) = b.column_by_name("answer_id") else {
            continue;
        };
        let answer = answer.as_string::<i32>();
        // A batch from before sessions had an end has no such column: none of its rows ended.
        let ended = b.column_by_name("ended_by").map(|c| c.as_string::<i32>());
        for i in 0..answer.len() {
            let id = answer.value(i);
            if !ids.contains(id) || shown.contains(id) {
                continue;
            }
            let counts = match ended {
                Some(e) if !e.is_null(i) => Ended::parse(e.value(i)).is_none_or(Ended::counts),
                _ => true,
            };
            if counts {
                shown.insert(id.to_string());
            }
        }
    }
    shown
}

/// Whether session row `l` shows nothing anyone asked or kept: no task, no outcome, no transcript or other episode.
pub fn shows_nothing(l: &Logged) -> bool {
    l.question.trim().is_empty() && l.answer.is_none() && l.episodes.is_empty()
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
    let open: BTreeMap<String, Arc<Logged>> = list_where(store, scope, None, |l| {
        l.kind.as_deref() == Some("run")
            && l.reward.is_none()
            && l.rating.is_none()
            && !l
                .reward_reason
                .as_deref()
                .is_some_and(|r| r.starts_with(JUDGED))
    })
    .await?
    .into_iter()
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
                JUDGE,
                &Logged {
                    reward: j.reward,
                    reward_reason: Some(j.reason.as_str().into()),
                    ..Logged::clone(was)
                },
            )
            .await?;
        written += 1;
    }
    Ok(written)
}

/// The log on main, newest answer first, each answer as its newest row; only `goal`'s with one. Each entry is shared,
/// not copied: the decoded row itself, or the entry the pass built once where an answer's PRs or review change its
/// newest row ([`Pick`]), so a listing holds a pointer per answer whoever asks, however often.
///
/// Decoding the log's rows is most of what an activity, lessons or advice read costs, and a page asks for it
/// several times at once, so the decoded rows are kept per scope, by data file: a write to the log gives a new
/// snapshot, of which only the files not decoded before are decoded. What may be read
/// (committed, not retracted, not erased or forgotten) is applied to them from main's visibility as it is now, in a
/// pass shared by the calls that read the same state ([`PASSES`]): a later view of it that only knows more reads only
/// what is new to it, and any other view (a removal's) makes the pass again. Never cached by time.
/// Every row the log has, from before the org was made again or emptied too: anything handed to a model goes through
/// `crate::sessions::own_of`.
pub async fn list(store: &Store, scope: &Scope, goal: Option<&str>) -> Result<Vec<Arc<Logged>>> {
    list_where(store, scope, goal, |_| true).await
}

/// [`list`], only the entries `keep` keeps: each answer's entry as `list` gives it (its newest row with its PRs and
/// review), kept or not, so `list_where(.., f)` is `list(..)` filtered by `f`. Neither has the records that nothing is
/// to be kept of a session ([`crate::sessions::keep_none`]), which only [`list_ids`] reads. A caller after one session, one person's
/// or one kind's entries lists only those.
/// Every row the log has, from before the org was made again or emptied too: anything handed to a model goes through
/// `crate::sessions::own_of`.
pub async fn list_where(
    store: &Store,
    scope: &Scope,
    goal: Option<&str>,
    keep: impl Fn(&Logged) -> bool,
) -> Result<Vec<Arc<Logged>>> {
    let (decoded, pass) = pass_now(store, scope).await?;
    // Its entries, newest first, made of the pass once the turn is let go ([`Passed::picks`]).
    let picks = pass.picks(&decoded);
    let shown =
        |l: &Logged| !crate::sessions::says_none_kept(&l.answer_id, l.kind.as_deref()) && keep(l);
    Ok(listed(&decoded, &picks, goal, shown))
}

/// [`list`]'s entries of answers `ids` only (each answer's entry as `list` gives it, newest first), without making
/// the listing of every answer: a session's steps read their own session by its id, many times a minute each.
/// Every row the log has, from before the org was made again or emptied too: anything handed to a model goes through
/// `crate::sessions::own_of`.
pub async fn list_ids(store: &Store, scope: &Scope, ids: &[&str]) -> Result<Vec<Arc<Logged>>> {
    let (view, chunks) = snapshot(store, scope).await?;
    let mut pass = Pass::default();
    // Answers are independent. Read *every* version of each requested ID in write order:
    // an erasure can hide earlier rows, and PRs and reviews can survive a later update.
    for id in ids.iter().copied().collect::<BTreeSet<_>>() {
        let hash = ANSWER_HASH.hash_one(id);
        for (b, chunk) in chunks.iter().enumerate() {
            for i in chunk.positions(id, hash) {
                let _ = pass.read(&view, &chunks, (b, i), false);
            }
        }
    }
    crate::phases::mark("qa_log by id");
    Ok(listed(&chunks, &pass.picks(&chunks), None, |_| true))
}

/// Whether logged session `l` is of a conversation its asker forgot whole, as `vis` has it, or is a session deleted
/// from Traces by its id ([`memstore_core::deleted_session`]).
pub(crate) fn forgot(vis: &crate::Vis, l: &Logged) -> bool {
    vis.forgot_conversations() && forgotten_as(l).any(|c| vis.forgot_conversation(&c, &l.asker))
}

/// The conversations whose forgetting takes logged session `l` with it: the one it ran in, and the session by its own
/// id ([`memstore_core::deleted_session`]). None for an answer or a run.
pub(crate) fn forgotten_as(l: &Logged) -> impl Iterator<Item = String> + '_ {
    let own = l
        .session
        .as_ref()
        .map(|_| memstore_core::deleted_session(&l.answer_id));
    conversation_of(l).into_iter().chain(own)
}

/// The conversation logged session `l` ran in ([`memstore_core::conversation_of`]); None for an answer or a run.
pub(crate) fn conversation_of(l: &Logged) -> Option<String> {
    let s = l.session.as_ref()?;
    memstore_core::conversation_of(s.harness.as_deref(), s.thread.as_deref(), &l.answer_id)
}

/// Has this request's next reads of the log find what every server committed to it by now, and not only what this one
/// read last: the rows, then which of their commits landed.
pub(crate) async fn read_now(store: &Store, scope: &Scope) -> Result<()> {
    store.side_rows_now(&scope.namespace(), QA_LOG).await?;
    store.side_rows_now(crate::SYSTEM_NS, crate::LEDGER).await?;
    crate::request_wrote_to(scope);
    store.visibility(scope, MAIN).await?;
    Ok(())
}

/// The newest committed row `keep` keeps of each answer, read or not: what no listing shows too. For the server's own
/// bookkeeping alone, never what a caller is shown.
pub(crate) async fn rows_where(
    store: &Store,
    scope: &Scope,
    keep: impl Fn(&crate::Vis, &Logged) -> bool,
) -> Result<Vec<Arc<Logged>>> {
    let (view, chunks) = snapshot(store, scope).await?;
    let mut newest: HashMap<&str, &Row> = HashMap::new();
    for r in chunks.iter().flat_map(|c| c.iter()) {
        let l = &r.logged;
        if !view.is_committed(&r.commit) || !keep(&view.vis, l) {
            continue;
        }
        let rank = |r: &Row| r.rank();
        let n = newest.entry(l.answer_id.as_str()).or_insert(r);
        if rank(r) > rank(n) || rank(r) == rank(n) && r.commit < n.commit {
            *n = r;
        }
    }
    Ok(newest.into_values().map(|r| r.logged.clone()).collect())
}

/// Load the same snapshot for a single answer and a full listing. The index only
/// locates rows. Visibility always comes from the view acquired for this read.
async fn snapshot(store: &Store, scope: &Scope) -> Result<(View, Chunks)> {
    let view = store.lagging_view(scope, MAIN).await?;
    crate::phases::mark("qa_log view");
    let (_turn, rows) = rows_in_turn(store, scope).await?;
    let chunks = decoded(store, scope, rows).await?;
    Ok((view, chunks))
}

/// Only full listings update the shared pass. Keep those serialized without
/// holding the decode lock through a potentially expensive rebuild.
async fn pass_now(store: &Store, scope: &Scope) -> Result<(Chunks, Arc<Passed>)> {
    let turns = turns(scope);
    let _listing = turns.listing.lock().await;
    let (view, chunks) = snapshot(store, scope).await?;
    let pass = passed(scope, &view, &chunks);
    Ok((chunks, pass))
}

/// `scope`'s log rows and its turn ([`turns`]), the rows loaded before it, so the reads that wait for the turn share one
/// load, but held only weakly while they wait: the decode ahead lets each batch go of the columns read from its
/// decoded rows as it goes ([`decoded`]), and a read waiting with the rows as loaded kept every column of every batch
/// alive until it got its turn. Read again from the table cache when it moved past them (decoded by then, as a rule).
/// Marked once the turn is held: the wait for it (the scope's other lists ahead) apart from the decode and the pass.
async fn rows_in_turn(
    store: &Store,
    scope: &Scope,
) -> Result<(
    tokio::sync::OwnedMutexGuard<()>,
    Arc<Vec<arrow_array::RecordBatch>>,
)> {
    let ns = scope.namespace();
    let loaded = Arc::downgrade(&store.side_rows(&ns, QA_LOG).await?);
    crate::phases::mark("qa_log rows");
    let turn = turns(scope).decode.clone().lock_owned().await;
    crate::phases::mark("qa_log turn held");
    let rows = match loaded.upgrade() {
        Some(rows) => rows,
        None => store.side_rows(&ns, QA_LOG).await?,
    };
    Ok((turn, rows))
}

/// Coalesce concurrent decodes of a cold log and serialize full passes separately.
/// A listing takes the listing lock before the decode lock, never the reverse.
#[derive(Default)]
struct Turns {
    listing: tokio::sync::Mutex<()>,
    decode: Arc<tokio::sync::Mutex<()>>,
}

fn turns(scope: &Scope) -> Arc<Turns> {
    static TURNS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Arc<Turns>>>> =
        std::sync::LazyLock::new(Default::default);
    TURNS
        .lock()
        .unwrap()
        .entry(scope.to_string())
        .or_default()
        .clone()
}

/// A scope's last pass over its log ([`Pass`]), with the view and the decoded batches it read (held without keeping
/// either's state alive) and its picks.
struct Passed {
    view: crate::ViewId,
    batches: Vec<std::sync::Weak<Chunk>>,
    pass: Arc<Pass>,
    /// Made of the pass by the first read that lists it, after it let the turn go ([`Passed::picks`]).
    picks: std::sync::OnceLock<Arc<Vec<Pick>>>,
    /// What its picks are made from when it grew from a pass that had them (or had what to make them from): those
    /// picks and where the rows read since that changed an answer are ([`Pass::picks_from`]). Let go once they are
    /// made.
    base: std::sync::Mutex<Option<Base>>,
}

/// The picks of an earlier pass of the same log and view lineage, and where the rows read since that may have changed
/// an answer are.
#[derive(Clone)]
struct Base {
    before: Before,
    changed: Arc<Vec<At>>,
}

/// An earlier pass's picks: made, or that pass, whose picks a read holding it is making (or will make).
#[derive(Clone)]
enum Before {
    Made(Arc<Vec<Pick>>),
    Making(Arc<Passed>),
}

impl Passed {
    /// The pass's entries of `chunks` (the batches it read, as the read that found it holds them), newest first: as
    /// one read made them, else made here. Made after the turn is let go, not in it: every answer of the log sorted
    /// and merged (most of a turn when the pass only grew by a few rows), where each read listing the log at once
    /// (an agent's hook and a Studio page alike) waited for it in line.
    ///
    /// From the last pass's picks where this pass grew from it ([`Base`]): only the answers its new rows changed are
    /// picked again (none at all where it only knows more of main's state). Else every answer is.
    fn picks(&self, chunks: &[Arc<Chunk>]) -> Arc<Vec<Pick>> {
        if let Some(p) = self.picks.get() {
            return p.clone();
        }
        // An earlier pass's picks still being made are waited for (or made), not made again beside them: views and
        // appends come faster than every answer is picked on a busy log, and each pass made its own.
        // Taken out first: the lock is never held while an earlier pass's picks are made (a grow reads it in the turn).
        let base = self.base.lock().unwrap().clone();
        let base = base.map(|b| {
            let before = match b.before {
                Before::Made(p) => p,
                Before::Making(earlier) => earlier.picks(chunks),
            };
            (before, b.changed)
        });
        // Made once: a read that finds them being made waits for them, off the async workers as the making is.
        let many = base.is_none() && self.pass.newest.len() >= crate::running::CPU_ROWS;
        let p = crate::running::cpu(many, || {
            self.picks
                .get_or_init(|| match base {
                    Some((before, changed)) if changed.is_empty() => before,
                    Some((before, changed)) => {
                        Arc::new(self.pass.picks_from(chunks, &before, &changed))
                    }
                    None => Arc::new(self.pass.picks(chunks)),
                })
                .clone()
        });
        // Only once they are made: a pass growing from this one meanwhile takes the base instead ([`passed`]).
        self.base.lock().unwrap().take();
        crate::phases::mark("qa_log entries");
        p
    }

    /// What a pass grown from this one makes its picks from: its own picks' base where they aren't made yet, else
    /// its picks (read in that order: the base goes only once the picks are made). Where it has neither (made from
    /// the start, its picks not made yet), itself while another read holds it, to make them or wait for them: one
    /// nobody holds is taken whole ([`passed`]), and its picks are made from the start once.
    fn base_for_next(self: &Arc<Self>) -> Option<Base> {
        let base = self.base.lock().unwrap().clone();
        if let Some(b) = base {
            // The pass it waits for made its picks since: those, not the pass.
            let before = match b.before {
                Before::Making(earlier) => match earlier.picks.get() {
                    Some(p) => Before::Made(p.clone()),
                    None => Before::Making(earlier),
                },
                made => made,
            };
            return Some(Base { before, ..b });
        }
        let changed = Arc::new(Vec::new());
        if let Some(p) = self.picks.get() {
            return Some(Base {
                before: Before::Made(p.clone()),
                changed,
            });
        }
        (Arc::strong_count(self) > 1).then(|| Base {
            before: Before::Making(self.clone()),
            changed,
        })
    }
}

/// Each scope's last pass over its log. The pass over every row (0.4-1 s on staging ampup's log) was made by every
/// read that lists the log: a page's reads at once (its activity, its lessons twice, its advice) and the kept answers
/// worked out again behind them each made it. Now it is made once and shared: by a read of the same view and rows
/// as it is, and by one whose view only grew since (the same state, with more added since it was built: no
/// removal) and whose log only had batches added, from it, reading only the new batches and the rows it couldn't read
/// then. What it holds is the same for every reader, which rows the view lets be read: each read then keeps its
/// reader's own ([`listed`]). Any other view (a removal gives a new state) or log (an erasure rewrites its files)
/// makes the pass again.
static PASSES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Arc<Passed>>>> =
    std::sync::LazyLock::new(Default::default);

/// The answers `view` lets be read of `chunks`, `scope`'s log, from its last pass when it may be ([`PASSES`]).
fn passed(scope: &Scope, view: &View, chunks: &Chunks) -> Arc<Passed> {
    let key = scope.to_string();
    let last = PASSES.lock().unwrap().get(&key).cloned();
    // How many of `chunks` the last pass read, when they are its batches still, in the same order.
    let read_before = last.as_ref().and_then(|l| {
        (l.batches.len() <= chunks.len()
            && l.batches
                .iter()
                .zip(chunks.iter())
                .all(|(w, c)| w.upgrade().is_some_and(|b| Arc::ptr_eq(&b, c))))
        .then_some(l.batches.len())
    });
    if let (Some(l), Some(n)) = (&last, read_before)
        && n == chunks.len()
        && l.view.is(view)
    {
        crate::phases::mark("qa_log newest shared");
        return l.clone();
    }
    // Whether the last pass's view carries into this one ([`memstore_core::ViewId::carries_into`]): the same state
    // grown, or a newer state that only added to it (main's state is made again every few seconds while writes
    // land). Never past a removal or an erasure: the pass is made again from the start.
    let carries = match (&last, read_before) {
        (Some(l), Some(_)) => match l.view.carries_into(view) {
            Ok(()) => true,
            Err(why) => {
                if !l.view.same_state_as(view) {
                    eprintln!("qa_log {scope}: the last pass not carried into a new state: {why}");
                }
                false
            }
        },
        _ => false,
    };
    crate::phases::mark("qa_log carry checked");
    // A view that carries, over the same batches, that lets no row be read it didn't before: the same pass, and its
    // picks, under the new view. Not copied: a read still holding the last pass (most do, making or listing its
    // picks) had every answer's id, PRs and review copied in the turn, at every view's change.
    if let (Some(l), Some(n)) = (&last, read_before)
        && n == chunks.len()
        && carries
        && l.pass.same_under(view, chunks)
    {
        let picks = std::sync::OnceLock::new();
        let base = match l.picks.get() {
            Some(p) => {
                let _ = picks.set(p.clone());
                None
            }
            None => l.base_for_next(),
        };
        let passed = Arc::new(Passed {
            view: view.id(),
            batches: l.batches.clone(),
            pass: l.pass.clone(),
            picks,
            base: std::sync::Mutex::new(base),
        });
        PASSES.lock().unwrap().insert(key, passed.clone());
        crate::phases::mark("qa_log newest carried");
        return passed;
    }
    let grown = match (last, read_before) {
        (Some(l), Some(n)) if carries => {
            // Taken out to grow, not copied (every answer's newest row, PRs and review) when no read still holds it.
            // Whatever grows next grows from what this one leaves.
            PASSES.lock().unwrap().remove(&key);
            let base = l.base_for_next();
            let mut pass = match Arc::try_unwrap(l) {
                Ok(l) => Arc::try_unwrap(l.pass).unwrap_or_else(|p| (*p).clone()),
                Err(l) => (*l.pass).clone(),
            };
            let mut changed = base.as_ref().map(|b| b.changed.to_vec());
            let base = pass.grow(view, chunks, n, changed.as_mut()).then(|| {
                base.zip(changed)
                    // Past a quarter of the answers changed, picking them all again costs about as much.
                    .filter(|(_, c)| c.len() <= pass.newest.len() / 4)
                    .map(|(b, c)| Base {
                        before: b.before,
                        changed: Arc::new(c),
                    })
            });
            base.map(|b| (pass, b))
        }
        _ => None,
    };
    let (pass, base) = match grown {
        Some((p, b)) => {
            crate::phases::mark("qa_log newest added");
            (p, b)
        }
        None => {
            let many = chunks.iter().map(|c| c.len()).sum::<usize>() >= crate::running::CPU_ROWS;
            let p = crate::running::cpu(many, || {
                let mut p = Pass::default();
                p.grow(view, chunks, 0, None);
                p
            });
            crate::phases::mark("qa_log newest");
            (p, None)
        }
    };
    let passed = Arc::new(Passed {
        view: view.id(),
        batches: chunks.iter().map(Arc::downgrade).collect(),
        pass: Arc::new(pass),
        picks: std::sync::OnceLock::new(),
        base: std::sync::Mutex::new(base),
    });
    PASSES.lock().unwrap().insert(key, passed.clone());
    passed
}

/// Loads the log's rows of `scope` and decodes those not decoded before, as [`list`] reads them, without listing:
/// for the warm-up, so the first page that lists sessions on a new server (the Learned page, a session start)
/// doesn't load the table itself (7.7 s on staging, Nov 2026).
pub async fn warm(store: &Store, scope: &Scope) -> Result<()> {
    let (_turn, rows) = rows_in_turn(store, scope).await?;
    decoded(store, scope, rows).await?;
    Ok(())
}

/// Makes the pass over `scope`'s log and its entries, which every list of it shares ([`PASSES`]), for the warm-up:
/// several of the first page's reads list the log at once, and each waited for the pass. Read under main's state as any
/// list is, and a list whose state took something away since makes its own.
pub(crate) async fn warm_pass(store: &Store, scope: &Scope) -> Result<()> {
    let (chunks, pass) = pass_now(store, scope).await?;
    pass.picks(&chunks);
    Ok(())
}

/// One row of the log as written, decoded.
struct Row {
    /// Shared by the rows of its commit ([`Pool`]).
    commit: SharedStr,
    /// The session's PRs this row holds, when it holds any: its entry's own list ([`Pool`]).
    prs: Option<Arc<Vec<crate::session_prs::Pr>>>,
    /// A reviewer's grade this row records: (reward, reason). Boxed: one row in thousands has one.
    review: Option<Box<(f64, String)>>,
    logged: Arc<Logged>,
}

/// A row's place among its entry's: the greatest is the newest ([`Row::rank`]).
type Rank = (u8, i64, i64);

impl Row {
    /// How its session's end ranks, which outranks a later row that ranks below it, then when it stands, then when it
    /// was written.
    fn rank(&self) -> Rank {
        let l = &self.logged;
        (l.end_rank(), l.stands_at(), l.updated_at)
    }
}

/// Store offsets alongside the decoded batch. Nothing here outlives its rows
/// or caches a visibility decision. Rows themselves stay in snapshot order.
struct Chunk {
    rows: Vec<Row>,
    by_id: Box<[(u64, usize)]>,
}

static ANSWER_HASH: std::sync::LazyLock<RandomState> = std::sync::LazyLock::new(RandomState::new);

impl Chunk {
    fn new(rows: Vec<Row>) -> Self {
        // A compact key avoids chasing pointers to strings in every batch during lookup.
        // Sorting by offset within a hash preserves the original order of versions.
        let mut by_id: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| (ANSWER_HASH.hash_one(r.logged.answer_id.as_str()), i))
            .collect();
        by_id.sort_unstable();
        Self {
            rows,
            by_id: by_id.into_boxed_slice(),
        }
    }

    fn positions<'a>(&'a self, id: &'a str, hash: u64) -> impl Iterator<Item = usize> + 'a {
        let start = self.by_id.partition_point(|&(key, _)| key < hash);
        self.by_id[start..]
            .iter()
            .copied()
            .take_while(move |&(key, _)| key == hash)
            .filter_map(move |(_, i)| (self[i].logged.answer_id == id).then_some(i))
    }

    fn bytes(&self) -> usize {
        rows_bytes(&self.rows) + std::mem::size_of_val(&*self.by_id)
    }
}

impl std::ops::Deref for Chunk {
    type Target = [Row];

    fn deref(&self) -> &[Row] {
        &self.rows
    }
}

/// Each batch's decoded rows, in the snapshot's order.
type Chunks = Arc<Vec<Arc<Chunk>>>;

/// The columns of the log's batches its readers other than the decode read from them (the per-day caps, the
/// session ends, the episodes a pruning checks are cited): once a batch is decoded ([`decoded`]), the table cache
/// keeps only these (and the commit, its first) of it, the question, answer, conversation, verdicts, lookups and the
/// rest being read from the decoded rows ([`crate::resident`]). A reader of another column reads the decoded log.
const KEEP: &[&str] = &[
    "answer_id",
    "asker",
    "kind",
    "asked_at",
    "recorded_at",
    "ended_at",
    "ended_by",
    "harness",
    "episodes",
];

/// A scope's decoded log as last read, for the memory log: each batch's rows, held weakly (the table cache keeps
/// them, with the batches they came from: [`crate::resident`]).
struct Decoded {
    chunks: Vec<std::sync::Weak<Chunk>>,
}

/// The decoded log per scope as last read ([`decoded`]), for [`memory_report`].
static DECODED: std::sync::LazyLock<std::sync::Mutex<BTreeMap<String, Decoded>>> =
    std::sync::LazyLock::new(Default::default);

/// The bytes an allocation of `n` bytes takes: the allocator's 16-byte size classes (none for none).
fn alloc(n: usize) -> usize {
    n.div_ceil(16) * 16
}

fn string_bytes(s: &String) -> usize {
    alloc(s.capacity())
}

fn opt_bytes(o: &Option<String>) -> usize {
    o.as_ref().map_or(0, string_bytes)
}

/// A text a row may share with others ([`Pool`]): its share of the bytes ([`SharedStr::heap_share`]).
fn shared_bytes(o: &Option<SharedStr>) -> usize {
    o.as_ref().map_or(0, SharedStr::heap_share)
}

/// A list's share of its bytes (its `Arc` and vector, its items' buffer and `item`'s bytes of each) over the rows
/// holding it ([`Pool`]): summed over them, it counts once.
fn shared_list_bytes<T>(v: &Arc<Vec<T>>, item: impl Fn(&T) -> usize) -> usize {
    let own = alloc(16 + std::mem::size_of::<Vec<T>>())
        + alloc(v.capacity() * std::mem::size_of::<T>())
        + v.iter().map(item).sum::<usize>();
    own.div_ceil(Arc::strong_count(v))
}

fn shared_strings_bytes(v: &Arc<Vec<String>>) -> usize {
    shared_list_bytes(v, string_bytes)
}

/// [`shared_list_bytes`] of a list held for its JSON (PRs, connector answers): by its serialized length, as
/// [`json_bytes`] counts the rarer parts.
fn shared_json_bytes<T: Serialize>(v: &Arc<Vec<T>>) -> usize {
    match v.is_empty() {
        true => 0,
        false => (alloc(16 + std::mem::size_of::<Vec<T>>()) + json_bytes(&**v))
            .div_ceil(Arc::strong_count(v)),
    }
}

/// Roughly how many bytes `l` holds, as allocated: its own allocation (an `Arc`'s), its text and lists, and its
/// share of what it holds with other rows ([`SharedStr::heap_share`], a shared lookup's bytes over its holders), so
/// that summed over every row holding them they count once.
pub fn logged_bytes(l: &Logged) -> usize {
    alloc(16 + std::mem::size_of::<Logged>())
        + string_bytes(&l.answer_id)
        + string_bytes(&l.asker)
        + shared_bytes(&l.goal)
        + l.question.heap_share()
        + shared_bytes(&l.answer)
        + shared_bytes(&l.rating)
        + shared_list_bytes(&l.cited, FactId::heap_share)
        + shared_strings_bytes(&l.episodes)
        + shared_bytes(&l.kind)
        + shared_bytes(&l.reward_reason)
        + l.session.as_ref().map_or(0, session_bytes)
}

/// [`logged_bytes`] of a session's part, beyond its place in the entry.
fn session_bytes(p: &SessionPart) -> usize {
    let lookup = |k: &Arc<crate::advice_lookups::Lookup>| {
        let own = alloc(16 + std::mem::size_of::<crate::advice_lookups::Lookup>())
            + string_bytes(&k.moment)
            + string_bytes(&k.outcome)
            + opt_bytes(&k.key)
            + opt_bytes(&k.own)
            + opt_bytes(&k.beside)
            + opt_bytes(&k.error)
            + k.judged.as_ref().map_or(0, |j| {
                alloc(std::mem::size_of::<crate::advice_lookups::Judged>())
                    + string_bytes(&j.request)
                    + opt_bytes(&j.asked)
            })
            + k.shared.as_ref().map_or(0, |v| {
                alloc(std::mem::size_of::<Vec<String>>())
                    + alloc(v.capacity() * std::mem::size_of::<String>())
                    + v.iter().map(string_bytes).sum::<usize>()
            });
        own.div_ceil(Arc::strong_count(k))
    };
    shared_bytes(&p.harness)
        + p.arm.heap_share()
        + shared_strings_bytes(&p.served)
        + shared_strings_bytes(&p.withheld)
        + shared_bytes(&p.conversation)
        + shared_bytes(&p.verdicts)
        + shared_strings_bytes(&p.acl)
        + shared_bytes(&p.ended_by)
        + shared_strings_bytes(&p.fires)
        + shared_bytes(&p.branch)
        + versions_bytes(&p.served_versions)
        + shared_list_bytes(&p.lookups, lookup)
        + shared_json_bytes(&p.prs)
        + shared_bytes(&p.thread)
        + shared_bytes(&p.split)
        + shared_bytes(&p.repo)
        + shared_strings_bytes(&p.skills)
        + json_bytes(&p.usage)
        + shared_json_bytes(&p.answers)
        + shared_bytes(&p.topic)
        + json_bytes(&p.span)
        + shared_bytes(&p.name)
        + shared_strings_bytes(&p.replaces)
        + json_bytes(&p.reuse)
        + p.handover.as_ref().map_or(0, |h| {
            (alloc(16 + std::mem::size_of::<crate::sessions::Handover>()) + json_bytes(&**h))
                .div_ceil(Arc::strong_count(h))
        })
}

/// A served-versions map's share of its bytes (one tree node of about 544 bytes per 11 entries, and its text) over the
/// rows holding it; none for an empty one.
fn versions_bytes(v: &Arc<BTreeMap<String, String>>) -> usize {
    match v.is_empty() {
        true => 0,
        false => (alloc(40) + v.len().div_ceil(11) * 544 + json_bytes(&**v))
            .div_ceil(Arc::strong_count(v)),
    }
}

/// The rarer parts of a row (a map, PRs, usage) by their serialized length, near enough for what they hold; none
/// for an empty one.
fn json_bytes<T: Serialize>(v: &T) -> usize {
    match serde_json::to_vec(v) {
        Ok(j) if !matches!(&j[..], b"[]" | b"{}" | b"null") => j.len(),
        _ => 0,
    }
}

/// Roughly how many bytes decoded `rows` hold (every 20th row sized): the rows themselves and what each holds.
fn rows_bytes(rows: &[Row]) -> usize {
    let mut sampled = (0, 0);
    for r in rows.iter().step_by(20) {
        let review = r.review.as_ref().map_or(0, |b| {
            alloc(std::mem::size_of_val(&**b)) + string_bytes(&b.1)
        }) + r.prs.as_ref().map_or(0, shared_json_bytes);
        sampled = (
            sampled.0 + 1,
            sampled.1 + logged_bytes(&r.logged) + r.commit.heap_share() + review,
        );
    }
    std::mem::size_of_val(rows) + (sampled.1 * rows.len()).checked_div(sampled.0).unwrap_or(0)
}

/// What the decoded log holds, for the server's memory log: scopes, rows, the decoded rows' bytes (kept with the
/// table cache's batches, [`crate::resident`]) and the entries the passes built of their own ([`Pick`]).
pub fn memory_report() -> String {
    // The live chunks taken out under the lock, then sized without it.
    let all: Vec<(String, Vec<Arc<Chunk>>)> = {
        let mut held = DECODED.lock().unwrap();
        // A scope the table cache let go of: its pass goes with it.
        let gone: Vec<String> = held
            .iter()
            .filter(|(_, d)| d.chunks.iter().all(|c| c.strong_count() == 0))
            .map(|(k, _)| k.clone())
            .collect();
        if !gone.is_empty() {
            let mut passes = PASSES.lock().unwrap();
            for k in &gone {
                held.remove(k);
                passes.remove(k);
            }
        }
        held.iter()
            .map(|(k, d)| {
                (
                    k.clone(),
                    d.chunks
                        .iter()
                        .filter_map(std::sync::Weak::upgrade)
                        .collect(),
                )
            })
            .collect()
    };
    let (mut rows, mut decoded, mut largest) = (0, 0, (0, String::new()));
    for (name, chunks) in &all {
        rows += chunks.iter().map(|c| c.len()).sum::<usize>();
        let bytes: usize = chunks.iter().map(|c| c.bytes()).sum();
        decoded += bytes;
        if bytes > largest.0 {
            largest = (bytes, name.clone());
        }
    }
    let passes: Vec<Arc<Passed>> = PASSES.lock().unwrap().values().cloned().collect();
    let merged: Vec<&Arc<Logged>> = passes
        .iter()
        .flat_map(|p| p.picks.get().into_iter().flat_map(|p| p.iter()))
        .filter_map(|p| p.merged.as_ref())
        .collect();
    let merged_bytes: usize = merged.iter().map(|l| logged_bytes(l)).sum();
    crate::metrics::sized_part("qa_log decoded", decoded + merged_bytes);
    format!(
        "qa_log {} scopes {rows} rows, decoded ~{} MB (largest {} {} MB; kept with the table cache's batches, which \
         keep only the columns other readers read), {} entries with PRs or a review ~{} MB",
        all.len(),
        decoded >> 20,
        largest.1,
        largest.0 >> 20,
        merged.len(),
        merged_bytes >> 20,
    )
}

/// The log of `scope` as the table cache holds it now, decoded batch by batch: the batches decoded before (by any
/// reader) as the cache keeps them, the rest decoded now and kept with their batches, which then keep only [`KEEP`]
/// ([`Store::decoded`]), each let go of here as it is decoded. Read again when the cache moved past the rows read (a
/// batch that kept only some columns no longer decoded: [`crate::resident::Moved`]).
async fn decoded(
    store: &Store,
    scope: &Scope,
    mut rows: Arc<Vec<arrow_array::RecordBatch>>,
) -> Result<Chunks> {
    let ns = scope.namespace();
    let mut tries = 0;
    let chunks = loop {
        // A decode of a large log, off the async workers ([`crate::running::cpu`]): sized by the batches with every
        // column (those not decoded yet), as only those are decoded.
        let unknown: usize = rows
            .iter()
            .filter(|b| !crate::resident::is_shed(b))
            .map(arrow_array::RecordBatch::num_rows)
            .sum();
        // Named in a memory jump's line while it runs.
        let _running = (unknown > 0)
            .then(|| crate::running::running(format!("qa_log decode {scope}: {unknown} rows")));
        let fresh = std::sync::atomic::AtomicUsize::new(0);
        // One pool for every batch decoded now, dropped once they are: what it shares lives only in their rows.
        let pool = std::sync::Mutex::new(Pool::default());
        let batches = rows.len();
        // Handed over, not kept here: each batch goes once decoded, its columns with it.
        let given = std::mem::take(&mut rows);
        let got = crate::running::cpu(unknown >= crate::running::CPU_ROWS, || {
            store.decoded(&ns, QA_LOG, given, KEEP, |b| {
                fresh.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let rows = decode(std::slice::from_ref(b), &mut pool.lock().unwrap());
                let chunk = Chunk::new(rows);
                let bytes = chunk.bytes();
                (chunk, bytes)
            })
        });
        match got {
            Ok(chunks) => {
                crate::phases::mark(match fresh.load(std::sync::atomic::Ordering::Relaxed) {
                    0 => "qa_log cached",
                    n if n == batches => "qa_log decoded",
                    _ => "qa_log appended",
                });
                break chunks;
            }
            Err(moved) if tries >= 3 => return Err(moved.into()),
            Err(_) => {
                tries += 1;
                rows = store.side_rows(&ns, QA_LOG).await?;
            }
        }
    };
    DECODED.lock().unwrap().insert(
        scope.to_string(),
        Decoded {
            chunks: chunks.iter().map(Arc::downgrade).collect(),
        },
    );
    Ok(Arc::new(chunks))
}

/// Equal values held once by the rows of one decode ([`decoded`]: every batch it decodes, a whole log on a server's
/// first read or after a rewrite). A session rewrites its row at every step, each row with the question it began with
/// and every lookup made so far: a long session's rows held the same text and the same lookups again and again (a
/// production deployment's log: 146k rows of 41k entries, about 4.3 KB a row). Rows of one commit share its id. A
/// row's other texts (its kind, answer, reward's reason, harness, arm, verdicts, thread, ...) and its served-versions
/// map are shared by the rows holding the same: an entry's rows repeat them from step to step, and every session row
/// names its kind and arm.
///
/// So are its lists: the advice served and withheld, the ACL, the fires and skills, the PRs, the lookups and the
/// episodes and facts an answer cites. A session's later rows repeat its earlier rows' lists (on staging ampup's log,
/// a row's ACL, served, withheld, fires and PRs equal the entry's next row's 99-100% of the time, its lookups 81%),
/// and two in three rows are an entry's older rows, kept for a reader whose view can't read the newest yet. Each row
/// held its own copy of every list. With every list behind an `Arc`, the entry also fits the allocator's 384-byte
/// class (640 before): a 130k-row log holds 171 MB decoded rather than 253.
#[derive(Default)]
struct Pool {
    /// Each entry's question as last decoded, by its id (hashed): compared rather than hashed, as it may be long.
    questions: HashMap<u64, SharedStr>,
    texts: HashSet<SharedStr>,
    /// By when each began and how long it took, then compared whole.
    lookups: Weakly<(i64, u64), crate::advice_lookups::Lookup>,
    /// Each list of lookups by its lookups' addresses: equal lookups are one allocation already ([`Pool::lookups`]).
    lookup_lists: Weakly<Vec<usize>, Vec<Arc<crate::advice_lookups::Lookup>>>,
    /// Lists of text (served, withheld, ACL, fires, skills, episodes) and of facts, by a hash of the list.
    lists: Weakly<u64, Vec<String>>,
    cited: Weakly<u64, Vec<FactId>>,
    /// The served-versions maps, PRs and connector answers, by their JSON as stored (none, or JSON that doesn't parse,
    /// as the empty one's).
    versions: Weakly<String, BTreeMap<String, String>>,
    prs: Weakly<String, Vec<crate::session_prs::Pr>>,
    answers: Weakly<String, Vec<crate::extract::answers::Answered>>,
    /// Session handovers, by their arm and record as stored.
    handovers: Weakly<String, crate::sessions::Handover>,
}

/// Values one decode hands the rows holding the same ([`Pool`]), held here only weakly: the pool is never one of a
/// value's holders, so a row's share of it ([`shared_list_bytes`], by `Arc::strong_count`) is the same while the
/// decode runs, when the table cache records the batch's bytes, as after.
struct Weakly<K, T>(HashMap<K, Vec<std::sync::Weak<T>>>);

impl<K, T> Default for Weakly<K, T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<K: Eq + std::hash::Hash, T: PartialEq> Weakly<K, T> {
    /// The value under `key` equal to `v`, else `v`, held for the next.
    fn share(&mut self, key: K, v: T) -> Arc<T> {
        let same = self.0.entry(key).or_default();
        if let Some(held) = same
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .find(|held| **held == v)
        {
            return held;
        }
        let new = Arc::new(v);
        same.push(Arc::downgrade(&new));
        new
    }
}

impl<T> Weakly<String, T> {
    /// The value made of `json` before, else `make`'s, held for the next.
    fn of_json(&mut self, json: &str, make: impl FnOnce() -> T) -> Arc<T> {
        if let Some(held) = self
            .0
            .get(json)
            .and_then(|h| h.first())
            .and_then(std::sync::Weak::upgrade)
        {
            return held;
        }
        let new = Arc::new(make());
        self.0.insert(json.to_string(), vec![Arc::downgrade(&new)]);
        new
    }
}

fn hash_of<T: std::hash::Hash + ?Sized>(v: &T) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

impl Pool {
    fn question(&mut self, answer_id: &str, q: &str) -> SharedStr {
        let held = self.questions.entry(hash_of(answer_id)).or_default();
        if *held != q {
            *held = SharedStr::from(q);
        }
        held.clone()
    }

    fn text(&mut self, s: &str) -> SharedStr {
        if let Some(held) = self.texts.get(s) {
            return held.clone();
        }
        let new = SharedStr::from(s);
        self.texts.insert(new.clone());
        new
    }

    fn opt(&mut self, s: &Option<String>) -> Option<SharedStr> {
        s.as_deref().map(|s| self.text(s))
    }

    fn versions(&mut self, json: Option<&str>) -> Arc<BTreeMap<String, String>> {
        let json = json.unwrap_or_default();
        self.versions
            .of_json(json, || serde_json::from_str(json).unwrap_or_default())
    }

    fn lookups(
        &mut self,
        parsed: Vec<crate::advice_lookups::Lookup>,
    ) -> Arc<Vec<Arc<crate::advice_lookups::Lookup>>> {
        // Into a vector of its own size: collected from `parsed` in place, it would keep that one's far larger buffer
        // (a whole lookup per item) for a pointer per item.
        let mut out = Vec::with_capacity(parsed.len());
        for l in parsed {
            out.push(self.lookups.share((l.at, l.ms), l));
        }
        let at: Vec<usize> = out.iter().map(|l| Arc::as_ptr(l) as usize).collect();
        self.lookup_lists.share(at, out)
    }

    fn list(&mut self, v: Vec<String>) -> Arc<Vec<String>> {
        self.lists.share(hash_of(&v), exact(v))
    }

    fn cited(&mut self, v: Vec<FactId>) -> Arc<Vec<FactId>> {
        self.cited.share(hash_of(&v), exact(v))
    }

    fn prs(&mut self, json: Option<&str>) -> Arc<Vec<crate::session_prs::Pr>> {
        let json = json.unwrap_or_default();
        self.prs.of_json(json, || {
            exact(serde_json::from_str(json).unwrap_or_default())
        })
    }

    fn answers(&mut self, json: Option<&str>) -> Arc<Vec<crate::extract::answers::Answered>> {
        let json = json.unwrap_or_default();
        self.answers
            .of_json(json, || serde_json::from_str(json).unwrap_or_default())
    }

    fn handover(
        &mut self,
        arm: Option<&str>,
        record: Option<&str>,
    ) -> Option<Arc<crate::sessions::Handover>> {
        let arm = arm?;
        let key = format!("{arm}\n{}", record.unwrap_or_default());
        Some(self.handovers.of_json(&key, || {
            crate::sessions::Handover::from_columns(Some(arm), record).unwrap_or_default()
        }))
    }
}

/// `v` in an allocation of its own length: a list parsed or split grows by doubling, and a decoded row keeps it.
fn exact<T>(mut v: Vec<T>) -> Vec<T> {
    v.shrink_to_fit();
    v
}

/// Every row of the log, in the order written, sharing what repeats through `pool`.
fn decode(rows: &[arrow_array::RecordBatch], pool: &mut Pool) -> Vec<Row> {
    let mut out = vec![];
    for b in rows.iter() {
        let s = |c: &str| strings(b, c);
        let o = |c: &str| optional_strings(b, c);
        let (commit, id, asker, question, cited, episodes) = (
            crate::text(b, "commit_id").expect("commit_id"),
            s("answer_id"),
            s("asker"),
            crate::text(b, "question").expect("question"),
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
        let (ended_by, fires, branch) = (oo("ended_by"), oo("fires"), oo("branch"));
        let (served_versions, lookups, prs) = (oo("served_versions"), oo("lookups"), oo("prs"));
        let (thread, split, skills) = (oo("thread"), oo("split"), oo("skills"));
        let (repo, usage, answers) = (oo("repo"), oo("usage"), oo("answers"));
        let (topic, span, name, reuse) = (oo("topic"), oo("span"), oo("name"), oo("reuse"));
        let (handover_arm, handover) = (oo("handover_arm"), oo("handover"));
        let (arm_version, replaces) = (oo("arm_version"), oo("replaces"));
        let ended = if has("ended_at") {
            timestamps(b, "ended_at")
        } else {
            vec![None; n]
        };
        let made_from_at = match has("made_from_at") {
            true => timestamps(b, "made_from_at"),
            false => vec![None; n],
        };
        for i in 0..n {
            let at = at[i].unwrap_or_default();
            // Held once with the entry's session part, as its PRs ([`Pool::prs`]): the same list, the same parse.
            let row_prs = pool.prs(prs[i].as_deref());
            out.push(Row {
                commit: pool.text(commit.value(i)),
                prs: (!row_prs.is_empty()).then(|| row_prs.clone()),
                review: match (reward[i], reward_reason[i].as_deref()) {
                    (Some(r), Some(why)) if why.starts_with(REVIEWED) => {
                        Some(Box::new((r, why.to_string())))
                    }
                    _ => None,
                },
                logged: Arc::new(Logged {
                    answer_id: id[i].clone(),
                    asker: asker[i].clone(),
                    goal: pool.opt(&g[i]),
                    question: pool.question(&id[i], question.value(i)),
                    answer: pool.opt(&answer[i]),
                    rating: pool.opt(&rating[i]),
                    cited: pool.cited(split_fact_ids(&cited[i])),
                    episodes: pool.list(split_list(&episodes[i])),
                    asked_at: asked[i].unwrap_or_default(),
                    kind: pool.opt(&kind[i]),
                    reward: reward[i],
                    reward_reason: pool.opt(&reward_reason[i]),
                    updated_at: at,
                    made_from_at: made_from_at[i],
                    session: (kind[i].as_deref() == Some("session")).then(|| SessionPart {
                        harness: pool.opt(&harness[i]),
                        arm: pool.text(arm[i].as_deref().unwrap_or("advice")),
                        served: pool.list(served[i].as_deref().map(split_list).unwrap_or_default()),
                        withheld: pool
                            .list(withheld[i].as_deref().map(split_list).unwrap_or_default()),
                        conversation: pool.opt(&conversation[i]),
                        ended_at: ended[i],
                        verdicts: pool.opt(&verdicts[i]),
                        acl: pool.list(acl[i].as_deref().map(split_list).unwrap_or_default()),
                        ended_by: pool.opt(&ended_by[i]),
                        fires: pool.list(
                            fires[i]
                                .as_deref()
                                .and_then(|f| serde_json::from_str(f).ok())
                                .unwrap_or_default(),
                        ),
                        branch: pool.opt(&branch[i]),
                        served_versions: pool.versions(served_versions[i].as_deref()),
                        lookups: pool.lookups(
                            lookups[i]
                                .as_deref()
                                .and_then(|v| serde_json::from_str(v).ok())
                                .unwrap_or_default(),
                        ),
                        prs: row_prs,
                        thread: pool.opt(&thread[i]),
                        split: pool.opt(&split[i]),
                        repo: pool.opt(&repo[i]),
                        skills: pool.list(
                            skills[i]
                                .as_deref()
                                .and_then(|v| serde_json::from_str(v).ok())
                                .unwrap_or_default(),
                        ),
                        usage: usage[i]
                            .as_deref()
                            .and_then(|v| serde_json::from_str(v).ok())
                            .map(Box::new),
                        answers: pool.answers(answers[i].as_deref()),
                        topic: pool.opt(&topic[i]),
                        span: span[i]
                            .as_deref()
                            .and_then(|v| serde_json::from_str(v).ok())
                            .map(Box::new),
                        name: pool.opt(&name[i]),
                        reuse: reuse[i]
                            .as_deref()
                            .and_then(|v| serde_json::from_str(v).ok())
                            .map(Box::new),
                        handover: pool.handover(handover_arm[i].as_deref(), handover[i].as_deref()),
                        arm_version: arm_version[i].as_deref().and_then(|v| v.parse().ok()),
                        replaces: pool
                            .list(replaces[i].as_deref().map(split_list).unwrap_or_default()),
                    }),
                }),
            });
        }
    }
    out
}

/// An answer as a [`Pass`] chose it: its newest row (by batch and row), and, only where the PRs every row of it
/// holds or its newest review change that row, the entry with them, built once for every listing of the pass.
#[derive(Clone)]
struct Pick {
    row: (usize, usize),
    merged: Option<Arc<Logged>>,
}

/// The answers of `picks` ([`Pass::picks`]) only `goal`'s with one, and only those `keep` keeps (reading each entry
/// as listed, its PRs and review in it), newest first: each shared, never copied.
fn listed(
    chunks: &[Arc<Chunk>],
    picks: &[Pick],
    goal: Option<&str>,
    keep: impl Fn(&Logged) -> bool,
) -> Vec<Arc<Logged>> {
    picks
        .iter()
        .map(|p| {
            p.merged
                .as_ref()
                .unwrap_or(&chunks[p.row.0][p.row.1].logged)
        })
        .filter(|l| goal.is_none_or(|g| l.goal.as_deref() == Some(g)) && keep(l))
        .cloned()
        .collect()
}

/// Where a row is in the log: its batch and its place in it. Rows are in the order written, as these sort.
type At = (usize, usize);

/// What a pass makes of a row ([`Pass::as_read`]).
enum Seen {
    /// Nothing: it cites a retracted fact, or its answer was taken away and it doesn't stand in for what was.
    Skipped,
    /// Its answer goes whole: it cites an episode taken away.
    Takes,
    /// Its answer goes whole and for good: a session of a conversation its person forgot whole.
    Forgotten,
    /// Not yet: the view doesn't know its commit, or an episode it cites is gone.
    Unread,
    /// It counts toward its answer.
    Read,
}

/// A pass over a log's rows as a view lets them be read: each answer's newest row, its PRs and its newest review.
#[derive(Clone, Default)]
struct Pass {
    /// Each answer's newest row, except that a session its agent ended is final: no row without that end (a
    /// conversation kept, or the sweep's idle end, from a read taken before the end landed) supersedes it. Between
    /// two rows of the same rank, the one whose commit sorts first, wherever a server's cache has them.
    newest: HashMap<String, (Rank, At)>,
    /// A session's PRs as every row of it holds them (`crate::session_prs::merge`, in the order written): they only
    /// grow, and a row written from a read taken before another pod's row landed would otherwise drop what that row
    /// added.
    prs: HashMap<String, Vec<crate::session_prs::Pr>>,
    /// Each entry's newest review ([`review`]): when, where, reward, reason. It stands over any row that isn't one, so
    /// a row written from a read taken before the review landed doesn't undo it. Between two at the same time, the
    /// first written.
    reviews: HashMap<String, (i64, At, f64, String)>,
    /// Rows the view didn't let be read for a commit or an episode it didn't know (yet): a view of the same state that
    /// knows more may.
    unread: Vec<At>,
    /// The answers a row of which cites an episode taken away ([`crate::View::is_taken`]): each goes whole, never back
    /// to a row of it from before (a session's row from before its end, which would read as a session still open, to
    /// be ended again and its record written again). Only a removal takes an episode, and a removal makes the pass
    /// again, so a pass grown from this one keeps them gone.
    ///
    /// But for a session whose person forgot some of its conversation, and its record with it: the server then writes a
    /// row that names the record it replaces ([`SessionPart::replaces`]), and that row, and those made from it, stand.
    /// So each answer here has whose it is and every record taken or replaced, and only a row of theirs that replaces
    /// them all is read, wherever it comes in the log: one from before the forget never is, though it is written later.
    taken: HashMap<String, Taken>,
}

/// What was taken of an answer ([`Pass::taken`]).
#[derive(Clone, Default)]
struct Taken {
    /// Its conversation was forgotten whole: no row of it is read, whatever it replaces.
    whole: bool,
    asker: String,
    episodes: BTreeSet<String>,
}

impl Taken {
    /// Whether `l` stands in for all of it.
    fn replaced_by(&self, l: &Logged) -> bool {
        let by = replaces(l);
        !self.whole && l.asker == self.asker && self.episodes.iter().all(|e| by.contains(e))
    }
}

/// The records row `l` replaces ([`SessionPart::replaces`]).
fn replaces(l: &Logged) -> &[String] {
    l.session.as_ref().map_or(&[], |s| &s.replaces)
}

/// Whose the answer that row `l` is of is: the asker of the first row written of it, wherever that comes in `chunks`, whose
/// order a server's cache decides.
fn owner<'a>(view: &View, chunks: &'a [Arc<Chunk>], l: &'a Logged) -> &'a str {
    let id = l.answer_id.as_str();
    let hash = ANSWER_HASH.hash_one(id);
    let rows = chunks
        .iter()
        .flat_map(|c| c.positions(id, hash).map(move |i| &c[i]));
    rows.filter(|r| view.is_committed(&r.commit))
        .min_by_key(|r| r.logged.updated_at)
        .map_or(l.asker.as_str(), |r| r.logged.asker.as_str())
}

impl Pass {
    /// Reads `chunks` from batch `from` on, and the rows it couldn't read before, as `view` lets them be read: false
    /// when a row read now holds PRs written before others already merged (their order would differ from one pass
    /// over every row), and the pass must be made again from the start. Where each row that changed what an answer
    /// is goes in `changed`, when given: only those answers' picks differ from the last pass's ([`Pass::picks_from`]).
    fn grow(
        &mut self,
        view: &View,
        chunks: &[Arc<Chunk>],
        from: usize,
        mut changed: Option<&mut Vec<At>>,
    ) -> bool {
        for at in std::mem::take(&mut self.unread) {
            match self.read(view, chunks, at, true) {
                None => return false,
                Some(true) => changed.iter_mut().for_each(|c| c.push(at)),
                Some(false) => {}
            }
        }
        for (b, rows) in chunks.iter().enumerate().skip(from) {
            for i in 0..rows.len() {
                if self.read(view, chunks, (b, i), false) == Some(true) {
                    changed.iter_mut().for_each(|c| c.push((b, i)));
                }
            }
        }
        true
    }

    /// Reads the row of `chunks` at `at`; `late`: after rows written after it (one the view couldn't read before).
    /// None when it holds PRs and is late; else whether it may have changed its answer (its newest row, PRs or
    /// review, or its being gone).
    fn read(&mut self, view: &View, chunks: &[Arc<Chunk>], at: At, late: bool) -> Option<bool> {
        let r = &chunks[at.0][at.1];
        let l = &r.logged;
        let id = l.answer_id.as_str();
        match self.as_read(view, r) {
            Seen::Skipped => return Some(false),
            Seen::Forgotten => {
                // Only by its own asker: another's row of the same id takes nothing away.
                if owner(view, chunks, l) != l.asker {
                    return Some(false);
                }
                self.take(id, &l.asker, [].into_iter());
                self.taken.entry(id.to_string()).or_default().whole = true;
                return Some(true);
            }
            Seen::Takes => {
                let of = l.episodes.iter().filter(|e| view.is_taken(e));
                self.take(id, owner(view, chunks, l), of);
                return Some(true);
            }
            Seen::Unread => {
                self.unread.push(at);
                return Some(false);
            }
            Seen::Read => {}
        }
        // The first row that replaces a record: what its session's rows said before it goes.
        let news = |t: &Taken| replaces(l).iter().any(|e| !t.episodes.contains(e));
        if !replaces(l).is_empty() && self.taken.get(id).is_none_or(news) {
            let whose = owner(view, chunks, l);
            if whose != l.asker {
                return Some(false);
            }
            self.take(id, whose, replaces(l).iter());
        }
        if let Some(p) = &r.prs {
            if late {
                return None;
            }
            crate::session_prs::merge(self.prs.entry(id.to_string()).or_default(), p.to_vec());
        }
        let when = l.updated_at;
        if let Some((rw, why)) = r.review.as_deref()
            && self
                .reviews
                .get(id)
                .is_none_or(|(t, was, _, _)| *t < when || (*t == when && at < *was))
        {
            self.reviews
                .insert(id.to_string(), (when, at, *rw, why.clone()));
        }
        let rank = r.rank();
        if self.newest.get(id).is_none_or(|(k, was)| {
            let first = |a: At| (&chunks[a.0][a.1].commit, a.1);
            *k < rank || (*k == rank && first(at) < first(*was))
        }) {
            self.newest.insert(id.to_string(), (rank, at));
        }
        Some(true)
    }

    /// Takes away answer `id`, which is `whose`, as its rows so far said it, with records `of` of it.
    fn take<'a>(&mut self, id: &str, whose: &str, of: impl Iterator<Item = &'a String>) {
        let taken = self.taken.entry(id.to_string()).or_insert_with(|| Taken {
            asker: whose.to_string(),
            ..Default::default()
        });
        taken.episodes.extend(of.cloned());
        self.newest.remove(id);
        self.prs.remove(id);
        self.reviews.remove(id);
    }

    /// What [`Pass::read`] makes of row `r` under `view`, before it changes anything.
    fn as_read(&self, view: &View, r: &Row) -> Seen {
        let l = &r.logged;
        // An answer citing a retracted fact is gone with it, for this state and any that grows from it.
        if l.cited.iter().any(|f| view.vis.retracted_facts.contains(f)) {
            return Seen::Skipped;
        }
        let taken = self.taken.get(l.answer_id.as_str());
        if taken.is_some_and(|t| t.whole) {
            return Seen::Skipped;
        }
        if view.is_committed(&r.commit) && forgot(&view.vis, l) {
            return Seen::Forgotten;
        }
        // One citing an episode taken away goes whole, its earlier rows too, wherever they come in the log.
        if view.is_committed(&r.commit) {
            let mut of = l.episodes.iter().filter(|e| view.is_taken(e)).peekable();
            if of.peek().is_some() {
                return match taken {
                    Some(t) if of.all(|e| t.episodes.contains(e)) => Seen::Skipped,
                    _ => Seen::Takes,
                };
            }
        }
        if taken.is_some_and(|t| !t.replaced_by(l)) {
            return Seen::Skipped;
        }
        // An answer citing an episode retracted or erased since is gone with it, even one logged while the erasure
        // ran (its rows are swept by the next erasure in the scope); one whose commit or episode the view doesn't
        // know may be read by a later view.
        if !view.is_committed(&r.commit) || l.episodes.iter().any(|e| view.is_gone(e)) {
            return Seen::Unread;
        }
        Seen::Read
    }

    /// Whether growing this pass to `view` over the same batches would change no answer: none of the rows it couldn't
    /// read before is read now, nor takes its answer away. Then it serves `view` as it is, not copied to grow.
    fn same_under(&self, view: &View, chunks: &[Arc<Chunk>]) -> bool {
        self.unread.iter().all(|at| {
            matches!(
                self.as_read(view, &chunks[at.0][at.1]),
                Seen::Skipped | Seen::Unread
            )
        })
    }

    /// Each answer as chosen, newest asked first (by answer id between two asked at once).
    fn picks(&self, chunks: &[Arc<Chunk>]) -> Vec<Pick> {
        let mut ids: Vec<(&String, At)> =
            self.newest.iter().map(|(id, (_, at))| (id, *at)).collect();
        ids.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let mut out: Vec<(i64, Pick)> = ids
            .into_iter()
            .map(|(id, at)| {
                (
                    chunks[at.0][at.1].logged.asked_at,
                    self.pick(chunks, id, at),
                )
            })
            .collect();
        out.sort_by_key(|(asked, _)| std::cmp::Reverse(*asked));
        out.into_iter().map(|(_, p)| p).collect()
    }

    /// [`Pass::picks`], made from `before`, the picks of a pass this one grew from (the same batches first, and only
    /// rows added since), and `changed`, where the rows read since that may have changed an answer are: only those
    /// answers are picked again and put in place, the rest kept as they were, each where it was. Never re-sorts the
    /// log: each read after a write made every answer's pick again and sorted them all, the busy hooks' every step.
    fn picks_from(&self, chunks: &[Arc<Chunk>], before: &[Pick], changed: &[At]) -> Vec<Pick> {
        let logged = |at: At| &chunks[at.0][at.1].logged;
        let ids: HashSet<&str> = changed
            .iter()
            .map(|at| logged(*at).answer_id.as_str())
            .collect();
        // Those answers as chosen now, in the order listed (an answer gone since has none).
        let mut made: Vec<(std::cmp::Reverse<i64>, &str, Pick)> = ids
            .iter()
            .filter_map(|id| self.newest.get_key_value(*id))
            .map(|(id, (_, at))| {
                (
                    std::cmp::Reverse(logged(*at).asked_at),
                    id.as_str(),
                    self.pick(chunks, id, *at),
                )
            })
            .collect();
        made.sort_unstable_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        let mut made = made.into_iter().peekable();
        let mut out = Vec::with_capacity(self.newest.len());
        for p in before {
            let l = logged(p.row);
            if ids.contains(l.answer_id.as_str()) {
                continue;
            }
            let k = (std::cmp::Reverse(l.asked_at), l.answer_id.as_str());
            while let Some(m) = made.next_if(|m| (m.0, m.1) < k) {
                out.push(m.2);
            }
            out.push(p.clone());
        }
        out.extend(made.map(|m| m.2));
        out
    }

    /// Answer `id` as chosen, its newest row at `at`.
    fn pick(&self, chunks: &[Arc<Chunk>], id: &str, at: At) -> Pick {
        let l = &chunks[at.0][at.1].logged;
        // The PRs every row holds, merged into the newest row's ([`crate::session_prs::merge`]), and the newest
        // review over its reward: an entry of its own only where either changes the row.
        let prs = match (l.session.as_ref(), self.prs.get(id)) {
            (Some(s), Some(prs)) => {
                let mut all = s.prs.to_vec();
                crate::session_prs::merge(&mut all, prs.clone());
                (all != *s.prs).then_some(all)
            }
            _ => None,
        };
        let review = self.reviews.get(id).filter(|(_, _, r, why)| {
            l.reward != Some(*r) || l.reward_reason.as_deref() != Some(why.as_str())
        });
        let merged = (prs.is_some() || review.is_some()).then(|| {
            let mut m = Logged::clone(l);
            if let (Some(s), Some(prs)) = (m.session.as_mut(), prs) {
                s.prs = Arc::new(prs);
            }
            if let Some((_, _, r, why)) = review {
                m.reward = Some(*r);
                m.reward_reason = Some(why.as_str().into());
            }
            Arc::new(m)
        });
        Pick { row: at, merged }
    }
}

/// The QA log's reads and writes on a [`Store`] (an inherent impl until the store moved to memstore-core).
pub(crate) trait StoreQaLog {
    async fn write_qa_rows(&self, scope: &Scope, actor: &str, rows: &[Logged]) -> Result<()> {
        let landing = Landing::default();
        self.write_qa_rows_as(scope, actor, rows, &landing).await
    }
    /// [`StoreQaLog::write_qa_rows`], its commit named to `landing` before it is made.
    async fn write_qa_rows_as(
        &self,
        scope: &Scope,
        actor: &str,
        rows: &[Logged],
        landing: &Landing,
    ) -> Result<()>;
    async fn write_qa(&self, scope: &Scope, actor: &str, l: &Logged) -> Result<()>;
    async fn qa_rows_since(&self, scope: &Scope, asker: &str, since: i64) -> Result<usize> {
        Ok(self.qa_row_times_since(scope, asker, since).await?.len())
    }
    async fn qa_row_times_since(&self, scope: &Scope, asker: &str, since: i64) -> Result<Vec<i64>>;
}

impl StoreQaLog for Store {
    /// When each entry `asker` added to the log since `since` (µs) was first recorded, oldest first, ratings
    /// included: an entry counts once, however many rows it has (a session rewrites its row at every step, and a
    /// long session is one session, not hundreds of entries). Not the one row ending a session `empty` (an admin's `clear_empty_sessions` writes one per session it clears, in
    /// the asker's name). Its start was a row of its own, which counts, as does any other row of it. Nor an ended
    /// backfilled session's rows (`crate::sessions::BACKFILL`: past sessions sent long after they ran), which have a
    /// day's most of their own, so sending them never refuses what the person does now. Nor the record that nothing is
    /// to be kept of a session (`crate::sessions::keep_none`). One left open (its end
    /// failed) counts like any other: steps in it are the person's own activity.
    async fn qa_row_times_since(&self, scope: &Scope, asker: &str, since: i64) -> Result<Vec<i64>> {
        let rows = self.side_rows(&scope.namespace(), QA_LOG).await?;
        let mut ended_empty = std::collections::HashSet::new();
        let mut first: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        for b in rows.iter() {
            let ended_by = optional_strings(b, "ended_by");
            let harness = optional_strings(b, "harness");
            let kinds = optional_strings(b, "kind");
            // A batch from before sessions had an end has no such column: none of its rows ended.
            let ended_at = match b.schema().column_with_name("ended_at") {
                Some(_) => timestamps(b, "ended_at"),
                None => vec![None; b.num_rows()],
            };
            for ((((((a, t), e), id), h), end), kind) in strings(b, "asker")
                .iter()
                .zip(timestamps(b, "recorded_at"))
                .zip(&ended_by)
                .zip(strings(b, "answer_id"))
                .zip(&harness)
                .zip(&ended_at)
                .zip(&kinds)
            {
                if a.as_str() != asker || !t.is_some_and(|t| t >= since) {
                    continue;
                }
                if end.is_some() && h.as_deref().is_some_and(crate::sessions::is_backfill) {
                    continue;
                }
                if crate::sessions::says_none_kept(&id, kind.as_deref()) {
                    continue;
                }
                if e.as_deref().and_then(Ended::parse) == Some(Ended::Empty)
                    && ended_empty.insert(id.clone())
                {
                    continue;
                }
                if let Some(t) = t {
                    let at = first.entry(id).or_insert(t);
                    *at = (*at).min(t);
                }
            }
        }
        let mut n: Vec<i64> = first.into_values().collect();
        n.sort_unstable();
        Ok(n)
    }

    async fn write_qa(&self, scope: &Scope, actor: &str, l: &Logged) -> Result<()> {
        self.write_qa_rows(scope, actor, std::slice::from_ref(l))
            .await
    }

    /// Rows in one commit, recorded a microsecond apart in their order, so a later row of an entry (its reward)
    /// is the newer one.
    async fn write_qa_rows_as(
        &self,
        scope: &Scope,
        actor: &str,
        rows: &[Logged],
        landing: &Landing,
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let _writing = landing.writing();
        self.ensure_scope(scope).await?;
        let ns = scope.namespace();
        let id = uuid::Uuid::new_v4().to_string();
        landing.name(&id);
        #[cfg(debug_assertions)]
        crate::pause_here("pause_before_bodies").await?;
        let table = self.write_target(&ns, QA_LOG).await?;
        let rows_at = crate::RowsAt::now();
        let at = now_micros();
        let col = |f: &dyn Fn(&Logged) -> String| -> ArrayRef {
            Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        let opt = |f: &dyn Fn(&Logged) -> Option<String>| -> ArrayRef {
            Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        let sp =
            |l: &Logged, f: &dyn Fn(&SessionPart) -> Option<String>| l.session.as_ref().and_then(f);
        let own = |o: &Option<SharedStr>| o.as_deref().map(String::from);
        let before = self.generation(&ns, QA_LOG);
        // Own ends that don't count of sessions that show something: whether a row of each that counts was logged
        // before this append ([`narrows`]), from the log as this server holds it now, before the rows are added.
        let ending: std::collections::HashSet<&str> = rows
            .iter()
            .filter(|l| crate::sessions::discarded(l) && l.asker == actor && !shows_nothing(l))
            .map(|l| l.answer_id.as_str())
            .collect();
        // A log that can't be read here says nothing: each is taken for shown, and its end drops what was kept.
        let shown = match ending.is_empty() {
            true => Default::default(),
            false => match self.side_rows(&ns, QA_LOG).await {
                Ok(log) => shown_before(&log, &ending),
                Err(_) => ending.iter().map(|id| id.to_string()).collect(),
            },
        };
        let catalog = self.catalog();
        let after = appended(
            &*catalog,
            &table,
            vec![
                ("commit_id", col(&|_| id.clone())),
                ("answer_id", col(&|l| l.answer_id.clone())),
                ("asker", col(&|l| l.asker.clone())),
                ("goal", opt(&|l| own(&l.goal))),
                ("question", col(&|l| l.question.to_string())),
                ("answer", opt(&|l| own(&l.answer))),
                ("rating", opt(&|l| own(&l.rating))),
                ("cited", col(&|l| join_fact_ids(&l.cited))),
                ("episodes", col(&|l| l.episodes.join(","))),
                ("asked_at", ts(rows.iter().map(|l| Some(l.asked_at)))),
                (
                    "recorded_at",
                    ts((0..rows.len()).map(|i| Some(at + i as i64))),
                ),
                (
                    "reward",
                    Arc::new(Float64Array::from(
                        rows.iter().map(|l| l.reward).collect::<Vec<_>>(),
                    )) as ArrayRef,
                ),
                ("reward_reason", opt(&|l| own(&l.reward_reason))),
                ("kind", opt(&|l| own(&l.kind))),
                ("harness", opt(&|l| sp(l, &|s| own(&s.harness)))),
                ("arm", opt(&|l| sp(l, &|s| Some(s.arm.to_string())))),
                ("served", opt(&|l| sp(l, &|s| Some(s.served.join(","))))),
                ("withheld", opt(&|l| sp(l, &|s| Some(s.withheld.join(","))))),
                ("conversation", opt(&|l| sp(l, &|s| own(&s.conversation)))),
                (
                    "ended_at",
                    ts(rows
                        .iter()
                        .map(|l| l.session.as_ref().and_then(|s| s.ended_at))),
                ),
                ("verdicts", opt(&|l| sp(l, &|s| own(&s.verdicts)))),
                ("acl", opt(&|l| sp(l, &|s| Some(s.acl.join(","))))),
                ("ended_by", opt(&|l| sp(l, &|s| own(&s.ended_by)))),
                (
                    "fires",
                    opt(&|l| {
                        sp(l, &|s| {
                            (!s.fires.is_empty())
                                .then(|| serde_json::to_string(&s.fires).unwrap_or_default())
                        })
                    }),
                ),
                ("branch", opt(&|l| sp(l, &|s| own(&s.branch)))),
                (
                    "served_versions",
                    opt(&|l| {
                        sp(l, &|s| {
                            (!s.served_versions.is_empty()).then(|| {
                                serde_json::to_string(&s.served_versions).unwrap_or_default()
                            })
                        })
                    }),
                ),
                (
                    "lookups",
                    opt(&|l| {
                        sp(l, &|s| {
                            (!s.lookups.is_empty())
                                .then(|| serde_json::to_string(&s.lookups).unwrap_or_default())
                        })
                    }),
                ),
                (
                    "prs",
                    opt(&|l| {
                        sp(l, &|s| {
                            (!s.prs.is_empty())
                                .then(|| serde_json::to_string(&s.prs).unwrap_or_default())
                        })
                    }),
                ),
                ("thread", opt(&|l| sp(l, &|s| own(&s.thread)))),
                ("split", opt(&|l| sp(l, &|s| own(&s.split)))),
                ("repo", opt(&|l| sp(l, &|s| own(&s.repo)))),
                (
                    "skills",
                    opt(&|l| {
                        sp(l, &|s| {
                            (!s.skills.is_empty())
                                .then(|| serde_json::to_string(&s.skills).unwrap_or_default())
                        })
                    }),
                ),
                (
                    "usage",
                    opt(&|l| {
                        sp(l, &|s| {
                            s.usage
                                .as_ref()
                                .map(|u| serde_json::to_string(u).unwrap_or_default())
                        })
                    }),
                ),
                (
                    "answers",
                    opt(&|l| {
                        sp(l, &|s| {
                            (!s.answers.is_empty())
                                .then(|| serde_json::to_string(&s.answers).unwrap_or_default())
                        })
                    }),
                ),
                ("topic", opt(&|l| sp(l, &|s| own(&s.topic)))),
                (
                    "span",
                    opt(&|l| {
                        sp(l, &|s| {
                            s.span
                                .as_ref()
                                .map(|p| serde_json::to_string(p).unwrap_or_default())
                        })
                    }),
                ),
                ("name", opt(&|l| sp(l, &|s| own(&s.name)))),
                (
                    "reuse",
                    opt(&|l| {
                        sp(l, &|s| {
                            s.reuse
                                .as_ref()
                                .map(|r| serde_json::to_string(r).unwrap_or_default())
                        })
                    }),
                ),
                (
                    "handover_arm",
                    opt(&|l| sp(l, &|s| s.handover.as_ref().map(|h| h.arm.clone()))),
                ),
                (
                    "handover",
                    opt(&|l| sp(l, &|s| s.handover.as_ref().and_then(|h| h.record()))),
                ),
                (
                    "arm_version",
                    opt(&|l| sp(l, &|s| s.arm_version.map(|v| v.to_string()))),
                ),
                (
                    "replaces",
                    opt(&|l| {
                        sp(l, &|s| {
                            (!s.replaces.is_empty()).then(|| s.replaces.join(","))
                        })
                    }),
                ),
                ("made_from_at", ts(rows.iter().map(|l| l.made_from_at))),
            ],
            OnConflict::Recommit,
        )
        .await?;
        // The session log is read at every session's step: the rows just written are cached here, not read back
        // from the catalog by the next step.
        self.wrote(&ns, QA_LOG, after, before).await;
        // A session ended `empty` (an admin's clear) leaves its asker's day count: counts kept here are counted again.
        if rows.iter().any(|l| {
            l.session
                .as_ref()
                .is_some_and(|s| s.ended() == Some(Ended::Empty))
        }) {
            forget_counts(scope);
        }
        // Rows that may take something away from what the activity, advice and lessons pages showed ([`narrows`]):
        // what was kept of those pages is worked out again on their next read here.
        let narrowing = |l: &Logged| narrows(l, actor, shown.contains(&l.answer_id));
        // An asker's own end that doesn't count takes their session only from the reads that leave such sessions out
        // ([`crate::kept_answers::ended_not_counting`]); a row written for another's entry may take anything.
        let own_end = |l: &Logged| crate::sessions::discarded(l) && l.asker == actor;
        if rows.iter().any(|l| narrowing(l) && !own_end(l)) {
            // What took something away, as a kind of row: never whose.
            let why = match rows
                .iter()
                .any(|l| narrowing(l) && crate::sessions::discarded(l))
            {
                true => "a session ended that doesn't count, with something shown of it",
                false => "log rows written for another's entry",
            };
            crate::kept_answers::changed(&ns, why);
        } else if rows.iter().any(|l| narrowing(l) && own_end(l)) {
            crate::kept_answers::ended_not_counting(
                &ns,
                "a session ended that doesn't count, with something shown of it",
            );
        }
        // Said, so the ends that no longer drop anything can be told from the ones that still do: what, never whose.
        let unseen = ending.iter().filter(|id| !shown.contains(**id)).count();
        if unseen > 0 {
            eprintln!(
                "kept answers of {ns} kept: {unseen} session(s) ended that don't count, never logged as counting before"
            );
        }
        let askers: Vec<String> = rows.iter().map(|l| l.asker.clone()).collect();
        self.append_ledger_for(
            &id,
            scope,
            MAIN,
            &format!("log_answer:{actor}"),
            &askers,
            &[],
            &|l: &Ledger| rows_at.in_time().map(|()| l.heads(MAIN)),
        )
        .await?;
        Ok(())
    }
}
