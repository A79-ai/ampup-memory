//! Whose sessions a read handed out, for the audit: a person's session transcripts, records and conversations are
//! theirs alone in the memory's own reads, so anyone else who reads one (the org's admins, the operator, a super
//! admin, a member of an org that opens its traces) leaves a `read` row naming whose it was
//! ([`audit::Recorder::transcript_read`]). Only who is read is worked out here, never who may read.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use super::reads::episode_sources;
use super::{Reads, State, audit_transcripts, reader_org};
use crate::audit::{self, OrgOf, Recorder};
use crate::people::directory::{Directory, SignIn, user_id};
use crate::{Principal, Scope, Session, Store};

/// Episodes by whose sessions they hold.
pub(super) type Theirs = BTreeMap<String, Vec<String>>;

/// Whose session an episode of `source` holds the words of: a transcript's part, a session's record or conversation,
/// a hook's session note, a run's trace or an advice trace. None for any other source.
pub(super) fn author_of(source: &str) -> Option<&str> {
    let (author, rest) = memstore_core::own_source(source)?;
    let said = memstore_core::session_record_source(source).is_some()
        || ["session:", "run:", crate::advice_traces::SOURCE]
            .iter()
            .any(|p| rest.starts_with(p))
        || crate::keep::hook_session_note(source);
    said.then_some(author)
}

/// Of `episodes` (id, source), those of other people's sessions than `reader`'s.
fn others<'a>(reader: &str, episodes: impl Iterator<Item = (&'a str, &'a str)>) -> Theirs {
    let me = user_id(reader);
    let mut out = Theirs::new();
    for (id, source) in episodes {
        if let Some(a) = author_of(source).filter(|a| user_id(a) != me) {
            out.entry(a.to_string()).or_default().push(id.to_string());
        }
    }
    out
}

/// Of the episodes `ids` that `sessions` hold, those of other people's sessions than `who`'s. A coding session's
/// OpenTelemetry copy names no author: it is the one person's its ACL names. A scope that can't be read is logged.
pub(super) async fn of_ids(
    store: &Store,
    sessions: impl Iterator<Item = &Session>,
    who: &Principal,
    ids: &[String],
) -> Theirs {
    let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut out = Theirs::new();
    for s in sessions {
        let sources = match episode_sources(store, s.scope(), &wanted).await {
            Ok(found) => found,
            Err(e) => {
                eprintln!(
                    "audit: whose sessions a read of {} by {} was isn't known ({} episodes): {e:#}",
                    s.scope(),
                    who.user(),
                    wanted.len()
                );
                continue;
            }
        };
        let mut found = others(
            who.user(),
            sources.iter().map(|(id, s)| (id.as_str(), s.as_str())),
        );
        for id in sources
            .iter()
            .filter(|(_, source)| crate::otel::is_session_copy(source))
            .map(|(id, _)| id)
        {
            let acl = s.vis().acls.get(id).map_or(&[][..], Vec::as_slice);
            if let [one] = acl
                && let Some(person) = one.strip_prefix("user:")
                && user_id(person) != user_id(who.user())
            {
                found.entry(person.into()).or_default().push(id.clone());
            }
        }
        for (author, ids) in found {
            let held = out.entry(author).or_default();
            for id in ids {
                if !held.contains(&id) {
                    held.push(id);
                }
            }
        }
    }
    out
}

/// The episodes a `/browse` answer to `op` shows the text of, for the ops that show one's: an episode's page, and a
/// trace's spans.
pub(super) fn shown(op: &str, answer: &Value) -> Vec<String> {
    let id = |v: &Value| v.as_str().map(String::from);
    match op {
        "episode" => id(&answer["episode_id"]).into_iter().collect(),
        "otel_trace" => answer["spans"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| id(&s["episode"]))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect(),
        _ => vec![],
    }
}

/// The session episodes a query's answer names beside their source, by the id it gives them (a passage's:
/// `<episode start>#<chunk>`).
pub(super) fn named(answer: &Value, out: &mut Vec<String>) {
    match answer {
        Value::Array(a) => a.iter().for_each(|v| named(v, out)),
        Value::Object(o) => {
            if o.get("source")
                .and_then(Value::as_str)
                .is_some_and(|s| author_of(s).is_some())
                && let Some(id) = ["episode_id", "id"]
                    .iter()
                    .find_map(|k| o.get(*k).and_then(Value::as_str))
            {
                out.push(id.to_string());
            }
            o.values().for_each(|v| named(v, out));
        }
        _ => {}
    }
}

impl Reads {
    /// Of what these reads returned, the episodes of other people's sessions than `who`'s. Looked up only for one who
    /// reads all of the org's memory ([`Principal::reads_all`]): anyone else is given none, by the episodes' ACLs.
    pub(super) async fn others_sessions(&self, store: &Store, who: &Principal) -> Theirs {
        if !who.reads_all() {
            return Theirs::new();
        }
        of_ids(store, self.sessions(), who, &self.returned()).await
    }
}

