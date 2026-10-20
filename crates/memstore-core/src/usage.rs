//! Usage metering: what the deployment did each hour, for credits and billing.
//!
//! The server counts its operations as it serves them ([`METER`]): searches, asks (on the customer's own
//! model key or not), episodes ingested and their 4 KB units, agents' turns, reads by id, extraction tokens
//! by model family, and the distinct callers of all of these. The inventory count sets two gauges (facts
//! stored, bytes stored). Counters go in an hourly bucket, the hour named by its start (UTC).
//!
//! With telemetry on, the server sends the current hour's counters on the `usage` channel as they grow,
//! and each closed hour once more after it ends; the control plane replaces an hour's counters with each
//! send, so a resent hour is never billed twice. A closed hour is kept until the control plane takes it
//! (and for at most [`KEEP_DAYS`]). The book is written to the catalog (`memory_system.usage_hours`) every
//! few minutes and read back when the server starts, so a restart neither loses an hour's counts nor
//! sends them from zero.
//!
//! What a bucket keeps beside its counters is hashes of caller names (to count distinct callers across a
//! restart); they stay in the catalog, in the customer's account. Only the counts leave.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{LazyLock, Mutex};

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use schemars::JsonSchema;

/// Closed hours the control plane hasn't taken are kept this long, then dropped.
pub const KEEP_DAYS: i64 = 35;
/// An ingested body's unit: each started block of this many bytes is one.
pub const UNIT_BYTES: usize = 4096;

/// This process's book: the server counts into it and the telemetry loop sends from it.
pub static METER: LazyLock<Meter> = LazyLock::new(Meter::default);

/// An operation a caller made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Search,
    /// An `ask_memory` answer; `byok`: on the customer's own model key.
    Ask {
        byok: bool,
    },
    Turn,
    Read,
}

/// One hour as kept: its counters, the hashes of its callers, and whether the control plane took it after
/// it closed. What the catalog stores, as JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bucket {
    pub counters: UsageCounters,
    /// Callers' names, hashed ([`caller_hash`]): `active_seats` is how many.
    pub callers: BTreeSet<String>,
    /// The control plane took the hour's counters after the hour closed.
    pub acked: bool,
}

impl Bucket {
    fn usage(&self, hour: DateTime<Utc>) -> Usage {
        let mut counters = self.counters.clone();
        counters.active_seats = self.callers.len() as u64;
        Usage { hour, counters }
    }
}

#[derive(Default)]
struct Book {
    hours: BTreeMap<DateTime<Utc>, Bucket>,
    /// Hours changed since the book was last written.
    dirty: BTreeSet<DateTime<Utc>>,
    /// The last facts and bytes measured: a new hour starts from them.
    gauges: Option<(u64, u64)>,
}

impl Book {
    fn bucket(&mut self, hour: DateTime<Utc>) -> &mut Bucket {
        self.dirty.insert(hour);
        let gauges = self.gauges;
        self.hours.entry(hour).or_insert_with(|| {
            let mut b = Bucket::default();
            if let Some((facts, bytes)) = gauges {
                b.counters.facts_stored = facts;
                b.counters.storage_bytes = bytes;
            }
            b
        })
    }
}

/// The hourly book of what was used.
#[derive(Default)]
pub struct Meter {
    book: Mutex<Book>,
}

/// The start of the hour `t` is in.
pub fn hour_of(t: DateTime<Utc>) -> DateTime<Utc> {
    t.duration_trunc(TimeDelta::hours(1))
        .expect("an hour divides any time")
}

