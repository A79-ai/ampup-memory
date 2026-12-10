//! Answering for the person: when Claude asks them something (the AskUserQuestion tool, or a turn that ends offering
//! to go on: "Want me to start on 1 and 3?"), the memory may answer for them from their own notes and past answers,
//! so the person doesn't type "let's do it" again. The memory decides (`get_advice` with an `ask` or `offer` event,
//! answered by a decisions model on the server); this side decides whether the answer is used.
//!
//! Measured on one person's 30 days of Claude Code: they took the recommended option of 58% of the questions they
//! were asked, and the ones they didn't were the consequential ones (an admin merge, a shared tenant); of 136 offers
//! to go on, 12 got a bare yes, 58 a yes with more ("all of them, in parallel"), and 66 went elsewhere. So nothing is
//! answered blindly: the server abstains unless the person's own history and notes settle it, some questions are
//! never answered (deletes, production, money, messages to others), and each person starts in `shadow`.
//!
//! - **Modes** ([`mode`]): `off`; `shadow` (the default: a copy of the hook asks the memory what it would answer
//!   and logs it, scored later against what the person answered; nobody waits on it); `on` (the hook waits for the
//!   answer and uses it where a note of the person's settles it, but one in ten still goes to the person, so
//!   agreement keeps being measured). `AMPUP_MEMORY_AUTOANSWER`, else the choice saved by
//!   `ampup-memory-client autoanswer on|off|shadow`.
//! - **AskUserQuestion** ([`pre_tool`]): in `on`, the PreToolUse hook waits for the answer (the person is waiting on
//!   the dialog anyway) and, used, allows the call with the answers filled in, so the dialog never shows. At most
//!   [`ASKS_PER_PROMPT`] a typed prompt.
//! - **An offer to go on** ([`offer`]): answered only once this person's own log shows the memory's sure answers to
//!   offers were a yes 95% of the time over 30 ([`offers_ready`]): in a replay they were right 8 times in 13. Until
//!   then offers stay in shadow, `on` or not. Answered, the Stop hook keeps Claude going with the memory's reason (as
//!   the memory's standing preference, never as the person's words). Never twice in a turn (`stop_hook_active`).
//! - **While the person is away** ([`away`]): unless they turned it off (`autoanswer away off`), a background
//!   Stop hook waits that long after a turn that offered to go on and, if nobody said anything since, wakes Claude
//!   to go ahead (once until they type again). It predicts nothing about what they'd say: only that they're away.
//! - **The steps after it** ([`pre_tool`]): in a turn the memory answered for, a tool call that deletes, publishes,
//!   sends or touches production is refused with a reason that tells Claude to ask the person first ([`NEVER`]).
//! - **Learning, with provenance** ([`harvest`]): the person's own answers (AskUserQuestion's, and their reply to an
//!   offer: yes, yes with more, or something else) are kept in a local log and sent as the past answers the memory
//!   weighs. What the memory answered is never one of them: it is marked in what the hooks send as the person's
//!   ([`mark_entries`]), and the Stop's continuation is a meta line the hooks already leave out.
//! - **Overrides** ([`after_prompt`]): the person's next prompt after an answer the memory gave that reads as a
//!   no ("no", "stop", "undo", a bare `-`) marks it overridden; two in the last ten puts them back in shadow.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use super::{
    Client, Harness, clip, field, first, in_session, marker, now_secs, redact, result_text,
    session_id, session_of, transcript_entries, warn, write_private,
};

/// The most AskUserQuestion calls answered for one typed prompt: past it, the person is asked, as a run of
/// questions answered by nobody would be a turn they never saw.
const ASKS_PER_PROMPT: usize = 3;
/// How long the PreToolUse hook waits for the memory's answer to an AskUserQuestion (inside the plugin's 8 s).
const ASK_WAIT: Duration = Duration::from_secs(5);
/// How long the Stop hook waits for the memory's answer to an offer: the person isn't blocked at a Stop, and every
/// turn that ends with a question would wait this long before its prompt comes back.
const OFFER_WAIT: Duration = Duration::from_secs(3);
/// The most past answers sent with an ask ([`past_for`]).
const PAST: usize = 8;
/// The most of the conversation before an ask that is sent with it ([`tail_of`]).
const TAIL: usize = 2_000;
/// The most of an offer's message that is sent.
const MESSAGE: usize = 4_000;
/// The end of an offer's message kept to match it with the person's reply ([`harvest`]).
const MATCH_TAIL: usize = 300;
/// Lines the local log keeps, newest last.
const LOG_LINES: usize = 3_000;
/// How far back the one-time backfill reads Claude Code's transcripts ([`backfill`]).
const BACKFILL_DAYS: u64 = 60;
/// Of the last [`OVERRIDE_WINDOW`] answers the memory gave, this many overridden puts the person back in shadow.
const OVERRIDES_TO_SHADOW: usize = 2;
const OVERRIDE_WINDOW: usize = 10;
/// Agreement in shadow before `on` is suggested ([`cli`]).
const SUGGEST_AT: f64 = 0.95;
const SUGGEST_AFTER: usize = 30;

/// What leads a tool result the memory answered, wherever the hooks send it as the person's ([`mark_entries`]).
pub(super) const NOT_THE_PERSON: &str = "[answered by AmpUp Memory, not the person] ";

/// Tool calls that wait for the person in a turn the memory answered for: what deletes, rewrites history, publishes,
/// sends to someone, spends, or reaches production. A Bash command holding one of the first list (lowercased); an
/// MCP tool whose name holds one of the second. Claude Code's own permission rules still apply on top; these catch
/// what a person running with few prompts would otherwise never see (an agent once created production metrics
/// without anyone reviewing them first).
const NEVER: (&[&str], &[&str]) = (
    &[
        "rm -rf",
        "rm -fr",
        "git push --force",
        "git push -f",
        "--force-with-lease",
        "git reset --hard",
        "git clean -f",
        "--admin",
        "gh release",
        "gh repo delete",
        "kubectl delete",
        "kubectl apply",
        "kubectl scale",
        "kubectl rollout",
        "helm upgrade",
        "helm uninstall",
        "terraform apply",
        "terraform destroy",
        "drop table",
        "drop database",
        "truncate ",
        "delete from",
        "-x delete",
        "--request delete",
        "gsutil rm",
        "aws s3 rm",
        "gcloud secrets",
        "npm publish",
        "cargo publish",
        "twine upload",
        "--prod",
        "production",
    ],
    &[
        "send",
        "delete",
        "publish",
        "post_message",
        "remove",
        "purchase",
        "launch",
        "forget",
        "merge",
        "dialing",
        "credit",
    ],
);

/// Whether the memory's answers are used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Off,
    Shadow,
    On,
}

