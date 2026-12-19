//! Independent search for a hook. The original process can exit as soon as advice
//! is ready. A worker owns just the search, never the session or advice request.
//!
//! Every search names the memory session it is for, so the server knows its arm: in an org running a holdout, a
//! recall naming no session is answered with nothing in both arms. A prompt's search waits for its session to open;
//! a start's is launched once its session is open, and names it.

use super::*;

const TTL: u64 = 60;
const SLOT: &str = "recall-job";

pub(super) fn pending(session: &str) -> bool {
    claim_or_read(SLOT, session, false)
        .and_then(|job| marker("recall-result", &job))
        .is_some_and(|path| path.exists())
}

/// Retire the previous task even if its search is still in flight.
pub(super) fn clear(session: &str) {
    if let Some(job) = claim_or_read(SLOT, session, true) {
        finish(&job);
        remove("recall-result", &job);
    }
}

fn remove(kind: &str, job: &str) {
    if let Some(path) = marker(kind, job) {
        let _ = std::fs::remove_file(path);
    }
}

fn waiting(job: &str) -> bool {
    marker("recall-wait", job).is_some_and(|m| m.exists())
}

fn finish(job: &str) {
    remove("recall-wait", job);
    remove("recall-now", job);
}

/// A prompt supplies a redacted query. A waiting start delegates the repo lookup
/// and starter import, with the memory session it opened (`opened`; none: the import alone).
/// Only pass the fields needed by the worker over stdin.
pub(super) async fn launch(
    client: &Client,
    input: &Value,
    harness: Harness,
    query: Option<String>,
    opened: Option<String>,
) -> Option<String> {
    let session = session_of(input);
    let slot = marker(SLOT, session)?;
    let reader = reader_key(client).await;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let job = format!("{reader}-{}-{nonce}", std::process::id());
    let req = json!({
        "session_id": session, "cwd": cwd_of(input), "query": query, "opened": opened,
        "job": job, "reader": reader, "at": now_secs()
    });
    if ended(input) {
        return None;
    }
    clear(session);
    write_whole(&slot, &job).ok()?;
    if std::env::var_os(DETACHED).is_none() {
        first("recall-wait", &job);
    }
    if let Err(e) = detach(&req.to_string(), "recall-only", harness) {
        finish(&job);
        warn(format!("could not start memory search: {e:#}"));
        return None;
    }
    Some(job)
}

fn current(input: &Value, job: &str) -> bool {
    !ended(input) && claim_or_read(SLOT, session_of(input), false).as_deref() == Some(job)
}

pub(super) async fn worker(input: &Value) -> Result<()> {
    let client = Client::from_env(Duration::from_secs(30));
    let job = input["job"].as_str().context("missing recall job")?;
    if !current(input, job)
        || input["reader"].as_str() != Some(reader_key(&client).await.as_str())
        || now_secs().abs_diff(input["at"].as_u64().unwrap_or_default()) > TTL
    {
        return Ok(());
    }
    let query = input["query"].as_str();
    let search = async {
        let found = match query {
            Some(q) => match session_for(input, job).await {
                Some(id) => {
                    recall(
                        &client,
                        q,
                        "that may bear on this",
                        RECALL_CHARS,
                        (true, Some(id)),
                    )
                    .await?
                }
                None => None,
            },
            None => match (git_repo(input), input["opened"].as_str()) {
                (Some(repo), Some(id)) => {
                    let about = format!("about {repo}");
                    let id = Some(id.to_string());
                    recall(&client, &repo, &about, START_FACTS, (false, id)).await?
                }
                _ => None,
            },
        };
        // Done, found or not: a start waiting on it ([`wait`]) stops waiting.
        if current(input, job)
            && let Some(path) = marker("recall-result", job)
        {
            let late = match found {
                Some(Recall { now, late }) => {
                    // The completion marker contains only pointers. Make fact text
                    // available separately while this specific foreground hook waits.
                    if waiting(job)
                        && let Some(to) = marker("recall-now", job)
                    {
                        write_whole(&to, &now)?;
                        if !waiting(job) {
                            remove("recall-now", job);
                        }
                    }
                    late
                }
                None => None,
            };
            let data = json!({"late": late, "at": input["at"]});
            write_whole(&path, &data.to_string())?;
            if !current(input, job) {
                let _ = std::fs::remove_file(path);
                finish(job);
            }
        }
        Ok(())
    };
    let import = async {
        if query.is_none() {
            import_starter(&client, input).await?;
        }
        Ok(())
    };
    let (found, imported): (Result<()>, Result<()>) = tokio::join!(search, import);
    found.and(imported)
}

/// The memory session a prompt's search is for: the open one, else the one its start is still opening, waited for
/// as long as an opening takes ([`opening_wait`]) while the search is still wanted. None after that: then nothing is
/// asked, as a recall naming no session can't be told which arm of a holdout it is in.
async fn session_for(input: &Value, job: &str) -> Option<String> {
    let waited = std::time::Instant::now();
    loop {
        if let Some(id) = session_id(input) {
            return Some(id);
        }
        if !current(input, job) || waited.elapsed() >= opening_wait() {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Waits, until `until` at the latest, for search `job` to be done: a start that waits ([`Harness::start_waits`])
/// asks for the repo once its session is open, inside its own time.
pub(super) async fn wait(job: &str, until: tokio::time::Instant) {
    while tokio::time::Instant::now() < until
        && !marker("recall-result", job).is_some_and(|p| p.exists())
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// No network wait here. Only the requesting hook gets fact text. A later hook
/// gets source pointers for a new permission-checked read, never delayed facts.
pub(super) async fn take(
    client: &Client,
    input: &Value,
    own: Option<&str>,
    budget: usize,
) -> Option<String> {
    if budget == 0 {
        if let Some(job) = own {
            finish(job);
        }
        return None;
    }
    let reader = reader_key(client).await;
    let claim = || {
        let job = claim_or_read(SLOT, session_of(input), false)?;
        if ended(input)
            || own.is_some_and(|mine| mine != job.as_str())
            || (own.is_none() && waiting(&job))
            || !job.starts_with(&format!("{reader}-"))
        {
            return None;
        }
        let raw = claim_or_read("recall-result", &job, true)?;
        let result: Value = serde_json::from_str(&raw).ok()?;
        if now_secs().abs_diff(result["at"].as_u64()?) > TTL || !current(input, &job) {
            return None;
        }
        if own.is_some()
            && let Some(text) = claim_or_read("recall-now", &job, true)
        {
            return within(&text, budget);
        }
        within(result["late"].as_str()?, budget)
    };
    let found = claim();
    if let Some(job) = own {
        finish(job);
    }
    found
}

/// Only opaque source IDs survive a late search. Full facts, source labels and
/// episode text are omitted. The server checks access on get_episode.
pub(super) fn pointers(facts: &[Value], passages: &[Value]) -> Option<String> {
    let mut ids = Vec::new();
    for id in facts
        .iter()
        .flat_map(|f| f["source_episodes"].as_array().into_iter().flatten())
        .chain(passages.iter().map(|p| &p["episode_id"]))
        .filter_map(Value::as_str)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
        })
    {
        if !ids.contains(&id) {
            ids.push(id);
            if ids.len() == RECALL {
                break;
            }
        }
    }
    if ids.is_empty() {
        return None;
    }
    Some(format!(
        "{RECALL_LEAD}, related sources for the earlier request (read with get_episode):\n- {}",
        ids.join("\n- ")
    ))
}
