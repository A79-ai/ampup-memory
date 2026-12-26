//! What a session's model calls cost at list price ([`cost`]), per million tokens: input, written to the prompt cache
//! (5-minute), read from it, and output. Prices are OpenRouter's public list, which carries each maker's own, read once
//! a day ([`refresh`]); a small table here stands in for the models it holds until then, and where a server doesn't
//! read it (`AMPUP_MEMORY_PRICES=off`, a person's own local one). Dated ([`priced_as`]) so a figure built on them says
//! when they were current. A model neither names is left unpriced, and counted as such: never priced as another version.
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

use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use crate::session_usage::{ModelUsage, Usage};

/// When the table's prices were current.
const TABLE_AS: &str = "2026-12-25";
/// Every model's price, as each maker lists it: read with no key, and told nothing.
const FEED: &str = "https://openrouter.ai/api/v1/models";
/// How often it is read, and how soon again after it couldn't be.
const EVERY: Duration = Duration::from_secs(24 * 3600);
const AGAIN: Duration = Duration::from_secs(1800);

/// The prices last read, by [`plain`] name, and the day.
struct Listed {
    on: String,
    prices: HashMap<String, Price>,
}
static LISTED: LazyLock<RwLock<Option<Listed>>> = LazyLock::new(Default::default);

/// When the prices were current.
pub fn priced_as() -> String {
    let l = LISTED.read().unwrap_or_else(|e| e.into_inner());
    l.as_ref().map_or_else(|| TABLE_AS.into(), |l| l.on.clone())
}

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

/// By model, as [`plain`] names it.
const TABLE: &[(&str, Price)] = &[
    ("claude-fable-5-2", p(8.0, 10.0, 0.20, 40.0)),
    ("claude-mythos-5-2", p(8.0, 10.0, 0.20, 40.0)),
    ("claude-fable-5-1", p(10.0, 12.5, 0.25, 50.0)),
    ("claude-mythos-5-1", p(10.0, 12.5, 0.25, 50.0)),
    ("claude-fable-5", p(10.0, 12.5, 1.0, 50.0)),
    ("claude-mythos-5", p(10.0, 12.5, 1.0, 50.0)),
    ("claude-opus-5-6", p(4.0, 5.0, 0.20, 20.0)),
    ("claude-opus-5-5", p(4.0, 5.0, 0.20, 20.0)),
    ("claude-opus-5", p(5.0, 6.25, 0.50, 25.0)),
    ("claude-opus-4-8", p(5.0, 6.25, 0.50, 25.0)),
    ("claude-opus-4-7", p(5.0, 6.25, 0.50, 25.0)),
    ("claude-opus-4-6", p(5.0, 6.25, 0.50, 25.0)),
    ("claude-sonnet-5-6", p(2.0, 2.5, 0.10, 10.0)),
    ("claude-sonnet-5-5", p(2.0, 2.5, 0.10, 10.0)),
    ("claude-sonnet-5", p(2.0, 2.5, 0.20, 10.0)),
    ("claude-sonnet-4-6", p(3.0, 3.75, 0.30, 15.0)),
    // Up to 100K tokens a prompt; a longer prompt's higher rate isn't told apart, here or for a model of another maker.
    ("claude-haiku-5-5", p(0.10, 0.125, 0.01, 0.50)),
    ("claude-haiku-4-5", p(1.0, 1.25, 0.10, 5.0)),
];

/// A model's name with what says nothing of its price left out: its maker (`anthropic/`), the date it was built, an
/// alias's `-latest` and a suffix in brackets (`[1m]`), in lower case and with dashes for dots (`gpt-6.1-sol` is
/// `gpt-6-1-sol`). Anything else in it (`-pro`, `-fast`, another version) is another model.
fn plain(model: &str) -> String {
    let m = model.trim().to_ascii_lowercase().replace('.', "-");
    let m = m.rsplit('/').next().unwrap_or_default();
    let m = m.split(['[', '@']).next().unwrap_or_default();
    let m = m.strip_suffix("-latest").unwrap_or(m);
    // `-20260115`, `-2026-01-15`.
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = m.split('-').collect();
    let cut = match parts.as_slice() {
        [head @ .., y, mo, d]
            if !head.is_empty() && digits(y, 4) && digits(mo, 2) && digits(d, 2) =>
        {
            3
        }
        [head @ .., d] if !head.is_empty() && digits(d, 8) => 1,
        _ => 0,
    };
    parts[..parts.len() - cut].join("-")
}