impl Mode {
    fn parse(s: &str) -> Option<Mode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "no" => Some(Mode::Off),
            "shadow" => Some(Mode::Shadow),
            "on" | "1" | "true" | "yes" => Some(Mode::On),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Shadow => "shadow",
            Mode::On => "on",
        }
    }
}

/// Where this machine keeps the log, the saved mode and the answered calls: the client's config directory.
fn dir() -> PathBuf {
    crate::client::config_dir().join("answers")
}

/// The mode and where it came from: `AMPUP_MEMORY_AUTOANSWER`, else the saved choice, else shadow.
fn mode_from() -> (Mode, &'static str) {
    if let Some(m) = std::env::var("AMPUP_MEMORY_AUTOANSWER")
        .ok()
        .as_deref()
        .and_then(Mode::parse)
    {
        return (m, "AMPUP_MEMORY_AUTOANSWER");
    }
    match std::fs::read_to_string(dir().join("mode"))
        .ok()
        .as_deref()
        .and_then(Mode::parse)
    {
        Some(m) => (m, "saved"),
        None => (Mode::Shadow, "default"),
    }
}

pub(super) fn mode() -> Mode {
    mode_from().0
}

fn save_mode(m: Mode) -> Result<()> {
    let d = dir();
    write_private(&d, &d.join("mode"), m.name())
}

/// One in ten of the answers `on` would use goes to the person instead (logged as `holdout`): with nothing to
/// override, agreement would otherwise stop being measured once it is on. Picked by the call's id (a tool call's,
/// a prompt's): random enough, and the same call is held out however often its hook runs. (Not the clock: macOS
/// gives nanoseconds in whole microseconds, so every one of them ended in 0.)
fn holdout(id: &str) -> bool {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.hash(&mut h);
    h.finish().is_multiple_of(10)
}

/// The hooks a person is at the keyboard for: Claude Code's main conversation, not a subagent's call or a program's
/// run (`claude -p`, the SDK), where nobody would see what was answered.
fn for_person(input: &Value, harness: Harness) -> bool {
    harness == Harness::ClaudeCode
        && !harness.session_name().ends_with(":sdk")
        && field(input, &["agent_id"]).is_none()
}

// ---- the log ----------------------------------------------------------------------------------------------------

/// The log, locked for the time `f` takes: read, changed by `f`, written back whole when `f` says so. Hooks run at
/// once (a tool call's while a Stop's copy harvests), so they take turns on a lock file.
fn with_log<T>(f: impl FnOnce(&mut Vec<Value>) -> (T, bool)) -> Option<T> {
    let d = dir();
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(&d).ok()?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(d.join("lock"))
        .ok()?;
    lock.lock().ok()?;
    let mut lines: Vec<Value> = std::fs::read_to_string(d.join("log.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let (out, changed) = f(&mut lines);
    if changed {
        let from = lines.len().saturating_sub(LOG_LINES);
        let text: String = lines[from..].iter().map(|l| format!("{l}\n")).collect();
        if let Err(e) = write_private(&d, &d.join("log.jsonl"), &text) {
            warn(format!("the answers log wasn't written: {e:#}"));
        }
    }
    Some(out)
}

fn log(line: Value) {
    with_log(|l| {
        l.push(line);
        ((), true)
    });
}

/// The tool calls the memory answered (their `tool_use_id`s), one a line: read by every hook that reads a transcript
/// ([`mark_entries`]), so kept apart from the log.
fn applied_file() -> PathBuf {
    dir().join("applied")
}

fn applied() -> &'static HashSet<String> {
    static APPLIED: OnceLock<HashSet<String>> = OnceLock::new();
    APPLIED.get_or_init(|| {
        std::fs::read_to_string(applied_file())
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    })
}

fn note_applied(tool_use_id: &str) {
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(applied_file())
        .and_then(|mut f| writeln!(f, "{tool_use_id}"));
}

/// Marks `prompt_id`'s turn as one the memory answered for: its riskier steps wait for the person ([`gate`]), and
/// the person's next prompt is read for an override ([`after_prompt`]).
fn note_turn(input: &Value, decision: &str) {
    let session = session_of(input);
    if let Some(m) = marker("autoturn", session) {
        let _ = std::fs::write(m, field(input, &["prompt_id"]).unwrap_or_default());
    }
    if let Some(m) = marker("autoapplied", session) {
        let _ = std::fs::write(m, decision);
    }
}

fn this_turn(kind: &str, input: &Value) -> bool {
    let Some(p) = field(input, &["prompt_id"]) else {
        return false;
    };
    marker(kind, session_of(input))
        .and_then(|m| std::fs::read_to_string(m).ok())
        .is_some_and(|t| t.trim() == p)
}

// ---- what is sent -----------------------------------------------------------------------------------------------

fn words(text: &str) -> HashSet<String> {
    const STOP: [&str; 24] = [
        "the", "and", "for", "you", "that", "this", "with", "want", "should", "would", "what",
        "which", "now", "are", "can", "from", "its", "into", "them", "then", "one", "will", "all",
        "not",
    ];
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() >= 3 && !STOP.contains(&w.as_str()))
        .collect()
}

/// The person's own past answers most like `question` (shared words), newest first among equals, at most [`PAST`].
/// Never one the memory gave: those aren't kept as the person's ([`harvest`]).
fn past_for(question: &str) -> Vec<Value> {
    let asked = words(question);
    let mut own = with_log(|l| {
        (
            l.iter()
                .filter(|v| v["kind"] == "own")
                .cloned()
                .collect::<Vec<_>>(),
            false,
        )
    })
    .unwrap_or_default();
    own.sort_by(|a, b| {
        let score = |v: &Value| {
            words(v["question"].as_str().unwrap_or_default())
                .intersection(&asked)
                .count()
        };
        score(b)
            .cmp(&score(a))
            .then_with(|| b["at"].as_str().cmp(&a["at"].as_str()))
    });
    own.into_iter()
        .take(PAST)
        .map(|v| {
            let chosen = match v["type"].as_str() {
                Some("offer") => format!(
                    "{}: {}",
                    v["chosen"].as_str().unwrap_or_default(),
                    v["said"].as_str().unwrap_or_default()
                ),
                _ => v["chosen"].as_str().unwrap_or_default().to_string(),
            };
            json!({"question": v["question"], "options": v["options"], "chosen": chosen,
                   "kind": v["type"], "at": v["at"]})
        })
        .collect()
}

