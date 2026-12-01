//! `/admin` `retract_facts`: a local server's caller takes back facts by id while the server runs, as
//! `ampup-memory retract-facts --fact` does with the server stopped. Each fact named goes for every reader, and only
//! it: other facts drawn from the same episode, or quoting the same sentence, stay (`forget_memory` with a fact id
//! takes the sentence too). One commit on main, by `local:<user>`, in the ledger beside the CLI's `cli:<user>`.
//!
//! Body: `{"op": "retract_facts", "org"?, "fact_ids": [...], "reason"?}`. Answers
//! `{"org", "retracted": [...], "already_gone": [...], "unknown": [...]}` (and the `reason`, which the server's log
//! keeps; the ledger has no place for one). An unknown id writes nothing.

use super::*;

/// Most facts one request retracts.
const MAX_FACT_IDS: usize = 1000;

pub(super) async fn handle(
    state: &Arc<State>,
    store: &Store,
    via: &SignIn,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::{Invalid, Refused};
    // The local caller alone, on its own port: no key reaches `/admin` on the keyed port, and no hosted caller
    // (an org admin, an admin key, the operator) is one; there, `retract-facts` runs as the catalog's owner.
    let Some(local) = via.local_admin.as_deref() else {
        return Err(Refused(
            "retract_facts is a local server's (serve --local), for its own caller on its local port".into(),
        )
        .into());
    };
    let org = req["org"].as_str().unwrap_or(local);
    if org != local {
        return Err(Refused(format!("this server serves {local}, not {org}")).into());
    }
    let ids: Vec<String> = req["fact_ids"]
        .as_array()
        .filter(|a| !a.is_empty())
        .and_then(|a| {
            a.iter()
                .map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                })
                .collect()
        })
        .ok_or_else(|| Invalid("fact_ids: a list of fact ids".into()))?;
    if ids.len() > MAX_FACT_IDS {
        return Err(Invalid(format!("at most {MAX_FACT_IDS} fact ids a request")).into());
    }
    let reason = match &req["reason"] {
        Value::Null => None,
        Value::String(r) => Some(crate::audit::clean(r)),
        _ => return Err(Invalid("reason is text".into()).into()),
    };
    let actor = format!(
        "local:{}",
        std::env::var("USER").unwrap_or_else(|_| "owner".into())
    );
    let done = store.retract_fact_ids(&state.scope, &actor, &ids).await?;
    eprintln!(
        "retract_facts in {org} by {actor}: retracted {:?}, already gone {:?}, unknown {:?}{}",
        done.retracted,
        done.already_gone,
        done.unknown,
        reason
            .as_deref()
            .map(|r| format!(" (reason: {r})"))
            .unwrap_or_default()
    );
    let mut v = json!({"org": org});
    v.as_object_mut().unwrap().extend(
        serde_json::to_value(&done)?
            .as_object()
            .cloned()
            .unwrap_or_default(),
    );
    if let Some(r) = reason {
        v["reason"] = json!(r);
    }
    Ok(v)
}
