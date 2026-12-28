//! The stored texts of a scope against its records, both ways: texts no record names (what a save that stopped left), and
//! current records whose text isn't there. Counted only: no text is opened, repaired or deleted.
//!
//! A save or a purge under way is taken for neither. A record is current only once its text was put and looked at
//! ([`Store::check_bodies`]), so the records are read before the texts are listed, and one that seems to have lost its text
//! is looked at again, record first. A save puts its text anew, so its age keeps it from being an unnamed one; the rows,
//! read after the listing, keep it from being counted as young once its row is there. A purge takes the row first, then
//! the text, so an unnamed text is looked at again too: only one still there is counted.

use anyhow::Result;
use arrow_array::RecordBatch;
use futures::TryStreamExt;
use iceberg::table::Table;
use iceberg::{NamespaceIdent, TableIdent};
use roaring::RoaringBitmap;

use super::unnamed::LEFT_AFTER;
use crate::{EPISODES, Episode, FORGOTTEN, MAIN, Scope, Store, strings};

/// How many records that seem to have lost their text are looked at again: with more, the number is of these alone. And
/// how many unnamed texts: more are counted as listed.
const LOOKS: usize = 1000;

/// What [`Store::count_texts`] found, counts only.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct Texts {
    /// Current records whose text isn't there, or is empty though the record's isn't.
    pub lost: usize,
    /// Whether more than [`LOOKS`] seemed lost: `lost` is then of the first ones only.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub lost_at_least: bool,
    /// Texts no record names, older than [`LEFT_AFTER`].
    pub unnamed: usize,
    pub unnamed_bytes: u64,
    /// Those younger: saves under way are among them.
    pub younger: usize,
    /// Objects of no bytes no current record names.
    pub empty: usize,
    /// Objects a purge puts to read the storage's clock.
    pub clocks: usize,
    /// Objects whose name is no record's id.
    pub other: usize,
}

/// A text no current record names.
struct Stray {
    id: String,
    bytes: u64,
    young: bool,
}

impl Store {
    /// Counts `scope`'s stored texts against its records. An error where either can't be read whole: never a number from
    /// half a listing.
    pub async fn count_texts(&self, scope: &Scope) -> Result<Texts> {
        let before = (chrono::Utc::now() - LEFT_AFTER).timestamp_millis();
        let ns = scope.namespace();
        let ident = TableIdent::new(NamespaceIdent::new(ns.clone()), EPISODES.into());
        let mut out = Texts::default();
        if !self.catalog().table_exists(&ident).await? {
            return Ok(out);
        }
        let vis = self.fresh_visibility(scope, MAIN).await?;
        let table = self.load_fresh(&ident).await?;
        let op = operator_of(&table)?;

        // A bit a record, not its id: a scope may hold hundreds of thousands.
        let mut there = RoaringBitmap::new();
        let mut strays: Vec<Stray> = vec![];
        let mut listed = Box::pin(listed(&op).await?);
        while let Some(found) = listed.try_next().await? {
            let Text { id, bytes, at } = match found {
                Listed::Text(t) => t,
                Listed::Clock => {
                    out.clocks += 1;
                    continue;
                }
                Listed::Other => {
                    out.other += 1;
                    continue;
                }
            };
            match vis
                .acls
                .contains_key(&id)
                .then(|| vis.index.ordinal(&id))
                .flatten()
            {
                Some(_) if bytes == 0 => {}
                Some(n) => {
                    there.insert(n);
                }
                None if bytes == 0 => out.empty += 1,
                None => strays.push(Stray {
                    id,
                    bytes,
                    young: at.is_none_or(|t| t >= before),
                }),
            }
        }

        if !strays.is_empty() {
            let named = self.rows_of(&table, &strays).await?;
            for s in strays.iter().filter(|s| !named.contains(&s.id)) {
                match s.young {
                    true => out.younger += 1,
                    false => {
                        // Not the one a purge took since the listing.
                        if out.unnamed < LOOKS && !text_there(&op, &s.id).await? {
                            continue;
                        }
                        out.unnamed += 1;
                        out.unnamed_bytes += s.bytes;
                    }
                }
            }
        }

        let mut lost: Vec<&String> = vis
            .acls
            .iter()
            // A forgotten one is no one's to read, whatever became of its text.
            .filter(|(_, acl)| !acl.iter().any(|a| a == FORGOTTEN))
            .filter(|(id, _)| vis.index.ordinal(id).is_none_or(|n| !there.contains(n)))
            .map(|(id, _)| id)
            .take(LOOKS + 1)
            .collect();
        if !lost.is_empty() {
            out.lost_at_least = lost.len() > LOOKS;
            lost.truncate(LOOKS);
            let current = self.current_episodes(scope).await?;
            for id in lost {
                let Some(e) = current.get(id) else { continue };
                if e.acl.iter().any(|a| a == FORGOTTEN) {
                    continue;
                }
                let gone = match op.stat(&format!("bodies/{id}")).await {
                    Ok(m) => m.content_length() == 0 && !is_empty_record(e),
                    Err(e) if e.kind() == opendal::ErrorKind::NotFound => true,
                    Err(e) => return Err(unread(LOOK, e)),
                };
                out.lost += usize::from(gone);
            }
        }
        Ok(out)
    }

