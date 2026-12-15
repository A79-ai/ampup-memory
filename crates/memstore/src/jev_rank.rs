//! Fact search ordered by the decisions model (jev), where a scope asks for it (`Settings::judged_ranking`).
//!
//! Keyword, meaning and the graph walk only choose the candidates: the graph ranking's pool, every scope's gathered
//! and deduplicated first (`server::fact_search`). The model reads each candidate's fact and says how directly it
//! answers the query ([`RELEVANT`]); the pool is sorted by that alone, equal scores in the graph ranking's order. Only a
//! pull request or ticket the query names exactly goes first whatever the model said ([`is_named`]): its own facts
//! are often bare, so the model can't tell they're it.
//!
//! The question is written for work memory (code, pull requests, tickets, decisions, customers), not the recall
//! judge's personal-chat ones (`crate::recall_judge`), and the whole pool is sorted, not two hits moved. Whether a
//! full sort beats the graph ranking, or pinning exact identifiers or the graph ranking's best does better
//! ([`Variant`]), is what the offline eval decides before this is anyone's default.
//!
//! Never slower than the caller can wait ([`Budget`]), and never a failed search: no decisions model, a model that
//! hasn't answered in time, a failed request or a fact left unanswered, and the caller keeps the graph ranking's
//! order. The model's scores are kept a while ([`Scores`]), so an agent's repeated searches don't ask again.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use memstore_core::genai_trace::{Prompt, with_prompt};
use serde_json::json;

use crate::decide::{Decider, Question};
use crate::{FactId, search};

/// The version of the question asked: part of every kept score's key, so a score from an earlier question is never
/// read as one of this one's. Change it with [`RELEVANT`].
pub const PROMPT_VERSION: &str = "jev_rank.v1";

/// Asked of each candidate. Work memory's queries name things (a pull request, a ticket, a customer) or ask why and
/// how; a fact that only shares the query's words should rank below one that answers it. A stricter question (is it
/// the answer, about the exact thing named) did worse in the offline eval: it marked down facts about a named person
/// or customer.
const RELEVANT: &str = "The user is searching their team's work memory: code, pull requests, tickets, \
    architecture, decisions and customers. Does this fact give direct context, a decision or an answer for the \
    user's query, rather than only sharing words with it? The fact: ";

/// Facts the model is asked about from each of a search's lists (keyword, meaning, the graph walk and the entity the
/// query names), each fact once: up to 60 where the query names nothing. Set by `AMPUP_MEMORY_RANK_JUDGED_PER_LIST`
/// (20 when unset; at least 1).
pub fn per_list() -> usize {
    search::knob("JUDGED_PER_LIST", 20.0).max(1.0) as usize
}

/// Facts per request, at most: a search's requests are all sent at once, so smaller ones answer sooner. Set by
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
    /// An agent's search mid-task, and Studio's: a model that takes up to 2 s.
    pub const AGENT: Budget = Budget {
        wait: Duration::from_secs(2),
        searched_by: None,
    };

    /// The prompt hook's recall (`judge`), which waits 1.5 s for all of it: the recall judge's own budget
    /// (`crate::recall_judge`).
    pub const HOOK: Budget = Budget {
        wait: Duration::from_millis(450),
        searched_by: Some(Duration::from_millis(600)),
    };
}

/// A kept score's key: the query (normalized, hashed), the fact, the question asked and the model asked.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    query: u64,
    fact: FactId,
    prompt: &'static str,
    model: String,
}

/// Where the model's scores are kept: one interface, so a shared backend (Redis, where the server is given one) can
/// stand in for the in-process one. A backend that fails or is slow answers nothing kept; a search never fails
/// because of it.
pub trait Scores: Send + Sync {
    /// The score kept for `key`, if one is and it is fresh.
    fn get(&self, key: &Key) -> Option<f64>;
    /// Keep `score` for `key`.
    fn put(&self, key: Key, score: f64);
}

/// Scores kept in this process, each read for [`KEPT_FOR`], at most [`KEPT_MAX`].
#[derive(Default)]
pub struct InProcess {
    held: Mutex<HashMap<Key, (f64, Instant)>>,
}

impl Scores for InProcess {
    fn get(&self, key: &Key) -> Option<f64> {
        let held = self.held.lock().unwrap();
        held.get(key)
            .filter(|(_, at)| at.elapsed() < KEPT_FOR)
            .map(|(s, _)| *s)
    }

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
static SCORES: LazyLock<InProcess> = LazyLock::new(InProcess::default);

/// The query as a kept score's key reads it: the same words in any case and spacing are the same query.
fn query_key(query: &str) -> u64 {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    words.join(" ").hash(&mut h);
    h.finish()
}

/// How the model's scores order the pool: what the offline eval compares before slice 6 makes one the default
/// (and deletes this switch). Read from `AMPUP_MEMORY_RANK_JUDGED_VARIANT` on each search: `full` (the default),
/// `pin-id` or `pin-top`. Eval-only, deliberately not a scope setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variant {
    /// The whole pool by the model's score.
    Full,
    /// Facts that carry an identifier the query names exactly (`#369`, `PDE-6265`, `13786`) first, in the graph
    /// ranking's order; the rest as [`Variant::Full`].
    PinIdentifier,
    /// The graph ranking's best hit stays first; the rest as [`Variant::Full`].
    PinTop,
}

