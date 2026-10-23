//! Routing a question to one line of advice ([`crate::advice::get`]): which lines the routing model is shown, and
//! which line its reply names.
//!
//! **The shortlist.** Each line costs every routing call about 125 tokens, and the lines grow with the skill
//! library: about 0.29 skills per source compiled, so a year of an org's merged PRs (about 18,000 episodes) makes
//! about 5,000 skills, some 650k tokens a call, past the routing model's context. So above
//! `MEMSTORE_ADVICE_ROUTE_SHORTLIST` lines (default [`SHORTLIST`], 60; `0` never shortlists) the lines are first
//! ranked against the question as memstore's search ranks facts: BM25 over the words its full-text index keeps
//! (stemmed, stop words out), and the embeddings' cosine similarity, fused by reciprocal rank
//! ([`crate::search::RRF_K`]). The router is then shown the best 60, in their own order. Situations learned from
//! runs and compiled skills compete on the one list. Ranking adds no model call: the question is embedded once,
//! as a search's is, and the lines' vectors are kept by their text (the search's tail cache), so a library is
//! embedded once, not per call. Ties go to the earlier line, so the same question on the same library is shown the
//! same lines. With no embedder (it fails, or the lines' vectors aren't back within [`EMBED_WAIT`]), the ranking is
//! by keyword alone; after a failure the embedder is left alone for [`EMBED_REST`]. At or below the threshold
//! nothing changes: the router sees every line, as it did. On a library compiled from one repository's merged PRs (90
//! skills, 24 later PRs asked about, the local embedder), the 60 shown held all 21 skills judged relevant, and the
//! best 20 held one for every PR that had one; the routing call went from about 12,200 input tokens to 8,500.
//!
//! **Reading the reply.** Routing models (Claude Haiku 5.5 above all) often name a line other than by its key:
//! by its readable name, with or without the audience hash (`strip nul bytes before postgres writes~fb51f146` for
//! `skill:strip-nul-bytes-before-postgres-writes~fb51f146`), without `skill:`, or with a paragraph
//! after the key that quotes other things in backticks (a file the question names). [`named_line`] takes, in
//! turn: the key as written; the whole reply, its first line and its last line, each as a name; then each span
//! the reply quotes (backticks, then double quotes), the last first. A name matches a line by its key, its key
//! without `skill:` or (a situation's) without `<category>/`, its readable name, or any of these without `~<hash>`,
//! compared as lowercase words (spaces, dashes and underscores alike). A name that matches more than one line names
//! none of them; `none` names none.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

/// Routing lines above which the router is shown only the ones that rank best for the question, and how many it is
/// then shown.
pub const SHORTLIST: usize = 60;
/// How long a routing call waits for the lines' vectors before ranking by keyword alone. The embedding goes on
/// without it, so the next call finds them in the cache.
pub const EMBED_WAIT: Duration = Duration::from_secs(10);
/// After the embedder fails, routing ranks by keyword alone this long before asking it again.
pub const EMBED_REST: Duration = Duration::from_secs(60);
/// BM25's parameters, as the full-text index has them.
const K1: f32 = 1.2;
const B: f32 = 0.75;
/// When the embedder last failed a routing call.
static EMBED_FAILED: Mutex<Option<Instant>> = Mutex::new(None);
/// Each line's words as the full-text index would keep them, by its text, so the next call doesn't stem the
/// library again. Cleared when it passes STEMS_MAX lines.
static STEMS: LazyLock<Mutex<HashMap<String, Arc<HashSet<String>>>>> =
    LazyLock::new(Default::default);
const STEMS_MAX: usize = 50_000;

/// `MEMSTORE_ADVICE_ROUTE_SHORTLIST`: shortlist above this many lines, to this many (default [`SHORTLIST`]); `0`
/// never shortlists.
pub fn shortlist_size() -> usize {
    std::env::var("MEMSTORE_ADVICE_ROUTE_SHORTLIST")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(SHORTLIST)
}

/// How a routing call was shortlisted: the lines it had, how many the router was shown, and what ranked them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Shortlist {
    pub lines: usize,
    pub shown: usize,
    /// `"keyword+embedding"`, `"keyword"` when there were no vectors, or `"none"` when there was nothing to rank (no
    /// more lines than are shown).
    pub by: &'static str,
}

