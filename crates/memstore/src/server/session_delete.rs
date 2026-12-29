//! `/admin` `session_delete`: delete one session from Traces by the id its row has, with the rest of its
//! conversation (the sessions a compaction or an idle gap split it into share a `thread`, and one transcript).
//!
//! Who may: the person whose session it is, signed in as themselves, and their org's admins (where the org shows its
//! admins each person's activity) in the org's own memory, never a team's, or the operator for anyone's. Never a service key. A session that isn't there and
//! one the caller may not delete are refused alike.
//!
//! What goes, for every reader, from their next read. Each session is marked forgotten by its own id first
//! ([`memstore_core::deleted_session`]), as its author forgets a conversation: nothing a client sends of it later is
//! kept or listed, a purge takes its row, and the delete asked again finds it by the mark and finishes. Then each
//! part's record and its conversation so far, by their exact sources, so the same record arriving again later stays
//! deleted ([`Store::retract_episodes`]); and, where a harness named the conversation, everything kept of it (its
//! transcript, its hook note, its OpenTelemetry copies), forgotten whole as with `/turns/forget`. The rows leave
//! storage at the next purge. Recorded in the org's audit before anything changes: who and which session, never what
//! it said.
//!
//! Body: `{"op": "session_delete", "org", "team"?, "id"}`. Answers `{"org", "scope", "id", "sessions", "episodes"}`.

use super::*;

