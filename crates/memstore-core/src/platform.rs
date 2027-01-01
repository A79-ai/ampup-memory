//! Platform adapters (spec seams A-1..A-3). Every platform speaks the Iceberg REST catalog
//! protocol, so an adapter is only the catalog address, auth and storage props.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use iceberg::io::{
    FileMetadata, FileRead, FileWrite, InputFile, OutputFile, Storage, StorageConfig,
    StorageFactory,
};
use iceberg::memory::{MEMORY_CATALOG_WAREHOUSE, MemoryCatalogBuilder};
use iceberg::{Catalog, CatalogBuilder};
use iceberg_catalog_rest::RestCatalogBuilder;
use iceberg_storage_opendal::{OpenDalResolvingStorageFactory, OpenDalStorageFactory};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::settings;

/// Build the catalog named by `AMPUP_MEMORY_PLATFORM` (gcp | aws | snowflake | databricks | rest | local).
const SPCS_TOKEN: &str = "/snowflake/session/token";

/// `SNOWFLAKE_PAT`, or the file `SNOWFLAKE_PAT_FILE` names (SPCS mounts secret references as files).
pub fn snowflake_pat() -> Option<String> {
    secret("SNOWFLAKE_PAT")
}

/// `<VAR>`, or the contents of the file `<VAR>_FILE` names (mounted secrets), trimmed; None if unset or empty.
fn secret(var: &str) -> Option<String> {
    let v = match std::env::var(format!("{var}_FILE")) {
        Ok(path) => std::fs::read_to_string(path).ok()?,
        Err(_) => std::env::var(var).ok()?,
    };
    Some(v.trim().to_string()).filter(|v| !v.is_empty())
}

pub async fn catalog_from_env() -> Result<Arc<dyn Catalog>> {
    crate::install_crypto();
    if need(&settings::PLATFORM)? == "local" {
        return Ok(open_from_env().await?.0);
    }
    let (c, lasts) = open_from_env().await?;
    Ok(Arc::new(Fresh {
        held: tokio::sync::Mutex::new(Opened::now(c, lasts)),
    }))
}

/// How long an opened catalog is used before it is opened again: its credentials (the REST catalog's OAuth
/// token, vended storage credentials, a gcloud token) last about an hour.
const FRESH_FOR: std::time::Duration = std::time::Duration::from_secs(45 * 60);

/// How long before its token runs out a catalog is opened again, when the token says how long it lasts: past the
/// minute a cached table handle may still be used after it ([`crate::Store::hard_staleness`]).
const BEFORE_EXPIRY: std::time::Duration = std::time::Duration::from_secs(120);

/// How long opening a catalog again may take: under the time a read of a table waits for an answer
/// ([`crate::loads`]), so a read given the catalog held meanwhile, or the failure, still has some of its time left.
const REOPEN_WITHIN: std::time::Duration = std::time::Duration::from_secs(20);

/// After opening a catalog again failed, how long until it is tried again. Nor is one opened with a token about to run
/// out opened again sooner ([`reopen_after`]).
const REOPEN_AGAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// When a catalog opened now is opened again: after [`FRESH_FOR`], or two minutes before its token runs out when the
/// token says how long it has left. A metadata server hands out its cached token with whatever life it has left
/// (minutes, at times), so an hour can't be assumed from the moment of opening. With less than those two minutes left,
/// after [`REOPEN_AGAIN`] or when it runs out, not at each call.
fn reopen_at(lasts: Option<std::time::Duration>) -> std::time::Instant {
    std::time::Instant::now() + reopen_after(FRESH_FOR, lasts)
}

fn reopen_after(
    fresh: std::time::Duration,
    lasts: Option<std::time::Duration>,
) -> std::time::Duration {
    match lasts {
        Some(t) => fresh.min(t.saturating_sub(BEFORE_EXPIRY).max(REOPEN_AGAIN.min(t))),
        None => fresh,
    }
}

/// The environment's catalog, opened again before its token runs out ([`reopen_at`]), so a command that runs
/// longer than its tokens last still commits (a run on OpenRouter's Batch API waits for its batch, often over an
/// hour). `serve` replaces its whole store on a timer as well.
#[derive(Debug)]
struct Fresh {
    held: tokio::sync::Mutex<Opened>,
}

#[derive(Debug)]
struct Opened {
    catalog: Arc<dyn Catalog>,
    /// When its token runs out: an hour after it was opened, where the token doesn't say.
    lasts_until: std::time::Instant,
    /// When it is opened again.
    reopen: std::time::Instant,
    /// Why it couldn't be opened again, when it was last tried.
    failed: Option<String>,
}

impl Opened {
    fn now(catalog: Arc<dyn Catalog>, lasts: Option<std::time::Duration>) -> Self {
        let hour = std::time::Duration::from_secs(3600);
        Self {
            catalog,
            lasts_until: std::time::Instant::now() + lasts.unwrap_or(hour),
            reopen: reopen_at(lasts),
            failed: None,
        }
    }
}

impl Fresh {
    /// The catalog, opened again when due. Every call of the catalog waits here meanwhile, so that has a limit
    /// ([`REOPEN_WITHIN`]). Where it fails, the one held serves while its token lasts; after that the failure is
    /// everyone's until the next try ([`REOPEN_AGAIN`]), so those waiting don't each try in turn.
    async fn get(&self) -> iceberg::Result<Arc<dyn Catalog>> {
        let mut held = self.held.lock().await;
        if std::time::Instant::now() >= held.reopen {
            let opened = tokio::time::timeout(REOPEN_WITHIN, open_from_env())
                .await
                .unwrap_or_else(|_| {
                    Err(anyhow::anyhow!(
                        "connection error: not opened in {} s",
                        REOPEN_WITHIN.as_secs()
                    ))
                });
            match opened {
                Ok((c, lasts)) => {
                    eprintln!(
                        "memstore: catalog opened again for fresh credentials (its token has {}s left)",
                        lasts.map_or("unknown".into(), |t| t.as_secs().to_string())
                    );
                    *held = Opened::now(c, lasts);
                }
                Err(e) => {
                    eprintln!("memstore: opening the catalog again failed: {e:#}");
                    held.failed = Some(format!("{e:#}"));
                    held.reopen = std::time::Instant::now() + REOPEN_AGAIN;
                }
            }
        }
        match &held.failed {
            Some(e) if std::time::Instant::now() >= held.lasts_until => Err(iceberg::Error::new(
                iceberg::ErrorKind::Unexpected,
                format!("opening the catalog again for fresh credentials: {e}"),
            )),
            _ => Ok(held.catalog.clone()),
        }
    }
}

