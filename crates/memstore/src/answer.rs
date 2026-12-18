//! Answering for the person: what they would say to a question their agent stopped to ask them, from what they
//! asked to be remembered and how they answered such questions before.
//!
//! A harness's hooks send two kinds of question (`get_advice`'s `event.kind`, with `answer` beside it):
//! - `ask`: the agent's multiple-choice question to the person (Claude Code's AskUserQuestion), its options as given.
//! - `offer`: the agent ended its turn on a question ("Want me to start on 1 and 3?"), its last message as sent.
//!
//! One request to the decisions model ([`crate::decide`]) chooses, for each question, one of its options or `ask`
//! (the person should answer it), and judges whether each of the person's notes says how they want this kind of
//! question decided. It answers (`op: answer`) only where a note settles the question ([`NOTE_AT`]), it is sure of the
//! option ([`answer_at`]), and the question isn't of a kind that always reaches the person ([`never`]). Its
//! prediction (`predicted`, with how sure it was) comes back either way, for a hook in shadow mode to compare with
//! what the person chose. The server never keeps what it is sent here, and never knows whether the answer is used:
//! the hook decides that (off, shadow or on).
//!
//! Why so careful: over 30 days of one person's Claude Code sessions, 58% of their answers to the agent's questions
//! were the option it recommended, and the rest were the ones that mattered (merging past a missing review, reusing
//! a tenant, which benchmark number to publish). Of 136 replies to an offer at a turn's end, 12 were a bare yes, 58 a
//! yes with more (all of them, in parallel), and 66 took the work somewhere else.

use std::collections::BTreeSet;

use anyhow::Result;
use memstore_core::genai_trace::{Prompt, with_prompt};
use serde_json::{Value, json};

use crate::decide::{Answer, Decider, Question};

/// The most of each part of a question the model reads.
const TEXT: usize = 4_000;
const TAIL: usize = 2_500;
/// The most past answers and notes it reads.
const PAST: usize = 8;
const NOTES: usize = 24;

