//! Scores on applications' traces (`/v1/traces`) and the rules behind them, stored per scope.
//!
//! - `<namespace>.otel_scores`: what a scoring rule found when a span was stored, one row per hit: on one span or
//!   one whole trace, the rule's name, the figure it measured (`value`: a cost, a latency, a confidence; 0 where it
//!   measures none) and `source` (`auto`: an engine's rule; no person writes here). A row holds no words of the span.
//!   It cites the episodes its target was read through (`episodes`, comma-joined), as feedback does
//!   ([`crate::otel_feedback`]): a reader reads it only where they read every one of them, and an erasure of any of
//!   them, or one of them no longer stored at all, deletes the row ([`crate::offboard::ERASED_TABLES`]).
//! - `<namespace>.otel_monitors`: the scope's admins' configuration and what came of it: scoring rules
//!   (`score_rule`), alert rules (`alert_rule`), the webhook alerts go to (`webhook`), and each alert that fired
//!   (`firing`: counts and a link, never a span's words). It cites no episode: a row is the admins' to read. Rows are
//!   only added; per kind and name the newest stands, and a deletion is a newer row with `deleted`. Forgetting a
//!   person deletes the rows they wrote, and the firings of their rules.

use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::cast::AsArray;
use arrow_array::{Array, ArrayRef, BooleanArray, Float64Array, StringArray};
use iceberg::spec::PrimitiveType;

use crate::{Scope, Store, now_micros, strings, timestamps};

/// The table of a scope's scores on traces.
pub const OTEL_SCORES: &str = "otel_scores";
/// The table of a scope's scoring and alert rules, its webhook and its alerts' firings.
pub const OTEL_MONITORS: &str = "otel_monitors";

