//! What a session's model calls cost at list price ([`cost`]), from a small table of Claude models' prices per million
//! tokens: input, written to the prompt cache (5-minute), read from it, and output. Dated ([`PRICED_AS`]) so a figure
//! built on it says when its prices were current. A model it doesn't name is left unpriced, and counted as such.
//!
//! List prices: an org with a discount paid less, so a difference in cost reads high for it. Cache writes are priced
//! at the 5-minute rate, except those its usage says were kept for an hour (`cache_write_1h`), at twice the input
//! rate; a client that doesn't split them reads low where its harness writes for an hour.
//!
//! A Claude Code run (the plugin's, or an Agent SDK program's) is priced from its transcript, and the harness makes
//! one background call per run that its transcript never records: a small Haiku call (about 1,200 tokens in and 15
//! out, $0.00013 at list price) whatever the run's own model. So such a session reads that much under the SDK's own
//! `total_cost_usd`: about a tenth of a percent of a Sonnet run, more of a tiny Haiku one. Every call the transcript
//! records is priced as the SDK prices it.

use serde_json::{Value, json};

use crate::session_usage::{ModelUsage, Usage};

/// When the table's prices were current.
pub const PRICED_AS: &str = "2026-11-03";

/// Dollars per million tokens: input, cache write (5-minute), cache read, output. A write kept for an hour costs
/// twice the input rate ([`HOUR_WRITE`]).
#[derive(Clone, Copy, Debug)]
pub struct Price {
    pub input: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    pub output: f64,
}

/// A cache write kept for an hour, as a multiple of the input rate (five minutes' is the table's `cache_write`).
const HOUR_WRITE: f64 = 2.0;

const fn p(input: f64, cache_write: f64, cache_read: f64, output: f64) -> Price {
    Price {
        input,
        cache_write,
        cache_read,
        output,
    }
}

/// By model id prefix; the longest prefix that matches wins (`claude-fable-5-1` over `claude-fable-5`), so a dated
/// or suffixed id (`…[1m]`) is priced as its model.
const TABLE: &[(&str, Price)] = &[
    ("claude-fable-5-2", p(8.0, 10.0, 0.20, 40.0)),
    ("claude-mythos-5-2", p(8.0, 10.0, 0.20, 40.0)),
    ("claude-fable-5-1", p(10.0, 12.5, 0.25, 50.0)),
    ("claude-mythos-5-1", p(10.0, 12.5, 0.25, 50.0)),
    ("claude-fable-5", p(10.0, 12.5, 1.0, 50.0)),
    ("claude-mythos-5", p(10.0, 12.5, 1.0, 50.0)),
    ("claude-opus-5-5", p(4.0, 5.0, 0.20, 20.0)),
    ("claude-opus-5", p(5.0, 6.25, 0.50, 25.0)),
    ("claude-opus-4-8", p(5.0, 6.25, 0.50, 25.0)),
    ("claude-opus-4-7", p(5.0, 6.25, 0.50, 25.0)),
    ("claude-opus-4-6", p(5.0, 6.25, 0.50, 25.0)),
    ("claude-sonnet-5-5", p(2.0, 2.5, 0.10, 10.0)),
    ("claude-sonnet-5", p(2.0, 2.5, 0.20, 10.0)),
    ("claude-sonnet-4-6", p(3.0, 3.75, 0.30, 15.0)),
    // Up to 100K tokens a prompt; a longer prompt's higher rate isn't told apart.
    ("claude-haiku-5-5", p(0.10, 0.125, 0.01, 0.50)),
    ("claude-haiku-4-5", p(1.0, 1.25, 0.10, 5.0)),
];

/// The price of `model`, if the table names it.
pub fn price(model: &str) -> Option<Price> {
    let model = model.trim().to_ascii_lowercase();
    TABLE
        .iter()
        .filter(|(prefix, _)| model.starts_with(prefix))
        .max_by_key(|(prefix, _)| prefix.len())
        .map(|(_, p)| *p)
}

/// What `usage` cost in dollars, and whether every model in it was priced. A model the table doesn't name adds
/// nothing: its session reads as unpriced.
pub fn cost(usage: &Usage) -> (f64, bool) {
    let mut dollars = 0.0;
    let mut all = true;
    for (model, u) in &usage.models {
        match model_cost(model, u) {
            Some(c) => dollars += c,
            None => all = false,
        }
    }
    (dollars, all)
}

/// What one model's share of a session cost in dollars; none where the table doesn't price it. The sum of its
/// [`model_cost_by`] parts.
pub fn model_cost(model: &str, u: &ModelUsage) -> Option<f64> {
    model_cost_by(model, u).map(|c| c.input + c.cache_write + c.cache_read + c.output)
}

/// What one model's share of a session cost in dollars, by kind of token: a [`Price`]'s fields read as dollars
/// spent rather than dollars per million tokens. None where the table doesn't price it.
pub fn model_cost_by(model: &str, u: &ModelUsage) -> Option<Price> {
    let p = price(model)?;
    // To the billionth of a dollar, where every price in the table lands (its finest step is a tenth of a cent a
    // million tokens): 34,344,934 tokens at $0.20 read 6.8689868, not 6.868986800000001.
    let dollars = |tokens: u64, per_m: f64| (tokens as f64 * per_m * 1e3).round() / 1e9;
    let hour = u.cache_write_1h.min(u.cache_write);
    Some(Price {
        input: dollars(u.input, p.input),
        cache_write: dollars(u.cache_write - hour, p.cache_write)
            + dollars(hour, p.input * HOUR_WRITE),
        cache_read: dollars(u.cache_read, p.cache_read),
        output: dollars(u.output, p.output),
    })
}

/// `usage` as a page shows it: `{tokens, cost_usd, priced, models: {<model>: {input, cache_write, cache_read, output,
/// calls, cost_usd, cost_by?}}, tool_calls, tool_errors, turns, tools?}`. `cost_usd` only where every model in it has a
/// list price (`priced`), as a part-priced sum would read low; a model's own `cost_usd` is null where it has none, and
/// its `cost_by` (`{input, cache_write, cache_read, output}` in dollars, adding up to its `cost_usd`) left out. `turns`
/// are its model calls; `tools` only where its client sent them.
pub fn summary(usage: &Usage) -> Value {
    let (dollars, all) = cost(usage);
    let models: serde_json::Map<String, Value> = usage
        .models
        .iter()
        .map(|(m, x)| {
            let mut v = json!({"input": x.input, "cache_write": x.cache_write, "cache_read": x.cache_read,
                               "output": x.output, "calls": x.calls, "cost_usd": model_cost(m, x)});
            if let Some(c) = model_cost_by(m, x) {
                v["cost_by"] = json!({"input": c.input, "cache_write": c.cache_write,
                                      "cache_read": c.cache_read, "output": c.output});
            }
            (m.clone(), v)
        })
        .collect();
    let mut v = json!({"tokens": usage.tokens(), "cost_usd": all.then_some(dollars), "priced": all,
                       "models": models, "tool_calls": usage.tool_calls, "tool_errors": usage.tool_errors,
                       "turns": usage.calls()});
    if !usage.tools.is_empty() {
        v["tools"] = json!(usage.tools);
    }
    v
}
