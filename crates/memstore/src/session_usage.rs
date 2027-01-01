//! What a session's model calls used: per model, the tokens read (uncached, written to the cache, read from it) and
//! written, and how many calls; and how many tools its agent called, how many of those calls failed, and each tool's
//! calls and failures (a client before it sent those last two leaves them out: none, not zero). Counts alone, sent by the hook client at the
//! session's end (`end_session`'s `usage`, read from the harness's own transcript) and kept on its row
//! ([`crate::qa_log::SessionPart::usage`]).
//!
//! It is what the org's savings estimate compares: what sessions served advice cost against the holdout's
//! ([`crate::sessions`]). Only the hook client's: an agent's own `end_session` can't say what it used (the server
//! drops `usage` from it, as it does `occurred_at`), so no session's cost is one an agent made up.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::runs::Refused;

/// The most models one session's usage may name.
const MODELS_MAX: usize = 16;
/// The most days one session's usage may be split by.
const DAYS_MAX: usize = 100;
/// The longest model name kept.
const MODEL_MAX: usize = 100;
/// More tokens than any one session could use, in any one count: a count past it is refused, not kept.
const TOKENS_MAX: u64 = 1 << 40;
/// The most tools one session's usage may name.
const TOOLS_MAX: usize = 64;
/// The longest tool name kept.
const TOOL_MAX: usize = 100;

/// One tool's calls in a session, and how many of them failed (its result an error).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUse {
    pub calls: u64,
    pub errors: u64,
}

/// One model's share of a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    /// Input tokens read at the full rate (not cached).
    pub input: u64,
    /// Input tokens written to the prompt cache.
    pub cache_write: u64,
    /// Of `cache_write`, those written for an hour rather than five minutes, at a higher rate; absent from older
    /// clients and stored usage, which priced every write at the five-minute rate.
    #[serde(default)]
    pub cache_write_1h: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read: u64,
    pub output: u64,
    /// Model calls (one per reply).
    pub calls: u64,
}

impl ModelUsage {
    /// Every token, read and written.
    pub fn tokens(&self) -> u64 {
        self.input + self.cache_write + self.cache_read + self.output
    }

    fn each(&mut self, n: &ModelUsage, f: fn(u64, u64) -> u64) {
        for (a, b) in [
            (&mut self.input, n.input),
            (&mut self.cache_write, n.cache_write),
            (&mut self.cache_write_1h, n.cache_write_1h),
            (&mut self.cache_read, n.cache_read),
            (&mut self.output, n.output),
            (&mut self.calls, n.calls),
        ] {
            *a = f(*a, b);
        }
    }

    pub fn add(&mut self, n: &ModelUsage) {
        self.each(n, u64::saturating_add);
    }
}

/// A session's usage.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// By model id, as the harness names it.
    pub models: BTreeMap<String, ModelUsage>,
    /// Of `models`, what the calls of each day (UTC) used, by its date: a session may go on for days. What no day here
    /// holds is of a day not known; empty where the client didn't say.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub days: BTreeMap<chrono::NaiveDate, BTreeMap<String, ModelUsage>>,
    pub tool_calls: u64,
    /// Of `tool_calls`, those whose result was an error; none where the client didn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_errors: Option<u64>,
    /// By tool, as the harness names it; empty where the client didn't say.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, ToolUse>,
    /// Of `tool_calls`, those that looked something up (a file read, a code or web search), counted by the client
    /// from the full calls before its transcript was shortened; none where the client didn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookups: Option<u64>,
    /// Of `lookups`, those the same tool made earlier in the session with the same input: work done twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookups_again: Option<u64>,
    /// The machine it was on, by the random id that machine's own totals go under ([`crate::local_usage`]), so the two
    /// are counted once; none where the client didn't say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

impl Usage {
    /// Every token, every model.
    pub fn tokens(&self) -> u64 {
        self.models.values().map(ModelUsage::tokens).sum()
    }

    /// Every model call.
    pub fn calls(&self) -> u64 {
        self.models.values().map(|m| m.calls).sum()
    }

    /// What each model used on each day: `began`, the day the session did, for what no day holds.
    pub fn by_day(
        &self,
        began: chrono::NaiveDate,
    ) -> BTreeMap<(chrono::NaiveDate, &str), ModelUsage> {
        let mut out: BTreeMap<(chrono::NaiveDate, &str), ModelUsage> = BTreeMap::new();
        let mut left = self.models.clone();
        for (day, models) in &self.days {
            for (m, u) in models {
                if let Some(l) = left.get_mut(m) {
                    l.each(u, u64::saturating_sub);
                    out.entry((*day, m)).or_default().add(u);
                }
            }
        }
        for m in self.models.keys() {
            if left[m] != ModelUsage::default() {
                out.entry((began, m)).or_default().add(&left[m]);
            }
        }
        out
    }
}

fn refuse(m: &str) -> anyhow::Error {
    Refused(format!("usage: {m}")).into()
}

