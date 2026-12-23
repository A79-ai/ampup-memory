//! `POST /turns/search`, `POST /turns/read` and the `search_sessions` tool: a person's own past sessions, turn by turn
//! ([`crate::turns`]).
//!
//! Whose they are is the caller's sign-in's to say ([`reader`]), whatever the request holds. A caller with no sessions of
//! their own to read here is not refused in words of its own: they get what a person gets who names a session that
//! doesn't exist, so an answer never says that one does.

use serde_json::{Value, json};

use super::{BadRequest, Principal, Session, SignIn, State, Store, own_acl};
use crate::search::turns::Filter;
use crate::turns::Reader;

/// The tool's name.
pub(super) const TOOL: &str = "search_sessions";
/// Longest line a cut leaves the rest of that may be a tool's answer: a trace keeps 200 characters of one, after its
/// arrow and size.
const HALF_LINE: usize = 240;

/// A session's trace (`  tool <name> <input>`, then `    -> <answer>`) with what [`TOOL`] answered left out, as the
/// hooks leave out what memory's tools answer: the turns stay where they are kept, so forgetting one leaves no copy in
/// the record of a session that searched for it. None where there is nothing to leave out. The server does it because
/// a hook client from before the tool sends the answer's start as any other tool's. Where a client cut the trace's
/// middle, the rest of the line it cut may be such an answer without its call, so that goes too.
pub(super) fn without_answers(trace: &str) -> Option<String> {
    let (mut out, mut changed) = (Vec::<String>::new(), false);
    let (mut asked, mut cut) = (false, false);
    for line in trace.split('\n') {
        let half = cut
            && line.chars().count() <= HALF_LINE
            && !line.starts_with("User: ")
            && !line.starts_with("  tool ");
        let answer = line.strip_prefix("    -> ").filter(|a| {
            // A refusal holds no turn, and a newer client left the answer out itself.
            asked && !a.starts_with("error: ") && !a.starts_with("[left out: ")
        });
        match answer {
            _ if half => changed = true,
            Some(a) => {
                out.push(format!("    -> {}", crate::hook::memory_answer(a)));
                changed = true;
            }
            None => out.push(line.to_string()),
        }
        cut = line.starts_with("[… ") && line.ends_with(" characters left out …]");
        asked = line
            .strip_prefix("  tool ")
            .and_then(|l| l.split(' ').next())
            .is_some_and(|name| name.ends_with(TOOL));
    }
    changed.then(|| out.join("\n"))
}

const ROLES: [&str; 3] = ["user", "assistant", "tool"];
/// Longest query read, in characters: past it the words are cut.
const MAX_QUERY: usize = 1_000;

/// The person whose sessions this caller reads: themselves, signed in as themselves (or with their own personal key),
/// on main as it is now. None for every other caller: a key, a viewer, an app whose notes are held, a reader of a
/// branch or of a past time. A key acting for a member never gets here: `x-memstore-as` is refused on these routes
/// (`super::handle`), and the tool isn't one such a key may call (`super::ACTING_TOOLS`).
pub(super) fn reader(
    state: &State,
    session: &Session,
    who: &Principal,
    via: &SignIn,
) -> Option<Reader> {
    if via.held.is_some() || !via.may_read() || !session.on_main_now() {
        return None;
    }
    // Kept to the person alone, or to the groups of the one caller of a server that identifies no one.
    let acl = own_acl(state, who, via, "session").ok()?;
    let groups = match acl.iter().any(|a| a.starts_with("group:")) {
        true => who.groups(),
        false => &[],
    };
    Some(Reader::new(who.user(), groups))
}

