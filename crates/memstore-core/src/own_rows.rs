//! The write of a side table's rows (usage totals, spans, model calls, scores, scripts) that no ledger row names: kept
//! only by the org or team it began in.
//!
//! **The check.** The table is found first, then the directory is read. A write is refused if its org or team was
//! deleted, cleared or made again since it began ([`crate::log_org::begun`]). Nothing else refuses one.
//!
//! **Why nothing slips between.** A delete or a clear is in the directory before it drops any table. One that is
//! recorded after the read drops the very table that was found, and rows are never appended to one dropped or made again
//! meanwhile: an append is to one table, by its uuid.
//!
//! **A clear under way.** It is in the directory before the tables go, so a write that began after it may find a table
//! that is about to go. It is told to send again until the clear has let its turn go.
//!
//! **Cost.** What was read is remembered by the table's uuid, so an org's writes read the directory once for each of its
//! tables and server start, and again once the table was rewritten, not at each write.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::Result;
use iceberg::spec::Schema;
use iceberg::table::Table;
use prometheus::{IntCounterVec, Opts};

use crate::people::directory::Directory;
use crate::{DEFAULT_ORG, Scope, Store, offboard, retry};

/// How long a write tries again when the directory can't be read, or while its org is being cleared: a span or a score
/// has no sender to repeat it.
const PATIENCE: Duration = Duration::from_secs(5);
const PAUSE: Duration = Duration::from_millis(250);

/// Most tables a server remembers the making of; past it, it starts again.
const REMEMBERED: usize = 100_000;

/// Writes given up after [`PATIENCE`], by table.
pub static GIVEN_UP: LazyLock<IntCounterVec> = LazyLock::new(|| {
    let c = IntCounterVec::new(
        Opts::new(
            "memstore_side_writes_given_up_total",
            "Writes of usage totals, spans, model calls, scores or scripts given up because the directory couldn't be read or their org was being cleared, by table",
        ),
        &["table"],
    )
    .unwrap();
    TABLES.iter().for_each(|t| {
        c.with_label_values(&[t]);
    });
    c
});

const TABLES: [&str; 5] = [
    crate::usage_days::USAGE_DAYS,
    crate::otel_spans::OTEL_SPANS,
    crate::otel_calls::OTEL_CALLS,
    crate::otel_scores::OTEL_SCORES,
    crate::scripts::SCRIPTS,
];

/// Since when (µs) `scope`'s rows are its own, by `dir`; 0 for a memory the directory doesn't know, as a local server's.
/// None: it was deleted.
fn since(dir: &Directory, scope: &Scope) -> Option<i64> {
    if offboard::is_deleted(dir, &scope.namespace()) {
        return None;
    }
    match scope.org_name().and_then(|o| dir.orgs.get(o)) {
        Some(org) => org.since_in(scope),
        None => Some(0),
    }
}

impl Store {
    /// `scope`'s table `name`, made if there is none, for a write of this task's; and since when its rows are the
    /// scope's (µs).
    pub(crate) async fn own_target(
        &self,
        scope: &Scope,
        name: &str,
        schema: impl Fn() -> Result<Schema>,
    ) -> Result<(Table, i64)> {
        let asked = Instant::now();
        loop {
            let e = match self.own_target_now(scope, name, schema()?).await {
                Ok(t) => return Ok(t),
                Err(e) => e,
            };
            let text = format!("{e:#}");
            if ![retry::NOT_CHECKED, retry::CLEARING]
                .iter()
                .any(|m| text.contains(m))
            {
                return Err(e);
            }
            if asked.elapsed() >= PATIENCE {
                GIVEN_UP.with_label_values(&[name]).inc();
                return Err(retry::heard(e));
            }
            tokio::time::sleep(PAUSE).await;
        }
    }

    async fn own_target_now(
        &self,
        scope: &Scope,
        name: &str,
        schema: Schema,
    ) -> Result<(Table, i64)> {
        let ns = scope.namespace();
        self.ensure_table(&ns, name, schema).await?;
        // The table before the directory: a delete recorded after the read then drops this one.
        let table = self.write_target(&ns, name).await?;
        let org = match scope.org_name() {
            // Neither is ever deleted or cleared.
            None | Some(DEFAULT_ORG) => return Ok((table, 0)),
            Some(org) => org,
        };
        // None: nothing says when it began, so only a delete refuses it.
        let began = self.place();
        let in_time = |made: i64| began.is_none_or(|b| made <= b);
        let uuid = table.metadata().uuid();
        let known = self.dir.made.lock().unwrap().get(&uuid).copied();
        // Of the making this server's directory has too, read no earlier than this write began: a table found before a
        // clear isn't the one after it.
        if let (Some(made), Some(held)) = (known, self.directory_held().await)
            && began.is_none_or(|b| held.last_at >= b)
            && since(&held.dir, scope) == Some(made)
            && in_time(made)
        {
            return Ok((table, made));
        }
        let unread = |e: anyhow::Error| e.context(retry::NOT_CHECKED);
        let dir = Box::pin(Directory::fresh(self)).await.map_err(unread)?;
        let Some(made) = since(&dir, scope).filter(|m| in_time(*m)) else {
            return Err(retry::heard(anyhow::anyhow!(retry::DELETED)));
        };
        // A clear is recorded before it drops the tables: until it is over, this may be one it is about to drop.
        if dir.orgs.get(org).is_some_and(|o| o.cleared_at > 0) {
            let key = format!("purge:{}", Scope::org(org)?);
            if crate::writer::is_held(self, &key).await.map_err(unread)? {
                anyhow::bail!(retry::CLEARING);
            }
        }
        let mut all = self.dir.made.lock().unwrap();
        if all.len() >= REMEMBERED {
            all.clear();
        }
        all.insert(uuid, made);
        Ok((table, made))
    }
}