/// `end_session`'s `usage`: none when absent or null; refused when it isn't `{models: {<model>: {input, cache_write,
/// cache_write_1h?, cache_read, output, calls}}, days?: {<YYYY-MM-DD>: <as models>}, tool_calls, tool_errors?, tools?: {<tool>: {calls, errors}}, lookups?,
/// lookups_again?}` with whole numbers, at
/// most [`MODELS_MAX`] models and [`TOOLS_MAX`] tools, and no more failures than calls.
pub fn parse(v: &Value) -> Result<Option<Usage>> {
    if v.is_null() {
        return Ok(None);
    }
    let count = |v: &Value, k: &str| -> Result<u64> {
        match &v[k] {
            Value::Null => Ok(0),
            n => n
                .as_u64()
                .filter(|n| *n <= TOKENS_MAX)
                .ok_or_else(|| refuse(&format!("{k} is a whole number"))),
        }
    };
    let models = v["models"]
        .as_object()
        .ok_or_else(|| refuse("models is an object of model → counts"))?;
    if models.len() > MODELS_MAX {
        return Err(refuse(&format!("at most {MODELS_MAX} models")));
    }
    let mut out = Usage {
        tool_calls: count(v, "tool_calls")?,
        tool_errors: match &v["tool_errors"] {
            Value::Null => None,
            _ => Some(count(v, "tool_errors")?),
        },
        ..Default::default()
    };
    if out.tool_errors.is_some_and(|e| e > out.tool_calls) {
        return Err(refuse("tool_errors is at most tool_calls"));
    }
    // Lookups, and of them those made before, said together or not at all.
    if !v["lookups"].is_null() {
        let (all, again) = (count(v, "lookups")?, count(v, "lookups_again")?);
        if all > out.tool_calls || again > all {
            return Err(refuse(
                "lookups is at most tool_calls, lookups_again at most lookups",
            ));
        }
        (out.lookups, out.lookups_again) = (Some(all), Some(again));
    }
    match &v["tools"] {
        Value::Null => {}
        Value::Object(tools) if tools.len() <= TOOLS_MAX => {
            for (name, t) in tools {
                let name = name.trim();
                let (calls, errors) = (count(t, "calls")?, count(t, "errors")?);
                if name.is_empty()
                    || name.chars().count() > TOOL_MAX
                    || !t.is_object()
                    || errors > calls
                {
                    return Err(refuse(
                        "each tool is a name and its calls and errors, no more errors than calls",
                    ));
                }
                out.tools
                    .insert(name.to_string(), ToolUse { calls, errors });
            }
        }
        _ => {
            return Err(refuse(&format!(
                "tools is an object of tool → counts, at most {TOOLS_MAX}"
            )));
        }
    }
    let used = |models: &serde_json::Map<String, Value>| -> Result<BTreeMap<String, ModelUsage>> {
        let mut out = BTreeMap::new();
        for (name, m) in models {
            let name = name.trim();
            if name.is_empty() || name.chars().count() > MODEL_MAX || !m.is_object() {
                return Err(refuse("each model is a name and its counts"));
            }
            let cache_write = count(m, "cache_write")?;
            let cache_write_1h = count(m, "cache_write_1h")?;
            if cache_write_1h > cache_write {
                return Err(refuse("cache_write_1h is at most cache_write"));
            }
            out.insert(
                name.to_string(),
                ModelUsage {
                    input: count(m, "input")?,
                    cache_write,
                    cache_write_1h,
                    cache_read: count(m, "cache_read")?,
                    output: count(m, "output")?,
                    calls: count(m, "calls")?,
                },
            );
        }
        Ok(out)
    };
    out.models = used(models)?;
    out.machine = match &v["machine"] {
        Value::Null => None,
        m => Some(
            m.as_str()
                .filter(|m| {
                    (1..=64).contains(&m.len())
                        && m.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                })
                .ok_or_else(|| refuse("machine is an id"))?
                .to_string(),
        ),
    };
    match &v["days"] {
        Value::Null => {}
        Value::Object(days) if days.len() <= DAYS_MAX => {
            let mut all: BTreeMap<String, ModelUsage> = BTreeMap::new();
            for (day, models) in days {
                let (Ok(date), Some(models)) = (
                    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d"),
                    models.as_object(),
                ) else {
                    return Err(refuse("each day is a date and its models' counts"));
                };
                let models = used(models)?;
                for (m, u) in &models {
                    all.entry(m.clone()).or_default().add(u);
                }
                out.days.insert(date, models);
            }
            // No day says more than the session used.
            let within = |m: &String, u: &ModelUsage| {
                out.models.get(m).is_some_and(|t| {
                    let mut most = *t;
                    most.each(u, u64::max);
                    most == *t
                })
            };
            if !all.iter().all(|(m, u)| within(m, u)) {
                return Err(refuse("days add up to at most models"));
            }
        }
        _ => {
            return Err(refuse(&format!(
                "days is an object of date → models, at most {DAYS_MAX}"
            )));
        }
    }
    Ok((!out.models.is_empty()).then_some(out))
}