#[async_trait::async_trait]
impl Catalog for Fresh {
    async fn list_namespaces(
        &self,
        parent: Option<&iceberg::NamespaceIdent>,
    ) -> iceberg::Result<Vec<iceberg::NamespaceIdent>> {
        self.get().await?.list_namespaces(parent).await
    }
    async fn create_namespace(
        &self,
        ns: &iceberg::NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<iceberg::Namespace> {
        self.get().await?.create_namespace(ns, props).await
    }
    async fn get_namespace(
        &self,
        ns: &iceberg::NamespaceIdent,
    ) -> iceberg::Result<iceberg::Namespace> {
        self.get().await?.get_namespace(ns).await
    }
    async fn namespace_exists(&self, ns: &iceberg::NamespaceIdent) -> iceberg::Result<bool> {
        self.get().await?.namespace_exists(ns).await
    }
    async fn update_namespace(
        &self,
        ns: &iceberg::NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        self.get().await?.update_namespace(ns, props).await
    }
    async fn drop_namespace(&self, ns: &iceberg::NamespaceIdent) -> iceberg::Result<()> {
        self.get().await?.drop_namespace(ns).await
    }
    async fn list_tables(
        &self,
        ns: &iceberg::NamespaceIdent,
    ) -> iceberg::Result<Vec<iceberg::TableIdent>> {
        self.get().await?.list_tables(ns).await
    }
    async fn create_table(
        &self,
        ns: &iceberg::NamespaceIdent,
        creation: iceberg::TableCreation,
    ) -> iceberg::Result<iceberg::table::Table> {
        self.get().await?.create_table(ns, creation).await
    }
    async fn load_table(
        &self,
        ident: &iceberg::TableIdent,
    ) -> iceberg::Result<iceberg::table::Table> {
        self.get().await?.load_table(ident).await
    }
    async fn drop_table(&self, ident: &iceberg::TableIdent) -> iceberg::Result<()> {
        self.get().await?.drop_table(ident).await
    }
    async fn purge_table(&self, ident: &iceberg::TableIdent) -> iceberg::Result<()> {
        self.get().await?.purge_table(ident).await
    }
    async fn table_exists(&self, ident: &iceberg::TableIdent) -> iceberg::Result<bool> {
        self.get().await?.table_exists(ident).await
    }
    async fn rename_table(
        &self,
        src: &iceberg::TableIdent,
        dest: &iceberg::TableIdent,
    ) -> iceberg::Result<()> {
        self.get().await?.rename_table(src, dest).await
    }
    async fn register_table(
        &self,
        ident: &iceberg::TableIdent,
        metadata_location: String,
    ) -> iceberg::Result<iceberg::table::Table> {
        self.get()
            .await?
            .register_table(ident, metadata_location)
            .await
    }
    async fn update_table(
        &self,
        commit: iceberg::TableCommit,
    ) -> iceberg::Result<iceberg::table::Table> {
        self.get().await?.update_table(commit).await
    }
}

/// The catalog `AMPUP_MEMORY_PLATFORM` names, opened now, and how long its token lasts when the token says.
async fn open_from_env() -> Result<(Arc<dyn Catalog>, Option<std::time::Duration>)> {
    let platform = need(&settings::PLATFORM)?;
    if platform == "local" {
        // The local catalog lives in this process's memory: a new one would know none of the tables
        // made so far (a server refreshing its catalog would lose them all). One per warehouse.
        static LOCAL: tokio::sync::Mutex<Option<HashMap<String, Arc<dyn Catalog>>>> =
            tokio::sync::Mutex::const_new(None);
        let warehouse = need(&settings::WAREHOUSE)?;
        let mut held = LOCAL.lock().await;
        let held = held.get_or_insert_with(HashMap::new);
        if let Some(c) = held.get(&warehouse) {
            return Ok((c.clone(), None));
        }
        let c = local(&warehouse).await?;
        held.insert(warehouse, c.clone());
        return Ok((c, None));
    }
    if platform == "aws" {
        return Ok((aws().await?, None));
    }
    let mut lasts = None;
    let props = match platform.as_str() {
        "gcp" => {
            let (token, ttl) = off_async(gcp_token_lasting).await?;
            lasts = ttl;
            gcp_props_with(&env("GCP_PROJECT")?, &env("GCS_BUCKET")?, token, ttl)
        }
        // A service user's PAT wins (Native Apps: Horizon REST doesn't accept the app's own identity).
        "snowflake" if snowflake_pat().is_some() => {
            let mut props = snowflake_props(
                &std::env::var("SNOWFLAKE_ACCOUNT").unwrap_or_default(),
                &env("SNOWFLAKE_DATABASE")?,
                &env("SNOWFLAKE_ROLE")?,
                &snowflake_pat().unwrap_or_default(),
            );
            // SPCS's internal host only accepts the container's session token: a PAT has to come in
            // through the account's public URL (egress allowed by the app's network rule).
            if std::env::var("SNOWFLAKE_ACCOUNT")
                .unwrap_or_default()
                .is_empty()
                && let Ok(host) = std::env::var("SNOWFLAKE_HOST")
            {
                props.insert("uri".into(), format!("https://{host}/polaris/api/catalog"));
            }
            props
        }
        // Inside Snowpark Container Services: the service's own session token, as a bearer.
        // ponytail: read once; the file rotates, so long-lived services must rebuild the catalog.
        "snowflake" if std::path::Path::new(SPCS_TOKEN).exists() => HashMap::from([
            (
                "uri".into(),
                format!("https://{}/polaris/api/catalog", env("SNOWFLAKE_HOST")?),
            ),
            ("warehouse".into(), env("SNOWFLAKE_DATABASE")?),
            (
                "token".into(),
                std::fs::read_to_string(SPCS_TOKEN)?.trim().into(),
            ),
            (
                "header.X-Iceberg-Access-Delegation".into(),
                "vended-credentials".into(),
            ),
        ]),
        "snowflake" => snowflake_props(
            &env("SNOWFLAKE_ACCOUNT")?,
            &env("SNOWFLAKE_DATABASE")?,
            &env("SNOWFLAKE_ROLE")?,
            &env("SNOWFLAKE_PAT")?,
        ),
        "databricks" => databricks_props(
            &env("DATABRICKS_HOST")?,
            &env("DATABRICKS_CATALOG")?,
            secret("DATABRICKS_TOKEN"),
            secret("DATABRICKS_CLIENT_ID").zip(secret("DATABRICKS_CLIENT_SECRET")),
        )?,
        "rest" => {
            let mut props = HashMap::from([
                ("uri".into(), need(&settings::REST_URI)?),
                ("warehouse".into(), need(&settings::WAREHOUSE)?),
            ]);
            // Extra catalog/storage props as `key=value;key=value` (e.g. credential, s3.endpoint).
            for kv in settings::REST_PROPS.given().unwrap_or_default().split(';') {
                if let Some((k, v)) = kv.split_once('=') {
                    props.insert(k.trim().into(), v.trim().into());
                }
            }
            props
        }
        other => bail!("unknown AMPUP_MEMORY_PLATFORM {other}"),
    };
    Ok((rest(&platform, props).await?, lasts))
}

/// Refuses `location` when it is in cloud storage (any scheme but `file://` or a plain path) and this build was made
/// without the `cloud` feature: the release's slim build, which runs the cloud build in its place when its settings
/// or arguments name cloud storage (memstore's src/cloud_build.rs). This names what to do where a location reached
/// it some other way, instead of an object store's "scheme not registered".
pub fn cloud_build_needed(location: &str) -> Result<()> {
    if cfg!(feature = "cloud") {
        return Ok(());
    }
    match location.split_once("://") {
        Some((scheme, _)) if !scheme.eq_ignore_ascii_case("file") => bail!(
            "{location} is in cloud storage, which this build of ampup-memory leaves out (the slim build install.sh \
             and PyPI ship): set the setting that names it (AMPUP_MEMORY_PLATFORM, or the location itself) in the \
             environment, where ampup-memory sees it at start and runs the release's cloud build instead, or run a \
             build with the default features"
        ),
        _ => Ok(()),
    }
}

/// An Iceberg REST catalog from its props (`uri`, `warehouse`, auth, and storage props such as
/// `s3.endpoint`), named `name`. Storage is resolved per table location (gs://, s3://, abfss://, file://),
/// with a cap on the requests in flight ([`STORAGE_REQUESTS`]).
pub async fn rest(name: &str, props: HashMap<String, String>) -> Result<Arc<dyn Catalog>> {
    // S3 requests are signed by reqsign, which takes its crypto from the process.
    crate::install_crypto();
    if let Some(w) = props.get("warehouse") {
        cloud_build_needed(w)?;
    }
    let catalog = RestCatalogBuilder::default()
        .with_storage_factory(by_location())
        .load(name, props)
        .await?;
    Ok(Arc::new(catalog))
}

/// AWS: an Iceberg catalog in Glue over an S3 bucket, both reached with the credentials AWS's default chain finds
/// (an EKS Pod Identity association, IRSA, an instance profile, or keys in the environment): no key is configured
/// here. Settings: `S3_BUCKET` (or a full `AMPUP_MEMORY_WAREHOUSE`, `s3://<bucket>[/<prefix>]`), `AWS_REGION`, and
/// `GLUE_CATALOG_ID` when the catalog is another account's. `AWS_ENDPOINT_URL` points both at a stand-in (moto,
/// LocalStack) for local runs.
///
/// Each namespace is a Glue database (`memory_org`, `memory_user_<id>`, ...), named with
/// `AMPUP_MEMORY_GLUE_DATABASE_PREFIX` in front when it is set (`ms1a2b3c4d_memory_org`, ...). Glue's databases are
/// the account's and region's, one set for all: without a prefix of its own an install reads whatever catalog an
/// earlier install there left, which names that install's bucket. Every reader of one store (the engine, a CLI
/// pointed at it) must be given the same prefix. The ledger's commits are
/// compare-and-sets: Glue's `UpdateTable` is sent with the `VersionId` of the table the commit was checked against,
/// and Glue refuses it when the table has changed since (iceberg-catalog-glue's `update_table`).
pub async fn aws() -> Result<Arc<dyn Catalog>> {
    // S3 requests are signed by reqsign, which takes its crypto from the process.
    crate::install_crypto();
    #[cfg(feature = "cloud")]
    {
        use iceberg_catalog_glue::{
            AWS_REGION_NAME, GLUE_CATALOG_PROP_CATALOG_ID, GLUE_CATALOG_PROP_DATABASE_PREFIX,
            GLUE_CATALOG_PROP_URI, GLUE_CATALOG_PROP_WAREHOUSE, GlueCatalogBuilder,
        };
        let warehouse = match settings::WAREHOUSE.given() {
            Some(w) => w,
            None => format!("s3://{}", env("S3_BUCKET")?),
        };
        if !warehouse.starts_with("s3://") {
            bail!(
                "AMPUP_MEMORY_PLATFORM=aws keeps memory in S3: the warehouse must be s3://<bucket>, not {warehouse}"
            );
        }
        let region = std::env::var("AWS_REGION")
            .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
            .context("AMPUP_MEMORY_PLATFORM=aws needs AWS_REGION")?;
        let mut props = HashMap::from([
            (GLUE_CATALOG_PROP_WAREHOUSE.to_string(), warehouse),
            (AWS_REGION_NAME.to_string(), region.clone()),
            (iceberg::io::S3_REGION.to_string(), region),
        ]);
        if let Some(id) = secret("GLUE_CATALOG_ID") {
            props.insert(GLUE_CATALOG_PROP_CATALOG_ID.into(), id);
        }
        if let Some(prefix) = secret(settings::GLUE_DATABASE_PREFIX.name) {
            anyhow::ensure!(
                prefix.len() <= 64
                    && prefix
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "AMPUP_MEMORY_GLUE_DATABASE_PREFIX {prefix:?}: lower-case letters, digits and underscores, at most 64"
            );
            props.insert(GLUE_CATALOG_PROP_DATABASE_PREFIX.into(), prefix);
        }
        // A stand-in for AWS: Glue's endpoint, which the catalog also takes as S3's, addressed by path.
        if let Some(url) = secret("AWS_ENDPOINT_URL") {
            props.insert(GLUE_CATALOG_PROP_URI.into(), url);
            props.insert(iceberg::io::S3_PATH_STYLE_ACCESS.into(), "true".into());
        }
        // Every S3 operator signs with the process's one held copy of the credentials (crate::aws_credentials):
        // the default builds an operator, and so a fresh credential fetch, per file IO.
        let s3_credentials = iceberg_storage_opendal::CustomAwsCredentialLoader::new(
            crate::aws_credentials::S3Credentials,
        );
        let catalog = GlueCatalogBuilder::default()
            .with_storage_factory(Arc::new(BoundedStorageFactory(
                OpenDalResolvingStorageFactory::new().with_s3_credential_loader(s3_credentials),
            )))
            .load("aws", props)
            .await?;
        Ok(Arc::new(catalog))
    }
    #[cfg(not(feature = "cloud"))]
    {
        cloud_build_needed("s3://")?;
        unreachable!("a build without `cloud` refuses s3://")
    }
}

/// Object-store requests in flight at once in this process, every catalog and table together:
/// `AMPUP_MEMORY_STORAGE_REQUESTS` (default 64). opendal sends every request through one HTTP client whose pool
/// keeps every connection it opens for 90 s, and opens a new one whenever a request finds none idle, so
/// uncapped the connections grow with the most requests ever in flight. A memory build scanning many tables and
/// reading episode bodies held about 1,900 per process, and took down the port forwarder in front of its object
/// store (Docker Desktop's). The cap bounds them only roughly: a request that finds its connection still on its
/// way back to the pool opens another. On a 2,000-episode load and a full scan of it, 64 held 65–80
/// connections and 256 held 256–402, against 362–400 uncapped, in the same time.
/// A request waits its turn, first come first served. A permit covers one request, never a reader's or
/// writer's life, so a scan that is paused between reads holds none.
static STORAGE_REQUESTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(*STORAGE_TURNS));

/// [`STORAGE_REQUESTS`]' permits in all.
static STORAGE_TURNS: LazyLock<usize> = LazyLock::new(|| crate::settings::STORAGE_REQUESTS.get());

/// How many of [`STORAGE_REQUESTS`]' turns background loops ([`crate::loads::is_loop`]) hold at once: half. One loop
/// reading thousands of small files held 63 of the 64, and the pages someone was waiting on took 7 s for a turn at a
/// time. A loop takes one of these first, so what it waits for behind its own reads never holds up a request's.
static LOOP_REQUESTS: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new((*STORAGE_TURNS / 2).max(1)));

async fn turn() -> Turn {
    let who = crate::loads::caller();
    let asked = Instant::now();
    let of_loops = match crate::loads::is_loop() {
        true => Some(LOOP_REQUESTS.acquire().await.unwrap()),
        false => None,
    };
    // Never closed, so acquire can't fail.
    let permit = STORAGE_REQUESTS.acquire().await.unwrap();
    *HOLDERS.lock().unwrap().entry(who).or_default() += 1;
    waited_turn(who, asked.elapsed());
    crate::loops::moved();
    Turn {
        _permit: permit,
        _of_loops: of_loops,
        who,
    }
}

/// A storage request's turn ([`turn`]): its permit, and whose work holds it ([`crate::loads::caller`]), counted in
/// [`HOLDERS`] until dropped.
struct Turn {
    _permit: SemaphorePermit<'static>,
    /// A background loop's share of them ([`LOOP_REQUESTS`]).
    _of_loops: Option<SemaphorePermit<'static>>,
    who: &'static str,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut held = HOLDERS.lock().unwrap();
        if let Some(n) = held.get_mut(self.who) {
            *n -= 1;
            if *n == 0 {
                held.remove(self.who);
            }
        }
    }
}

/// The storage turns held now, by whose work holds them ([`crate::loads::caller`]): what a slow wait waited behind.
static HOLDERS: LazyLock<std::sync::Mutex<HashMap<&'static str, usize>>> =
    LazyLock::new(Default::default);

/// A wait for a storage turn long enough to count ([`waited_turn`]).
const SLOW_TURN: Duration = Duration::from_secs(1);