/// The text of a transcript entry the person typed: none for a tool result, a meta line (a hook's feedback, a
/// command's expansion) or what the harness put in their place.
fn typed(e: &Value) -> Option<String> {
    if e["type"] != "user"
        || e["isMeta"] == true
        || e["isSidechain"] == true
        || e["isCompactSummary"] == true
    {
        return None;
    }
    let c = &e["message"]["content"];
    if c.as_array()
        .is_some_and(|b| b.iter().any(|b| b["type"] == "tool_result"))
    {
        return None;
    }
    let t = result_text(c).trim().to_string();
    let harness_said = [
        "<command-",
        "<local-command",
        "<task-notification",
        "Caveat:",
        "This session is being continued",
    ];
    (!t.is_empty() && !harness_said.iter().any(|h| t.starts_with(h))).then_some(t)
}

/// The conversation's last [`TAIL`] characters before the ask: what the person typed and what Claude answered.
fn tail_of(input: &Value, harness: Harness) -> String {
    let entries = transcript_entries(input, harness);
    let mut lines = vec![];
    let mut had = 0;
    for e in entries.iter().rev() {
        let line = match typed(e) {
            Some(t) => format!("User: {t}"),
            None if e["type"] == "assistant" && e["isSidechain"] != true => {
                let t = result_text(&e["message"]["content"]);
                if t.trim().is_empty() {
                    continue;
                }
                format!("Assistant: {}", t.trim())
            }
            None => continue,
        };
        had += line.chars().count();
        lines.push(line);
        if had > TAIL {
            break;
        }
    }
    lines.reverse();
    let all = lines.join("\n");
    let n = all.chars().count();
    redact(&all.chars().skip(n.saturating_sub(TAIL)).collect::<String>())
}

fn end_of(text: &str, n: usize) -> String {
    let c = text.chars().count();
    text.chars().skip(c.saturating_sub(n)).collect()
}

/// The memory's answer to an `ask` or `offer` event, as JSON; none when it is slow, refuses, or isn't reachable.
/// Said once a session when it fails: a server from before these events refuses every one of them, and a line at
/// every question would bury the hooks' other warnings.
async fn decide(
    input: &Value,
    harness: Harness,
    kind: &str,
    answer: Value,
    wait: Duration,
) -> Option<Value> {
    let id = session_id(input)?;
    let args = json!({"session_id": id, "harness": harness.session_name(), "question": "-",
                      "event": {"kind": kind, "tool": (kind == "ask").then_some("AskUserQuestion"), "args": "-"},
                      "answer": answer});
    let client = Client::from_env(wait);
    let text = match tokio::time::timeout(wait, in_session(&client, input, args)).await {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => {
            if first("answer-warned", session_of(input)) {
                warn(format!(
                    "the memory didn't answer for the person (said once a session): {e:#}"
                ));
            }
            return None;
        }
        Err(_) => return None,
    };
    serde_json::from_str(&text).ok()
}

fn first_note(v: &Value) -> Option<String> {
    v["note"]
        .as_str()
        .or_else(|| v["because"][0].as_str())
        .map(|n| clip(n.trim(), 90))
}

/// What the server says about its answer, kept on every decision: what it would answer whether or not it is sure
/// (`predicted`, scored against the person), how sure it is of the choice (`p_choice`), that a note settles it
/// (`p_settled`), that the note bears on it (`p_note`), the note itself, and why it abstained.
fn server_said(v: &Value) -> Value {
    json!({"op": v["op"], "why": v["why"], "confidence": v["confidence"], "because": v["because"],
           "p_choice": v["p_choice"], "p_settled": v["p_settled"], "p_note": v["p_note"], "note": v["note"]})
}

/// How long a copy waits for an answer it only logs (shadow): nobody waits on it.
const SHADOW_WAIT: Duration = Duration::from_secs(30);

// ---- the hooks --------------------------------------------------------------------------------------------------

/// A PreToolUse hook's answer before anything else: the AskUserQuestion answered for the person (`on`: the hook waits
/// for it), or a riskier step in a turn the memory answered for, sent to the person. None: the hook goes on as
/// before (in shadow, with a copy asking the memory: [`shadows`]).
pub(super) async fn pre_tool(input: &Value, harness: Harness) -> Option<String> {
    if !for_person(input, harness) || mode() == Mode::Off {
        return None;
    }
    match field(input, &["tool_name", "toolName"]) {
        Some("AskUserQuestion") if mode() == Mode::On => ask(input, harness, true).await,
        Some("AskUserQuestion") => None,
        _ => gate(input),
    }
}

/// Whether hook `event` hands the memory's answer to a copy that only logs it: in shadow, and for an offer to go on
/// while this person's own offers haven't cleared the bar ([`offers_ready`]). The person never waits on an answer
/// that won't be used.
pub(super) fn shadows(input: &Value, harness: Harness, event: &str) -> bool {
    if !for_person(input, harness) || session_id(input).is_none() {
        return false;
    }
    match (event, mode()) {
        (_, Mode::Off) => false,
        ("pre-tool", m) => {
            m == Mode::Shadow && field(input, &["tool_name", "toolName"]) == Some("AskUserQuestion")
        }
        ("stop", m) => offer_due(input).is_some() && !(m == Mode::On && offers_ready().0),
        _ => false,
    }
}

/// In the copy [`shadows`] started: the memory's answer, asked for and logged, never used.
pub(super) async fn shadow(input: &Value, harness: Harness) {
    match field(input, &["tool_name", "toolName"]) {
        Some("AskUserQuestion") => {
            ask(input, harness, false).await;
        }
        _ => {
            offer_with(input, harness, false).await;
        }
    }
}