/// The `k` lines (by their `texts`) that rank best for `question`, as indexes in their own order, and how they
/// were ranked. All of them, in order, when there are `k` or fewer.
pub async fn shortlist(question: &str, texts: &[String], k: usize) -> (Vec<usize>, Shortlist) {
    let n = texts.len();
    let kept = |order: Vec<usize>, by| {
        let shown = order.len();
        (
            order,
            Shortlist {
                lines: n,
                shown,
                by,
            },
        )
    };
    if n <= k {
        return kept((0..n).collect(), "none");
    }
    // Keyword: BM25 over the question's informative words, as the full-text index holds them. In order, so the sums
    // (and the ranking) come out the same every time.
    let words: Vec<String> = crate::search::terms(question)
        .into_iter()
        .filter(|t| crate::search::informative(t))
        .collect();
    let q: BTreeSet<String> = crate::search::stems(&words.join(" ")).into_iter().collect();
    let docs: Vec<Arc<HashSet<String>>> = texts.iter().map(|t| stems(t)).collect();
    let avg = (docs.iter().map(|d| d.len()).sum::<usize>() as f32 / n as f32).max(1.0);
    let idf: Vec<(&String, f32)> = q
        .iter()
        .map(|t| {
            let df = docs.iter().filter(|d| d.contains(t)).count() as f32;
            (t, (1.0 + (n as f32 - df + 0.5) / (df + 0.5)).ln())
        })
        .filter(|(_, idf)| *idf > 0.0)
        .collect();
    let bm25: Vec<f32> = docs
        .iter()
        .map(|d| {
            let norm = K1 * (1.0 - B + B * d.len() as f32 / avg);
            idf.iter()
                .filter(|(t, _)| d.contains(*t))
                .map(|(_, idf)| idf * (K1 + 1.0) / (1.0 + norm))
                .sum()
        })
        .collect();
    let mut score = vec![0.0f32; n];
    let mut by_words: Vec<usize> = (0..n).filter(|&i| bm25[i] > 0.0).collect();
    by_words.sort_by(|&a, &b| bm25[b].total_cmp(&bm25[a]).then(a.cmp(&b)));
    for (r, &i) in by_words.iter().enumerate() {
        score[i] += 1.0 / (crate::search::RRF_K + r as f32);
    }
    // Meaning: cosine similarity of unit vectors, ranked over every line.
    let vectors = vectors(question, texts).await;
    if let Some((qv, vs)) = &vectors {
        let sim: Vec<f32> = vs
            .iter()
            .map(|v| v.iter().zip(qv).map(|(a, b)| a * b).sum())
            .collect();
        let mut by_meaning: Vec<usize> = (0..n).collect();
        by_meaning.sort_by(|&a, &b| sim[b].total_cmp(&sim[a]).then(a.cmp(&b)));
        for (r, &i) in by_meaning.iter().enumerate() {
            score[i] += 1.0 / (crate::search::RRF_K + r as f32);
        }
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        score[b]
            .total_cmp(&score[a])
            .then(bm25[b].total_cmp(&bm25[a]))
            .then(a.cmp(&b))
    });
    order.truncate(k);
    order.sort_unstable();
    let by = if vectors.is_some() {
        "keyword+embedding"
    } else {
        "keyword"
    };
    kept(order, by)
}

/// `text`'s words as the full-text index holds them, from the cache when they are there.
fn stems(text: &str) -> Arc<HashSet<String>> {
    if let Some(s) = STEMS.lock().unwrap().get(text) {
        return s.clone();
    }
    let s = Arc::new(crate::search::stems(text));
    let mut cache = STEMS.lock().unwrap();
    if cache.len() >= STEMS_MAX {
        cache.clear();
    }
    cache.insert(text.to_string(), s.clone());
    s
}

/// The question's vector and each line's, unit length, if the embedder gives them within [`EMBED_WAIT`]. The
/// embedding runs as its own task: one that outlasts the wait still fills the cache for the next call.
async fn vectors(question: &str, texts: &[String]) -> Option<(Vec<f32>, Vec<Vec<f32>>)> {
    if EMBED_FAILED
        .lock()
        .unwrap()
        .is_some_and(|t| t.elapsed() < EMBED_REST)
    {
        return None;
    }
    let (q, texts) = (question.to_string(), texts.to_vec());
    let job = tokio::spawn(async move {
        let got = async {
            let q = crate::search::embed_text(&q).await?;
            let vs = crate::search::embed_tail(&texts).await?;
            anyhow::Ok((q, vs))
        }
        .await;
        if let Err(e) = &got {
            *EMBED_FAILED.lock().unwrap() = Some(Instant::now());
            eprintln!(
                "advice: routing ranks its lines by keyword alone for {}s: the embedder failed ({e:#})",
                EMBED_REST.as_secs()
            );
        }
        got.ok()
    });
    match tokio::time::timeout(EMBED_WAIT, job).await {
        Ok(Ok(v)) => v,
        Ok(Err(_)) => None,
        Err(_) => {
            eprintln!(
                "advice: this routing call ranks its lines by keyword alone: their vectors weren't back within {}s",
                EMBED_WAIT.as_secs()
            );
            None
        }
    }
}

