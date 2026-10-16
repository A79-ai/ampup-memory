//! Running text: a note, a doc, a pull request, anything no other type claims. Facts cite a paragraph (its byte
//! offset and the heading above it). Its catalog is the built-in `engineering` schema, the nine kinds the
//! extractor has always written, so episodes of no other type are read as before.

use anyhow::Result;

use super::{Cite, EpisodeType, Format, Unit};
use crate::Episode;

pub struct Doc;

impl EpisodeType for Doc {
    fn name(&self) -> &'static str {
        "doc"
    }
    fn format(&self) -> Format {
        Format::Text
    }
    fn source_prefixes(&self) -> &'static [&'static str] {
        &[]
    }
    /// The catch-all: every episode no other type claims.
    fn claims(&self, _ep: &Episode) -> bool {
        true
    }
    fn catalog_json(&self) -> &'static str {
        include_str!("../../../schemas/engineering.json")
    }
    fn instructions(&self) -> &'static str {
        "Running text: a note, a doc or a pull request. Write durable facts a teammate would want remembered, each \
         citing the paragraph it comes from."
    }
    fn units(&self, ep: &Episode) -> Result<Vec<Unit>> {
        let text = String::from_utf8_lossy(&ep.body);
        let mut out = vec![];
        let mut heading: Option<String> = None;
        let mut offset = 0;
        for para in text.split("\n\n") {
            let start = offset;
            offset += para.len() + 2;
            let p = para.trim();
            if p.is_empty() {
                continue;
            }
            if let Some(h) = p.lines().next().filter(|l| l.starts_with('#')) {
                heading = Some(h.trim_start_matches('#').trim().to_string());
            }
            out.push(Unit {
                index: out.len(),
                speaker: None,
                text: p.to_string(),
                cite: Cite::Span {
                    offset: start,
                    len: para.len(),
                    heading: heading.clone(),
                },
            });
        }
        Ok(out)
    }
}