impl Variant {
    /// The variant this server runs, `full` when unset or unknown.
    pub fn from_env() -> Variant {
        match std::env::var("AMPUP_MEMORY_RANK_JUDGED_VARIANT")
            .as_deref()
            .map(str::trim)
        {
            Ok("pin-id") => Variant::PinIdentifier,
            Ok("pin-top") => Variant::PinTop,
            _ => Variant::Full,
        }
    }
}

/// The identifiers `query` names: each word with a digit in it, trimmed of punctuation (`ampup-memory#369`,
/// `PDE-6265`, `13786`), and the number at the end of one (`369` of `ampup-memory#369`), lowercased.
fn identifiers(query: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for w in query.split_whitespace() {
        let w = w
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '#')
            .to_lowercase();
        if !w.chars().any(|c| c.is_ascii_digit()) {
            continue;
        }
        let tail: String = w
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if tail.len() >= 2 && tail != w {
            ids.push(tail);
        }
        ids.push(w);
    }
    ids
}

/// Whether `fact` carries one of `ids`: its entity or value holds it, a number only as a whole number (`369` is in
/// `pr:a79_ai_ampup_memory_369` and `#369`, not in `13690`).
fn carries(fact: &crate::Fact, ids: &[String]) -> bool {
    let texts = [
        fact.entity.as_str().to_lowercase(),
        fact.value.to_lowercase(),
    ];
    ids.iter().any(|id| {
        let number = id.chars().all(|c| c.is_ascii_digit());
        texts.iter().any(|t| match number {
            false => t.contains(id.as_str()),
            true => t.match_indices(id.as_str()).any(|(at, _)| {
                let before = t[..at].chars().next_back();
                let after = t[at + id.len()..].chars().next();
                !before.is_some_and(|c| c.is_ascii_digit())
                    && !after.is_some_and(|c| c.is_ascii_digit())
            }),
        })
    })
}

/// Which hits `variant` keeps where the graph ranking put them, ahead of the model's order.
fn pinned(variant: Variant, query: &str, hits: &[search::Hit]) -> Vec<bool> {
    match variant {
        Variant::Full => vec![false; hits.len()],
        Variant::PinTop => (0..hits.len()).map(|i| i == 0).collect(),
        Variant::PinIdentifier => {
            let ids = identifiers(query);
            hits.iter()
                .map(|h| !ids.is_empty() && carries(&h.fact, &ids))
                .collect()
        }
    }
}

/// The pull requests and tickets `query` names exactly (`ampup-memory#369`, `PR 13786`, `PDE-6265`, `PDE 6265`): each
/// as its number and, where the query gives one, the repo or ticket prefix before it, both reduced to letters and
/// digits (`("369", "ampupmemory")`, `("6265", "pde")`).
fn named_items(query: &str) -> Vec<(String, String)> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut named = Vec::new();
    for (i, w) in words.iter().enumerate() {
        let w: String = w
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '#')
            .to_string();
        let number: String = w
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if number.len() < 2 {
            continue;
        }
        let mut prefix: String = w[..w.len() - number.len()]
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        // `PDE 6265`: a bare number after a ticket prefix written apart.
        if prefix.is_empty() && i > 0 && words[i - 1].chars().all(|c| c.is_ascii_alphabetic()) {
            let before = words[i - 1].as_str();
            if before != "pr"
                && before != "pull"
                && before != "issue"
                && before != "ticket"
                && before.len() <= 5
            {
                prefix = before.to_string();
            }
        }
        named.push((number, prefix));
    }
    named
}

/// Whether `fact` is itself one of the pull requests or tickets `named`: its entity is a `pr:` or `issue:` whose
/// number is the named one (whole, not a part of a longer number) and that holds the named prefix, if any.
fn is_named(fact: &crate::Fact, named: &[(String, String)]) -> bool {
    let entity = fact.entity.as_str().to_lowercase();
    if !(entity.starts_with("pr:") || entity.starts_with("issue:")) {
        return false;
    }
    let flat: String = entity.chars().filter(char::is_ascii_alphanumeric).collect();
    let tail: String = flat
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    named
        .iter()
        .any(|(number, prefix)| tail == *number && flat.contains(&format!("{prefix}{number}")))
}

