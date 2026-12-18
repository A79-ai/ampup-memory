//! **Repeat corrections**: a person tells their agent a standing rule a teammate already told theirs. The holdout
//! readout's secondary metric (`tools/dev/holdout-readout/repeats.py`, PLAN.md B1), counted the same way so Studio's
//! Overview and the readout never disagree.
//!
//! A *rule told* is a request the request grader (v5 or later) gave a `rule`: a correction that holds beyond its task,
//! or an always / never / from-now-on instruction, worded as one short instruction. The grader never sees the arm. A
//! rule is a *repeat* when a different person told a matching rule in a session that began earlier, in any arm, from
//! all the sessions kept. Two rules match when the cosine of their TF-IDF vectors over content words is at least
//! [`THRESHOLD`] (fixed by a hand check on pre-test rules: 13 of 19 pairs at 0.4 or more were the same lesson). A repeat
//! is *preventable* when at least [`PREVENTABLE`] other people told it earlier: only then can a team note reach the
//! person. People's sessions only: a program's (`crate::sessions::automated`) are left out. Counts alone leave here,
//! never a rule's words.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::Value;

use crate::qa_log::Logged;

/// The least cosine at which two rules are the same lesson.
pub const THRESHOLD: f64 = 0.4;
/// How many other people must have told a rule earlier for a team note to have been able to prevent its repeat.
pub const PREVENTABLE: usize = 2;
/// The first request grader that gives rules.
const MIN_GRADER: u64 = 5;

/// Words too common to tell two rules apart, and short words that do.
const COMMON: &[&str] = &[
    "this", "that", "these", "those", "with", "from", "into", "here", "there", "they", "them",
    "their", "have", "been", "were", "will", "would", "should", "when", "what", "which", "about",
    "only", "every", "always", "never", "make", "sure", "dont", "before", "after", "first", "then",
    "just", "also", "your", "user", "agent", "instead", "unless", "asked", "asks", "without",
];
const SHORT: &[&str] = &[
    "uv", "gh", "pr", "ci", "cd", "db", "ui", "ux", "qa", "vm", "k8s", "npm", "pnpm", "git", "sql",
    "api", "cli", "mcp", "env", "aws", "gcp", "llm", "sdk", "ssh", "pip", "tsc", "jest", "vite",
];

/// A rule's content words, as the readout reads them.
fn words(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .filter(|w| {
            w.bytes().any(|b| b.is_ascii_digit())
                || (w.len() >= 4 && !COMMON.contains(w))
                || SHORT.contains(w)
        })
        .map(
            |w| match w.len() > 4 && w.ends_with('s') && !w.ends_with("ss") {
                true => w[..w.len() - 1].to_string(),
                false => w.to_string(),
            },
        )
        .collect()
}

/// What one session part's rules came to.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct Told {
    /// Whether a grader that gives rules graded it: the sessions the rates are over.
    pub graded: bool,
    pub rules: u64,
    pub repeats: u64,
    pub preventable: u64,
}

/// The rules each part of `log` told, by its `answer_id`, with which were repeats.
pub fn of(log: &[std::sync::Arc<Logged>]) -> HashMap<String, Told> {
    let mut per: HashMap<String, Told> = HashMap::new();
    // Each rule: (when its session began, where in it, the part), who told it, and its words.
    type Item = ((i64, u64, String), String, Vec<String>);
    let mut items: Vec<Item> = vec![];
    for l in log {
        let Some(s) = l.session.as_ref() else {
            continue;
        };
        if crate::sessions::automated(l) {
            continue;
        }
        let Some(v) = s
            .verdicts
            .as_deref()
            .and_then(|v| serde_json::from_str::<Value>(v).ok())
        else {
            continue;
        };
        let t = &v["tasks"];
        if t["v"].as_u64().unwrap_or(0) < MIN_GRADER {
            continue;
        }
        let p = per.entry(l.answer_id.clone()).or_default();
        p.graded = true;
        let who = crate::auth::acl::norm_id(&l.asker);
        for g in t["graded"].as_array().into_iter().flatten() {
            let Some(rule) = g["rule"].as_str().map(str::trim).filter(|r| !r.is_empty()) else {
                continue;
            };
            p.rules += 1;
            items.push((
                (
                    l.asked_at,
                    g["at"].as_u64().unwrap_or(0),
                    l.answer_id.clone(),
                ),
                who.clone(),
                words(rule),
            ));
        }
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    // TF-IDF over every rule, each vector of unit length.
    let n = items.len() as f64;
    let mut df: HashMap<&str, f64> = HashMap::new();
    for (_, _, ws) in &items {
        for w in ws.iter().map(String::as_str).collect::<BTreeSet<_>>() {
            *df.entry(w).or_default() += 1.0;
        }
    }
    let vecs: Vec<BTreeMap<&str, f64>> = items
        .iter()
        .map(|(_, _, ws)| {
            let mut tf: BTreeMap<&str, f64> = BTreeMap::new();
            for w in ws {
                *tf.entry(w.as_str()).or_default() += 1.0;
            }
            let mut v: BTreeMap<&str, f64> = tf
                .into_iter()
                .map(|(w, c)| (w, (1.0 + c.ln()) * ((1.0 + n) / (1.0 + df[w])).ln()))
                .collect();
            let z = v.values().map(|x| x * x).sum::<f64>().sqrt();
            let z = if z > 0.0 { z } else { 1.0 };
            v.values_mut().for_each(|x| *x /= z);
            v
        })
        .collect();
    let mut index: HashMap<&str, Vec<usize>> = HashMap::new();
    for (j, v) in vecs.iter().enumerate() {
        for w in v.keys() {
            index.entry(w).or_default().push(j);
        }
    }
    for (i, v) in vecs.iter().enumerate() {
        let mut dots: HashMap<usize, f64> = HashMap::new();
        for (w, x) in v {
            for &j in index[w].iter().take_while(|&&j| j < i) {
                *dots.entry(j).or_default() += x * vecs[j][w];
            }
        }
        let tellers: BTreeSet<&str> = dots
            .into_iter()
            .filter(|&(j, c)| {
                c >= THRESHOLD && items[j].1 != items[i].1 && items[j].0.0 < items[i].0.0
            })
            .map(|(j, _)| items[j].1.as_str())
            .collect();
        if !tellers.is_empty() {
            let p = per.get_mut(&items[i].0.2).expect("its part");
            p.repeats += 1;
            p.preventable += (tellers.len() >= PREVENTABLE) as u64;
        }
    }
    per
}
