//! What each person's coding agents used on their own machine, by day (`usage_days`): totals their client worked out
//! there and sent, never a session, a prompt or a path (`memstore`'s `local_usage` says what one holds, a repository's
//! name among it, and who may send it). A side table of its scope, read by the usage pages alone: no search, listing or export reads
//! it.
//!
//! Rows are only added. A day of one person's machine is its newest row, so a day sent again replaces what was sent
//! before; [`Store::prune_usage_days`] drops the replaced rows and the days too old to be read. A forgotten person's
//! rows go with them ([`Store::forget_usage_days`]).

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::{ArrayRef, BooleanArray, RecordBatch, StringArray};
use iceberg::spec::PrimitiveType;

use crate::{Scope, Store, now_micros, strings, timestamps};

/// The table's name.
pub const USAGE_DAYS: &str = "usage_days";

/// One day of one person's machine (or, for a `day` that names no date, something else kept once for the machine).
#[derive(Clone, Debug, PartialEq)]
pub struct UsageDay {
    /// Whose, normalised ([`crate::auth::acl::norm_id`]).
    pub person: String,
    /// The machine, as its client names it: an opaque id.
    pub machine: String,
    pub day: String,
    /// Its totals, as JSON.
    pub body: String,
    /// When it was sent (µs).
    pub at: i64,
}

type Key = (String, String, String);

fn rows_of(b: &RecordBatch) -> impl Iterator<Item = UsageDay> + use<> {
    let (person, machine, day, body, at) = (
        strings(b, "person"),
        strings(b, "machine"),
        strings(b, "day"),
        strings(b, "body"),
        timestamps(b, "recorded_at"),
    );
    (0..b.num_rows()).map(move |i| UsageDay {
        person: person[i].clone(),
        machine: machine[i].clone(),
        day: day[i].clone(),
        body: body[i].clone(),
        at: at[i].unwrap_or_default(),
    })
}

impl UsageDay {
    fn key(&self) -> Key {
        (self.person.clone(), self.machine.clone(), self.day.clone())
    }
}

/// Each machine's days as their newest row since `since` says, in order.
fn fold(rows: &[RecordBatch], since: i64) -> Vec<UsageDay> {
    let mut newest: HashMap<Key, UsageDay> = HashMap::new();
    for r in rows.iter().flat_map(rows_of).filter(|r| r.at >= since) {
        match newest.get(&r.key()) {
            Some(seen) if seen.at > r.at => {}
            _ => {
                newest.insert(r.key(), r);
            }
        }
    }
    let mut out: Vec<UsageDay> = newest.into_values().collect();
    out.sort_by_key(UsageDay::key);
    out
}

impl Store {
    /// Every day of every machine in `scope`, each as it was last sent; none sent before `since` (µs), when the org was
    /// made or last cleared ([`crate::people::directory::Org::since`]).
    pub async fn usage_days(&self, scope: &Scope, since: i64) -> Result<Vec<UsageDay>> {
        Ok(fold(
            &self.side_rows(&scope.namespace(), USAGE_DAYS).await?,
            since,
        ))
    }

    /// Keeps `days` (day, totals as JSON) of `person`'s `machine`, each in place of what it last sent for that day.
    pub async fn put_usage_days(
        &self,
        scope: &Scope,
        person: &str,
        machine: &str,
        days: &[(String, String)],
    ) -> Result<()> {
        if days.is_empty() {
            return Ok(());
        }
        let ns = scope.namespace();
        let schema = || {
            crate::schema(&[
                ("person", true, PrimitiveType::String),
                ("machine", true, PrimitiveType::String),
                ("day", true, PrimitiveType::String),
                ("body", true, PrimitiveType::String),
                ("recorded_at", true, PrimitiveType::Timestamptz),
            ])
        };
        let (table, since) = self.own_target(scope, USAGE_DAYS, schema).await?;
        let person = crate::auth::acl::norm_id(person.trim());
        let same = |v: &str| -> ArrayRef { Arc::new(StringArray::from(vec![v; days.len()])) };
        let each = |f: &dyn Fn(&(String, String)) -> String| -> ArrayRef {
            Arc::new(StringArray::from_iter_values(days.iter().map(f)))
        };
        // Never before the org was made, by whichever server's clock: it would be left out ([`Store::usage_days`]).
        let now = now_micros().max(since);
        let kept = crate::append(
            &*self.catalog(),
            &table,
            vec![
                ("person", same(&person)),
                ("machine", same(machine)),
                ("day", each(&|d| d.0.clone())),
                ("body", each(&|d| d.1.clone())),
                ("recorded_at", crate::ts(days.iter().map(|_| Some(now)))),
            ],
            crate::OnConflict::Recommit,
        )
        .await;
        // Failed too: its answer may have been lost, so the next read looks again.
        self.forget_missing(&ns, USAGE_DAYS);
        self.invalidate(&ns, USAGE_DAYS);
        kept.context("keep usage by day")?;
        Ok(())
    }

    /// Deletes everything `user`'s machines sent into one namespace; how many rows.
    pub async fn forget_usage_days(&self, ns: &str, user: &str) -> Result<usize> {
        self.rewrite_table(ns, USAGE_DAYS, &mut |b| {
            Ok(strings(b, "person")
                .iter()
                .map(|p| Some(!crate::people::directory::forgets(p, user)))
                .collect())
        })
        .await
    }

    /// Drops the rows a later one replaced, the days before `oldest` (`YYYY-MM-DD`) and what was sent before `since`
    /// (µs); how many rows. Nothing is
    /// rewritten until there are at least `least` of them.
    pub async fn prune_usage_days(
        &self,
        ns: &str,
        oldest: &str,
        since: i64,
        least: usize,
    ) -> Result<usize> {
        let rows = self.side_rows_now(ns, USAGE_DAYS).await?;
        let kept: HashMap<Key, i64> = fold(&rows, since)
            .into_iter()
            .map(|r| (r.key(), r.at))
            .collect();
        // A name that is no date (it starts with no digit) sorts after every date, so it is never too old.
        let stays = |r: &UsageDay| {
            r.day.as_str() >= oldest
                && r.at >= since
                && kept.get(&r.key()).is_none_or(|newest| r.at >= *newest)
        };
        let gone = rows.iter().flat_map(rows_of).filter(|r| !stays(r)).count();
        if gone < least.max(1) {
            return Ok(0);
        }
        self.rewrite_table(ns, USAGE_DAYS, &mut |b| {
            Ok(BooleanArray::from_iter(rows_of(b).map(|r| Some(stays(&r)))))
        })
        .await
    }
}