pub(super) async fn handle(
    state: &Arc<State>,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
    req: &Value,
) -> Result<Value> {
    use crate::people::directory::{Directory, Invalid, Refused, user_id};
    let org = req["org"].as_str().unwrap_or_default();
    crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
    let id = req["id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Invalid("id: the session's id, as Traces lists it".into()))?;
    if !superuser && via.key.is_some() {
        return Err(Refused(
            "a key deletes no session: its person does, signed in, or an admin of its org".into(),
        )
        .into());
    }
    let dir = Directory::load(store).await?;
    let admin = superuser || dir.is_admin(who.user(), via, org);
    // A team is isolated from the rest of its org, its admins included: only its own readers.
    let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
        Some(t) if superuser => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
        None if admin => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        team => dir
            .resolve(who.user(), via, Some(org), team)
            .map_err(|e| Refused(format!("{e:#}")))?,
    };
    // Anyone's, as an admin reads anyone's: not where the org keeps each person's activity to themselves.
    // And in the org's own memory alone: a team's is its members' ([`every_session`]).
    let anyones = superuser
        || (admin && dir.shows_activity(org) && matches!(scope, Scope::Org | Scope::NamedOrg(_)));
    let me = user_id(who.user());
    let theirs = |l: &crate::qa_log::Logged| {
        l.session.is_some() && !crate::qa_log::internal(l) && (anyones || user_id(&l.asker) == me)
    };
    // With the rows held for the next flush, as Traces lists them; and those a delete that didn't finish (its server
    // stopped) marked and so hid, whichever of a conversation's sessions it got to: asked again, by any of their ids,
    // it goes on with all of them.
    let mut log = crate::sessions::list(store, &scope).await?;
    let marked = crate::qa_log::rows_where(store, &scope, |vis, l| {
        l.session.is_some()
            && vis.forgot_conversation(&memstore_core::deleted_session(&l.answer_id), &l.asker)
    })
    .await?;
    let listed: std::collections::HashSet<String> =
        log.iter().map(|l| l.answer_id.clone()).collect();
    log.extend(
        marked
            .into_iter()
            .filter(|l| !listed.contains(&l.answer_id)),
    );
    let Some(first) = log.iter().find(|l| l.answer_id == id && theirs(l)) else {
        return Err(Refused(format!(
            "no session {id:?} in {scope} that {} may delete (a person deletes their own, an org's admins anyone's)",
            who.user()
        ))
        .into());
    };
    let session = first.session.as_ref().expect("a session's row");
    // The app a harness keeps its conversations under: its name before any `:`.
    let app_of = |s: &crate::qa_log::SessionPart| -> Option<String> {
        (s.harness.as_deref())
            .and_then(|h| h.split(':').next())
            .map(str::to_string)
    };
    let thread = session.thread.as_deref();
    let parts: Vec<&crate::qa_log::Logged> = match thread {
        None => vec![&**first],
        Some(t) => log
            .iter()
            .map(|l| &**l)
            .filter(|l| {
                l.asker == first.asker
                    && !crate::qa_log::internal(l)
                    && l.session
                        .as_ref()
                        .is_some_and(|s| s.thread.as_deref() == Some(t))
            })
            .collect(),
    };
    let author = as_member(&Principal::new(&first.asker, &[]), org);
    let signed = provenance(&author, "");
    // Checked before anything changes: every name that is marked.
    use crate::turns_append::{forget_listed, names};
    let deleted = memstore_core::DELETED_APP;
    if let Some(p) = parts.iter().find(|p| !names(deleted, &p.answer_id)) {
        return Err(Invalid(format!(
            "session {:?} has no id a delete can mark",
            p.answer_id
        ))
        .into());
    }
    // The conversation a harness named. One whose name a harness could not have sent a transcript under has none.
    // Under each app its sessions were kept by: an agent may name its client differently from one start to the next.
    let apps: std::collections::BTreeSet<String> = (parts.iter())
        .filter_map(|p| app_of(p.session.as_ref()?))
        .filter(|a| !a.is_empty() && a != "named")
        .collect();
    let named: Vec<(String, &str)> = (apps.into_iter())
        .filter_map(|a| Some((a, thread?)))
        .filter(|(a, t)| names(a, t))
        .collect();
    // Said before the first change, so a delete that stops part way is on record too.
    store
        .append_audit(&[crate::audit::Entry {
            at: chrono::Utc::now().timestamp_micros(),
            kind: crate::audit::Kind::Change,
            org: Some(org.to_string()),
            incarnation: Some(dir.orgs.get(org).map_or(0, |o| o.created_at)),
            actor: crate::audit::clean(who.user()),
            scope: Some(scope.to_string()),
            path: None,
            detail: Some(format!(
                "delete session {id} of {}: {} sessions",
                crate::audit::clean(&first.asker),
                parts.len()
            )),
            owner: None,
            status: None,
            count: 1,
            reads: 0,
            writes: 0,
        }])
        .await?;
    // Each session is marked forgotten by its own id first, as its author forgets a conversation: nothing more of it
    // is kept or listed from here on (one a client opened with no thread has no other name), a purge takes its row,
    // and the delete asked again finds it by the mark and goes on.
    let copies_of = (!state.fixed()).then_some(first.asker.as_str());
    for p in &parts {
        let of = (deleted, p.answer_id.as_str());
        forget_listed(store, &scope, &author, &signed, copies_of, of).await?;
    }
    // Their records, by their exact sources, so the same record arriving later stays deleted. What this server still
    // holds of them is written first: a delete by source takes what was written until then.
    let mut targets = Vec::with_capacity(parts.len() * 2);
    for p in &parts {
        let record = format!("{signed}{}{}", crate::SESSION_SOURCE, p.answer_id);
        targets.push(crate::AclTarget::Source(format!("{record}:conversation")));
        targets.push(crate::AclTarget::Source(record));
    }
    for t in &targets {
        crate::sessions::commit_named(store, &scope, t).await?;
    }
    let gone = store.retract_all(&scope, who.user(), &targets).await?;
    // What read them leaves the training log, as with any delete.
    for id in &gone {
        if let Err(e) = crate::extract::train_log::purge_ref(&scope, "episode", id).await {
            eprintln!("training log: not purged of episode {id}: {e:#}");
        }
    }
    for p in &parts {
        crate::sessions::unlog(&scope, &p.answer_id).await;
    }
    // And what the harness sent of the conversation: its transcript, its note, its OpenTelemetry copies.
    for (app, t) in &named {
        let of = (app.as_str(), *t);
        forget_listed(store, &scope, &author, &signed, copies_of, of).await?;
    }
    eprintln!(
        "session_delete in {scope} by {}: {id} ({} sessions of {}): {} episodes",
        who.user(),
        parts.len(),
        first.asker,
        gone.len()
    );
    Ok(json!({"org": org, "scope": scope.to_string(), "id": id,
              "sessions": parts.len(), "episodes": gone.len()}))
}
