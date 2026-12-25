//! Lists of applications' traces (`/v1/traces`): the test sets made from them and the queues of them waiting for a
//! person's review, with their items, stored per scope in `<namespace>.otel_lists`.
//!
//! A row is a list (`kind`: `set` or `queue`, with its `name` and, for a queue, the `rule` that says which traces
//! enter it) or one say about an item of one (`set_item`, `queue_item`): the list it is in, the trace's and span's
//! ids, what was said (`state`: `added`, `removed`, and for a queue's `taken` or `done`), for a set's the output
//! the span should have given (`expected`) and a `note`, who said it and when.
//!
//! An item is a reference: it holds no copy of the span's text, which is read through the span
//! ([`crate::otel_spans`]). Its row cites every episode its target was read through when it was said (`episodes`,
//! comma-joined), as feedback on a trace does ([`crate::otel_feedback`]): a reader reads it only where they read
//! every one of them, and an erasure of any of them, or one of them no longer stored at all, deletes the row
//! ([`crate::offboard::ERASED_TABLES`]). A list's own row cites none and stays. Forgetting a person deletes the
//! rows they wrote, and with a list they made every row of its items.
//!
//! Rows are only added: of one item (a list, a target and the episodes cited) the newest stands.

use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::{ArrayRef, StringArray};
use iceberg::spec::PrimitiveType;

use crate::{Scope, Store, now_micros, optional_strings, strings, timestamps};

/// The table of a scope's test sets and review queues over its traces.
pub const OTEL_LISTS: &str = "otel_lists";

pub(crate) fn otel_lists_schema() -> Result<iceberg::spec::Schema> {
    crate::schema(&[
        // One write.
        ("row_id", true, PrimitiveType::String),
        // "set" or "queue" (a list), "set_item" or "queue_item" (a say about an item of one).
        ("kind", true, PrimitiveType::String),
        // The list: its own row's, and its items'.
        ("list_id", true, PrimitiveType::String),
        // A list's name, and a queue's rule as JSON; empty on an item.
        ("name", true, PrimitiveType::String),
        ("rule", true, PrimitiveType::String),
        // An item's target, lowercase hex as the spans' rows hold them; the span's is empty for a whole trace.
        ("trace_id", true, PrimitiveType::String),
        ("span_id", true, PrimitiveType::String),
        // The episodes an item's target is read through, comma-joined: erasing one erases the row. Empty on a list.
        ("episodes", true, PrimitiveType::String),
        // Who wrote it: a person's id.
        ("author", true, PrimitiveType::String),
        // An item's: `added`, `removed`, `taken` or `done`. A list's: `open`.
        ("state", true, PrimitiveType::String),
        // A set's item: the output its span should have given, and whether that is `text` or a `label`.
        ("expected", false, PrimitiveType::String),
        ("expected_kind", true, PrimitiveType::String),
        ("note", false, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

/// One row: a list, or one say about an item of one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ListRow {
    pub row_id: String,
    /// "set", "queue", "set_item" or "queue_item".
    pub kind: String,
    pub list_id: String,
    pub name: String,
    /// A queue's rule, as JSON.
    pub rule: String,
    pub trace_id: String,
    pub span_id: String,
    /// The episodes an item's target is read through.
    pub episodes: Vec<String>,
    pub author: String,
    pub state: String,
    pub expected: Option<String>,
    /// "text" or "label"; empty where nothing is expected.
    pub expected_kind: String,
    pub note: Option<String>,
    /// µs since the epoch: when it was recorded (set by the write).
    pub recorded_at: i64,
}

impl Store {
    /// Every row of `scope`'s lists of traces, as written.
    pub async fn otel_lists(&self, scope: &Scope) -> Result<Vec<ListRow>> {
        let rows = self.side_rows(&scope.namespace(), OTEL_LISTS).await?;
        let mut all = Vec::new();
        for b in rows.iter() {
            let (id, kind, list, name, rule, trace, span, eps, author, state, expected_kind) = (
                strings(b, "row_id"),
                strings(b, "kind"),
                strings(b, "list_id"),
                strings(b, "name"),
                strings(b, "rule"),
                strings(b, "trace_id"),
                strings(b, "span_id"),
                strings(b, "episodes"),
                strings(b, "author"),
                strings(b, "state"),
                strings(b, "expected_kind"),
            );
            let (expected, note, at) = (
                optional_strings(b, "expected"),
                optional_strings(b, "note"),
                timestamps(b, "recorded_at"),
            );
            for i in 0..b.num_rows() {
                all.push(ListRow {
                    row_id: id[i].clone(),
                    kind: kind[i].clone(),
                    list_id: list[i].clone(),
                    name: name[i].clone(),
                    rule: rule[i].clone(),
                    trace_id: trace[i].clone(),
                    span_id: span[i].clone(),
                    episodes: crate::split_list(&eps[i]),
                    author: author[i].clone(),
                    state: state[i].clone(),
                    expected: expected[i].clone(),
                    expected_kind: expected_kind[i].clone(),
                    note: note[i].clone(),
                    recorded_at: at[i].unwrap_or_default(),
                });
            }
        }
        Ok(all)
    }

    /// Record `rows` in `scope`, all as of now (answered): an item's on a target read through episodes written
    /// before it.
    pub async fn write_otel_lists(&self, scope: &Scope, rows: &[ListRow]) -> Result<i64> {
        let now = now_micros();
        if rows.is_empty() {
            return Ok(now);
        }
        let ns = scope.namespace();
        self.ensure_table(&ns, OTEL_LISTS, otel_lists_schema()?)
            .await?;
        let table = self.write_target(&ns, OTEL_LISTS).await?;
        let text = |f: &dyn Fn(&ListRow) -> &str| -> ArrayRef {
            Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        let optional = |f: &dyn Fn(&ListRow) -> Option<String>| -> ArrayRef {
            Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        let episodes: Vec<String> = rows.iter().map(|r| r.episodes.join(",")).collect();
        let done = crate::append(
            &*self.catalog(),
            &table,
            vec![
                ("row_id", text(&|r| &r.row_id)),
                ("kind", text(&|r| &r.kind)),
                ("list_id", text(&|r| &r.list_id)),
                ("name", text(&|r| &r.name)),
                ("rule", text(&|r| &r.rule)),
                ("trace_id", text(&|r| &r.trace_id)),
                ("span_id", text(&|r| &r.span_id)),
                ("episodes", Arc::new(StringArray::from(episodes))),
                ("author", text(&|r| &r.author)),
                ("state", text(&|r| &r.state)),
                ("expected", optional(&|r| r.expected.clone())),
                ("expected_kind", text(&|r| &r.expected_kind)),
                ("note", optional(&|r| r.note.clone())),
                ("recorded_at", crate::ts(rows.iter().map(|_| Some(now)))),
            ],
            crate::OnConflict::Recommit,
        )
        .await;
        // Failed too: it may have landed, and what is sent again is checked against the rows.
        self.forget_missing(&ns, OTEL_LISTS);
        self.invalidate(&ns, OTEL_LISTS);
        done.with_context(|| format!("record the lists of the traces of {scope}"))?;
        Ok(now)
    }
}