/// The waits of [`SLOW_TURN`] or longer since the last [`waited_turn`] line: when it was said, how many by whose work
/// waited, the longest.
#[derive(Default)]
struct SlowTurns {
    said: Option<Instant>,
    by: HashMap<&'static str, usize>,
    longest: Duration,
}

static SLOW_TURNS: LazyLock<std::sync::Mutex<SlowTurns>> = LazyLock::new(Default::default);

/// Counts a request's wait for its storage turn, and says at most every 10 s how many waited [`SLOW_TURN`] or longer,
/// whose work they were, the longest, and whose work held the turns then: on a busy server a read of one small file
/// (the team's advice map) took seconds, and no other line tells a wait for a turn from the request itself, nor what
/// it waited behind (a starting server's warm-up and priming held them for minutes).
fn waited_turn(who: &'static str, waited: Duration) {
    if waited < SLOW_TURN {
        return;
    }
    let mut slow = SLOW_TURNS.lock().unwrap();
    *slow.by.entry(who).or_default() += 1;
    slow.longest = slow.longest.max(waited);
    let now = Instant::now();
    if slow
        .said
        .is_some_and(|said| now.duration_since(said) < Duration::from_secs(10))
    {
        return;
    }
    let waited: usize = slow.by.values().sum();
    let held = HOLDERS.lock().unwrap().clone();
    eprintln!(
        "slow storage turn: {waited} requests waited 1 s or more for one of the {} storage turns since the last line, the longest {} ms (waited: {}; turns held now: {})",
        *STORAGE_TURNS,
        slow.longest.as_millis(),
        by_count(&slow.by),
        by_count(&held),
    );
    *slow = SlowTurns {
        said: Some(now),
        ..Default::default()
    };
}

