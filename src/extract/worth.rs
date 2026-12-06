//! Whether what was written down from a session is worth keeping: a decisions model ([`crate::decide`]) reads each
//! fact a session's record gave, and each note written for something its sessions repeated, and only what it
//! judges worth a person's memory is kept.
//!
//! A session's record says a great deal that is true for an hour: a pull request is open, a check is running, a
//! commit isn't pushed. Read as facts they are a changelog nobody asked for, and they are what a person meets
//! first when they index their past sessions. Of 163 facts a first index of 14 real sessions gave (read one by
//! one, 2026-11-30), 46% were worth keeping, 35% were such statuses and 12% were what a research task had looked
//! up about other companies. Asked the three questions below, a decisions model kept 85% right at [`DURABLE_AT`]
//! (three in four of the good ones), dropped fifteen of the nineteen looked-up ones without a good one at
//! [`OWN_AT`], and marked a founders' ownership split, alone, above [`PRIVATE_AT`].
//!
//! The model only judges; nothing is rewritten. It is the decisions model on the route extraction takes
//! ([`crate::decide::Decider::on_extraction_route`]), OpenAI's or OpenRouter's. Where that route has none (a Gemini
//! key, Ollama, Anthropic, the Claude Code or Codex CLI, a command line, a server of its own), the person chose the
//! model with the one switch ([`crate::extract::llm`]) and nothing set `AMPUP_MEMORY_DECIDE`, the chat model
//! extraction runs on is asked the same three questions instead: once for every session record a round of
//! extraction read, their facts together in short prompts ([`CHAT_FACTS`] a call), each answered with a letter. So
//! a CLI that takes seconds a run, two at a time, is run once more for every [`CHAT_FACTS`] facts of a round, not
//! once a session, and every record is still judged before its facts are kept, an index of many past sessions too. When the judge fails, or its
//! reply is cut off, everything is kept as before: a fact is never lost to a judge that couldn't be asked.
//! `AMPUP_MEMORY_EXTRACT_JUDGE=off` turns it off.

use serde_json::json;

use crate::decide::{Answer, Decider, Question};
use crate::extract::Extractor;
use crate::{Fact, Scope};

/// It will still hold, and matter, later.
const DURABLE: &str = "It is very likely that this statement will still be true and worth knowing a month from \
    now: it records a decision and its reason, why something happened, a rule or constraint that must hold, how a \
    problem was fixed, or how something is done or works. It is NOT merely a status that was true only when \
    written, such as a pull request being open, merged or stacked, a check running or passing, a commit hash, \
    something not yet pushed or deployed, a count of tests, a disk or budget figure, or a plan for the next step.";
/// It is theirs, not something anyone could look up.
const OWN: &str = "This statement is about the person's own work: their code, systems, repositories, tools, \
    team, products, customers or projects, or a preference or decision of theirs. It is NOT general knowledge \
    about an outside company, a public figure, a market, or a published paper that anyone could look up.";
/// It tells what is private.
const PRIVATE: &str = "This statement reveals private money or ownership matters of a named person or company \
    (salary or pay, equity or ownership shares, a cap table), or health, or a credential.";
/// A note about a repeat spares a later session real work.
const SPARES: &str = "This note would spare a later work session real effort: it states something about the \
    person's own code, systems or procedures that is not obvious and will still hold after the next edit. It is \
    NOT about the assistant's own tools (a task list, a plan update, a status call), and not a restating of what \
    a tool printed.";

/// [`DURABLE`] at least this likely, to keep a fact.
const DURABLE_AT: f64 = 0.5;
/// [`OWN`] at least this likely.
const OWN_AT: f64 = 0.3;
/// [`PRIVATE`] this likely or more drops it.
const PRIVATE_AT: f64 = 0.85;
/// [`SPARES`] at least this likely, to keep a note.
const SPARES_AT: f64 = 0.5;

/// What the model is told it is reading.
const STATE: &str = "Statements an AI coding agent wrote down from one of a person's past work sessions. Each is \
    being considered for that person's long-term memory, to be shown to them and recalled in later sessions.";

/// What judges: the decisions model on extraction's route, else the chat model extraction runs on.
enum Judge {
    Decisions(Decider),
    Chat(Extractor),
}

/// Whether judging is on (`AMPUP_MEMORY_EXTRACT_JUDGE` isn't off).
fn judging() -> bool {
    !std::env::var("AMPUP_MEMORY_EXTRACT_JUDGE").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        )
    })
}