/// A caller's name as a bucket keeps it: the first 16 bytes of its sha256, in hex.
pub fn caller_hash(caller: &str) -> String {
    Sha256::digest(caller.as_bytes())[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// An ingested body's units: its started 4 KB blocks (an empty body is none).
pub fn units(bytes: usize) -> u64 {
    bytes.div_ceil(UNIT_BYTES) as u64
}

fn add(to: &mut UsageCounters, c: &UsageCounters) {
    to.searches += c.searches;
    to.asks += c.asks;
    to.asks_byok += c.asks_byok;
    to.ingested_episodes += c.ingested_episodes;
    to.ingested_units += c.ingested_units;
    to.turns += c.turns;
    to.reads += c.reads;
    for (f, n) in &c.extraction_tokens {
        *to.extraction_tokens.entry(*f).or_default() += n;
    }
}

impl Meter {
    /// `caller` made `op`, now.
    pub fn op(&self, op: Op, caller: &str) {
        self.op_at(Utc::now(), op, caller)
    }

    pub fn op_at(&self, now: DateTime<Utc>, op: Op, caller: &str) {
        let mut book = self.book.lock().unwrap();
        let b = book.bucket(hour_of(now));
        let c = &mut b.counters;
        match op {
            Op::Search => c.searches += 1,
            Op::Ask { byok: false } => c.asks += 1,
            Op::Ask { byok: true } => c.asks_byok += 1,
            Op::Turn => c.turns += 1,
            Op::Read => c.reads += 1,
        }
        b.callers.insert(caller_hash(caller));
    }

    /// Episodes with bodies of these sizes (bytes) were ingested, now.
    pub fn ingested(&self, bodies: impl IntoIterator<Item = usize>) {
        self.ingested_at(Utc::now(), bodies)
    }

    pub fn ingested_at(&self, now: DateTime<Utc>, bodies: impl IntoIterator<Item = usize>) {
        let mut book = self.book.lock().unwrap();
        let c = &mut book.bucket(hour_of(now)).counters;
        for b in bodies {
            c.ingested_episodes += 1;
            c.ingested_units += units(b);
        }
    }

    /// The extraction model `model` read and wrote `tokens`, now.
    pub fn tokens(&self, model: &str, tokens: u64) {
        self.tokens_at(Utc::now(), model, tokens)
    }

    pub fn tokens_at(&self, now: DateTime<Utc>, model: &str, tokens: u64) {
        if tokens == 0 {
            return;
        }
        let mut book = self.book.lock().unwrap();
        *book
            .bucket(hour_of(now))
            .counters
            .extraction_tokens
            .entry(ModelFamily::of(model))
            .or_default() += tokens;
    }

    /// The facts and bytes stored, as just measured: the current hour's gauges, and the next hours' until
    /// measured again.
    pub fn gauges(&self, facts: u64, bytes: u64) {
        self.gauges_at(Utc::now(), facts, bytes)
    }

    pub fn gauges_at(&self, now: DateTime<Utc>, facts: u64, bytes: u64) {
        let mut book = self.book.lock().unwrap();
        book.gauges = Some((facts, bytes));
        let c = &mut book.bucket(hour_of(now)).counters;
        c.facts_stored = facts;
        c.storage_bytes = bytes;
    }

    /// The current hour as it stands now.
    pub fn current(&self, now: DateTime<Utc>) -> Usage {
        let mut book = self.book.lock().unwrap();
        let hour = hour_of(now);
        book.bucket(hour).usage(hour)
    }

    /// What to send now, oldest first: every closed hour the control plane hasn't taken, then the current
    /// one. Hours older than [`KEEP_DAYS`] are dropped, and so are taken hours once written to the catalog.
    pub fn due(&self, now: DateTime<Utc>) -> Vec<Usage> {
        let mut book = self.book.lock().unwrap();
        let hour = hour_of(now);
        let oldest = hour - TimeDelta::days(KEEP_DAYS);
        let Book { hours, dirty, .. } = &mut *book;
        hours.retain(|h, b| *h >= oldest && !(b.acked && !dirty.contains(h)));
        dirty.retain(|h| *h >= oldest);
        book.bucket(hour);
        book.hours
            .iter()
            .filter(|(h, b)| **h == hour || !b.acked)
            .map(|(h, b)| b.usage(*h))
            .collect()
    }

    /// The control plane took `sent`, built at `built`. A closed hour sent after it closed, and unchanged
    /// since, is done: it isn't sent again.
    pub fn delivered(&self, sent: &[Usage], built: DateTime<Utc>) {
        let mut book = self.book.lock().unwrap();
        for u in sent {
            if u.hour + TimeDelta::hours(1) > built {
                continue;
            }
            if let Some(b) = book.hours.get_mut(&u.hour)
                && !b.acked
                && b.usage(u.hour) == *u
            {
                b.acked = true;
                book.dirty.insert(u.hour);
            }
        }
    }

    /// The hours changed since the book was last written, to write now. Handing them out marks them
    /// written: [`Meter::unwritten`] puts them back if the write fails.
    pub fn to_write(&self) -> Vec<(DateTime<Utc>, Bucket)> {
        let mut book = self.book.lock().unwrap();
        let dirty = std::mem::take(&mut book.dirty);
        dirty
            .into_iter()
            .filter_map(|h| book.hours.get(&h).map(|b| (h, b.clone())))
            .collect()
    }

    /// Writing these hours failed: they are written next time.
    pub fn unwritten(&self, hours: &[(DateTime<Utc>, Bucket)]) {
        let mut book = self.book.lock().unwrap();
        book.dirty.extend(hours.iter().map(|(h, _)| *h));
    }

    /// The book as the catalog kept it, merged into this one: an hour counted here since the server started
    /// adds to what was kept, its callers joined, and is sent again.
    pub fn restore(&self, kept: Vec<(DateTime<Utc>, Bucket)>, now: DateTime<Utc>) {
        let mut book = self.book.lock().unwrap();
        let book = &mut *book;
        let oldest = hour_of(now) - TimeDelta::days(KEEP_DAYS);
        for (hour, k) in kept {
            if hour < oldest || !Usage::on_the_hour(hour) {
                continue;
            }
            match book.hours.get_mut(&hour) {
                None => {
                    book.hours.insert(hour, k);
                }
                Some(b) => {
                    add(&mut b.counters, &k.counters);
                    if book.gauges.is_none() {
                        b.counters.facts_stored = k.counters.facts_stored;
                        b.counters.storage_bytes = k.counters.storage_bytes;
                    }
                    b.callers.extend(k.callers);
                    b.acked = false;
                    book.dirty.insert(hour);
                }
            }
        }
    }
}

/// Counts keyed by a closed set: a key outside it fails to read, and the schema says so.
pub type Counts<K> = std::collections::BTreeMap<K, u64>;

/// One hour of the deployment's use (this module), the hour named by its start. The hour's counters are
/// sent as they stand, again as they grow, and once more after the hour ends: each send replaces the last
/// for that hour on the control plane, so a resent hour is never counted twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "UsageFields")]
#[schemars(with = "UsageFields")]
pub struct Usage {
    /// The hour's start (UTC, on the hour).
    pub hour: chrono::DateTime<chrono::Utc>,
    pub counters: UsageCounters,
}

/// [`Usage`] as read, checked into one: `hour` on an hour's start.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "Usage")]
struct UsageFields {
    /// The hour's start (RFC 3339, UTC, minutes, seconds and fractions all zero).
    hour: chrono::DateTime<chrono::Utc>,
    counters: UsageCounters,
}

impl TryFrom<UsageFields> for Usage {
    type Error = &'static str;
    fn try_from(f: UsageFields) -> Result<Self, Self::Error> {
        if !Usage::on_the_hour(f.hour) {
            return Err("usage names an hour by its start: minutes, seconds and fractions zero");
        }
        Ok(Usage {
            hour: f.hour,
            counters: f.counters,
        })
    }
}

impl Usage {
    /// Whether `t` is an hour's start.
    pub fn on_the_hour(t: chrono::DateTime<chrono::Utc>) -> bool {
        use chrono::Timelike;
        t.minute() == 0 && t.second() == 0 && t.nanosecond() == 0
    }
}

/// What one hour counted. Operations are counted when they are served; `facts_stored` and `storage_bytes`
/// are gauges, as last measured while the hour ran; `active_seats` counts distinct callers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsageCounters {
    /// Searches: `/search`, `/query`, MCP `search_memory` and `query_memory`.
    pub searches: u64,
    /// `ask_memory` answers, on a model key that isn't the customer's own.
    pub asks: u64,
    /// `ask_memory` answers on the customer's own model key (`MEMSTORE_BYOK=on`).
    pub asks_byok: u64,
    /// Episodes ingested through `/ingest`.
    pub ingested_episodes: u64,
    /// Started 4 KB blocks of those episodes' bodies: `ceil(bytes / 4096)` each.
    pub ingested_units: u64,
    /// An agent's turns remembered: `/remember` and MCP `remember_memory`.
    pub turns: u64,
    /// Reads by id: `/episode`, `/document`, `/browse`, MCP `get_episode` and `get_entity`.
    pub reads: u64,
    /// Fact rows stored, as last measured in the hour.
    pub facts_stored: u64,
    /// Bytes of the episode and fact tables' data files, as last measured in the hour.
    pub storage_bytes: u64,
    /// Distinct callers of the operations above in the hour.
    pub active_seats: u64,
    /// Tokens the extraction model read and wrote, by its family ([`ModelFamily::of`]).
    pub extraction_tokens: Counts<ModelFamily>,
}

/// A model's family, from its name ([`ModelFamily::of`]). No doc comments on variants, as for
/// the episode kinds in telemetry.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ModelFamily {
    Claude,
    Gpt,
    Gemini,
    Llama,
    Mistral,
    Other,
}

