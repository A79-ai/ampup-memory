//! A first prompt's recall, judged (`search_memory` with `judge`, as the prompt hook asks it). Search finds facts
//! that share words or meaning with the prompt; the fact that matters most often shares neither ("can I get a dog?"
//! and "I have asthma"). So search takes a wider pool ([`POOL`]), a decisions model asks of each fact whether the
//! answer needs it ([`NEEDED`], [`CHANGES`]), and the hits holding one it is surest of ([`PROMOTE_AT`], [`MOVED`]) go
//! right after search's own best ([`PINNED`]), the rest in search's order, cut to what was asked for. On a public set of such
//! prompts (one personal fact among a few hundred chat exchanges), the right fact was in search's top 5 for 1% of them
//! and in the judged top 5 for 87%; for plain questions, 73% and 99%.
//!
//! Judged before a hit is filled in (feedback, freshness, conflicts), so only the hits kept are. Never slower than
//! the hook can wait: a search that took most of the time ([`SEARCHED_BY`]), no decisions model, or one that hasn't
//! answered within [`WAIT`], and the hits are search's own, as they were. `AMPUP_MEMORY_RECALL_JUDGE=off` turns it
//! off.

use std::time::{Duration, Instant};

use memstore_core::genai_trace::{Prompt, with_prompt};
use serde_json::json;

use crate::decide::{Decider, Question};

/// How many facts search is asked for when the answer is judged: as many as fact search ranks
/// (`search::FACT_POOL`). Of indirect prompts' facts, 30% were in search's top 100 and 71% in its top 200.
pub const POOL: usize = 300;

/// The longest the judging waits for the decisions model, its requests sent together: all of a pool's took 0.27 s
/// (p50) to 0.39 s (p95). Past it, search's order: a first prompt's lookup is never more than this slower.
const WAIT: Duration = Duration::from_millis(450);

/// A search that took longer than this isn't judged: the prompt hook waits 1.5 s for the whole of its recall.
const SEARCHED_BY: Duration = Duration::from_millis(600);

/// How sure the model must be, of either question, for a hit's fact to move it up. At 0.75, 65% of the facts
/// indirect prompts needed and 89% of those plain ones asked for were that sure, with under one other fact a prompt.
const PROMOTE_AT: f64 = 0.75;

/// Search's best hits, which stay first, judged or not: what a prompt's words ask for is mostly what it needs.
const PINNED: usize = 2;

/// Hits moved up at most, the surest. Each brings only its facts the model is sure of (its own always), not the rest
/// search grouped with it: the hook's context holds a few thousand characters, and more would push out search's own
/// answers to a plain question.
const MOVED: usize = 2;

/// Facts per request, each asked both questions.
const PER_REQUEST: usize = 20;

/// The longest a fact's line sent to the model.
const LINE_CHARS: usize = 600;

/// Asked of each fact: does it hold what the answer needs. Plain questions' facts answer it yes.
const NEEDED: &str = "Does this fact contain information about the user that is needed to give a correct, \
    personalized response to the user's query? The fact: ";

/// Asked of each fact: does it change the right answer. The facts a prompt doesn't mention answer it yes.
const CHANGES: &str = "Would a good assistant answering the user's query need to take this fact into account, \
    because it changes what the right answer is (for example a warning, a constraint to respect, or a recommendation \
    to tailor), even if the query does not mention it? The fact: ";

/// Whether judging is off (`AMPUP_MEMORY_RECALL_JUDGE=off`).
pub fn off() -> bool {
    std::env::var("AMPUP_MEMORY_RECALL_JUDGE").is_ok_and(|v| v.eq_ignore_ascii_case("off"))
}

/// Until when the judging can still run for a search of `query` that started at `started`: past
/// [`SEARCHED_BY`], it skips the search. None when it never runs: judging off, an empty query, no decisions model.
/// A judged search widens its pool for more hits to judge only before then (`search::Rank::widen_until`).
pub fn runs_until(query: &str, started: Instant) -> Option<Instant> {
    if off() || query.trim().is_empty() || !matches!(Decider::on_extraction_route(), Ok(Some(_))) {
        return None;
    }
    Some(started + SEARCHED_BY)
}

/// A fact as the model reads it: `entity · predicate: value`.
pub fn line(f: &crate::Fact) -> String {
    format!("{} · {}: {}", f.entity, f.predicate, f.value)
        .replace('\n', " ")
        .chars()
        .take(LINE_CHARS)
        .collect()
}

