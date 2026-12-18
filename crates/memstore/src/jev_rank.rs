//! A search's rows rated by the decisions model (jev): facts and items (a pull request, a ticket, a thread, a
//! session, an advice note, a skill) alike, once, at the end of a search (`server::universal::rank`).
//!
//! Keyword, meaning and the graph walk only choose the candidates: fact search gathers them (`server::fact_search`) and
//! source text finds the items. The model reads each candidate's line (a fact's, or an item's title and best line) and
//! says how directly it answers the query ([`RELEVANT`], [`RELEVANT_ITEM`]); the caller sorts by that alone, and leaves
//! out what it rates below [`min_score`]. Nothing is pinned by score: what the query names comes back as its own row,
//! ahead of the rest (`server::universal::by_name`).
//!
//! The question is written for work memory (code, pull requests, tickets, decisions, customers), not the recall
//! judge's personal-chat ones (`crate::recall_judge`). On by default where the server has a decisions model
//! (`server::fact_search::ranks_judged`).
//!
//! Never slower than the caller can wait ([`Budget`]), and never a failed search: no decisions model, a model that
//! hasn't answered in time, a failed request or a row left unanswered, and the caller keeps the order the rows came
//! in. The model's scores are kept a while ([`KEPT_FOR`]), so an agent's repeated searches don't ask again.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use memstore_core::genai_trace::{Prompt, with_prompt};
use serde_json::json;

use crate::decide::{Decider, Question};
use crate::search;

/// The version of the question asked of a fact: part of every kept score's key, so a score from an earlier question is
/// never read as one of this one's. Change it with [`RELEVANT`].
pub const PROMPT_VERSION: &str = "jev_rank.v1";

/// The version of the question asked of an item ([`RELEVANT_ITEM`]), as [`PROMPT_VERSION`] is of a fact's.
pub const ITEM_PROMPT_VERSION: &str = "jev_rank.item.v1";

/// Asked of each candidate. Work memory's queries name things (a pull request, a ticket, a customer) or ask why and
/// how; a fact that only shares the query's words should rank below one that answers it. A stricter question (is it
/// the answer, about the exact thing named) did worse in the offline eval: it marked down facts about a named person
/// or customer.
const RELEVANT: &str = "The user is searching their team's work memory: code, pull requests, tickets, \
    architecture, decisions and customers. Does this fact give direct context, a decision or an answer for the \
    user's query, rather than only sharing words with it? The fact: ";

/// Asked of each item: the same question as [`RELEVANT`], of a whole pull request, ticket, conversation, session,
/// advice note or skill, read as its title and the line of it that best matches the query.
const RELEVANT_ITEM: &str = "The user is searching their team's work memory: code, pull requests, tickets, \
    architecture, decisions and customers. Does this item (a pull request, ticket, conversation, session, advice \
    note or skill, given as its kind, title and the line of it that best matches the query) give direct context, a \
    decision or an answer for the user's query, rather than only sharing words with it? The item: ";

/// Facts the model is asked about from each of a search's lists (keyword, meaning, the graph walk and the entity the
/// query names), each fact once: up to 80, and up to 60 where the query names nothing. Set by `AMPUP_MEMORY_RANK_JUDGED_PER_LIST`
/// (20 when unset; at least 1).
pub fn per_list() -> usize {
    search::knob("JUDGED_PER_LIST", 20.0).max(1.0) as usize
}

/// How directly the model must say a row answers the query for a search to show it: a fact or item it rates below
/// this is left out, not ranked last, since a search answers with what is relevant, not with everything that shares
/// the query's words. Its answers mostly sit near 0 or near 1 (as `crate::keep`'s do), so the floor leaves out what it
/// says no to and keeps what it leans yes on, even short of sure: below the recall judge's bar to move a fact up
/// (`crate::recall_judge`'s `PROMOTE_AT`). What links to an entity the query names passes whatever the score
/// (`server::universal::rank`). Set by `AMPUP_MEMORY_RANK_JUDGED_MIN` (0.6 when unset; 0 keeps every row rated, as
/// before the floor), read to six places so a floor of 0.6 keeps a row rated 0.6 (as `f32`, 0.6 is 0.6000000238).
pub fn min_score() -> f64 {
    let floor = f64::from(search::knob("JUDGED_MIN", 0.6).clamp(0.0, 1.0));
    (floor * 1e6).round() / 1e6
}

