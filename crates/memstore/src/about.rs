//! About you: what a person tells their agents about themselves, handed first at each session's start.
//!
//! - **What it is.** Their basics (`name`, what agents should `call_me`, their `work`), written by them, and the lines
//!   of their profile ([`crate::profile`]): their own notes folded into one list. A line they write here is a note of
//!   theirs like any other (filed as their own statement, [`crate::origin::LEARNED`]), so it is folded, handed and
//!   forgotten as every note is, and a line's words are always one of their notes' own.
//! - **Two switches.** `at_start`: whether it is handed at a session's start at all (on unless they turn it off).
//!   `learn`: whether their profile is folded from their notes (on unless they turn it off; folding also needs the
//!   scope's `profile` setting, which stays the org's call).
//! - **Theirs alone.** The basics and switches are one document, `about-mine/<hash>`, under their own source
//!   (`mcp:remember_memory:<them>:memstore:about`), written by the server ([`crate::keep::SHARER`]) and readable by
//!   them alone; only its newest version is readable. Forgetting the person deletes it with everything under their
//!   name. It is per scope, as their notes are: a person in two teams has an About you in each.
//! - **Reset** forgets the document, every note their profile cites and every version of the profile.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Scope, Session, Store};

/// What follows a person in its source.
pub const SOURCE_TAIL: &str = crate::ABOUT_SOURCE_TAIL;
/// Its document: `about-mine/<hash of the person>`.
pub const PREFIX: &str = "about-mine/";
/// The longest a basic may be, in characters.
pub const FIELD_CHARS: usize = 200;

/// A person's About you settings, as its version's body holds it (JSON).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct About {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_me: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    /// Whether it is handed at a session's start.
    #[serde(default = "yes")]
    pub at_start: bool,
    /// Whether their profile is folded from their notes.
    #[serde(default = "yes")]
    pub learn: bool,
}

fn yes() -> bool {
    true
}

impl Default for About {
    fn default() -> Self {
        About {
            name: None,
            call_me: None,
            work: None,
            at_start: true,
            learn: true,
        }
    }
}

impl About {
    /// The line handed first at a session's start, where they wrote any basics.
    pub fn line(&self) -> Option<String> {
        let mut parts = vec![];
        if let Some(n) = &self.name {
            parts.push(format!("their name is {n}"));
        }
        if let Some(c) = &self.call_me {
            parts.push(format!("call them {c}"));
        }
        if let Some(w) = &self.work {
            parts.push(format!("their work: {w}"));
        }
        (!parts.is_empty())
            .then(|| format!("About this user (they wrote it): {}.", parts.join("; ")))
    }

    /// The basics trimmed to one line each, empty ones unset, each at most [`FIELD_CHARS`].
    pub fn tidied(mut self) -> std::result::Result<Self, String> {
        for (name, f) in [
            ("name", &mut self.name),
            ("call_me", &mut self.call_me),
            ("work", &mut self.work),
        ] {
            let v = f
                .take()
                .map(|v| v.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|v| !v.is_empty());
            if v.as_ref().is_some_and(|v| v.chars().count() > FIELD_CHARS) {
                return Err(format!("{name} is at most {FIELD_CHARS} characters"));
            }
            *f = v;
        }
        Ok(self)
    }
}

/// Its source for `author`.
pub fn source(author: &str) -> String {
    format!("{}:{author}:{SOURCE_TAIL}", crate::REMEMBER_SOURCE)
}

