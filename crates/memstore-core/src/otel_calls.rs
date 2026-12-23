//! The numbers of applications' agent traces (`/v1/traces`): one row per model call and per tool call, with its
//! model or tool, tokens, its cost (as its sender reported, else priced from its model and tokens), when it ran, how
//! long it took and whether it failed, stored per scope in `<namespace>.otel_calls`.
//!
//! A row holds numbers and names only, never words of the conversation, and cites the `agent_trace` episode its
//! call is rendered in (`episodes`): a reader reads a row only where they read that episode, and an erasure of the
//! episode, or of an episode no longer stored at all, deletes the row ([`crate::offboard::ERASED_TABLES`]). An
//! exporter's retry writes its rows again; reads keep one per call (`call_id`, the trace's and span's ids) and
//! episode.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::cast::AsArray;
use arrow_array::{
    Array, ArrayRef, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray,
};
use iceberg::spec::PrimitiveType;

use crate::{Scope, SharedStr, Store, longs, now_micros, timestamps};

/// The table of a scope's traced calls.
pub const OTEL_CALLS: &str = "otel_calls";

pub(crate) fn otel_calls_schema() -> Result<iceberg::spec::Schema> {
    crate::schema(&[
        // `<trace id>:<span id>`: one call, however often it is sent.
        ("call_id", true, PrimitiveType::String),
        // The `agent_trace` episode it is rendered in: erasing it erases the row.
        ("episodes", true, PrimitiveType::String),
        ("service", true, PrimitiveType::String),
        ("conversation", true, PrimitiveType::String),
        // "model" or "tool".
        ("call_type", true, PrimitiveType::String),
        // The model a call asked (or answered from); the tool a tool call ran.
        ("name", true, PrimitiveType::String),
        ("input_tokens", true, PrimitiveType::Long),
        ("output_tokens", true, PrimitiveType::Long),
        // What it cost in dollars: as the sender reported, else priced from its model and tokens; 0 where neither.
        ("cost", true, PrimitiveType::Double),
        ("started_at", true, PrimitiveType::Timestamptz),
        ("duration_ms", true, PrimitiveType::Long),
        ("error", true, PrimitiveType::Boolean),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        // The prompt a model call says it was made from (`gen_ai.prompt.name`, `.version`, or Langfuse's), empty
        // where it says none. Columns added after the first calls were stored: a row from before has neither.
        ("prompt_name", false, PrimitiveType::String),
        ("prompt_version", false, PrimitiveType::String),
        // The id the model's answer came with (`gen_ai.response.id`), empty where it says none: a second call with
        // an id an earlier call already had is that answer served again ([`CallRow::cached`]).
        ("response_id", false, PrimitiveType::String),
    ])
}

/// One traced call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CallRow {
    pub call_id: SharedStr,
    pub episode: SharedStr,
    pub service: SharedStr,
    pub conversation: SharedStr,
    /// "model" or "tool".
    pub kind: SharedStr,
    pub name: SharedStr,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost: f64,
    /// µs since the epoch.
    pub started_at: i64,
    pub duration_ms: i64,
    pub error: bool,
    /// The prompt it was made from, and that prompt's version: empty where it says none.
    pub prompt_name: SharedStr,
    pub prompt_version: SharedStr,
    /// The id its answer came with, empty where it says none.
    pub response_id: SharedStr,
    /// An answer an earlier call already returned (the same `response_id`), served again from a cache: no model ran,
    /// so its tokens read 0 and count once, at the call that made the answer. What it cost is as its sender said.
    /// Never stored: [`mark_cached`] works it out among the rows one reader may read.
    pub cached: bool,
}

/// Marks the model calls of `rows` given an answer an earlier one of them made ([`CallRow::cached`]): the first call
/// (in time) of a service with an answer's id made it, a later call of that service with the same id (another call,
/// not the same one rendered in another episode) was given it from a cache, and its tokens read 0.
///
/// Only ever over the rows one reader may read, filtered first: a call they may not read never marks one they may
/// (it would say that call exists, and let one sender change what another's calls count).
pub fn mark_cached(rows: &mut [CallRow]) {
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|&a, &b| {
        (rows[a].started_at, &rows[a].call_id).cmp(&(rows[b].started_at, &rows[b].call_id))
    });
    let mut made: HashMap<(SharedStr, SharedStr), SharedStr> = HashMap::new();
    for i in order {
        let c = &rows[i];
        if c.kind != "model" || c.response_id.is_empty() {
            continue;
        }
        let key = (c.service.clone(), c.response_id.clone());
        match made.get(&key) {
            Some(first) if *first != c.call_id => {
                let c = &mut rows[i];
                (c.cached, c.input_tokens, c.output_tokens) = (true, 0, 0);
            }
            Some(_) => {}
            None => {
                made.insert(key, c.call_id.clone());
            }
        }
    }
}

fn doubles(b: &RecordBatch, col: &str) -> Vec<f64> {
    let a = b
        .column_by_name(col)
        .expect(col)
        .as_primitive::<arrow_array::types::Float64Type>();
    (0..a.len())
        .map(|i| if a.is_null(i) { 0.0 } else { a.value(i) })
        .collect()
}

fn bools(b: &RecordBatch, col: &str) -> Vec<bool> {
    let a = b.column_by_name(col).expect(col).as_boolean();
    (0..a.len()).map(|i| !a.is_null(i) && a.value(i)).collect()
}