pub(crate) fn otel_scores_schema() -> Result<iceberg::spec::Schema> {
    crate::schema(&[
        // "span" or "trace".
        ("kind", true, PrimitiveType::String),
        ("trace_id", true, PrimitiveType::String),
        // Empty for a trace.
        ("span_id", true, PrimitiveType::String),
        // The episodes its target is read through, comma-joined: erasing one erases the row.
        ("episodes", true, PrimitiveType::String),
        // The rule that scored it, and who scores: `auto`.
        ("rule", true, PrimitiveType::String),
        ("source", true, PrimitiveType::String),
        ("value", true, PrimitiveType::Double),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

pub(crate) fn otel_monitors_schema() -> Result<iceberg::spec::Schema> {
    crate::schema(&[
        // "score_rule", "alert_rule", "webhook" or "firing".
        ("kind", true, PrimitiveType::String),
        // A rule's name; a firing's id; `webhook` for the webhook.
        ("name", true, PrimitiveType::String),
        // What it says, as JSON: a rule, the webhook's URL, a firing's figures.
        ("body", true, PrimitiveType::String),
        // Who wrote it: a person's id (a firing: its rule's author).
        ("author", true, PrimitiveType::String),
        ("deleted", true, PrimitiveType::Boolean),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

/// One score.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScoreRow {
    /// "span" or "trace".
    pub kind: String,
    pub trace_id: String,
    pub span_id: String,
    pub episodes: Vec<String>,
    pub rule: String,
    /// `auto`.
    pub source: String,
    pub value: f64,
    /// µs since the epoch (set by the write).
    pub recorded_at: i64,
}

/// One row of a scope's monitoring configuration or of what it fired.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MonitorRow {
    pub kind: String,
    pub name: String,
    pub body: String,
    pub author: String,
    pub deleted: bool,
    /// µs since the epoch (set by the write).
    pub recorded_at: i64,
}

fn doubles(b: &arrow_array::RecordBatch, col: &str) -> Vec<f64> {
    let a = b
        .column_by_name(col)
        .expect(col)
        .as_primitive::<arrow_array::types::Float64Type>();
    (0..a.len())
        .map(|i| if a.is_null(i) { 0.0 } else { a.value(i) })
        .collect()
}

fn bools(b: &arrow_array::RecordBatch, col: &str) -> Vec<bool> {
    let a = b.column_by_name(col).expect(col).as_boolean();
    (0..a.len()).map(|i| !a.is_null(i) && a.value(i)).collect()
}

impl Store {
    /// Every score on `scope`'s traces.
    pub async fn otel_scores(&self, scope: &Scope) -> Result<Vec<ScoreRow>> {
        let rows = self.side_rows(&scope.namespace(), OTEL_SCORES).await?;
        let mut all = Vec::new();
        for b in rows.iter() {
            let (kind, trace, span, eps, rule, source) = (
                strings(b, "kind"),
                strings(b, "trace_id"),
                strings(b, "span_id"),
                strings(b, "episodes"),
                strings(b, "rule"),
                strings(b, "source"),
            );
            let (value, at) = (doubles(b, "value"), timestamps(b, "recorded_at"));
            for i in 0..b.num_rows() {
                all.push(ScoreRow {
                    kind: kind[i].clone(),
                    trace_id: trace[i].clone(),
                    span_id: span[i].clone(),
                    episodes: crate::split_list(&eps[i]),
                    rule: rule[i].clone(),
                    source: source[i].clone(),
                    value: value[i],
                    recorded_at: at[i].unwrap_or_default(),
                });
            }
        }
        Ok(all)
    }

    /// Record `rows` in `scope`: each on a target read through episodes written before it.
    pub async fn write_otel_scores(&self, scope: &Scope, rows: &[ScoreRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let ns = scope.namespace();
        self.ensure_table(&ns, OTEL_SCORES, otel_scores_schema()?)
            .await?;
        let table = self.write_target(&ns, OTEL_SCORES).await?;
        let now = now_micros();
        let text = |f: &dyn Fn(&ScoreRow) -> &str| -> ArrayRef {
            Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        let episodes: Vec<String> = rows.iter().map(|r| r.episodes.join(",")).collect();
        let done = crate::append(
            &*self.catalog(),
            &table,
            vec![
                ("kind", text(&|r| &r.kind)),
                ("trace_id", text(&|r| &r.trace_id)),
                ("span_id", text(&|r| &r.span_id)),
                ("episodes", Arc::new(StringArray::from(episodes))),
                ("rule", text(&|r| &r.rule)),
                ("source", text(&|r| &r.source)),
                (
                    "value",
                    Arc::new(Float64Array::from(
                        rows.iter().map(|r| r.value).collect::<Vec<_>>(),
                    )),
                ),
                ("recorded_at", crate::ts(rows.iter().map(|_| Some(now)))),
            ],
            crate::OnConflict::Recommit,
        )
        .await;
        // Failed too: it may have landed, and what is sent again is checked against the rows.
        self.forget_missing(&ns, OTEL_SCORES);
        self.invalidate(&ns, OTEL_SCORES);
        done.with_context(|| format!("record the scores on the traces of {scope}"))?;
        Ok(())
    }

    /// Every row of `scope`'s monitoring configuration and firings, as written, oldest first.
    pub async fn otel_monitors(&self, scope: &Scope) -> Result<Vec<MonitorRow>> {
        let rows = self.side_rows(&scope.namespace(), OTEL_MONITORS).await?;
        let mut all = Vec::new();
        for b in rows.iter() {
            let (kind, name, body, author) = (
                strings(b, "kind"),
                strings(b, "name"),
                strings(b, "body"),
                strings(b, "author"),
            );
            let (deleted, at) = (bools(b, "deleted"), timestamps(b, "recorded_at"));
            for i in 0..b.num_rows() {
                all.push(MonitorRow {
                    kind: kind[i].clone(),
                    name: name[i].clone(),
                    body: body[i].clone(),
                    author: author[i].clone(),
                    deleted: deleted[i],
                    recorded_at: at[i].unwrap_or_default(),
                });
            }
        }
        all.sort_by_key(|r| r.recorded_at);
        Ok(all)
    }

    /// Record `rows` in `scope`, as of now (answered).
    pub async fn write_otel_monitors(&self, scope: &Scope, rows: &[MonitorRow]) -> Result<i64> {
        let now = now_micros();
        if rows.is_empty() {
            return Ok(now);
        }
        let ns = scope.namespace();
        self.ensure_table(&ns, OTEL_MONITORS, otel_monitors_schema()?)
            .await?;
        let table = self.write_target(&ns, OTEL_MONITORS).await?;
        let text = |f: &dyn Fn(&MonitorRow) -> &str| -> ArrayRef {
            Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        let done = crate::append(
            &*self.catalog(),
            &table,
            vec![
                ("kind", text(&|r| &r.kind)),
                ("name", text(&|r| &r.name)),
                ("body", text(&|r| &r.body)),
                ("author", text(&|r| &r.author)),
                (
                    "deleted",
                    Arc::new(BooleanArray::from(
                        rows.iter().map(|r| r.deleted).collect::<Vec<_>>(),
                    )),
                ),
                ("recorded_at", crate::ts(rows.iter().map(|_| Some(now)))),
            ],
            crate::OnConflict::Recommit,
        )
        .await;
        // Failed too: it may have landed, and what is sent again is checked against the rows.
        self.forget_missing(&ns, OTEL_MONITORS);
        self.invalidate(&ns, OTEL_MONITORS);
        done.with_context(|| format!("record the trace monitors of {scope}"))?;
        Ok(now)
    }
}