/// `hits` (the graph ranking's order, best first, already deduplicated across scopes) ordered by the model for
/// `query`: the pull request or ticket it names first, then by how directly the model judged each answers the query, equal scores in the graph
/// ranking's order; each hit's score in its explanation (`Parts::judged`). `searched`: how long the search took.
/// `Err` holds the hits as they came where the model can't order them in time.
pub async fn order(
    query: &str,
    mut hits: Vec<search::Hit>,
    budget: Budget,
    searched: Duration,
) -> Result<Vec<search::Hit>, Vec<search::Hit>> {
    if query.trim().is_empty() || hits.len() < 2 {
        return Err(hits);
    }
    if budget.searched_by.is_some_and(|by| searched > by) {
        eprintln!(
            "jev rank: skipped, the search took {} ms",
            searched.as_millis()
        );
        return Err(hits);
    }
    // A query and the facts it found go only where extraction sends the organization's data.
    let d = match Decider::on_extraction_route() {
        Ok(Some(d)) => d,
        Ok(None) => return Err(hits),
        Err(e) => {
            eprintln!("jev rank: no decisions model ({e:#})");
            return Err(hits);
        }
    };
    let started = Instant::now();
    let (q, model) = (query_key(query), d.model().to_string());
    let key = |h: &search::Hit| Key {
        query: q,
        fact: h.fact.fact_id.clone(),
        prompt: PROMPT_VERSION,
        model: model.clone(),
    };
    let mut score: Vec<Option<f64>> = hits.iter().map(|h| SCORES.get(&key(h))).collect();
    let ask: Vec<usize> = (0..hits.len()).filter(|&i| score[i].is_none()).collect();
    if !ask.is_empty() {
        let state = json!({"user_query": query.chars().take(3_000).collect::<String>()});
        let requests: Vec<_> = ask
            .chunks(per_request())
            .map(|chunk| {
                let questions = chunk
                    .iter()
                    .map(|&i| {
                        let line = crate::recall_judge::line(&hits[i].fact);
                        (
                            format!("f{i}"),
                            Question::Likely(format!("{RELEVANT}{line}")),
                        )
                    })
                    .collect();
                // Each question is RELEVANT and a fact: its fixed text is RELEVANT.
                with_prompt(
                    Prompt::of("decide.jev_rank", &[RELEVANT]),
                    d.decide(&state, questions),
                )
            })
            .collect();
        let answered = tokio::time::timeout(budget.wait, futures::future::join_all(requests)).await;
        let Ok(answered) = answered else {
            eprintln!(
                "jev rank: no decisions within {} ms, the graph ranking's order kept",
                budget.wait.as_millis()
            );
            return Err(hits);
        };
        for a in answered {
            match a {
                Ok(a) => {
                    for (name, answer) in a {
                        let i = name.strip_prefix('f').and_then(|n| n.parse::<usize>().ok());
                        if let Some(s) = i.and_then(|i| score.get_mut(i)) {
                            *s = Some(answer.likely());
                        }
                    }
                }
                Err(e) => {
                    eprintln!("jev rank: a request failed ({e:#}), the graph ranking's order kept");
                    return Err(hits);
                }
            }
        }
        let unanswered = ask.iter().filter(|&&i| score[i].is_none()).count();
        if unanswered > 0 {
            eprintln!("jev rank: {unanswered} facts unanswered, the graph ranking's order kept");
            return Err(hits);
        }
        for &i in &ask {
            SCORES.put(key(&hits[i]), score[i].unwrap_or_default());
        }
    }
    let score: Vec<f64> = score.into_iter().map(Option::unwrap_or_default).collect();
    // Pinned hits first in the graph ranking's order, then the model's score; a stable sort, so equal
    // scores keep the graph ranking's order.
    // The pull request or ticket the query names exactly comes first whatever the model said: its own facts are often
    // bare (`pr:… · repo: agentapp`), so the model can't tell they're it.
    let variant = Variant::from_env();
    let named = named_items(query);
    let pin: Vec<bool> = pinned(variant, query, &hits)
        .into_iter()
        .zip(&hits)
        .map(|(p, h)| p || is_named(&h.fact, &named))
        .collect();
    let mut order: Vec<usize> = (0..hits.len()).collect();
    // Then, where the query names an entity, its facts, then those of what is one link from it, then the rest
    // (`Parts::graph_distance`), the model's score ordering each group.
    let group = |i: usize| hits[i].parts.graph_distance.unwrap_or(2);
    order.sort_by(|&a, &b| match (pin[a], pin[b]) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (false, false) => group(a).cmp(&group(b)).then(score[b].total_cmp(&score[a])),
    });
    eprintln!(
        "jev rank ({variant:?}, {} pinned): {} facts ordered ({} scores kept from before) in {} ms",
        pin.iter().filter(|&&p| p).count(),
        hits.len(),
        hits.len() - ask.len(),
        started.elapsed().as_millis(),
    );
    for (h, s) in hits.iter_mut().zip(&score) {
        h.parts.judged = Some(*s as f32);
    }
    let mut taken: Vec<Option<search::Hit>> = hits.into_iter().map(Some).collect();
    Ok(order.into_iter().filter_map(|i| taken[i].take()).collect())
}
