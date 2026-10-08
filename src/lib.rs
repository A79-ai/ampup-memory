//! Adaptive memory store engine: facts live in Iceberg tables in the customer's catalog,
//! and one ledger table is the commit point (spec v1.1, "Storage and commit model").
//! A row is visible only once the ledger row for its commit has landed, and a fact is
//! visible to a principal only if they can see every episode it was derived from.

pub mod platform;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::{
    Array, ArrayRef, RecordBatch, StringArray, TimestampMicrosecondArray, cast::AsArray,
    types::TimestampMicrosecondType,
};
use bytes::Bytes;
use futures::TryStreamExt;
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::spec::{DataFileFormat, FormatVersion, NestedField, PrimitiveType, Schema, Type};
use iceberg::table::Table;
use iceberg::transaction::{AddColumn, ApplyTransactionAction, Transaction};
use iceberg::writer::base_writer::data_file_writer::DataFileWriterBuilder;
use iceberg::writer::file_writer::ParquetWriterBuilder;
use iceberg::writer::file_writer::location_generator::{
    DefaultFileNameGenerator, DefaultLocationGenerator,
};
use iceberg::writer::file_writer::rolling_writer::RollingFileWriterBuilder;
use iceberg::writer::{IcebergWriter, IcebergWriterBuilder};
use iceberg::{Catalog, NamespaceIdent, TableCreation, TableIdent};
use sha2::{Digest, Sha256};

pub const SYSTEM_NS: &str = "memory_system";
const LEDGER: &str = "ledger";
const FACTS: &str = "facts";
const EPISODES: &str = "episodes";

/// A scope is a physical namespace, so the catalog's own grants enforce it in every engine.
#[derive(Clone, Debug, PartialEq)]
pub enum Scope {
    Org,
    Team(String),
    User(String),
}

impl Scope {
    pub fn namespace(&self) -> String {
        match self {
            Scope::Org => "memory_org".into(),
            Scope::Team(id) => format!("memory_team_{id}"),
            Scope::User(id) => format!("memory_user_{id}"),
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.split_once(':') {
            None if s == "org" => Scope::Org,
            Some(("team", id)) => Scope::Team(id.into()),
            Some(("user", id)) => Scope::User(id.into()),
            _ => anyhow::bail!("scope must be org, team:<id> or user:<id>, got {s}"),
        })
    }
}

/// Who is reading. Groups come from the customer's IdP (SCIM); the engine defines none.
#[derive(Clone, Debug)]
pub struct Principal {
    pub user: String,
    pub groups: Vec<String>,
}

impl Principal {
    pub fn new(user: &str, groups: &[&str]) -> Self {
        Principal {
            user: user.into(),
            groups: groups.iter().map(|g| g.to_string()).collect(),
        }
    }

    /// ACL entries are `*`, `user:<id>` or `group:<id>`.
    pub fn can_see(&self, acl: &[String]) -> bool {
        acl.iter().any(|a| match a.split_once(':') {
            _ if a == "*" => true,
            Some(("user", u)) => u == self.user,
            Some(("group", g)) => self.groups.iter().any(|mine| mine == g),
            _ => false,
        })
    }
}

/// A raw source record (chat, call, CRM row...). Its body is stored once, content-addressed,
/// in the customer's bucket (D-2); its metadata row lives in the scope's `episodes` table.
#[derive(Clone, Debug, PartialEq)]
pub struct Episode {
    /// sha256 of the body, hex.
    pub episode_id: String,
    pub source: String,
    pub occurred_at: i64,
    /// Who may see this episode at its source; facts inherit it (D-6).
    pub acl: Vec<String>,
    pub body: Vec<u8>,
}

