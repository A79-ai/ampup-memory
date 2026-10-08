//! Adaptive memory store engine: facts live in Iceberg tables in the customer's catalog,
//! and one ledger table is the commit point (spec v1.1, "Storage and commit model").
//! A fact row is visible only once the ledger row for its commit has landed.

pub mod platform;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow_array::{
    Array, ArrayRef, RecordBatch, StringArray, TimestampMicrosecondArray, cast::AsArray,
    types::TimestampMicrosecondType,
};
use futures::TryStreamExt;
use iceberg::arrow::schema_to_arrow_schema;
use iceberg::spec::{DataFileFormat, FormatVersion, NestedField, PrimitiveType, Schema, Type};
use iceberg::table::Table;
use iceberg::transaction::{ApplyTransactionAction, Transaction};
use iceberg::writer::base_writer::data_file_writer::DataFileWriterBuilder;
use iceberg::writer::file_writer::ParquetWriterBuilder;
use iceberg::writer::file_writer::location_generator::{
    DefaultFileNameGenerator, DefaultLocationGenerator,
};
use iceberg::writer::file_writer::rolling_writer::RollingFileWriterBuilder;
use iceberg::writer::{IcebergWriter, IcebergWriterBuilder};
use iceberg::{Catalog, NamespaceIdent, TableCreation, TableIdent};

pub const SYSTEM_NS: &str = "memory_system";
const LEDGER: &str = "ledger";
const FACTS: &str = "facts";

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
}

pub struct Store {
    catalog: Arc<dyn Catalog>,
}

impl Store {
    pub fn new(catalog: Arc<dyn Catalog>) -> Self {
        Store { catalog }
    }

    /// Create the system namespace + ledger, and the scope's namespace + facts table, if missing.
    pub async fn ensure_scope(&self, scope: &Scope) -> Result<()> {
        self.ensure_table(SYSTEM_NS, LEDGER, ledger_schema()?)
            .await?;
        self.ensure_table(&scope.namespace(), FACTS, facts_schema()?)
            .await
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
        }
        Ok(())
    }

    /// Write facts, then append the ledger row. Returns the commit id.
    pub async fn commit(&self, scope: &Scope, actor: &str, facts: &[Fact]) -> Result<String> {
        let commit_id = self.write_facts(scope, facts).await?;
        self.append_ledger(&commit_id, scope, actor).await?;
        Ok(commit_id)
    }

    /// Step 1 of a commit: data rows tagged with a pending commit id. Invisible until step 2.
    pub async fn write_facts(&self, scope: &Scope, facts: &[Fact]) -> Result<String> {
        let commit_id = uuid::Uuid::new_v4().to_string();
        let table = self.table(&scope.namespace(), FACTS).await?;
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
        Ok(commit_id)
    }

    /// Step 2 of a commit: the atomic step that makes the commit visible (NFR-5).
    pub async fn append_ledger(&self, commit_id: &str, scope: &Scope, actor: &str) -> Result<()> {
        let table = self.table(SYSTEM_NS, LEDGER).await?;
        // ponytail: no parent pointer yet; ledger order is the Iceberg snapshot sequence.
        // Add parents with branches/merges (M7 branch-and-merge check).
        let s = |v: &str| -> ArrayRef { Arc::new(StringArray::from(vec![v])) };
        let columns = vec![
            s(commit_id),
            s("main"),
            s(actor),
            s(&scope.namespace()),
            ts([Some(now_micros())]),
        ];
        append(&*self.catalog, &table, columns).await
    }

    /// Facts in a scope visible through the ledger, optionally as of a valid time.
    pub async fn read(&self, scope: &Scope, valid_at: Option<i64>) -> Result<Vec<Fact>> {
        let ns = scope.namespace();
        let committed: HashSet<String> = scan(&self.table(SYSTEM_NS, LEDGER).await?)
            .await?
            .iter()
            .flat_map(|b| {
                let ids = strings(b, "commit_id");
                let scopes = strings(b, "scope");
                ids.into_iter()
                    .zip(scopes)
                    .filter(|(_, s)| *s == ns)
                    .map(|(id, _)| id)
                    .collect::<Vec<_>>()
            })
            .collect();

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
                out.push(Fact {
                    fact_id: fid[i].clone(),
                    entity: ent[i].clone(),
                    predicate: pred[i].clone(),
                    value: val[i].clone(),
                    valid_from: from[i].unwrap_or_default(),
                    valid_to: to[i],
                    source_episodes: src[i]
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect(),
                });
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

/// End-to-end check of the commit model, run unchanged against any catalog.
/// Returns a human-readable report; errors on the first broken invariant.
pub async fn smoke(store: &Store, scope: &Scope) -> Result<String> {
    store.ensure_scope(scope).await?;
    let fact = Fact::new("acme", "renewal_date", "2026-12-01");
    let commit_id = store
        .commit(scope, "smoke", std::slice::from_ref(&fact))
        .await?;

    // A crash between the data write and the ledger append must leave nothing visible.
    let orphan = Fact::new("acme", "renewal_date", "ORPHAN-never-committed");
    store
        .write_facts(scope, std::slice::from_ref(&orphan))
        .await?;

    let facts = store.read(scope, None).await?;
    anyhow::ensure!(
        facts.iter().any(|f| f.fact_id == fact.fact_id),
        "committed fact {} not visible",
        fact.fact_id
    );
    anyhow::ensure!(
        !facts.iter().any(|f| f.fact_id == orphan.fact_id),
        "uncommitted fact {} is visible",
        orphan.fact_id
    );
    let before = store.read(scope, Some(fact.valid_from - 1)).await?;
    anyhow::ensure!(
        !before.iter().any(|f| f.fact_id == fact.fact_id),
        "fact visible before its valid_from"
    );
    Ok(format!(
        "ok: commit {commit_id} visible, orphan hidden, as-of respected ({} facts in {})",
        facts.len(),
        scope.namespace()
    ))
}

fn ledger_schema() -> Result<Schema> {
    schema(&[
        ("commit_id", true, PrimitiveType::String),
        ("branch", true, PrimitiveType::String),
        ("actor", true, PrimitiveType::String),
        ("scope", true, PrimitiveType::String),
        ("recorded_at", true, PrimitiveType::Timestamptz),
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

fn timestamps(b: &RecordBatch, col: &str) -> Vec<Option<i64>> {
    let a = b
        .column_by_name(col)
        .expect(col)
        .as_primitive::<TimestampMicrosecondType>();
    (0..a.len())
        .map(|i| (!a.is_null(i)).then(|| a.value(i)))
        .collect()
}

fn now_micros() -> i64 {
    chrono::Utc::now().timestamp_micros()
}
