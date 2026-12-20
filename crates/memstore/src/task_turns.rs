//! Task turns: one long conversation cut into one session per task.
//!
//! A person often keeps one coding agent's conversation going for hours and asks it for several unrelated things in
//! turn. Kept as one session, the advice served for the third task was judged by how the first went, the session was
//! named after the first request, one rating or PR graded all of them, and the end's transcript kept only its last
//! 20,000 characters. So each message the person sends in a session after its first is checked: does it start a
//! new task, or go on with the one under way (a follow-up, a correction, an answer to the agent, an approval, the
//! next step)? The hook asks it with the message's advice lookup (`get_advice`'s hook-only `turn`: the session's
//! earlier messages and the agent's last answer, sent from the harness's transcript), and the decisions model
//! answers how likely a new task it is ([`starts_new_task`]). At [`min_likely`] or more, `get_advice` answers
//! `{"new_task": true, "likelihood": p}` and serves nothing; the hook then ends the session where the message
//! starts (`end_session` with `cut: true` and `to`, the transcript up to there: [`crate::qa_log::Ended::Cut`]) and
//! opens the next in the same thread (`start_session` with `after`, the session it follows, and `from`), the
//! message as its first request, whose advice the agent is handed. Where no decisions model is configured, nothing
//! is cut, and a conversation is one session as before.
//!
//! The sessions of one conversation share its `thread`, and each keeps its place in it ([`Span`]): the task before
//! it, and the stretch of the harness's transcript it covers. The code traces (the kept transcript's parts and the
//! advice traces) stay one per conversation, keyed by entry: a task's are those in its stretch, so nothing is kept
//! twice and forgetting a conversation forgets every task's. A task keeps the arm (`advice` or `holdout`) of the
//! one it follows: the advice served before it is still in the agent's context, so it can't be held out from it.

use anyhow::Result;
use serde_json::{Value, json};

use crate::qa_log::{Logged, Span};
use crate::{Principal, Scope, Store};

/// `get_advice`'s hook-only argument that asks whether its question starts a new task: `{earlier: [message, ...],
/// last_answer}`.
pub const TURN: &str = "turn";
/// The most of the earlier messages the model reads, the newest, and of each.
const EARLIER: usize = 6;
const EARLIER_CHARS: usize = 600;
/// The most of the agent's last answer, of the first request and of the new message the model reads.
const ANSWER_CHARS: usize = 1_500;
const TASK_CHARS: usize = 1_500;
const MESSAGE_CHARS: usize = 2_000;
/// The longest session id `after` names.
const MAX_ID: usize = 64;
/// How long a message's advice waits on the check (it answers in under half a second): past it, nothing is cut.
/// Inside the hook's wait for its step (2 s by default), so a cut is answered to the hook that asked ([`late`]).
const CHECK_WAIT: std::time::Duration = std::time::Duration::from_millis(1_500);

/// What the model is asked.
const ASK: &str = "A person works with an AI coding agent in one long conversation. `task` is the request the \
     conversation's current task began with, `earlier` the person's later messages in it, `last_answer` the agent's \
     last answer, and `message` what the person just sent. Is `message` the start of a different task: new work the \
     person would track on its own, with its own outcome? Answer low when it goes on with the task under way: a \
     follow-up, a correction, a question about the agent's answer, an answer to the agent's question, an approval or \
     a go-ahead, the next step of the same work, or something that only makes sense with what came before. Answer \
     high only when it plainly asks for something else.";

fn refuse(m: String) -> anyhow::Error {
    crate::runs::Refused(m).into()
}

/// How likely a new task a message must be to cut the session there: `AMPUP_MEMORY_TASK_CUT_MIN`, 0 to 1, default
/// 0.7. A wrong cut splits one task in two, which costs more than a missed one, which only leaves two tasks in one
/// session as before.
pub fn min_likely() -> f64 {
    std::env::var("AMPUP_MEMORY_TASK_CUT_MIN")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| (0.0..=1.0).contains(v))
        .unwrap_or(0.7)
}

/// The place `start_session` names for a new session (`after`, `from`), if any: none when it names neither.
pub fn requested(args: &Value) -> Result<Option<Span>> {
    let after = match &args["after"] {
        Value::Null => None,
        Value::String(a) if !a.trim().is_empty() && a.trim().len() <= MAX_ID => {
            Some(a.trim().to_string())
        }
        _ => {
            return Err(refuse(
                "after is the id of the session this one follows".into(),
            ));
        }
    };
    let from = match &args["from"] {
        Value::Null => None,
        v => Some(
            v.as_u64()
                .ok_or_else(|| refuse("from is a transcript entry's place, 0 or more".into()))?,
        ),
    };
    Ok((after.is_some() || from.is_some()).then_some(Span {
        after,
        from,
        to: None,
    }))
}

