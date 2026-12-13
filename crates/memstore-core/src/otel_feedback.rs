//! Feedback on applications' traces (`/v1/traces`): what a reader, or the application for one of its own users,
//! said of one span, one trace or one session (a conversation), stored per scope in `<namespace>.otel_feedback`.
//!
//! A row says what it is on (`kind`: `span`, `trace` or `session`, with the trace's and span's ids, or the
//! session's service and conversation as [`crate::otel_calls`] names them), a `value` (`good`, `bad`, or a short
//! label such as the verdict a judge should have given), an optional `note`, who wrote it (`author`, and for an
//! application's key the user of its own it wrote for, `end_user`) and when.
//!
//! A row cites every episode its target was read through when it was written (`episodes`, comma-joined), as a
//! vote on a fact cites the fact's (`feedback`): the one a span's row cites ([`crate::otel_spans`]), or several
//! for a trace sent in several exports, a span two senders sent, a session of several parts. A reader reads a row
//! only where they read every one of them, and an erasure of any of them, or one of them no longer stored at all,
//! deletes the row ([`crate::offboard::ERASED_TABLES`]). Forgetting a person deletes the rows they wrote, as it
//! does their feedback on memory.
//!
//! Rows are only added: a change is a newer row, and a withdrawal a newer row with no value. Per target and author
//! the newest stands.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::{ArrayRef, StringArray};
use iceberg::spec::PrimitiveType;

use crate::otel_spans::OTEL_SPANS;
use crate::{Scope, Store, longs, now_micros, optional_strings, strings, timestamps};

/// The table of a scope's feedback on traces.
pub const OTEL_FEEDBACK: &str = "otel_feedback";

