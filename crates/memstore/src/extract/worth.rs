//! Whether what extraction wrote down is worth keeping: a decisions model ([`crate::decide`]) reads each fact a
//! session's record or a repository's pull request, issue or commit gave, and each note written for something its
//! sessions repeated, and only what it judges worth a person's memory is kept.
//!
//! One question decides a fact, the same wherever it came from: is it a fact, or transient, the agent's own
//! action, not worth keeping, vague or a guess ([`FACT_CHOICES`])? It is kept only when the top pick is `fact`.
//! A second question drops what is private ([`PRIVATE`]). What each kind of episode is, and so what is transient
//! in it, is said per kind ([`Kind`]): a kind not listed there is not judged. What a person asked to keep (a note,
//! `remember_memory`) and what the engine writes itself are never judged.
//!
//! A session's record says a great deal that is true for an hour: a pull request is open, a check is running, a
//! commit isn't pushed. Read as facts they are a changelog nobody asked for. On 48 candidates a person reviewed one
//! by one (2026-12-06), this question matched 47 of their calls; the three likelihood questions it replaces (will
//! it hold a month, is it the person's own, is it private) matched 41, and dropped settings and limits as looked up
//! or as statuses. On 252 facts from 19 sessions it kept 89 where those kept 107, the same verdicts on a second run,
//! keeping the team's decisions and dropping more of what a session did. Told that customers' requirements, people's
//! roles and the timing a team plans around are facts too (2026-12-06), it kept 97 of the 252, again the same on a
//! second run, and 44 of the 48 reviewed calls: three settings the person had called vague were kept.
//! Told that the steps of a job done again are a fact, and a value set once or a pull request's title, repository
//! or merge date are not (2026-12-06), it kept 96 of the 252 and 44 of the 48, the same on a second run.
//!
//! The model only judges; nothing is rewritten. It is the decisions model on the route extraction takes
//! ([`crate::decide::Decider::on_extraction_route`]), OpenAI's or OpenRouter's. Where that route has none (a Gemini
//! key, Ollama, Anthropic, the Claude Code or Codex CLI, a command line, a server of its own), the person chose the
//! model with the one switch ([`crate::extract::llm`]) and nothing set `AMPUP_MEMORY_DECIDE`, the chat model
//! extraction runs on is asked the same question instead: once for every record a round of extraction read, their
//! facts together in short prompts ([`CHAT_FACTS`] a call), each answered with a letter. When the judge fails, or
//! its reply is cut off, everything is kept as before: a fact is never lost to a judge that couldn't be asked.
//! `AMPUP_MEMORY_EXTRACT_JUDGE=off` turns it off.

use memstore_core::genai_trace::{Prompt, with_prompt};
use serde_json::json;

use crate::decide::{Answer, Decider, Question};
use crate::extract::Extractor;
use crate::{Fact, Scope};