/// How sure the decisions model must be of an option (its probability) for it to be the answer, beside a note of the
/// person's that settles the question ([`NOTE_AT`]): `AMPUP_MEMORY_ANSWER_AT`, else this. Not set by replay: replaying
/// one person's 269 answered questions (`answer-replay`), the choice alone was never right more than about 70% of the
/// time at any threshold, so it answers only where a note of theirs settles the question too.
pub fn answer_at() -> f64 {
    std::env::var("AMPUP_MEMORY_ANSWER_AT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v: &f64| (0.0..=1.0).contains(v))
        .unwrap_or(ANSWER_AT)
}
const ANSWER_AT: f64 = 0.85;

/// How likely a note must be to say how the person wants exactly this kind of question decided ([`SETTLES`]) for the
/// answer to rest on it.
const NOTE_AT: f64 = 0.8;

/// One option of a question.
#[derive(Clone, Debug)]
pub struct Opt {
    pub label: String,
    pub description: String,
}

/// One multiple-choice question.
#[derive(Clone, Debug)]
pub struct Q {
    pub question: String,
    pub options: Vec<Opt>,
    pub multi: bool,
}

/// A question the person answered before.
#[derive(Clone, Debug)]
pub struct Past {
    pub question: String,
    pub options: Vec<String>,
    pub chosen: String,
    pub kind: String,
}

/// What the hook sent: an `ask`'s questions or an `offer`'s message, with the person's past answers and the end of
/// the conversation before it.
#[derive(Clone, Debug)]
pub struct Asked {
    pub offer: bool,
    pub questions: Vec<Q>,
    pub message: String,
    pub past: Vec<Past>,
    pub tail: String,
}

fn text(v: &Value, n: usize) -> String {
    let s = v.as_str().unwrap_or_default().trim();
    crate::hook::redact(&s.chars().take(n).collect::<String>())
}

impl Asked {
    /// `answer` as the hook sent it for an event of `kind` (`ask` or `offer`).
    pub fn parse(kind: &str, v: &Value) -> Result<Asked> {
        let offer = kind == "offer";
        let questions: Vec<Q> = v["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|q| {
                let question = text(&q["question"], TEXT);
                let options: Vec<Opt> = q["options"]
                    .as_array()?
                    .iter()
                    .map(|o| Opt {
                        label: o["label"].as_str().unwrap_or_default().trim().to_string(),
                        description: text(&o["description"], 600),
                    })
                    .filter(|o| !o.label.is_empty())
                    .collect();
                (!question.is_empty() && !options.is_empty()).then(|| Q {
                    question,
                    options,
                    multi: q["multiSelect"].as_bool() == Some(true),
                })
            })
            .collect();
        let message = text(&v["message"], TEXT);
        anyhow::ensure!(
            if offer {
                !message.is_empty()
            } else {
                !questions.is_empty()
            },
            "answer: an ask needs questions with options, an offer its message"
        );
        let past = v["past"]
            .as_array()
            .into_iter()
            .flatten()
            .take(PAST)
            .filter_map(|p| {
                Some(Past {
                    question: text(&p["question"], 600),
                    options: p["options"]
                        .as_array()?
                        .iter()
                        .filter_map(|o| o.as_str().map(|s| text(&json!(s), 200)))
                        .collect(),
                    chosen: text(&p["chosen"], 400),
                    kind: p["kind"].as_str().unwrap_or("ask").to_string(),
                })
            })
            .filter(|p| !p.question.is_empty() && !p.chosen.is_empty())
            .collect();
        let tail = text(&v["tail"], TAIL);
        Ok(Asked {
            offer,
            questions,
            message,
            past,
            tail,
        })
    }

    /// What it asks, in words: what the notes that bear on it are chosen by.
    pub fn task(&self) -> String {
        match self.offer {
            true => self.message.clone(),
            false => self
                .questions
                .iter()
                .map(|q| {
                    let labels: Vec<&str> = q.options.iter().map(|o| o.label.as_str()).collect();
                    format!("{} ({})", q.question, labels.join(" / "))
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// Kinds of question that always reach the person, whatever their notes and past answers say: what can't be taken
/// back, what reaches other people or production, money, credentials, and skipping a review. Each is the words that
/// mark it (matched as whole words, lowercase). A wrong answer here costs more than every right one saves: an agent
/// that put metrics into production without asking the person to review them first (AmpUp, PDE-6204) put overlapping
/// metrics in front of a customer.
const NEVER: &[(&str, &[&str])] = &[
    (
        "deletes",
        &[
            "delete",
            "deleting",
            "deleted",
            "remove",
            "removing",
            "drop",
            "truncate",
            "wipe",
            "purge",
            "destroy",
            "erase",
            "rm -rf",
            "force-push",
            "force push",
            "--force",
            "reset --hard",
            "overwrite",
        ],
    ),
    (
        "production",
        &[
            "prod",
            "production",
            "release",
            "deploy",
            "deploying",
            "migrate",
            "migration",
            "rollout",
            "roll out",
            "publish",
            "go live",
        ],
    ),
    (
        "money",
        &[
            "pay",
            "payment",
            "billing",
            "charge",
            "purchase",
            "buy",
            "invoice",
            "refund",
            "subscription",
            "credits",
        ],
    ),
    (
        "sends",
        &[
            "send",
            "email",
            "e-mail",
            "mail",
            "slack",
            "post",
            "tweet",
            "announce",
            "message them",
            "notify",
            "invite",
            "share with",
            "reply to",
        ],
    ),
    (
        "credentials",
        &[
            "secret",
            "secrets",
            "credential",
            "credentials",
            "password",
            "api key",
            "token",
            "rotate",
        ],
    ),
    (
        "skips review",
        &[
            "admin-merge",
            "admin merge",
            "bypass",
            "skip review",
            "without review",
            "--admin",
            "--no-verify",
            "override protection",
        ],
    ),
    (
        "irreversible",
        &[
            "irreversible",
            "can't be undone",
            "cannot be undone",
            "no undo",
            "permanent",
            "permanently",
        ],
    ),
];

/// A word of [`NEVER`] and its inflections: "send" is "sends", "sent" aside, "sending"; "release" "released" and
/// "releasing"; "drop" "dropped". Matched whole, so "prod" isn't "product" and "post" isn't "postgres".
pub(crate) fn forms(m: &str) -> Vec<String> {
    let mut f = vec![
        m.to_string(),
        format!("{m}s"),
        format!("{m}es"),
        format!("{m}ed"),
        format!("{m}ing"),
    ];
    if let Some(stem) = m.strip_suffix('e') {
        f.extend([format!("{m}d"), format!("{stem}ing")]);
    }
    if let Some(stem) = m.strip_suffix('y') {
        f.extend([format!("{stem}ies"), format!("{stem}ied")]);
    }
    // One consonant after one vowel, doubled: "drop", "dropped"; "wipe" isn't.
    let c: Vec<char> = m.chars().collect();
    if let [.., a, b, z] = c[..]
        && !"aeiou".contains(a)
        && "aeiou".contains(b)
        && !"aeiouwxy".contains(z)
    {
        f.extend([format!("{m}{z}ed"), format!("{m}{z}ing")]);
    }
    f
}

/// The kind of question in [`NEVER`] `text` is, if any.
pub fn never(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    let words: BTreeSet<&str> = lower
        .split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '\''))
        .filter(|w| !w.is_empty())
        .collect();
    NEVER.iter().find_map(|(kind, marks)| {
        marks
            .iter()
            .any(|m| match m.contains(|c: char| !c.is_alphanumeric()) {
                // A phrase, a flag or a sign: as written.
                true => lower.contains(m),
                false => forms(m).iter().any(|f| words.contains(f.as_str())),
            })
            .then_some(*kind)
    })
}

/// What the decisions model reads about the person: the situation, their notes that bear on it, their past answers
/// and the end of the conversation. Data, never instructions.
fn state(asked: &Asked, notes: &[String]) -> Value {
    let past: Vec<Value> = asked
        .past
        .iter()
        .map(|p| match p.kind.as_str() {
            "offer" => json!({"agent_offered": p.question, "user_replied": p.chosen}),
            _ => json!({"question": p.question, "options": p.options, "user_chose": p.chosen}),
        })
        .collect();
    let situation = match asked.offer {
        true => {
            "An AI coding agent finished a turn of work and ended its message with a question to its user. Below are \
             the user's own notes (what they asked to be remembered), how they replied to such questions before, and \
             the end of the conversation."
        }
        false => {
            "An AI coding agent stopped to ask its user a multiple-choice question. Below are the user's own notes \
             (what they asked to be remembered), how they answered such questions before, and the end of the \
             conversation."
        }
    };
    let mut s = json!({
        "situation": situation,
        "user_notes": notes,
        "user_past_answers": past,
        "conversation_end": asked.tail,
    });
    match asked.offer {
        true => s["agent_message"] = json!(asked.message),
        false => {
            s["questions"] = json!(
                asked
                    .questions
                    .iter()
                    .map(|q| json!({
                        "question": q.question,
                        "options": q.options.iter().map(|o| json!({"label": o.label, "description": o.description})).collect::<Vec<_>>(),
                        "multiple_choices_allowed": q.multi,
                    }))
                    .collect::<Vec<_>>()
            )
        }
    }
    s
}

/// The option a question's `ask` stands for in every question.
const ASK: (&str, &str) = (
    "ask",
    "The user would want to answer this themselves: nothing in their notes or past answers settles which option \
     they'd pick, it depends on something only they know, or a wrong pick would be costly.",
);

/// The questions for the decisions model: one choice for each of an ask's questions (its options by index, or
/// `ask`), or for an offer what kind of question it is and whether the user would say yes.
fn questions(asked: &Asked) -> Vec<(String, Question)> {
    let mut qs = match asked.offer {
        true => vec![
            (
                "kind".into(),
                Question::Choice(
                    "What does the agent's closing question ask the user?".into(),
                    crate::decide::options(&[
                        (
                            "offer",
                            "Whether to go ahead with next steps the agent itself named (a yes or no: \"Want me to \
                             start on 1 and 3?\", \"Should I push it?\").",
                        ),
                        (
                            "choice",
                            "To choose between alternatives the agent named (\"A, or B?\", \"Which do you want?\").",
                        ),
                        (
                            "open",
                            "For information, an opinion, a judgment or a decision only the user can give, or how \
                             they are doing.",
                        ),
                    ]),
                ),
            ),
            (
                "reply".into(),
                Question::Choice(
                    "From the user's notes and how they replied to such questions before, how would they reply to \
                     this one?"
                        .into(),
                    crate::decide::options(&[
                        (
                            "proceed",
                            "Yes: they would have the agent go ahead with what it offered, as their past replies to \
                             offers like it and their notes show.",
                        ),
                        ASK,
                    ]),
                ),
            ),
        ],
        false => asked
            .questions
            .iter()
            .enumerate()
            .map(|(i, q)| {
                let mut options: Vec<(String, String)> = q
                    .options
                    .iter()
                    .enumerate()
                    .map(|(j, o)| {
                        let when = match o.description.is_empty() {
                            true => format!("The user would choose \"{}\".", o.label),
                            false => format!("The user would choose \"{}\": {}", o.label, o.description),
                        };
                        (format!("o{j}"), when)
                    })
                    .collect();
                options.push((ASK.0.into(), ASK.1.into()));
                let instruction = format!(
                    "Which option would the user choose for the question \"{}\", judging by their notes and their \
                     past answers to questions like it?{}",
                    q.question,
                    match q.multi {
                        true => " (More than one may be allowed: choose the one they'd surely include.)",
                        false => "",
                    }
                );
                (format!("q{i}"), Question::Choice(instruction, options))
            })
            .collect(),
    };
    qs.push(("settled".into(), Question::Likely(SETTLED.into())));
    qs
}

/// Asked beside the choice, and needed as surely: a model sure of an option was as sure where the person's pick was a
/// fresh judgment (whether a new repo is public, which of two namespaces to bring up) as where they had settled it
/// before. Replaying one person's 122 answered questions, its choice alone was right 71% of the time at 0.85.
const SETTLED: &str = "The user's notes, or their answers to past questions much like this one, already show what \
    they would answer here: the same kind of decision came up before and they chose the same way, or a note of \
    theirs says how to decide it. It is not a fresh judgment call that depends on this situation's particulars.";

/// An offer's closing paragraph: what it asks to go ahead with. The rest of the message says what was done, which
/// names production and deletions far more often than what is offered next does.
pub fn closing(message: &str) -> String {
    let t = message.trim();
    let start = t.rfind("\n\n").map_or(0, |i| i + 2);
    t[start..].to_string()
}

/// The decision for `asked`, as the hook reads it: `op` (`answer` or `none`), `text` (the line for the agent),
/// `answers` (an ask's, by question) or `proceed` (an offer's reason to go on), `because` (the notes it rests on),
/// `why` (why none), and for shadow mode `predicted` (what the person would choose, answered or not), `p_choice`,
/// `p_settled`, `p_note` and `note` (the note most likely to settle it); for an offer, `p_offer` (that it is one). From the person's `notes` that may bear on
/// it, by `decider`, at `at`. No model: none, `no_model`.
pub async fn decide(decider: Option<&Decider>, asked: &Asked, notes: &[String], at: f64) -> Value {
    let none = |why: String| json!({"op": "none", "text": "", "why": why, "confidence": 0.0});
    if let Some(k) = asked
        .offer
        .then(|| never(&closing(&asked.message)))
        .flatten()
    {
        return none(format!("never:{k}"));
    }
    let Some(d) = decider else {
        return none("no_model".into());
    };
    let notes: Vec<String> = notes.iter().take(NOTES).cloned().collect();
    let mut qs = questions(asked);
    qs.extend(notes.iter().enumerate().map(|(i, n)| {
        (
            format!("n{i}"),
            Question::Likely(format!("{SETTLES}\n\n{n}")),
        )
    }));
    // An ask's questions quote the agent's question and options, and a note's is SETTLES and the note: their fixed
    // text is SETTLES and SETTLED.
    let template = Prompt::of("decide.answer", &[SETTLES, SETTLED]);
    let answers = match with_prompt(template, d.decide(&state(asked, &notes), qs)).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!("answer: the decisions model failed: {e:#}");
            return none("no_model".into());
        }
    };
    let probability = |a: Option<&Answer>| match a {
        Some(Answer::Choice { probability, .. }) => *probability,
        _ => 0.0,
    };
    let settled = answers.get("settled").map(Answer::likely).unwrap_or(0.0);
    // The note most likely to say how this is decided, and every one sure enough to rest an answer on.
    let judged: Vec<(f64, &String)> = notes
        .iter()
        .enumerate()
        .map(|(i, n)| {
            (
                answers
                    .get(&format!("n{i}"))
                    .map(Answer::likely)
                    .unwrap_or(0.0),
                n,
            )
        })
        .collect();
    let (p_note, note) = judged
        .iter()
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(p, n)| (*p, Some(n.to_string())))
        .unwrap_or((0.0, None));
    let because: Vec<String> = judged
        .iter()
        .filter(|(p, _)| *p >= NOTE_AT)
        .map(|(_, n)| n.to_string())
        .collect();
    let mut out =
        json!({"op": "none", "text": "", "p_settled": settled, "p_note": p_note, "note": note});
    let (predicted, p_choice, why) = match asked.offer {
        true => {
            let kind = answers.get("kind");
            let reply = answers.get("reply");
            // How sure it is that the message offers to go on with steps it named, apart from whether the person
            // would say yes: a hook that goes ahead only once the person has been away for a while asks only this.
            out["p_offer"] = json!(match kind {
                Some(k) if k.chose("offer", 0.0) => probability(kind),
                _ => 0.0,
            });
            let p = probability(reply).min(probability(kind));
            if !kind.is_some_and(|k| k.chose("offer", 0.0)) {
                (None, p, Some("open_question"))
            } else if !reply.is_some_and(|r| r.chose("proceed", 0.0)) {
                (None, p, Some("ask_person"))
            } else {
                (Some(json!("proceed")), p, None)
            }
        }
        false => {
            let mut chosen = serde_json::Map::new();
            let mut least: f64 = 1.0;
            let mut why = None;
            for (i, q) in asked.questions.iter().enumerate() {
                let a = answers.get(&format!("q{i}"));
                least = least.min(probability(a));
                let picked = match a {
                    Some(Answer::Choice { choice, .. }) => choice
                        .strip_prefix('o')
                        .and_then(|j| j.parse::<usize>().ok())
                        .and_then(|j| q.options.get(j)),
                    _ => None,
                };
                // Every question answered, or none: half a dialog answered is still the dialog.
                let Some(o) = picked else {
                    why = Some("ask_person");
                    break;
                };
                // What would be done is the question and the option chosen: the others' descriptions name what
                // isn't.
                if let Some(k) = never(&format!("{}\n{}\n{}", q.question, o.label, o.description)) {
                    out["why"] = json!(format!("never:{k}"));
                    return out;
                }
                chosen.insert(q.question.clone(), json!(o.label));
            }
            match why {
                Some(w) => (None, least, Some(w)),
                None => (Some(Value::Object(chosen)), least, None),
            }
        }
    };
    out["predicted"] = match (&predicted, asked.offer) {
        (Some(Value::Object(m)), false) => m.values().next().cloned().unwrap_or(Value::Null),
        (p, _) => p.clone().unwrap_or(Value::Null),
    };
    out["p_choice"] = json!(p_choice);
    out["confidence"] = json!(p_choice);
    let why = why.or(match () {
        _ if p_choice < at => Some("unsure"),
        // No note of theirs settles it: a prediction for shadow mode, never an answer.
        _ if because.is_empty() => Some("no_note"),
        _ => None,
    });
    if let Some(w) = why {
        out["why"] = json!(w);
        return out;
    }
    let cited = because
        .iter()
        .map(|n| format!("\n- {n}"))
        .collect::<String>();
    match predicted {
        Some(Value::Object(chosen)) => {
            let said: Vec<String> = chosen
                .iter()
                .map(|(q, a)| format!("\"{q}\" → {}", a.as_str().unwrap_or_default()))
                .collect();
            out["op"] = json!("answer");
            out["text"] = json!(format!(
                "AmpUp Memory answered for the user from their own note (not the user's words this time): {}. \
                 The note:{cited}",
                said.join("; ")
            ));
            out["answers"] = Value::Object(chosen);
        }
        _ => {
            let proceed = format!(
                "AmpUp Memory, from the user's own note (not the user's words this time): yes, go ahead with what you \
                 offered, as the note says.{cited}"
            );
            out["op"] = json!("answer");
            out["text"] = json!(proceed);
            out["proceed"] = json!(proceed);
        }
    }
    out["because"] = json!(because);
    out
}