pub(crate) fn otel_feedback_schema() -> Result<iceberg::spec::Schema> {
    crate::schema(&[
        // One write.
        ("feedback_id", true, PrimitiveType::String),
        // "span", "trace" or "session".
        ("kind", true, PrimitiveType::String),
        // Lowercase hex, as the spans' rows hold them; empty where the kind has none.
        ("trace_id", true, PrimitiveType::String),
        ("span_id", true, PrimitiveType::String),
        // A session's service and conversation, as the traced calls name them; empty for a span or a trace.
        ("service", true, PrimitiveType::String),
        ("conversation", true, PrimitiveType::String),
        // The episodes its target is read through, comma-joined: erasing one erases the row.
        ("episodes", true, PrimitiveType::String),
        // Who wrote it: a person's id, or an application's key (`key:<org>/<name>`) with the user it wrote for.
        ("author", true, PrimitiveType::String),
        ("end_user", true, PrimitiveType::String),
        // `good`, `bad` or a label; empty for a withdrawal.
        ("value", true, PrimitiveType::String),
        ("note", false, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

/// One row of feedback: what one write says of its target.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FeedbackRow {
    pub feedback_id: String,
    /// "span", "trace" or "session".
    pub kind: String,
    pub trace_id: String,
    pub span_id: String,
    pub service: String,
    pub conversation: String,
    /// The episodes its target is read through.
    pub episodes: Vec<String>,
    pub author: String,
    pub end_user: String,
    /// Empty for a withdrawal.
    pub value: String,
    pub note: Option<String>,
    /// µs since the epoch: when it was recorded (set by the write).
    pub recorded_at: i64,
}

/// A span's row as feedback needs it: which span, the episode it is read through and who sent it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SpanRef {
    pub trace_id: String,
    pub span_id: String,
    pub episode: String,
    pub writer: String,
    /// Whether its episode lists spans of no conversation.
    pub listed: bool,
}

impl Store {
    /// Every row of feedback on `scope`'s traces, as written: changes and withdrawals among them.
    pub async fn otel_feedback(&self, scope: &Scope) -> Result<Vec<FeedbackRow>> {
        let rows = self.side_rows(&scope.namespace(), OTEL_FEEDBACK).await?;
        let mut all = Vec::new();
        for b in rows.iter() {
            let (id, kind, trace, span, service, conv, eps, author, end_user, value) = (
                strings(b, "feedback_id"),
                strings(b, "kind"),
                strings(b, "trace_id"),
                strings(b, "span_id"),
                strings(b, "service"),
                strings(b, "conversation"),
                strings(b, "episodes"),
                strings(b, "author"),
                strings(b, "end_user"),
                strings(b, "value"),
            );
            let (note, at) = (optional_strings(b, "note"), timestamps(b, "recorded_at"));
            for i in 0..b.num_rows() {
                all.push(FeedbackRow {
                    feedback_id: id[i].clone(),
                    kind: kind[i].clone(),
                    trace_id: trace[i].clone(),
                    span_id: span[i].clone(),
                    service: service[i].clone(),
                    conversation: conv[i].clone(),
                    episodes: crate::split_list(&eps[i]),
                    author: author[i].clone(),
                    end_user: end_user[i].clone(),
                    value: value[i].clone(),
                    note: note[i].clone(),
                    recorded_at: at[i].unwrap_or_default(),
                });
            }
        }
        Ok(all)
    }

    /// Record `rows` in `scope`, all as of now (answered): each on a target read through episodes written before it.
    pub async fn write_otel_feedback(&self, scope: &Scope, rows: &[FeedbackRow]) -> Result<i64> {
        let now = now_micros();
        if rows.is_empty() {
            return Ok(now);
        }
        let ns = scope.namespace();
        self.ensure_table(&ns, OTEL_FEEDBACK, otel_feedback_schema()?)
            .await?;
        let table = self.write_target(&ns, OTEL_FEEDBACK).await?;
        let text = |f: &dyn Fn(&FeedbackRow) -> &str| -> ArrayRef {
            Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        let episodes: Vec<String> = rows.iter().map(|r| r.episodes.join(",")).collect();
        crate::append(
            &*self.catalog(),
            &table,
            vec![
                ("feedback_id", text(&|r| &r.feedback_id)),
                ("kind", text(&|r| &r.kind)),
                ("trace_id", text(&|r| &r.trace_id)),
                ("span_id", text(&|r| &r.span_id)),
                ("service", text(&|r| &r.service)),
                ("conversation", text(&|r| &r.conversation)),
                ("episodes", Arc::new(StringArray::from(episodes))),
                ("author", text(&|r| &r.author)),
                ("end_user", text(&|r| &r.end_user)),
                ("value", text(&|r| &r.value)),
                (
                    "note",
                    Arc::new(StringArray::from(
                        rows.iter().map(|r| r.note.clone()).collect::<Vec<_>>(),
                    )),
                ),
                ("recorded_at", crate::ts(rows.iter().map(|_| Some(now)))),
            ],
            crate::OnConflict::Recommit,
        )
        .await
        .with_context(|| format!("record the feedback on the traces of {scope}"))?;
        self.forget_missing(&ns, OTEL_FEEDBACK);
        self.invalidate(&ns, OTEL_FEEDBACK);
        Ok(now)
    }

    /// The spans of `scope` a filter on its span table keeps, each once per episode it is read through and sender,
    /// without their bodies.
    async fn otel_span_refs(
        &self,
        scope: &Scope,
        keep: iceberg::expr::Predicate,
    ) -> Result<HashSet<SpanRef>> {
        let ns = scope.namespace();
        let ident =
            iceberg::TableIdent::new(iceberg::NamespaceIdent::new(ns.clone()), OTEL_SPANS.into());
        let table = match self.table(&ns, OTEL_SPANS).await {
            Ok(t) => t,
            Err(_) if !self.has_table(&ident).await? => return Ok(HashSet::new()),
            Err(e) => return Err(e),
        };
        let cols = ["trace_id", "span_id", "episodes", "writer", "listed"];
        let mut out = HashSet::new();
        for b in crate::scan_rows(&table, Some(&cols), Some(keep)).await? {
            let (trace, span, eps, writer, listed) = (
                strings(&b, "trace_id"),
                strings(&b, "span_id"),
                strings(&b, "episodes"),
                strings(&b, "writer"),
                longs(&b, "listed"),
            );
            for i in 0..b.num_rows() {
                out.insert(SpanRef {
                    trace_id: trace[i].clone(),
                    span_id: span[i].clone(),
                    episode: eps[i].clone(),
                    writer: writer[i].clone(),
                    listed: listed[i] == Some(1),
                });
            }
        }
        Ok(out)
    }

    /// The spans of the trace `trace_id` in `scope`: which, read through which episode, sent by whom.
    pub async fn otel_trace_refs(&self, scope: &Scope, trace_id: &str) -> Result<Vec<SpanRef>> {
        let is = iceberg::expr::Reference::new("trace_id")
            .equal_to(iceberg::spec::Datum::string(trace_id));
        let refs = self.otel_span_refs(scope, is).await?;
        Ok(refs
            .into_iter()
            .filter(|r| r.trace_id == trace_id)
            .collect())
    }

    /// The spans of `scope` read through any of `episodes`: which, and sent by whom.
    pub async fn otel_episode_refs(
        &self,
        scope: &Scope,
        episodes: &[String],
    ) -> Result<Vec<SpanRef>> {
        if episodes.is_empty() {
            return Ok(vec![]);
        }
        let wanted: HashSet<&str> = episodes.iter().map(String::as_str).collect();
        let is = iceberg::expr::Reference::new("episodes")
            .is_in(episodes.iter().map(iceberg::spec::Datum::string));
        let refs = self.otel_span_refs(scope, is).await?;
        Ok(refs
            .into_iter()
            .filter(|r| wanted.contains(r.episode.as_str()))
            .collect())
    }
}