/// What a fact is, and the five ways of not being one: the choice every fact is judged by.
pub const FACT_CHOICES: [(&str, &str); 6] = [
    (
        "fact",
        "A setting, limit, rule, mapping, routing, schema, default, how a system or tool behaves, why something \
         fails, a limitation the code admits (a TODO or FIXME), a decision or convention the team holds to and its \
         reason, how a feature is decided to work even before it is built, or the steps of a job done again (rotating a key, a deploy, a restore). Beyond code too: what a customer or \
         partner requires or was promised, who holds which role, terms or prices agreed, and the timing the team \
         plans around (a renewal month, a buying season). Stated plainly: it stays true until someone changes it \
         on purpose.",
    ),
    (
        "transient",
        "A measurement, a count, a current status (a pull request open or merged, a check passing, a branch \
         rebased), a one-off event, or what one run returned: it may differ next time with nothing changed on \
         purpose. Also a change told only as what was done, saying nothing of how the system now behaves (a value \
         set or a secret added once), and a pull request's title, repository or merge date.",
    ),
    (
        "action",
        "It says what the agent or person did, tried or plans to do next (a task, a step, a to-do, what the work \
         waits on before it goes on, what to check or verify next), not something about the system, the work or \
         the people in it. A next step from a session is its own plan. The steps of a job done again are a \
         procedure: a fact.",
    ),
    (
        "low_value",
        "True but not worth keeping: which tool or endpoint name does an obvious thing, one record's ids a lookup by \
         name returns, text that was only handed over (a document's or message's content), or general knowledge \
         about an outside product, company or market that anyone could look up, unless it is a limit or \
         behaviour the team's own systems run into.",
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

/// Examples of each choice.
const FACT_EXAMPLES: &str = "Good facts (fact):\n\
- \"Pod has a 12 GiB memory limit\" (a configured limit)\n\
- \"Server returns 502 when the notes model writes nothing\" (how the system behaves)\n\
- \"Session judge skips sessions tagged as a program's\" (a rule)\n\
- \"The worker retries failed tasks at the next hourly cycle\" (a schedule)\n\
- \"The outdated-SDK alert fires when outdated versions handle at least 20% of traffic\" (a threshold)\n\
- \"Edits fail to save: the ORM cannot resolve the foreign key to the avatar table\" (a standing failure's cause)\n\
- \"Staging monitors page through the on-call notifier\" (routing)\n\
- \"lookup_by_email scans every org; the code marks it TODO: make this faster\" (a limitation the code admits)\n\
- \"Prod logs are kept for 21 days\" (a retention setting)\n\
- \"The voice provider accepts a turn timeout of -1 or 1 to 300 seconds\" (a limit our system runs into)\n\
- \"Campus outreach offers a free pilot before the placement drive, not a demo booking\" (a decision the team \
holds to)\n\
- \"Pull requests are opened by the agent and merged by a person\" (a convention)\n\
- \"Northwind requires a signed security questionnaire before its trial starts\" (a customer's requirement)\n\
- \"Dana Ortiz runs procurement at Northwind\" (a role)\n\
- \"Retail customers renew in January, so renewal outreach starts in October\" (timing the team plans around)\n\
- \"The exporter will write one CSV per table, keeping column order\" (how a feature is decided to work)\n\
- \"To rotate the API key on the host: remove the env var, add the new one, then redeploy\" (a procedure)\n\n\
Not facts:\n\
- \"p95 latency was 420 ms\", \"3 pods are running\", \"the deploy finished at 14:02\", \"prod logs only reach back \
to Nov 12\" (transient)\n\
- \"PR 812 was merged after CI passed\", \"the branch was rebased onto main\", \"two lint errors were pre-existing\" \
(transient: a status or one run)\n\
- \"PR 640 moved the cache to Redis\" (transient: a change, told as what was done)\n\
- \"A new API key was added to the production environment\" (transient: a value set once)\n\
- \"PR 812 is titled Add search\", \"PR 812 merged on 2026-12-07\" (transient: a pull request's title and \
date)\n\
- \"The agent grepped for the markers\", \"next: add the URL box and open a PR\" (action)\n\
- \"staging (next step): the memory limit change waits until a pod has run real deletes\", \"verify the new code \
on the dev host\" (action: the session's own plan)\n\
- \"Northwind's email asking for the questionnaire arrived this morning\" (transient: one event)\n\
- \"GMAIL_FETCH_EMAILS fetches Gmail emails with a search query\" (low_value: a tool's name for its obvious job)\n\
- \"The doc says Q3 targets are 40 accounts\" (low_value: content the agent was handed)\n\
- \"The voice named Calm Narrator has id x8Kq2\", \"PR 812's branch is feat/search-ui\" (low_value or transient: one \
record's ids)\n\
- \"The team channel's id was identified\" (vague: says something was found, not what it is)\n\
- \"The registrar sells domains at cost\" (low_value: general knowledge about an outside company)\n\
- \"The work was done in repository acme/api\" (vague: says where, nothing about it)\n\
- \"the plan's monthly credit allowance for the org\", \"The client has no fallback for a retired model\" (vague)\n\
- \"The questionnaires appear to live in the shared drive\" (hedged)\n\n\
If a statement mixes a fact with an action or a status, judge the fact part.";

/// It tells what is private.
const PRIVATE: &str = "This statement reveals private money or ownership matters of a named person or company \
    (salary or pay, equity or ownership shares, a cap table), or health. (Secrets are not judged here: they \
    are masked before text is stored.)";
/// [`PRIVATE`] this likely or more drops a fact.
const PRIVATE_AT: f64 = 0.85;

/// The kinds of episode whose facts are judged: each says what the statements are and where they came from, so
/// what is transient in it reads right. A kind of episode not here is not judged: calls, email, Slack, incidents and
/// chat histories each wait for a sample of their own (a deal's stage is state memory keeps and ends when it
/// changes, not a status to drop).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// A coding agent's session, from its record.
    Session,
    /// A pull request, issue or commit of the team's own repositories.
    Code,
}

impl Kind {
    /// The kind `source` is, if its facts are judged: a session's record (`record`), else by where it came from.
    /// What a person asked to keep is never judged.
    pub fn of(source: &str, record: bool) -> Option<Kind> {
        if record {
            return Some(Kind::Session);
        }
        // By the source's own prefix, as its episode type claims it: a note someone remembered starts with
        // `mcp:remember_memory:`, whatever it quotes, and is never judged.
        ["github:", "gitlab:", "git:", "linear:"]
            .iter()
            .any(|p| source.starts_with(p))
            .then_some(Kind::Code)
    }

    /// What the model is told it is reading.
    fn state(self) -> &'static str {
        match self {
            Kind::Session => {
                "A statement an AI coding agent wrote down from one of a person's past work sessions, considered for \
                 the team's long-term memory, to be recalled in later sessions instead of found again. Most of what \
                 a session says is about its own progress: what it found, counted, ran, opened, proposed or was \
                 asked to do. That is transient or action, not fact. Some statements come from what a connector's \
                 tool returned to the agent (a call's transcript, a CRM record, a document): what such a source \
                 records that stays true until someone changes it (who attended a call and what came up on it, a \
                 deal's buyer, a policy's limit) is fact about that record, not text that was only handed over."
            }
            Kind::Code => {
                "A statement written down from a pull request, issue or commit in the team's own repositories, \
                 considered for the team's long-term memory, to be recalled in later work instead of found again. \
                 That a pull request is open, merged or reviewed, or that an issue was filed, is transient; how the \
                 code now behaves and why is fact."
            }
        }
    }
}

