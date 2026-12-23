//! The scripts advice once learned: runnable code that agents' right runs proved, stored per scope in
//! `<namespace>.advice_scripts`. Nothing learns or serves them any more, but a scope may still hold some, so every
//! erasure still covers the table.
//!
//! A script quotes the code of the runs it rests on, so every row names their transcripts' episodes (`episodes`,
//! comma-joined): an erasure of any of them deletes it ([`crate::offboard::ERASED_TABLES`]), as one of an episode no
//! longer stored at all does, and forgetting a person deletes the scripts of their own space (`owner`).
//!
//! A learn pass wrote every script it kept as one generation (`generation`, the pass's time in µs) and dropped the
//! space's earlier ones, so a space holds one; a pass that kept none wrote one empty row for its generation.

use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::{ArrayRef, StringArray};
use iceberg::spec::PrimitiveType;

use crate::{Scope, Store, now_micros, strings, timestamps};

/// The table of a scope's learned scripts.
pub const SCRIPTS: &str = "advice_scripts";

pub(crate) fn scripts_schema() -> Result<iceberg::spec::Schema> {
    crate::schema(&[
        // Empty on a generation's marker row (a pass that kept no script).
        ("script_id", true, PrimitiveType::String),
        // The person whose own space it is; empty for the team's.
        ("owner", true, PrimitiveType::String),
        ("generation", true, PrimitiveType::Timestamptz),
        // The episodes (run transcripts) it was drawn from, comma-joined: erasing one erases the script.
        ("episodes", true, PrimitiveType::String),
        // The script itself, as the learn pass wrote it (JSON).
        ("body", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
    ])
}

/// One stored script, as its row holds it.
#[derive(Clone, Debug)]
pub struct ScriptRow {
    pub script_id: String,
    pub owner: String,
    pub generation: i64,
    pub episodes: Vec<String>,
    pub body: String,
}

impl Store {
    /// The scripts of `owner`'s space in `scope` (empty: the team's), from its newest generation.
    pub async fn scripts(&self, scope: &Scope, owner: &str) -> Result<Vec<ScriptRow>> {
        let rows = self.side_rows(&scope.namespace(), SCRIPTS).await?;
        let mut all = vec![];
        for b in rows.iter() {
            let (id, own, generation, eps, body) = (
                strings(b, "script_id"),
                strings(b, "owner"),
                timestamps(b, "generation"),
                strings(b, "episodes"),
                strings(b, "body"),
            );
            for i in 0..b.num_rows() {
                if own[i] != owner {
                    continue;
                }
                all.push(ScriptRow {
                    script_id: id[i].clone(),
                    owner: own[i].clone(),
                    generation: generation[i].unwrap_or_default(),
                    episodes: crate::split_list(&eps[i]),
                    body: body[i].clone(),
                });
            }
        }
        let newest = all.iter().map(|r| r.generation).max().unwrap_or_default();
        all.retain(|r| r.generation == newest && !r.script_id.is_empty());
        all.sort_by(|a, b| a.script_id.cmp(&b.script_id));
        Ok(all)
    }

    /// Write `rows` as `owner`'s space's newest generation of scripts in `scope` (none: a marker row, so the space
    /// has none from now on).
    pub async fn write_scripts(
        &self,
        scope: &Scope,
        owner: &str,
        rows: &[ScriptRow],
    ) -> Result<()> {
        let ns = scope.namespace();
        self.ensure_table(&ns, SCRIPTS, scripts_schema()?).await?;
        let table = self.write_target(&ns, SCRIPTS).await?;
        let generation = now_micros();
        let generation_now = generation;
        let marker = [ScriptRow {
            script_id: String::new(),
            owner: owner.to_string(),
            generation,
            episodes: vec![],
            body: String::new(),
        }];
        let rows = if rows.is_empty() { &marker[..] } else { rows };
        let col = |f: &dyn Fn(&ScriptRow) -> String| -> ArrayRef {
            Arc::new(StringArray::from(rows.iter().map(f).collect::<Vec<_>>()))
        };
        crate::append(
            &*self.catalog(),
            &table,
            vec![
                ("script_id", col(&|r| r.script_id.clone())),
                ("owner", col(&|_| owner.to_string())),
                (
                    "generation",
                    crate::ts(rows.iter().map(|_| Some(generation))),
                ),
                ("episodes", col(&|r| r.episodes.join(","))),
                ("body", col(&|r| r.body.clone())),
                (
                    "recorded_at",
                    crate::ts(rows.iter().map(|_| Some(generation))),
                ),
            ],
            crate::OnConflict::Recommit,
        )
        .await
        .with_context(|| format!("record the scripts of {scope}"))?;
        self.forget_missing(&ns, SCRIPTS);
        self.invalidate(&ns, SCRIPTS);
        // The space's earlier generations go: the table holds one per space, so no erasure that empties the newest
        // ever brings an older one back, and it doesn't grow with every learn.
        self.rewrite_table(&ns, SCRIPTS, &mut |b| {
            let (own, generation) = (strings(b, "owner"), timestamps(b, "generation"));
            Ok(own
                .iter()
                .zip(generation)
                .map(|(o, g)| Some(o != owner || g.unwrap_or_default() >= generation_now))
                .collect())
        })
        .await
        .with_context(|| format!("drop the earlier scripts of {scope}"))?;
        self.invalidate(&ns, SCRIPTS);
        Ok(())
    }
}
