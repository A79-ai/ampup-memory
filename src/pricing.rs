//! What a session's model calls cost at list price ([`cost`]), from a small table of Claude models' prices per million
//! tokens: input, written to the prompt cache (5-minute), read from it, and output. Dated ([`PRICED_AS`]) so a figure
//! built on it says when its prices were current. A model it doesn't name is left unpriced, and counted as such.
//!
//! List prices: an org with a discount paid less, so a difference in cost reads high for it. Cache writes are priced
//! at the 5-minute rate (a session's usage doesn't split them by duration), which reads low where a harness writes
//! for an hour; both arms of a comparison are priced alike.

use crate::session_usage::Usage;

/// When the table's prices were current.
pub const PRICED_AS: &str = "2026-11-03";

/// Dollars per million tokens: input, cache write (5-minute), cache read, output.
#[derive(Clone, Copy, Debug)]
pub struct Price {
    pub input: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    pub output: f64,
}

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
        match price(model) {
            Some(p) => {
                dollars += (u.input as f64 * p.input
                    + u.cache_write as f64 * p.cache_write
                    + u.cache_read as f64 * p.cache_read
                    + u.output as f64 * p.output)
                    / 1e6;
            }
            None => all = false,
        }
    }
    (dollars, all)
}