impl Episode {
    pub fn new(source: &str, body: &[u8], acl: &[&str]) -> Self {
        let episode_id = Sha256::digest(body)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Episode {
            episode_id,
            source: source.into(),
            occurred_at: now_micros(),
            acl: acl.iter().map(|a| a.to_string()).collect(),
            body: body.to_vec(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fact {
    pub fact_id: String,
    pub entity: String,
    pub predicate: String,
    pub value: String,
    /// Valid time (D-3), microseconds since epoch; `valid_to = None` means still true.
    pub valid_from: i64,
    pub valid_to: Option<i64>,
    pub source_episodes: Vec<String>,
}

impl Fact {
    pub fn new(entity: &str, predicate: &str, value: &str) -> Self {
        Fact {
            fact_id: uuid::Uuid::new_v4().to_string(),
            entity: entity.into(),
            predicate: predicate.into(),
            value: value.into(),
            valid_from: now_micros(),
            valid_to: None,
            source_episodes: vec![],
        }
    }

    pub fn from_episodes(mut self, episodes: &[&Episode]) -> Self {
        self.source_episodes = episodes.iter().map(|e| e.episode_id.clone()).collect();
        self
    }
}

pub const MAIN: &str = "main";

struct LedgerRow {
    commit_id: String,
    branch: String,
    parents: Vec<String>,
}

/// Commit graph of one scope. Every commit names its parents, so what a branch sees is
/// everything reachable from its heads, as in git.
struct Ledger {
    rows: Vec<LedgerRow>,
}

impl Ledger {
    /// Commits on `branch` that no other commit on `branch` names as a parent.
    /// Concurrent writers can leave several heads; readers see all of them (no lost commits).
    // ponytail: forks stay forked until the next commit names every head as a parent; a
    // strictly linear ledger needs a conditional append (M7 check=concurrent-commits).
    fn heads(&self, branch: &str) -> Vec<String> {
        let on_branch = || self.rows.iter().filter(|r| r.branch == branch);
        let named: HashSet<&str> = on_branch()
            .flat_map(|r| r.parents.iter().map(String::as_str))
            .collect();
        on_branch()
            .filter(|r| !named.contains(r.commit_id.as_str()))
            .map(|r| r.commit_id.clone())
            .collect()
    }

    fn reachable(&self, from: &[String]) -> HashSet<String> {
        let parents: HashMap<&str, &[String]> = self
            .rows
            .iter()
            .map(|r| (r.commit_id.as_str(), r.parents.as_slice()))
            .collect();
        let mut seen = HashSet::new();
        let mut stack: Vec<String> = from.to_vec();
        while let Some(c) = stack.pop() {
            // Merges make diamonds; visiting a commit twice would make this exponential.
            if !seen.insert(c.clone()) {
                continue;
            }
            if let Some(ps) = parents.get(c.as_str()) {
                stack.extend(ps.iter().filter(|p| !seen.contains(*p)).cloned());
            }
        }
        seen
    }

    fn visible(&self, branch: &str) -> HashSet<String> {
        self.reachable(&self.heads(branch))
    }

    /// The parents of a branch's creation row: main's heads when it was created.
    fn base(&self, branch: &str) -> Option<Vec<String>> {
        let ids: HashSet<&str> = self
            .rows
            .iter()
            .filter(|r| r.branch == branch)
            .map(|r| r.commit_id.as_str())
            .collect();
        self.rows
            .iter()
            .find(|r| r.branch == branch && !r.parents.iter().any(|p| ids.contains(p.as_str())))
            .map(|r| r.parents.clone())
    }
}

pub struct Store {
    catalog: Arc<dyn Catalog>,
}

impl Store {
    pub fn new(catalog: Arc<dyn Catalog>) -> Self {
        Store { catalog }
    }

    /// Create the system ledger and the scope's tables if missing.
    pub async fn ensure_scope(&self, scope: &Scope) -> Result<()> {
        let ns = scope.namespace();
        self.ensure_table(SYSTEM_NS, LEDGER, ledger_schema()?)
            .await?;
        self.ensure_table(&ns, EPISODES, episodes_schema()?).await?;
        self.ensure_table(&ns, FACTS, facts_schema()?).await
    }

    async fn ensure_table(&self, ns: &str, name: &str, schema: Schema) -> Result<()> {
        let ns_ident = NamespaceIdent::new(ns.into());
        if !self.catalog.namespace_exists(&ns_ident).await? {
            self.catalog
                .create_namespace(&ns_ident, HashMap::new())
                .await
                .with_context(|| format!("create namespace {ns}"))?;
        }
        let ident = TableIdent::new(ns_ident.clone(), name.into());
        if !self.catalog.table_exists(&ident).await? {
            let creation = TableCreation::builder()
                .name(name.into())
                .schema(schema)
                // Snowflake Horizon accepts external writes on v2 tables only.
                .format_version(FormatVersion::V2)
                .build();
            self.catalog
                .create_table(&ns_ident, creation)
                .await
                .with_context(|| format!("create table {ns}.{name}"))?;
            return Ok(());
        }
        // Additive evolution: add any optional column the engine knows and the table lacks.
        let table = self.catalog.load_table(&ident).await?;
        let current = table.metadata().current_schema().clone();
        let missing: Vec<_> = schema
            .as_struct()
            .fields()
            .iter()
            .filter(|f| current.field_by_name(&f.name).is_none())
            .collect();
        if !missing.is_empty() {
            let tx = Transaction::new(&table);
            let mut action = tx.update_schema();
            for f in missing {
                anyhow::ensure!(
                    !f.required,
                    "cannot add required column {ns}.{name}.{}",
                    f.name
                );
                action = action.add_column(AddColumn::optional(&f.name, (*f.field_type).clone()));
            }
            action
                .apply(tx)?
                .commit(&*self.catalog)
                .await
                .with_context(|| format!("evolve schema of {ns}.{name}"))?;
        }
        Ok(())
    }

    /// Write episodes and facts on `main`, then append the ledger row. Returns the commit id.
    pub async fn commit(
        &self,
        scope: &Scope,
        actor: &str,
        episodes: &[Episode],
        facts: &[Fact],
    ) -> Result<String> {
        self.commit_on(scope, MAIN, actor, episodes, facts).await
    }

    /// Same as [`Store::commit`], on a named branch.
    pub async fn commit_on(
        &self,
        scope: &Scope,
        branch: &str,
        actor: &str,
        episodes: &[Episode],
        facts: &[Fact],
    ) -> Result<String> {
        let ledger = self.ledger(scope).await?;
        anyhow::ensure!(
            branch == MAIN || ledger.base(branch).is_some(),
            "no branch {branch:?} in {}",
            scope.namespace()
        );
        let commit_id = self.write_pending(scope, episodes, facts).await?;
        self.append_ledger(&commit_id, scope, branch, &ledger.heads(branch), actor)
            .await?;
        Ok(commit_id)
    }

    /// A branch is a ledger row whose parents are main's heads; it sees main as of then.
    pub async fn create_branch(&self, scope: &Scope, branch: &str, actor: &str) -> Result<()> {
        let ledger = self.ledger(scope).await?;
        anyhow::ensure!(
            branch != MAIN && ledger.base(branch).is_none(),
            "branch {branch:?} already exists in {}",
            scope.namespace()
        );
        let id = uuid::Uuid::new_v4().to_string();
        self.append_ledger(&id, scope, branch, &ledger.heads(MAIN), actor)
            .await
    }

    /// Merge a branch into main: a three-way comparison per (entity, predicate) against the
    /// branch's base. If both sides changed the same key to different values the merge fails
    /// and lists the conflicts; nothing is resolved by last write. Returns the merge commit id.
    pub async fn merge(&self, scope: &Scope, branch: &str, actor: &str) -> Result<String> {
        let ledger = self.ledger(scope).await?;
        let base = ledger
            .base(branch)
            .with_context(|| format!("no branch {branch:?} in {}", scope.namespace()))?;
        let base_set = ledger.reachable(&base);
        let since = |b: &str| -> HashSet<String> {
            ledger
                .reachable(&ledger.heads(b))
                .difference(&base_set)
                .cloned()
                .collect()
        };
        let (main_new, branch_new) = (since(MAIN), since(branch));

        type Changes = HashMap<(String, String), BTreeSet<String>>;
        let (mut main_changes, mut branch_changes) = (Changes::new(), Changes::new());
        for b in scan(&self.table(&scope.namespace(), FACTS).await?).await? {
            let (commit, ent, pred, val) = (
                strings(&b, "commit_id"),
                strings(&b, "entity"),
                strings(&b, "predicate"),
                strings(&b, "value"),
            );
            for i in 0..b.num_rows() {
                let key = (ent[i].clone(), pred[i].clone());
                if main_new.contains(&commit[i]) {
                    main_changes
                        .entry(key.clone())
                        .or_default()
                        .insert(val[i].clone());
                }
                if branch_new.contains(&commit[i]) {
                    branch_changes
                        .entry(key)
                        .or_default()
                        .insert(val[i].clone());
                }
            }
        }
        let mut conflicts: Vec<String> = branch_changes
            .iter()
            .filter_map(|(k, theirs)| {
                let ours = main_changes.get(k)?;
                // Keys only: the values may come from episodes the merging actor cannot see.
                (ours != theirs).then(|| format!("{}.{}", k.0, k.1))
            })
            .collect();
        conflicts.sort();
        anyhow::ensure!(
            conflicts.is_empty(),
            "merge of {branch:?} has {} conflict(s): {}",
            conflicts.len(),
            conflicts.join("; ")
        );

        let mut parents = ledger.heads(MAIN);
        parents.extend(ledger.heads(branch));
        let id = uuid::Uuid::new_v4().to_string();
        self.append_ledger(&id, scope, MAIN, &parents, actor)
            .await?;
        Ok(id)
    }

    /// Step 1 of a commit: bodies, then rows tagged with a pending commit id.
    /// Nothing here is visible until step 2 lands.
    pub async fn write_pending(
        &self,
        scope: &Scope,
        episodes: &[Episode],
        facts: &[Fact],
    ) -> Result<String> {
        for e in episodes {
            for a in &e.acl {
                validate_acl_entry(a)?;
            }
        }
        for f in facts {
            for id in &f.source_episodes {
                anyhow::ensure!(
                    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                    "source episode id must be a sha256 hex digest, got {id:?}"
                );
            }
        }
        let commit_id = uuid::Uuid::new_v4().to_string();
        let ns = scope.namespace();
        if !episodes.is_empty() {
            let table = self.table(&ns, EPISODES).await?;
            for e in episodes {
                // Same body, same path: rewriting it is idempotent.
                table
                    .file_io()
                    .new_output(body_path(&table, &e.episode_id))?
                    .write(Bytes::from(e.body.clone()))
                    .await
                    .with_context(|| format!("write body of episode {}", e.episode_id))?;
            }
            let n = episodes.len();
            let col = |f: fn(&Episode) -> String| -> ArrayRef {
                Arc::new(StringArray::from_iter_values(episodes.iter().map(f)))
            };
            let columns: Vec<ArrayRef> = vec![
                Arc::new(StringArray::from(vec![commit_id.as_str(); n])),
                col(|e| e.episode_id.clone()),
                col(|e| e.source.clone()),
                ts(episodes.iter().map(|e| Some(e.occurred_at))),
                ts(std::iter::repeat_n(Some(now_micros()), n)),
                col(|e| e.acl.join(",")),
            ];
            append(&*self.catalog, &table, columns).await?;
        }
        if !facts.is_empty() {
            let table = self.table(&ns, FACTS).await?;
            let n = facts.len();
            let col = |f: fn(&Fact) -> String| -> ArrayRef {
                Arc::new(StringArray::from_iter_values(facts.iter().map(f)))
            };
            let columns: Vec<ArrayRef> = vec![
                Arc::new(StringArray::from(vec![commit_id.as_str(); n])),
                col(|f| f.fact_id.clone()),
                col(|f| f.entity.clone()),
                col(|f| f.predicate.clone()),
                col(|f| f.value.clone()),
                ts(facts.iter().map(|f| Some(f.valid_from))),
                ts(facts.iter().map(|f| f.valid_to)),
                ts(std::iter::repeat_n(Some(now_micros()), n)),
                col(|f| f.source_episodes.join(",")),
            ];
            append(&*self.catalog, &table, columns).await?;
        }
        Ok(commit_id)
    }

    /// Step 2 of a commit: the atomic step that makes the commit visible (NFR-5).
    pub async fn append_ledger(
        &self,
        commit_id: &str,
        scope: &Scope,
        branch: &str,
        parents: &[String],
        actor: &str,
    ) -> Result<()> {
        let table = self.table(SYSTEM_NS, LEDGER).await?;
        let s = |v: &str| -> ArrayRef { Arc::new(StringArray::from(vec![v])) };
        let columns = vec![
            s(commit_id),
            s(branch),
            s(actor),
            s(&scope.namespace()),
            ts([Some(now_micros())]),
            s(&parents.join(",")),
        ];
        append(&*self.catalog, &table, columns).await
    }

    /// Facts the principal may see in a scope, optionally as of a valid time.
    /// A fact is visible only if it cites at least one source episode and the principal can
    /// see every one of them (D-6); a fact citing an uncommitted episode is hidden (FR-23).
    pub async fn read(
        &self,
        scope: &Scope,
        who: &Principal,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        self.read_on(scope, MAIN, who, valid_at).await
    }

    /// Same as [`Store::read`], on a named branch.
    pub async fn read_on(
        &self,
        scope: &Scope,
        branch: &str,
        who: &Principal,
        valid_at: Option<i64>,
    ) -> Result<Vec<Fact>> {
        let ns = scope.namespace();
        let committed = self.ledger(scope).await?.visible(branch);
        let acls = self.episode_acls(&ns, &committed).await?;
        let visible = |id: &String| acls.get(id).is_some_and(|acl| who.can_see(acl));

        let mut out = vec![];
        for b in scan(&self.table(&ns, FACTS).await?).await? {
            let commit = strings(&b, "commit_id");
            let (fid, ent, pred, val, src) = (
                strings(&b, "fact_id"),
                strings(&b, "entity"),
                strings(&b, "predicate"),
                strings(&b, "value"),
                strings(&b, "source_episodes"),
            );
            let from = timestamps(&b, "valid_from");
            let to = timestamps(&b, "valid_to");
            for i in 0..b.num_rows() {
                if !committed.contains(&commit[i]) {
                    continue;
                }
                if let Some(t) = valid_at
                    && (from[i].unwrap_or(i64::MIN) > t || to[i].is_some_and(|end| end <= t))
                {
                    continue;
                }
                let sources = split_list(&src[i]);
                // Fail closed: a fact with no source episode has no access set to inherit.
                if sources.is_empty() || !sources.iter().all(visible) {
                    continue;
                }
                out.push(Fact {
                    fact_id: fid[i].clone(),
                    entity: ent[i].clone(),
                    predicate: pred[i].clone(),
                    value: val[i].clone(),
                    valid_from: from[i].unwrap_or_default(),
                    valid_to: to[i],
                    source_episodes: sources,
                });
            }
        }
        Ok(out)
    }

    /// An episode's body, if it is committed and the principal may see it.
    pub async fn episode_body(
        &self,
        scope: &Scope,
        who: &Principal,
        episode_id: &str,
    ) -> Result<Option<Vec<u8>>> {
        let ns = scope.namespace();
        let committed = self.ledger(scope).await?.visible(MAIN);
        let acls = self.episode_acls(&ns, &committed).await?;
        if !acls.get(episode_id).is_some_and(|acl| who.can_see(acl)) {
            return Ok(None);
        }
        let table = self.table(&ns, EPISODES).await?;
        let body = table
            .file_io()
            .new_input(body_path(&table, episode_id))?
            .read()
            .await?;
        Ok(Some(body.to_vec()))
    }

    /// The ledger rows for one scope's namespace.
    async fn ledger(&self, scope: &Scope) -> Result<Ledger> {
        let ns = scope.namespace();
        let mut rows = vec![];
        for b in scan(&self.table(SYSTEM_NS, LEDGER).await?).await? {
            let (id, branch, sc) = (
                strings(&b, "commit_id"),
                strings(&b, "branch"),
                strings(&b, "scope"),
            );
            // Rows written before branches existed have no parents column value.
            let parents = optional_strings(&b, "parents");
            for i in 0..b.num_rows() {
                if sc[i] == ns {
                    rows.push(LedgerRow {
                        commit_id: id[i].clone(),
                        branch: branch[i].clone(),
                        parents: split_list(parents[i].as_deref().unwrap_or("")),
                    });
                }
            }
        }
        Ok(Ledger { rows })
    }

    /// ACL per committed episode. An episode ingested again with a new ACL (its source
    /// permissions changed) is visible to the union of its committed ACLs.
    // ponytail: union, not latest-wins. A revoked source permission needs latest-wins by
    // recorded_at; do that with the permission-fidelity check (M7 check=source-acl).
    async fn episode_acls(
        &self,
        ns: &str,
        committed: &HashSet<String>,
    ) -> Result<HashMap<String, Vec<String>>> {
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        for b in scan(&self.table(ns, EPISODES).await?).await? {
            let (commit, id, acl) = (
                strings(&b, "commit_id"),
                strings(&b, "episode_id"),
                strings(&b, "acl"),
            );
            for i in 0..b.num_rows() {
                if committed.contains(&commit[i]) {
                    out.entry(id[i].clone())
                        .or_default()
                        .extend(split_list(&acl[i]));
                }
            }
        }
        Ok(out)
    }

    async fn table(&self, ns: &str, name: &str) -> Result<Table> {
        let ident = TableIdent::new(NamespaceIdent::new(ns.into()), name.into());
        self.catalog
            .load_table(&ident)
            .await
            .with_context(|| format!("load table {ns}.{name}"))
    }
}

/// End-to-end check of the commit model and episode-derived visibility, run unchanged
/// against any catalog. Returns a report; errors on the first broken invariant.
pub async fn smoke(store: &Store, scope: &Scope) -> Result<String> {
    use anyhow::ensure;
    store.ensure_scope(scope).await?;
    let tag = uuid::Uuid::new_v4().to_string();
    let chat = Episode::new(
        "chat",
        format!("[{tag}] Acme moved renewal to Dec 1").as_bytes(),
        &["user:riley"],
    );
    let crm = Episode::new(
        "crm",
        format!("[{tag}] Acme ARR 1.2M").as_bytes(),
        &["group:sales"],
    );
    ensure!(
        Episode::new("chat", &chat.body, &[]).episode_id == chat.episode_id,
        "episode ids are not content-addressed"
    );
    let renewal = Fact::new("acme", "renewal_date", "2026-12-01").from_episodes(&[&chat]);
    let arr = Fact::new("acme", "arr_at_renewal", "1.2M").from_episodes(&[&chat, &crm]);
    let commit_id = store
        .commit(
            scope,
            "smoke",
            &[chat.clone(), crm.clone()],
            &[renewal.clone(), arr.clone()],
        )
        .await?;

    // A crash between the data write and the ledger append must leave nothing visible.
    let orphan = Fact::new("acme", "renewal_date", "ORPHAN-never-committed");
    let orphan_ep = Episode::new("chat", format!("[{tag}] orphan").as_bytes(), &["*"]);
    store
        .write_pending(
            scope,
            std::slice::from_ref(&orphan_ep),
            std::slice::from_ref(&orphan),
        )
        .await?;

    let ids =
        |facts: Vec<Fact>| -> HashSet<String> { facts.into_iter().map(|f| f.fact_id).collect() };
    let riley = Principal::new("riley", &[]);
    let riley_sales = Principal::new("riley", &["sales"]);
    let bob = Principal::new("bob", &["eng"]);

    let seen = ids(store.read(scope, &riley, None).await?);
    ensure!(
        seen.contains(&renewal.fact_id),
        "committed fact not visible to its reader"
    );
    ensure!(
        !seen.contains(&orphan.fact_id),
        "uncommitted fact is visible"
    );
    ensure!(
        !seen.contains(&arr.fact_id),
        "fact visible without access to all its source episodes"
    );
    let seen = ids(store.read(scope, &riley_sales, None).await?);
    ensure!(
        seen.contains(&renewal.fact_id) && seen.contains(&arr.fact_id),
        "fact hidden from a principal who can see all its sources"
    );
    let seen = ids(store.read(scope, &bob, None).await?);
    ensure!(
        !seen.contains(&renewal.fact_id) && !seen.contains(&arr.fact_id),
        "facts leaked to a principal without access to their sources"
    );
    let before = ids(store
        .read(scope, &riley, Some(renewal.valid_from - 1))
        .await?);
    ensure!(
        !before.contains(&renewal.fact_id),
        "fact visible before its valid_from"
    );

    ensure!(
        store.episode_body(scope, &riley, &chat.episode_id).await? == Some(chat.body.clone()),
        "episode body did not round-trip"
    );
    ensure!(
        store
            .episode_body(scope, &bob, &chat.episode_id)
            .await?
            .is_none(),
        "episode body leaked to a principal outside its ACL"
    );
    ensure!(
        store
            .episode_body(scope, &riley, &orphan_ep.episode_id)
            .await?
            .is_none(),
        "uncommitted episode body is readable"
    );
    smoke_branches(store, scope).await?;
    Ok(format!(
        "ok: commit {commit_id} in {}: orphan hidden, as-of respected, source-episode visibility \
         enforced for 3 principals, bodies content-addressed and ACL-gated; branches isolate, \
         merge lands, conflicting merge refused",
        scope.namespace()
    ))
}

async fn smoke_branches(store: &Store, scope: &Scope) -> Result<()> {
    use anyhow::ensure;
    let tag = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let ent = |s: &str| format!("acme_{tag}_{s}");
    let who = Principal::new("anyone", &[]);
    let ep = Episode::new("chat", format!("[{tag}] branch test").as_bytes(), &["*"]);
    let fact = |e: &str, p: &str, v: &str| Fact::new(&ent(e), p, v).from_episodes(&[&ep]);
    let keys = |facts: Vec<Fact>| -> HashSet<String> {
        facts
            .into_iter()
            .map(|f| format!("{}.{}={}", f.entity, f.predicate, f.value))
            .collect()
    };
    let key = |e: &str, p: &str, v: &str| format!("{}.{p}={v}", ent(e));

    store
        .commit(
            scope,
            "smoke",
            std::slice::from_ref(&ep),
            &[fact("a", "stage", "discovery")],
        )
        .await?;
    let draft = format!("draft_{tag}");
    store.create_branch(scope, &draft, "smoke").await?;
    ensure!(
        store.create_branch(scope, &draft, "smoke").await.is_err(),
        "duplicate branch name accepted"
    );
    store
        .commit_on(scope, &draft, "smoke", &[], &[fact("a", "owner", "alice")])
        .await?;
    store
        .commit(scope, "smoke", &[], &[fact("b", "stage", "won")])
        .await?;

    let main = keys(store.read(scope, &who, None).await?);
    let on_draft = keys(store.read_on(scope, &draft, &who, None).await?);
    ensure!(
        main.contains(&key("a", "stage", "discovery")) && main.contains(&key("b", "stage", "won")),
        "main is missing its own commits"
    );
    ensure!(
        !main.contains(&key("a", "owner", "alice")),
        "branch write leaked onto main"
    );
    ensure!(
        on_draft.contains(&key("a", "stage", "discovery"))
            && on_draft.contains(&key("a", "owner", "alice")),
        "branch does not see its base plus its own commits"
    );
    ensure!(
        !on_draft.contains(&key("b", "stage", "won")),
        "branch sees a main commit made after it branched"
    );

    store.merge(scope, &draft, "smoke").await?;
    let main = keys(store.read(scope, &who, None).await?);
    ensure!(
        main.contains(&key("a", "owner", "alice")),
        "merged write not visible on main"
    );

    let fork = format!("fork_{tag}");
    store.create_branch(scope, &fork, "smoke").await?;
    store
        .commit_on(scope, &fork, "smoke", &[], &[fact("c", "owner", "carol")])
        .await?;
    store
        .commit(scope, "smoke", &[], &[fact("c", "owner", "dave")])
        .await?;
    let err = store.merge(scope, &fork, "smoke").await;
    ensure!(
        err.as_ref()
            .is_err_and(|e| e.to_string().contains("conflict")),
        "conflicting merge was not refused: {err:?}"
    );
    let main = keys(store.read(scope, &who, None).await?);
    ensure!(
        main.contains(&key("c", "owner", "dave")) && !main.contains(&key("c", "owner", "carol")),
        "refused merge changed main"
    );
    Ok(())
}

fn ledger_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("branch", true, PrimitiveType::String),
        ("actor", true, PrimitiveType::String),
        ("scope", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        ("parents", false, PrimitiveType::String),
    ])
}

fn episodes_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("episode_id", true, PrimitiveType::String),
        ("source", true, PrimitiveType::String),
        ("occurred_at", true, PrimitiveType::Timestamptz),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        ("acl", true, PrimitiveType::String),
    ])
}