/// `counts` as a log line says them, most first: `home_prime 40, request 12`.
fn by_count(counts: &HashMap<&'static str, usize>) -> String {
    let mut v: Vec<(&str, usize)> = counts.iter().map(|(k, n)| (*k, *n)).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    match v.is_empty() {
        true => "none".to_string(),
        false => v
            .iter()
            .map(|(k, n)| format!("{k} {n}"))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// The storage of a catalog whose tables say where they are: one per table location, behind [`BoundedStorage`].
pub fn by_location() -> Arc<dyn StorageFactory> {
    Arc::new(BoundedStorageFactory(OpenDalResolvingStorageFactory::new()))
}

/// Builds the inner factory's storage behind [`BoundedStorage`].
#[derive(Debug, Serialize, Deserialize)]
struct BoundedStorageFactory(OpenDalResolvingStorageFactory);

#[typetag::serde(name = "memstore::BoundedStorageFactory")]
impl StorageFactory for BoundedStorageFactory {
    fn build(&self, config: &StorageConfig) -> iceberg::Result<Arc<dyn Storage>> {
        let inner: Arc<dyn Storage> = if config.props().contains_key(GCS_OWN_TOKEN) {
            Arc::new(OwnTokenStorage {
                props: config.props().clone(),
                built: Default::default(),
            })
        } else {
            self.0.build(config)?
        };
        Ok(Arc::new(BoundedStorage(inner)))
    }
}

/// A storage reached with the workload's own token: at each request, the token this process holds now
/// ([`own_token`]), not the one its file IO was built with. A file IO lives as long as the table handle that
/// carries it (a cached table, the table a commit is pinned to, a long job's), and with the token fixed, one used
/// after its token ran out was refused (GCS 401 "Invalid Credentials", about once an hour on a pod serving many
/// orgs, on reads of the ledger's manifests). Vended credentials (another platform's) are never replaced.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct OwnTokenStorage {
    /// The file IO's properties, the token it was built with among them.
    props: HashMap<String, String>,
    /// The storage built with the own token of a generation ([`OwnToken::generation`]; 0: the token in `props`),
    /// shared by the input and output files handed out.
    #[serde(skip, default)]
    built: Arc<std::sync::RwLock<Option<Built>>>,
}

/// A storage, and the generation of the own token it was built with.
type Built = (u64, Arc<dyn Storage>);

impl OwnTokenStorage {
    /// The storage for the own token held now, built again when a new one has been taken.
    async fn current(&self) -> iceberg::Result<Arc<dyn Storage>> {
        let own = own_token_now().await;
        let generation = own.as_ref().map_or(0, |t| t.generation);
        if let Some((g, s)) = self.built.read().unwrap().as_ref()
            && *g == generation
        {
            return Ok(s.clone());
        }
        let props = with_own_token(&self.props, own);
        let s = OpenDalResolvingStorageFactory::new().build(&StorageConfig::from_props(props))?;
        *self.built.write().unwrap() = Some((generation, s.clone()));
        Ok(s)
    }
}

/// The workload's own token as this process holds it now, a new one taken if it holds none. None if it can't.
async fn own_token_now() -> Option<OwnToken> {
    match own_token_held() {
        Some(t) => Some(t),
        // The metadata server is asked off the async threads.
        None => tokio::task::spawn_blocking(own_token)
            .await
            .ok()
            .and_then(|r| {
                r.map_err(|e| eprintln!("memstore: no storage token taken: {e:#}"))
                    .ok()
            }),
    }
}

/// `props` with the own token `own` in place of the one they were given with.
fn with_own_token(
    props: &HashMap<String, String>,
    own: Option<OwnToken>,
) -> HashMap<String, String> {
    let mut props = props.clone();
    if let Some(t) = own {
        props.insert(iceberg::io::GCS_TOKEN.into(), t.token);
        props.insert(
            GCS_TOKEN_EXPIRES_AT.into(),
            t.expires.timestamp_millis().to_string(),
        );
    }
    props
}

/// A file IO's properties as good now: with the workload's own token of now where they hold one.
pub(crate) async fn fresh_props(props: &HashMap<String, String>) -> HashMap<String, String> {
    match props.contains_key(GCS_OWN_TOKEN) {
        true => with_own_token(props, own_token_now().await),
        false => props.clone(),
    }
}

#[async_trait::async_trait]
#[typetag::serde(name = "memstore::OwnTokenStorage")]
impl Storage for OwnTokenStorage {
    async fn exists(&self, path: &str) -> iceberg::Result<bool> {
        self.current().await?.exists(path).await
    }

    async fn metadata(&self, path: &str) -> iceberg::Result<FileMetadata> {
        self.current().await?.metadata(path).await
    }

    async fn read(&self, path: &str) -> iceberg::Result<Bytes> {
        self.current().await?.read(path).await
    }

    async fn reader(&self, path: &str) -> iceberg::Result<Box<dyn FileRead>> {
        self.current().await?.reader(path).await
    }

    async fn write(&self, path: &str, bs: Bytes) -> iceberg::Result<()> {
        self.current().await?.write(path, bs).await
    }

    async fn writer(&self, path: &str) -> iceberg::Result<Box<dyn FileWrite>> {
        self.current().await?.writer(path).await
    }

    async fn delete(&self, path: &str) -> iceberg::Result<()> {
        self.current().await?.delete(path).await
    }

    async fn delete_prefix(&self, path: &str) -> iceberg::Result<()> {
        self.current().await?.delete_prefix(path).await
    }

    async fn delete_stream(&self, paths: BoxStream<'static, String>) -> iceberg::Result<()> {
        self.current().await?.delete_stream(paths).await
    }

    fn new_input(&self, path: &str) -> iceberg::Result<InputFile> {
        Ok(InputFile::new(Arc::new(self.clone()), path.to_string()))
    }

    fn new_output(&self, path: &str) -> iceberg::Result<OutputFile> {
        Ok(OutputFile::new(Arc::new(self.clone()), path.to_string()))
    }
}

/// Tables' manifests as read, by path: a manifest never changes once written, and a table loaded again (each look-up
/// among an application's stored spans loads it) read every one of its manifests again, a request each: hundreds on a
/// table that gains one with each commit. A manifest is asked for only by a manifest list that names it, so one no
/// snapshot names any more is answered to nobody. One deleted here is dropped; one deleted by another process is held
/// for [`manifests::TTL`] at most.
mod manifests {
    use std::sync::LazyLock;
    use std::time::{Duration, Instant};

    use bytes::Bytes;

    /// How long a manifest read is answered from memory.
    const TTL: Duration = Duration::from_secs(3600);
    /// The most bytes the manifests held take.
    const CAPACITY: u64 = 8 << 20;
    /// The largest one held: the small ones are the many.
    const LARGEST: usize = 64 << 10;

    /// A manifest, and when it was read.
    type Held = (Instant, Bytes);

    #[derive(Clone)]
    struct Weigh;
    impl quick_cache::Weighter<String, Held> for Weigh {
        fn weight(&self, k: &String, v: &Held) -> u64 {
            (k.len() + v.1.len()).max(1) as u64
        }
    }

    static HELD: LazyLock<quick_cache::sync::Cache<String, Held, Weigh>> =
        LazyLock::new(|| quick_cache::sync::Cache::with_weighter(1_024, CAPACITY, Weigh));

    /// Whether `path` is a manifest's: not a manifest list's (`snap-..`), which each commit writes anew.
    fn is(path: &str) -> bool {
        path.rsplit_once("/metadata/")
            .is_some_and(|(_, name)| name.ends_with(".avro") && !name.starts_with("snap-"))
    }

    /// The manifest at `path`, read less than [`TTL`] ago.
    pub(super) fn get(path: &str) -> Option<Bytes> {
        if !is(path) {
            return None;
        }
        let (at, held) = HELD.get(path)?;
        if at.elapsed() < TTL {
            return Some(held);
        }
        HELD.remove(path);
        None
    }

    /// Holds `read`, just read at `path`, if it is a manifest.
    pub(super) fn put(path: &str, read: &Bytes) {
        if is(path) && read.len() <= LARGEST {
            // Copied: what was read may be a part of a larger buffer, which it would keep.
            let held = Bytes::copy_from_slice(read);
            HELD.insert(path.to_string(), (Instant::now(), held));
        }
    }

    /// Drops the manifest at `path`: deleted.
    pub(super) fn forget(path: &str) {
        HELD.remove(path);
    }

    /// Drops every manifest under `prefix`: deleted.
    pub(super) fn forget_under(prefix: &str) {
        HELD.retain(|path, _| !path.starts_with(prefix));
    }
}

/// The file `path` names, where it is on a disk (`file://`, or a plain path), as the resolving storage finds it.
fn on_disk(path: &str) -> Option<std::path::PathBuf> {
    let rest = match path.split_once(":/") {
        Some((scheme, rest)) => scheme.eq_ignore_ascii_case("file").then_some(rest)?,
        None => path,
    };
    Some(std::path::Path::new("/").join(rest.trim_start_matches('/')))
}

/// Where the bytes of a table's file (`<table>/<folder>/<name>`) on a disk that several servers may write to are written
/// before they take its name: `<table>/.writing`, in the table's folder, so a delete of the table takes it, and in none of
/// the folders its files are listed in.
fn beside(file: &std::path::Path) -> Option<std::path::PathBuf> {
    Some(file.parent()?.parent()?.join(".writing"))
}

/// Has what a server that stopped halfway left beside `path`, a table's file on a disk, deleted once it is old enough
/// ([`crate::whole_files::clear_later`]): asked the first time this process reaches a file of the table.
fn clear_beside(path: &str) {
    static SEEN: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
    > = std::sync::LazyLock::new(Default::default);
    if let Some(writing) = on_disk(path).as_deref().and_then(beside)
        && SEEN.lock().unwrap().insert(writing.clone())
    {
        tokio::task::spawn_blocking(move || crate::whole_files::clear_later(writing));
    }
}

/// The folder the files of `table` are written in before they take their names ([`beside`]), where it is on a disk.
pub(crate) fn unfinished_beside(table: &iceberg::table::Table) -> Option<std::path::PathBuf> {
    let at = located(
        table.metadata().location(),
        table.file_io().config().props(),
    );
    Some(on_disk(&at)?.join(".writing"))
}

/// Deletes what is in `dirs` ([`unfinished_beside`]): a text among it, which a purge may not leave. A write under way on
/// another server then fails, and leaves the file it was to replace as it was.
pub(crate) fn clear_unfinished(dirs: &[std::path::PathBuf]) -> Result<()> {
    for dir in dirs {
        crate::whole_files::clear_all(dir)
            .with_context(|| format!("delete the unfinished files in {}", dir.display()))?;
    }
    Ok(())
}

/// Puts `bs` at `to` (`path`) whole, by way of `writing` ([`crate::whole_files::replace`]).
async fn put_whole(
    writing: std::path::PathBuf,
    to: std::path::PathBuf,
    path: &str,
    bs: Bytes,
) -> iceberg::Result<()> {
    // One step that no caller can leave halfway: a future dropped meanwhile doesn't stop it.
    let done = tokio::task::spawn_blocking(move || {
        crate::whole_files::replace(&writing, &to, &bs, false, || {
            #[cfg(debug_assertions)]
            tokio::runtime::Handle::current()
                .block_on(crate::pause_here("pause_before_rename"))
                .map_err(std::io::Error::other)?;
            Ok(())
        })
    })
    .await;
    done.unwrap_or_else(|e| Err(std::io::Error::other(e)))
        .map_err(|e| io_error(format!("write {path}"), e))
}

/// A storage whose every request waits for a [`STORAGE_REQUESTS`] permit. Readers, writers and the input and
/// output files it hands out go through it too. On a disk it replaces a file in one step ([`beside`]), as an object store
/// does.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct BoundedStorage(Arc<dyn Storage>);

#[async_trait::async_trait]
#[typetag::serde(name = "memstore::BoundedStorage")]
impl Storage for BoundedStorage {
    async fn exists(&self, path: &str) -> iceberg::Result<bool> {
        let _turn = turn().await;
        self.0.exists(path).await
    }

    async fn metadata(&self, path: &str) -> iceberg::Result<FileMetadata> {
        let _turn = turn().await;
        self.0.metadata(path).await
    }

    async fn read(&self, path: &str) -> iceberg::Result<Bytes> {
        if let Some(held) = manifests::get(path) {
            return Ok(held);
        }
        clear_beside(path);
        let _turn = turn().await;
        let read = self.0.read(path).await;
        crate::loads::read(path, read.as_ref().map_or(0, |b| b.len()));
        if let Ok(b) = &read {
            manifests::put(path, b);
        }
        read
    }

    async fn reader(&self, path: &str) -> iceberg::Result<Box<dyn FileRead>> {
        clear_beside(path);
        let _turn = turn().await;
        Ok(Box::new(BoundedRead {
            inner: self.0.reader(path).await?,
            path: path.to_string(),
            whole: std::sync::OnceLock::new(),
        }))
    }

    async fn write(&self, path: &str, bs: Bytes) -> iceberg::Result<()> {
        let _turn = turn().await;
        let Some((to, writing)) = on_disk(path).and_then(|to| beside(&to).map(|w| (to, w))) else {
            return self.0.write(path, bs).await;
        };
        let done = put_whole(writing.clone(), to, path, bs).await;
        // What another server left there since: it may be the only one that reached this table before.
        tokio::task::spawn_blocking(move || crate::whole_files::clear_later(writing));
        done
    }

    // In parts, for a table's new files: each has a name of its own, which no reader knows until the table names it.
    async fn writer(&self, path: &str) -> iceberg::Result<Box<dyn FileWrite>> {
        let _turn = turn().await;
        Ok(Box::new(BoundedWrite(self.0.writer(path).await?)))
    }

    async fn delete(&self, path: &str) -> iceberg::Result<()> {
        manifests::forget(path);
        let _turn = turn().await;
        self.0.delete(path).await
    }

    async fn delete_prefix(&self, path: &str) -> iceberg::Result<()> {
        manifests::forget_under(path);
        let _turn = turn().await;
        self.0.delete_prefix(path).await
    }

    async fn delete_stream(&self, paths: BoxStream<'static, String>) -> iceberg::Result<()> {
        let _turn = turn().await;
        let paths = paths.inspect(|p| manifests::forget(p)).boxed();
        self.0.delete_stream(paths).await
    }

    fn new_input(&self, path: &str) -> iceberg::Result<InputFile> {
        Ok(InputFile::new(Arc::new(self.clone()), path.to_string()))
    }

    fn new_output(&self, path: &str) -> iceberg::Result<OutputFile> {
        Ok(OutputFile::new(Arc::new(self.clone()), path.to_string()))
    }
}

/// The most a file's reader holds of it ([`BoundedRead::whole`]): what a Parquet scan reads at first for the footer.
const HELD_READ: usize = 512 << 10;

/// One permit per range read (a Parquet scan reads a file in several), of the file at the path.
struct BoundedRead {
    inner: Box<dyn FileRead>,
    path: String,
    /// A read from the file's start of [`HELD_READ`] at most, for as long as this reader is open. A Parquet scan first
    /// reads a file's last 512 KB for its footer, which is all of a small file, then asks for its columns: a table that
    /// gains a small file with each commit was read with two requests a file.
    whole: std::sync::OnceLock<Bytes>,
}

#[async_trait::async_trait]
impl FileRead for BoundedRead {
    async fn read(&self, range: Range<u64>) -> iceberg::Result<Bytes> {
        if let Some(held) = self.whole.get()
            && range.start <= range.end
            && range.end <= held.len() as u64
        {
            return Ok(held.slice(range.start as usize..range.end as usize));
        }
        let _turn = turn().await;
        let read = self.inner.read(range.clone()).await;
        crate::loads::read(&self.path, read.as_ref().map_or(0, |b| b.len()));
        if let (0, Ok(b)) = (range.start, &read)
            && b.len() <= HELD_READ
        {
            let _ = self.whole.set(b.clone());
        }
        read
    }
}

/// One permit per write (a part upload, once the buffer fills) and for the close that finishes the upload.
struct BoundedWrite(Box<dyn FileWrite>);

#[async_trait::async_trait]
impl FileWrite for BoundedWrite {
    async fn write(&mut self, bs: Bytes) -> iceberg::Result<()> {
        let _turn = turn().await;
        self.0.write(bs).await
    }

    async fn close(&mut self) -> iceberg::Result<()> {
        let _turn = turn().await;
        self.0.close().await
    }
}

/// GCP: BigLake metastore Iceberg REST catalog over a Cloud Storage bucket (end-user credentials).
pub fn gcp_props(project: &str, bucket: &str) -> Result<HashMap<String, String>> {
    let (token, lasts) = gcp_token_lasting()?;
    Ok(gcp_props_with(project, bucket, token, lasts))
}

/// When a storage token in a catalog's file IO properties runs out, in ms since the epoch: the name the Iceberg
/// REST spec gives a vended GCS token's expiry. Set beside our own token where its source says how long it lasts
/// (the metadata server), so what takes the token from a table's file IO (the writer lease, the reports) takes
/// it again before then ([`token_expires_at`]).
pub const GCS_TOKEN_EXPIRES_AT: &str = "gcs.oauth2.token-expires-at";

/// Set in a catalog's file IO properties when their GCS token is the workload's own ([`own_token`], from the
/// metadata server): a file IO built with them takes the token this process holds at each request
/// ([`OwnTokenStorage`]), never only the one it was built with. Never set for a token vended for a table.
const GCS_OWN_TOKEN: &str = "memstore.gcs.own-token";

fn gcp_props_with(
    project: &str,
    bucket: &str,
    token: String,
    lasts: Option<std::time::Duration>,
) -> HashMap<String, String> {
    let mut props = HashMap::from([
        (
            "uri".into(),
            "https://biglake.googleapis.com/iceberg/v1/restcatalog".into(),
        ),
        ("warehouse".into(), format!("gs://{bucket}")),
        ("token".into(), token.clone()),
        ("header.x-goog-user-project".into(), project.into()),
        (iceberg::io::GCS_TOKEN.into(), token),
    ]);
    // Only the metadata server says how long its token lasts: that token is the workload's own.
    if let Some(t) = lasts {
        let at = chrono::Utc::now() + t;
        props.insert(
            GCS_TOKEN_EXPIRES_AT.into(),
            at.timestamp_millis().to_string(),
        );
        props.insert(GCS_OWN_TOKEN.into(), "true".into());
    }
    props
}

/// When the earliest storage token in file IO properties `props` runs out, where they say: a GCS token's
/// ([`GCS_TOKEN_EXPIRES_AT`]), an S3 session token's or an ADLS SAS token's, by the Iceberg REST spec's names.
pub fn token_expires_at(props: &HashMap<String, String>) -> Option<chrono::DateTime<chrono::Utc>> {
    props
        .iter()
        .filter(|(k, _)| {
            *k == GCS_TOKEN_EXPIRES_AT
                || *k == "s3.session-token-expires-at-ms"
                || k.starts_with("adls.sas-token-expires-at-ms.")
        })
        .filter_map(|(_, v)| v.trim().parse::<i64>().ok())
        .min()
        .and_then(chrono::DateTime::from_timestamp_millis)
}

/// Snowflake: Horizon Catalog Iceberg REST endpoint. The PAT is exchanged for a session token
/// scoped to one role, and storage credentials are vended per table.
pub fn snowflake_props(
    account: &str,
    database: &str,
    role: &str,
    pat: &str,
) -> HashMap<String, String> {
    HashMap::from([
        (
            "uri".into(),
            format!("https://{account}.snowflakecomputing.com/polaris/api/catalog"),
        ),
        ("warehouse".into(), database.into()),
        ("credential".into(), pat.into()),
        ("scope".into(), format!("session:role:{role}")),
        (
            "header.X-Iceberg-Access-Delegation".into(),
            "vended-credentials".into(),
        ),
    ])
}

/// Databricks: Unity Catalog's Iceberg REST endpoint; `warehouse` is the catalog. A service principal's OAuth
/// client credentials (exchanged at the workspace's token endpoint, scope all-apis) or a PAT. Storage credentials
/// are vended per table, which needs a catalog on customer storage (not default storage), External data access
/// on the metastore and EXTERNAL USE SCHEMA for the principal.
pub fn databricks_props(
    host: &str,
    catalog: &str,
    token: Option<String>,
    client: Option<(String, String)>,
) -> Result<HashMap<String, String>> {
    let host = host.trim_end_matches('/');
    let host = if host.starts_with("https://") {
        host.to_string()
    } else {
        format!("https://{host}")
    };
    let mut props = HashMap::from([
        (
            "uri".into(),
            format!("{host}/api/2.1/unity-catalog/iceberg-rest"),
        ),
        ("warehouse".into(), catalog.into()),
        (
            "header.X-Iceberg-Access-Delegation".into(),
            "vended-credentials".into(),
        ),
    ]);
    match (client, token) {
        // ponytail: the OAuth token is fetched when the catalog is built (1 h); `serve` rebuilds it every 5 min.
        (Some((id, secret)), _) => {
            props.insert("credential".into(), format!("{id}:{secret}"));
            props.insert("oauth2-server-uri".into(), format!("{host}/oidc/v1/token"));
            props.insert("scope".into(), "all-apis".into());
        }
        (None, Some(t)) => {
            props.insert("token".into(), t);
        }
        (None, None) => bail!(
            "set DATABRICKS_CLIENT_ID + DATABRICKS_CLIENT_SECRET, or DATABRICKS_TOKEN (or their _FILE)"
        ),
    }
    Ok(props)
}

/// Local filesystem catalog for tests and development. A file is replaced in one step, as in [`local_dir`]: an episode's
/// text is read and put again by whatever changes who may read it, two at a time too, and a half-written one read then
/// would be put back as the text.
pub async fn local(warehouse: &str) -> Result<Arc<dyn Catalog>> {
    let files = Moved {
        now: warehouse.trim_end_matches('/').to_string(),
        from: vec![],
    };
    let catalog = MemoryCatalogBuilder::default()
        .with_storage_factory(Arc::new(LocalStorageFactory))
        .load("local", files.props())
        .await?;
    Ok(Arc::new(catalog))
}

/// A catalog for one machine that survives restarts (`memstore serve --local`). Tables live under
/// `<dir>/warehouse` as for [`local`]; which tables exist and where each one's current metadata file is
/// are kept in `<dir>/catalog.json`, rewritten after every change and read back on open. The in-memory
/// catalog underneath still does the work, including the compare-and-set on commit, so one process
/// owns a directory at a time: it holds a lock on `<dir>/.lock` while it runs, and a second process
/// is refused (each would rewrite catalog.json from its own view and undo the other's commits).
///
/// The directory may be moved, copied or restored somewhere else: Iceberg names every file by its full path, so a
/// table keeps the paths of the directory it was written in. catalog.json records every warehouse its tables were
/// written under, and their files are read and written under this directory's warehouse whatever path they name
/// ([`Moved`]); a file outside it is never reached, so a copy never reads or writes the directory it was copied
/// from.
pub async fn local_dir(dir: &std::path::Path) -> Result<Arc<dyn Catalog>> {
    std::fs::create_dir_all(dir.join("warehouse"))
        .with_context(|| format!("create {}", dir.display()))?;
    let dir = dir
        .canonicalize()
        .with_context(|| format!("resolve {}", dir.display()))?;
    let lock = own(&dir)?;
    let file = dir.join("catalog.json");
    let mut saved: SavedCatalog = match std::fs::read(&file) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("read {}", file.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SavedCatalog::default(),
        Err(e) => return Err(e).with_context(|| format!("read {}", file.display())),
    };
    let warehouse = format!("file://{}", dir.join("warehouse").display());
    let moved = Moved::of(&dir, &warehouse, &saved)?;
    moved.clear_writing()?;
    let mut warehouses = moved.from.clone();
    warehouses.push(warehouse.clone());
    let recorded = saved.warehouses != warehouses;
    saved.warehouses = warehouses;
    let inner: Arc<dyn Catalog> = Arc::new(
        MemoryCatalogBuilder::default()
            .with_storage_factory(Arc::new(LocalStorageFactory))
            .load("local", moved.props())
            .await?,
    );
    for (ns, props) in &saved.namespaces {
        inner
            .create_namespace(&iceberg::NamespaceIdent::from_strs(ns)?, props.clone())
            .await?;
    }
    let mut without_namespace = vec![];
    for t in &saved.tables {
        let ident = t.ident()?;
        if !saved.namespaces.iter().any(|(ns, _)| *ns == t.namespace) {
            without_namespace.push((ident, t.metadata_location.clone()));
            continue;
        }
        let opened = inner.register_table(&ident, t.metadata_location.clone());
        if let Err(e) = opened.await {
            let e = anyhow::Error::from(e);
            let ns = ident.namespace().to_url_string();
            // An org's or a team's, whose metadata file is gone: the others are opened all the same. The in-memory catalog
            // has entered it before it read the file, so it is listed, no table can be made in its place, what needs it is
            // refused until the file is back ([`crate::missing`]), and a delete of the org takes it.
            if crate::retry::is_swept(&e) && crate::missing::is_an_orgs(&ns) {
                eprintln!("{}", crate::missing::said(&ns, &t.name));
                continue;
            }
            return Err(e).with_context(|| cannot_open(&dir, &ident, &t.metadata_location));
        }
    }
    let catalog = Arc::new(LocalDirCatalog {
        inner,
        file,
        saved: std::sync::Mutex::new(saved),
        dropping: Default::default(),
        _lock: lock,
    });
    if !without_namespace.is_empty() {
        catalog
            .forget_deleted(&dir, &moved, &without_namespace)
            .await?;
    }
    // Kept from the first open after a move on, so a table written before it is found again after the next one.
    if recorded {
        catalog.save(|_| {})?;
    }
    Ok(catalog)
}

/// What a start says of a table that stops it.
fn cannot_open(dir: &std::path::Path, table: &iceberg::TableIdent, metadata: &str) -> String {
    format!(
        "{}: table {}.{} can't be opened. Nothing was changed. Put its files back from a backup of this directory (its \
         metadata file is {metadata}), then start again",
        dir.display(),
        table.namespace().to_url_string(),
        table.name()
    )
}

/// A local store's file IO property: its warehouse now (`file://<dir>/warehouse`).
const LOCAL_WAREHOUSE: &str = "memstore.local.warehouse";
/// A local store's file IO property: the warehouses its tables were written under before its directory moved, one
/// a line.
const LOCAL_MOVED_FROM: &str = "memstore.local.moved-from";

/// Where a local store's files are: the paths its tables name, under any warehouse it was in before (`from`), are
/// the same paths under the one it is in now.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Moved {
    now: String,
    from: Vec<String>,
}