/// Audit what `reads` returned of other people's sessions ([`Reads::others_sessions`]), a row per person, by `route`
/// or tool. Whether that was all they returned.
pub(super) async fn audit_others(
    state: &State,
    who: &Principal,
    via: &SignIn,
    route: &'static str,
    reads: &Reads,
) -> bool {
    let store = state.store.read().unwrap().clone();
    let theirs = reads.others_sessions(&store, who).await;
    // `/document` is `other` among the audit's routes: here it is named.
    let route = match route {
        "other" => audit::DOCUMENT,
        r => r,
    };
    audit_theirs(state, who, via, reads.scope(), route, &theirs).await;
    !theirs.is_empty() && theirs.values().map(Vec::len).sum::<usize>() == reads.returned().len()
}

/// Audit a read of other people's sessions `theirs` in `scope` by `route`: a row per person, always. In the org's
/// audit where the reader belongs to it, else (an operator, or a directory that can't be read) in the operator's view.
pub(super) async fn audit_theirs(
    state: &State,
    who: &Principal,
    via: &SignIn,
    scope: &Scope,
    route: &'static str,
    theirs: &Theirs,
) {
    if theirs.is_empty() {
        return;
    }
    let store = state.store.read().unwrap().clone();
    let dir = store.directory_behind().await;
    if let Err(e) = &dir {
        eprintln!("audit: a read of {scope} is in the operator's view alone: {e:#}");
    }
    let org = scope.org_name().unwrap_or_default();
    let under = dir
        .as_ref()
        .ok()
        .and_then(|f| reader_org(&f.dir, who, via, org));
    let scope = scope.to_string();
    for (author, ids) in theirs {
        state
            .audit
            .transcript_read(under, who.user(), Some(author), &scope, route, ids);
    }
}

/// Audit a member's read of others' open traces ([`crate::transcripts::open_list`], or one with its author,
/// [`crate::transcripts::open_read`]); none for their own. An open trace names no one, so whose it was is said only
/// where the org's admins, who read its audit, read its members' transcripts by name too.
pub(super) async fn audit_open_traces(
    state: &State,
    store: &Store,
    who: &Principal,
    scope: &Scope,
    read: &crate::transcripts::Read,
) {
    let own = |a: &String| user_id(a) == user_id(who.user());
    if read.episodes.is_empty() || read.author.as_ref().is_some_and(own) {
        return;
    }
    let route = match read.author {
        Some(_) => audit::OPEN_TRACE,
        None => audit::OPEN_TRACES,
    };
    let org = scope.org_name().unwrap_or_default();
    let (under, named) = match Directory::behind(store).await {
        Ok(d) => (
            d.orgs.get(org).map(|o| (org, o.created_at)),
            d.admins_read_transcripts(org),
        ),
        Err(e) => {
            eprintln!("audit: a read of {scope} is in the operator's view alone: {e:#}");
            (None, true)
        }
    };
    let author = read.author.as_deref().filter(|_| named);
    let scope = scope.to_string();
    state
        .audit
        .transcript_read(under, who.user(), author, &scope, route, &read.episodes);
}

/// Audit a read of logged session or run `id`'s own record (`/admin {op: "conversation"}`): whose it was, and the
/// episode that holds its conversation, where it kept one. None for its own asker.
#[allow(clippy::too_many_arguments)]
pub(super) fn audit_conversation(
    state: &State,
    dir: &Directory,
    who: &Principal,
    via: &SignIn,
    org: &str,
    scope: &Scope,
    log: &[std::sync::Arc<crate::qa_log::Logged>],
    id: &str,
) {
    let Some(l) = log
        .iter()
        .find(|l| l.answer_id == id && user_id(&l.asker) != user_id(who.user()))
    else {
        return;
    };
    let read = crate::transcripts::Read {
        value: Value::Null,
        episodes: crate::activity::transcript_of(l)
            .map(String::from)
            .into_iter()
            .collect(),
        author: Some(l.asker.clone()),
    };
    audit_transcripts(state, dir, who, via, org, scope, audit::CONVERSATION, &read);
}

/// `actor` exported `org`'s memory as `files` ([`crate::offboard::export_org`]): for each scope in it, a row per
/// other person whose sessions it holds, and one that counts its other episodes, so every scope exported leaves one.
pub(crate) fn exported(
    audit: &Recorder,
    under: OrgOf,
    actor: &str,
    org: &str,
    files: &[(String, Vec<Value>)],
) {
    for (path, rows) in files {
        let Some(name) = path.strip_suffix("/episodes.jsonl") else {
            continue;
        };
        let scope = match name.strip_prefix("team-") {
            Some(t) => format!("team:{org}/{t}"),
            None => format!("org:{org}"),
        };
        let theirs = others(
            actor,
            rows.iter()
                .filter_map(|r| Some((r["episode_id"].as_str()?, r["source"].as_str()?))),
        );
        let rest = rows.len() - theirs.values().map(Vec::len).sum::<usize>();
        for (author, ids) in &theirs {
            audit.transcript_read(under, actor, Some(author), &scope, audit::EXPORT, ids);
        }
        audit.read(under, actor, None, &scope, audit::EXPORT, rest, &[]);
    }
}
