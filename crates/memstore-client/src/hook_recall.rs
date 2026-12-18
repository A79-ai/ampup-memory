//! Independent search for a hook. The original process can exit as soon as advice
//! is ready. A worker owns just the search, never the session or advice request.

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
/// and starter import. Only pass the fields needed by the worker over stdin.
pub(super) async fn launch(
    client: &Client,
    input: &Value,
    harness: Harness,
    query: Option<String>,
) -> Option<String> {
    let session = session_of(input);
    let slot = marker(SLOT, session)?;
    let reader = recall_key(client, "reader").await;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let job = format!("{reader}-{}-{nonce}", std::process::id());
    let req = json!({
        "session_id": session, "cwd": cwd_of(input), "query": query,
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
        || input["reader"].as_str() != Some(recall_key(&client, "reader").await.as_str())
        || now_secs().abs_diff(input["at"].as_u64().unwrap_or_default()) > TTL
    {
        return Ok(());
    }
    let query = input["query"].as_str();
    let search = async {
        let found = match query {
            Some(q) => {
                recall(
                    &client,
                    q,
                    "that may bear on this",
                    RECALL_CHARS,
                    (true, session_id(input)),
                )
                .await?
            }
            None => {
                let Some(repo) = git_repo(input) else {
                    return Ok(());
                };
                let result = recall(
                    &client,
                    &repo,
                    &format!("about {repo}"),
                    START_FACTS,
                    (false, None),
                )
                .await?;
                if let Some(path) = marker("recall", &recall_key(&client, &repo).await) {
                    match result.as_ref().and_then(|r| r.kept.as_ref()) {
                        Some(text) => write_whole(&path, text)?,
                        None => {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
                result
            }
        };
        if let Some(Recall { now, late, .. }) = found
            && current(input, job)
            && let Some(path) = marker("recall-result", job)
        {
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
    let reader = recall_key(client, "reader").await;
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