fn word(args: &Value, name: &str) -> Option<String> {
    let s = args[name].as_str()?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// A count or a turn's number: a JSON number, or its digits (some clients send every argument as text).
fn number(args: &Value, name: &str) -> Result<Option<u64>, BadRequest> {
    let n = match &args[name] {
        Value::Null => return Ok(None),
        Value::String(s) if s.trim().is_empty() => return Ok(None),
        Value::String(s) => s.trim().parse().ok(),
        v => v.as_u64(),
    };
    match n {
        Some(n) => Ok(Some(n)),
        None => Err(BadRequest(format!("{name} is a whole number, 0 or more"))),
    }
}

/// A date or a time, in µs since the epoch: a date is its first moment, or its last where `whole`.
fn time(args: &Value, name: &str, whole: bool) -> Result<Option<i64>, BadRequest> {
    let Some(s) = word(args, name) else {
        return Ok(None);
    };
    let bad = || BadRequest(format!("{name} is a date (YYYY-MM-DD) or an RFC 3339 time"));
    let day = chrono::NaiveDate::parse_from_str(&s, "%Y-%m-%d").ok();
    match day.filter(|_| whole) {
        Some(d) => d
            .checked_add_days(chrono::Days::new(1))
            .map(|next| Some(crate::query::schema::day_micros(next) - 1))
            .ok_or_else(bad),
        None => crate::query::schema::parse_instant(&s)
            .map(Some)
            .map_err(|_| bad()),
    }
}

fn filter(args: &Value) -> Result<Filter, BadRequest> {
    let role = word(args, "role");
    if role.as_deref().is_some_and(|r| !ROLES.contains(&r)) {
        return Err(BadRequest(format!("role is one of {}", ROLES.join(", "))));
    }
    Ok(Filter {
        app: word(args, "app"),
        session: word(args, "session_id"),
        role,
        since: time(args, "since", false)?,
        until: time(args, "until", true)?,
    })
}

/// `/turns/search`, and the tool: the turns that match `query`, or with none the reader's sessions.
pub(super) async fn search(
    store: &Store,
    session: &Session,
    who: Option<&Reader>,
    args: &Value,
) -> anyhow::Result<Value> {
    let filter = filter(args)?;
    let limit = number(args, "limit")?.unwrap_or(10).clamp(1, 50) as usize;
    match word(args, "query") {
        None => crate::turns::sessions(store, session, who, &filter, limit).await,
        Some(q) => {
            let q: String = q.chars().take(MAX_QUERY).collect();
            crate::turns::search(store, session, who, &q, &filter, limit).await
        }
    }
}

/// `/turns/read`: a session's turns in order.
pub(super) async fn read(
    store: &Store,
    session: &Session,
    who: Option<&Reader>,
    args: &Value,
) -> anyhow::Result<Value> {
    let asked = filter(args)?;
    if asked.session.is_none() {
        return Err(BadRequest("session_id is the session to read".into()).into());
    }
    let from = number(args, "from_seq")?.unwrap_or(0);
    let limit = number(args, "limit")?.unwrap_or(20).clamp(1, 200) as usize;
    let filter = Filter {
        app: asked.app,
        session: asked.session,
        ..Default::default()
    };
    crate::turns::read(store, session, who, &filter, from, limit).await
}

/// The tool's answer: a line a turn (or a session), and how to read around one.
pub(super) fn text(v: &Value) -> String {
    let s = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let mut out: Vec<String> = vec![];
    if let Some(sessions) = v["sessions"].as_array() {
        for x in sessions {
            out.push(format!(
                "{} · {} · {} · last {} · {}",
                s(x, "session_id"),
                s(x, "app"),
                s(x, "repo"),
                s(x, "last_at"),
                x["title"].as_str().unwrap_or("(no prompt)")
            ));
        }
        if out.is_empty() {
            return "No sessions of yours match.".into();
        }
        if v["more"] == true {
            out.push("There are older sessions: ask with a larger limit, or until.".into());
        }
        return out.join("\n");
    }
    for t in v["turns"].as_array().into_iter().flatten() {
        out.push(format!(
            "session {} ({}, {}) turn {} · {} · {} · [{} p{}]\n  {}",
            s(t, "session_id"),
            s(t, "app"),
            s(t, "repo"),
            t["seq"],
            s(t, "role"),
            s(t, "at"),
            s(t, "episode_id"),
            t["unit"],
            s(t, "snippet")
        ));
    }
    match out.is_empty() {
        true => out.push("No turns of your sessions match.".into()),
        false => out.push(
            "Read around a turn: get_episode with the id in [ ] as episode_id and its p number as around.".into(),
        ),
    }
    if v["partial"] == true {
        out.push("Some recent turns are not searchable yet: ask again in a few minutes.".into());
    }
    out.join("\n")
}

/// The tool as `tools/list` says it.
pub(super) fn tool() -> Value {
    json!({
        "name": TOOL,
        "annotations": {"readOnlyHint": true, "openWorldHint": false},
        "description": "Search the word-for-word turns of this user's own past agent sessions: what they asked, what \
            was answered, what tools returned. With no query, lists their sessions, newest first.",
        "inputSchema": {"type": "object", "properties": {
            "query": {"type": "string", "description": "Words to find"},
            "session_id": {"type": "string", "description": "Only this session"},
            "role": {"type": "string", "enum": ROLES},
            "since": {"type": "string", "description": "A date or time"},
            "until": {"type": "string", "description": "A date or time"},
            "limit": {"type": "integer", "description": "Default 10, at most 50"},
        }},
    })
}
