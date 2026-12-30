//! Recorded, scoped dream jobs: the fact pass of `dream`, run in a Kubernetes Job of its own.
//!
//! A job runs the pass, commits its count-only result, then optionally catches up and compacts the scope's Lance
//! indexes. Kubernetes Jobs execute the work; catalog task leases coordinate workers and index maintenance.
//! Cancellation has its own durable record, so a late write from another process cannot erase it.
//!
//! Jobs of an earlier mode, `synthesis`, wrote candidate memory documents from selected episodes. None is created or
//! run now ([`Request::runs`]), but their records are still read: private to their creator, who must still be able
//! to read every selected episode, so deletion and retention hide the job with its sources.

pub mod kubernetes;

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::qa_log::{Logged, StoreQaLog};
use crate::{MAIN, Principal, Scope, Store, now_micros};

pub(crate) const KIND: &str = "dream_job";
/// Of every job's record, whatever its mode (the name is the first mode's); a job of another version isn't resumed.
const VERSION: &str = "synthesis-v1";

/// What a stored synthesis job selected its episodes by. A fact pass takes none.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Inputs {
    pub episode_ids: Vec<String>,
    pub source_prefixes: Vec<String>,
    pub document_prefixes: Vec<String>,
    pub run_ids: Vec<String>,
    pub session_ids: Vec<String>,
    pub about: Vec<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub inputs: Inputs,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub compact: bool,
    /// Total worker budget, including maintenance. Resuming grants a fresh budget.
    #[serde(default = "default_budget")]
    pub budget_seconds: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Only read from stored records, and what a request naming no mode asks for: refused ([`Request::runs`]).
    #[default]
    Synthesis,
    Reconcile,
}

impl Request {
    /// Refused unless it is a fact pass, the one mode that runs.
    pub(crate) fn runs(&self) -> Result<()> {
        ensure!(
            self.mode == Mode::Reconcile,
            "synthesis dreams are no longer run: create one with mode \"reconcile\""
        );
        Ok(())
    }
}

fn default_budget() -> u64 {
    600
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Running,
    Completed,
    Failed,
    Canceled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Selected,
    Synthesizing,
    Reconciling,
    Committed,
    Compacting,
    Finished,
}