/// Rows per request, at most: a search's requests are all sent at once, so smaller ones answer sooner. Set by
/// `AMPUP_MEMORY_RANK_JUDGED_PER_REQUEST` (5 when unset; at least 1).
fn per_request() -> usize {
    search::knob("JUDGED_PER_REQUEST", 5.0).max(1.0) as usize
}

/// How long a kept score is read: a search asked again within it (an agent's next step, a retried prompt) asks the
/// model only about facts it hasn't scored.
const KEPT_FOR: Duration = Duration::from_secs(10 * 60);

/// Most scores kept in process: the oldest are dropped past it.
const KEPT_MAX: usize = 50_000;

/// How long the model is waited for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Budget {
    /// The longest the model is waited for, its requests all sent at once.
    pub wait: Duration,
    /// A search that took longer than this isn't judged, its caller having no time left for the model.
    pub searched_by: Option<Duration>,
}

impl Budget {
    /// An agent's search mid-task, and Studio's: the model waited for 0.45 s, as the prompt hook waits, past which
    /// the graph ranking's order is kept.
    pub const AGENT: Budget = Budget {
        wait: Duration::from_millis(450),
        searched_by: None,
    };

    /// The prompt hook's recall (`judge`), which waits 1.5 s for all of it: the recall judge's own budget
    /// (`crate::recall_judge`).
    pub const HOOK: Budget = Budget {
        wait: Duration::from_millis(450),
        searched_by: Some(Duration::from_millis(600)),
    };
}

/// A kept score's key: the query (normalized, hashed), the row ([`Rated::id`]), the question asked and the model asked.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    query: u64,
    row: String,
    prompt: &'static str,
    model: String,
}

/// The model's scores, kept in this process, each read for [`KEPT_FOR`], at most [`KEPT_MAX`].
#[derive(Default)]
struct Scores {
    held: Mutex<HashMap<Key, (f64, Instant)>>,
}

impl Scores {
    /// The score kept for `key`, if one is and it is fresh.
    fn get(&self, key: &Key) -> Option<f64> {
        let held = self.held.lock().unwrap();
        held.get(key)
            .filter(|(_, at)| at.elapsed() < KEPT_FOR)
            .map(|(s, _)| *s)
    }

    /// Keep `score` for `key`.
    fn put(&self, key: Key, score: f64) {
        let mut held = self.held.lock().unwrap();
        if held.len() >= KEPT_MAX {
            held.retain(|_, (_, at)| at.elapsed() < KEPT_FOR);
        }
        if held.len() >= KEPT_MAX {
            held.clear();
        }
        held.insert(key, (score, Instant::now()));
    }
}

/// The scores this server keeps.
static SCORES: LazyLock<Scores> = LazyLock::new(Scores::default);

/// The query as a kept score's key reads it: the same words in any case and spacing are the same query.
fn query_key(query: &str) -> u64 {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    words.join(" ").hash(&mut h);
    h.finish()
}

/// One row the model rates: a fact, or an item (a pull request, a ticket, a thread, a session, an advice note, a skill).
#[derive(Clone, Debug, PartialEq)]
pub struct Rated {
    /// What its kept score is kept under: a fact's id, or `item:` and its episode's.
    pub id: String,
    /// What the model reads of it: a fact's line (`crate::recall_judge::line`), or an item's kind, title and best line.
    pub line: String,
    /// An item, asked [`RELEVANT_ITEM`]; else a fact, asked [`RELEVANT`].
    pub item: bool,
}