/// The decisions model that judges, if there is one and judging isn't off.
fn decider() -> Option<Decider> {
    if !judging() {
        return None;
    }
    match Decider::on_extraction_route() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("extract: no decisions model to judge a session's facts ({e:#}): all kept");
            None
        }
    }
}

/// What judges a session's facts read by `ex`: its route's decisions model, else `ex` itself where the one switch
/// chose the model (`AMPUP_MEMORY_LLM`, or `llm.json`: [`crate::extract::llm::chosen`]) and nothing set
/// `AMPUP_MEMORY_DECIDE` (`off`, or naming a route, keeps its meaning: no decisions model, nothing judged). A
/// deployment that names its extraction route itself (`AMPUP_MEMORY_EXTRACT`) judges only with a decisions model.
fn judge(ex: &Extractor) -> Option<Judge> {
    if !judging() {
        return None;
    }
    match Decider::on_extraction_route() {
        Ok(Some(d)) => Some(Judge::Decisions(d)),
        Ok(None)
            if !crate::extract::llm::chosen()
                || std::env::var("AMPUP_MEMORY_DECIDE").is_ok_and(|v| !v.trim().is_empty()) =>
        {
            None
        }
        Ok(None) => Some(Judge::Chat(ex.unbatched())),
        Err(e) => {
            eprintln!("extract: no decisions model to judge a session's facts ({e:#}): all kept");
            None
        }
    }
}

/// A fact as one line: what it is about, then what it says.
fn line(f: &Fact) -> String {
    let about = f
        .entity
        .split_once(':')
        .map_or(f.entity.as_str(), |(_, n)| n);
    format!(
        "{}: {}",
        about.replace('_', " "),
        f.value.replace('\n', " ")
    )
}

/// Why a fact isn't kept.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Why {
    /// True only when written.
    Status,
    /// Anyone could look it up.
    LookedUp,
    Private,
}

/// The decisions model's verdict on each of `facts` (none: kept), or why it couldn't be asked.
async fn decided(d: &Decider, facts: &[Fact]) -> anyhow::Result<Vec<Option<Why>>> {
    let questions = facts
        .iter()
        .enumerate()
        .flat_map(|(i, f)| {
            let said = line(f);
            [("d", DURABLE), ("o", OWN), ("p", PRIVATE)].map(|(k, q)| {
                (
                    format!("{k}{i}"),
                    Question::Likely(format!("{q} The statement: {said}")),
                )
            })
        })
        .collect();
    let answers = d.decide(&json!(STATE), questions).await?;
    let likely = |k: &str, i: usize| answers.get(&format!("{k}{i}")).map(|a| a.likely());
    Ok((0..facts.len())
        .map(|i| {
            // A question it didn't answer says nothing against the fact.
            if likely("p", i).is_some_and(|p| p >= PRIVATE_AT) {
                Some(Why::Private)
            } else if likely("o", i).is_some_and(|p| p < OWN_AT) {
                Some(Why::LookedUp)
            } else if likely("d", i).is_some_and(|p| p < DURABLE_AT) {
                Some(Why::Status)
            } else {
                None
            }
        })
        .collect())
}

/// Facts a chat model judges in one call: a line each, so a round's records fit one short prompt.
const CHAT_FACTS: usize = 80;

/// The three questions as a chat model is asked them: one letter a statement.
const CHAT_ASK: &str = "Answer for each numbered statement with one letter:\n\
    K: worth keeping. It will very likely still be true and worth knowing a month from now (a decision and its \
    reason, why something happened, a rule or constraint that must hold, how a problem was fixed, how something \
    is done or works), and it is about the person's own work: their code, systems, repositories, tools, team, \
    products, customers or projects, or a preference or decision of theirs.\n\
    S: a status true only when written: a pull request open, merged or stacked, a check running or passing, a \
    commit hash, something not yet pushed or deployed, a count of tests, a disk or budget figure, a plan for the \
    next step.\n\
    L: general knowledge about an outside company, a public figure, a market or a published paper, which anyone \
    could look up.\n\
    P: it reveals private money or ownership matters of a named person or company (salary or pay, equity or \
    ownership shares, a cap table), or health, or a credential.\n\
    Answer with one line a statement, its number and its letter (\"1 K\"), and nothing else.";

