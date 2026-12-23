//! The lesson recurrence counts, retired. Each learning round counted how often people had to tell an agent a served
//! note's lessons again, in one engine document per scope. It named the sessions it counted, so what is stored goes:
//!
//! - **Every version is deleted.** Each server retracts them once per scope ([`sweep`], [`retire`]), as a source's own
//!   delete does: a purge then takes them from storage.
//! - **Forgetting anyone erases them** (`Store::forget_in`), retracted or not: they name sessions without saying whose.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use anyhow::Result;

use crate::{AclTarget, MAIN, RECURRENCE_SOURCE, Scope, Store};

/// The document that held a scope's counts.
pub const DOC: &str = "advice-recurrence";

/// Delete every version of `scope`'s counts. Returns how many.
pub async fn retire(store: &Store, scope: &Scope) -> Result<usize> {
    // Looked for first: a delete naming a source is written down even where nothing is stored under it.
    if store
        .pin(scope, MAIN)
        .await?
        .engine_documents(DOC)
        .is_empty()
    {
        return Ok(0);
    }
    let counts = AclTarget::Source(RECURRENCE_SOURCE.to_string());
    let gone = store
        .retract_episodes(scope, RECURRENCE_SOURCE, &counts)
        .await?;
    Ok(gone.len())
}

/// The scopes this process has retired the counts of.
static RETIRED: LazyLock<Mutex<HashSet<Scope>>> = LazyLock::new(Default::default);

/// The server's step for `scope` (its session sweep): once a process, [`retire`]. One that fails is tried again on a
/// later sweep.
pub async fn sweep(store: &Store, scope: &Scope) {
    if RETIRED.lock().unwrap().contains(scope) {
        return;
    }
    match retire(store, scope).await {
        Ok(n) => {
            if n > 0 {
                eprintln!("advice {scope}: deleted {n} versions of the retired recurrence counts");
            }
            RETIRED.lock().unwrap().insert(scope.clone());
        }
        Err(e) => {
            eprintln!("advice {scope}: the retired recurrence counts aren't deleted yet: {e:#}")
        }
    }
}