/// Which of `lines` the routing model's `reply` names, if one. Each line is its key and the readable names the
/// router was shown for it (a situation's `category: situation` and `situation`, a skill's slug in words). See the
/// module's doc for the forms a name may take; a name more than one line answers to names none of them.
pub fn named_line(lines: &[(String, Vec<String>)], reply: &str) -> Option<usize> {
    let reply = reply.trim();
    if let Some(i) = lines.iter().position(|(k, _)| k == reply) {
        return Some(i);
    }
    let names: Vec<BTreeSet<String>> = lines.iter().map(|(k, n)| names(k, n)).collect();
    // The one line `said` names, if it names exactly one.
    let one = |said: &str| -> Option<usize> {
        let said = bare(said);
        if let Some(i) = lines.iter().position(|(k, _)| k == said) {
            return Some(i);
        }
        for form in [canon(said), canon(said.rsplit('/').next().unwrap_or(said))] {
            if form.is_empty() {
                continue;
            }
            let mut hits = names
                .iter()
                .enumerate()
                .filter(|(_, n)| n.contains(&form))
                .map(|(i, _)| i);
            match (hits.next(), hits.next()) {
                (Some(i), None) => return Some(i),
                (Some(_), Some(_)) => return None,
                _ => {}
            }
        }
        None
    };
    let said: Vec<&str> = reply
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    for s in [
        reply,
        said.first().copied().unwrap_or_default(),
        said.last().copied().unwrap_or_default(),
    ] {
        if bare(s).eq_ignore_ascii_case("none") {
            return None;
        }
        if let Some(i) = one(s) {
            return Some(i);
        }
    }
    let ticks: Vec<&str> = reply.split('`').skip(1).step_by(2).collect();
    let mut quotes = vec![];
    for (open, close) in [('"', '"'), ('“', '”')] {
        let mut rest = reply;
        while let Some(a) = rest.find(open) {
            let after = &rest[a + open.len_utf8()..];
            let Some(b) = after.find(close) else {
                break;
            };
            quotes.push(&after[..b]);
            rest = &after[b + close.len_utf8()..];
        }
    }
    ticks
        .iter()
        .rev()
        .chain(quotes.iter().rev())
        .find_map(|s| one(s))
}

/// What a line answers to, each as [`canon`] writes it: its key; without `skill:`; its last part (a skill's slug,
/// a situation without its category); its readable names; and the last part and names without `~<hash>`.
fn names(key: &str, readable: &[String]) -> BTreeSet<String> {
    let bare = key.strip_prefix(crate::advice::SKILL).unwrap_or(key);
    let last = bare.rsplit('/').next().unwrap_or(bare);
    let mut out: BTreeSet<String> = [key, bare, last].into_iter().map(canon).collect();
    for n in std::iter::once(last).chain(readable.iter().map(String::as_str)) {
        out.insert(canon(n));
        if let Some((name, _hash)) = n.rsplit_once('~') {
            out.insert(canon(name));
        }
    }
    out.remove("");
    out
}

/// A name as lowercase words joined by `-`: `Strip NUL bytes~fb51` and `strip-nul-bytes-fb51` are one name.
fn canon(s: &str) -> String {
    let mut out = String::new();
    for w in s
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        if !out.is_empty() {
            out.push('-');
        }
        out.extend(w.chars().flat_map(char::to_lowercase));
    }
    out
}

/// A name without what wraps it: whitespace, a list marker, backticks, quotes, bold, a closing period or colon.
fn bare(s: &str) -> &str {
    let s = s.trim();
    let s = s
        .strip_prefix("- ")
        .or_else(|| s.strip_prefix("* "))
        .unwrap_or(s);
    s.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '"' | '\'' | '*' | '.' | ',' | ':' | '“' | '”' | '‘' | '’'
            )
    })
}