/// The price of `model`, where it is known.
pub fn price(model: &str) -> Option<Price> {
    let model = plain(model);
    let listed = LISTED.read().unwrap_or_else(|e| e.into_inner());
    listed
        .as_ref()
        .and_then(|l| l.prices.get(&model).copied())
        .or_else(|| in_table(&model))
}

fn in_table(plain: &str) -> Option<Price> {
    TABLE.iter().find(|(m, _)| *m == plain).map(|(_, p)| *p)
}

/// Reads the prices now and once a day after, for as long as the server runs. One that can't be read (no way out to
/// the internet, say) leaves those there were.
pub async fn refresh() {
    let mut said = false;
    loop {
        let wait = match read().await {
            Ok(n) => {
                if !said {
                    eprintln!("prices: {n} models' list prices read from {FEED}");
                }
                said = true;
                EVERY
            }
            Err(e) => {
                if !said {
                    eprintln!("prices: {FEED} couldn't be read, so the built-in ones stand: {e:#}");
                }
                said = true;
                AGAIN
            }
        };
        tokio::time::sleep(wait).await;
    }
}

async fn read() -> Result<usize> {
    let v: Value = crate::deployment::client()
        .get(FEED)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let prices = listed(&v).context("not a list of models")?;
    let n = prices.len();
    // A list cut short, or of another shape, is not taken over a good one.
    ensure!(n >= 50, "only {n} models with a price");
    *LISTED.write().unwrap_or_else(|e| e.into_inner()) = Some(Listed {
        on: chrono::Utc::now().format("%Y-%m-%d").to_string(),
        prices,
    });
    Ok(n)
}

/// The prices a list holds. Left out: a cheaper way to run a model (`:batch`, `:free`), one with no price, and one
/// priced so far from the table's that the list is likelier wrong than the maker's price changed.
fn listed(v: &Value) -> Option<HashMap<String, Price>> {
    let mut out = HashMap::new();
    for m in v["data"].as_array()? {
        let Some(id) = m["id"]
            .as_str()
            .filter(|i| !i.contains(':') && !i.starts_with('~'))
        else {
            continue;
        };
        let per_m = |k: &str| {
            let n = m["pricing"][k].as_str()?.parse::<f64>().ok()? * 1e6;
            // To the millionth of a dollar, as `0.0000002` a token isn't exactly $0.20 a million.
            (n.is_finite() && (0.0..=1000.0).contains(&n)).then_some((n * 1e6).round() / 1e6)
        };
        let (Some(input), Some(output)) = (per_m("prompt"), per_m("completion")) else {
            continue;
        };
        if input <= 0.0 || output <= 0.0 {
            continue;
        }
        // Where it lists no price of its own for a cache's tokens, they cost what any other does.
        let price = Price {
            input,
            cache_write: per_m("input_cache_write").unwrap_or(input),
            cache_read: per_m("input_cache_read").unwrap_or(input),
            output,
        };
        let name = plain(id);
        let near = |a: f64, b: f64| a <= b * 4.0 && b <= a * 4.0;
        if in_table(&name).is_some_and(|t| !near(t.input, input) || !near(t.output, output)) {
            continue;
        }
        out.entry(name).or_insert(price);
    }
    Some(out)
}

/// What `usage` cost in dollars, and whether every model in it was priced. A model with no known price adds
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

/// What one model's share of a session cost in dollars; none where its price isn't known. The sum of its
/// [`model_cost_by`] parts.
pub fn model_cost(model: &str, u: &ModelUsage) -> Option<f64> {
    model_cost_by(model, u).map(|c| c.input + c.cache_write + c.cache_read + c.output)
}

/// What one model's share of a session cost in dollars, by kind of token: a [`Price`]'s fields read as dollars
/// spent rather than dollars per million tokens. None where its price isn't known.
pub fn model_cost_by(model: &str, u: &ModelUsage) -> Option<Price> {
    let p = price(model)?;
    // To the billionth of a dollar, where every list price lands (the finest step is a tenth of a cent a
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
