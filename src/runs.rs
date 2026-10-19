//! Runs (G11, GM11): an agent's task run kept so its outcome can teach the memory later. `record_run` (MCP)
//! and `POST /runs {task, trace, used, goal?, outcome?, advice?}` keep:
//!
//! - what the run used: an entry in the answer log ([`crate::qa_log`]) naming the facts it read, checked
//!   against what the caller may read; its id is the run's id;
//! - its trace: an episode of the caller's own, readable by them alone (a teammate never sees another
//!   person's runs), signed like `remember_memory` with the source `run:<id>`. The situation key `get_advice`
//!   named for the task (`advice`) is a line of its own, `Advice: <key>`, between the task and the trace, so
//!   a run can be told apart by the advice it was given.
//!
//! `reward_run {run_id, reward, reason?}` (`POST /runs/reward`) attaches the outcome later, from -1 to 1: only
//! the person who recorded the run may. Only a person records runs: a service key has no ACL id of its own, so
//! its trace couldn't be kept to itself.

use anyhow::Result;
use serde_json::{Value, json};

use crate::{Episode, Principal, Scope, Store};

/// Longest trace kept, in characters.
const MAX_TRACE: usize = 20_000;
/// Longest reward reason kept, in characters.
const MAX_REASON: usize = 500;
/// Longest advice key kept, in characters: a situation key is a category and a situation, a few words each.
const MAX_ADVICE: usize = 200;

/// A caller's mistake, said back to them as is.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

fn refuse(m: String) -> anyhow::Error {
    Refused(m).into()
}

/// The answer log's refusals as this module's.
fn relay(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<crate::qa_log::Refused>() {
        Some(r) => refuse(r.0.clone()),
        None => e,
    }
}

/// Records a run. `signed` prefixes the trace episode's source (`mcp:remember_memory:<caller>:`, so it is
/// signed like a remembered note; `run:<id>` follows) and `acl` keeps it to the caller. Returns the run id.
pub async fn record(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    person: bool,
    acl: &[String],
    signed: &str,
    args: &Value,
) -> Result<String> {
    if !person {
        return Err(refuse(format!(
            "a run is a person's: {} is a key",
            who.user()
        )));
    }
    let task = args["task"].as_str().unwrap_or_default().trim();
    let trace = args["trace"].as_str().unwrap_or_default().trim();
    if task.is_empty() || trace.is_empty() {
        return Err(refuse("task and trace are required".into()));
    }
    if trace.chars().count() > MAX_TRACE {
        return Err(refuse(format!("trace is at most {MAX_TRACE} characters")));
    }
    let outcome = args["outcome"]
        .as_str()
        .map(str::trim)
        .filter(|o| !o.is_empty());
    let advice = advice_key(&args["advice"])?;
    // What it used must be facts the caller may read: checked before anything is written.
    let entry =
        json!({"question": task, "cited": args["used"], "goal": args["goal"], "answer": outcome});
    crate::qa_log::check(store, scope, who, &entry)
        .await
        .map_err(relay)?;
    // The day's cap before anything is written: a refused run leaves no trace behind.
    crate::qa_log::runs_cap(store, scope, who)
        .await
        .map_err(relay)?;
    let id = uuid::Uuid::new_v4().to_string();
    let used: Vec<&str> = args["used"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    // The advice line sits before `Trace:`, which the advice learner splits the body on.
    let advice = advice.map_or(String::new(), |a| format!("Advice: {a}\n\n"));
    let mut body = format!("Run {id}\n\nTask: {task}\n\n{advice}Trace:\n{trace}\n");
    if !used.is_empty() {
        body.push_str(&format!("\nUsed facts: {}\n", used.join(", ")));
    }
    if let Some(o) = outcome {
        body.push_str(&format!("\nOutcome: {o}\n"));
    }
    let entries: Vec<&str> = acl.iter().map(String::as_str).collect();
    let ep = Episode::sourced(&format!("{signed}run:{id}"), body.as_bytes(), &entries);
    // The trace first, then the log entry naming it: a trace forgotten takes its entry with it, and a trace
    // that couldn't be written (a cap) leaves no entry behind.
    store
        .commit(scope, who.user(), std::slice::from_ref(&ep), &[])
        .await?;
    crate::qa_log::log_run(store, scope, who, &id, &entry, &ep.episode_id)
        .await
        .map_err(relay)?;
    Ok(id)
}

/// The situation key `get_advice` named, as `record_run` is given it: one line of at most [`MAX_ADVICE`]
/// characters, with the backticks the advice's `Situation:` line wraps it in taken off. None when absent or empty.
fn advice_key(v: &Value) -> Result<Option<String>> {
    let key = match v {
        Value::Null => return Ok(None),
        Value::String(s) => s.trim().trim_matches('`').trim(),
        _ => {
            return Err(refuse(
                "advice is the situation key get_advice named, as a string".into(),
            ));
        }
    };
    if key.chars().any(char::is_control) {
        return Err(refuse(
            "advice is one line: the situation key get_advice named".into(),
        ));
    }
    if key.chars().count() > MAX_ADVICE {
        return Err(refuse(format!("advice is at most {MAX_ADVICE} characters")));
    }
    Ok((!key.is_empty()).then(|| key.to_string()))
}

/// Rewards a run the caller recorded.
pub async fn reward(store: &Store, scope: &Scope, who: &Principal, args: &Value) -> Result<String> {
    let id = args["run_id"].as_str().unwrap_or_default().trim();
    if id.is_empty() {
        return Err(refuse("run_id is required".into()));
    }
    let Some(r) = args["reward"].as_f64() else {
        return Err(refuse("reward is a number from -1 to 1".into()));
    };
    let reason = args["reason"]
        .as_str()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    if reason.is_some_and(|r| r.chars().count() > MAX_REASON) {
        return Err(refuse(format!("reason is at most {MAX_REASON} characters")));
    }
    crate::qa_log::reward(store, scope, who, id, r, reason)
        .await
        .map_err(relay)?;
    Ok(id.to_string())
}