/// Its document for `author`: under a hash of their id as an ACL names them, so no listing names them.
pub fn document(author: &str) -> String {
    let id = crate::auth::acl::norm_id(author.trim());
    let hash: String = Sha256::digest(id.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{PREFIX}{hash}")
}

/// Whether a row is a version of `author`'s About you that they may read: by the server, theirs alone (on a server
/// with one caller, everyone's), committed.
pub(crate) fn theirs(
    vis: &crate::Vis,
    author: &str,
    one_caller: bool,
    id: &str,
    document: Option<&str>,
    commit: &str,
) -> bool {
    let alone = match vis.acls.get(id).map(Vec::as_slice).unwrap_or_default() {
        [one] => *one == format!("user:{author}") || (one_caller && one == "*"),
        _ => false,
    };
    alone
        && document.is_some_and(|d| d.starts_with(PREFIX))
        && vis.actor(commit) == Some(crate::keep::SHARER)
        && vis.committed.contains(commit)
        && vis.can_see_episode(id, &crate::Principal::new(author, &[]))
}

/// The newest version of `author`'s About you in `session` they may read, from the episode rows the store keeps in
/// memory, as their notes are read.
pub(crate) async fn newest(
    session: &Session,
    store: &Store,
    author: &str,
    one_caller: bool,
) -> Result<Option<String>> {
    let vis = session.vis();
    let src = source(author);
    let snap = store
        .rows(&session.scope().namespace(), crate::EPISODES)
        .await?;
    let mut best: Option<(String, i64)> = None;
    for b in snap.rows.iter() {
        let (ids, sources, commits) = (
            crate::strings(b, "episode_id"),
            crate::strings(b, "source"),
            crate::strings(b, "commit_id"),
        );
        let at = crate::timestamps(b, "occurred_at");
        let documents = crate::optional_strings(b, "document");
        for i in 0..ids.len() {
            let t = at[i].unwrap_or_default();
            if sources[i] == src
                && theirs(
                    vis,
                    author,
                    one_caller,
                    &ids[i],
                    documents[i].as_deref(),
                    &commits[i],
                )
                && best.as_ref().is_none_or(|(_, b)| t > *b)
            {
                best = Some((ids[i].clone(), t));
            }
        }
    }
    Ok(best.map(|(id, _)| id))
}

/// `author`'s About you: their newest version's, else the defaults (handed, learning).
pub async fn of(session: &Session, store: &Store, author: &str, one_caller: bool) -> Result<About> {
    match newest(session, store, author, one_caller).await? {
        Some(id) => body(store, session.scope(), &id).await,
        None => Ok(About::default()),
    }
}

/// A version's body (the defaults where it can't be read).
pub(crate) async fn body(store: &Store, scope: &Scope, id: &str) -> Result<About> {
    let bodies = store.episode_bodies(scope, vec![id.to_string()]).await?;
    Ok(bodies
        .get(id)
        .and_then(|b| serde_json::from_slice::<About>(b).ok())
        .unwrap_or_default())
}

/// `author`'s About you written as `about`, every earlier version forgotten.
pub async fn write(
    store: &Store,
    scope: &Scope,
    author: &str,
    one_caller: bool,
    about: &About,
) -> Result<String> {
    // A server's one caller, whom no ACL entry names; a person it was told the name of (`x-memstore-user`) is theirs.
    let acl = match one_caller && !crate::auth::is_user_id(author) {
        true => "*".to_string(),
        false => format!("user:{author}"),
    };
    let ep = crate::Episode::sourced(&source(author), &serde_json::to_vec(about)?, &[&acl])
        .version_of(&document(author))
        .without_text_index();
    let id = ep.episode_id.clone();
    store.commit(scope, crate::keep::SHARER, &[ep], &[]).await?;
    forget_versions(store, scope, author, Some(&id)).await?;
    Ok(id)
}

/// Forget every version of `author`'s About you but `keep`.
pub async fn forget_versions(
    store: &Store,
    scope: &Scope,
    author: &str,
    keep: Option<&str>,
) -> Result<usize> {
    store
        .change_acl(
            scope,
            crate::keep::SHARER,
            &crate::AclTarget::SourceExcept {
                source: source(author),
                keep: keep.into_iter().map(String::from).collect(),
            },
            &[crate::FORGOTTEN.to_string()],
        )
        .await
}

/// The lines of `author`'s About you, as a session's start hands them where it is on: their profile's lines and
/// the newest few notes it doesn't cite, where the scope folds profiles and they have one; else their newest notes.
/// Each with the notes that say it (forgetting a line forgets those).
pub(crate) async fn lines(
    session: &Session,
    store: &Store,
    author: &str,
    one_caller: bool,
) -> Result<Vec<crate::keep::Handed>> {
    let theirs = crate::profile::scan(session, store, one_caller, Some(author))
        .await?
        .remove(author)
        .unwrap_or_default();
    if let Some((id, _)) = &theirs.profile
        && crate::profile::on(store, session.scope()).await
        && let Some(lines) = crate::profile::handed(session, store, &theirs.notes, id).await?
    {
        return Ok(lines);
    }
    let mut newest: Vec<(String, i64)> = theirs.notes.into_iter().collect();
    newest.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
    newest.truncate(crate::keep::HANDED);
    let bodies = crate::profile::texts(
        store,
        session.scope(),
        newest.iter().map(|(id, _)| id.clone()).collect(),
    )
    .await?;
    Ok(newest
        .into_iter()
        .filter_map(|(id, at)| {
            let text = bodies.get(&id).filter(|t| !t.is_empty())?.clone();
            Some(crate::keep::Handed {
                at,
                text,
                notes: vec![id],
                line: false,
            })
        })
        .collect())
}