/// `hits` (search's, best first) for `query`, judged and cut to `k`: search's [`PINNED`] best, then the [`MOVED`] hits
/// holding a fact the model is surest of, then the rest as search had them. `facts`: a hit's facts as the model
/// reads them ([`line`]), its own first. `narrow`: keeps of a moved hit's other facts those marked true. `searched`:
/// how long the search took. Search's own first `k` wherever the judging can't be done in time.
pub async fn judged<T>(
    query: &str,
    mut hits: Vec<T>,
    k: usize,
    searched: Duration,
    facts: impl Fn(&T) -> Vec<String>,
    narrow: impl Fn(&mut T, &[bool]),
) -> Vec<T> {
    let keep = |mut hits: Vec<T>| {
        hits.truncate(k);
        hits
    };
    if off() || hits.len() <= PINNED.min(k) || query.trim().is_empty() {
        return keep(hits);
    }
    if searched > SEARCHED_BY {
        eprintln!(
            "recall judge: skipped, the search took {} ms",
            searched.as_millis()
        );
        return keep(hits);
    }
    // A person's prompt and their facts go only where extraction sends the organization's data.
    let d = match Decider::on_extraction_route() {
        Ok(Some(d)) => d,
        Ok(None) => return keep(hits),
        Err(e) => {
            eprintln!("recall judge: no decisions model ({e:#})");
            return keep(hits);
        }
    };
    let _t = crate::stage_timing::Search::Judge.start();
    // Every fact past the pinned hits, with its hit and its place in it (0 the hit's own).
    let (of, lines): (Vec<(usize, usize)>, Vec<String>) = hits
        .iter()
        .enumerate()
        .skip(PINNED)
        .flat_map(|(h, hit)| {
            facts(hit)
                .into_iter()
                .enumerate()
                .map(move |(j, l)| ((h, j), l))
        })
        .unzip();
    let state = json!({"user_query": query.chars().take(3_000).collect::<String>()});
    let started = Instant::now();
    let asks = lines.chunks(PER_REQUEST).enumerate().map(|(c, chunk)| {
        let questions = chunk
            .iter()
            .enumerate()
            .flat_map(|(i, l)| {
                let n = c * PER_REQUEST + i;
                [
                    (format!("f{n}a"), Question::Likely(format!("{NEEDED}{l}"))),
                    (format!("f{n}b"), Question::Likely(format!("{CHANGES}{l}"))),
                ]
            })
            .collect();
        // Each question is NEEDED or CHANGES and a fact: their fixed text is NEEDED and CHANGES.
        with_prompt(
            Prompt::of("decide.recall_judge", &[NEEDED, CHANGES]),
            d.decide(&state, questions),
        )
    });
    let answers = match tokio::time::timeout(WAIT, futures::future::join_all(asks)).await {
        Ok(a) => a,
        Err(_) => {
            eprintln!(
                "recall judge: no decisions within {} ms, search's order kept",
                WAIT.as_millis()
            );
            return keep(hits);
        }
    };
    let mut answered = std::collections::HashMap::new();
    for a in answers {
        match a {
            Ok(a) => answered.extend(a),
            // A failed request leaves its facts unjudged: they keep search's order.
            Err(e) => eprintln!("recall judge: a request failed: {e:#}"),
        }
    }
    // Each hit's surest fact, and which of its others the model is sure of.
    let mut best = vec![0.0f64; hits.len()];
    let mut sure_of: Vec<Vec<bool>> = vec![vec![]; hits.len()];
    for (n, (h, j)) in of.iter().enumerate() {
        let p = |q: &str| {
            answered
                .get(&format!("f{n}{q}"))
                .map_or(0.0, |a| a.likely())
        };
        let s = p("a").max(p("b"));
        best[*h] = best[*h].max(s);
        if *j > 0 {
            sure_of[*h].push(s >= PROMOTE_AT);
        }
    }
    // The pinned, then the [`MOVED`] surest of the sure, then the rest: a stable sort, search's order among equals.
    let mut sure: Vec<usize> = (PINNED..hits.len())
        .filter(|&h| best[h] >= PROMOTE_AT)
        .collect();
    sure.sort_by(|&a, &b| best[b].total_cmp(&best[a]));
    sure.truncate(MOVED);
    let mut order: Vec<usize> = (0..hits.len()).collect();
    let rank = |h: usize| match (h < PINNED, sure.contains(&h)) {
        (true, _) => (0, 0.0),
        (false, true) => (1, -best[h]),
        (false, false) => (2, 0.0),
    };
    order.sort_by(|&a, &b| {
        let (ra, rb) = (rank(a), rank(b));
        ra.0.cmp(&rb.0).then(ra.1.total_cmp(&rb.1))
    });
    let promoted = order.iter().filter(|&&h| rank(h).0 == 1).count();
    eprintln!(
        "recall judge: {} facts judged in {} ms, {promoted} hits moved up",
        lines.len(),
        started.elapsed().as_millis(),
    );
    order.truncate(k);
    for &h in &sure {
        narrow(&mut hits[h], &sure_of[h]);
    }
    // Take the kept hits out in that order.
    let mut taken: Vec<Option<T>> = hits.drain(..).map(Some).collect();
    order.into_iter().filter_map(|h| taken[h].take()).collect()
}