/// Checks that `followed`, the session `after` names, is one a new session of `who`'s in `thread` may follow: their
/// own, in the same conversation. A session never follows another person's, nor one of another conversation.
pub fn check_followed(
    who: &Principal,
    thread: Option<&str>,
    after: &str,
    followed: Option<&Logged>,
) -> Result<()> {
    let same = followed.is_some_and(|f| {
        f.asker == who.user()
            && f.kind.as_deref() == Some(crate::sessions::KIND)
            && thread.is_some()
            && f.session.as_ref().and_then(|s| s.thread.as_deref()) == thread
    });
    match same {
        true => Ok(()),
        false => Err(refuse(format!(
            "no session {after} that you started in this conversation (after names one in the same thread)"
        ))),
    }
}

/// Whether `message`, sent in session `id` of `who`'s, starts a new task, as the decisions model reads it with
/// `turn` (the session's earlier messages and the agent's last answer): its likelihood when it is at least
/// [`min_likely`], else None. None too for the session's first request, a session with no task yet, and where no
/// decisions model is configured. The session is read as its owner's: another person's id is refused.
pub async fn starts_new_task(
    store: &Store,
    scope: &Scope,
    who: &Principal,
    id: &str,
    message: &str,
    turn: &Value,
) -> Result<Option<f64>> {
    let l = crate::sessions::find(store, scope, who, id).await?;
    let task = l.question.trim();
    // Read as the session's own request was kept ([`crate::sessions::mentions_plain`]), so its first message is never
    // taken for another.
    let message = head(message.trim(), crate::sessions::MAX_CONTEXT);
    let message = crate::sessions::mentions_plain(&message);
    let message = message.trim();
    if !crate::sessions::an_ask(task) || !crate::sessions::an_ask(message) || task == message {
        return Ok(None);
    }
    // An ended session is no task to go on with: the hook opens the next one as it would anyway. A program's run is
    // one task however it is worded, and an eval's session is graded by its own reward: neither is cut.
    if l.session.as_ref().is_none_or(|s| s.ended_at.is_some())
        || crate::sessions::automated(&l)
        || crate::sessions::split(&l).is_some()
    {
        return Ok(None);
    }
    let Some(d) = crate::decide::Decider::from_env()? else {
        return Ok(None);
    };
    let earlier: Vec<String> = turn["earlier"]
        .as_array()
        .map(|a| {
            let said: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
            said[said.len().saturating_sub(EARLIER)..]
                .iter()
                .map(|m| crate::hook::redact(&head(m, EARLIER_CHARS)))
                .collect()
        })
        .unwrap_or_default();
    let last_answer = turn["last_answer"].as_str().unwrap_or_default();
    let state = json!({
        "task": crate::hook::redact(&head(task, TASK_CHARS)),
        "earlier": earlier,
        "last_answer": crate::hook::redact(&head(last_answer, ANSWER_CHARS)),
        "message": crate::hook::redact(&head(message, MESSAGE_CHARS)),
    });
    let asked = memstore_core::genai_trace::with_prompt(
        memstore_core::genai_trace::Prompt::of("decide.task_turns", &[]),
        d.decide(
            &state,
            vec![(
                "new_task".into(),
                crate::decide::Question::Likely(ASK.into()),
            )],
        ),
    );
    let answers = tokio::time::timeout(CHECK_WAIT, asked)
        .await
        .map_err(|_| anyhow::anyhow!("the decisions model gave no answer in {CHECK_WAIT:?}"))??;
    let p = answers.get("new_task").map_or(0.0, |a| a.likely());
    eprintln!(
        "sessions {scope}: session {id}'s next message is a new task with likelihood {p:.2} (cut at {:.2})",
        min_likely()
    );
    Ok((p >= min_likely()).then_some(p))
}

/// Whether `get_advice`'s answer `text` is a cut ([`starts_new_task`]). One that comes after the hook stopped waiting
/// is dropped, not handed to the session's next call: that call is another message's, and the hook would cut there.
pub fn late(text: &str) -> bool {
    serde_json::from_str::<Value>(text).is_ok_and(|v| v["new_task"] == true)
}

/// `s`'s first `n` characters.
fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
