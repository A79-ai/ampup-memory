//! `/admin {op: "share_note", episode_id, share?: true|false}`: a person makes a note of their own the team's
//! (`share`, the default), or theirs alone again, where the org lets its people decide between themselves (its
//! `member_decisions`). It is the same note either way: who reads it changes, and with it who reads the facts drawn
//! from it, so forgetting it takes it from everyone, and no copy is left behind.
//!
//! Only the person who wrote it, on a note only they read (or, taking it back, one everyone in the scope does): never
//! someone else's, a key's, an import's or a connector's record, one shared with a group by name, what the server files
//! under a person (their profile, a run's trace, a session's record or transcript, a recording), or the note a coding
//! session's hooks keep (all that was said in it, which no one reads through to share), whatever its session's id looks
//! like. Anything else is
//! refused as a note that isn't there. A fact in it on a thing someone owns waits for its owner, as any widening does:
//! the note stays as it was, and the refusal says so.

use anyhow::Result;
use serde_json::{Value, json};

use crate::people::directory::{Invalid, Refused};
use crate::{FORGOTTEN, MAIN, Principal, Scope, Store, auth};

pub(super) async fn handle(
    store: &Store,
    who: &Principal,
    members: bool,
    scope: &Scope,
    req: &Value,
) -> Result<Value> {
    if !members {
        return Err(Refused(
            "sharing a note of your own is off here: an org admin turns member_decisions on".into(),
        )
        .into());
    }
    let id = req["episode_id"].as_str().unwrap_or_default();
    if id.is_empty() {
        return Err(Invalid("episode_id names the note".into()).into());
    }
    let share = match &req["share"] {
        Value::Null => true,
        Value::Bool(b) => *b,
        _ => return Err(Invalid("share is true or false".into()).into()),
    };
    let me = auth::norm_id(who.user());
    let session = store.pin(scope, MAIN).await?;
    let source = session
        .episode_sources(store, who, &[id.to_string()])
        .await?
        .remove(id)
        .map(|(s, _)| s);
    let (own, team) = (vec![format!("user:{me}")], vec!["*".to_string()]);
    let (from, to) = if share { (&own, &team) } else { (&team, &own) };
    let theirs = source.as_deref().is_some_and(|s| {
        super::conflict_ops::person_of(s).as_deref() == Some(me.as_str())
            && crate::profile::author_of(s).is_some_and(|(_, rest)| {
                crate::profile::is_note(rest)
                    && (crate::keep::is_kept(rest)
                        || crate::keep::conversation_noted(rest).is_none())
            })
    });
    let stands = session.vis().acls.get(id).is_some_and(|acl| {
        let acl: Vec<String> = acl
            .iter()
            .filter(|a| *a != FORGOTTEN)
            .map(|a| match a.strip_prefix("user:") {
                Some(u) => format!("user:{}", auth::norm_id(u)),
                None => a.clone(),
            })
            .collect();
        acl == *from
    });
    if !theirs || !stands {
        return Err(Refused(format!(
            "no note {id:?} of yours that {} reads",
            if share { "only you" } else { "the whole team" }
        ))
        .into());
    }
    let target = crate::AclTarget::Episode(id.to_string());
    store
        .change_acl(scope, who.user(), &target, to)
        .await
        .map_err(|e| match crate::governance::OwnerApprovalRequired::refused(&e) {
            true => Refused(
                "it holds a fact about something with an owner, who must approve who reads it: the note is as it was"
                    .into(),
            )
            .into(),
            false => e,
        })?;
    eprintln!(
        "note {} in {scope} by {}",
        if share { "shared" } else { "made private" },
        who.user()
    );
    Ok(json!({"episode_id": id, "shared": share, "readers": to}))
}