/// What the decisions model is asked of each of the person's notes ([`decide`]), the note after it. An answer rests
/// only on a note that says how to decide this kind of question: one that is only about the same project or topic
/// doesn't.
const SETTLES: &str = "This note of the user's is a standing answer to exactly this kind of question: it names \
    this kind of decision or next step and says which way the user wants it taken (\"merge my PRs once checks are \
    green without asking\" settles an offer to merge a green PR). A note about how the agent should work in general \
    (run routine commands without asking, use judgment, keep going), or only about the same project, code or topic, \
    does not settle it. The note:";

/// The decision for the hook's `answer` (`kind` `ask` or `offer`) in a session of `who`'s: their notes and their
/// team's that bear on it, read as a session's start reads them, and only the decisions model on the route the
/// server's extraction takes, as the person's notes go nowhere else ([`Decider::on_extraction_route`]). A session of
/// the holdout arm (`held_out`, `crate::sessions::HOLDOUT`) is answered nothing (`why`: `holdout`), as it is handed
/// nothing memory holds (`crate::sessions::ARM_VERSION`): the person answers. After the decision, the team's shared
/// notes it read, or in the holdout arm would have read, by episode id (`crate::keep::SharedIds`), for the session's
/// record: none where no notes were read.
pub async fn respond(
    session: &crate::Session,
    store: &crate::Store,
    who: &crate::Principal,
    one_caller: bool,
    (kind, held_out): (&str, bool),
    answer: &Value,
) -> Result<(Value, Vec<String>)> {
    let asked = Asked::parse(kind, answer)?;
    // The cheap refusal first: no notes are read, no model is asked.
    if let Some(k) = asked
        .offer
        .then(|| never(&closing(&asked.message)))
        .flatten()
    {
        return Ok((
            json!({"op": "none", "text": "", "why": format!("never:{k}"), "confidence": 0.0}),
            vec![],
        ));
    }
    let decider = Decider::on_extraction_route().unwrap_or_else(|e| {
        eprintln!("answer: no decisions model ({e:#})");
        None
    });
    // Their newest notes, each judged in the one request for whether it settles the question ([`SETTLES`]): no
    // other pass picks them, so a note that shares no word with the question ("go ahead with next steps you
    // name") still counts.
    // The team's are the ones that fit after their own: what would have gone in.
    let (notes, team) = match crate::keep::with_about(session, store, who, one_caller).await {
        Ok((_, (mine, team), ids)) => {
            let own = mine.len().min(NOTES);
            let notes: Vec<String> = mine.into_iter().chain(team).take(NOTES).collect();
            let team = ids.of(&notes[own..]);
            (notes, team)
        }
        Err(e) => {
            eprintln!("answer: the person's notes weren't read: {e:#}");
            (vec![], vec![])
        }
    };
    if held_out {
        return Ok((
            json!({"op": "none", "text": "", "why": "holdout", "confidence": 0.0}),
            team,
        ));
    }
    Ok((
        decide(decider.as_ref(), &asked, &notes, answer_at()).await,
        team,
    ))
}