fn facts_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("fact_id", true, PrimitiveType::String),
        ("entity", true, PrimitiveType::String),
        ("predicate", true, PrimitiveType::String),
        ("value", true, PrimitiveType::String),
        ("valid_from", true, PrimitiveType::Timestamptz),
        ("valid_to", false, PrimitiveType::Timestamptz),
        ("recorded_at", true, PrimitiveType::Timestamptz),
        ("source_episodes", true, PrimitiveType::String),
    ])
}

fn schema(cols: &[(&str, bool, PrimitiveType)]) -> Result<Schema> {
    let fields = cols.iter().enumerate().map(|(i, (name, required, ty))| {
        let id = i as i32 + 1;
        let ty = Type::Primitive(ty.clone());
        Arc::new(if *required {
            NestedField::required(id, *name, ty)
        } else {
            NestedField::optional(id, *name, ty)
        })
    });
    Ok(Schema::builder().with_fields(fields).build()?)
}

async fn append(catalog: &dyn Catalog, table: &Table, columns: Vec<ArrayRef>) -> Result<()> {
    let arrow_schema = Arc::new(schema_to_arrow_schema(table.metadata().current_schema())?);
    let batch = RecordBatch::try_new(arrow_schema, columns)?;
    let rolling = RollingFileWriterBuilder::new_with_default_file_size(
        ParquetWriterBuilder::new(
            Default::default(),
            table.metadata().current_schema().clone(),
        ),
        table.file_io().clone(),
        DefaultLocationGenerator::new(table.metadata())?,
        DefaultFileNameGenerator::new(
            uuid::Uuid::new_v4().to_string(),
            None,
            DataFileFormat::Parquet,
        ),
    );
    let mut writer = DataFileWriterBuilder::new(rolling).build(None).await?;
    writer.write(batch).await?;
    let files = writer.close().await?;
    let tx = Transaction::new(table);
    let tx = tx.fast_append().add_data_files(files).apply(tx)?;
    tx.commit(catalog).await?;
    Ok(())
}

