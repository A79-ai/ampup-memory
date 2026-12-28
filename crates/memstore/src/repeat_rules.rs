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
//! person.
//!
//! Apart from the readout's count, a rule is told *despite the team's* when the team already had a rule that covers it
//! when the session began, whoever told either: the grading step finds the nearest one and how likely it covers the
//! rule ([`crate::keep::team_covers`]), kept with the grades, and it counts from [`crate::keep::COVERS_AT`] on, once a
//! session for each of the team's rules however often the person said it there. Over
//! the sessions so checked alone: one graded before the check, or while no model could be asked, is in neither count.
//! It was *handed* when the session was given that very rule and the person told it after the message that opened the
//! session, which is when a session is first given its rules.
//!
//! People's sessions only: a program's (`crate::sessions::automated`) are left out. Counts alone leave here,
//! never a rule's words.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::Value;

use crate::advice_lookups::{Lookup, outcome};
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
    /// Whether its rules were compared with the team's.
    pub team_checked: bool,
    /// The team's rules told again in it, each once, and of those, the ones the session had been handed.
    pub team_repeats: u64,
    pub team_handed: u64,
}

/// Whether `lookups` say their session was handed the team's rule `id`.
fn handed(lookups: &[std::sync::Arc<Lookup>], id: &str) -> bool {
    lookups
        .iter()
        .filter(|l| l.outcome == outcome::TEAM_SHARED)
        .filter_map(|l| l.shared.as_ref())
        .any(|ids| ids.iter().any(|i| i == id))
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
        p.team_checked = t["team_checked"] == true;
        let who = crate::auth::acl::norm_id(&l.asker);
        // Each of the team's rules told in it, once however often, and whether any telling came after it was handed.
        let mut again: BTreeMap<&str, bool> = BTreeMap::new();
        for g in t["graded"].as_array().into_iter().flatten() {
            let Some(rule) = g["rule"].as_str().map(str::trim).filter(|r| !r.is_empty()) else {
                continue;
            };
            p.rules += 1;
            if g["team"]["p"].as_f64().unwrap_or(0.0) >= crate::keep::COVERS_AT
                && let Some(id) = g["team"]["id"].as_str()
            {
                *again.entry(id).or_default() |= g["opening"] != true && handed(&s.lookups, id);
            }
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
        p.team_repeats = again.len() as u64;
        p.team_handed = again.values().filter(|h| **h).count() as u64;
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
