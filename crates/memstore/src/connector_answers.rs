//! What agents paid connectors to read: `/browse {op: "connector_answers"}`, Home's connector panel.
//!
//! An agent that reads a whole call transcript, CRM record or document through a connector's MCP tool to answer one
//! question pays for that read again the next time anyone asks. Each session's row keeps its connectors' costly
//! answers as it ended, by connector and tool ([`crate::extract::answers::tally`], from the size marks its hook put in
//! the trace); this sums them over a window: per connector, the answers, their tokens, the sessions and people they
//! came up in, and what the tokens cost at a reading model's input list price ([`crate::fact_reuse::READ_AS`]).
//!
//! - **Who reads what.** The memory's admins (those who read every person's sessions) read every person's; anyone
//!   else reads only their own sessions'. Names and counts alone either way: never what came back, nor who.
//! - **A floor.** Only answers a hook marked are counted: a session's end keeps the tail of a long trace, a plugin
//!   older than the marks sends none, and a host without the hook sends no trace at all.
//! - **Not a saving yet.** What was paid, not what memory saved: what it saved by being reused is `reuse`'s
//!   ([`crate::fact_reuse`]).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde_json::{Value, json};

use crate::browse::Reader;
use crate::{Scope, Store, now_micros};

/// The days a window may span.
pub const MAX_DAYS: u64 = 365;
/// The most connectors an answer lists, the costliest first.
const MOST: usize = 12;
/// The most tools listed under one connector.
const MOST_TOOLS: usize = 5;
const DAY_MICROS: i64 = 86_400_000_000;

#[derive(Default)]
struct Sum {
    answers: u64,
    tokens: u64,
    sessions: BTreeSet<String>,
    people: BTreeSet<String>,
    names: BTreeSet<String>,
    tools: BTreeMap<String, (u64, u64)>,
}

/// The answer for `scope`'s sessions ended in the last `days` days, as `reader` may read them.
pub async fn run(store: &Store, scope: &Scope, reader: Reader<'_>, days: u64) -> Result<Value> {
    let since = now_micros() - days as i64 * DAY_MICROS;
    let me = crate::auth::acl::norm_id(reader.who.user());
    let every = reader.every_session;
    let all = crate::sessions::list(store, scope).await?;
    let (mut sessions, mut with_answers) = (0usize, 0usize);
    let mut by: BTreeMap<String, Sum> = BTreeMap::new();
    for l in &all {
        let Some(s) = l.session.as_ref() else {
            continue;
        };
        if s.ended_at.is_none_or(|t| t < since)
            || crate::sessions::automated(l)
            || crate::sessions::split(l).is_some()
            || (!every && crate::auth::acl::norm_id(&l.asker) != me)
        {
            continue;
        }
        sessions += 1;
        if s.answers.is_empty() {
            continue;
        }
        with_answers += 1;
        for a in s.answers.iter() {
            // One connector by its name: a service reached through two servers (a plugin's and claude.ai's) is one.
            let c = by.entry(a.connector.to_lowercase()).or_default();
            c.answers = c.answers.saturating_add(a.answers);
            c.tokens = c.tokens.saturating_add(a.tokens);
            c.sessions.insert(l.answer_id.clone());
            c.people.insert(crate::auth::acl::norm_id(&l.asker));
            c.names.insert(a.connector.clone());
            let t = c.tools.entry(a.tool.clone()).or_default();
            t.0 = t.0.saturating_add(a.answers);
            t.1 = t.1.saturating_add(a.tokens);
        }
    }
    let price = crate::pricing::price(crate::fact_reuse::READ_AS).map(|p| p.input / 1e6);
    let usd = |tokens: u64| price.map(|p| tokens as f64 * p);
    let mut rows: Vec<(&String, &Sum)> = by.iter().collect();
    rows.sort_by_key(|(_, c)| std::cmp::Reverse(c.tokens));
    let total_tokens = by.values().fold(0u64, |n, c| n.saturating_add(c.tokens));
    let connectors: Vec<Value> = rows
        .into_iter()
        .take(MOST)
        .map(|(_, c)| {
            let mut tools: Vec<(&String, &(u64, u64))> = c.tools.iter().collect();
            tools.sort_by_key(|(_, (_, tok))| std::cmp::Reverse(*tok));
            json!({
                // As it named itself in its first session read: the key folds case.
                "connector": c.names.iter().next(),
                "answers": c.answers,
                "tokens": c.tokens,
                "usd": usd(c.tokens),
                "sessions": c.sessions.len(),
                "people": c.people.len(),
                "tools": tools.into_iter().take(MOST_TOOLS).map(|(t, (n, tok))| {
                    json!({"tool": t, "answers": n, "tokens": tok})
                }).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(json!({
        "days": days,
        "of": if every { "everyone" } else { "you" },
        "read_as": crate::fact_reuse::READ_AS,
        "sessions": sessions,
        "sessions_with_answers": with_answers,
        "tokens": total_tokens,
        "usd": usd(total_tokens),
        "connectors": connectors,
    }))
}
