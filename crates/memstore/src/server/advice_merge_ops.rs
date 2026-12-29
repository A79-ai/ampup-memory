//! The `/admin` ops of aggressive advice merging ([`crate::advice_merge`]):
//!
//! - `merge_advice {org, team?, own?, ask?}`: a dry run. What an aggressive merge would do now (candidate pairs, the
//!   confirming model's verdicts, the groups, each merged note's items carried over and found the same, notes and
//!   items before and after), written nowhere. The team's advice for the org's admins (or the operator); `own: true`,
//!   the caller's own, for anyone. `ask: false` asks no model: the candidates alone.
//! - `unmerge_advice {org, team?, own?, keys, acl?}`: undoes the aggressive merges of `keys` (the merged situations'
//!   old keys): situations, runs and notes back as they were, the pairs kept apart from then on
//!   ([`crate::advice::unmerge`]). The team's for its admins, `own: true` the caller's own. It writes the advice map,
//!   as a learn does: the writer lease's holder, while no learn runs in the scope; any other server queues it for the
//!   writer ([`crate::advice_requests`]).
//!
//! Neither changes who reads anything: a merge and its undo stay inside one map, the team's or one person's, written
//! for the audience that map already has.

use super::*;
use crate::people::directory::{Directory, Invalid, Refused};

pub(super) async fn handle(
    state: &State,
    store: &Store,
    who: &Principal,
    via: &SignIn,
    superuser: bool,
    req: &Value,
) -> Result<Value> {
    let org = req["org"].as_str().unwrap_or_default();
    crate::check_name("org", org).map_err(|e| Invalid(e.to_string()))?;
    let dir = Directory::load(store).await?;
    let own = req["own"] == true;
    let unmerging = req["op"] == "unmerge_advice";
    let verb = if unmerging {
        "unmerge"
    } else {
        "plan merges of"
    };
    if !own && !superuser && !dir.is_admin(who.user(), via, org) {
        return Err(Refused(format!(
            "{} may not {verb} org {org}'s team advice (only its admins may; own: true for your own)",
            who.user()
        ))
        .into());
    }
    // A team is isolated from the rest of its org, its admins included: only its own readers.
    let scope = match req["team"].as_str().filter(|t| !t.is_empty()) {
        Some(t) if superuser && !own => Scope::team(org, t).map_err(|e| Invalid(e.to_string()))?,
        None if superuser && !own => Scope::org(org).map_err(|e| Invalid(e.to_string()))?,
        t => dir
            .resolve(who.user(), via, Some(org), t)
            .map_err(|e| Refused(format!("{e:#}")))?,
    };
    let space = match own {
        true => crate::advice::Space::mine(who.user()),
        false => crate::advice::Space::team(),
    };
    let acl: Vec<String> = match &req["acl"] {
        Value::Null => vec!["*".into()],
        v => serde_json::from_value(v.clone())
            .map_err(|_| Invalid("acl is a list of ACL entries, such as group:sales".into()))?,
    };
    if !unmerging {
        let ask = req["ask"].as_bool() != Some(false);
        let cx = match ask {
            true => crate::extract::Extractor::advice_from_env()?
                .map(|cx| cx.scoped(Some(&dir), &scope, |s| s.advice_model.as_ref())),
            false => None,
        };
        let plan = crate::advice::merge_plan(store, &scope, cx.as_ref(), &acl, &space, ask).await?;
        let mode = crate::advice_merge::mode(store, &scope).await;
        return Ok(
            json!({"org": org, "scope": scope.to_string(), "own": own, "dry_run": true,
                         "mode": format!("{mode:?}").to_lowercase(), "plan": plan}),
        );
    }
    let keys: std::collections::BTreeSet<String> = serde_json::from_value(req["keys"].clone())
        .ok()
        .filter(|k: &std::collections::BTreeSet<String>| !k.is_empty())
        .ok_or_else(|| {
            Invalid("keys is a list of merged situations' keys (category/situation)".into())
        })?;
    if !cell::mine(&scope) {
        return Err(Refused(format!(
            "{org} is served by its own cell: select it (?org={org} or x-memstore-org) to unmerge its advice"
        ))
        .into());
    }
    if !state.writer.holds() {
        let r = crate::advice_requests::Request {
            op: "unmerge".into(),
            by: who.user().to_string(),
            at: crate::now_micros(),
            acl: acl.clone(),
            keys: keys.clone(),
            hold: false,
            ratify: false,
            min_wrong: 0,
            resort: false,
            rewrite: Default::default(),
            force: false,
            note: None,
            own,
            member: false,
        };
        let id = crate::advice_requests::queue(store, &scope, &r).await?;
        eprintln!(
            "unmerge_advice: {} queued unmerging {keys:?} in {scope} for the writer ({id})",
            who.user()
        );
        return Ok(
            json!({"org": org, "scope": scope.to_string(), "queued": id, "keys": keys,
                         "applies": QUEUED_FOR_WRITER}),
        );
    }
    let Some(_claim) = crate::advice_loop::claim(&scope) else {
        return Err(Refused(format!(
            "advice is being learned in {scope}: try again when it is done"
        ))
        .into());
    };
    let done = crate::advice::unmerge(&state.writing_store(), &scope, &acl, &space, &keys)
        .await
        .map_err(|e| match e.downcast_ref::<crate::extract::Refused>() {
            Some(r) => Refused(r.to_string()).into(),
            None => e,
        })?;
    eprintln!(
        "unmerge_advice: {} unmerged {done:?} in {scope}",
        who.user()
    );
    Ok(json!({"org": org, "scope": scope.to_string(), "own": own, "unmerged": done}))
}