impl Moved {
    /// The warehouses `saved` was written under, besides `now`: the ones it records, and for a catalog.json from
    /// before it recorded them, each the path of a table's metadata file names whose file is here.
    fn of(dir: &std::path::Path, now: &str, saved: &SavedCatalog) -> Result<Moved> {
        let mut from: Vec<String> = saved
            .warehouses
            .iter()
            .filter(|w| *w != now)
            .cloned()
            .collect();
        for t in &saved.tables {
            let at = &t.metadata_location;
            if std::iter::once(now)
                .chain(from.iter().map(String::as_str))
                .any(|w| under(at, w).is_some())
            {
                continue;
            }
            match moved_warehouse(at, &dir.join("warehouse")) {
                Some(w) => from.push(w),
                None => bail!(
                    "{}: table {} names {at}, which is not in this directory (catalog.json says it is somewhere \
                     else, and no such file is under {}/warehouse)",
                    dir.display(),
                    t.name,
                    dir.display()
                ),
            }
        }
        Ok(Moved {
            now: now.to_string(),
            from,
        })
    }

    /// Where a file's bytes are written before they take its name ([`crate::whole_files`]): in the warehouse, so on its disk.
    fn writing(&self) -> std::path::PathBuf {
        std::path::Path::new(self.now.trim_start_matches("file://")).join(".writing")
    }

    /// Deletes what a write that never finished left in [`Moved::writing`].
    fn clear_writing(&self) -> iceberg::Result<()> {
        let dir = self.writing();
        crate::whole_files::clear_all(&dir)
            .map_err(|e| io_error(format!("clear {}", dir.display()), e))
    }

    fn props(&self) -> HashMap<String, String> {
        HashMap::from([
            (MEMORY_CATALOG_WAREHOUSE.into(), self.now.clone()),
            (LOCAL_WAREHOUSE.into(), self.now.clone()),
            (LOCAL_MOVED_FROM.into(), self.from.join("\n")),
        ])
    }