impl ModelFamily {
    /// The family of a model as a provider names it: `anthropic/claude-haiku-5.5`,
    /// `us.anthropic.claude-…` (Bedrock), `gpt-5-mini`, `openai/o3`, `google/gemini-2.5-flash`,
    /// `meta-llama/llama-4`, `mistralai/mixtral-8x22b`. Anything else is `other`.
    pub fn of(model: &str) -> Self {
        let m = model.to_ascii_lowercase();
        let name = m.rsplit('/').next().unwrap_or(&m);
        let o_series = |n: &str| {
            n.strip_prefix('o')
                .and_then(|r| r.chars().next())
                .is_some_and(|c| c.is_ascii_digit())
        };
        if m.contains("claude") {
            ModelFamily::Claude
        } else if m.contains("gpt") || m.starts_with("openai/") || o_series(name) {
            ModelFamily::Gpt
        } else if m.contains("gemini") {
            ModelFamily::Gemini
        } else if m.contains("llama") {
            ModelFamily::Llama
        } else if ["mistral", "mixtral", "codestral", "ministral", "pixtral"]
            .iter()
            .any(|f| m.contains(f))
        {
            ModelFamily::Mistral
        } else {
            ModelFamily::Other
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn units_are_started_4kb_blocks() {
        assert_eq!(units(0), 0);
        assert_eq!(units(1), 1);
        assert_eq!(units(4096), 1);
        assert_eq!(units(4097), 2);
        assert_eq!(units(60_000), 15);
    }

    #[test]
    fn operations_count_into_the_hour_they_happen_in_with_distinct_callers() {
        let m = Meter::default();
        let t = at("2026-10-18T10:15:00Z");
        m.op_at(t, Op::Search, "amy");
        m.op_at(t, Op::Search, "amy");
        m.op_at(t, Op::Ask { byok: false }, "bob");
        m.op_at(t, Op::Ask { byok: true }, "bob");
        m.op_at(t, Op::Turn, "amy");
        m.op_at(t, Op::Read, "cy");
        m.ingested_at(t, [10, 5000, 8192]);
        m.tokens_at(t, "anthropic/claude-haiku-5.5", 700);
        m.tokens_at(t, "gpt-5-mini", 30);
        m.gauges_at(t, 42, 9000);
        let u = m.current(at("2026-10-18T10:59:59Z"));
        assert_eq!(u.hour, at("2026-10-18T10:00:00Z"));
        let c = &u.counters;
        assert_eq!(
            (c.searches, c.asks, c.asks_byok, c.turns, c.reads),
            (2, 1, 1, 1, 1)
        );
        assert_eq!((c.ingested_episodes, c.ingested_units), (3, 1 + 2 + 2));
        assert_eq!((c.facts_stored, c.storage_bytes), (42, 9000));
        assert_eq!(c.active_seats, 3, "amy, bob and cy");
        assert_eq!(
            serde_json::to_value(&c.extraction_tokens).unwrap(),
            serde_json::json!({"claude": 700, "gpt": 30})
        );
    }

    #[test]
    fn a_closed_hour_is_sent_until_taken_after_it_closed_and_the_current_one_always() {
        let m = Meter::default();
        m.op_at(at("2026-10-18T10:15:00Z"), Op::Search, "amy");
        // Sent while 10:00 runs: taken, but not done (it may still grow).
        let t1 = at("2026-10-18T10:30:00Z");
        let sent = m.due(t1);
        assert_eq!(sent.len(), 1);
        m.delivered(&sent, t1);
        // The hour closed: 10:00 is sent once more, with 11:00.
        let t2 = at("2026-10-18T11:00:05Z");
        let sent = m.due(t2);
        assert_eq!(
            sent.iter().map(|u| u.hour).collect::<Vec<_>>(),
            [at("2026-10-18T10:00:00Z"), at("2026-10-18T11:00:00Z")]
        );
        assert_eq!(sent[0].counters.searches, 1);
        // Not taken (the control plane was down): kept and sent again.
        let sent = m.due(at("2026-10-18T11:01:00Z"));
        assert_eq!(sent.len(), 2);
        m.delivered(&sent, at("2026-10-18T11:01:00Z"));
        let left = m.due(at("2026-10-18T11:02:00Z"));
        assert_eq!(
            left.iter().map(|u| u.hour).collect::<Vec<_>>(),
            [at("2026-10-18T11:00:00Z")]
        );
    }

    #[test]
    fn a_closed_hour_that_changed_after_it_was_built_is_sent_again() {
        let m = Meter::default();
        m.op_at(at("2026-10-18T10:15:00Z"), Op::Search, "amy");
        let sent = m.due(at("2026-10-18T11:00:01Z"));
        // A search served at 10:59:59.9 counted after the payload was built.
        m.op_at(at("2026-10-18T10:59:59Z"), Op::Search, "amy");
        m.delivered(&sent, at("2026-10-18T11:00:01Z"));
        let again = m.due(at("2026-10-18T11:01:00Z"));
        assert_eq!(again[0].hour, at("2026-10-18T10:00:00Z"));
        assert_eq!(again[0].counters.searches, 2);
    }

    #[test]
    fn hours_past_35_days_are_dropped_unsent() {
        let m = Meter::default();
        m.op_at(at("2026-09-01T10:00:00Z"), Op::Search, "amy");
        m.op_at(at("2026-10-01T10:00:00Z"), Op::Search, "amy");
        let hours: Vec<_> = m
            .due(at("2026-10-18T11:00:00Z"))
            .into_iter()
            .map(|u| u.hour)
            .collect();
        assert_eq!(
            hours,
            [at("2026-10-01T10:00:00Z"), at("2026-10-18T11:00:00Z")]
        );
    }

    #[test]
    fn a_restart_adds_what_was_kept_to_what_was_counted_since() {
        let before = Meter::default();
        let t = at("2026-10-18T10:15:00Z");
        before.op_at(t, Op::Search, "amy");
        before.op_at(t, Op::Search, "bob");
        before.op_at(at("2026-10-18T09:15:00Z"), Op::Read, "amy");
        let sent = before.due(at("2026-10-18T10:16:00Z"));
        before.delivered(&sent, at("2026-10-18T10:16:00Z"));
        let kept = before.to_write();
        assert!(before.to_write().is_empty(), "written once");

        let after = Meter::default();
        after.op_at(at("2026-10-18T10:20:00Z"), Op::Search, "amy");
        after.restore(kept, at("2026-10-18T10:21:00Z"));
        let due = after.due(at("2026-10-18T10:21:00Z"));
        assert_eq!(due.len(), 1, "09:00 was taken after it closed: {due:?}");
        assert_eq!(due[0].counters.searches, 3);
        assert_eq!(due[0].counters.active_seats, 2, "amy once, and bob");
    }
}