    /// The ids among `strays` that have a row in the episodes table as it is now, whatever commit or branch wrote it. A
    /// data file at a time: only the ids asked for are kept.
    async fn rows_of(
        &self,
        listed: &Table,
        strays: &[Stray],
    ) -> Result<std::collections::HashSet<String>> {
        let ids: std::collections::HashSet<&str> = strays.iter().map(|s| s.id.as_str()).collect();
        let table = self.load_fresh(listed.identifier()).await?;
        anyhow::ensure!(
            table.metadata().uuid() == listed.metadata().uuid()
                && table.metadata().location() == listed.metadata().location(),
            "the table was made again or moved meanwhile"
        );
        let mut named = std::collections::HashSet::new();
        for task in crate::scan_tasks(&table, Some(&["episode_id"]), None).await? {
            let rows: Vec<RecordBatch> = crate::read_task(&table, task).await?;
            for b in &rows {
                named.extend(
                    strings(b, "episode_id")
                        .into_iter()
                        .filter(|id| ids.contains(id.as_str())),
                );
            }
        }
        Ok(named)
    }
}

/// What a listing of a table's stored texts finds.
pub(super) enum Listed {
    Text(Text),
    /// An object a purge puts to read the storage's clock.
    Clock,
    /// One whose name is no record's id.
    Other,
}

/// A stored text as its listing says it, never opened.
pub(super) struct Text {
    pub(super) id: String,
    pub(super) bytes: u64,
    /// When it was put, in milliseconds.
    at: Option<i64>,
}

/// The storage of `table`'s own folder.
pub(super) fn operator_of(table: &Table) -> Result<opendal::Operator> {
    let props = table.file_io().config().props().clone();
    let loc = crate::platform::located(table.metadata().location(), &props);
    Ok(crate::writer::operator(loc.trim_end_matches('/'), &props)?
        .layer(opendal::layers::RetryLayer::new()))
}

/// The texts stored under `op`, a page of the listing at a time.
pub(super) async fn listed(
    op: &opendal::Operator,
) -> Result<impl futures::Stream<Item = Result<Listed>> + '_> {
    let listing = |e| unread("the texts couldn't be listed", e);
    let entries = op.lister_with("bodies/").await.map_err(listing)?;
    Ok(entries
        .map_err(listing)
        .try_filter_map(move |e| async move {
            if e.metadata().is_dir() {
                return Ok(None);
            }
            let id = e.name();
            if id.starts_with(crate::stored_bodies::CLOCK) {
                return Ok(Some(Listed::Clock));
            }
            if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(Some(Listed::Other));
            }
            let (at, bytes) = match e.metadata().last_modified() {
                Some(at) => (Some(at), e.metadata().content_length()),
                // A local disk's listing doesn't say.
                None => match op.stat(e.path()).await {
                    Ok(m) => (m.last_modified(), m.content_length()),
                    Err(e) if e.kind() == opendal::ErrorKind::NotFound => return Ok(None),
                    Err(e) => return Err(unread(LOOK, e)),
                },
            };
            Ok(Some(Listed::Text(Text {
                id: id.to_string(),
                bytes,
                at: at.map(|t| t.into_inner().as_millisecond()),
            })))
        }))
}

/// Whether the text of `id` is there now.
async fn text_there(op: &opendal::Operator, id: &str) -> Result<bool> {
    op.exists(&format!("bodies/{id}"))
        .await
        .map_err(|e| unread(LOOK, e))
}

const LOOK: &str = "a text couldn't be looked at";

/// `what` and the kind of `e`, for the log. Not `e`'s own words: they name the object, so the record.
fn unread(what: &str, e: opendal::Error) -> anyhow::Error {
    anyhow::anyhow!("{what}: {}", e.kind())
}

/// Whether the text `e` was saved with is itself empty: its id says so.
fn is_empty_record(e: &Episode) -> bool {
    e.episode_id == Episode::sourced(&e.source, b"", &[]).episode_id
        || e.episode_id == Episode::new(&e.source, b"", &[]).episode_id
}