/// How directly each of `rated` answers `query`, as the model says (0 to 1), in `rated`'s order; None where it can't
/// say in time ([`Budget`]), the caller then keeping the order the rows came in. `searched`: how long the search took.
/// Every row is asked in one batch: a fact and an item are rated by the same step, so their scores compare.
pub async fn scores(
    query: &str,
    rated: &[Rated],
    budget: Budget,
    searched: Duration,
) -> Option<Vec<f64>> {
    if query.trim().is_empty() || rated.len() < 2 {
        return None;
    }
    if budget.searched_by.is_some_and(|by| searched > by) {
        eprintln!(
            "jev rank: skipped, the search took {} ms",
            searched.as_millis()
        );
        return None;
    }
    // A query and the rows it found go only where extraction sends the organization's data.
    let d = match Decider::on_extraction_route() {
        Ok(Some(d)) => d,
        Ok(None) => return None,
        Err(e) => {
            eprintln!("jev rank: no decisions model ({e:#})");
            return None;
        }
    };
    let started = Instant::now();
    let (q, model) = (query_key(query), d.model().to_string());
    let key = |r: &Rated| Key {
        query: q,
        row: r.id.clone(),
        prompt: match r.item {
            true => ITEM_PROMPT_VERSION,
            false => PROMPT_VERSION,
        },
        model: model.clone(),
    };
    let mut score: Vec<Option<f64>> = rated.iter().map(|r| SCORES.get(&key(r))).collect();
    let ask: Vec<usize> = (0..rated.len()).filter(|&i| score[i].is_none()).collect();
    if !ask.is_empty() {
        let state = json!({"user_query": query.chars().take(3_000).collect::<String>()});
        // Facts and items are asked apart, each request one question's: a request's prompt is its question's text.
        let (items, facts): (Vec<usize>, Vec<usize>) = ask.iter().partition(|&&i| rated[i].item);
        let requests: Vec<_> = [(facts, RELEVANT), (items, RELEVANT_ITEM)]
            .into_iter()
            .flat_map(|(rows, question)| {
                rows.chunks(per_request())
                    .map(|chunk| {
                        let questions = chunk
                            .iter()
                            .map(|&i| {
                                let line = rated[i].line.replace('\n', " ");
                                (
                                    format!("r{i}"),
                                    Question::Likely(format!("{question}{line}")),
                                )
                            })
                            .collect();
                        // Each question is the request's question and a row: its fixed text is the question.
                        with_prompt(
                            Prompt::of("decide.jev_rank", &[question]),
                            d.decide(&state, questions),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        let answered = tokio::time::timeout(budget.wait, futures::future::join_all(requests)).await;
        let Ok(answered) = answered else {
            eprintln!(
                "jev rank: no decisions within {} ms, the order found kept",
                budget.wait.as_millis()
            );
            return None;
        };
        for a in answered {
            match a {
                Ok(a) => {
                    for (name, answer) in a {
                        let i = name.strip_prefix('r').and_then(|n| n.parse::<usize>().ok());
                        if let Some(s) = i.and_then(|i| score.get_mut(i)) {
                            *s = Some(answer.likely());
                        }
                    }
                }
                Err(e) => {
                    eprintln!("jev rank: a request failed ({e:#}), the order found kept");
                    return None;
                }
            }
        }
        let unanswered = ask.iter().filter(|&&i| score[i].is_none()).count();
        if unanswered > 0 {
            eprintln!("jev rank: {unanswered} rows unanswered, the order found kept");
            return None;
        }
        for &i in &ask {
            SCORES.put(key(&rated[i]), score[i].unwrap_or_default());
        }
    }
    eprintln!(
        "jev rank: {} rows rated ({} items, {} scores kept from before) in {} ms",
        rated.len(),
        rated.iter().filter(|r| r.item).count(),
        rated.len() - ask.len(),
        started.elapsed().as_millis(),
    );
    Some(score.into_iter().map(Option::unwrap_or_default).collect())
}

/// `hits`' facts as the model rates them ([`Rated`]).
pub fn facts(hits: &[search::Hit]) -> Vec<Rated> {
    hits.iter()
        .map(|h| Rated {
            id: h.fact.fact_id.to_string(),
            line: crate::recall_judge::line(&h.fact),
            item: false,
        })
        .collect()
}