/// The labels of a question's options, and the one marked recommended.
fn labels(q: &Value) -> (Vec<String>, Option<String>) {
    let labels: Vec<String> = q["options"]
        .as_array()
        .map(|o| {
            o.iter()
                .filter_map(|o| o["label"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let recommended = labels.iter().find(|l| l.contains("(Recommended)")).cloned();
    (labels, recommended)
}

/// The server's answers, if they answer every question with its own options (several, comma-joined, only where
/// it takes several): anything else is no answer, whatever the server meant.
fn valid(questions: &[Value], answers: &Value) -> Option<serde_json::Map<String, Value>> {
    let mut out = serde_json::Map::new();
    for q in questions {
        let text = q["question"].as_str()?;
        let (labels, _) = labels(q);
        let a = answers[text].as_str()?.trim();
        let parts: Vec<&str> = match q["multiSelect"] == true {
            true => a.split(", ").collect(),
            false => vec![a],
        };
        if parts.is_empty() || !parts.iter().all(|p| labels.iter().any(|l| l == p)) {
            return None;
        }
        out.insert(text.to_string(), json!(a));
    }
    Some(out)
}

async fn ask(input: &Value, harness: Harness, may_apply: bool) -> Option<String> {
    let tool_input = &input["tool_input"];
    let questions = tool_input["questions"].as_array()?.clone();
    if questions.is_empty() {
        return None;
    }
    let asked: String = questions
        .iter()
        .filter_map(|q| q["question"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let wait = if may_apply { ASK_WAIT } else { SHADOW_WAIT };
    let v = decide(
        input,
        harness,
        "ask",
        json!({"questions": questions, "past": past_for(&asked), "tail": tail_of(input, harness)}),
        wait,
    )
    .await?;
    let answers = match v["op"].as_str() {
        Some("answer") => valid(&questions, &v["answers"]),
        _ => None,
    };
    // What it would answer, sure or not: a label for a single question, or answers by question.
    let predicted = match &v["predicted"] {
        Value::Object(_) => valid(&questions, &v["predicted"]),
        Value::String(l) if questions.len() == 1 => {
            let q = questions[0]["question"].as_str().unwrap_or_default();
            valid(&questions, &json!({q: l}))
        }
        _ => answers.clone(),
    };
    let tool_use_id = field(input, &["tool_use_id"])
        .unwrap_or_default()
        .to_string();
    let prompt_id = field(input, &["prompt_id"]).unwrap_or_default().to_string();
    let used_this_prompt = with_log(|l| {
        let n = l
            .iter()
            .filter(|v| {
                v["kind"] == "ask" && v["applied"] == true && v["prompt_id"] == prompt_id.as_str()
            })
            .count();
        (n, false)
    })
    .unwrap_or(ASKS_PER_PROMPT);
    let mode = match (may_apply, answers.is_some()) {
        (false, _) => "shadow",
        (true, true) if holdout(&tool_use_id) => "holdout",
        (true, true) if used_this_prompt >= ASKS_PER_PROMPT => "capped",
        (true, _) => "on",
    };
    let apply = mode == "on" && answers.is_some();
    let id = format!("ask:{tool_use_id}");
    let mut line = json!({
        "kind": "ask", "id": id, "at": now_secs(), "session": session_of(input), "prompt_id": prompt_id,
        "tool_use_id": tool_use_id,
        "questions": questions.iter().map(|q| {
            let (labels, recommended) = labels(q);
            json!({"question": q["question"], "options": labels, "recommended": recommended,
                   "multi": q["multiSelect"] == true})
        }).collect::<Vec<_>>(),
        "predicted": predicted, "answers": answers.clone(), "applied": apply, "mode": mode,
    });
    merge(&mut line, server_said(&v));
    log(line);
    if !apply {
        return None;
    }
    let answers = answers?;
    note_applied(&tool_use_id);
    note_turn(input, &id);
    let mut updated = tool_input.clone();
    updated["answers"] = Value::Object(answers.clone());
    let said: Vec<String> = answers
        .iter()
        .map(|(q, a)| format!("{} → {}", clip(q, 70), a.as_str().unwrap_or_default()))
        .collect();
    let from = first_note(&v)
        .map(|n| format!(" (from: {n})"))
        .unwrap_or_default();
    let reason = v["text"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or("AmpUp Memory answered from the person's standing preferences and past answers");
    Some(
        json!({
            "hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow",
                                   "permissionDecisionReason": reason, "updatedInput": updated},
            "systemMessage": format!("AmpUp Memory answered for you: {}{from}. `/ampup-memory:autoanswer off` stops this.",
                                     said.join("; "))
        })
        .to_string(),
    )
}

fn merge(into: &mut Value, from: Value) {
    if let (Some(o), Value::Object(f)) = (into.as_object_mut(), from) {
        o.extend(f);
    }
}

/// A riskier step ([`NEVER`]) in a turn the memory answered for: refused, with a reason that tells Claude to ask the
/// person first. Refused rather than sent to Claude Code's permission prompt, which a person running without prompts
/// never sees. The turn's Stop then answers no offer for the person ([`offer`]).
fn gate(input: &Value) -> Option<String> {
    if !this_turn("autoturn", input) && !away_active(input) {
        return None;
    }
    let tool = field(input, &["tool_name", "toolName"])?;
    let risky = match tool {
        "Bash" => {
            let cmd = input["tool_input"]["command"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase();
            NEVER.0.iter().find(|n| cmd.contains(*n)).copied()
        }
        t if t.starts_with("mcp__") => {
            let name = t.rsplit("__").next().unwrap_or(t).to_lowercase();
            NEVER.1.iter().find(|n| name.contains(*n)).copied()
        }
        _ => None,
    }?;
    if let Some(m) = marker("autogated", session_of(input)) {
        let _ = std::fs::write(m, field(input, &["prompt_id"]).unwrap_or_default());
    }
    let why = format!(
        "AmpUp Memory answered for the person earlier (they haven't typed since), and this step ({risky}) is one \
         only they decide: don't run it yet. Stop, say what you are about to do, and ask them to confirm."
    );
    Some(
        json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny",
                                      "permissionDecisionReason": why}})
        .to_string(),
    )
}

/// The offer a Stop may answer: the turn's last message, where it ends with a question, the turn isn't one a Stop
/// hook kept going already (`stop_hook_active`: never twice in a turn), and no riskier step in it was sent back to
/// the person ([`gate`]).
fn offer_due(input: &Value) -> Option<&str> {
    if input["stop_hook_active"] == true || this_turn("autogated", input) {
        return None;
    }
    input["last_assistant_message"]
        .as_str()
        .map(str::trim)
        .filter(|m| m.ends_with('?'))
}

/// Whether this person's offers are answered for them in `on`: the replay showed an offer predictor sure of itself
/// right 8 times in 13, so an offer is only answered once the person's own log shows it clears the bar: of the offers
/// it was sure of ([`server_said`]'s `op` `answer`) that the person then answered themselves, at least
/// [`SUGGEST_AFTER`], and [`SUGGEST_AT`] of them a yes. With the counts: (ready, yes, scored).
fn offers_ready() -> (bool, usize, usize) {
    let scored: Vec<bool> = with_log(|l| {
        let s = l
            .iter()
            .filter(|v| v["kind"] == "offer" && v["op"] == "answer" && !v["actual"].is_null())
            .map(|v| matches!(v["actual"].as_str(), Some("yes" | "yes_plus")))
            .collect();
        (s, false)
    })
    .unwrap_or_default();
    let yes = scored.iter().filter(|y| **y).count();
    let ready = scored.len() >= SUGGEST_AFTER && yes as f64 >= SUGGEST_AT * scored.len() as f64;
    (ready, yes, scored.len())
}

/// What the Stop hook says for an offer to go on, where it waits for the answer (`on`, and this person's offers
/// cleared the bar: [`offers_ready`]): the reason Claude goes on with (a `block`), and the line the person sees.
pub(super) async fn offer(input: &Value, harness: Harness) -> Option<(String, String)> {
    if !for_person(input, harness) || mode() != Mode::On || !offers_ready().0 {
        return None;
    }
    offer_with(input, harness, true).await
}

async fn offer_with(input: &Value, harness: Harness, may_apply: bool) -> Option<(String, String)> {
    let message = offer_due(input)?;
    let wait = if may_apply { OFFER_WAIT } else { SHADOW_WAIT };
    let v = decide(
        input,
        harness,
        "offer",
        json!({"message": redact(&end_of(message, MESSAGE)), "past": past_for(&closing(message)),
               "tail": tail_of(input, harness)}),
        wait,
    )
    .await?;
    let proceed = match v["op"].as_str() {
        Some("answer") => v["proceed"]
            .as_str()
            .map(str::trim)
            .filter(|p| !p.is_empty()),
        _ => None,
    };
    let predicted = match &v["predicted"] {
        Value::String(p) => Some(p.clone()),
        _ => proceed.map(|_| "proceed".to_string()),
    };
    let prompt_id = field(input, &["prompt_id"]).unwrap_or_default().to_string();
    let mode = match (may_apply, proceed.is_some()) {
        (false, _) => "shadow",
        (true, true) if holdout(&prompt_id) => "holdout",
        (true, _) => "on",
    };
    let apply = mode == "on" && proceed.is_some();
    let id = format!("offer:{prompt_id}");
    let mut line = json!({
        "kind": "offer", "id": id, "at": now_secs(), "session": session_of(input), "prompt_id": prompt_id,
        "message": end_of(message, MATCH_TAIL), "predicted": predicted, "applied": apply, "mode": mode,
        "proceed": proceed,
    });
    merge(&mut line, server_said(&v));
    log(line);
    if !apply {
        return None;
    }
    let proceed = proceed?.to_string();
    note_turn(input, &id);
    let from = first_note(&v)
        .map(|n| format!(" (from: {n})"))
        .unwrap_or_default();
    let line = format!(
        "AmpUp Memory went ahead for you{from}. Press Esc to stop it; `/ampup-memory:autoanswer off` turns this off."
    );
    Some((proceed, line))
}

// ---- when the person is away -------------------------------------------------------------------------------------

/// How sure the memory must be that a turn ended offering to go on with steps it named (`p_offer`) for Claude to go
/// ahead once the person has been away ([`away`]): an open question or a choice between alternatives is theirs.
const AWAY_OFFER_AT: f64 = 0.8;
/// How often the waiting hook looks for the person (or anything else) having moved the conversation on.
const AWAY_LOOK: Duration = Duration::from_secs(10);
/// The longest wait that can be set: the plugin gives the hook an hour.
const AWAY_MAX_MINUTES: u64 = 55;
/// How long the waiting hook gives the memory to say whether the turn ended on an offer: nobody waits on it.
const AWAY_ASK_WAIT: Duration = Duration::from_secs(20);
/// The wait when the person chose none: on unless they turn it off (`autoanswer away off`).
const AWAY_DEFAULT_MINUTES: u64 = 10;

/// After how many minutes without a reply Claude goes ahead with what it offered: `AMPUP_MEMORY_AUTOANSWER_AWAY`
/// (minutes, or `off`), else the choice saved by `ampup-memory-client autoanswer away <minutes>|off`, else [`AWAY_DEFAULT_MINUTES`].
fn away_from() -> (Option<u64>, &'static str) {
    let parse = |v: &str| -> Option<Option<u64>> {
        let v = v.trim();
        if v.eq_ignore_ascii_case("off") || v == "0" {
            return Some(None);
        }
        v.parse::<u64>()
            .ok()
            .map(|m| Some(m.clamp(1, AWAY_MAX_MINUTES)))
    };
    if let Some(m) = std::env::var("AMPUP_MEMORY_AUTOANSWER_AWAY")
        .ok()
        .as_deref()
        .and_then(parse)
    {
        return (m, "AMPUP_MEMORY_AUTOANSWER_AWAY");
    }
    match std::fs::read_to_string(dir().join("away"))
        .ok()
        .as_deref()
        .and_then(parse)
    {
        Some(m) => (m, "saved"),
        None => (Some(AWAY_DEFAULT_MINUTES), "default"),
    }
}

/// What has been said in the person's place so far: their prompts and what the harness says for them (a task's
/// notification, a hook's). One more than when the turn ended means someone moved the conversation on. Claude's own
/// messages aren't counted: the turn's last one may reach the transcript after its Stop hook started.
fn messages(input: &Value, harness: Harness) -> usize {
    transcript_entries(input, harness)
        .iter()
        .filter(|e| {
            e["type"] == "user"
                && e["isSidechain"] != true
                && !e["message"]["content"]
                    .as_array()
                    .is_some_and(|b| b.iter().any(|b| b["type"] == "tool_result"))
        })
        .count()
}

/// Whether the memory went ahead for the person since they last typed: until they do, the turns it started are
/// ones it answered for, and their riskier steps wait for the person ([`gate`]).
fn away_active(input: &Value) -> bool {
    marker("awayturn", session_of(input)).is_some_and(|m| m.exists())
}

/// The Stop hook that runs in the background (Claude Code's `asyncRewake`): unless the person turned it off
/// (`autoanswer away <minutes>`), the turn ended offering to go on with steps it named, and nothing the memory never
/// answers for, it waits; if nobody moved the conversation on in that time, it wakes Claude with the reason to go
/// ahead (what the hook prints, and its exit code 2). Never while the person is there: any message, theirs or one in
/// their place, ends the wait. Once until the person types again.
///
/// Measured first: replaying one person's 147 replies to offers, half took the work somewhere else, which no history
/// predicts. So nothing guesses what the person would say while they're at the keyboard; what this answers is only
/// "they've been away for N minutes, and said to go on when they are".
pub(super) async fn away(input: &Value, harness: Harness) -> Option<String> {
    if !for_person(input, harness) || mode() == Mode::Off {
        return None;
    }
    let (minutes, from) = away_from();
    let minutes = minutes?;
    let message = offer_due(input)?.to_string();
    if away_active(input) {
        return None;
    }
    let seen = messages(input, harness);
    let prompt_id = field(input, &["prompt_id"]).unwrap_or_default().to_string();
    let id = format!("away:{prompt_id}");
    let mut line = json!({
        "kind": "away", "id": id, "at": now_secs(), "session": session_of(input), "prompt_id": prompt_id,
        "message": end_of(&message, MATCH_TAIL), "minutes": minutes, "applied": false,
    });
    let moved_on = |input: &Value| messages(input, harness) != seen || away_active(input);
    // Waited first, so a turn the person answers costs no model call.
    let until = std::time::Instant::now() + Duration::from_secs(minutes * 60);
    while std::time::Instant::now() < until {
        tokio::time::sleep(AWAY_LOOK.min(until - std::time::Instant::now())).await;
        if moved_on(input) {
            return None;
        }
    }
    let v = decide(
        input,
        harness,
        "offer",
        json!({"message": redact(&end_of(&message, MESSAGE)), "past": past_for(&closing(&message)),
               "tail": tail_of(input, harness)}),
        AWAY_ASK_WAIT,
    )
    .await?;
    merge(&mut line, server_said(&v));
    let p_offer = v["p_offer"].as_f64().unwrap_or(0.0);
    line["p_offer"] = json!(p_offer);
    let never = v["why"].as_str().is_some_and(|w| w.starts_with("never:"));
    if never || p_offer < AWAY_OFFER_AT {
        line["outcome"] = json!(if never { "never" } else { "not_an_offer" });
        log(line);
        return None;
    }
    // Looked again last: the person may have typed while the memory was asked, or closed the session.
    if moved_on(input) || marker("over", session_of(input)).is_some_and(|m| m.exists()) {
        return None;
    }
    if let Some(m) = marker("awayturn", session_of(input)) {
        let _ = std::fs::write(m, &id);
    }
    if let Some(m) = marker("autoapplied", session_of(input)) {
        let _ = std::fs::write(m, &id);
    }
    line["applied"] = json!(true);
    line["outcome"] = json!("went_ahead");
    log(line);
    Some(format!(
        "The person's AmpUp Memory setting ({how}): when they haven't replied to a question of yours for {minutes} \
         minute{s}, you go ahead with what you offered. \
         They haven't replied, so go ahead with what you offered: \"{offered}\". This is their standing instruction, \
         not a new request from them, so leave for them anything that deletes, publishes, sends to someone, spends \
         money or touches production: do the rest, then say what you did and what is waiting for them. (Sent by the \
         AmpUp Memory hook.)",
        s = if minutes == 1 { "" } else { "s" },
        offered = closing(&message),
        how = match from {
            "default" =>
                "on unless they turn it off with `ampup-memory-client autoanswer away off`"
                    .to_string(),
            _ => format!("which they set with `ampup-memory-client autoanswer away {minutes}`"),
        },
    ))
}

/// An offer's closing paragraph (after its last blank line), which holds what it offers: the rest is a recap of the
/// work done, the same in every offer, and matched past offers by their recaps.
fn closing(message: &str) -> String {
    let m = message.trim();
    let last = m.rsplit("\n\n").next().unwrap_or(m).trim();
    end_of(last, 600)
}

/// What the Stop hook says once after the person was put back in shadow ([`after_prompt`]).
pub(super) fn demoted_notice() -> Option<String> {
    let f = dir().join("demoted");
    let text = std::fs::read_to_string(&f).ok()?;
    let _ = std::fs::remove_file(f);
    Some(text)
}

/// Whether the person's prompt says no to what was just done for them.
fn rejects(prompt: &str) -> bool {
    let p = prompt.trim().to_lowercase();
    if p == "-" {
        return true;
    }
    let p = p.trim_start_matches(|c: char| !c.is_alphanumeric());
    [
        "no",
        "nope",
        "stop",
        "don't",
        "dont",
        "do not",
        "wait",
        "undo",
        "revert",
        "why did you",
        "i didn't",
        "i didnt",
        "i did not",
        "not that",
        "wrong",
    ]
    .iter()
    .any(|n| {
        p == *n
            || p.starts_with(&format!("{n} "))
            || p.starts_with(&format!("{n},"))
            || p.starts_with(&format!("{n}."))
    })
}

/// The person's next prompt after an answer the memory gave for them: a no marks it overridden, and two of the last
/// ten overridden puts them back in shadow (said once, at the next Stop).
pub(super) fn after_prompt(input: &Value, prompt: &str, harness: Harness) {
    if harness != Harness::ClaudeCode {
        return;
    }
    // What the harness says in the person's place (the wake [`away`] sends, a task's notification) isn't them back.
    if typed(&json!({"type": "user", "message": {"content": prompt}})).is_none() {
        return;
    }
    // They typed: what the memory went ahead with for them while they were away is theirs to steer again.
    if let Some(m) = marker("awayturn", session_of(input)) {
        let _ = std::fs::remove_file(m);
    }
    let Some(m) = marker("autoapplied", session_of(input)) else {
        return;
    };
    let Ok(id) = std::fs::read_to_string(&m) else {
        return;
    };
    let _ = std::fs::remove_file(&m);
    if !rejects(prompt) {
        return;
    }
    // Going ahead while the person was away is judged on its own: its overrides turn it off, not `on`.
    let away = id.trim().starts_with("away:");
    let demote = with_log(|l| {
        for v in l.iter_mut().rev() {
            if v["id"] == id.trim() && v["applied"] == true {
                v["overridden"] = json!(true);
                break;
            }
        }
        let recent: Vec<&Value> = l
            .iter()
            .rev()
            .filter(|v| v["applied"] == true && (v["kind"] == "away") == away)
            .take(OVERRIDE_WINDOW)
            .collect();
        let overridden = recent.iter().filter(|v| v["overridden"] == true).count();
        (overridden >= OVERRIDES_TO_SHADOW, true)
    })
    .unwrap_or(false);
    if away {
        let d = dir();
        if demote && away_from().0.is_some() && write_private(&d, &d.join("away"), "off").is_ok() {
            let _ = write_private(
                &d,
                &d.join("demoted"),
                &format!(
                    "AmpUp Memory stopped going ahead while you're away: you said no to {OVERRIDES_TO_SHADOW} of the \
                     last times it did. `/ampup-memory:autoanswer away <minutes>` turns it back on."
                ),
            );
        }
        return;
    }
    if demote && mode() == Mode::On && save_mode(Mode::Shadow).is_ok() {
        let d = dir();
        let _ = write_private(
            &d,
            &d.join("demoted"),
            &format!(
                "AmpUp Memory stopped answering for you (back to shadow): you said no to {OVERRIDES_TO_SHADOW} of the \
                 last answers it gave. `/ampup-memory:autoanswer on` turns it back on."
            ),
        );
    }
}

// ---- learning from what the person answered ---------------------------------------------------------------------

/// The person's reply to an offer to go on: `yes` (a bare yes), `yes_plus` (yes, with more: "all of them, in
/// parallel"), or `redirect` (anything else: a new direction, a correction, a question).
fn reply_class(said: &str) -> &'static str {
    let p = said.trim().to_lowercase();
    let first = p
        .split(|c: char| c.is_whitespace() || c == ',' || c == '.' || c == '!')
        .find(|w| !w.is_empty())
        .unwrap_or_default();
    const YES: [&str; 28] = [
        "yes", "y", "yep", "yeah", "yup", "sure", "ok", "okay", "k", "go", "proceed", "continue",
        "ship", "lgtm", "perfect", "great", "cool", "alright", "both", "all", "merge", "let's",
        "lets", "letse", "sounds", "makes", "please", "do",
    ];
    if !YES.contains(&first) && !p.starts_with("all right") && !p.starts_with("go ahead") {
        return "redirect";
    }
    match p.split_whitespace().count() <= 5 {
        true => "yes",
        false => "yes_plus",
    }
}

/// The person's own answers in `entries` (a Claude Code transcript), from entry `from` on: each AskUserQuestion they
/// answered themselves, and each reply they typed to a turn that ended with a question. Never one the memory gave,
/// nor a Stop hook's continuation (a meta line, not typed).
fn own_answers(
    entries: &[Value],
    from: usize,
    session: &str,
    applied: &HashSet<String>,
) -> Vec<Value> {
    let mut asks: std::collections::HashMap<String, Vec<Value>> = Default::default();
    let mut last_text: Option<String> = None;
    let mut out = vec![];
    for (i, e) in entries.iter().enumerate() {
        if e["isSidechain"] == true {
            continue;
        }
        let at = e["timestamp"].as_str().unwrap_or_default();
        if e["type"] == "assistant" {
            for b in e["message"]["content"].as_array().into_iter().flatten() {
                match b["type"].as_str() {
                    Some("tool_use") => {
                        last_text = None;
                        if b["name"] == "AskUserQuestion"
                            && let (Some(id), Some(q)) =
                                (b["id"].as_str(), b["input"]["questions"].as_array())
                        {
                            asks.insert(id.to_string(), q.clone());
                        }
                    }
                    Some("text") => {
                        let t = b["text"].as_str().unwrap_or_default().trim();
                        if !t.is_empty() {
                            last_text = Some(t.to_string());
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }
        if e["type"] != "user" {
            continue;
        }
        if let Some(blocks) = e["message"]["content"].as_array()
            && blocks.iter().any(|b| b["type"] == "tool_result")
        {
            last_text = None;
            for b in blocks {
                let Some(id) = b["tool_use_id"].as_str() else {
                    continue;
                };
                let Some(questions) = asks.remove(id) else {
                    continue;
                };
                if i < from || applied.contains(id) || b["is_error"] == true {
                    continue;
                }
                let answers = &e["toolUseResult"]["answers"];
                for q in &questions {
                    let text = q["question"].as_str().unwrap_or_default();
                    let Some(chosen) = answers[text].as_str() else {
                        continue;
                    };
                    let (labels, recommended) = labels(q);
                    out.push(json!({"kind": "own", "type": "ask", "key": format!("{id}|{text}"), "at": at,
                                    "session": session, "tool_use_id": id, "question": text, "options": labels,
                                    "recommended": recommended, "chosen": chosen}));
                }
            }
            continue;
        }
        let Some(said) = typed(e) else {
            // A meta line (a Stop hook kept the turn going) or a task's notification (a background hook woke Claude:
            // [`away`]): the question it followed was answered by no one typing.
            if e["isMeta"] == true
                || result_text(&e["message"]["content"])
                    .trim_start()
                    .starts_with("<task-notification")
            {
                last_text = None;
            }
            continue;
        };
        if let Some(asked) = last_text.take().filter(|t| t.ends_with('?'))
            && i >= from
        {
            let key = e["uuid"]
                .as_str()
                .map_or_else(|| format!("{session}|{i}"), str::to_string);
            out.push(json!({"kind": "own", "type": "offer", "key": key, "at": at, "session": session,
                            "question": redact(&closing(&asked)), "match": end_of(&asked, MATCH_TAIL),
                            "chosen": reply_class(&said), "said": redact(&clip(&said, 200))}));
        }
    }
    out
}

/// Keeps `found` (the person's own answers), each once, and fills in what the person actually answered on the
/// memory's decisions about the same question, so agreement can be measured.
fn keep_own(found: Vec<Value>) {
    if found.is_empty() {
        return;
    }
    with_log(|l| {
        let had: HashSet<String> = l
            .iter()
            .filter(|v| v["kind"] == "own")
            .filter_map(|v| v["key"].as_str().map(str::to_string))
            .collect();
        for f in found {
            if had.contains(f["key"].as_str().unwrap_or_default()) {
                continue;
            }
            for d in l.iter_mut().filter(|d| d["applied"] != true) {
                match (d["kind"].as_str(), f["type"].as_str()) {
                    (Some("ask"), Some("ask")) if d["tool_use_id"] == f["tool_use_id"] => {
                        let q = f["question"].as_str().unwrap_or_default().to_string();
                        if !d["actual"].is_object() {
                            d["actual"] = json!({});
                        }
                        d["actual"][q] = f["chosen"].clone();
                    }
                    (Some("offer"), Some("offer"))
                        if d["actual"].is_null() && d["message"] == f["match"] =>
                    {
                        d["actual"] = f["chosen"].clone();
                    }
                    _ => {}
                }
            }
            l.push(f);
        }
        ((), true)
    });
}

/// In a Stop's copy: the person's own answers since the last Stop of this session ([`own_answers`]).
pub(super) fn harvest(input: &Value, harness: Harness) {
    if harness != Harness::ClaudeCode {
        return;
    }
    let session = session_of(input);
    let Some(m) = marker("answers-harvested", session) else {
        return;
    };
    let from: usize = std::fs::read_to_string(&m)
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0);
    // Read from the start, kept from `from` on: a reply to an offer is read with the question before it, which the
    // last harvest saw.
    let entries = transcript_entries(input, harness);
    let found = own_answers(&entries, from, session, applied());
    let _ = std::fs::write(&m, entries.len().to_string());
    keep_own(found);
}

/// Once per machine, in a Stop's copy: the person's own answers in the last [`BACKFILL_DAYS`] of Claude Code
/// transcripts, so the memory has their history to weigh from the first ask rather than after weeks.
pub(super) fn backfill(harness: Harness) {
    if harness != Harness::ClaudeCode {
        return;
    }
    let done = dir().join("backfilled");
    if done.exists() {
        return;
    }
    let d = dir();
    if write_private(&d, &done, &now_secs().to_string()).is_err() {
        return;
    }
    let root = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))
        .map(|c| c.join("projects"));
    let Some(Ok(projects)) = root.map(std::fs::read_dir) else {
        return;
    };
    let recent = |p: &std::path::Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .is_ok_and(|t| {
                t.elapsed()
                    .is_ok_and(|a| a < Duration::from_secs(BACKFILL_DAYS * 86_400))
            })
    };
    let mut found = vec![];
    for project in projects.flatten() {
        let Ok(files) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for f in files.flatten() {
            let p = f.path();
            if p.extension().is_none_or(|e| e != "jsonl") || !recent(&p) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&p) else {
                continue;
            };
            if !text.contains("AskUserQuestion") && !text.contains("?\"") {
                continue;
            }
            let entries: Vec<Value> = text
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            let session = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
            found.extend(own_answers(&entries, 0, session, applied()));
        }
    }
    keep_own(found);
}

/// Tool results the memory answered, marked as not the person's wherever the hooks send a transcript as theirs
/// (the session's trace and note, its kept transcript, advice traces): an answer the memory gave read back as the
/// person's would teach the memory its own guesses.
pub(super) fn mark_entries(entries: &mut [Value]) {
    let applied = applied();
    if applied.is_empty() {
        return;
    }
    for e in entries.iter_mut().filter(|e| e["type"] == "user") {
        let Some(blocks) = e["message"]["content"].as_array_mut() else {
            continue;
        };
        let mut marked = false;
        for b in blocks.iter_mut() {
            if b["type"] != "tool_result"
                || !b["tool_use_id"]
                    .as_str()
                    .is_some_and(|id| applied.contains(id))
            {
                continue;
            }
            marked = true;
            match &mut b["content"] {
                Value::String(s) if !s.starts_with(NOT_THE_PERSON) => {
                    *s = format!("{NOT_THE_PERSON}{s}")
                }
                Value::Array(parts) => {
                    if let Some(t) = parts.iter_mut().find(|p| p["type"] == "text")
                        && let Some(s) = t["text"]
                            .as_str()
                            .filter(|s| !s.starts_with(NOT_THE_PERSON))
                    {
                        t["text"] = json!(format!("{NOT_THE_PERSON}{s}"));
                    }
                }
                _ => {}
            }
        }
        if marked && e["toolUseResult"].is_object() {
            e["toolUseResult"]["answeredBy"] = json!("AmpUp Memory");
        }
    }
}

// ---- `ampup-memory-client autoanswer` ---------------------------------------------------------------------------

/// `ampup-memory-client autoanswer [on|off|shadow|status]`: sets the mode, then says where it stands.
pub async fn cli(arg: Option<&str>, minutes: Option<&str>) -> Result<()> {
    if arg.map(str::trim) == Some("away") {
        let m = minutes.map(str::trim).unwrap_or_default();
        let saved = match m {
            "off" | "0" => "off".to_string(),
            n => match n.parse::<u64>() {
                Ok(n) if n >= 1 => n.min(AWAY_MAX_MINUTES).to_string(),
                _ => anyhow::bail!(
                    "autoanswer away takes the minutes to wait for a reply (1 to {AWAY_MAX_MINUTES}) or off, not {m:?}"
                ),
            },
        };
        let d = dir();
        write_private(&d, &d.join("away"), &saved)?;
        let _ = std::fs::remove_file(d.join("demoted"));
    } else if let Some(a) = arg
        .map(str::trim)
        .filter(|a| !a.is_empty() && *a != "status")
    {
        let Some(m) = Mode::parse(a) else {
            anyhow::bail!("autoanswer takes on, off, shadow or status, not {a:?}");
        };
        save_mode(m)?;
        let _ = std::fs::remove_file(dir().join("demoted"));
    }
    let (mode, from) = mode_from();
    let lines = with_log(|l| (l.clone(), false)).unwrap_or_default();
    let of = |k: &str| lines.iter().filter(|v| v["kind"] == k).collect::<Vec<_>>();
    let (asks, offers, own) = (of("ask"), of("offer"), of("own"));
    let decisions: Vec<&&Value> = asks.iter().chain(offers.iter()).collect();
    let sure = decisions.iter().filter(|v| v["op"] == "answer").count();
    let applied = decisions.iter().filter(|v| v["applied"] == true).count();
    let overridden = decisions.iter().filter(|v| v["overridden"] == true).count();
    // Scored: what the memory would have answered (`predicted`, sure or not) against what the person answered
    // themselves; an answer it used has no answer of theirs to score against.
    let agrees = |v: &Value| -> Option<bool> {
        if v["predicted"].is_null() || v["actual"].is_null() || v["applied"] == true {
            return None;
        }
        match v["kind"].as_str()? {
            "ask" => Some(v["predicted"] == v["actual"]),
            _ => {
                let yes = matches!(v["actual"].as_str(), Some("yes" | "yes_plus"));
                Some((v["predicted"] == "proceed") == yes)
            }
        }
    };
    let rate = |of: &[&&Value]| -> String {
        let scored: Vec<bool> = of.iter().filter_map(|v| agrees(v)).collect();
        let agreed = scored.iter().filter(|a| **a).count();
        match scored.len() {
            0 => "none scored yet".to_string(),
            n => format!("{agreed}/{n} ({:.0}%)", 100.0 * agreed as f64 / n as f64),
        }
    };
    let (ready, yes, scored_offers) = offers_ready();
    let offers_state = match mode {
        Mode::On if ready => "on".to_string(),
        Mode::On => format!(
            "shadow until {:.0}% over {SUGGEST_AFTER} (now {yes}/{scored_offers})",
            SUGGEST_AT * 100.0
        ),
        m => m.name().to_string(),
    };
    println!("AmpUp Memory answering for you: {} ({from})", mode.name());
    println!("  asks: {}", mode.name());
    println!("  offers: {offers_state}");
    println!(
        "  seen: {} questions, {} offers to go on; your own answers kept: {}",
        asks.len(),
        offers.len(),
        own.len()
    );
    println!(
        "  sure enough to answer: {sure} of {} (a note of yours settles it)",
        decisions.len()
    );
    for (label, of) in [("questions", &asks), ("offers", &offers)] {
        let all: Vec<&&Value> = of.iter().collect();
        let sure: Vec<&&Value> = of.iter().filter(|v| v["op"] == "answer").collect();
        let unsure: Vec<&&Value> = of.iter().filter(|v| v["op"] != "answer").collect();
        println!(
            "  agreement on {label}: {} (when sure: {}; when not: {})",
            rate(&all),
            rate(&sure),
            rate(&unsure)
        );
    }
    println!("  used for you: {applied}, of which you overrode {overridden}");
    let away_lines = of("away");
    let went = away_lines.iter().filter(|v| v["applied"] == true).count();
    let back = away_lines
        .iter()
        .filter(|v| v["applied"] == true && v["overridden"] == true)
        .count();
    match away_from() {
        (Some(m), from) => println!(
            "  away: after {m} minute{} without a reply, Claude goes ahead with what it offered ({from}); went ahead \
             {went} times, you said no {back}",
            if m == 1 { "" } else { "s" }
        ),
        (None, _) => println!(
            "  away: off (`autoanswer away 10` has Claude go ahead with what it offered after 10 minutes without a reply)"
        ),
    }
    if mode == Mode::Shadow {
        println!(
            "  `autoanswer on` answers the questions a note of yours settles; offers wait for {:.0}% over {SUGGEST_AFTER}",
            SUGGEST_AT * 100.0
        );
    }
    Ok(())
}
