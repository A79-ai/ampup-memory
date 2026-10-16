//! A change to a CRM record. The body is JSON: the record (`object`, `id`) and its `changes` (`field`, `value`,
//! `changed_at`). No model reads it: each change is written by the engine as a fact on `<object>:hs-<id>`, citing
//! the field. Its catalog types the fields the engine writes.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{Cite, EngineFact, EpisodeType, Format, Unit};
use crate::Episode;

pub struct CrmUpdate;

#[derive(Deserialize)]
struct Body {
    object: String,
    id: String,
    changes: Vec<Change>,
}

#[derive(Deserialize)]
struct Change {
    field: String,
    value: serde_json::Value,
    #[serde(default)]
    changed_at: Option<String>,
}

impl CrmUpdate {
    fn body(ep: &Episode) -> Result<Body> {
        serde_json::from_slice(&ep.body).context("crm_update body: not a record change")
    }
}

impl EpisodeType for CrmUpdate {
    fn name(&self) -> &'static str {
        "crm_update"
    }
    fn format(&self) -> Format {
        Format::Record
    }
    fn source_prefixes(&self) -> &'static [&'static str] {
        &["hubspot:", "salesforce:", "crm:"]
    }
    fn catalog_json(&self) -> &'static str {
        include_str!("catalog.json")
    }
    fn engine_predicates(&self) -> &'static [&'static str] {
        &[
            "stage",
            "amount",
            "close_date",
            "owner",
            "title",
            "email",
            "industry",
            "domain",
        ]
    }
    fn uses_model(&self) -> bool {
        false
    }
    fn instructions(&self) -> &'static str {
        "A CRM record change: written field by field by the engine, never read by a model."
    }
    fn units(&self, ep: &Episode) -> Result<Vec<Unit>> {
        let b = Self::body(ep)?;
        Ok(b.changes
            .into_iter()
            .enumerate()
            .map(|(i, c)| Unit {
                index: i,
                speaker: None,
                text: format!("{} = {}", c.field, c.value),
                cite: Cite::Field {
                    object: format!("{}:hs-{}", b.object, b.id),
                    field: c.field,
                    changed_at: c.changed_at,
                },
            })
            .collect())
    }
    fn engine_facts(&self, ep: &Episode, _units: &[Unit]) -> Result<Vec<EngineFact>> {
        let b = Self::body(ep)?;
        let subject = format!("{}:hs-{}", b.object, b.id);
        Ok(b.changes
            .into_iter()
            .map(|c| EngineFact {
                subject: subject.clone(),
                predicate: c.field.clone(),
                value: match c.value {
                    serde_json::Value::String(s) => s,
                    v => v.to_string(),
                },
                cite: Cite::Field {
                    object: subject.clone(),
                    field: c.field,
                    changed_at: c.changed_at,
                },
            })
            .collect())
    }
}