/// The question every fact is asked.
fn question(kind: Kind) -> String {
    format!(
        "{} Should it be kept as a fact a teammate's agent can rely on next month? Judge the statement itself.\n\n\
         {FACT_EXAMPLES}",
        kind.state()
    )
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
            eprintln!("extract: no decisions model to judge facts ({e:#}): all kept");
            None
        }
    }
}

/// What judges facts read by `ex`: its route's decisions model, else `ex` itself where the one switch chose the
/// model (`AMPUP_MEMORY_LLM`, or `llm.json`: [`crate::extract::llm::chosen`]) and nothing set `AMPUP_MEMORY_DECIDE`
/// (`off`, or naming a route, keeps its meaning: no decisions model, nothing judged). A deployment that names its
/// extraction route itself (`AMPUP_MEMORY_EXTRACT`) judges only with a decisions model.
enum Judge {
    Decisions(Decider),
    Chat(Extractor),
}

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
            eprintln!("extract: no decisions model to judge facts ({e:#}): all kept");
            None
        }
    }
}

/// A fact as one line: what it is about and what it was written down as (`next step`), then what it says. The
/// predicate is what tells a plan from a rule: "The 8Gi change waits for a pod to run real deletes" written as a
/// next step is the session's own plan.
fn line(f: &Fact) -> String {
    let about = f
        .entity
        .split_once(':')
        .map_or(f.entity.as_str(), |(_, n)| n);
    format!(
        "{} ({}): {}",
        about.replace('_', " "),
        f.predicate.replace('_', " "),
        f.value.replace('\n', " ")
    )
}

/// Why a fact isn't kept: the choice it was judged (not `fact`), or `private`. None: kept.
type Why = Option<String>;

/// Facts the decisions model is asked about at once: each its own request, as asked forty to a state the same
/// candidates came back judged differently run to run.
const AT_ONCE: usize = 8;