impl Store {
    /// Every traced call of `scope` rendered in an episode `reads` allows, one per call and episode (the newest row
    /// of each), oldest first. The same span ids sent again in another conversation (another sender's, other readers)
    /// are rows of their own: each read only where its own episode is.
    pub async fn otel_calls(
        &self,
        scope: &Scope,
        reads: impl Fn(&str) -> bool,
    ) -> Result<Vec<CallRow>> {
        // The table's small files are merged during the day too, and the merge deletes the ones it replaced at once:
        // rows another server loaded just before find them gone ([`crate::retry::is_swept`]), loaded again they don't.
        let ns = scope.namespace();
        let mut tries = 0u64;
        let rows = loop {
            match self.side_rows(&ns, OTEL_CALLS).await {
                Err(e) if crate::retry::is_swept(&e) && tries < 5 => {
                    tries += 1;
                    self.invalidate(&ns, OTEL_CALLS);
                    tokio::time::sleep(std::time::Duration::from_millis(20 * tries)).await;
                }
                r => break r?,
            }
        };
        let mut held = crate::Interner::default();
        let mut found: Vec<(i64, CallRow)> = vec![];
        for b in rows.iter() {
            let col = |c: &str| crate::string_column(b, c);
            let (id, eps, service) = (col("call_id"), col("episodes"), col("service"));
            let (conv, kind, name) = (col("conversation"), col("call_type"), col("name"));
            let (input, output, duration) = (
                longs(b, "input_tokens"),
                longs(b, "output_tokens"),
                longs(b, "duration_ms"),
            );
            let (cost, error) = (doubles(b, "cost"), bools(b, "error"));
            let (started, recorded) = (timestamps(b, "started_at"), timestamps(b, "recorded_at"));
            // Null, or missing, in rows from before these columns.
            let prompt = crate::text(b, "prompt_name");
            let version = crate::text(b, "prompt_version");
            let response = crate::text(b, "response_id");
            for i in (0..b.num_rows()).filter(|&i| reads(eps.value(i))) {
                let row = CallRow {
                    call_id: id.value(i).into(),
                    episode: held.at(eps, i),
                    service: held.at(service, i),
                    conversation: held.at(conv, i),
                    kind: held.at(kind, i),
                    name: held.at(name, i),
                    input_tokens: input[i].unwrap_or_default(),
                    output_tokens: output[i].unwrap_or_default(),
                    cost: cost[i],
                    started_at: started[i].unwrap_or_default(),
                    duration_ms: duration[i].unwrap_or_default(),
                    error: error[i],
                    prompt_name: prompt.map(|c| held.at(c, i)).unwrap_or_default(),
                    prompt_version: version.map(|c| held.at(c, i)).unwrap_or_default(),
                    response_id: response.map(|c| c.value(i).into()).unwrap_or_default(),
                    cached: false,
                };
                found.push((recorded[i].unwrap_or_default(), row));
            }
        }
        // The newest row of each call in each episode, of those recorded at once the last.
        found.sort_by(|(a_at, a), (b_at, b)| {
            (&a.call_id, &a.episode, a_at).cmp(&(&b.call_id, &b.episode, b_at))
        });
        found.dedup_by(|(later_at, later), (kept_at, kept)| {
            let same = later.call_id == kept.call_id && later.episode == kept.episode;
            if same {
                std::mem::swap(later, kept);
                std::mem::swap(later_at, kept_at);
            }
            same
        });
        let mut all: Vec<CallRow> = found.into_iter().map(|(_, r)| r).collect();
        all.sort_by(|a, b| (a.started_at, &a.call_id).cmp(&(b.started_at, &b.call_id)));
        Ok(all)
    }

    /// Record `rows` in `scope`: each an `agent_trace` episode's call, written after the episode is.
    pub async fn write_otel_calls(&self, scope: &Scope, rows: &[CallRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let ns = scope.namespace();
        self.ensure_table(&ns, OTEL_CALLS, otel_calls_schema()?)
            .await?;
        let table = self.write_target(&ns, OTEL_CALLS).await?;
        let now = now_micros();
        let text = |f: &dyn Fn(&CallRow) -> &str| -> ArrayRef {
            Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        let long = |f: &dyn Fn(&CallRow) -> i64| -> ArrayRef {
            Arc::new(Int64Array::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        crate::append_together(
            self.catalog(),
            &table,
            vec![
                ("call_id", text(&|r| &r.call_id)),
                ("episodes", text(&|r| &r.episode)),
                ("service", text(&|r| &r.service)),
                ("conversation", text(&|r| &r.conversation)),
                ("call_type", text(&|r| &r.kind)),
                ("name", text(&|r| &r.name)),
                ("input_tokens", long(&|r| r.input_tokens)),
                ("output_tokens", long(&|r| r.output_tokens)),
                (
                    "cost",
                    Arc::new(Float64Array::from(
                        rows.iter().map(|r| r.cost).collect::<Vec<_>>(),
                    )),
                ),
                (
                    "started_at",
                    crate::ts(rows.iter().map(|r| Some(r.started_at))),
                ),
                ("duration_ms", long(&|r| r.duration_ms)),
                (
                    "error",
                    Arc::new(BooleanArray::from(
                        rows.iter().map(|r| r.error).collect::<Vec<_>>(),
                    )),
                ),
                ("recorded_at", crate::ts(rows.iter().map(|_| Some(now)))),
                ("prompt_name", text(&|r| &r.prompt_name)),
                ("prompt_version", text(&|r| &r.prompt_version)),
                ("response_id", text(&|r| &r.response_id)),
            ],
        )
        .await
        .with_context(|| format!("record the traced calls of {scope}"))?;
        self.forget_missing(&ns, OTEL_CALLS);
        self.invalidate(&ns, OTEL_CALLS);
        Ok(())
    }
}