/// A chat model's letters, by statement number (from 1): lines such as `3 S`, `3. S` or `3: s`. A line it didn't
/// answer, or answered with anything else, is no verdict.
fn letters(reply: &str, n: usize) -> Vec<Option<Why>> {
    let mut out = vec![None; n];
    for l in reply.lines() {
        let l = l.trim().trim_start_matches(['-', '*']).trim();
        let digits: String = l.chars().take_while(char::is_ascii_digit).collect();
        let Some(i) = digits.parse::<usize>().ok().filter(|i| (1..=n).contains(i)) else {
            continue;
        };
        let rest = l[digits.len()..].trim_start_matches(|c: char| !c.is_ascii_alphabetic());
        let mut word = rest.chars().take_while(char::is_ascii_alphabetic);
        let (Some(c), None) = (word.next(), word.next()) else {
            continue;
        };
        out[i - 1] = match c.to_ascii_uppercase() {
            'S' => Some(Why::Status),
            'L' => Some(Why::LookedUp),
            'P' => Some(Why::Private),
            _ => None,
        };
    }
    out
}

/// The chat model's verdict on each of `facts`, [`CHAT_FACTS`] a call; a call that fails or is cut off keeps its
/// facts, and says so.
async fn chatted(ex: &Extractor, facts: &[Fact]) -> Vec<Option<Why>> {
    let mut out = Vec::with_capacity(facts.len());
    for part in facts.chunks(CHAT_FACTS) {
        let listed: String = part
            .iter()
            .enumerate()
            .map(|(i, f)| format!("{}. {}\n", i + 1, line(f)))
            .collect();
        let prompt = format!("{STATE}\n\n{CHAT_ASK}\n\n{listed}");
        // A line a statement is a few tokens; the rest is room for a model that thinks before it answers.
        let max_tokens = 2_000 + 10 * part.len() as u32;
        match ex.complete_whole(&prompt, max_tokens).await {
            Ok((reply, true)) => out.extend(letters(&reply, part.len())),
            Ok((_, false)) => {
                eprintln!(
                    "extract: {} cut off its judgement of {} facts: all kept",
                    ex.model(),
                    part.len()
                );
                out.extend(vec![None; part.len()]);
            }
            Err(e) => {
                eprintln!(
                    "extract: {} couldn't judge {} facts ({e:#}): all kept",
                    ex.model(),
                    part.len()
                );
                out.extend(vec![None; part.len()]);
            }
        }
    }
    out
}

/// Of each session record's facts (`read`: its episode id and the facts it gave, read by `ex` in one round of
/// extraction in `scope`), those worth keeping. All of them where nothing judges, or the judge couldn't be asked.
/// The decisions model is asked once a record, as it always was; a chat model once for every record's facts.
pub async fn keeping_round(
    ex: &Extractor,
    scope: &Scope,
    read: Vec<(String, Vec<Fact>)>,
) -> Vec<Vec<Fact>> {
    if read.iter().all(|(_, f)| f.is_empty()) {
        return read.into_iter().map(|(_, f)| f).collect();
    }
    let Some(judge) = judge(ex) else {
        return read.into_iter().map(|(_, f)| f).collect();
    };
    let verdicts: Vec<Vec<Option<Why>>> = match &judge {
        // As many records at once as extraction reads ([`crate::extract::PARALLEL`]), as when each was judged
        // beside its own read: a bulk index doesn't send the whole round at once.
        Judge::Decisions(d) => {
            use futures::StreamExt;
            let asks: Vec<_> = read
                .iter()
                .map(|(episode, facts)| async move {
                    if facts.is_empty() {
                        return vec![];
                    }
                    decided(d, facts).await.unwrap_or_else(|e| {
                        eprintln!(
                            "extract {episode}: the decisions model couldn't judge its facts ({e:#}): all kept"
                        );
                        vec![None; facts.len()]
                    })
                })
                .collect();
            futures::stream::iter(asks)
                .buffered(*crate::extract::PARALLEL)
                .collect()
                .await
        }
        Judge::Chat(ex) => {
            let all: Vec<Fact> = read.iter().flat_map(|(_, f)| f.iter().cloned()).collect();
            let ids: Vec<&str> = read.iter().map(|(e, _)| e.as_str()).collect();
            let log = crate::extract::train_log::Ctx::new(
                "extract_judge",
                scope,
                json!({"episodes": ids}),
            );
            let mut flat = log.run(chatted(ex, &all)).await.into_iter();
            read.iter()
                .map(|(_, f)| flat.by_ref().take(f.len()).collect())
                .collect()
        }
    };
    read.into_iter()
        .zip(verdicts)
        .map(|((episode, facts), verdict)| {
            let total = facts.len();
            let (mut status, mut looked_up, mut private) = (0, 0, 0);
            let kept: Vec<Fact> = facts
                .into_iter()
                .zip(verdict.into_iter().chain(std::iter::repeat(None)))
                .filter_map(|(f, why)| {
                    match why {
                        None => return Some(f),
                        Some(Why::Status) => status += 1,
                        Some(Why::LookedUp) => looked_up += 1,
                        Some(Why::Private) => private += 1,
                    }
                    None
                })
                .collect();
            if kept.len() < total {
                eprintln!(
                    "extract {episode}: kept {} of {total} facts of this session's record as worth keeping ({status} \
                     true only when written, {looked_up} looked up, {private} private)",
                    kept.len(),
                );
            }
            kept
        })
        .collect()
}