/// The decisions model's verdict on one statement, or why it couldn't be asked.
async fn decided_one(d: &Decider, kind: Kind, said: String) -> anyhow::Result<Why> {
    let questions = vec![
        (
            "v".to_string(),
            Question::Choice(question(kind), crate::decide::options(&FACT_CHOICES)),
        ),
        (
            "p".to_string(),
            Question::Likely(format!("{PRIVATE} The statement: {said}")),
        ),
    ];
    // Its span says what became of the statement, so a reader of the trace sees the verdict this code reached. The
    // privacy question is PRIVATE and the statement: its fixed text is PRIVATE.
    let template = Prompt::of("decide.worth_fact", &[&question(kind), PRIVATE]);
    let a = with_prompt(
        template,
        d.decide_noting(&json!(format!("Statement: {said}")), questions, &|a| {
            use memstore_core::genai_trace::{JUDGE_CONFIDENCE, JUDGE_OUTCOME, JUDGE_REASON};
            let mut said = match verdict(a) {
                None => vec![(JUDGE_OUTCOME, json!("kept"))],
                Some(why) => vec![
                    (JUDGE_OUTCOME, json!("dropped")),
                    (JUDGE_REASON, json!(why)),
                ],
            };
            // How sure it was of the verdict's choice (a review queue's and a scoring rule's `confidence_under`).
            if let Some(Answer::Choice { confidence, .. }) = a.get("v") {
                said.push((
                    JUDGE_CONFIDENCE,
                    json!((confidence * 1000.0).round() / 1000.0),
                ));
            }
            said
        }),
    )
    .await?;
    Ok(verdict(&a))
}

/// What the decisions model's answers say of a statement: why it is dropped, or nothing against it.
fn verdict(a: &std::collections::HashMap<String, Answer>) -> Why {
    // A question it didn't answer says nothing against the fact.
    if a.get("p").is_some_and(|p| p.likely() >= PRIVATE_AT) {
        return Some("private".into());
    }
    match a.get("v") {
        Some(Answer::Choice { choice, .. }) if choice != "fact" => Some(choice.clone()),
        _ => None,
    }
}

/// Facts a chat model judges in one call: a line each, so a round's records fit one short prompt.
const CHAT_FACTS: usize = 80;

/// The choice as a chat model is asked it: one letter a statement.
fn chat_ask() -> String {
    let letters: String = FACT_CHOICES
        .iter()
        .map(|(name, says)| format!("{}: {name}. {says}\n", chat_letter(name)))
        .collect();
    format!(
        "Answer for each numbered statement with one letter:\n{letters}P: private. {PRIVATE}\n\n{FACT_EXAMPLES}\n\n\
         Answer with one line a statement, its number and its letter (\"1 F\"), and nothing else."
    )
}

/// The letter a choice is answered with.
fn chat_letter(choice: &str) -> char {
    match choice {
        "low_value" => 'L',
        c => c.chars().next().unwrap_or('F').to_ascii_uppercase(),
    }
}

/// A chat model's letters, by statement number (from 1): lines such as `3 T`, `3. T` or `3: t`. A line it didn't
/// answer, or answered with anything else, is no verdict.
fn letters(reply: &str, n: usize) -> Vec<Why> {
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
        let c = c.to_ascii_uppercase();
        out[i - 1] = if c == 'P' {
            Some("private".into())
        } else {
            FACT_CHOICES
                .iter()
                .find(|(name, _)| chat_letter(name) == c && *name != "fact")
                .map(|(name, _)| name.to_string())
        };
    }
    out
}

