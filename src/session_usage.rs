//! What a session's model calls used: per model, the tokens read (uncached, written to the cache, read from it) and
//! written, and how many calls; and how many tools its agent called. Counts alone, sent by the hook client at the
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
/// The longest model name kept.
const MODEL_MAX: usize = 100;
/// More tokens than any one session could use, in any one count: a count past it is refused, not kept.
const TOKENS_MAX: u64 = 1 << 40;

/// One model's share of a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    /// Input tokens read at the full rate (not cached).
    pub input: u64,
    /// Input tokens written to the prompt cache.
    pub cache_write: u64,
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
}

/// A session's usage.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// By model id, as the harness names it.
    pub models: BTreeMap<String, ModelUsage>,
    pub tool_calls: u64,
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
}

fn refuse(m: &str) -> anyhow::Error {
    Refused(format!("usage: {m}")).into()
}

/// `end_session`'s `usage`: none when absent or null; refused when it isn't `{models: {<model>: {input, cache_write,
/// cache_read, output, calls}}, tool_calls}` with whole numbers, at most [`MODELS_MAX`] models.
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
        ..Default::default()
    };
    for (name, m) in models {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > MODEL_MAX || !m.is_object() {
            return Err(refuse("each model is a name and its counts"));
        }
        out.models.insert(
            name.to_string(),
            ModelUsage {
                input: count(m, "input")?,
                cache_write: count(m, "cache_write")?,
                cache_read: count(m, "cache_read")?,
                output: count(m, "output")?,
                calls: count(m, "calls")?,
            },
        );
    }
    Ok((!out.models.is_empty()).then_some(out))
}
