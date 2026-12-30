//! An org's or a team's table the catalog lists and the store has no metadata file of. What needs that table is told to
//! come again ([`crate::retry::TABLE_GONE`]), and no table is made in its place. Everything else is answered, that org's
//! too. It is looked for again until it loads ([`Store::look_for_missing`]).
//!
//! Only where the store says that file isn't there. After any other error, a timeout for instance, nothing is known of
//! the table; and a system table is every org's, so one that doesn't load is an error as before.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Context, Result};
use iceberg::table::Table;
use iceberg::{Catalog, NamespaceIdent, TableIdent};

use crate::{Scope, Store, retry};

/// The tables that are missing now, by namespace, as this server last found them.
#[derive(Default)]
pub(crate) struct Missing(std::sync::Mutex<BTreeMap<String, BTreeSet<String>>>);

/// A table is loaded again after this long before it counts as missing: a compaction by another server may have deleted
/// the file the catalog had just named.
const LOOK_AGAIN: Duration = Duration::from_millis(200);

/// Whether `ns` is an org's memory, or one of its teams'.
pub(crate) fn is_an_orgs(ns: &str) -> bool {
    matches!(
        Scope::of_namespace(ns),
        Some(Scope::Org | Scope::NamedOrg(_) | Scope::Team(_))
    )
}

/// Whether `e` is that a table is missing.
pub fn is_missing(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains(retry::TABLE_GONE)
}

/// A check of a table before a scope is used: one that is missing is no error of its own. What reads or writes that table
/// says so ([`load`]), the state a scope is read by too, and what doesn't need it goes on.
pub(crate) fn left_to_its_reader(ensured: Result<()>) -> Result<()> {
    match ensured {
        Err(e) if is_missing(&e) => Ok(()),
        ensured => ensured,
    }
}

/// What a look at a missing table found ([`Store::look_for_missing`]).
pub enum Found {
    Missing,
    /// It loads, or the catalog has it no more, or its org or team was deleted.
    Over(&'static str),
}

/// The table `ident` as `catalog` has it now: an error that says [`retry::TABLE_GONE`] where it is an org's or a team's,
/// the catalog lists it and its metadata file is gone. `known`: it was so already, and isn't looked at twice.
pub(crate) async fn load(catalog: &dyn Catalog, ident: &TableIdent, known: bool) -> Result<Table> {
    let load = async || anyhow::Ok(catalog.load_table(ident).await?);
    let mut e = match load().await {
        Err(e) if retry::is_swept(&e) && is_an_orgs(&ident.namespace().to_url_string()) => e,
        done => return done,
    };
    if !known {
        tokio::time::sleep(LOOK_AGAIN).await;
        e = match load().await {
            Err(e) if retry::is_swept(&e) => e,
            done => return done,
        };
        if !catalog.table_exists(ident).await? {
            return Err(e);
        }
    }
    Err(retry::heard(e.context(retry::TABLE_GONE)))
}

impl Missing {
    /// [`load`], a table that is missing noted.
    pub(crate) async fn load(&self, catalog: &dyn Catalog, ns: &str, name: &str) -> Result<Table> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
        let known = (self.0.lock().unwrap().get(ns)).is_some_and(|t| t.contains(name));
        let table = load(catalog, &ident, known).await;
        if !known && table.as_ref().is_err_and(is_missing) {
            let mut missing = self.0.lock().unwrap();
            if missing.entry(ns.into()).or_default().insert(name.into()) {
                eprintln!("{}", said(ns, name));
            }
            count(&missing);
        }
        table
    }
}

impl Store {
    /// [`Missing::load`].
    pub(crate) async fn loaded(&self, ns: &str, name: &str) -> Result<Table> {
        self.dir.missing.load(&*self.catalog(), ns, name).await
    }

    /// The tables missing now, by namespace and name.
    pub fn missing(&self) -> Vec<(String, String)> {
        let missing = self.dir.missing.0.lock().unwrap();
        (missing.iter())
            .flat_map(|(ns, tables)| tables.iter().map(|t| (ns.clone(), t.clone())))
            .collect()
    }

    /// Looks for the missing table `ns`.`name` again.
    pub async fn look_for_missing(&self, ns: &str, name: &str) -> Result<Found> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
        let over = match self.catalog().load_table(&ident).await {
            Ok(_) => "it loads again",
            Err(e) => {
                let e = anyhow::Error::from(e);
                // Asked first: with its namespace gone, some catalogs can't say whether the table is there.
                if crate::offboard::is_deleted(&self.directory().await?.dir, ns) {
                    "its org or team was deleted"
                } else if !self.catalog().table_exists(&ident).await? {
                    "the catalog has it no more"
                } else if retry::is_swept(&e) {
                    return Ok(Found::Missing);
                } else {
                    return Err(e).with_context(|| format!("load {ns}.{name}"));
                }
            }
        };
        let mut missing = self.dir.missing.0.lock().unwrap();
        if let Some(tables) = missing.get_mut(ns) {
            tables.remove(name);
        }
        missing.retain(|_, tables| !tables.is_empty());
        count(&missing);
        Ok(Found::Over(over))
    }
}

/// The log's line on a missing table, when it is found and while it lasts.
pub fn said(ns: &str, name: &str) -> String {
    format!(
        "table {ns}.{name} is missing its metadata file: what needs it is refused until the file is back, and no table is \
         made in its place. Put the file back from a backup, or delete the org or team"
    )
}

/// By table, how many orgs lack it, or a team of theirs: 0 for one that is back.
fn count(missing: &BTreeMap<String, BTreeSet<String>>) {
    let mut lacks: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (ns, tables) in missing {
        for t in tables {
            lacks
                .entry(t)
                .or_default()
                .extend(crate::cell::org_of_namespace(ns));
        }
    }
    let gauge = &crate::metrics::ORGS_MISSING_A_TABLE;
    gauge.reset();
    for (table, orgs) in lacks {
        gauge.with_label_values(&[table]).set(orgs.len() as i64);
    }
}