    fn from_props(props: &HashMap<String, String>) -> Option<Moved> {
        Some(Moved {
            now: props.get(LOCAL_WAREHOUSE)?.clone(),
            from: props
                .get(LOCAL_MOVED_FROM)
                .map(|f| {
                    f.lines()
                        .filter(|l| !l.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// Where `path` is: itself under the warehouse now, the same path under it for one under a warehouse before.
    /// None for anything else.
    fn here(&self, path: &str) -> Option<String> {
        if under(path, &self.now).is_some() {
            return Some(path.to_string());
        }
        self.from
            .iter()
            .find_map(|w| under(path, w))
            .map(|rest| format!("{}{rest}", self.now))
    }

    fn reach(&self, path: &str) -> iceberg::Result<String> {
        self.here(path).ok_or_else(|| {
            iceberg::Error::new(
                iceberg::ErrorKind::DataInvalid,
                format!(
                    "{path} is outside this local store ({}): a local store reads and writes only its own directory",
                    self.now
                ),
            )
        })
    }
}

/// What follows `warehouse` in `path` (`""` or `/…`), if `path` is that warehouse or under it.
fn under<'a>(path: &'a str, warehouse: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(warehouse.trim_end_matches('/'))?;
    (rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

/// The warehouse `path` (a table's metadata file, `file://<old dir>/warehouse/<ns>/<table>/metadata/…`) was
/// written under, where the same file is under `here` (this directory's warehouse): the first `/warehouse/` in the
/// path whose rest is a file here.
fn moved_warehouse(path: &str, here: &std::path::Path) -> Option<String> {
    const SEG: &str = "/warehouse/";
    if !path.starts_with("file://") {
        return None;
    }
    let mut from = 0;
    while let Some(i) = path[from..].find(SEG).map(|i| i + from) {
        let rest = &path[i + SEG.len()..];
        if !rest.is_empty() && here.join(rest).is_file() {
            return Some(path[..i + SEG.len() - 1].to_string());
        }
        from = i + 1;
    }
    None
}

/// Where a location of a table is on disk, or in its storage: for a local store's table, under the directory the
/// store is in now (`props`: the table's file IO properties), whatever directory the table was written in; any
/// other location as it is.
pub fn located(location: &str, props: &HashMap<String, String>) -> String {
    match Moved::from_props(props) {
        Some(m) => m.here(location).unwrap_or_else(|| location.to_string()),
        None => location.to_string(),
    }
}

/// A local store's storage: the local filesystem, behind [`MovedStorage`] when the catalog says where the store is.
#[derive(Debug, Serialize, Deserialize)]
struct LocalStorageFactory;

#[typetag::serde(name = "memstore::LocalStorageFactory")]
impl StorageFactory for LocalStorageFactory {
    fn build(&self, config: &StorageConfig) -> iceberg::Result<Arc<dyn Storage>> {
        let inner = OpenDalStorageFactory::Fs.build(config)?;
        Ok(match Moved::from_props(config.props()) {
            Some(moved) => Arc::new(MovedStorage { moved, inner }),
            None => inner,
        })
    }
}

fn io_error(what: String, e: std::io::Error) -> iceberg::Error {
    iceberg::Error::new(iceberg::ErrorKind::Unexpected, what).with_source(e)
}

/// A local store's files, each at its path under the store's directory now ([`Moved::reach`]), replaced in one step
/// ([`crate::whole_files`]); a path outside it is refused.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct MovedStorage {
    moved: Moved,
    inner: Arc<dyn Storage>,
}

#[async_trait::async_trait]
#[typetag::serde(name = "memstore::MovedStorage")]
impl Storage for MovedStorage {
    async fn exists(&self, path: &str) -> iceberg::Result<bool> {
        self.inner.exists(&self.moved.reach(path)?).await
    }

    async fn metadata(&self, path: &str) -> iceberg::Result<FileMetadata> {
        self.inner.metadata(&self.moved.reach(path)?).await
    }

    async fn read(&self, path: &str) -> iceberg::Result<Bytes> {
        self.inner.read(&self.moved.reach(path)?).await
    }

    async fn reader(&self, path: &str) -> iceberg::Result<Box<dyn FileRead>> {
        self.inner.reader(&self.moved.reach(path)?).await
    }

    async fn write(&self, path: &str, bs: Bytes) -> iceberg::Result<()> {
        let path = self.moved.reach(path)?;
        let to = std::path::PathBuf::from(path.trim_start_matches("file://"));
        put_whole(self.moved.writing(), to, &path, bs).await
    }

    // In parts, for a table's new files: each has a name of its own, which no reader knows until the table names it.
    async fn writer(&self, path: &str) -> iceberg::Result<Box<dyn FileWrite>> {
        self.inner.writer(&self.moved.reach(path)?).await
    }

    async fn delete(&self, path: &str) -> iceberg::Result<()> {
        self.moved.clear_writing()?;
        self.inner.delete(&self.moved.reach(path)?).await
    }

    async fn delete_prefix(&self, path: &str) -> iceberg::Result<()> {
        self.moved.clear_writing()?;
        self.inner.delete_prefix(&self.moved.reach(path)?).await
    }

    async fn delete_stream(&self, paths: BoxStream<'static, String>) -> iceberg::Result<()> {
        use futures::StreamExt;
        self.moved.clear_writing()?;
        // A path outside the store is never deleted.
        let moved = self.moved.clone();
        let here = paths.filter_map(move |p| std::future::ready(moved.here(&p)));
        self.inner.delete_stream(here.boxed()).await
    }

    fn new_input(&self, path: &str) -> iceberg::Result<InputFile> {
        Ok(InputFile::new(Arc::new(self.clone()), path.to_string()))
    }

    fn new_output(&self, path: &str) -> iceberg::Result<OutputFile> {
        Ok(OutputFile::new(Arc::new(self.clone()), path.to_string()))
    }
}

/// Lock `<dir>/.lock` for this process (released when it exits, however it exits), or say which process
/// has it.
fn own(dir: &std::path::Path) -> Result<std::fs::File> {
    use std::io::{Read, Seek, Write};
    let path = dir.join(".lock");
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match f.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            let mut pid = String::new();
            let _ = f.read_to_string(&mut pid);
            let pid = pid.trim();
            anyhow::bail!(
                "{} is in use by another ampup-memory process{}: stop it first, or run this through it \
                 (one process owns a local store at a time)",
                dir.display(),
                if pid.is_empty() {
                    String::new()
                } else {
                    format!(" (pid {pid})")
                }
            );
        }
        Err(std::fs::TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("lock {}", path.display()));
        }
    }
    f.set_len(0)?;
    f.rewind()?;
    write!(f, "{}", std::process::id())?;
    Ok(f)
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct SavedCatalog {
    namespaces: Vec<(Vec<String>, HashMap<String, String>)>,
    tables: Vec<SavedTable>,
    /// Every warehouse (`file://<dir>/warehouse`) the tables were written under, this directory's last: the paths
    /// they name, which stay those of the directory each was written in ([`Moved`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    warehouses: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedTable {
    namespace: Vec<String>,
    name: String,
    metadata_location: String,
}

impl SavedTable {
    fn ident(&self) -> iceberg::Result<iceberg::TableIdent> {
        let ns = iceberg::NamespaceIdent::from_strs(&self.namespace)?;
        Ok(iceberg::TableIdent::new(ns, self.name.clone()))
    }
}

#[derive(Debug)]
struct LocalDirCatalog {
    inner: Arc<dyn Catalog>,
    file: std::path::PathBuf,
    saved: std::sync::Mutex<SavedCatalog>,
    /// Held to write by a drop of a namespace, and to read by whatever puts a table in one.
    dropping: tokio::sync::RwLock<()>,
    /// Held for the process's life: see [`own`].
    _lock: std::fs::File,
}

impl std::fmt::Debug for SavedCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} tables", self.tables.len())
    }
}

impl LocalDirCatalog {
    /// Apply a change to what's saved and write it out (to a temporary file, then renamed, so a crash
    /// leaves the old file or the new one).
    fn save(&self, change: impl FnOnce(&mut SavedCatalog)) -> iceberg::Result<()> {
        let mut saved = self.saved.lock().unwrap();
        change(&mut saved);
        let tmp = self.file.with_extension("json.tmp");
        let io = |e: std::io::Error| {
            iceberg::Error::new(iceberg::ErrorKind::Unexpected, "write catalog.json").with_source(e)
        };
        std::fs::write(&tmp, serde_json::to_vec_pretty(&*saved).unwrap()).map_err(io)?;
        std::fs::rename(&tmp, &self.file).map_err(io)
    }

    fn remember_table(&self, table: &iceberg::table::Table) -> iceberg::Result<()> {
        let ident = table.identifier();
        let namespace = ident.namespace().clone().inner();
        let name = ident.name().to_string();
        let metadata_location = table.metadata_location_result()?.to_string();
        self.save(|s| {
            s.tables
                .retain(|t| !(t.namespace == namespace && t.name == name));
            s.tables.push(SavedTable {
                namespace,
                name,
                metadata_location,
            });
        })
    }

    fn forget_table(&self, ident: &iceberg::TableIdent) -> iceberg::Result<()> {
        let namespace = ident.namespace().clone().inner();
        self.save(|s| {
            s.tables
                .retain(|t| !(t.namespace == namespace && t.name == ident.name()))
        })
    }

    /// Takes `tables`, whose namespaces this directory has no more, out of catalog.json: a delete before
    /// [`Catalog::drop_namespace`] refused one with tables left them. Only where the directory of people says that each
    /// one's org or team was deleted, and has none of its name now; else none goes. No file is deleted.
    async fn forget_deleted(
        self: &Arc<Self>,
        dir: &std::path::Path,
        moved: &Moved,
        tables: &[(iceberg::TableIdent, String)],
    ) -> Result<()> {
        let store = crate::Store::new(self.clone());
        let people = crate::people::directory::Directory::fresh(&store).await;
        let mut left = vec![];
        for (table, metadata) in tables {
            let cannot = || cannot_open(dir, table, metadata);
            let people = match &people {
                Ok(people) => people,
                Err(e) => anyhow::bail!("{}: {e:#}", cannot()),
            };
            let ns = table.namespace().to_url_string();
            anyhow::ensure!(crate::offboard::is_deleted(people, &ns), cannot());
            let at = moved.reach(metadata)?;
            let at = std::path::Path::new(at.trim_start_matches("file://"));
            let folder = at.parent().and_then(std::path::Path::parent);
            let folder = folder.with_context(cannot)?.to_path_buf();
            left.push((table, files_under(&folder).with_context(cannot)?, folder));
        }
        for (table, files, folder) in left {
            self.forget_table(table)?;
            eprintln!(
                "table {}.{} of a deleted org or team is out of {}: its namespace was gone. {files} files are left in {}",
                table.namespace().to_url_string(),
                table.name(),
                self.file.display(),
                folder.display()
            );
        }
        Ok(())
    }
}

/// How many files are under `dir`.
fn files_under(dir: &std::path::Path) -> std::io::Result<usize> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        entries => entries?,
    };
    let mut files = 0;
    for entry in entries {
        let entry = entry?;
        files += match entry.file_type()?.is_dir() {
            true => files_under(&entry.path())?,
            false => 1,
        };
    }
    Ok(files)
}