/// Which of `notes` (each a title and its text) written for what sessions repeated are worth showing: all of
/// them where there is no decisions model, or it couldn't be asked.
pub async fn notes_worth(notes: &[(String, String)]) -> Vec<bool> {
    let all = vec![true; notes.len()];
    if notes.is_empty() {
        return all;
    }
    let Some(d) = decider() else {
        return all;
    };
    let questions = notes
        .iter()
        .enumerate()
        .map(|(i, (title, text))| {
            (
                format!("n{i}"),
                Question::Likely(format!(
                    "{SPARES} The note: {title}. {}",
                    text.replace('\n', " ")
                )),
            )
        })
        .collect();
    match d.decide(&json!(STATE), questions).await {
        Ok(a) => (0..notes.len())
            .map(|i| {
                a.get(&format!("n{i}"))
                    .is_none_or(|a| a.likely() >= SPARES_AT)
            })
            .collect(),
        Err(e) => {
            eprintln!("index notes: the decisions model couldn't judge them ({e:#}): all kept");
            all
        }
    }
}

/// What the decisions model is asked of a lesson learned from one person's corrections.
const GENERAL: &str = "Most software teams would want their AI coding agents to follow this practice: it is a way of \
    working (how to check work, when to ask, what never to do, how to report), not one person's taste in wording, \
    and not a fact about one task, repository or tool's setup.";
/// [`GENERAL`] at least this likely, to show a lesson as one other teams could use.
const GENERAL_AT: f64 = 0.5;
const LESSONS: &str = "Lessons an AI coding agent drew from one person's corrections in their past work sessions, \
    each being considered for showing as advice other teams' agents could use too.";

/// Which of `lessons` (each a title and what to do) other teams would want too: all of them where there is no
/// decisions model, or it couldn't be asked.
pub async fn advice_general(lessons: &[(String, String)]) -> Vec<bool> {
    let all = vec![true; lessons.len()];
    if lessons.is_empty() {
        return all;
    }
    let Some(d) = decider() else {
        return all;
    };
    let questions = lessons
        .iter()
        .enumerate()
        .map(|(i, (title, what))| {
            (
                format!("l{i}"),
                Question::Likely(format!(
                    "{GENERAL} The lesson: {title}. {}",
                    what.replace('\n', " ")
                )),
            )
        })
        .collect();
    match d.decide(&json!(LESSONS), questions).await {
        Ok(a) => (0..lessons.len())
            .map(|i| {
                a.get(&format!("l{i}"))
                    .is_none_or(|a| a.likely() >= GENERAL_AT)
            })
            .collect(),
        Err(e) => {
            eprintln!(
                "index feedback: the decisions model couldn't judge the lessons ({e:#}): all kept"
            );
            all
        }
    }
}

