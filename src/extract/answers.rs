//! The answers a session's agent paid a connector much for, read from its record for what holds.
//!
//! An agent that reads a whole call transcript, deal or document through a connector's MCP tool to answer one
//! question (which competitors came up on the call, who the deal's economic buyer is) pays for that read again the
//! next time anyone asks. The hook marks such an answer in the session's trace with its size (`-> [<n> tok] …`, the
//! client's `costly_mark`), and the trace keeps the start of the answer and what the agent said right after it. Read
//! as part of the session's record ([`section`]), what of it holds until someone changes it becomes a fact, cited to
//! the record and so readable by who reads the record alone; the judge ([`super::worth`]) keeps the statuses, counts
//! and measurements of the moment out, as it does for the rest of the session.
//!
//! Only marked answers are read: a session's own tool calls (its edits, commands, the agent's app) are what it did,
//! not what its sources hold, and stay out as before.

/// The most answers one record gives, the costliest first.
const MOST: usize = 12;
/// What the agent said after an answer that is read with it, at most this many of its lines.
const SAID_AFTER: usize = 2;
/// How far past an answer its agent's words are looked for, in trace lines: further on, they are about something
/// else.
const LOOK_AHEAD: usize = 8;

/// One marked answer: the call, what came back, and the agent's words after it, each line as the trace has it.
struct Answer {
    tokens: u64,
    lines: Vec<String>,
}

/// The section a session record's text gets for its connectors' costly answers, or None where its trace marks
/// none: each answer's call, what came back and the agent's next words, copied as the trace has them, so a quote
/// from them is the record's own.
pub fn section(body: &str) -> Option<String> {
    let trace = body.split_once("\nTrace:\n")?.1;
    let trace = trace.rsplit_once("\nOutcome: ").map_or(trace, |(t, _)| t);
    let lines: Vec<&str> = trace.lines().collect();
    let mut found = vec![];
    for (i, call) in lines.iter().enumerate() {
        let Some(tool) = call.strip_prefix("  tool mcp__") else {
            continue;
        };
        let Some(tokens) = lines.get(i + 1).and_then(|r| marked(r)) else {
            continue;
        };
        let mut kept = vec![format!("tool mcp__{tool}"), lines[i + 1].trim().to_string()];
        let said = lines
            .iter()
            .skip(i + 2)
            .take(LOOK_AHEAD)
            .take_while(|l| !l.starts_with("User: "))
            .filter(|l| agent_said(l))
            .take(SAID_AFTER);
        kept.extend(said.map(|l| l.to_string()));
        found.push(Answer {
            tokens,
            lines: kept,
        });
    }
    if found.is_empty() {
        return None;
    }
    found.sort_by_key(|a| std::cmp::Reverse(a.tokens));
    found.truncate(MOST);
    let blocks: Vec<String> = found.into_iter().map(|a| a.lines.join("\n")).collect();
    Some(format!("Connector answers:\n\n{}", blocks.join("\n\n")))
}

/// The size a result line's mark gives (`    -> [<n> tok] …`), if it carries one.
fn marked(line: &str) -> Option<u64> {
    let rest = line.trim_start().strip_prefix("-> [")?;
    let (n, _) = rest.split_once(" tok] ")?;
    n.parse().ok()
}

/// Whether a trace line is the agent's words (`Claude: …`, `Codex: …`): a speaker at the line's start, not the
/// person's and not a tool's.
fn agent_said(line: &str) -> bool {
    !line.starts_with(' ')
        && !line.starts_with("User: ")
        && line.split_once(": ").is_some_and(|(who, _)| {
            !who.is_empty() && who.len() <= 20 && who.chars().all(char::is_alphanumeric)
        })
}