#[async_trait::async_trait]
impl Catalog for LocalDirCatalog {
    async fn list_namespaces(
        &self,
        parent: Option<&iceberg::NamespaceIdent>,
    ) -> iceberg::Result<Vec<iceberg::NamespaceIdent>> {
        self.inner.list_namespaces(parent).await
    }
    async fn create_namespace(
        &self,
        ns: &iceberg::NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<iceberg::Namespace> {
        let created = self.inner.create_namespace(ns, props.clone()).await?;
        let key = ns.clone().inner();
        self.save(|s| {
            s.namespaces.retain(|(n, _)| *n != key);
            s.namespaces.push((key, props));
        })?;
        Ok(created)
    }
    async fn get_namespace(
        &self,
        ns: &iceberg::NamespaceIdent,
    ) -> iceberg::Result<iceberg::Namespace> {
        self.inner.get_namespace(ns).await
    }
    async fn namespace_exists(&self, ns: &iceberg::NamespaceIdent) -> iceberg::Result<bool> {
        self.inner.namespace_exists(ns).await
    }
    async fn update_namespace(
        &self,
        ns: &iceberg::NamespaceIdent,
        props: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        self.inner.update_namespace(ns, props.clone()).await?;
        let key = ns.clone().inner();
        self.save(|s| {
            s.namespaces.retain(|(n, _)| *n != key);
            s.namespaces.push((key, props));
        })
    }
    /// Refused while it has a table, as other catalogs do: the in-memory catalog would drop the table with it, and leave
    /// its files and its entry in catalog.json, which then can't be opened again.
    async fn drop_namespace(&self, ns: &iceberg::NamespaceIdent) -> iceberg::Result<()> {
        let _dropping = self.dropping.write().await;
        let tables = self.inner.list_tables(ns).await?.len();
        if tables > 0 {
            return Err(iceberg::Error::new(
                iceberg::ErrorKind::PreconditionFailed,
                format!("namespace {ns:?} still has {tables} tables"),
            ));
        }
        self.inner.drop_namespace(ns).await?;
        let key = ns.clone().inner();
        self.save(|s| s.namespaces.retain(|(n, _)| *n != key))
    }
    async fn list_tables(
        &self,
        ns: &iceberg::NamespaceIdent,
    ) -> iceberg::Result<Vec<iceberg::TableIdent>> {
        self.inner.list_tables(ns).await
    }
    async fn create_table(
        &self,
        ns: &iceberg::NamespaceIdent,
        creation: iceberg::TableCreation,
    ) -> iceberg::Result<iceberg::table::Table> {
        let _dropping = self.dropping.read().await;
        let t = self.inner.create_table(ns, creation).await?;
        self.remember_table(&t)?;
        Ok(t)
    }
    async fn load_table(
        &self,
        ident: &iceberg::TableIdent,
    ) -> iceberg::Result<iceberg::table::Table> {
        self.inner.load_table(ident).await
    }
    async fn drop_table(&self, ident: &iceberg::TableIdent) -> iceberg::Result<()> {
        self.inner.drop_table(ident).await?;
        self.forget_table(ident)
    }
    async fn purge_table(&self, ident: &iceberg::TableIdent) -> iceberg::Result<()> {
        let purged = self.inner.purge_table(ident).await;
        // The in-memory catalog drops the table before deleting its files: a purge that fails partway has still
        // dropped it, and it must not come back when this directory is opened again.
        if purged.is_ok() || !self.inner.table_exists(ident).await? {
            self.forget_table(ident)?;
        }
        purged
    }
    async fn table_exists(&self, ident: &iceberg::TableIdent) -> iceberg::Result<bool> {
        self.inner.table_exists(ident).await
    }
    async fn rename_table(
        &self,
        src: &iceberg::TableIdent,
        dest: &iceberg::TableIdent,
    ) -> iceberg::Result<()> {
        let _dropping = self.dropping.read().await;
        self.inner.rename_table(src, dest).await?;
        self.forget_table(src)?;
        let t = self.inner.load_table(dest).await?;
        self.remember_table(&t)
    }
    async fn register_table(
        &self,
        ident: &iceberg::TableIdent,
        metadata_location: String,
    ) -> iceberg::Result<iceberg::table::Table> {
        let _dropping = self.dropping.read().await;
        let t = self.inner.register_table(ident, metadata_location).await?;
        self.remember_table(&t)?;
        Ok(t)
    }
    async fn update_table(
        &self,
        commit: iceberg::TableCommit,
    ) -> iceberg::Result<iceberg::table::Table> {
        let t = self.inner.update_table(commit).await?;
        self.remember_table(&t)?;
        Ok(t)
    }
}

/// A Google access token for the caller (gcloud's application default credentials, or the
/// metadata server on Cloud Run and GKE).
pub fn google_token() -> Result<String> {
    gcp_token()
}

fn gcp_token() -> Result<String> {
    Ok(gcp_token_lasting()?.0)
}

/// A Google access token, and how long it has left when its source says (the metadata server does; gcloud and
/// `GCP_ACCESS_TOKEN` don't, and the caller assumes an hour from now).
fn gcp_token_lasting() -> Result<(String, Option<std::time::Duration>)> {
    if let Ok(t) = std::env::var("GCP_ACCESS_TOKEN") {
        return Ok((t, None));
    }
    // Cloud Run services and jobs, and GKE pods (workload identity), have no gcloud: the service account's token
    // from the metadata server, as this process holds it ([`own_token`]).
    if ["K_SERVICE", "CLOUD_RUN_JOB", "KUBERNETES_SERVICE_HOST"]
        .iter()
        .any(|k| std::env::var(k).is_ok())
    {
        let t = own_token()?;
        let left = (t.expires - chrono::Utc::now())
            .to_std()
            .unwrap_or_default();
        return Ok((t.token, Some(left)));
    }
    let out = std::process::Command::new("gcloud")
        .args(["auth", "application-default", "print-access-token"])
        .output()
        .context("run gcloud for an access token")?;
    anyhow::ensure!(
        out.status.success(),
        "gcloud: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok((String::from_utf8(out.stdout)?.trim().to_string(), None))
}

/// How long the metadata server has to take a connection, and then for each read of its answer (the whole answer has
/// no limit here): it is on the same machine, and answers in milliseconds.
const METADATA_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// What the metadata server says at `path`. Blocking: from async code, through [`off_async`].
fn metadata(path: &str) -> Result<String> {
    let resp = metadata_answer(path).with_context(|| format!("the metadata server, for {path}"))?;
    Ok(resp
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_default()
        .to_string())
}

fn metadata_answer(path: &str) -> std::io::Result<String> {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    let mut s = Err(std::io::Error::other("no address for it"));
    for addr in "metadata.google.internal:80".to_socket_addrs()? {
        s = TcpStream::connect_timeout(&addr, METADATA_WITHIN);
        if s.is_ok() {
            break;
        }
    }
    let mut s = s?;
    s.set_read_timeout(Some(METADATA_WITHIN))?;
    s.set_write_timeout(Some(METADATA_WITHIN))?;
    write!(
        s,
        "GET /computeMetadata/v1/{path} HTTP/1.0\r\nHost: metadata.google.internal\r\nMetadata-Flavor: Google\r\n\r\n"
    )?;
    let mut resp = String::new();
    s.read_to_string(&mut resp)?;
    Ok(resp)
}

async fn metadata_token() -> Result<String> {
    off_async(metadata_token_lasting).await.map(|t| t.0)
}

/// `ask`, a blocking question to the metadata server or gcloud, off the async threads.
async fn off_async<T: Send + 'static>(
    ask: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(ask)
        .await
        .map_err(crate::crash::stopped)?
}

/// The service account's token from the metadata server, and the life it has left (`expires_in`): the server hands
/// out its cached token, so that can be minutes.
fn metadata_token_lasting() -> Result<(String, Option<std::time::Duration>)> {
    let v: serde_json::Value =
        serde_json::from_str(&metadata("instance/service-accounts/default/token")?)
            .context("metadata token response")?;
    let token = v["access_token"]
        .as_str()
        .map(String::from)
        .context("no access_token from the metadata server")?;
    Ok((
        token,
        v["expires_in"].as_u64().map(std::time::Duration::from_secs),
    ))
}

/// The workload's own storage token, as this process holds it: one for the catalogs it opens and for every file IO
/// that reads or writes with it ([`OwnTokenStorage`]), taken again from the metadata server shortly before it runs
/// out ([`RENEW_BEFORE`]).
#[derive(Clone, Debug)]
struct OwnToken {
    token: String,
    expires: chrono::DateTime<chrono::Utc>,
    /// Bumped each time a new token is taken: a storage built with an older one builds itself again.
    generation: u64,
}

/// The own token, and when the metadata server was last asked for one.
static OWN_TOKEN: std::sync::Mutex<Option<(OwnToken, std::time::Instant)>> =
    std::sync::Mutex::new(None);

/// How long before the own token runs out it is taken again. The metadata server hands out its cached token until
/// it takes the next one, about five minutes before the old one runs out (5m11s and 5m43s on GKE, Nov 2026), so
/// asked four minutes before, it has the next one.
const RENEW_BEFORE: std::time::Duration = std::time::Duration::from_secs(240);

/// While the metadata server still hands out a token that runs out within [`RENEW_BEFORE`], it is asked again no
/// sooner than this.
const ASK_AGAIN: std::time::Duration = std::time::Duration::from_secs(10);

/// The own token held now, if it needs no new one ([`RENEW_BEFORE`], [`ASK_AGAIN`]): no call to the metadata server.
fn own_token_held() -> Option<OwnToken> {
    fresh(&OWN_TOKEN.lock().unwrap())
}

fn fresh(held: &Option<(OwnToken, std::time::Instant)>) -> Option<OwnToken> {
    let (t, asked) = held.as_ref()?;
    let lasts = (t.expires - chrono::Utc::now())
        .to_std()
        .unwrap_or_default();
    (lasts > RENEW_BEFORE || asked.elapsed() < ASK_AGAIN).then(|| t.clone())
}

/// The own token: the one held while it lasts, else a new one from the metadata server.
/// On a GKE node just added, the metadata server refuses connections for the pod's first seconds: with no token
/// held yet, refused calls are tried again for up to [`METADATA_STARTING`] (blocking, as the call itself does)
/// rather than stopping the server.
fn own_token() -> Result<OwnToken> {
    let start = std::time::Instant::now();
    let mut wait = std::time::Duration::from_millis(250);
    loop {
        match own_token_from(metadata_token_lasting) {
            Err(e) if refused(&e) && start.elapsed() + wait < METADATA_STARTING => {
                std::thread::sleep(wait);
                wait = (wait * 2).min(std::time::Duration::from_secs(4));
            }
            done => return done,
        }
    }
}

const METADATA_STARTING: std::time::Duration = std::time::Duration::from_secs(30);

fn refused(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused)
    })
}

/// [`own_token`], with `fetch` for the metadata server.
fn own_token_from(
    fetch: impl FnOnce() -> Result<(String, Option<std::time::Duration>)>,
) -> Result<OwnToken> {
    {
        let mut held = OWN_TOKEN.lock().unwrap();
        if let Some(t) = fresh(&held) {
            return Ok(t);
        }
        // This caller asks: the others take the token held meanwhile (for ASK_AGAIN), not ask too.
        if let Some((_, asked)) = held.as_mut() {
            *asked = std::time::Instant::now();
        }
    }
    // Not under the lock: the call can take a moment.
    let fetched = fetch();
    let mut held = OWN_TOKEN.lock().unwrap();
    let (token, lasts) = match fetched {
        Ok(t) => t,
        Err(e) => {
            // The token held, while it lasts, rather than no storage at all; asked again ASK_AGAIN from now, however
            // long this failure took, so those waiting don't each wait through one.
            if let Some((t, asked)) = held.as_mut()
                && t.expires > chrono::Utc::now()
            {
                *asked = std::time::Instant::now();
                eprintln!(
                    "memstore: taking a new storage token failed (keeping the one held): {e:#}"
                );
                return Ok(t.clone());
            }
            return Err(e);
        }
    };
    // The server's own life for it; an hour where it doesn't say.
    let expires = chrono::Utc::now() + lasts.unwrap_or(std::time::Duration::from_secs(3600));
    let generation = match held.as_ref() {
        Some((t, _)) if t.token == token => t.generation,
        Some((t, _)) => t.generation + 1,
        None => 1,
    };
    let t = OwnToken {
        token,
        expires,
        generation,
    };
    *held = Some((t.clone(), std::time::Instant::now()));
    Ok(t)
}