async fn scan(table: &Table) -> Result<Vec<RecordBatch>> {
    if table.metadata().current_snapshot().is_none() {
        return Ok(vec![]);
    }
    Ok(table
        .scan()
        .select_all()
        .build()?
        .to_arrow()
        .await?
        .try_collect()
        .await?)
}

fn ts(values: impl IntoIterator<Item = Option<i64>>) -> ArrayRef {
    Arc::new(TimestampMicrosecondArray::from_iter(values).with_timezone("+00:00"))
}

fn strings(b: &RecordBatch, col: &str) -> Vec<String> {
    let a = b.column_by_name(col).expect(col).as_string::<i32>();
    (0..a.len()).map(|i| a.value(i).to_string()).collect()
}

fn optional_strings(b: &RecordBatch, col: &str) -> Vec<Option<String>> {
    match b.column_by_name(col) {
        None => vec![None; b.num_rows()],
        Some(a) => {
            let a = a.as_string::<i32>();
            (0..a.len())
                .map(|i| (!a.is_null(i)).then(|| a.value(i).to_string()))
                .collect()
        }
    }
}

fn timestamps(b: &RecordBatch, col: &str) -> Vec<Option<i64>> {
    let a = b
        .column_by_name(col)
        .expect(col)
        .as_primitive::<TimestampMicrosecondType>();
    (0..a.len())
        .map(|i| (!a.is_null(i)).then(|| a.value(i)))
        .collect()
}