/// A user-visible step, separate from the checkpoint used to resume execution. These are actual
/// transitions, never a percentage estimate for an opaque model call or a Lance operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    #[default]
    Queued,
    Synthesizing,
    Reconciling,
    Reconciled,
    CandidatesSaved,
    WaitingForIndex,
    IndexingFacts,
    IndexingPassages,
    CompactingFacts,
    CompactingPassages,
    Finished,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Transition {
    pub at: i64,
    pub status: Status,
    pub step: Step,
    pub attempt: u32,
    pub execution: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Input {
    pub episode_id: String,
    pub source: String,
    pub document: Option<String>,
    pub occurred_at: i64,
    pub content_sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Memory {
    pub path: String,
    pub content: String,
    pub source_episode_ids: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub calls: u64,
    pub cached_calls: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub scope: String,
    pub creator: String,
    pub prompt_version: String,
    pub model: String,
    pub request: Request,
    pub inputs: Vec<Input>,
    pub status: Status,
    pub phase: Phase,
    pub created_at: i64,
    pub updated_at: i64,
    pub ended_at: Option<i64>,
    /// A stored synthesis job's candidate documents.
    pub outputs: Vec<Memory>,
    pub usage: Usage,
    pub maintenance: Option<Value>,
    pub error: Option<String>,
    pub attempts: u32,
    #[serde(default)]
    pub executions: Vec<kubernetes::Execution>,
    #[serde(default)]
    pub authorization: Option<kubernetes::Authorization>,
    #[serde(default)]
    pub step: Step,
    #[serde(default)]
    pub timeline: Vec<Transition>,
    /// Count-only results of a fact reconciliation pass, never source text or model decisions.
    #[serde(default)]
    pub report: Option<Value>,
    /// Kubernetes CronJob execution identity; duplicate trigger pods reuse the same recorded run.
    #[serde(default)]
    pub schedule_key: Option<String>,
}

impl Job {
    fn transition(&mut self) {
        let execution = self.executions.last().map(|e| e.name.clone());
        if self.timeline.last().is_none_or(|t| {
            t.status != self.status
                || t.step != self.step
                || t.attempt != self.attempts
                || t.execution != execution
        }) {
            self.timeline.push(Transition {
                at: self.updated_at,
                status: self.status,
                step: self.step,
                attempt: self.attempts,
                execution,
            });
        }
    }

    /// Lightweight history rows, under the same owner/source ACL checks as the full record. Keep
    /// instructions, identity claims, selected source names and candidate content out of list payloads.
    pub fn summary(&self) -> Value {
        json!({"id":self.id, "scope":self.scope, "creator":self.creator, "model":self.model,
            "status":self.status, "phase":self.phase, "step":self.step,
            "created_at":self.created_at, "updated_at":self.updated_at, "ended_at":self.ended_at,
            "step_started_at":self.timeline.last().map(|t| t.at),
            "input_count":self.inputs.len(), "output_count":self.outputs.len(),
            "compact":self.request.compact, "attempts":self.attempts,
            "execution":self.executions.last(), "execution_count":self.executions.len(), "usage":self.usage,
            "maintenance_status":self.maintenance.as_ref().and_then(|v| v["status"].as_str()),
            "has_error":self.error.is_some(), "mode":self.request.mode,
            "scheduled":self.schedule_key.is_some(), "report":self.report})
    }
}

type JobMutex = tokio::sync::Mutex<()>;
static LOCKS: LazyLock<Mutex<HashMap<String, Weak<JobMutex>>>> = LazyLock::new(Default::default);
static RUNNING: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Default::default);

fn key(store: &Store, scope: &Scope, id: &str) -> String {
    format!("{}:{scope}:{id}", store.index_base())
}

fn lock(store: &Store, scope: &Scope, id: &str) -> Arc<JobMutex> {
    let mut locks = LOCKS.lock().unwrap();
    locks.retain(|_, v| v.strong_count() > 0);
    let slot = locks.entry(key(store, scope, id)).or_default();
    if let Some(lock) = slot.upgrade() {
        return lock;
    }
    let lock = Arc::new(JobMutex::new(()));
    *slot = Arc::downgrade(&lock);
    lock
}

struct Claim(String);
impl Drop for Claim {
    fn drop(&mut self) {
        RUNNING.lock().unwrap().remove(&self.0);
    }
}

fn claim(store: &Store, scope: &Scope, id: &str) -> Result<Claim> {
    let key = key(store, scope, id);
    ensure!(
        RUNNING.lock().unwrap().insert(key.clone()),
        "dream job is already running"
    );
    Ok(Claim(key))
}

/// Record `job` as it stands, a row of its own in the answer log.
pub async fn write(store: &Store, scope: &Scope, job: &Job) -> Result<()> {
    store
        .write_qa(
            scope,
            &job.creator,
            &Logged {
                answer_id: if job.status == Status::Canceled {
                    format!("{}:cancel", job.id)
                } else {
                    job.id.clone()
                },
                asker: job.creator.clone(),
                question: match job.request.mode {
                    Mode::Synthesis => "Scoped memory synthesis",
                    Mode::Reconcile => "Fact reconciliation",
                }
                .into(),
                answer: Some(serde_json::to_string(job)?.into()),
                episodes: Arc::new(job.inputs.iter().map(|i| i.episode_id.clone()).collect()),
                asked_at: job.created_at,
                kind: Some(KIND.into()),
                ..Default::default()
            },
        )
        .await?;
    eprintln!(
        "dream {}: {:?}/{:?} (model attempt {})",
        job.id, job.status, job.phase, job.attempts
    );
    Ok(())
}

/// Record a fact pass before scheduling any model work.
pub async fn create(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    model: &str,
    request: Request,
) -> Result<Job> {
    request.runs()?;
    ensure!(
        serde_json::to_value(&request.inputs)? == serde_json::to_value(Inputs::default())?
            && request.instructions.is_empty(),
        "fact reconciliation works on the scope's fact graph; it accepts no input selectors or instructions"
    );
    record(store, scope, who, model, request, None).await
}

pub(crate) async fn record(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    model: &str,
    request: Request,
    schedule_key: Option<String>,
) -> Result<Job> {
    ensure!(
        !model.trim().is_empty() && model.len() <= 256,
        "model must be 1–256 bytes"
    );
    ensure!(
        (1..=3600).contains(&request.budget_seconds),
        "budget_seconds must be 1–3600"
    );
    let at = now_micros();
    let mut job = Job {
        id: format!("drm_{}", uuid::Uuid::new_v4()),
        scope: scope.to_string(),
        creator: who.user().into(),
        prompt_version: VERSION.into(),
        model: model.into(),
        request,
        inputs: vec![],
        status: Status::Pending,
        phase: Phase::Selected,
        created_at: at,
        updated_at: at,
        ended_at: None,
        outputs: vec![],
        usage: Usage::default(),
        maintenance: None,
        error: None,
        attempts: 0,
        executions: vec![],
        authorization: None,
        step: Step::Queued,
        timeline: vec![],
        report: None,
        schedule_key,
    };
    job.transition();
    write(store, scope, &job).await?;
    Ok(job)
}

/// A job is private to its creator and requires continued access to every selected input.
pub async fn list(store: &Store, scope: &Scope, who: &Principal) -> Result<Vec<Job>> {
    // Polls can reach another Store instance or replica. Refresh both the record and its permission
    // evidence: a cached job must not mask cancellation, a new commit, or a revoked source ACL.
    store.invalidate(crate::SYSTEM_NS, "ledger");
    for table in [
        crate::EPISODES,
        "episode_retractions",
        "retention",
        crate::QA_LOG,
    ] {
        store.invalidate(&scope.namespace(), table);
    }
    let session = store.pin(scope, MAIN).await?;
    let mut jobs = HashMap::<String, Job>::new();
    for log in
        crate::qa_log::list_where(store, scope, None, |l| l.kind.as_deref() == Some(KIND)).await?
    {
        if log.kind.as_deref() != Some(KIND)
            || log.asker != who.user()
            || !log
                .episodes
                .iter()
                .all(|e| session.can_read_episode(e, who))
        {
            continue;
        }
        let job: Job =
            serde_json::from_str(log.answer.as_deref().context("dream job has no record")?)?;
        match jobs.get(&job.id) {
            Some(old)
                if old.status == Status::Canceled
                    || (job.status != Status::Canceled && old.updated_at > job.updated_at) => {}
            _ => {
                jobs.insert(job.id.clone(), job);
            }
        }
    }
    let mut jobs: Vec<_> = jobs.into_values().collect();
    jobs.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
    Ok(jobs)
}

pub async fn get(store: &Store, scope: &Scope, who: &Principal, id: &str) -> Result<Job> {
    list(store, scope, who)
        .await?
        .into_iter()
        .find(|j| j.id == id)
        .context("dream job is unavailable to this caller")
}

/// Scope admins may inspect count-only fact passes, including those created by CronJobs. The caller
/// must enforce current org-admin/team authorization. Private synthesis runs keep their owner ACL.
pub(crate) async fn list_for_admin(
    store: &Store,
    scope: &Scope,
    who: &Principal,
) -> Result<Vec<Job>> {
    let mut jobs: HashMap<String, Job> = list(store, scope, who)
        .await?
        .into_iter()
        .map(|job| (job.id.clone(), job))
        .collect();
    for log in
        crate::qa_log::list_where(store, scope, None, |l| l.kind.as_deref() == Some(KIND)).await?
    {
        let job: Job =
            serde_json::from_str(log.answer.as_deref().context("dream job has no record")?)?;
        if job.request.mode == Mode::Reconcile {
            // Cancellation has a separate durable row. Resolve it in this one scan, as the owner
            // view does, rather than scanning all of history once per scheduled run.
            match jobs.get(&job.id) {
                Some(old)
                    if old.status == Status::Canceled
                        || (job.status != Status::Canceled && old.updated_at > job.updated_at) => {}
                _ => {
                    jobs.insert(job.id.clone(), job);
                }
            }
        }
    }
    let mut jobs: Vec<Job> = jobs.into_values().collect();
    jobs.sort_by(|a, b| (b.created_at, &b.id).cmp(&(a.created_at, &a.id)));
    Ok(jobs)
}

pub(crate) async fn get_for_admin(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
) -> Result<Job> {
    list_for_admin(store, scope, who)
        .await?
        .into_iter()
        .find(|j| j.id == id)
        .context("dream job is unavailable to this caller")
}

/// Serialize a worker transition against cancellation. A canceled job never returns to running/completed.
pub(crate) async fn save(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    mut job: Job,
) -> Result<Job> {
    let mutex = lock(store, scope, &job.id);
    let _guard = mutex.lock().await;
    let mut current = get(store, scope, who, &job.id).await?;
    // Observation can begin before the worker's final commit and finish after Kubernetes exits.
    // Neither that stale failure snapshot nor a delayed progress write may reopen a completed run.
    if current.status == Status::Completed {
        return Ok(current);
    }
    if current.status == Status::Canceled {
        // A model response can finish after cancellation; retain its usage without publishing its output.
        let before = current.usage.clone();
        current.usage.input_tokens = current.usage.input_tokens.max(job.usage.input_tokens);
        current.usage.output_tokens = current.usage.output_tokens.max(job.usage.output_tokens);
        current.usage.calls = current.usage.calls.max(job.usage.calls);
        current.usage.cached_calls = current.usage.cached_calls.max(job.usage.cached_calls);
        if current.usage != before {
            current.updated_at = now_micros().max(current.updated_at + 1);
            write(store, scope, &current).await?;
        }
        return Ok(current);
    }
    ensure!(
        job.executions.len() >= current.executions.len(),
        "a newer execution superseded this worker"
    );
    job.updated_at = now_micros().max(current.updated_at + 1);
    // Fine-grained maintenance writes happen in the callback while run_with retains an earlier
    // snapshot. Preserve their history when the runner later saves its final outcome.
    job.timeline = current.timeline;
    if job.status == Status::Failed && job.phase == current.phase {
        job.step = current.step;
    }
    job.transition();
    write(store, scope, &job).await?;
    Ok(job)
}

pub async fn cancel(store: &Store, scope: &Scope, who: &Principal, id: &str) -> Result<Job> {
    let mutex = lock(store, scope, id);
    let _guard = mutex.lock().await;
    let mut job = get(store, scope, who, id).await?;
    if job.status == Status::Canceled {
        return Ok(job);
    }
    ensure!(
        !matches!(job.status, Status::Completed | Status::Failed),
        "only a pending or running dream can be canceled"
    );
    job.status = Status::Canceled;
    if job.phase == Phase::Compacting {
        job.maintenance = Some(json!({"status":"canceled", "scope":scope.to_string(),
            "in_flight_operation_may_finish":true}));
    }
    job.ended_at = Some(now_micros());
    job.updated_at = now_micros().max(job.updated_at + 1);
    job.transition();
    write(store, scope, &job).await?;
    Ok(job)
}

pub(crate) async fn progress(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    step: Step,
) -> Result<()> {
    let mut job = get(store, scope, who, id).await?;
    ensure!(job.status == Status::Running, "dream is no longer running");
    job.step = step;
    let saved = save(store, scope, who, job).await?;
    ensure!(
        saved.status == Status::Running,
        "dream is no longer running"
    );
    Ok(())
}

/// Run or explicitly resume a job. A committed pass survives a failed maintenance stage and isn't run again on
/// resume.
pub async fn run<C, CF>(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    model: &crate::extract::Extractor,
    compact: C,
) -> Result<Job>
where
    C: FnOnce() -> CF,
    CF: Future<Output = Result<Value>>,
{
    let current = get(store, scope, who, id).await?;
    let ex = model.with_model(&current.model);
    current.request.runs()?;
    // An explicit retry continues a failed scheduled pass immediately; only its first attempt
    // observes the daily/new-fact gate. Committed batches already have their own weighed ledger.
    let scheduled = current.schedule_key.is_some() && current.attempts == 0;
    run_with(
        store,
        scope,
        who,
        id,
        || async move {
            // An org past its limits asks no model (`crate::limits`): the pass ends having changed nothing, so the
            // next one after the allowance resets or is raised weighs what this one would have.
            if let Some(l) = crate::limits::model_gate(scope.org_name()) {
                eprintln!("dream {}: paused: {l}", scope);
                let paused = json!({"result": "paused_by_org_limits", "limit": l.limit.as_str()});
                return (Ok(paused), Usage::default());
            }
            // A pass asked for changes no facts where the scope's extraction is off, as a scheduled one doesn't
            // (`crate::dream::tick`).
            if !scheduled && !crate::extract::model_reads_in(store, scope).await {
                eprintln!("dream {scope}: not run: extraction is off here");
                let off = json!({"result": "skipped", "skipped_for": crate::dream::EXTRACTION_OFF});
                return (Ok(off), Usage::default());
            }
            let pass = if scheduled {
                // The server's nightly gate, on the window: a pass a night however the schedule's times fall.
                match crate::dream::Gate::scheduled() {
                    Ok(mut gate) => {
                        let since = gate.since(crate::now_micros());
                        eprintln!(
                            "dream {scope}: scheduled: a pass is due unless one since {} finished with nothing left",
                            chrono::DateTime::from_timestamp_micros(since)
                                .map_or_else(|| since.to_string(), |t| t.to_rfc3339())
                        );
                        gate.budget.until = Some(
                            std::time::Instant::now()
                                + Duration::from_secs_f64(
                                    current.request.budget_seconds as f64 * 0.85,
                                ),
                        );
                        crate::dream::tick(store, scope, &ex, &gate).await
                    }
                    Err(e) => Err(e),
                }
            } else {
                let budget = crate::dream::Budget {
                    until: Some(
                        std::time::Instant::now()
                            + Duration::from_secs_f64(current.request.budget_seconds as f64 * 0.85),
                    ),
                    ..Default::default()
                };
                crate::dream::pass(store, scope, &ex, &budget, false).await
            };
            let (input_tokens, output_tokens) = ex.usage();
            let calls = ex.calls();
            let usage = Usage {
                input_tokens,
                output_tokens,
                calls: calls.paid,
                cached_calls: calls.cached,
            };
            (pass.map(|report| report.counts()), usage)
        },
        compact,
    )
    .await
}

async fn run_with<S, SF, C, CF>(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    pass: S,
    compact: C,
) -> Result<Job>
where
    S: FnOnce() -> SF,
    SF: Future<Output = (Result<Value>, Usage)>,
    C: FnOnce() -> CF,
    CF: Future<Output = Result<Value>>,
{
    let _claim = claim(store, scope, id)?;
    let mut job = get(store, scope, who, id).await?;
    ensure!(
        !matches!(job.status, Status::Completed | Status::Canceled),
        "dream is already terminal"
    );
    ensure!(
        job.prompt_version == VERSION,
        "resume requires the version the job was created with; create a new job"
    );
    let settled = matches!(
        job.phase,
        Phase::Committed | Phase::Compacting | Phase::Finished
    );
    job.status = Status::Running;
    job.error = None;
    job.ended_at = None;
    job.attempts += 1;
    if !settled {
        job.phase = Phase::Reconciling;
        job.step = Step::Reconciling;
    } else {
        job.step = Step::Reconciled;
    }
    job = save(store, scope, who, job).await?;
    if job.status == Status::Canceled {
        return Ok(job);
    }
    let budget = Duration::from_secs(job.request.budget_seconds);
    let result = tokio::time::timeout(budget, async {
        if !settled {
            store.check_fence()?;
            let log = crate::extract::train_log::Ctx::new(
                // The role its calls have always been kept and traced under.
                "dream-synthesis",
                scope,
                json!({"job_id":job.id, "attempt":job.attempts}),
            );
            let (report, usage) = log.run(pass()).await;
            job.usage.input_tokens += usage.input_tokens;
            job.usage.output_tokens += usage.output_tokens;
            job.usage.calls += usage.calls;
            job.usage.cached_calls += usage.cached_calls;
            log.verdict(json!({"valid":report.is_ok()})).await;
            job.report = Some(report?);
            job.phase = Phase::Committed;
            job.step = Step::Reconciled;
            job = save(store, scope, who, job.clone()).await?;
            if job.status == Status::Canceled {
                return Ok(());
            }
        }
        if job.request.compact {
            job.phase = Phase::Compacting;
            job.step = Step::WaitingForIndex;
            job.maintenance = Some(json!({"status":"running", "scope":scope.to_string()}));
            job = save(store, scope, who, job.clone()).await?;
            if job.status == Status::Canceled {
                return Ok(());
            }
            let details = compact().await?;
            job.maintenance =
                Some(json!({"status":"completed", "scope":scope.to_string(), "details":details}));
        }
        job.status = Status::Completed;
        job.phase = Phase::Finished;
        job.step = Step::Finished;
        job.ended_at = Some(now_micros());
        job = save(store, scope, who, job.clone()).await?;
        anyhow::Ok(())
    })
    .await;
    if !matches!(result, Ok(Ok(()))) {
        job.status = Status::Failed;
        // Fact-pass history is shared with scope admins. Provider diagnostics can echo a prompt
        // containing audience-private facts; keep those diagnostics out of the shared run record.
        job.error = Some(
            "Fact reconciliation failed or exceeded its budget; resume the run or inspect deployment diagnostics"
                .into(),
        );
        job.ended_at = Some(now_micros());
        if job.phase == Phase::Compacting {
            job.maintenance =
                Some(json!({"status":"failed", "scope":scope.to_string(), "error":job.error}));
        }
        job = save(store, scope, who, job).await?;
    }
    Ok(job)
}