/// The chat model's verdict on each of `facts`, [`CHAT_FACTS`] a call; a call that fails or is cut off keeps its
/// facts, and says so.
async fn chatted(ex: &Extractor, facts: &[(Kind, String)]) -> Vec<Why> {
    let mut out = Vec::with_capacity(facts.len());
    for part in facts.chunks(CHAT_FACTS) {
        let listed: String = part
            .iter()
            .enumerate()
            // One line each: a statement's own line breaks can't start another's numbered line.
            .map(|(i, (kind, said))| {
                let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
                format!("{}. ({}) {said}\n", i + 1, kind_label(*kind))
            })
            .collect();
        let ask = chat_ask();
        let (template, prompt) = memstore_core::prompt!(
            "worth.facts",
            [&ask],
            "Statements written down for a team's long-term memory, each marked with where it came from: (session) \
             an AI coding agent's work session, (code) a pull request, issue or commit of the team's repositories.\n\n\
             {ask}\n\n{listed}"
        );
        // A line a statement is a few tokens; the rest is room for a model that thinks before it answers.
        let max_tokens = 2_000 + 10 * part.len() as u32;
        match with_prompt(template, ex.complete_whole(&prompt, max_tokens)).await {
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

/// The conversation every episode of `read` that gave a fact was read in (`of`, one each), where it is the same
/// for all of them.
fn one_conversation(read: &[(String, Kind, Vec<Fact>)], of: &[String]) -> Option<String> {
    let mut said = read
        .iter()
        .zip(of)
        .filter(|((_, _, facts), _)| !facts.is_empty())
        .map(|(_, c)| c);
    let first = said.next()?;
    said.all(|c| c == first).then(|| first.clone())
}

fn kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Session => "session",
        Kind::Code => "code",
    }
}

/// Of each episode's facts (`read`: its episode id, its kind and the facts it gave, read by `ex` in one round of
/// extraction in `scope`), those worth keeping. All of them where nothing judges, or the judge couldn't be asked.
/// `of` is the conversation each episode's extraction was traced in ([`super::train_log::conversation`]).
pub async fn keeping_round(
    ex: &Extractor,
    scope: &Scope,
    read: Vec<(String, Kind, Vec<Fact>)>,
    of: Vec<String>,
) -> Vec<Vec<Fact>> {
    if read.iter().all(|(_, _, f)| f.is_empty()) {
        return read.into_iter().map(|(_, _, f)| f).collect();
    }
    let Some(judge) = judge(ex) else {
        return read.into_iter().map(|(_, _, f)| f).collect();
    };
    let verdicts: Vec<Vec<Why>> = match &judge {
        // A trace of its own, of independent judge calls: a statement each ([`memstore_core::genai_trace`]). In
        // the conversation of the records it judges, where they are all of one (a session's record, or one
        // record alone); a round over several names none.
        Judge::Decisions(d) => memstore_core::genai_trace::within_kind(
            "fact_check",
            memstore_core::genai_trace::KIND_JUDGE,
            one_conversation(&read, &of).as_deref(),
            async {
            use futures::StreamExt;
            // Caused by each extraction whose statements it judges: its root links to their traces.
            for (episode, _, facts) in &read {
                if !facts.is_empty() {
                    memstore_core::genai_trace::caused_by(&format!("extract:{episode}"));
                }
            }
            let mut out: Vec<Vec<Why>> = vec![];
            for (episode, kind, facts) in &read {
                // Owned, so the futures borrow nothing (a server's background future must be Send for every
                // lifetime).
                let asks: Vec<_> = facts
                    .iter()
                    .map(|f| {
                        let (d, kind, said) = (d.clone(), *kind, line(f));
                        async move { decided_one(&d, kind, said).await }
                    })
                    .collect();
                let asked: Vec<anyhow::Result<Why>> = futures::stream::iter(asks)
                    .buffered(AT_ONCE)
                    .collect()
                    .await;
                // A fact it couldn't judge is kept; the episode's other verdicts stand.
                let failed = asked.iter().filter(|a| a.is_err()).count();
                if let Some(Err(e)) = asked.iter().find(|a| a.is_err()) {
                    eprintln!(
                        "extract {episode}: the decisions model couldn't judge {failed} of its facts ({e:#}): kept"
                    );
                }
                out.push(asked.into_iter().map(|a| a.unwrap_or(None)).collect());
            }
            // What a list of traces says of it: the records judged, and how many statements were kept and dropped.
            let dropped = out.iter().flatten().filter(|w| w.is_some()).count();
            let judged = out.iter().map(Vec::len).sum::<usize>();
            memstore_core::genai_trace::note("ampup.trace.records", out.iter().filter(|o| !o.is_empty()).count());
            memstore_core::genai_trace::note("ampup.trace.kept", judged - dropped);
            memstore_core::genai_trace::note("ampup.trace.dropped", dropped);
            out
            },
        )
        .await,
        Judge::Chat(ex) => {
            let all: Vec<(Kind, String)> = read
                .iter()
                .flat_map(|(_, kind, f)| f.iter().map(|f| (*kind, line(f))))
                .collect();
            let ids: Vec<&str> = read.iter().map(|(e, _, _)| e.as_str()).collect();
            let log = crate::extract::train_log::Ctx::new(
                "extract_judge",
                scope,
                json!({"episodes": ids}),
            );
            let mut flat = log.run(chatted(ex, &all)).await.into_iter();
            read.iter()
                .map(|(_, _, f)| flat.by_ref().take(f.len()).collect())
                .collect()
        }
    };
    read.into_iter()
        .zip(verdicts)
        .map(|((episode, kind, facts), verdict)| {
            let total = facts.len();
            let mut dropped: std::collections::BTreeMap<String, usize> = Default::default();
            let kept: Vec<Fact> = facts
                .into_iter()
                .zip(verdict.into_iter().chain(std::iter::repeat(None)))
                .filter_map(|(f, why)| match why {
                    None => Some(f),
                    Some(w) => {
                        *dropped.entry(w).or_default() += 1;
                        None
                    }
                })
                .collect();
            let why: Vec<String> = dropped.iter().map(|(w, n)| format!("{n} {w}")).collect();
            eprintln!(
                "extract {episode} ({}): kept {} of {total} facts as worth keeping ({})",
                kind_label(kind),
                kept.len(),
                if why.is_empty() {
                    "none dropped".into()
                } else {
                    why.join(", ")
                }
            );
            kept
        })
        .collect()
}

/// A note about a repeat spares a later session real work.
const SPARES: &str = "This note would spare a later work session real effort: it states something about the \
    person's own code, systems or procedures that is not obvious and will still hold after the next edit. It is \
    NOT about the assistant's own tools (a task list, a plan update, a status call), and not a restating of what \
    a tool printed.";
/// [`SPARES`] at least this likely, to keep a note.
const SPARES_AT: f64 = 0.5;
/// What the model is told it is reading, for notes.
const STATE: &str = "Statements an AI coding agent wrote down from one of a person's past work sessions. Each is \
    being considered for that person's long-term memory, to be shown to them and recalled in later sessions.";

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
    // Each question is SPARES and a note: its fixed text is SPARES.
    let template = Prompt::of("decide.worth_notes", &[SPARES]);
    match with_prompt(template, d.decide(&json!(STATE), questions)).await {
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
    // Each question is GENERAL and a lesson: its fixed text is GENERAL.
    let template = Prompt::of("decide.worth_general", &[GENERAL]);
    match with_prompt(template, d.decide(&json!(LESSONS), questions)).await {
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

/// For each fact a Memory Replay took from a costly call's answer (the question the call answered, and the fact),
/// whether it stays and the choice it was judged: the same filter extraction keeps facts by ([`decided_one`]), as a
/// session's, so Replay shows what memory would keep. Each is asked on its own. With no decisions model, or where it
/// fails, `None`: nothing was checked.
pub async fn facts_factual(facts: &[(String, String)]) -> Option<Vec<(bool, String)>> {
    use futures::StreamExt;
    if facts.is_empty() {
        return Some(vec![]);
    }
    let d = decider()?;
    // Owned, so the futures borrow nothing (a server's handler future must be Send for every lifetime).
    let asks: Vec<_> = facts
        .iter()
        .map(|(_, fact)| {
            let (d, said) = (d.clone(), fact.replace('\n', " "));
            async move { decided_one(&d, Kind::Session, said).await }
        })
        .collect();
    let asked: Vec<anyhow::Result<Why>> = futures::stream::iter(asks)
        .buffered(AT_ONCE)
        .collect()
        .await;
    let mut out = vec![];
    for a in asked {
        match a {
            Ok(None) => out.push((true, "fact".to_string())),
            Ok(Some(why)) => out.push((false, why)),
            Err(e) => {
                eprintln!("index questions: the decisions model couldn't check the facts ({e:#})");
                return None;
            }
        }
    }
    Some(out)
}