/// What the facts check asks of each candidate fact a Memory Replay took from a costly call's answer.
const FACTUAL: &str = "An agent paid for a tool call to answer the question. Should the candidate be stored as a fact \
a teammate's agent can reuse next week instead of calling again? Judge the candidate itself, not the question.\n\n\
Good facts (fact):\n\
- \"Pod has a 12 GiB memory limit\" (a configured limit)\n\
- \"Server returns 502 when the notes model writes nothing\" (how the system behaves)\n\
- \"Session judge skips sessions tagged as a program's\" (a rule)\n\
- \"The worker retries failed tasks at the next hourly cycle\" (a schedule)\n\
- \"The outdated-SDK alert fires when outdated versions handle at least 20% of traffic\" (a threshold)\n\
- \"Edits fail to save: the ORM cannot resolve the foreign key to the avatar table\" (a standing failure's cause)\n\
- \"The MCP server logs each auth attempt with a has_header flag and a redacted token prefix\" (behaviour)\n\
- \"Staging monitors page through the on-call notifier\" (routing)\n\
- \"lookup_by_email scans every org; the code marks it TODO: make this faster\" (a limitation the \
code admits)\n\
- \"Prod logs are kept for 21 days\" (a retention setting)\n\n\
Not facts:\n\
- \"p95 latency was 420 ms\", \"3 pods are running\", \"the deploy finished at 14:02\", \"prod logs only reach back to Nov 12\" (transient: a date \
that moves with time)\n\
- \"The agent grepped for the markers\", \"agent rolled back the monitor\" (action)\n\
- \"GMAIL_FETCH_EMAILS fetches Gmail emails with a search query\", \"SLACK_SEARCH_MESSAGES searches Slack\" \
(low_value: a tool's name for its obvious job)\n\
- \"The doc says Q3 targets are 40 accounts\" (low_value: content the agent was handed)\n\
- \"The voice named Calm Narrator has id x8Kq2\", \"Coach avatar id av_93f1, default voice v_77\" (low_value: one \
record's ids, which a lookup by name returns)\n\
- \"PR 812's branch is feat/search-ui\" (transient: true of one PR only)\n\
- \"the plan's monthly credit allowance for the org\" (vague: names a setting without saying what it is)\n\
- \"The team channel's id was identified\" (vague: says it was found, not what it is)\n\
- \"The client has no fallback for a retired model\", \"Only cache hits are logged\" (vague: doesn't say which \
client or cache)\n\
- \"The questionnaires appear to live in the shared drive\" (hedged)\n\n\
If the candidate mixes a fact with the agent's action, judge the fact part.";
const FACTUAL_CHOICES: [(&str, &str); 6] = [
    (
        "fact",
        "A setting, limit, rule, mapping, routing, schema, default, how a system behaves, why something fails, or a \
         limitation the code admits (a TODO or FIXME), stated plainly: it stays true until someone changes it on purpose.",
    ),
    (
        "transient",
        "A measurement, a count, a current status, a one-off event, or what one run returned: it may differ next \
         time with nothing changed on purpose.",
    ),
    (
        "action",
        "It says what the agent did, tried or planned, not something about the system.",
    ),
    (
        "low_value",
        "True but not worth keeping: which tool or endpoint name does an obvious thing (the connector lists it \
         anyway), one record's ids a lookup by name returns, or text the agent was only handed (a document's or message's content).",
    ),
    (
        "vague",
        "It names a setting, rule or thing without saying what it is, its value or what it does, or doesn't say \
         which system, service or component it is about.",
    ),
    (
        "hedged",
        "Hedged or guessed: it appears, looks like, is likely or probably so.",
    ),
];
/// Candidates checked at once.
const FACTUAL_AT_ONCE: usize = 8;

/// For each candidate fact (the question its call answered, and the fact), whether it stays: the decisions model
/// keeps one only when it judges it a fact, over transient, the agent's action, low value, vague or hedged.
/// Each is asked on its own, the candidate as the whole state: asked forty to a state, the same candidates came back
/// judged differently run to run. With no decisions model, or where it fails, `None`: nothing was checked.
pub async fn facts_factual(facts: &[(String, String)]) -> Option<Vec<(bool, String, f64)>> {
    use futures::StreamExt;
    if facts.is_empty() {
        return Some(vec![]);
    }
    let d = decider()?;
    // Owned states, so the futures borrow nothing (a server's handler future must be Send for every lifetime).
    let states: Vec<serde_json::Value> = facts
        .iter()
        .map(|(question, fact)| json!(format!("Question: {question}\nCandidate fact: {fact}")))
        .collect();
    let asked = futures::stream::iter(states.into_iter().map(|state| {
        let d = d.clone();
        async move {
            let q = Question::Choice(FACTUAL.to_string(), FACTUAL_CHOICES.to_vec());
            d.decide(&state, vec![("v".to_string(), q)]).await
        }
    }))
    .buffered(FACTUAL_AT_ONCE)
    .collect::<Vec<_>>()
    .await;
    let mut out = vec![];
    for a in asked {
        match a {
            Ok(a) => out.push(match a.get("v") {
                Some(Answer::Choice {
                    choice,
                    probability,
                    ..
                }) => (
                    // Kept only when judged a fact: no probability bar, as the fact option's share spreads over
                    // five ways of not being one (a bar at 0.7 dropped 8 of 30 reviewed facts).
                    choice == "fact",
                    choice.clone(),
                    *probability,
                ),
                _ => (true, String::new(), 0.0),
            }),
            Err(e) => {
                eprintln!("index questions: the decisions model couldn't check the facts ({e:#})");
                return None;
            }
        }
    }
    Some(out)
}