/// Episode bodies sit under the episodes table's own location, so storage credentials
/// vended per table (Snowflake Horizon) cover them.
fn body_path(episodes: &Table, episode_id: &str) -> String {
    format!(
        "{}/bodies/{}",
        episodes.metadata().location().trim_end_matches('/'),
        episode_id
    )
}

/// ACLs are stored comma-joined, so an entry must not be able to smuggle in a second one.
fn validate_acl_entry(a: &str) -> Result<()> {
    let ok_id = |id: &str| {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.@".contains(&b))
    };
    let ok = a == "*"
        || match a.split_once(':') {
            Some(("user" | "group", id)) => ok_id(id),
            _ => false,
        };
    anyhow::ensure!(
        ok,
        "invalid ACL entry {a:?}: expected *, user:<id> or group:<id>"
    );
    Ok(())
}

fn split_list(s: &str) -> Vec<String> {
    s.split(',')
        .filter(|x| !x.is_empty())
        .map(String::from)
        .collect()
}

fn now_micros() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 60 stacked diamonds (2^60 paths): finishes instantly only if each commit is visited once.
    #[test]
    fn reachable_visits_each_commit_once() {
        let row = |id: String, parents: Vec<String>| LedgerRow {
            commit_id: id,
            branch: MAIN.into(),
            parents,
        };
        let mut rows = vec![row("c0".into(), vec![])];
        for i in 1..=60 {
            let prev = format!("c{}", i - 1);
            rows.push(row(format!("l{i}"), vec![prev.clone()]));
            rows.push(row(format!("r{i}"), vec![prev]));
            rows.push(row(format!("c{i}"), vec![format!("l{i}"), format!("r{i}")]));
        }
        let ledger = Ledger { rows };
        assert_eq!(ledger.reachable(&["c60".into()]).len(), 181);
        assert_eq!(ledger.heads(MAIN), vec!["c60".to_string()]);
    }
}
