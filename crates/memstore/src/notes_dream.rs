//! The notes dream, retired. It dreamed over each person's own notes against the records of their own sessions and
//! filed what it concluded beside them, readable by that person alone. The fact dream (`crate::dream`) weighs what a
//! person's notes and sessions give in their own pass instead.
//!
//! What it wrote stays reserved and goes:
//!
//! - **Its records are retired.** Each server forgets every one of them once per scope ([`sweep`], [`retire`]): its
//!   ACL becomes one no reader holds, so nothing serves it, and a purge erases it as any forgotten episode, its body
//!   (which may quote a session) with it. Forgetting the person deletes them too: their source names them
//!   (`crate::is_profile_source`).
//! - **Their place stays reserved.** No note may write under [`PREFIX`] or their source ([`SOURCE_TAIL`]), extraction
//!   reads nothing there, and a commit by a notes dreamer ([`ACTOR`]) is never taken for a fact dream's pass.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use anyhow::Result;

use crate::{AclTarget, EPISODES, FORGOTTEN, MAIN, Scope, Store};

/// What followed a person in its records' source, `mcp:remember_memory:<them>:memstore:dream`.
pub const SOURCE_TAIL: &str = crate::NOTES_DREAM_SOURCE_TAIL;
/// Where its records were kept, under a hash of the person's id (`notes-dream/<hash>/...`).
pub const PREFIX: &str = "notes-dream/";
/// Every notes dreamer committed as `dream:notes:<model>@<version>`.
pub const ACTOR: &str = "dream:notes:";

/// A person's source for its records (`mcp:remember_memory:<them>:memstore:dream`).
pub fn source(author: &str) -> String {
    format!("{}:{author}:{SOURCE_TAIL}", crate::REMEMBER_SOURCE)
}

/// Forget every record of the retired notes dream in `scope` that some reader may still read. Returns how many.
pub async fn retire(store: &Store, scope: &Scope) -> Result<usize> {
    let vis = store.visibility(scope, MAIN).await?;
    let snap = store.rows(&scope.namespace(), EPISODES).await?;
    let mut gone: Vec<AclTarget> = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    for b in snap.rows.iter() {
        let (ids, sources) = (crate::strings(b, "episode_id"), crate::strings(b, "source"));
        let documents = crate::optional_strings(b, "document");
        for i in 0..ids.len() {
            let record = crate::profile::author_of(&sources[i])
                .is_some_and(|(_, rest)| rest == SOURCE_TAIL)
                && documents[i]
                    .as_deref()
                    .is_some_and(|d| d.starts_with(PREFIX));
            let readable = vis
                .acls
                .get(&ids[i])
                .is_some_and(|acl| acl.iter().any(|a| a != FORGOTTEN));
            if record && readable && seen.insert(ids[i].clone()) {
                gone.push(AclTarget::Episode(ids[i].clone()));
            }
        }
    }
    if gone.is_empty() {
        return Ok(0);
    }
    store
        .change_acl_all(scope, crate::keep::SHARER, &gone, &[FORGOTTEN.to_string()])
        .await
}

/// The scopes this process has retired the records of, or is retiring them in.
static RETIRED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// The server's step for `scope` (its session sweep): once a process, [`retire`] in the background. Never fails the
/// sweep; one that fails is tried again on a later sweep.
pub fn sweep(store: &Store, scope: &Scope) {
    let key = scope.to_string();
    if !RETIRED.lock().unwrap().insert(key.clone()) {
        return;
    }
    let (store, scope) = (store.clone(), scope.clone());
    let org = scope.org_name().map(str::to_string);
    tokio::spawn(crate::log_org::with(org.as_deref(), async move {
        // Named in a memory jump's line while it runs ([`crate::running`]).
        let _running = crate::running::running(format!("notes dream retire {scope}"));
        match retire(&store, &scope).await {
            Ok(0) => {}
            Ok(n) => {
                eprintln!("notes dream {scope}: forgot {n} records of the retired notes dream")
            }
            Err(e) => {
                eprintln!("notes dream {scope}: its records are not retired yet: {e:#}");
                RETIRED.lock().unwrap().remove(&key);
            }
        }
    }));
}