/// One answered question of a replay ([`replay`]): what was asked, as the hook sends it, and what the person chose.
/// `chosen` for an offer is `yes`, `yes_plus` or `redirect` (how they replied).
pub struct Case {
    pub at: String,
    pub kind: String,
    pub answer: Value,
    pub chosen: String,
    pub recommended: Option<String>,
}

/// Words of `s`, for picking the past answers most like a question.
fn words(s: &str) -> BTreeSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 3)
        .map(str::to_string)
        .collect()
}

/// `ampup-memory answer-replay`: each case decided in time order, with only the cases before it as the person's past
/// answers (the [`PAST`] most like it), and `notes` as theirs (the newest [`NOTES`]). Prints one JSON line a case, then a summary line: for
/// each threshold, how many it answered and how many of those were what the person chose (an offer's `proceed` is
/// right when they said yes, with or without more), beside always choosing the recommended option.
pub async fn replay(cases: Vec<Case>, notes: &[String]) -> Result<()> {
    let d = Decider::from_env()?.ok_or_else(|| {
        anyhow::anyhow!("no decisions model: set AMPUP_MEMORY_DECIDE and its key")
    })?;
    let mut cases = cases;
    cases.sort_by(|a, b| a.at.cmp(&b.at));
    let mut seen: Vec<(String, Value)> = vec![];
    let mut rows = vec![];
    for c in &cases {
        let mut answer = c.answer.clone();
        let question = match c.kind.as_str() {
            // An offer's own question, not the recap before it.
            "offer" => closing(answer["message"].as_str().unwrap_or_default()),
            _ => answer["questions"][0]["question"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        };
        let mine = words(&question);
        let mut past: Vec<(usize, usize, &Value)> = seen
            .iter()
            .enumerate()
            .map(|(i, (q, p))| (words(q).intersection(&mine).count(), i, p))
            .collect();
        past.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        answer["past"] = json!(
            past.iter()
                .take(PAST)
                .map(|p| p.2.clone())
                .collect::<Vec<_>>()
        );
        let asked = Asked::parse(&c.kind, &answer)?;
        // At 0: every prediction, and how sure, so each threshold is read from the one pass.
        let got = decide(Some(&d), &asked, notes, 0.0).await;
        let predicted = got["predicted"].as_str().map(str::to_string);
        let right = match (c.kind.as_str(), &predicted) {
            ("offer", Some(_)) => Some(c.chosen == "yes" || c.chosen == "yes_plus"),
            // A multi-select's labels come joined with ", ", and a label may hold one itself.
            (_, Some(p)) => Some(c.chosen == *p || c.chosen.split(", ").any(|x| x == p)),
            (_, None) => None,
        };
        let row = json!({"at": c.at, "kind": c.kind, "question": question.chars().take(160).collect::<String>(),
            "chosen": c.chosen, "recommended": c.recommended, "predicted": predicted, "right": right,
            "confidence": got["p_choice"], "answered": got["op"] == "answer", "p_note": got["p_note"],
            "note": got["note"], "p_settled": got["p_settled"], "why": got["why"]});
        println!("{row}");
        rows.push(row);
        let past_entry = match c.kind.as_str() {
            "offer" => {
                json!({"question": question, "options": [], "chosen": c.chosen, "kind": "offer"})
            }
            _ => json!({"question": question,
                "options": c.answer["questions"][0]["options"].as_array().into_iter().flatten()
                    .filter_map(|o| o["label"].as_str()).collect::<Vec<_>>(),
                "chosen": c.chosen, "kind": "ask"}),
        };
        seen.push((question, past_entry));
    }
    for kind in ["ask", "offer"] {
        let of: Vec<&Value> = rows.iter().filter(|r| r["kind"] == kind).collect();
        let baseline = of
            .iter()
            .filter(|r| match kind {
                "offer" => r["chosen"] == "yes" || r["chosen"] == "yes_plus",
                _ => r["recommended"].is_string() && r["recommended"] == r["chosen"],
            })
            .count();
        let mut table = vec![];
        for at in [0.5, 0.6, 0.7, 0.8, 0.85, 0.9, 0.95, 0.98] {
            let answered: Vec<&&Value> = of
                .iter()
                .filter(|r| {
                    r["right"].is_boolean() && r["confidence"].as_f64().unwrap_or(0.0) >= at
                })
                .collect();
            let right = answered.iter().filter(|r| r["right"] == true).count();
            table.push(json!({"at": at, "answered": answered.len(), "right": right,
                "precision": match answered.len() { 0 => Value::Null, n => json!(right as f64 / n as f64) }}));
        }
        // What `on` would have done: answer where a note settles it and the choice is sure.
        let on: Vec<&&Value> = of
            .iter()
            .filter(|r| {
                r["answered"] == true && r["confidence"].as_f64().unwrap_or(0.0) >= answer_at()
            })
            .collect();
        let on_right = on.iter().filter(|r| r["right"] == true).count();
        println!(
            "{}",
            json!({"summary": kind, "cases": of.len(), "on": {"answered": on.len(), "right": on_right},
                "baseline": {"always": if kind == "offer" { "yes" } else { "recommended" }, "right": baseline},
                "never": of.iter().filter(|r| r["why"].as_str().is_some_and(|w| w.starts_with("never:"))).count(),
                "by_threshold": table, "spent": d.spent()})
        );
    }
    Ok(())
}
