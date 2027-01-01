//! `POST /turns/search`, `/turns/sessions`, `/turns/read` and the `search_sessions` tool: a person's own past sessions,
//! turn by turn ([`crate::turns`]); `POST /turns/resume` and the `resume_session` tool, which hand one on to another
//! agent where it stopped; `POST /turns` and `/turns/forget`, which add to them ([`crate::turns_append`]).
//!
//! Whose they are is the caller's sign-in's to say ([`reader`]), whatever the request holds. A caller with no sessions of
//! their own to read here is not refused in words of its own: they get what a person gets who names a session that
//! doesn't exist, so an answer never says that one does.

use serde_json::{Value, json};

use super::{BadRequest, Principal, Scope, Session, SignIn, State, Store, own_acl, provenance};
use crate::search::turns::Filter;
use crate::turns::{KINDS, Reader};

/// The tool's name.
pub(super) const TOOL: &str = "search_sessions";
/// The tool that hands a session on to another agent.
pub(super) const RESUME: &str = "resume_session";
/// Longest line a cut leaves the rest of that may be a tool's answer: a trace keeps 200 characters of one, after its
/// arrow and size.
const HALF_LINE: usize = 240;

/// A session's trace (`  tool <name> <input>`, then `    -> <answer>`) with what memory's own tools answered left out,
/// each a reference to what it named, as the hooks leave them out ([`crate::hook::memory_tool`]): what they answer stays
/// where it is kept, under its own access rules. None where there is nothing to leave out. The server does it too, so it
/// holds whichever version of the client sent the trace. Where a client cut the trace's middle, the rest of the line it
/// cut may be such an answer without its call, so that goes too.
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
            .is_some_and(crate::hook::memory_tool);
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
        None => crate::turns::sessions(store, session, who, &filter, 0, limit).await,
        Some(q) => {
            let q: String = q.chars().take(MAX_QUERY).collect();
            crate::turns::search(store, session, who, &q, &filter, limit).await
        }
    }
}

/// `/turns/sessions`: the reader's sessions, newest first.
pub(super) async fn sessions(
    store: &Store,
    session: &Session,
    who: Option<&Reader>,
    args: &Value,
) -> anyhow::Result<Value> {
    let limit = number(args, "limit")?.unwrap_or(20).clamp(1, 200) as usize;
    let offset = number(args, "offset")?.unwrap_or(0) as usize;
    let filter = Filter {
        role: None,
        ..filter(args)?
    };
    crate::turns::sessions(store, session, who, &filter, offset, limit).await
}

/// What `/turns` or `/turns/forget` (`forget`) answers: for a person's own sessions alone, as `/transcripts` keeps them.
pub(super) async fn write(
    state: &State,
    store: &Store,
    scope: &Scope,
    who: &Principal,
    via: &SignIn,
    forget: bool,
    args: &Value,
) -> anyhow::Result<Value> {
    let acl = own_acl(state, who, via, "session")?;
    let signed = provenance(who, "");
    if forget {
        let copies_of = (!state.fixed()).then_some(who.user());
        return crate::turns_append::forget(store, scope, who, &signed, copies_of, args).await;
    }
    if !crate::turns_append::on() {
        return Err(crate::runs::Refused(
            "this server takes no appended messages: POST /turns is for trying out and off by default \
             (AMPUP_MEMORY_APPEND_TURNS=1 turns it on)"
                .into(),
        )
        .into());
    }
    let by = crate::turns_append::Writer {
        who,
        acl: &acl,
        signed: &signed,
    };
    crate::turns_append::append(store, scope, &by, args).await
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
    let kind = word(args, "kind");
    if kind.as_deref().is_some_and(|k| !KINDS.contains(&k)) {
        return Err(BadRequest(format!("kind is one of {}", KINDS.join(", "))).into());
    }
    let filter = Filter {
        app: asked.app,
        session: asked.session,
        ..Default::default()
    };
    crate::turns::read(store, session, who, &filter, from, kind.as_deref(), limit).await
}

/// `/turns/resume`, and the `resume_session` tool: where one of the reader's sessions stands, to carry on from
/// ([`crate::turns::resume`]).
pub(super) async fn resume(
    store: &Store,
    session: &Session,
    who: Option<&Reader>,
    args: &Value,
) -> anyhow::Result<Value> {
    let ask = crate::turns::Resume {
        session: word(args, "session_id"),
        app: word(args, "app"),
        not_app: word(args, "not_app"),
        repo: word(args, "repo"),
        remote: word(args, "remote"),
        not_session: word(args, "not_session_id"),
        bytes: number(args, "max_bytes")?.map(|n| n as usize),
        exact: args["exact"].as_bool() == Some(true),
        status: args["status"].as_bool() == Some(true),
    };
    crate::turns::resume(store, session, who, &ask).await
}

/// `resume_session` as `tools/list` says it.
pub(super) fn resume_tool() -> Value {
    json!({
        "name": RESUME,
        "annotations": {"readOnlyHint": true, "openWorldHint": false},
        "description": "Pick up a session this user ran in another coding agent (Claude Code, Codex, ...) where it \
            stopped: what they first asked and its last turns, from the transcript AmpUp Memory keeps after each \
            turn. Call it when the user asks to resume, continue or pick up their earlier session, then carry on \
            from where it stops. With no session_id, their newest session in repo that isn't this agent's. The \
            answer says where its checkout stood and whether its agent stopped it at a usage limit.",
        "inputSchema": {"type": "object", "properties": {
            "repo": {"type": "string", "description": "The repository's name (its origin's last word, else its \
                folder's), to resume the newest session there"},
            "remote": {"type": "string", "description": "With repo, where this checkout of it comes from (its \
                origin, without any sign-in): a session in another repository of the same name is passed over"},
            "not_app": {"type": "string", "description": "This agent (claude-code, codex, ...): its own sessions \
                are passed over"},
            "app": {"type": "string", "description": "Only a session of this agent"},
            "session_id": {"type": "string", "description": "One session, by the id search_sessions lists it by. \
                Work carried from agent to agent is one chain, named by its first session's id: whichever of its \
                sessions is named, the one it was last taken up in is read"},
            "exact": {"type": "boolean", "description": "Read the session named itself, not the one its chain was \
                last taken up in"},
            "not_session_id": {"type": "string", "description": "This agent's own session, where it knows its id"},
            "max_bytes": {"type": "integer", "description": "How much of its end to hand over: default 24000, at \
                most 96000"},
        }},
    })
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