/// Whether this Cloud Run service still makes Cloud Run IAM verify every caller's token (no `allUsers` invoker,
/// the invoker check not disabled; only then may a signature-stripped token be believed), and the service's
/// URLs, the audiences its callers' tokens are minted for.
/// Needs `run.services.get` and `run.services.getIamPolicy` on the service (roles/run.viewer).
pub async fn cloud_run_verifies_callers() -> Result<(bool, Vec<String>)> {
    let service = env("K_SERVICE")?;
    // "projects/<number>/regions/<region>"
    let region = off_async(|| metadata("instance/region"))
        .await?
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    let url = format!(
        "https://run.googleapis.com/v2/projects/{}/locations/{region}/services/{service}",
        env("GCP_PROJECT")?
    );
    let token = metadata_token().await?;
    let client = reqwest::Client::new();
    let get = |u: String| client.get(u).bearer_auth(&token).send();
    let svc: serde_json::Value = get(url.clone()).await?.error_for_status()?.json().await?;
    let policy: serde_json::Value = get(format!("{url}:getIamPolicy"))
        .await?
        .error_for_status()?
        .json()
        .await?;
    let public = policy["bindings"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|b| {
            b["role"] == "roles/run.invoker"
                && b["members"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|m| m == "allUsers")
        });
    let urls = svc["urls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|u| u.as_str())
        .map(|u| u.trim_end_matches('/').to_string())
        .collect();
    Ok((svc["invokerIamDisabled"] != true && !public, urls))
}

/// Google: who an ID token belongs to: its verified email if it has one (BigQuery's service agent sends tokens
/// without), and its numeric subject id. Two shapes arrive through Cloud Run IAM:
/// - Signature replaced with `SIGNATURE_REMOVED_BY_GOOGLE` (user tokens): Cloud Run verified it, so the claims are
///   read as they are. That trusts Cloud Run IAM, so it's allowed only while `iam_verified` (the caller passes
///   what `cloud_run_verifies_callers` last said); otherwise anyone could hand-make one.
/// - Signature intact (service accounts, BigQuery): Google's tokeninfo checks it, and it must be minted for this
///   service (`audiences`, from `AMPUP_MEMORY_ID_AUDIENCE`), so a token issued for some other app can't be replayed.
///
/// User tokens carry their own client's audience (gcloud's, Claude's), which is why the stripped shape has no
/// audience check: Cloud Run IAM has already decided they may call.
pub async fn google_caller(
    id_token: &str,
    iam_verified: bool,
    audiences: &[String],
) -> Result<(Option<String>, String)> {
    let claims: serde_json::Value = match id_token.split('.').collect::<Vec<_>>()[..] {
        [_, payload, "SIGNATURE_REMOVED_BY_GOOGLE"] => {
            anyhow::ensure!(
                iam_verified,
                "Cloud Run IAM isn't confirmed to verify callers"
            );
            use base64::Engine;
            let claims: serde_json::Value = serde_json::from_slice(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(payload.trim_end_matches('='))?,
            )?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            anyhow::ensure!(
                claims["exp"].as_u64().is_some_and(|e| e > now),
                "expired token"
            );
            anyhow::ensure!(
                matches!(
                    claims["iss"].as_str(),
                    Some("https://accounts.google.com" | "accounts.google.com")
                ),
                "token not issued by Google"
            );
            claims
        }
        _ => {
            let resp = reqwest::Client::new()
                .post("https://oauth2.googleapis.com/tokeninfo")
                .form(&[("id_token", id_token)])
                .send()
                .await?;
            let status = resp.status();
            anyhow::ensure!(status.is_success(), "tokeninfo: HTTP {status}");
            let claims: serde_json::Value = resp.json().await?;
            let aud = claims["aud"].as_str().unwrap_or_default();
            // BigQuery mints for the endpoint URL, path included.
            anyhow::ensure!(
                audiences.iter().any(|a| !a.is_empty()
                    && (aud == a
                        || aud
                            .strip_prefix(a.as_str())
                            .is_some_and(|rest| rest.starts_with('/')))),
                "token minted for another audience ({aud})"
            );
            claims
        }
    };
    let verified = claims["email_verified"] == "true" || claims["email_verified"] == true;
    let email = claims["email"]
        .as_str()
        .filter(|e| verified && !e.is_empty());
    let sub = claims["sub"].as_str().filter(|s| !s.is_empty());
    Ok((
        email.map(String::from),
        sub.ok_or_else(|| anyhow::anyhow!("token has no subject"))?
            .into(),
    ))
}

/// GCP: run one parameterized GoogleSQL statement as the engine's service account (`params`: name, type,
/// value; type `ARRAY<STRING>` takes a JSON array of strings). A DML insert, not streaming: rows in the
/// streaming buffer couldn't be deleted by ingest afterwards.
pub async fn bigquery_dml(sql: &str, params: &[(&str, &str, serde_json::Value)]) -> Result<()> {
    let project = env("GCP_PROJECT")?;
    let params: Vec<serde_json::Value> = params
        .iter()
        .map(
            |(name, ty, v)| match ty.strip_prefix("ARRAY<").and_then(|t| t.strip_suffix('>')) {
                Some(inner) => serde_json::json!({"name": name,
                "parameterType": {"type": "ARRAY", "arrayType": {"type": inner}},
                "parameterValue": {"arrayValues": v.as_array().into_iter().flatten()
                    .map(|x| serde_json::json!({"value": x})).collect::<Vec<_>>()}}),
                None => serde_json::json!({"name": name, "parameterType": {"type": ty},
                "parameterValue": {"value": v}}),
            },
        )
        .collect();
    let mut body = serde_json::json!({"query": sql, "useLegacySql": false, "parameterMode": "NAMED",
        "queryParameters": params, "timeoutMs": 30000});
    if let Ok(region) = std::env::var("GCP_REGION") {
        body["location"] = region.into();
    }
    let resp = reqwest::Client::new()
        .post(format!(
            "https://bigquery.googleapis.com/bigquery/v2/projects/{project}/queries"
        ))
        .bearer_auth(metadata_token().await?)
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    let out: serde_json::Value = resp.json().await.unwrap_or_default();
    anyhow::ensure!(
        status.is_success(),
        "BigQuery: HTTP {status} {}",
        out["error"]["message"]
    );
    anyhow::ensure!(out["errors"].is_null(), "BigQuery: {}", out["errors"]);
    Ok(())
}

/// GCP: one Gemini completion through Vertex AI, as the engine's service account (roles/aiplatform.user).
pub async fn gemini(model: &str, prompt: &str) -> Result<String> {
    // Not for an org past its model allowance or its expiry (`crate::limits`).
    if let Some(l) = crate::limits::model_gate(crate::log_org::current().as_deref()) {
        return Err(l.into());
    }
    let project = env("GCP_PROJECT")?;
    let resp = reqwest::Client::new()
        .post(format!(
            "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/publishers/google/models/{model}:generateContent"
        ))
        .bearer_auth(metadata_token().await?)
        .json(&serde_json::json!({"contents": [{"role": "user", "parts": [{"text": prompt}]}]}))
        .send()
        .await?;
    let status = resp.status();
    let out: serde_json::Value = resp.json().await.unwrap_or_default();
    anyhow::ensure!(
        status.is_success(),
        "Vertex AI: HTTP {status} {}",
        out["error"]["message"]
    );
    crate::limits::count(
        model,
        out["usageMetadata"]["totalTokenCount"]
            .as_u64()
            .unwrap_or(0),
    );
    Ok(out["candidates"][0]["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["text"].as_str())
        .collect())
}

/// Google: the groups (direct and nested) a user belongs to, by group email (matched by `group:<email>` ACL entries). Needs the
/// Cloud Identity API and, in the Workspace admin console, the Groups Reader role for the engine's service
/// account; without it the lookup fails and the caller gets no groups (fewer rights, never more).
/// ponytail: first page only (500 groups); follow nextPageToken if a user ever has more.
pub async fn google_groups(email: &str) -> Result<Vec<String>> {
    anyhow::ensure!(
        !email.contains('\'') && !email.contains('\\'),
        "unexpected character in email"
    );
    let resp = reqwest::Client::new()
        .get("https://cloudidentity.googleapis.com/v1/groups/-/memberships:searchTransitiveGroups")
        .query(&[
            (
                "query",
                format!(
                    "member_key_id == '{email}' && 'cloudidentity.googleapis.com/groups.discussion_forum' in labels"
                ),
            ),
            ("pageSize", "500".into()),
        ])
        .bearer_auth(metadata_token().await?)
        .send()
        .await?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    anyhow::ensure!(
        status.is_success(),
        "Cloud Identity: HTTP {status} {}",
        body["error"]["message"]
    );
    Ok(body["memberships"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["groupKey"]["id"].as_str())
        .map(|g| g.to_ascii_lowercase())
        .collect())
}

/// Inside Snowpark Container Services with `executeAsCaller`: who the caller is, as Snowflake says when the
/// service connects with `<service token>.<Sf-Context-Current-User-Token>` (SQL API, internal host). Snowflake
/// validates that token, so unlike the plain `Sf-Context-Current-User` header it can't be forged.
/// Returns the caller's user name and which of `roles` (upper-case names) their session holds, directly or
/// through inherited roles.
pub async fn snowflake_caller(user_token: &str, roles: &[String]) -> Result<(String, Vec<String>)> {
    // Role names go into the statement as literals: only plain identifiers are checked.
    let roles: Vec<&String> = roles
        .iter()
        .filter(|r| {
            !r.is_empty()
                && r.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
        })
        .collect();
    let checks: String = roles
        .iter()
        .map(|r| format!(", IS_ROLE_IN_SESSION('{r}')"))
        .collect();
    let service_token = std::fs::read_to_string(SPCS_TOKEN).context("SPCS session token")?;
    let host = env("SNOWFLAKE_HOST")?;
    let resp = reqwest::Client::new()
        .post(format!("https://{host}/api/v2/statements"))
        .bearer_auth(format!("{}.{}", service_token.trim(), user_token.trim()))
        .header("X-Snowflake-Authorization-Token-Type", "OAUTH")
        .header("User-Agent", concat!("memstore/", env!("CARGO_PKG_VERSION"))) // the SQL API requires one
        .header("Accept", "application/json")
        .json(&serde_json::json!({"statement": format!("SELECT CURRENT_USER(){checks}"), "timeout": 30}))
        .send()
        .await?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    anyhow::ensure!(
        status.is_success(),
        "caller lookup: HTTP {status}: {}",
        body["message"]
    );
    let row = &body["data"][0];
    let user = row[0].as_str().unwrap_or_default().to_string();
    anyhow::ensure!(!user.is_empty(), "caller lookup returned no user");
    // The SQL API returns every value as a string.
    let held = roles
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            row[i + 1]
                .as_str()
                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        })
        .map(|(_, r)| (*r).clone())
        .collect();
    Ok((user, held))
}

fn env(k: &str) -> Result<String> {
    std::env::var(k).with_context(|| format!("{k} is not set"))
}

/// A setting this catalog can't be opened without.
fn need(s: &settings::Setting<String>) -> Result<String> {
    s.given().with_context(|| format!("{} is not set", s.name))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_catalog_is_opened_again_before_its_token_runs_out() {
        use std::time::Duration;
        let fresh = Duration::from_secs(45 * 60);
        // Unknown lifetime: the fixed window.
        assert_eq!(super::reopen_after(fresh, None), fresh);
        // A fresh hour-long token: the fixed window still comes first.
        assert_eq!(
            super::reopen_after(fresh, Some(Duration::from_secs(3600))),
            fresh
        );
        // A cached token with 11 minutes left: two minutes before it runs out.
        assert_eq!(
            super::reopen_after(fresh, Some(Duration::from_secs(11 * 60))),
            Duration::from_secs(9 * 60)
        );
        // Under two minutes left: opened again shortly, never after it runs out.
        assert_eq!(
            super::reopen_after(fresh, Some(Duration::from_secs(90))),
            super::REOPEN_AGAIN
        );
        let last = Duration::from_secs(2);
        assert_eq!(super::reopen_after(fresh, Some(last)), last);
    }

    use super::google_caller;

    fn stripped(claims: serde_json::Value) -> String {
        use base64::Engine;
        let b = |v: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v);
        format!(
            "{}.{}.SIGNATURE_REMOVED_BY_GOOGLE",
            b(b"{}"),
            b(claims.to_string().as_bytes())
        )
    }

    #[tokio::test]
    async fn cloud_run_verified_tokens_name_their_email_and_fail_closed() {
        let ok = |exp| {
            serde_json::json!({"iss": "https://accounts.google.com", "exp": exp, "sub": "42",
                                          "email": "ana@x.com", "email_verified": true})
        };
        let who = google_caller(&stripped(ok(u64::MAX / 2)), true, &[])
            .await
            .unwrap();
        assert_eq!(who, (Some("ana@x.com".into()), "42".into()));
        assert!(
            google_caller(&stripped(ok(1)), true, &[]).await.is_err(),
            "expired"
        );
        assert!(
            google_caller(&stripped(ok(u64::MAX / 2)), false, &[])
                .await
                .is_err(),
            "IAM not confirmed"
        );
        let mut other = ok(u64::MAX / 2);
        other["iss"] = "https://evil.example".into();
        assert!(
            google_caller(&stripped(other), true, &[]).await.is_err(),
            "foreign issuer"
        );
        let mut unverified = ok(u64::MAX / 2);
        unverified["email_verified"] = false.into();
        let who = google_caller(&stripped(unverified), true, &[])
            .await
            .unwrap();
        assert_eq!(who, (None, "42".into()), "an unverified email names no one");
    }
}
